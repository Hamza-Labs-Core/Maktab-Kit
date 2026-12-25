// SPDX-License-Identifier: MPL-2.0
//! The end of the session: the computer shuts down or restarts, or the person
//! signs out. And Quit on macOS, from the Dock or while Settings or help is
//! the active window.
//!
//! None of these close the window the usual way, so the app would never get to
//! ask about unsaved changes. With unsaved work it writes its recovery copy at
//! once, says that the session cannot end yet, and asks as its close button
//! does. Without any it holds nothing up. The copy is for when nobody answers,
//! or the person shuts down all the same: the next start offers it.
//!
//! - Windows: `WM_QUERYENDSESSION` and `WM_ENDSESSION`, heard in a subclass of
//!   the window. The app's one filter for window events stays free. Installers
//!   that close apps (the Restart Manager) send the same two.
//! - macOS: `applicationShouldTerminate:`. The window toolkit has no such
//!   method in its app delegate, so it is added there; one that is there
//!   already is left as it is.
//! - macOS and Linux: `SIGTERM` and `SIGHUP`, which end an app from outside.
//!   They cannot be answered, so there is only the copy. Not every Linux
//!   desktop sends one before it takes the display away. The copies made while
//!   the person works are what counts there.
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

/// How long the question may take when the session is ended by force. Windows
/// ends a program that has not answered it after one second, and gives it more
/// time when it then says that the session ends.
#[cfg_attr(not(windows), allow(dead_code))]
const FORCED: Duration = Duration::from_millis(700);

/// The end of the session comes again when another program has stopped it. After
/// this long it is a new one.
const ANOTHER: Duration = Duration::from_secs(30);

/// What the system says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum Message {
    /// The session may end. Only Windows says that.
    Question,
    /// It ends whatever the answer is. Only Windows says that.
    Forced,
    /// It ends.
    End,
}

impl Message {
    /// Its place in [`OVER`]. A forced question does not go on with the time of
    /// a usual one before it: that may be longer, or over.
    fn clock(self) -> usize {
        self as usize
    }

    fn time(self) -> Duration {
        if self == Message::Forced {
            FORCED
        } else {
            TIME
        }
    }
}

type Clock = Cell<Option<Instant>>;

thread_local! {
    /// When the time for each message about the end of this session is over.
    static OVER: [Clock; 3] = const { [Cell::new(None), Cell::new(None), Cell::new(None)] };
}

