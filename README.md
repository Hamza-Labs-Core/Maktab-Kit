# Maktab-Kit

Shared desktop chrome for the Maktab apps (Nosos, Jadawel, Shara2e7, Wathaeq, Rosoom, Bareed).
Everything that is the same in every app lives here once:

| Part | Where |
| --- | --- |
| Design tokens (`Tokens`, dark and light, one `dark` switch), the seven app accents (`Accents`) | `ui/tokens.slint` |
| Bareed's look as an opt-in theme (`BareedTheme`: its palette, reading direction and sizes), read only by the Bareed-model parts | `ui/bareed.slint` |
| The Bareed model's title bar (`PlainTitleBar`, `WindowButtons`): app icon and name, the app's own controls, window buttons | `ui/caption.slint` |
| The Bareed model's button and tooltip (`Action`, `Label`, `Tips`, `TipBubble`, `Modal`, `ActionMetrics`) | `ui/action.slint` |
| The Bareed model's menu (`DropMenu`, `MenuRow`) and state mark (`StatusIcon`, `StatusButton`) | `ui/menu.slint`, `ui/status.slint` |
| The image icons (`Icons`): SVGs on a 24×24 grid, tinted by the control | `ui/image-icons.slint`, `ui/icons/svg/` |
| The 40px title bar (`TitleBar`): app switcher, quick-save icon, title with rename, saved-state icon, command field, theme and language icons, window buttons | `ui/titlebar.slint` |
| A picture behind a title bar (`BarGraphic`, `TitleBarGraphic`), off until an app gives one | `ui/titlebar-graphic.slint` |
| Cashmere for the title bar in each app's colour, off until an app imports its own | `ui/cashmere/<app>.slint`, `tools/cashmere.py` |
| Ctrl+K anywhere in the window (`ChromeKeys`), edge and corner resize (`ResizeFrame`) | `ui/titlebar.slint` |
| Line icons the UI font lacks (`IconPaths`, `Glyph`), used by the title bar | `ui/icons.slint` |
| The icon set, one global per group (`EditIcons`, `NavIcons`, `FormatIcons`, `InsertIcons`, `MailIcons`, `AppIcons`, `StateIcons`) | `ui/icons/*.slint` |
| Icon controls with tooltips (`Icon`, `IconButton`, `IconLabelButton`, `StateIcon`, `StateKind`) | `ui/controls.slint` |
| Tooltips (`Tooltip`, `TooltipLayer`, `TooltipState`) | `ui/tooltip.slint` |
| Chrome strings in Arabic and English (`KitText`) | `ui/strings.slint` |
| The Alexandria UI font and its licence, registered by importing the kit | `ui/fonts/` |
| The seven suite icons, unchanged from each app's logo | `ui/icons/suite/` |
| Move, resize, minimize, maximize, close, double-click pairing | `src/window.rs` |
| Finding and launching the other suite apps | `src/suite.rs` |
| The command field's filter | `src/commands.rs` |
| Windows 11 Snap Layouts on the custom maximize button | `src/snap.rs` |
| The per-user Windows setup program and uninstaller (`maktab-setup`) | `setup/` |
| Its install, update and removal code, without a window (`maktab-install`) | `install/` |
| Authenticode signing with the Certum certificate | `.github/actions/certum-sign/` |
| Keeping the installer that signing needs in an app's Actions cache | `.github/workflows/certum-cache.yml` |
| The release workflow every app calls | `.github/workflows/release.yml` |
| The Settings window (`SettingsWindow`): language, theme and dark page for all Maktab apps, room for the app's own sections, updates | `ui/settings.slint`, `src/settings.rs` (`settings` feature) |
| The help window (`HelpWindow`): contents, search, back and forward, the page | `ui/help.slint`, `src/help.rs` (`help` feature) |
| The user guide's reader, search and build helper (no Slint, no dependencies) | `src/guide/` |
| The Maktab-wide settings file, for any app or setup program (no Slint) | `src/shared/` (`shared` feature) |
| The system's reduce-motion setting | `src/motion.rs` |
| Windows GUI-subsystem console attach/detach and message-box fallback (`console` feature; no Slint) | `src/console.rs` |
| Signed in-app self-update (`update` feature, off by default) and opt-in `UpdateBanner` | `src/update/`, `ui/update.slint` |
| Saving over the open file (`save` feature, off by default), what a save would lose (`ooxml`), and `SaveDialog` | `src/store.rs`, `src/ooxml.rs`, `ui/save.slint` |
| The question about unsaved changes, the same in every app (`UnsavedDialog`), and long file names shortened in the middle | `ui/unsaved.slint`, `src/names.rs` |
| Copies of unsaved work, for getting it back after a crash (`recovery` feature, off by default; no Slint), and the offer of them (`RecoveredDialog`) | `src/recovery.rs`, `ui/unsaved.slint` |
| The end of the session, and Quit on macOS, without losing unsaved work | `src/session.rs` |
| Files dragged from another program onto the window, with the place where they are let go | `src/drops.rs` |
| The files an app opened last, the system's windows for opening and saving files (`files` feature, off by default), and the File menu | `src/recent.rs`, `src/files.rs`, `ui/file-menu.slint` |

The kit invents nothing app-specific: the app gives its id, title, saved state, which optional
parts to show, its own commands and the callbacks.

It is for an app's **desktop UI crate only**. Never add it to a crate that builds for wasm32.

## Adding it to an app

### 1. `Cargo.toml` of the desktop UI crate

```toml
[dependencies]
maktab-kit = { git = "https://github.com/Hamza-Labs-Core/Maktab-Kit", tag = "v0.9.45" }
# The app keeps its own backend and renderer features; the kit enables none.
slint = { version = "=1.19.1", default-features = false, features = ["std", "backend-winit", "renderer-software", "accessibility", "compat-1-2"] }

[build-dependencies]
slint-build = "=1.19.1"
```

The kit pins `slint = "=1.19.1"` like every app. Its default `winit` feature turns on
`slint/unstable-winit-030` (system move and resize, Snap Layouts); that needs a renderer, which
the app already enables.

### 2. `build.rs`

The kit's build script hands its `ui` folder to the app's build script as
`DEP_MAKTAB_KIT_UI_DIR`. Pass it to `slint-build` as the `maktab-kit` library:

```rust
fn main() {
    let kit = std::env::var_os("DEP_MAKTAB_KIT_UI_DIR").expect("maktab-kit is a dependency");
    let config = slint_build::CompilerConfiguration::new()
        .with_library_paths(std::collections::HashMap::from([("maktab-kit".to_string(), kit.into())]));
    slint_build::compile_with_config("ui/app.slint", config).expect("compile the UI");
}
```

Cargo only gives `DEP_MAKTAB_KIT_UI_DIR` to the build script of a crate that depends on the kit
**directly**, so add the dependency to the crate whose `build.rs` compiles the `.slint` files.

A `slint!` macro can import the kit only from a literal path, under a name that is one Rust
token (`#[library_path(maktab_kit) = "target/maktab-kit-ui"]`). Bareed's tests do that: its
`build.rs` copies the kit's `ui` folder to that fixed place and registers the library as
`maktab_kit`.

**Apps that use the `slint!` macro today** (Nosos, Rosoom, Shara2e7, Wathaeq) must move their
`.slint` code to files compiled by `build.rs` as above, then `slint::include_modules!()`. The
macro's `#[library_path(...)]` attribute only takes a literal path, and the kit's path is a Cargo
git checkout that changes per machine, so the macro cannot find the kit.

### 3. Import it in `.slint`

```slint
import { TitleBar, ChromeKeys, ResizeFrame, Tokens, Accents, KitText, PaletteItem } from "@maktab-kit/kit.slint";
// Export the globals the app sets from Rust.
export { Tokens, Accents, PaletteItem }

export component AppWindow inherits Window {
    no-frame: true;
    default-font-family: Tokens.font;     // Alexandria, registered by the import
    background: Tokens.base;
    forward-focus: keys;                  // so Ctrl+K works from the start

    in property <[PaletteItem]> commands;
    in property <[bool]> installed;
    in-out property <bool> maximize-hovered;
    in-out property <bool> maximize-pressed;
    out property <length> maximize-x: bar.maximize-x;
    out property <length> maximize-y: bar.maximize-y;
    out property <length> maximize-width: bar.maximize-width;
    out property <length> maximize-height: bar.maximize-height;
    callback chrome(string);
    callback command(int);
    callback launch(int);
    pure callback filter-commands([PaletteItem], string) -> [PaletteItem];

    keys := ChromeKeys {
        open-palette => { bar.open-palette(); }
        VerticalLayout {
            bar := TitleBar {
                app: 5;                           // row in the switcher: 0 Maktab … 6 Bareed
                document: root.file-name;
                saved: root.saved;                // "Saved on this device" only when true
                unsaved: root.dirty;
                show-save: true;                  // apps that save documents
                show-language: true;              // apps that switch Arabic and English
                can-rename: false;                // apps that rename in place
                maximized: root.maximized;        // the window's own state
                commands: root.commands;
                installed: root.installed;
                maximize-hovered: root.maximize-hovered;
                maximize-pressed: root.maximize-pressed;
                chrome(action) => { root.chrome(action); }
                command(id) => { root.command(id); }
                launch(index) => { root.launch(index); }
                filter(items, query) => { return root.filter-commands(items, query); }
                save => { /* the app's quick save */ }
                rename(name) => { /* the app's rename */ }
                toggle-theme => { Tokens.dark = !Tokens.dark; }
                toggle-language => { /* the app's language switch, then Tokens.rtl */ }
            }
            // … the app's toolbars, panes and document …
        }
    }
    // Last, so the edges lie above the content.
    ResizeFrame {
        enabled: !root.maximized;
        chrome(action) => { root.chrome(action); }
    }
    // The window's one tooltip bubble, above everything.
    TooltipLayer { width: 100%; height: 100%; }
}
```

