// SPDX-License-Identifier: MPL-2.0
//! Versioned per-user install/update swap engine (e.g. Bareed's
//! `%LOCALAPPDATA%\Programs\Bareed\current`, `~/.local/opt/Bareed/current`,
//! `~/Applications/Bareed.app`).
//!
//! Preserves every protection from Bareed's `packaging/install.rs`:
//! - cooperative closing via `maktab_kit::update::closing::close`
//! - stale `.{stem}-stage-*` sweep under exclusive lock (plain dirs only)
//! - interrupted `.{stem}-previous` and `.{stem}-unfinished-uninstall` recovery
//! - downgrade refusal (`installed > desired`)
//! - macOS `renamex_np(RENAME_SWAP)` atomic bundle exchange
//! - Windows `settle` retries with stoppable Cancel up to point of no return
//! - full rollback if moving the new copy or registering fails

use flate2::read::GzDecoder;
use maktab_kit::update::{
    closing::{self, CANCELLED, Hold, settle},
    install_paths::{AppPaths, plain},
};
use std::{
    fs, io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// Restores an interrupted swap or unfinished uninstall beside `dir`, then
/// validates that `dir` holds a managed installation.
pub fn recover(paths: &AppPaths, dir: &Path, uninstaller_name: &str) -> Result<(), String> {
    restore_aside(paths, dir, uninstaller_name).map_err(|e| e.to_string())?;
    let previous = paths.previous(dir);
    if !dir.try_exists().map_err(|e| e.to_string())? {
        paths.managed_version(&previous)?;
        settle(&previous, false, &mut |_, _, _| false, || {
            fs::rename(&previous, dir)
        })
        .map_err(|e| e.to_string())?;
    }
    paths.managed_version(dir)?;
    Ok(())
}

/// Whether `dir` holds only what an uninstall that stopped near the end leaves:
/// the uninstaller, and perhaps the version marker, and nothing else.
fn unfinished_uninstall(paths: &AppPaths, dir: &Path, uninstaller_name: &str) -> bool {
    #[cfg(windows)]
    {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        if !plain(dir, true) {
            return false;
        }
        let marker_name = format!(".{}-version", paths.stem);
        let mut saw_uninstaller = false;
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let name = entry.file_name();
            let is = |wanted: &str| name.eq_ignore_ascii_case(wanted);
            if !plain(&entry.path(), false) || !(is(uninstaller_name) || is(&marker_name)) {
                return false;
            }
            saw_uninstaller |= is(uninstaller_name);
        }
        saw_uninstaller
    }
    #[cfg(not(windows))]
    {
        let _ = (paths, dir, uninstaller_name);
        false
    }
}

fn restore_aside(paths: &AppPaths, current: &Path, uninstaller_name: &str) -> io::Result<()> {
    let aside = paths.unfinished_uninstall(current);
    if !plain(&aside, true) {
        return Ok(());
    }
    if !current.try_exists()? && !current.is_symlink() {
        if unfinished_uninstall(paths, &aside, uninstaller_name) {
            settle(current, false, &mut |_, _, _| false, || {
                fs::rename(&aside, current)
            })?;
        }
    } else if paths.managed_version(current).is_ok() {
        let _ = fs::remove_dir_all(&aside);
    }
    Ok(())
}

fn switch(
    paths: &AppPaths,
    expected_version: &str,
    uninstaller_name: &str,
    current: &Path,
    next: &Path,
    register: impl FnOnce() -> Result<(), String>,
    hold: Hold<'_>,
) -> Result<(), String> {
    restore_aside(paths, current, uninstaller_name).map_err(|e| e.to_string())?;
    let previous = paths.previous(current);
    if previous.try_exists().map_err(|e| e.to_string())? || previous.is_symlink() {
        paths.managed_version(&previous)?;
        if !current.try_exists().map_err(|e| e.to_string())? {
            settle(&previous, false, hold, || fs::rename(&previous, current))
                .map_err(|e| e.to_string())?;
        }
    }
    let desired = paths.managed_version(next)?;
    if desired.to_string() != expected_version {
        return Err("Installer payload version mismatch".into());
    }
    let unfinished = unfinished_uninstall(paths, current, uninstaller_name);
    if unfinished {
        let aside = paths.unfinished_uninstall(current);
        settle(current, false, hold, || fs::rename(current, &aside)).map_err(|e| e.to_string())?;
    }
    let result = replace(paths, current, next, &previous, &desired, register, hold);
    if unfinished {
        restore_aside(paths, current, uninstaller_name).map_err(|e| e.to_string())?;
    }
    result
}

