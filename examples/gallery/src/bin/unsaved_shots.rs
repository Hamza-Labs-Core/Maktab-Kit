// SPDX-License-Identifier: MPL-2.0
//! Draw the question about unsaved changes, in Arabic and English, dark and
//! light, without opening a window:
//! `cargo run -p maktab-kit-gallery --bin unsaved_shots -- <folder>`.
//!
//! - `unsaved-<occasion>-<language>-<theme>@2x.png`: one for each occasion.
//! - `-long-name`, `-narrow`, `-note`, `-several` and `-discard-focus`: a long
//!   name shortened in the middle, the buttons one below another, what saving
//!   does to the file, one of several files, and the keyboard on the last button.
//! - `-found`: the offer of unsaved work after a crash.
use maktab_kit_gallery::{Accents, Tokens, UnsavedOccasion, UnsavedPreview};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Rgb8Pixel, SharedString};
use std::{path::Path, path::PathBuf, rc::Rc};

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn save(window: &MinimalSoftwareWindow, path: &Path) {
    slint::platform::update_timers_and_animations();
    let size = window.size();
    let mut pixels = vec![Rgb8Pixel::default(); (size.width * size.height) as usize];
    // The second time everything has its place.
    for _ in 0..2 {
        window.request_redraw();
        window.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, size.width as usize);
        });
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
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).expect("platform");
    let ui = UnsavedPreview::new().expect("preview");
    maktab_kit::install_unsaved! { ui: ui, types: maktab_kit_gallery }
    let tokens = ui.global::<Tokens>();
    tokens.set_reduced_motion(true);
    tokens.set_accent(ui.global::<Accents>().get_rosoom());
    ui.show().expect("show");
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2. });
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));

    for (rtl, language) in [(true, "arabic"), (false, "english")] {
        for (dark, theme) in [(true, "dark"), (false, "light")] {
            tokens.set_rtl(rtl);
            tokens.set_dark(dark);
            let shot = |what: &str, width: f32, steps: usize| {
                window.set_size(LogicalSize::new(width, 480.));
                ui.set_asking(true);
                for _ in 0..steps {
                    let text = SharedString::from(Key::Tab);
                    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                    window.dispatch_event(WindowEvent::KeyReleased { text });
                }
                let name = format!("unsaved-{what}-{language}-{theme}@2x.png");
                save(&window, &folder.join(name));
                ui.set_asking(false);
                slint::platform::update_timers_and_animations();
            };
            let pick = |ar: &str, en: &str| SharedString::from(if rtl { ar } else { en });
            ui.set_document(pick("مخطط الشبكة.drawio", "Network plan.drawio"));
            for (occasion, what) in [
                (UnsavedOccasion::CloseTab, "close-tab"),
                (UnsavedOccasion::OpenFile, "open-file"),
                (UnsavedOccasion::NewFile, "new-file"),
                (UnsavedOccasion::Template, "template"),
                (UnsavedOccasion::Update, "update"),
                (UnsavedOccasion::Close, "close"),
            ] {
                ui.set_occasion(occasion);
                shot(what, 860., 0);
            }
            shot("discard-focus", 860., 2);
            ui.set_when(pick("قبل 3 دقائق", "3 minutes ago"));
            ui.set_offering(true);
            window.set_size(LogicalSize::new(860., 480.));
            save(
                &window,
                &folder.join(format!("unsaved-found-{language}-{theme}@2x.png")),
            );
            ui.set_offering(false);
            slint::platform::update_timers_and_animations();
            shot("narrow", 340., 0);
            ui.set_number(2);
            ui.set_count(5);
            shot("several", 860., 0);
            ui.set_count(0);
            ui.set_note(pick(
                "سيُزيل الحفظ التوقيع من هذا الملف.",
                "Saving removes the signature from this file.",
            ));
            shot("note", 860., 0);
            ui.set_note("".into());
            ui.set_document(pick(
                "مخطط شبكة المكاتب الشمالية بعد المراجعة الثانية مع الفريق، النسخة 12.drawio",
                "Network of the northern offices, second draft after the review, v12.drawio",
            ));
            shot("long-name", 860., 0);
        }
    }
}
