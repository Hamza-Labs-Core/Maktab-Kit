// SPDX-License-Identifier: MPL-2.0
//! Draw the File menu, the recent files in the command field, and the
//! question about a missing file, without opening a window:
//! `cargo run -p maktab-kit-gallery --bin file_menu_shots -- <folder>`.
use maktab_kit_gallery::{FileMenuPreview, PaletteItem, RecentFile, RecentFiles, Tokens};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, Model, Rgb8Pixel, SharedString};
use std::{path::Path, path::PathBuf, rc::Rc};

const SCALE: f32 = 2.;
const WIDTH: u32 = 960;
const HEIGHT: u32 = 660;

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn save(window: &MinimalSoftwareWindow, path: &Path) {
    slint::platform::update_timers_and_animations();
    let (width, height) = (WIDTH * SCALE as u32, HEIGHT * SCALE as u32);
    let mut pixels = vec![Rgb8Pixel::default(); (width * height) as usize];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, width as usize);
    });
    let file = std::fs::File::create(path).expect("create screenshot");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    encoder
        .write_header()
        .and_then(|mut w| w.write_image_data(&bytes))
        .expect("write screenshot");
    println!("{}", path.display());
}

fn press(ui: &FileMenuPreview, key: impl Into<SharedString>) {
    let text = key.into();
    for event in [
        WindowEvent::KeyPressed { text: text.clone() },
        WindowEvent::KeyReleased { text },
    ] {
        ui.window().dispatch_event(event);
    }
}

fn main() {
    let folder = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&folder).expect("screenshot folder");
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).expect("platform");
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: SCALE,
    });
    window.set_size(slint::LogicalSize::new(WIDTH as f32, HEIGHT as f32));
    let samples = [
        ("خطة العمل 2027.docx", r"D:\المشاريع\التخطيط", true),
        ("Budget proposal.docx", r"D:\Projects\Finance", true),
        (
            "تقرير المبيعات الربع الثالث.docx",
            r"D:\المشاريع\التقارير",
            false,
        ),
        ("Meeting notes.docx", r"D:\Projects\Team", false),
        ("رسالة شكر.odt", r"D:\المراسلات", false),
        (
            "Quarterly report with a rather long name for one row.docx",
            r"…\Projects\Archive\2026\Reports",
            false,
        ),
    ];
    for rtl in [true, false] {
        for dark in [true, false] {
            // A menu closes for good with its window; each picture starts anew.
            let ui = FileMenuPreview::new().expect("preview");
            let tokens = ui.global::<Tokens>();
            tokens.set_reduced_motion(true);
            tokens.set_rtl(rtl);
            tokens.set_dark(dark);
            let files = samples.map(|(name, folder, pinned)| RecentFile {
                name: name.into(),
                folder: folder.into(),
                pinned,
                gone: name == samples[3].0,
                opening: name == samples[4].0,
            });
            let recent = ui.global::<RecentFiles>();
            recent.set_files(Rc::new(slint::VecModel::from(files.to_vec())).into());
            recent.on_commands(move |base, _, first| {
                let rows = (first..).zip(&files).map(|(id, file)| PaletteItem {
                    id,
                    ar: format!("فتح \u{2068}{}\u{2069}", file.name).into(),
                    en: format!("Open \u{2068}{}\u{2069}", file.name).into(),
                    keys: "".into(),
                });
                Rc::new(slint::VecModel::from(
                    base.iter().chain(rows).collect::<Vec<_>>(),
                ))
                .into()
            });
            ui.on_filter(|items, _| items);
            ui.show().expect("show");
            let name = |what: &str| {
                let (language, theme) = (
                    if rtl { "ar" } else { "en" },
                    if dark { "dark" } else { "light" },
                );
                folder.join(format!("{what}-{language}-{theme}.png"))
            };
            ui.invoke_open_menu();
            save(&window, &name("file-menu"));
            // The keyboard on the pin of the first file that is not pinned.
            (0..5).for_each(|_| press(&ui, Key::DownArrow));
            press(&ui, if rtl { Key::LeftArrow } else { Key::RightArrow });
            save(&window, &name("file-menu-pin"));
            press(&ui, Key::Escape);
            ui.invoke_open_palette();
            save(&window, &name("recent-search"));
            press(&ui, Key::Escape);
            recent.set_opening(samples[4].0.into());
            // It shows after a moment.
            save(&window, &name("opening-file"));
            std::thread::sleep(std::time::Duration::from_millis(500));
            save(&window, &name("opening-file"));
            recent.set_opening("".into());
            recent.set_missing(samples[2].0.into());
            save(&window, &name("missing-file"));
            ui.hide().expect("hide");
        }
    }
}
