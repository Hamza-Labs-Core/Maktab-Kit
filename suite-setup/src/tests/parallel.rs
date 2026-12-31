// SPDX-License-Identifier: MPL-2.0
//! All apps download at once and install beside each other, and nothing waits
//! for an app that is slow, failing, or asking a question.

use super::*;
use crate::{
    engine::{
        BatchProgress,
        space::{Need, SpacePlan},
    },
    running_status,
};
use std::{
    collections::VecDeque,
    sync::atomic::AtomicUsize,
    time::{Duration, Instant},
};

const PATIENCE: Duration = Duration::from_secs(10);

/// Waits for a condition another thread brings about; `false` after `PATIENCE`.
fn eventually(mut ready: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > PATIENCE {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

/// Counts how many run at the same moment.
#[derive(Default)]
struct Overlap {
    now: AtomicUsize,
    most: AtomicUsize,
}

impl Overlap {
    fn enter(&self) {
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
    }
    fn leave(&self) {
        self.now.fetch_sub(1, Ordering::SeqCst);
    }
    fn most(&self) -> usize {
        self.most.load(Ordering::SeqCst)
    }
}

type Hold = Box<dyn Fn() -> bool + Send + Sync>;

/// A source whose speed the test controls: a held app sends its first half,
/// then waits until its condition is true or the batch is cancelled.
#[derive(Default)]
struct PacedSource {
    feeds: HashMap<AppId, Vec<u8>>,
    payloads: HashMap<AppId, Vec<u8>>,
    holds: Mutex<HashMap<AppId, Arc<Hold>>>,
    errors: Mutex<HashMap<AppId, VecDeque<UpdateError>>>,
    started: Mutex<Vec<AppId>>,
    downloads: Overlap,
}

impl PacedSource {
    fn new(keys: &HashMap<AppId, SigningKey>, apps: &[(AppId, usize)]) -> Self {
        let mut source = Self::default();
        for &(id, size) in apps {
            let payload = vec![id.index() as u8; size];
            let feed = signed_feed_json(
                &keys[&id],
                "1.0.0",
                1_760_000_000,
                "windows-x64",
                &payload,
                None,
                None,
            );
            source.feeds.insert(id, feed);
            source.payloads.insert(id, payload);
        }
        source
    }
    fn hold(&self, id: AppId, until: impl Fn() -> bool + Send + Sync + 'static) {
        self.holds
            .lock()
            .unwrap()
            .insert(id, Arc::new(Box::new(until)));
    }
    fn fail(&self, id: AppId, errors: impl IntoIterator<Item = UpdateError>) {
        let errors = errors.into_iter().collect();
        self.errors.lock().unwrap().insert(id, errors);
    }
    fn started(&self) -> Vec<AppId> {
        self.started.lock().unwrap().clone()
    }
    fn fetch(
        &self,
        app: &AppSpec,
        dir: &Path,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> Result<PathBuf, UpdateError> {
        let payload = &self.payloads[&app.id];
        let total = payload.len() as u64;
        on_progress(total / 2, total);
        let hold = self.holds.lock().unwrap().get(&app.id).cloned();
        if let Some(hold) = hold {
            let go = eventually(|| cancel.load(Ordering::Acquire) || hold());
            assert!(go, "{} was held for too long", app.name_en);
        }
        if cancel.load(Ordering::Acquire) {
            return Err(UpdateError::Cancelled);
        }
        let error = self
            .errors
            .lock()
            .unwrap()
            .get_mut(&app.id)
            .and_then(VecDeque::pop_front);
        if let Some(error) = error {
            return Err(error);
        }
        fs::create_dir_all(dir)?;
        let out = dir.join(format!("{}Setup-partial.exe", app.name_en));
        fs::write(&out, payload)?;
        on_progress(total, total);
        Ok(out)
    }
}

impl PackageSource for PacedSource {
    fn fetch_feed(&self, app: &AppSpec) -> Result<Vec<u8>, UpdateError> {
        self.feeds
            .get(&app.id)
            .cloned()
            .ok_or_else(|| UpdateError::Network("offline".into()))
    }
    fn fetch_installer(
        &self,
        app: &AppSpec,
        _version: &str,
        _target: &str,
        _asset: &ReleaseAsset,
        staging_dir: &Path,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> Result<PathBuf, UpdateError> {
        self.started.lock().unwrap().push(app.id);
        self.downloads.enter();
        let result = self.fetch(app, staging_dir, cancel, on_progress);
        self.downloads.leave();
        result
    }
}

/// Counts how many setups run at the same moment.
struct TimedRunner {
    fake: FakeRunner,
    installs: Arc<Overlap>,
}

impl InstallerRunner for TimedRunner {
    fn is_running(&self, app: &AppSpec) -> bool {
        self.fake.is_running(app)
    }
    fn verify_signature(&self, app: &AppSpec, exe: &Path) -> Result<(), UpdateError> {
        self.fake.verify_signature(app, exe)
    }
    fn run_quiet_setup(
        &self,
        app: &AppSpec,
        staged: &StagedUpdate,
        lang: Lang,
        allow_close: bool,
        gate: &CancelGate,
    ) -> Result<Vec<PathBuf>, RunQuietError> {
        assert!(staged.path.is_file(), "the staged file must still be there");
        self.installs.enter();
        std::thread::sleep(Duration::from_millis(15));
        let result = self
            .fake
            .run_quiet_setup(app, staged, lang, allow_close, gate);
        self.installs.leave();
        result
    }
    fn open_app(&self, app: &AppSpec, exe: &Path) -> Result<(), String> {
        self.fake.open_app(app, exe)
    }
}

type Engine = SuiteEngine<PacedSource, TimedRunner, FakeInspector>;

fn engine(apps: &[(AppId, usize)]) -> Engine {
    let keys = signing_keys_for_all();
    let ids: Vec<AppId> = apps.iter().map(|(id, _)| *id).collect();
    let (fake, inspector) = new_fake_pair(PathBuf::new());
    let runner = TimedRunner {
        fake,
        installs: Arc::default(),
    };
    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        Some(&ids),
        "windows-x64",
        PacedSource::new(&keys, apps),
        runner,
        inspector,
        None,
    );
    engine.free_space = Box::new(|_| None);
    engine.refresh_all(Lang::En);
    engine
}

fn six() -> Vec<(AppId, usize)> {
    AppId::ALL.iter().map(|&id| (id, 1000)).collect()
}

fn installed(engine: &Engine) -> Vec<AppId> {
    let runs = engine.runner.fake.executed.lock().unwrap();
    runs.iter().map(|(id, _)| *id).collect()
}

fn state(engine: &Engine, id: AppId) -> &AppRunState {
    &engine.entries[id.index()].run_state
}

type Answer = Box<dyn Fn(&Watcher, AppId) -> OpenAppDecision + Send + Sync>;

/// Records every update and answers questions the way the test says.
#[derive(Default)]
struct Watcher {
    updates: Arc<Mutex<Vec<(AppId, AppRunState, BatchProgress)>>>,
    questions: Overlap,
    answer: Option<Answer>,
}

impl Watcher {
    fn answering(
        answer: impl Fn(&Watcher, AppId) -> OpenAppDecision + Send + Sync + 'static,
    ) -> Self {
        Self {
            answer: Some(Box::new(answer)),
            ..Self::default()
        }
    }
    fn ask(&self, id: AppId) -> OpenAppDecision {
        self.questions.enter();
        let answer = self.answer.as_ref().expect("unexpected question")(self, id);
        self.questions.leave();
        answer
    }
}

impl ProgressObserver for Watcher {
    fn on_app_update(&self, _: usize, entry: &AppEntry, progress: BatchProgress) {
        let update = (entry.spec.id, entry.run_state.clone(), progress);
        self.updates.lock().unwrap().push(update);
    }
    fn on_open_app(&self, app: &AppSpec, _: bool) -> OpenAppDecision {
        self.ask(app.id)
    }
    fn on_unknown_version(&self, app: &AppSpec, _: &Version) -> OpenAppDecision {
        self.ask(app.id)
    }
}

#[test]
fn six_apps_download_and_install_together() {
    let mut engine = engine(&six());
    // No setup ends before all six run.
    let installs = Arc::clone(&engine.runner.installs);
    *engine.runner.fake.on_run.lock().unwrap() = Some(Arc::new(move |_| {
        assert!(eventually(|| installs.most() == 6));
    }));
    let source = Arc::clone(&engine.source);
    for id in AppId::ALL {
        // Nobody finishes until all six are downloading.
        let source_in = Arc::downgrade(&source);
        engine.source.hold(id, move || {
            source_in.upgrade().is_some_and(|s| s.downloads.most() == 6)
        });
    }
    let mut watcher = Watcher::default();
    let summary = engine.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut watcher);
    assert_eq!(summary.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(source.downloads.most(), 6);
    assert_eq!(engine.runner.installs.most(), 6);
    assert_eq!(installed(&engine).len(), 6);

    let updates = watcher.updates.lock().unwrap();
    for pair in updates.windows(2) {
        assert!(
            pair[0].2.received <= pair[1].2.received,
            "the bar moved back"
        );
    }
    let last = updates.last().unwrap().2;
    assert_eq!((last.received, last.total), (6000, 6000));
    for id in AppId::ALL {
        let seen: Vec<_> = updates
            .iter()
            .filter(|(app, ..)| *app == id)
            .map(|(_, state, _)| std::mem::discriminant(state))
            .collect();
        for wanted in [
            AppRunState::Queued,
            AppRunState::Ready,
            AppRunState::Installing,
        ] {
            assert!(seen.contains(&std::mem::discriminant(&wanted)), "{id:?}");
        }
    }
}

#[test]
fn slow_and_failing_downloads_hold_up_nobody_and_retry_runs_only_the_failed() {
    let mut engine = engine(&six());
    let runs = Arc::downgrade(&engine.runner);
    engine.source.hold(AppId::Bareed, move || {
        runs.upgrade()
            .is_some_and(|r| r.fake.executed.lock().unwrap().len() == 4)
    });
    engine
        .source
        .fail(AppId::Nosos, [UpdateError::ChecksumMismatch]);
    let mut quiet = QuietObserver { allow_close: false };
    let cancel = SuiteCancel::new();
    let summary = engine.run_batch_with_cancel(Lang::En, false, &cancel, &mut quiet);
    assert_eq!(summary.exit_code, SuiteExitCode::PartialFailure as u8);
    assert_eq!(summary.failed.len(), 1);
    assert_eq!(installed(&engine).last(), Some(&AppId::Bareed));
    assert!(!installed(&engine).contains(&AppId::Nosos));

    engine.source.started.lock().unwrap().clear();
    engine.runner.fake.executed.lock().unwrap().clear();
    let retry = engine.run_batch_with_cancel(Lang::En, true, &cancel, &mut quiet);
    assert_eq!(retry.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(engine.source.started(), vec![AppId::Nosos]);
    assert_eq!(installed(&engine), vec![AppId::Nosos]);
}

#[test]
fn cancel_while_downloading_stops_every_download_within_a_second() {
    let mut engine = engine(&six());
    for id in AppId::ALL {
        engine.source.hold(id, || false);
    }
    let source = Arc::clone(&engine.source);
    let cancel = Arc::new(SuiteCancel::new());
    let canceller = {
        let (source, cancel) = (Arc::clone(&source), Arc::clone(&cancel));
        std::thread::spawn(move || {
            assert!(eventually(|| source.downloads.most() == 6));
            cancel.request_cancel();
            Instant::now()
        })
    };
    let mut quiet = QuietObserver { allow_close: false };
    let summary = engine.run_batch_with_cancel(Lang::En, false, &cancel, &mut quiet);
    let asked = canceller.join().unwrap();
    assert!(eventually(
        || source.downloads.now.load(Ordering::SeqCst) == 0
    ));
    assert!(asked.elapsed() < Duration::from_secs(1));
    assert_eq!(summary.exit_code, SuiteExitCode::Cancelled as u8);
    assert!(installed(&engine).is_empty());
    for id in AppId::ALL {
        assert_eq!(state(&engine, id), &AppRunState::Cancelled);
    }
}

#[test]
fn observing_batch_cancellation_rules_out_every_pending_commit() {
    let cancel = SuiteCancel::new();
    let gates = AppId::ALL.map(|id| cancel.begin_app_gate(id.index()));

    // Observe publication synchronously, before the cancelling thread can
    // do any more work. Try the last row first, as it is cancelled last.
    cancel.request_cancel_with_observer(|| {
        assert!(cancel.is_cancelled());
        for gate in gates.iter().rev() {
            assert!(!gate.begin_commit());
            assert!(gate.is_cancelled());
        }
    });

    let late = cancel.begin_app_gate(AppId::Wathaeq.index());
    assert!(!late.begin_commit());
}

#[test]
fn cancel_lets_every_started_setup_finish_and_starts_no_other() {
    let started = [AppId::Nosos, AppId::Jadawel];
    let mut engine = engine(&six());
    // Bareed still downloads, Wathaeq is about to start, one of the last two
    // has its question open and the other waits to ask.
    engine.source.hold(AppId::Bareed, || false);
    *engine.runner.fake.running.lock().unwrap() = vec![AppId::Rosoom, AppId::Shara2e7];
    let cancel = Arc::new(SuiteCancel::new());
    let (running, about_to_start, asked) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );

    let (stop, count) = (Arc::clone(&cancel), Arc::clone(&asked));
    let mut watcher = Watcher::answering(move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        assert!(eventually(|| stop.is_cancelled()));
        OpenAppDecision::Cancel
    });
    let (stop, count) = (Arc::clone(&cancel), Arc::clone(&about_to_start));
    *engine.runner.fake.on_before_commit.lock().unwrap() = Some(Arc::new(move |id| {
        if id == AppId::Wathaeq {
            count.fetch_add(1, Ordering::SeqCst);
            assert!(eventually(|| stop.is_cancelled()));
        }
    }));
    let (stop, count) = (Arc::clone(&cancel), Arc::clone(&running));
    let updates = Arc::clone(&watcher.updates);
    *engine.runner.fake.on_run.lock().unwrap() = Some(Arc::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        assert!(eventually(|| stop.is_cancelled()));
        // The other rows say so at once, not after these setups.
        assert!(eventually(|| {
            let updates = updates.lock().unwrap();
            AppId::ALL
                .iter()
                .filter(|id| !started.contains(id))
                .all(|id| {
                    updates
                        .iter()
                        .any(|u| u.0 == *id && u.1 == AppRunState::Cancelled)
                })
        }));
    }));

    let stop = Arc::clone(&cancel);
    let canceller = std::thread::spawn(move || {
        assert!(eventually(|| {
            running.load(Ordering::SeqCst) == 2
                && about_to_start.load(Ordering::SeqCst) == 1
                && asked.load(Ordering::SeqCst) == 1
        }));
        stop.request_cancel();
        (stop.running_installers(), asked)
    });
    let summary = engine.run_batch_with_cancel(Lang::En, false, &cancel, &mut watcher);
    let (finishing, asked) = canceller.join().unwrap();
    assert_eq!(finishing, started.iter().map(|id| id.index()).collect());
    assert!(cancel.running_installers().is_empty());
    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "the second question is moot"
    );
    assert_eq!(summary.exit_code, SuiteExitCode::Cancelled as u8);
    let mut ran = installed(&engine);
    ran.sort_by_key(|id| id.index());
    assert_eq!(ran, started);
    for id in AppId::ALL {
        if started.contains(&id) {
            assert!(matches!(state(&engine, id), AppRunState::Done { .. }));
        } else {
            assert_eq!(state(&engine, id), &AppRunState::Cancelled, "{id:?}");
        }
    }
    // A cancelled row stays cancelled. It may say so twice: at once, and when
    // its thread has ended, which can be after the last setup.
    let updates = watcher.updates.lock().unwrap();
    let mut all_cancelled = 0;
    for id in AppId::ALL.iter().filter(|id| !started.contains(id)) {
        let is_cancelled = |u: &(AppId, AppRunState, BatchProgress)| u.1 == AppRunState::Cancelled;
        let first = updates.iter().position(|u| u.0 == *id && is_cancelled(u));
        let first = first.unwrap();
        assert!(
            updates[first..]
                .iter()
                .all(|u| u.0 != *id || is_cancelled(u))
        );
        all_cancelled = all_cancelled.max(first);
    }
    for id in started {
        let done = |u: &(AppId, AppRunState, BatchProgress)| {
            u.0 == id && matches!(u.1, AppRunState::Done { .. })
        };
        assert!(updates[all_cancelled..].iter().any(done), "{id:?}");
        assert!(!updates[..all_cancelled].iter().any(done), "{id:?}");
    }
}

