// SPDX-License-Identifier: MPL-2.0
//! The terminal of a program that has none of its own.
//!
//! On Windows the app is built for the GUI subsystem, so that starting it
//! from the Start menu, or by opening a file, shows no console window. Such
//! a program starts with no standard output and no standard error, unless
//! they were redirected. So:
//!
//! - [`attach`] joins the terminal the app was started from, where there is
//!   one, and the output of the command line goes there as before. A stream
//!   that was redirected to a file or a pipe is left as it is.
//! - [`detach`] leaves that terminal again, once the app is about to show
//!   its window. A program attached to a terminal is ended with it: by
//!   Ctrl+C there, or by closing it. The window must outlive both.
//! - [`fail`] reports the error that ends a start of the window. With
//!   nowhere to write it, it shows it in a message box: the app never
//!   just fails to appear. [`inform`] does the same for help, with the
//!   information icon.
//!
//! Elsewhere there is nothing to attach, and errors go to standard error.
//!
//! The shell does not wait for a GUI program, so in a terminal its prompt
//! comes back before the output does. `start /wait`, a pipe or a redirection
//! waits for it.

use std::sync::{Mutex, PoisonError};

/// One of the three standard streams of the process.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stream {
    Input,
    Output,
    Error,
}
const STREAMS: [Stream; 3] = [Stream::Input, Stream::Output, Stream::Error];

/// What the decisions below ask of the system. The tests answer in its
/// place.
trait System {
    /// The stream leads somewhere: a file, a pipe or a console.
    fn open(&self, stream: Stream) -> bool;
    /// Joins the console of the parent. `false` when the parent has none.
    /// The streams that were open stay as they were.
    fn join(&mut self) -> bool;
    /// Points the stream at the console joined.
    fn point(&mut self, stream: Stream);
    /// Closes a stream pointed at the console: it leads nowhere again.
    fn close(&mut self, stream: Stream);
    /// Leaves the console joined.
    fn leave(&mut self);
    /// Writes the message on standard error.
    fn print(&mut self, message: &str);
    /// Shows the message in a box titled with the name of the app, as an
    /// error or as plain information.
    fn show(&mut self, app: &str, message: &str, error: bool);
}

/// The console of the parent, while the app is joined to it.
struct Console<S> {
    system: S,
    /// The app has joined the console of its parent.
    joined: bool,
    /// The streams pointed at that console, in the order of [`STREAMS`].
    pointed: [bool; 3],
}

impl<S> Console<S> {
    const fn new(system: S) -> Self {
        Self {
            system,
            joined: false,
            pointed: [false; 3],
        }
    }
}

impl<S: System> Console<S> {
    /// Joins the console of the parent when a stream leads nowhere, and
    /// points at it every stream that does.
    fn attach(&mut self) {
        let missing = STREAMS.map(|stream| !self.system.open(stream));
        if self.joined || !missing.contains(&true) || !self.system.join() {
            return;
        }
        self.joined = true;
        for (i, stream) in STREAMS.into_iter().enumerate() {
            if missing[i] {
                self.system.point(stream);
                self.pointed[i] = true;
            }
        }
    }

    /// Leaves the console joined, and closes the streams pointed at it.
    fn detach(&mut self) {
        if !self.joined {
            return;
        }
        for (i, stream) in STREAMS.into_iter().enumerate() {
            if std::mem::take(&mut self.pointed[i]) {
                self.system.close(stream);
            }
        }
        self.system.leave();
        self.joined = false;
    }

    /// Writes the message on standard error, and shows it in a box when
    /// standard error leads nowhere.
    fn tell(&mut self, app: &str, message: &str, error: bool) {
        self.system.print(message);
        if !self.system.open(Stream::Error) {
            self.system.show(app, message, error);
        }
    }
}

static CONSOLE: Mutex<Console<Native>> = Mutex::new(Console::new(Native));

fn console() -> std::sync::MutexGuard<'static, Console<Native>> {
    CONSOLE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Joins the terminal of the parent, where there is one. Call it first.
pub fn attach() {
    console().attach();
}

/// Leaves the terminal joined by [`attach`]. Call it when the app is about
/// to show its window, so that Ctrl+C in the terminal, or closing it, does
/// not end the app and lose what is being edited. From here on an error is
/// shown in a message box, unless standard error was redirected.
///
/// Stop any background thread that writes to standard error (or the other
/// standard streams) before calling `detach`: on Windows, closing the console
/// handles while another thread is still writing to them can race with the
/// system reusing those handle numbers.
pub fn detach() {
    console().detach();
}

