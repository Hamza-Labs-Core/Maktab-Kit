// SPDX-License-Identifier: MPL-2.0
//! Update an app while several of its windows, each its own process, are open.
//!
//! Every window registers a [`Window`]. The one that updates asks the others
//! through private files in `<staging_dir>/windows`:
//!
//! - `live-<pid>-<random>`: a registered window, locked while it runs.
//! - `update.lock`: held by the updating window. When its process ends, for
//!   any reason, the request below stops counting.
//! - `update.json`: the request. `<round>-<window>.ack|yes|no|hand` answer it
//!   (`hand`: the window cannot save its record, so the user closes it) and
//!   `<round>.commit` tells the windows that agreed to close.
//! - `<round>-<window>.left`: made once, by the window when it leaves or by the
//!   updating window when it calls the update off. Whoever makes it decides, so
//!   the two can never disagree about who has the document.
//! - `<round>.off`: the request is withdrawn but could not be deleted.
//!
//! Nothing closes until every window has agreed, and the updating window
//! leaves last: it starts setup, or replaces its own process, only when the
//! others are gone. A running copy that never registered comes from a version
//! without this protocol. The user is asked to close it and the update goes on
//! by itself afterwards.
use super::{
    StagedUpdate, UpdateConfig, UpdateError, Updater,
    handoff::normalized_starts_with,
    reopen::{self, Origin, Pending},
    status::Lang,
};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fs::{self, TryLockError},
    io,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const PROTOCOL: u32 = 1;
const REQUEST: &str = "update.json";
const LOCK: &str = "update.lock";
const LIVE: &str = "live-";
const LEFT: &str = ".left";
const PAUSE: Duration = Duration::from_millis(60);
/// How long to try to save a record before the user has to close the window.
const SAVE: Duration = Duration::from_secs(5);

/// A saved document and the app's own description of the view.
pub type Document = (PathBuf, String);

/// What the updater needs from a window. Called on the thread that polls it.
/// Every `Prepare` is followed by exactly one `Release` or `Close`, except in
/// the updating window, which ends itself after a successful update.
pub enum Request {
    /// An update wants to close this window. Ask the user to save if needed,
    /// then answer. After answering yes, accept no edits until `Release`.
    Prepare(Answer),
    /// This window stays open. Dismiss the save question and allow edits.
    Release,
    /// Every window agreed. Exit now, without asking anything.
    Close,
}

enum Reply {
    Ready(Option<Document>),
    No,
}

/// The answer to [`Request::Prepare`]. It may be kept while the user decides.
/// Dropping it unanswered refuses.
pub struct Answer(Option<Rc<RefCell<Option<Reply>>>>);

