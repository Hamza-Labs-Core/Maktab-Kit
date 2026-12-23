// SPDX-License-Identifier: MPL-2.0
//! The Maktab-wide settings file under real conditions: several processes
//! that write at once, a process that ends in the middle, a damaged file, a
//! locked one, one from a newer version, and an older app beside it.
//!
//! The other processes are this test program again, started with
//! `KIT_ROLE` set (see `another_process`).
#![cfg(feature = "shared")]
use maktab_kit::shared::{Choices, DarkPage, Language, NotRead, Removed, Store, Theme};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const ROUNDS: usize = 25;
/// How soon another app has to follow.
const SOON: Duration = Duration::from_secs(2);

fn folder() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn theme(theme: Theme) -> Choices {
    Choices {
        theme: Some(theme),
        ..Choices::default()
    }
}

fn language(language: Language) -> Choices {
    Choices {
        language: Some(language),
        ..Choices::default()
    }
}

fn text(folder: &Path) -> String {
    fs::read_to_string(folder.join("settings.json")).unwrap()
}

fn json(folder: &Path) -> serde_json::Value {
    serde_json::from_str(&text(folder)).unwrap()
}

/// Start this program again as another app.
fn start(role: &str, folder: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "another_process", "--ignored", "--nocapture"])
        .env("KIT_ROLE", role)
        .env("MAKTAB_SETTINGS_DIR", folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Wait until the other process says it is ready.
fn ready(child: &mut Child) {
    let mut output = BufReader::new(child.stdout.take().unwrap());
    assert!(
        output
            .by_ref()
            .lines()
            .any(|line| line.unwrap().contains("ready")),
        "the other process got ready"
    );
    // Kept open, or the last words of the other process are an error.
    child.stdout = Some(output.into_inner());
}

/// Not a test: what the other processes do.
#[test]
#[ignore = "started by the other tests as another process"]
fn another_process() {
    let Ok(role) = std::env::var("KIT_ROLE") else {
        return;
    };
    let store = Store::user().unwrap();
    // The starter closes our input when it is done with us.
    let until_told = || {
        println!("ready");
        let _ = std::io::stdin().read_line(&mut String::new());
    };
    // Many writers at once can keep one waiting longer than a user would
    // ever see; the change must then be refused, not lost.
    let change = |change: Choices| {
        for _ in 0..20 {
            match store.change(&change) {
                Ok(choices) => {
                    assert_eq!(change.or(choices), choices, "the change is in");
                    return;
                }
                Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}"),
            }
        }
        panic!("no turn in 20 tries");
    };
    let rounds = 0..ROUNDS;
    match role.as_str() {
        "theme" => rounds.for_each(|i| {
            change(theme(if i % 2 == 0 {
                Theme::Dark
            } else {
                Theme::Light
            }));
        }),
        "language" => rounds.for_each(|i| {
            change(language(if i % 2 == 0 {
                Language::Arabic
            } else {
                Language::English
            }));
        }),
        "page" => rounds.for_each(|i| {
            change(Choices {
                dark_page: DarkPage::from_number(i as i32 % 3 + 1),
                ..Choices::default()
            });
        }),
        "on-off" => rounds.for_each(|i| {
            change(Choices {
                dark_pages: Some(i % 2 == 1),
                ..Choices::default()
            });
        }),
        "arabic" => change(language(Language::Arabic)),
        "holds the lock" => {
            let file = fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(store.folder().join("settings.lock"))
                .unwrap();
            file.lock().unwrap();
            fs::write(store.folder().join("settings.json.1-1.new"), "{\"th").unwrap();
            until_told();
        }
        #[cfg(windows)]
        "holds the file" => {
            use std::os::windows::fs::OpenOptionsExt;
            let _file = fs::File::options()
                .read(true)
                .share_mode(0)
                .open(store.folder().join("settings.json"))
                .unwrap();
            until_told();
        }
        // An app on a kit from before the shared settings: it keeps the dark
        // page in a file of its own.
        "older app" => {
            use maktab_kit::paper::Reader;
            Reader::Nosos.remember(-2);
            assert_eq!(Reader::Nosos.load(), -2, "it keeps its own setting");
        }
        other => panic!("no role {other:?}"),
    }
}

