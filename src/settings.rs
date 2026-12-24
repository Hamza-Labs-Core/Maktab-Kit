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
    /// What the shared file said last, or the choices kept in memory only.
    file: Choices,
    /// Chosen here, but not in the file yet: they count before it, and go
    /// with the next change that can be kept.
    unsaved: Choices,
    /// What this app kept by itself, while it could not be handed over.
    own: Choices,
    /// Asked for on the command line: for this run, never kept.
    this_run: Choices,
    system_dark: bool,
    system_arabic: bool,
    /// Never dropped: it follows the file until the program ends, and the
    /// end of the program must not wait for it.
    _watch: ManuallyDrop<Option<Watch>>,
}

impl Hub {
    /// What counts now, field by field.
    fn choices(&self) -> Choices {
        let shared = self.unsaved.or(self.file).or(self.own);
        self.this_run.or(shared)
    }

    /// The shared file says `file` now. Where another app has changed a field
    /// meanwhile, its choice is newer than one that could not be kept here.
    fn read(&mut self, file: Choices) {
        fn left<T: PartialEq>(unsaved: Option<T>, old: Option<T>, new: Option<T>) -> Option<T> {
            unsaved.filter(|_| old == new)
        }
        let (unsaved, old) = (self.unsaved, self.file);
        self.unsaved = Choices {
            language: left(unsaved.language, old.language, file.language),
            theme: left(unsaved.theme, old.theme, file.theme),
            dark_page: left(unsaved.dark_page, old.dark_page, file.dark_page),
            dark_pages: left(unsaved.dark_pages, old.dark_pages, file.dark_pages),
        };
        self.file = file;
    }

    /// Hand over what this app kept by itself. While that fails, it still
    /// counts here where the shared file has no choice.
    fn hand_over(&mut self, own: Choices) {
        let Some(store) = &self.store else { return };
        self.own = self.own.or(own);
        match store.adopt(&self.own) {
            Ok(file) => {
                self.own = Choices::default();
                self.read(file);
            }
            Err(_) => {
                if let Ok(file) = store.read() {
                    self.read(file);
                }
            }
        }
    }

    fn ask_system(&mut self, dark: Option<bool>) {
        // Asking can start a program (macOS, Linux), so only when it counts.
        if self.choices().values().theme == Theme::System {
            self.system_dark = dark.unwrap_or_else(system::dark);
        }
    }

    fn look(&self) -> Look {
        let values = self.choices().values();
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
            saved: self.unsaved.is_empty(),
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
    /// The last two sizes the Settings window got from here. A system may
    /// still be busy with the last one.
    static FITTED: Cell<[Option<slint::LogicalSize>; 2]> = const { Cell::new([None; 2]) };
}

/// Read the shared settings of this user and follow them. `own` is what this
/// app kept by itself until now; it counts only where no Maktab app has
/// written a choice. `install_settings!` calls this; an app that has choices
/// of its own calls it first. Later calls only hand over more of them.
pub fn start(own: Choices) {
    start_in(Store::user(), own);
}

/// As [`start`], with the settings kept in `store`; `None` keeps them in
/// memory only (tests, captures), and nothing more is handed over then.
pub fn start_in(store: Option<Store>, own: Choices) {
    if active() {
        if !own.is_empty() {
            HUB.with_borrow_mut(|hub| {
                if let Some(hub) = hub {
                    hub.hand_over(own);
                    hub.ask_system(None);
                }
            });
            deliver();
        }
        return;
    }
    // Watch first, read second: nothing is missed in between.
    let watch = store.as_ref().map(|store| {
        store.watch_until(|file, dark| {
            slint::invoke_from_event_loop(move || read_again(file, dark)).is_ok()
        })
    });
    let mut hub = Hub {
        // In memory only, the app's own choices are all there is.
        file: if store.is_none() {
            own
        } else {
            Choices::default()
        },
        store,
        unsaved: Choices::default(),
        own: Choices::default(),
        this_run: Choices::default(),
        system_dark: false,
        system_arabic: system::arabic(),
        _watch: ManuallyDrop::new(watch),
    };
    // A file that cannot be read now never stops the app: it starts with its
    // own choices, and the watch reads the file as soon as that works.
    hub.hand_over(own);
    hub.ask_system(None);
    HUB.set(Some(hub));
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
            hub.ask_system(None);
        }
    });
    deliver();
}