/// What is left of the time for this message. The first window that asks
/// starts it.
fn time_left(message: Message) -> Duration {
    let now = Instant::now();
    OVER.with(|clocks| {
        // All windows are asked before the first one hears of the end. So this
        // is about another end, and the app lived through the last one: an
        // installer closes apps that way too.
        if message != Message::End && clocks[Message::End.clock()].get().is_some() {
            start_anew();
        }
        let clock = &clocks[message.clock()];
        let over = clock.get().filter(|over| now < *over + ANOTHER);
        let over = over.unwrap_or(now + message.time());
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

/// What closing a window now would lose or cut off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unsaved {
    /// Changes, a draft, or values that are not applied yet.
    pub changes: bool,
    /// Something is still being printed or saved.
    pub running: bool,
}

impl Unsaved {
    pub const NOTHING: Self = Self::of(false, false);

    pub const fn of(changes: bool, running: bool) -> Self {
        Self { changes, running }
    }
}

/// `true` is about changes.
impl From<bool> for Unsaved {
    fn from(changes: bool) -> Self {
        Self::of(changes, false)
    }
}

/// How far a window is with closing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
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
    fn is_there(&self) -> bool;
    fn keep(&self, message: Message);
    /// Close it with Quit, whether there is something unsaved or not.
    #[cfg(target_os = "macos")]
    fn close(&self);
    /// What is unsaved in it, if it is on screen to ask about it.
    #[cfg(any(windows, target_os = "macos"))]
    fn unsaved(&self) -> Unsaved;
    #[cfg(any(windows, target_os = "macos"))]
    fn has_to_ask(&self) -> bool {
        self.unsaved() != Unsaved::NOTHING
    }
    /// Let it ask, right now.
    #[cfg(any(windows, target_os = "macos"))]
    fn ask(&self);
    #[cfg(any(windows, target_os = "macos"))]
    fn front(&self);
    /// Say in the taskbar or the Dock that something waits here.
    #[cfg(any(windows, target_os = "macos"))]
    fn flash(&self);
    #[cfg(any(windows, target_os = "macos"))]
    fn way(&self) -> Way;
    /// Tell the system why the session cannot end, or that it can.
    #[cfg(windows)]
    fn hold(&self, why: Unsaved);
}

struct Of<C: ComponentHandle, K, U, W> {
    ui: slint::Weak<C>,
    keep: K,
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    unsaved: U,
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    closing: W,
    #[cfg(windows)]
    reason: Rc<windows::Reason>,
}

impl<C, K, U, W> Window for Of<C, K, U, W>
where
    C: ComponentHandle + 'static,
    K: Fn(&C, Duration) -> bool,
    U: Fn(&C) -> Unsaved,
    W: Fn(&C) -> bool,
{
    fn is_there(&self) -> bool {
        self.ui.upgrade().is_some()
    }
    fn keep(&self, message: Message) {
        let Some(ui) = self.ui.upgrade() else { return };
        let left = time_left(message);
        // A mistake in one window must not take the copies of the others.
        let kept = catch_unwind(AssertUnwindSafe(|| (self.keep)(&ui, left)));
        if !matches!(kept, Ok(true)) {
            // Nothing else can be done about it here. The question may still
            // come, and the person can save.
            complain("There is no copy of the last unsaved changes.");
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
    #[cfg(any(windows, target_os = "macos"))]
    fn unsaved(&self) -> Unsaved {
        let Some(ui) = self.ui.upgrade().filter(|ui| ui.window().is_visible()) else {
            return Unsaved::NOTHING;
        };
        // With a mistake in there, the close button knows better.
        catch_unwind(AssertUnwindSafe(|| (self.unsaved)(&ui))).unwrap_or(Unsaved::of(true, false))
    }
    #[cfg(any(windows, target_os = "macos"))]
    fn ask(&self) {
        // What `window::act(ui, "close")` does, but not later: a second end of
        // the session in between would ask twice.
        if let Some(ui) = self.ui.upgrade() {
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    fn front(&self) {
        if let Some(ui) = self.ui.upgrade().filter(|ui| ui.window().is_visible()) {
            front(ui.window());
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    fn flash(&self) {
        if let Some(ui) = self.ui.upgrade().filter(|ui| ui.window().is_visible()) {
            flash(ui.window());
        }
    }
    #[cfg(windows)]
    fn hold(&self, why: Unsaved) {
        self.reason.hold(why);
    }
    #[cfg(any(windows, target_os = "macos"))]
    fn way(&self) -> Way {
        match self.ui.upgrade().filter(|ui| ui.window().is_visible()) {
            None => Way::Closed,
            Some(ui) => {
                // With a mistake in there, nothing waits for this window.
                let closing = catch_unwind(AssertUnwindSafe(|| (self.closing)(&ui)));
                if closing.unwrap_or(false) {
                    Way::Closing
                } else {
                    Way::Stays
                }
            }
        }
    }
}

/// Hear about the end of the session, for the window of `ui`. Call it once for
/// each window with a document, on the thread of the windows.
///
/// `keep` has a copy of all unsaved work when it returns, also when the last
/// one was made a moment ago (`recovery::Recovery::copy_now`). It gets the time
/// that it may take, which is what the other windows have left of [`TIME`], or
/// of [`SIGNAL`] when a signal ends the app, and says whether nothing is
/// missing. It is less than a second when the session is ended by force. It
/// asks nothing. It can run in the middle of a command of the app, so it
/// borrows with `try_borrow`: when that fails, the last regular copy is what is
/// left. It can run several times, and the app can go on after it.
///
/// `unsaved` says whether closing this window now would lose or cut off
/// something: changes that are not in the file, a draft, a print job on its way
/// (`print_window::busy`). It is a `bool`, or [`Unsaved`] to tell a print job
/// from changes. Values that the app refused to apply and a word that the input
/// method has not finished count as changes. In a window that agreed to close
/// for an update nothing is unsaved any more. It is asked right after `keep`,
/// under the same conditions, and answers at once. When it cannot tell, it says
/// `true`.
///
/// If something is unsaved at the end of the session, on Windows and macOS, the
/// session waits, and the window gets the request to close that its close button
/// sends: the app's own `on_close_requested` asks. With several windows the next
/// one is asked once this one is closed. The request can come while a question
/// that the person opened is still there, or while something runs: the app then
/// asks the same again, and loses nothing. When what ran is over and changes are
/// left, it comes once more. `closing` says whether it still is on
/// that way: the question or one that follows it is open, or its save or a
/// print job runs. That has to be so as soon as `on_close_requested` returns.
/// While a window of [`files`](crate::files) is open, such as "Save as", the kit
/// waits by itself. A window that is neither closed nor on the way stays, and
/// with it all that come after.
/// The app neither goes on with the end of the session nor stops it.
///
/// Nothing is asked when a signal ends the app, when Windows ends the session by
/// force, and of a window that is not on screen: an app asks before it hides one
/// with unsaved work.
///
/// On macOS a Quit that would end the app without a question goes to the windows
/// in the same way, whether they have unsaved work or not.
pub fn install<C: ComponentHandle + 'static, U: Into<Unsaved> + 'static>(
    ui: &C,
    keep: impl Fn(&C, Duration) -> bool + 'static,
    unsaved: impl Fn(&C) -> U + 'static,
    closing: impl Fn(&C) -> bool + 'static,
) {
    #[cfg(windows)]
    let reason = Rc::<windows::Reason>::default();
    let window: Rc<dyn Window> = Rc::new(Of {
        ui: ui.as_weak(),
        keep,
        unsaved: move |ui: &C| unsaved(ui).into(),
        closing,
        #[cfg(windows)]
        reason: Rc::clone(&reason),
    });
    #[cfg(windows)]
    windows::install(ui, Rc::clone(&window), reason);
    app::add(window);
    #[cfg(unix)]
    signals::install();
    #[cfg(target_os = "macos")]
    macos::install();
}

thread_local! {
    static ARABIC: Cell<Option<bool>> = const { Cell::new(None) };
}

/// The language of the line that Windows shows while the session waits. Only an
/// app that does not use `settings` has to say it, at the start and with every
/// change. Without either it is English.
pub fn speak(arabic: bool) {
    ARABIC.set(Some(arabic));
}

/// Why the session cannot end. Windows shows it beside the name of the app, on
/// a screen that covers the question.
#[cfg_attr(not(windows), allow(dead_code))]
fn reason(why: Unsaved, arabic: bool) -> &'static str {
    // Changes count before something that runs.
    match (why.changes, arabic) {
        (false, true) => "ما زالت هناك طباعة أو حفظ قيد التنفيذ. اختر «إلغاء» للعودة.",
        (false, false) => "Something is still being printed or saved. Choose Cancel to go back.",
        (true, true) => "لديك تغييرات غير محفوظة. اختر «إلغاء» للعودة إليها.",
        (true, false) => "You have unsaved changes. Choose Cancel to go back to them.",
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn is_arabic() -> bool {
    #[cfg(feature = "settings")]
    let chosen = crate::settings::look().map(|look| look.rtl);
    #[cfg(not(feature = "settings"))]
    let chosen = None;
    ARABIC.get().or(chosen).unwrap_or(false)
}

#[cfg(any(windows, target_os = "macos"))]
fn front(window: &slint::Window) {
    use slint::winit_030::WinitWindowAccessor;
    window.with_winit_window(|w| {
        w.set_minimized(false);
        w.focus_window();
    });
    // Windows does not let every program take the front. The button in the
    // taskbar says then that something waits.
    #[cfg(windows)]
    flash(window);
}

/// Does nothing while the app is the active one.
#[cfg(any(windows, target_os = "macos"))]
fn flash(window: &slint::Window) {
    use slint::winit_030::{WinitWindowAccessor, winit::window::UserAttentionType};
    window.with_winit_window(|w| {
        w.request_user_attention(Some(UserAttentionType::Informational));
    });
}

#[cfg(windows)]
mod windows {
    use super::{Message, Unsaved, Window, app, is_arabic, reason, start_anew};
    use slint::ComponentHandle;
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::{cell::Cell, rc::Rc};
    use windows_sys::Win32::{
        Foundation::HWND,
        System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy},
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                ENDSESSION_CRITICAL, WM_DESTROY, WM_ENDSESSION, WM_NCDESTROY, WM_QUERYENDSESSION,
            },
        },
    };

    /// Not the one of `snap`.
    const ID: usize = 2;

    /// The line of a window that says why the session cannot end.
    #[derive(Default)]
    pub(super) struct Reason {
        /// Null while there is no native window.
        window: Cell<HWND>,
        held: Cell<Unsaved>,
    }

    impl Reason {
        pub(super) fn hold(&self, why: Unsaved) {
            let window = self.window.get();
            if window.is_null() {
                return;
            }
            let before = self.held.replace(why);
            if before == why {
                return;
            }
            // SAFETY: a window of this thread that is still there, and a text
            // that ends in a zero and is copied. Without the line the session
            // waits all the same, so a failure changes nothing.
            unsafe {
                if before != Unsaved::NOTHING {
                    ShutdownBlockReasonDestroy(window);
                }
                if why != Unsaved::NOTHING {
                    let text = reason(why, is_arabic()).encode_utf16();
                    let text: Vec<u16> = text.chain([0]).collect();
                    ShutdownBlockReasonCreate(window, text.as_ptr());
                }
            }
        }
    }

    struct Data {
        window: Rc<dyn Window>,
        reason: Rc<Reason>,
    }

    pub(super) fn install<C: ComponentHandle + 'static>(
        ui: &C,
        window: Rc<dyn Window>,
        reason: Rc<Reason>,
    ) {
        let weak = ui.as_weak();
        // The native window may only exist once the event loop runs.
        let _ = slint::spawn_local(async move {
            let Some(ui) = weak.upgrade() else { return };
            let Ok(native) = ui.window().winit_window().await else {
                return;
            };
            let Ok(handle) = native.window_handle() else {
                return;
            };
            let RawWindowHandle::Win32(handle) = handle.as_raw() else {
                return;
            };
            let hwnd = handle.hwnd.get() as HWND;
            reason.window.set(hwnd);
            let data = Box::into_raw(Box::new(Data { window, reason }));
            // SAFETY: `data` is a live allocation handed to the subclass, which
            // frees it on WM_NCDESTROY; on failure we free it here.
            unsafe {
                if SetWindowSubclass(hwnd, Some(callback), ID, data as usize) == 0 {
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
            let data = data as *mut Data;
            match msg {
                WM_DESTROY => {
                    let reason = Rc::clone(&(*data).reason);
                    reason.hold(Unsaved::NOTHING);
                    reason.window.set(std::ptr::null_mut());
                }
                WM_NCDESTROY => {
                    RemoveWindowSubclass(hwnd, Some(callback), id);
                    drop(Box::from_raw(data));
                }
                // Windows asks every window first and then says that it is so.
                // Another program can still stop it in between, and the app
                // goes on. So the second one copies what was typed since.
                WM_QUERYENDSESSION => {
                    let forced = l as u32 & ENDSESSION_CRITICAL != 0;
                    let window = Rc::clone(&(*data).window);
                    if !app::may_end(&window, forced) {
                        return 0;
                    }
                }
                WM_ENDSESSION if w != 0 => Rc::clone(&(*data).window).keep(Message::End),
                // The screen of Windows that was over the question is gone.
                WM_ENDSESSION => {
                    start_anew();
                    app::show_question();
                }
                _ => {}
            }
            // The usual answer to the question is yes.
            DefSubclassProc(hwnd, msg, w, l)
        }
    }
}

/// The windows of the app: one answer for all of them, and one question after
/// the other.
mod app {
    #[cfg(windows)]
    use super::Unsaved;
    #[cfg(any(windows, target_os = "macos"))]
    use super::Way;
    use super::{Message, Window};
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        time::Duration,
    };
    #[cfg(any(windows, target_os = "macos"))]
    use std::{collections::VecDeque, rc::Weak};

    /// Between two looks for windows that are gone. What the app gave for one
    /// can hold its document and the lock of its copy.
    const LOOK: Duration = Duration::from_secs(5);

    /// Between two looks at a window that asks.
    #[cfg(any(windows, target_os = "macos"))]
    const LATER: Duration = Duration::from_millis(100);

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

    #[cfg(not(windows))]
    pub(super) fn keep() {
        for window in windows() {
            window.keep(Message::End);
        }
    }

    /// Windows asks this window whether the session may end. It asks no other
    /// one after a no, in this app or another, so this is about all windows here.
    #[cfg(windows)]
    pub(super) fn may_end(asked: &Rc<dyn Window>, forced: bool) -> bool {
        if forced {
            asked.keep(Message::Forced);
            return true;
        }
        asked.keep(Message::Question);
        if !asked.has_to_ask() {
            return true;
        }
        for window in windows() {
            if !Rc::ptr_eq(&window, asked) {
                window.keep(Message::Question);
            }
        }
        // That was it for this message. The next one has its own time.
        super::start_anew();
        ask();
        false
    }

    #[cfg(target_os = "macos")]
    pub(super) fn has_to_ask() -> bool {
        windows().iter().any(|window| window.has_to_ask())
    }

    #[cfg(any(windows, target_os = "macos"))]
    thread_local! {
        /// Which round of questions this is. A newer one ends those before it.
        static ROUND: Cell<u64> = const { Cell::new(0) };
        /// The window that got the request to close last, and whether something
        /// was running in it then: the question may have been about that.
        static ASKED: RefCell<Option<(Weak<dyn Window>, bool)>> = const { RefCell::new(None) };
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn set_asked(window: &Rc<dyn Window>) {
        ASKED.set(Some((Rc::downgrade(window), window.unsaved().running)));
    }

    /// It got the request, and is closing since then. That it is closing says
    /// too little: a print job may run that nobody asked about.
    #[cfg(any(windows, target_os = "macos"))]
    fn asks_already(window: &Rc<dyn Window>) -> bool {
        let asked = ASKED.with_borrow(|asked| match asked {
            Some((asked, false)) => asked.upgrade().is_some_and(|w| Rc::ptr_eq(&w, window)),
            // The question about a job may be answered with no, and the job
            // goes on. The next end of the session asks again.
            _ => false,
        });
        asked && window.way() == Way::Closing
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn next_round() -> u64 {
        ROUND.set(ROUND.get() + 1);
        ROUND.get()
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Why {
        #[cfg(target_os = "macos")]
        Quit,
        /// Only windows with unsaved work close. The system takes the others.
        End,
    }

    /// Let the windows with unsaved work ask, one after the other, once the
    /// message of the system is answered. One that asks already goes on with it.
    #[cfg(any(windows, target_os = "macos"))]
    pub(super) fn ask() {
        let round = next_round();
        #[cfg(windows)]
        for window in windows() {
            window.hold(window.unsaved());
        }
        // Not a timer: the message does not wake up the loop of the app.
        let later = slint::invoke_from_event_loop(move || {
            start(round);
        });
        if later.is_err() {
            let_go();
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn start(round: u64) {
        if ROUND.get() == round
            && picks_file()
            && let Some(window) = windows().iter().find(|window| window.has_to_ask())
        {
            window.flash();
        }
        begin(round);
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn begin(round: u64) {
        if ROUND.get() != round {
            return;
        }
        if picks_file() {
            // It lies over the window that would ask, and what comes of it may
            // be the save that this is about.
            slint::Timer::single_shot(LATER, move || begin(round));
            return;
        }
        let mut windows = windows();
        // One question at a time: first those that are on it.
        windows.sort_by_key(|window| (!asks_already(window), window.way() != Way::Closing));
        next(windows.into(), round, Why::End);
    }

    /// The system's window for files is open, in whichever window of the app.
    #[cfg(all(feature = "files", any(windows, target_os = "macos")))]
    fn picks_file() -> bool {
        crate::files::asking()
    }

    #[cfg(all(not(feature = "files"), any(windows, target_os = "macos")))]
    fn picks_file() -> bool {
        false
    }

    /// No window holds up the end of the session any more.
    #[cfg(any(windows, target_os = "macos"))]
    fn let_go() {
        #[cfg(windows)]
        for window in windows() {
            window.hold(Unsaved::NOTHING);
        }
    }

    /// Bring the window that asks to the front, if there is one.
    #[cfg(windows)]
    pub(super) fn show_question() {
        let _ = slint::invoke_from_event_loop(|| {
            let mut windows = windows().into_iter();
            if let Some(window) = windows.find(|w| w.way() == Way::Closing && w.has_to_ask()) {
                // The window for files has the keys, and lies over this one.
                if picks_file() {
                    window.flash();
                } else {
                    window.front();
                }
            }
        });
    }

    /// Close one window after the other, as its close button does. Whether
    /// there is any. A second Quit starts over.
    #[cfg(target_os = "macos")]
    pub(super) fn quit() -> bool {
        next(windows().into(), next_round(), Why::Quit)
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn next(mut windows: VecDeque<Rc<dyn Window>>, round: u64, why: Why) -> bool {
        while let Some(window) = windows.pop_front() {
            match why {
                #[cfg(target_os = "macos")]
                Why::Quit => {
                    if window.way() == Way::Closed {
                        // It can neither ask nor close. Nobody hurries a Quit, and
                        // the question of another window may have taken long.
                        super::start_anew();
                        window.keep(Message::End);
                        continue;
                    }
                    set_asked(&window);
                    window.close();
                }
                Why::End => {
                    // It may have changed since the system asked.
                    #[cfg(windows)]
                    window.hold(window.unsaved());
                    if !window.has_to_ask() {
                        continue;
                    }
                    if !asks_already(&window) {
                        set_asked(&window);
                        window.ask();
                    }
                    window.front();
                }
            }
            wait(window, windows, round, why);
            return true;
        }
        let_go();
        false
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn wait(window: Rc<dyn Window>, mut rest: VecDeque<Rc<dyn Window>>, round: u64, why: Why) {
        slint::Timer::single_shot(LATER, move || {
            if ROUND.get() != round {
                return;
            }
            match window.way() {
                Way::Closed => {
                    ASKED.set(None);
                    #[cfg(windows)]
                    window.hold(Unsaved::NOTHING);
                    next(rest, round, why);
                }
                Way::Closing => {
                    // What ran is over and the window still asks: that is about
                    // the changes. The question about a job ends with the job.
                    if !window.unsaved().running {
                        ASKED.with_borrow_mut(|asked| {
                            if let Some((_, running)) = asked {
                                *running = false;
                            }
                        });
                    }
                    wait(window, rest, round, why);
                }
                // Its save asks where to.
                Way::Stays if picks_file() => wait(window, rest, round, why),
                // The person wants to go on, and Quit is off. So is the end of
                // the session: the next one asks again.
                Way::Stays => {
                    let was_running = ASKED.take().is_some_and(|(_, running)| running);
                    let now = window.unsaved();
                    // Nothing is left to ask about, or the question was about
                    // what ran, and now it is about the changes. One that still
                    // runs without being on its way would ask for ever.
                    let goes_on = now == super::Unsaved::NOTHING || was_running && !now.running;
                    if why == Why::End && goes_on {
                        rest.push_front(window);
                        next(rest, round, why);
                    } else {
                        let_go();
                    }
                }
            }
        });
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
            #[cfg(any(windows, target_os = "macos"))]
            fn unsaved(&self) -> super::super::Unsaved {
                super::super::Unsaved::NOTHING
            }
            #[cfg(any(windows, target_os = "macos"))]
            fn ask(&self) {}
            #[cfg(any(windows, target_os = "macos"))]
            fn front(&self) {}
            #[cfg(any(windows, target_os = "macos"))]
            fn flash(&self) {}
            #[cfg(any(windows, target_os = "macos"))]
            fn way(&self) -> Way {
                Way::Stays
            }
            #[cfg(windows)]
            fn hold(&self, _: Unsaved) {}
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
                    OVER.with(|clocks| clocks[message.clock()].set(Some(Instant::now())));
                    self.0.set(self.0.get() + 1);
                }
                fn close(&self) {
                    unreachable!("it is not on screen")
                }
                fn unsaved(&self) -> super::super::Unsaved {
                    super::super::Unsaved::NOTHING
                }
                fn ask(&self) {
                    unreachable!("it is not on screen")
                }
                fn front(&self) {
                    unreachable!("it is not on screen")
                }
                fn flash(&self) {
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
            OVER.with(|clocks| clocks[Message::End.clock()].set(Some(Instant::now())));
            assert!(!quit(), "nothing to wait for");
            assert_eq!(kept.get(), 3);
        }

        /// A window with changes that takes every request to close.
        #[cfg(any(windows, target_os = "macos"))]
        struct Asks {
            asked: Cell<u32>,
            flashed: Cell<u32>,
            way: Cell<Way>,
            unsaved: Cell<super::super::Unsaved>,
        }

        #[cfg(any(windows, target_os = "macos"))]
        impl Window for Asks {
            fn is_there(&self) -> bool {
                true
            }
            fn keep(&self, _: Message) {}
            #[cfg(target_os = "macos")]
            fn close(&self) {}
            fn unsaved(&self) -> super::super::Unsaved {
                self.unsaved.get()
            }
            fn ask(&self) {
                self.asked.set(self.asked.get() + 1);
            }
            fn front(&self) {}
            fn flash(&self) {
                self.flashed.set(self.flashed.get() + 1);
            }
            fn way(&self) -> Way {
                self.way.get()
            }
            #[cfg(windows)]
            fn hold(&self, _: Unsaved) {}
        }

        #[cfg(any(windows, target_os = "macos"))]
        fn some_that_ask(count: usize) -> Vec<Rc<Asks>> {
            i_slint_backend_testing::init_no_event_loop();
            let some = (0..count).map(|_| {
                let window = Rc::new(Asks {
                    asked: Cell::new(0),
                    flashed: Cell::new(0),
                    way: Cell::new(Way::Stays),
                    unsaved: Cell::new(super::super::Unsaved::of(true, false)),
                });
                add(window.clone());
                window
            });
            some.collect()
        }

        /// The window is on its way as long as the job runs, before anybody
        /// asked and also when the person lets it go on.
        #[cfg(any(windows, target_os = "macos"))]
        #[test]
        fn a_job_does_not_stand_for_the_question() {
            use super::super::Unsaved;

            let some = some_that_ask(2);
            let asked = || some.iter().map(|w| w.asked.get()).collect::<Vec<_>>();
            let look = || i_slint_backend_testing::mock_elapsed_time(LATER);
            let end = || start(next_round());

            some[0].unsaved.set(Unsaved::of(true, true));
            some[0].way.set(Way::Closing);
            end();
            assert_eq!(asked(), [1, 0], "about the job");
            look();
            assert_eq!(asked(), [1, 0]);
            // The job never ends. Every end of the session asks about it.
            end();
            assert_eq!(asked(), [2, 0]);
            // It is over, and the changes are left.
            some[0].unsaved.set(Unsaved::of(true, false));
            some[0].way.set(Way::Stays);
            look();
            assert_eq!(asked(), [3, 0], "about the changes");
            // This question is open once, however often the system asks.
            some[0].way.set(Way::Closing);
            look();
            end();
            look();
            assert_eq!(asked(), [3, 0]);
            // The person keeps editing.
            some[0].way.set(Way::Stays);
            look();
            look();
            assert_eq!(asked(), [3, 0]);

            // A save runs, and the app asks about the changes right away. The
            // save ends while that question is open.
            some[0].unsaved.set(Unsaved::of(true, true));
            end();
            assert_eq!(asked(), [4, 0]);
            some[0].way.set(Way::Closing);
            look();
            some[0].unsaved.set(Unsaved::of(true, false));
            look();
            // The system asks again, and the question stays as it is.
            end();
            look();
            assert_eq!(asked(), [4, 0]);
            // The person keeps editing, and that was the answer.
            some[0].way.set(Way::Stays);
            look();
            look();
            assert_eq!(asked(), [4, 0]);

            // Only a job, and the person stops it: the next window asks.
            some[0].unsaved.set(Unsaved::of(false, true));
            some[0].way.set(Way::Closing);
            end();
            assert_eq!(asked(), [5, 0]);
            some[0].unsaved.set(Unsaved::NOTHING);
            some[0].way.set(Way::Stays);
            look();
            assert_eq!(asked(), [5, 1]);

            // An app that does not count its job as on the way asks once.
            some[1].unsaved.set(Unsaved::of(true, true));
            end();
            assert_eq!(asked(), [5, 2]);
            look();
            look();
            assert_eq!(asked(), [5, 2]);
        }

        /// "Save as" is open: nobody went back to work, and nothing asks.
        #[cfg(all(feature = "files", any(windows, target_os = "macos")))]
        #[test]
        fn a_window_for_files_is_waited_for() {
            let some = some_that_ask(3);
            let asked = || some.iter().map(|w| w.asked.get()).collect::<Vec<_>>();
            let look = || i_slint_backend_testing::mock_elapsed_time(LATER);

            // Open before the end of the session came.
            crate::files::pretend_asking(true);
            start(next_round());
            look();
            assert_eq!(asked(), [0, 0, 0]);
            let flashed: Vec<_> = some.iter().map(|w| w.flashed.get()).collect();
            assert_eq!(flashed, [1, 0, 0], "once");
            crate::files::pretend_asking(false);
            look();
            assert_eq!(asked(), [1, 0, 0]);

            // Opened by the answer to the question.
            crate::files::pretend_asking(true);
            look();
            look();
            assert_eq!(asked(), [1, 0, 0]);
            crate::files::pretend_asking(false);
            some[0].way.set(Way::Closed);
            look();
            assert_eq!(asked(), [1, 1, 0]);

            // Cancelled there: the person goes on, and the others are not asked.
            look();
            some[1].way.set(Way::Closed);
            look();
            assert_eq!(asked(), [1, 1, 0]);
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
            OVER.with(|clocks| clocks[Message::End.clock()].set(Some(over)));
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
            // One message for the whole app, so its time starts here.
            super::start_anew();
            app::keep();
            if !app::has_to_ask() {
                return NOW;
            }
            // Not `NSTerminateLater`: the system then ends the app right after
            // the answer, inside its own loop. Nothing after the app's event
            // loop would run, so a copy whose changes the person just discarded
            // would be offered at the next start. It also gives up on its own
            // after a while.
            app::ask();
            return CANCEL;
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
        fn the_end_of_the_session_is_no_quit() {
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
        OVER.with(|clocks| clocks[Message::Question.clock()].set(Some(Instant::now())));
        assert_eq!(time_left(Message::Question), Duration::ZERO);
        assert!(time_left(Message::End) > TIME / 2, "it has its own");
        // Another program stopped the end of the session.
        start_anew();
        assert!(time_left(Message::Question) > TIME / 2);
    }

    /// Windows does not wait longer than a second then.
    #[test]
    fn a_forced_end_leaves_less_for_the_question() {
        let first = time_left(Message::Forced);
        assert!(first <= FORCED && first > FORCED / 2);
        assert!(time_left(Message::Forced) <= first, "all windows share it");
        assert!(time_left(Message::End) > TIME / 2);
        // Another program said no after a yes of this one, just now or a while
        // ago, and the person shuts down anyway.
        for over in [Duration::from_secs(2), Duration::ZERO] {
            start_anew();
            let over = Instant::now() + over;
            OVER.with(|clocks| clocks[Message::Question.clock()].set(Some(over)));
            let left = time_left(Message::Forced);
            assert!(left <= FORCED && left > FORCED / 2);
        }
        // It comes right after a question that was answered with no.
        start_anew();
        assert!(time_left(Message::Question) > TIME / 2);
        start_anew();
        assert!(time_left(Message::Forced) <= FORCED);
    }

    #[test]
    fn unsaved_is_changes_or_something_that_runs_or_both() {
        for (changes, running) in [(false, false), (false, true), (true, false), (true, true)] {
            let unsaved = Unsaved::of(changes, running);
            assert_eq!((unsaved.changes, unsaved.running), (changes, running));
            assert_eq!(unsaved == Unsaved::NOTHING, !changes && !running);
        }
        assert_eq!(Unsaved::from(true), Unsaved::of(true, false));
        assert_eq!(Unsaved::from(false), Unsaved::NOTHING);
        assert_eq!(Unsaved::default(), Unsaved::NOTHING);
    }

    /// Windows cuts off what is longer.
    #[test]
    fn the_reason_fits_and_follows_the_language() {
        for why in [Unsaved::of(false, true), Unsaved::of(true, false)] {
            for arabic in [false, true] {
                assert!(reason(why, arabic).encode_utf16().count() < 256);
            }
            assert_ne!(reason(why, false), reason(why, true));
        }
        for arabic in [false, true] {
            let running = reason(Unsaved::of(false, true), arabic);
            let changes = reason(Unsaved::of(true, false), arabic);
            assert_ne!(running, changes);
            assert_eq!(reason(Unsaved::of(true, true), arabic), changes);
        }
        speak(true);
        assert!(is_arabic());
        speak(false);
        assert!(!is_arabic());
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
            clocks[Message::Question.clock()].set(Some(old));
            clocks[Message::End.clock()].set(Some(Instant::now()));
        });
        assert_eq!(time_left(Message::End), Duration::ZERO);
        assert!(time_left(Message::Question) > TIME / 2);
        assert!(time_left(Message::End) > TIME / 2);
    }
}
