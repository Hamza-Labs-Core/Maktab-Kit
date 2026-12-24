// SPDX-License-Identifier: MPL-2.0
//! The shared help window in the gallery, adopted as an app adopts it, and
//! driven with pointer and key events in Arabic and English.
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit::help::{Kind, Reader};
use maktab_kit::settings;
use maktab_kit::shared::{Choices, Language, Theme};
use maktab_kit_gallery::{
    BareBar, GUIDE, Gallery, HelpWindow, KitText, MaktabHelp, MaktabSettings, PasswordPreview,
    Tokens, adopt_help, adopt_settings, wire,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, Model, SharedString};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

struct Bed {
    ui: Gallery,
    opened: Rc<RefCell<Vec<String>>>,
}

fn bed(with_settings: bool) -> Bed {
    i_slint_backend_testing::init_no_event_loop();
    another(with_settings)
}

/// One more window of the same app.
fn another(with_settings: bool) -> Bed {
    let ui = Gallery::new().unwrap();
    wire(&ui);
    ui.on_launch(|_| {});
    if with_settings {
        settings::start_in(
            None,
            Choices {
                language: Some(Language::English),
                theme: Some(Theme::Dark),
                ..Choices::default()
            },
        );
        adopt_settings(&ui);
    }
    let opened = Rc::new(RefCell::new(Vec::new()));
    let list = opened.clone();
    adopt_help(&ui, move |address| list.borrow_mut().push(address.into()));
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1440., 900.));
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    Bed { ui, opened }
}

fn wait(ms: u64) {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
}

fn window() -> HelpWindow {
    let window = settings::window::<HelpWindow>().expect("help is open");
    window.window().set_size(LogicalSize::new(940., 420.));
    window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    wait(20);
    window
}

fn key<T: ComponentHandle>(ui: &T, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn with<T: ComponentHandle>(ui: &T, held: Key, text: impl Into<SharedString>) {
    let held = SharedString::from(held);
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: held.clone() });
    key(ui, text);
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: held });
}

fn button<T: ComponentHandle>(ui: &T, label: &str) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(ui, label)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
}

fn click<T: ComponentHandle>(ui: &T, element: &ElementHandle) {
    let (p, s) = (element.absolute_position(), element.size());
    let position = LogicalPosition::new(p.x + s.width / 2., p.y + s.height / 2.);
    let button = PointerEventButton::Left;
    for event in [
        WindowEvent::PointerMoved { position },
        WindowEvent::PointerPressed { position, button },
        WindowEvent::PointerReleased { position, button },
    ] {
        ui.window().dispatch_event(event);
    }
}

/// The next frame, and what follows it. An app draws the new page, which
/// makes its parts; then it scrolls to the heading. Tests draw nothing, so
/// looking for an element makes the parts here.
fn drawn(window: &HelpWindow) {
    let _ = ElementHandle::find_by_accessible_label(window, "").count();
    wait(50);
}

fn title(window: &HelpWindow) -> String {
    window.global::<MaktabHelp>().get_page_title().into()
}

#[test]
fn an_app_without_help_has_no_button_and_keeps_f1() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Gallery::new().unwrap();
    wire(&ui);
    ui.show().unwrap();
    assert!(button(&ui, &ui.global::<KitText>().get_help()).is_none());
    key(&ui, Key::F1);
    assert!(settings::window::<HelpWindow>().is_none());
}

#[test]
fn the_button_and_f1_open_help_in_the_apps_language() {
    let bed = bed(true);
    for (language, first) in [
        (Language::Arabic, "ابدأ من هنا"),
        (Language::English, "Start here"),
    ] {
        settings::change(Choices {
            language: Some(language),
            ..Choices::default()
        });
        let help = button(&bed.ui, &bed.ui.global::<KitText>().get_help()).expect("the button");
        assert!(help.absolute_position().y < 40., "in the title bar");
        click(&bed.ui, &help);
        let open = window();
        assert!(open.window().is_visible());
        assert_eq!(title(&open), first);
        assert_eq!(
            open.global::<Tokens>().get_rtl(),
            language == Language::Arabic
        );
        key(&open, Key::Escape);
        assert!(!open.window().is_visible(), "Esc closes help");
        key(&bed.ui, Key::F1);
        assert!(open.window().is_visible(), "F1 opens it again");
        key(&open, Key::Escape);
    }
}

const HELD: [Key; 4] = [Key::Control, Key::Shift, Key::Alt, Key::Meta];

/// The text field of the open command field.
fn command_input<T: ComponentHandle>(ui: &T, label: &str) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(ui, label)
        .find(|e| e.accessible_role() == Some(AccessibleRole::TextInput))
}