`Tokens.rtl` is the chrome language (true: Arabic, right to left). Set it from the app's own
language setting. `Tokens.dark` switches the whole chrome.
`Tokens.document-chrome: true` is for document windows: darker or lighter ink where the default
accent colours are too faint to read, in both themes. Without it nothing changes.

### 4. Wire it in Rust

```rust
use maktab_kit::{App, commands, snap, suite, window};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

const APP: App = App::Rosoom;

let ui = AppWindow::new()?;
ui.global::<Tokens>().set_accent(APP.accent());
ui.global::<Tokens>().set_reduced_motion(maktab_kit::motion::reduced());
ui.set_commands(ModelRc::new(VecModel::from(existing_commands)));
ui.set_installed(suite::installed_model(APP));

let weak = ui.as_weak();
ui.on_chrome(move |action| window::act(&weak.unwrap(), &action));
ui.on_filter_commands(|items, query| {
    commands::filter(&items, &query, |c: &PaletteItem| [c.ar.clone(), c.en.clone(), c.keys.clone()])
});
ui.on_launch(|index| suite::launch(APP, index));
snap::install(&ui, snap::Hooks {
    rect: |ui: &AppWindow| snap::ButtonRect {
        x: ui.get_maximize_x(), y: ui.get_maximize_y(),
        width: ui.get_maximize_width(), height: ui.get_maximize_height(),
    },
    state: |ui: &AppWindow, hovered, pressed| {
        ui.set_maximize_hovered(hovered);
        ui.set_maximize_pressed(pressed);
    },
    toggle: |ui: &AppWindow| ui.invoke_chrome("maximize".into()),
    covered: |_| false, // true while a modal dialog lies over the title bar
});
```

- **Close** (`window::act(.., "close")`) dispatches the window's close request after the click
  handler returns, so the app's `on_close_requested` (and its unsaved-changes prompt) still runs.
- **Double-click** on empty bar space: the title bar reports every plain click and the kit pairs
  two within 500ms. Slint's own double-click count restarts after a click on another element,
  which lost the first double-click after working in the document.
- **Drag** and **resize** use the system's own move and size loops (`drag_window`,
  `drag_resize_window`); maximized windows keep the system's work-area bounds.
- **Snap Layouts** (Windows only, a no-op elsewhere): the maximize button answers
  `WM_NCHITTEST` with `HTMAXBUTTON`, from its real laid-out rectangle, in either direction and at
  any scale. Hover and press come back through `maximize-hovered` / `maximize-pressed`, so the
  button looks the same as before.
- **Suite switcher**: an app is launched only if its executable is found next to this app's
  executable, then in `%LOCALAPPDATA%\Programs\<App>\current\`, then
  `%LOCALAPPDATA%\Programs\<App>\`. Otherwise it is shown as not installed and the pick opens
  https://maktab.hamzalabs.dev.

## A picture behind the title bar

A title bar can show a picture behind its contents, repeated or stretched, with a colour under it.
It is off: a bar without a `graphic` draws the same pixels as before.

### Cashmere

The kit has a cashmere cloth in the colour of each document app and Bareed. An app imports its own
file and gives it to its bar:

```slint
import { TitleBar } from "@maktab-kit/kit.slint";
import { NososCashmere } from "@maktab-kit/cashmere/nosos.slint";

TitleBar { graphic: NososCashmere.graphic; }
```

| App | File | Name | Adds to the app |
|---|---|---|---|
| Bareed | `cashmere/bareed.slint` | `BareedCashmere` | 312 KB |
| Nosos | `cashmere/nosos.slint` | `NososCashmere` | 311 KB |
| Jadawel | `cashmere/jadawel.slint` | `JadawelCashmere` | 311 KB |
| Shara2e7 | `cashmere/shara2e7.slint` | `Shara2e7Cashmere` | 320 KB |
| Rosoom | `cashmere/rosoom.slint` | `RosoomCashmere` | 315 KB |
| Wathaeq | `cashmere/wathaeq.slint` | `WathaeqCashmere` | 313 KB |

- It follows the theme of `Tokens`, and the bar the scale of the screen: there is a picture for
  100, 125, 150, 175 and 200%. A scale in between takes the next larger one, and above 200% the
  largest is enlarged.
- `PlainTitleBar` follows `BareedTheme`:
  `graphic: BareedTheme.dark ? BareedCashmere.dark : BareedCashmere.light`.
- Only the imported file's pictures get into the app, which is why `kit.slint` does not export them.
- The cloth is 2000 × 40 logical pixels and goes on without a seam in wider windows. A bar higher
  than 40px shows a second row, which fits as well. In Arabic it is the same cloth, not mirrored.
- `python tools/cashmere.py` (numpy, Pillow) makes the pictures, the same cloth each time; CI compares.

### Turning graphics off

`Tokens.bar-graphics` is `true`. Set to `false`, every bar is plain, with the same pixels as without
a graphic. Connect a switch in Settings to it: `ui.global::<Tokens>().set_bar_graphics(on)`.

**The kit does not read the system's high-contrast setting**, on any system: a user who has it on
still sees the graphic until the app sets `bar-graphics` to `false`. Dark document windows
(`Tokens.document-chrome` with the dark theme) are not that, and show the graphic.

### A picture of the app's own

```slint
import { BarGraphic, TitleBar, Tokens } from "@maktab-kit/kit.slint";

