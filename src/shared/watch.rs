// SPDX-License-Identifier: MPL-2.0
//! Waiting for the shared settings to change without looking at them over and
//! over: the thread sleeps in `WaitForMultipleObjects` (Windows), `poll` on
//! inotify (Linux) or `kevent` (macOS) until the folder changes.
use super::{Choices, NotRead, Store, Theme, system};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Where the system cannot tell about changes (some network homes), the tiny
/// file is read this often instead.
const LOOK_AGAIN: Duration = Duration::from_secs(2);
/// A file that could not be read is tried again after this, then twice that,
/// up to [`LOOK_AGAIN`].
const SOON: Duration = Duration::from_millis(250);
/// How often the system's theme is asked for where the system does not tell
/// about a new one: a small program each time, off the UI thread.
const THEME_AGAIN: Duration = Duration::from_secs(10);

type Changed = Box<dyn Fn(Option<Choices>, Option<bool>) -> bool + Send>;

pub(super) enum Woken {
    Stop,
    Changed,
    TimedOut,
}

/// Follows the shared settings until it is dropped.
#[must_use = "dropping it ends the watching"]
pub struct Watch {
    stop: Option<imp::Stop>,
    thread: Option<JoinHandle<()>>,
    /// How often the thread woke up.
    woken: Arc<AtomicU32>,
}

impl Watch {
    pub(super) fn start(store: Store, changed: Changed) -> Self {
        let woken = Arc::new(AtomicU32::new(0));
        let mut watch = Self {
            stop: None,
            thread: None,
            woken: woken.clone(),
        };
        // Without a thread or a way to end it the app runs on, and sees the
        // changes of the others at its next start.
        let Ok((stop, stopped)) = imp::stop() else {
            return watch;
        };
        // Watch first, read second: nothing is missed in between.
        let mut waiter = imp::Waiter::new(store.folder(), stopped);
        let first = store.read();
        // Opening the file again is not a change of the folder, so nobody
        // would tell: a file that cannot be read now is tried again.
        let mut again = matches!(first, Err(NotRead::Unreadable(_))).then_some(SOON);
        let mut last = first.ok();
        let run = move || {
            let mut pending = false;
            let mut dark = follows_system(last).then(system::dark);
            let mut asked = Instant::now();
            loop {
                let idle = (!waiter.told()).then_some(LOOK_AGAIN);
                let ask = (!cfg!(windows) && follows_system(last))
                    .then(|| THEME_AGAIN.saturating_sub(asked.elapsed()));
                let timeout = [again, idle, ask].into_iter().flatten().min();
                match waiter.wait(timeout) {
                    Woken::Stop => return,
                    Woken::Changed => again = None,
                    Woken::TimedOut => {}
                }
                woken.fetch_add(1, Ordering::Relaxed);
                let read = store.read();
                let retry = matches!(read, Err(NotRead::Unreadable(_)));
                if let Ok(now) = read
                    && last != Some(now)
                {
                    last = Some(now);
                    pending = true;
                }
                if !follows_system(last) {
                    dark = None;
                } else if cfg!(windows) || dark.is_none() || asked.elapsed() >= THEME_AGAIN {
                    let now = Some(system::dark());
                    asked = Instant::now();
                    pending |= dark != now;
                    dark = now;
                }
                if pending {
                    pending = !changed(last, dark);
                }
                again = (retry || pending)
                    .then(|| again.map_or(SOON, |last| (last * 2).min(LOOK_AGAIN)));
            }
        };
        watch.thread = std::thread::Builder::new()
            .name("maktab-settings".into())
            .spawn(run)
            .ok();
        watch.stop = Some(stop);
        watch
    }

    /// How often the watching thread has woken up, to check that it rests
    /// while nothing changes.
    pub fn wakeups(&self) -> u32 {
        self.woken.load(Ordering::Relaxed)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.stop();
        }
        // A watch can be dropped from its own callback.
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
            && imp::ended(&thread)
        {
            let _ = thread.join();
        }
    }
}

fn follows_system(choices: Option<Choices>) -> bool {
    choices.unwrap_or_default().values().theme == Theme::System
}

fn millis(timeout: Option<Duration>) -> Option<u32> {
    timeout.map(|t| u32::try_from(t.as_millis()).unwrap_or(u32::MAX - 1))
}

