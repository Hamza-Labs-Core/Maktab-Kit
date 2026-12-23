// SPDX-License-Identifier: MPL-2.0
//! One batch: every selected app downloads at the same time, and each verified
//! download is installed as soon as it is ready, one install at a time.
//!
//! Three kinds of thread take part:
//! - one detached worker per download, which fetches and verifies one file and
//!   has no way to run it;
//! - at most one install thread, which asks the questions and runs a setup;
//! - the caller's thread, which owns every row and decides what starts next.

use super::*;
use std::{
    collections::{BTreeMap, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    time::Instant,
};

/// Pause before an app the server turned away is tried again.
const RETRY_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 2000 });
/// How often one download reports its progress.
const REPORT_EVERY: Duration = Duration::from_millis(100);

/// Real downloaded bytes across the whole batch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatchProgress {
    pub received: u64,
    pub total: u64,
}

/// Reports row changes together with the batch's byte count.
pub(super) struct BatchMeter<'a> {
    observer: &'a dyn ProgressObserver,
    total: u64,
    received: Mutex<Vec<u64>>,
}

impl<'a> BatchMeter<'a> {
    pub(super) fn new(
        queue: &[usize],
        entries: &[AppEntry],
        observer: &'a dyn ProgressObserver,
    ) -> Self {
        Self {
            observer,
            total: queue.iter().map(|&i| entries[i].download_bytes()).sum(),
            received: Mutex::new(vec![0; entries.len()]),
        }
    }

    /// The lock is held while the observer runs, so the two reporting threads
    /// can never deliver an older total after a newer one. A download that
    /// starts over keeps its highest count until it passes it.
    pub(super) fn report(&self, idx: usize, entry: &AppEntry) {
        let mut bytes = self.received.lock().unwrap();
        let now = match entry.run_state {
            AppRunState::Downloading { received, total } => received.min(total),
            AppRunState::Verifying | AppRunState::Ready => entry.download_bytes(),
            _ => 0,
        };
        bytes[idx] = bytes[idx].max(now);
        let progress = BatchProgress {
            received: bytes.iter().sum(),
            total: self.total,
        };
        self.observer.on_app_update(idx, entry, progress);
    }
}

/// A verified file and the locked private folder that holds it.
struct Package {
    staged: StagedUpdate,
    _stage: PrivateStagingDir,
}

enum Event {
    State(AppRunState),
    /// The server turned the download away; try again after the others.
    TurnedAway,
    Ready(Package),
    Installed(Box<AppEntry>),
}

type Sender = mpsc::Sender<(usize, Event)>;

fn turned_away(err: &UpdateError) -> bool {
    match err {
        UpdateError::HttpStatus(429) => true,
        UpdateError::Network(detail) => {
            let text = detail.to_ascii_lowercase();
            [
                "refused",
                "connection failed",
                "os error 10061",
                "os error 111",
                "os error 61",
            ]
            .iter()
            .any(|s| text.contains(s))
        }
        _ => false,
    }
}

fn crashed() -> AppRunState {
    AppRunState::Failed(SuiteReason::Update(UpdateError::Io(
        "internal error, see the setup log".into(),
    )))
}

/// Records that this version or a newer one is already there, so the app needs
/// nothing and is never downgraded.
pub(super) fn mark_current(entry: &mut AppEntry, installed: Version, latest: Version) {
    entry.availability = if installed == latest {
        AppAvailability::UpToDate {
            installed: installed.clone(),
        }
    } else {
        AppAvailability::UnknownNewer {
            installed: installed.clone(),
            feed_latest: latest,
        }
    };
    entry.verified_asset = None;
    entry.run_state = AppRunState::AlreadyCurrent { version: installed };
}

struct Download<S, R> {
    source: Arc<S>,
    runner: Arc<R>,
    spec: AppSpec,
    version: String,
    target: String,
    asset: ReleaseAsset,
    stop: Arc<AtomicBool>,
    may_retry: bool,
}

