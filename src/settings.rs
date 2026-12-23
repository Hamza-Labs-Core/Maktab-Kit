// SPDX-License-Identifier: MPL-2.0
//! The app's side of the shared Settings window: language, theme and dark
//! page apply at once in every window of this app, are kept for every Maktab
//! app (see [`crate::shared`]), and follow what another app changed.
//!
//! An app adopts all of it with one macro per window, after which the title
//! bar shows the gear instead of its theme and language buttons:
//!
//! ```ignore
//! maktab_kit::install_settings! {
//!     ui: ui, app: App::Nosos, types: crate, window: SettingsWindow,
//!     // What the window does besides `Tokens`, e.g. its own properties.
//!     applied: |ui: &EditorWindow, look: &Look| { ui.set_dark(look.dark); },
//! }
//! ```
//!
//! Everything here belongs to the UI thread.
use crate::shared::{Choices, DarkPage, Language, Store, Theme, Watch, system};
use slint::ComponentHandle;
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::time::Duration;

/// The keys that open Settings, as shown to the user.
pub const SHORTCUT: &str = if cfg!(target_os = "macos") {
    "⌘,"
} else {
    "Ctrl+,"
};

/// The command field's id for "Settings".
pub const COMMAND: i32 = 9200;

/// How the app looks now: the choices with the system's answers filled in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
    pub dark: bool,
    /// Arabic, right to left.
    pub rtl: bool,
    /// For `PageView.choice`: the dark page's number, negative while pages
    /// stay white.
    pub page: i32,
    /// What the user chose, for the Settings window.
    pub language: Language,
    pub theme: Theme,
    /// The last change is in the shared file. False: it applies in this app
    /// only.
    pub saved: bool,
}

type Follower = Rc<dyn Fn(&Look) -> bool>;
type Visible = Rc<dyn Fn() -> bool>;

/// A window that goes with the app's last one: Settings, help.
struct Extra {
    window: ManuallyDrop<Box<dyn Any>>,
    visible: Visible,
    hide: Rc<dyn Fn()>,
}

struct Hub {
    store: Option<Store>,
    choices: Choices,
    /// Asked for on the command line: for this run, never kept.
    this_run: Choices,
    system_dark: bool,
    system_arabic: bool,
    saved: bool,
    /// Never dropped: it follows the file until the program ends, and the
    /// end of the program must not wait for it.
    _watch: ManuallyDrop<Option<Watch>>,
}

impl Hub {
    fn look(&self) -> Look {
        let values = self.this_run.or(self.choices).values();
        let page = values.dark_page.number();
        Look {
            dark: match values.theme {
                Theme::System => self.system_dark,
                theme => theme == Theme::Dark,
            },
            rtl: match values.language {
                Language::System => self.system_arabic,
                language => language == Language::Arabic,
            },
            page: if values.dark_pages { page } else { -page },
            language: values.language,
            theme: values.theme,
            saved: self.saved,
        }
    }
}

thread_local! {
    static HUB: RefCell<Option<Hub>> = const { RefCell::new(None) };
    static FOLLOWERS: RefCell<Vec<Follower>> = const { RefCell::new(Vec::new()) };
    static APP_WINDOWS: RefCell<Vec<Visible>> = const { RefCell::new(Vec::new()) };
    // Never dropped: a window must not go down with the thread's locals.
    static WINDOWS: RefCell<Vec<Extra>> = const { RefCell::new(Vec::new()) };
    static LAST_WINDOW: slint::Timer = slint::Timer::default();
    static DELIVERING: Cell<bool> = const { Cell::new(false) };
}

/// Read the shared settings of this user and follow them. `own` is what this
/// app kept by itself until now; it counts only where no Maktab app has
/// written a choice. `install_settings!` calls this; an app that has choices
/// of its own calls it first. Later calls do nothing.
pub fn start(own: Choices) {
    start_in(Store::user(), own);
}

/// As [`start`], with the settings kept in `store`; `None` keeps them in
/// memory only (tests, captures).
pub fn start_in(store: Option<Store>, own: Choices) {
    if active() {
        return;
    }
    // Watch first, read second: nothing is missed in between.
    let watch = store
        .as_ref()
        .map(|store| store.watch_until(|_| slint::invoke_from_event_loop(refresh).is_ok()));
    // A file that cannot be read now never stops the app: it starts with its
    // own choices, and the watch reads the file as soon as that works.
    let choices = store
        .as_ref()
        .and_then(|store| store.adopt(&own).ok())
        .unwrap_or(own);
    HUB.set(Some(Hub {
        store,
        system_dark: needs_theme(choices) && system::dark(),
        system_arabic: system::arabic(),
        choices,
        this_run: Choices::default(),
        saved: true,
        _watch: ManuallyDrop::new(watch),
    }));
}