#[test]
fn a_setup_that_hangs_fails_or_crashes_leaves_the_others_alone() {
    let mut engine = engine(&six());
    engine
        .runner
        .fake
        .fail_install
        .lock()
        .unwrap()
        .push(AppId::Jadawel);
    let mut watcher = Watcher::default();
    let updates = Arc::clone(&watcher.updates);
    *engine.runner.fake.on_run.lock().unwrap() = Some(Arc::new(move |id| match id {
        // Hangs until all others have come to their end.
        AppId::Bareed => assert!(eventually(|| {
            let updates = updates.lock().unwrap();
            let ended = |update: &&(AppId, AppRunState, _)| {
                matches!(update.1, AppRunState::Done { .. } | AppRunState::Failed(_))
            };
            updates.iter().filter(ended).count() == 5
        })),
        AppId::Nosos => panic!("made up by the test"),
        _ => {}
    }));
    let cancel = SuiteCancel::new();
    let summary = engine.run_batch_with_cancel(Lang::En, false, &cancel, &mut watcher);
    assert_eq!(summary.exit_code, SuiteExitCode::PartialFailure as u8);
    let mut failed: Vec<AppId> = summary.failed.iter().map(|(id, _)| *id).collect();
    failed.sort_by_key(|id| id.index());
    assert_eq!(failed, vec![AppId::Nosos, AppId::Jadawel]);
    assert_eq!(summary.succeeded.len(), 4);
    assert!(cancel.running_installers().is_empty());
}

