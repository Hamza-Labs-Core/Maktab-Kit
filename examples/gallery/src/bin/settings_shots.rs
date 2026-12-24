// SPDX-License-Identifier: MPL-2.0
//! The approved pictures of the shared Settings, drawn with the software
//! renderer without opening a window:
//! `cargo run -p maktab-kit-gallery --bin settings_shots -- <folder>`.
//!
//! - `titlebar-<language>-<theme>-before.png` and `-after.png`: the gallery
//!   before and after it adopts Settings. This fails when the two differ
//!   anywhere but where the theme and language buttons were: an app that
//!   adopts Settings gets the gear there, and nothing else changes.
//! - `settings-<language>-<theme>@2x.png`: the Settings window, and
//!   `-not-saved`, `-focus` and `-white-pages` for its other states. These
//!   have a section of the app and the updates; `-shared-only` has neither.
//!   Each is as tall as the window makes itself.
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit::settings;
use maktab_kit::shared::{Choices, Language, Store, Theme};
use maktab_kit_gallery::{
    Gallery, GallerySettings, KitText, MaktabSettings, Tokens, adopt_settings, wire,
};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, Rgb8Pixel};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const WIDTH: u32 = 1440;
const HEIGHT: u32 = 900;

/// Every window it was asked for, in order.
#[derive(Clone, Default)]
struct Headless(Rc<RefCell<Vec<Rc<MinimalSoftwareWindow>>>>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        self.0.borrow_mut().push(window.clone());
        Ok(window)
    }
}

struct Picture {
    pixels: Vec<Rgb8Pixel>,
    width: u32,
}

fn draw(window: &MinimalSoftwareWindow) -> Picture {
    slint::platform::update_timers_and_animations();
    let size = window.size();
    let mut pixels = vec![Rgb8Pixel::default(); (size.width * size.height) as usize];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, size.width as usize);
    });
    Picture {
        pixels,
        width: size.width,
    }
}

fn save(picture: &Picture, path: &Path) {
    let height = picture.pixels.len() as u32 / picture.width;
    let file = std::fs::File::create(path).expect("create picture");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), picture.width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = picture
        .pixels
        .iter()
        .flat_map(|p| [p.r, p.g, p.b])
        .collect();
    encoder
        .write_header()
        .and_then(|mut w| w.write_image_data(&bytes))
        .expect("write picture");
    println!("{}", path.display());
}

/// The title bar button with this name: left, top, right, bottom.
fn button(ui: &Gallery, label: &str) -> [f32; 4] {
    let e = ElementHandle::find_by_accessible_label(ui, label)
        .find(|e| {
            e.accessible_role() == Some(AccessibleRole::Button) && e.absolute_position().y < 40.
        })
        .unwrap_or_else(|| panic!("{label:?} in the title bar"));
    let (p, s) = (e.absolute_position(), e.size());
    [p.x, p.y, p.x + s.width, p.y + s.height]
}

/// How many pixels differ, and how many of them outside `allowed`.
fn difference(a: &Picture, b: &Picture, allowed: [f32; 4]) -> (usize, usize) {
    assert_eq!((a.width, a.pixels.len()), (b.width, b.pixels.len()));
    let mut found = (0, 0);
    for (i, _) in a
        .pixels
        .iter()
        .zip(&b.pixels)
        .enumerate()
        .filter(|(_, (a, b))| a != b)
    {
        let (x, y) = ((i as u32 % a.width) as f32, (i as u32 / a.width) as f32);
        found.0 += 1;
        let inside = x >= allowed[0] && y >= allowed[1] && x < allowed[2] && y < allowed[3];
        found.1 += usize::from(!inside);
    }
    found
}

fn choose(rtl: bool, dark: bool) {
    settings::change(Choices {
        language: Some(if rtl {
            Language::Arabic
        } else {
            Language::English
        }),
        theme: Some(if dark { Theme::Dark } else { Theme::Light }),
        ..Choices::default()
    });
}

