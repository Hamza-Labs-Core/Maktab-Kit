// SPDX-License-Identifier: MPL-2.0
//! Run the gallery: `cargo run -p maktab-kit-gallery`.
//!
//! Options for checks on a real window:
//! - `--at X,Y`: open at this physical screen position, without taking focus.
//! - `--english`: start in English, left to right.
//! - `--report FILE`: while shown, write the maximize button's rectangle
//!   (logical px), the scale factor and the window position to FILE.
//!
//! `screenshots.rs` renders the pictures without a window.
use maktab_kit::shared::{Choices, Language};
use maktab_kit_gallery::{Gallery, adopt_help, adopt_settings, wire};
use slint::ComponentHandle;

fn main() -> Result<(), slint::PlatformError> {
    let mut at: Option<(i32, i32)> = None;
    let mut report: Option<std::path::PathBuf> = None;
    let mut english = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--at" => {
                at = args.next().and_then(|v| {
                    let (x, y) = v.split_once(',')?;
                    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
                })
            }
            "--report" => report = args.next().map(Into::into),
            "--english" => english = true,
            _ => {}
        }
    }
    if let Some((x, y)) = at {
        slint::BackendSelector::new()
            .with_winit_window_attributes_hook(move |attributes| {
                attributes
                    .with_position(slint::winit_030::winit::dpi::PhysicalPosition::new(x, y))
                    .with_active(false)
            })
            .select()?;
    }
    let ui = Gallery::new()?;
    wire(&ui);
    adopt_settings(&ui);
    // An app asks the user first, then opens the browser.
    let weak = ui.as_weak();
    adopt_help(&ui, move |address| {
        if let Some(ui) = weak.upgrade() {
            ui.set_status(address.into());
        }
    });
    if english {
        maktab_kit::settings::for_this_run(Choices {
            language: Some(Language::English),
            ..Choices::default()
        });
    }
    // Rewritten twice a second, so it follows moves and resizes.
    let timer = slint::Timer::default();
    if let Some(path) = report {
        let weak = ui.as_weak();
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(500),
            move || {
                let ui = weak.unwrap();
                let window = ui.window();
                let text = format!(
                    "x={} y={} width={} height={} scale={} rtl={} window_x={} window_y={}\n",
                    ui.get_maximize_x(),
                    ui.get_maximize_y(),
                    ui.get_maximize_width(),
                    ui.get_maximize_height(),
                    window.scale_factor(),
                    ui.global::<maktab_kit_gallery::Tokens>().get_rtl(),
                    window.position().x,
                    window.position().y,
                );
                let _ = std::fs::write(&path, text);
            },
        );
    }
    ui.run()
}
