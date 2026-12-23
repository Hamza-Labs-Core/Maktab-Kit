// SPDX-License-Identifier: MPL-2.0
//! Language and theme: the user's one choice for every Maktab app. Maktab
//! Setup reads it, keeps what is picked in its title bar there, and follows
//! what an app changes while the window is open.
use crate::{SuiteSetup, UiSnapshot, render_snapshot};
use maktab_kit::settings;
use maktab_kit::shared::{Choices, Language, Store, Theme, Values, system};
use maktab_kit::update::status::Lang;
use slint::ComponentHandle;
use std::sync::{Arc, Mutex};

fn chosen() -> Values {
    let choices = Store::user().and_then(|store| store.read().ok());
    choices.unwrap_or_default().values()
}

/// The language before there is a window. Only reads.
pub fn language() -> Lang {
    Lang::from_rtl(match chosen().language {
        Language::System => system::arabic(),
        language => language == Language::Arabic,
    })
}

/// The theme of a window that only shows a notice. Only reads.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn dark() -> bool {
    match chosen().theme {
        Theme::System => system::dark(),
        theme => theme == Theme::Dark,
    }
}

/// Connect the window to the shared settings, which have been started.
/// `asked` is `--lang`: for this run, never kept.
pub fn connect(ui: &SuiteSetup, snapshot: &Arc<Mutex<UiSnapshot>>, asked: Option<Lang>) {
    if let Some(lang) = asked {
        settings::for_this_run(Choices {
            language: Some(if lang.is_rtl() {
                Language::Arabic
            } else {
                Language::English
            }),
            ..Choices::default()
        });
    }
    ui.on_toggle_theme(|| {
        settings::toggle_theme();
    });
    ui.on_toggle_lang(|| {
        settings::toggle_language();
    });
    let weak = ui.as_weak();
    let snapshot = snapshot.clone();
    settings::follow(move |look| {
        let Some(ui) = weak.upgrade() else {
            return false;
        };
        ui.set_dark(look.dark);
        if ui.get_rtl() != look.rtl {
            ui.set_rtl(look.rtl);
            // Locks only the snapshot, never the engine, so every row changes
            // its language in the middle of an install too.
            let snap = snapshot.lock().unwrap().clone();
            render_snapshot(&ui, &snap, Lang::from_rtl(look.rtl));
        }
        true
    });
}
