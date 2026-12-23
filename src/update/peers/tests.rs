// SPDX-License-Identifier: MPL-2.0
//! Real processes: each test copies this test program into its own install
//! folder and starts it there as the windows of an app. No window is opened.
use super::*;
use std::process::{Child, Command, Stdio};

const ROLE: &str = "MAKTAB_PEER_TEST";
const EXE: &str = if cfg!(windows) { "App.exe" } else { "app" };

fn config(root: &Path, version: &str) -> UpdateConfig {
    UpdateConfig::with_dirs(
        "App",
        "تطبيق",
        version,
        "https://example.org",
        [0; 32],
        root.join("install"),
        root.join("staging"),
    )
}

fn limits() -> Limits {
    Limits {
        register: Duration::from_secs(4),
        notice: Duration::from_secs(4),
        answer: Duration::from_secs(20),
        close: Duration::from_secs(1),
    }
}

fn append(path: &Path, line: &str) {
    use std::io::Write;
    let mut file = fs::File::options()
        .append(true)
        .create(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(40);
    while !done() {
        assert!(Instant::now() < end, "timed out: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Start `exe`, which was copied a moment ago. Another test thread's child
/// can still hold it open for writing on Unix.
fn start(exe: &Path, root: &Path, role: &str, name: &str) -> Child {
    let mut command = crate::update::command_without_console(exe);
    command
        .args([
            "--exact",
            "update::peers::tests::worker",
            "--ignored",
            "--test-threads=1",
        ])
        .env(ROLE, format!("{role}\n{name}\n{}", root.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    spawn(&mut command)
}

fn spawn(command: &mut Command) -> Child {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match command.spawn() {
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy && Instant::now() < end => {
                thread::sleep(Duration::from_millis(20));
            }
            result => return result.unwrap(),
        }
    }
}

struct App {
    root: PathBuf,
    children: Vec<(String, Child)>,
    _dir: tempfile::TempDir,
}

impl App {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        #[cfg(windows)]
        let root = PathBuf::from(root.to_str().unwrap().trim_start_matches(r"\\?\"));
        fs::create_dir(root.join("install")).unwrap();
        fs::copy(
            std::env::current_exe().unwrap(),
            root.join("install").join(EXE),
        )
        .unwrap();
        for name in ["A", "B", "C", "D"] {
            fs::write(root.join(name), name).unwrap();
        }
        Self {
            root,
            children: Vec::new(),
            _dir: dir,
        }
    }
    /// Start a window and wait until it is up.
    fn open(&mut self, role: &str, name: &str) {
        let child = start(&self.root.join("install").join(EXE), &self.root, role, name);
        self.children.push((name.into(), child));
        until(name, || self.root.join(format!("{name}.up")).exists());
    }
    fn child(&mut self, name: &str) -> &mut Child {
        &mut self.children.iter_mut().find(|(n, _)| n == name).unwrap().1
    }
    fn running(&mut self, name: &str) -> bool {
        self.child(name).try_wait().unwrap().is_none()
    }
    fn log(&self, name: &str) -> Vec<String> {
        lines(&self.root.join(format!("{name}.log")))
    }
    fn result(&mut self) -> String {
        let path = self.root.join("A.result");
        until("the update to end", || path.exists());
        let result = fs::read_to_string(path).unwrap();
        if result == "done" {
            until("A to exit", || !self.running("A"));
        }
        result
    }
    fn replaced(&self) -> bool {
        self.root.join("replaced").exists()
    }
    fn saved(&self) -> Vec<Document> {
        self.saved_for("2")
    }
    /// What a plain start of `version` restores.
    fn saved_for(&self, version: &str) -> Vec<Document> {
        let dir = reopen::record_dir(&config(&self.root, version));
        // On a busy machine some may take the next plain start.
        let mut saved = reopen::take(&dir, "App", version, false);
        saved.extend(reopen::take(&dir, "App", version, false));
        saved.sort();
        saved
    }
    /// Either opened again by the updating window or by the next plain start.
    fn came_back_once(&self, name: &str) {
        let mut opened = Vec::new();
        until("the document", || {
            opened = self.log("reopened");
            let (path, view) = self.document(name);
            for (path, view) in self.saved_for("1") {
                opened.push(format!("{} {view}", path.display()));
            }
            opened == [format!("{} {view}", path.display())]
        });
        thread::sleep(Duration::from_millis(500));
        assert!(self.saved_for("1").is_empty() && self.saved().is_empty());
        assert!(self.log("reopened").len() <= 1);
    }
    fn document(&self, name: &str) -> Document {
        (self.root.join(name), format!("view {name}"))
    }
}

impl Drop for App {
    fn drop(&mut self) {
        for (_, child) in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Keep others from even reading the record of one window.
#[cfg(windows)]
fn hold_record_of(root: &Path, name: &str) -> fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = reopen::record_dir(&config(root, "2"));
    let record = dir
        .read_dir()
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| fs::read_to_string(p).is_ok_and(|t| t.contains(&format!("view {name}"))))
        .unwrap();
    fs::File::options()
        .read(true)
        .share_mode(4)
        .open(record)
        .unwrap()
}

/// Opened again after a failed update. Reports what it was given.
fn launch_reopened(id: &str) -> io::Result<()> {
    let role = std::env::var(ROLE).unwrap();
    let root = role.lines().nth(2).unwrap();
    crate::update::command_without_console(std::env::current_exe()?)
        .args(["--exact", "update::peers::tests::worker", "--ignored"])
        .env(ROLE, format!("start\nreopened\n{root}"))
        .env(reopen::CHILD, id)
        .stdout(Stdio::null())
        .spawn()
        .map(|_| ())
}

#[test]
#[ignore = "started by the other tests as a window of the app"]
fn worker() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let mut role = role.lines();
    let (role, name, root) = (
        role.next().unwrap().to_owned(),
        role.next().unwrap().to_owned(),
        PathBuf::from(role.next().unwrap()),
    );
    let file = |kind: &str| root.join(format!("{name}.{kind}"));
    let end = Instant::now() + Duration::from_secs(90);
    if let Some(version) = role.strip_prefix("start") {
        let version = if version.is_empty() { "1" } else { version };
        let found = reopen::startup(&config(&root, version), false);
        append(
            &file("log"),
            &found.map_or("none".into(), |(path, view)| {
                format!("{} {view}", path.display())
            }),
        );
        return;
    }
    if role == "old" {
        fs::write(file("up"), "").unwrap();
        while !file("quit").exists() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        return;
    }

    let ended = Arc::new(AtomicBool::new(false));
    let closed = Rc::new(Cell::new(false));
    let kept = Rc::new(RefCell::new(None));
    let window = Window::register(&config(&root, "1"), {
        let (closed, kept) = (closed.clone(), kept.clone());
        let (role, name, root) = (role.clone(), name.clone(), root.clone());
        move |request| {
            let log = root.join(format!("{name}.log"));
            match request {
                Request::Prepare(answer) => {
                    append(&log, "prepare");
                    match role.as_str() {
                        "refuse" => answer.refuse(),
                        "thinking" => *kept.borrow_mut() = Some(answer),
                        "empty" => answer.ready(None),
                        _ => answer.ready(Some((root.join(&name), format!("view {name}")))),
                    }
                }
                Request::Release => append(&log, "release"),
                Request::Close => {
                    append(&log, "close");
                    closed.set(true);
                }
            }
        }
    });
    assert!(window.live.is_some());

    if role.starts_with("update") {
        let mut initiator = window.initiator();
        initiator.limits = limits();
        initiator.launch = launch_reopened;
        let (root, role, ended) = (root.clone(), role.clone(), ended.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        thread::spawn({
            let (cancel, file) = (cancel.clone(), root.join("cancel"));
            move || {
                while !file.exists() {
                    thread::sleep(Duration::from_millis(10));
                }
                cancel.store(true, Ordering::Release);
            }
        });
        thread::spawn(move || {
            let result = initiator.update(
                "2",
                &cancel,
                &mut |p| append(&root.join("A.progress"), &format!("{p:?}")),
                || {
                    let left = running(&root.join("install")).unwrap();
                    assert_eq!(left, [std::process::id()]);
                    #[cfg(windows)]
                    let _held = (role == "update-cannot-replace-held").then(|| {
                        let held = hold_record_of(&root, "B");
                        thread::spawn(move || {
                            thread::sleep(Duration::from_secs(8));
                            drop(held);
                        })
                    });
                    if role == "update-hangs" {
                        fs::write(root.join("alone"), "").unwrap();
                        thread::sleep(Duration::from_secs(60));
                    }
                    if role.starts_with("update-cannot-replace") {
                        return Err(UpdateError::Io("disk".into()));
                    }
                    fs::write(root.join("replaced"), "").unwrap();
                    Ok(())
                },
                |()| {
                    #[cfg(unix)]
                    if role == "update-and-restart" {
                        return Err(restart(&root.join("next")));
                    }
                    Ok(())
                },
            );
            let text = match result {
                Ok(handoff) => {
                    handoff.accepted();
                    ended.store(true, Ordering::Release);
                    "done".into()
                }
                Err(e) => format!("{e:?}"),
            };
            fs::write(root.join("A.part"), text).unwrap();
            fs::rename(root.join("A.part"), root.join("A.result")).unwrap();
        });
    }
    fs::write(file("up"), "").unwrap();
    while !closed.get() && !file("quit").exists() && Instant::now() < end {
        let stalled = role == "stalled" && file("log").exists() && !file("go").exists();
        if role != "silent" && !stalled {
            window.poll();
        }
        if ended.load(Ordering::Acquire) && root.join("A.result").exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if role == "slow" {
        thread::sleep(Duration::from_secs(2));
    }
}

#[test]
fn all_windows_agree_and_come_back_once() {
    let mut app = App::new();
    app.open("window", "B");
    app.open("empty", "C");
    app.open("update", "A");
    assert_eq!(app.result(), "done");
    assert!(app.replaced());
    for name in ["B", "C"] {
        assert!(!app.running(name));
        assert_eq!(app.log(name), ["prepare", "close"]);
    }
    assert_eq!(app.saved(), [app.document("A"), app.document("B")]);
    assert!(app.saved().is_empty());
}

#[test]
fn one_cancel_keeps_every_window() {
    let mut app = App::new();
    app.open("window", "B");
    app.open("refuse", "C");
    app.open("update", "A");
    assert_eq!(app.result(), "Refused");
    // C may cancel before B has even seen the request.
    let end = Instant::now() + Duration::from_secs(10);
    let settled = |app: &App| {
        app.log("A") == ["prepare", "release"]
            && app.log("C") == ["prepare", "release"]
            && (app.log("B").is_empty() || app.log("B") == ["prepare", "release"])
    };
    while !settled(&app) {
        let logs = ["A", "B", "C"].map(|n| app.log(n));
        assert!(Instant::now() < end, "{logs:?}");
        thread::sleep(Duration::from_millis(20));
    }
    if app.log("B").is_empty() {
        eprintln!("B was never asked");
    }
    assert!(app.running("A") && app.running("B") && app.running("C"));
    assert!(!app.replaced());
    assert!(app.saved().is_empty());
}

#[test]
fn no_answer_keeps_every_window() {
    let mut app = App::new();
    app.open("window", "B");
    app.open("silent", "C");
    app.open("update", "A");
    assert_eq!(app.result(), "NoAnswer");
    until("the windows to be released", || {
        app.log("B") == ["prepare", "release"] && app.log("A") == ["prepare", "release"]
    });
    assert!(app.running("A") && app.running("B") && app.running("C"));
    assert!(!app.replaced());
    assert!(app.saved().is_empty());
}

#[test]
fn an_older_version_is_closed_by_the_user() {
    let mut app = App::new();
    app.open("old", "C");
    app.open("window", "B");
    app.open("update", "A");
    let progress = app.root.join("A.progress");
    until("the notice", || lines(&progress) == ["CloseOthers"]);
    thread::sleep(Duration::from_millis(500));
    // Nobody is asked, frozen or closed while the old window is open.
    assert!(app.log("A").is_empty() && app.log("B").is_empty());
    assert!(app.running("A") && app.running("B") && !app.replaced());
    fs::write(app.root.join("C.quit"), "").unwrap();
    assert_eq!(app.result(), "done");
    assert_eq!(lines(&progress), ["CloseOthers", "Asking", "Installing"]);
    assert_eq!(app.saved(), [app.document("A"), app.document("B")]);
}

#[test]
fn a_window_opened_while_others_close_joins() {
    let mut app = App::new();
    app.open("slow", "B");
    app.open("update", "A");
    until("B to close", || app.log("B") == ["prepare", "close"]);
    app.open("window", "D");
    assert_eq!(app.result(), "done");
    assert!(!app.running("D"));
    assert_eq!(
        app.saved(),
        [app.document("A"), app.document("B"), app.document("D")]
    );
}

#[test]
fn windows_return_when_replacing_fails() {
    let mut app = App::new();
    app.open("window", "B");
    app.open("update-cannot-replace", "A");
    assert_eq!(app.result(), "Failed(Io(\"disk\"))");
    let expected = format!("{} view B", app.root.join("B").display());
    until("B to come back", || {
        app.log("reopened") == [expected.clone()]
    });
    until("A to be released", || {
        app.log("A") == ["prepare", "release"]
    });
    assert!(app.running("A"));
    assert!(app.saved().is_empty());
}

/// Setup failed after every window closed. The old version is still there.
#[test]
fn the_old_version_restores_every_window_once() {
    let mut app = App::new();
    app.open("window", "B");
    app.open("update", "A");
    assert_eq!(app.result(), "done");
    assert_eq!(app.saved_for("1"), [app.document("A"), app.document("B")]);
    assert!(app.saved_for("1").is_empty() && app.saved().is_empty());
}

#[test]
fn a_second_attempt_keeps_windows_of_the_first() {
    let mut app = App::new();
    app.open("window", "B");
    app.open("update", "A");
    assert_eq!(app.result(), "done");
    // A comes back with the same document, but nobody made a plain start.
    app.children.clear();
    for file in ["A.up", "A.result", "replaced"] {
        fs::remove_file(app.root.join(file)).unwrap();
    }
    app.open("update", "A");
    assert_eq!(app.result(), "done");
    assert_eq!(app.saved(), [app.document("A"), app.document("B")]);
    assert!(app.saved().is_empty() && app.saved_for("1").is_empty());
}

#[test]
fn a_crash_after_the_others_closed_loses_no_document() {
    let mut app = App::new();
    app.open("window", "B");
    app.open("update-hangs", "A");
    until("the others to close", || app.root.join("alone").exists());
    // A still has the documents, so nobody else may open them.
    assert!(app.saved_for("1").is_empty());
    app.child("A").kill().unwrap();
    app.child("A").wait().unwrap();
    assert_eq!(app.saved_for("1"), [app.document("A"), app.document("B")]);
    assert!(app.saved_for("1").is_empty() && app.saved().is_empty());
}

#[test]
fn a_stalled_window_keeps_its_document_when_the_update_is_cancelled() {
    let mut app = App::new();
    app.open("window", "B");
    app.open("stalled", "C");
    app.open("update", "A");
    until("B to close", || app.log("B") == ["prepare", "close"]);
    fs::write(app.root.join("cancel"), "").unwrap();
    assert_eq!(app.result(), "Cancelled");
    fs::write(app.root.join("C.go"), "").unwrap();
    until("C to be released", || {
        app.log("C") == ["prepare", "release"]
    });
    let expected = format!("{} view B", app.root.join("B").display());
    until("B to come back", || !app.log("reopened").is_empty());
    thread::sleep(Duration::from_millis(500));
    assert_eq!(app.log("reopened"), [expected]);
    assert!(app.running("A") && app.running("C"));
    assert!(app.saved_for("1").is_empty() && app.saved().is_empty());
}

/// B has decided to leave but takes longer than the updating window waits.
#[test]
fn a_window_still_leaving_after_a_cancel_comes_back_once() {
    let mut app = App::new();
    app.open("slow", "B");
    app.open("update", "A");
    until("B to close", || app.log("B") == ["prepare", "close"]);
    fs::write(app.root.join("cancel"), "").unwrap();
    assert_eq!(app.result(), "Cancelled");
    until("B to exit", || !app.running("B"));
    app.came_back_once("B");
}

#[test]
fn a_late_window_can_still_cancel() {
    let mut app = App::new();
    app.open("slow", "B");
    app.open("update", "A");
    until("B to close", || app.log("B") == ["prepare", "close"]);
    app.open("refuse", "D");
    assert_eq!(app.result(), "Refused");
    until("D to be released", || {
        app.log("D") == ["prepare", "release"]
    });
    assert!(app.running("A") && app.running("D") && !app.replaced());
    until("B to exit", || !app.running("B"));
    app.came_back_once("B");
}

#[cfg(windows)]
#[test]
fn a_busy_record_outlives_a_failed_update() {
    let mut app = App::new();
    app.open("window", "B");
    app.open("update-cannot-replace-held", "A");
    assert_eq!(app.result(), "Failed(Io(\"disk\"))");
    let mut saved = Vec::new();
    until("the record to be free", || {
        saved = app.saved_for("1");
        !saved.is_empty()
    });
    assert_eq!(saved, [app.document("B")]);
    assert!(app.log("reopened").is_empty());
    assert!(app.saved_for("1").is_empty() && app.saved().is_empty());
}

#[test]
fn a_crash_of_the_updating_window_releases_the_others() {
    let mut app = App::new();
    app.open("thinking", "B");
    app.open("update", "A");
    until("the question", || app.log("B") == ["prepare"]);
    app.child("A").kill().unwrap();
    until("B to be released", || {
        app.log("B") == ["prepare", "release"]
    });
    assert!(app.running("B") && !app.replaced());
}

/// Someone else has the record open: about a second of trying, then it waits
/// for the next plain start.
#[cfg(windows)]
#[test]
fn a_held_record_waits_for_the_next_start() {
    use std::os::windows::fs::OpenOptionsExt;
    let mut app = App::new();
    app.open("update", "A");
    assert_eq!(app.result(), "done");
    let dir = reopen::record_dir(&config(&app.root, "2"));
    let record = dir
        .read_dir()
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap();
    // FILE_SHARE_READ: it can be read, but not claimed.
    let held = fs::File::options()
        .read(true)
        .share_mode(1)
        .open(record)
        .unwrap();
    let exe = app.root.join("install").join(EXE);
    let next = |root: &Path| {
        let begin = Instant::now();
        assert!(
            start(&exe, root, "start2", "next")
                .wait()
                .unwrap()
                .success()
        );
        begin.elapsed()
    };
    let took = next(&app.root);
    assert!((1..10).contains(&took.as_secs()), "{took:?}");
    drop(held);
    next(&app.root);
    next(&app.root);
    let found = format!("{} view A", app.root.join("A").display());
    assert_eq!(app.log("next"), ["none", found.as_str(), "none"]);
}

#[cfg(unix)]
fn next_version(app: &App, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let next = app.root.join("next");
    let text = format!(
        "#!/bin/sh\necho $$ $# > '{}'\n",
        app.root.join("pid").display()
    );
    fs::write(&next, text).unwrap();
    fs::set_permissions(&next, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
#[test]
fn the_new_version_takes_over_the_process() {
    let mut app = App::new();
    next_version(&app, 0o755);
    app.open("window", "B");
    app.open("update-and-restart", "A");
    let pid = app.root.join("pid");
    until("the new version", || !lines(&pid).is_empty());
    assert_eq!(lines(&pid), [format!("{} 0", app.child("A").id())]);
    assert!(app.child("A").wait().unwrap().success());
    assert_eq!(app.saved(), [app.document("A"), app.document("B")]);
}

#[cfg(unix)]
#[test]
fn a_failed_restart_leaves_the_window_usable() {
    let mut app = App::new();
    next_version(&app, 0o644);
    app.open("window", "B");
    app.open("update-and-restart", "A");
    assert!(app.result().starts_with("Failed(LaunchFailed("));
    until("A to be released", || {
        app.log("A") == ["prepare", "release"]
    });
    assert!(app.running("A") && !app.running("B"));
    // B belongs to the installed version. A is still open, so it does not.
    assert_eq!(app.saved(), [app.document("B")]);
}

/// Polls `window` on this thread while `work` runs on another.
fn beside<T: Send + 'static>(window: &Window, work: impl FnOnce() -> T + Send + 'static) -> T {
    let worker = thread::spawn(work);
    while !worker.is_finished() {
        window.poll();
        thread::sleep(Duration::from_millis(5));
    }
    window.poll();
    worker.join().unwrap()
}

fn saving_window(root: &Path) -> Window {
    let document = root.join("A");
    Window::register(&config(root, "1"), move |request| {
        if let Request::Prepare(answer) = request {
            answer.ready(Some((document.clone(), "view A".into())));
        }
    })
}

#[test]
fn only_one_window_updates_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let window = saving_window(dir.path());
    let first = window.initiator();
    let _handoff = beside(&window, move || {
        first.update(
            "2",
            &AtomicBool::new(false),
            &mut |_| {},
            || Ok(()),
            |_| Ok(()),
        )
    })
    .unwrap();
    let second = window.initiator();
    let result = beside(&window, move || {
        second
            .update(
                "2",
                &AtomicBool::new(false),
                &mut |_| {},
                || Ok(()),
                |_| Ok(()),
            )
            .map(|h| h.accepted())
    });
    assert_eq!(result.unwrap_err(), Stopped::AlreadyUpdating);
}

#[test]
fn an_unusable_staging_folder_does_not_block_the_update() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("staging"), b"occupied").unwrap();
    let window = saving_window(dir.path());
    assert!(window.live.is_none());
    let initiator = window.initiator();
    let done = beside(&window, move || {
        initiator
            .update(
                "2",
                &AtomicBool::new(false),
                &mut |_| {},
                || Ok(7),
                |_| Ok(()),
            )
            .map(|h| h.accepted())
    });
    assert_eq!(done, Ok(7));
}

/// A restart that failed once must not lose the windows closed for it.
#[cfg(unix)]
#[test]
fn a_second_try_keeps_the_windows_closed_for_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cfg = config(root, "1");
    let window = saving_window(root);
    let records = reopen::record_dir(&cfg);
    let other = (root.join("B"), "view B".to_owned());
    // Apps ask for a new handle on every click.
    let fails = |save: Option<Document>| {
        let (initiator, records) = (window.initiator(), records.clone());
        beside(&window, move || {
            initiator
                .update(
                    "2",
                    &AtomicBool::new(false),
                    &mut |_| {},
                    || {
                        if let Some((path, view)) = save {
                            reopen::prepare(&records, "App", "2", &path, &view)?.accepted();
                        }
                        Ok(())
                    },
                    |()| Err(UpdateError::LaunchFailed("no".into())),
                )
                .map(|h| h.accepted())
        })
    };
    assert!(fails(Some(other.clone())).is_err());
    assert!(fails(None).is_err());
    let again = window.initiator();
    beside(&window, move || {
        again
            .update(
                "2",
                &AtomicBool::new(false),
                &mut |_| {},
                || Ok(()),
                |_| Ok(()),
            )
            .map(|h| h.accepted())
    })
    .unwrap();
    drop(window);
    let mut saved = reopen::take(&records, "App", "2", false);
    saved.sort();
    assert_eq!(saved, [(root.join("A"), "view A".into()), other]);
}

#[test]
fn messages_name_the_app_in_both_languages() {
    let cfg = config(Path::new("x"), "1");
    for text in [
        Progress::CloseOthers.message(&cfg, Lang::En),
        Stopped::Refused.message(&cfg, Lang::En),
        Stopped::NoAnswer.message(&cfg, Lang::En),
        Stopped::AlreadyUpdating.message(&cfg, Lang::En),
    ] {
        assert!(text.contains("App"), "{text}");
    }
    for text in [
        Progress::CloseOthers.message(&cfg, Lang::Ar),
        Stopped::Refused.message(&cfg, Lang::Ar),
        Stopped::NoAnswer.message(&cfg, Lang::Ar),
        Stopped::AlreadyUpdating.message(&cfg, Lang::Ar),
    ] {
        assert!(text.contains("«تطبيق»"), "{text}");
    }
}