impl Answer {
    /// Everything is saved. The document comes back after the update; pass
    /// `None` for a window without one.
    pub fn ready(mut self, document: Option<Document>) {
        self.give(Reply::Ready(document));
    }
    /// The user cancelled.
    pub fn refuse(self) {}
    fn give(&mut self, reply: Reply) {
        if let Some(slot) = self.0.take() {
            *slot.borrow_mut() = Some(reply);
        }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        self.give(Reply::No);
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Ask {
    protocol: u32,
    app: String,
    install: PathBuf,
    pid: u32,
    round: String,
    version: String,
    session: u64,
}

// ---------------------------------------------------------------------------
// A registered window
// ---------------------------------------------------------------------------

struct Live {
    path: PathBuf,
    // Holds the lock that proves this window is running.
    _file: fs::File,
}

impl Live {
    fn new(dir: &Path) -> io::Result<Self> {
        reopen::directory(dir, true)?;
        let id = random()?;
        // Lock it under a name nobody looks for, then make it visible.
        let hidden = dir.join(format!("new-{id}"));
        let file = fs::File::options()
            .write(true)
            .create_new(true)
            .open(&hidden)?;
        let path = dir.join(format!("{LIVE}{}-{id}", std::process::id()));
        if let Err(e) = file
            .try_lock()
            .map_err(io::Error::from)
            .and_then(|()| fs::rename(&hidden, &path))
        {
            let _ = fs::remove_file(&hidden);
            return Err(e);
        }
        Ok(Self { path, _file: file })
    }
    fn name(&self) -> String {
        self.path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct Joined {
    ask: Ask,
    slot: Rc<RefCell<Option<Reply>>>,
    /// The user agreed at this time. The document is not saved yet.
    saving: Option<(Option<Document>, Instant)>,
    record: Option<Pending>,
    agreed: bool,
}

/// A record of this window that should be gone, because the window stayed open.
type Stale = Arc<Mutex<Option<Pending>>>;

/// Delete the record of a window that stays open, now or at a later poll.
fn cancel(stale: &Stale, record: Option<Pending>) {
    let mut stale = stale.lock().unwrap_or_else(|e| e.into_inner());
    // A window has one record, so the later guard is for the same file.
    let earlier = stale.take();
    let record = match (record, earlier) {
        (Some(record), earlier) => {
            if let Some(earlier) = earlier {
                earlier.accepted();
            }
            Some(record)
        }
        (None, earlier) => earlier,
    };
    *stale = record.and_then(Pending::cancel);
}

/// A new record took the place of the stale one.
fn replaced(stale: &Stale) {
    if let Some(old) = stale.lock().unwrap_or_else(|e| e.into_inner()).take() {
        old.accepted();
    }
}

/// Where the updating window and its worker thread meet.
enum Own {
    Idle,
    Ask,
    Asked,
    Answered(Option<Reply>),
    Release,
    Gone,
}

fn locked(own: &Mutex<Own>) -> MutexGuard<'_, Own> {
    own.lock().unwrap_or_else(|e| e.into_inner())
}

/// This process's window, registered so that an update started in another
/// window can ask it to save and close. Register one per process.
pub struct Window {
    config: UpdateConfig,
    handler: Box<dyn Fn(Request)>,
    live: Option<Live>,
    exe: Option<PathBuf>,
    joined: RefCell<Option<Joined>>,
    slot: RefCell<Option<Rc<RefCell<Option<Reply>>>>>,
    own: Arc<Mutex<Own>>,
    stale: Stale,
    polling: Cell<bool>,
    /// Told to close. Nothing that happens now concerns this window.
    left: Cell<bool>,
}

impl Window {
    /// Registering never fails. A window that could not write its file is
    /// treated by the others like one from an older version.
    pub fn register(config: &UpdateConfig, handler: impl Fn(Request) + 'static) -> Self {
        let live = Live::new(&windows_dir(config))
            .map_err(|_| tracing::warn!("Could not register this window for updates"))
            .ok();
        Self {
            config: config.clone(),
            handler: Box::new(handler),
            live,
            exe: std::env::current_exe()
                .ok()
                .map(|p| p.canonicalize().unwrap_or(p)),
            joined: RefCell::new(None),
            slot: RefCell::new(None),
            own: Arc::new(Mutex::new(Own::Idle)),
            stale: Stale::default(),
            polling: Cell::new(false),
            left: Cell::new(false),
        }
    }

    /// The handle a worker thread uses to update from this window.
    pub fn initiator(&self) -> Initiator {
        Initiator {
            config: self.config.clone(),
            own: self.own.clone(),
            limits: Limits::default(),
            launch: reopen::launch_window,
            window: self.live.as_ref().map(Live::name),
            stale: self.stale.clone(),
        }
    }

    /// Call several times a second on the window's thread. `watch` does this
    /// with a Slint timer.
    pub fn poll(&self) {
        // A handler may run a dialog with its own event loop.
        if self.left.get() || self.polling.replace(true) {
            return;
        }
        cancel(&self.stale, None);
        self.poll_own();
        self.poll_others();
        self.polling.set(false);
    }

    fn poll_own(&self) {
        let mut own = locked(&self.own);
        match *own {
            Own::Ask => {
                *own = Own::Asked;
                drop(own);
                let slot = Rc::default();
                *self.slot.borrow_mut() = Some(Rc::clone(&slot));
                (self.handler)(Request::Prepare(Answer(Some(slot))));
            }
            Own::Release => {
                *own = Own::Idle;
                drop(own);
                self.slot.borrow_mut().take();
                (self.handler)(Request::Release);
            }
            _ => drop(own),
        }
        let reply = self
            .slot
            .borrow()
            .as_ref()
            .and_then(|slot| slot.borrow_mut().take());
        if let Some(reply) = reply {
            let mut own = locked(&self.own);
            if matches!(*own, Own::Asked) {
                *own = Own::Answered(Some(reply));
            }
        }
    }

    fn poll_others(&self) {
        let Some(live) = &self.live else { return };
        let dir = windows_dir(&self.config);
        let ask = match self.request(&dir) {
            Ok(ask) => ask,
            // Being replaced or scanned. Look again on the next tick.
            Err(reopen::Unreadable::Busy) => return,
            Err(_) => None,
        };
        let round = ask.as_ref().map(|a| a.round.clone());
        let left = {
            let mut joined = self.joined.borrow_mut();
            if joined
                .as_ref()
                .is_some_and(|j| Some(&j.ask.round) != round.as_ref())
            {
                joined.take()
            } else {
                None
            }
        };
        if let Some(left) = left {
            // This window did not close.
            cancel(&self.stale, left.record);
            (self.handler)(Request::Release);
        }
        let Some(ask) = ask else { return };
        let answer = |kind: &str| {
            fs::File::create(dir.join(format!("{}-{}.{kind}", ask.round, live.name()))).is_ok()
        };
        if self.joined.borrow().is_none() {
            let _ = answer("ack");
            let slot: Rc<RefCell<Option<Reply>>> = Rc::default();
            *self.joined.borrow_mut() = Some(Joined {
                ask: ask.clone(),
                slot: Rc::clone(&slot),
                saving: None,
                record: None,
                agreed: false,
            });
            (self.handler)(Request::Prepare(Answer(Some(slot))));
        }
        let mut joined = self.joined.borrow_mut();
        let Some(j) = joined.as_mut() else { return };
        let reply = j.slot.borrow_mut().take();
        match reply {
            Some(Reply::Ready(document)) => j.saving = Some((document, Instant::now())),
            Some(Reply::No) => {
                let _ = answer("no");
            }
            None => {}
        }
        if let Some((document, since)) = &j.saving {
            let origin = Origin {
                from: Some(&self.config.current_version),
                window: Some(&live.name()),
                session: ask.session,
            };
            let saved = document
                .as_ref()
                .map(|d| save(&self.config, &ask.version, &origin, d))
                .transpose();
            match saved {
                Ok(record) => {
                    if record.is_some() {
                        replaced(&self.stale);
                    }
                    j.record = record;
                    j.saving = None;
                    j.agreed = answer("yes");
                    if !j.agreed {
                        let _ = answer("no");
                    }
                }
                // Agreeing without a record would lose the document.
                Err(_) if since.elapsed() >= SAVE => {
                    tracing::warn!("Could not save window state for the update");
                    j.saving = None;
                    let _ = answer("hand");
                }
                Err(_) => {}
            }
        }
        if j.agreed && dir.join(format!("{}.commit", ask.round)).is_file() {
            match leave(&dir, &ask.round, &live.name()) {
                Ok(true) => {}
                // The update was called off first. `Release` follows.
                Ok(false) => {
                    j.agreed = false;
                    return;
                }
                Err(_) => return,
            }
            self.left.set(true);
            // From here on the record has the document.
            if let Some(record) = j.record.take() {
                record.accepted();
            }
            drop(joined);
            (self.handler)(Request::Close);
        }
    }

    /// The request this window should answer, if its sender is still running.
    fn request(&self, dir: &Path) -> Result<Option<Ask>, reopen::Unreadable> {
        let path = dir.join(REQUEST);
        if path.symlink_metadata().is_err() || reopen::directory(dir, false).is_err() {
            return Ok(None);
        }
        // Only a lock that can be taken proves the sender is gone.
        if !held(&dir.join(LOCK)) {
            return Ok(None);
        }
        let ask: Ask = reopen::read_json(&path, Instant::now())?;
        let ours = ask.protocol == PROTOCOL
            && ask.app == self.config.app_name
            && ask.pid != std::process::id()
            && valid_round(&ask.round)
            && self
                .exe
                .as_ref()
                .is_some_and(|exe| place(exe, &ask.install) == Place::Here);
        let withdrawn = || dir.join(format!("{}.off", ask.round)).exists();
        Ok((ours && !withdrawn()).then_some(ask))
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        *locked(&self.own) = Own::Gone;
        // Closed by hand while everyone is leaving: the record has the
        // document, as if this window had been the one to decide that.
        let dir = windows_dir(&self.config);
        if let Some(j) = self.joined.get_mut()
            && j.agreed
            && dir.join(format!("{}.commit", j.ask.round)).is_file()
            && let Some(record) = j.record.take()
        {
            record.accepted();
        }
    }
}

/// Decide for good whether a window leaves. True for the first who asks.
fn leave(dir: &Path, round: &str, window: &str) -> io::Result<bool> {
    match fs::File::create_new(dir.join(format!("{round}-{window}{LEFT}"))) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether the registered window `name` is still running.
pub(super) fn window_open(records: &Path, name: &str) -> bool {
    let valid = name
        .strip_prefix(LIVE)
        .is_some_and(|n| n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    valid && held(&records.with_file_name("windows").join(name))
}

/// Whether a window is updating the app now.
pub(super) fn updating(records: &Path) -> bool {
    held(&records.with_file_name("windows").join(LOCK))
}

/// A file that cannot be checked counts as held: its owner may be running.
fn held(path: &Path) -> bool {
    match fs::File::open(path) {
        Ok(file) => file.try_lock_shared().is_err(),
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    }
}

fn save(
    config: &UpdateConfig,
    version: &str,
    origin: &Origin,
    (path, view): &Document,
) -> io::Result<Pending> {
    let path = std::path::absolute(path)?;
    let dir = reopen::record_dir(config);
    reopen::prepare_for(&dir, &config.app_name, version, &path, view, origin)
}

/// A registered window polled by a Slint timer. Keep it as long as the window.
#[cfg(feature = "slint")]
#[must_use = "dropping it unregisters the window: updates then ask the user to close it by hand"]
pub struct Watch {
    window: Rc<Window>,
    _timer: slint::Timer,
}

#[cfg(feature = "slint")]
impl Watch {
    /// See [`Window::initiator`].
    pub fn initiator(&self) -> Initiator {
        self.window.initiator()
    }
}

/// Register this window and answer update requests on its event loop.
#[cfg(feature = "slint")]
pub fn watch(config: &UpdateConfig, handler: impl Fn(Request) + 'static) -> Watch {
    let window = Rc::new(Window::register(config, handler));
    let timer = slint::Timer::default();
    let polled = Rc::downgrade(&window);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(150),
        move || {
            if let Some(window) = polled.upgrade() {
                window.poll();
            }
        },
    );
    Watch {
        window,
        _timer: timer,
    }
}

// ---------------------------------------------------------------------------
// The updating window
// ---------------------------------------------------------------------------

/// What the updating window is waiting for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// The other windows are being asked to save.
    Asking,
    /// Some windows cannot close by themselves. The user has to close them.
    CloseOthers,
    /// Every other window is gone and the update is being installed.
    Installing,
}

impl Progress {
    /// Text to show in the updating window.
    pub fn message(self, config: &UpdateConfig, lang: Lang) -> String {
        let (app, ar) = (&config.app_name, &config.app_name_ar);
        match (self, lang) {
            (Progress::Asking, Lang::En) => format!("Checking the other {app} windows…"),
            (Progress::Asking, Lang::Ar) => format!("جارٍ مراجعة نوافذ «{ar}» الأخرى…"),
            (Progress::CloseOthers, Lang::En) => {
                format!("Close the other {app} windows. The update will then continue by itself.")
            }
            (Progress::CloseOthers, Lang::Ar) => {
                format!("أغلق نوافذ «{ar}» الأخرى، وسيُستأنف التحديث تلقائيًا بعد ذلك.")
            }
            (Progress::Installing, Lang::En) => "Installing the update…".into(),
            (Progress::Installing, Lang::Ar) => "جارٍ تثبيت التحديث…".into(),
        }
    }
}

/// Why the update did not happen. The updating window is still open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stopped {
    /// Cancelled in the updating window.
    Cancelled,
    /// The user cancelled in another window.
    Refused,
    /// Another window did not answer in time.
    NoAnswer,
    /// Another window is already updating the app.
    AlreadyUpdating,
    /// Installing or restarting failed.
    Failed(UpdateError),
}

impl Stopped {
    /// Text to show in the updating window.
    pub fn message(&self, config: &UpdateConfig, lang: Lang) -> String {
        let (app, ar) = (&config.app_name, &config.app_name_ar);
        match (self, lang) {
            (Stopped::Cancelled, Lang::En) => "The update was cancelled.".into(),
            (Stopped::Cancelled, Lang::Ar) => "أُلغي التحديث.".into(),
            (Stopped::Refused, Lang::En) => {
                format!("The update was cancelled in another {app} window. Nothing was closed.")
            }
            (Stopped::Refused, Lang::Ar) => {
                format!("أُلغي التحديث من نافذة أخرى في «{ar}». لم تُغلق أي نافذة.")
            }
            (Stopped::NoAnswer, Lang::En) => format!(
                "Another {app} window did not answer. Nothing was closed. Check that window, then try again."
            ),
            (Stopped::NoAnswer, Lang::Ar) => format!(
                "لم تستجب نافذة أخرى في «{ar}». لم تُغلق أي نافذة. راجع تلك النافذة ثم حاول مرة أخرى."
            ),
            (Stopped::AlreadyUpdating, Lang::En) => {
                format!("Another {app} window is already updating.")
            }
            (Stopped::AlreadyUpdating, Lang::Ar) => {
                format!("يجري التحديث بالفعل من نافذة أخرى في «{ar}».")
            }
            (Stopped::Failed(e), lang) => e.message(lang),
        }
    }
}

impl From<UpdateError> for Stopped {
    fn from(e: UpdateError) -> Self {
        Stopped::Failed(e)
    }
}

#[derive(Clone, Copy)]
struct Limits {
    /// A new window registers within this time. Older versions never do.
    register: Duration,
    /// A running event loop notices a request within this time.
    notice: Duration,
    /// The user answers a save question within this time.
    answer: Duration,
    /// A window that agreed is gone within this time.
    close: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            register: Duration::from_secs(3),
            notice: Duration::from_secs(5),
            answer: Duration::from_secs(180),
            close: Duration::from_secs(10),
        }
    }
}