impl<S: PackageSource, R: InstallerRunner> Download<S, R> {
    /// Fetches and verifies one file. The private folder is gone again before
    /// anything but `Ready` is returned.
    fn run(&self, report: &dyn Fn(AppRunState)) -> Event {
        let stage = match PrivateStagingDir::create_in(&std::env::temp_dir()) {
            Ok(stage) => stage,
            Err(err) => {
                return Event::State(AppRunState::Failed(SuiteReason::StagingIo(err.to_string())));
            }
        };
        let app_stage = stage.path().join(self.spec.id.slug());
        // Capture only this transfer's output in the new, locked stage.
        // A stale stage never gets this proof from a filename alone.
        let note = Note::start(
            stage.path(),
            &self.spec.name_en,
            &self.target,
            &self.version,
            &self.asset.sha256,
            self.asset.size,
        );
        let mut transfer = LiveTransfer::new(&app_stage, &self.spec.name_en, &self.target, note);
        let mut last_report: Option<Instant> = None;
        let fetched = self.source.fetch_installer(
            &self.spec,
            &self.version,
            &self.target,
            &self.asset,
            &app_stage,
            &self.stop,
            &mut |received, _| {
                transfer.observe(received);
                let total = self.asset.size;
                if received >= total || last_report.is_none_or(|t| t.elapsed() >= REPORT_EVERY) {
                    last_report = Some(Instant::now());
                    report(AppRunState::Downloading { received, total });
                }
            },
        );
        let path = match fetched {
            Ok(path) => path,
            Err(err) => {
                transfer.discard(&self.version, &self.asset.sha256);
                return if self.may_retry && turned_away(&err) {
                    Event::TurnedAway
                } else if matches!(err, UpdateError::Cancelled) {
                    Event::State(AppRunState::Cancelled)
                } else {
                    Event::State(AppRunState::Failed(SuiteReason::Update(err)))
                };
            }
        };
        drop(transfer);
        if self.stop.load(Ordering::Acquire) {
            return Event::State(AppRunState::Cancelled);
        }
        report(AppRunState::Verifying);
        if let Err(err) = self.runner.verify_signature(&self.spec, &path) {
            return Event::State(AppRunState::Failed(SuiteReason::Update(err)));
        }
        Event::Ready(Package {
            staged: StagedUpdate {
                version: self.version.clone(),
                target: self.target.clone(),
                path,
                asset: self.asset.clone(),
            },
            _stage: stage,
        })
    }
}

pub(super) struct Batch<'a, S, R, I> {
    pub source: &'a Arc<S>,
    pub runner: &'a Arc<R>,
    pub inspector: &'a I,
    pub target: &'a str,
    pub free_space: &'a FreeSpace,
    pub lang: Lang,
    pub cancel: &'a SuiteCancel,
    pub is_cancelled: &'a (dyn Fn() -> bool + Sync),
    pub meter: &'a BatchMeter<'a>,
    pub log_file: Option<&'a Path>,
}

/// How much larger than its download an unpacked app is taken to be. The feed
/// does not say; released apps are between 1.3 and 3 times as large.
const UNPACKED: u64 = 3;

/// What an app will write: its download and, when it goes to the same disk, the
/// unpacked copy.
fn space_needed(entry: &AppEntry) -> u64 {
    let download = entry.download_bytes();
    let same_disk = entry
        .spec
        .paths
        .destination()
        .is_ok_and(|dir| crate::platform::same_volume(&std::env::temp_dir(), &dir));
    if same_disk {
        download.saturating_mul(1 + UNPACKED)
    } else {
        download
    }
}