/// Asking for the theme can start a program (macOS, Linux), so only ask
/// when the answer counts.
fn needs_theme(choices: Choices) -> bool {
    choices.values().theme == Theme::System
}

/// Settings are in use in this app.
pub fn active() -> bool {
    HUB.with_borrow(Option::is_some)
}

/// The look now; `None` before [`start`].
pub fn look() -> Option<Look> {
    HUB.with_borrow(|hub| hub.as_ref().map(Hub::look))
}

/// Use these choices for this run without keeping them, e.g. for a `--lang`
/// argument. A choice the user makes in Settings replaces them.
pub fn for_this_run(choices: Choices) {
    HUB.with_borrow_mut(|hub| {
        if let Some(hub) = hub {
            hub.this_run = choices;
            if needs_theme(choices.or(hub.choices)) {
                hub.system_dark = system::dark();
            }
        }
    });
    deliver();
}

/// The user chose the fields of `change`: apply them at once in every window
/// of this app and keep them for every Maktab app. False when they could not
/// be kept; they still apply here.
pub fn change(change: Choices) -> bool {
    let Some(saved) = HUB.with_borrow_mut(|hub| {
        let hub = hub.as_mut()?;
        let kept = hub.store.as_ref().map(|store| store.change(&change));
        hub.saved = !matches!(kept, Some(Err(_)));
        hub.choices = match kept {
            Some(Ok(choices)) => choices,
            _ => change.or(hub.choices),
        };
        let run = hub.this_run;
        hub.this_run = Choices {
            language: run.language.filter(|_| change.language.is_none()),
            theme: run.theme.filter(|_| change.theme.is_none()),
            dark_page: run.dark_page.filter(|_| change.dark_page.is_none()),
            dark_pages: run.dark_pages.filter(|_| change.dark_pages.is_none()),
        };
        if needs_theme(hub.this_run.or(hub.choices)) {
            hub.system_dark = system::dark();
        }
        Some(hub.saved)
    }) else {
        return false;
    };
    deliver();
    saved
}

/// Switch between dark and light, for an app's own "Switch appearance"
/// command.
pub fn toggle_theme() -> bool {
    look().is_some_and(|look| {
        change(Choices {
            theme: Some(if look.dark { Theme::Light } else { Theme::Dark }),
            ..Choices::default()
        })
    })
}

/// Switch between Arabic and English, for an app's own command.
pub fn toggle_language() -> bool {
    look().is_some_and(|look| {
        change(Choices {
            language: Some(if look.rtl {
                Language::English
            } else {
                Language::Arabic
            }),
            ..Choices::default()
        })
    })
}

/// A `PageView.choice`: the dark page's number, negative for white pages.
pub fn choose_page(choice: i32) -> bool {
    DarkPage::from_number(choice.saturating_abs()).is_some_and(|page| {
        change(Choices {
            dark_page: Some(page),
            dark_pages: Some(choice > 0),
            ..Choices::default()
        })
    })
}

/// Read the shared file and the system again and apply what changed. The
/// watch does this by itself; an app that hears about a new system theme
/// (macOS, Linux) can call it.
pub fn refresh() {
    let changed = HUB.with_borrow_mut(|hub| {
        let Some(hub) = hub else { return false };
        let before = hub.look();
        // Missing, damaged or locked: keep the last known values.
        if let Some(Ok(choices)) = hub.store.as_ref().map(Store::read) {
            hub.choices = choices;
            hub.saved = true;
        }
        if needs_theme(hub.this_run.or(hub.choices)) {
            hub.system_dark = system::dark();
        }
        before != hub.look()
    });
    if changed {
        deliver();
    }
}

/// Call `follower` with the look now and at every change, until it returns
/// false (its window is gone).
pub fn follow(follower: impl Fn(&Look) -> bool + 'static) {
    if look().is_some_and(|look| follower(&look)) {
        FOLLOWERS.with_borrow_mut(|all| all.push(Rc::new(follower)));
    }
}

