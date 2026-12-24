// SPDX-License-Identifier: MPL-2.0
//! The end of the session: the computer shuts down or restarts, or the person
//! signs out. And Quit on macOS, from the Dock or while Settings or help is
//! the active window.
//!
//! None of these close the window the usual way, so the app never gets to ask
//! about unsaved changes. When the session ends there is no time for a
//! question: the app writes its recovery copy at once and the next start
//! offers it. Quit does have time, and goes the way of the close button.
//!
//! - Windows: `WM_QUERYENDSESSION` and `WM_ENDSESSION`, heard in a subclass of
//!   the window. The app's one filter for window events stays free.
//! - macOS: `applicationShouldTerminate:`. The window toolkit has no such
//!   method in its app delegate, so it is added there; one that is there
//!   already is left as it is.
//! - macOS and Linux: `SIGTERM` and `SIGHUP`, which end an app from outside.
//!   Not every Linux desktop sends one before it takes the display away. The
//!   copies made while the person works are what counts there.
use slint::ComponentHandle;

/// Which end it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// The computer or the system does not wait.
    Session,
    /// The person wants to leave the app.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Quit,
}

/// What a window did about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Did {
    /// The window is not there any more.
    Gone,
    /// It is not on screen, so it can neither ask nor close.
    Hidden,
    Done,
}

type Window = std::rc::Rc<dyn Fn(End) -> Did>;

/// Hear about the end of the session, for the window of `ui`. Call it once for
/// each window with a document, on the thread of the windows.
///
/// `keep` has a copy of all unsaved work when it returns, also when the last
/// one was made a moment ago (`recovery::Recovery::copy_now`). It asks nothing.
/// It can run in the middle of a command of the app, so it borrows with
/// `try_borrow`; it can run twice, and the app can go on after it.
///
/// On macOS a Quit that would end the app without a question goes to this
/// window as [`window::act(ui, "close")`](crate::window::act) instead: to the
/// app's own `on_close_requested`, which asks or closes.
pub fn install<C: ComponentHandle + 'static>(ui: &C, keep: impl Fn(&C) + 'static) {
    let weak = ui.as_weak();
    let window: Window = std::rc::Rc::new(move |end| {
        let Some(ui) = weak.upgrade() else {
            return Did::Gone;
        };
        if end == End::Session {
            keep(&ui);
            return Did::Done;
        }
        if !ui.window().is_visible() {
            keep(&ui);
            return Did::Hidden;
        }
        crate::window::act(&ui, "close");
        // Settings or help may be over the window that asks.
        let weak = ui.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(1), move || {
            if let Some(ui) = weak.upgrade().filter(|ui| ui.window().is_visible()) {
                front(ui.window());
            }
        });
        Did::Done
    });
    #[cfg(windows)]
    windows::install(ui, window);
    #[cfg(not(windows))]
    app::add(window);
    #[cfg(unix)]
    signals::install();
    #[cfg(target_os = "macos")]
    macos::install();
}

fn front(window: &slint::Window) {
    use slint::winit_030::WinitWindowAccessor;
    window.with_winit_window(|w| {
        w.set_minimized(false);
        w.focus_window();
    });
}

