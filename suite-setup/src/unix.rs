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
        "تطبيقات مكتب الخمسة"
    } else {
        "Five Kit apps"
    };
    format!("{label} · {base}")
}

pub fn bareed_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Bareed · ~/Applications/Bareed.app"
    } else {
        "Bareed · ~/.local/opt/Bareed/current"
    }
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

// Do not park a working tree and leave a gap at the launch path.
fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        fs_ops::exchange_dirs(a, b)
    }
    #[cfg(target_os = "linux")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let a = CString::new(a.as_os_str().as_bytes())?;
        let b = CString::new(b.as_os_str().as_bytes())?;
        // SAFETY: both paths remain NUL-terminated for the syscall.
        if unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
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

pub fn install(app: &AppSpec, staged: &StagedUpdate) -> Result<(), crate::source::RunQuietError> {
    let dir = app.paths.destination()?;
    let parent = dir.parent().unwrap();
    let _lock = lock(app, &dir)?;
    let existing = match fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        _ => return Err(UpdateError::UnsafePath(dir.display().to_string()).into()),
    };
    if existing
        && !matches!(inspect(app, &dir), InstalledState::Installed(_))
        && fs::read_dir(&dir)?.next().is_some()
    {
        return Err(UpdateError::UnsafePath(dir.display().to_string()).into());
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
    desktop::register(app, &dir, &staged.version)?;
    if existing {
        // A TempDir must never own the old tree, even on error or panic.
        let root = work.keep();
        exchange(&next, &dir)?;
        finish_previous(&next, &dir)?;
        let _ = fs::remove_dir(root);
    } else {
        fs_ops::rename(&next, &dir)?;
    }
    Ok(())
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

fn delete_profile(path: &Path) -> io::Result<()> {
    // The separate, explicit data choice authorizes only this standard
    // profile, never the installation folder or a custom data directory.
    match fs_ops::pin_parents(path) {
        Ok(_) => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        _ => Err(io::Error::other("Kept an unexpected profile path")),
    }
}

pub fn uninstall(app: &AppSpec, delete_data: bool) -> io::Result<Option<PathBuf>> {
    let dir = app.paths.destination()?;
    let _lock = lock(app, &dir)?;
    if !matches!(inspect(app, &dir), InstalledState::Installed(_)) {
        return Err(io::Error::other("Cannot confirm installation"));
    }
    let exe = app.paths.executable(Path::new(""));
    if owned_tree::file_matches_manifest(&dir, &exe.to_string_lossy()) != Some(true) {
        return Err(io::Error::other("Cannot verify the installed program"));
    }
    let result = owned_tree::remove_owned_tree(&dir, &policy())
        .map_err(|e| io::Error::other(format!("{e:?}")))?;
    desktop::unregister(app, &dir)?;
    if delete_data {
        delete_profile(&profile(app)?)?;
    }
    Ok((!result.kept.is_empty()).then_some(dir))
}

pub fn removal_message(result: &io::Result<Option<PathBuf>>, rtl: bool) -> String {
    match result {
        Ok(Some(dir)) if rtl => format!("بقيت ملفاتك في {}", dir.display()),
        Ok(Some(dir)) => format!("Your files are in {}", dir.display()),
        Ok(None) if rtl => "تمت إزالة التطبيق.".into(),
        Ok(None) => "The app was uninstalled.".into(),
        Err(_) if rtl => "تعذّرت الإزالة بأمان. أغلق التطبيق وحاول مجدداً.".into(),
        Err(_) => "Couldn’t uninstall safely. Close the app and try again.".into(),
    }
}