/// Updates the app from one window. Use it on a worker thread, while the
/// window's own thread keeps polling.
#[derive(Clone)]
pub struct Initiator {
    config: UpdateConfig,
    own: Arc<Mutex<Own>>,
    limits: Limits,
    launch: fn(&str) -> io::Result<()>,
    /// This window's registered name.
    window: Option<String>,
    stale: Stale,
}

impl Initiator {
    /// Update every window of this app with `staged`.
    ///
    /// `exe` is the program's path inside the install folder. `check` is the
    /// app's own last look at that folder: it runs before any window is asked
    /// and again before anything is replaced.
    ///
    /// On Windows, setup has started when this returns. Exit through
    /// [`Handoff::accepted`] and setup opens the new version. On Unix the new
    /// version takes over this process and this returns only on failure.
    pub fn install(
        &self,
        staged: &StagedUpdate,
        lang: Lang,
        exe: &Path,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(Progress),
        check: impl Fn() -> Result<(), UpdateError>,
    ) -> Result<Handoff<()>, Stopped> {
        // Find a damaged download before closing anyone's window.
        let mut file = fs::File::open(&staged.path).map_err(UpdateError::from)?;
        super::net::verify_file_sha256(&mut file, staged.asset.size, &staged.asset.sha256)?;
        drop(file);
        check()?;
        let updater = Updater::new(self.config.clone());
        #[cfg(windows)]
        {
            let _ = exe;
            self.update(
                &staged.version,
                cancel,
                progress,
                || {
                    check()?;
                    updater.handoff_windows_in_app(staged, lang).map(|_| ())
                },
                |()| Ok(()),
            )
        }
        #[cfg(not(windows))]
        {
            let _ = lang;
            self.update(
                &staged.version,
                cancel,
                progress,
                || {
                    check()?;
                    updater.handoff_unix_archive(staged, Some(exe)).map(|_| ())
                },
                |()| Err(restart(&self.config.install_dir.join(exe))),
            )
        }
    }