#[cfg(windows)]
mod windows {
    use super::{End, Window};
    use slint::ComponentHandle;
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::rc::Rc;
    use windows_sys::Win32::{
        Foundation::HWND,
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{WM_ENDSESSION, WM_NCDESTROY, WM_QUERYENDSESSION},
        },
    };

    /// Not the one of `snap`.
    const ID: usize = 2;

    pub(super) fn install<C: ComponentHandle + 'static>(ui: &C, tell: Window) {
        let weak = ui.as_weak();
        // The native window may only exist once the event loop runs.
        let _ = slint::spawn_local(async move {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(window) = ui.window().winit_window().await else {
                return;
            };
            let Ok(handle) = window.window_handle() else {
                return;
            };
            let RawWindowHandle::Win32(handle) = handle.as_raw() else {
                return;
            };
            let data = Box::into_raw(Box::new(tell));
            // SAFETY: `data` is a live allocation handed to the subclass, which
            // frees it on WM_NCDESTROY; on failure we free it here.
            unsafe {
                if SetWindowSubclass(handle.hwnd.get() as HWND, Some(callback), ID, data as usize)
                    == 0
                {
                    drop(Box::from_raw(data));
                }
            }
        });
    }

    unsafe extern "system" fn callback(
        hwnd: HWND,
        msg: u32,
        w: usize,
        l: isize,
        id: usize,
        data: usize,
    ) -> isize {
        // SAFETY: the subclass owns this allocation on the UI thread until
        // WM_NCDESTROY, and every call below runs on that thread.
        unsafe {
            let data = data as *mut Window;
            match msg {
                WM_NCDESTROY => {
                    RemoveWindowSubclass(hwnd, Some(callback), id);
                    drop(Box::from_raw(data));
                }
                // Windows asks every window first and then says that it is so.
                // Another program can still stop it in between, and the app
                // goes on. So the second one copies what was typed since.
                WM_QUERYENDSESSION => {
                    let window = Rc::clone(&*data);
                    window(End::Session);
                }
                WM_ENDSESSION if w != 0 => {
                    let window = Rc::clone(&*data);
                    window(End::Session);
                }
                _ => {}
            }
            // The usual answer to the question is yes.
            DefSubclassProc(hwnd, msg, w, l)
        }
    }
}

/// The windows of the app, where the system tells the app and not a window.
#[cfg(not(windows))]
mod app {
    use super::{Did, End, Window};
    use std::{cell::RefCell, rc::Rc};

    thread_local! {
        static WINDOWS: RefCell<Vec<Window>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn add(window: Window) {
        WINDOWS.with_borrow_mut(|windows| windows.push(window));
    }

    /// Tell every window that is still there. Whether one of them took it.
    pub(super) fn tell(end: End) -> bool {
        // A window may come or go while it is told, so nothing is borrowed.
        let windows = WINDOWS.with_borrow(Clone::clone);
        let did: Vec<Did> = windows.iter().map(|window| window(end)).collect();
        let gone = |window: &Window| {
            let mut told = windows.iter().zip(&did);
            told.any(|(one, did)| *did == Did::Gone && Rc::ptr_eq(one, window))
        };
        WINDOWS.with_borrow_mut(|all| all.retain(|window| !gone(window)));
        did.contains(&Did::Done)
    }
}

#[cfg(unix)]
mod signals {
    use super::{End, app};
    use std::{
        io::Read,
        os::{fd::IntoRawFd, unix::net::UnixStream},
        sync::{
            Once,
            atomic::{AtomicI32, Ordering},
            mpsc,
        },
    };

    static TELL: AtomicI32 = AtomicI32::new(-1);

    /// Only what a signal handler may do: one byte to the thread that waits.
    extern "C" fn told(signal: libc::c_int) {
        let byte = signal as u8;
        // SAFETY: `write` may be called here, and the byte lives long enough.
        unsafe {
            libc::write(TELL.load(Ordering::Relaxed), (&raw const byte).cast(), 1);
        }
    }

