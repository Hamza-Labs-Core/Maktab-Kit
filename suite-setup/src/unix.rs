// SPDX-License-Identifier: MPL-2.0
//! Unix release payloads and per-user desktop integration.
use crate::catalog::{AppId, AppSpec, InstalledState};
use maktab_kit::update::{
    fs_ops,
    handoff::{DEFAULT_MAX_UNPACKED_BYTES, INSTALL_MARKER, StagedUpdate},
    install_paths::FileLock,
    install_tar_gz_atomically,
    owned_tree::{self, OwnedTreePolicy},
    status::UpdateError,
};
use std::{
    fs, io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
};

mod desktop;
#[cfg(target_os = "linux")]
pub mod libraries;
#[cfg(test)]
mod trial;

fn regular(path: &Path) -> io::Result<fs::File> {
    fs_ops::pin_parents(path)?;
    let f = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("Expected a regular file"));
    }
    Ok(f)
}

pub fn inspect(app: &AppSpec, dir: &Path) -> InstalledState {
    if regular(&app.paths.executable(dir)).is_err() {
        return InstalledState::NotInstalled;
    }
    let bareed = app.id == AppId::Bareed;
    let marker = if bareed {
        app.paths.marker(dir)
    } else {
        dir.join(INSTALL_MARKER)
    };
    let version = regular(&marker)
        .and_then(|f| std::io::read_to_string(std::io::Read::take(f, 512)))
        .ok()
        .and_then(|s| {
            let text = if bareed {
                s.trim()
            } else {
                s.trim()
                    .strip_prefix(&format!("app={}\nversion=", app.name_en))?
            };
            text.parse().ok()
        });
    version.map_or(
        InstalledState::InstalledUnknownVersion,
        InstalledState::Installed,
    )
}

fn policy() -> OwnedTreePolicy {
    OwnedTreePolicy {
        require_manifest: true,
        ..Default::default()
    }
}

pub fn running(app: &AppSpec, dir: &Path) -> bool {
    regular(&app.paths.lock_path(dir)).is_ok_and(|file| match file.try_lock() {
        // Unlocks by itself, not only by closing: a process that another
        // install is starting may hold a copy of the open file for a moment.
        Ok(()) => {
            drop(FileLock::new(file));
            false
        }
        Err(_) => true,
    })
}

fn lock(app: &AppSpec, dir: &Path) -> io::Result<FileLock> {
    let parent = dir.parent().unwrap();
    ensure_dir(parent)?;
    fs_ops::pin_parents(&app.paths.lock_path(dir))?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(app.paths.lock_path(dir))?;
    if !lock.metadata()?.is_file() {
        return Err(io::Error::other("Invalid lock file"));
    }
    lock.try_lock().map_err(io::Error::from)?;
    Ok(FileLock::new(lock))
}

pub fn destination_label(rtl: bool) -> String {
    let base = if cfg!(target_os = "macos") {
        "~/Library/Application Support/HamzaLabs".to_owned()
    } else {
        let root = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        let default = std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|p| p.join(".local/share"));
        match root {
            Some(dir) if Some(&dir) != default.as_ref() => {
                dir.join("HamzaLabs").display().to_string()
            }
            _ => "~/.local/share/HamzaLabs".to_owned(),
        }
    };
    let label = if rtl {
        "التطبيقات الأخرى"
    } else {
        "Other apps"
    };
    format!("{label} · \u{2066}{base}\u{2069}")
}

pub fn bareed_label(rtl: bool) -> String {
    let path = if cfg!(target_os = "macos") {
        "~/Applications/Bareed.app"
    } else {
        "~/.local/opt/Bareed/current"
    };
    let label = if rtl { "بريد" } else { "Bareed" };
    format!("{label} · \u{2066}{path}\u{2069}")
}

pub(crate) fn ensure_dir(path: &Path) -> io::Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(io::Error::other("Invalid destination"));
    }
    for p in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        match fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => (),
            // The install of another app may make the same folder first. What
            // is there then has to be a real folder all the same.
            Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::create_dir(p) {
                Err(e)
                    if e.kind() != io::ErrorKind::AlreadyExists
                        || !fs::symlink_metadata(p)?.is_dir() =>
                {
                    return Err(e);
                }
                _ => (),
            },
            _ => return Err(io::Error::other("Folder is a link or not accessible")),
        }
    }
    Ok(())
}