    /// The same steps with the app's own installer. `replace` runs once every
    /// other window is gone. If it fails they are opened again. `start` then
    /// restarts this window, or does nothing when setup will do that.
    pub fn update<T>(
        &self,
        version: &str,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(Progress),
        replace: impl FnOnce() -> Result<T, UpdateError>,
        start: impl FnOnce(&T) -> Result<(), UpdateError>,
    ) -> Result<Handoff<T>, Stopped> {
        let dir = windows_dir(&self.config);
        let lock = match take_lock(&dir) {
            Ok(lock) => Some(lock),
            Err(TryLockError::WouldBlock) => return Err(Stopped::AlreadyUpdating),
            Err(TryLockError::Error(_)) => {
                tracing::warn!("Could not ask other windows about the update");
                None
            }
        };
        let mut session = Session {
            me: self.clone(),
            deaf: lock.is_none(),
            unsaved: None,
            _lock: lock,
            dir,
            install: resolved(&self.config.install_dir)
                .unwrap_or_else(|| self.config.install_dir.clone()),
            places: Places::new(),
            version: version.into(),
            stage: Stage::Open,
            round: None,
            id: reopen::new_session(),
            record: None,
            stays: HashSet::new(),
            seen: HashMap::new(),
            shown: None,
        };
        session.start();
        session.agree(cancel, progress)?;
        session.show(Progress::Installing, progress);
        let value = replace()?;
        session.stage = Stage::Replaced;
        session.finish_round();
        start(&value)?;
        Ok(Handoff {
            session,
            value: Some(value),
        })
    }
}