#[test]
fn cancel_while_checking_a_file_or_answering_a_question_installs_nothing() {
    let mut checking = engine(&six());
    let cancel = Arc::new(SuiteCancel::new());
    let stop = Arc::clone(&cancel);
    *checking.runner.fake.on_verify.lock().unwrap() =
        Some(Arc::new(move |_| stop.request_cancel()));
    let mut quiet = QuietObserver { allow_close: false };
    let summary = checking.run_batch_with_cancel(Lang::En, false, &cancel, &mut quiet);
    assert_eq!(summary.exit_code, SuiteExitCode::Cancelled as u8);
    assert!(installed(&checking).is_empty());

    let mut asking = engine(&six());
    *asking.runner.fake.running.lock().unwrap() = AppId::ALL.to_vec();
    let mut watcher = Watcher::answering(|_, _| OpenAppDecision::Cancel);
    let summary = asking.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut watcher);
    assert_eq!(summary.exit_code, SuiteExitCode::Cancelled as u8);
    assert!(installed(&asking).is_empty());
    for id in AppId::ALL {
        assert_eq!(state(&asking, id), &AppRunState::Cancelled);
    }
}

#[test]
fn the_other_apps_install_while_questions_wait_one_at_a_time() {
    let others = [AppId::Wathaeq, AppId::Rosoom, AppId::Shara2e7];
    let mut engine = engine(&six());
    *engine.runner.fake.running.lock().unwrap() = vec![AppId::Bareed, AppId::Nosos];
    engine
        .inspector
        .installed
        .lock()
        .unwrap()
        .insert(AppId::Jadawel, InstalledState::InstalledUnknownVersion);
    let asked = Arc::new(Mutex::new(Vec::new()));
    for id in others {
        let asked = Arc::clone(&asked);
        engine
            .source
            .hold(id, move || !asked.lock().unwrap().is_empty());
    }
    let questions = Arc::clone(&asked);
    let mut watcher = Watcher::answering(move |watcher, id| {
        questions.lock().unwrap().push(id);
        // The held downloads finish and install while the first is open.
        assert!(eventually(|| {
            let updates = watcher.updates.lock().unwrap();
            others.iter().all(|id| {
                updates
                    .iter()
                    .any(|u| u.0 == *id && matches!(u.1, AppRunState::Done { .. }))
            })
        }));
        OpenAppDecision::CloseAndContinue
    });
    let summary = engine.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut watcher);
    assert_eq!(summary.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(watcher.questions.most(), 1);
    let mut asked = asked.lock().unwrap().clone();
    asked.sort_by_key(|id| id.index());
    assert_eq!(asked, vec![AppId::Bareed, AppId::Nosos, AppId::Jadawel]);
    let runs = engine.runner.fake.executed.lock().unwrap();
    for (id, args) in runs.iter() {
        let closes = args.iter().any(|a| a == "--close");
        assert_eq!(closes, matches!(id, AppId::Bareed | AppId::Nosos), "{id:?}");
    }
}

