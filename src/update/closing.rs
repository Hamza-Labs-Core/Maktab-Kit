// SPDX-License-Identifier: MPL-2.0
//! Cooperative app closing and Windows file-handle settle retries shared by
//! setup and uninstallers.
//!
//! Generalizes Bareed's `packaging/closing.rs`: setup asks a running app to
//! close by holding an exclusive lock on `<parent>/.<stem>-quit` while waiting
//! for the app to release its shared lock on `<parent>/.<stem>-install.lock`.
//! If setup exits or cancels, the OS immediately drops the lock, so a stale
//! quit file can never close a freshly launched app.

use super::install_paths::{AppPaths, FileLock, InstallLayout, SETTLE_DELAY, SETTLE_RETRIES};
use std::{
    fs, io,
    path::Path,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
    thread,
    time::{Duration, Instant},
};

/// Standard cancellation message returned when the user cancels while waiting.
pub const CANCELLED: &str = "Installation cancelled";

/// How long a setup waits for another setup or uninstall of the same app.
pub const SETUP_WAIT: Duration = Duration::from_secs(20);

/// How long a setup waits for a folder that was just removed to be gone.
pub const FOLDER_WAIT: Duration = Duration::from_secs(30);

/// What a setup says when [`SETUP_WAIT`] is over. Nothing has changed then.
pub fn already_running(app: &str) -> String {
    format!("Another {app} setup is already running. Finish or close it, then try again.")
}

/// A folder that an uninstall removed keeps its name until every program, such
/// as a virus scanner, has let go of it. Nothing can take the name before that.
/// Call it before anything is changed.
pub fn wait_until_gone(
    path: &Path,
    limit: Duration,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
) -> Result<(), CloseError> {
    let started = Instant::now();
    while super::fs_ops::being_removed(path) {
        if gate.is_cancelled() {
            return Err(CloseError::Cancelled);
        }
        let path = path.display();
        if started.elapsed() >= limit {
            return Err(CloseError::Other(format!(
                "Another program still uses {path}. Close it or restart the computer, then try again."
            )));
        }
        // Too short to be worth a message.
        if started.elapsed() >= Duration::from_secs(1) {
            notify(
                &format!(
                    "Waiting for Windows to release {path}. Close any window or program using it."
                ),
                true,
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Distinct setup exit code returned when `--quiet --close` (or quiet update)
/// encounters a running app version that does not participate in cooperative
/// closing and must be closed manually by the user.
pub const EXIT_CLOSE_MANUALLY: u8 = 7;

/// One atomic cancellation state machine shared across flat setup, versioned
/// setup, and uninstallation:
///
/// `Preparing (0)` -> `Cancelled (1)` (via [`CancelGate::request_cancel`])
///                 -> `Committing (2)` (via [`CancelGate::begin_commit`])
///
/// Once `begin_commit()` succeeds right before the first irreversible step,
/// subsequent `request_cancel()` calls return `false`; conversely, if
/// `request_cancel()` wins first, `begin_commit()` fails with `Err(())`.
pub struct CancelGate(AtomicU8);

impl CancelGate {
    const PREPARING: u8 = 0;
    const CANCELLED: u8 = 1;
    const COMMITTING: u8 = 2;

    /// Creates a new gate in the `Preparing` state.
    pub const fn new() -> Self {
        Self(AtomicU8::new(Self::PREPARING))
    }

    /// Resets the gate back to `Preparing` before a fresh operation starts.
    pub fn reset(&self) {
        self.0.store(Self::PREPARING, Ordering::Release);
    }

    /// Attempts to transition `Preparing -> Cancelled`.
    /// Returns `true` if cancellation won before commit began (or was already
    /// cancelled); returns `false` once `Committing` has begun.
    pub fn request_cancel(&self) -> bool {
        match self.0.compare_exchange(
            Self::PREPARING,
            Self::CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(Self::CANCELLED) => true,
            Err(_) => false,
        }
    }

    /// Attempts to transition `Preparing -> Committing` right before the first
    /// irreversible step. Returns `true` when `Committing` begins, or `false`
    /// if cancellation already won.
    pub fn begin_commit(&self) -> bool {
        self.0
            .compare_exchange(
                Self::PREPARING,
                Self::COMMITTING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Returns `true` when the gate is in the `Cancelled` state.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::CANCELLED
    }

    /// Returns `true` when the gate is in the `Committing` state.
    pub fn is_committing(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::COMMITTING
    }
}

impl Default for CancelGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Callback invoked on each settle retry with `(path, stoppable, tries)`.
/// Returning `true` aborts the retry loop with [`CANCELLED`].
pub type Hold<'a> = &'a mut dyn FnMut(&Path, bool, u32) -> bool;

/// Returns `true` for transient Windows sharing/access errors where retrying
/// briefly lets antivirus or a closing child process release a handle.
pub fn busy(e: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33)
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// Retries `step` while Windows reports transient sharing/access errors,
/// notifying `hold` before each retry so a stoppable Cancel never races into a
/// rename.
pub fn settle(
    path: &Path,
    stoppable: bool,
    hold: Hold<'_>,
    mut step: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let mut tries = 0;
    loop {
        match step() {
            Err(e) if tries < SETTLE_RETRIES && busy(&e) => {
                tries += 1;
                super::fs_ops::sleep_retry(SETTLE_DELAY);
                if hold(path, stoppable, tries) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, CANCELLED));
                }
            }
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("{e} ({})", path.display()),
                ));
            }
            ok => return ok,
        }
    }
}

