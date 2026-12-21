// SPDX-License-Identifier: MPL-2.0
//! Tests the opt-in `UpdateBanner` component in Arabic (RTL) and English (LTR),
//! light and dark modes, without modifying a single pixel of `Gallery`.
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit_gallery::{KitText, Tokens, UpdateBannerPreview, UpdatePhase};
use slint::{ComponentHandle, LogicalSize};

fn preview() -> UpdateBannerPreview {
    i_slint_backend_testing::init_no_event_loop();
    let ui = UpdateBannerPreview::new().unwrap();
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(900., 200.));
    ui
}

#[test]
fn update_banner_hides_when_idle_and_shows_bilingual_actions() {
    let ui = preview();
    assert!(!ui.get_banner_shown());
    assert_eq!(ui.get_banner_height(), 0.0);

    for rtl in [true, false] {
        for dark in [true, false] {
            let tokens = ui.global::<Tokens>();
            tokens.set_rtl(rtl);
            tokens.set_dark(dark);

            ui.set_phase(UpdatePhase::Available);
            ui.set_available_version("0.8.0".into());
            ui.set_message("".into());
            assert!(ui.get_banner_shown());
            assert!(ui.get_banner_height() > 0.0);
            let msg = ui.get_banner_message().to_string();
            assert!(msg.contains("0.8.0"), "rtl={rtl}: {msg}");
            if rtl {
                assert!(msg.contains("الإصدار"), "{msg}");
            } else {
                assert!(msg.contains("Version"), "{msg}");
            }

            let update_label = ui.global::<KitText>().get_update_now().to_string();
            let btn = ElementHandle::find_by_accessible_label(&ui, &update_label)
                .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
                .expect("Update now button");
            let before = ui.get_install_clicks();
            btn.invoke_accessible_default_action();
            assert_eq!(ui.get_install_clicks(), before + 1);

            let dismiss_label = ui.global::<KitText>().get_update_dismiss().to_string();
            let dismiss_btn = ElementHandle::find_by_accessible_label(&ui, &dismiss_label)
                .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
                .expect("Dismiss button");
            let before_dismiss = ui.get_dismiss_clicks();
            dismiss_btn.invoke_accessible_default_action();
            assert_eq!(ui.get_dismiss_clicks(), before_dismiss + 1);

            // Paused state shows Check for updates action.
            ui.set_phase(UpdatePhase::Paused);
            let check_label = ui.global::<KitText>().get_check_for_updates().to_string();
            let check_btn = ElementHandle::find_by_accessible_label(&ui, &check_label)
                .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
                .expect("Check for updates button");
            let before_check = ui.get_check_clicks();
            check_btn.invoke_accessible_default_action();
            assert_eq!(ui.get_check_clicks(), before_check + 1);
        }
    }
}