/// Reports the error that keeps the window of `app` from opening: on
/// standard error, and in a message box when that leads nowhere.
pub fn fail(app: &str, message: &str) {
    console().tell(app, message, true);
}

/// Tells the user something that is no error, such as how to open a
/// document: on standard error, and in a message box with the information
/// icon when that leads nowhere.
pub fn inform(app: &str, message: &str) {
    console().tell(app, message, false);
}

/// The system itself.
struct Native;

#[cfg(not(windows))]
impl System for Native {
    fn open(&self, _: Stream) -> bool {
        true
    }
    fn join(&mut self) -> bool {
        false
    }
    fn point(&mut self, _: Stream) {}
    fn close(&mut self, _: Stream) {}
    fn leave(&mut self) {}
    fn print(&mut self, message: &str) {
        eprintln!("{message}");
    }
    fn show(&mut self, _: &str, _: &str, _: bool) {}
}

#[cfg(windows)]
mod windows {
    use super::{Native, STREAMS, Stream, System};
    use std::{ffi::c_void, fs::OpenOptions, os::windows::io::IntoRawHandle, ptr::null_mut};

    type Handle = *mut c_void;
    /// ATTACH_PARENT_PROCESS.
    const PARENT: u32 = u32::MAX;
    /// MB_SETFOREGROUND, with MB_ICONERROR or MB_ICONINFORMATION.
    const FOREGROUND: u32 = 0x1_0000;
    const ERROR_ICON: u32 = 0x10;
    const INFORMATION_ICON: u32 = 0x40;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process: u32) -> i32;
        fn FreeConsole() -> i32;
        fn GetStdHandle(which: u32) -> Handle;
        fn SetStdHandle(which: u32, handle: Handle) -> i32;
        fn GetFileType(handle: Handle) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(owner: Handle, text: *const u16, caption: *const u16, kind: u32) -> i32;
    }

    /// STD_INPUT_HANDLE, STD_OUTPUT_HANDLE and STD_ERROR_HANDLE.
    fn id(stream: Stream) -> u32 {
        (match stream {
            Stream::Input => -10i32,
            Stream::Output => -11,
            Stream::Error => -12,
        }) as u32
    }

    /// The standard handle, when it leads somewhere: a file, a pipe or a
    /// console. A GUI program can be handed a number that is no handle of
    /// its own, which has no file type.
    fn handle(stream: Stream) -> Option<Handle> {
        // SAFETY: both calls only read; a handle that is not one is refused.
        unsafe {
            let handle = GetStdHandle(id(stream));
            (!handle.is_null() && handle as isize != -1 && GetFileType(handle) != 0)
                .then_some(handle)
        }
    }

    impl System for Native {
        fn open(&self, stream: Stream) -> bool {
            handle(stream).is_some()
        }
        fn join(&mut self) -> bool {
            let open = STREAMS.map(|stream| (stream, handle(stream)));
            // SAFETY: takes no pointer; it fails when the parent has no
            // console.
            if unsafe { AttachConsole(PARENT) } == 0 {
                return false;
            }
            for (stream, handle) in open {
                if let Some(handle) = handle {
                    // SAFETY: the handle was the stream before the call and
                    // is still open: a redirection is kept.
                    unsafe { SetStdHandle(id(stream), handle) };
                }
            }
            true
        }
        fn point(&mut self, stream: Stream) {
            let name = if stream == Stream::Input {
                "CONIN$"
            } else {
                "CONOUT$"
            };
            if let Ok(console) = OpenOptions::new().read(true).write(true).open(name) {
                // SAFETY: the handle is open, and is the stream of the
                // process until `close` closes it.
                unsafe { SetStdHandle(id(stream), console.into_raw_handle()) };
            }
        }
        fn close(&mut self, stream: Stream) {
            let handle = handle(stream);
            // A thread still writing to the stream while it is closed could
            // write to a handle the system has since given to something
            // else. No thread of the app writes to its streams in the
            // background today; one that does must stop before `detach`.
            // SAFETY: the stream leads nowhere from here on, and the handle
            // closed is the one `point` opened, used by nothing else.
            unsafe {
                SetStdHandle(id(stream), null_mut());
                if let Some(handle) = handle {
                    CloseHandle(handle);
                }
            }
        }
        fn leave(&mut self) {
            // SAFETY: takes nothing; the app has no console afterwards.
            unsafe { FreeConsole() };
        }
        fn print(&mut self, message: &str) {
            eprintln!("{message}");
        }
        fn show(&mut self, app: &str, message: &str, error: bool) {
            let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
            let (text, caption) = (wide(message), wide(app));
            let icon = if error { ERROR_ICON } else { INFORMATION_ICON };
            // SAFETY: both strings end in a NUL and outlive the call; the
            // box has no owner window.
            unsafe {
                MessageBoxW(
                    null_mut(),
                    text.as_ptr(),
                    caption.as_ptr(),
                    FOREGROUND | icon,
                )
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A system that answers from a script and notes what it was asked.
    struct Fake {
        /// The streams that lead somewhere, in the order of [`STREAMS`].
        open: [bool; 3],
        /// The parent has a console to join.
        terminal: bool,
        asked: Vec<String>,
    }
    impl Fake {
        /// Started with these streams redirected, from a terminal or not.
        fn started(open: [bool; 3], terminal: bool) -> Console<Fake> {
            Console::new(Fake {
                open,
                terminal,
                asked: vec![],
            })
        }
    }
    impl System for Fake {
        fn open(&self, stream: Stream) -> bool {
            self.open[stream as usize]
        }
        fn join(&mut self) -> bool {
            self.asked.push("join".into());
            self.terminal
        }
        fn point(&mut self, stream: Stream) {
            self.open[stream as usize] = true;
            self.asked.push(format!("point {stream:?}"));
        }
        fn close(&mut self, stream: Stream) {
            self.open[stream as usize] = false;
            self.asked.push(format!("close {stream:?}"));
        }
        fn leave(&mut self) {
            self.asked.push("leave".into());
        }
        fn print(&mut self, message: &str) {
            self.asked.push(format!("print {message}"));
        }
        fn show(&mut self, app: &str, message: &str, error: bool) {
            let kind = if error { "error" } else { "information" };
            self.asked.push(format!("{kind} box {app}: {message}"));
        }
    }
    fn asked(console: &mut Console<Fake>) -> Vec<String> {
        std::mem::take(&mut console.system.asked)
    }

    /// From the Start menu there is no terminal and no stream: the error is
    /// shown in a box.
    #[test]
    fn with_no_terminal_an_error_is_a_message_box() {
        let mut console = Fake::started([false; 3], false);
        console.attach();
        assert_eq!(asked(&mut console), ["join"]);
        console.tell("App", "no such file", true);
        assert_eq!(
            asked(&mut console),
            ["print no such file", "error box App: no such file"]
        );
        // Nothing was joined, so there is nothing to leave.
        console.detach();
        assert!(asked(&mut console).is_empty());
    }

    /// In a terminal the streams are pointed at it, and an error is written
    /// there: no box. Once the window is due, the app leaves the terminal,
    /// and a later error needs the box.
    #[test]
    fn in_a_terminal_the_app_joins_it_until_its_window_shows() {
        let mut console = Fake::started([false; 3], true);
        console.attach();
        assert_eq!(
            asked(&mut console),
            ["join", "point Input", "point Output", "point Error"]
        );
        // Joining twice asks nothing more of the system.
        console.attach();
        assert!(asked(&mut console).is_empty());
        console.tell("App", "usage", true);
        assert_eq!(asked(&mut console), ["print usage"]);

        console.detach();
        assert_eq!(
            asked(&mut console),
            ["close Input", "close Output", "close Error", "leave"]
        );
        console.tell("App", "the window failed", true);
        assert_eq!(
            asked(&mut console),
            [
                "print the window failed",
                "error box App: the window failed"
            ]
        );
        // Leaving twice asks nothing more of the system.
        console.detach();
        assert!(asked(&mut console).is_empty());
    }

    /// With every stream redirected, as by a script or a test, the terminal
    /// is left alone and no box is ever shown.
    #[test]
    fn redirected_streams_are_left_alone() {
        let mut console = Fake::started([true; 3], true);
        console.attach();
        console.tell("App", "failed", true);
        console.detach();
        console.tell("App", "failed again", true);
        assert_eq!(asked(&mut console), ["print failed", "print failed again"]);
    }

    /// `app > out.txt` in a terminal: the file keeps standard output, the
    /// terminal gets the rest, and leaving it closes only what it got.
    #[test]
    fn a_redirection_is_kept_beside_the_terminal() {
        let mut console = Fake::started([false, true, false], true);
        console.attach();
        assert_eq!(asked(&mut console), ["join", "point Input", "point Error"]);
        console.detach();
        assert_eq!(asked(&mut console), ["close Input", "close Error", "leave"]);
        assert_eq!(console.system.open, [false, true, false]);
    }

    /// Help is shown as information, not as an error.
    #[test]
    fn help_is_shown_as_information() {
        let mut console = Fake::started([false; 3], false);
        console.tell("App", "how to open a file", false);
        assert_eq!(
            asked(&mut console),
            [
                "print how to open a file",
                "information box App: how to open a file"
            ]
        );
    }
}