impl<S, R, I> Batch<'_, S, R, I>
where
    S: PackageSource + 'static,
    R: InstallerRunner + 'static,
    I: InstallInspector,
{
    /// Downloads run on detached threads: one stuck in a read may outlive a
    /// cancelled batch, and then cleans up its own folder.
    fn start_download(
        &self,
        idx: usize,
        entry: &mut AppEntry,
        tx: &Sender,
        stop: &Arc<AtomicBool>,
        may_retry: bool,
    ) {
        let Some((version, asset)) = entry.verified_asset.clone() else {
            return;
        };
        entry.run_state = AppRunState::Downloading {
            received: 0,
            total: asset.size,
        };
        self.meter.report(idx, entry);
        let download = Download {
            source: Arc::clone(self.source),
            runner: Arc::clone(self.runner),
            spec: entry.spec.clone(),
            version: version.to_string(),
            target: self.target.to_owned(),
            asset,
            stop: Arc::clone(stop),
            may_retry,
        };
        let tx = tx.clone();
        std::thread::spawn(move || {
            let report = |state| {
                let _ = tx.send((idx, Event::State(state)));
            };
            let last = catch_unwind(AssertUnwindSafe(|| download.run(&report)))
                .unwrap_or_else(|_| Event::State(crashed()));
            let _ = tx.send((idx, last));
        });
    }

    pub(super) fn run(&self, entries: &mut [AppEntry], queue: &[usize]) {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<(usize, Event)>();
        let mut waiting = queue.to_vec();
        let needs: BTreeMap<usize, u64> = queue
            .iter()
            .map(|&idx| (idx, space_needed(&entries[idx])))
            .collect();
        let mut again: VecDeque<(usize, Instant)> = VecDeque::new();
        let mut ready: VecDeque<(usize, Package)> = VecDeque::new();
        // Bytes each unfinished app has yet to write.
        let mut promised: BTreeMap<usize, u64> = BTreeMap::new();
        let mut downloading = 0usize;
        let mut installing: Option<usize> = None;
        let mut stopped = false;

        std::thread::scope(|scope| {
            loop {
                if !stopped && ((self.is_cancelled)() || stop.load(Ordering::Acquire)) {
                    stopped = true;
                    stop.store(true, Ordering::Release);
                    self.cancel.request_cancel();
                    ready.clear();
                    for &idx in queue {
                        let entry = &mut entries[idx];
                        if installing != Some(idx) && entry.run_state.is_in_progress() {
                            entry.run_state = AppRunState::Cancelled;
                            self.meter.report(idx, entry);
                        }
                    }
                }
                if stopped {
                    if installing.is_none() {
                        break;
                    }
                } else {
                    if installing.is_none()
                        && let Some((idx, package)) = ready.pop_front()
                    {
                        installing = Some(idx);
                        let mut entry = Box::new(entries[idx].clone());
                        let tx = tx.clone();
                        scope.spawn(move || {
                            let done = catch_unwind(AssertUnwindSafe(|| {
                                self.install(idx, &mut entry, package);
                            }));
                            if done.is_err() {
                                self.cancel.clear_app_gate();
                                entry.run_state = crashed();
                            }
                            let _ = tx.send((idx, Event::Installed(entry)));
                        });
                    }
                    waiting.retain(|&idx| {
                        let entry = &mut entries[idx];
                        let needed = needs[&idx];
                        let download = entry.download_bytes();
                        let free = (self.free_space)().unwrap_or(u64::MAX);
                        let taken = promised.values().fold(0u64, |a, &b| a.saturating_add(b));
                        // Unpacked sizes are estimates. They decide how many apps
                        // go side by side, and never refuse one that is alone.
                        if needed.saturating_add(taken) <= free
                            || (promised.is_empty() && download <= free)
                        {
                            promised.insert(idx, needed);
                            downloading += 1;
                            self.start_download(idx, entry, &tx, &stop, true);
                            return false;
                        }
                        // Others will give space back when they finish.
                        if !promised.is_empty() {
                            return true;
                        }
                        self.log_failure(entry, "suite_disk_full", &format!("{download} > {free}"));
                        entry.run_state = AppRunState::Failed(SuiteReason::NoSpace {
                            needed,
                            disk: crate::platform::disk_name(&std::env::temp_dir()),
                        });
                        self.meter.report(idx, entry);
                        false
                    });
                    if downloading == 0
                        && again.front().is_some_and(|(_, due)| Instant::now() >= *due)
                        && let Some((idx, _)) = again.pop_front()
                    {
                        downloading += 1;
                        self.start_download(idx, &mut entries[idx], &tx, &stop, false);
                    }
                    if promised.is_empty() && waiting.is_empty() {
                        break;
                    }
                }

                let Ok((idx, event)) = rx.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                let entry = &mut entries[idx];
                match event {
                    Event::Installed(result) => {
                        installing = None;
                        promised.remove(&idx);
                        *entry = *result;
                    }
                    _ if stopped => continue,
                    Event::Ready(package) => {
                        downloading -= 1;
                        let left = needs[&idx].saturating_sub(entry.download_bytes());
                        promised.insert(idx, left);
                        ready.push_back((idx, package));
                        entry.run_state = AppRunState::Ready;
                    }
                    Event::TurnedAway => {
                        downloading -= 1;
                        again.push_back((idx, Instant::now() + RETRY_PAUSE));
                        entry.run_state = AppRunState::Queued;
                    }
                    Event::State(state) => {
                        match &state {
                            AppRunState::Downloading { received, .. } => {
                                promised.insert(idx, needs[&idx].saturating_sub(*received));
                            }
                            AppRunState::Failed(reason) => {
                                downloading -= 1;
                                promised.remove(&idx);
                                let event = if entry.run_state == AppRunState::Verifying {
                                    "suite_signature_failed"
                                } else {
                                    "suite_download_failed"
                                };
                                self.log_failure(entry, event, &format!("{reason:?}"));
                            }
                            AppRunState::Cancelled => stop.store(true, Ordering::Release),
                            _ => {}
                        }
                        entry.run_state = state;
                    }
                }
                self.meter.report(idx, entry);
            }
        });
    }

    fn log_failure(&self, entry: &AppEntry, event: &str, detail: &str) {
        let detail = format!("app={} err={detail}", entry.spec.id.slug());
        log_suite_event(self.log_file, "ERROR", event, &detail);
    }

    /// Asks what has to be asked and settles whether setup may run now.
    /// Returns `(was_update, allow_close)`, or the state the app ends in.
    fn clear_to_install(
        &self,
        idx: usize,
        entry: &mut AppEntry,
        target_version: &Version,
    ) -> Option<(bool, bool)> {
        let spec = entry.spec.clone();
        // Setups before `close_flag_since` reject `--close`: the person closes
        // the app, and it is checked again before going on.
        let supports_close = spec.supports_close(target_version);
        let mut allow_close = false;
        let mut replace_unknown = false;
        let mut closed = false;
        // Every answer takes time, so the installed version is read again after
        // each one: another updater may have been faster.
        loop {
            if (self.is_cancelled)() {
                entry.run_state = AppRunState::Cancelled;
                return None;
            }
            let installed = self.inspector.inspect(&spec);
            let (decision, skipped) = match installed {
                InstalledState::Installed(cur) if cur >= *target_version => {
                    mark_current(entry, cur, target_version.clone());
                    return None;
                }
                InstalledState::InstalledUnknownVersion if !replace_unknown => {
                    entry.run_state = AppRunState::WaitingUnknownConfirm;
                    self.meter.report(idx, entry);
                    let decision = self
                        .meter
                        .observer
                        .on_unknown_version(&spec, target_version);
                    replace_unknown = decision == OpenAppDecision::CloseAndContinue;
                    let skipped = SuiteReason::UnknownVersionSkipped {
                        app_en: spec.name_en.clone(),
                        app_ar: spec.name_ar.clone(),
                    };
                    (decision, skipped)
                }
                _ if closed => {
                    return Some((installed != InstalledState::NotInstalled, allow_close));
                }
                _ if !self.runner.is_running(&spec) => {
                    closed = true;
                    continue;
                }
                _ => {
                    entry.run_state = AppRunState::WaitingClose;
                    self.meter.report(idx, entry);
                    let decision = self.meter.observer.on_open_app(&spec, supports_close);
                    if decision == OpenAppDecision::CloseAndContinue && supports_close {
                        allow_close = true;
                        closed = true;
                    }
                    let skipped = SuiteReason::OpenAppSkipped {
                        app_en: spec.name_en.clone(),
                        app_ar: spec.name_ar.clone(),
                    };
                    (decision, skipped)
                }
            };
            match decision {
                OpenAppDecision::CloseAndContinue => {}
                OpenAppDecision::Skip => {
                    entry.run_state = AppRunState::Skipped(skipped);
                    return None;
                }
                OpenAppDecision::Cancel => self.cancel.request_cancel(),
            }
        }
    }

    fn install(&self, idx: usize, entry: &mut AppEntry, package: Package) {
        let Some((target_version, _)) = entry.verified_asset.clone() else {
            return;
        };
        let Some((was_update, allow_close)) = self.clear_to_install(idx, entry, &target_version)
        else {
            return;
        };
        let spec = entry.spec.clone();

        // Z3: Per-app Preparing -> Committing/Cancelled gate checked right
        // before Command::status inside `run_quiet_setup`.
        let gate = self.cancel.begin_app_gate();
        entry.run_state = AppRunState::Installing;
        self.meter.report(idx, entry);
        if (self.is_cancelled)() {
            let _ = gate.request_cancel();
        }
        let result =
            self.runner
                .run_quiet_setup(&spec, &package.staged, self.lang, allow_close, &gate);
        self.cancel.clear_app_gate();
        drop(package);

        entry.run_state = match result {
            Ok(kept) => {
                entry.kept = kept;
                // S5/M2: Reinspect installed version after child exits 0. Only
                // report Installed/Updated when confirmed on disk (never weak registry)!
                match self.inspector.inspect(&spec) {
                    InstalledState::Installed(version) if version >= target_version => {
                        log_suite_event(
                            self.log_file,
                            "INFO",
                            "suite_install_succeeded",
                            &format!("app={} version={version}", spec.id.slug()),
                        );
                        entry.availability = AppAvailability::UpToDate {
                            installed: version.clone(),
                        };
                        entry.verified_asset = None;
                        AppRunState::Done {
                            version,
                            was_update,
                        }
                    }
                    observed => {
                        log_suite_event(
                            self.log_file,
                            "WARN",
                            "suite_install_unconfirmed",
                            &format!(
                                "app={} expected={target_version} observed={observed:?}",
                                spec.id.slug()
                            ),
                        );
                        AppRunState::Unconfirmed {
                            expected: target_version,
                            observed,
                        }
                    }
                }
            }
            Err(RunQuietError::Cancelled) => {
                self.cancel.request_cancel();
                AppRunState::Cancelled
            }
            // X6: Running app does not support cooperative `--close` (exit code
            // 7); record as skipped/incomplete so the user is told to close it
            // by hand and Retry is offered.
            Err(RunQuietError::MustCloseManually) => {
                AppRunState::Skipped(SuiteReason::OpenAppSkipped {
                    app_en: spec.name_en,
                    app_ar: spec.name_ar,
                })
            }
            #[cfg(target_os = "linux")]
            Err(RunQuietError::MissingLibrary(lib)) => {
                AppRunState::Failed(SuiteReason::MissingLibrary(lib))
            }
            Err(RunQuietError::Update(err)) => {
                self.log_failure(entry, "suite_install_failed", &err.to_string());
                AppRunState::Failed(SuiteReason::Update(err))
            }
        };
    }
}
