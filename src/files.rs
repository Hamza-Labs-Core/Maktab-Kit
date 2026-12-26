// SPDX-License-Identifier: MPL-2.0
//! The system's own windows for opening and saving files, on Windows, macOS
//! and Linux.
//!
//! The app's window keeps painting while one is open. On Linux they come from
//! the desktop portal, or from `zenity` where there is no portal. Where there
//! is neither, the answer is [`Answer::Unavailable`] and the app asks for the
//! path itself.
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Which files to ask for.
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

/// Where to ask for, to save a file.
#[derive(Clone, Debug, Default)]
pub struct Save {
    pub title: String,
    /// The kinds of file that can be written, as in [`Ask`]. A name without
    /// one of these endings gets that of `name`, or the first one.
    pub kinds: Vec<(String, Vec<String>)>,
    pub folder: Option<PathBuf>,
    /// The name to suggest, with its ending.
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// One file or several, in the order the system gives them. For
    /// [`save`], the one place to write to.
    Files(Vec<PathBuf>),
    Cancelled,
    /// This computer has no such window (some Linux desktops).
    Unavailable,
}

type StandIn<Q> = RefCell<Option<Box<dyn FnMut(&Q) -> Answer>>>;
type Disk = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

thread_local! {
    static ASKING: Cell<bool> = const { Cell::new(false) };
    static OPENS: StandIn<Ask> = const { RefCell::new(None) };
    static SAVES: StandIn<Save> = const { RefCell::new(None) };
    static DISK: RefCell<Option<Disk>> = const { RefCell::new(None) };
}

/// For tests: from now on `answer` answers [`open`] on this thread, at once,
/// and no window of the system ever opens.
pub fn stand_in(answer: impl FnMut(&Ask) -> Answer + 'static) {
    OPENS.set(Some(Box::new(answer)));
}

/// The same for [`save`]. The path it gives is what the user typed: a missing
/// ending is added.
pub fn stand_in_save(answer: impl FnMut(&Save) -> Answer + 'static) {
    SAVES.set(Some(Box::new(answer)));
}

/// For tests: from now on this answers on this thread, instead of the disk,
/// whether a file is there. It is asked beside the window and may take its time,
/// like a network drive that is away.
pub fn stand_in_disk(answer: impl Fn(&Path) -> bool + Send + Sync + 'static) {
    DISK.set(Some(Arc::new(answer)));
}

/// Asks the disk, or a test, whether a file is there.
fn disk() -> Disk {
    DISK.with_borrow(Clone::clone)
        .unwrap_or_else(|| Arc::new(|path| path.is_file()))
}

/// What a test answers. `None`: this is no test.
fn stood_in<Q>(
    answers: &'static std::thread::LocalKey<StandIn<Q>>,
    question: &Q,
) -> Option<Answer> {
    let answer = answers.with_borrow_mut(|answer| answer.as_mut().map(|answer| answer(question)));
    let test = OPENS.with_borrow(Option::is_some) || SAVES.with_borrow(Option::is_some);
    answer.or(test.then_some(Answer::Unavailable))
}

/// A window of the system for files is open.
pub fn asking() -> bool {
    ASKING.get()
}

/// For the kit's own tests: as if the system's window was open.
#[cfg(all(test, feature = "winit", any(windows, target_os = "macos")))]
pub(crate) fn pretend_asking(open: bool) {
    ASKING.set(open);
}

/// Opens the system's window over `window` and calls `then` with the answer,
/// later, on this thread. While one is open, asking again does nothing and
/// returns false.
pub fn open(window: &slint::Window, ask: Ask, then: impl FnOnce(Answer) + 'static) -> bool {
    let test = stood_in(&OPENS, &ask);
    run(window, Question::Open(ask), test, then)
}

/// Asks where to save, the same way. The system asks before a file that is
/// there is replaced, also when its ending was left out. Nothing is written:
/// the app does that, with its own checks.
pub fn save(window: &slint::Window, save: Save, then: impl FnOnce(Answer) + 'static) -> bool {
    let test = stood_in(&SAVES, &save).map(|answer| match answer {
        Answer::Files(files) => {
            let whole = files.into_iter().map(|path| with_ending(path, &save));
            Answer::Files(whole.collect())
        }
        answer => answer,
    });
    run(window, Question::Save(save), test, then)
}

enum Question {
    Open(Ask),
    Save(Save),
}

fn run(
    window: &slint::Window,
    question: Question,
    test: Option<Answer>,
    then: impl FnOnce(Answer) + 'static,
) -> bool {
    if ASKING.get() {
        return false;
    }
    if let Some(answer) = test {
        then(answer);
        return true;
    }
    ASKING.set(true);
    show(&window.window_handle(), question, move |answer| {
        ASKING.set(false);
        then(answer);
    });
    true
}