#[test]
fn an_app_looks_again_when_its_turn_to_ask_comes() {
    let mut engine = engine(&six());
    let open = Arc::clone(&engine.runner.fake.running);
    *open.lock().unwrap() = vec![AppId::Bareed, AppId::Nosos];
    // The person closes both apps while the first question is open.
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let mut watcher = Watcher::answering(move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        open.lock().unwrap().clear();
        OpenAppDecision::CloseAndContinue
    });
    let summary = engine.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut watcher);
    assert_eq!(summary.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// The same way as in the window: `spawn_install` runs the batch and asks
/// through its observer, while the update waits to take over.
#[test]
fn a_new_maktab_waits_for_every_install_and_question() {
    use crate::{ActiveRun, OwnUpdate, SessionMode, UiSnapshot, spawn_install, wait_for_way};
    let engine = engine(&six());
    *engine.runner.fake.running.lock().unwrap() = vec![AppId::Nosos];
    // Bareed's setup runs until the test lets it end.
    let release = Arc::new(AtomicBool::new(false));
    let end = Arc::clone(&release);
    *engine.runner.fake.on_run.lock().unwrap() = Some(Arc::new(move |id| {
        assert!(id != AppId::Bareed || eventually(|| end.load(Ordering::SeqCst)));
    }));
    let (ui, _window) = new_test_suite_ui(680, 650);
    let snapshot = Arc::new(Mutex::new(UiSnapshot::new(engine.entries.clone())));
    let active_run = Arc::new(ActiveRun::new());
    spawn_install(
        ui.as_weak(),
        Arc::new(Mutex::new(engine)),
        Arc::clone(&snapshot),
        Arc::clone(&active_run),
        Lang::En,
        false,
    );
    let done = |snap: &UiSnapshot| {
        snap.entries
            .iter()
            .filter(|e| matches!(e.run_state, AppRunState::Done { .. }))
            .count()
    };
    // Not a scoped thread: a failure below must not wait for it.
    let shared = Arc::clone(&snapshot);
    let update = std::thread::spawn(move || {
        let way = wait_for_way(&shared, &SuiteCancel::new(), || ());
        (way, done(&shared.lock().unwrap()))
    });
    // It looks every tenth of a second: give it a few chances to go wrong.
    let still_waits = || {
        std::thread::sleep(Duration::from_millis(350));
        assert_ne!(snapshot.lock().unwrap().own_update, OwnUpdate::Opening);
        assert!(!update.is_finished());
    };
    assert!(eventually(|| {
        let snap = snapshot.lock().unwrap();
        snap.mode == SessionMode::PromptOpenApp && done(&snap) == 4
    }));
    still_waits();
    active_run.respond_prompt(OpenAppDecision::CloseAndContinue);
    // All questions are answered and only one setup is left.
    assert!(eventually(|| {
        let snap = snapshot.lock().unwrap();
        snap.mode == SessionMode::Running && done(&snap) == 5
    }));
    still_waits();
    release.store(true, Ordering::SeqCst);
    assert!(eventually(|| update.is_finished()));
    assert_eq!(update.join().unwrap(), (Ok(()), 6));
}

/// Cancels the batch when the app is looked at for the last time before its
/// setup starts, and waits until its row says so.
struct LateCancel {
    inner: FakeInspector,
    looks: Arc<AtomicUsize>,
    cancel: Arc<SuiteCancel>,
    updates: Arc<Mutex<Vec<(AppId, AppRunState, BatchProgress)>>>,
}

impl InstallInspector for LateCancel {
    fn inspect(&self, app: &AppSpec) -> InstalledState {
        // Once for the queue, once before and once after asking if it runs.
        if self.looks.fetch_add(1, Ordering::SeqCst) + 1 == 3 {
            self.cancel.request_cancel();
            assert!(eventually(|| {
                let updates = self.updates.lock().unwrap();
                updates.iter().any(|u| u.1 == AppRunState::Cancelled)
            }));
        }
        self.inner.inspect(app)
    }
    fn executable_path(&self, app: &AppSpec) -> Option<PathBuf> {
        self.inner.executable_path(app)
    }
}

#[test]
fn a_cancelled_row_never_says_that_it_installs() {
    let engine = engine(&[(AppId::Nosos, 1000)]);
    let mut watcher = Watcher::default();
    let looks = Arc::new(AtomicUsize::new(0));
    let cancel = Arc::new(SuiteCancel::new());
    let mut engine = SuiteEngine {
        entries: engine.entries,
        target: engine.target,
        source: engine.source,
        runner: engine.runner,
        inspector: LateCancel {
            inner: engine.inspector,
            looks: Arc::clone(&looks),
            cancel: Arc::clone(&cancel),
            updates: Arc::clone(&watcher.updates),
        },
        free_space: engine.free_space,
        log_file: engine.log_file,
        watermark_root: engine.watermark_root,
    };
    let summary = engine.run_batch_with_cancel(Lang::En, false, &cancel, &mut watcher);
    assert_eq!(looks.load(Ordering::SeqCst), 3);
    assert_eq!(summary.exit_code, SuiteExitCode::Cancelled as u8);
    assert!(engine.runner.fake.executed.lock().unwrap().is_empty());
    let updates = watcher.updates.lock().unwrap();
    assert!(updates.iter().all(|u| u.1 != AppRunState::Installing));
    assert_eq!(updates.last().unwrap().1, AppRunState::Cancelled);
}

#[test]
fn lines_of_several_installs_stay_whole_in_the_log() {
    let temp = tempfile::tempdir().unwrap();
    // The log refuses a path through a link, as the temp folder of macOS is.
    let log = temp.path().canonicalize().unwrap().join("setup.log");
    let detail = "x".repeat(300);
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                for _ in 0..50 {
                    crate::engine::log_suite_event(Some(&log), "INFO", "event", &detail);
                }
            });
        }
    });
    let text = fs::read_to_string(&log).unwrap();
    assert_eq!(text.lines().count(), 300);
    let end = format!(" [INFO] event: {detail}");
    assert!(text.lines().all(|line| {
        line.strip_suffix(&end)
            .is_some_and(|time| time.parse::<u64>().is_ok())
    }));
}

