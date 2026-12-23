// SPDX-License-Identifier: MPL-2.0
//! The shared Settings in the gallery, adopted as an app adopts it: the gear
//! in place of the two buttons, the window, and choices that apply at once
//! and are kept for every Maktab app.
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit::settings;
use maktab_kit::shared::{Choices, DarkPage, Language, Store, Theme};
use maktab_kit_gallery::{Gallery, GallerySettings, PageView, Tokens, adopt_settings, wire};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, SharedString};
use std::time::Duration;

const ENGLISH_DARK: Choices = Choices {
    language: Some(Language::English),
    theme: Some(Theme::Dark),
    dark_page: None,
    dark_pages: None,
};

fn gallery() -> Gallery {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Gallery::new().unwrap();
    wire(&ui);
    ui.on_launch(|_| {});
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1440., 900.));
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui
}

/// The gallery with Settings, kept in `store`.
fn adopted(store: Option<Store>) -> Gallery {
    let ui = gallery();
    settings::start_in(store, ENGLISH_DARK);
    adopt_settings(&ui);
    ui
}

fn window() -> GallerySettings {
    let window = settings::window::<GallerySettings>().expect("Settings is open");
    window.window().set_size(LogicalSize::new(580., 640.));
    window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    window
}

fn find<T: ComponentHandle>(ui: &T, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(ui, label).find(|e| e.accessible_role() == Some(role))
}

/// In the title bar, not the gallery's own sample buttons.
fn in_title_bar(ui: &Gallery, label: &str) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(ui, label).find(|e| {
        e.accessible_role() == Some(AccessibleRole::Button) && e.absolute_position().y < 40.
    })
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

fn key<T: ComponentHandle>(ui: &T, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn ctrl_comma(ui: &Gallery, comma: &str) {
    let control = SharedString::from(Key::Control);
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: control.clone(),
    });
    key(ui, comma);
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: control });
}

#[test]
fn an_app_without_settings_keeps_its_theme_and_language_buttons() {
    let ui = gallery();
    for rtl in [true, false] {
        ui.global::<Tokens>().set_rtl(rtl);
        let t = ui.global::<maktab_kit_gallery::KitText>();
        assert!(in_title_bar(&ui, &t.get_theme_hint()).is_some());
        assert!(in_title_bar(&ui, &t.get_language_hint()).is_some());
        assert!(in_title_bar(&ui, &t.get_settings()).is_none());
    }
    // Ctrl+, stays the app's.
    ctrl_comma(&ui, ",");
    assert!(settings::window::<GallerySettings>().is_none());
}

#[test]
fn the_gear_replaces_both_buttons_and_opens_the_window() {
    let ui = adopted(None);
    let t = ui.global::<maktab_kit_gallery::KitText>();
    for rtl in [true, false] {
        settings::change(Choices {
            language: Some(if rtl {
                Language::Arabic
            } else {
                Language::English
            }),
            ..Choices::default()
        });
        assert!(in_title_bar(&ui, &t.get_theme_hint()).is_none());
        assert!(in_title_bar(&ui, &t.get_language_hint()).is_none());
        let gear = in_title_bar(&ui, &t.get_settings()).expect("the gear");
        click(&ui, &gear);
        let window = window();
        assert!(window.window().is_visible());
        // Every language in its own name, whatever the language now.
        for name in ["العربية", "English"] {
            assert!(find(&window, name, AccessibleRole::RadioButton).is_some());
        }
        key(&window, Key::Escape);
        assert!(!window.window().is_visible(), "Esc closes Settings");
    }
}

#[test]
fn settings_has_the_readable_colours_of_a_document_window() {
    for document in [false, true] {
        // A thread has one Settings window, so each round has its own.
        std::thread::spawn(move || {
            let ui = adopted(None);
            ui.global::<Tokens>().set_document_chrome(document);
            ctrl_comma(&ui, ",");
            assert_eq!(window().global::<Tokens>().get_document_chrome(), document);
        })
        .join()
        .unwrap();
    }
}

#[test]
fn ctrl_comma_opens_settings_in_both_keyboard_layouts() {
    let ui = adopted(None);
    for comma in [",", "و"] {
        ctrl_comma(&ui, comma);
        let window = window();
        assert!(window.window().is_visible(), "Ctrl+{comma}");
        window.hide().unwrap();
    }
}

#[test]
fn the_command_field_finds_settings() {
    let ui = adopted(None);
    let state = ui.global::<maktab_kit_gallery::MaktabSettings>();
    for query in ["sett", "الإعد", ""] {
        let rows = state.invoke_commands(Default::default(), query.into());
        assert_eq!(slint::Model::row_count(&rows), 1, "{query:?}");
    }
    let rows = state.invoke_commands(Default::default(), "zoom".into());
    assert_eq!(slint::Model::row_count(&rows), 0);
    ui.invoke_open_palette();
    key(&ui, "settings");
    key(&ui, Key::Return);
    assert!(window().window().is_visible());
}

