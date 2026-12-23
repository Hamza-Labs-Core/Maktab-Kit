// SPDX-License-Identifier: MPL-2.0
//! Unix release payloads and per-user desktop integration.
use crate::catalog::{AppId, AppSpec, InstalledState};
use maktab_kit::update::{
    fs_ops,
    handoff::{DEFAULT_MAX_UNPACKED_BYTES, INSTALL_MARKER, StagedUpdate},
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
    regular(&app.paths.lock_path(dir)).is_ok_and(|file| file.try_lock().is_err())
}

fn lock(app: &AppSpec, dir: &Path) -> io::Result<fs::File> {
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
    Ok(lock)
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
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(p)?,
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

fn recover(app: &AppSpec, dir: &Path) -> io::Result<()> {
    let parent = dir.parent().unwrap();
    fs_ops::pin_parents(dir)?;
    for item in fs::read_dir(parent)? {
        let item = item?;
        if !item
            .file_name()
            .to_string_lossy()
            .starts_with(".maktab-swap-")
            || !item.file_type()?.is_dir()
        {
            continue;
        }
        let work = item.path();
        let previous = work.join("payload");
        let Ok(record) = regular(&work.join("swap")) else {
            continue;
        };
        let id = std::io::read_to_string(std::io::Read::take(record, 256))?;
        if transaction_id(app, dir, &previous).as_ref().ok() == Some(&id) {
            finish_previous(&previous, dir)?;
            retire(&work, &id)?;
        }
    }
    Ok(())
}

pub fn inspect_and_recover(app: &AppSpec, dir: &Path) -> InstalledState {
    let state = inspect(app, dir);
    if matches!(state, InstalledState::Installed(_))
        && let Ok(_lock) = lock(app, dir)
        && recover(app, dir).is_err()
    {
        return InstalledState::InstalledUnknownVersion;
    }
    state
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
    recover(app, &dir)?;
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
        let swap = tempfile::Builder::new()
            .prefix(".maktab-swap-")
            .tempdir_in(parent)?;
        let payload = swap.path().join("payload");
        fs_ops::rename(&next, &payload)?;
        let id = transaction_id(app, &payload, &dir)?;
        fs_ops::write(&swap.path().join("swap"), id.as_bytes())?;
        // A TempDir must never own the old tree, even on error or panic.
        let root = swap.keep();
        fs_ops::exchange_dirs(&payload, &dir)?;
        finish_previous(&payload, &dir)?;
        retire(&root, &id)?;
    } else {
        fs_ops::rename(&next, &dir)?;
    }
    Ok(kept)
}

fn profile(app: &AppSpec) -> io::Result<PathBuf> {
    let home = desktop::home()?;
    let base = if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else if app.id == AppId::Nosos {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or(home.join(".local/state"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or(home.join(".local/share"))
    };
    Ok(base.join(if app.id == AppId::Bareed {
        "Bareed/Desktop"
    } else {
        &app.name_en
    }))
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
    recover(app, &dir)?;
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
        delete_profile(&profile(app)?, &mut kept);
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
