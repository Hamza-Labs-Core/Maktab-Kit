// SPDX-License-Identifier: MPL-2.0
//! Explicit live release trial. The workflow supplies a private, disposable HOME.
use super::*;
use crate::{
    official_catalog,
    source::{OnlinePackageSource, PackageSource, SUITE_TARGET},
};
use maktab_kit::update::verify::{VerifyOptions, verify_feed_bytes};
use std::sync::atomic::AtomicBool;

fn release(app: &AppSpec) -> StagedUpdate {
    let source = OnlinePackageSource::default();
    let feed = source.fetch_feed(app).unwrap();
    let verified = verify_feed_bytes(
        &feed,
        &app.verifying_key().unwrap(),
        "0.0.0",
        SUITE_TARGET,
        &VerifyOptions {
            require_published: true,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    StagedUpdate {
        version: verified.version.to_string(),
        target: SUITE_TARGET.into(),
        asset: verified.asset,
        path: PathBuf::new(),
    }
}

fn download(app: &AppSpec, stage: &Path) -> StagedUpdate {
    let mut update = release(app);
    update.path = OnlinePackageSource::default()
        .fetch_installer(
            app,
            &update.version,
            SUITE_TARGET,
            &update.asset,
            stage,
            &AtomicBool::new(false),
            &mut |_, _| {},
        )
        .unwrap();
    update
}

#[test]
#[ignore]
fn live() {
    let setup = PathBuf::from(std::env::var_os("TRIAL_SETUP").unwrap());
    let alias = PathBuf::from(std::env::var_os("HOME").unwrap());
    let home = fs_ops::resolve_user_path(&alias);
    assert_ne!(alias, home);
    assert_eq!(
        home,
        std::env::var_os("TRIAL_HOME").map(PathBuf::from).unwrap()
    );
    assert!(home.join(".trial").is_file());
    let lock_path = crate::platform::SingleInstanceLock::default_path();
    let lock = crate::platform::SingleInstanceLock::try_acquire(&lock_path)
        .unwrap()
        .unwrap();
    assert!(
        crate::platform::SingleInstanceLock::try_acquire(&fs_ops::resolve_user_path(&lock_path))
            .unwrap()
            .is_none()
    );
    drop(lock);
    let outside = home.join("outside");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, home.join("below-base")).unwrap();
    assert!(
        crate::platform::SingleInstanceLock::try_acquire(&alias.join("below-base/lock")).is_err()
    );
    assert!(!outside.join("lock").exists());
    let bad_stage = alias.join("below-base");
    assert!(crate::engine::PrivateStagingDir::create_in(&bad_stage).is_err());
    let stage = crate::engine::PrivateStagingDir::create_in(&std::env::temp_dir()).unwrap();
    let path = stage.path().to_owned();
    assert!(path.starts_with(&home));
    drop(stage);
    assert!(!path.exists());
    let apps = official_catalog();
    let nosos = apps.iter().find(|a| a.id == AppId::Nosos).unwrap();
    let dir = nosos.paths.destination().unwrap();
    assert!(dir.starts_with(&home));
    assert_eq!(
        dir,
        maktab_kit::update::default_install_dir("Nosos").unwrap()
    );
    assert!(!dir.exists());
    let mut older = nosos.clone();
    older.feed_url = older
        .feed_url
        .replace("latest/download", "download/v0.1.13");
    let mut first = older.clone();
    first.feed_url = first.feed_url.replace("v0.1.13", "v0.1.11");
    let initial = download(&first, &home.join("first"));
    assert_eq!(initial.version, "0.1.11");
    install(&first, &initial).unwrap();
    let old = download(&older, &home.join("old"));
    assert_eq!(old.version, "0.1.13");
    // Cross a genuine release boundary using the updater's handoff,
    // then let Setup itself upgrade the older managed installation.
    install_tar_gz_atomically(
        &old,
        "Nosos",
        &dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert_eq!(
        inspect(nosos, &dir),
        InstalledState::Installed(old.version.parse().unwrap())
    );
    #[cfg(target_os = "linux")]
    let (menu, original) = {
        let menu = home.join(".local/share/applications/dev.hamzalabs.nosos.desktop");
        let original = fs::read_to_string(&menu).unwrap();
        let exec = original
            .lines()
            .find_map(|s| {
                s.strip_prefix("Exec=\"")?
                    .split_once('"')
                    .map(|(p, _)| PathBuf::from(p))
            })
            .unwrap();
        assert_eq!(
            exec,
            nosos
                .paths
                .executable(&nosos.paths.logical_destination().unwrap())
        );
        assert!(exec.starts_with(&alias));
        check_relocation(&home, &alias, &exec);
        let physical = original.replace(alias.to_str().unwrap(), home.to_str().unwrap());
        fs::write(&menu, physical).unwrap();
        assert!(
            desktop::register(nosos, &dir, &old.version)
                .unwrap()
                .is_empty()
        );
        assert_eq!(fs::read_to_string(&menu).unwrap(), original);
        fs::write(&menu, format!("{original}NoDisplay=true\n")).unwrap();
        (menu, original)
    };
    let note = dir.join("my notes.txt");
    fs::write(&note, b"personal").unwrap();
    let run = |args: &[&str]| {
        let status = Command::new(&setup).args(args).status().unwrap();
        assert!(status.success(), "{args:?} returned {status}");
    };
    let missing = std::env::var_os("TRIAL_NO_WEBKIT").is_some();
    if missing {
        let output = Command::new(&setup)
            .args(["--quiet", "--lang=en"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(
            message.contains("bareed failed") && message.contains("libwebkit2gtk-4.1-0"),
            "{message}"
        );
        #[cfg(target_os = "linux")]
        crate::tests::capture_missing_library();
        println!("Bareed reported missing WebKitGTK and the other apps were processed");
    } else {
        run(&["--quiet", "--lang=en"]);
    }
    assert_eq!(fs::read(&note).unwrap(), b"personal");
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            fs::read_to_string(&menu).unwrap(),
            format!("{original}NoDisplay=true\n")
        );
        fs::write(&menu, original).unwrap();
    }
    let mut before = Vec::new();
    for app in &apps {
        let folder = app.paths.destination().unwrap();
        if missing && app.id == AppId::Bareed {
            assert!(!folder.exists());
            continue;
        }
        let expected = release(app).version;
        println!("Checking {} {expected}", app.name_en);
        assert_eq!(
            inspect(app, &folder),
            InstalledState::Installed(expected.parse().unwrap())
        );
        let exe = app.paths.executable(&folder);
        before.push((exe.clone(), fs::metadata(&exe).unwrap().modified().unwrap()));
        let mut command = Command::new(&exe);
        let args: &[&str] = match app.id {
            AppId::Bareed => &["--viewer"],
            AppId::Rosoom => &["--kubernetes-license"],
            AppId::Shara2e7 => &["new", "trial.pptx"],
            _ => &["--help"],
        };
        let output = command.args(args).current_dir(&home).output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.status.success()
                || (app.id == AppId::Wathaeq && text.contains("Usage:"))
                || (app.id == AppId::Bareed
                    && output.status.code() == Some(2)
                    && !text.contains("panicked")),
            "{} launch failed: {} {text}",
            app.name_en,
            output.status
        );
        #[cfg(target_os = "linux")]
        assert!(
            home.join(format!(
                ".local/share/applications/dev.hamzalabs.{}.desktop",
                app.id.slug()
            ))
            .is_file()
        );
        #[cfg(target_os = "macos")]
        {
            let bundle = home.join(format!("Applications/{}.app", app.name_en));
            assert!(bundle.join("Contents/Info.plist").is_file());
            for path in [&bundle, &exe] {
                let state = Command::new("/usr/bin/xattr").arg(path).output().unwrap();
                assert!(state.status.success());
                println!(
                    "{} quarantine on {} = {}",
                    app.name_en,
                    path.file_name().unwrap().to_string_lossy(),
                    String::from_utf8_lossy(&state.stdout).contains("com.apple.quarantine")
                );
            }
        }
    }
    if missing {
        return;
    }
    run(&["--quiet", "--lang=ar"]);
    for (path, time) in before {
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), time)
    }
    crate::tests::capture_live_install();
    // Exercise the actual Kit handoff against Setup's installed tree.
    let update = download(nosos, &home.join("handoff"));
    install_tar_gz_atomically(
        &update,
        "Nosos",
        &dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(&note).unwrap(), b"personal");
    run(&["--quiet", "--uninstall", "--apps=nosos"]);
    assert!(!dir.join("nosos").exists());
    #[cfg(target_os = "linux")]
    {
        let data = home.join(".local/share");
        for slug in ["nosos", "rosoom"] {
            if slug == "rosoom" {
                run(&["--quiet", "--uninstall", "--apps=rosoom"]);
            }
            for path in [
                format!("applications/dev.hamzalabs.{slug}.desktop"),
                format!("icons/hicolor/512x512/apps/dev.hamzalabs.{slug}.png"),
                format!("mime/packages/dev.hamzalabs.{slug}.xml"),
            ] {
                assert!(!data.join(path).exists());
            }
            let cache =
                fs::read_to_string(data.join("applications/mimeinfo.cache")).unwrap_or_default();
            assert!(!cache.contains(&format!("dev.hamzalabs.{slug}.desktop")));
        }
    }
    #[cfg(target_os = "linux")]
    {
        let custom = home.join(".local/share/applications/dev.hamzalabs.jadawel.desktop");
        fs::write(&custom, "NoDisplay=true").unwrap();
        let output = Command::new(&setup)
            .args(["--quiet", "--uninstall", "--apps=jadawel", "--lang=en"])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(fs::read(&custom).unwrap(), b"NoDisplay=true");
        assert!(String::from_utf8_lossy(&output.stdout).contains("dev.hamzalabs.jadawel.desktop"));
    }
    #[cfg(target_os = "macos")]
    assert!(!home.join("Applications/Nosos.app").exists());
    assert_eq!(fs::read(&note).unwrap(), b"personal");
}

#[cfg(target_os = "linux")]
#[cfg(test)]
fn check_relocation(home: &Path, alias: &Path, exec: &Path) {
    // Move the disposable trial home and retarget its link between runs.
    // The existing Exec must still locate the installed executable.
    assert_eq!(fs::read_link(alias).unwrap(), home);
    let moved = home.with_extension("relocated");
    assert!(fs::symlink_metadata(&moved).is_err());
    fs_ops::rename(home, &moved).unwrap();
    fs::remove_file(alias).unwrap();
    std::os::unix::fs::symlink(&moved, alias).unwrap();
    assert!(exec.is_file());
    fs_ops::rename(&moved, home).unwrap();
    fs::remove_file(alias).unwrap();
    std::os::unix::fs::symlink(home, alias).unwrap();
}
