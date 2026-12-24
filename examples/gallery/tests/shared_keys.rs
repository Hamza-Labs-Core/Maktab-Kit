// SPDX-License-Identifier: MPL-2.0
//! F1 and Ctrl+, in everything of the kit that opens over a window and has the
//! keyboard to itself. A menu closes; a question stays until it is answered.
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit_gallery::{
    AppKeysPreview, BareBar, FileMenuPreview, KitText, MaktabHelp, MaktabSettings, PageSample,
    PageView, RecentFiles, SaveDialogPreview, SaveQuestion, Tokens, UnsavedPreview,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Global, LogicalPosition, ModelRc, SharedString};
use std::cell::RefCell;
use std::rc::Rc;

fn key<T: ComponentHandle>(ui: &T, held: Option<Key>, text: impl Into<SharedString>) {
    let window = ui.window();
    let held = held.map(SharedString::from);
    if let Some(text) = held.clone() {
        window.dispatch_event(WindowEvent::KeyPressed { text });
    }
    let text = text.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
    if let Some(text) = held {
        window.dispatch_event(WindowEvent::KeyReleased { text });
    }
}

fn shown<T: ComponentHandle>(ui: &T, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(ui, label)
        .next()
        .is_some()
}

/// `open` shows one thing over the window, and `label` is on it while it is
/// there. A menu closes on Escape too.
fn takes_the_keys<T: ComponentHandle>(
    ui: &T,
    name: &str,
    label: &str,
    question: bool,
    open: impl Fn(&T),
) where
    for<'a> MaktabHelp<'a>: Global<'a, T>,
    for<'a> MaktabSettings<'a>: Global<'a, T>,
{
    let log = Rc::new(RefCell::new(Vec::new()));
    let (help, settings) = (ui.global::<MaktabHelp>(), ui.global::<MaktabSettings>());
    let sink = log.clone();
    help.on_open(move |_| sink.borrow_mut().push("help"));
    let sink = log.clone();
    settings.on_open(move || sink.borrow_mut().push("settings"));
    let keys = [
        (None, SharedString::from(Key::F1), "help"),
        (Some(Key::Control), ",".into(), "settings"),
        (Some(Key::Control), "،".into(), "settings"),
        (Some(Key::Control), "و".into(), "settings"),
    ];

    // An app without the shared windows: nothing happens.
    help.set_ready(false);
    settings.set_ready(false);
    open(ui);
    assert!(shown(ui, label), "{name} did not open");
    for (held, text, _) in keys.clone() {
        key(ui, held, text);
    }
    assert!(log.borrow().is_empty(), "{name}");
    assert!(shown(ui, label), "{name} closed");

    help.set_ready(true);
    settings.set_ready(true);
    for held in [Key::Control, Key::Shift, Key::Alt, Key::Meta] {
        key(ui, Some(held), Key::F1);
        assert!(log.borrow().is_empty(), "{name}, F1 with {held:?}");
        assert!(shown(ui, label), "{name} closed on F1 with {held:?}");
    }
    for (held, text, window) in keys {
        if !shown(ui, label) {
            open(ui);
        }
        key(ui, held, text);
        assert_eq!(log.take(), [window], "{name}");
        assert_eq!(shown(ui, label), question, "{name} after {window}");
    }
    if !question {
        open(ui);
        assert!(shown(ui, label), "{name} did not open again");
        key(ui, None, Key::Escape);
        assert!(!shown(ui, label), "{name} after Escape");
        assert!(log.borrow().is_empty(), "{name} after Escape");
    }
}

#[test]
fn clicks_on_an_empty_place_leave_the_keys_to_the_app() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppKeysPreview::new().unwrap();
    let log = Rc::new(RefCell::new(Vec::new()));
    let sink = log.clone();
    ui.on_app_key(move || sink.borrow_mut().push("app"));
    let sink = log.clone();
    ui.on_open_palette(move || sink.borrow_mut().push("palette"));
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    let position = LogicalPosition::new(150., 100.);
    let button = PointerEventButton::Left;
    // The focus could go to and fro, so once is not enough.
    for click in 0..4 {
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            ui.window().dispatch_event(event);
        }
        key(&ui, Some(Key::Control), "s");
        key(&ui, Some(Key::Control), "k");
        assert_eq!(log.take(), ["app", "palette"], "click {click}");
    }
}

#[test]
fn every_menu_and_question_lets_help_and_settings_open() {
    i_slint_backend_testing::init_no_event_loop();

    let bar = BareBar::new().unwrap();
    bar.global::<Tokens>().set_rtl(false);
    bar.global::<Tokens>().set_dark(true);
    bar.global::<PageView>()
        .set_samples(ModelRc::from([PageSample {
            name: "Ink".into(),
            arabic: "حبر".into(),
            ..PageSample::default()
        }]));
    bar.show().unwrap();
    bar.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    let text = bar.global::<KitText>();
    takes_the_keys(
        &bar,
        "the command field",
        &text.get_type_command(),
        false,
        |ui| ui.invoke_open_palette(),
    );
    takes_the_keys(
        &bar,
        "the app switcher",
        &text.get_switcher_title(),
        false,
        |ui| ui.invoke_open_switcher(),
    );
    takes_the_keys(&bar, "the page menu", "White", false, |ui| {
        ElementHandle::find_by_accessible_label(ui, "Page view")
            .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
            .expect("the button of the page menu")
            .invoke_accessible_default_action();
    });

    let files = FileMenuPreview::new().unwrap();
    files.global::<Tokens>().set_rtl(false);
    files.show().unwrap();
    files
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    takes_the_keys(&files, "the File menu", "New document", false, |ui| {
        ui.invoke_open_menu()
    });
    let label = files.global::<KitText>().get_remove_from_list();
    takes_the_keys(&files, "the missing file", &label, true, |ui| {
        ui.global::<RecentFiles>().set_missing("a.docx".into())
    });

    for question in [
        SaveQuestion::Copy,
        SaveQuestion::Replace,
        SaveQuestion::Recovered,
    ] {
        let save = SaveDialogPreview::new().unwrap();
        save.set_question(question);
        save.set_text("A question".into());
        save.show().unwrap();
        save.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        takes_the_keys(&save, "the save question", "A question", true, |ui| {
            ui.invoke_open()
        });
    }

    let unsaved = UnsavedPreview::new().unwrap();
    unsaved.global::<Tokens>().set_rtl(false);
    unsaved.show().unwrap();
    unsaved
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    takes_the_keys(
        &unsaved,
        "the question about unsaved changes",
        "Discard changes",
        true,
        |ui| ui.set_asking(true),
    );
}