#[test]
fn a_choice_applies_at_once_in_every_window_and_is_kept_for_all_apps() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path());
    let ui = adopted(Some(store.clone()));
    assert_eq!(store.read().unwrap(), ENGLISH_DARK, "handed over at start");
    ui.global::<maktab_kit_gallery::MaktabSettings>()
        .invoke_open();
    let window = window();

    let arabic = find(&window, "العربية", AccessibleRole::RadioButton).unwrap();
    click(&window, &arabic);
    assert!(ui.global::<Tokens>().get_rtl() && window.global::<Tokens>().get_rtl());
    assert_eq!(arabic.accessible_checked(), Some(true));

    let light = find(&window, "فاتح", AccessibleRole::RadioButton).unwrap();
    light.invoke_accessible_default_action();
    assert!(!ui.global::<Tokens>().get_dark() && !window.global::<Tokens>().get_dark());

    find(&window, "أزرق رمادي", AccessibleRole::RadioButton)
        .unwrap()
        .invoke_accessible_default_action();
    assert_eq!(ui.global::<PageView>().get_choice(), 2);
    assert_eq!(ui.get_followed_page(), 2, "the app is told");

    find(&window, "الصفحات الداكنة", AccessibleRole::Switch)
        .unwrap()
        .invoke_accessible_default_action();
    assert_eq!(ui.global::<PageView>().get_choice(), -2);

    assert_eq!(
        store.read().unwrap(),
        Choices {
            language: Some(Language::Arabic),
            theme: Some(Theme::Light),
            dark_page: Some(DarkPage::Slate),
            dark_pages: Some(false),
        }
    );
}

#[test]
fn the_keyboard_moves_the_choice_in_the_reading_direction() {
    let ui = adopted(None);
    ui.global::<maktab_kit_gallery::MaktabSettings>()
        .invoke_open();
    let window = window();
    // Tab: close, then the language. English is last; right goes round to
    // "Same as system", left comes back.
    key(&window, Key::Tab);
    key(&window, Key::Tab);
    key(&window, Key::LeftArrow);
    assert_eq!(settings::look().unwrap().language, Language::Arabic);
    // Now right to left: the same key goes the other way, to English.
    key(&window, Key::LeftArrow);
    assert_eq!(settings::look().unwrap().language, Language::English);
    // One more Tab: the theme, as the group is one stop.
    key(&window, Key::Tab);
    key(&window, Key::LeftArrow);
    assert_eq!(settings::look().unwrap().theme, Theme::Light);
}

#[test]
fn a_change_by_another_app_is_followed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path());
    let ui = adopted(Some(store.clone()));
    store
        .change(&Choices {
            language: Some(Language::Arabic),
            theme: Some(Theme::Light),
            ..Choices::default()
        })
        .unwrap();
    // The watch asks for this through the event loop, which tests lack.
    settings::refresh();
    assert!(ui.global::<Tokens>().get_rtl() && !ui.global::<Tokens>().get_dark());
    // A damaged or missing file changes nothing.
    std::fs::remove_dir_all(dir.path()).unwrap();
    settings::refresh();
    assert!(ui.global::<Tokens>().get_rtl() && !ui.global::<Tokens>().get_dark());
}

#[test]
fn a_choice_that_cannot_be_kept_still_applies_here_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    // A file where the folder should be.
    let blocked = dir.path().join("blocked");
    std::fs::write(&blocked, "").unwrap();
    let ui = adopted(Some(Store::at(blocked)));
    assert!(!ui.global::<Tokens>().get_rtl(), "it starts all the same");
    ui.global::<maktab_kit_gallery::MaktabSettings>()
        .invoke_open();
    let window = window();
    let t = window.global::<maktab_kit_gallery::KitText>();
    let told = |window: &GallerySettings| {
        find(window, &t.get_settings_not_saved(), AccessibleRole::Image).is_some()
    };
    assert!(!told(&window));
    find(&window, "Light", AccessibleRole::RadioButton)
        .unwrap()
        .invoke_accessible_default_action();
    assert!(!ui.global::<Tokens>().get_dark());
    assert!(told(&window));
}

#[test]
fn a_command_line_choice_is_for_this_run_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path());
    let ui = adopted(Some(store.clone()));
    settings::for_this_run(Choices {
        language: Some(Language::Arabic),
        ..Choices::default()
    });
    assert!(ui.global::<Tokens>().get_rtl());
    settings::toggle_theme();
    assert!(ui.global::<Tokens>().get_rtl(), "another choice leaves it");
    assert_eq!(store.read().unwrap().language, Some(Language::English));
    settings::toggle_language();
    assert!(!ui.global::<Tokens>().get_rtl(), "the user's choice wins");
}

#[test]
fn settings_closes_with_the_last_window_of_the_app() {
    let ui = adopted(None);
    ui.global::<maktab_kit_gallery::MaktabSettings>()
        .invoke_open();
    let window = window();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(2));
    assert!(window.window().is_visible());
    ui.hide().unwrap();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(2));
    assert!(!window.window().is_visible());
}