/// A started update. Dropping it cancels: this window is released and the
/// others are opened again.
#[must_use = "dropping it calls the update off and opens the closed windows again; call `accepted` and exit"]
pub struct Handoff<T> {
    session: Session,
    value: Option<T>,
}

impl<T> Handoff<T> {
    /// This process exits now and leaves its record to the new version.
    pub fn accepted(mut self) -> T {
        self.session.stage = Stage::Done;
        if let Some(record) = self.session.record.take() {
            record.accepted();
        }
        self.value.take().expect("taken only here")
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    /// No window has closed.
    Open,
    /// Windows have been told to close. The old version is still installed.
    Closed,
    Replaced,
    Done,
}

struct Others {
    registered: Vec<String>,
    /// Running copies that did not register, with the time they were noticed.
    unregistered: Vec<Instant>,
}

struct Session {
    me: Initiator,
    _lock: Option<fs::File>,
    /// Requests cannot be written, so every other window counts as old.
    deaf: bool,
    /// Deaf only until records can be saved again. Last looked at this time.
    unsaved: Option<Instant>,
    dir: PathBuf,
    install: PathBuf,
    places: Places,
    version: String,
    stage: Stage,
    round: Option<String>,
    /// Tells the records of this try from earlier ones.
    id: u64,
    record: Option<Pending>,
    /// Windows that were told to close and now remain open instead.
    stays: HashSet<String>,
    seen: HashMap<u32, Instant>,
    shown: Option<Progress>,
}

impl Session {
    fn start(&mut self) {
        // Requests and answers found now are left over: we hold the lock.
        if self.deaf {
            return;
        }
        // While an old request remains, so must what says that it is over.
        match self.delete_request() {
            Ok(()) => self.sweep(|name| {
                name.split_once(['-', '.'])
                    .is_some_and(|(round, _)| valid_round(round))
            }),
            Err(_) => self.deaf = true,
        }
    }