// A swap leaves both directory identities intact. Record the pair before
// committing so a later refresh can distinguish a completed swap from a
// prepared tree, even when both packages have the same version.
fn transaction_id(app: &AppSpec, new: &Path, old: &Path) -> io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let new = fs::symlink_metadata(new)?;
    let old = fs::symlink_metadata(old)?;
    if !new.is_dir() || !old.is_dir() {
        return Err(io::Error::other("Unrecognized update folders"));
    }
    Ok(format!(
        "maktab-swap-v1 {} {} {} {} {}\n",
        app.id.slug(),
        new.dev(),
        new.ino(),
        old.dev(),
        old.ino()
    ))
}

fn retire(work: &Path, id: &str) -> io::Result<()> {
    fs_ops::remove_verified(&work.join("swap"), owned_tree::sha256_bytes(id.as_bytes()))?;
    let _ = fs_ops::remove_dir(work);
    Ok(())
}

const APP_SWAP: &str = ".maktab-swap-";
#[cfg(target_os = "macos")]
const LAUNCHER_SWAP: &str = ".maktab-launcher-swap-";

// Use the updater's own backup naming convention so it too can restore a
// managed installation after an interruption between the two moves.
fn backup_path(app: &AppSpec, work: &Path, prefix: &str) -> PathBuf {
    let suffix = work.file_name().unwrap().to_string_lossy();
    let name = if prefix != APP_SWAP {
        format!("{suffix}-previous")
    } else if app.id == AppId::Bareed {
        return app.paths.previous(work);
    } else {
        format!(".{}-old-{suffix}", app.name_en)
    };
    work.with_file_name(name)
}

// All paths, data and the recovery record are ready before the first move.
// Do not scan, register, checkpoint or clean anything in the rename gap.
fn commit_swap<'a>(
    payload: &'a Path,
    dir: &Path,
    backup: &'a Path,
    exchange: io::Result<()>,
    mut move_dir: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<&'a Path> {
    match exchange {
        Ok(()) => return Ok(payload),
        Err(e) if fs_ops::exchange_unsupported(&e) => {}
        Err(e) => return Err(e),
    }
    move_dir(dir, backup)?;
    if let Err(error) = move_dir(payload, dir) {
        move_dir(backup, dir)?;
        return Err(error);
    }
    Ok(backup)
}

fn replace(app: &AppSpec, next: &Path, dir: &Path, prefix: &str) -> io::Result<()> {
    let parent = dir.parent().unwrap();
    let swap = tempfile::Builder::new().prefix(prefix).tempdir_in(parent)?;
    let payload = swap.path().join("payload");
    fs_ops::rename(next, &payload)?;
    let id = transaction_id(app, &payload, dir)?;
    fs_ops::write(&swap.path().join("swap"), id.as_bytes())?;
    fs_ops::sync_staged_tree(swap.path())?;
    let backup = backup_path(app, swap.path(), prefix);
    // Never give TempDir ownership of the prior installation.
    let root = swap.keep();
    let old = commit_swap(
        &payload,
        dir,
        &backup,
        fs_ops::exchange_dirs(&payload, dir),
        fs_ops::rename,
    )?;
    finish_previous(old, dir)?;
    retire(&root, &id)
}

fn recover_swap(app: &AppSpec, dir: &Path, prefix: &str) -> io::Result<()> {
    let parent = dir.parent().unwrap();
    fs_ops::pin_parents(dir)?;
    for item in fs::read_dir(parent)? {
        let item = item?;
        if !item.file_name().to_string_lossy().starts_with(prefix) || !item.file_type()?.is_dir() {
            continue;
        }
        let work = item.path();
        let payload = work.join("payload");
        let backup = backup_path(app, &work, prefix);
        let Ok(record) = regular(&work.join("swap")) else {
            continue;
        };
        let id = std::io::read_to_string(std::io::Read::take(record, 256))?;
        if matches!(fs::symlink_metadata(dir), Err(e) if e.kind() == io::ErrorKind::NotFound)
            && transaction_id(app, &payload, &backup).as_ref().ok() == Some(&id)
        {
            fs_ops::rename(&backup, dir)?;
            // After rollback, remove only recognized staging files. Keep
            // unexpected contents and their receipt if cleanup is incomplete.
            if owned_tree::remove_owned_tree(&payload, &policy()).is_ok()
                && matches!(fs::symlink_metadata(&payload), Err(e) if e.kind() == io::ErrorKind::NotFound)
            {
                retire(&work, &id)?;
            }
            continue;
        }
        for previous in [&payload, &backup] {
            if transaction_id(app, dir, previous).as_ref().ok() == Some(&id) {
                finish_previous(previous, dir)?;
                retire(&work, &id)?;
                break;
            }
        }
    }
    Ok(())
}

