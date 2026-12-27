// SPDX-License-Identifier: MPL-2.0
//! One controller per app process (one window per process in suite editors). Keep the returned `Rc` until that
//! window closes. Use weak references from callbacks and from the host back
//! to the window. All host methods run on the thread driving [UpdateController::poll].
//!
//! Bind Check, Install and Dismiss to [UpdateController::check],
//! [UpdateController::install] and [UpdateController::dismiss]. Call
//! [UpdateController::refresh] after a language change. With the Slint
//! feature, keep the timer returned by `controller.start_slint()`. Other
//! event loops should poll every 150 ms. No UI object crosses threads.
//! Restore documents via [super::reopen::startup] before opening the window.

use super::{
    Gate, Lang, Recheck, StagedUpdate, StatusState, TransferCause, TransferError, UpdateConfig,
    UpdateError, Updater, awake, clock, net, owned_tree,
    peers::{self, Handoff, Progress, Request, Stopped},
    random_sample, recover_interrupted_install,
    status::log_event,
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

/// Same variants as the app-generated Slint enum in `ui/update.slint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdatePhase {
    Idle,
    Checking,
    Downloading,
    Latest,
    Available,
    Paused,
    Blocked,
    Waiting,
    Closing,
    RelaunchFailed,
    Failed,
}

impl From<&StatusState> for UpdatePhase {
    fn from(status: &StatusState) -> Self {
        match status {
            StatusState::Idle => Self::Idle,
            StatusState::Checking => Self::Checking,
            StatusState::Downloading => Self::Downloading,
            StatusState::Latest => Self::Latest,
            StatusState::Available(_) => Self::Available,
            StatusState::Paused => Self::Paused,
            StatusState::Blocked => Self::Blocked,
            StatusState::Waiting(_) => Self::Waiting,
            StatusState::Closing => Self::Closing,
            StatusState::RelaunchFailed => Self::RelaunchFailed,
            StatusState::Failed(_) => Self::Failed,
        }
    }
}

/// Pass phase, message and busy to SettingsWindow and UpdateBanner.
/// The banner also consumes version. Disable editing while installing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateView {
    pub phase: UpdatePhase,
    pub message: String,
    pub version: String,
    pub busy: bool,
    pub installing: bool,
    pub can_cancel: bool,
}

/// Automatic transfers may be paused by the application. A manual check
/// permits metered downloads. Offline checks use the scheduler's backoff.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Connection {
    Online,
    Metered,
    Offline,
}

/// Platform uses Windows setup or a Unix archive containing this relative
/// executable. Supervised uses the executable setup protocol on every OS.
#[derive(Clone, Debug)]
pub enum InstallMode {
    Platform(PathBuf),
    Supervised,
}

/// UI-thread adapter. A host may retain the answer across asynchronous
/// save dialogs, print jobs, draft flushes and outbox drains.
pub trait UpdateHost: 'static {
    fn language(&self) -> Lang;
    fn render(&self, view: UpdateView);
    fn connection(&self) -> Connection {
        Connection::Online
    }
    fn dark(&self) -> bool {
        false
    }
    /// Refuse (or drop) the answer if work cannot safely stop. Otherwise
    /// freeze edits, release locks, then call answer.ready with the saved
    /// document and view, or None. Also called on the initiating window.
    fn prepare(&self, answer: peers::Answer);
    /// Dismiss any pending prompt, reacquire locks and resume editing.
    fn release(&self) {}
    /// Close without further prompts, including after an accepted handoff.
    fn exit(&self);
}

type CheckResult = Result<Option<StagedUpdate>, TransferError>;

/// Blocking check runner for worker threads. Setting asked promotes an
/// existing download. Cancellation preserves resumable partial bytes.
/// Only fixed diagnostic categories reach the controller's log.
pub fn run_check(
    config: &UpdateConfig,
    asked: &AtomicBool,
    cancelled: &AtomicBool,
    downloading: impl FnOnce(),
) -> CheckResult {
    check_on(config, asked, cancelled, Connection::Online, downloading)
}

