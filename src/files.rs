// SPDX-License-Identifier: MPL-2.0
//! The system's own window for opening files, on Windows, macOS and Linux.
//!
//! The app's window keeps painting while it is open. On Linux it comes from
//! the desktop portal, or from `zenity` where there is no portal. Where there
//! is neither, the answer is [`Answer::Unavailable`] and the app asks for the
//! path itself.
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::Duration;

/// What to ask for.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    pub title: String,
    /// The kinds of file to choose from: a name to show and the endings
    /// without a dot. `"*"` is every file.
    pub kinds: Vec<(String, Vec<String>)>,
    /// Where to start, if it is still there: see `recent::Shown::folder`.
    pub folder: Option<PathBuf>,
    /// Several files can be chosen, not just one.
    pub many: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// One file or several, in the order the system gives them.
    Files(Vec<PathBuf>),
    Cancelled,
    /// This computer has no such window (some Linux desktops).
    Unavailable,
}

type Stand = Box<dyn FnMut(&Ask) -> Answer>;

thread_local! {
    static ASKING: Cell<bool> = const { Cell::new(false) };
    static STAND_IN: RefCell<Option<Stand>> = const { RefCell::new(None) };
}

/// For tests: from now on `answer` answers on this thread, at once, and the
/// system's window never opens.
pub fn stand_in(answer: impl FnMut(&Ask) -> Answer + 'static) {
    STAND_IN.set(Some(Box::new(answer)));
}

/// The system's window is open.
pub fn asking() -> bool {
    ASKING.get()
}

/// Opens the system's window over `window` and calls `then` with the answer,
/// later, on this thread. While one is open, asking again does nothing and
/// returns false.
pub fn open(window: &slint::Window, ask: Ask, then: impl FnOnce(Answer) + 'static) -> bool {
    if ASKING.replace(true) {
        return false;
    }
    let stood_in = STAND_IN.with_borrow_mut(|answer| answer.as_mut().map(|answer| answer(&ask)));
    if let Some(answer) = stood_in {
        ASKING.set(false);
        then(answer);
        return true;
    }
    show(&window.window_handle(), ask, move |answer| {
        ASKING.set(false);
        then(answer);
    });
    true
}

fn dialog(ask: &Ask, parent: &slint::WindowHandle) -> rfd::AsyncFileDialog {
    let mut dialog = rfd::AsyncFileDialog::new()
        .set_title(&ask.title)
        .set_parent(parent);
    for (name, endings) in &ask.kinds {
        // macOS shows one list of every ending and has no word for all files.
        if cfg!(target_os = "macos") && endings.iter().any(|ending| ending == "*") {
            continue;
        }
        dialog = dialog.add_filter(name, endings);
    }
    dialog
}

async fn choose(dialog: rfd::AsyncFileDialog, many: bool) -> Vec<PathBuf> {
    let files = if many {
        dialog.pick_files().await.unwrap_or_default()
    } else {
        dialog.pick_file().await.into_iter().collect()
    };
    files.iter().map(|file| file.path().to_owned()).collect()
}

/// The panel belongs to the thread of the windows and tells when it is done.
#[cfg(target_os = "macos")]
fn show(parent: &slint::WindowHandle, ask: Ask, then: impl FnOnce(Answer) + 'static) {
    let mut dialog = dialog(&ask, parent);
    if let Some(folder) = &ask.folder {
        dialog = dialog.set_directory(folder);
    }
    let then = std::rc::Rc::new(Cell::new(Some(then)));
    let answer = then.clone();
    let waiting = slint::spawn_local(async move {
        let files = choose(dialog, ask.many).await;
        if let Some(then) = answer.take() {
            then(if files.is_empty() {
                Answer::Cancelled
            } else {
                Answer::Files(files)
            });
        }
    });
    if waiting.is_err()
        && let Some(then) = then.take()
    {
        then(Answer::Unavailable);
    }
}

