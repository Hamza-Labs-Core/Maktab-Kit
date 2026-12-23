// SPDX-License-Identifier: MPL-2.0
//! Every app that kept a page choice of its own hands it over.
#![cfg(feature = "settings")]
use maktab_kit::shared::DarkPage;
use maktab_kit::{App, paper::Reader};

#[test]
#[ignore = "started by the test below, with a profile of its own"]
fn hands_over_the_white_page() {
    for app in [
        App::Nosos,
        App::Jadawel,
        App::Shara2e7,
        App::Wathaeq,
        App::Rosoom,
    ] {
        let kept = Reader::kept_by(app);
        assert_eq!(kept.dark_pages, Some(false));
        assert_eq!(kept.dark_page, Some(DarkPage::Graphite));
    }
    assert!(Reader::kept_by(App::Bareed).is_empty());
}

#[test]
fn every_app_keeps_the_white_page_the_user_chose() {
    let profile = tempfile::tempdir().unwrap();
    // What these apps wrote before the shared settings.
    for app in ["Nosos", "Jadawel", "Shara2e7", "Wathaeq", "Rosoom"] {
        let folder = profile.path().join("Maktab").join(app);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("page-view"), "-1").unwrap();
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "hands_over_the_white_page", "--ignored"])
        .env("APPDATA", profile.path())
        .env("XDG_CONFIG_HOME", profile.path())
        // Not the page of the person at this computer.
        .env("LOCALAPPDATA", profile.path().join("own"))
        .env("HOME", profile.path().join("own"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME")
        .status()
        .unwrap();
    assert!(status.success(), "the white page was not handed over");
}