#[test]
fn f1_with_another_key_held_is_not_help() {
    let bed = bed(true);
    let label = bed.ui.global::<KitText>().get_type_command();
    for palette in [false, true] {
        if palette {
            with(&bed.ui, Key::Control, "k");
            assert!(command_input(&bed.ui, &label).is_some());
        }
        for held in HELD {
            let name = format!("{held:?}");
            with(&bed.ui, held, Key::F1);
            assert!(settings::window::<HelpWindow>().is_none(), "{name}");
        }
    }
    // F1 alone opens help from the command field, which closes.
    key(&bed.ui, Key::F1);
    assert!(window().window().is_visible());
    assert!(command_input(&bed.ui, &label).is_none());
}

#[test]
fn the_title_bar_and_the_command_field_take_the_keys_without_chrome_keys() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = BareBar::new().unwrap();
    let log = Rc::new(RefCell::new(Vec::new()));
    let note = |what: &'static str| {
        let log = log.clone();
        move || log.borrow_mut().push(what)
    };
    ui.on_app_key(note("app"));
    ui.global::<MaktabSettings>().on_open(note("settings"));
    let help = note("help");
    ui.global::<MaktabHelp>().on_open(move |_| help());
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    // The first control of the bar.
    key(&ui, Key::Tab);
    // Without the shared windows the bar takes nothing.
    key(&ui, Key::F1);
    with(&ui, Key::Control, ",");
    assert_eq!(log.take(), ["app"]);
    ui.global::<MaktabSettings>().set_ready(true);
    ui.global::<MaktabHelp>().set_ready(true);
    key(&ui, Key::F1);
    for comma in [",", "،", "و"] {
        with(&ui, Key::Control, comma);
    }
    assert_eq!(log.take(), ["help", "settings", "settings", "settings"]);
    for held in HELD {
        with(&ui, held, Key::F1);
        assert_eq!(log.take(), ["app"], "the app's own key");
    }
    // The same in the open command field, which closes.
    let label = ui.global::<KitText>().get_type_command();
    for (held, text, opened) in [
        (None, SharedString::from(Key::F1), "help"),
        (Some(Key::Control), ",".into(), "settings"),
    ] {
        ui.invoke_open_palette();
        assert!(command_input(&ui, &label).is_some());
        for held in HELD {
            with(&ui, held, Key::F1);
        }
        assert!(log.borrow().is_empty());
        match held {
            Some(held) => with(&ui, held, text),
            None => key(&ui, text),
        }
        assert_eq!(log.take(), [opened]);
        assert!(command_input(&ui, &label).is_none(), "it closed");
    }
}

#[test]
fn the_command_field_finds_settings_help_and_recent_files() {
    let bed = bed(true);
    let dir = tempfile::tempdir().unwrap();
    maktab_kit::recent::stand_in_temporary(dir.path().join("temporary"));
    let path = dir.path().join("Budget.docx");
    std::fs::write(&path, "x").unwrap();
    let files = Rc::new(RefCell::new(Vec::new()));
    let sink = files.clone();
    let recent = maktab_kit::install_recent_files!(
        &bed.ui,
        maktab_kit_gallery,
        Some(dir.path().join("Data")),
        move |_: &Gallery, path: std::path::PathBuf| sink.borrow_mut().push(path)
    );
    recent.opened(&path);
    // Each says where it is: two files may have one name.
    let rows = bed.ui.global::<maktab_kit_gallery::RecentFiles>();
    rows.invoke_refresh();
    let found = rows.invoke_commands(Default::default(), "budget".into(), 0);
    let row = slint::Model::row_data(&found, 0).unwrap();
    let line = recent.rows()[0].line();
    assert!(
        line.contains("Budget.docx") && line.contains(" · "),
        "{line}"
    );
    assert_eq!(row.en, format!("Open {line}"));
    assert_eq!(row.ar, format!("فتح {line}"));
    let find = |text: &str| {
        with(&bed.ui, Key::Control, "k");
        for c in text.chars() {
            key(&bed.ui, c);
        }
        key(&bed.ui, Key::Return);
        wait(20);
    };
    find("help");
    let help = window();
    assert!(help.window().is_visible());
    key(&help, Key::Escape);
    find("budget");
    for _ in 0..100 {
        if !files.borrow().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
        wait(60);
    }
    assert_eq!(*files.borrow(), [path]);
    find("settings");
    let settings = settings::window::<maktab_kit_gallery::GallerySettings>();
    assert!(settings.expect("settings are open").window().is_visible());
}

#[test]
fn an_open_page_follows_language_and_theme() {
    let bed = bed(true);
    bed.ui.global::<MaktabHelp>().invoke_open("find".into());
    let open = window();
    assert_eq!(title(&open), "Find and replace");
    settings::change(Choices {
        language: Some(Language::Arabic),
        theme: Some(Theme::Light),
        ..Choices::default()
    });
    assert_eq!(title(&open), "البحث والاستبدال", "the same page");
    assert!(!open.global::<Tokens>().get_dark());
}

