// SPDX-License-Identifier: MPL-2.0
//! Use the File menu and its recent files with the keyboard and the pointer,
//! in Arabic and English, joined to a real list on the disk.
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit::files::{self, Answer, Ask, Save};
use maktab_kit::recent::{self, Shown, Store};
use maktab_kit_gallery::{
    FileMenuPreview, KitText, MaktabHelp, MaktabSettings, PaletteItem, RecentFiles, Tokens,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, Model, SharedString};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::{cell::RefCell, rc::Rc, time::Duration};

/// Some time goes by.
fn turn() {
    std::thread::sleep(Duration::from_millis(20));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(60));
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..250 {
        if done() {
            return;
        }
        turn();
    }
    panic!("never: {what}");
}

struct Bed {
    ui: FileMenuPreview,
    recent: Shown,
    log: Rc<RefCell<Vec<String>>>,
    dir: tempfile::TempDir,
}

/// The window with three files opened, `c.docx` last. The test sets up the
/// platform first, once.
fn bed(rtl: bool) -> Bed {
    let dir = tempfile::tempdir().unwrap();
    // The files of the test are temporary ones themselves.
    recent::stand_in_temporary(dir.path().join("temporary"));
    let ui = FileMenuPreview::new().unwrap();
    ui.global::<Tokens>().set_rtl(rtl);
    let log = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = log.clone();
    let recent = maktab_kit::install_recent_files!(
        &ui,
        maktab_kit_gallery,
        Some(dir.path().join("Data")),
        move |_: &FileMenuPreview, path: PathBuf| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            sink.borrow_mut().push(format!("open {name}"));
        }
    );
    for name in ["a.docx", "b.docx", "c.docx"] {
        let path = dir.path().join(name);
        std::fs::write(&path, "x").unwrap();
        recent.opened(&path);
    }
    let sink = log.clone();
    ui.on_command(move |id| sink.borrow_mut().push(format!("command {id}")));
    let sink = log.clone();
    ui.on_closed(move || sink.borrow_mut().push("closed".into()));
    let sink = log.clone();
    ui.on_answered(move || sink.borrow_mut().push("answered".into()));
    ui.on_filter(|items, query| {
        maktab_kit::commands::filter(&items, &query, |c: &PaletteItem| {
            [c.ar.clone(), c.en.clone(), c.keys.clone()]
        })
    });
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1000., 700.));
    Bed {
        ui,
        recent,
        log,
        dir,
    }
}

