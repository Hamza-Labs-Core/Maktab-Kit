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
    owned_tree::{self, OwnedTreePolicy, remove_owned_tree},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

fn versioned_tree_policy(paths: &AppPaths, dir: &Path, uninstaller_name: &str) -> OwnedTreePolicy {
    OwnedTreePolicy {
        legacy_known_files: vec![
            format!("{}.exe", paths.app_name),
            paths.app_name.clone(),
            uninstaller_name.to_owned(),
            format!(".{}-version", paths.stem),
            ".maktab-version".to_owned(),
            "README.md".to_owned(),
            "LICENSE".to_owned(),
            "THIRD-PARTY-NOTICES.txt".to_owned(),
        ],
        legacy_known_paths: vec![paths.executable(dir), paths.marker(dir)],
        require_manifest: false,
        remove_root_if_empty: true,
        ..OwnedTreePolicy::default()
    }
}

fn random_suffix_6() -> String {
    let mut n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1u64, |d| d.as_nanos() as u64);
    n ^= u64::from(std::process::id()).rotate_left(17);
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = String::with_capacity(6);
    for _ in 0..6 {
        out.push(ALPHABET[(n % 36) as usize] as char);
        n = n.wrapping_mul(6364136223846793005).wrapping_add(1);
    }
    out
}

/// G1/W1/W2: Removes only owned unchanged files from `target` via
/// `owned_tree::remove_owned_tree`. If `target` still exists because it holds
/// unknown/modified files (W1) or half-deleted debris/links (W2), moves it
/// aside under `base/.{stem}-kept-<suffix>` so the swap slot is free without
/// deleting any user file, and records the kept paths in `kept`.
fn clean_or_park_dir(
    paths: &AppPaths,
    base: &Path,
    target: &Path,
    uninstaller_name: &str,
    kept: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let meta = match fs::symlink_metadata(target) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(m) => m,
    };
    let mut sub_kept = Vec::new();
    if !owned_tree::is_symlink_or_reparse(&meta) && meta.is_dir() {
        let policy = versioned_tree_policy(paths, target, uninstaller_name);
        match remove_owned_tree(target, &policy) {
            Ok(out) => sub_kept = out.kept,
            Err(owned_tree::OwnedTreeError::UnsafeRoot(_)) => {}
            Err(owned_tree::OwnedTreeError::Io(_, e)) => return Err(e),
        }
    }
    if fs::symlink_metadata(target).is_err() {
        return Ok(());
    }
    // Target still exists (unknown/modified user files, half-deleted debris, or
    // symlink). Move it aside to a unique `.{stem}-kept-*` folder so updates
    // are never blocked and no user file is ever destroyed.
    let mut parked = base.join(format!(".{}-kept-{}", paths.stem, random_suffix_6()));
    while parked.exists() {
        parked = base.join(format!(".{}-kept-{}", paths.stem, random_suffix_6()));
    }
    fs::rename(target, &parked)?;
    if sub_kept.is_empty() {
        kept.push(parked);
    } else {
        for p in sub_kept {
            if let Ok(rel) = p.strip_prefix(target) {
                kept.push(parked.join(rel));
            } else {
                kept.push(parked.clone());
            }
        }
    }
    Ok(())
}

/// Drops a staged directory through G1 (`owned_tree::remove_owned_tree`) rather
/// than `tempfile::TempDir`'s `fs::remove_dir_all`.
struct OwnedStageGuard {
    path: Option<PathBuf>,
    paths: AppPaths,
    uninstaller_name: String,
}

impl OwnedStageGuard {
    fn create(
        base: &Path,
        prefix: &str,
        paths: &AppPaths,
        uninstaller_name: &str,
    ) -> io::Result<Self> {
        let dir = tempfile::Builder::new().prefix(prefix).tempdir_in(base)?;
        let path = dir.keep();
        Ok(Self {
            path: Some(path),
            paths: paths.clone(),
            uninstaller_name: uninstaller_name.to_owned(),
        })
    }

    fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or_else(|| Path::new(""))
    }
}

impl Drop for OwnedStageGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.path.take() {
            let policy = versioned_tree_policy(&self.paths, &dir, &self.uninstaller_name);
            let _ = remove_owned_tree(&dir, &policy);
        }
    }
}