fn dialog(question: &Question, parent: &slint::WindowHandle) -> rfd::AsyncFileDialog {
    let (title, kinds) = match question {
        Question::Open(ask) => (&ask.title, &ask.kinds),
        Question::Save(save) => (&save.title, &save.kinds),
    };
    let mut dialog = rfd::AsyncFileDialog::new()
        .set_title(title)
        .set_parent(parent);
    for (name, endings) in kinds {
        // macOS shows one list of every ending and has no word for all files.
        if cfg!(target_os = "macos") && endings.iter().any(|ending| ending == "*") {
            continue;
        }
        dialog = dialog.add_filter(name, endings);
    }
    dialog
}

/// What the disk says, if it says it soon. A network folder that is away can
/// take a minute, and on macOS the app itself would be waiting.
fn soon<T: Send + 'static>(ask: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (answer, answered) = mpsc::channel();
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = answer.send(ask());
    });
    answered.recv_timeout(Duration::from_millis(300)).ok()
}

/// Whether a missing ending can only be the one that is added. Windows adds
/// that of the chosen kind itself and macOS shows no kinds, but on Linux the
/// chosen one is not passed on.
fn certain(save: &Save, linux: bool) -> bool {
    let real = |kind: &&(String, Vec<String>)| kind.1.iter().any(|ending| ending != "*");
    !linux || save.kinds.iter().filter(real).count() < 2
}

/// Starts in this folder. One that is gone would keep the window from opening.
fn starting(dialog: rfd::AsyncFileDialog, folder: Option<&Path>) -> rfd::AsyncFileDialog {
    let there = |folder: &&Path| {
        let folder = folder.to_path_buf();
        soon(move || folder.is_dir()) == Some(true)
    };
    match folder.filter(there) {
        Some(folder) => dialog.set_directory(folder),
        None => dialog,
    }
}