fn main() {
    let folder = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&folder).expect("picture folder");
    let platform = Headless::default();
    slint::platform::set_platform(Box::new(platform.clone())).expect("platform");

    let ui = Gallery::new().expect("gallery");
    wire(&ui);
    ui.show().expect("show");
    let tokens = ui.global::<Tokens>();
    tokens.set_reduced_motion(true);
    let main_window = platform.0.borrow()[0].clone();
    main_window.set_size(slint::PhysicalSize::new(WIDTH, HEIGHT));

    let cases = [
        ("arabic-dark", true, true),
        ("arabic-light", true, false),
        ("english-dark", false, true),
        ("english-light", false, false),
    ];
    let mut before = Vec::new();
    for (name, rtl, dark) in cases {
        tokens.set_rtl(rtl);
        tokens.set_dark(dark);
        let picture = draw(&main_window);
        save(
            &picture,
            &folder.join(format!("titlebar-{name}-before.png")),
        );
        let t = ui.global::<KitText>();
        let (a, b) = (
            button(&ui, &t.get_theme_hint()),
            button(&ui, &t.get_language_hint()),
        );
        let place = [a[0].min(b[0]), a[1], a[2].max(b[2]), a[3]];
        before.push((picture, place));
    }

    // In memory only: never this computer's own settings. The folder cannot
    // be made, which shows the note about it.
    let blocked = folder.join("blocked");
    std::fs::write(&blocked, "").expect("block the folder");
    settings::start_in(Some(Store::at(&blocked)), Choices::default());
    adopt_settings(&ui);
    let mut wrong = Vec::new();
    for ((name, rtl, dark), (old, place)) in cases.into_iter().zip(&before) {
        choose(rtl, dark);
        let new = draw(&main_window);
        save(&new, &folder.join(format!("titlebar-{name}-after.png")));
        let (changed, outside) = difference(old, &new, *place);
        println!("{name}: {changed} pixels changed, {outside} of them outside the two buttons");
        if changed == 0 || outside != 0 {
            wrong.push(name);
        }
    }

    ui.global::<MaktabSettings>().invoke_open();
    let window = settings::window::<GallerySettings>().expect("the Settings window");
    let surface = platform.0.borrow()[1].clone();
    surface.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2. });
    surface.dispatch_event(WindowEvent::WindowActiveChanged(true));
    surface.set_size(slint::PhysicalSize::new(2 * 580, 2 * 560));
    let state = window.global::<MaktabSettings>();
    let draw = |surface: &MinimalSoftwareWindow| {
        // The window follows what its sections need on the next turns.
        for _ in 0..4 {
            draw(surface);
        }
        let (tall, needed) = (surface.size().height as f32 / 2., state.get_needed());
        assert!((tall - needed).abs() < 1., "{tall} tall, needs {needed}");
        draw(surface)
    };
    for (name, rtl, dark) in cases {
        choose(rtl, dark);
        save(
            &draw(&surface),
            &folder.join(format!("settings-{name}-not-saved@2x.png")),
        );
        state.set_saved(true);
        save(
            &draw(&surface),
            &folder.join(format!("settings-{name}@2x.png")),
        );
        state.set_page(-1);
        save(
            &draw(&surface),
            &folder.join(format!("settings-{name}-white-pages@2x.png")),
        );
        state.set_page(1);
        window.set_own_sections(false);
        save(
            &draw(&surface),
            &folder.join(format!("settings-{name}-shared-only@2x.png")),
        );
        window.set_own_sections(true);
    }
    for _ in 0..2 {
        let text = slint::SharedString::from(Key::Tab);
        surface.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        surface.dispatch_event(WindowEvent::KeyReleased { text });
    }
    save(
        &draw(&surface),
        &folder.join("settings-english-light-focus@2x.png"),
    );
    let _ = std::fs::remove_file(blocked);
    assert!(
        wrong.is_empty(),
        "adopting Settings changed more than the two buttons: {wrong:?}"
    );
}