impl Bed {
    fn press(&self, key: impl Into<SharedString>) {
        let text = key.into();
        for event in [
            WindowEvent::KeyPressed { text: text.clone() },
            WindowEvent::KeyReleased { text },
        ] {
            self.ui.window().dispatch_event(event);
        }
    }
    fn times(&self, count: usize, key: Key) {
        (0..count).for_each(|_| self.press(key));
    }
    /// The button with this label, unless it is not there or scrolled away.
    fn find(&self, label: &str) -> Option<ElementHandle> {
        ElementHandle::find_by_accessible_label(&self.ui, label)
            .find(|b| b.accessible_role() == Some(AccessibleRole::Button))
    }
    fn button(&self, label: &str) -> ElementHandle {
        self.find(label)
            .unwrap_or_else(|| panic!("no button {label:?}"))
    }
    /// Where the open menu is in the window. What is in it reports its place
    /// inside the menu.
    fn menu(&self) -> LogicalPosition {
        let file = self.button(&self.ui.global::<KitText>().get_file_menu());
        let (p, s) = (file.absolute_position(), file.size());
        let rtl = self.ui.global::<Tokens>().get_rtl();
        LogicalPosition::new(if rtl { p.x + s.width - 340. } else { p.x }, p.y + 32.)
    }
    /// Press the middle of a button of the window.
    fn click(&self, label: &str) {
        self.click_from(LogicalPosition::default(), label);
    }
    /// Press the middle of a button of the open menu.
    fn choose(&self, label: &str) {
        self.click_from(self.menu(), label);
    }
    fn click_from(&self, from: LogicalPosition, label: &str) {
        let button = self.button(label);
        let (p, s) = (button.absolute_position(), button.size());
        let position =
            LogicalPosition::new(from.x + p.x + s.width / 2., from.y + p.y + s.height / 2.);
        let left = PointerEventButton::Left;
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed {
                position,
                button: left,
            },
            WindowEvent::PointerReleased {
                position,
                button: left,
            },
        ] {
            self.ui.window().dispatch_event(event);
        }
    }
    /// What happened since the last time, once the file was looked for.
    fn took(&self) -> Vec<String> {
        for _ in 0..100 {
            if !self.log.borrow().is_empty() || self.missing() != "" {
                break;
            }
            turn();
        }
        std::mem::take(&mut *self.log.borrow_mut())
    }
    fn opening(&self) -> SharedString {
        self.ui.global::<RecentFiles>().get_opening()
    }
    /// The files that are said to be gone.
    fn gone(&self) -> Vec<String> {
        let files = self.ui.global::<RecentFiles>().get_files();
        let gone = files.iter().filter(|file| file.gone);
        gone.map(|file| file.name.into()).collect()
    }
    fn missing(&self) -> SharedString {
        self.ui.global::<RecentFiles>().get_missing()
    }
    /// The list on the disk, a pinned file marked with a star.
    fn kept(&self) -> Vec<String> {
        let list = Store::at(self.dir.path().join("Data")).read();
        let name = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
        let mark = |pinned| if pinned { "*" } else { "" };
        let row = |e: &maktab_kit::recent::Entry| mark(e.pinned).to_owned() + &name(&e.path);
        list.files.iter().map(row).collect()
    }
    fn row(&self, name: &str) -> String {
        let rows = self.recent.rows();
        let row = rows.iter().find(|r| r.name == name).unwrap();
        format!("{}, {}", row.name, row.folder)
    }
}

#[test]
fn the_whole_menu_by_keyboard() {
    i_slint_backend_testing::init_no_event_loop();
    for rtl in [true, false] {
        let bed = bed(rtl);
        let (to_pin, from_pin) = if rtl {
            (Key::LeftArrow, Key::RightArrow)
        } else {
            (Key::RightArrow, Key::LeftArrow)
        };
        // New, Open, Save, then c, b, a, then Clear list.
        bed.ui.invoke_open_menu();
        bed.press(Key::Return);
        assert_eq!(bed.took(), ["command 1"], "rtl={rtl}");
        bed.ui.invoke_open_menu();
        bed.times(4, Key::DownArrow);
        bed.press(Key::Return);
        assert_eq!(bed.took(), ["open b.docx"]);
        // Up from the first row goes round to the last.
        bed.ui.invoke_open_menu();
        bed.times(2, Key::UpArrow);
        bed.press(Key::Return);
        assert_eq!(bed.took(), ["open a.docx"]);

        // The side arrow reaches the pin; the menu stays open.
        bed.ui.invoke_open_menu();
        bed.times(5, Key::Tab);
        bed.press(to_pin);
        bed.press(Key::Return);
        assert_eq!(bed.kept(), ["*a.docx", "c.docx", "b.docx"]);
        // The arrow back leaves the pin, and Return opens the file again.
        bed.press(Key::Home);
        bed.times(3, Key::DownArrow);
        bed.press(to_pin);
        bed.press(from_pin);
        bed.press(Key::Return);
        assert_eq!(bed.took(), ["open a.docx"]);

        bed.ui.invoke_open_menu();
        bed.times(4, Key::DownArrow);
        bed.press(Key::Delete);
        assert_eq!(bed.kept(), ["*a.docx", "b.docx"]);
        bed.press(Key::Escape);
        assert_eq!(bed.took(), ["closed"]);

        bed.ui.invoke_open_menu();
        bed.press(Key::End);
        bed.press(Key::Return);
        // What is pinned stays, and then there is nothing more to clear.
        assert_eq!(bed.kept(), ["*a.docx"]);
        let clear = bed.button(&bed.ui.global::<KitText>().get_clear_list());
        assert_eq!(clear.accessible_enabled(), Some(false));
        // The commands stay, and still answer.
        bed.press(Key::DownArrow);
        bed.press(Key::Return);
        assert_eq!(bed.took(), ["command 2"]);
    }
}

