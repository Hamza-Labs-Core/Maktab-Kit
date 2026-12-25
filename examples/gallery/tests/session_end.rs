// SPDX-License-Identifier: MPL-2.0
//! The end of the session and Quit, each in a program of its own: the system
//! ends this one for real. Windows gets its two messages, for one window and for
//! three, macOS and Linux the signal, and macOS also Quit from the menu, with
//! Settings, help or the print window in front, and the message of a shutdown.
//! With unsaved work the messages of Windows and macOS lead to the question.
//!
//! What a program did stands in a file, since it may not get to say it.
#[path = "../../../print/tests/sample/mod.rs"]
mod sample;

use maktab_kit::print::session::Config;
use maktab_kit::session::Unsaved;
use maktab_kit_gallery::{
    GUIDE, MaktabHelp, MaktabSettings, PrintSample, PrintState, UnsavedAnswer, print_window,
};
use slint::{CloseRequestResponse, ComponentHandle, Timer};
use std::cell::Cell;
use std::io::Write;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What the program is started for, as words: `quit dirty settings`.
const CASE: &str = "MAKTAB_SESSION_CASE";
const LOG: &str = "MAKTAB_SESSION_LOG";

fn log(line: &str) {
    let path = std::env::var_os(LOG).unwrap();
    let mut file = std::fs::File::options().append(true).open(path).unwrap();
    writeln!(file, "{line}").unwrap();
}

fn later(milliseconds: u64, then: impl FnOnce() + 'static) {
    Timer::single_shot(Duration::from_millis(milliseconds), then);
}

/// The most that the windows may take together for one message.
fn limit(case: &str) -> Duration {
    if case.starts_with("term") || case.starts_with("hangup") {
        maktab_kit::session::SIGNAL
    } else {
        maktab_kit::session::TIME
    }
}