fn deliver() {
    // A follower that changes a setting again: the loop below runs once more
    // instead of calling the followers from inside each other.
    if DELIVERING.replace(true) {
        return;
    }
    let mut last = None;
    // Two windows that answer each other must not keep this going.
    for _ in 0..4 {
        let Some(look) = look().filter(|look| last != Some(*look)) else {
            break;
        };
        last = Some(look);
        // Called outside the borrow: a follower may add one.
        let all = FOLLOWERS.with_borrow(Clone::clone);
        let gone: Vec<_> = all.into_iter().filter(|f| !f(&look)).collect();
        FOLLOWERS.with_borrow_mut(|all| all.retain(|f| !gone.iter().any(|g| Rc::ptr_eq(f, g))));
    }
    DELIVERING.set(false);
}

/// Register a window of the app: Settings closes with the last of them.
#[doc(hidden)]
pub fn app_window(visible: impl Fn() -> bool + 'static) {
    APP_WINDOWS.with_borrow_mut(|all| all.push(Rc::new(visible)));
}

/// The Settings window (or the help window), once it has been opened.
pub fn window<W: ComponentHandle + 'static>() -> Option<W> {
    WINDOWS.with_borrow(|all| {
        all.iter()
            .find_map(|extra| extra.window.downcast_ref::<W>())
            .map(ComponentHandle::clone_strong)
    })
}

/// Show the one window of this kind of this app (Settings, help), made by
/// `make` the first time.
#[doc(hidden)]
pub fn open<W: slint::ComponentHandle + 'static>(
    make: impl FnOnce() -> Result<W, slint::PlatformError>,
) {
    let window = match window::<W>() {
        Some(window) => window,
        None => {
            let Ok(window) = make() else { return };
            let (shown, hidden) = (window.as_weak(), window.as_weak());
            let extra = Extra {
                window: ManuallyDrop::new(Box::new(window.clone_strong())),
                visible: Rc::new(move || shown.upgrade().is_some_and(|w| w.window().is_visible())),
                hide: Rc::new(move || {
                    if let Some(window) = hidden.upgrade() {
                        let _ = window.hide();
                    }
                }),
            };
            WINDOWS.with_borrow_mut(|all| all.push(extra));
            window
        }
    };
    if window.show().is_err() {
        return;
    }
    front(window.window());
    // The app's event loop ends with its last window. Settings and help must
    // not keep it alive, so they go when no window of the app is left. This
    // runs only while one of them is open.
    LAST_WINDOW.with(|timer| {
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(500),
            move || {
                let alone = APP_WINDOWS.with_borrow(|all| !all.iter().any(|visible| visible()));
                // Called outside the borrow.
                let extras: Vec<_> = WINDOWS.with_borrow(|all| {
                    all.iter()
                        .map(|extra| (extra.visible.clone(), extra.hide.clone()))
                        .collect()
                });
                let open = extras.iter().any(|(visible, _)| visible());
                if alone {
                    extras.iter().for_each(|(_, hide)| hide());
                }
                if alone || !open {
                    LAST_WINDOW.with(slint::Timer::stop);
                }
            },
        );
    });
}

#[cfg(feature = "winit")]
fn front(window: &slint::Window) {
    use slint::winit_030::WinitWindowAccessor;
    window.with_winit_window(|w| {
        #[cfg(windows)]
        {
            use slint::winit_030::winit::platform::windows::WindowExtWindows;
            // The window draws its own frame; only the shadow is the system's.
            w.set_undecorated_shadow(true);
        }
        w.set_minimized(false);
        w.focus_window();
    });
}

#[cfg(not(feature = "winit"))]
fn front(_window: &slint::Window) {}

