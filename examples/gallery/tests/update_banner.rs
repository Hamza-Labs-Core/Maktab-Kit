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

// A minimal adapter shares one model between both generated Slint windows.
#[test]
fn settings_and_banner_follow_one_controller() {
    use maktab_kit::update::{
        Connection, InstallMode, Lang, UpdateConfig, UpdateController, UpdateHost,
        UpdatePhase as Phase, UpdateView, peers,
    };
    use maktab_kit_gallery::SettingsWindow;

    struct Host {
        banner: slint::Weak<UpdateBannerPreview>,
        settings: slint::Weak<SettingsWindow>,
    }
    impl UpdateHost for Host {
        fn language(&self) -> Lang {
            Lang::from_rtl(self.banner.unwrap().global::<Tokens>().get_rtl())
        }
        fn connection(&self) -> Connection {
            Connection::Offline
        }
        fn render(&self, view: UpdateView) {
            let phase = match view.phase {
                Phase::Idle => UpdatePhase::Idle,
                Phase::Checking => UpdatePhase::Checking,
                Phase::Downloading => UpdatePhase::Downloading,
                Phase::Latest => UpdatePhase::Latest,
                Phase::Available => UpdatePhase::Available,
                Phase::Paused => UpdatePhase::Paused,
                Phase::Blocked => UpdatePhase::Blocked,
                Phase::Waiting => UpdatePhase::Waiting,
                Phase::Closing => UpdatePhase::Closing,
                Phase::RelaunchFailed => UpdatePhase::RelaunchFailed,
                Phase::Failed => UpdatePhase::Failed,
            };
            let settings = self.settings.unwrap();
            settings.set_update_phase(phase);
            settings.set_update_message(view.message.as_str().into());
            settings.set_update_busy(view.busy);
            settings.set_available_version(view.version.as_str().into());
            let banner = self.banner.unwrap();
            banner.set_phase(phase);
            banner.set_message(view.message.into());
            banner.set_busy(view.busy);
            banner.set_available_version(view.version.into());
        }
        fn prepare(&self, answer: peers::Answer) {
            answer.refuse();
        }
        fn exit(&self) {
            panic!("unexpected install")
        }
    }

    let banner = preview();
    banner.global::<Tokens>().set_rtl(false);
    let settings = SettingsWindow::new().unwrap();
    settings.set_show_updates(true);
    let root = tempfile::tempdir().unwrap();
    let config = UpdateConfig::with_dirs(
        "Gallery",
        "Gallery",
        "1.0.0",
        "https://example.org",
        [0; 32],
        root.path().join("app"),
        root.path().join("stage"),
    );
    let controller = UpdateController::new(
        config,
        false,
        InstallMode::Platform("gallery".into()),
        Host {
            banner: banner.as_weak(),
            settings: settings.as_weak(),
        },
    )
    .unwrap();
    let _timer = controller.start_slint();
    let weak = std::rc::Rc::downgrade(&controller);
    settings.on_check_updates(move || weak.upgrade().unwrap().check());
    assert!(!banner.get_banner_shown());
    settings.invoke_check_updates();
    assert!(banner.get_banner_shown());
    assert_eq!(settings.get_update_phase(), UpdatePhase::Failed);
    let english = banner.get_banner_message();
    assert_eq!(settings.get_update_message(), english);
    banner.global::<Tokens>().set_rtl(true);
    controller.refresh();
    assert_ne!(banner.get_banner_message(), english);
    assert_eq!(settings.get_update_message(), banner.get_banner_message());
    controller.dismiss();
    assert_eq!(settings.get_update_phase(), UpdatePhase::Idle);
    assert!(!banner.get_banner_shown());
}
