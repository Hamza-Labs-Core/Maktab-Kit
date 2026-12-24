// SPDX-License-Identifier: MPL-2.0
//! Pictures of the shared help window with the sample guide, at
//! twice its size without opening a window:
//! `cargo run -p maktab-kit-gallery --bin help_shots -- <folder>`.
use maktab_kit::settings;
use maktab_kit::shared::{Choices, Language, Theme};
use maktab_kit_gallery::{Gallery, HelpWindow, MaktabHelp, adopt_help, adopt_settings, wire};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, Rgb8Pixel};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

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

impl Headless {
    /// The window made last, at twice this size.
    fn last(&self, width: u32, height: u32) -> Rc<MinimalSoftwareWindow> {
        let window = self.0.borrow().last().expect("a window").clone();
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2. });
        window.set_size(slint::PhysicalSize::new(2 * width, 2 * height));
        window
    }
}

fn save(window: &MinimalSoftwareWindow, path: &Path) {
    let size = window.size();
    let mut pixels = vec![Rgb8Pixel::default(); (size.width * size.height) as usize];
    // The first pass lays the page out; its timer then scrolls to a heading.
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
        window.request_redraw();
        window.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, size.width as usize);
        });
        std::thread::sleep(Duration::from_millis(5));
    }
    let file = std::fs::File::create(path).expect("create picture");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), size.width, size.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    encoder
        .write_header()
        .and_then(|mut w| w.write_image_data(&bytes))
        .expect("write picture");
    println!("{}", path.display());
}

fn main() {
    let folder = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&folder).expect("picture folder");
    let platform = Headless::default();
    slint::platform::set_platform(Box::new(platform.clone())).expect("platform");

    let ui = Gallery::new().expect("gallery");
    wire(&ui);
    ui.show().expect("show");
    let main_window = platform.last(1100, 420);
    // In memory only: never this computer's own settings.
    settings::start_in(None, Choices::default());
    adopt_settings(&ui);
    adopt_help(&ui, |_| {});
    let app = ui.global::<MaktabHelp>();
    app.invoke_open("".into());
    let window = settings::window::<HelpWindow>().expect("the help window");
    let surface = platform.last(940, 660);
    surface.dispatch_event(WindowEvent::WindowActiveChanged(true));

    for (name, rtl, dark, query, heading) in [
        ("arabic-dark", true, true, "كلمات", "find#استبدال-الكلمات"),
        ("arabic-light", true, false, "كلمات", "find#استبدال-الكلمات"),
        ("english-dark", false, true, "word", "find#replace-words"),
        ("english-light", false, false, "word", "find#replace-words"),
    ] {
        settings::change(Choices {
            language: Some(if rtl {
                Language::Arabic
            } else {
                Language::English
            }),
            theme: Some(if dark { Theme::Dark } else { Theme::Light }),
            ..Choices::default()
        });
        let shot = |what: &str| folder.join(format!("{what}-{name}@2x.png"));
        save(&main_window, &shot("titlebar"));
        app.invoke_open("start".into());
        save(&surface, &shot("help"));
        app.invoke_open("find".into());
        save(&surface, &shot("help-table"));
        surface.set_size(slint::PhysicalSize::new(2 * 620, 2 * 360));
        app.invoke_open(heading.into());
        save(&surface, &shot("help-small"));
        // Keys and an option in a line of text: one box around each.
        let look = if rtl {
            "start#تغيير-المظهر"
        } else {
            "start#change-the-look"
        };
        app.invoke_open(look.into());
        save(&surface, &shot("help-code"));
        surface.set_size(slint::PhysicalSize::new(2 * 940, 2 * 660));
        let help = window.global::<MaktabHelp>();
        help.set_query(query.into());
        help.invoke_search(query.into());
        save(&surface, &shot("help-search"));
        help.set_query("".into());
    }
}