    fn delete_request(&self) -> io::Result<()> {
        let request = self.dir.join(REQUEST);
        match reopen::retry_busy(reopen::claim_deadline(), || fs::remove_file(&request)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Try for a while, unless there is no hope for this folder anyway.
    fn patiently<T>(
        &self,
        cancel: &AtomicBool,
        step: impl Fn() -> io::Result<T>,
    ) -> Result<io::Result<T>, Stopped> {
        let since = Instant::now();
        loop {
            match step() {
                Err(_) if !self.deaf && since.elapsed() < SAVE => {
                    self.check(cancel)?;
                    thread::sleep(PAUSE);
                }
                result => return Ok(result),
            }
        }
    }

    fn save(&self, document: &Document) -> io::Result<Pending> {
        let origin = Origin {
            from: Some(&self.me.config.current_version),
            window: self.me.window.as_deref(),
            session: self.id,
        };
        save(&self.me.config, &self.version, &origin, document)
    }

    fn sweep(&self, unwanted: impl Fn(&str) -> bool) {
        if reopen::directory(&self.dir, false).is_err() {
            return;
        }
        for entry in self.dir.read_dir().into_iter().flatten().flatten() {
            // A window that is still open may be about to look at its decision.
            let decided = |name: &str| {
                let window = name.strip_suffix(LEFT)?.get(25..)?;
                Some(held(&self.dir.join(window)))
            };
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| unwanted(name) && decided(name) != Some(true))
                && entry.file_type().is_ok_and(|t| t.is_file())
            {
                let _ =
                    reopen::retry_busy(Instant::now() + PAUSE, || fs::remove_file(entry.path()));
            }
        }
    }

    fn show(&mut self, now: Progress, progress: &mut dyn FnMut(Progress)) {
        if self.shown.replace(now) != Some(now) {
            progress(now);
        }
    }

    fn check(&self, cancel: &AtomicBool) -> Result<(), Stopped> {
        if cancel.load(Ordering::Acquire) || matches!(*locked(&self.me.own), Own::Gone) {
            return Err(Stopped::Cancelled);
        }
        Ok(())
    }

    /// Returns when this window and every other one agreed and the others left.
    fn agree(
        &mut self,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<(), Stopped> {
        loop {
            // Nobody is told to close while their documents cannot be saved.
            // The user closes the windows then, and the update still goes on.
            let records = reopen::record_dir(&self.me.config);
            self.unsaved = None;
            if !self.others().registered.is_empty()
                && self
                    .patiently(cancel, || reopen::writable(&records))?
                    .is_err()
            {
                self.deaf = true;
                self.unsaved = Some(Instant::now());
            }
            self.wait_for_unregistered(cancel, progress)?;
            self.ask_own(cancel)?;
            if self.others().registered.is_empty() {
                // Catch a copy that started during our own save question.
                if self.settled().is_none() {
                    return self.wait_until_alone(cancel, progress);
                }
            } else if self.publish().is_err() {
                self.deaf = true;
            } else if self.ask_others(cancel, progress)? {
                self.stage = Stage::Closed;
                if self.commit().is_ok() {
                    return self.wait_until_alone(cancel, progress);
                }
                self.stage = Stage::Open;
                self.deaf = true;
            }
            // Let everyone work while the user closes the older windows.
            self.withdraw();
            self.release_own();
        }
    }

    fn others(&mut self) -> Others {
        let running = running(&self.install, &mut self.places);
        let me = std::process::id();
        let mut registered = Vec::new();
        let mut pids = Vec::new();
        for entry in self.dir.read_dir().into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(pid) = name
                .strip_prefix(LIVE)
                .and_then(|n| n.split_once('-'))
                .and_then(|(pid, _)| pid.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(file) = fs::File::open(entry.path()) else {
                continue;
            };
            match file.try_lock_shared() {
                // Its process is gone, even if the number is in use again.
                Ok(()) => {
                    let _ = fs::remove_file(entry.path());
                }
                Err(_) if pid == me => {}
                Err(_) => {
                    // It registered with this app, so it may be asked when its
                    // folder is unknown: it checks that itself before it closes.
                    if running
                        .as_ref()
                        .is_none_or(|r| r.here.contains(&pid) || r.unknown.contains(&pid))
                    {
                        registered.push(name);
                        pids.push(pid);
                    }
                }
            }
        }
        let mut old: Vec<u32> = running
            .map(|r| r.here)
            .unwrap_or_default()
            .into_iter()
            .filter(|pid| *pid != me && !pids.contains(pid))
            .collect();
        if self.deaf {
            old.append(&mut pids);
            registered.clear();
        }
        self.seen.retain(|pid, _| old.contains(pid));
        let now = Instant::now();
        Others {
            registered,
            unregistered: old
                .into_iter()
                .map(|pid| *self.seen.entry(pid).or_insert(now))
                .collect(),
        }
    }

    /// `None` when nothing unregistered runs, otherwise whether one of them
    /// has had enough time to register.
    fn settled(&mut self) -> Option<bool> {
        let limit = if self.deaf {
            Duration::ZERO
        } else {
            self.me.limits.register
        };
        self.others()
            .unregistered
            .iter()
            .map(|t| t.elapsed() >= limit)
            .reduce(|a, b| a || b)
    }

    fn wait_for_unregistered(
        &mut self,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<(), Stopped> {
        while let Some(settled) = self.settled() {
            self.check(cancel)?;
            if settled {
                self.show(Progress::CloseOthers, progress);
            }
            if self
                .unsaved
                .is_some_and(|t| t.elapsed() > Duration::from_secs(1))
            {
                let blocked = reopen::writable(&reopen::record_dir(&self.me.config)).is_err();
                self.unsaved = blocked.then(Instant::now);
                self.deaf = blocked;
            }
            thread::sleep(PAUSE);
        }
        Ok(())
    }

    fn ask_own(&mut self, cancel: &AtomicBool) -> Result<(), Stopped> {
        loop {
            self.check(cancel)?;
            {
                let mut own = locked(&self.me.own);
                match &mut *own {
                    Own::Idle => *own = Own::Ask,
                    Own::Answered(reply) => match reply.take() {
                        Some(Reply::Ready(document)) => {
                            drop(own);
                            if let Some(document) = document {
                                match self.patiently(cancel, || self.save(&document))? {
                                    Ok(record) => {
                                        replaced(&self.me.stale);
                                        self.record = Some(record);
                                    }
                                    // Updates always go through.
                                    Err(_) => {
                                        tracing::warn!("Could not save window state for the update")
                                    }
                                }
                            }
                            return Ok(());
                        }
                        _ => return Err(Stopped::Cancelled),
                    },
                    _ => {}
                }
            }
            thread::sleep(PAUSE / 4);
        }
    }

    fn release_own(&mut self) {
        cancel(&self.me.stale, self.record.take());
        let mut own = locked(&self.me.own);
        match *own {
            Own::Ask => *own = Own::Idle,
            Own::Asked | Own::Answered(_) => *own = Own::Release,
            _ => {}
        }
    }

    fn publish(&mut self) -> io::Result<()> {
        let round = random()?;
        reopen::publish(
            &self.dir.join(REQUEST),
            &Ask {
                protocol: PROTOCOL,
                app: self.me.config.app_name.clone(),
                install: self.install.clone(),
                pid: std::process::id(),
                round: round.clone(),
                version: self.version.clone(),
                session: self.id,
            },
        )?;
        self.round = Some(round);
        Ok(())
    }

    /// `false` when an unregistered copy turned up and has to close first.
    fn ask_others(
        &mut self,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<bool, Stopped> {
        self.show(Progress::Asking, progress);
        let mut asked: HashMap<String, Instant> = HashMap::new();
        loop {
            self.check(cancel)?;
            let others = self.others();
            let mut waiting = !others.unregistered.is_empty();
            for name in others.registered {
                let answered = |kind| self.answered(&name, kind);
                if answered("no") {
                    return Err(Stopped::Refused);
                }
                if answered("yes") {
                    continue;
                }
                if answered("hand") {
                    self.deaf = true;
                    return Ok(false);
                }
                waiting = true;
                let limit = if answered("ack") {
                    self.me.limits.answer
                } else {
                    self.me.limits.notice
                };
                if asked.entry(name).or_insert_with(Instant::now).elapsed() >= limit {
                    return Err(Stopped::NoAnswer);
                }
            }
            if !waiting {
                return Ok(true);
            }
            if self.settled() == Some(true) {
                return Ok(false);
            }
            thread::sleep(PAUSE);
        }
    }

    fn answered(&self, window: &str, kind: &str) -> bool {
        self.round
            .as_ref()
            .is_some_and(|round| self.dir.join(format!("{round}-{window}.{kind}")).is_file())
    }

    fn commit(&self) -> io::Result<()> {
        let round = self.round.as_ref().ok_or(io::ErrorKind::NotFound)?;
        let path = self.dir.join(format!("{round}.commit"));
        fs::File::create(path).map(|_| ())
    }

    /// Windows that start now see the request too. They have nothing to lose
    /// yet, so they save their place and close like the rest.
    fn wait_until_alone(
        &mut self,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<(), Stopped> {
        let since = Instant::now();
        loop {
            let others = self.others();
            if others.registered.is_empty() && others.unregistered.is_empty() {
                return Ok(());
            }
            self.check(cancel)?;
            // One that opened after the others agreed may still say no.
            let refused = |w| self.answered(w, "no") || self.answered(w, "hand");
            if others.registered.iter().any(|w| refused(w)) {
                return Err(Stopped::Refused);
            }
            if since.elapsed() >= self.me.limits.close {
                self.show(Progress::CloseOthers, progress);
            }
            thread::sleep(PAUSE);
        }
    }

    fn withdraw(&mut self) {
        let Some(round) = self.round.take() else {
            return;
        };
        let deleted = self.delete_request().is_ok();
        if !deleted {
            let _ = fs::File::create(self.dir.join(format!("{round}.off")));
        }
        if self.stage != Stage::Open {
            // No window can join any more. Keep those that have not left.
            for window in self.open_windows() {
                if leave(&self.dir, &round, &window).is_ok_and(|first| first) {
                    self.stays.insert(window);
                }
            }
        }
        if deleted {
            self.sweep(|name| name.starts_with(&round));
        }
    }

    /// Every other registered window that is running.
    fn open_windows(&self) -> Vec<String> {
        self.dir
            .read_dir()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| {
                name.starts_with(LIVE)
                    && self.me.window.as_ref() != Some(name)
                    && held(&self.dir.join(name))
            })
            .collect()
    }

    /// Give a window that started while files were replaced time to leave.
    fn finish_round(&mut self) {
        let until = Instant::now() + Duration::from_secs(2);
        while self.round.is_some() && !self.others().registered.is_empty() && Instant::now() < until
        {
            thread::sleep(PAUSE);
        }
        self.withdraw();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.stage == Stage::Done {
            self.withdraw();
            return;
        }
        self.withdraw();
        self.release_own();
        if self.stage != Stage::Open {
            // Windows that decided to leave have the last word on their record.
            let since = Instant::now();
            while since.elapsed() < self.me.limits.close
                && self.open_windows().iter().any(|w| !self.stays.contains(w))
            {
                thread::sleep(PAUSE);
            }
        }
        // Once Unix has the new version in place, that one opens the closed
        // windows when it starts.
        if self.stage == Stage::Closed || (self.stage == Stage::Replaced && cfg!(windows)) {
            reopen::give_back(&self.me.config, &self.version, self.id, self.me.launch);
        }
    }
}

fn windows_dir(config: &UpdateConfig) -> PathBuf {
    config.staging_dir.join("windows")
}

fn random() -> io::Result<String> {
    let mut bytes = [0; 12];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("random identifier unavailable"))?;
    Ok(super::verify::encode_hex(&bytes))
}

fn valid_round(round: &str) -> bool {
    round.len() == 24 && round.bytes().all(|b| b.is_ascii_hexdigit())
}

fn take_lock(dir: &Path) -> Result<fs::File, TryLockError> {
    reopen::directory(dir, true).map_err(TryLockError::Error)?;
    let mut options = fs::File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW).mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let mut file = None;
    reopen::retry_busy(reopen::claim_deadline(), || {
        file = Some(options.open(dir.join(LOCK))?);
        Ok(())
    })
    .map_err(TryLockError::Error)?;
    let file = file.expect("opened just now");
    // Windows checking an old request hold it for an instant.
    let until = Instant::now() + Duration::from_millis(500);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < until => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
}

// ---------------------------------------------------------------------------
// Operating system
// ---------------------------------------------------------------------------

/// Where a program is, compared with the install folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Here,
    Elsewhere,
    /// Its folder cannot be found out.
    Unknown,
}

/// What [`place`] said about each running program, so that the disk is asked
/// once and not at every look.
type Places = HashMap<(u32, PathBuf), Place>;

/// Compares real folders. The system reports a program by the path it was
/// started with, which may have short names (`RUNNER~1`) or go through a link.
fn place(exe: &Path, install: &Path) -> Place {
    if normalized_starts_with(exe, install) {
        return Place::Here;
    }
    match (resolved(exe), resolved(install)) {
        (Some(exe), Some(install)) if normalized_starts_with(&exe, &install) => Place::Here,
        (Some(_), Some(_)) => Place::Elsewhere,
        _ => Place::Unknown,
    }
}

/// The real path, without links and short names. A part at the end that is gone
/// stays as it is: a program can be running although its file was replaced.
fn resolved(path: &Path) -> Option<PathBuf> {
    for (depth, known) in path.ancestors().enumerate() {
        match known.canonicalize() {
            Ok(real) if depth == 0 => return Some(real),
            Ok(real) => return Some(real.join(path.strip_prefix(known).ok()?)),
            Err(e)
                if depth == 0
                    || matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
            Err(_) => return None,
        }
    }
    None
}

struct Running {
    /// Started from the install folder.
    here: Vec<u32>,
    /// Running, but it cannot be told from where.
    unknown: Vec<u32>,
}

/// Processes started from the install folder. `None` if they cannot be listed.
fn running(install: &Path, places: &mut Places) -> Option<Running> {
    let mut found = Running {
        here: Vec::new(),
        unknown: Vec::new(),
    };
    let mut now = Places::new();
    for (pid, exe) in processes()? {
        let place = match exe {
            Some(exe) => {
                let key = (pid, exe);
                let place = match places.get(&key) {
                    Some(place) => *place,
                    None => place(&key.1, install),
                };
                if place != Place::Unknown {
                    now.insert(key, place);
                }
                place
            }
            None => Place::Unknown,
        };
        match place {
            Place::Here => found.here.push(pid),
            Place::Unknown => found.unknown.push(pid),
            Place::Elsewhere => {}
        }
    }
    *places = now;
    Some(found)
}

/// This user's running processes and their programs, if the system tells.
type Processes = Vec<(u32, Option<PathBuf>)>;

#[cfg(windows)]
fn processes() -> Option<Processes> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, WAIT_TIMEOUT},
        System::{
            ProcessStatus::K32EnumProcesses,
            Threading::{
                OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                QueryFullProcessImageNameW, WaitForSingleObject,
            },
        },
    };
    let mut pids = vec![0u32; 4096];
    loop {
        let size = (pids.len() * 4) as u32;
        let mut used = 0;
        // SAFETY: the buffer is writable for `size` bytes.
        if unsafe { K32EnumProcesses(pids.as_mut_ptr(), size, &mut used) } == 0 {
            return None;
        }
        if used < size {
            pids.truncate(used as usize / 4);
            break;
        }
        pids.resize(pids.len() * 2, 0);
    }
    let mut name = vec![0u16; 32768];
    let program = |pid: u32| {
        let mut len = name.len() as u32;
        // SAFETY: the handle is checked, used only here and closed once. The
        // name buffer is writable for `len` characters.
        let found = unsafe {
            let process = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            );
            if process.is_null() {
                // Running, but not ours to look at. Any other error: it ended.
                let denied =
                    io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
                return denied.then_some((pid, None));
            }
            if WaitForSingleObject(process, 0) != WAIT_TIMEOUT {
                CloseHandle(process);
                return None;
            }
            let found = QueryFullProcessImageNameW(process, 0, name.as_mut_ptr(), &mut len) != 0;
            CloseHandle(process);
            found
        };
        let exe = found.then(|| std::ffi::OsString::from_wide(&name[..len as usize]).into());
        Some((pid, exe))
    };
    Some(pids.into_iter().filter_map(program).collect())
}