fn recover(app: &AppSpec, dir: &Path) -> io::Result<()> {
    recover_swap(app, dir, APP_SWAP)
}

fn recover_all(app: &AppSpec, dir: &Path) -> io::Result<()> {
    recover(app, dir)?;
    #[cfg(target_os = "macos")]
    if app.id != AppId::Bareed {
        let launcher = desktop::launcher_path(&desktop::home()?, &app.name_en);
        if let Err(e) = recover_swap(app, &launcher, LAUNCHER_SWAP)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
    }
    Ok(())
}

pub fn inspect_and_recover(app: &AppSpec, dir: &Path) -> InstalledState {
    if fs_ops::pin_parents(dir).is_ok()
        && let Ok(_lock) = lock(app, dir)
        && recover_all(app, dir).is_err()
    {
        return InstalledState::InstalledUnknownVersion;
    }
    inspect(app, dir)
}

fn finish_previous(previous: &Path, dir: &Path) -> io::Result<()> {
    let policy = policy();
    let carry = owned_tree::carry_over_unowned_from_backup(previous, dir, &policy);
    if !carry.left_in_old.is_empty() || !carry.errors.is_empty() {
        return Err(io::Error::other("Some files remain in the previous folder"));
    }
    owned_tree::remove_owned_tree(previous, &policy)
        .map_err(|e| io::Error::other(format!("{e:?}")))?;
    Ok(())
}

pub fn install(
    app: &AppSpec,
    staged: &StagedUpdate,
) -> Result<Vec<PathBuf>, crate::source::RunQuietError> {
    let dir = app.paths.destination()?;
    let parent = dir.parent().unwrap();
    let _lock = lock(app, &dir)?;
    recover_all(app, &dir)?;
    let existing = match fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        _ => return Err(UpdateError::UnsafePath(dir.display().to_string()).into()),
    };
    if existing
        && !matches!(inspect(app, &dir), InstalledState::Installed(_))
        && fs::read_dir(&dir)?.next().is_some()
        && owned_tree::manifest_expected_digest(
            &dir,
            &app.paths.executable(Path::new("")).to_string_lossy(),
        )
        .is_none()
    {
        return Err(UpdateError::UnsafePath(dir.display().to_string()).into());
    }
    if let InstalledState::Installed(version) = inspect(app, &dir)
        && staged
            .version
            .parse::<semver::Version>()
            .is_ok_and(|target| version > target)
    {
        return Err(UpdateError::UnsafePath("A newer version is already installed".into()).into());
    }
    let work = tempfile::Builder::new()
        .prefix(".maktab-install-")
        .tempdir_in(parent)?;
    let next = if app.id == AppId::Bareed {
        // Let the verified installer create the exact payload, including its
        // version record. Keep personal files out of the ownership receipt.
        staged.with_verified_image(|exe| {
            let status = Command::new(exe)
                .arg("--quiet")
                .env("HOME", work.path())
                .env("XDG_DATA_HOME", work.path().join(".local/share"))
                .current_dir(work.path())
                .status()?;
            if !status.success() {
                return Err(UpdateError::LaunchFailed("Bareed Setup failed".into()));
            }
            Ok(())
        })?;
        let next = work.path().join(if cfg!(target_os = "macos") {
            "Applications/Bareed.app"
        } else {
            ".local/opt/Bareed/current"
        });
        owned_tree::write_manifest(&next, owned_tree::DEFAULT_MAX_MANIFEST_BYTES)
            .map_err(UpdateError::Io)?;
        next
    } else {
        let next = work.path().join("payload");
        install_tar_gz_atomically(
            staged,
            &app.name_en,
            &next,
            Some(Path::new(app.id.slug())),
            DEFAULT_MAX_UNPACKED_BYTES,
            None,
        )?;
        next
    };
    if !matches!(inspect(app,&next),InstalledState::Installed(v) if v.to_string()==staged.version) {
        return Err(UpdateError::UnsafeArchive("Wrong app version".into()).into());
    }
    #[cfg(target_os = "linux")]
    libraries::check(&app.paths.executable(&next))?;
    let kept = desktop::register(app, &dir, &staged.version)?;
    if existing {
        replace(app, &next, &dir, APP_SWAP)?;
    } else {
        fs_ops::rename(&next, &dir)?;
    }
    Ok(kept)
}