#[test]
fn an_app_too_big_for_the_disk_fails_alone() {
    let mut apps = six();
    apps[AppId::Bareed.index()].1 = 50_000;
    let mut engine = engine(&apps);
    engine.free_space = Box::new(|_| Some(20_000));
    let mut quiet = QuietObserver { allow_close: false };
    let summary = engine.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut quiet);
    assert_eq!(summary.exit_code, SuiteExitCode::PartialFailure as u8);
    assert_eq!(installed(&engine).len(), 5);
    assert!(!engine.source.started().contains(&AppId::Bareed));
    let entry = &engine.entries[AppId::Bareed.index()];
    assert!(matches!(
        entry.run_state,
        AppRunState::Failed(SuiteReason::NoSpace { .. })
    ));
    let (en, ar) = (
        entry.recovery_message(Lang::En).unwrap(),
        entry.recovery_message(Lang::Ar).unwrap(),
    );
    assert!(en.contains("free space"), "{en}");
    assert!(ar.contains("المساحة"), "{ar}");
}

#[test]
fn apps_that_do_not_fit_together_take_turns() {
    let mut engine = engine(&six());
    // Room for two at most, whether or not the unpacked copy is on this disk.
    engine.free_space = Box::new(|_| Some(2_500));
    let mut quiet = QuietObserver { allow_close: false };
    let summary = engine.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut quiet);
    assert_eq!(summary.exit_code, SuiteExitCode::Success as u8);
    assert!(engine.source.downloads.most() <= 2);
    assert!(engine.runner.installs.most() <= 2);
}