#[cfg(target_os = "linux")]
fn processes() -> Option<Processes> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    Some(
        Path::new("/proc")
            .read_dir()
            .ok()?
            .flatten()
            .filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, e.path())))
            .filter(|(_, dir): &(u32, PathBuf)| dir.metadata().is_ok_and(|m| m.uid() == user))
            .filter_map(|(pid, dir)| match fs::read_link(dir.join("exe")) {
                Ok(exe) => Some((pid, Some(exe))),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Some((pid, None)),
                // It ended.
                Err(_) => None,
            })
            .collect(),
    )
}

#[cfg(target_os = "macos")]
fn processes() -> Option<Processes> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: every buffer is writable for the size passed with it, and only
    // what the system reports as filled is read.
    unsafe {
        let user = libc::geteuid();
        let count = libc::proc_listallpids(std::ptr::null_mut(), 0);
        if count <= 0 {
            return None;
        }
        // Leave room for processes started in between.
        let mut pids = vec![0 as libc::pid_t; count as usize + 256];
        let count = libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as i32);
        if count <= 0 {
            return None;
        }
        pids.truncate(count as usize);
        let program = |pid: libc::pid_t| {
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of_val(&info) as i32;
            let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            if libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
                != size
                || info.pbi_uid != user
            {
                return None;
            }
            let len = libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32);
            let exe = (len > 0).then(|| std::ffi::OsStr::from_bytes(&path[..len as usize]).into());
            Some((pid as u32, exe))
        };
        Some(pids.into_iter().filter_map(program).collect())
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn processes() -> Option<Processes> {
    None
}