async fn choose(dialog: rfd::AsyncFileDialog, question: Question) -> Vec<PathBuf> {
    let path = |file: rfd::FileHandle| file.path().to_owned();
    let mut save = match question {
        Question::Open(ask) => {
            let dialog = starting(dialog, ask.folder.as_deref());
            let files = if ask.many {
                dialog.pick_files().await.unwrap_or_default()
            } else {
                dialog.pick_file().await.into_iter().collect()
            };
            return files.into_iter().map(path).collect();
        }
        Question::Save(save) => save,
    };
    loop {
        let dialog = starting(dialog.clone(), save.folder.as_deref()).set_file_name(&save.name);
        let Some(typed) = dialog.save_file().await.map(path) else {
            return vec![];
        };
        let whole = with_ending(typed.clone(), &save);
        if whole == typed {
            return vec![whole];
        }
        let place = whole.clone();
        let free = move || std::fs::symlink_metadata(place).is_err();
        if certain(&save, cfg!(target_os = "linux")) && soon(free) == Some(true) {
            return vec![whole];
        }
        // The system asked about the name without its ending, if at all. Ask
        // again with the whole name, so that nothing is replaced unasked and
        // the user sees the kind of file it will be.
        save.folder = whole.parent().map(Path::to_owned);
        save.name = whole
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
}

/// The path with one of the endings of the kinds: only some systems add it.
fn with_ending(path: PathBuf, save: &Save) -> PathBuf {
    let Some(name) = path.file_name() else {
        return path;
    };
    let has = |name: &str, ending: &str| {
        name.to_lowercase()
            .ends_with(&format!(".{}", ending.to_lowercase()))
    };
    let text = name.to_string_lossy();
    let endings: Vec<&String> = save.kinds.iter().flat_map(|kind| &kind.1).collect();
    let any = endings.iter().any(|ending| *ending == "*") && path.extension().is_some();
    if any || endings.iter().any(|ending| has(&text, ending)) {
        return path;
    }
    let mut real = endings.into_iter().filter(|ending| *ending != "*");
    let suggested = real.clone().find(|ending| has(&save.name, ending));
    let Some(ending) = suggested.or_else(|| real.next()) else {
        return path;
    };
    let mut name = name.to_owned();
    if !text.ends_with('.') {
        name.push(".");
    }
    name.push(ending);
    path.with_file_name(name)
}

/// The panel belongs to the thread of the windows and tells when it is done.
#[cfg(target_os = "macos")]
fn show(parent: &slint::WindowHandle, question: Question, then: impl FnOnce(Answer) + 'static) {
    let dialog = dialog(&question, parent);
    let then = std::rc::Rc::new(Cell::new(Some(then)));
    let answer = then.clone();
    let waiting = slint::spawn_local(async move {
        let files = choose(dialog, question).await;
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
fn show(parent: &slint::WindowHandle, question: Question, then: impl FnOnce(Answer) + 'static) {
    let dialog = dialog(&question, parent);
    let (answer, answered) = mpsc::channel();
    let started = std::thread::Builder::new().spawn(move || {
        let start = std::time::Instant::now();
        let files = wait(choose(dialog, question));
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
    let (asked, disk) = (path.clone(), disk());
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = answer.send(disk(&asked));
    });
    match answered.recv_timeout(Duration::from_millis(100)) {
        Ok(found) => then(path, found),
        Err(RecvTimeoutError::Timeout) => later(answered, move |found| {
            then(path, found.unwrap_or(true));
        }),
        // It could not be asked: let the app try, and say what went wrong.
        Err(RecvTimeoutError::Disconnected) => then(path, true),
    }
}

/// How many files are asked for at a time.
const AT_ONCE: usize = 8;

/// Asks for each path whether a file is there, beside the window, and calls
/// `each` on this thread as the answers come. False: nothing could be asked.
pub(crate) fn look_for(paths: Vec<PathBuf>, each: impl Fn(PathBuf, bool) + 'static) -> bool {
    let (answer, answers) = mpsc::channel();
    let threads = paths.len().min(AT_ONCE);
    let left = Arc::new(Mutex::new(paths.into_iter()));
    let mut asked = false;
    for _ in 0..threads {
        let (answer, disk, left) = (answer.clone(), disk(), left.clone());
        let started = std::thread::Builder::new().spawn(move || {
            // The lock is only held to take the next one.
            let next = || left.lock().ok()?.next();
            while let Some(path) = next() {
                let found = disk(&path);
                let _ = answer.send((path, found));
            }
        });
        asked |= started.is_ok();
    }
    if asked {
        gather(answers, each);
    }
    asked
}

fn gather(answers: Receiver<(PathBuf, bool)>, each: impl Fn(PathBuf, bool) + 'static) {
    slint::Timer::single_shot(Duration::from_millis(50), move || {
        loop {
            match answers.try_recv() {
                Ok((path, found)) => each(path, found),
                Err(TryRecvError::Empty) => return gather(answers, each),
                Err(TryRecvError::Disconnected) => return,
            }
        }
    });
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

    #[test]
    fn a_place_to_save_always_has_an_ending_that_can_be_written() {
        let kind = |name: &str, endings: &[&str]| {
            (
                name.to_owned(),
                endings.iter().map(|e| (*e).into()).collect(),
            )
        };
        let mut save = Save {
            kinds: vec![kind("Word", &["docx", "docm"]), kind("Text", &["txt"])],
            name: "Untitled.docx".into(),
            ..Save::default()
        };
        let ended = |name: &str, save: &Save| {
            let path = with_ending(Path::new("folder").join(name), save);
            assert_eq!(path.parent(), Some(Path::new("folder")));
            path.file_name().unwrap().to_str().unwrap().to_owned()
        };
        for (typed, whole) in [
            ("a", "a.docx"),
            ("a.", "a.docx"),
            ("تقرير 2027", "تقرير 2027.docx"),
            ("v1.2", "v1.2.docx"),
            ("a.docx", "a.docx"),
            ("a.DOCX", "a.DOCX"),
            ("a.txt", "a.txt"),
            ("docx", "docx.docx"),
        ] {
            assert_eq!(ended(typed, &save), whole);
        }
        // The ending of the suggested name goes before the first of the list.
        save.name = "Untitled.txt".into();
        assert_eq!(ended("a", &save), "a.txt");
        // Every file: an ending the user typed is what they want.
        save.kinds.push(kind("All", &["*"]));
        assert_eq!(ended("a.csv", &save), "a.csv");
        assert_eq!(ended("a", &save), "a.txt");
        save.kinds.clear();
        assert_eq!(ended("a", &save), "a");
    }

    #[test]
    fn an_ending_is_added_unseen_only_when_it_is_the_only_one() {
        let mut save = Save::default();
        for (endings, linux) in [("docx", true), ("*", true), ("txt", false)] {
            save.kinds.push(("Kind".into(), vec![endings.into()]));
            assert_eq!(certain(&save, true), linux);
            assert!(certain(&save, false));
        }
    }

    #[test]
    fn a_disk_that_does_not_answer_is_not_waited_for() {
        assert_eq!(soon(|| 7), Some(7));
        let (_hold, held) = mpsc::channel::<()>();
        let start = std::time::Instant::now();
        assert_eq!(soon(move || held.recv().is_ok()), None);
        assert!(start.elapsed() >= Duration::from_millis(300));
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