#[test]
fn the_menu_by_pointer_and_what_a_screen_reader_is_told() {
    i_slint_backend_testing::init_no_event_loop();
    for rtl in [true, false] {
        let bed = bed(rtl);
        let text = bed.ui.global::<KitText>();
        bed.click(&text.get_file_menu());
        let pin = format!("{}: b.docx", text.get_pin());
        assert_eq!(bed.button(&pin).accessible_checked(), Some(false));
        bed.choose(&pin);
        assert_eq!(bed.kept(), ["*b.docx", "c.docx", "a.docx"]);
        let unpin = format!("{}: b.docx", text.get_unpin());
        assert_eq!(bed.button(&unpin).accessible_checked(), Some(true));
        // Every row lies inside the window, on the side the language reads from.
        let row = bed.button(&bed.row("c.docx"));
        let (p, s) = (row.absolute_position(), row.size());
        let left = bed.menu().x + p.x;
        assert!(left >= 0. && left + s.width <= 1000.);
        assert_eq!(left > 500., rtl);
        let pin = bed.button(&format!("{}: c.docx", text.get_pin()));
        assert_eq!(pin.absolute_position().x < p.x + s.width / 2., rtl);
        bed.choose(&bed.row("c.docx"));
        assert_eq!(bed.took(), ["open c.docx"]);

        // A command that cannot be used now does nothing and says so.
        bed.ui.set_read_only(true);
        bed.click(&text.get_file_menu());
        let save = if rtl { "حفظ" } else { "Save" };
        assert_eq!(bed.button(save).accessible_enabled(), Some(false));
        bed.choose(save);
        let new = if rtl {
            "مستند جديد"
        } else {
            "New document"
        };
        // The shortcut is no part of the name.
        let keys = bed.button(new).accessible_description();
        assert_eq!(keys.unwrap(), "Ctrl+N");
        bed.choose(new);
        assert_eq!(bed.took(), ["command 1"]);
        bed.click(&text.get_file_menu());
        bed.choose(&text.get_clear_list());
        assert_eq!(bed.kept(), ["*b.docx"]);
    }
}

#[test]
fn a_screen_reader_follows_the_arrows() {
    i_slint_backend_testing::init_no_event_loop();
    for rtl in [true, false] {
        let bed = bed(rtl);
        bed.ui.invoke_open_menu();
        // Everything the arrows reach, with the one place each has.
        let text = bed.ui.global::<KitText>();
        let mut all: Vec<_> = if rtl {
            ["مستند جديد", "فتح…", "حفظ"]
        } else {
            ["New document", "Open…", "Save"]
        }
        .map(str::to_owned)
        .to_vec();
        all.extend(["c.docx", "b.docx", "a.docx"].map(|name| bed.row(name)));
        all.push(text.get_clear_list().into());
        let rows = all.len();
        all.extend(["c.docx", "b.docx", "a.docx"].map(|n| format!("{}: {n}", text.get_pin())));
        let chosen = || {
            let mut chosen = vec![];
            for (place, label) in all.iter().enumerate() {
                let button = bed.button(label);
                assert_eq!(button.accessible_item_index(), Some(place), "{label}");
                if button.accessible_item_selected() == Some(true) {
                    chosen.push(place);
                }
            }
            chosen
        };
        for place in 0..rows {
            assert_eq!(chosen(), [place]);
            bed.press(Key::DownArrow);
        }
        assert_eq!(chosen(), [0]);
        bed.times(4, Key::DownArrow);
        bed.press(if rtl { Key::LeftArrow } else { Key::RightArrow });
        assert_eq!(chosen(), [rows + 1]);
    }
}