fn check_on(
    config: &UpdateConfig,
    asked: &AtomicBool,
    cancelled: &AtomicBool,
    connection: Connection,
    downloading: impl FnOnce(),
) -> CheckResult {
    let mut config = config.clone();
    let log = config.log_file.take();
    let updater = Updater::new(config);
    log_event(log.as_deref(), "INFO", "check", "started");
    let result = (|| {
        if cancelled.load(Ordering::Acquire) {
            return Err(TransferError::stalled(UpdateError::Cancelled));
        }
        updater.cleanup_stale();
        let Some(update) = updater.check_for_update_internal(Some(cancelled))? else {
            return Ok(None);
        };
        if connection == Connection::Metered && !asked.load(Ordering::Acquire) {
            return Err(TransferError::paused());
        }
        downloading();
        updater
            .download_update_with_cancel(&update, asked, cancelled)
            .map(Some)
    })();
    let outcome = match &result {
        Ok(Some(_)) => "staged",
        Ok(None) => "latest",
        Err(e) => match e.error {
            UpdateError::Cancelled => "cancelled",
            UpdateError::ChecksumMismatch => "checksum rejected",
            UpdateError::InvalidSignature | UpdateError::MalformedSignature => "signature rejected",
            _ => match e.cause {
                TransferCause::Offline => "offline",
                TransferCause::Stalled => "stalled",
                TransferCause::Paused => "paused",
                TransferCause::Settled => "failed",
            },
        },
    };
    log_event(log.as_deref(), "INFO", "check", outcome);
    result
}

enum Event {
    Downloading,
    Checked(CheckResult),
    Progress(Progress),
    Installed(Box<Result<Handoff<()>, Stopped>>),
}

