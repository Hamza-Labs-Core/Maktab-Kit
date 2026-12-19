// SPDX-License-Identifier: MPL-2.0
//! The Bareed-model parts in `BareedModel`: the menu under the keyboard, and
//! the words of the window buttons, which follow `BareedTheme` and not
//! `Tokens`.
use i_slint_backend_testing::ElementHandle;
use maktab_kit_gallery::{BareedModel, BareedTheme, Tokens};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, SharedString};

fn model() -> BareedModel {
    i_slint_backend_testing::init_no_event_loop();
    let ui = BareedModel::new().unwrap();
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1180., 740.));
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui
}

fn key(ui: &BareedModel, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

/// Whether anything on screen has this accessible name.
fn labelled(ui: &BareedModel, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(ui, label)
        .next()
        .is_some()
}

/// Open the menu and make its rows, which takes the keyboard.
fn open(ui: &BareedModel) {
    ui.set_menu_current(-1);
    ui.set_menu_open(true);
    assert!(labelled(ui, "Print"), "the menu's first row is made");
    assert!(labelled(ui, "Delete"), "the menu's second row is made");
}

#[test]
fn the_menu_follows_the_keyboard() {
    let ui = model();
    ui.global::<BareedTheme>().set_rtl(false);
    open(&ui);
    assert_eq!(ui.get_menu_current(), -1, "no row is picked at first");

    // The arrows go round.
    key(&ui, Key::DownArrow);
    assert_eq!(ui.get_menu_current(), 0);
    key(&ui, Key::DownArrow);
    assert_eq!(ui.get_menu_current(), 1);
    key(&ui, Key::DownArrow);
    assert_eq!(
        ui.get_menu_current(),
        0,
        "down from the last row is the first"
    );
    key(&ui, Key::UpArrow);
    assert_eq!(
        ui.get_menu_current(),
        1,
        "up from the first row is the last"
    );
    key(&ui, Key::Home);
    assert_eq!(ui.get_menu_current(), 0);
    key(&ui, Key::End);
    assert_eq!(ui.get_menu_current(), 1);

    // Return takes the row and the menu goes.
    key(&ui, Key::Return);
    assert_eq!(ui.get_activated(), 1);
    assert!(!ui.get_menu_open());
    assert!(!labelled(&ui, "Print"), "the rows went with the menu");

    // Space takes a row too.
    open(&ui);
    key(&ui, Key::Home);
    key(&ui, " ");
    assert_eq!(ui.get_activated(), 0);
    assert!(!ui.get_menu_open());

    // Tab walks the rows and leaves after the last.
    open(&ui);
    key(&ui, Key::Tab);
    assert_eq!(ui.get_menu_current(), 0);
    key(&ui, Key::Tab);
    assert_eq!(ui.get_menu_current(), 1);
    assert!(ui.get_menu_open());
    key(&ui, Key::Tab);
    assert!(!ui.get_menu_open(), "Tab past the last row closes the menu");

    // Esc closes it and takes nothing.
    ui.set_activated(-1);
    open(&ui);
    key(&ui, Key::DownArrow);
    key(&ui, Key::Escape);
    assert!(!ui.get_menu_open());
    assert_eq!(ui.get_activated(), -1);
}

#[test]
fn the_window_buttons_are_named_in_the_language_of_the_bareed_theme() {
    let ui = model();
    // The two themes point opposite ways: the words follow BareedTheme.
    ui.global::<Tokens>().set_rtl(true);
    ui.global::<BareedTheme>().set_rtl(false);
    for name in ["Minimize", "Maximize or restore", "Close"] {
        assert!(labelled(&ui, name), "a button named {name:?}");
    }
    ui.global::<Tokens>().set_rtl(false);
    ui.global::<BareedTheme>().set_rtl(true);
    for name in ["تصغير", "تكبير أو استعادة", "إغلاق"] {
        assert!(labelled(&ui, name), "a button named {name:?}");
    }
    assert!(!labelled(&ui, "Close"));
}