TitleBar {
    graphic: Tokens.dark ? {
        picture: @image-url("bar-dark.png"),
        tile-width: 256px,              // one repeat; its height follows. 0: one logical pixel per pixel
        strength: 0.8,                  // 0, the default, shows nothing; 1 is the most
        tint: Tokens.accent, tint-strength: 1.0,
    } : {
        picture: @image-url("bar-light.png"), tile-width: 256px, strength: 1.0,
        tint: Tokens.accent, tint-strength: 0.8,
    };
}
```

- **`PlainTitleBar`** has the same `graphic`. Choose its light or dark one with `BareedTheme.dark`.
  The app's own `Action` in it takes `bar-ink: bar.bar-ink` (with `bar := PlainTitleBar`), and a
  text `BareedTheme.ink`; `body` and `muted` can be too faint there. An input field needs a
  background that lets nothing through.
- **A bar the app draws itself** puts `TitleBarGraphic` first in it, over the bar's own colour, and
  takes the colours of what lies on it from there. Without a graphic they are the usual ones:

  ```slint
  Rectangle {
      height: Tokens.titlebar-height;
      background: Tokens.card;
      under := TitleBarGraphic { graphic: root.graphic; }
      // … the bar's contents, with
      //   IconButton, IconLabelButton (such as the page button), SettingsButton,
      //   HelpButton, StateIcon: bar-ink: under.bar-ink;
      //   icons of its own: under.quiet            (was Tokens.ink-body)
      //   focus rings of its own: under.ring       (was Tokens.focus)
      //   the command field: under.field, under.field-ink, under.border
      //                      (were Tokens.glass, Tokens.ink-muted, Tokens.border-control)
      //   the saved state: under.saved, under.unsaved
  }
  ```

- **Readable with any picture.** `strength` 1 is 18% of the picture and `tint-strength` 1 is 25% of
  the colour. Up to there text keeps 4.5:1, and icons, focus rings and the command field's border
  3:1, with every suite accent. More has no effect. While a graphic shows, all text and icons on the
  bar have one strong ink, near-black or near-white, and the command field covers the picture.
- **`cover: true`** shows the whole picture, without the tint and whatever `strength` says. There is
  no limit then, so the app vouches for it: pale for the light theme, deep for the dark one, and
  opaque. It measures each picture in a test, pixel by pixel, against the inks of the bar:

  ```rust
  let cloth = slint::Image::load_from_path("ui/bar-dark.png".as_ref()).unwrap();
  maktab_kit::graphic::check_cover(&cloth, /* dark */ true).unwrap(); // says what is too faint, and where
  ```

- **Right to left** the repeats begin at the right edge. A picture that has a direction needs a
  mirrored one as well, `picture-rtl`, as the software renderer cannot turn one around.
- **Sharp at every scale**: the software renderer takes the nearest pixel, so a fine picture looks
  rough when it has another size than the screen needs. Give larger ones too, as `picture-125`,
  `picture-150`, `picture-175` and `picture-200`; the bar takes the one for its screen. A repeat is rounded to whole pixels of the screen, so no seam shows.
- **Cost**: the picture is drawn with the bar, only when the bar is. Nothing runs between. Each
  repeat is one element, so make a small pattern into a picture at least as high as the bar and
  some 200px wide. A repeat narrower than 32px or lower than 8px is enlarged to that.
  A picture that has to be enlarged a lot is drawn in slices, at most one for each of its columns.

## Settings: language, theme and dark page

Language, theme and the dark page are one choice for all Maktab apps, made in one Settings
window that every document app shares. An app adopts it in one step:

1. `Cargo.toml`: add `"settings"` to the features of `maktab-kit`.
2. The app's `.slint`: export what the macro fills.

   ```slint
   import { SettingsWindow, MaktabSettings, PageView, PageSample, Tokens, PaletteItem, CaretKeys } from "@maktab-kit/kit.slint";
   export { SettingsWindow, MaktabSettings, PageView, PageSample, Tokens, PaletteItem, CaretKeys }
   ```

3. After making the window, once for each window with a title bar:

   ```rust
   maktab_kit::install_settings! {
       ui: ui, app: App::Rosoom, types: crate, window: SettingsWindow,
       // Optional: what the window keeps besides `Tokens`.
       applied: |ui: &AppWindow, look: &maktab_kit::settings::Look| {
           ui.set_dark(look.dark);
           ui.set_rtl(look.rtl);
       },
   }
   ```

From then on the kit's `TitleBar` shows a gear where its theme and language buttons were, and
the gear, `Ctrl+,` (`Cmd+,` on a Mac, needs `ChromeKeys`) and the command field's "Settings"
open the window. **Until an app calls the macro its title bar keeps both buttons**, so no app is
ever without a way to change language or theme. For a menu item, call `MaktabSettings.open()`.

An app with a title bar of its own does the same with the kit's flag:

```slint
if MaktabSettings.ready: SettingsButton { }
if !MaktabSettings.ready: IconButton { /* the old theme button */ }
```

- **Choices apply at once** in every window of the app, and in the other running Maktab apps
  within a moment. Only colours, texts and direction change: the app's document, selection and
  undo are not touched. `applied` runs at once and after every change.
- **Nothing chosen**: the app follows the system's language and theme.
- **The app's own commands** ("Switch appearance") call `settings::toggle_theme()` and
  `settings::toggle_language()`; setting `Tokens.dark` alone would not be kept.
- **`--lang` and the like**: `settings::for_this_run(choices)`, after the macro. Only for what the
  user typed: such a window does not follow the language again until the user picks one in
  Settings. An app that opens its new windows with `--lang=` drops that argument when it adopts
  Settings; every window reads the shared choice by itself.
- **The system's theme**, while that is the choice, is followed while the app runs: at once on
  Windows, within ten seconds on macOS and Linux, where the kit has to ask for it. An app that
  hears about it sooner calls `settings::refresh()`.
- **A choice that could not be kept** (the file is held or cannot be written) applies in this app,
  Settings says so, and it is kept with the next change that works.
- **Dark page**: `install_page_view!` reads and writes the shared choice once Settings is in
  use, so the button that flips the page to white and "Dark pages" are the same setting.
- **An app that kept a choice of its own** calls `settings::start(own)` before the macro. The
  `page-view` file of an app is handed over by the macro, also after such a call. The macro looks
  in the app's own data folder first (`%LOCALAPPDATA%\<App>`, macOS
  `~/Library/Application Support/<App>`, Linux `~/.local/share/<App>` and `~/.local/state/<App>`)
  and then in the older `%APPDATA%\Maktab\<App>` (elsewhere `~/.config/Maktab/<App>`). Remove the app's own reading and writing of that file, and above all any code that sets
  the page when the file is missing: it would overrule a white page chosen in another app.
- **Tests and captures**: call `settings::start_in(None, choices)` before the macro, or set
  `MAKTAB_SETTINGS_DIR` to an empty folder, so they never read or change the user's settings.

### The app's own sections

Inherit the window and give that component to the macro as `window:`. `opened:` runs once when it
is made, to fill and wire it. The app's component declares the properties it sets from Rust;
those of `SettingsWindow` are set in `.slint`.

```slint
export component AppSettings inherits SettingsWindow {
    in-out property <bool> autosave;
    in property <string> app-version;
    callback check();
    show-updates: true;                       // the update section, last
    version: root.app-version;
    check-updates => { root.check(); }
    SettingsSection {
        title: "Nosos";
        SettingsRow {
            label: "Autosave";
            hint: "Every two minutes";
            SettingsSwitch { label: "Autosave"; checked: root.autosave; toggled(on) => { root.autosave = on; } }
        }
    }
}
```

The window is as tall as its sections, and follows when they change until the user gives it a size of
its own. It scrolls only on a screen that is too small for all of it.

`SettingsRow` takes any control; `SettingsChoice` is one of a few, `SettingsSwitch` on or off.
Both work with the keyboard and screen readers.

### An app with its own Settings window

`maktab_kit::shared` (feature `shared`, no Slint) is the file alone: `Store::user()`, then
`adopt(own)` at start, `change(..)` when the user picks something, and `watch(..)` to follow the
other apps. Show these choices under a "Maktab" heading with "Applies to all Maktab apps".
`shared::system` says what the system's theme and language are. A setup program uses the same
calls.

The file is `%APPDATA%\Maktab\Shared\settings.json` (macOS
`~/Library/Application Support/Maktab/Shared/`, Linux `~/.config/Maktab/Shared/`). It is written
whole to a new file and swapped in, under a lock, changing only the picked fields; fields of a
newer version stay. Missing, damaged or locked, it never stops an app: the last known choices
stay in use. Watching sleeps in the system until the folder changes and needs no background
process. An app that has a choice where the file has none adds it at start; a choice in the file
always wins. The uninstaller of the last Maktab app calls `Store::remove()` when the user asks to
delete their data; the others leave the file.

## Help: the user guide in the app

`HelpWindow` shows the app's user guide: contents and search at the start side, the page beside
them, back and forward, and "Open online". It opens from a Help button in the title bar, F1 and
the command field, in the app's language and theme. The guide is in the app itself; the window
uses no web view and no network.

### 1. Write the guide

`docs/guide/en/NN-name.md` and `docs/guide/ar/NN-name.md`: the same file names in both languages,
in order of their numbers. A page takes this part of Markdown and nothing else:

- `# Title` on the first line, then `##` and `###` headings, paragraphs, `-` and `1.` lists of one
  level, and tables with one heading line;
- in a line, `**bold**`, `` `code` ``, `<kbd>Ctrl+F</kbd>` and links to pages,
  `[text](02-find.md#a-heading)`. Write keys as on Windows: a Mac shows `⌘F`;
- `![what it shows](images/name.png)` on a line of its own, from the four files
  `docs/guide/images/name-{en,ar}-{dark,light}@2x.png`.

### 2. Put it into the app

```toml
[dependencies]
maktab-kit = { /* as before */, features = ["help"] }
[build-dependencies]
maktab-kit = { /* the same tag */, default-features = false }
```

```rust
// build.rs
maktab_kit::guide::embed("docs/guide");
```

If the crate turns on a feature of the kit in its own `[features]` (`winit = ["maktab-kit/winit"]`),
Cargo turns it on for the build dependency too, and the build stops in Slint's winit backend. Put
the build dependency in a small crate instead, `guide-build`, with `maktab-kit` without features
and one line, `pub use maktab_kit::guide::embed;`, and use that crate in `build.rs`.

The build stops, with the file and the line, at anything the list above does not have, a link to a
page or heading that is not there, a missing picture, and a page in one language only.

### 3. Give it to the window

Export `MaktabHelp` and `HelpWindow` from the app's `.slint`, and after `install_settings!`:

```rust
static GUIDE: maktab_kit::guide::Source = include!(concat!(env!("OUT_DIR"), "/guide.rs"));

maktab_kit::install_help! {
    ui: ui, app: App::Nosos, types: crate, guide: &GUIDE,
    site: "https://nosos.hamzalabs.dev",
    // The app's own way to open a link, with its question to the user.
    online: move |address: &str| open_link(address),
}
```

An app with a title bar of its own shows `if MaktabHelp.ready: HelpButton { }` beside the gear, and
opens help on F1 alone, without Ctrl, Shift, Alt or Meta, with `MaktabHelp.open("")`. The kit's
`TitleBar` and `ChromeKeys` do that by themselves, and take `Ctrl+,` too. So do the menus of the
kit, which close first (the command field, the app switcher, the page menu and `FileMenu`), and its
questions, which stay open (`SaveDialog`, `UnsavedDialog` and `MissingFile`). A popup of the app's own gets no keys
from the window around it: import `SharedKeys` and ask it there, as `FileMenu` does.
`MaktabHelp.open("find")` opens it at a page.

In the window: `Ctrl+F` goes to the search, which finds Arabic with or without marks and in any
form of alef, ya and ta marbuta; `Alt+Left` and `Alt+Right` go back and forward; the arrow keys,
Page Up, Page Down, Home and End scroll; Tab reaches every link; Esc leaves the search, then
closes the window.

## The caret: arrows, Home and End

Slint's arrows step back and on in the text, so in an Arabic word each goes to the other side,
and its Home and End are the wrong ways round. The kit's `Field` goes where the reader looks:

| Key | Where the caret goes |
| --- | --- |
| Left, Right | Over one letter, to that side, as the text is drawn. From the side of a line on to the next one or back; one key gets through all lines, also where Arabic and English lines alternate. |
| Ctrl + arrow (Windows, Linux) | To the start of the next word or punctuation mark on that side, as in Word: on its left in an English line, on its right in an Arabic one. In an Arabic line a number is one word, also a date, a time or an amount. |
| Ctrl + Backspace, Delete (Windows, Linux) | Deletes to where a word starts, in the order of the text. |
| Option + arrow (macOS) | To the far side of the word. |
| Home, End (macOS also Cmd + arrow) | To the start or the end of the line in its reading direction. |
| Any of them + Shift | The same, and the selection grows. |

This is Word's "visual" movement of the caret.

**Fields.** Use `Field` instead of `TextInput`. `install_settings!` and `install_help!` connect the
rules in the window they are given and in their own; the app only exports `CaretKeys`. An app
that shows further windows calls `maktab_kit::install_caret! { ui: window, types: crate }` for each
of them. For keys of its own a field sets `pressed`, not `key-pressed`, which would switch the rules off:

```slint
Field {
    pressed(e) => {
        if e.text == Key.Escape { root.cancel(); return accept; }
        return reject;
    }
}
```

`pressed` gets every other key, but Left, Right, Home and End only when the rules have nothing to
do: a field that needs the arrows for itself, as to choose in a list, sets `key-pressed`. A field with
`input-type: password` has none of the rules, as its dots run from left to right.

The read-only details of an error in the setup programs are a bare `TextInput` and move as
Slint does.

A text input that cannot be a `Field` asks `CaretKeys.place(...)` in its own `key-pressed`; the
comment in `ui/caret.slint` shows how. Slint does not tell where it breaks a long line, so in a
field of more than one row Home and End go to the edges of the whole paragraph if it has
Arabic letters.