/// G4: Unified error type returned by [`close_app`] across flat setup,
/// versioned setup, standalone uninstaller, and in-setup removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseError {
    /// The app is running and `allow_close` was `false`.
    AppOpen(String),
    /// The app is running without participating in cooperative closing (for
    /// example, a released v0.9.2 flat app) so the user must close it manually.
    /// Maps to [`EXIT_CLOSE_MANUALLY`] (`7`).
    MustCloseManually(String),
    /// The user cancelled while waiting for the app to close.
    Cancelled,
    /// Cooperative closing did not finish before the timeout expired.
    TimedOut(String),
    /// Any other lock or I/O error.
    Other(String),
}

impl CloseError {
    /// Distinct process exit code for this close error (`7` for
    /// [`CloseError::MustCloseManually`], `1` otherwise).
    pub const fn exit_code(&self) -> u8 {
        match self {
            CloseError::MustCloseManually(_) => EXIT_CLOSE_MANUALLY,
            _ => 1,
        }
    }

    /// Returns the plain English message matching existing callers.
    pub fn into_message(self) -> String {
        match self {
            CloseError::AppOpen(m)
            | CloseError::MustCloseManually(m)
            | CloseError::TimedOut(m)
            | CloseError::Other(m) => m,
            CloseError::Cancelled => CANCELLED.into(),
        }
    }
}

impl std::fmt::Display for CloseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloseError::AppOpen(m)
            | CloseError::MustCloseManually(m)
            | CloseError::TimedOut(m)
            | CloseError::Other(m) => f.write_str(m),
            CloseError::Cancelled => f.write_str(CANCELLED),
        }
    }
}

impl std::error::Error for CloseError {}

/// Returns `true` on Windows when `exe` is mapped or locked by a running
/// process (used to detect legacy flat apps that do not hold the cooperative
/// `.{stem}-install.lock`).
pub fn is_exe_in_use(exe: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // On Windows, a running executable cannot be opened for writing,
        // nor opened with exclusive share mode (0).
        if !exe.is_file() {
            return false;
        }
        matches!(
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(exe),
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33))
        )
    }
    #[cfg(not(windows))]
    {
        let _ = exe;
        false
    }
}

/// G4: The single shared close routine used by flat setup, versioned setup,
/// standalone uninstaller, and in-setup removal.
///
/// Acquires the exclusive install lock (`paths.lock(dir)`), cooperatively
/// asking a lock-holding app to save and close when `allow_close` is `true`.
/// For flat layouts, if the executable is still in use by an older app that
/// does not hold the cooperative lock (e.g. v0.9.2), returns
/// [`CloseError::MustCloseManually`] (exit code [`EXIT_CLOSE_MANUALLY`]) when
/// `allow_close` is `true`, or [`CloseError::AppOpen`] when `allow_close` is
/// `false`.
pub fn close_app(
    paths: &AppPaths,
    dir: &Path,
    gate: &CancelGate,
    allow_close: bool,
    limit: Option<Duration>,
    notify: &mut dyn FnMut(&str, bool),
) -> Result<FileLock, CloseError> {
    let lock = close_inner_typed(
        paths,
        dir,
        || gate.is_cancelled(),
        allow_close,
        limit,
        notify,
    )?;
    if paths.layout == InstallLayout::Flat && is_exe_in_use(&paths.executable(dir)) {
        drop(lock);
        return Err(if allow_close {
            CloseError::MustCloseManually(format!(
                "{} cannot be closed automatically. Close it manually, then try again.",
                paths.app_name
            ))
        } else {
            CloseError::AppOpen(format!("Close {} before installing.", paths.app_name))
        });
    }
    Ok(lock)
}

