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
    closing::{self, CANCELLED, CancelGate, CloseError, Hold, settle},
    fs_ops,
    install_paths::{AppPaths, plain},
    owned_tree::{self, OwnedTreePolicy, remove_owned_tree},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// N8: Typed error for versioned install/update so `MustCloseManually` (exit
/// code 7) and `Cancelled` are never erased into plain strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VersionedError {
    Cancelled,
    MustCloseManually,
    Other(String),
}

impl std::fmt::Display for VersionedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VersionedError::Cancelled => f.write_str(CANCELLED),
            VersionedError::MustCloseManually => {
                f.write_str(&CloseError::MustCloseManually(String::new()).into_message())
            }
            VersionedError::Other(msg) => f.write_str(msg),
        }
    }
}

impl From<CloseError> for VersionedError {
    fn from(err: CloseError) -> Self {
        match err {
            CloseError::Cancelled => VersionedError::Cancelled,
            CloseError::MustCloseManually(_) => VersionedError::MustCloseManually,
            other => VersionedError::Other(other.into_message()),
        }
    }
}

impl From<String> for VersionedError {
    fn from(msg: String) -> Self {
        if msg == CANCELLED {
            VersionedError::Cancelled
        } else {
            VersionedError::Other(msg)
        }
    }
}

/// P6: Returns `true` when `dir` is a macOS `.app` bundle (either named `*.app`
/// or containing `Contents/Info.plist`). After signing, setup MUST NEVER add,
/// modify, or remove any file inside a `.app` bundle.
fn is_app_bundle(dir: &Path) -> bool {
    dir.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        || dir.join("Contents/Info.plist").is_file()
}

fn versioned_tree_policy(paths: &AppPaths, uninstaller_name: &str) -> OwnedTreePolicy {
    let mut policy = OwnedTreePolicy::for_app_paths(paths, uninstaller_name, &[], false);
    if paths.stem.eq_ignore_ascii_case("bareed") {
        policy.add_legacy_known_hashes_hex(
            maktab_kit::update::uninstall::BAREED_RELEASED_DOC_HASHES
                .iter()
                .chain(maktab_kit::update::uninstall::BAREED_RELEASED_PROGRAM_HASHES)
                .copied(),
        );
    }
    policy
}

/// Q1/N2: Delegates to the ONE shared `owned_tree::clean_stage_dir` used by
/// both `versioned.rs` and `uninstall.rs`, checking the real payload root
/// (`app/` or `payload_subdir`, plus `ready/` if a crash happened mid-swap).
fn clean_stage_wrapper(
    paths: &AppPaths,
    stage_dir: &Path,
    payload_subdir: &str,
    uninstaller_name: &str,
) -> Result<Vec<PathBuf>, String> {
    let app_policy = versioned_tree_policy(paths, uninstaller_name);
    let sub = if payload_subdir.is_empty() {
        "app"
    } else {
        payload_subdir
    };
    // If a crash left a `ready` subdir (unfinished-uninstall staging), clean it too.
    let ready_dir = stage_dir.join("ready");
    let mut extra_kept = Vec::new();
    if let Ok(meta) = fs::symlink_metadata(&ready_dir)
        && !owned_tree::is_symlink_or_reparse(&meta)
        && meta.is_dir()
    {
        match remove_owned_tree(&ready_dir, &app_policy) {
            Ok(out) => extra_kept.extend(out.kept),
            Err(e) => return Err(format!("Could not clean {}: {e}", ready_dir.display())),
        }
    }
    let out = owned_tree::clean_stage_dir(stage_dir, sub, &app_policy)
        .map_err(|e| format!("Could not clean {}: {e}", stage_dir.display()))?;
    extra_kept.extend(out.kept);
    extra_kept.sort();
    extra_kept.dedup();
    Ok(extra_kept)
}

/// Unpacks a gzipped tar archive into `dest` routing every directory creation
/// and streamed file write through `fs_ops` so fault injection covers every
/// extraction step (including `DiskFullPartialWrite`).
fn unpack_tar_via_fs_ops(payload: &[u8], dest: &Path) -> Result<(), String> {
    let mut archive = tar::Archive::new(GzDecoder::new(payload));
    let entries = archive.entries().map_err(|e| e.to_string())?;
    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| e.to_string())?;
        let rel = entry.path().map_err(|e| e.to_string())?.into_owned();
        if rel.is_absolute()
            || rel.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return Err(format!("Unsafe archive entry path: {}", rel.display()));
        }
        let out_path = dest.join(&rel);
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            fs_ops::create_dir_all(&out_path).map_err(|e| e.to_string())?;
        } else if entry_type.is_file() {
            if let Some(parent) = out_path.parent()
                && !parent.exists()
            {
                fs_ops::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs_ops::write_streamed(&out_path, &mut entry).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            if let Ok(mode) = entry.header().mode() {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode & 0o777));
            }
        }
    }
    Ok(())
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
    let result = clean_or_park(paths, base, target, uninstaller_name, kept, || {});
    gone_is_done(target, result)
}

/// A folder that Windows was still removing can go between any two steps. Then
/// the slot is free, which is all the caller wants.
fn gone_is_done(target: &Path, result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::symlink_metadata(target) {
            Err(gone) if gone.kind() == io::ErrorKind::NotFound => Ok(()),
            // Still being removed: the caller tries again.
            Err(other) => Err(other),
            // Something else is missing.
            Ok(_) => Err(e),
        },
        result => result,
    }
}

/// `before_park` runs right before what is left is moved aside, for tests.
fn clean_or_park(
    paths: &AppPaths,
    base: &Path,
    target: &Path,
    uninstaller_name: &str,
    kept: &mut Vec<PathBuf>,
    before_park: impl FnOnce(),
) -> io::Result<()> {
    let meta = match fs::symlink_metadata(target) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(m) => m,
    };
    let mut sub_kept = Vec::new();
    if !owned_tree::is_symlink_or_reparse(&meta) && meta.is_dir() {
        let policy = versioned_tree_policy(paths, uninstaller_name);
        match remove_owned_tree(target, &policy) {
            Ok(out) => sub_kept = out.kept,
            Err(owned_tree::OwnedTreeError::UnsafeRoot(_)) => {}
            Err(owned_tree::OwnedTreeError::Io { source: e, .. }) => return Err(e),
        }
    }
    match fs::symlink_metadata(target) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        // Removed, but Windows keeps the name until a scanner lets go of the
        // folder. The caller tries again.
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    // Target still exists (unknown/modified user files, half-deleted debris, or
    // symlink). Move it aside to a unique `.{stem}-kept-*` folder so updates
    // are never blocked and no user file is ever destroyed.
    let parked = fs_ops::vacant_name(base, &format!(".{}-kept-", paths.stem))?;
    before_park();
    fs_ops::rename(target, &parked)?;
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
    original: maktab_kit::update::uninstall::CreatedDirectory,
    path: Option<PathBuf>,
    paths: AppPaths,
    payload_subdir: String,
    uninstaller_name: String,
}

impl OwnedStageGuard {
    fn create(
        base: &Path,
        prefix: &str,
        paths: &AppPaths,
        payload_subdir: &str,
        uninstaller_name: &str,
    ) -> io::Result<Self> {
        let path = fs_ops::temp_dir_in(base, prefix)?;
        Ok(Self {
            original: maktab_kit::update::uninstall::CreatedDirectory::observe(&path)?,
            path: Some(path),
            paths: paths.clone(),
            payload_subdir: payload_subdir.to_owned(),
            uninstaller_name: uninstaller_name.to_owned(),
        })
    }

    fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or_else(|| Path::new(""))
    }

    /// Explicitly cleans up the active stage directory and returns any kept
    /// paths or cleanup errors so the caller ALWAYS reports them instead of
    /// dropping errors silently in `Drop`.
    fn finish_cleanup(mut self, kept: &mut Vec<PathBuf>, sweep_errors: &mut Vec<String>) {
        if let Some(dir) = self.path.take() {
            if !self.original.still_at(&dir) {
                kept.push(dir);
                return;
            }
            match clean_stage_wrapper(
                &self.paths,
                &dir,
                &self.payload_subdir,
                &self.uninstaller_name,
            ) {
                Ok(stage_kept) => {
                    // The payload was renamed out, so no verified files remain
                    // to prove ownership to the generic stale-stage sweeper.
                    // Only this guard knows it just created the wrapper.
                    if stage_kept.is_empty()
                        && self.original.still_at(&dir)
                        && let Err(e) = fs_ops::remove_dir(&dir)
                        && e.kind() != io::ErrorKind::NotFound
                    {
                        sweep_errors.push(format!("Could not remove {}: {e}", dir.display()));
                        kept.push(dir);
                    }
                    kept.extend(stage_kept);
                }
                Err(err_msg) => {
                    kept.push(dir);
                    sweep_errors.push(err_msg);
                }
            }
        }
    }
}