#[test]
fn without_the_shared_settings_help_takes_the_look_of_the_app() {
    let bed = bed(false);
    let tokens = bed.ui.global::<Tokens>();
    for rtl in [true, false] {
        tokens.set_rtl(rtl);
        tokens.set_dark(rtl);
        bed.ui.global::<MaktabHelp>().invoke_open("".into());
        let open = window();
        assert_eq!(open.global::<Tokens>().get_rtl(), rtl);
        assert_eq!(open.global::<Tokens>().get_dark(), rtl);
        assert_eq!(title(&open) == "Start here", !rtl);
    }
}

#[test]
fn links_and_contents_move_and_back_and_forward_return() {
    let bed = bed(true);
    bed.ui.global::<MaktabHelp>().invoke_open("start".into());
    let open = window();
    let help = open.global::<MaktabHelp>();
    let text = open.global::<KitText>();
    assert!(!help.get_can_go_back() && !help.get_can_go_forward());
    // A link in the text, as a screen reader presses it. Its heading is
    // scrolled to.
    button(&open, "Find and replace")
        .and_then(|_| {
            ElementHandle::find_by_accessible_label(&open, "Find and replace")
                .filter(|e| e.accessible_role() == Some(AccessibleRole::Button))
                .find(|e| e.accessible_checkable() != Some(true))
        })
        .expect("the link")
        .invoke_accessible_default_action();
    drawn(&open);
    assert_eq!(title(&open), "Find and replace");
    assert!(help.get_scroll() < 0., "down at the heading");
    let there = help.get_scroll();
    click(&open, &button(&open, &text.get_back()).unwrap());
    assert_eq!(
        (title(&open).as_str(), help.get_scroll()),
        ("Start here", 0.)
    );
    assert!(help.get_can_go_forward());
    with(&open, Key::Alt, Key::RightArrow);
    wait(50);
    assert_eq!(title(&open), "Find and replace");
    assert_eq!(help.get_scroll(), there, "where it was");
    // The contents.
    let first = ElementHandle::find_by_accessible_label(&open, "Start here")
        .find(|e| e.accessible_checkable() == Some(true))
        .expect("the page in the contents");
    click(&open, &first);
    assert_eq!(title(&open), "Start here");
    // The brackets go back and forward, also on an Arabic keyboard, where the
    // same keys type letters. Shift with the F types "[" there and is not one.
    for (back, forward) in [("[", "]"), ("ج", "د")] {
        with(&open, Key::Control, back);
        assert_eq!(title(&open), "Find and replace", "Ctrl+{back}");
        with(&open, Key::Control, forward);
        assert_eq!(title(&open), "Start here", "Ctrl+{forward}");
    }
    let shift = SharedString::from(Key::Shift);
    let window = open.window();
    window.dispatch_event(WindowEvent::KeyPressed {
        text: shift.clone(),
    });
    with(&open, Key::Control, "[");
    window.dispatch_event(WindowEvent::KeyReleased { text: shift });
    assert_eq!(title(&open), "Start here", "Ctrl+Shift+F in Arabic");
}

#[test]
fn search_finds_arabic_without_marks_and_enter_opens_it() {
    let bed = bed(true);
    settings::change(Choices {
        language: Some(Language::Arabic),
        ..Choices::default()
    });
    bed.ui.global::<MaktabHelp>().invoke_open("start".into());
    let open = window();
    let help = open.global::<MaktabHelp>();
    with(&open, Key::Control, "f");
    for c in "مستند".chars() {
        key(&open, SharedString::from(c.to_string()));
    }
    assert_eq!(help.get_query(), "مستند");
    assert_eq!(help.get_hits().row_count(), 1);
    key(&open, Key::Return);
    wait(50);
    assert_eq!(title(&open), "البحث والاستبدال");
    // Esc first leaves the search, then closes the window.
    key(&open, Key::Escape);
    assert_eq!(help.get_query(), "");
    assert!(open.window().is_visible());
    key(&open, Key::Escape);
    assert!(!open.window().is_visible());
}