/// Acquires the exclusive install lock for `dir`.
///
/// While `wait` is `true`, holds an exclusive lock on the app's quit-request
/// file (`paths.quit_request(dir)`) and waits for the running app to save and
/// exit cleanly (subject to optional `limit` and `cancel`). When `wait` is
/// `false`, returns an error immediately if the app is open.
pub fn close(
    paths: &AppPaths,
    dir: &Path,
    cancel: &AtomicBool,
    wait: bool,
    limit: Option<Duration>,
    notify: &mut dyn FnMut(&str, bool),
) -> Result<FileLock, String> {
    let gate = CancelGate::new();
    if cancel.load(Ordering::Acquire) {
        let _ = gate.request_cancel();
    }
    close_inner_typed(
        paths,
        dir,
        || cancel.load(Ordering::Acquire) || gate.is_cancelled(),
        wait,
        limit,
        notify,
    )
    .map_err(CloseError::into_message)
}

/// Same as [`close`], using a [`CancelGate`] as the cancellation signal.
pub fn close_with_gate(
    paths: &AppPaths,
    dir: &Path,
    gate: &CancelGate,
    wait: bool,
    limit: Option<Duration>,
    notify: &mut dyn FnMut(&str, bool),
) -> Result<FileLock, String> {
    close_app(paths, dir, gate, wait, limit, notify).map_err(CloseError::into_message)
}

#[derive(Debug, PartialEq, Eq)]
enum Holder {
    /// It was free, and now it is ours, alone.
    Us,
    /// Another setup or an uninstall has it alone.
    Setup,
    /// Windows of the app share it.
    Windows,
}