**Text the app draws itself** has the rules in `maktab_kit::caret`, behind the `caret` feature
(part of `settings`; no Slint). The app implements `Rows` for the rows it has already laid out:
which way a row is read, the two sides of each letter from the left, and the row above and
below. Only the rows a key passes are asked for. `step`, `step_word`, `row_edge` and `toward` then give the next
`Spot`, which also tells beside which letter the caret is drawn where Arabic and English meet.

## The Bareed model

**The Bareed theme is opt-in; the defaults are unchanged.** `Tokens` and every part of the kit
from before 0.5 (`TitleBar`, `IconButton`, `IconLabelButton`, `StateIcon`, `Tooltip`, the path
icons) have exactly the values and the look of 0.3.0: an app that used the kit before draws the
same pixels with 0.5. The kit's CI proves it on every push: the `unchanged` job draws the
gallery at `v0.3.0` and at the new commit and fails if one pixel differs.

Next to them, the kit holds Bareed's own chrome, value for value, as separate parts with a
theme of their own, `BareedTheme`. Bareed draws its window with them: a build of Bareed on the
kit is compared with a build without it, pixel by pixel, in Bareed's `Kit comparison`
workflow. Nothing reads `BareedTheme` but these parts, so an app gets Bareed's look only by
using them.

```slint
import {
    BareedTheme, Icons, Label, Action, Tips, TipBubble, Modal,
    PlainTitleBar, DropMenu, MenuRow, StatusIcon, StatusButton,
} from "@maktab-kit/kit.slint";

export component AppWindow inherits Window {
    no-frame: true;
    background: BareedTheme.paper;
    default-font-family: BareedTheme.font;
    in property <bool> maximize-hovered;
    in property <bool> maximize-pressed;
    out property <length> maximize-x: bar.maximize-x;   // and -y, -width, -height, for Snap Layouts
    callback chrome(string);
    VerticalLayout {
        bar := PlainTitleBar {
            icon: @image-url("logo.svg"); title: "Bareed";
            maximize-hovered: root.maximize-hovered; maximize-pressed: root.maximize-pressed;
            chrome(action) => { root.chrome(action); }     // drag, minimize, maximize, close
            // The app's own controls, in the same row as the icon, the name and the buttons.
            Action { text: "Sync"; height: 28px; trigger => { /* … */ } }
            Rectangle { horizontal-stretch: 1; }
        }
        Rectangle { height: 1px; background: BareedTheme.edge; }
        Rectangle { height: 44px; background: BareedTheme.toolbar;
            HorizontalLayout { padding: 6px; alignment: start;
                Action { ribbon: true; primary: true; width: self.ribbon-width; height: 32px;
                    icon: Icons.compose; text: "New mail"; hint: "New mail (Ctrl+N)"; }
                Action { icon: Icons.delete; hint: "Delete (Del)"; width: 34px; height: 32px; }
                StatusIcon { kind: "error"; tip: "Could not reach the server"; }
            }
        }
    }
    // Last, above everything: the window's one tooltip.
    TipBubble { bounds-width: root.width; bounds-height: root.height; }
}
```

- **`BareedTheme`** has Bareed's palette under Bareed's names: `paper`, `list`, `sidebar`,
  `toolbar`, `hover`, `edge`, `rail`, `ink`, `body`, `muted`, `accent`, `chip`, `chip-ink`,
  `chip-disabled`, `danger`, `warning`, `success`; the reading direction as `start`, `end`
  (text alignment) and `row` (a row from the start edge); and the sizes `radius`,
  `titlebar-height`, `font-size`, `font-size-small`, `font-size-title`.
- **`Action`** is one button for every place. `text` alone: an outlined text button. `icon`
  (an image, tinted with the ink): an icon button, whose `hint` is its tooltip and accessible
  name. `ribbon`: an 18px icon in `tint`, a label and, with `menu-indicator`, a menu arrow;
  `ribbon-width` is the width it asks for. `primary` fills it with the accent, `selected`
  with the paper, `round` makes a pill, `checkable`/`checked` a toggle, `joined` and
  `chevron` the two halves of a split button. `native-hovered` and `native-pressed` take
  hover and press from outside (the maximize button under Snap Layouts). `focus-id`,
  `modal` and `preserve-focus` say how it shares the keyboard with a form (`Modal`).
- **`Tips`** is the state of the one tooltip and **`TipBubble`** draws it: under the control
  (above it near the bottom edge), centred on it, kept inside the window, one line, cut short
  at 460px, after 500ms of hover or focus. A control of your own asks as `Action` does: take
  `Tips.generation` after `Tips.dismiss()`, and when your own 500ms timer runs out and the
  generation is still yours, write `Tips.center`, `Tips.top`, `Tips.bottom` and
  `Tips.message`.
- **`DropMenu`** and **`MenuRow`** are the menu: see the head of `ui/menu.slint`.
- **`StatusIcon`** and **`StatusButton`** draw a state by name (`kind`: `on`, `off`,
  `loading`, `error`, `reconnect`, `conflict`, `unsupported`, `app-password`, `local`,
  `server`, `locked`) in the colour of its kind, with `tip` as tooltip and accessible name.
- **`Icons`** has the image icons, e.g. `Icons.reply`, `Icons.archive`, `Icons.settings`.
  The ones that point along the reading direction come in pairs the app picks from
  (`reply` and `forward`, `sent` and `sent-rtl`, `undo` and `undo-rtl`, `previous` and `next`).
  `align-left` and `align-right` name a side of the page, so they are the same in every language.
  Those listed in `ui/icons/tabler.txt` are adapted from Tabler Icons (see "Licence"). To add
  one: the SVG on the 24×24 grid with the root element of the others, a line in
  `ui/image-icons.slint`, a row in `examples/gallery/ui/icon-sheet.slint`, and a mirrored
  `-rtl` file only if its meaning has a direction. `tests/image_icons.rs` checks all of this,
  and CI draws the whole set at 16, 20 and 24 px, dark and light, at one and two pixels per
  logical pixel (`icons` in the `gallery-screenshots` artifact).

  It has its own `dark`, `rtl` and `accent`: an app on this theme sets `BareedTheme.dark` and
  `BareedTheme.rtl` where another app sets `Tokens.dark` and `Tokens.rtl`.

`IconButton`, `IconLabelButton`, `StateIcon`, `Tooltip`/`TooltipLayer` and the suite `TitleBar`
below are the kit's parts from before 0.5, unchanged. They read `Tokens`, draw path icons and
keep their own tooltip bubble. An app uses one tooltip family in a window: `TipBubble` with
`Action`, `StatusIcon` and `DropMenu`, or `TooltipLayer` with `IconButton`, `StateIcon` and
`TitleBar`.

## Unsaved changes

One question in every app, with the same three answers in the same places: Save, Keep editing,
Discard changes. The kit asks; the app saves and closes.

```slint
import { FileNames, UnsavedAnswer, UnsavedDialog, UnsavedOccasion } from "@maktab-kit/kit.slint";
export { FileNames, UnsavedAnswer, UnsavedOccasion }

// Last in the window, over everything else:
UnsavedDialog {
    open <=> root.asking;
    occasion: UnsavedOccasion.close;   // or close-tab, open-file, new-file, template, update
    name: root.document;               // empty for a file that has no name yet
    answered(answer) => {
        root.focus-document();         // the focus goes back to where it was
        root.unsaved-answered(answer);
    }
}
```

```rust
// Once for each window with the question: long names are shortened in the middle.
maktab_kit::install_unsaved! { ui: ui, types: crate }
```

- `save`: save, and close only after that really worked. A file without a name opens "Save as". When
  the user cancels that, or the save fails or would lose something, the document stays as it is.
- `open` shows the question. Where it may be open already, for something else, call `ask()` on it: the
  focus is on Save again.
- `keep`: back to the document. Escape and a click beside the box answer this too. For an update the
  button says "Cancel update".
- `discard`: go on without saving.
- It takes the focus itself, on Save. Enter or Space answers when the key goes up, so a key that was
  already down when the question opened does nothing, and one that stays down does not reach the
  next window.
- The pointer answers only 500 ms after the question appeared, after `ask()`, and after a next
  question set inside `answered`; the press itself must begin after that. So the second click of a
  double-click answers nothing. The buttons look the same meanwhile, and the keyboard and a screen
  reader do not wait. A test that clicks a button waits 600 ms first.
- An answer closes the question before `answered` runs. With several documents the app sets the next
  `name` and `open` there, and the focus is on Save again. `keep` for one of them keeps all of them
  open. `number` and `count` show which one it is, as "2 of 5"; leave them out for a single one.
- **Remember the document's id, not the place of its tab**, while the question is open and while its
  save runs. Tabs can move, open or close meanwhile, and the answer must reach the document it was
  given for.
- It is never open together with the print window. An idle print window closes and the question
  appears. While a job is printing or a PDF is being saved, the print window asks its own question
  and this one answers `keep`. `print_window::hold_close` still comes first in
  `on_close_requested`: it also holds a window that has nothing unsaved.