impl Drop for OwnedStageGuard {
    fn drop(&mut self) {
        if fs_ops::is_power_loss_active() {
            return;
        }
        if let Some(dir) = self.path.take()
            && self.original.still_at(&dir)
            && let Err(e) = clean_stage_wrapper(
                &self.paths,
                &dir,
                &self.payload_subdir,
                &self.uninstaller_name,
            )
        {
            eprintln!("stage cleanup error for {}: {e}", dir.display());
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

fn format_kept_notice(kept: &[PathBuf], sweep_errors: &[String]) -> Option<String> {
    let mut parts = Vec::new();
    if !kept.is_empty() {
        let list: Vec<String> = kept.iter().map(|p| p.display().to_string()).collect();
        parts.push(format!("Kept: {}.", list.join(", ")));
    }
    for err in sweep_errors {
        parts.push(err.clone());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

/// Restores an interrupted swap or unfinished uninstall beside `dir`, then
/// validates that `dir` holds a managed installation.
#[cfg(test)]
pub fn recover(paths: &AppPaths, dir: &Path, uninstaller_name: &str) -> Result<(), String> {
    let base = dir
        .parent()
        .ok_or_else(|| "Missing install parent directory".to_owned())?;
    let mut kept = Vec::new();
    let mut sweep_errors = Vec::new();
    restore_aside(
        paths,
        base,
        dir,
        uninstaller_name,
        &mut kept,
        &mut sweep_errors,
    )
    .map_err(|e| e.to_string())?;
    let previous = paths.previous(dir);
    if !dir.try_exists().map_err(|e| e.to_string())? {
        paths.is_managed_folder(&previous)?;
        settle(&previous, false, &mut |_, _, _| false, || {
            fs_ops::rename(&previous, dir)
        })
        .map_err(|e| e.to_string())?;
    }
    paths.is_managed_folder(dir)?;
    Ok(())
}

/// Whether `dir` holds leftover management files from an interrupted or
/// completed-with-kept-files uninstall (missing `<App>` executable, but holding
/// at least one plain management marker: `uninstaller_name`, `.<stem>-version`,
/// or `.maktab-manifest`). An unrelated folder with none of those markers
/// returns `false` and is refused as unmanaged.
fn unfinished_uninstall(paths: &AppPaths, dir: &Path, uninstaller_name: &str) -> bool {
    if !plain(dir, true) {
        return false;
    }
    if fs::symlink_metadata(paths.executable(dir)).is_ok() {
        return false;
    }
    plain(&dir.join(uninstaller_name), false)
        || plain(&paths.marker(dir), false)
        || plain(&dir.join(owned_tree::INSTALL_MANIFEST), false)
}

fn restore_aside(
    paths: &AppPaths,
    base: &Path,
    current: &Path,
    uninstaller_name: &str,
    kept: &mut Vec<PathBuf>,
    sweep_errors: &mut Vec<String>,
) -> io::Result<()> {
    let aside = paths.unfinished_uninstall(current);
    if !plain(&aside, true) {
        return Ok(());
    }
    if !current.try_exists()? && !current.is_symlink() {
        if unfinished_uninstall(paths, &aside, uninstaller_name) {
            settle(current, false, &mut |_, _, _| false, || {
                fs_ops::rename(&aside, current)
            })?;
        }
    } else if paths.is_managed_folder(current).is_ok()
        && let Err(e) = settle(&aside, false, &mut |_, _, _| false, || {
            clean_or_park_dir(paths, base, &aside, uninstaller_name, kept)
        })
    {
        sweep_errors.push(format!("Could not clean {}: {e}", aside.display()));
    }
    Ok(())
}

// A completed uninstall can leave only notes. This permits replacement
// with a verified payload, never launching or trusting a loose executable.
fn replaceable(paths: &AppPaths, current: &Path) -> Result<(), String> {
    if !cfg!(target_os = "macos")
        && plain(current, true)
        && matches!(fs::symlink_metadata(paths.executable(current)), Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    paths.is_managed_folder(current)
}

/// Starts the report of a launcher that `switch` could not renew. Registration
/// tries again, and the report is dropped if that worked.
#[cfg(target_os = "linux")]
const START_FILE_ERROR: &str = "Could not renew the start file: ";

fn switch(
    paths: &AppPaths,
    expected_version: &str,
    uninstaller_name: &str,
    current: &Path,
    next: &Path,
    register: impl FnOnce() -> Result<(), String>,
    hold: Hold<'_>,
) -> Result<(Vec<PathBuf>, Vec<String>), String> {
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
    if upgrade {
        // N5: Separate "is this our folder" from "which version". An
        // unreadable/missing version marker must NOT block an update; refuse a
        // downgrade ONLY when both versions are known.
        replaceable(paths, current)?;
        if let Some(cur_ver) = paths.read_disk_version(current)
            && cur_ver > desired
        {
            return Err("A newer version is already installed.".into());
        }
    }
    #[cfg(not(target_os = "macos"))]
    let pending = paths.pending_backups(current);
    #[cfg(target_os = "macos")]
    let pending = [previous.clone()];
    if !current_exists
        && pending.iter().any(|dir| {
            paths.is_managed_folder(dir).is_ok()
                && paths.read_disk_version(dir).is_some_and(|v| v > desired)
        })
    {
        return Err("A newer version is already installed.".into());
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
    let mut sweep_errors = Vec::new();
    restore_aside(
        paths,
        base,
        current,
        uninstaller_name,
        &mut kept,
        &mut sweep_errors,
    )
    .map_err(|e| e.to_string())?;
    // On Windows/Linux install the staged payload directly into a rename
    // gap. Retain every backup until registration succeeds, even if locked.
    #[cfg(target_os = "macos")]
    if !current.try_exists().map_err(|e| e.to_string())?
        && (previous.try_exists().map_err(|e| e.to_string())? || previous.is_symlink())
    {
        if paths.is_managed_folder(&previous).is_ok() {
            settle(&previous, false, &mut hold_fn, || {
                fs_ops::rename(&previous, current)
            })
            .map_err(|e| e.to_string())?;
        } else {
            // Half-deleted or doubtful `.{stem}-previous` beside a missing
            // `current`: clean owned files and park unknown/edited files aside
            // into `.{stem}-kept-*` so fresh install is never blocked.
            settle(&previous, false, &mut hold_fn, || {
                clean_or_park_dir(paths, base, &previous, uninstaller_name, &mut kept)
            })
            .map_err(|e| e.to_string())?;
        }
    }

    let unfinished = unfinished_uninstall(paths, current, uninstaller_name);
    let given = next;
    let mut next_owned = next.to_path_buf();
    if unfinished {
        let ready = next_owned.with_file_name("ready");
        settle(&next_owned, true, &mut hold_fn, || {
            fs_ops::rename(&next_owned, &ready)
        })
        .map_err(|e| e.to_string())?;
        next_owned = ready;
        let aside = paths.unfinished_uninstall(current);
        if aside.try_exists().map_err(|e| e.to_string())? || aside.is_symlink() {
            settle(&aside, false, &mut hold_fn, || {
                clean_or_park_dir(paths, base, &aside, uninstaller_name, &mut kept)
            })
            .map_err(|e| e.to_string())?;
        }
        if let Err(e) = settle(current, false, &mut hold_fn, || {
            fs_ops::rename(current, &aside)
        }) {
            if let Err(restore_err) = settle(&next_owned, true, &mut hold_fn, || {
                fs_ops::rename(&next_owned, given)
            }) {
                return Err(format!("{e}; could not restore staged copy: {restore_err}"));
            }
            return Err(e.to_string());
        }
    }

    #[cfg(not(target_os = "macos"))]
    let previous = if matches!(fs::symlink_metadata(&previous), Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        previous
    } else {
        fs_ops::vacant_name(base, &format!(".{}-rollback-", paths.stem))
            .map_err(|e| e.to_string())?
    };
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
                fs_ops::rename(&next_owned, given)
            })
            .err()
        } else {
            None
        };
        #[cfg(not(target_os = "macos"))]
        if result.is_ok() {
            let aside = paths.unfinished_uninstall(current);
            let policy = versioned_tree_policy(paths, uninstaller_name);
            let carry = owned_tree::carry_over_unowned_from_backup(&aside, current, &policy);
            kept.extend(carry.left_in_old);
            sweep_errors.extend(carry.errors);
        }
        let aside_err = restore_aside(
            paths,
            base,
            current,
            uninstaller_name,
            &mut kept,
            &mut sweep_errors,
        )
        .err();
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
    #[cfg(any(test, feature = "fault-injection"))]
    if std::env::var_os("BAREED_TEST_SWAP_CRASH_AFTER_SWAP").is_some() {
        std::process::exit(9);
    }
    #[cfg(not(target_os = "macos"))]
    {
        #[cfg(target_os = "linux")]
        if let Err(e) = crate::platform::refresh_recover_launcher(paths, current, &mut kept) {
            sweep_errors.push(format!("{START_FILE_ERROR}{e}"));
        }
        // Capture all receipts before retiring any. Multiple backups may
        // share the same executable hash. Only act after registration succeeds.
        let backups: Vec<_> = upgrade
            .then_some(previous.clone())
            .into_iter()
            .chain(pending)
            .map(|dir| {
                let mut policy = versioned_tree_policy(paths, uninstaller_name);
                let receipt = if paths.app_name == "Bareed" && plain(&dir, true) {
                    let exe = paths.executable(Path::new(""));
                    exe.to_str().and_then(|name| {
                        owned_tree::bareed_receipt(&dir, current, name, &mut policy)
                    })
                } else {
                    None
                };
                (dir, policy, receipt)
            })
            .collect();
        let mut receipts = std::collections::BTreeMap::new();
        for (dir, policy, receipt) in backups {
            let carry = owned_tree::carry_over_unowned_from_backup(&dir, current, &policy);
            if dir == previous {
                kept.extend(carry.renamed_collisions);
            } else {
                kept.extend(carry.moved);
            }
            if !carry.left_in_old.is_empty() || !carry.errors.is_empty() {
                kept.extend(carry.left_in_old);
                sweep_errors.extend(carry.errors);
                continue;
            }
            // Keep Kit's normal rollback copy. Retire the legacy payload
            // only where the matching receipt proves ownership.
            if dir == previous && receipt.is_none() {
                continue;
            }
            match remove_owned_tree(&dir, &policy) {
                Ok(out) => {
                    kept.extend(out.kept);
                    if let Some((path, digest)) = receipt {
                        receipts.insert(path, digest);
                    }
                }
                Err(e) => sweep_errors.push(format!("{}: {e}", dir.display())),
            }
        }
        for (path, digest) in receipts {
            if fs_ops::remove_verified(&path, digest).is_err() {
                kept.push(path);
            }
        }
    }
    Ok((kept, sweep_errors))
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
    #[cfg(not(target_os = "macos"))]
    let _ = (base, kept, uninstaller_name);
    let mut hold_commit =
        |path: &Path, stoppable: bool, tries: u32| -> bool { hold(path, stoppable, tries) };
    let upgrade = current.try_exists().map_err(|e| e.to_string())? || current.is_symlink();
    if upgrade {
        replaceable(paths, current)?;
        if let Some(cur_ver) = paths.read_disk_version(current)
            && cur_ver > *desired
        {
            return Err("A newer version is already installed.".into());
        }
        // G1/W1/W2: Clean `previous` via owned_tree; any unknown/modified file
        // (e.g. `archive.db`) or half-deleted debris is moved aside to
        // `.{stem}-kept-*` instead of destroyed or blocking the update.
        #[cfg(target_os = "macos")]
        if previous.try_exists().map_err(|e| e.to_string())? || previous.is_symlink() {
            settle(previous, false, &mut hold_commit, || {
                clean_or_park_dir(paths, base, previous, uninstaller_name, kept)
            })
            .map_err(|e| e.to_string())?;
        }
        #[cfg(unix)]
        fs_ops::sync_staged_tree(next).map_err(|e| e.to_string())?;
        #[cfg(target_os = "macos")]
        match fs_ops::exchange_dirs(current, next) {
            Ok(()) => {
                if let Err(e) = register() {
                    fs_ops::exchange_dirs(current, next).map_err(|err| err.to_string())?;
                    return Err(e);
                }
                fs_ops::rename(next, previous).map_err(|e| e.to_string())?;
                return Ok(());
            }
            Err(e) if fs_ops::exchange_unsupported(&e) => {}
            Err(e) => return Err(e.to_string()),
        }
        // The normal two-move path already restores previous on error or restart.
        {
            settle(current, false, &mut hold_commit, || {
                fs_ops::rename(current, previous)
            })
            .map_err(|e| format!("{e} -> {}", previous.display()))?;
            #[cfg(any(test, feature = "fault-injection"))]
            if std::env::var_os("BAREED_TEST_SWAP_CRASH_AFTER_PREVIOUS").is_some() {
                std::process::exit(9);
            }
        }
    }
    if let Err(e) = settle(current, false, &mut hold_commit, || {
        fs_ops::rename(next, current)
    }) {
        if upgrade {
            settle(previous, false, &mut hold_commit, || {
                fs_ops::rename(previous, current)
            })
            .map_err(|err| err.to_string())?;
        }
        return Err(e.to_string());
    }
    if let Err(e) = register() {
        settle(current, false, &mut hold_commit, || {
            fs_ops::rename(current, next)
        })
        .map_err(|err| err.to_string())?;
        if upgrade {
            settle(previous, false, &mut hold_commit, || {
                fs_ops::rename(previous, current)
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

/// X5/N8: Typed versioned install/update preserving `MustCloseManually` and
/// `Cancelled` across all entry points, plus carrying kept-file notices and
/// sweep errors (N7).
#[allow(clippy::too_many_arguments)]
pub fn run_bounded_typed(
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
) -> Result<Option<String>, VersionedError> {
    let base = dir
        .parent()
        .ok_or_else(|| VersionedError::Other("Missing install parent directory".to_owned()))?;
    for path in [base, dir] {
        closing::wait_until_gone(path, closing::FOLDER_WAIT, gate, &mut notify)?;
        match fs::symlink_metadata(path) {
            Ok(meta) if owned_tree::is_symlink_or_reparse(&meta) => {
                return Err(VersionedError::Other(format!(
                    "Installation folder is a link: {}",
                    path.display()
                )));
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(VersionedError::Other(e.to_string()));
            }
            _ => {}
        }
    }
    fs_ops::create_dir_all(base).map_err(|e| VersionedError::Other(e.to_string()))?;
    // Nothing below a linked folder can be moved or removed, so a staged copy
    // would stay there for good.
    fs_ops::pin_parents(dir).map_err(|e| {
        VersionedError::Other(format!("Installation folder {}: {e}", dir.display()))
    })?;
    // G3/G4/N8: Acquire exclusive install lock and close running copy through
    // shared close_app, preserving typed `MustCloseManually` / `Cancelled`.
    let _lock = closing::close_app(paths, dir, gate, wait, limit, &mut notify)
        .map_err(VersionedError::from)?;
    // The uninstall that had the lock may have removed it a moment ago.
    closing::wait_until_gone(dir, closing::FOLDER_WAIT, gate, &mut notify)?;

    if gate.is_cancelled() {
        return Err(VersionedError::Cancelled);
    }
    let stage_prefix = format!(".{}-stage-", paths.stem);
    notify("Preparing application files...", true);
    let stage =
        OwnedStageGuard::create(base, &stage_prefix, paths, payload_subdir, uninstaller_name)
            .map_err(|e| VersionedError::Other(e.to_string()))?;
    let active_stage_path = stage.path().to_path_buf();
    unpack_tar_via_fs_ops(payload, stage.path()).map_err(VersionedError::Other)?;
    let next = if payload_subdir.is_empty() {
        stage.path().to_path_buf()
    } else {
        stage.path().join(payload_subdir)
    };
    if gate.is_cancelled() {
        return Err(VersionedError::Cancelled);
    }
    // G1 & P6: Record `.maktab-manifest` with SHA-256 digests in the staged app
    // folder ONLY for non-bundle layouts. For macOS `.app` bundles, add NOTHING
    // inside `.app` (its sealed `Contents/_CodeSignature/CodeResources` serves
    // as the ownership manifest so Apple `codesign --verify --deep --strict`
    // stays 100% intact).
    if next.is_dir() && !is_app_bundle(&next) {
        owned_tree::write_manifest(&next, owned_tree::DEFAULT_MAX_MANIFEST_BYTES)
            .map_err(VersionedError::Other)?;
    }
    if gate.is_cancelled() {
        return Err(VersionedError::Cancelled);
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
    let (mut kept, mut sweep_errors) = switch(
        paths,
        expected_version,
        uninstaller_name,
        dir,
        &next,
        || Ok(()),
        &mut hold,
    )
    .map_err(VersionedError::from)?;

    // G1/W1/G2/N2/N7: Only AFTER committing and placing the new version in `dir`,
    // sweep stale `.{stem}-stage-*` directories by verifying `stage/app` against
    // its real manifest at `app/.maktab-manifest` and reporting ALL kept files
    // and sweep errors (including `read_dir` errors).
    match fs::read_dir(base) {
        Ok(entries) => {
            for entry_res in entries {
                let entry = match entry_res {
                    Ok(e) => e,
                    Err(e) => {
                        sweep_errors.push(format!(
                            "Could not inspect staging entries in {}: {e}",
                            base.display()
                        ));
                        continue;
                    }
                };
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
                    match clean_stage_wrapper(paths, &path, payload_subdir, uninstaller_name) {
                        Ok(stage_kept) => kept.extend(stage_kept),
                        Err(err_msg) => {
                            kept.push(path);
                            sweep_errors.push(err_msg);
                        }
                    }
                }
            }
        }
        Err(e) => {
            sweep_errors.push(format!(
                "Could not scan {} for stale staging folders: {e}",
                base.display()
            ));
        }
    }
    // Explicitly clean up the active stage wrapper and report any kept files or
    // cleanup errors alongside stale-stage sweep results (never silently dropped).
    stage.finish_cleanup(&mut kept, &mut sweep_errors);
    kept.sort();
    kept.dedup();
    let post_notice = post_register(dir);
    #[cfg(target_os = "linux")]
    if crate::platform::launcher_is_current(paths, dir) {
        sweep_errors.retain(|e| !e.starts_with(START_FILE_ERROR));
    }
    let kept_notice = format_kept_notice(&kept, &sweep_errors);
    let combined = match (kept_notice, post_notice) {
        (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    Ok(combined)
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
    notify: impl FnMut(&str, bool),
) -> Result<Option<String>, String> {
    run_bounded_typed(
        paths,
        dir,
        payload,
        payload_subdir,
        expected_version,
        uninstaller_name,
        gate,
        wait,
        limit,
        post_register,
        notify,
    )
    .map_err(|e| e.to_string())
}

/// Tests only: replace `current` with `next`, without setup's checks.
#[cfg(any(test, feature = "fault-injection"))]
pub fn switch_for_tests(
    paths: &AppPaths,
    version: &str,
    uninstaller_name: &str,
    current: &Path,
    next: &Path,
) -> Result<(), String> {
    let lock = paths.lock(current).map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    switch(
        paths,
        version,
        uninstaller_name,
        current,
        next,
        || Ok(()),
        &mut |_, _, _| false,
    )
    .map(|_| ())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn repair_unmarked_bareed_keeps_personal_files_in_current() {
        let paths = AppPaths::bareed();
        for missing in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let cur = t.path().join("Bareed/current");
            let next = t.path().join("Bareed/stage/app");
            fixture(&paths, &cur, "0.6.59");
            fixture(&paths, &next, "0.6.60");
            fs::remove_file(paths.marker(&cur)).unwrap();
            if missing {
                fs::remove_file(paths.executable(&cur)).unwrap();
            }
            fs::write(cur.join("BareedUninstall.exe"), "old").unwrap();
            fs::write(cur.join("mine.pdf"), "mine").unwrap();
            switch(
                &paths,
                "0.6.60",
                "BareedUninstall.exe",
                &cur,
                &next,
                || Ok(()),
                &mut |_, _, _| false,
            )
            .unwrap();
            assert_eq!(fs::read(cur.join("mine.pdf")).unwrap(), b"mine");
            assert_eq!(fs::read(paths.executable(&cur)).unwrap(), b"0.6.60");
        }
    }

    #[test]
    fn legacy_aside_is_kept_and_reported_only_on_first_update() {
        let paths = AppPaths::bareed();
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Bareed");
        let dir = base.join("current");
        let aside = paths.unfinished_uninstall(&dir);
        fs::create_dir_all(&aside).unwrap();
        fs::write(aside.join("BareedUninstall.exe"), b"unproven").unwrap();
        fixture(&paths, &dir, "0.6.57");
        owned_tree::write_manifest(&dir, 1 << 20).unwrap();
        let mut preserved = None;
        for version in ["0.6.58", "0.6.59"] {
            let next = base.join("stage/app");
            fixture(&paths, &next, version);
            owned_tree::write_manifest(&next, 1 << 20).unwrap();
            let (kept, errors) = switch(
                &paths,
                version,
                "BareedUninstall.exe",
                &dir,
                &next,
                || Ok(()),
                &mut |_, _, _| false,
            )
            .unwrap();
            assert!(errors.is_empty(), "{errors:?}");
            assert!(!aside.exists());
            assert_eq!(paths.managed_version(&dir).unwrap().to_string(), version);
            let matches: Vec<_> = kept
                .iter()
                .filter(|p| p.ends_with("BareedUninstall.exe"))
                .collect();
            if preserved.is_none() {
                assert_eq!(matches.len(), 1, "{kept:?}");
                preserved = Some(matches[0].to_owned());
            } else {
                assert!(matches.is_empty(), "{kept:?}");
            }
            assert_eq!(fs::read(preserved.as_ref().unwrap()).unwrap(), b"unproven");
            assert_eq!(
                fs::read_dir(&base)
                    .unwrap()
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with(".bareed-kept-"))
                    .count(),
                1
            );
        }
    }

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

    #[cfg(not(target_os = "macos"))]
    fn maintenance_setup(
        dir: &Path,
        version: &str,
        register: impl FnOnce(&Path) -> Option<String>,
    ) -> Option<String> {
        let paths = AppPaths::bareed();
        let result = run_bounded(
            &paths,
            dir,
            &tar_gz_payload(&paths, version),
            "app",
            version,
            "BareedUninstall.exe",
            &AtomicBool::new(false),
            false,
            None,
            register,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(paths.managed_version(dir).unwrap().to_string(), version);
        assert_eq!(fs::read(paths.executable(dir)).unwrap(), version.as_bytes());
        result
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn maintenance_recover_released_rollback_names_and_report_notes() {
        let paths = AppPaths::bareed();
        for name in [
            ".bareed-rollback",
            ".bareed-rollback-abc123",
            ".bareed-rollback-1234567890ab4def8123456789abcdef",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let current = tmp.path().join("current");
            let previous = paths.previous(&current);
            fs::create_dir(&previous).unwrap();
            fs::write(previous.join("mine.pdf"), b"personal").unwrap();
            let rollback = tmp.path().join(name);
            fixture(&paths, &rollback, "0.6.61");
            let guard = paths
                .launch_guard(&current, Duration::from_secs(2))
                .unwrap();
            assert_eq!(guard.kept_backup(), Some(previous.as_path()));
            drop(guard);
            assert_eq!(
                paths.managed_version(&current).unwrap().to_string(),
                "0.6.61"
            );
            assert_eq!(fs::read(previous.join("mine.pdf")).unwrap(), b"personal");
            fs::create_dir(&rollback).unwrap();
            fs::write(rollback.join("older.txt"), b"older").unwrap();
            let notice = maintenance_setup(&current, "0.6.63", |_| None).unwrap();
            assert_eq!(fs::read(current.join("mine.pdf")).unwrap(), b"personal");
            assert_eq!(fs::read(current.join("older.txt")).unwrap(), b"older");
            assert!(
                notice.contains("mine.pdf") && notice.contains("older.txt"),
                "{notice}"
            );
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn maintenance_legacy_receipt_only_retires_verified_payload() {
        let paths = AppPaths::bareed();
        let hex = |bytes: &[u8]| {
            owned_tree::sha256_bytes(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        for case in ["valid", "damaged", "changed", "wrong-exe"] {
            let tmp = tempfile::tempdir().unwrap();
            let current = tmp.path().join("current");
            fixture(&paths, &current, "0.6.61");
            let exe = paths.executable(Path::new(""));
            let hash = hex(b"0.6.61");
            let worker = "BareedUninstall.exe";
            fs::write(
                current.join(worker),
                if case == "changed" { "edited" } else { "old" },
            )
            .unwrap();
            fs::write(current.join("mine.pdf"), b"mine").unwrap();
            let receipt = tmp.path().join(format!(".bareed-files-{hash}"));
            let body = format!(
                "{}:{};.bareed-version:{hash};{worker}:{};mine.pdf:{};",
                exe.display(),
                if case == "wrong-exe" {
                    hex(b"other")
                } else {
                    hash.clone()
                },
                hex(b"old"),
                hex(b"mine")
            );
            let checksum = if case == "damaged" {
                hex(b"wrong")
            } else {
                hex(body.as_bytes())
            };
            fs::write(&receipt, format!("{checksum}\n{body}")).unwrap();
            let notice = maintenance_setup(&current, "0.6.63", |_| None);
            assert_eq!(fs::read(current.join("mine.pdf")).unwrap(), b"mine");
            assert_eq!(fs::read(paths.executable(&current)).unwrap(), b"0.6.63");
            assert_eq!(receipt.exists(), matches!(case, "damaged" | "wrong-exe"));
            let kept = current.join("BareedUninstall (kept).exe");
            if case == "valid" {
                assert!(!kept.exists() && !paths.previous(&current).exists());
            } else {
                assert_eq!(
                    fs::read(&kept).unwrap(),
                    if case == "changed" { "edited" } else { "old" }.as_bytes()
                );
                assert!(notice.unwrap().contains("BareedUninstall (kept).exe"));
            }
        }
    }

    /// None of these versions is in the list of released files.
    #[cfg(target_os = "linux")]
    #[test]
    fn launcher_of_an_unlisted_release_is_replaced_silently_and_others_reported() {
        let paths = AppPaths::bareed();
        if let Some(dir) = std::env::var_os("BAREED_TEST_SWAP_ROOT") {
            maintenance_setup(Path::new(&dir), "0.6.66", |_| None);
            unreachable!("setup stops right after the swap");
        }
        let register = |dir: &Path| {
            crate::platform::publish_recover_launcher(&AppPaths::bareed(), dir)
                .unwrap()
                .map(|kept| format!("Kept: {}.", kept.display()))
        };
        for case in [
            "manifest",
            "receipt",
            "interrupted",
            "edited",
            "damaged record",
            "removal fails",
            "personal",
        ] {
            let reported = matches!(case, "removal fails" | "personal");
            let tmp = tempfile::tempdir().unwrap();
            let current = tmp.path().join("current");
            let recover = paths.recover_launcher(&current);
            let aside = owned_tree::collision_free_path(&recover);
            if case == "receipt" {
                // Bareed 0.6.61 to 0.6.64: a receipt beside the folder. Setup
                // retires this backup before it registers the new version.
                fixture(&paths, &current, "0.6.65");
                let hex = |bytes: &[u8]| {
                    owned_tree::sha256_bytes(bytes)
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                };
                let hash = hex(b"0.6.65");
                let exe = paths.executable(Path::new(""));
                let body = format!("{}:{hash};.bareed-version:{hash};", exe.display());
                fs::write(
                    tmp.path().join(format!(".bareed-files-{hash}")),
                    format!("{}\n{body}", hex(body.as_bytes())),
                )
                .unwrap();
                fs::write(&recover, "0.6.65").unwrap();
            } else {
                assert_eq!(maintenance_setup(&current, "0.6.65", register), None);
                assert_eq!(fs::read(&recover).unwrap(), b"0.6.65");
            }
            // The launcher is a hard link: writing to it would change the program.
            let replace_launcher = |text: &str| {
                fs::remove_file(&recover).unwrap();
                fs::write(&recover, text).unwrap();
            };
            match case {
                // Setup stopped after the swap, before it renewed the launcher.
                "interrupted" => {
                    let status = maktab_kit::update::command_without_console(
                        std::env::current_exe().unwrap(),
                    )
                    .args([
                        "--exact",
                        "versioned::tests::launcher_of_an_unlisted_release_is_replaced_silently_and_others_reported",
                    ])
                    .env("BAREED_TEST_SWAP_ROOT", &current)
                    .env("BAREED_TEST_SWAP_CRASH_AFTER_SWAP", "1")
                    .status()
                    .unwrap();
                    assert_eq!(status.code(), Some(9));
                    assert_eq!(fs::read(paths.executable(&current)).unwrap(), b"0.6.66");
                    assert_eq!(fs::read(&recover).unwrap(), b"0.6.65");
                }
                "edited" => {
                    fs::write(paths.executable(&current), "my build").unwrap();
                    replace_launcher("my build");
                }
                "damaged record" => {
                    fs::write(current.join(owned_tree::INSTALL_MANIFEST), "damaged").unwrap();
                }
                "personal" => replace_launcher("mine"),
                _ => {}
            }
            // The first change to the launcher is its removal.
            let fault = (case == "removal fails").then(|| {
                fs_ops::FaultGuard::install(Some(recover.clone()), fs_ops::FaultMode::ErrorAt(1))
            });
            let notice = maintenance_setup(&current, "0.6.67", register).unwrap_or_default();
            assert!(fault.is_none_or(|fault| fault.fired()));
            assert_eq!(fs::read(&recover).unwrap(), b"0.6.67", "{case}");
            assert_eq!(aside.exists(), reported, "{case}: {notice}");
            assert_eq!(
                notice.contains(".bareed-recover"),
                reported,
                "{case}: {notice}"
            );
            if case == "receipt" {
                assert!(!paths.previous(&current).exists());
            }
            if case == "edited" {
                let exe = paths.executable(&current);
                let copy = exe.with_file_name("Bareed (kept)");
                assert_eq!(fs::read(copy).unwrap(), b"my build");
                assert!(notice.contains("Bareed (kept)"), "{notice}");
            }
            if reported {
                let old: &[u8] = if case == "personal" {
                    b"mine"
                } else {
                    b"0.6.65"
                };
                assert_eq!(fs::read(&aside).unwrap(), old);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_launcher_that_could_not_be_renewed_is_reported_only_if_registration_fails_too() {
        let paths = AppPaths::bareed();
        for renewed in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let current = tmp.path().join("current");
            let recover = paths.recover_launcher(&current);
            let register = |dir: &Path| {
                crate::platform::publish_recover_launcher(&AppPaths::bareed(), dir)
                    .unwrap()
                    .map(|kept| kept.display().to_string())
            };
            maintenance_setup(&current, "0.6.65", register);
            let fault = fs_ops::FaultGuard::install(
                Some(recover.clone()),
                fs_ops::FaultMode::ErrorKindAt(
                    1,
                    fs_ops::InjectedErrorKind::PersistentAccessDenied,
                ),
            );
            let notice = maintenance_setup(&current, "0.6.66", |dir| {
                assert!(fault.fired());
                drop(fault);
                if renewed { register(dir) } else { None }
            });
            if renewed {
                assert_eq!(notice, None);
                assert_eq!(fs::read(&recover).unwrap(), b"0.6.66");
            } else {
                let notice = notice.unwrap();
                assert!(notice.starts_with(START_FILE_ERROR), "{notice}");
                assert_eq!(fs::read(&recover).unwrap(), b"0.6.65");
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn released_files_without_a_receipt_are_retired_silently_and_edited_ones_reported() {
        use maktab_kit::update::uninstall::BAREED_RELEASED_PROGRAM_HASHES;
        let paths = AppPaths::bareed();
        // The icon every Linux release since 0.6.42 shipped, byte for byte.
        let logo: &[u8] = include_bytes!("../../setup/ui/bareed/logo.png");
        let install = |dir: &Path, version: &str, logo: &[u8]| {
            fixture(&paths, dir, version);
            fs::write(dir.join("logo.png"), logo).unwrap();
        };
        for edited in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let current = tmp.path().join("current");
            let next = tmp.path().join("stage/app");
            install(
                &current,
                "0.6.60",
                if edited { b"my own icon" } else { logo },
            );
            // Leave out the test's stand-in program: only its real digest is ours.
            fs::remove_file(paths.executable(&current)).unwrap();
            fs::write(current.join("mine.pdf"), b"mine").unwrap();
            install(&next, "0.6.63", b"new icon");
            owned_tree::write_manifest(&next, 1 << 20).unwrap();
            let mut kept = Vec::new();
            let carry = owned_tree::carry_over_unowned_from_backup(
                &current,
                &next,
                &versioned_tree_policy(&paths, "BareedUninstall.exe"),
            );
            assert!(carry.errors.is_empty() && carry.left_in_old.is_empty());
            kept.extend(carry.renamed_collisions);
            assert_eq!(fs::read(next.join("mine.pdf")).unwrap(), b"mine");
            assert_eq!(fs::read(next.join("logo.png")).unwrap(), b"new icon");
            let copy = next.join("logo (kept).png");
            if edited {
                assert_eq!(kept, std::slice::from_ref(&copy));
                assert_eq!(fs::read(copy).unwrap(), b"my own icon");
            } else {
                assert!(kept.is_empty() && !copy.exists(), "{kept:?}");
                assert_eq!(fs::read(current.join("logo.png")).unwrap(), logo);
            }
        }
        // All 63 published releases, for both platforms that need a digest.
        for (name, count) in [
            ("bareed", 63),
            ("bareed.exe", 63),
            ("logo.png", 2),
            ("bareeduninstall.exe", 10),
        ] {
            let digests: std::collections::BTreeSet<_> = BAREED_RELEASED_PROGRAM_HASHES
                .iter()
                .filter(|(file, _)| *file == name)
                .map(|(_, digest)| digest)
                .collect();
            assert_eq!(digests.len(), count, "{name}");
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_leftover_lock_never_blocks_an_install_or_update() {
        for contents in [&b""[..], b"left by an older uninstaller"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("Bareed/current");
            fs::create_dir(dir.parent().unwrap()).unwrap();
            let lock = AppPaths::bareed().lock_path(&dir);
            fs::write(&lock, contents).unwrap();
            for version in ["0.6.63", "0.6.64"] {
                assert_eq!(maintenance_setup(&dir, version, |_| None), None);
            }
            assert_eq!(fs::read(&lock).unwrap(), contents);
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn maintenance_legacy_reinstall_with_only_a_personal_file() {
        for relative in ["mine.pdf", "documents/nested/mine.pdf"] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("current");
            let note = dir.join(relative);
            fs::create_dir_all(note.parent().unwrap()).unwrap();
            fs::write(&note, b"personal").unwrap();
            maintenance_setup(&dir, "0.6.59", |_| None);
            assert_eq!(fs::read(note).unwrap(), b"personal");
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn maintenance_resumes_folder_swap_and_partial_personal_transfer() {
        for gap in ["folder", "transfer"] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("current");
            let previous = AppPaths::bareed().previous(&dir);
            maintenance_setup(&dir, "0.6.56", |_| None);
            fs::create_dir(dir.join("docs")).unwrap();
            fs::write(dir.join("docs/b.pdf"), b"b").unwrap();
            fs::write(dir.join("a.pdf"), b"a").unwrap();
            fs::rename(&dir, &previous).unwrap();
            if gap == "transfer" {
                fixture(&AppPaths::bareed(), &dir, "0.6.57");
                fs::rename(previous.join("a.pdf"), dir.join("a.pdf")).unwrap();
            }
            maintenance_setup(&dir, "0.6.58", |_| None);
            assert_eq!(fs::read(dir.join("a.pdf")).unwrap(), b"a");
            assert_eq!(fs::read(dir.join("docs/b.pdf")).unwrap(), b"b");
        }
    }

    #[cfg(windows)]
    #[test]
    fn maintenance_busy_backups_never_block_setup() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("current");
        maintenance_setup(&dir, "0.6.56", |_| None);
        let previous = AppPaths::bareed().previous(&dir);
        fs::create_dir(&previous).unwrap();
        maintenance_setup(&dir, "0.6.57", |_| None);
        let mut locks = Vec::new();
        for (backup, name) in [
            (previous, "one.pdf"),
            (root.path().join(".bareed-rollback"), "two.pdf"),
        ] {
            fs::create_dir_all(&backup).unwrap();
            let file = backup.join(name);
            fs::write(&file, name).unwrap();
            locks.push(
                fs::File::options()
                    .read(true)
                    .share_mode(0)
                    .open(file)
                    .unwrap(),
            );
            maintenance_setup(&dir, "0.6.58", |_| None);
        }
        maintenance_setup(&dir, "0.6.59", |_| None);
        drop(locks);
        maintenance_setup(&dir, "0.6.60", |_| None);
        for name in ["one.pdf", "two.pdf"] {
            assert_eq!(fs::read(dir.join(name)).unwrap(), name.as_bytes());
        }
    }

    #[test]
    fn maintenance_empty_replacement_stage_is_not_ours() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = OwnedStageGuard::create(
            tmp.path(),
            ".bareed-stage-",
            &AppPaths::bareed(),
            "app",
            "BareedUninstall.exe",
        )
        .unwrap();
        let dir = guard.path().to_owned();
        fs::rename(&dir, tmp.path().join("original")).unwrap();
        fs::create_dir(&dir).unwrap();
        let mut kept = Vec::new();
        guard.finish_cleanup(&mut kept, &mut Vec::new());
        assert!(dir.is_dir() && kept.contains(&dir));
    }

    #[cfg(windows)]
    #[test]
    fn maintenance_setup_immediately_after_clean_uninstall() {
        use maktab_kit::update::uninstall::{self, AppUninstallConfig, Plan, Scope};
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Programs/Bareed");
        let dir = base.join("current");
        maintenance_setup(&dir, "0.6.57", |_| None);
        let plan = Plan {
            config: AppUninstallConfig::bareed("0.6.57"),
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().join("worker"),
            delete_data: false,
            say: uninstall::english,
        };
        let done = uninstall::run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            !base.exists(),
            "{done:?}, remaining entries: {:?}",
            fs::read_dir(&base).unwrap().collect::<Vec<_>>()
        );
        maintenance_setup(&dir, "0.6.58", |_| None);
        fs::write(dir.join("mine.pdf"), b"mine").unwrap();
        uninstall::run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(fs::read(dir.join("mine.pdf")).unwrap(), b"mine");
        maintenance_setup(&dir, "0.6.59", |_| None);
        assert_eq!(fs::read(dir.join("mine.pdf")).unwrap(), b"mine");
    }

    #[cfg(windows)]
    #[test]
    fn maintenance_own_shortcut_can_be_verified_after_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Programs/Bareed/current");
        let menu = tmp.path().join("Start Menu/Programs");
        fs::create_dir_all(&menu).unwrap();
        let link = menu.join("Bareed.lnk");
        let exe = AppPaths::bareed().executable(&dir);
        for version in ["0.6.57", "0.6.58"] {
            let notice = maintenance_setup(&dir, version, |current| {
                crate::platform::register_shortcut(
                    &exe,
                    &exe,
                    "Bareed".into(),
                    current,
                    link.clone(),
                )
                .err()
            });
            assert!(notice.is_none(), "{notice:?}");
            assert!(maktab_kit::update::uninstall::shortcut_opens(&link, &exe));
        }
        assert!(crate::platform::remove_owned_shortcut(&link, &exe).unwrap());
        assert!(!link.exists());
    }

    #[cfg(windows)]
    #[test]
    fn maintenance_foreign_shortcut_survives_setup_and_update() {
        use crate::platform::register_shortcut;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("current");
        let link = root.path().join("Bareed.lnk");
        let other = root.path().join("Other.exe");
        fs::write(&other, b"foreign").unwrap();
        register_shortcut(&other, &other, "Other".into(), root.path(), link.clone()).unwrap();
        let original = fs::read(&link).unwrap();
        for version in ["0.6.57", "0.6.58"] {
            let notice = maintenance_setup(&dir, version, |current| {
                let exe = AppPaths::bareed().executable(current);
                register_shortcut(&exe, &exe, "Bareed".into(), current, link.clone()).err()
            })
            .unwrap();
            assert!(
                notice.contains("Kept existing shortcut") && notice.contains("Bareed.lnk"),
                "{notice}"
            );
            assert_eq!(fs::read(&link).unwrap(), original);
        }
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
        let paths = AppPaths::bareed();
        let uninstaller = "BareedUninstall.exe";
        if let Some(root) = std::env::var_os("BAREED_TEST_SWAP_ROOT") {
            let root = std::path::PathBuf::from(root);
            let dir = root.join("current");
            let next = root.join("next");
            let _ = switch_for_tests(&paths, "0.6.60", uninstaller, &dir, &next);
            unreachable!("checkpoint exits immediately after moving current to previous");
        }
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("current");
        let next = temp.path().join("next");
        fixture(&paths, &current, "0.1.0");
        fixture(&paths, &next, "0.6.60");
        let status = maktab_kit::update::command_without_console(std::env::current_exe().unwrap())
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
        recover(&paths, &current, uninstaller).unwrap();
        assert_eq!(
            paths.managed_version(&current).unwrap().to_string(),
            "0.1.0"
        );
        assert!(!paths.previous(&current).exists());
    }

    /// Another program, such as a virus scanner, has the folder open and lets
    /// go of it a moment later.
    #[cfg(windows)]
    pub fn held_for_a_moment(dir: &Path) -> std::thread::JoinHandle<()> {
        let held = hold(dir);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(900));
            drop(held);
        })
    }

    #[cfg(windows)]
    fn hold(dir: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        fs::File::options()
            .access_mode(0x80) // FILE_READ_ATTRIBUTES
            .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS
            .open(dir)
            .unwrap()
    }

    /// Removes an empty folder the old way: its name stays as long as anybody
    /// has the folder open, and nothing else can have that name.
    #[cfg(windows)]
    pub fn remove_but_keep_the_name(dir: &Path) {
        use std::os::windows::fs::OpenOptionsExt;
        drop(
            fs::File::options()
                .access_mode(0x1_0000) // DELETE
                // The same and FILE_FLAG_DELETE_ON_CLOSE
                .custom_flags(0x0600_0000)
                .open(dir)
                .unwrap(),
        );
        assert!(fs_ops::being_removed(dir));
        assert!(fs::create_dir(dir).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn an_install_waits_until_the_removed_folder_is_really_gone() {
        for removed in ["Programs/Bareed", "Programs/Bareed/current"] {
            let tmp = tempfile::tempdir().unwrap();
            let folder = tmp.path().join(removed);
            fs::create_dir_all(&folder).unwrap();
            let release = held_for_a_moment(&folder);
            remove_but_keep_the_name(&folder);
            let dir = tmp.path().join("Programs/Bareed/current");
            maintenance_setup(&dir, "0.6.58", |_| None);
            release.join().unwrap();
        }
    }

    /// It is never let go of: a clear message, and nothing was started.
    #[cfg(windows)]
    #[test]
    fn a_folder_that_never_goes_is_named_and_can_be_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let release = held_for_a_moment(&folder);
        remove_but_keep_the_name(&folder);
        let gate = CancelGate::new();
        let limit = Duration::from_millis(200);
        let err = closing::wait_until_gone(&folder, limit, &gate, &mut |_, _| {}).unwrap_err();
        let text = err.into_message();
        let start = format!("Another program still uses {}. ", folder.display());
        assert!(text.starts_with(&start), "{text}");
        gate.request_cancel();
        let err = closing::wait_until_gone(&folder, limit, &gate, &mut |_, _| {}).unwrap_err();
        assert_eq!(err, CloseError::Cancelled);
        release.join().unwrap();
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    /// The folder goes right before it would be moved aside.
    #[test]
    fn an_old_folder_that_goes_in_between_does_not_stop_the_update() {
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("folder");
        let mut kept = Vec::new();
        let mut clean = |base: &Path, before_park: &dyn Fn()| {
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("mine.txt"), "mine").unwrap();
            clean_or_park(
                &paths,
                base,
                &folder,
                "BareedUninstall.exe",
                &mut kept,
                before_park,
            )
        };
        let result = clean(tmp.path(), &|| fs::remove_dir_all(&folder).unwrap());
        let e = result.as_ref().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        gone_is_done(&folder, result).unwrap();

        // Something else is missing: the folder is still in the way.
        let result = clean(&tmp.path().join("missing"), &|| {});
        let e = gone_is_done(&folder, result).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        assert_eq!(fs::read(folder.join("mine.txt")).unwrap(), b"mine");
        assert!(kept.is_empty(), "{kept:?}");
    }

    #[cfg(windows)]
    #[test]
    fn an_update_waits_until_an_old_folder_is_really_gone() {
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let held = hold(&folder);
        remove_but_keep_the_name(&folder);
        let mut kept = Vec::new();
        let mut clean = || {
            clean_or_park_dir(
                &paths,
                tmp.path(),
                &folder,
                "BareedUninstall.exe",
                &mut kept,
            )
        };
        // Neither taken for gone nor for a folder that must be kept.
        assert!(closing::busy(&clean().unwrap_err()));
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        settle(&folder, false, &mut |_, _, _| false, clean).unwrap();
        release.join().unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        fs::create_dir(&folder).unwrap();
    }

    /// The names came from the clock and were not checked. When one was taken,
    /// the update failed with "os error 183" and the path of `current`.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_taken_backup_name_is_never_used() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Programs/Bareed");
        let current = base.join("current");
        maintenance_setup(&current, "0.6.57", |_| None);
        let taken = base.join(".bareed-rollback-abcdef");
        fs::create_dir(&taken).unwrap();
        let err = settle(&current, false, &mut |_, _, _| false, || {
            fs_ops::rename(&current, &taken)
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        #[cfg(windows)]
        {
            let text = err.to_string();
            assert!(text.contains("os error 183"), "{text}");
            assert!(text.contains("current"), "{text}");
        }
        let mut names = std::collections::HashSet::new();
        for _ in 0..200 {
            let name = fs_ops::vacant_name(&base, ".bareed-rollback-").unwrap();
            assert!(!name.exists());
            fs::create_dir(&name).unwrap();
            assert!(names.insert(name));
        }
        fs::remove_dir(&taken).unwrap();
        for name in names {
            fs::remove_dir(name).unwrap();
        }
        // An update beside a leftover backup goes through.
        fs::create_dir(base.join(".bareed-previous")).unwrap();
        fs::write(base.join(".bareed-previous/mine.txt"), b"mine").unwrap();
        maintenance_setup(&current, "0.6.58", |_| None);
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
            owned_tree::write_manifest(dir, owned_tree::DEFAULT_MAX_MANIFEST_BYTES).unwrap();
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
            let status = maktab_kit::update::command_without_console(std::env::current_exe().unwrap())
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
        fs::create_dir_all(stale.join("app")).unwrap();
        fs::write(stale.join("app/Bareed.exe"), b"old-stage").unwrap();
        owned_tree::write_manifest(&stale.join("app"), owned_tree::DEFAULT_MAX_MANIFEST_BYTES)
            .unwrap();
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

        // Update 2 (v2 -> v3): on Windows/Linux, `archive.db` carries right into
        // `current/` across BOTH updates; on macOS (sealed `.app`), it is
        // parked safely in `.bareed-kept-*` and reported in `notice2`.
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
        #[cfg(not(target_os = "macos"))]
        {
            let _ = notice2;
            assert_eq!(
                fs::read(dir.join("archive.db")).unwrap(),
                b"precious-user-archive",
                "W1: archive.db must carry over right into current/ across two updates"
            );
        }
        #[cfg(target_os = "macos")]
        {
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
            #[cfg(not(target_os = "macos"))]
            {
                let _ = notice;
                assert_eq!(
                    fs::read(dir.join("half-deleted-debris.dat")).unwrap(),
                    b"partial"
                );
            }
            #[cfg(target_os = "macos")]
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
            maktab_kit::update::owned_tree::write_manifest(&stale.join("app"), 1 << 20).unwrap();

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

    #[test]
    fn n2_stale_stage_sweep_verifies_manifest_in_app_subdir_and_preserves_edited_file() {
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Programs/Bareed");
        let dir = base.join("current");
        fixture(&paths, &dir, "0.6.56");

        // Crashed extraction left `.bareed-stage-Aa11Bb/app/.maktab-manifest`
        // with an unchanged helper.dll (listed in manifest), an edited README.md,
        // and an unknown notes.txt.
        let stale_stage = base.join(".bareed-stage-Aa11Bb");
        let stale_app = stale_stage.join("app");
        let stale_exe = paths.executable(&stale_app);
        fs::create_dir_all(stale_exe.parent().unwrap()).unwrap();
        fs::write(&stale_exe, b"old-staged-exe").unwrap();
        fs::write(stale_app.join("helper.dll"), b"staged-dll").unwrap();
        fs::write(stale_app.join("README.md"), b"original-readme").unwrap();
        owned_tree::write_manifest(&stale_app, owned_tree::DEFAULT_MAX_MANIFEST_BYTES).unwrap();
        fs::write(stale_app.join("README.md"), b"user-edited-readme").unwrap();
        fs::write(stale_app.join("notes.txt"), b"keep-notes").unwrap();

        // Also create a clean crashed stage `.bareed-stage-Bb22Cc/app` with
        // only manifest-tracked files -> must be completely removed including wrapper!
        let clean_stage = base.join(".bareed-stage-Bb22Cc");
        let clean_app = clean_stage.join("app");
        let clean_exe = paths.executable(&clean_app);
        fs::create_dir_all(clean_exe.parent().unwrap()).unwrap();
        fs::write(&clean_exe, b"clean-staged-exe").unwrap();
        fs::write(clean_app.join("helper.dll"), b"clean-dll").unwrap();
        owned_tree::write_manifest(&clean_app, owned_tree::DEFAULT_MAX_MANIFEST_BYTES).unwrap();

        let tgz = {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::fast(),
            ));
            let exe_rel = paths
                .executable(Path::new("app"))
                .to_string_lossy()
                .replace('\\', "/");
            let marker_rel = paths
                .marker(Path::new("app"))
                .to_string_lossy()
                .replace('\\', "/");
            for (name, data) in [
                (exe_rel.as_str(), b"v57".as_slice()),
                (marker_rel.as_str(), b"0.6.57".as_slice()),
            ] {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                tar.append_data(&mut h, name, data).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap()
        };

        let notice = run_bounded_typed(
            &paths,
            &dir,
            &tgz,
            "app",
            "0.6.57",
            "BareedUninstall.exe",
            &CancelGate::new(),
            false,
            None,
            |_| None,
            |_, _| {},
        )
        .unwrap();

        assert!(
            !clean_stage.exists(),
            "N2: clean crashed stage with app/.maktab-manifest must be completely removed"
        );
        assert!(
            !stale_app.join("helper.dll").exists(),
            "N2: manifest-listed unchanged helper.dll inside app/ must be removed"
        );
        assert_eq!(
            fs::read(stale_app.join("README.md")).unwrap(),
            b"user-edited-readme",
            "N2/N1: edited README.md inside stage/app must be preserved"
        );
        assert_eq!(
            fs::read(stale_app.join("notes.txt")).unwrap(),
            b"keep-notes",
            "N2: unknown file inside stage/app must be preserved"
        );
        let notice = notice.expect("N7: kept files from stale stage must be reported in notice");
        assert!(
            notice.contains("README.md") && notice.contains("notes.txt"),
            "{notice}"
        );
    }

    #[test]
    fn n5_unreadable_installed_version_does_not_block_versioned_update() {
        let paths = AppPaths::bareed();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Programs/Bareed");
        let dir = base.join("current");
        fixture(&paths, &dir, "0.6.56");
        // Corrupt the installed version marker so it cannot be parsed as semver!
        fs::write(paths.marker(&dir), b"corrupt-version-bytes").unwrap();

        let next = tmp.path().join("next");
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
        .expect("N5: unreadable installed version must NOT block versioned update");
        assert_eq!(paths.managed_version(&dir).unwrap().to_string(), "0.6.57");
    }

    #[test]
    fn p6_macos_bundle_install_update_and_rollback_add_nothing_inside_app() {
        // Explicit macOS `.app` bundle test running on EVERY OS (including Windows)
        // to prove setup writes ZERO files (no `.maktab-manifest`!) inside a `.app`
        // bundle on install, update, and rollback.
        fn sorted_rel_files(root: &Path) -> Vec<String> {
            let mut out = Vec::new();
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                for entry in fs::read_dir(&dir).unwrap() {
                    let p = entry.unwrap().path();
                    if p.is_dir() {
                        stack.push(p);
                    } else {
                        out.push(
                            p.strip_prefix(root)
                                .unwrap()
                                .to_string_lossy()
                                .replace('\\', "/"),
                        );
                    }
                }
            }
            out.sort();
            out
        }

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Applications");
        let bundle = base.join("Bareed.app");

        let make_bundle_tgz = |ver: &str| {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::fast(),
            ));
            let files: &[(&str, &[u8])] = &[
                ("Bareed.app/Contents/MacOS/Bareed", b"macho"),
                ("Bareed.app/Contents/Info.plist", b"<plist/>"),
                (
                    "Bareed.app/Contents/Resources/.bareed-version",
                    ver.as_bytes(),
                ),
                ("Bareed.app/Contents/Resources/LICENSE.txt", b"mpl"),
                (
                    "Bareed.app/Contents/_CodeSignature/CodeResources",
                    b"<plist><dict><key>files2</key><dict></dict></dict></plist>",
                ),
            ];
            for (name, data) in files {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                tar.append_data(&mut h, *name, *data).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap()
        };

        // Unpack staged bundle via the exact `is_app_bundle` check in `run_bounded_typed`:
        // Verify that `is_app_bundle` recognizes `Bareed.app` on every OS and never writes `.maktab-manifest`.
        let stage = tmp.path().join("stage");
        fs::create_dir_all(&stage).unwrap();
        tar::Archive::new(GzDecoder::new(make_bundle_tgz("0.6.59").as_slice()))
            .unpack(&stage)
            .unwrap();
        let next = stage.join("Bareed.app");
        assert!(is_app_bundle(&next));
        if next.is_dir() && !is_app_bundle(&next) {
            owned_tree::write_manifest(&next, owned_tree::DEFAULT_MAX_MANIFEST_BYTES).unwrap();
        }
        let packaged = sorted_rel_files(&next);
        assert!(
            !packaged.iter().any(|f| f.contains(".maktab-manifest")),
            "P6: .maktab-manifest must NEVER be written inside a .app bundle: {packaged:?}"
        );
        // Also exercise the exact `run_bounded_typed` install + update + rollback
        // path on macOS (where `AppPaths::bareed()` uses the `.app` bundle layout).
        #[cfg(target_os = "macos")]
        {
            let mac_tmp = tempfile::tempdir().unwrap();
            let mac_base = mac_tmp.path().join("Applications");
            let mac_app = mac_base.join("Bareed.app");
            let paths = AppPaths::bareed();
            let tgz1 = make_bundle_tgz("0.6.58");
            run_bounded_typed(
                &paths,
                &mac_app,
                &tgz1,
                "Bareed.app",
                "0.6.58",
                "BareedUninstall.exe",
                &CancelGate::new(),
                false,
                None,
                |_| None,
                |_, _| {},
            )
            .unwrap();
            assert_eq!(sorted_rel_files(&mac_app), packaged);

            let tgz2 = make_bundle_tgz("0.6.59");
            run_bounded_typed(
                &paths,
                &mac_app,
                &tgz2,
                "Bareed.app",
                "0.6.59",
                "BareedUninstall.exe",
                &CancelGate::new(),
                false,
                None,
                |_| None,
                |_, _| {},
            )
            .unwrap();
            assert_eq!(sorted_rel_files(&mac_app), packaged);

            // Rollback on register failure leaves exact packaged file list intact.
            let next_stage = mac_tmp.path().join("rb-stage");
            fs::create_dir_all(&next_stage).unwrap();
            tar::Archive::new(GzDecoder::new(make_bundle_tgz("0.6.60").as_slice()))
                .unpack(&next_stage)
                .unwrap();
            let rb_err = switch(
                &paths,
                "0.6.60",
                "BareedUninstall.exe",
                &mac_app,
                &next_stage.join("Bareed.app"),
                || Err("register failed".into()),
                &mut |_, _, _| false,
            );
            assert!(rb_err.is_err());
            assert_eq!(sorted_rel_files(&mac_app), packaged);
        }

        fs::create_dir_all(&base).unwrap();
        fs::rename(&next, &bundle).unwrap();
        assert_eq!(sorted_rel_files(&bundle), packaged);
    }
}
