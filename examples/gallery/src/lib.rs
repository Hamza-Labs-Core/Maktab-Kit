// SPDX-License-Identifier: MPL-2.0
//! The gallery window, wired the way an app wires the kit.
slint::include_modules!();

maktab_kit::print_window!(PrintSample);

use maktab_kit::{App, commands, snap, suite, window};
use slint::{ComponentHandle, ModelRc, VecModel};

/// The gallery stands in for the Maktab hub in the switcher.
pub const APP: App = App::Maktab;

/// Sample commands, as an app would list its existing ones.
pub fn sample_commands() -> Vec<PaletteItem> {
    [
        (1, "تراجع", "Undo", "Ctrl+Z"),
        (2, "إعادة", "Redo", "Ctrl+Y"),
        (3, "حفظ", "Save", "Ctrl+S"),
        (4, "تصدير PDF", "Export as PDF", ""),
        (5, "بحث في المستند", "Find in document", "Ctrl+F"),
        (6, "إدراج جدول", "Insert table", ""),
        (7, "تبديل المظهر", "Switch appearance", ""),
        (8, "التبديل إلى الإنجليزية", "Switch to Arabic", ""),
        (9, "تكبير العرض", "Zoom in", "Ctrl++"),
        (10, "تصغير العرض", "Zoom out", "Ctrl+-"),
    ]
    .into_iter()
    .map(|(id, ar, en, keys)| PaletteItem {
        id,
        ar: ar.into(),
        en: en.into(),
        keys: keys.into(),
    })
    .collect()
}

/// Connect the title bar to the kit's behaviour.
pub fn wire(ui: &Gallery) {
    ui.global::<Tokens>()
        .set_accent(ui.global::<Accents>().get_maktab());
    ui.global::<Tokens>()
        .set_reduced_motion(maktab_kit::motion::reduced());
    ui.set_app(APP.index());
    ui.set_commands(ModelRc::new(VecModel::from(sample_commands())));
    ui.set_installed(suite::installed_model(APP));

    let weak = ui.as_weak();
    ui.on_chrome(move |action| window::act(&weak.unwrap(), &action));
    ui.on_filter_commands(|items, query| {
        commands::filter(&items, &query, |c: &PaletteItem| {
            [c.ar.clone(), c.en.clone(), c.keys.clone()]
        })
    });
    let weak = ui.as_weak();
    ui.on_toggle_theme(move || {
        let ui = weak.unwrap();
        let tokens = ui.global::<Tokens>();
        tokens.set_dark(!tokens.get_dark());
    });
    let weak = ui.as_weak();
    ui.on_toggle_language(move || {
        let ui = weak.unwrap();
        let tokens = ui.global::<Tokens>();
        tokens.set_rtl(!tokens.get_rtl());
    });
    let weak = ui.as_weak();
    ui.on_save(move || weak.unwrap().set_saved(true));
    let weak = ui.as_weak();
    ui.on_rename(move |name| {
        let ui = weak.unwrap();
        ui.set_document(name);
        ui.set_saved(false);
    });
    let weak = ui.as_weak();
    ui.on_command(move |id| {
        let ui = weak.unwrap();
        let rtl = ui.global::<Tokens>().get_rtl();
        if let Some(c) = sample_commands().into_iter().find(|c| c.id == id) {
            ui.set_status(if rtl { c.ar } else { c.en });
        }
        match id {
            7 => ui.invoke_toggle_theme(),
            8 => ui.invoke_toggle_language(),
            3 => ui.invoke_save(),
            _ => {}
        }
    });
    ui.on_launch(|index| suite::launch(APP, index));
    snap::install(
        ui,
        snap::Hooks {
            rect: |ui: &Gallery| snap::ButtonRect {
                x: ui.get_maximize_x(),
                y: ui.get_maximize_y(),
                width: ui.get_maximize_width(),
                height: ui.get_maximize_height(),
            },
            state: |ui: &Gallery, hovered, pressed| {
                ui.set_maximize_hovered(hovered);
                ui.set_maximize_pressed(pressed);
            },
            toggle: |ui: &Gallery| ui.invoke_chrome("maximize".into()),
            covered: |_| false,
        },
    );
}

/// Give the gallery the shared Settings window, as an app adopts it. Apart
/// from [`wire`], so that the pictures of an app that has not adopted it can
/// still be compared with the older kits.
pub fn adopt_settings(ui: &Gallery) {
    maktab_kit::install_settings! {
        ui: ui,
        app: APP,
        types: crate,
        window: GallerySettings,
        applied: |ui: &Gallery, look: &maktab_kit::settings::Look| ui.set_followed_page(look.page),
        opened: |settings: &GallerySettings| settings.set_autosave(true),
    }
}

/// The sample guide in `docs/guide`, checked and embedded by `build.rs`.
pub static GUIDE: maktab_kit::guide::Source = include!(concat!(env!("OUT_DIR"), "/guide.rs"));

/// Give the gallery the shared help window. `online` gets the address of
/// "Open online"; an app gives its own way to open a link.
pub fn adopt_help(ui: &Gallery, online: impl Fn(&str) + 'static) {
    maktab_kit::install_help! {
        ui: ui,
        app: APP,
        types: crate,
        guide: &GUIDE,
        site: "https://maktab.hamzalabs.dev",
        online: online,
    }
}

/// A plain test picture for `TitleBar.graphic`: slanted stripes of black, white
/// and nothing. Black and white are the darkest and the lightest any picture
/// can be, so what stays readable on this one does so on every other. It fits
/// itself on all sides, with two pixels to a logical one at `tile_width`
/// [`TEST_TILE`]. `mirrored` slants the other way.
pub fn test_picture(mirrored: bool) -> slint::Image {
    const SIDE: u32 = 2 * TEST_TILE as u32;
    let mut picture = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(SIDE, SIDE);
    for (i, pixel) in picture.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i as u32 % SIDE, i as u32 / SIDE);
        let x = if mirrored { SIDE - 1 - x } else { x };
        *pixel = match (x + y) / 8 % 4 {
            0 => slint::Rgba8Pixel::new(0, 0, 0, 255),
            2 => slint::Rgba8Pixel::new(255, 255, 255, 255),
            _ => slint::Rgba8Pixel::new(0, 0, 0, 0),
        };
    }
    slint::Image::from_rgba8(picture)
}

/// How wide the test picture is on screen, in logical pixels.
pub const TEST_TILE: f32 = 64.;
