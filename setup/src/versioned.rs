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
    closing::{self, CANCELLED, CancelGate, Hold, settle},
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
    let given = next;
    let mut next_owned = next.to_path_buf();
    if unfinished {
        // Wait for Windows to release the new copy while the uninstaller is
        // still in place, so being stopped then leaves Settings > Apps
        // something to run. Moved once, the copy moves again at once.
        let ready = next_owned.with_file_name("ready");
        settle(&next_owned, true, hold, || fs::rename(&next_owned, &ready))
            .map_err(|e| e.to_string())?;
        next_owned = ready;
        let aside = paths.unfinished_uninstall(current);
        if let Err(e) = settle(current, false, hold, || fs::rename(current, &aside)) {
            if let Err(restore_err) =
                settle(&next_owned, true, hold, || fs::rename(&next_owned, given))
            {
                return Err(format!("{e}; could not restore staged copy: {restore_err}"));
            }
            return Err(e.to_string());
        }
    }
    let result = replace(
        paths,
        current,
        &next_owned,
        &previous,
        &desired,
        register,
        hold,
    );
    if unfinished {
        let rollback_err = if result.is_err() && next_owned.exists() {
            settle(&next_owned, true, hold, || fs::rename(&next_owned, given)).err()
        } else {
            None
        };
        let aside_err = restore_aside(paths, current, uninstaller_name).err();
        if let Err(orig) = result {
            let mut msg = orig;
            if let Some(re) = rollback_err {
                msg.push_str(&format!("; could not restore staged copy: {re}"));
            }
            if let Some(ae) = aside_err {
                msg.push_str(&format!("; could not restore previous uninstaller: {ae}"));
            }
            return Err(msg);
        }
        if let Some(ae) = aside_err {
            return Err(ae.to_string());
        }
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
    let mut hold_commit =
        |path: &Path, stoppable: bool, tries: u32| -> bool { hold(path, stoppable, tries) };
    let upgrade = current.try_exists().map_err(|e| e.to_string())? || current.is_symlink();
    if upgrade {
        if paths.managed_version(current)? > *desired {
            return Err("A newer version is already installed.".into());
        }
        if previous.try_exists().map_err(|e| e.to_string())? {
            settle(previous, false, &mut hold_commit, || {
                fs::remove_dir_all(previous)
            })
            .map_err(|e| e.to_string())?;
        }
        #[cfg(target_os = "macos")]
        {
            if hold_commit(current, false, 0) {
                return Err(CANCELLED.into());
            }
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
            settle(current, true, &mut hold_commit, || {
                fs::rename(current, previous)
            })
            .map_err(|e| e.to_string())?;
            // Atomic commit boundary: if cancellation raced into the rename,
            // put `previous` right back and abort cleanly.
            if hold_commit(current, false, 0) {
                let _ = settle(previous, false, &mut |_, _, _| false, || {
                    fs::rename(previous, current)
                });
                return Err(CANCELLED.into());
            }
        }
    } else if hold_commit(current, false, 0) {
        return Err(CANCELLED.into());
    }
    if let Err(e) = settle(current, false, &mut hold_commit, || {
        fs::rename(next, current)
    }) {
        if upgrade {
            settle(previous, false, &mut hold_commit, || {
                fs::rename(previous, current)
            })
            .map_err(|err| err.to_string())?;
        }
        return Err(e.to_string());
    }
    if let Err(e) = register() {
        settle(current, false, &mut hold_commit, || {
            fs::rename(current, next)
        })
        .map_err(|err| err.to_string())?;
        if upgrade {
            settle(previous, false, &mut hold_commit, || {
                fs::rename(previous, current)
            })
            .map_err(|err| err.to_string())?;
        }
        return Err(e);
    }
    Ok(())
}

/// Runs a full versioned install/update under the exclusive install lock using
/// the legacy `AtomicBool` cancel flag (tests & headless paths).
#[allow(clippy::too_many_arguments, dead_code)]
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
    notify: impl FnMut(&str, bool),
) -> Result<Option<String>, String> {
    let gate = CancelGate::new();
    if cancel.load(Ordering::Acquire) {
        let _ = gate.request_cancel();
    }
    run_bounded_with_gate(
        paths,
        dir,
        payload,
        payload_subdir,
        expected_version,
        uninstaller_name,
        &gate,
        wait,
        limit,
        post_register,
        notify,
    )
}