/// The folders with the data of an app.
fn profiles(app: &AppSpec) -> io::Result<Vec<PathBuf>> {
    let var = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let (data, state) = (var("XDG_DATA_HOME"), var("XDG_STATE_HOME"));
    Ok(profiles_in(app, &desktop::home()?, data, state))
}

fn profiles_in(
    app: &AppSpec,
    home: &Path,
    data: Option<PathBuf>,
    state: Option<PathBuf>,
) -> Vec<PathBuf> {
    let bases = if cfg!(target_os = "macos") {
        vec![home.join("Library/Application Support")]
    } else {
        // Nosos keeps everything here, and the other apps their copies of
        // unsaved work (`maktab_kit::recovery::folder`).
        let state = state.unwrap_or_else(|| home.join(".local/state"));
        let data = data.unwrap_or_else(|| home.join(".local/share"));
        if app.id == AppId::Nosos {
            vec![state]
        } else {
            vec![data, state]
        }
    };
    let name = if app.id == AppId::Bareed {
        "Bareed/Desktop"
    } else {
        &app.name_en
    };
    bases
        .iter()
        .map(|base| fs_ops::resolve_user_path(base).join(name))
        .collect()
}

fn delete_profile(path: &Path, kept: &mut Vec<PathBuf>) {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        kept.push(path.to_owned());
        return;
    }
    // An app that never kept anything here.
    if fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return;
    }
    // Only the explicit profile choice grants this permission. Never cross
    // a link on the way to the profile, or remove a regular file in its place.
    let mut remove = || -> io::Result<()> {
        fs_ops::pin_parents(path)?;
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir() && !meta.is_symlink() {
            return Err(io::Error::other("Unexpected profile file"));
        }
        maktab_kit::update::uninstall::remove_non_install_tree_collecting_kept(path, kept)
    };
    if let Err(error) = remove()
        && error.kind() != io::ErrorKind::NotFound
    {
        kept.push(path.to_owned());
    }
}

pub fn uninstall(app: &AppSpec, delete_data: bool) -> io::Result<Vec<PathBuf>> {
    let dir = app.paths.destination()?;
    let _lock = lock(app, &dir)?;
    recover_all(app, &dir)?;
    if !matches!(inspect(app, &dir), InstalledState::Installed(_)) {
        return Err(io::Error::other("Cannot confirm installation"));
    }
    let exe = app.paths.executable(Path::new(""));
    if owned_tree::file_matches_manifest(&dir, &exe.to_string_lossy()) != Some(true) {
        return Err(io::Error::other("Cannot verify the installed program"));
    }
    let result = owned_tree::remove_owned_tree(&dir, &policy())
        .map_err(|e| io::Error::other(format!("{e:?}")))?;
    let mut kept = desktop::unregister(app, &dir)?;
    if delete_data {
        for profile in profiles(app)? {
            delete_profile(&profile, &mut kept);
        }
    }
    if !result.kept.is_empty() {
        kept.push(dir)
    }
    Ok(kept)
}