/// The user chose the fields of `change`: apply them at once in every window
/// of this app and keep them for every Maktab app. False when they could not
/// be kept; they still apply here, and are kept with the next change that can
/// be, unless another app has changed the same thing by then.
pub fn change(change: Choices) -> bool {
    let Some(saved) = HUB.with_borrow_mut(|hub| {
        let hub = hub.as_mut()?;
        let wanted = change.or(hub.unsaved);
        match &hub.store {
            None => hub.file = change.or(hub.file),
            Some(_) if wanted.is_empty() => {}
            Some(store) => match store.change(&wanted) {
                Ok(file) => {
                    hub.file = file;
                    hub.unsaved = Choices::default();
                }
                Err(_) => hub.unsaved = wanted,
            },
        }
        let run = hub.this_run;
        hub.this_run = Choices {
            language: run.language.filter(|_| change.language.is_none()),
            theme: run.theme.filter(|_| change.theme.is_none()),
            dark_page: run.dark_page.filter(|_| change.dark_page.is_none()),
            dark_pages: run.dark_pages.filter(|_| change.dark_pages.is_none()),
        };
        hub.ask_system(None);
        Some(hub.unsaved.is_empty())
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
    let Some(look) = look() else { return false };
    DarkPage::from_number(choice.saturating_abs()).is_some_and(|page| {
        change(Choices {
            // Only another page is a new choice: a page that a newer version
            // chose is shown as the default here, and has to stay.
            dark_page: (page.number() != look.page.abs()).then_some(page),
            dark_pages: Some(choice > 0),
            ..Choices::default()
        })
    })
}

/// Read the shared file and the system again and apply what changed. The
/// watch does this by itself, up to ten seconds after a new system theme on
/// macOS and Linux; an app that hears about one sooner can call it.
pub fn refresh() {
    read_again(None, None);
}

/// `seen` and `dark` are what the watch has just read. The file is read again,
/// as the user may have made a choice here since; `seen` counts when that
/// fails, so that no change is missed.
fn read_again(seen: Option<Choices>, dark: Option<bool>) {
    let changed = HUB.with_borrow_mut(|hub| {
        let Some(hub) = hub else { return false };
        let before = hub.look();
        // Missing, damaged or locked: keep the last known values.
        let now = hub.store.as_ref().map(Store::read);
        if let Some(file) = now.and_then(|file| file.ok().or(seen)) {
            hub.read(file);
        }
        hub.ask_system(dark);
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

/// How tall a window can be on its screen, with some space for the system's
/// own bars.
#[cfg(feature = "winit")]
fn room(window: &slint::Window) -> Option<f32> {
    use slint::winit_030::WinitWindowAccessor;
    let screen = window.with_winit_window(|w| w.current_monitor().map(|m| m.size().height))??;
    Some(screen as f32 / window.scale_factor() - 96.)
}

#[cfg(not(feature = "winit"))]
fn room(_window: &slint::Window) -> Option<f32> {
    None
}

/// Move the window up when `height` would reach below its screen.
#[cfg(feature = "winit")]
fn move_up(window: &slint::Window, height: f32) {
    use slint::winit_030::{WinitWindowAccessor, winit};
    window.with_winit_window(|w| {
        // Some systems do not say where a window is, nor let it move itself.
        let (Some(screen), Ok(at)) = (w.current_monitor(), w.outer_position()) else {
            return;
        };
        let scale = window.scale_factor();
        let top = screen.position().y;
        let bottom = top + screen.size().height as i32 - (60. * scale) as i32;
        let y = (bottom - (height * scale) as i32).max(top + (30. * scale) as i32);
        if y < at.y {
            w.set_outer_position(winit::dpi::PhysicalPosition::new(at.x, y));
        }
    });
}

#[cfg(not(feature = "winit"))]
fn move_up(_window: &slint::Window, _height: f32) {}

fn logical_size(window: &slint::Window) -> Option<slint::LogicalSize> {
    let size = window.size().to_logical(window.scale_factor());
    (size.width >= 1. && size.height >= 1.).then_some(size)
}

/// The Settings window has just been shown. It opens as tall as its sections;
/// on a screen that is too small for that it gets smaller, and scrolls.
#[doc(hidden)]
pub fn opened<W: ComponentHandle + 'static>(window: &W) {
    let note = |window: &slint::Window| {
        if FITTED.get()[1].is_none() {
            FITTED.set([None, logical_size(window)]);
        }
    };
    note(window.window());
    let weak = window.as_weak();
    // The system's window may be made only after this.
    slint::Timer::single_shot(Duration::ZERO, move || {
        let Some(window) = weak.upgrade() else { return };
        let window = window.window();
        note(window);
        if let Some(size) = logical_size(window) {
            if room(window).is_some_and(|room| size.height > room) {
                fit(window, size.height);
            } else {
                move_up(window, size.height);
            }
        }
    });
}

/// Make the Settings window `height` tall, as its sections now need, unless
/// the user has given it a size.
#[doc(hidden)]
pub fn fit(window: &slint::Window, height: f32) {
    let Some(size) = logical_size(window) else {
        return;
    };
    let near = |a: slint::LogicalSize| {
        (a.width - size.width).abs() < 2. && (a.height - size.height).abs() < 2.
    };
    let [before, last] = FITTED.get();
    if last.is_some_and(|last| !near(last) && !before.is_some_and(near)) {
        return;
    }
    let height = room(window).map_or(height, |room| height.min(room.max(240.)));
    let wanted = slint::LogicalSize::new(size.width, height);
    FITTED.set([Some(size), Some(wanted)]);
    if !near(wanted) {
        window.set_size(wanted);
    }
    move_up(window, height);
}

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

        $crate::install_caret! { ui: ui, types: $types }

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
                $crate::install_caret! { ui: window, types: $types }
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
                state.on_fit(move |height| {
                    if let Some(window) = weak.upgrade() {
                        settings::fit(window.window(), height);
                    }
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
            if let Some(window) = settings::window::<types::$window>() {
                settings::opened(&window);
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_the_watch_has_seen_is_not_missed_when_the_file_is_held_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("shared"));
        let english = Choices {
            language: Some(Language::English),
            theme: Some(Theme::Dark),
            ..Choices::default()
        };
        start_in(Some(store.clone()), english);
        assert!(!look().unwrap().rtl);
        store.remove().unwrap();
        let arabic = Choices {
            language: Some(Language::Arabic),
            ..english
        };
        read_again(Some(arabic), None);
        assert!(look().unwrap().rtl);
        // Nothing seen and nothing to read: the last known values stay.
        refresh();
        assert!(look().unwrap().rtl);
    }
}