#[test]
fn a_menu_taller_than_its_window_scrolls_to_the_chosen_row() {
    i_slint_backend_testing::init_no_event_loop();
    let bed = bed(true);
    bed.ui.set_menu_height(150.);
    bed.ui.invoke_open_menu();
    let (first, last) = ("مستند جديد", bed.ui.global::<KitText>().get_clear_list());
    assert!(bed.find(first).is_some() && bed.find(&last).is_none());
    bed.press(Key::End);
    let row = bed.button(&last);
    assert!(row.absolute_position().y + row.size().height <= 150.);
    assert!(bed.find(first).is_none());
    bed.press(Key::Home);
    assert_eq!(bed.button(first).absolute_position().y, 5.);
    assert!(bed.find(&last).is_none());
}

#[test]
fn a_file_that_is_gone_is_said_and_removed_only_when_asked() {
    i_slint_backend_testing::init_no_event_loop();
    for rtl in [true, false] {
        let bed = bed(rtl);
        let text = bed.ui.global::<KitText>();
        std::fs::remove_file(bed.dir.path().join("c.docx")).unwrap();
        // Return alone keeps the file: its drive can be away.
        for (keep, tabs) in [(true, 0), (false, 1)] {
            bed.ui.invoke_open_menu();
            bed.times(3, Key::DownArrow);
            bed.press(Key::Return);
            assert!(bed.took().is_empty());
            assert_eq!(bed.missing(), "c.docx");
            bed.button(&text.get_remove_from_list());
            bed.times(tabs, Key::Tab);
            bed.press(Key::Return);
            assert_eq!(bed.missing(), "");
            assert_eq!(bed.took(), ["answered"]);
            assert_eq!(bed.kept().len(), if keep { 3 } else { 2 });
        }
        // Escape keeps the file; the pointer answers too.
        std::fs::remove_file(bed.dir.path().join("b.docx")).unwrap();
        for leave in [true, false] {
            bed.ui.global::<RecentFiles>().invoke_open(0);
            assert!(bed.took().is_empty());
            if leave {
                bed.press(Key::Escape);
            } else {
                bed.click(&text.get_remove_from_list());
            }
            assert_eq!(bed.took(), ["answered"]);
        }
        assert_eq!(bed.kept(), ["a.docx"]);
    }
}