/// Give a window of the app the shared Settings: the gear, Ctrl+, and the
/// command open the Settings window, and language, theme and dark page follow
/// the Maktab-wide choices. This is all an app needs to adopt it.
///
/// - `ui`: the window. Call the macro once for each window that has a title
///   bar.
/// - `app`: which `maktab_kit::App` this is.
/// - `types`: the module with the generated Slint types. The app's `.slint`
///   exports `Tokens`, `PageView`, `PaletteItem`, `MaktabSettings` and the
///   window below from the kit.
/// - `window`: `SettingsWindow`, or the app's own component that inherits it
///   to add sections.
/// - `applied` (optional): `|ui: &AppWindow, look: &Look|`, called at once and
///   after every change, for what the window keeps outside `Tokens`.
/// - `opened` (optional): `|settings: &SettingsWindow|`, called once when the
///   Settings window is made, to fill and wire the app's own sections.
#[macro_export]
macro_rules! install_settings {
    (
        ui: $ui:expr, app: $app:expr, types: $types:path, window: $window:ident
        $(, applied: $applied:expr)? $(, opened: $opened:expr)? $(,)?
    ) => {{
        #[allow(unused_imports)]
        use slint::{ComponentHandle as _, Model as _};
        use $crate::settings;
        use $types as types;
        let ui = &$ui;
        let app: $crate::App = $app;
        settings::start($crate::paper::Reader::kept_by(app));

        let weak = ui.as_weak();
        settings::app_window(move || {
            weak.upgrade().is_some_and(|ui| ui.window().is_visible())
        });
        let weak = ui.as_weak();
        settings::follow(move |look| {
            let Some(ui) = weak.upgrade() else {
                return false;
            };
            $crate::__settings_look!(ui, look, types);
            $( ($applied)(&ui, look); )?
            true
        });

        let state = ui.global::<types::MaktabSettings>();
        state.set_shortcut(settings::SHORTCUT.into());
        state.on_commands(|base, query| {
            let mut rows = base.iter().collect::<Vec<_>>();
            if $crate::commands::matches(&query, &["الإعدادات", "Settings", settings::SHORTCUT]) {
                rows.push(types::PaletteItem {
                    id: settings::COMMAND,
                    ar: "الإعدادات".into(),
                    en: "Settings".into(),
                    keys: settings::SHORTCUT.into(),
                });
            }
            std::rc::Rc::new(slint::VecModel::from(rows)).into()
        });
        let weak = ui.as_weak();
        state.on_open(move || {
            settings::open(|| {
                let window = types::$window::new()?;
                window.global::<types::Tokens>().set_accent(app.accent());
                window
                    .global::<types::Tokens>()
                    .set_reduced_motion($crate::motion::reduced());
                // As readable as the window it belongs to.
                if let Some(ui) = weak.upgrade() {
                    window.global::<types::Tokens>().set_document_chrome(
                        ui.global::<types::Tokens>().get_document_chrome(),
                    );
                }
                let weak = window.as_weak();
                settings::follow(move |look| {
                    let Some(window) = weak.upgrade() else {
                        return false;
                    };
                    $crate::__settings_look!(window, look, types);
                    true
                });
                let state = window.global::<types::MaktabSettings>();
                let color = |[r, g, b]: [u8; 3]| slint::Color::from_rgb_u8(r, g, b);
                state.set_pages(
                    std::rc::Rc::new(slint::VecModel::from(
                        $crate::paper::THEMES
                            .map(|p| types::PageSample {
                                name: p.name.into(),
                                arabic: p.arabic.into(),
                                page: color(p.page),
                                ink: color(p.text),
                                selection: color(p.selection),
                                highlight: color(p.highlight),
                                edge: color(p.edge),
                            })
                            .to_vec(),
                    ))
                    .into(),
                );
                state.on_choose_language(|row| settings::choose_language(row));
                state.on_choose_theme(|row| settings::choose_theme(row));
                state.on_choose_page(|choice| {
                    settings::choose_page(choice);
                });
                let weak = window.as_weak();
                state.on_frame(move |action| {
                    let Some(window) = weak.upgrade() else { return };
                    if action == "close" {
                        let _ = window.hide();
                    } else {
                        $crate::window::act(&window, &action);
                    }
                });
                $( ($opened)(&window); )?
                Ok(window)
            });
        });
        // Last: only now does the title bar give up its own two buttons.
        state.set_ready(true);
    }};
}

/// What a look sets in any window that has the kit's globals.
#[doc(hidden)]
#[macro_export]
macro_rules! __settings_look {
    ($window:expr, $look:expr, $types:ident) => {{
        let tokens = $window.global::<$types::Tokens>();
        tokens.set_dark($look.dark);
        tokens.set_rtl($look.rtl);
        $window.global::<$types::PageView>().set_choice($look.page);
        let state = $window.global::<$types::MaktabSettings>();
        state.set_language($look.language as i32);
        state.set_theme($look.theme as i32);
        state.set_page($look.page);
        state.set_saved($look.saved);
    }};
}

/// The language in this row of the Settings window.
#[doc(hidden)]
pub fn choose_language(row: i32) {
    let language = [Language::System, Language::Arabic, Language::English]
        .into_iter()
        .find(|language| *language as i32 == row);
    change(Choices {
        language,
        ..Choices::default()
    });
}

/// The theme in this row of the Settings window.
#[doc(hidden)]
pub fn choose_theme(row: i32) {
    let theme = [Theme::System, Theme::Light, Theme::Dark]
        .into_iter()
        .find(|theme| *theme as i32 == row);
    change(Choices {
        theme,
        ..Choices::default()
    });
}