/// X5: Runs a full versioned install/update under the exclusive install lock
/// with one atomic `CancelGate` (`Preparing -> Cancelled | Committing`),
/// transitioning to `Committing` right before the irreversible swap.
#[allow(clippy::too_many_arguments)]
pub fn run_bounded_with_gate(
    paths: &AppPaths,
    dir: &Path,
    payload: &[u8],
    payload_subdir: &str,
    expected_version: &str,
    uninstaller_name: &str,
    gate: &CancelGate,
    wait: bool,
    limit: Option<Duration>,
    post_register: impl FnOnce(&Path) -> Option<String>,
    mut notify: impl FnMut(&str, bool),
) -> Result<Option<String>, String> {
    let base = dir
        .parent()
        .ok_or_else(|| "Missing install parent directory".to_owned())?;
    fs::create_dir_all(base).map_err(|e| e.to_string())?;
    let _lock = closing::close_with_gate(paths, dir, gate, wait, limit, &mut notify)?;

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
    if gate.is_cancelled() {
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
    if gate.is_cancelled() {
        return Err(CANCELLED.into());
    }
    // X3: Record `.maktab-manifest` in the staged app folder so the shared
    // uninstaller knows every file setup created and never deletes unknown files.
    if next.is_dir() {
        crate::install::write_manifest_for_dir(&next)?;
    }
    if gate.is_cancelled() {
        return Err(CANCELLED.into());
    }
    let mut hold = |path: &Path, stoppable: bool, tries: u32| {
        if !stoppable && tries == 0 {
            if !gate.begin_commit() {
                return true;
            }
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
        stoppable && gate.is_cancelled()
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

    #[cfg(windows)]
    #[test]
    fn upgrade_waits_for_a_file_still_in_use() {
        use std::os::windows::fs::OpenOptionsExt;
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("current");
        let next = tmp.path().join("new");
        fixture(&paths, &dir, "0.2.1");
        fixture(&paths, &next, "0.6.58");
        // Like a helper process that has not exited yet: exclusive share mode 0.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(paths.executable(&dir))
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(900));
            drop(held);
        });
        switch(
            &paths,
            "0.6.58",
            "BareedUninstall.exe",
            &dir,
            &next,
            || Ok(()),
            &mut |_, _, _| false,
        )
        .unwrap();
        release.join().unwrap();
        assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.58");
    }

    #[cfg(windows)]
    #[test]
    fn cancel_stops_a_wait_for_a_file_in_use_and_leaves_the_install_alone() {
        use std::os::windows::fs::OpenOptionsExt;
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("current");
        let next = tmp.path().join("new");
        fixture(&paths, &dir, "0.2.1");
        fixture(&paths, &next, "0.6.58");
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(paths.executable(&dir))
            .unwrap();
        let mut heard = Vec::new();
        let result = switch(
            &paths,
            "0.6.58",
            "BareedUninstall.exe",
            &dir,
            &next,
            || Ok(()),
            &mut |_, stoppable, tries| {
                heard.push((stoppable, tries));
                tries == 3
            },
        );
        drop(held);
        assert_eq!(result.unwrap_err(), CANCELLED);
        assert_eq!(heard, [(true, 1), (true, 2), (true, 3)]);
        assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.2.1");
        assert_eq!(paths.managed_version(&next).unwrap().to_string(), "0.6.58");
        assert!(!paths.previous(&dir).exists());
    }

    #[cfg(windows)]
    #[test]
    fn a_setup_stopped_after_setting_the_uninstaller_aside_loses_nothing() {
        const CHILD: &str = "BAREED_TEST_STOP_SWITCH";
        let paths = AppPaths::bareed();
        let payload = |dir: &Path| {
            fs::create_dir_all(dir).unwrap();
            fs::write(paths.executable(dir), "new").unwrap();
            fs::write(paths.marker(dir), "0.6.58").unwrap();
            fs::write(dir.join("BareedUninstall.exe"), b"new uninstaller").unwrap();
        };
        if let Some(dir) = std::env::var_os(CHILD) {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            const FILE_SHARE_READ: u32 = 0x0000_0001;
            const FILE_SHARE_WRITE: u32 = 0x0000_0002;
            let dir = std::path::PathBuf::from(dir);
            let next = dir.with_file_name(".bareed-stage-aB3dE9").join("app");
            payload(&next);
            let _held = fs::File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(&next)
                .unwrap();
            let _ = switch(
                &paths,
                "0.6.58",
                "BareedUninstall.exe",
                &dir,
                &next,
                || Ok(()),
                &mut |_, _, tries| {
                    if tries > 0 {
                        std::process::exit(3);
                    }
                    false
                },
            );
            std::process::exit(4);
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("current");
        let stop = || {
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("BareedUninstall.exe"), b"uninstaller").unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "versioned::tests::a_setup_stopped_after_setting_the_uninstaller_aside_loses_nothing",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, &dir)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(3));
            assert_eq!(
                fs::read(dir.join("BareedUninstall.exe")).unwrap(),
                b"uninstaller"
            );
            assert!(!paths.unfinished_uninstall(&dir).exists());
            fs::rename(&dir, paths.unfinished_uninstall(&dir)).unwrap();
        };
        let uninstaller = || fs::read(dir.join("BareedUninstall.exe")).unwrap();
        let next = tmp.path().join(".bareed-stage-xY7z42/app");
        stop();
        let sweep = run_bounded(
            &paths,
            &dir,
            &[],
            "app",
            "0.6.58",
            "BareedUninstall.exe",
            &AtomicBool::new(false),
            false,
            None,
            |_| None,
            |_, _| {},
        );
        assert!(sweep.is_err() && !tmp.path().join(".bareed-stage-aB3dE9").exists());
        payload(&next);
        assert!(
            switch(
                &paths,
                "0.6.58",
                "BareedUninstall.exe",
                &dir,
                &next,
                || Err("shortcut failed".into()),
                &mut |_, _, _| false,
            )
            .is_err()
        );
        assert_eq!(uninstaller(), b"uninstaller");
        fs::remove_dir_all(&dir).unwrap();
        stop();
        recover(&paths, &dir, "BareedUninstall.exe").unwrap_err();
        assert_eq!(uninstaller(), b"uninstaller");
        switch(
            &paths,
            "0.6.58",
            "BareedUninstall.exe",
            &dir,
            &next,
            || Ok(()),
            &mut |_, _, _| false,
        )
        .unwrap();
        assert_eq!(uninstaller(), b"new uninstaller");
        assert!(!paths.unfinished_uninstall(&dir).exists());
        fs::create_dir(paths.unfinished_uninstall(&dir)).unwrap();
        fs::write(
            paths.unfinished_uninstall(&dir).join("BareedUninstall.exe"),
            b"old",
        )
        .unwrap();
        recover(&paths, &dir, "BareedUninstall.exe").unwrap();
        assert!(!paths.unfinished_uninstall(&dir).exists());
        assert_eq!(uninstaller(), b"new uninstaller");
    }

    #[test]
    fn stale_stages_removed_only_under_lock() {
        let paths = AppPaths::bareed();
        let root = tempfile::tempdir().unwrap();
        let current = root.path().join("current");
        let stale = root.path().join(".bareed-stage-xQ8a42");
        fs::create_dir(&stale).unwrap();
        let unrelated = root.path().join(".bareed-stage-personal-data");
        fs::create_dir(&unrelated).unwrap();
        let run = || {
            run_bounded(
                &paths,
                &current,
                &[],
                "app",
                "0.6.58",
                "BareedUninstall.exe",
                &AtomicBool::new(false),
                false,
                None,
                |_| None,
                |_, _| {},
            )
        };
        let lock = paths.lock(&current).unwrap();
        lock.try_lock().unwrap();
        assert!(run().is_err() && stale.exists());
        drop(lock);
        assert!(run().is_err());
        assert!(!stale.exists() && unrelated.exists());
    }

    #[test]
    fn x5_versioned_cancel_at_commit_boundary_leaves_existing_install_untouched() {
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("current");
        let next = tmp.path().join("next");
        fixture(&paths, &dir, "0.6.56");
        fixture(&paths, &next, "0.6.57");

        // Cancel wins right at the `hold(_, false, 0)` commit boundary:
        // `previous` is rolled back to `current` and 0.6.56 stays intact.
        let gate = CancelGate::new();
        let mut hold = |_path: &Path, stoppable: bool, tries: u32| {
            if !stoppable && tries == 0 {
                assert!(gate.request_cancel());
                return !gate.begin_commit();
            }
            false
        };
        let err = switch(
            &paths,
            "0.6.57",
            "BareedUninstall.exe",
            &dir,
            &next,
            || Ok(()),
            &mut hold,
        )
        .unwrap_err();
        assert_eq!(err, CANCELLED);
        assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.56");
        assert!(!paths.previous(&dir).exists());
    }
}