#[test]
fn a_drive_that_is_slow_to_answer_is_waited_for() {
    i_slint_backend_testing::init_no_event_loop();
    for rtl in [true, false] {
        let away = Arc::new(AtomicBool::new(false));
        let looks = Arc::new(AtomicUsize::new(0));
        let (drive, looked) = (away.clone(), looks.clone());
        // Its answer is on the way for as long as it sleeps.
        files::stand_in_disk(move |path| {
            let found = path.is_file();
            if path.ends_with("a.docx") {
                looked.fetch_add(1, Ordering::SeqCst);
            }
            while drive.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            found
        });
        let sleeps = |on| away.store(on, Ordering::Relaxed);
        let bed = bed(rtl);
        let text = bed.ui.global::<KitText>();
        let recent = bed.ui.global::<RecentFiles>();
        let some_time = || (0..15).for_each(|_| turn());

        // It says that the file is being opened, not that it is gone.
        sleeps(true);
        recent.invoke_open(0);
        some_time();
        assert_eq!(bed.opening(), "c.docx");
        assert_eq!((bed.missing(), bed.gone().len()), ("".into(), 0));
        assert!(bed.log.borrow().is_empty());
        let said = recent.get_opening_text();
        assert!(said.contains("c.docx"), "{said}");
        let note = ElementHandle::find_by_accessible_label(&bed.ui, &said).next();
        assert!(note.is_some(), "rtl={rtl}");
        let label = format!("{}, {}", bed.row("c.docx"), text.get_file_opening());
        bed.ui.invoke_open_menu();
        bed.button(&label);
        bed.press(Key::Escape);
        assert_eq!(bed.took(), ["closed"]);

        // Another file is chosen: the answer about the first one is late.
        recent.invoke_open(1);
        assert_eq!(bed.opening(), "b.docx");
        sleeps(false);
        wait_until("b.docx opens", || !bed.log.borrow().is_empty());
        some_time();
        assert_eq!(bed.took(), ["open b.docx"]);
        assert_eq!(bed.opening(), "");

        // So it is after the button, and when the app opened something else.
        for button in [true, false] {
            sleeps(true);
            recent.invoke_open(0);
            assert_eq!(bed.opening(), "c.docx");
            // It does not flash for a file that opens at once.
            let note = recent.get_opening_text();
            let shown = || {
                ElementHandle::find_by_accessible_label(&bed.ui, &note)
                    .next()
                    .is_some()
            };
            assert!(!shown());
            some_time();
            assert!(shown());
            if button {
                bed.click(&text.get_stop_waiting());
            } else {
                // To save the document under a new name does not end the wait.
                bed.recent.saved(&bed.dir.path().join("a.docx"));
                assert_eq!(bed.opening(), "c.docx");
                bed.recent.opened(&bed.dir.path().join("b.docx"));
            }
            assert_eq!(bed.opening(), "");
            sleeps(false);
            some_time();
            assert!(bed.log.borrow().is_empty());
            assert_eq!(bed.missing(), "");
        }

        // A file is gone only once its drive has said so.
        let file = bed.dir.path().join("a.docx");
        std::fs::remove_file(&file).unwrap();
        sleeps(true);
        recent.invoke_refresh();
        some_time();
        assert!(bed.gone().is_empty());
        sleeps(false);
        wait_until("a.docx is gone", || bed.gone() == ["a.docx"]);
        // It comes back while the answer that it is gone is on the way: the
        // list is read again, or the document is saved there.
        for saved in [false, true] {
            some_time();
            let before = looks.load(Ordering::SeqCst);
            sleeps(true);
            bed.ui.invoke_open_menu();
            wait_until("the drive looks", || looks.load(Ordering::SeqCst) > before);
            let gone = text.get_file_not_found();
            bed.button(&format!("{}, {gone}", bed.row("a.docx")));
            bed.press(Key::Escape);
            assert_eq!(bed.took(), ["closed"]);
            std::fs::write(&file, "x").unwrap();
            if saved {
                bed.recent.saved(&file);
            } else {
                recent.invoke_refresh();
            }
            sleeps(false);
            some_time();
            wait_until("a.docx is back", || bed.gone().is_empty());
            std::fs::remove_file(&file).unwrap();
            recent.invoke_refresh();
            wait_until("a.docx is gone again", || bed.gone() == ["a.docx"]);
        }
    }
}

#[test]
fn help_and_settings_open_from_the_menu_and_close_it() {
    i_slint_backend_testing::init_no_event_loop();
    let bed = bed(false);
    let hold = |held: Key, key: SharedString| {
        let held = SharedString::from(held);
        let window = bed.ui.window();
        window.dispatch_event(WindowEvent::KeyPressed { text: held.clone() });
        bed.press(key);
        window.dispatch_event(WindowEvent::KeyReleased { text: held });
    };
    let open = || bed.find("New document").is_some();
    let (help, settings) = (
        bed.ui.global::<MaktabHelp>(),
        bed.ui.global::<MaktabSettings>(),
    );
    let sink = bed.log.clone();
    help.on_open(move |_| sink.borrow_mut().push("help".into()));
    let sink = bed.log.clone();
    settings.on_open(move || sink.borrow_mut().push("settings".into()));
    // An app without them: the menu stays.
    bed.ui.invoke_open_menu();
    assert!(open());
    bed.press(Key::F1);
    hold(Key::Control, ",".into());
    assert!(open() && bed.log.borrow().is_empty());
    help.set_ready(true);
    settings.set_ready(true);
    for held in [Key::Control, Key::Shift, Key::Alt, Key::Meta] {
        hold(held, Key::F1.into());
        assert!(open() && bed.log.borrow().is_empty(), "{held:?}");
    }
    bed.press(Key::F1);
    assert!(!open());
    assert_eq!(bed.took(), ["closed", "help"]);
    bed.ui.invoke_open_menu();
    hold(Key::Control, ",".into());
    assert!(!open());
    assert_eq!(bed.took(), ["closed", "settings"]);
}