#[test]
fn unpacking_on_another_disk_waits_only_for_real_lack_of_room() {
    let need = |same_disk| Need {
        download: 1_000,
        same_disk,
    };
    let plan = SpacePlan::new([(0, need(false)), (1, need(false)), (2, need(true))]);
    let free = |bytes: u64| move || Some(bytes);
    // Alone it always goes ahead, and beside another one with room for both.
    assert!(plan.may_unpack(0, &[].into(), free(0)));
    assert!(plan.may_unpack(0, &[1].into(), free(6_000)));
    assert!(!plan.may_unpack(0, &[1].into(), free(5_999)));
    assert!(plan.may_unpack(0, &[1].into(), || None));
    // One on the disk of the downloads takes nothing from it.
    assert!(plan.may_unpack(0, &[2].into(), free(0)));
    assert!(plan.may_unpack(2, &[0, 1].into(), free(0)));
}

#[test]
fn a_download_the_server_turns_away_is_tried_again_after_the_others() {
    // The real error of a port nobody listens on.
    let port = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/setup.exe", port.local_addr().unwrap());
    drop(port);
    let mut spec = official_catalog().remove(0);
    spec.allowed_hosts = vec!["127.0.0.1".into()];
    let asset = ReleaseAsset {
        size: 10,
        sha256: "ab".repeat(32),
        url: Some(url),
        filename: None,
    };
    let tmp = tempfile::tempdir().unwrap();
    let online = OnlinePackageSource {
        allow_localhost_http: true,
        log_file: None,
    };
    let refused = online
        .fetch_installer(
            &spec,
            "1.0.0",
            "windows-x64",
            &asset,
            &tmp.path().join("stage"),
            &AtomicBool::new(false),
            &mut |_, _| {},
        )
        .unwrap_err();

    let mut engine = engine(&six());
    engine.source.fail(AppId::Bareed, [refused.clone()]);
    engine
        .source
        .fail(AppId::Nosos, [UpdateError::HttpStatus(429)]);
    engine.source.fail(
        AppId::Jadawel,
        [UpdateError::HttpStatus(429), UpdateError::HttpStatus(429)],
    );
    let mut watcher = Watcher::default();
    let summary = engine.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut watcher);
    assert_eq!(summary.exit_code, SuiteExitCode::PartialFailure as u8);
    let failed: Vec<AppId> = summary.failed.iter().map(|(id, _)| *id).collect();
    assert_eq!(failed, vec![AppId::Jadawel], "{refused:?}");
    let started = engine.source.started();
    assert_eq!(started.len(), 9);
    for id in [AppId::Bareed, AppId::Nosos, AppId::Jadawel] {
        assert!(started[6..].contains(&id));
    }
    let updates = watcher.updates.lock().unwrap();
    for pair in updates.windows(2) {
        assert!(pair[0].2.received <= pair[1].2.received);
    }
}