// A fresh channel per operation prevents queued results from a dismissed
// check being delivered to a later check.
struct Job {
    events: mpsc::Receiver<Event>,
    cancel: Arc<AtomicBool>,
    asked: Arc<AtomicBool>,
    downloading: bool,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct State {
    schedule: Recheck,
    status: StatusState,
    staged: Option<StagedUpdate>,
    job: Option<Job>,
    progress: Option<Progress>,
    stopped: Option<Stopped>,
    frozen: bool,
    replaced: bool,
    closed: bool,
}

impl State {
    fn installing(&self) -> bool {
        self.frozen || self.progress.is_some()
    }
    fn blocked(&self) -> bool {
        self.closed || self.replaced || self.installing()
    }
    fn finish(&mut self, result: CheckResult, manual: bool, now: Duration) {
        let cause = result
            .as_ref()
            .err()
            .map_or(TransferCause::Settled, |e| e.cause);
        self.schedule.plan(now, cause, random_sample());
        match result {
            Ok(Some(staged)) => {
                self.status = StatusState::Available(staged.version.clone());
                self.staged = Some(staged);
                self.stopped = None;
            }
            Ok(None) if manual => self.status = StatusState::Latest,
            Ok(None) if self.status == StatusState::Paused => self.status = StatusState::Idle,
            Err(e) if e.cause == TransferCause::Paused => {
                self.stopped = None;
                self.status = StatusState::Paused;
            }
            Err(e) if manual => {
                self.status = StatusState::Failed(String::new());
                self.stopped = Some(Stopped::Failed(e.error));
            }
            _ => {}
        }
    }
}

/// UI-thread owner of scheduling, cancellation, peer registration and handoff.
pub struct UpdateController {
    host: Box<dyn UpdateHost>,
    config: UpdateConfig,
    installed: bool,
    mode: InstallMode,
    state: RefCell<State>,
    window: peers::Window,
    polling: Cell<bool>,
}

impl UpdateController {
    /// Recover an interrupted swap and register this window. Set installed
    /// only for a managed copy. Other copies can still check manually.
    pub fn new(
        config: UpdateConfig,
        installed: bool,
        mode: InstallMode,
        host: impl UpdateHost,
    ) -> Result<Rc<Self>, UpdateError> {
        if let InstallMode::Platform(exe) = &mode
            && (exe.as_os_str().is_empty()
                || exe
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_))))
        {
            return Err(UpdateError::UnsafePath(
                "expected relative executable".into(),
            ));
        }
        if recover_interrupted_install(&config.install_dir, &config.app_name)? {
            log_event(config.log_file.as_deref(), "INFO", "install", "recovered");
        }
        let controller = Rc::new_cyclic(|weak: &std::rc::Weak<Self>| {
            let weak = weak.clone();
            let mut private = config.clone();
            private.log_file = None;
            let window = peers::Window::register(&private, move |request| {
                if let Some(controller) = weak.upgrade() {
                    controller.request(request);
                }
            });
            Self {
                host: Box::new(host),
                config,
                installed,
                mode,
                state: RefCell::default(),
                window,
                polling: Cell::new(false),
            }
        });
        controller.refresh();
        Ok(controller)
    }

    /// Keep the returned timer alive alongside the controller.
    #[cfg(feature = "slint")]
    pub fn start_slint(self: &Rc<Self>) -> slint::Timer {
        let weak = Rc::downgrade(self);
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(150),
            move || {
                if let Some(controller) = weak.upgrade() {
                    controller.poll();
                }
            },
        );
        timer
    }

    fn request(&self, request: Request) {
        if self.state.borrow().closed {
            return;
        }
        match request {
            Request::Prepare(answer) => {
                let mut s = self.state.borrow_mut();
                s.frozen = true;
                if s.progress.is_none() && s.job.take().is_some() {
                    s.status = StatusState::Idle;
                    s.schedule
                        .plan(clock(), TransferCause::Settled, random_sample());
                }
                drop(s);
                self.refresh();
                self.host.prepare(answer);
            }
            Request::Release => {
                self.state.borrow_mut().frozen = false;
                self.host.release();
                self.refresh();
            }
            Request::Close => self.close(),
        }
    }

    fn close(&self) {
        let mut s = self.state.borrow_mut();
        s.closed = true;
        s.job = None;
        drop(s);
        self.host.exit();
    }

    /// Reformat the current state, including peer progress, in the host language.
    pub fn view(&self) -> UpdateView {
        let lang = self.host.language();
        let s = self.state.borrow();
        let (phase, message) = if let Some(step) = s.progress {
            (
                if step == Progress::Installing {
                    UpdatePhase::Closing
                } else {
                    UpdatePhase::Waiting
                },
                step.message(&self.config, lang),
            )
        } else if s.frozen {
            (
                UpdatePhase::Closing,
                self.config.format_status(&StatusState::Closing, lang),
            )
        } else if s.replaced && s.status != StatusState::Idle {
            (
                UpdatePhase::RelaunchFailed,
                match lang {
                    Lang::En => "Update installed. Close and reopen the app to use it.",
                    Lang::Ar => "تم تثبيت التحديث. أغلق التطبيق وافتحه من جديد لاستخدامه.",
                }
                .into(),
            )
        } else {
            let message = match &s.stopped {
                Some(reason) => reason.message(&self.config, lang),
                None => self.config.format_status(&s.status, lang),
            };
            (UpdatePhase::from(&s.status), message)
        };
        let manual = s
            .job
            .as_ref()
            .is_some_and(|j| j.asked.load(Ordering::Acquire));
        UpdateView {
            phase,
            message,
            version: s
                .staged
                .as_ref()
                .map_or_else(String::new, |a| a.version.clone()),
            busy: manual || s.blocked(),
            installing: s.installing(),
            can_cancel: s.job.is_some() && s.progress != Some(Progress::Installing),
        }
    }

    pub fn refresh(&self) {
        self.host.render(self.view());
    }

    /// Reveal a dismissed staged update, promote a quiet check or start one.
    pub fn check(&self) {
        let mut s = self.state.borrow_mut();
        if s.blocked() {
            return;
        }
        s.stopped = None;
        if let Some(staged) = &s.staged {
            s.status = StatusState::Available(staged.version.clone());
        } else {
            s.schedule.record_manual(clock());
            if let Some(job) = &s.job {
                job.asked.store(true, Ordering::Release);
                s.status = if job.downloading {
                    StatusState::Downloading
                } else {
                    StatusState::Checking
                };
            } else {
                drop(s);
                self.start_check(true);
                return;
            }
        }
        drop(s);
        self.refresh();
    }

    fn start_check(&self, manual: bool) {
        let connection = self.host.connection();
        let mut s = self.state.borrow_mut();
        if manual {
            s.status = StatusState::Checking;
        }
        if connection == Connection::Offline {
            s.finish(
                Err(TransferError::offline(UpdateError::Network(String::new()))),
                manual,
                clock(),
            );
        } else {
            let config = self.config.clone();
            s.job = Some(spawn(manual, move |tx, asked, cancel| {
                let result = check_on(&config, &asked, &cancel, connection, || {
                    let _ = tx.send(Event::Downloading);
                });
                let _ = tx.send(Event::Checked(result));
            }));
        }
        drop(s);
        self.refresh();
    }

    /// Cancel a transfer or an install still waiting for windows. Retain
    /// verified assets so Check can reveal them without downloading again.
    pub fn dismiss(&self) {
        let mut s = self.state.borrow_mut();
        if s.installing() {
            if s.progress != Some(Progress::Installing)
                && let Some(job) = &s.job
            {
                job.cancel.store(true, Ordering::Release);
            }
            return;
        }
        if s.job.take().is_some() {
            s.schedule
                .plan(clock(), TransferCause::Settled, random_sample());
        }
        s.stopped = None;
        s.status = StatusState::Idle;
        drop(s);
        self.refresh();
    }

    /// Ask every participating window to prepare, including this one.
    pub fn install(&self) {
        let lang = self.host.language();
        let dark = self.host.dark();
        let mut s = self.state.borrow_mut();
        if s.blocked() || s.job.is_some() {
            return;
        }
        let Some(staged) = s.staged.clone() else {
            return;
        };
        let initiator = self.window.initiator();
        let mode = self.mode.clone();
        let mut config = self.config.clone();
        let log = config.log_file.take();
        s.progress = Some(Progress::Asking);
        s.stopped = None;
        s.job = Some(spawn(false, move |tx, _, cancel| {
            log_event(log.as_deref(), "INFO", "install", "requested");
            let mut progress = |step| {
                let _ = tx.send(Event::Progress(step));
            };
            let guard = || {
                let root = owned_tree::normalize_root_path(&config.install_dir);
                match std::fs::symlink_metadata(root) {
                    Ok(meta) if meta.is_dir() && !owned_tree::is_symlink_or_reparse(&meta) => {
                        Ok(())
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    _ => Err(UpdateError::UnsafePath(
                        "invalid installation folder".into(),
                    )),
                }
            };
            let preflight = || -> Result<(), UpdateError> {
                guard()?;
                let mut file = std::fs::File::open(&staged.path)?;
                net::verify_file_sha256(&mut file, staged.asset.size, &staged.asset.sha256)
            };
            let outcome = match mode {
                InstallMode::Platform(exe) => {
                    initiator.install(&staged, lang, &exe, &cancel, &mut progress, guard)
                }
                InstallMode::Supervised => preflight().map_err(Stopped::from).and_then(|()| {
                    initiator.update(
                        &staged.version,
                        &cancel,
                        &mut progress,
                        || {
                            guard()?;
                            Updater::new(config.clone())
                                .handoff_supervised_update(&staged, lang, dark)
                                .map(|_| ())
                        },
                        |()| Ok(()),
                    )
                }),
            };
            log_event(
                log.as_deref(),
                "INFO",
                "install",
                if outcome.is_ok() {
                    "started"
                } else {
                    "stopped"
                },
            );
            let _ = tx.send(Event::Installed(Box::new(outcome)));
        }));
        drop(s);
        self.refresh();
    }

    /// Drain worker messages and peer requests, then check the sleep-aware
    /// scheduler. The first poll starts a quiet check for managed installs.
    pub fn poll(&self) {
        if self.state.borrow().closed || self.polling.replace(true) {
            return;
        }
        self.window.poll();
        while self.receive() {}
        let mut s = self.state.borrow_mut();
        let now = clock();
        let due = s.schedule.due(now, awake()) || s.schedule.next_check().is_none();
        let gate = Gate {
            installed: self.installed,
            staged: s.staged.is_some(),
            busy: s.job.is_some(),
            blocked: s.blocked(),
        };
        if due && s.schedule.allow_background(now, gate).is_ok() {
            drop(s);
            self.start_check(false);
        }
        self.polling.set(false);
    }

    fn receive(&self) -> bool {
        let mut s = self.state.borrow_mut();
        let installing = s.progress.is_some();
        let Some(job) = s.job.as_mut() else {
            return false;
        };
        let manual = job.asked.load(Ordering::Acquire);
        let event = match job.events.try_recv() {
            Ok(event) => event,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                let error = UpdateError::Io("update worker stopped".into());
                if installing {
                    Event::Installed(Box::new(Err(Stopped::Failed(error))))
                } else {
                    Event::Checked(Err(TransferError::stalled(error)))
                }
            }
        };
        match event {
            Event::Downloading => {
                job.downloading = true;
                if manual {
                    s.status = StatusState::Downloading;
                }
            }
            Event::Checked(result) => {
                s.job = None;
                // A promotion may race with a queued background pause.
                if manual
                    && result
                        .as_ref()
                        .is_err_and(|e| e.cause == TransferCause::Paused)
                {
                    drop(s);
                    self.start_check(true);
                    return true;
                }
                s.finish(result, manual, clock());
            }
            Event::Progress(step) => s.progress = Some(step),
            Event::Installed(result) => {
                s.job = None;
                s.progress = None;
                match *result {
                    Ok(handoff) => {
                        drop(s);
                        handoff.accepted();
                        self.close();
                        return false;
                    }
                    Err(reason) => {
                        s.replaced = cfg!(unix)
                            && matches!(self.mode, InstallMode::Platform(_))
                            && matches!(reason, Stopped::Failed(UpdateError::LaunchFailed(_)));
                        if s.replaced {
                            s.staged = None;
                            s.status = StatusState::RelaunchFailed;
                        } else {
                            if matches!(
                                reason,
                                Stopped::Failed(
                                    UpdateError::ChecksumMismatch
                                        | UpdateError::AuthenticodeFailed(_)
                                        | UpdateError::Io(_)
                                )
                            ) {
                                s.staged = None;
                            }
                            s.status = if matches!(reason, Stopped::Failed(_)) {
                                StatusState::Failed(String::new())
                            } else {
                                StatusState::Blocked
                            };
                            s.stopped = Some(reason);
                        }
                    }
                }
            }
        }
        drop(s);
        self.refresh();
        true
    }
}

