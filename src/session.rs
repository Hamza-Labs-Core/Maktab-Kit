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
use std::{
    cell::Cell,
    io::Write as _,
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
    time::{Duration, Instant},
};

/// How long one message about the end of the session may take, for all windows
/// of the app together. Windows calls a program hung after five seconds. It
/// sends two messages, and each has this time: between them the person may
/// answer the question of another program, and type.
///
/// A signal leaves more, since the program ends itself after it: up to
/// [`SIGNAL`].
pub const TIME: Duration = Duration::from_secs(3);

/// How long an app may take that `SIGTERM` or `SIGHUP` ends. Systems wait 20
/// seconds or more before they end it by force.
pub const SIGNAL: Duration = Duration::from_secs(14);

/// The end of the session comes again when another program has stopped it. After
/// this long it is a new one.
const ANOTHER: Duration = Duration::from_secs(30);

/// What the system says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum Message {
    /// The session may end. Only Windows says that.
    Question,
    /// It ends.
    End,
}

type Clock = Cell<Option<Instant>>;

thread_local! {
    /// When the time for each message about the end of this session is over.
    static OVER: [Clock; 2] = const { [Cell::new(None), Cell::new(None)] };
}

/// What is left of the time for this message. The first window that asks
/// starts it.
fn time_left(message: Message) -> Duration {
    let now = Instant::now();
    OVER.with(|clocks| {
        // All windows are asked before the first one hears of the end. So this
        // is about another end, and the app lived through the last one: an
        // installer closes apps that way too.
        if message == Message::Question && clocks[Message::End as usize].get().is_some() {
            start_anew();
        }
        let clock = &clocks[message as usize];
        let over = clock.get().filter(|over| now < *over + ANOTHER);
        let over = over.unwrap_or(now + TIME);
        clock.set(Some(over));
        over.saturating_duration_since(now)
    })
}

/// The next message is about another end of the session, or none.
fn start_anew() {
    OVER.with(|clocks| clocks.iter().for_each(|clock| clock.set(None)));
}

/// Say it on standard error, if anyone listens. That may be closed when the
/// session ends, and `eprintln!` would panic: the other windows still have to
/// write their copies.
fn complain(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// How far a window is with closing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
enum Way {
    /// It is not there, or not on screen.
    Closed,
    /// It asks, or saves.
    Closing,
    /// The person goes on working in it.
    Stays,
}

/// A window with a document.
trait Window {
    #[cfg(not(windows))]
    fn is_there(&self) -> bool;
    fn keep(&self, message: Message);
    #[cfg(target_os = "macos")]
    fn close(&self);
    #[cfg(target_os = "macos")]
    fn way(&self) -> Way;
}

struct Of<C: ComponentHandle, K, W> {
    ui: slint::Weak<C>,
    keep: K,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    closing: W,
}

impl<C, K, W> Window for Of<C, K, W>
where
    C: ComponentHandle + 'static,
    K: Fn(&C, Duration) -> bool,
    W: Fn(&C) -> bool,
{
    #[cfg(not(windows))]
    fn is_there(&self) -> bool {
        self.ui.upgrade().is_some()
    }
    fn keep(&self, message: Message) {
        let Some(ui) = self.ui.upgrade() else { return };
        let left = time_left(message);
        // A mistake in one window must not take the copies of the others.
        let kept = catch_unwind(AssertUnwindSafe(|| (self.keep)(&ui, left)));
        if !matches!(kept, Ok(true)) {
            // The end of the session goes on: a program that holds it up is
            // ended by force, or stops a shutdown nobody is there to answer.
            complain("The session ends without a copy of the last unsaved changes.");
        }
    }
    #[cfg(target_os = "macos")]
    fn close(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        crate::window::act(&ui, "close");
        // Settings or help may be over the window that asks.
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(1), move || {
            if let Some(ui) = weak.upgrade().filter(|ui| ui.window().is_visible()) {
                front(ui.window());
            }
        });
    }
    #[cfg(target_os = "macos")]
    fn way(&self) -> Way {
        match self.ui.upgrade().filter(|ui| ui.window().is_visible()) {
            None => Way::Closed,
            Some(ui) if (self.closing)(&ui) => Way::Closing,
            Some(_) => Way::Stays,
        }
    }
}