#[cfg(windows)]
mod imp {
    use super::{Woken, io, millis};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FindCloseChangeNotification,
        FindFirstChangeNotificationW, FindNextChangeNotification,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_NOTIFY, REG_NOTIFY_CHANGE_LAST_SET,
        REG_NOTIFY_THREAD_AGNOSTIC, RegCloseKey, RegNotifyChangeKeyValue, RegOpenKeyExW,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
    };
    use windows_sys::w;

    /// Wait for the thread, which was told to stop. False when the system
    /// ended it: when a program ends, Windows stops its other threads before
    /// the last values are dropped, and `join` panics on such a thread.
    pub fn ended(thread: &JoinHandle<()>) -> bool {
        // SAFETY: the handle is open for as long as `thread`.
        unsafe { WaitForSingleObject(thread.as_raw_handle(), INFINITE) };
        thread.is_finished()
    }

    pub struct Stop(Arc<OwnedHandle>);
    pub type Stopped = Arc<OwnedHandle>;

    fn event() -> io::Result<OwnedHandle> {
        // SAFETY: no attributes and no name; the handle is ours to close.
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh event handle that nothing else owns.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    pub fn stop() -> io::Result<(Stop, Stopped)> {
        let event = Arc::new(event()?);
        Ok((Stop(event.clone()), event))
    }

    impl Stop {
        pub fn stop(self) {
            // SAFETY: the event is open for as long as `self`.
            unsafe { SetEvent(self.0.as_raw_handle()) };
        }
    }

    struct Folder(HANDLE);

    impl Drop for Folder {
        fn drop(&mut self) {
            // SAFETY: the handle came from FindFirstChangeNotificationW.
            unsafe { FindCloseChangeNotification(self.0) };
        }
    }

    /// The registry key with the system's theme, and the event it sets.
    struct Look {
        key: HKEY,
        event: OwnedHandle,
    }

    impl Look {
        fn open() -> Option<Self> {
            let event = event().ok()?;
            let mut key = std::ptr::null_mut();
            // SAFETY: the name ends in a zero and `key` takes the result.
            let status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
                    0,
                    KEY_NOTIFY,
                    &raw mut key,
                )
            };
            if status != 0 {
                return None;
            }
            let look = Self { key, event };
            look.arm().then_some(look)
        }

        fn arm(&self) -> bool {
            // SAFETY: key and event are open for as long as `self`.
            unsafe {
                RegNotifyChangeKeyValue(
                    self.key,
                    0,
                    REG_NOTIFY_CHANGE_LAST_SET | REG_NOTIFY_THREAD_AGNOSTIC,
                    self.event.as_raw_handle(),
                    1,
                ) == 0
            }
        }
    }

    impl Drop for Look {
        fn drop(&mut self) {
            // SAFETY: the key came from RegOpenKeyExW.
            unsafe { RegCloseKey(self.key) };
        }
    }

    pub struct Waiter {
        stopped: Stopped,
        folder: Option<Folder>,
        look: Option<Look>,
    }
    // SAFETY: the handles are used by the one thread that owns the waiter;
    // none of them belongs to the thread that made it.
    unsafe impl Send for Waiter {}

    impl Waiter {
        pub fn new(folder: &Path, stopped: Stopped) -> Self {
            let path: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
            // SAFETY: the path ends in a zero.
            let handle = unsafe {
                FindFirstChangeNotificationW(
                    path.as_ptr(),
                    0,
                    FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE,
                )
            };
            Self {
                stopped,
                folder: (handle != INVALID_HANDLE_VALUE && !handle.is_null())
                    .then(|| Folder(handle)),
                look: Look::open(),
            }
        }

        /// The system tells about changes of the folder.
        pub fn told(&self) -> bool {
            self.folder.is_some()
        }

        pub fn wait(&mut self, timeout: Option<Duration>) -> Woken {
            // The stop event is first: it wins when several are set.
            let mut handles = vec![self.stopped.as_raw_handle()];
            handles.extend(self.folder.as_ref().map(|f| f.0));
            handles.extend(self.look.as_ref().map(|l| l.event.as_raw_handle()));
            // SAFETY: every handle is open for as long as `self`.
            let result = unsafe {
                WaitForMultipleObjects(
                    handles.len() as u32,
                    handles.as_ptr(),
                    0,
                    millis(timeout).unwrap_or(INFINITE),
                )
            };
            if result == WAIT_TIMEOUT {
                return Woken::TimedOut;
            }
            // Never turn a broken handle into a busy loop.
            if result == WAIT_FAILED {
                return Woken::Stop;
            }
            let woken = handles.get((result - WAIT_OBJECT_0) as usize).copied();
            if woken == Some(self.stopped.as_raw_handle()) {
                return Woken::Stop;
            }
            if let Some(folder) = &self.folder
                && woken == Some(folder.0)
            {
                // SAFETY: the handle is open for as long as `folder`.
                if unsafe { FindNextChangeNotification(folder.0) } == 0 {
                    self.folder = None;
                }
            } else if self.look.as_ref().is_some_and(|look| !look.arm()) {
                self.look = None;
            }
            Woken::Changed
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::{Woken, io, millis};
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::thread::JoinHandle;
    use std::time::Duration;

    /// The other threads run until the program has ended: `join` can wait.
    pub fn ended(_: &JoinHandle<()>) -> bool {
        true
    }

    pub struct Stop(UnixStream);
    pub type Stopped = UnixStream;

    pub fn stop() -> io::Result<(Stop, Stopped)> {
        let (ours, theirs) = UnixStream::pair()?;
        Ok((Stop(ours), theirs))
    }

    impl Stop {
        pub fn stop(mut self) {
            // Closing the other end wakes the thread even if this fails.
            let _ = self.0.write_all(&[1]);
        }
    }

    pub struct Waiter {
        stopped: Stopped,
        folder: Option<Folder>,
    }

    impl Waiter {
        pub fn new(folder: &Path, stopped: Stopped) -> Self {
            Self {
                stopped,
                folder: Folder::open(folder).ok(),
            }
        }

        /// The system tells about changes of the folder.
        pub fn told(&self) -> bool {
            self.folder.is_some()
        }

        pub fn wait(&mut self, timeout: Option<Duration>) -> Woken {
            let watched = |fd: RawFd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // `poll` passes over a negative descriptor.
            let folder = self.folder.as_ref().map_or(-1, |f| f.events.as_raw_fd());
            let mut fds = [watched(self.stopped.as_raw_fd()), watched(folder)];
            let timeout = millis(timeout).map_or(-1, |ms| ms as i32);
            // SAFETY: `fds` holds two entries with descriptors that stay open.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
            if fds[0].revents != 0 {
                return Woken::Stop;
            }
            match ready {
                0 => Woken::TimedOut,
                // A signal: the caller looks at the file and waits again.
                n if n < 0 => match io::Error::last_os_error().kind() {
                    io::ErrorKind::Interrupted => Woken::TimedOut,
                    _ => Woken::Stop,
                },
                _ => {
                    if self.folder.as_ref().is_some_and(|f| !f.take()) {
                        self.folder = None;
                    }
                    Woken::Changed
                }
            }
        }
    }

    fn owned(fd: RawFd) -> io::Result<OwnedFd> {
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh descriptor that nothing else owns.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    struct Folder {
        events: OwnedFd,
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    impl Folder {
        fn open(path: &Path) -> io::Result<Self> {
            use std::os::unix::ffi::OsStrExt;
            // SAFETY: takes flags only.
            let events =
                owned(unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) })?;
            let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
            // SAFETY: the descriptor is open and the path ends in a zero.
            let watch = unsafe {
                libc::inotify_add_watch(
                    events.as_raw_fd(),
                    path.as_ptr(),
                    libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE,
                )
            };
            if watch < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { events })
        }

        /// Empty the queue. False when the folder is gone.
        fn take(&self) -> bool {
            let mut buffer = [0u8; 4096];
            let mut there = true;
            loop {
                // SAFETY: reads at most the length of the buffer into it.
                let read = unsafe {
                    libc::read(
                        self.events.as_raw_fd(),
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                    )
                };
                let Ok(read) = usize::try_from(read) else {
                    return there;
                };
                if read == 0 {
                    return false;
                }
                // Each event: i32 watch, u32 mask, u32 cookie, u32 length of
                // the name after it.
                let mut at = 0;
                while at + 16 <= read {
                    let field = |i: usize| {
                        u32::from_ne_bytes(buffer[at + i..at + i + 4].try_into().unwrap())
                    };
                    there &= field(4) & libc::IN_IGNORED == 0;
                    at += 16 + field(12) as usize;
                }
            }
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    struct Folder {
        events: OwnedFd,
        _folder: std::fs::File,
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    impl Folder {
        fn open(path: &Path) -> io::Result<Self> {
            let folder = std::fs::File::open(path)?;
            // SAFETY: takes nothing.
            let events = owned(unsafe { libc::kqueue() })?;
            // SAFETY: takes a descriptor and flags.
            unsafe { libc::fcntl(events.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
            // SAFETY: all zeroes is a valid kevent.
            let mut change: libc::kevent = unsafe { std::mem::zeroed() };
            change.ident = folder.as_raw_fd() as libc::uintptr_t;
            change.filter = libc::EVFILT_VNODE;
            change.flags = libc::EV_ADD | libc::EV_CLEAR;
            change.fflags = libc::NOTE_WRITE | libc::NOTE_DELETE;
            // SAFETY: one change in, no events out.
            let added = unsafe {
                libc::kevent(
                    events.as_raw_fd(),
                    &raw const change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            if added < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                events,
                _folder: folder,
            })
        }

        /// Empty the queue. False when the folder is gone.
        fn take(&self) -> bool {
            // SAFETY: all zeroes is a valid kevent.
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            let now = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: no changes in, at most one event out, no waiting.
            let read = unsafe {
                libc::kevent(
                    self.events.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    &raw mut event,
                    1,
                    &raw const now,
                )
            };
            read >= 0 && event.fflags & libc::NOTE_DELETE == 0
        }
    }
}