#[test]
fn the_window_says_what_is_happening_in_both_languages() {
    let mut entries: Vec<AppEntry> = official_catalog()
        .into_iter()
        .map(|s| AppEntry::new(s, true))
        .collect();
    let downloading = AppRunState::Downloading {
        received: 1,
        total: 4,
    };
    for entry in &mut entries {
        entry.run_state = downloading.clone();
    }
    assert_eq!(running_status(&entries, false), "Downloading 6 apps");
    assert_eq!(running_status(&entries, true), "جارٍ تنزيل 6 تطبيقات");
    assert_eq!(entry_progress(&entries[0], Lang::En).1, 0.25);

    for entry in &mut entries[2..] {
        entry.run_state = AppRunState::Ready;
    }
    assert_eq!(running_status(&entries, true), "جارٍ تنزيل تطبيقين");
    assert_eq!(
        format_entry_badge(&entries[3], Lang::En).0,
        "Ready to install"
    );
    assert_eq!(format_entry_badge(&entries[3], Lang::Ar).0, "جاهز للتثبيت");

    entries[2].run_state = AppRunState::Done {
        version: Version::new(1, 0, 0),
        was_update: false,
    };
    entries[1].run_state = AppRunState::Installing;
    let name = entries[1].spec.name_en.clone();
    assert_eq!(
        running_status(&entries, false),
        format!("Installing 2 of 6 — {name}")
    );

    // Several at once are named, or counted when they are more than two.
    entries[3].run_state = AppRunState::Installing;
    let (a, b) = (entries[1].spec.clone(), entries[3].spec.clone());
    assert_eq!(
        running_status(&entries, false),
        format!("Installing {} and {}", a.name_en, b.name_en)
    );
    assert_eq!(
        running_status(&entries, true),
        format!("جارٍ تثبيت {} و{}", a.name_ar, b.name_ar)
    );
    entries[4].run_state = AppRunState::Installing;
    assert_eq!(running_status(&entries, false), "Installing 3 apps");
    assert_eq!(running_status(&entries, true), "جارٍ تثبيت 3 تطبيقات");
}

#[test]
fn a_disk_with_room_for_one_app_installs_them_all_in_turn() {
    // Each fits by itself only when the unpacked size is not held against it.
    let mut engine = engine(&six());
    engine.free_space = Box::new(|_| Some(1_000));
    let mut quiet = QuietObserver { allow_close: false };
    let summary = engine.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut quiet);
    assert_eq!(summary.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(engine.source.downloads.most(), 1);
    assert_eq!(engine.runner.installs.most(), 1);

    let mut engine = self::engine(&six());
    engine.free_space = Box::new(|_| Some(999));
    let summary = engine.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut quiet);
    assert_eq!(summary.failed.len(), 6);
    assert!(engine.source.started().is_empty());
}

#[test]
fn the_no_space_message_names_the_disk() {
    let disk = platform::disk_name(&std::env::temp_dir());
    #[cfg(windows)]
    assert!(disk.len() == 1 && disk.chars().all(|c| c.is_ascii_uppercase()));
    #[cfg(unix)]
    assert!(Path::new(&disk).is_dir());
    let reason = |disk: &str| SuiteReason::NoSpace {
        needed: 1024 * 1024,
        disk: disk.into(),
    };
    assert!(reason("D").localize(Lang::En).contains("on drive D."));
    assert!(reason("/").localize(Lang::En).contains("on the disk at /."));
    assert!(reason("D").localize(Lang::Ar).contains("القرص \u{200e}D."));
}

#[test]
fn closing_waits_for_private_folders_to_be_cleared() {
    let temp = tempfile::tempdir().unwrap();
    let stage = crate::engine::PrivateStagingDir::create_in(temp.path()).unwrap();
    assert!(!crate::engine::wait_for_stages(Duration::from_millis(20)));
    let path = stage.path().to_owned();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        drop(stage);
    });
    // Other tests have folders of their own, so only this one is certain.
    assert!(eventually(|| {
        let all_clear = crate::engine::wait_for_stages(Duration::from_millis(20));
        assert!(!(all_clear && path.exists()));
        !path.exists()
    }));
}

/// One rule for who may start, in a made-up disk.
trait Rule {
    fn admit(&mut self, free: u64) -> Option<(usize, bool)>;
    fn wrote(&mut self, idx: usize, bytes: u64);
    fn finished(&mut self, idx: usize);
    fn is_done(&self) -> bool;
}

impl Rule for SpacePlan {
    fn admit(&mut self, free: u64) -> Option<(usize, bool)> {
        self.admit(free)
    }
    fn wrote(&mut self, idx: usize, bytes: u64) {
        self.wrote(idx, bytes);
    }
    fn finished(&mut self, idx: usize) {
        self.finished(idx);
    }
    fn is_done(&self) -> bool {
        self.is_done()
    }
}

/// The rule of 0.9.12: twice the download, and anyone who fits may start.
struct Before {
    downloads: Vec<u64>,
    waiting: Vec<usize>,
    written: HashMap<usize, u64>,
}

impl Rule for Before {
    fn admit(&mut self, free: u64) -> Option<(usize, bool)> {
        let promised: u64 = self
            .written
            .iter()
            .map(|(i, written)| 2 * self.downloads[*i] - written)
            .sum();
        let fits = |idx: &usize| 2 * self.downloads[*idx] + promised <= free;
        let at = self
            .waiting
            .iter()
            .position(|idx| fits(idx) || self.written.is_empty())?;
        let start = fits(&self.waiting[at]);
        let idx = self.waiting.remove(at);
        if start {
            self.written.insert(idx, 0);
        }
        Some((idx, start))
    }
    fn wrote(&mut self, idx: usize, bytes: u64) {
        self.written.insert(idx, bytes);
    }
    fn finished(&mut self, idx: usize) {
        self.written.remove(&idx);
    }
    fn is_done(&self) -> bool {
        self.waiting.is_empty() && self.written.is_empty()
    }
}

