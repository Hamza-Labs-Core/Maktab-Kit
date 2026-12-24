// SPDX-License-Identifier: MPL-2.0
//! The end of the session and Quit, each in a program of its own: the system
//! ends this one for real. Windows gets its two messages, macOS and Linux the
//! signal, and macOS also Quit from the menu, with Settings, help or the print
//! window in front, and the message of a shutdown.
//!
//! What a program did stands in a file, since it may not get to say it.
#[path = "../../../print/tests/sample/mod.rs"]
mod sample;

use maktab_kit::print::session::Config;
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

/// Three windows with unsaved work in one program.
fn three(case: &str) {
    let has = |word: &str| case.split(' ').any(|w| w == word);
    let (stays, panics, fails) = (has("stays"), has("panics"), has("fails"));
    let before = Rc::new(Cell::new(maktab_kit::session::TIME));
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
            let before = before.clone();
            maktab_kit::session::install(
                &ui,
                move |_, left| {
                    // Each one takes some of the time from those after it.
                    assert!(left <= before.replace(left));
                    assert!(number == 1 || left < maktab_kit::session::TIME);
                    std::thread::sleep(Duration::from_millis(50));
                    assert!(!panics || number != 1, "this window has a mistake");
                    if fails && number == 1 {
                        return false;
                    }
                    log(&format!("kept {number}"));
                    true
                },
                |ui| ui.get_asks_unsaved(),
            );
            ui.show().unwrap();
            ui
        })
        .collect();
    let (weak, what) = (windows[0].as_weak(), case.to_owned());
    later(1500, move || {
        log("ready");
        system::end(&weak.unwrap(), &what);
    });
    later(8000, || {
        log("goes on");
        slint::quit_event_loop().unwrap();
    });
    slint::run_event_loop().unwrap();
    log("left");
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
    let weak = ui.as_weak();
    ui.on_answered(move |answer| {
        if answer == UnsavedAnswer::Discard {
            log("discarded");
            weak.unwrap().hide().unwrap();
        }
    });
    if !has("unprotected") {
        let unsaved = dirty.clone();
        maktab_kit::session::install(
            &ui,
            move |_, left| {
                assert!(left <= maktab_kit::session::TIME && !left.is_zero());
                if unsaved.get() {
                    log("kept");
                }
                true
            },
            |ui| ui.get_asks_unsaved(),
        );
    }
    ui.show().unwrap();

    let weak = ui.as_weak();
    let over = case.to_owned();
    later(1000, move || {
        let ui = weak.unwrap();
        let has = |word: &str| over.split(' ').any(|w| w == word);
        if cfg!(target_os = "macos") {
            // Started by a program and not by a person, it is not the active
            // app, and only an active window sets its menu.
            use slint::winit_030::WinitWindowAccessor;
            ui.window()
                .with_winit_window(|window| window.focus_window());
        }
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
    });
    let weak = ui.as_weak();
    let what = case.to_owned();
    later(2500, move || {
        log("ready");
        system::end(&weak.unwrap(), &what);
    });
    // Still here: the person is being asked, or goes on.
    let weak = ui.as_weak();
    later(4500, move || {
        let ui = weak.unwrap();
        log(if ui.get_asks_unsaved() {
            "waits for the answer"
        } else {
            "goes on"
        });
        assert!(!ui.get_asks_unsaved() || !ui.global::<PrintState>().get_open());
        if ui.get_asks_unsaved() {
            ui.set_asks_unsaved(false);
            ui.invoke_answered(UnsavedAnswer::Discard);
        } else {
            slint::quit_event_loop().unwrap();
        }
    });
    slint::run_event_loop().unwrap();
    log("left");
}

#[cfg(windows)]
mod system {
    use maktab_kit_gallery::PrintSample;
    use slint::ComponentHandle;
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SendMessageW, WM_ENDSESSION, WM_QUERYENDSESSION,
    };

    pub fn end(ui: &PrintSample, case: &str) {
        let window = ui.window().with_winit_window(|window| {
            let handle = window.window_handle().unwrap().as_raw();
            let RawWindowHandle::Win32(handle) = handle else {
                panic!("no window of Windows")
            };
            handle.hwnd.get() as HWND
        });
        let send = |message, w| {
            // SAFETY: a window of this thread, and messages without pointers.
            unsafe { SendMessageW(window.unwrap(), message, w, 0) }
        };
        assert_eq!(send(WM_QUERYENDSESSION, 0), 1, "the shutdown goes on");
        // Another program stopped it, or it really comes.
        send(WM_ENDSESSION, usize::from(!case.contains("called-off")));
    }
}

#[cfg(target_os = "linux")]
mod system {
    use maktab_kit_gallery::PrintSample;

    pub fn end(_: &PrintSample, case: &str) {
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
    use std::ffi::{CStr, c_char};
    use std::ptr::null_mut;

    const fn code(letters: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*letters)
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

    pub fn end(_: &PrintSample, case: &str) {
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
    #[cfg_attr(windows, allow(unused))]
    let three_kept: &[&str] = &["ready", "kept 1", "kept 2", "kept 3"];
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
            (
                "shutdown dirty",
                &["ready", "kept", "kept", "goes on", "left"],
            ),
            ("called-off dirty", &["ready", "kept", "goes on", "left"]),
            ("shutdown", &["ready", "goes on", "left"]),
        ]
    } else if cfg!(target_os = "linux") {
        &[
            ("term dirty", kept),
            ("hangup dirty", kept),
            ("term", nothing),
            ("term three", three_kept),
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
            ("shutdown dirty", kept),
            ("signout dirty settings", kept),
            ("shutdown", nothing),
            ("term dirty", kept),
            ("term", nothing),
            ("shutdown three", three_kept),
            ("shutdown three panics", &["ready", "kept 2", "kept 3"]),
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