#[test]
fn every_change_of_many_apps_at_once_is_kept_and_no_read_ever_fails() {
    let dir = folder();
    let store = Store::at(dir.path());
    store.change(&theme(Theme::System)).unwrap();
    // Something only a newer app knows has to live through all of it.
    let mut newer = json(dir.path());
    newer["later"] = serde_json::json!({ "kept": [1, 2, 3] });
    fs::write(dir.path().join("settings.json"), newer.to_string()).unwrap();

    let mut apps: Vec<_> = ["theme", "language", "page", "on-off"]
        .map(|role| start(role, dir.path()))
        .into();
    let mut reads = 0;
    while apps.iter_mut().any(|app| app.try_wait().unwrap().is_none()) {
        store.read().expect("whole at every moment");
        reads += 1;
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(reads > 0);
    for app in &mut apps {
        assert!(app.wait().unwrap().success());
    }
    // Each app was the only one to write its field, so its last word counts.
    assert_eq!(
        store.read().unwrap(),
        Choices {
            theme: Some(Theme::Dark),
            language: Some(Language::Arabic),
            dark_page: DarkPage::from_number((ROUNDS as i32 - 1) % 3 + 1),
            dark_pages: Some(false),
        }
    );
    assert_eq!(json(dir.path())["later"], newer["later"]);
    let mut left: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["settings.json", "settings.json.bak", "settings.lock"]
    );
}