/// Runs a batch step by step and counts the apps that end up installed.
/// Downloads run side by side, `at_once` setups too, and each app unpacks to
/// `unpacked` tenths of its download.
fn installed_on_disk(
    mut rule: impl Rule,
    at_once: usize,
    downloads: &[u64],
    unpacked: u64,
    mut free: u64,
    (download_step, install_step): (u64, u64),
) -> usize {
    let mut got = vec![0u64; downloads.len()];
    let mut active: Vec<usize> = Vec::new();
    let mut ready: VecDeque<usize> = VecDeque::new();
    let mut setups: Vec<(usize, u64)> = Vec::new();
    let mut installed = 0;
    while !rule.is_done() {
        while setups.len() < at_once
            && let Some(idx) = ready.pop_front()
        {
            setups.push((idx, 0));
        }
        while let Some((idx, start)) = rule.admit(free) {
            if start {
                active.push(idx);
            }
        }
        active.retain(|&idx| {
            let step = download_step.min(downloads[idx] - got[idx]);
            if step > free {
                free += got[idx];
                rule.finished(idx);
                return false;
            }
            free -= step;
            got[idx] += step;
            rule.wrote(idx, got[idx]);
            if got[idx] == downloads[idx] {
                ready.push_back(idx);
            }
            got[idx] < downloads[idx]
        });
        setups.retain_mut(|(idx, out)| {
            let total = downloads[*idx] * unpacked / 10;
            let step = install_step.min(total - *out);
            if step > free {
                free += *out + downloads[*idx];
                rule.finished(*idx);
                return false;
            }
            free -= step;
            *out += step;
            if *out < total {
                return true;
            }
            free += downloads[*idx];
            rule.finished(*idx);
            installed += 1;
            false
        });
    }
    installed
}

/// As many setups at once as there are apps. 0.9.12 ran them one by one.
const ALL: usize = usize::MAX;

fn plan(downloads: &[u64]) -> SpacePlan {
    SpacePlan::new(downloads.iter().enumerate().map(|(idx, &download)| {
        let need = Need {
            download,
            same_disk: true,
        };
        (idx, need)
    }))
}

fn before(downloads: &[u64]) -> Before {
    Before {
        downloads: downloads.to_vec(),
        waiting: (0..downloads.len()).collect(),
        written: HashMap::new(),
    }
}

#[test]
fn a_large_app_is_not_robbed_of_its_room_by_smaller_ones() {
    let downloads = [1_000, 10_000, 5_000];
    for free in (26_000..=30_000).step_by(250) {
        for steps in [(100, 100), (500, 100), (100, 500)] {
            assert_eq!(
                installed_on_disk(before(&downloads), 1, &downloads, 13, free, steps),
                3
            );
            assert_eq!(
                installed_on_disk(plan(&downloads), ALL, &downloads, 13, free, steps),
                3,
                "{free} free, {steps:?}"
            );
        }
    }
    // The large app comes second and is let in before the one after it.
    let mut plan = plan(&downloads);
    assert_eq!(plan.admit(28_000), Some((0, true)));
    assert_eq!(plan.admit(28_000), None);
    plan.finished(0);
    assert_eq!(plan.admit(26_700), Some((1, true)));
    assert_eq!(plan.admit(26_700), None);
}

#[test]
fn every_batch_that_0_9_12_could_install_still_installs() {
    let sets: [&[u64]; 4] = [
        &[10, 100, 50],
        &[10, 50, 50, 100],
        &[20, 30, 120, 40],
        &[57, 35, 39, 38, 37, 38],
    ];
    let (mut compared, mut turned) = (0, 0);
    for set in sets {
        // Every app first, in both directions.
        let mut orders: Vec<Vec<u64>> = Vec::new();
        for turn in 0..set.len() {
            let mut order = set.to_vec();
            order.rotate_left(turn);
            orders.push(order.clone());
            order.reverse();
            orders.push(order);
        }
        for order in orders {
            for unpacked in [13, 21, 30] {
                for free in (0..set.iter().sum::<u64>() * 5).step_by(7) {
                    for steps in [(5, 10), (20, 5)] {
                        let old =
                            installed_on_disk(before(&order), 1, &order, unpacked, free, steps);
                        let new =
                            installed_on_disk(plan(&order), ALL, &order, unpacked, free, steps);
                        if old == order.len() {
                            compared += 1;
                            assert_eq!(new, old, "{order:?} x{unpacked} {free} {steps:?}");
                        } else if new == order.len() {
                            turned += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(compared > 1_000 && turned > 0, "{compared} {turned}");
}

#[test]
fn a_setup_that_has_not_started_is_cancelled_at_once() {
    let cancel = SuiteCancel::new();
    let gate = cancel.begin_app_gate(3);
    assert!(cancel.running_installers().is_empty());
    cancel.request_cancel();
    assert!(cancel.running_installers().is_empty() && !gate.begin_commit());
    // One that comes after the cancel has no chance either.
    assert!(!cancel.begin_app_gate(4).begin_commit());

    // Each app has a gate of its own: those that started finish.
    let cancel = SuiteCancel::new();
    let gates = [0, 1, 2].map(|idx| cancel.begin_app_gate(idx));
    assert!(gates[0].begin_commit() && gates[2].begin_commit());
    cancel.request_cancel();
    assert!(!gates[1].begin_commit());
    assert_eq!(cancel.running_installers(), [0, 2].into());
    cancel.clear_app_gate(0);
    assert_eq!(cancel.running_installers(), [2].into());
}