/// Three windows with unsaved work in one program.
fn three(case: &str) {
    let has = |word: &str| case.split(' ').any(|w| w == word);
    let (stays, panics, fails) = (has("stays"), has("panics"), has("fails"));
    let (forced, mixed, confused) = (has("forced"), has("mixed"), has("confused"));
    let limit = limit(case);
    let before = Rc::new(Cell::new(limit));
    // The first window needs long, once.
    let slow = Rc::new(Cell::new(has("slow")));
    let windows: Vec<_> = (1..=3)
        .map(|number| {
            let ui = PrintSample::new().unwrap();
            ui.set_rtl(false);
            let weak = ui.as_weak();
            ui.window().on_close_requested(move || {
                log(&format!("asked {number}"));
                let ui = weak.unwrap();
                ui.set_asks_unsaved(true);
                let weak = ui.as_weak();
                later(500, move || {
                    let ui = weak.unwrap();
                    ui.set_asks_unsaved(false);
                    if stays && number == 2 {
                        log("keeps editing 2");
                    } else {
                        log(&format!("closed {number}"));
                        ui.hide().unwrap();
                    }
                });
                CloseRequestResponse::KeepWindowShown
            });
            let (before, slow) = (before.clone(), slow.clone());
            maktab_kit::session::install(
                &ui,
                move |_, left| {
                    if number == 1 {
                        // Every message has its own time, and the question
                        // of a forced end has less.
                        assert!(left <= limit && (forced || left > limit / 2));
                    } else {
                        // Each one takes some of it from those after it.
                        assert!(left < limit && left <= before.get());
                    }
                    before.set(left);
                    if left.is_zero() {
                        log(&format!("no time {number}"));
                        return false;
                    }
                    if slow.take() {
                        // All of it on Windows, and there is more after a signal.
                        std::thread::sleep(left.min(Duration::from_secs(4)));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                    assert!(!panics || number != 1, "this window has a mistake");
                    if fails && number == 1 {
                        return false;
                    }
                    log(&format!("kept {number}"));
                    true
                },
                move |_| !mixed || number == 3,
                move |ui| {
                    assert!(!confused || number != 1, "this window has a mistake");
                    ui.get_asks_unsaved()
                },
            );
            ui.show().unwrap();
            ui
        })
        .collect();
    let all: Vec<_> = windows.iter().map(|ui| ui.as_weak()).collect();
    let what = case.to_owned();
    later(1500, move || {
        log("ready");
        let all: Vec<_> = all.iter().map(|ui| ui.unwrap()).collect();
        system::end(&all, &what);
    });
    let all: Vec<_> = windows.iter().map(|ui| ui.as_weak()).collect();
    later(10_000, move || {
        log("goes on");
        for ui in all.iter().map(|ui| ui.unwrap()) {
            if ui.window().is_visible() {
                system::check_reason(&ui, false, "");
            }
        }
        slint::quit_event_loop().unwrap();
    });
    slint::run_event_loop().unwrap();
    log("left");
}

/// Go on once the window that should be in front is: the app's own, or the
/// one that was opened over it. Its menu is the one that shows then. A program
/// that has just started can need long for that.
#[cfg(target_os = "macos")]
fn in_front(ui: &PrintSample, own: bool, start: Instant, then: impl FnOnce() + 'static) {
    let is_so = system::is_own_in_front(ui) == Some(own);
    if !is_so && start.elapsed() > Duration::from_secs(20) {
        let name = if own {
            "the app's window"
        } else {
            "the opened window"
        };
        // In the list of what happened, where the failure is read.
        log(&format!("{name} was not in front after 20 seconds"));
        panic!("{name} was not in front after 20 seconds");
    }
    let weak = ui.as_weak();
    later(200, move || {
        let ui = weak.unwrap();
        // In front the whole time: the window has heard of it as well.
        if is_so && system::is_own_in_front(&ui) == Some(own) {
            then();
        } else {
            in_front(&ui, own, start, then);
        }
    });
}

fn child(case: &str) {
    let has = |word: &str| case.split(' ').any(|w| w == word);
    // Without a display there is no window. The signal does not need one.
    if cfg!(target_os = "linux") {
        i_slint_backend_testing::init_integration_test_with_system_time();
    }
    if has("three") {
        return three(case);
    }
    let ui = PrintSample::new().unwrap();
    ui.set_rtl(false);
    ui.set_app_menu(has("menu"));
    let weak = ui.as_weak();
    ui.on_own_quit(move || {
        log("own quit");
        maktab_kit::window::act(&weak.unwrap(), "close");
    });
    maktab_kit::install_settings! {
        ui: ui, app: maktab_kit::App::Maktab, types: maktab_kit_gallery, window: GallerySettings,
    }
    maktab_kit::install_help! {
        ui: ui, app: maktab_kit::App::Maktab, types: maktab_kit_gallery, guide: &GUIDE,
        site: "https://maktab.hamzalabs.dev", online: |_: &str| {},
    }
    let dirty = Rc::new(Cell::new(has("dirty")));
    let (weak, unsaved) = (ui.as_weak(), dirty.clone());
    ui.window().on_close_requested(move || {
        let ui = weak.unwrap();
        if print_window::hold_close(&ui) {
            return CloseRequestResponse::KeepWindowShown;
        }
        if unsaved.get() {
            log("asked");
            ui.set_asks_unsaved(true);
            return CloseRequestResponse::KeepWindowShown;
        }
        log("closed");
        CloseRequestResponse::HideWindow
    });
    let (weak, unsaved) = (ui.as_weak(), dirty.clone());
    ui.on_answered(move |answer| match answer {
        UnsavedAnswer::Discard => {
            log("discarded");
            weak.unwrap().hide().unwrap();
        }
        // The window stays, to see what the next end of the session does.
        UnsavedAnswer::Save => {
            log("saved");
            unsaved.set(false);
        }
        UnsavedAnswer::Keep => log("keeps editing"),
    });
    if has("arabic") {
        maktab_kit::session::speak(true);
    }
    if !has("unprotected") {
        let (unsaved, changes) = (dirty.clone(), dirty.clone());
        let limit = limit(case);
        maktab_kit::session::install(
            &ui,
            move |_, left| {
                assert!(left <= limit && !left.is_zero());
                if unsaved.get() {
                    log("kept");
                }
                true
            },
            move |ui| Unsaved::of(changes.get(), print_window::busy(ui)),
            |ui| ui.get_asks_unsaved() || print_window::busy(ui),
        );
    }
    ui.show().unwrap();

    let weak = ui.as_weak();
    let over = case.to_owned();
    let open = move || {
        let ui = weak.unwrap();
        let has = |word: &str| over.split(' ').any(|w| w == word);
        if has("settings") {
            ui.global::<MaktabSettings>().invoke_open();
        }
        if has("help") {
            ui.global::<MaktabHelp>().invoke_open("".into());
        }
        if has("print") {
            print_window::open(
                &ui,
                Config::new(false, "Report"),
                Arc::new(sample::Report),
                print_window::Hooks::default(),
            );
            assert!(ui.global::<PrintState>().get_open());
        }
        if has("job") {
            // On its way to the printer, for as long as this program runs.
            let print = ui.global::<PrintState>();
            print.set_open(true);
            print.set_printing(true);
        }
    };
    let weak = ui.as_weak();
    let what = case.to_owned();
    let end = move || {
        log("ready");
        let ui = weak.unwrap();
        // Still here: the person is being asked, or goes on.
        let weak = ui.as_weak();
        let seen = what.clone();
        later(2000, move || see(&weak.unwrap(), &seen));
        system::end(&[ui], &what);
    };
    #[cfg(not(target_os = "macos"))]
    {
        later(1000, open);
        later(2500, end);
    }
    #[cfg(target_os = "macos")]
    {
        // The print window lies over the document, in the same window.
        let own = !has("settings") && !has("help");
        let weak = ui.as_weak();
        later(1000, move || {
            use slint::winit_030::WinitWindowAccessor;
            let ui = weak.unwrap();
            // Started by a program and not by a person, it is not the active
            // app, and only an active window sets its menu.
            ui.window()
                .with_winit_window(|window| window.focus_window());
            let weak = ui.as_weak();
            // Opened earlier, the other window could lose the front to this one.
            in_front(&ui, true, Instant::now(), move || {
                open();
                in_front(&weak.unwrap(), own, Instant::now(), end);
            });
        });
    }
    slint::run_event_loop().unwrap();
    log("left");
}

/// What the person sees some time after the end was sent, and what they answer.
fn see(ui: &PrintSample, case: &str) {
    let has = |word: &str| case.split(' ').any(|w| w == word);
    if ui.global::<PrintState>().get_asking() {
        log("asks about the print job");
    }
    log(if ui.get_asks_unsaved() {
        "waits for the answer"
    } else {
        "goes on"
    });
    assert!(!ui.get_asks_unsaved() || !ui.global::<PrintState>().get_open());
    if has("job") && (has("stops") || has("dirty")) && ui.global::<PrintState>().get_open() {
        if has("stops") {
            system::check_reason(ui, true, case);
        }
        // The person stops it, or it is done.
        log("the job ends");
        let print = ui.global::<PrintState>();
        print.set_asking(false);
        print.set_printing(false);
        print.set_open(false);
        if has("stops") {
            once_more(ui);
        } else {
            let (weak, case) = (ui.as_weak(), case.to_owned());
            later(2000, move || see(&weak.unwrap(), &case));
        }
        return;
    }
    if !ui.get_asks_unsaved() {
        slint::quit_event_loop().unwrap();
        return;
    }
    if has("shutdown") {
        system::check_reason(ui, true, case);
    }
    let answer = if has("saves") {
        UnsavedAnswer::Save
    } else if has("keeps") {
        UnsavedAnswer::Keep
    } else {
        UnsavedAnswer::Discard
    };
    ui.set_asks_unsaved(false);
    ui.invoke_answered(answer);
    if answer != UnsavedAnswer::Discard {
        once_more(ui);
    }
}

/// The window is still there, and lets the session end. The person shuts down
/// again.
fn once_more(ui: &PrintSample) {
    let weak = ui.as_weak();
    later(500, move || {
        let ui = weak.unwrap();
        system::check_reason(&ui, false, "");
        let weak = ui.as_weak();
        later(2000, move || see(&weak.unwrap(), "shutdown"));
        system::end(&[ui], "shutdown");
    });
}

#[cfg(windows)]
mod system {
    use maktab_kit_gallery::PrintSample;
    use slint::ComponentHandle;
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Shutdown::ShutdownBlockReasonQuery;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ENDSESSION_CLOSEAPP, ENDSESSION_CRITICAL, SendMessageW, WM_ENDSESSION, WM_QUERYENDSESSION,
    };

    fn native(ui: &PrintSample) -> HWND {
        let window = ui.window().with_winit_window(|window| {
            let handle = window.window_handle().unwrap().as_raw();
            let RawWindowHandle::Win32(handle) = handle else {
                panic!("no window of Windows")
            };
            handle.hwnd.get() as HWND
        });
        window.unwrap()
    }

    /// What Windows shows beside the name of the app while the session waits.
    fn reason(window: HWND) -> Option<String> {
        let mut text = [0u16; 512];
        let mut length = text.len() as u32;
        // SAFETY: a window of this program, and room for `length` characters.
        let there = unsafe { ShutdownBlockReasonQuery(window, text.as_mut_ptr(), &mut length) };
        let end = text.iter().position(|c| *c == 0).unwrap();
        (there != 0).then(|| String::from_utf16(&text[..end]).unwrap())
    }

    pub fn check_reason(ui: &PrintSample, held: bool, case: &str) {
        check(native(ui), held, case);
    }

    fn check(window: HWND, held: bool, case: &str) {
        let words = if case.contains("arabic") {
            "تغييرات غير محفوظة"
        } else if case.contains("job") && !case.contains("dirty") {
            "being printed"
        } else {
            "unsaved changes"
        };
        match reason(window) {
            Some(text) => assert!(held && text.contains(words), "{text}"),
            None => assert!(!held, "Windows was told no reason"),
        }
    }

    fn send(window: HWND, message: u32, w: usize, how: u32) -> isize {
        // SAFETY: a window of this thread, and messages without pointers.
        unsafe { SendMessageW(window, message, w, how as isize) }
    }

    /// Windows asks one window after the other, up to the first no. Those that
    /// it asked hear then that the session goes on.
    fn ask(windows: &[HWND], how: u32, case: &str) -> bool {
        for (number, window) in windows.iter().enumerate() {
            let answer = send(*window, WM_QUERYENDSESSION, 0, how);
            if answer != 0 {
                assert_eq!(answer, 1);
                continue;
            }
            super::log("not yet");
            check(*window, true, case);
            if case.contains("three") {
                // The others wait for their turn, if they have unsaved work.
                for (number, window) in windows.iter().enumerate() {
                    check(*window, number == 2 || !case.contains("mixed"), case);
                }
            }
            for asked in &windows[..=number] {
                send(*asked, WM_ENDSESSION, 0, how);
            }
            return false;
        }
        true
    }

    fn tell(windows: &[HWND], how: u32) {
        for window in windows {
            send(*window, WM_ENDSESSION, 1, how);
        }
    }

    pub fn end(all: &[PrintSample], case: &str) {
        let windows: Vec<HWND> = all.iter().map(native).collect();
        let case = case.to_owned();
        let how = if case.contains("forced") {
            // Together with another reason: a set of flags, and not a number.
            ENDSESSION_CRITICAL | ENDSESSION_CLOSEAPP
        } else if case.contains("installer") {
            ENDSESSION_CLOSEAPP
        } else {
            0
        };
        if ask(&windows, how, &case) {
            for window in &windows {
                check(*window, false, "");
            }
            if case.contains("called-off") {
                // Another program stopped it.
                for window in &windows {
                    send(*window, WM_ENDSESSION, 0, how);
                }
                return;
            }
            let again = case.contains("again");
            let late = case.contains("late");
            let then = move || {
                tell(&windows, how);
                if again {
                    // The app is still there, and the next end comes right after.
                    assert!(ask(&windows, how, &case));
                    tell(&windows, how);
                }
            };
            if late {
                // Longer than all of them together may take for one message.
                super::later(3300, then);
            } else {
                then();
            }
            return;
        }
        if case.contains("again") || case.contains("twice") {
            // Before the question is on screen.
            assert!(!ask(&windows, how, &case));
        }
        if case.contains("twice") {
            // And while it is.
            super::later(700, move || assert!(!ask(&windows, how, &case)));
        } else if case.contains("anyway") {
            // The person chose "Shut down anyway".
            super::later(700, move || {
                assert!(ask(&windows, ENDSESSION_CRITICAL, &case));
                tell(&windows, ENDSESSION_CRITICAL);
            });
        }
    }
}