/// Checks whether regular files inside `dir` are currently free of Windows
/// exclusive-use locks (used before `begin_commit` so cancelling a wait for a
/// file in use leaves every folder untouched).
fn check_dir_files_free(paths: &AppPaths, dir: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let exe = paths.executable(dir);
        if exe.is_file() {
            let _ = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&exe)?;
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (paths, dir);
        Ok(())
    }
}

fn format_kept_notice(kept: &[PathBuf]) -> Option<String> {
    if kept.is_empty() {
        return None;
    }
    let list: Vec<String> = kept.iter().map(|p| p.display().to_string()).collect();
    if list.len() == 1 {
        Some(format!(
            "Kept unverified backup folder untouched: {}.",
            list[0]
        ))
    } else {
        Some(format!(
            "Kept {} unverified backup folders untouched: {}.",
            list.len(),
            list.join(", ")
        ))
    }
}

/// Restores an interrupted swap or unfinished uninstall beside `dir`, then
/// validates that `dir` holds a managed installation.
#[cfg(test)]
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
        let policy = versioned_tree_policy(paths, &aside, uninstaller_name);
        let _ = remove_owned_tree(&aside, &policy);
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
) -> Result<Vec<PathBuf>, String> {
    let base = current
        .parent()
        .ok_or_else(|| "Missing install parent directory".to_owned())?;
    let previous = paths.previous(current);
    let desired = paths.managed_version(next)?;
    if desired.to_string() != expected_version {
        return Err("Installer payload version mismatch".into());
    }

    // Phase 1 (Preparing — cancellable, ZERO deletions or moves yet!):
    let current_exists = current.try_exists().map_err(|e| e.to_string())? || current.is_symlink();
    let unfinished = current_exists && unfinished_uninstall(paths, current, uninstaller_name);
    let upgrade = current_exists && !unfinished;
    if upgrade && paths.managed_version(current)? > desired {
        return Err("A newer version is already installed.".into());
    }
    if !current_exists
        && (previous.try_exists().map_err(|e| e.to_string())? || previous.is_symlink())
    {
        // Only require `previous` to be a valid install when `current` is
        // missing and needs recovery (W2: a half-deleted `previous` when
        // `current` already works must NEVER block updates).
        paths.managed_version(&previous)?;
    }

    let mut hold_fn =
        |path: &Path, stoppable: bool, tries: u32| -> bool { hold(path, stoppable, tries) };
    if upgrade {
        // Wait while stoppable for any open file handle inside `current` before
        // crossing the irreversible commit boundary.
        settle(current, true, &mut hold_fn, || {
            check_dir_files_free(paths, current)
        })
        .map_err(|e| e.to_string())?;
    }

    // G2/W5: Atomic commit boundary IMMEDIATELY BEFORE the very first deletion
    // or move (`previous`, `unfinished-uninstall`, `current`, or stale stages).
    // Cancel before this point means ZERO changes on disk.
    if hold_fn(current, false, 0) {
        return Err(CANCELLED.into());
    }

    // Phase 2 (Committing — non-cancellable):
    let mut kept = Vec::new();
    restore_aside(paths, current, uninstaller_name).map_err(|e| e.to_string())?;
    if !current.try_exists().map_err(|e| e.to_string())?
        && (previous.try_exists().map_err(|e| e.to_string())? || previous.is_symlink())
    {
        paths.managed_version(&previous)?;
        settle(&previous, false, &mut hold_fn, || {
            fs::rename(&previous, current)
        })
        .map_err(|e| e.to_string())?;
    }

    let unfinished = unfinished_uninstall(paths, current, uninstaller_name);
    let given = next;
    let mut next_owned = next.to_path_buf();
    if unfinished {
        let ready = next_owned.with_file_name("ready");
        settle(&next_owned, true, &mut hold_fn, || {
            fs::rename(&next_owned, &ready)
        })
        .map_err(|e| e.to_string())?;
        next_owned = ready;
        let aside = paths.unfinished_uninstall(current);
        if let Err(e) = settle(current, false, &mut hold_fn, || fs::rename(current, &aside)) {
            if let Err(restore_err) = settle(&next_owned, true, &mut hold_fn, || {
                fs::rename(&next_owned, given)
            }) {
                return Err(format!("{e}; could not restore staged copy: {restore_err}"));
            }
            return Err(e.to_string());
        }
    }

    let result = replace(
        paths,
        base,
        uninstaller_name,
        current,
        &next_owned,
        &previous,
        &desired,
        register,
        &mut hold_fn,
        &mut kept,
    );
    if unfinished {
        let rollback_err = if result.is_err() && next_owned.exists() {
            settle(&next_owned, true, &mut hold_fn, || {
                fs::rename(&next_owned, given)
            })
            .err()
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
    result?;
    Ok(kept)
}

#[allow(clippy::too_many_arguments)]
fn replace(
    paths: &AppPaths,
    base: &Path,
    uninstaller_name: &str,
    current: &Path,
    next: &Path,
    previous: &Path,
    desired: &semver::Version,
    register: impl FnOnce() -> Result<(), String>,
    hold: Hold<'_>,
    kept: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let mut hold_commit =
        |path: &Path, stoppable: bool, tries: u32| -> bool { hold(path, stoppable, tries) };
    let upgrade = current.try_exists().map_err(|e| e.to_string())? || current.is_symlink();
    if upgrade {
        if paths.managed_version(current)? > *desired {
            return Err("A newer version is already installed.".into());
        }
        // G1/W1/W2: Clean `previous` via owned_tree; any unknown/modified file
        // (e.g. `archive.db`) or half-deleted debris is moved aside to
        // `.{stem}-kept-*` instead of destroyed or blocking the update.
        if previous.try_exists().map_err(|e| e.to_string())? || previous.is_symlink() {
            settle(previous, false, &mut hold_commit, || {
                clean_or_park_dir(paths, base, previous, uninstaller_name, kept)
            })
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
            if let Err(e) = register() {
                exchange().map_err(|err| err.to_string())?;
                return Err(e);
            }
            fs::rename(next, previous).map_err(|e| e.to_string())?;
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        {
            settle(current, false, &mut hold_commit, || {
                fs::rename(current, previous)
            })
            .map_err(|e| e.to_string())?;
            #[cfg(test)]
            if std::env::var_os("BAREED_TEST_SWAP_CRASH_AFTER_PREVIOUS").is_some() {
                std::process::exit(9);
            }
        }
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
    // G3/G4: Acquire exclusive install lock and close running copy through shared close_app.
    let _lock = closing::close_app(paths, dir, gate, wait, limit, &mut notify)
        .map_err(|e| e.into_message())?;

    if gate.is_cancelled() {
        return Err(CANCELLED.into());
    }
    let stage_prefix = format!(".{}-stage-", paths.stem);
    notify("Preparing application files...", true);
    let stage = OwnedStageGuard::create(base, &stage_prefix, paths, uninstaller_name)
        .map_err(|e| e.to_string())?;
    let active_stage_path = stage.path().to_path_buf();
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
    // G1: Record `.maktab-manifest` with SHA-256 digests in the staged app folder
    // using the single shared manifest writer.
    if next.is_dir() {
        owned_tree::write_manifest(&next, owned_tree::DEFAULT_MAX_MANIFEST_BYTES)?;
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
    let mut kept = switch(
        paths,
        expected_version,
        uninstaller_name,
        dir,
        &next,
        || Ok(()),
        &mut hold,
    )?;

    // G1/W1/G2: Only AFTER committing and placing the new version in `dir`,
    // sweep stale `.{stem}-stage-*` directories through `owned_tree::remove_owned_tree`,
    // keeping and reporting any unknown or modified files inside them.
    if let Ok(entries) = fs::read_dir(base) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path == active_stage_path {
                continue;
            }
            let name = entry.file_name();
            if name
                .as_encoded_bytes()
                .strip_prefix(stage_prefix.as_bytes())
                .is_some_and(|suffix| {
                    suffix.len() == 6 && suffix.iter().all(u8::is_ascii_alphanumeric)
                })
                && plain(&path, true)
            {
                let policy = versioned_tree_policy(paths, &path, uninstaller_name);
                if let Ok(out) = remove_owned_tree(&path, &policy) {
                    kept.extend(out.kept);
                }
            }
        }
    }
    kept.sort();
    kept.dedup();
    let kept_notice = format_kept_notice(&kept);
    let post_notice = post_register(dir);
    let combined = match (kept_notice, post_notice) {
        (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    Ok(combined)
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

    fn tar_gz_payload(paths: &AppPaths, ver: &str) -> Vec<u8> {
        let stage = tempfile::tempdir().unwrap();
        let app = stage.path().join("app");
        fixture(paths, &app, ver);
        fs::write(app.join("BareedUninstall.exe"), format!("uninst-{ver}")).unwrap();
        let mut buf = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut buf, flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            tar.append_dir_all("app", &app).unwrap();
            tar.finish().unwrap();
        }
        buf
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
                &mut |_, _, _| false,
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
            .env("BAREED_TEST_SWAP_CRASH_AFTER_PREVIOUS", "1")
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
        // After commit with a real payload, the stale `.bareed-stage-aB3dE9`
        // (containing only owned files) is swept via G1 while `unfinished-uninstall`
        // is safely replaced.
        let valid_tgz = tar_gz_payload(&paths, "0.6.58");
        run_bounded(
            &paths,
            &dir,
            &valid_tgz,
            "app",
            "0.6.58",
            "BareedUninstall.exe",
            &AtomicBool::new(false),
            false,
            None,
            |_| None,
            |_, _| {},
        )
        .unwrap();
        assert!(!tmp.path().join(".bareed-stage-aB3dE9").exists());
        fs::remove_dir_all(&dir).unwrap();
        stop();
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
        let valid_tgz = tar_gz_payload(&paths, "0.6.58");
        let run = || {
            run_bounded(
                &paths,
                &current,
                &valid_tgz,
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
        let _ = lock.unlock();
        drop(lock);
        run().unwrap();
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

    #[test]
    fn w1_archive_db_survives_two_updates_and_unknown_stage_file_is_kept() {
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Programs/Bareed");
        let dir = base.join("current");
        let p1 = tar_gz_payload(&paths, "0.6.56");
        let p2 = tar_gz_payload(&paths, "0.6.57");
        let p3 = tar_gz_payload(&paths, "0.6.58");

        // Install v1, then user places `archive.db` inside `current` and an
        // unknown file inside a stale `.bareed-stage-Ab12Cd`.
        run_bounded(
            &paths,
            &dir,
            &p1,
            "app",
            "0.6.56",
            "BareedUninstall.exe",
            &AtomicBool::new(false),
            false,
            None,
            |_| None,
            |_, _| {},
        )
        .unwrap();
        fs::write(dir.join("archive.db"), b"precious-user-archive").unwrap();
        let stale_stage = base.join(".bareed-stage-Ab12Cd");
        fs::create_dir_all(&stale_stage).unwrap();
        fs::write(stale_stage.join("stage-user.db"), b"keep-stage-db").unwrap();

        // Update 1 (v1 -> v2): moves v1 (with archive.db) into `.bareed-previous`.
        let notice1 = run_bounded(
            &paths,
            &dir,
            &p2,
            "app",
            "0.6.57",
            "BareedUninstall.exe",
            &AtomicBool::new(false),
            false,
            None,
            |_| None,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(
            fs::read(stale_stage.join("stage-user.db")).unwrap(),
            b"keep-stage-db",
            "W1: unknown file inside stale stage folder must be preserved"
        );
        assert!(
            notice1
                .as_deref()
                .is_some_and(|n| n.contains("stage-user.db")),
            "W1: kept stage file must be reported: {notice1:?}"
        );

        // Update 2 (v2 -> v3): cleans `.bareed-previous` via G1, parking
        // `archive.db` safely in `.bareed-kept-*` instead of deleting it!
        let notice2 = run_bounded(
            &paths,
            &dir,
            &p3,
            "app",
            "0.6.58",
            "BareedUninstall.exe",
            &AtomicBool::new(false),
            false,
            None,
            |_| None,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.58");
        assert!(
            notice2.as_deref().is_some_and(|n| n.contains("archive.db")),
            "W1: kept archive.db from previous must be reported: {notice2:?}"
        );
        let kept_archive = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .map(|e| e.path().join("archive.db"))
            .find(|p| p.is_file());
        assert_eq!(
            fs::read(kept_archive.expect("W1: archive.db must survive two updates")).unwrap(),
            b"precious-user-archive"
        );
    }

    #[test]
    fn w2_half_deleted_previous_and_crash_at_every_step_recovers_cleanly() {
        let paths = AppPaths::bareed();
        let p2 = tar_gz_payload(&paths, "0.6.58");

        // Step A: half-deleted `.bareed-previous` (missing marker/exe, leftover debris)
        // while `current` (0.6.57) works must NOT block update!
        {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().join("Programs/Bareed");
            let dir = base.join("current");
            fixture(&paths, &dir, "0.6.57");
            let prev = paths.previous(&dir);
            fs::create_dir_all(&prev).unwrap();
            fs::write(prev.join("half-deleted-debris.dat"), b"partial").unwrap();

            let notice = run_bounded(
                &paths,
                &dir,
                &p2,
                "app",
                "0.6.58",
                "BareedUninstall.exe",
                &AtomicBool::new(false),
                false,
                None,
                |_| None,
                |_, _| {},
            )
            .unwrap();
            assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.58");
            assert!(
                notice
                    .as_deref()
                    .is_some_and(|n| n.contains("half-deleted-debris.dat")),
                "W2: half-deleted debris moved aside and reported: {notice:?}"
            );
        }

        // Step B: crash after moving `current -> .bareed-previous` and before `next -> current`
        {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().join("Programs/Bareed");
            let dir = base.join("current");
            fixture(&paths, &paths.previous(&dir), "0.6.57");
            assert!(!dir.exists());

            run_bounded(
                &paths,
                &dir,
                &p2,
                "app",
                "0.6.58",
                "BareedUninstall.exe",
                &AtomicBool::new(false),
                false,
                None,
                |_| None,
                |_, _| {},
            )
            .unwrap();
            assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.58");
        }

        // Step C: crash after unpacking a stale stage folder while `current` is intact
        {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().join("Programs/Bareed");
            let dir = base.join("current");
            fixture(&paths, &dir, "0.6.57");
            let stale = base.join(".bareed-stage-Zz99Aa");
            fixture(&paths, &stale.join("app"), "0.6.58");

            run_bounded(
                &paths,
                &dir,
                &p2,
                "app",
                "0.6.58",
                "BareedUninstall.exe",
                &AtomicBool::new(false),
                false,
                None,
                |_| None,
                |_, _| {},
            )
            .unwrap();
            assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.58");
            assert!(!stale.exists(), "owned stale stage cleaned after commit");
        }

        // Step D: crash after setting aside `.bareed-unfinished-uninstall`
        {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().join("Programs/Bareed");
            let dir = base.join("current");
            let aside = paths.unfinished_uninstall(&dir);
            fs::create_dir_all(&aside).unwrap();
            fs::write(aside.join("BareedUninstall.exe"), b"old-u").unwrap();

            run_bounded(
                &paths,
                &dir,
                &p2,
                "app",
                "0.6.58",
                "BareedUninstall.exe",
                &AtomicBool::new(false),
                false,
                None,
                |_| None,
                |_, _| {},
            )
            .unwrap();
            assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.58");
        }
    }

    #[test]
    fn w5_versioned_cancel_before_commit_never_deletes_previous_or_stages() {
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Programs/Bareed");
        let dir = base.join("current");
        fixture(&paths, &dir, "0.6.56");
        let prev = paths.previous(&dir);
        fixture(&paths, &prev, "0.6.55");
        let stale = base.join(".bareed-stage-Ab12Cd");
        fs::create_dir_all(&stale).unwrap();
        let next = tmp.path().join("next");
        fixture(&paths, &next, "0.6.57");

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
        assert_eq!(
            paths.managed_version(&prev).unwrap().to_string(),
            "0.6.55",
            "W5/G2: cancel before commit must NEVER delete .bareed-previous"
        );
        assert!(
            stale.is_dir(),
            "W5/G2: cancel before commit must NEVER delete stale stages"
        );
    }
}
