// SPDX-License-Identifier: MPL-2.0
//! The window uses the language and theme of all Maktab apps.
use super::*;
use crate::look;
use maktab_kit::settings;
use maktab_kit::shared::{Choices, Language, Store, Theme};

fn window(store: &Store, asked: Option<Lang>) -> SuiteSetup {
    let (ui, _) = new_test_suite_ui(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    let entries = official_catalog()
        .into_iter()
        .map(|app| AppEntry::new(app, true))
        .collect();
    let snapshot = Arc::new(Mutex::new(UiSnapshot::new(entries)));
    settings::start_in(Some(store.clone()), Choices::default());
    look::connect(&ui, &snapshot, asked);
    let lang = Lang::from_rtl(ui.get_rtl());
    render_snapshot(&ui, &snapshot.lock().unwrap(), lang);
    ui
}

fn chosen(language: Language, theme: Theme) -> Choices {
    Choices {
        language: Some(language),
        theme: Some(theme),
        ..Choices::default()
    }
}

fn badge(ui: &SuiteSetup) -> String {
    ui.get_apps().row_data(0).unwrap().badge_text.to_string()
}

#[test]
fn the_window_starts_as_chosen_keeps_a_choice_and_follows_the_apps() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path());
    store
        .change(&chosen(Language::Arabic, Theme::Dark))
        .unwrap();
    let ui = window(&store, None);
    assert!(ui.get_rtl() && ui.get_dark());
    let arabic = badge(&ui);

    ui.invoke_toggle_theme();
    ui.invoke_toggle_lang();
    assert!(!ui.get_rtl() && !ui.get_dark());
    assert_ne!(badge(&ui), arabic, "the rows change their language too");
    assert_eq!(
        store.read().unwrap(),
        chosen(Language::English, Theme::Light)
    );

    // Another app changes it while this window is open.
    store
        .change(&chosen(Language::Arabic, Theme::Dark))
        .unwrap();
    settings::refresh();
    assert!(ui.get_rtl() && ui.get_dark());
    assert_eq!(badge(&ui), arabic);
}

#[test]
fn a_language_from_the_command_line_is_for_this_run_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path());
    let kept = chosen(Language::Arabic, Theme::Dark);
    store.change(&kept).unwrap();
    let ui = window(&store, Some(Lang::En));
    assert!(!ui.get_rtl() && ui.get_dark());
    assert_eq!(store.read().unwrap(), kept);
}
