# Maktab-Kit

Shared desktop chrome for the Maktab apps (Nosos, Jadawel, Shara2e7, Wathaeq, Rosoom, Bareed).
Everything that is the same in every app lives here once:

| Part | Where |
| --- | --- |
| Design tokens (`Tokens`, dark and light, one `dark` switch), the seven app accents (`Accents`) | `ui/tokens.slint` |
| The 40px title bar (`TitleBar`): app switcher, quick save, title with rename, saved state, command field, theme and language pills, window buttons | `ui/titlebar.slint` |
| Ctrl+K anywhere in the window (`ChromeKeys`), edge and corner resize (`ResizeFrame`) | `ui/titlebar.slint` |
| Line icons the UI font lacks (`IconPaths`, `Glyph`) | `ui/icons.slint` |
| Chrome strings in Arabic and English (`KitText`) | `ui/strings.slint` |
| The Alexandria UI font and its licence, registered by importing the kit | `ui/fonts/` |
| The seven suite icons, unchanged from each app's logo | `ui/icons/suite/` |
| Move, resize, minimize, maximize, close, double-click pairing | `src/window.rs` |
| Finding and launching the other suite apps | `src/suite.rs` |
| The command field's filter | `src/commands.rs` |
| Windows 11 Snap Layouts on the custom maximize button | `src/snap.rs` |

The kit invents nothing app-specific: the app gives its id, title, saved state, which optional
parts to show, its own commands and the callbacks.

It is for an app's **desktop UI crate only**. Never add it to a crate that builds for wasm32.

## Adding it to an app

### 1. `Cargo.toml` of the desktop UI crate

```toml
[dependencies]
maktab-kit = { git = "https://github.com/Hamza-Labs-Core/Maktab-Kit", tag = "v0.1.0" }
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
}
```

`Tokens.rtl` is the chrome language (true: Arabic, right to left). Set it from the app's own
language setting. `Tokens.dark` switches the whole chrome.

### 4. Wire it in Rust

```rust
use maktab_kit::{App, commands, snap, suite, window};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

const APP: App = App::Rosoom;

let ui = AppWindow::new()?;
ui.global::<Tokens>().set_accent(APP.accent());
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

## Gallery and checks

`examples/gallery` is a small window that uses the kit exactly as an app does (its `build.rs` is
the snippet above).

```sh
cargo run -p maktab-kit-gallery                       # the window
cargo run -p maktab-kit-gallery --bin screenshots -- out   # PNGs, no window opened
cargo test --workspace
```

`examples/gallery/tests/titlebar.rs` drives the real title bar with pointer and key events
through the window event API, in Arabic and English: every control, Ctrl+K, palette keyboard
navigation, double-click right after a click elsewhere, drag, edge resize, zone placement at
several widths, and the Snap Layouts rectangle.

## Licence

MPL-2.0. The Alexandria UI font is under the SIL Open Font License 1.1: see
`ui/fonts/Alexandria-OFL.txt` and `ui/fonts/Alexandria-UI-NOTE.md`.