fn replace(
    paths: &AppPaths,
    current: &Path,
    next: &Path,
    previous: &Path,
    desired: &semver::Version,
    register: impl FnOnce() -> Result<(), String>,
    hold: Hold<'_>,
) -> Result<(), String> {
    let upgrade = current.try_exists().map_err(|e| e.to_string())? || current.is_symlink();
    if upgrade {
        if paths.managed_version(current)? > *desired {
            return Err("A newer version is already installed.".into());
        }
        if previous.try_exists().map_err(|e| e.to_string())? {
            settle(previous, false, hold, || fs::remove_dir_all(previous))
                .map_err(|e| e.to_string())?;
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::ffi::OsStrExt;
            let a = std::ffi::CString::new(current.as_os_str().as_bytes())
                .map_err(|e| e.to_string())?;
            let b =
                std::ffi::CString::new(next.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
            let exchange = || -> io::Result<()> {
                if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            };
            exchange().map_err(|e| e.to_string())?;
            hold(current, false, 0);
            if let Err(e) = register() {
                exchange().map_err(|err| err.to_string())?;
                return Err(e);
            }
            fs::rename(next, previous).map_err(|e| e.to_string())?;
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        {
            // Only this step may stop: the rename either happened or it did not.
            settle(current, true, hold, || fs::rename(current, previous))
                .map_err(|e| e.to_string())?;
            hold(current, false, 0);
        }
    }
    if let Err(e) = settle(current, false, hold, || fs::rename(next, current)) {
        if upgrade {
            settle(previous, false, hold, || fs::rename(previous, current))
                .map_err(|err| err.to_string())?;
        }
        return Err(e.to_string());
    }
    if let Err(e) = register() {
        settle(current, false, hold, || fs::rename(current, next))
            .map_err(|err| err.to_string())?;
        if upgrade {
            settle(previous, false, hold, || fs::rename(previous, current))
                .map_err(|err| err.to_string())?;
        }
        return Err(e);
    }
    Ok(())
}

/// Runs a full versioned install/update under the exclusive install lock,
/// returning an optional post-install notice (shortcut or registry warning).
#[allow(clippy::too_many_arguments)]
pub fn run_bounded(
    paths: &AppPaths,
    dir: &Path,
    payload: &[u8],
    payload_subdir: &str,
    expected_version: &str,
    uninstaller_name: &str,
    cancel: &AtomicBool,
    wait: bool,
    limit: Option<Duration>,
    post_register: impl FnOnce(&Path) -> Option<String>,
    mut notify: impl FnMut(&str, bool),
) -> Result<Option<String>, String> {
    let base = dir
        .parent()
        .ok_or_else(|| "Missing install parent directory".to_owned())?;
    fs::create_dir_all(base).map_err(|e| e.to_string())?;
    let _lock = closing::close(paths, dir, cancel, wait, limit, &mut notify)?;
    let cancelled = || cancel.load(Ordering::Acquire);

    // Only the lock owner can have a live stage. Ignore other names and
    // redirects, including directory junctions on Windows.
    let stage_prefix = format!(".{}-stage-", paths.stem);
    if let Ok(entries) = fs::read_dir(base) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name
                .as_encoded_bytes()
                .strip_prefix(stage_prefix.as_bytes())
                .is_some_and(|suffix| {
                    suffix.len() == 6 && suffix.iter().all(u8::is_ascii_alphanumeric)
                })
                && plain(&entry.path(), true)
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    if limit.is_some() {
        recover(paths, dir, uninstaller_name)?;
    }
    if cancelled() {
        return Err(CANCELLED.into());
    }
    notify("Preparing application files...", true);
    let stage = tempfile::Builder::new()
        .prefix(&stage_prefix)
        .tempdir_in(base)
        .map_err(|e| e.to_string())?;
    tar::Archive::new(GzDecoder::new(payload))
        .unpack(stage.path())
        .map_err(|e| e.to_string())?;
    let next = if payload_subdir.is_empty() {
        stage.path().to_path_buf()
    } else {
        stage.path().join(payload_subdir)
    };
    if cancelled() {
        return Err(CANCELLED.into());
    }
    notify("Finishing installation...", false);
    let mut hold = |path: &Path, stoppable: bool, tries: u32| {
        if tries == 0 {
            notify("Finishing installation...", false);
            return false;
        }
        if tries == 1 {
            let message = format!(
                "Waiting for Windows to release {}. Close any window or program using it.",
                path.display()
                    .to_string()
                    .replace('/', std::path::MAIN_SEPARATOR_STR)
            );
            notify(&message, stoppable);
        }
        stoppable && cancelled()
    };
    switch(
        paths,
        expected_version,
        uninstaller_name,
        dir,
        &next,
        || Ok(()),
        &mut hold,
    )?;
    Ok(post_register(dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(paths: &AppPaths, dir: &Path, ver: &str) {
        let exe = paths.executable(dir);
        let marker = paths.marker(dir);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&exe, ver).unwrap();
        fs::write(&marker, ver).unwrap();
    }

    #[test]
    fn versioned_install_cancels_before_commit_without_touching_existing_install() {
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Programs/Bareed/current");
        fixture(&paths, &dir, "0.6.56");
        let cancel = AtomicBool::new(true);
        let err = run_bounded(
            &paths,
            &dir,
            b"",
            "app",
            "0.6.57",
            "BareedUninstall.exe",
            &cancel,
            false,
            None,
            |_| None,
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err, CANCELLED);
        assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.56");
    }

    #[test]
    fn versioned_install_upgrade_rollback_and_downgrade_guard() {
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("current");
        let next = tmp.path().join("new");
        fixture(&paths, &next, "0.6.57");
        switch(
            &paths,
            "0.6.57",
            "BareedUninstall.exe",
            &dir,
            &next,
            || Ok(()),
            &mut |_, _, _| false,
        )
        .unwrap();
        assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.57");

        // Rollback when registration fails keeps previous version intact.
        fixture(&paths, &dir, "0.6.50");
        fixture(&paths, &next, "0.6.57");
        assert!(
            switch(
                &paths,
                "0.6.57",
                "BareedUninstall.exe",
                &dir,
                &next,
                || Err("shortcut failed".into()),
                &mut |_, _, _| false,
            )
            .is_err()
        );
        assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.50");

        // Upgrade succeeds.
        switch(
            &paths,
            "0.6.57",
            "BareedUninstall.exe",
            &dir,
            &next,
            || Ok(()),
            &mut |_, _, _| false,
        )
        .unwrap();
        assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.57");

        // Downgrade refused.
        fixture(&paths, &next, "0.6.57");
        fixture(&paths, &dir, "99.0.0");
        let err = switch(
            &paths,
            "0.6.57",
            "BareedUninstall.exe",
            &dir,
            &next,
            || Ok(()),
            &mut |_, _, _| false,
        )
        .unwrap_err();
        assert_eq!(err, "A newer version is already installed.");
    }

    #[test]
    fn restore_gap_recovers_managed_backup_and_refuses_unmanaged() {
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let current = tmp.path().join("current");
        fixture(&paths, &paths.previous(&current), "0.6.57");
        recover(&paths, &current, "BareedUninstall.exe").unwrap();
        assert_eq!(
            paths.managed_version(&current).unwrap().to_string(),
            "0.6.57"
        );
        fs::remove_file(paths.marker(&current)).unwrap();
        assert!(recover(&paths, &current, "BareedUninstall.exe").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn installs_over_unfinished_uninstall_and_rolls_back_on_error() {
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("current");
        let next = tmp.path().join("stage/app");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("BareedUninstall.exe"), b"old-uninst").unwrap();
        fixture(&paths, &next, "0.6.57");
        fs::write(next.join("BareedUninstall.exe"), b"new-uninst").unwrap();

        // Failing register puts the old uninstaller back.
        assert!(
            switch(
                &paths,
                "0.6.57",
                "BareedUninstall.exe",
                &dir,
                &next,
                || Err("boom".into()),
                &mut |_, _, _| false,
            )
            .is_err()
        );
        assert_eq!(
            fs::read(dir.join("BareedUninstall.exe")).unwrap(),
            b"old-uninst"
        );

        // Succeeding replaces cleanly and clears aside.
        switch(
            &paths,
            "0.6.57",
            "BareedUninstall.exe",
            &dir,
            &next,
            || Ok(()),
            &mut |_, _, _| false,
        )
        .unwrap();
        assert_eq!(
            fs::read(dir.join("BareedUninstall.exe")).unwrap(),
            b"new-uninst"
        );
        assert!(!paths.unfinished_uninstall(&dir).exists());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn abrupt_exit_during_swap_restores_managed_app() {
        let paths = crate::app_paths();
        if let Some(root) = std::env::var_os("BAREED_TEST_SWAP_ROOT") {
            let root = std::path::PathBuf::from(root);
            let dir = root.join("current");
            let next = root.join("next");
            let _lock = paths.lock(&dir).unwrap();
            _lock.lock().unwrap();
            let _ = switch(
                &paths,
                crate::VERSION,
                crate::UNINSTALLER_NAME,
                &dir,
                &next,
                || Ok(()),
                &mut |_, stoppable, tries| {
                    if !stoppable && tries == 0 {
                        std::process::exit(9);
                    }
                    false
                },
            );
            unreachable!("checkpoint exits immediately after moving current to previous");
        }
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("current");
        let next = temp.path().join("next");
        fixture(&paths, &current, "0.1.0");
        fixture(&paths, &next, crate::VERSION);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "versioned::tests::abrupt_exit_during_swap_restores_managed_app",
            ])
            .env("BAREED_TEST_SWAP_ROOT", temp.path())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(9));
        assert!(!current.exists());
        assert!(paths.previous(&current).is_dir());
        recover(&paths, &current, crate::UNINSTALLER_NAME).unwrap();
        assert_eq!(
            paths.managed_version(&current).unwrap().to_string(),
            "0.1.0"
        );
        assert!(!paths.previous(&current).exists());
    }
}