#[test]
fn the_app_closes_the_menu_from_outside() {
    i_slint_backend_testing::init_no_event_loop();
    let bed = bed(false);
    bed.ui.invoke_open_menu();
    assert!(bed.find("New document").is_some());
    bed.ui.invoke_hide_menu();
    assert!(bed.find("New document").is_none());
    // The app closed it, so it is not told.
    assert!(bed.took().is_empty());
    // Without an open menu it does nothing, and the menu opens again.
    bed.ui.invoke_hide_menu();
    bed.ui.invoke_open_menu();
    assert!(bed.find("New document").is_some());
}

#[test]
fn the_command_field_finds_the_files() {
    i_slint_backend_testing::init_no_event_loop();
    for rtl in [true, false] {
        let bed = bed(rtl);
        // Another window opened one more.
        let path = bed.dir.path().join("تقرير 2027.docx");
        std::fs::write(&path, "x").unwrap();
        Store::at(bed.dir.path().join("Data"))
            .opened(&path)
            .unwrap();
        bed.ui.invoke_open_palette();
        for c in "تقرير".chars() {
            bed.press(c);
        }
        bed.press(Key::Return);
        assert_eq!(bed.took(), ["open تقرير 2027.docx"], "rtl={rtl}");
        // The app's own commands still come first and run as before.
        bed.ui.invoke_open_palette();
        bed.press(Key::Return);
        assert_eq!(bed.took(), ["command 1"]);
    }
}

#[test]
fn a_test_answers_for_the_systems_window() {
    i_slint_backend_testing::init_no_event_loop();
    let bed = bed(false);
    let asked = Rc::new(RefCell::new(Vec::<Ask>::new()));
    let chosen = vec![bed.dir.path().join("a.docx"), bed.dir.path().join("b.docx")];
    let (seen, answer) = (asked.clone(), chosen.clone());
    files::stand_in(move |ask| {
        seen.borrow_mut().push(ask.clone());
        Answer::Files(answer.clone())
    });
    let got = Rc::new(RefCell::new(None));
    let sink = got.clone();
    let ask = Ask {
        title: "Open".into(),
        kinds: vec![("Documents".into(), vec!["docx".into()])],
        folder: bed.recent.folder(),
        many: true,
    };
    assert!(files::open(bed.ui.window(), ask, move |answer| {
        *sink.borrow_mut() = Some(answer);
    }));
    assert_eq!(got.take(), Some(Answer::Files(chosen)));
    assert!(!files::asking());
    // Where to save: with a test's answers in place the system's window never
    // opens, even for a question the test did not expect.
    let place = |then: Rc<RefCell<Option<Answer>>>| {
        let save = Save {
            title: "Save as".into(),
            kinds: vec![("Documents".into(), vec!["docx".into()])],
            folder: bed.recent.folder(),
            name: "Untitled.docx".into(),
        };
        files::save(bed.ui.window(), save, move |answer| {
            *then.borrow_mut() = Some(answer);
        })
    };
    assert!(place(got.clone()));
    assert_eq!(got.take(), Some(Answer::Unavailable));
    files::stand_in_save(|save| {
        assert_eq!(save.name, "Untitled.docx");
        Answer::Files(vec![save.folder.clone().unwrap().join("خطة")])
    });
    assert!(place(got.clone()));
    let whole = bed.dir.path().join("خطة.docx");
    assert_eq!(got.take(), Some(Answer::Files(vec![whole])));
    files::stand_in_save(|_| Answer::Cancelled);
    assert!(place(got.clone()));
    assert_eq!(got.take(), Some(Answer::Cancelled));
    // The last folder is where the next window starts.
    let folder = asked.borrow()[0].folder.clone().unwrap();
    assert_eq!(folder, bed.dir.path());
}