- **Quit on macOS**: call [`session::install`](#when-the-app-or-the-computer-stops) for the window
  with the document. The Quit that Slint adds for Settings and help, also for Cmd+Q while one of
  them is active, ends the app without asking; so does Quit from the Dock.
  `session` catches them all, brings the window with the document to the front and closes it like
  the close button, so the question comes once for each window with unsaved work, and not at all
  when nothing is unsaved. An app may
  still have its own Quit in a `MenuBar`, for its own words (`role: quit`, ending in
  `window::act(&ui, "close")`); it never comes twice. A window with a function named `quit` cannot
  use `role: quit`: Slint fails with "Function must be called".
- `note` adds a line about what saving does to this file, for example to its signature. `title` and
  `text` can be set for something that is not a file, such as a draft of a message.

## When the app or the computer stops

A crash or a power cut asks nothing, and at a shutdown nobody may be there to answer. So an app keeps a copy of unsaved work while the
person works, and offers it at the next start. Two parts:

**`recovery`** (feature `recovery`) keeps the copies in the app's data folder, in a folder of its own
with the name `recovery`; it takes no other one, since it deletes files there. "Delete my data"
takes them too: in the uninstaller on Windows, and in Maktab Setup on every system. The app says how a document becomes bytes and back.

```rust
use maktab_kit::recovery::{self, About, Kind, Made, Recovery};
use std::{path::Path, time::Duration};

// The ending never changes. `format` goes up when an older version of the app
// could not read what is in the copies.
const KIND: Kind = Kind { extension: "xlsx", format: 1 };

struct Document { text: String, edits: u64, about: About, recovery: Option<Recovery> }

// At the start of a window; `file` is the one it opens.
fn start(file: Option<&Path>) -> (recovery::Found, Option<Recovery>) {
    // `None` when the system names no place for the app's data.
    let Some(folder) = recovery::folder("Jadawel") else { return Default::default() };
    let mut found = recovery::found(&folder, KIND);     // before `start`
    found.only_of(file);                                // a window with a file offers only its copies
    (found, Recovery::start(&folder, KIND))             // `None` when it cannot be written
}

impl Document {
    // In a timer that runs every two seconds, while there is something unsaved.
    fn keep(&mut self) {
        let state = (self.edits, 0);
        let Some(recovery) = &mut self.recovery else { return };
        if recovery.is_due(state) {
            let text = &self.text;
            recovery.copy(state, self.about.clone(), || {
                let text = text.clone();                // on this thread
                move || Ok(Made { bytes: text.into_bytes(), lost: None })   // beside it
            });
        }
    }
    // At the end of the session. Whether nothing is missing.
    fn keep_now(&mut self, left: Duration) -> bool {
        let Some(recovery) = &mut self.recovery else { return false };
        let text = self.text.clone();
        recovery.copy_now((self.edits, 0), self.about.clone(), left, || {
            move || Ok(Made { bytes: text.into_bytes(), lost: None })
        })
    }
    // After a save that worked: `state` is what it wrote.
    fn saved(&mut self, state: recovery::State) {
        if let Some(recovery) = &mut self.recovery { recovery.saved(state, (self.edits, 0)) }
    }
}
```

- **Never give up because the ordinary save would.** When the strict writer refuses, write what is
  on screen as a new file and name in `lost` what that lacks. The app then says so after the restore.
- Call `saved` right after a save that worked, with the state that it wrote: what was typed while it
  ran is not in the file and keeps its copy. Call `clear` after Discard, and `finish` when the window
  closes.
- The copy is written beside the window's thread, at most every ten seconds, and less often when it
  takes long or is large. Keep what runs on the window's thread, the first closure, to a clone.
- Offer `found.offers[0]` in `RecoveredDialog`. Restore shows it as unsaved changes of its file and
  `adopt`s the copy, so that it stays until the work is saved. `about.stamp` tells whether that file
  changed since: with `store`, `Document::restored` asks before the first save replaces it.
- A copy that is on offer or belongs to an open window is locked, so no other window offers it. On a
  drive without file locks the process of that window counts instead: its copies wait until it has
  ended. Two computers that share such a drive for this folder do not see each other.
- **Every later version reads the copies of all older ones.** Keep a copy of each old format in the
  tests. A copy from a newer version is never touched; show `recovery::newer_text` when
  `found.newer` has any.

**`session`** (feature `winit`) hears about the end of the session:

```rust
use maktab_kit::session::Unsaved;

maktab_kit::session::install(
    &ui,
    |ui, left| keep_a_copy_now(ui, left),   // Recovery::copy_now; true when nothing is missing
    |ui| Unsaved::of(ui.get_dirty(), is_saving(ui) || print_window::busy(ui)),   // unsaved
    |ui| ui.get_asks_unsaved() || is_saving(ui) || print_window::busy(ui),       // closing
);
```

- Shutdown, restart, signing out and installers that close apps (the Restart Manager of Windows)
  write the copy at once. Call `copy_now`, also when the last copy is only seconds old: it writes
  only what changed since.
- **Then the app asks, when something is unsaved.** The system hears that the session cannot end yet,
  the window comes to the front and gets the request to close that its close button sends, so the
  app's own `on_close_requested` asks. Several windows ask one after the other. Without
  unsaved work nothing is held up.
- **A print job or a save that runs is no answer.** The app gets the request all the same, so
  `hold_close` asks whether to stop the job. When that is over and changes are left, the request comes
  once more, for the question about them. A question that the kit's request opened is not requested
  again. One that the person opened is, so asking twice has to be harmless.
- `unsaved` says whether closing now would lose or cut off something, in any tab or form of the
  window. That is more than the dirty flag: values that the app refused to apply, an open crop and a
  word that the input method has not finished count too. A plain `bool` means changes; `Unsaved::of`
  tells them from something that only runs, and Windows shows a line for that. Once the window agreed
  to close for an update it says `false`: those changes are saved or let go, and a window that takes
  no input would hold up the shutdown.
- `closing` says whether the window is still on its way to closing: its question is open, or one that
  follows it, such as "saving would lose something" or "the file changed", or the save or a print job
  runs. It has to be `true` as soon as `on_close_requested` returns. When it says `false` and the
  window is still there, the person goes on working, and the other windows are not asked. While
  `files::asking()`, for example in "Save as", the kit waits by itself.
- **A system window for files that the app opens without `files`**, for example with `rfd`, is unknown
  to the kit. It counts in both answers while it is open: in `closing`, and in `unsaved` as something
  that runs (`Unsaved::of(changes, panel_is_open)`), so that the question about changes comes once it
  is closed. One that only opens a file, with nothing unsaved, counts in neither: it must not hold up
  a shutdown. The request to close can come while it is open.
- **The app never goes on with the shutdown, and never stops it itself.** Windows shows its own screen
  first, with the app and one line of the kit; Cancel leads to the question, and "Shut down anyway"
  ends the app with its copy. After Cancel the shutdown is off, and the person chooses it again. On
  macOS the question stops the shutdown, and the person chooses it again too.
- That line is in the language of `settings`. An app without it calls `session::speak(arabic)`.
- Nothing asks when Windows ends the session by force, when a signal ends the app, and in a window
  that is not on screen: ask before hiding one with unsaved work. An installer that forces the close
  (`RmForceShutdown`) ends the app although it said no. Only the copy helps then. Linux has no way that works on every desktop: only the copy counts there.
- **All windows share three seconds** (`session::TIME`) for each message of the system. Windows sends
  two, and each has its own; `left` is less than a second when it ends the session by force. A signal on macOS or Linux leaves 14 seconds (`session::SIGNAL`). `left`
  is what remains; give it to `copy_now`. A window that finds nothing left has its last regular copy.
- The message can come in the middle of a command of the app. Reach the document with `try_borrow`:
  when it is borrowed, return `false`, and the last regular copy is what is left.
- **A copy that failed changes nothing about the answer.** The failure goes to standard error, and
  the other windows still write theirs, also when one panics (unless the app is built with
  `panic = "abort"`).
- Windows tells the window, and macOS the app. Where a desktop on Linux ends its apps with a signal,
  that counts too; where it only takes the display away, the last regular copy is what is left.
- On macOS it also catches Quit: see [Unsaved changes](#unsaved-changes). With several windows in one process Quit asks one after the other, and the first one in which the
  person keeps editing stops it there.
- It uses no `on_winit_window_event`: that one stays the app's, for [`drops`](#files-dropped-on-the-window).
- `examples/gallery/tests/session_end.rs` ends real programs this way on each system.

## Files dropped on the window

Slint keeps **one** filter for the native events of a window, and a second `on_winit_window_event`
replaces the first without a word. So the kit installs none. The app passes the events on to a
`Listener`, in the filter it has already, or in one like this when it has none:

```rust
use maktab_kit::drops::{Drag, Listener};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};

let drops = Listener::new(&ui, |ui, drag| match drag {
    Drag::Over(at) => { /* show what happens when the files are let go here */ }
    Drag::Left => { /* hide it again */ }
    Drag::Dropped(paths, at) => { /* open them, or put them where `at` is */ }
});
ui.window().on_winit_window_event(move |_, event| {
    if let WindowEvent::Focused(active) = event { /* what the app did here before */ }
    drops.hear(event);
    EventResult::Propagate
});
```

- Look for `on_winit_window_event` in the app first. There may be only one for each window.
- A drop opens a file like Open does: ask the same question about unsaved changes first, and ignore
  the drop while a dialog or a question is open.
- Read the files right away. Some programs delete theirs as soon as they have handed them over.
- `at` is the place in the window, from its left and top edge. It is `None` when the system does not
  say.
- This works on Windows, macOS and Linux with X11 or Wayland. On Wayland the source must offer
  local files as `text/uri-list`. Keep a button for choosing files as well.

## Recent files and the File menu

Turn on the `files` feature. The list is one file in the app's own data folder, `recent.json`: up to
ten files, pinned ones first, newest first. Only paths are stored, and nothing leaves the
computer. "Clear list" keeps the pinned files. Pass the folder that "Delete my data" removes, so that
the list goes with it.

```slint
import { FileMenu, MissingFile, OpeningFile, RecentFile, RecentFiles } from "@maktab-kit/kit.slint";
export { RecentFile, RecentFiles }   // and PaletteItem

// Inside the button that opens it, whose `clicked` calls `menu.show()`:
menu := FileMenu {
    y: 32px;
    commands: [{ id: 1, ar: "مستند جديد", en: "New document", keys: "Ctrl+N", enabled: true }];
    command(id) => { root.command(id); }
    closed => { /* focus the document again */ }
}
// Last in the window, over everything else:
if RecentFiles.opening != "": OpeningFile { width: 100%; height: 100%; }
if RecentFiles.missing != "": MissingFile { width: 100%; height: 100%; answered => { /* focus */ } }
```

```rust
// `data_folder()` is an Option<PathBuf>; with None the list lives in this window only.
let recent = maktab_kit::install_recent_files!(&ui, crate, data_folder(),
    |ui: &MainWindow, path: PathBuf| open_document(ui, &path));
// After a file really opened, and after it was saved under a new name:
recent.opened(&path);

// The system's own window. The answer comes later, on this thread.
use maktab_kit::files::{self, Answer, Ask};
let ask = Ask {
    title: "Open".into(),
    kinds: vec![("Documents".into(), vec!["docx".into(), "odt".into()])],
    folder: recent.folder(),
    many: true,
};
files::open(ui.window(), ask, move |answer| match answer {
    Answer::Files(paths) => { /* one or several */ }
    Answer::Cancelled => {}
    Answer::Unavailable => { /* a Linux desktop without one: ask for the path yourself */ }
});
```

Saving works the same way. The answer is only a path: the app writes the file, with its own checks.

```rust
use maktab_kit::files::Save;
let save = Save {
    title: "Save as".into(),
    kinds: vec![("Word document".into(), vec!["docx".into()])],
    folder: recent.folder(),
    name: "Report.docx".into(),
};
files::save(ui.window(), save, move |answer| match answer {
    Answer::Files(paths) => { /* paths[0]: the system asked before replacing a file */ }
    Answer::Cancelled => {}
    Answer::Unavailable => { /* ask for the path yourself */ }
});
```

- On Linux the system does not say which kind of file was chosen. When there are several and the user
  leaves the ending out, the window asks once more with the whole name in it.
- The system asks before a file is replaced. If the user leaves the ending out, the kit adds it,
  and asks again with the whole name when that file exists. An app whose writer refuses to
  overwrite has to allow it for the path this window gave.
- The list is read again each time the menu or the command field opens, so several windows and
  processes share it. Rows act on the file they show, even if the list changed meanwhile.
- `open` is called only for a file that is there. For one that is gone, `RecentFiles.missing` is set
  and `MissingFile` offers to remove it from the list. Return keeps it: its drive can be away.
- A drive can take a minute to answer. Until then `RecentFiles.opening` has the name of the file, and
  `OpeningFile` says so at the bottom of the window; an app with a status bar can show
  `RecentFiles.opening-text` there instead. If another file opens meanwhile, the late answer is
  dropped. A new document must end the wait too, or the file opens over it a minute later: the app
  calls `recent.stop()` there. After "Save as" it calls `recent.saved(path)`, not `opened`: that
  does not end the wait.
- Each time the menu or the command field opens, the files are looked for beside the window. A row
  says "Not found" (`gone`) only after its drive has answered.
- A file under the system's folder for temporary files, or on Windows under the one of Outlook's
  attachments (`INetCache`), is not listed. Tests have their files there: they call `maktab_kit::recent::stand_in_temporary(folder)`
  before the window is made, and `files::stand_in_disk` to play a slow drive.
- `TitleBar` puts the files after the app's commands. They take the ids from
  `RecentFiles.first-command` (9300) on; set another start if the app uses those. A command field
  of the app's own calls `RecentFiles.commands(found, query, RecentFiles.first-command)` and
  `RecentFiles.run(id)`.
- Tests call `files::stand_in` and `files::stand_in_save` to answer instead of the system's
  windows, and give a temporary folder for the list.
- On Linux the window comes from the desktop portal, or from `zenity`. A failed window and a
  closed one give the same empty answer there; an empty answer within 0.4 seconds counts as
  unavailable.

## Icons, buttons, states and tooltips

Every toolbar, ribbon, side-rail, status-bar, dialog-secondary and list-row
control is a drawn icon with a tooltip, never a text label. The tooltip is the
button's name and nothing else ("Save", not "Save (Ctrl+S)." or a sentence): no
shortcut, no explanation, no full stop. Give an `IconButton` that one name as
`text`; it is its accessible name too, and `shortcut` goes to screen readers
only. The tooltip appears on hover after `TooltipState.delay` (600ms) and at
once on keyboard focus, and hides on leave, blur, a press and Esc. A primary
action may keep its label (`IconLabelButton`).

The window needs one `TooltipLayer`, last (see the window above). Exactly one
bubble shows at a time; it sits below the control, or above it near the bottom
edge, lines up with the control's start edge (right in Arabic), or its end edge
near the far side, and always stays inside the window. Long text wraps at
280px. The title bar follows the same rule: save, theme and language are
`IconButton`s ("Save", "Switch dark and light appearance", "Switch to
English"/"التبديل إلى العربية"), the theme icon shows the sun in dark mode and
the moon in light mode (both buttons give way to the gear once the app adopts Settings), and
the saved state is a `StateIcon` whose tooltip and
accessible name are "Saved on this device" or "Unsaved changes". The app
name, switcher, file name and command field keep their text.

```slint
import {
    IconButton, IconLabelButton, StateIcon, StateKind, Icon, Tooltip, Accents,
    EditIcons, NavIcons, FormatIcons, MailIcons, AppIcons,
} from "@maktab-kit/kit.slint";

HorizontalLayout {
    spacing: 4px;
    // Primary action keeps its label, which is its name: no tooltip.
    IconLabelButton { icon: EditIcons.new; label: "New"; shortcut: "Ctrl+N"; primary: true; clicked => { ... } }
    // Icon-only: "Delete" is the tooltip and the accessible name.
    IconButton { icon: EditIcons.delete; text: "Delete"; shortcut: "Del"; destructive: true; clicked => { ... } }
    // A toggle: each press flips `checked`.
    IconButton { icon: FormatIcons.bold; text: "Bold"; shortcut: "Ctrl+B"; checkable: true; checked <=> root.bold; }
    // Mirrored in Arabic because it points along the reading direction.
    IconButton { icon: NavIcons.next; text: "Next page"; directional: true; size: 32px; }
    IconButton { icon: MailIcons.send; text: "Send"; primary: true; directional: true; }
    IconButton { icon: EditIcons.refresh; text: "Refresh"; enabled: false; }   // still shows its tooltip
    // States: coloured by the status tokens, tooltip = accessible name.
    StateIcon { state: StateKind.offline; }                                   // "Offline" / "غير متصل"
    StateIcon { state: StateKind.error; text: "Could not reach the server"; }
    StateIcon { state: StateKind.loading; }                                   // turns, unless reduced motion
    StateIcon { state: StateKind.custom; icon: MailIcons.flag; color: Accents.shara2e7; text: "Flagged"; }
}
```

- **`IconButton`**: `icon`, `text`, `shortcut`, `enabled`, `checkable`/`checked`, `destructive`,
  `primary`, `directional`, `size` (28px or 32px; icons 16px or 20px). Tab reaches it,
  Return and Space press it, the focus ring shows on focus. Its focus scope lies under its
  `TouchArea`, so a click always lands. Out: `tooltip`, `has-focus`, `hovered`, `tooltip-showing`,
  `drawn` (the path drawn now). `focus-button()` moves focus to it.
- **`Field`**: a line of text to type in (a `TextInput` without a frame). Selected text is
  readable in both themes. An app with an input of its own can use `Tokens.selection-ink` and
  `Tokens.selection-background`, and for words on the accent `Tokens.on-accent`.
- **`IconLabelButton`**: `icon`, `label`, optional `tooltip` and `shortcut`, `primary`, `destructive`,
  `enabled`, `directional`, `size`. The accessible name is the label. `tooltip`, only for a fuller
  name, and `shortcut` are its accessible description.
- **`StateIcon`**: `state` (`StateKind`: `enabled`, `disabled`, `loading`, `error`, `warning`,
  `needs-permission`, `reconnect`, `conflict`, `unsupported`, `synced`, `syncing`, `offline`,
  `saved`, `unsaved`, `locked`, `signed`, `custom`), optional `text`, `icon`, `color`,
  `size` (16px or 20px), `focusable`. Default texts are in `KitText.state-*`, in Arabic and English.
  The spinner is drawn from the animation clock (the software renderer cannot rotate a path) and
  stands still when `Tokens.reduced-motion` is set.
- **`Icon`**: draws one `IconShape` at any size with the 1.5px stroke; `directional` mirrors it in
  Arabic.
- **`Tooltip`**: gives any other control a tooltip. Put it inside the control, filling it:
  `Tooltip { width: 100%; height: 100%; text: "…"; hovered: area.has-hover; focused: fs.has-focus; }`;
  call its `dismiss()` on Esc and `hide()` on press.

### The icon set

For a toolbar, an `IconButton` also draws any of the image icons (`Icons`, below) in its own
colours: `IconButton { picture: Icons.help; text: "Help"; }`.

Vector paths on a 20×20 grid, drawn with a 1.5px round stroke at 16px or 20px, one file
per group in `ui/icons/`. Each icon is an `IconShape { path, mirrored }`; only directional
icons have `mirrored`.

| Group | Icons |
| --- | --- |
| `EditIcons` | new, edit, duplicate, delete, refresh, move-up, move-down, play (test), toggle-on, toggle-off, filter, sort, copy, rotate-cw, rotate-ccw, undo, redo, grip (drag handle), crop, merge |
| `NavIcons` | first-page, previous, next, last-page, expand, collapse, single-page, thumbnails |
| `FormatIcons` | bold, italic, underline, strikethrough, align-start, align-center, align-end, justify, paragraph-rtl, paragraph-ltr, bullets, numbering, transparent, grayscale, margins, behind (behind the content), tile (repeated over the page) |
| `InsertIcons` | table, image, link, shape, text-box, comment, blank-page, stamp, page-numbers, label, decision, curved-connector, guides |
| `MailIcons` | mail, reply, reply-all, forward, archive, flag, pin, mark-read, mark-unread, attach, send, print |
| `AppIcons` | settings, zoom-in, zoom-out, present, export, import, share, lock, sign, account, reconnect, info, warning, error, check, sidebar, inspector, sun, moon, night-paper, dark-page, white-page, language, save, save-incremental, save-compact, unlock, reader, organize, close, file, open |
| `StateIcons` | enabled, disabled, loading, loading-still, error, warning, needs-permission, reconnect, conflict, unsupported, synced, syncing, offline, saved, unsaved, locked, signed, shield-check, shield-unverified, shield-alert, read-only |

Directional (mirrored in Arabic): toggle-on/off, first-page, previous, next, last-page,
align-start, align-end, bullets, numbering, reply, reply-all, forward, send, undo, redo,
sidebar. Rotation turns the same way in any language, so rotate-cw and rotate-ccw never mirror.

The 20×20 `AppIcons.sun`, `moon`, `save`, `close` and `EditIcons.undo`, `redo` match the
kit's other icons; the 24×24 `IconPaths` versions stay for the window buttons and older code.

**Adding an icon:** add `out property <IconShape> name: { path: "…" };` to its group file and
a `{ name: "name", icon: name }` row to the group's `all` (the gallery lists `all`). For a
directional icon also give `mirrored`; `cargo test` (`tests/icons.rs`) checks that it is the
exact left-right flip, and its failure message prints the value to paste. A new group is a new
file in `ui/icons/`, exported from `ui/kit.slint` and shown in the gallery.

## Printing and "Save as PDF"

`print/` is the crate `maktab-print`: a PDF writer that keeps text as text, the printers of
Windows, macOS and Linux, and the state behind the print window. The kit's `print` feature joins
it to `ui/print.slint`. It lives here, and not in one of the apps, because all five document
apps need the same three parts; it is a crate of its own, without Slint, so that the wasm32 crates
of the apps can use the writer (`default-features = false`).

One PDF is what is saved, previewed and printed, so the three cannot differ. An app draws its
pages on a `Canvas`, with the glyphs it already shaped and the letters each stands for:

```rust
use maktab_kit::print::{Cancel, Pages, Printout, Result, Setup, Source, compose, pdf::Canvas};

maktab_kit::print_window!(EditorWindow); // beside slint::include_modules!()

struct Paper(Document); // the document as it was when the window opened
impl Source for Paper {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        // Lay out for setup.margins and setup.options, then:
        compose(&info, &pages, setup, cancel)
    }
}

// Ctrl+P
print_window::open(&ui, Config::new(arabic, title), Arc::new(Paper(document)), print_window::Hooks {
    suggest: Box::new(|ui| folder.join("Report.pdf")),
    closed: Box::new(|ui, outcome| { /* focus the document, tell what was done */ }),
    ..Default::default()
});

// In on_close_requested, before the question about unsaved changes:
if print_window::hold_close(&ui) { return CloseRequestResponse::KeepWindowShown; }
```

```slint
export { PrintState, PrintRow, PrintRowKind }
// Over the document, before the TooltipLayer:
if PrintState.open: PrintPanel { y: 40px; width: parent.width; height: parent.height - 40px; }
```

- **Text** is written in reading order for search and copy, Arabic too: each glyph has its letters
  (ToUnicode, or ActualText), and right-to-left runs are marked. Fonts are embedded as subsets; one
  whose license forbids it is drawn as shapes.
- **Links** are only `http`, `https` and `mailto`.
- **Windows** gets each page as pictures of its ink at up to 600 dots to the inch, since its
  printers take no PDF. Each sheet is printed on paper of its own size where the printer has it.
- **macOS and Linux** get the PDF itself, through CUPS. A job has one paper there, that of its
  first sheet, or the usual one of the printer if it does not have that. A larger sheet, such as
  one of A3 in a document of A4, becomes smaller to fit; the others keep their size, and the print
  window says so.
- **A running job** shows the page it is at on Windows. Closing the print window asks before it
  stops the job, or a PDF that is not saved yet, and `print_window::hold_close` asks the same when
  the app is to close. After `Outcome::Stopped`, tell the user that some pages may already have
  been printed.
- **The language** is that of the window, `Tokens.rtl`. When it changes in Settings while the print
  window is open, all of its words change too, and the choices and a running job go on.
- **Saving** asks with `files::save`. In a test, `files::stand_in_save` answers for it.
- **Choices of one app** (gridlines, slides per page) are `Config::extras`; they come back in
  `Setup::options`.
- **A choice that fits the document to a number of sheets** is named in `Config::fits`. It and the
  scale are one decision: picking one takes back the other, and going back to its first option
  brings back the scale from before.
- **What the user should know** before printing, such as what is not on these pages, goes in
  `Printout::notes`, in English and Arabic. The window shows it above its buttons, and long notes
  scroll. Only what could not be drawn is shown as an error: `Printout::partial`, and whatever
  `Source::look` finds.
- **What only a closer look tells**, such as a picture that cannot be decoded, comes from
  `Source::look`, so that it does not delay the preview. It runs in the background once the preview
  is shown, from the sheet on screen on. It hands what it found so far to a callback, with the
  numbers of the pages, and the window adds that to the notes at once. Print and Save as PDF wait
  for the look. When it finds something new then, nothing is printed or saved yet: the window shows
  it, and the user prints or saves again to do it anyway. They wait at most ten seconds. Then the
  window says that not all pages are checked yet, and when the look fails, that not all could be
  checked. That nothing was printed or saved yet stays on screen until the user asks again or
  changes a choice, also when the look ends well later. Closing the window or changing a choice
  stops the look.
- **Pages that may be printed but not saved** say why in `Printout::paper_only`. Save as PDF is off
  then, and the window shows the reason. It is made anew with every choice, so an app can offer a
  switch that allows it. This only turns off Save as PDF; it is no protection. On Windows, printers
  known to make a file (those on the ports `PORTPROMPT:`, `FILE:`, `XPSPORT:` and `NUL:`, on a path
  such as `C:\out.prn`, or on a local port that starts with PDF or ends in `.pdf`) refuse these pages with a message. Other printers of that
  kind, and all of them on macOS and Linux, still take them.
- **The document rests** while the window is open: give the title bar an empty list of commands,
  and do nothing in the app's own save, print and focus functions while `PrintState.open`.
  `print_window::open` does nothing while it is open. An update started from another window waits
  while `print_window::busy(&ui)`, and calls `print_window::dismiss(&ui)` before its own question.
- **Tests** never reach a printer: `Hooks::printers` takes one that only takes notes, and
  `print/tests/printer.rs` runs only where CI has set up a printer that writes files.
- PDF files are not tagged for screen readers yet.

## Upgrading to 0.9.44

- `session::install` takes one more closure, third of four: whether the window has unsaved work. The
  app does not compile without it:

  ```rust
  use maktab_kit::session::Unsaved;

  maktab_kit::session::install(
      &ui,
      |ui, left| ui.invoke_keep_now(left.as_millis() as i64),
      |ui| Unsaved::of(ui.get_dirty(), is_saving(ui) || print_window::busy(ui)),   // new
      |ui| ui.get_unsaved_open() || is_saving(ui) || print_window::busy(ui),
  );
  ```

- `is_saving` stands for the app's own save, from the answer to its end, with an open "Save as" window
  and every question that follows. The kit sees "Save as" by itself when it comes from `files`.
  A panel that the app opens with `rfd` or in another way has to count in both closures.
- `closing`, the last closure, has to be `true` as soon as `on_close_requested` returns with an open
  question. Otherwise the kit takes it that the person went back to work.
- `unsaved` includes what the app refused to apply, such as invalid values, an open crop or a half
  composed word, and not only the dirty flag. It is `false` once the window agreed to an update.
- **Ask before hiding a window with unsaved work.** One that is not on screen is not asked at the end
  of the session, and has only its copy.
- **The request to close can come at any time**: while the question is open, while a job runs, or
  while the window waits for something. Show the same question again, and take the request for no
  answer: closing twice must not stop anything that the first time only warned about.
- With unsaved work, shutdown, restart, signing out and installers now lead to the app's own question
  on Windows and macOS: see [When the app or the computer stops](#when-the-app-or-the-computer-stops).
- Look at everything else that ends the app, such as `quit_event_loop` and the request of a setup: it
  goes through `window::act(&ui, "close")`, or asks itself, while something is unsaved. A hint is no
  question.

## Upgrading to 0.9.43

- Nothing has to change in the apps. Maktab Setup now installs the selected apps at the same time,
  so an app's setup can run beside the setups of the others: it may change only what belongs to its
  own app, and has to lock anything that all apps share.

## Upgrading to 0.9.42

- Nothing has to change, and nothing looks different. `TitleBar` and `PlainTitleBar` have a new
  property, `graphic`: see [A picture behind the title bar](#a-picture-behind-the-title-bar). For the
  app's cashmere, import its file and give it to the bar.
- `IconButton`, `IconLabelButton`, `StateIcon`, `Action`, `WindowButtons` and `PlainTitleBar` have a
  new property, `bar-ink`; `TitleBar` and `PlainTitleBar` have `graphic`. A component of an app that
  inherits one of them and has a property of that name gives its own another name.

## Upgrading to 0.9.41

- Nothing has to change. `keep` of `session::install` can now get more time than `session::TIME`: up to
  `session::SIGNAL` when a signal ends the app.
- The note beside a copy says which copy it is for. Older versions of an app still read it.

## Upgrading to 0.9.40

- Nothing has to change. An app with pages that need a closer look, such as pictures that may not be
  readable, implements `Source::look`: see [Printing and "Save as PDF"](#printing-and-save-as-pdf).
- `Canvas::picture` and `Canvas::pixels` now draw turned and scaled pictures smoothly. Enlarged pixel
  art, such as a QR code, stays sharp: at most 256 pixels on each side and 64 colours, with each
  pixel at least one point large on the page, or half a point with only two colours.

## Upgrading to 0.9.39

- Nothing has to change. An app that can lose work calls `session::install` and uses the feature
  `recovery`: see [When the app or the computer stops](#when-the-app-or-the-computer-stops).
- An app that shows `RecoveredDialog` exports `RecoveredAnswer` from its `.slint`.

## Upgrading to 0.9.38

- Nothing has to change. `update::handoff::verify_authenticode_not_revoked` is new: it also needs an
  answer that no certificate is revoked. Maktab uses it for its own update only.

## Upgrading to 0.9.37

- Nothing has to change. Every app that saves documents should take it soon: on a Mac, saving on a
  USB stick failed with exFAT, and with FAT32 it moved the document to another name.

## Upgrading to 0.9.36

- `print::Printout` has two new fields, `notes` and `paper_only`, and `print::Config` has `fits`. An
  app that writes out all fields of a `Printout` adds `..Printout::default()`, or `notes: Vec::new()`
  and `paper_only: None`.
- See [Printing and "Save as PDF"](#printing-and-save-as-pdf) for what the document does while the
  print window is open, and for updates that are started from another window.

## Upgrading to 0.9.35

- `UnsavedDialog` replaces the app's own question about unsaved changes: see
  [Unsaved changes](#unsaved-changes). The app exports `FileNames` from its `.slint` and calls
  `install_unsaved!`. Nothing changes for an app that does not use it.
- For an app that already tried it from the branch: `install_unsaved!` replaces connecting
  `on_short`; `UnsavedOccasion.new-file`, `number` and `count` are new and optional; clicks wait
  500 ms, so tests that click have to wait too.

## Upgrading to 0.9.34

- Nothing has to change. Printing is the new feature `print`: see
  [Printing and "Save as PDF"](#printing-and-save-as-pdf).
- An app that turns it on uses `library-notices` of this version or later. Older ones do not have
  the license of the PDF library.

## Upgrading to 0.9.33

- A click on an empty place no longer brings the focus to `ChromeKeys`, so the app's own shortcuts
  go on. An app where such a click is to end typing calls `focus()` in a `TouchArea`, as the gallery
  does.

## Upgrading to 0.9.30

- Ctrl and an arrow stop where a word starts on Windows and Linux, in every `Field` and in text
  that goes by `caret::step_word`. A test of an app that presses them expects other places there
  than on macOS.
- In an Arabic line each press by words moves the caret to the side of the arrow, also beside a
  number, on every system. Before a number it stops at the end of the word before.
- Ctrl with Backspace or Delete in a `Field` deletes to where a word starts, in the order of the
  text. Beside a number in an Arabic line Ctrl with an arrow stops elsewhere. A text input of the
  app's own asks `CaretKeys.word-to-delete(...)`, selects up to there and returns `reject`.
- `caret::spot` puts the caret right after something that no letter stands for, such as a picture
  that floats, at its place and no longer after the next letter. An app whose rows have the marks
  of lists among their letters adds `Rows::blank`: where the caret is in an item without text.

## Upgrading to 0.9.28

- Add `if RecentFiles.opening != "": OpeningFile { … }` beside `MissingFile`, or show
  `RecentFiles.opening-text` in the status bar.
- A test that expects its files in the recent files and has them in a temporary folder calls
  `maktab_kit::recent::stand_in_temporary` first.
- In `MissingFile` Return keeps the file. A test that removed it with Return presses Tab before.
- `RecentFile` has two more fields, `gone` and `opening`.
- Call `recent.stop()` for a new document. A file on a slow drive would open over it otherwise.
- Call `recent.saved(path)` instead of `opened` after "Save as".

## Upgrading to 0.9.27

- An app that calls `install_settings!` or `install_help!` exports one more global from its
  `.slint`: `CaretKeys`. Without it the build stops with "cannot find `CaretKeys`".
- A `Field` that sets `key-pressed` works as before, without the new rules for the arrows, Home and
  End. Call that handler `pressed` to have both.

## Upgrading: tooltips are names

- The tooltip and accessible name of an `IconButton` are its `text` alone. A test that looked for
  "Delete (Del)" looks for "Delete"; the shortcut is the accessible description.
- `KitText.save-hint` is "Save".
- An `IconLabelButton` has a tooltip only when `tooltip` is given.

## Upgrading to 0.5

Nothing was removed and no default changed: an app moves to 0.5 by changing the tag, and looks
exactly as it did with 0.3.0. Every `Tokens` value, the accent, the start-up state (dark,
Arabic), `titlebar-height` (40px) and the suite `TitleBar` are as they were. The `unchanged`
job in the kit's CI compares the gallery at `v0.3.0` with the new commit and allows no changed
pixel.

0.5 only adds: the Bareed-model parts and their theme, `BareedTheme` (see "The Bareed model").
They are opt-in, and today only Bareed uses them.

## Upgrading to 0.3

No API change: every `TitleBar` property and callback of 0.2 is still there, so an app moves
to 0.3 by changing the tag to `v0.3.0`.

- The quick save, theme and language controls are now icon buttons, and the saved state an
  icon. Their accessible names are unchanged (`KitText.save-hint`, `theme-hint`,
  `language-hint`, `saved`, `unsaved`), so tests that find them by name keep working. A test
  that looked for the visible words `KitText.save`, `theme` or `language` must use those
  names instead; the three strings stay in `KitText` for apps that show them elsewhere.
- The saved-state icon is a Tab stop, so keyboard users can read its tooltip.
- 36 icons Wathaeq drew for itself are now in the shared groups (see the table above).
  Wathaeq's `numbering` (page numbers) is `InsertIcons.page-numbers`, as `FormatIcons.numbering`
  is the numbered list; its `arrow-up` and `arrow-down` are `EditIcons.move-up` and `move-down`.

## Releasing an app

Every app releases through the kit: a signed per-user Windows setup, macOS and
Linux archives, `SHA256SUMS.txt` and the GitHub release, from one small
`.github/workflows/release.yml` in the app. Adopting it is two new files and a
version bump; see [docs/RELEASING.md](docs/RELEASING.md). In-app updates are a
later step: for now people download the newer setup.

## Gallery and checks

`examples/gallery` is a small window that uses the kit exactly as an app does (its `build.rs` is
the snippet above).

```sh
cargo run -p maktab-kit-gallery                       # the window
cargo run -p maktab-kit-gallery --bin screenshots -- out   # PNGs, no window opened
cargo run -p maktab-kit-gallery --bin bareed_shots -- out  # the Bareed model, in BareedTheme
cargo run -p maktab-kit-gallery --bin graphic_shots -- out  # the title bars with cashmere and a test picture
cargo run -p maktab-kit-gallery --bin file_menu_shots -- out  # the File menu and the recent files
cargo run -p maktab-kit-gallery --bin unsaved_shots -- out  # the question about unsaved changes
cargo run -p maktab-kit-gallery --bin settings_shots -- out  # Settings, and the title bar with the gear
cargo run -p maktab-kit-gallery --bin help_shots -- out  # help with a sample guide
cargo test --workspace
```

`examples/gallery/tests/titlebar.rs` drives the real title bar with pointer and key events
through the window event API, in Arabic and English: every control, Ctrl+K, palette keyboard
navigation, double-click right after a click elsewhere, drag, edge resize, zone placement at
several widths, and the Snap Layouts rectangle.

`examples/gallery/tests/titlebar_graphic.rs` measures the drawn pixels of the bars with a graphic:
repeats without a seam at several scales, from the start edge in both directions, the mirrored
picture, the same pixels as before without one, and the contrast of all text, icons, borders, focus
rings, hover and pressed states over pure black and white with every accent, and over every cashmere.
It also checks that an app gets only its own cashmere, that `Tokens.bar-graphics` turns everything
off, and that a bar at rest and typing below it draw nothing in the bar.

`examples/gallery/tests/controls.rs` does the same for the icon controls, with the testing
backend's mock clock: the hover delay, focus showing the tooltip at once, Esc, one bubble at a
time, every button's accessible name against its tooltip, clicks, toggles, disabled buttons,
edge flipping in all four corners in both directions, wrapping, state icons, the spinner and
reduced motion, and mirroring. `tests/icons.rs` checks the icon files.
`titlebar.rs` also checks that save, theme, language and the saved state are icons whose
tooltip is their accessible name.

`examples/gallery/tests/settings.rs` drives the adopted Settings: the gear, `Ctrl+,`, the command,
each choice in every window, the keyboard in both directions, a change by another app, and a file
that cannot be written. `tests/shared_settings.rs` runs several real processes on the shared file:
writing at once, one that ends in the middle, a damaged, a locked and a newer file, and an older
app beside it. `settings_shots` also fails when adopting Settings changes any pixel but the two
title bar buttons.

`tests/guide.rs` checks the guide's reader, the search and each mistake that stops a build;
`examples/gallery/tests/help.rs` drives the help window with the sample guide in
`examples/gallery/docs/guide`.

The screenshots include each tooltip near each window edge, in Arabic and English, dark and
light, the title bar's save, theme, language and saved-state tooltips, and the gallery at
twice the pixels.

## Licence

MPL-2.0. The Alexandria UI font is under the SIL Open Font License 1.1: see
`ui/fonts/Alexandria-OFL.txt` and `ui/fonts/Alexandria-UI-NOTE.md`. The image icons listed in
`ui/icons/tabler.txt` are adapted from [Tabler Icons](https://github.com/tabler/tabler-icons)
under the MIT licence: see `ui/icons/tabler-LICENSE.txt`. An app that shows them includes that
notice with its other third-party notices.