#[cfg(target_os = "linux")]
mod system {
    use maktab_kit_gallery::PrintSample;

    /// Nothing of this kind is here.
    pub fn check_reason(_: &PrintSample, _: bool, _: &str) {}

    pub fn end(_: &[PrintSample], case: &str) {
        super::signal(if case.contains("hangup") {
            "HUP"
        } else {
            "TERM"
        });
    }
}

#[cfg(unix)]
fn signal(name: &str) {
    let own = std::process::id().to_string();
    let sent = Command::new("kill").args(["-s", name, &own]).status();
    assert!(sent.unwrap().success());
}

#[cfg(target_os = "macos")]
mod system {
    use maktab_kit_gallery::PrintSample;
    use objc2::runtime::{AnyObject, Sel};
    use objc2::{class, msg_send};
    use slint::ComponentHandle;
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::ffi::{CStr, c_char};
    use std::ptr::null_mut;

    const fn code(letters: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*letters)
    }

    /// macOS shows no reason of the app.
    pub fn check_reason(_: &PrintSample, _: bool, _: &str) {}

    /// Whether the window with the keys is this one, or `None` if the app has none.
    pub fn is_own_in_front(ui: &PrintSample) -> Option<bool> {
        let own = ui.window().with_winit_window(|window| {
            let handle = window.window_handle().unwrap().as_raw();
            let RawWindowHandle::AppKit(handle) = handle else {
                panic!("no window of macOS")
            };
            let view = handle.ns_view.as_ptr().cast::<AnyObject>();
            // SAFETY: a view of this thread that its window holds.
            let own: *mut AnyObject = unsafe { msg_send![view, window] };
            own
        });
        // SAFETY: plain messages of AppKit on the main thread, with its types.
        let front: *mut AnyObject = unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            msg_send![app, keyWindow]
        };
        (!front.is_null()).then(|| own == Some(front))
    }

    /// The Quit item of the menu that shows now: that of the active window.
    fn choose_quit() {
        // SAFETY: plain messages of AppKit on the main thread, with its types.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let bar: *mut AnyObject = msg_send![app, mainMenu];
            assert!(!bar.is_null(), "no menu bar");
            let first: *mut AnyObject = msg_send![bar, itemAtIndex: 0_isize];
            let menu: *mut AnyObject = msg_send![first, submenu];
            let count: isize = msg_send![menu, numberOfItems];
            for index in 0..count {
                let item: *mut AnyObject = msg_send![menu, itemAtIndex: index];
                let key: *mut AnyObject = msg_send![item, keyEquivalent];
                let key: *const c_char = msg_send![key, UTF8String];
                if CStr::from_ptr(key) == c"q" {
                    // In the next turn of the loop, as a click comes. The
                    // window toolkit does not let the app end inside a timer.
                    let action: Sel = msg_send![item, action];
                    let target: *mut AnyObject = msg_send![item, target];
                    let to = if target.is_null() { app } else { target };
                    let _: () = msg_send![
                        to, performSelector: action, withObject: item, afterDelay: 0_f64
                    ];
                    return;
                }
            }
            panic!("no Quit in the menu");
        }
    }

    /// The message that the Dock (without a reason) or the system sends.
    fn send_quit(reason: Option<&[u8; 4]>) {
        let own = std::process::id() as i32;
        // SAFETY: as above, with the types of Foundation.
        unsafe {
            let kind = class!(NSAppleEventDescriptor);
            let target: *mut AnyObject = msg_send![kind, descriptorWithProcessIdentifier: own];
            let event: *mut AnyObject = msg_send![
                kind,
                appleEventWithEventClass: code(b"aevt"),
                eventID: code(b"quit"),
                targetDescriptor: target,
                returnID: -1_i16,
                transactionID: 0_i32,
            ];
            if let Some(reason) = reason {
                let why: *mut AnyObject = msg_send![kind, descriptorWithEnumCode: code(reason)];
                let _: () =
                    msg_send![event, setAttributeDescriptor: why, forKeyword: code(b"why?")];
            }
            // Without an answer, and without a wait for one.
            let error: *mut *mut AnyObject = null_mut();
            let _: *mut AnyObject = msg_send![
                event, sendEventWithOptions: 1_usize, timeout: 5.0_f64, error: error
            ];
        }
    }

    pub fn end(_: &[PrintSample], case: &str) {
        match case.split(' ').next().unwrap() {
            "quit" => choose_quit(),
            "dock" => send_quit(None),
            "shutdown" => send_quit(Some(b"shut")),
            "signout" => send_quit(Some(b"rlgo")),
            "hangup" => super::signal("HUP"),
            _ => super::signal("TERM"),
        }
    }
}