// If spawning fails or the worker panics, the disconnected channel follows
// the same UI recovery path as a failed transfer or install.
fn spawn(
    manual: bool,
    work: impl FnOnce(mpsc::Sender<Event>, Arc<AtomicBool>, Arc<AtomicBool>) + Send + 'static,
) -> Job {
    let (tx, events) = mpsc::channel();
    let job = Job {
        events,
        cancel: Arc::default(),
        asked: Arc::new(AtomicBool::new(manual)),
        downloading: false,
    };
    let (asked, cancel) = (job.asked.clone(), job.cancel.clone());
    let _ = std::thread::Builder::new()
        .name("update".into())
        .spawn(move || work(tx, asked, cancel));
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Offline;
    impl UpdateHost for Offline {
        fn language(&self) -> Lang {
            Lang::En
        }
        fn render(&self, _: UpdateView) {}
        fn connection(&self) -> Connection {
            Connection::Offline
        }
        fn prepare(&self, answer: peers::Answer) {
            answer.refuse();
        }
        fn exit(&self) {
            panic!("unexpected exit")
        }
    }

    fn controller(root: &std::path::Path) -> Rc<UpdateController> {
        let config = UpdateConfig::with_dirs(
            "App",
            "App",
            "1.0.0",
            "https://example.org",
            [0; 32],
            root.join("install"),
            root.join("stage"),
        );
        UpdateController::new(config, true, InstallMode::Supervised, Offline).unwrap()
    }

    #[test]
    fn quiet_offline_retries_back_off_and_manual_failure_is_visible() {
        let temp = tempfile::tempdir().unwrap();
        let controller = controller(temp.path());
        controller.poll();
        assert_eq!(controller.view().phase, UpdatePhase::Idle);
        controller.poll();
        assert_eq!(controller.state.borrow().schedule.consecutive_failures(), 1);
        controller.check();
        let state = controller.state.borrow();
        assert_eq!(state.schedule.consecutive_failures(), 2);
        assert!(state.schedule.next_check().unwrap() >= Duration::from_secs(120));
        assert_eq!(controller.view().phase, UpdatePhase::Failed);
        assert!(!controller.view().busy);
    }

    #[test]
    fn manual_promotion_and_dismiss_invalidate_a_queued_completion() {
        let temp = tempfile::tempdir().unwrap();
        let controller = controller(temp.path());
        let (tx, events) = mpsc::channel();
        let asked = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        controller.state.borrow_mut().job = Some(Job {
            events,
            asked: asked.clone(),
            cancel: cancel.clone(),
            downloading: false,
        });
        tx.send(Event::Downloading).unwrap();
        controller.poll();
        assert_eq!(controller.view().phase, UpdatePhase::Idle);
        controller.check();
        assert!(asked.load(Ordering::Acquire));
        assert_eq!(controller.view().phase, UpdatePhase::Downloading);
        tx.send(Event::Checked(Ok(None))).unwrap();
        controller.dismiss();
        controller.poll();
        assert!(cancel.load(Ordering::Acquire));
        assert_eq!(controller.view().phase, UpdatePhase::Idle);
        assert!(!controller.view().busy);
        assert!(controller.state.borrow().schedule.next_check().is_some());
    }

    #[test]
    fn install_wait_can_be_cancelled_until_commit() {
        let temp = tempfile::tempdir().unwrap();
        let controller = controller(temp.path());
        let (tx, events) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        controller.state.borrow_mut().job = Some(Job {
            events,
            asked: Arc::default(),
            cancel: cancel.clone(),
            downloading: false,
        });
        tx.send(Event::Progress(Progress::CloseOthers)).unwrap();
        controller.poll();
        let waiting = controller.view();
        assert_eq!(waiting.phase, UpdatePhase::Waiting);
        assert!(waiting.installing && waiting.busy && waiting.can_cancel);
        tx.send(Event::Progress(Progress::Installing)).unwrap();
        controller.poll();
        controller.dismiss();
        assert!(!cancel.load(Ordering::Acquire));
        assert_eq!(controller.view().phase, UpdatePhase::Closing);
        assert!(!controller.view().can_cancel);
        tx.send(Event::Installed(Box::new(Err(Stopped::Refused))))
            .unwrap();
        controller.poll();
        assert_eq!(controller.view().phase, UpdatePhase::Blocked);
        assert!(!controller.view().installing);
    }
}