/// Tells an open app from another setup. Being able to share the lock once is
/// no proof of an open app: a setup may have ended after the first of the two
/// tries, or another waiting setup may be trying too. So the app must be seen
/// several times in a row. `between` runs between the two tries, for tests.
fn who_has_it(lock: &fs::File, mut between: impl FnMut()) -> io::Result<Holder> {
    for attempt in 0..5 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(50));
        }
        match lock.try_lock() {
            Ok(()) => return Ok(Holder::Us),
            Err(fs::TryLockError::WouldBlock) => {}
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        between();
        match lock.try_lock_shared() {
            Ok(()) => lock.unlock()?,
            Err(fs::TryLockError::WouldBlock) => return Ok(Holder::Setup),
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
    Ok(Holder::Windows)
}

fn close_inner_typed(
    paths: &AppPaths,
    dir: &Path,
    cancelled: impl Fn() -> bool,
    wait: bool,
    limit: Option<Duration>,
    notify: &mut dyn FnMut(&str, bool),
) -> Result<FileLock, CloseError> {
    let started = Instant::now();
    let lock = paths
        .lock(dir)
        .map_err(|e| CloseError::Other(e.to_string()))?;
    let mut asking: Option<FileLock> = None;
    let closing_msg = format!(
        "Closing {}. If an editor is open in {}, save or cancel it.",
        paths.app_name, paths.app_name
    );

    while let Err(e) = lock.try_lock() {
        if let fs::TryLockError::Error(err) = e {
            return Err(CloseError::Other(err.to_string()));
        }
        if limit.is_some_and(|d| started.elapsed() >= d) {
            return Err(CloseError::TimedOut(format!(
                "Timed out waiting for {} to close.",
                paths.app_name
            )));
        }
        if !wait {
            match who_has_it(&lock, || {}).map_err(|e| CloseError::Other(e.to_string()))? {
                Holder::Us => break,
                Holder::Windows => {
                    return Err(CloseError::AppOpen(format!(
                        "Close {} before installing.",
                        paths.app_name
                    )));
                }
                // It is about to end.
                Holder::Setup => {}
            }
            if cancelled() {
                return Err(CloseError::Cancelled);
            }
            if started.elapsed() >= SETUP_WAIT {
                return Err(CloseError::Other(already_running(&paths.app_name)));
            }
            notify(
                &format!("Waiting for another {} setup to finish...", paths.app_name),
                true,
            );
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        if cancelled() {
            return Err(CloseError::Cancelled);
        }
        if asking.is_none() {
            let request = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(paths.quit_request(dir))
                .map_err(|e| CloseError::Other(e.to_string()))?;
            match request.try_lock() {
                Ok(()) => asking = Some(FileLock::new(request)),
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(err)) => {
                    return Err(CloseError::Other(err.to_string()));
                }
            }
        }
        notify(&closing_msg, true);
        for _ in 0..14 {
            if cancelled() {
                return Err(CloseError::Cancelled);
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
    drop(asking);
    Ok(FileLock::new(lock))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_refuses_immediately_when_wait_is_false() {
        let paths = AppPaths::bareed();
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("current");
        fs::create_dir_all(&current).unwrap();
        let held = paths.lock(&current).unwrap();
        held.lock_shared().unwrap();
        let err = close(
            &paths,
            &current,
            &AtomicBool::new(false),
            false,
            None,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err, "Close Bareed before installing.");
    }

    #[test]
    fn close_waits_for_another_setup_but_not_for_the_app() {
        let paths = AppPaths::bareed();
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("current");
        fs::create_dir_all(&current).unwrap();
        let held = paths.lock(&current).unwrap();
        held.try_lock().unwrap();
        // The other setup ends once this one says that it waits.
        let mut held = Some(held);
        let mut said = Vec::new();
        let gate = CancelGate::new();
        let lock = close_app(&paths, &current, &gate, false, None, &mut |text, _| {
            said.push(text.to_owned());
            if let Some(held) = held.take() {
                held.unlock().unwrap();
            }
        });
        lock.unwrap();
        said.dedup();
        assert_eq!(said, ["Waiting for another Bareed setup to finish..."]);
    }

    #[test]
    fn a_setup_that_ends_between_the_two_tries_is_not_an_open_app() {
        let paths = AppPaths::bareed();
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("current");
        let open = || paths.lock(&current).unwrap();

        // It ends, and nobody has the lock.
        let setup = open();
        setup.try_lock().unwrap();
        let ours = open();
        let holder = who_has_it(&ours, || setup.unlock().unwrap()).unwrap();
        assert_eq!(holder, Holder::Us);
        assert!(matches!(
            setup.try_lock_shared(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(ours);

        // It goes on.
        setup.try_lock().unwrap();
        assert_eq!(who_has_it(&open(), || {}).unwrap(), Holder::Setup);
        setup.unlock().unwrap();

        // Windows of the app stay.
        let window = open();
        window.try_lock_shared().unwrap();
        assert_eq!(who_has_it(&open(), || {}).unwrap(), Holder::Windows);
    }

    #[test]
    fn close_times_out_when_app_holds_lock() {
        let paths = AppPaths::bareed();
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("current");
        fs::create_dir_all(&current).unwrap();
        let held = paths.lock(&current).unwrap();
        held.lock_shared().unwrap();
        let err = close(
            &paths,
            &current,
            &AtomicBool::new(false),
            true,
            Some(Duration::from_millis(40)),
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err, "Timed out waiting for Bareed to close.");
    }

    #[test]
    fn close_cancels_and_releases_quit_request_lock() {
        let paths = AppPaths::bareed();
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("current");
        fs::create_dir_all(&current).unwrap();
        let held = paths.lock(&current).unwrap();
        held.lock_shared().unwrap();
        let cancel = AtomicBool::new(false);
        let mut saw_notify = false;
        let err = close(&paths, &current, &cancel, true, None, &mut |msg, stop| {
            assert!(msg.contains("Closing Bareed"));
            assert!(stop);
            saw_notify = true;
            cancel.store(true, Ordering::Release);
        })
        .unwrap_err();
        assert!(saw_notify);
        assert_eq!(err, CANCELLED);
        // Quit request lock must be released once close() returns.
        let probe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(paths.quit_request(&current))
            .unwrap();
        probe
            .try_lock_shared()
            .expect("quit lock should be released");
    }

    #[test]
    fn cancel_gate_enforces_exclusive_preparing_transitions() {
        let gate = CancelGate::new();
        assert!(!gate.is_cancelled());
        assert!(!gate.is_committing());
        assert!(gate.request_cancel());
        assert!(gate.is_cancelled());
        assert!(!gate.begin_commit());
        assert!(!gate.is_committing());

        gate.reset();
        assert!(gate.begin_commit());
        assert!(gate.is_committing());
        assert!(!gate.request_cancel());
        assert!(!gate.is_cancelled());
    }

    #[test]
    fn close_succeeds_once_running_app_observes_quit_request_and_drops_lock() {
        let paths = AppPaths::bareed();
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("current");
        fs::create_dir_all(&current).unwrap();
        let held = paths.lock(&current).unwrap();
        held.lock_shared().unwrap();
        let quit_path = paths.quit_request(&current);
        let releaser = thread::spawn(move || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(5) {
                if let Ok(f) = fs::File::open(&quit_path)
                    && matches!(f.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
                {
                    drop(held);
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            false
        });
        let _exclusive = close(
            &paths,
            &current,
            &AtomicBool::new(false),
            true,
            Some(Duration::from_secs(5)),
            &mut |_, _| {},
        )
        .unwrap();
        assert!(releaser.join().unwrap());
    }
}