fn start(case: &str, folder: &Path) -> (Vec<String>, ExitStatus) {
    let path = folder.join(case.replace(' ', "-"));
    std::fs::write(&path, "").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    if case.contains("unheard") {
        // The terminal is gone, and with it the one who reads standard error.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        command.stderr(writer);
    }
    let mut child = command
        .env(CASE, case)
        .env(LOG, &path)
        .env("MAKTAB_SETTINGS_DIR", folder.join("settings"))
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(60) {
            // One that this test started itself.
            let _ = child.kill();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = std::fs::read_to_string(path).unwrap();
    (text.lines().map(str::to_owned).collect(), status)
}

fn main() {
    if let Ok(case) = std::env::var(CASE) {
        return child(&case);
    }
    let asked: &[&str] = &[
        "ready",
        "asked",
        "waits for the answer",
        "discarded",
        "left",
    ];
    let closed: &[&str] = &["ready", "closed", "left"];
    let kept: &[&str] = &["ready", "kept"];
    let nothing: &[&str] = &["ready"];
    let kept_asked: &[&str] = &[
        "ready",
        "kept",
        "asked",
        "waits for the answer",
        "discarded",
        "left",
    ];
    // Windows hears a no, and the question comes after that.
    let not_yet: &[&str] = &[
        "ready",
        "kept",
        "not yet",
        "asked",
        "waits for the answer",
        "discarded",
        "left",
    ];
    #[cfg_attr(windows, allow(unused))]
    let three_kept: &[&str] = &["ready", "kept 1", "kept 2", "kept 3"];
    let three_twice: &[&str] = &[
        "ready", "kept 1", "kept 2", "kept 3", "kept 1", "kept 2", "kept 3", "goes on", "left",
    ];
    let others_twice: &[&str] = &[
        "ready", "kept 2", "kept 3", "kept 2", "kept 3", "goes on", "left",
    ];
    let own: &[&str] = &[
        "ready",
        "own quit",
        "asked",
        "waits for the answer",
        "discarded",
        "left",
    ];
    let cases: &[(&str, &[&str])] = if cfg!(windows) {
        &[
            ("shutdown dirty", not_yet),
            ("shutdown dirty arabic", not_yet),
            // The Restart Manager closes the app for an installer.
            ("installer dirty", not_yet),
            // One question, however often the system asks.
            (
                "shutdown dirty twice",
                &[
                    "ready",
                    "kept",
                    "not yet",
                    "kept",
                    "not yet",
                    "asked",
                    "kept",
                    "not yet",
                    "waits for the answer",
                    "discarded",
                    "left",
                ],
            ),
            (
                "shutdown dirty anyway",
                &[
                    "ready",
                    "kept",
                    "not yet",
                    "asked",
                    "kept",
                    "kept",
                    "waits for the answer",
                    "discarded",
                    "left",
                ],
            ),
            // Once it is saved, the next end is not held up.
            (
                "shutdown dirty saves",
                &[
                    "ready",
                    "kept",
                    "not yet",
                    "asked",
                    "waits for the answer",
                    "saved",
                    "goes on",
                    "left",
                ],
            ),
            // The person stopped it, and shuts down again later.
            (
                "shutdown dirty keeps",
                &[
                    "ready",
                    "kept",
                    "not yet",
                    "asked",
                    "waits for the answer",
                    "keeps editing",
                    "kept",
                    "not yet",
                    "asked",
                    "waits for the answer",
                    "discarded",
                    "left",
                ],
            ),
            // A no means nothing any more: only the copy counts.
            (
                "forced dirty",
                &["ready", "kept", "kept", "goes on", "left"],
            ),
            (
                "shutdown job",
                &[
                    "ready",
                    "not yet",
                    "asks about the print job",
                    "goes on",
                    "left",
                ],
            ),
            // The job runs as long as this program, unless the person stops it.
            (
                "shutdown job stops",
                &[
                    "ready",
                    "not yet",
                    "asks about the print job",
                    "goes on",
                    "the job ends",
                    "goes on",
                    "left",
                ],
            ),
            // First about the job, and then about the changes.
            (
                "shutdown dirty job",
                &[
                    "ready",
                    "kept",
                    "not yet",
                    "asks about the print job",
                    "goes on",
                    "the job ends",
                    "asked",
                    "waits for the answer",
                    "discarded",
                    "left",
                ],
            ),
            ("shutdown", &["ready", "goes on", "left"]),
            ("called-off", &["ready", "goes on", "left"]),
            (
                "shutdown three",
                &[
                    "ready", "kept 1", "kept 2", "kept 3", "not yet", "asked 1", "closed 1",
                    "asked 2", "closed 2", "asked 3", "closed 3", "left",
                ],
            ),
            (
                "shutdown three stays",
                &[
                    "ready",
                    "kept 1",
                    "kept 2",
                    "kept 3",
                    "not yet",
                    "asked 1",
                    "closed 1",
                    "asked 2",
                    "keeps editing 2",
                    "goes on",
                    "left",
                ],
            ),
            // Nobody can tell how far the first one is, so nothing waits for it.
            (
                "shutdown three confused",
                &[
                    "ready", "kept 1", "kept 2", "kept 3", "not yet", "asked 1", "closed 1",
                    "goes on", "left",
                ],
            ),
            // Two may close, and the third one asks for all of them.
            (
                "shutdown three mixed",
                &[
                    "ready", "kept 1", "kept 2", "kept 3", "kept 1", "kept 2", "not yet",
                    "asked 3", "closed 3", "goes on", "left",
                ],
            ),
            (
                "shutdown three slow",
                &[
                    "ready",
                    "kept 1",
                    "no time 2",
                    "no time 3",
                    "not yet",
                    "asked 1",
                    "closed 1",
                    "asked 2",
                    "closed 2",
                    "asked 3",
                    "closed 3",
                    "left",
                ],
            ),
            // The time that the first one took says nothing about the next.
            (
                "shutdown three slow again",
                &[
                    "ready",
                    "kept 1",
                    "no time 2",
                    "no time 3",
                    "not yet",
                    "kept 1",
                    "kept 2",
                    "kept 3",
                    "not yet",
                    "asked 1",
                    "closed 1",
                    "asked 2",
                    "closed 2",
                    "asked 3",
                    "closed 3",
                    "left",
                ],
            ),
            (
                "shutdown three panics",
                &[
                    "ready", "kept 2", "kept 3", "not yet", "asked 1", "closed 1", "asked 2",
                    "closed 2", "asked 3", "closed 3", "left",
                ],
            ),
            (
                "shutdown three fails unheard",
                &[
                    "ready", "kept 2", "kept 3", "not yet", "asked 1", "closed 1", "asked 2",
                    "closed 2", "asked 3", "closed 3", "left",
                ],
            ),
            ("forced three", three_twice),
            ("forced three late", three_twice),
            ("forced three panics", others_twice),
            ("forced three fails unheard", others_twice),
            (
                "forced three slow again",
                &[
                    "ready",
                    "kept 1",
                    "no time 2",
                    "no time 3",
                    "kept 1",
                    "kept 2",
                    "kept 3",
                    "kept 1",
                    "kept 2",
                    "kept 3",
                    "kept 1",
                    "kept 2",
                    "kept 3",
                    "goes on",
                    "left",
                ],
            ),
        ]
    } else if cfg!(target_os = "linux") {
        &[
            ("term dirty", kept),
            ("hangup dirty", kept),
            ("term", nothing),
            ("term three", three_kept),
            ("term three slow", three_kept),
            ("term three panics", &["ready", "kept 2", "kept 3"]),
            ("hangup three fails unheard", &["ready", "kept 2", "kept 3"]),
        ]
    } else {
        &[
            // What happens without the kit: the work is gone. A window with neither
            // a menu of its own nor Settings or help beside it has no Quit item.
            ("quit dirty menu settings unprotected", nothing),
            ("dock dirty unprotected", nothing),
            // The app's own item asks by itself, and nothing asks again.
            ("quit dirty menu", own),
            ("quit dirty menu settings", asked),
            ("quit dirty menu help", asked),
            ("quit dirty menu print", own),
            ("quit menu", &["ready", "own quit", "closed", "left"]),
            ("quit menu settings", closed),
            ("quit menu help", closed),
            ("quit menu print", &["ready", "own quit", "closed", "left"]),
            ("dock dirty", asked),
            ("dock dirty settings", asked),
            ("dock dirty help", asked),
            ("dock dirty print", asked),
            ("dock", closed),
            ("dock settings", closed),
            // The end of the session asks too, with the copy made before that.
            ("shutdown dirty", kept_asked),
            ("signout dirty settings", kept_asked),
            (
                "shutdown dirty saves",
                &["ready", "kept", "asked", "waits for the answer", "saved"],
            ),
            (
                "shutdown dirty keeps",
                &[
                    "ready",
                    "kept",
                    "asked",
                    "waits for the answer",
                    "keeps editing",
                    "kept",
                    "asked",
                    "waits for the answer",
                    "discarded",
                    "left",
                ],
            ),
            (
                "shutdown job",
                &["ready", "asks about the print job", "goes on", "left"],
            ),
            // The job runs as long as this program, unless the person stops it.
            (
                "shutdown job stops",
                &[
                    "ready",
                    "asks about the print job",
                    "goes on",
                    "the job ends",
                ],
            ),
            // First about the job, and then about the changes.
            (
                "shutdown dirty job",
                &[
                    "ready",
                    "kept",
                    "asks about the print job",
                    "goes on",
                    "the job ends",
                    "asked",
                    "waits for the answer",
                    "discarded",
                    "left",
                ],
            ),
            ("shutdown", nothing),
            ("term dirty", kept),
            ("term", nothing),
            (
                "shutdown three",
                &[
                    "ready", "kept 1", "kept 2", "kept 3", "asked 1", "closed 1", "asked 2",
                    "closed 2", "asked 3", "closed 3", "left",
                ],
            ),
            (
                "shutdown three stays",
                &[
                    "ready",
                    "kept 1",
                    "kept 2",
                    "kept 3",
                    "asked 1",
                    "closed 1",
                    "asked 2",
                    "keeps editing 2",
                    "goes on",
                    "left",
                ],
            ),
            (
                "shutdown three confused",
                &[
                    "ready", "kept 1", "kept 2", "kept 3", "asked 1", "closed 1", "goes on", "left",
                ],
            ),
            (
                "shutdown three mixed",
                &[
                    "ready", "kept 1", "kept 2", "kept 3", "asked 3", "closed 3", "goes on", "left",
                ],
            ),
            ("term three slow", three_kept),
            (
                "shutdown three panics",
                &[
                    "ready", "kept 2", "kept 3", "asked 1", "closed 1", "asked 2", "closed 2",
                    "asked 3", "closed 3", "left",
                ],
            ),
            ("hangup three fails unheard", &["ready", "kept 2", "kept 3"]),
            // One question after the other, and one that goes on stops Quit.
            (
                "dock three",
                &[
                    "ready", "asked 1", "closed 1", "asked 2", "closed 2", "asked 3", "closed 3",
                    "left",
                ],
            ),
            (
                "dock three stays",
                &[
                    "ready",
                    "asked 1",
                    "closed 1",
                    "asked 2",
                    "keeps editing 2",
                    "goes on",
                    "left",
                ],
            ),
        ]
    };
    let folder = tempfile::tempdir().unwrap();
    let mut wrong = 0;
    // Windows of macOS would take the focus from each other.
    let at_once = if cfg!(target_os = "macos") { 1 } else { 4 };
    let ends: Vec<_> = cases
        .chunks(at_once)
        .flat_map(|cases| {
            std::thread::scope(|scope| {
                let starts: Vec<_> = cases
                    .iter()
                    .map(|(case, _)| scope.spawn(|| start(case, folder.path())))
                    .collect();
                let ends = starts.into_iter().map(|started| started.join().unwrap());
                ends.collect::<Vec<_>>()
            })
        })
        .collect();
    for ((case, expected), (lines, status)) in cases.iter().zip(ends) {
        // A signal still ends the program as a signal does.
        let ended = status.success() != (case.starts_with("term") || case.starts_with("hangup"));
        let right = lines == *expected && ended;
        println!(
            "{} {case}: {lines:?}, {status}",
            if right { "ok  " } else { "FAIL" }
        );
        if !right {
            println!("     expected {expected:?}");
            wrong += 1;
        }
    }
    assert_eq!(wrong, 0, "cases went wrong");
}