/// The rules themselves are tested in the kit (`maktab_kit::caret`). An app
/// that has Settings or help has them in its fields without a line of its own.
#[test]
fn the_arrows_home_and_end_follow_arabic_text_in_every_window() {
    let bed = bed(true);
    settings::change(Choices {
        language: Some(Language::Arabic),
        ..Choices::default()
    });
    fn write<T: ComponentHandle>(ui: &T) {
        let letter = |c: char| key(ui, SharedString::from(c.to_string()));
        "بحر".chars().for_each(letter);
        key(ui, Key::Home);
        letter('م');
        // Over one letter, to the left.
        key(ui, Key::LeftArrow);
        letter('و');
        key(ui, Key::End);
        letter('ة');
        // The last two, and back over the first one of them.
        with(ui, Key::Shift, Key::RightArrow);
        with(ui, Key::Shift, Key::RightArrow);
        with(ui, Key::Shift, Key::LeftArrow);
        letter('ن');
    }
    let written = "مبوحرن";

    // The kit's field in the app's own window: the name of the document.
    let ui = &bed.ui;
    let label = {
        let texts = ui.global::<KitText>();
        format!("{}: {}", texts.get_document_title(), ui.get_document())
    };
    let title = ElementHandle::find_by_accessible_label(ui, &label)
        .next()
        .expect("the name of the document");
    click(ui, &title);
    write(ui);
    key(ui, Key::Return);
    assert_eq!(ui.get_document(), written);

    // And in a window of the kit, where the field has keys of its own.
    ui.global::<MaktabHelp>().invoke_open("start".into());
    let open = window();
    with(&open, Key::Control, "f");
    write(&open);
    let help = open.global::<MaktabHelp>();
    assert_eq!(help.get_query(), written);
    // Ctrl and Backspace delete to where Ctrl and the arrow stop.
    if cfg!(not(target_os = "macos")) {
        for c in " بر.".chars() {
            key(&open, SharedString::from(c.to_string()));
        }
        with(&open, Key::Control, Key::Backspace);
        assert_eq!(help.get_query(), format!("{written} بر"));
        with(&open, Key::Control, Key::Backspace);
        assert_eq!(help.get_query(), format!("{written} "));
        // Slint takes back what was deleted in a row together.
        with(&open, Key::Control, "z");
        assert_eq!(help.get_query(), format!("{written} بر."));
        key(&open, Key::Home);
        with(&open, Key::Control, Key::Delete);
        assert_eq!(help.get_query(), "بر.");
    }
}

/// The dots of a password run from left to right, so an arrow steps as in an
/// English word.
#[test]
fn a_password_has_none_of_the_rules() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = PasswordPreview::new().unwrap();
    maktab_kit::install_caret! { ui: ui, types: maktab_kit_gallery }
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    for c in "بحر".chars() {
        key(&ui, SharedString::from(c.to_string()));
    }
    key(&ui, Key::LeftArrow);
    key(&ui, "م");
    assert_eq!(ui.get_typed(), "بحمر");
}

#[test]
fn open_online_asks_in_the_window_help_was_opened_from() {
    let first = bed(true);
    let second = another(true);
    let online = |from: &Bed| {
        key(&from.ui, Key::F1);
        window().global::<MaktabHelp>().invoke_online();
        (first.opened.take().len(), second.opened.take().len())
    };
    assert_eq!(online(&first), (1, 0));
    assert_eq!(online(&second), (0, 1));
    assert_eq!(online(&first), (1, 0));

    // Help stays open when that window closes. The other one asks then.
    first.ui.hide().unwrap();
    window().global::<MaktabHelp>().invoke_online();
    assert_eq!(
        (first.opened.take().len(), second.opened.take().len()),
        (0, 1)
    );
}

#[test]
fn open_online_only_asks_the_app() {
    let bed = bed(true);
    bed.ui.global::<MaktabHelp>().invoke_open("find".into());
    let open = window();
    let label = open.global::<KitText>().get_open_online();
    click(&open, &button(&open, &label).unwrap());
    assert_eq!(
        *bed.opened.borrow(),
        ["https://maktab.hamzalabs.dev/guide/find"]
    );
}

#[test]
fn help_closes_with_the_last_window_of_the_app() {
    let bed = bed(true);
    bed.ui.global::<MaktabHelp>().invoke_open("".into());
    let open = window();
    bed.ui.hide().unwrap();
    wait(1100);
    assert!(!open.window().is_visible());
}

#[test]
fn every_part_of_the_sample_is_ready_to_draw() {
    i_slint_backend_testing::init_no_event_loop();
    for rtl in [true, false] {
        let mut reader = Reader::new(&GUIDE, rtl, true).with_mac_keys(true);
        let mut kinds = Vec::new();
        for page in 0..2 {
            assert!(reader.go_to_page(page, 0.).is_some());
            for part in reader.parts() {
                match part.kind {
                    Kind::Picture => {
                        assert_eq!((part.width, part.height), (560., 280.), "half its pixels");
                    }
                    Kind::Table => assert!(part.rows.iter().all(|row| row.cells.len() == 3)),
                    _ => assert!(!part.plain.is_empty()),
                }
                assert!(!part.plain.contains("Ctrl"), "Mac keys: {}", part.plain);
                kinds.push(part.kind as i32);
            }
        }
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(kinds, [0, 1, 2, 3, 4, 5], "the sample shows every kind");
        assert_eq!(reader.go("nowhere", 0.), None);
    }
}