/// The window runs on a thread of its own, so that even one that is slow to
/// appear, over a folder that is slow to answer, never holds up the app.
#[cfg(not(target_os = "macos"))]
fn show(parent: &slint::WindowHandle, ask: Ask, then: impl FnOnce(Answer) + 'static) {
    let dialog = dialog(&ask, parent);
    let (answer, answered) = mpsc::channel();
    let started = std::thread::Builder::new().spawn(move || {
        let folder = ask.folder.filter(|folder| folder.is_dir());
        let dialog = match folder {
            Some(folder) => dialog.set_directory(folder),
            None => dialog,
        };
        let start = std::time::Instant::now();
        let files = wait(choose(dialog, ask.many));
        let _ = answer.send(judge(files, start.elapsed()));
    });
    // Without the thread the channel is closed, which reads as unavailable.
    drop(started);
    later(answered, move |answer| {
        then(answer.unwrap_or(Answer::Unavailable));
    });
}

/// On Linux a window that could not be shown and one that was closed give the
/// same empty answer. Nobody closes a window this fast.
#[cfg(not(target_os = "macos"))]
fn judge(files: Vec<PathBuf>, took: Duration) -> Answer {
    if !files.is_empty() {
        Answer::Files(files)
    } else if cfg!(target_os = "linux") && took < Duration::from_millis(400) {
        Answer::Unavailable
    } else {
        Answer::Cancelled
    }
}

/// Runs a future to its end on this thread, which has nothing else to do.
#[cfg(not(target_os = "macos"))]
fn wait<T>(future: impl Future<Output = T>) -> T {
    use std::task::{Context, Poll, Wake, Waker};
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(std::sync::Arc::new(Unpark(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
        std::thread::park();
    }
}

/// Calls `then` on this thread with what another one sends; `None` when it
/// ended without sending.
fn later<T: 'static>(answered: Receiver<T>, then: impl FnOnce(Option<T>) + 'static) {
    slint::Timer::single_shot(Duration::from_millis(50), move || {
        match answered.try_recv() {
            Ok(answer) => then(Some(answer)),
            Err(TryRecvError::Empty) => later(answered, then),
            Err(TryRecvError::Disconnected) => then(None),
        }
    });
}

/// Calls `then` with the path and whether a file is there. A disk that does not
/// answer at once (a network folder that is away) is asked in the background.
pub fn when_found(path: PathBuf, then: impl FnOnce(PathBuf, bool) + 'static) {
    let (answer, answered) = mpsc::channel();
    let asked = path.clone();
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = answer.send(asked.is_file());
    });
    match answered.recv_timeout(Duration::from_millis(100)) {
        Ok(found) => then(path, found),
        Err(RecvTimeoutError::Timeout) => later(answered, move |found| {
            then(path, found.unwrap_or(false));
        }),
        // It could not be asked: let the app try, and say what went wrong.
        Err(RecvTimeoutError::Disconnected) => then(path, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn an_answer_is_told_from_a_window_that_never_came() {
        let quick = Duration::from_millis(20);
        let slow = Duration::from_secs(2);
        let file = PathBuf::from("a.docx");
        let chosen = Answer::Files(vec![file.clone()]);
        assert_eq!(judge(vec![file], quick), chosen);
        assert_eq!(judge(vec![], slow), Answer::Cancelled);
        let none = if cfg!(target_os = "linux") {
            Answer::Unavailable
        } else {
            Answer::Cancelled
        };
        assert_eq!(judge(vec![], quick), none);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_future_that_waits_is_waited_for() {
        let mut polls = 0;
        let value = wait(std::future::poll_fn(|context| {
            polls += 1;
            if polls == 3 {
                return std::task::Poll::Ready(7);
            }
            let waker = context.waker().clone();
            std::thread::spawn(move || waker.wake());
            std::task::Poll::Pending
        }));
        assert_eq!(value, 7);
    }

    #[test]
    fn a_file_is_looked_for_before_it_is_opened() {
        i_slint_backend_testing::init_no_event_loop();
        let dir = tempfile::tempdir().unwrap();
        let there = dir.path().join("a.docx");
        std::fs::write(&there, "a").unwrap();
        for (path, expected) in [
            (there, true),
            (dir.path().join("gone.docx"), false),
            (dir.path().to_owned(), false),
        ] {
            let found = std::rc::Rc::new(Cell::new(None));
            let sink = found.clone();
            when_found(path, move |_, there| sink.set(Some(there)));
            // A busy machine may take the slower way.
            for _ in 0..200 {
                if found.get().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
                i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(60));
            }
            assert_eq!(found.get(), Some(expected));
        }
    }
}