#[test]
fn a_change_in_another_app_arrives_soon_and_watching_rests_in_between() {
    let dir = folder();
    let store = Store::at(dir.path().join("Maktab").join("Shared"));
    let (sender, changes) = mpsc::channel();
    let watch = store.watch(move |choices| {
        let _ = sender.send(choices);
    });
    // Give the thread time to go to sleep, then see that it stays asleep.
    std::thread::sleep(Duration::from_millis(300));
    let before = watch.wakeups();
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(watch.wakeups(), before, "no work while nothing changes");

    let start_time = Instant::now();
    let mut app = start("arabic", store.folder());
    assert!(app.wait().unwrap().success());
    let written = Instant::now();
    let mut got = changes.recv_timeout(SOON).expect("the change arrives");
    while got.language != Some(Language::Arabic) {
        got = changes.recv_timeout(SOON).expect("the change arrives");
    }
    assert!(written.elapsed() < SOON, "{:?}", start_time.elapsed());

    let ending = Instant::now();
    drop(watch);
    assert!(ending.elapsed() < Duration::from_secs(1), "ends at once");
    store.change(&theme(Theme::Dark)).unwrap();
    assert!(changes.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn a_damaged_file_gives_the_last_known_choices_and_the_next_change_repairs_it() {
    let long = format!("{{\"theme\":\"light\",\"x\":\"{}\"}}", "x".repeat(70_000));
    for damage in ["", "{\"theme\":\"li", "[]", "\0\0\0\0\0\0", "light", &long] {
        let dir = folder();
        let store = Store::at(dir.path());
        store.change(&theme(Theme::Dark)).unwrap();
        fs::write(dir.path().join("settings.json"), damage).unwrap();
        assert_eq!(store.read().unwrap(), theme(Theme::Dark), "{damage:.20}");
        // An app that starts now neither fails nor overrules them.
        let choices = store.adopt(&theme(Theme::Light)).unwrap();
        assert_eq!(choices.theme, Some(Theme::Dark));
        let choices = store.change(&language(Language::Arabic)).unwrap();
        assert_eq!(choices.theme, Some(Theme::Dark));
        assert_eq!(json(dir.path())["language"], "arabic");
        assert_eq!(json(dir.path())["theme"], "dark");
    }
    // Without a good copy: nothing was chosen, and it can be repaired.
    let dir = folder();
    let store = Store::at(dir.path());
    fs::write(dir.path().join("settings.json"), "{").unwrap();
    assert!(matches!(store.read(), Err(NotRead::Damaged)));
    assert_eq!(
        store.adopt(&Choices::default()).unwrap(),
        Choices::default()
    );
    assert_eq!(
        store.change(&theme(Theme::Light)).unwrap(),
        theme(Theme::Light)
    );
    assert_eq!(store.read().unwrap(), theme(Theme::Light));
}

#[test]
fn an_app_that_hangs_with_the_lock_refuses_changes_but_never_reading() {
    let dir = folder();
    let store = Store::at(dir.path());
    store.change(&theme(Theme::Dark)).unwrap();
    let before = text(dir.path());
    let mut app = start("holds the lock", dir.path());
    ready(&mut app);

    let asked = Instant::now();
    let error = store.change(&theme(Theme::Light)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(asked.elapsed() < Duration::from_secs(5), "gives up soon");
    assert_eq!(text(dir.path()), before);
    assert_eq!(store.read().unwrap().theme, Some(Theme::Dark));
    // Starting only reads when there is nothing to hand over.
    assert_eq!(
        store.adopt(&theme(Theme::Light)).unwrap().theme,
        Some(Theme::Dark)
    );

    // It ends without tidying up: the lock is free, its half file goes.
    app.kill().unwrap();
    app.wait().unwrap();
    store.change(&theme(Theme::Light)).unwrap();
    assert_eq!(store.read().unwrap().theme, Some(Theme::Light));
    assert!(!dir.path().join("settings.json.1-1.new").exists());
}

/// Keep others from opening the file until the returned value is dropped.
#[cfg(windows)]
fn shut(folder: &Path) -> impl Drop {
    struct Shut(Child);
    impl Drop for Shut {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            self.0.wait().unwrap();
        }
    }
    let mut app = start("holds the file", folder);
    ready(&mut app);
    Shut(app)
}

#[cfg(unix)]
fn shut(folder: &Path) -> impl Drop {
    use std::os::unix::fs::PermissionsExt;
    struct Shut(std::path::PathBuf);
    impl Drop for Shut {
        fn drop(&mut self) {
            fs::set_permissions(&self.0, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    let file = folder.join("settings.json");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o0)).unwrap();
    Shut(file)
}

#[test]
fn a_file_that_cannot_be_opened_never_stops_an_app_or_loses_a_choice() {
    let dir = folder();
    let store = Store::at(dir.path());
    store.change(&theme(Theme::Dark)).unwrap();
    let before = text(dir.path());
    let held = shut(dir.path());
    if fs::read(dir.path().join("settings.json")).is_ok() {
        // The superuser reads everything; there is nothing to test then.
        return;
    }
    assert!(matches!(store.read(), Err(NotRead::Unreadable(_))));
    assert!(store.adopt(&theme(Theme::Light)).is_err());
    assert!(store.change(&theme(Theme::Light)).is_err());
    // An app that starts now gets the choices once the file opens again.
    let (sender, changes) = mpsc::channel();
    let _watch = store.watch(move |choices| {
        let _ = sender.send(choices);
    });
    drop(held);
    assert_eq!(
        changes.recv_timeout(Duration::from_secs(5)).unwrap(),
        theme(Theme::Dark)
    );
    assert_eq!(text(dir.path()), before);
}

#[test]
fn a_file_from_a_newer_version_is_understood_as_far_as_possible_and_kept() {
    let dir = folder();
    let store = Store::at(dir.path());
    let newer = serde_json::json!({
        "version": 7,
        "language": "arabic",
        "theme": "sepia",
        "dark_page": { "colour": "#102030" },
        "text_size": 1.25,
        "per_app": { "nosos": { "theme": "dark" } },
    });
    fs::write(dir.path().join("settings.json"), newer.to_string()).unwrap();
    assert_eq!(store.read().unwrap(), language(Language::Arabic));
    // The values this version cannot read are chosen, so they stay.
    let own = Choices {
        theme: Some(Theme::Dark),
        dark_page: Some(DarkPage::Slate),
        ..Choices::default()
    };
    assert_eq!(store.adopt(&own).unwrap(), language(Language::Arabic));
    assert_eq!(json(dir.path()), newer);
    // The user picks a language here: only that changes.
    store.change(&language(Language::English)).unwrap();
    let mut expected = newer;
    expected["language"] = "english".into();
    assert_eq!(json(dir.path()), expected);
}

#[test]
fn an_older_app_beside_it_keeps_its_own_setting_and_changes_nothing_here() {
    let dir = folder();
    let shared = dir.path().join("Maktab").join("Shared");
    let store = Store::at(&shared);
    store
        .change(&Choices {
            dark_page: Some(DarkPage::WarmCharcoal),
            dark_pages: Some(true),
            ..theme(Theme::Dark)
        })
        .unwrap();
    let before = text(&shared);
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "another_process", "--ignored"])
        .env("KIT_ROLE", "older app")
        .env("MAKTAB_SETTINGS_DIR", &shared)
        .env("APPDATA", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(text(&shared), before);
    let own = dir.path().join("Maktab").join("Nosos").join("page-view");
    assert_eq!(fs::read_to_string(&own).unwrap(), "-2");
    // Removing the shared settings leaves the older app's file alone.
    store.remove().unwrap();
    assert!(!shared.exists());
    assert_eq!(fs::read_to_string(&own).unwrap(), "-2");
}

#[test]
fn the_first_app_hands_over_its_choices_and_then_the_file_wins() {
    let dir = folder();
    let store = Store::at(dir.path().join("Shared"));
    assert!(matches!(store.read(), Err(NotRead::Missing)));
    // An app where nothing was ever chosen writes nothing.
    assert!(store.adopt(&Choices::default()).unwrap().is_empty());
    assert!(!store.folder().exists());
    // The first with choices writes them.
    let first = Choices {
        dark_page: Some(DarkPage::Slate),
        dark_pages: Some(false),
        ..Choices::default()
    };
    assert_eq!(store.adopt(&first).unwrap(), first);
    // The next cannot change one of them; what nobody chose yet, it adds.
    let second = Choices {
        theme: Some(Theme::Dark),
        dark_pages: Some(true),
        ..Choices::default()
    };
    let both = Choices {
        theme: Some(Theme::Dark),
        ..first
    };
    assert_eq!(store.adopt(&second).unwrap(), both);
    assert_eq!(store.adopt(&theme(Theme::Light)).unwrap(), both);
    // "Same as system" is a choice too.
    store.change(&theme(Theme::System)).unwrap();
    let choices = store.adopt(&theme(Theme::Dark)).unwrap();
    assert_eq!(choices.theme, Some(Theme::System));
}

#[test]
fn removing_takes_only_what_the_kit_wrote() {
    let dir = folder();
    let store = Store::at(dir.path().join("Shared"));
    assert_eq!(store.remove().unwrap(), Removed::Gone, "nothing there");
    store.change(&theme(Theme::Dark)).unwrap();
    fs::write(store.folder().join("notes.txt"), "mine").unwrap();
    assert_eq!(store.remove().unwrap(), Removed::Gone);
    let left: Vec<_> = fs::read_dir(store.folder())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["notes.txt"]);
    assert!(matches!(store.read(), Err(NotRead::Missing)));
}

/// Make `link` lead to the folder `target`, as any user can.
#[cfg(unix)]
fn link_folder(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[cfg(windows)]
fn link_folder(target: &Path, link: &Path) {
    let made = Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J"])
        .args([link, target])
        .output()
        .unwrap();
    assert!(made.status.success(), "mklink /J: {made:?}");
}

#[test]
fn removing_never_follows_a_link() {
    let dir = folder();
    let (target, link) = (dir.path().join("Elsewhere"), dir.path().join("Shared"));
    Store::at(&target).change(&theme(Theme::Dark)).unwrap();
    let unfinished = target.join("settings.json.1-1.new");
    fs::write(&unfinished, "half").unwrap();
    link_folder(&target, &link);
    let names = || {
        let mut names: Vec<_> = fs::read_dir(&target)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = names();
    assert!(before.len() >= 4, "{before:?}");
    // Also written with a separator at the end, which looks behind a link.
    for path in [link.clone(), link.join("")] {
        assert_eq!(Store::at(&path).remove().unwrap(), Removed::Kept);
        assert_eq!(names(), before, "{path:?}");
        assert!(fs::symlink_metadata(&link).is_ok(), "the link stays too");
    }
}

#[cfg(unix)]
#[test]
fn only_the_user_can_read_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = folder();
    let store = Store::at(dir.path().join("Shared"));
    store.change(&theme(Theme::Dark)).unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(store.folder()), 0o700);
    for name in ["settings.json", "settings.json.bak", "settings.lock"] {
        assert_eq!(mode(&store.folder().join(name)), 0o600, "{name}");
    }
}