    pub(super) fn install() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let Ok((mut hear, tell)) = UnixStream::pair() else {
                return;
            };
            let waits = std::thread::Builder::new()
                .name("end of session".into())
                .spawn(move || {
                    let mut byte = [0];
                    if hear.read_exact(&mut byte).is_ok() {
                        end(byte[0].into());
                    }
                });
            if waits.is_err() {
                return;
            }
            // Open for as long as the app runs.
            TELL.store(tell.into_raw_fd(), Ordering::Relaxed);
            for signal in [libc::SIGTERM, libc::SIGHUP] {
                // SAFETY: `told` does nothing but write, and the structure is
                // whole. A signal that is ignored, as under `nohup`, stays so.
                unsafe {
                    let mut now: libc::sigaction = std::mem::zeroed();
                    if libc::sigaction(signal, std::ptr::null(), &mut now) != 0
                        || now.sa_sigaction != libc::SIG_DFL
                    {
                        continue;
                    }
                    let told: extern "C" fn(libc::c_int) = told;
                    let mut ours: libc::sigaction = std::mem::zeroed();
                    ours.sa_sigaction = told as usize;
                    ours.sa_flags = libc::SA_RESTART;
                    libc::sigemptyset(&mut ours.sa_mask);
                    libc::sigaction(signal, &ours, std::ptr::null_mut());
                }
            }
        });
    }

    /// Let the windows write their copies, and then end as the signal says.
    fn end(signal: libc::c_int) {
        let (done, wait) = mpsc::channel();
        let told = slint::invoke_from_event_loop(move || {
            app::tell(End::Session);
            let _ = done.send(());
        });
        if told.is_ok() {
            // A window that does not answer any more has its older copy.
            let _ = wait.recv_timeout(std::time::Duration::from_secs(15));
        }
        // SAFETY: plain calls. Whoever sent the signal learns that it worked.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
            libc::_exit(128 + signal);
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{End, app};
    use objc2::{
        class, ffi, msg_send,
        runtime::{AnyClass, AnyObject, Imp, Sel},
        sel,
    };
    use std::sync::Once;

    // NSApplicationTerminateReply.
    const CANCEL: usize = 0;
    const NOW: usize = 1;

    const fn code(letters: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*letters)
    }

    /// Why the system ends the app: `kAEQuitReason`.
    const REASON: u32 = code(b"why?");
    /// Its values for signing out, restarting and shutting down, each with and
    /// without a question of the system before it.
    const SESSION: [u32; 6] = [
        code(b"logo"),
        code(b"rlgo"),
        code(b"rrst"),
        code(b"rest"),
        code(b"rsdn"),
        code(b"shut"),
    ];

    pub(super) fn is_session(reason: u32) -> bool {
        SESSION.contains(&reason)
    }

    /// The reason in the message that ends the app now, or 0. Quit from the
    /// Dock and from a menu have none.
    fn reason() -> u32 {
        // SAFETY: these methods exist on every macOS, on the main thread and
        // with these types, and a message to nil gives 0.
        unsafe {
            let manager: *mut AnyObject =
                msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
            if manager.is_null() {
                return 0;
            }
            let event: *mut AnyObject = msg_send![manager, currentAppleEvent];
            if event.is_null() {
                return 0;
            }
            let why: *mut AnyObject = msg_send![event, attributeDescriptorForKeyword: REASON];
            if why.is_null() {
                return 0;
            }
            // Written as an enumeration, or as a type.
            let value: u32 = msg_send![why, enumCodeValue];
            if value != 0 {
                return value;
            }
            msg_send![why, typeCodeValue]
        }
    }

    extern "C-unwind" fn should_terminate(
        _delegate: *mut AnyObject,
        _name: Sel,
        _app: *mut AnyObject,
    ) -> usize {
        if is_session(reason()) {
            // The system does not wait long, and a question would stop it.
            app::tell(End::Session);
            return NOW;
        }
        // After this returns: the question belongs into the loop of the app.
        // Without a window that could ask, the app has its copies.
        let later = slint::invoke_from_event_loop(|| {
            if !app::tell(End::Quit) {
                let _ = slint::quit_event_loop();
            }
        });
        if later.is_ok() { CANCEL } else { NOW }
    }

    pub(super) fn install() {
        static ONCE: Once = Once::new();
        // The toolkit sets its delegate before the event loop starts.
        ONCE.call_once(|| {
            if !add() {
                eprintln!("Quit from the Dock cannot ask about unsaved changes.");
            }
        });
    }

    /// Give the delegate of the app a method that it does not have.
    fn add() -> bool {
        let name = sel!(applicationShouldTerminate:);
        // SAFETY: plain messages with the types of AppKit. The method is added
        // under a name that the class does not know, with the types that belong
        // to it: an integer from an object, a selector and an object. Nothing
        // that is there is replaced.
        unsafe {
            let shared: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let delegate: *mut AnyObject = msg_send![shared, delegate];
            if delegate.is_null() {
                return false;
            }
            let known: bool = msg_send![delegate, respondsToSelector: name];
            if known {
                return false;
            }
            let class: *const AnyClass = ffi::object_getClass(delegate);
            let method: extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize =
                should_terminate;
            ffi::class_addMethod(
                class.cast_mut(),
                name,
                std::mem::transmute::<
                    extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize,
                    Imp,
                >(method),
                c"Q@:@".as_ptr(),
            )
            .as_bool()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_the_end_of_the_session_is_not_asked_about() {
            assert!(is_session(code(b"logo")) && is_session(0x7368_7574));
            assert!(!is_session(0) && !is_session(code(b"quia")));
        }
    }
}