/// Hear about the end of the session, for the window of `ui`. Call it once for
/// each window with a document, on the thread of the windows.
///
/// `keep` has a copy of all unsaved work when it returns, also when the last
/// one was made a moment ago (`recovery::Recovery::copy_now`). It gets the time
/// that it may take, which is what the other windows have left of [`TIME`], or
/// of [`SIGNAL`] when a signal ends the app, and says whether nothing is missing. If something is, the session ends all the
/// same, on every system: nobody may be there to answer. It asks nothing. It
/// can run in the middle of a command of the app, so it borrows with
/// `try_borrow`: when that fails, the last regular copy is what is left. It can
/// run twice, and the app can go on after it.
///
/// On macOS a Quit that would end the app without a question goes to this
/// window as [`window::act(ui, "close")`](crate::window::act) instead: to the
/// app's own `on_close_requested`, which asks or closes. With several windows
/// the next one is asked once this one is closed. `closing` says whether it
/// still is on that way: the question is open, or its save runs. A window that
/// is neither closed nor on the way stays, and with it all that come after.
pub fn install<C: ComponentHandle + 'static>(
    ui: &C,
    keep: impl Fn(&C, Duration) -> bool + 'static,
    closing: impl Fn(&C) -> bool + 'static,
) {
    let window: Rc<dyn Window> = Rc::new(Of {
        ui: ui.as_weak(),
        keep,
        closing,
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

#[cfg(target_os = "macos")]
fn front(window: &slint::Window) {
    use slint::winit_030::WinitWindowAccessor;
    window.with_winit_window(|w| {
        w.set_minimized(false);
        w.focus_window();
    });
}

#[cfg(windows)]
mod windows {
    use super::{Message, Window, start_anew};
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

    pub(super) fn install<C: ComponentHandle + 'static>(ui: &C, tell: Rc<dyn Window>) {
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
            let data = data as *mut Rc<dyn Window>;
            match msg {
                WM_NCDESTROY => {
                    RemoveWindowSubclass(hwnd, Some(callback), id);
                    drop(Box::from_raw(data));
                }
                // Windows asks every window first and then says that it is so.
                // Another program can still stop it in between, and the app
                // goes on. So the second one copies what was typed since.
                WM_QUERYENDSESSION => Rc::clone(&*data).keep(Message::Question),
                WM_ENDSESSION if w != 0 => Rc::clone(&*data).keep(Message::End),
                WM_ENDSESSION => start_anew(),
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
    #[cfg(target_os = "macos")]
    use super::Way;
    use super::{Message, Window};
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        time::Duration,
    };

    /// Between two looks for windows that are gone. What the app gave for one
    /// can hold its document and the lock of its copy.
    const LOOK: Duration = Duration::from_secs(5);

    thread_local! {
        static WINDOWS: RefCell<Vec<Rc<dyn Window>>> = const { RefCell::new(Vec::new()) };
        static LOOKS: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) fn add(window: Rc<dyn Window>) {
        forget_gone();
        WINDOWS.with_borrow_mut(|windows| windows.push(window));
        if !LOOKS.replace(true) {
            look_later();
        }
    }

    fn look_later() {
        slint::Timer::single_shot(LOOK, || {
            forget_gone();
            if WINDOWS.with_borrow(Vec::is_empty) {
                LOOKS.set(false);
            } else {
                look_later();
            }
        });
    }

    fn forget_gone() {
        let gone: Vec<_> = WINDOWS.with_borrow_mut(|windows| {
            windows
                .extract_if(.., |window| !window.is_there())
                .collect()
        });
        // Not while the list is borrowed: this runs code of the app.
        drop(gone);
    }

    /// Those that are there. One may come or go while another is told, so
    /// nothing stays borrowed.
    fn windows() -> Vec<Rc<dyn Window>> {
        forget_gone();
        WINDOWS.with_borrow(Clone::clone)
    }

    pub(super) fn keep() {
        for window in windows() {
            window.keep(Message::End);
        }
    }

    /// Close one window after the other, as its close button does. Whether
    /// there is any.
    #[cfg(target_os = "macos")]
    pub(super) fn quit() -> bool {
        thread_local! {
            /// A second Quit starts over, and the first one ends.
            static QUIT: Cell<u64> = const { Cell::new(0) };
        }
        fn next(mut windows: std::vec::IntoIter<Rc<dyn Window>>, quit: u64) -> bool {
            for window in windows.by_ref() {
                if window.way() == Way::Closed {
                    // It can neither ask nor close. Nobody hurries a Quit, and
                    // the question of another window may have taken long.
                    super::start_anew();
                    window.keep(Message::End);
                    continue;
                }
                window.close();
                wait(window, windows, quit);
                return true;
            }
            false
        }
        fn wait(window: Rc<dyn Window>, rest: std::vec::IntoIter<Rc<dyn Window>>, quit: u64) {
            slint::Timer::single_shot(Duration::from_millis(100), move || {
                if QUIT.get() != quit {
                    return;
                }
                match window.way() {
                    Way::Closed => {
                        next(rest, quit);
                    }
                    Way::Closing => wait(window, rest, quit),
                    // The person wants to go on, and Quit is off.
                    Way::Stays => {}
                }
            });
        }
        QUIT.set(QUIT.get() + 1);
        next(windows().into_iter(), QUIT.get())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        struct Test {
            there: Rc<Cell<bool>>,
            // Let go with the window.
            _document: Rc<()>,
        }

        impl Window for Test {
            fn is_there(&self) -> bool {
                self.there.get()
            }
            fn keep(&self, _: Message) {}
            #[cfg(target_os = "macos")]
            fn close(&self) {}
            #[cfg(target_os = "macos")]
            fn way(&self) -> Way {
                Way::Stays
            }
        }

        /// Each one gets all of the time, whatever was used before it.
        #[cfg(target_os = "macos")]
        #[test]
        fn windows_out_of_sight_do_not_share_their_time_at_quit() {
            use super::super::{OVER, TIME, time_left};
            use std::time::Instant;

            struct Hidden(Rc<Cell<u32>>);
            impl Window for Hidden {
                fn is_there(&self) -> bool {
                    true
                }
                fn keep(&self, message: Message) {
                    assert!(time_left(message) > TIME / 2);
                    OVER.with(|clocks| clocks[message as usize].set(Some(Instant::now())));
                    self.0.set(self.0.get() + 1);
                }
                fn close(&self) {
                    unreachable!("it is not on screen")
                }
                fn way(&self) -> Way {
                    Way::Closed
                }
            }
            i_slint_backend_testing::init_no_event_loop();
            let kept = Rc::new(Cell::new(0));
            for _ in 0..3 {
                add(Rc::new(Hidden(kept.clone())));
            }
            OVER.with(|clocks| clocks[Message::End as usize].set(Some(Instant::now())));
            assert!(!quit(), "nothing to wait for");
            assert_eq!(kept.get(), 3);
        }

        #[test]
        fn what_belongs_to_a_closed_window_is_let_go() {
            i_slint_backend_testing::init_no_event_loop();
            let there: Vec<_> = (0..3).map(|_| Rc::new(Cell::new(true))).collect();
            let document = Rc::new(());
            let add_one = |n: usize| {
                add(Rc::new(Test {
                    there: there[n].clone(),
                    _document: document.clone(),
                }))
            };
            add_one(0);
            add_one(1);
            assert_eq!(Rc::strong_count(&document), 3);
            there[0].set(false);
            add_one(2);
            assert_eq!(Rc::strong_count(&document), 3, "the next window sees it");
            there[1].set(false);
            i_slint_backend_testing::mock_elapsed_time(LOOK);
            assert_eq!(Rc::strong_count(&document), 2, "and time does");
            there[2].set(false);
            i_slint_backend_testing::mock_elapsed_time(LOOK);
            assert_eq!(Rc::strong_count(&document), 1);
            assert!(!LOOKS.get(), "nothing to look for any more");
        }
    }
}

#[cfg(unix)]
mod signals {
    use super::{Message, OVER, SIGNAL, app};
    use std::{
        io::Read,
        os::{fd::IntoRawFd, unix::net::UnixStream},
        sync::{
            Once,
            atomic::{AtomicI32, Ordering},
            mpsc,
        },
        time::{Duration, Instant},
    };

    /// For the last window to come back after its time is over.
    const AFTER: Duration = Duration::from_secs(1);

    static TELL: AtomicI32 = AtomicI32::new(-1);

    /// Only what a signal handler may do: one byte to the thread that waits.
    extern "C" fn told(signal: libc::c_int) {
        let byte = signal as u8;
        // SAFETY: `write` may be called here, and the byte lives long enough.
        // The place of `errno` is that of this thread, which was in the middle
        // of something that may look at it next.
        unsafe {
            #[cfg(target_os = "macos")]
            let errno = libc::__error();
            #[cfg(not(target_os = "macos"))]
            let errno = libc::__errno_location();
            let before = *errno;
            libc::write(TELL.load(Ordering::Relaxed), (&raw const byte).cast(), 1);
            *errno = before;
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
        // From the signal on, also when the windows hear of it later.
        let over = Instant::now() + SIGNAL;
        let told = slint::invoke_from_event_loop(move || {
            OVER.with(|clocks| clocks[Message::End as usize].set(Some(over)));
            app::keep();
            let _ = done.send(());
        });
        if told.is_ok() {
            // The windows may be in the middle of something, and have what is
            // left after that. One that does not answer any more has its older
            // copy.
            let _ = wait.recv_timeout(SIGNAL + AFTER);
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
    use super::app;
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
            // The system does not wait long, and a question would stop it. So
            // does a copy that could not be made: the last one is what is left.
            // One message for the whole app, so its time starts here.
            super::start_anew();
            app::keep();
            return NOW;
        }
        // After this returns: the question belongs into the loop of the app.
        // Without a window that could ask, the app has its copies.
        let later = slint::invoke_from_event_loop(|| {
            if !app::quit() {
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
                super::complain("Quit from the Dock cannot ask about unsaved changes.");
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Any number of windows share the time of one message.
    #[test]
    fn all_windows_share_the_time_of_a_message() {
        for message in [Message::Question, Message::End] {
            let first = time_left(message);
            assert!(first <= TIME && first > TIME / 2);
            std::thread::sleep(Duration::from_millis(20));
            assert!(time_left(message) <= first - Duration::from_millis(20));
        }
        // All of it is used up, and it does not start again.
        start_anew();
        OVER.with(|clocks| clocks[Message::Question as usize].set(Some(Instant::now())));
        assert_eq!(time_left(Message::Question), Duration::ZERO);
        assert!(time_left(Message::End) > TIME / 2, "it has its own");
        // Another program stopped the end of the session.
        start_anew();
        assert!(time_left(Message::Question) > TIME / 2);
    }

    /// Windows waits for the other programs, and for the person, before it says
    /// that the session ends.
    #[test]
    fn a_pause_between_the_messages_takes_no_time_from_the_second() {
        assert!(time_left(Message::Question) > TIME / 2);
        std::thread::sleep(TIME + Duration::from_millis(100));
        assert_eq!(time_left(Message::Question), Duration::ZERO);
        assert!(time_left(Message::End) > TIME / 2);
    }

    /// The app was told that the session ends, and it did not: an installer does
    /// that. The computer shuts down soon after.
    #[test]
    fn a_question_after_the_end_is_about_another_end() {
        OVER.with(|clocks| {
            for clock in clocks {
                clock.set(Some(Instant::now()));
            }
        });
        assert_eq!(time_left(Message::End), Duration::ZERO);
        assert!(time_left(Message::Question) > TIME / 2);
        // The other windows are asked too, and share that.
        std::thread::sleep(Duration::from_millis(20));
        assert!(time_left(Message::Question) <= TIME - Duration::from_millis(20));
        assert!(time_left(Message::End) > TIME / 2);
    }

    /// The end of a session that was stopped long ago says nothing about the next.
    #[test]
    fn a_new_question_starts_both_times() {
        let Some(old) = Instant::now().checked_sub(ANOTHER + TIME) else {
            // This computer runs for less than a minute.
            return;
        };
        OVER.with(|clocks| {
            clocks[Message::Question as usize].set(Some(old));
            clocks[Message::End as usize].set(Some(Instant::now()));
        });
        assert_eq!(time_left(Message::End), Duration::ZERO);
        assert!(time_left(Message::Question) > TIME / 2);
        assert!(time_left(Message::End) > TIME / 2);
    }
}
