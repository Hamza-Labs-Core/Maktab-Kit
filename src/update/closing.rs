// SPDX-License-Identifier: MPL-2.0
//! Cooperative app closing and Windows file-handle settle retries shared by
//! setup and uninstallers.
//!
//! Generalizes Bareed's `packaging/closing.rs`: setup asks a running app to
//! close by holding an exclusive lock on `<parent>/.<stem>-quit` while waiting
//! for the app to release its shared lock on `<parent>/.<stem>-install.lock`.
//! If setup exits or cancels, the OS immediately drops the lock, so a stale
//! quit file can never close a freshly launched app.

use super::install_paths::{AppPaths, SETTLE_DELAY, SETTLE_RETRIES};
use std::{
    fs, io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

/// Standard cancellation message returned when the user cancels while waiting.
pub const CANCELLED: &str = "Installation cancelled";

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
                thread::sleep(SETTLE_DELAY);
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
) -> Result<fs::File, String> {
    let started = Instant::now();
    let lock = paths.lock(dir).map_err(|e| e.to_string())?;
    let cancelled = || cancel.load(Ordering::Acquire);
    let mut asking: Option<fs::File> = None;
    let closing_msg = format!(
        "Closing {}. If an editor is open in {}, save or cancel it.",
        paths.app_name, paths.app_name
    );

    while let Err(e) = lock.try_lock() {
        if let fs::TryLockError::Error(err) = e {
            return Err(err.to_string());
        }
        if limit.is_some_and(|d| started.elapsed() >= d) {
            return Err(format!(
                "Timed out waiting for {} to close.",
                paths.app_name
            ));
        }
        if !wait {
            return Err(format!("Close {} before installing.", paths.app_name));
        }
        if cancelled() {
            return Err(CANCELLED.into());
        }
        if asking.is_none() {
            let request = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(paths.quit_request(dir))
                .map_err(|e| e.to_string())?;
            match request.try_lock() {
                Ok(()) => asking = Some(request),
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(err)) => return Err(err.to_string()),
            }
        }
        notify(&closing_msg, true);
        for _ in 0..14 {
            if cancelled() {
                return Err(CANCELLED.into());
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
    drop(asking);
    Ok(lock)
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