pub fn removal_message(result: &io::Result<Vec<PathBuf>>, rtl: bool) -> String {
    match result {
        Ok(paths) if !paths.is_empty() => {
            let files = paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            if rtl {
                format!("تمت الإزالة. احتفظنا بملفاتك في\n{files}")
            } else {
                format!("Uninstalled. We kept your files here\n{files}")
            }
        }
        Ok(_) if rtl => "تمت إزالة التطبيق.".into(),
        Ok(_) => "The app was uninstalled.".into(),
        Err(_) if rtl => "تعذّرت الإزالة بأمان. أغلق التطبيق وحاول مجدداً.".into(),
        Err(_) => "Couldn’t uninstall safely. Close the app and try again.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    #[test]
    fn several_installs_may_make_the_same_folders() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for round in 0..50 {
            let folder = root.join(format!("{round}/one/two/three"));
            let start = std::sync::Barrier::new(6);
            std::thread::scope(|scope| {
                for _ in 0..6 {
                    scope.spawn(|| {
                        start.wait();
                        ensure_dir(&folder).unwrap();
                    });
                }
            });
            assert!(folder.is_dir());
        }
        fs::write(root.join("file"), "mine").unwrap();
        assert!(ensure_dir(&root.join("file")).is_err());
    }

    /// A process that starts gets copies of all open files until it runs its
    /// own program. That must not look like an app that is open.
    #[test]
    fn a_lock_ends_with_its_owner_even_when_the_file_is_still_open_elsewhere() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap().join("Nosos");
        let app = crate::official_catalog()
            .into_iter()
            .find(|a| a.id == AppId::Nosos)
            .unwrap();
        let held = lock(&app, &dir).unwrap();
        let copy = held.try_clone().unwrap();
        assert!(running(&app, &dir));
        drop(held);
        assert!(!running(&app, &dir));
        drop(lock(&app, &dir).unwrap());
        drop(copy);
    }

    #[test]
    fn unsupported_exchange_retries_only_capability_errors() {
        for code in [
            libc::ENOSYS,
            libc::EINVAL,
            libc::EOPNOTSUPP,
            libc::ENOTSUP,
            libc::EPERM,
            libc::EACCES,
            libc::EBUSY,
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let live = root.join("live");
            let next = root.join("next");
            let backup = root.join("old");
            fs::create_dir(&live).unwrap();
            fs::create_dir(&next).unwrap();
            fs::write(live.join("personal"), "mine").unwrap();
            fs::write(next.join("app"), "new").unwrap();
            let result = commit_swap(
                &next,
                &live,
                &backup,
                Err(io::Error::from_raw_os_error(code)),
                fs_ops::rename,
            );
            if [libc::EPERM, libc::EACCES, libc::EBUSY].contains(&code) {
                assert_eq!(result.unwrap_err().raw_os_error(), Some(code));
                assert_eq!(fs::read(live.join("personal")).unwrap(), b"mine");
                assert!(!backup.exists());
            } else {
                assert_eq!(result.unwrap(), backup);
                assert_eq!(fs::read(backup.join("personal")).unwrap(), b"mine");
                assert_eq!(fs::read(live.join("app")).unwrap(), b"new");
            }
        }
    }

    #[test]
    fn fallback_failure_and_interruption_at_each_move() {
        let app = crate::official_catalog()
            .into_iter()
            .find(|a| a.id == AppId::Nosos)
            .unwrap();
        for (fail, crash, app_recovery) in [
            (1, 0, false),
            (2, 0, false),
            (0, 1, false),
            (0, 1, true),
            (0, 2, false),
            (2, 3, false),
            (3, 0, false),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let live = root.join("app");
            let work = root.join(".maktab-swap-test");
            let next = work.join("payload");
            let backup = backup_path(&app, &work, APP_SWAP);
            for (tree, v) in [(&live, "1.0.0"), (&next, "2.0.0")] {
                fs::create_dir_all(tree).unwrap();
                fs::write(tree.join("nosos"), v).unwrap();
                fs::write(
                    tree.join(INSTALL_MARKER),
                    format!("app=Nosos\nversion={v}\n"),
                )
                .unwrap();
                owned_tree::write_manifest(tree, owned_tree::DEFAULT_MAX_MANIFEST_BYTES).unwrap();
            }
            fs::write(live.join("personal"), "mine").unwrap();
            let inode = fs::metadata(live.join("personal")).unwrap().ino();
            fs::write(
                work.join("swap"),
                transaction_id(&app, &next, &live).unwrap(),
            )
            .unwrap();
            fs_ops::sync_staged_tree(&work).unwrap();
            let _guard = fs_ops::FaultGuard::install(
                Some(root),
                fs_ops::FaultMode::UnsupportedRenameFlags(libc::ENOSYS),
            );
            let outcome = std::panic::catch_unwind(|| {
                let mut step = 0;
                commit_swap(
                    &next,
                    &live,
                    &backup,
                    fs_ops::exchange_dirs(&next, &live),
                    |from, to| {
                        step += 1;
                        if step == fail || (fail == 3 && step == 2) {
                            return Err(io::Error::other("injected move failure"));
                        }
                        fs_ops::rename(from, to)?;
                        assert_ne!(step, crash, "interrupted after rename");
                        Ok(())
                    },
                )
            });
            if crash == 0 {
                assert!(outcome.unwrap().is_err());
                if fail != 3 {
                    assert_eq!(fs::read(live.join("nosos")).unwrap(), b"1.0.0");
                }
            } else {
                assert!(outcome.is_err());
            }
            if app_recovery {
                assert!(
                    maktab_kit::update::recover_interrupted_install(&live, &app.name_en).unwrap()
                );
            }
            recover(&app, &live).unwrap();
            recover(&app, &live).unwrap();
            let expected = if crash == 2 { "2.0.0" } else { "1.0.0" };
            assert_eq!(fs::read_to_string(live.join("nosos")).unwrap(), expected);
            assert_eq!(fs::metadata(live.join("personal")).unwrap().ino(), inode);
            assert_eq!(fs::read(live.join("personal")).unwrap(), b"mine");
            assert!(!backup.exists());
        }
    }

    #[test]
    fn update_with_all_rename_flags_unsupported() {
        let app = crate::official_catalog()
            .into_iter()
            .find(|a| a.id == AppId::Nosos)
            .unwrap();
        for code in [libc::ENOSYS, libc::EINVAL, libc::EOPNOTSUPP, libc::ENOTSUP] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let live = root.join("app");
            let next = root.join("new");
            for (tree, v) in [(&live, "1.0.0"), (&next, "1.1.0")] {
                fs::create_dir(tree).unwrap();
                fs::write(tree.join("nosos"), v).unwrap();
                fs::write(
                    tree.join(INSTALL_MARKER),
                    format!("app=Nosos\nversion={v}\n"),
                )
                .unwrap();
                owned_tree::write_manifest(tree, owned_tree::DEFAULT_MAX_MANIFEST_BYTES).unwrap();
            }
            fs::write(live.join("nosos"), "mine").unwrap();
            let inode = fs::metadata(live.join("nosos")).unwrap().ino();
            let outside = root.join("personal");
            fs::write(&outside, "untouched").unwrap();
            symlink(&outside, live.join("link")).unwrap();
            let guard = fs_ops::FaultGuard::install(
                Some(root.clone()),
                fs_ops::FaultMode::UnsupportedRenameFlags(code),
            );
            replace(&app, &next, &live, APP_SWAP).unwrap();
            assert!(guard.fired());
            assert!(guard.ops().iter().any(|(kind, _)| *kind == "exchange_dirs"));
            assert_eq!(fs::read(live.join("nosos")).unwrap(), b"1.1.0");
            assert_eq!(
                fs::metadata(live.join("nosos (kept)")).unwrap().ino(),
                inode
            );
            assert_eq!(fs::read_link(live.join("link")).unwrap(), outside);
            assert_eq!(fs::read(&outside).unwrap(), b"untouched");
            assert!(fs_ops::rename(&outside, &live.join("nosos")).is_err());
            assert_eq!(fs::read(live.join("nosos")).unwrap(), b"1.1.0");
            assert_eq!(fs::read(&outside).unwrap(), b"untouched");
        }
    }

    #[test]
    fn fallback_keeps_a_new_arrival_between_moves() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let live = root.join("app");
        let next = root.join("new");
        let backup = root.join("old");
        fs::create_dir(&live).unwrap();
        fs::create_dir(&next).unwrap();
        fs::write(live.join("personal"), "mine").unwrap();
        let _guard = fs_ops::FaultGuard::install(
            Some(root),
            fs_ops::FaultMode::UnsupportedRenameFlags(libc::EINVAL),
        );
        let result = commit_swap(
            &next,
            &live,
            &backup,
            fs_ops::exchange_dirs(&next, &live),
            |from, to| {
                fs_ops::rename(from, to)?;
                if to == backup {
                    fs::create_dir(&live)?;
                    fs::write(live.join("arrival"), "untouched")?;
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(live.join("arrival")).unwrap(), b"untouched");
        assert_eq!(fs::read(backup.join("personal")).unwrap(), b"mine");
        assert!(next.is_dir());
    }

    #[test]
    fn interrupted_swap_recovers_by_identity_and_never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().canonicalize().unwrap();
        let app = crate::official_catalog()
            .into_iter()
            .find(|a| a.id == AppId::Nosos)
            .unwrap();
        let dir = parent.join("app");
        let work = parent.join(".maktab-swap-trial");
        let payload = work.join("payload");
        for (root, version) in [(&dir, "1.0.0"), (&payload, "1.1.0")] {
            fs::create_dir_all(root).unwrap();
            fs::write(root.join("nosos"), version).unwrap();
            fs::write(
                root.join(INSTALL_MARKER),
                format!("app=Nosos\nversion={version}\n"),
            )
            .unwrap();
            owned_tree::write_manifest(root, owned_tree::DEFAULT_MAX_MANIFEST_BYTES).unwrap();
        }
        fs::write(dir.join("nosos"), "my modified copy").unwrap();
        let inode = fs::metadata(dir.join("nosos")).unwrap().ino();
        let target = parent.join("outside");
        fs::write(&target, "untouched").unwrap();
        symlink(&target, dir.join("link")).unwrap();
        let id = transaction_id(&app, &payload, &dir).unwrap();
        fs::write(work.join("swap"), id).unwrap();
        recover(&app, &dir).unwrap();
        assert_eq!(fs::read(dir.join("nosos")).unwrap(), b"my modified copy");
        fs_ops::exchange_dirs(&payload, &dir).unwrap();
        assert_eq!(fs::read(dir.join("nosos")).unwrap(), b"1.1.0");
        recover(&app, &dir).unwrap();
        assert_eq!(fs::metadata(dir.join("nosos (kept)")).unwrap().ino(), inode);
        assert_eq!(fs::read_link(dir.join("link")).unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
        assert!(!work.exists());
    }

    #[test]
    fn linked_profile_and_install_parent_are_never_traversed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let other = root.join("unrelated");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("personal"), "mine").unwrap();
        let link = root.join("linked");
        symlink(&other, &link).unwrap();
        let mut kept = Vec::new();
        delete_profile(&link.join("personal"), &mut kept);
        assert_eq!(kept, vec![link.join("personal")]);
        assert!(ensure_dir(&link.join("app")).is_err());
        assert!(regular(&link.join("personal")).is_err());
        assert_eq!(fs::read(other.join("personal")).unwrap(), b"mine");
        assert!(!other.join("app").exists());
        kept.clear();
        delete_profile(&link, &mut kept);
        assert_eq!(kept, vec![other.clone()]);
        assert!(fs::symlink_metadata(&link).is_err());
        assert_eq!(fs::read(other.join("personal")).unwrap(), b"mine");
    }

    #[test]
    fn delete_my_data_takes_the_copies_of_unsaved_work_too() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        for app in crate::catalog::official_catalog() {
            // The place that `maktab_kit::recovery::folder` gives.
            let state = if cfg!(target_os = "macos") {
                "Library/Application Support"
            } else {
                ".local/state"
            };
            let name = if app.id == AppId::Bareed {
                "Bareed/Desktop"
            } else {
                &app.name_en
            };
            let copies = home.join(state).join(name).join("recovery");
            fs::create_dir_all(&copies).unwrap();
            fs::write(copies.join("1a-1-0.txt"), "note").unwrap();
            let folders = profiles_in(&app, &home, None, None);
            let mut kept = Vec::new();
            for folder in &folders {
                delete_profile(folder, &mut kept);
            }
            // A folder that is not there is not one that was kept.
            assert!(kept.is_empty(), "{kept:?}");
            assert!(!copies.parent().unwrap().exists(), "{folders:?}");
        }
        // The folders that the person chose for the system count.
        let app = crate::catalog::official_catalog()
            .into_iter()
            .find(|app| app.id == AppId::Jadawel)
            .unwrap();
        let (data, state) = (home.join("data"), home.join("state"));
        let folders = profiles_in(&app, &home, Some(data.clone()), Some(state.clone()));
        if cfg!(target_os = "linux") {
            assert_eq!(folders, [data.join("Jadawel"), state.join("Jadawel")]);
        }
    }

    #[test]
    fn linked_folder_inside_profile_is_reported_and_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let data = base.join("profile");
        let other = base.join("personal");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(other.join("notes"), "mine").unwrap();
        fs::write(data.join("setting"), "data").unwrap();
        symlink(&other, data.join("linked")).unwrap();
        let mut kept = Vec::new();
        delete_profile(&data, &mut kept);
        assert_eq!(kept, vec![other.clone()]);
        assert!(!data.exists());
        assert_eq!(fs::read(other.join("notes")).unwrap(), b"mine");
    }
}
