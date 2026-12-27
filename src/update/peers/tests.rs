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
        let root = self.root.clone();
        self.open_at(&root.join("install"), &root, role, name);
    }
    /// The same through another path to the install folder or the root.
    fn open_at(&mut self, install: &Path, root: &Path, role: &str, name: &str) {
        let child = start(&install.join(EXE), root, role, name);
        self.children.push((name.into(), child));
        until(name, || self.root.join(format!("{name}.up")).exists());
    }
    /// Start a window that agrees and then hangs. The others agree only after
    /// that: once everyone has, a window that still looks may leave at once.
    fn open_stalled(&mut self, name: &str) {
        fs::write(self.root.join("stalls"), name).unwrap();
        self.open("stalled", name);
    }
    fn child(&mut self, name: &str) -> &mut Child {
        &mut self.children.iter_mut().find(|(n, _)| n == name).unwrap().1
    }
    fn running(&mut self, name: &str) -> bool {
        self.child(name).try_wait().unwrap().is_none()
    }
    fn kill(&mut self, names: &[&str]) {
        for name in names {
            self.child(name).kill().unwrap();
            self.child(name).wait().unwrap();
        }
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
    /// Every record and reservation on disk.
    fn records(&self) -> Vec<PathBuf> {
        reopen::record_dir(&config(&self.root, "1"))
            .read_dir()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect()
    }
    /// Whether the document of a window that is gone is on disk for sure.
    fn has_record(&self, name: &str) -> bool {
        let view = format!("\"view {name}\"");
        self.records()
            .iter()
            .any(|p| fs::read_to_string(p).is_ok_and(|text| text.contains(&view)))
    }
    /// Make every reservation look as old as one that nobody claimed.
    fn abandon(&self) {
        let then = std::time::SystemTime::now() - Duration::from_secs(90);
        for path in self.records() {
            if path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("child-"))
                && let Ok(file) = fs::File::options().write(true).open(path)
            {
                let _ = file.set_modified(then);
            }
        }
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
        let begin = Instant::now();
        let found = reopen::startup(&config(&root, version), false);
        fs::write(file("took"), begin.elapsed().as_millis().to_string()).unwrap();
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

    if role.starts_with("controller") {
        use crate::update::{InstallMode, UpdateController, UpdateHost, UpdateView};
        struct Editor {
            dirty: bool,
            closed: Cell<bool>,
            log: PathBuf,
            document: Document,
        }
        impl UpdateHost for Rc<Editor> {
            fn language(&self) -> Lang {
                Lang::En
            }
            fn render(&self, _: UpdateView) {}
            fn prepare(&self, answer: Answer) {
                append(&self.log, "prepare");
                if self.dirty {
                    answer.refuse();
                } else {
                    answer.ready(Some(self.document.clone()));
                }
            }
            fn release(&self) {
                append(&self.log, "release");
            }
            fn exit(&self) {
                append(&self.log, "close");
                self.closed.set(true);
            }
        }
        let editor = Rc::new(Editor {
            dirty: role == "controller-dirty",
            closed: Cell::new(false),
            log: file("log"),
            document: (root.join(&name), format!("view {name}")),
        });
        let controller = UpdateController::new(
            config(&root, "1"),
            false,
            InstallMode::Platform(EXE.into()),
            editor.clone(),
        )
        .unwrap();
        fs::write(file("up"), "").unwrap();
        while !editor.closed.get() && Instant::now() < end {
            controller.poll();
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
                    if role != "stalled"
                        && !role.starts_with("update")
                        && let Ok(other) = fs::read_to_string(root.join("stalls"))
                    {
                        until("the other to stall", || {
                            root.join(format!("{other}.stalled")).exists()
                        });
                    }
                    match role.as_str() {
                        "refuse" => answer.refuse(),
                        "thinking" => *kept.borrow_mut() = Some(answer),
                        "empty" => answer.ready(None),
                        "offline" => answer.ready(Some((offline(&name), format!("view {name}")))),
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
        let (root, role, name) = (root.clone(), role.clone(), name.clone());
        let ended = ended.clone();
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
                &mut |p| append(&root.join(format!("{name}.progress")), &format!("{p:?}")),
                || {
                    let left = running(&root.join("install"), &mut Places::new()).unwrap();
                    assert_eq!(left.here, [std::process::id()]);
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
            let part = root.join(format!("{name}.part"));
            fs::write(&part, text).unwrap();
            fs::rename(part, root.join(format!("{name}.result"))).unwrap();
        });
    }
    fs::write(file("up"), "").unwrap();
    while !closed.get() && !file("quit").exists() && Instant::now() < end {
        let stalled = role == "stalled" && file("log").exists() && !file("go").exists();
        if stalled {
            fs::write(file("stalled"), "").unwrap();
        }
        if role != "silent" && !stalled && !file("stall").exists() {
            window.poll();
        }
        if ended.load(Ordering::Acquire) && file("result").exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if role == "slow" {
        thread::sleep(Duration::from_secs(2));
    }
    while role == "leaving" && !file("go").exists() && Instant::now() < end {
        thread::sleep(Duration::from_millis(20));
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

/// Make `link` another path to the folder `target`.
fn link(target: &Path, link: &Path) {
    #[cfg(windows)]
    crate::update::tests::create_windows_junction(target, link);
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
}

/// The root spelled another way: with short names on Windows, else by a link.
fn other_spelling(root: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
        let long: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
        let mut short = vec![0u16; 1024];
        // SAFETY: `long` ends with 0 and `short` is writable for its length.
        let len = unsafe { GetShortPathNameW(long.as_ptr(), short.as_mut_ptr(), 1024) } as usize;
        assert!(
            len > 0 && len < short.len(),
            "{}",
            io::Error::last_os_error()
        );
        let short = PathBuf::from(std::ffi::OsString::from_wide(&short[..len]));
        // Windows can be set up without short names. Not where CI runs.
        assert!(
            short != root || std::env::var_os("CI").is_none(),
            "no short names"
        );
        short
    }
    #[cfg(unix)]
    {
        let alias = root.join("alias");
        if !alias.is_symlink() {
            link(root, &alias);
        }
        alias
    }
}

#[test]
fn windows_started_through_other_paths_are_updated_too() {
    for updates_from_there in [false, true] {
        let mut app = App::new();
        let root = app.root.clone();
        let other = other_spelling(&root);
        link(&root.join("install"), &root.join("link"));
        // Another program, in a folder whose name begins the same.
        let stranger = root.join("install-other");
        fs::create_dir(&stranger).unwrap();
        fs::copy(root.join("install").join(EXE), stranger.join(EXE)).unwrap();
        app.open_at(&stranger, &root, "old", "X");

        app.open_at(&other.join("install"), &root, "window", "B");
        app.open_at(&root.join("link"), &root, "window", "C");
        #[cfg(windows)]
        let install = PathBuf::from(root.join("install").to_str().unwrap().to_uppercase());
        #[cfg(not(windows))]
        let install = root.join("install");
        app.open_at(&install, &root, "window", "D");
        let from = if updates_from_there { &other } else { &root };
        app.open_at(&from.join("install"), from, "update", "A");

        assert_eq!(app.result(), "done");
        for name in ["B", "C", "D"] {
            assert!(!app.running(name), "{name}");
            assert_eq!(app.log(name), ["prepare", "close"], "{name}");
        }
        assert_eq!(lines(&root.join("A.progress")), ["Asking", "Installing"]);
        assert!(app.running("X"), "the other program was left alone");
        let mut documents = ["B", "C", "D"].map(|n| app.document(n)).to_vec();
        documents.push((from.join("A"), "view A".into()));
        documents.sort();
        assert_eq!(app.saved(), documents);
    }
}

#[test]
fn an_older_version_started_through_another_path_is_waited_for() {
    let mut app = App::new();
    let root = app.root.clone();
    link(&root.join("install"), &root.join("link"));
    app.open_at(&other_spelling(&root).join("install"), &root, "old", "B");
    app.open_at(&root.join("link"), &root, "old", "C");
    app.open("update", "A");
    let progress = root.join("A.progress");
    until("the notice", || lines(&progress) == ["CloseOthers"]);
    fs::write(root.join("B.quit"), "").unwrap();
    until("B to exit", || !app.running("B"));
    thread::sleep(Duration::from_millis(500));
    assert!(!app.replaced(), "C is still open");
    fs::write(root.join("C.quit"), "").unwrap();
    assert_eq!(app.result(), "done");
}

#[test]
fn a_program_is_placed_by_its_real_folder() {
    let app = App::new();
    let install = app.root.join("install");
    let linked = app.root.join("link");
    link(&install, &linked);
    let other = other_spelling(&app.root).join("install");
    for dir in [&install, &linked, &other] {
        for name in [EXE, "replaced"] {
            assert_eq!(place(&dir.join(name), &install), Place::Here, "{dir:?}");
            assert_eq!(place(&install.join(name), dir), Place::Here, "{dir:?}");
        }
    }
    // Beside it, once with a name that begins the same.
    for path in ["install-other/app", "A", "gone/app"] {
        let path = app.root.join(path);
        assert_eq!(place(&path, &install), Place::Elsewhere, "{path:?}");
    }
    let nowhere = Path::new("no-such-folder-here").join(EXE);
    assert_eq!(place(&nowhere, &install), Place::Unknown);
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
    app.open_stalled("C");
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

/// A document of its own for each window, on a drive that is not there.
fn offline(name: &str) -> PathBuf {
    if cfg!(windows) {
        ('D'..='Z')
            .rev()
            .map(|c| PathBuf::from(format!(r"{c}:\{name}")))
            .find(|p| p.ancestors().last().unwrap().metadata().is_err())
            .unwrap()
    } else {
        Path::new("/media/maktab-kit-no-such-drive").join(name)
    }
}

/// The user cancels because C hangs, then ends C in the task manager.
#[test]
fn a_stalled_window_killed_after_a_cancel_loses_no_document() {
    let mut app = App::new();
    app.open("window", "B");
    app.open_stalled("C");
    app.open("update", "A");
    until("B to close", || app.log("B") == ["prepare", "close"]);
    until("C to be asked", || app.log("C") == ["prepare"]);
    fs::write(app.root.join("cancel"), "").unwrap();
    assert_eq!(app.result(), "Cancelled");
    until("B to come back", || !app.log("reopened").is_empty());
    app.child("C").kill().unwrap();
    app.child("C").wait().unwrap();
    assert_eq!(app.saved_for("1"), [app.document("C")]);
}

/// B cannot come back yet, and C, which stays, still has a record.
#[test]
fn a_cancel_keeps_the_record_of_an_offline_document() {
    let mut app = App::new();
    app.open("offline", "B");
    app.open_stalled("C");
    app.open("update", "A");
    until("B to close", || app.log("B") == ["prepare", "close"]);
    fs::write(app.root.join("cancel"), "").unwrap();
    assert_eq!(app.result(), "Cancelled");
    until("B to be tried", || app.log("reopened") == ["none"]);
    fs::write(app.root.join("C.go"), "").unwrap();
    until("C to be released", || {
        app.log("C") == ["prepare", "release"]
    });
    assert!(app.saved_for("1").is_empty());
    assert_eq!(app.records().len(), 1);
}

/// B and C close for two updates in a row. Neither can be opened yet.
#[test]
fn offline_documents_of_two_updates_both_stay() {
    let mut app = App::new();
    app.open("offline", "B");
    app.open("update", "A");
    assert_eq!(app.result(), "done");
    app.open("offline", "C");
    app.open("update", "D");
    until("D to exit", || !app.running("D"));
    assert_eq!(app.saved(), ["A", "D"].map(|name| app.document(name)));
    assert!(app.has_record("B") && app.has_record("C"));
    assert_eq!(app.records().len(), 2);
}

/// B has left when A and C are killed.
#[test]
fn everyone_killed_while_closing_comes_back() {
    let mut app = App::new();
    app.open("window", "B");
    app.open_stalled("C");
    app.open("update", "A");
    until("B to close", || app.log("B") == ["prepare", "close"]);
    until("B to exit", || !app.running("B"));
    app.kill(&["A", "C"]);
    assert_eq!(
        app.saved_for("1"),
        ["A", "B", "C"].map(|name| app.document(name))
    );
    assert!(app.saved_for("1").is_empty() && app.saved().is_empty());
}

/// B was told to close and still runs while the app is started again. Its
/// record does not count yet, but nobody deletes it.
#[test]
fn a_start_while_a_window_is_leaving_keeps_its_record() {
    let mut app = App::new();
    app.open("leaving", "B");
    app.open_stalled("C");
    app.open("update", "A");
    until("B to close", || app.log("B") == ["prepare", "close"]);
    app.kill(&["A", "C"]);
    assert_eq!(
        app.saved_for("1"),
        ["A", "C"].map(|name| app.document(name))
    );
    assert!(app.running("B") && app.has_record("B"));
    fs::write(app.root.join("B.go"), "").unwrap();
    until("B to exit", || !app.running("B"));
    assert_eq!(app.saved_for("1"), [app.document("B")]);
    assert!(app.saved_for("1").is_empty() && app.saved().is_empty());
}

/// C had agreed but not left when A died. C is an open window again and owns
/// its document, so killing it later is an ordinary crash.
#[test]
fn a_released_window_killed_later_is_an_ordinary_crash() {
    let mut app = App::new();
    app.open("window", "B");
    app.open_stalled("C");
    app.open("update", "A");
    until("B to close", || app.log("B") == ["prepare", "close"]);
    until("B to exit", || !app.running("B"));
    app.kill(&["A"]);
    assert!(app.has_record("C"));
    fs::write(app.root.join("C.go"), "").unwrap();
    until("C to be released", || {
        app.log("C") == ["prepare", "release"] && !app.has_record("C")
    });
    app.kill(&["C"]);
    assert_eq!(
        app.saved_for("1"),
        ["A", "B"].map(|name| app.document(name))
    );
    assert!(app.saved_for("1").is_empty() && app.saved().is_empty());
}

/// Something is in the way of the records for a while.
#[test]
fn nobody_closes_before_records_can_be_saved() {
    let mut app = App::new();
    app.open("window", "B");
    let dir = reopen::record_dir(&config(&app.root, "1"));
    fs::write(&dir, "occupied").unwrap();
    app.open("update", "A");
    thread::sleep(Duration::from_millis(1500));
    assert!(app.log("B").is_empty() && app.running("B"));
    fs::remove_file(&dir).unwrap();
    assert_eq!(app.result(), "done");
    assert_eq!(app.saved(), [app.document("A"), app.document("B")]);
}

/// Records can never be saved. The update goes through, but by hand.
#[test]
fn without_records_the_user_closes_the_windows() {
    let mut app = App::new();
    app.open("window", "B");
    fs::write(reopen::record_dir(&config(&app.root, "1")), "occupied").unwrap();
    app.open("update", "A");
    let progress = app.root.join("A.progress");
    until("the notice", || lines(&progress) == ["CloseOthers"]);
    assert!(app.log("B").is_empty() && app.running("B"));
    fs::write(app.root.join("B.quit"), "").unwrap();
    assert_eq!(app.result(), "done");
    assert!(app.replaced());
}

/// The file that decides whether B leaves cannot be made, so B seems stuck
/// and the user closes it.
#[test]
fn a_window_closed_by_hand_while_leaving_keeps_its_record() {
    let mut app = App::new();
    app.open("window", "C");
    app.open_stalled("B");
    app.open("update", "A");
    until("C to close", || app.log("C") == ["prepare", "close"]);
    // B still has not looked. It exits normally, without having decided.
    fs::write(app.root.join("B.quit"), "").unwrap();
    assert_eq!(app.result(), "done");
    assert_eq!(app.log("B"), ["prepare"]);
    assert_eq!(app.saved(), ["A", "B", "C"].map(|name| app.document(name)));
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

/// Keep a file busy. Dropping it lets go.
struct Block(#[allow(dead_code)] fs::File);

#[cfg(windows)]
fn block(path: &Path, random: &mut Random) -> Option<Block> {
    use std::os::windows::fs::OpenOptionsExt;
    // Nothing shared, reading only, everything but deleting, only deleting.
    let share = [0, 1, 3, 4][random.below(4) as usize];
    let mut options = fs::File::options();
    options.read(true).share_mode(share);
    options.open(path).ok().map(Block)
}

#[cfg(unix)]
fn block(path: &Path, _: &mut Random) -> Option<Block> {
    use std::os::unix::fs::PermissionsExt;
    let file = fs::File::open(path).ok()?;
    file.set_permissions(fs::Permissions::from_mode(0o000))
        .ok()?;
    Some(Block(file))
}

#[cfg(unix)]
impl Drop for Block {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = self.0.set_permissions(fs::Permissions::from_mode(0o600));
    }
}

/// Three windows, an update, and anything going wrong at any time: windows
/// are killed or hang, files are busy, the user cancels or starts the app
/// again. Every document must come back exactly once.
///
/// `MAKTAB_PEER_ROUNDS` sets the number of rounds, `MAKTAB_PEER_SEED` repeats
/// the round that a failure names.
#[test]
fn no_document_is_lost_or_doubled_whatever_happens() {
    let number = |name| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    let seed = number("MAKTAB_PEER_SEED");
    let rounds = seed.map_or(number("MAKTAB_PEER_ROUNDS").unwrap_or(6), |_| 1);
    for _ in 0..rounds {
        // Zero would stay zero.
        random_round(seed.unwrap_or_else(|| reopen::new_session() | 1));
    }
    eprintln!("{rounds} random rounds passed");
}

struct Round {
    seed: u64,
    random: Random,
    app: App,
    roles: HashMap<&'static str, &'static str>,
    /// Windows that were killed, and whether their record was on disk then.
    dead: HashMap<&'static str, bool>,
    /// Restored by plain starts.
    back: Vec<Document>,
    blocks: Vec<(Instant, Block)>,
    events: Vec<String>,
}

fn random_round(seed: u64) {
    let mut random = Random(seed);
    for _ in 0..8 {
        random.below(2);
    }
    let mut round = Round {
        seed,
        random,
        app: App::new(),
        roles: HashMap::new(),
        dead: HashMap::new(),
        back: Vec::new(),
        blocks: Vec::new(),
        events: Vec::new(),
    };
    for name in ["B", "C"] {
        let roles = ["window", "window", "slow", "stalled", "stalled", "offline"];
        round.open(name, &roles);
    }
    let updates = ["update", "update", "update-cannot-replace", "update-hangs"];
    round.open("A", &updates);
    round.strike("A", 12);
    // Often another window tries again, while anything may be left over.
    if round.random.below(2) == 0 {
        for file in ["cancel", "alone", "replaced"] {
            let _ = fs::remove_file(round.app.root.join(file));
        }
        round.open("D", &updates);
        round.strike("D", 8);
    }
    round.check();
}

impl Round {
    fn open(&mut self, name: &'static str, roles: &[&'static str]) {
        let role = roles[self.random.below(roles.len() as u64) as usize];
        self.app.open(role, name);
        self.roles.insert(name, role);
        self.events.push(format!("{name} {role}"));
    }

    fn kill(&mut self, name: &'static str) {
        self.app.child(name).kill().unwrap();
        self.app.child(name).wait().unwrap();
        // Without a record it was an ordinary crash.
        let saved = self.app.has_record(name);
        self.dead.insert(name, saved);
        self.events.push(format!("kill {name} {saved}"));
    }

    fn files(&self, dir: &str) -> Vec<PathBuf> {
        let dir = self.app.root.join("staging").join(dir);
        dir.read_dir()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect()
    }

    /// Wait for a moment at which something is about to change hands.
    fn moment(&mut self, updating: &str) {
        let end = Instant::now() + Duration::from_millis(1500);
        let moment = self.random.below(7);
        let named = |files: Vec<PathBuf>, part: &str| {
            files
                .iter()
                .any(|p| p.file_name().unwrap().to_string_lossy().contains(part))
        };
        let logged = |app: &App, line: &str| {
            ["A", "B", "C"]
                .iter()
                .any(|n| app.log(n).last().is_some_and(|l| l == line))
        };
        let reached = |round: &Self| match moment {
            0 => logged(&round.app, "prepare"),
            1 => logged(&round.app, "close"),
            2 => named(round.files("windows"), ".commit"),
            3 => named(round.files("windows"), ".left"),
            4 => named(round.files("reopen"), "child-"),
            5 => round.app.root.join(format!("{updating}.result")).exists(),
            _ => true,
        };
        while !reached(self) && Instant::now() < end {
            thread::sleep(Duration::from_millis(1));
        }
        if self.random.below(2) == 0 {
            thread::sleep(Duration::from_millis(self.random.below(200)));
        }
        self.events.push(format!("at {moment}"));
    }

    /// Up to `most` things go wrong. Then the update comes to an end.
    fn strike(&mut self, updating: &'static str, most: u64) {
        let mut names = vec!["A", "B", "C"];
        if updating == "D" {
            names.push("D");
        }
        for _ in 0..self.random.below(most) {
            self.moment(updating);
            let name = names[self.random.below(names.len() as u64) as usize];
            let stall = self.app.root.join(format!("{name}.stall"));
            match self.random.below(12) {
                0..=2 if self.app.running(name) => self.kill(name),
                3 | 4 => {
                    fs::write(stall, "").unwrap();
                    self.events.push(format!("stall {name}"));
                }
                5 => self.go_on(name),
                6 | 7 => {
                    fs::write(self.app.root.join("cancel"), "").unwrap();
                    self.events.push("cancel".into());
                }
                8 => {
                    let back = self.app.saved_for("1");
                    self.events.push(format!("plain start {}", back.len()));
                    self.back.extend(back);
                }
                9..=11 => {
                    let mut files = self.files("windows");
                    files.extend(self.files("reopen"));
                    if !files.is_empty() {
                        let file = &files[self.random.below(files.len() as u64) as usize];
                        let until = Instant::now() + Duration::from_millis(self.random.below(2500));
                        let name = file.file_name().unwrap().to_string_lossy();
                        self.events.push(format!("block {name}"));
                        let block = block(file, &mut self.random);
                        self.blocks.extend(block.map(|b| (until, b)));
                    }
                }
                _ => {}
            }
            self.blocks.retain(|(until, _)| Instant::now() < *until);
        }
        self.blocks.clear();
        // Sometimes a window hangs until after the end.
        let hangs = self.random.below(3) == 0;
        if !hangs {
            names.iter().for_each(|name| self.go_on(name));
        }
        self.go_on(updating);
        let begin = Instant::now();
        let result = self.app.root.join(format!("{updating}.result"));
        while self.app.running(updating) && !result.exists() {
            if self.app.root.join("alone").exists() && self.random.below(20) == 0 {
                self.kill(updating);
            }
            // It may be waiting for the user to close the others by hand.
            if begin.elapsed() > Duration::from_secs(8) {
                fs::write(self.app.root.join("cancel"), "").unwrap();
            }
            assert!(
                begin.elapsed() < Duration::from_secs(60),
                "{}: the update does not end {:?}",
                self.seed,
                self.events
            );
            thread::sleep(Duration::from_millis(50));
        }
        if fs::read_to_string(&result).is_ok_and(|r| r == "done") {
            until("the updated window to exit", || !self.app.running(updating));
        }
        if hangs {
            let name = names[self.random.below(names.len() as u64) as usize];
            if self.app.running(name) {
                self.kill(name);
            }
            names.iter().for_each(|name| self.go_on(name));
        }
    }

    fn go_on(&mut self, name: &str) {
        let _ = fs::remove_file(self.app.root.join(format!("{name}.stall")));
        fs::write(self.app.root.join(format!("{name}.go")), "").unwrap();
    }

    fn check(&mut self) {
        let names: Vec<_> = ["A", "B", "C", "D"]
            .into_iter()
            .filter(|name| self.roles.contains_key(name))
            .collect();
        // Windows that stay are released, the others leave.
        let what = format!("everyone to settle {} {:?}", self.seed, self.events);
        until(&what, || {
            names.iter().all(|name| {
                let log = self.app.log(name);
                !self.app.running(name)
                    || log.is_empty()
                    || log.last().is_some_and(|l| l == "release")
            })
        });
        let begin = Instant::now();
        loop {
            // A new window that never came up gives up its reservation in time.
            if begin.elapsed() > Duration::from_secs(4) {
                self.app.abandon();
            }
            self.back.extend(self.app.saved_for("1"));
            let wrong: Vec<_> = names
                .iter()
                .filter_map(|name| Some(format!("{name}: {}", self.wrong(name)?)))
                .collect();
            // Late doubles need a moment to show.
            if wrong.is_empty() && begin.elapsed() > Duration::from_millis(1200) {
                return;
            }
            assert!(
                begin.elapsed() < Duration::from_secs(20),
                "seed {}: {wrong:?}\n{:?}\nlogs {:?}\nback {:?}\nreopened {:?}\nfiles {:?}",
                self.seed,
                self.events,
                names
                    .iter()
                    .map(|n| (n, self.app.log(n)))
                    .collect::<Vec<_>>(),
                self.back,
                self.app.log("reopened"),
                self.app.records()
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn wrong(&mut self, name: &str) -> Option<String> {
        let (path, view) = self.app.document(name);
        let line = format!("{} {view}", path.display());
        let count = self.back.iter().filter(|d| d.1 == view).count()
            + (self.app.log("reopened").iter())
                .filter(|l| **l == line)
                .count();
        let left = self.app.log(name).last().is_some_and(|l| l == "close");
        let result = self.app.root.join(format!("{name}.result"));
        let updated = fs::read_to_string(result).is_ok_and(|r| r == "done");
        let due = left || updated || self.dead.get(name) == Some(&true);
        if self.app.running(name) {
            (count > 0).then(|| format!("open and restored {count} times"))
        } else if self.roles[name] == "offline" {
            // Nothing can open it, so its record has to stay.
            (count > 0 || due && !self.app.has_record(name)).then(|| "offline record lost".into())
        } else {
            (count > 1 || due && count == 0).then(|| format!("restored {count} times"))
        }
    }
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
        assert!(
            start(&exe, root, "start2", "next")
                .wait()
                .unwrap()
                .success()
        );
        let took = fs::read_to_string(root.join("next.took")).unwrap();
        took.parse::<u64>().unwrap()
    };
    // Without the time it takes to start a process on a busy machine.
    let took = next(&app.root);
    assert!((900..5000).contains(&took), "{took} ms");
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

#[test]
fn controller_peers_save_or_refuse_before_replacement() {
    for dirty in [false, true] {
        let mut app = App::new();
        app.open(
            if dirty {
                "controller-dirty"
            } else {
                "controller"
            },
            "B",
        );
        app.open("update", "A");
        if dirty {
            assert_eq!(app.result(), "Refused");
            until("release", || app.log("B") == ["prepare", "release"]);
            assert!(app.running("B") && !app.replaced());
        } else {
            assert_eq!(app.result(), "done");
            assert_eq!(app.log("B"), ["prepare", "close"]);
            assert_eq!(app.saved(), [app.document("A"), app.document("B")]);
        }
    }
}