/// Continue as the program at `exe`, in this process and without arguments.
/// Returns only when that failed, with this process unchanged.
#[cfg(unix)]
pub fn restart(exe: &Path) -> UpdateError {
    use std::os::unix::ffi::OsStrExt;
    let failed = |e: io::Error| UpdateError::LaunchFailed(e.to_string());
    match exe.symlink_metadata() {
        Ok(m) if m.is_file() => {}
        Ok(_) => return failed(io::ErrorKind::InvalidInput.into()),
        Err(e) => return failed(e),
    }
    let Ok(path) = std::ffi::CString::new(exe.as_os_str().as_bytes()) else {
        return failed(io::ErrorKind::InvalidInput.into());
    };
    let args = [path.as_ptr(), std::ptr::null()];
    let until = Instant::now() + Duration::from_secs(1);
    loop {
        // The standard library's exec resets SIGPIPE before trying, which
        // would leave this window fragile if it failed. Call it directly.
        // SAFETY: both strings are NUL terminated, `args` ends with null, and
        // the signal set is initialised before it is read.
        let error = unsafe {
            let mut none: libc::sigset_t = std::mem::zeroed();
            let mut before: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::pthread_sigmask(libc::SIG_SETMASK, &none, &mut before);
            libc::execv(path.as_ptr(), args.as_ptr());
            let error = io::Error::last_os_error();
            libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
            error
        };
        // A child being started elsewhere may briefly hold the new file.
        if error.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < until {
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        return failed(error);
    }
}

#[cfg(test)]
mod tests;
