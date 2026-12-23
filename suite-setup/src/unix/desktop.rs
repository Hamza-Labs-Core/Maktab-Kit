// SPDX-License-Identifier: MPL-2.0
use super::*;

fn types(id: AppId) -> (&'static str, &'static str) {
    match id {
        AppId::Nosos => (
            "docx odt",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document;application/vnd.oasis.opendocument.text;",
        ),
        AppId::Jadawel => (
            "xlsx ods",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet;application/vnd.oasis.opendocument.spreadsheet;",
        ),
        AppId::Shara2e7 => (
            "pptx odp",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation;application/vnd.oasis.opendocument.presentation;",
        ),
        AppId::Rosoom => ("drawio", "application/vnd.jgraph.mxfile;"),
        AppId::Wathaeq => ("pdf", "application/pdf;"),
        AppId::Bareed => ("eml", "message/rfc822;"),
    }
}

fn icon(id: AppId) -> &'static [u8] {
    match id {
        AppId::Nosos => include_bytes!("../../icons/Nosos.png"),
        AppId::Jadawel => include_bytes!("../../icons/Jadawel.png"),
        AppId::Shara2e7 => include_bytes!("../../icons/Shara2e7.png"),
        AppId::Rosoom => include_bytes!("../../icons/Rosoom.png"),
        AppId::Wathaeq => include_bytes!("../../icons/Wathaeq.png"),
        AppId::Bareed => include_bytes!("../../../setup/ui/bareed/logo.png"),
    }
}

pub(super) fn home() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| fs_ops::resolve_user_path(&p))
        .ok_or_else(|| io::Error::other("Missing home folder"))
}

#[cfg(target_os = "linux")]
fn entries(app: &AppSpec, dir: &Path, remove: bool) -> io::Result<Vec<PathBuf>> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| fs_ops::resolve_user_path(&p))
        .unwrap_or(home()?.join(".local/share"));
    let id = format!("dev.hamzalabs.{}", app.id.slug());
    let exe = app.paths.executable(dir);
    let path = exe
        .to_str()
        .filter(|s| !s.contains(['\n', '\r', '"', '\\', '`', '$']))
        .ok_or_else(|| io::Error::other("Unsupported desktop path"))?
        .replace('%', "%%");
    let arg = if app.id == AppId::Bareed { "" } else { " %f" };
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName={}\nName[ar]={}\nExec=\"{path}\"{arg}\nIcon={id}\nTerminal=false\nCategories=Office;\nMimeType={}\n",
        app.name_en,
        app.name_ar,
        types(app.id).1
    );
    let mut files = vec![
        (
            data.join(format!("applications/{id}.desktop")),
            entry.as_bytes(),
        ),
        (
            data.join(format!("icons/hicolor/512x512/apps/{id}.png")),
            icon(app.id),
        ),
    ];
    if app.id == AppId::Rosoom {
        files.push((data.join("mime/packages/dev.hamzalabs.rosoom.xml"),br#"<mime-info xmlns="http://www.freedesktop.org/standards/shared-mime-info"><mime-type type="application/vnd.jgraph.mxfile"><comment>Diagram</comment><glob pattern="*.drawio"/></mime-type></mime-info>"#));
    }
    // Bareed's standalone installer writes an exact recovery command.
    // Its stable hard link and icon are maintained by Bareed on update.
    let legacy = format!(
        "[Desktop Entry]\nName=Bareed\nType=Application\nExec=\"{}/.bareed-recover\" --launch\nIcon={}/logo.png\nCategories=Network;Email;\nTerminal=false\n",
        dir.parent().unwrap().display(),
        dir.display()
    );
    // Legacy entries contain the configured spelling of the executable path.
    // Compare exact bytes for both spellings; never resolve arbitrary Exec text.
    let logical = app.paths.logical_destination()?;
    let old_entry = entry.replace(
        &path,
        &app.paths
            .executable(&logical)
            .to_string_lossy()
            .replace('%', "%%"),
    );
    let old_legacy = legacy.replace(
        dir.parent().unwrap().to_string_lossy().as_ref(),
        &logical.parent().unwrap().to_string_lossy(),
    );
    let mut kept = Vec::new();
    for (file, bytes) in files {
        let mut prior = Vec::new();
        if file.extension().is_some_and(|s| s == "desktop") {
            prior.push(old_entry.as_bytes());
            if app.id == AppId::Bareed {
                prior.extend([legacy.as_bytes(), old_legacy.as_bytes()]);
            }
        }
        if let Err(error) = update_entry(&file, bytes, &prior, remove) {
            // A custom entry, a link or a file changed while removing it
            // must never block installing or removing the program itself.
            if remove
                || error.kind() == io::ErrorKind::AlreadyExists
                || (fs_ops::pin_parents(&file).is_ok() && fs::symlink_metadata(&file).is_ok())
            {
                kept.push(file);
            } else {
                return Err(error);
            }
        }
    }
    let _ = Command::new("update-desktop-database")
        .arg(data.join("applications"))
        .status();
    if app.id == AppId::Rosoom {
        let _ = Command::new("update-mime-database")
            .arg(data.join("mime"))
            .status();
    }
    Ok(kept)
}

#[cfg(target_os = "linux")]
fn update_entry(file: &Path, bytes: &[u8], prior: &[&[u8]], remove: bool) -> io::Result<()> {
    if remove {
        match fs_ops::pin_parents(file) {
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
    } else {
        ensure_dir(file.parent().unwrap())?;
    }
    match fs::symlink_metadata(file) {
        Ok(meta) if meta.is_file() => {
            let hash = owned_tree::sha256_regular_file(file)?;
            if hash != owned_tree::sha256_bytes(bytes)
                && !prior.iter().any(|p| owned_tree::sha256_bytes(p) == hash)
            {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            if remove {
                fs_ops::remove_verified(file, hash)?;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if !remove {
                use std::io::Write;
                let mut temp = tempfile::NamedTempFile::new_in(file.parent().unwrap())?;
                temp.write_all(bytes)?;
                temp.persist_noclobber(file).map_err(|e| e.error)?;
            }
        }
        Err(e) => return Err(e),
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn launcher_path(home: &Path, name: &str) -> PathBuf {
    home.join("Applications").join(format!("{name}.app"))
}

#[cfg(target_os = "macos")]
fn bundle(app: &AppSpec, version: Option<&str>) -> io::Result<Vec<PathBuf>> {
    use std::os::unix::fs::PermissionsExt;
    if app.id == AppId::Bareed {
        return Ok(Vec::new());
    }
    let name = &app.name_en;
    let dest = launcher_path(&home()?, name);
    let parent = dest.parent().unwrap();
    ensure_dir(parent)?;
    let exe = format!("Contents/MacOS/{name}");
    let existing = match fs::symlink_metadata(&dest) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Ok(m)
            if m.is_dir()
                && owned_tree::verify_complete_manifest(
                    &dest,
                    &[&exe, "Contents/Info.plist"],
                    16,
                    8192,
                    owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
                ) =>
        {
            true
        }
        _ => return Ok(vec![dest]),
    };
    let Some(version) = version else {
        if existing {
            owned_tree::remove_owned_tree(&dest, &policy())
                .map_err(|e| io::Error::other(format!("{e:?}")))?;
        }
        return Ok(Vec::new());
    };
    let work = tempfile::Builder::new()
        .prefix(".maktab-launcher-")
        .tempdir_in(parent)?;
    let next = work.path().join(format!("{name}.app"));
    fs::create_dir_all(next.join("Contents/MacOS"))?;
    fs::create_dir_all(next.join("Contents/Resources"))?;
    fs::write(
        next.join(&exe),
        include_bytes!(concat!(env!("OUT_DIR"), "/launcher")),
    )?;
    fs::set_permissions(next.join(&exe), fs::Permissions::from_mode(0o755))?;
    let png = work.path().join("icon.png");
    fs::write(&png, icon(app.id))?;
    if !Command::new("/usr/bin/sips")
        .args(["-s", "format", "icns"])
        .arg(png)
        .arg("--out")
        .arg(next.join("Contents/Resources/Icon.icns"))
        .status()?
        .success()
    {
        return Err(io::Error::other("Could not create the app icon"));
    }
    let slug = app.id.slug();
    let extensions = types(app.id)
        .0
        .split_whitespace()
        .map(|ext| format!("<string>{ext}</string>"))
        .collect::<String>();
    fs::write(
        next.join("Contents/Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>{name}</string>
<key>CFBundleName</key><string>{name}</string>
<key>CFBundleIdentifier</key><string>dev.hamzalabs.{slug}</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>{version}</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
<key>CFBundleIconFile</key><string>Icon</string>
<key>CFBundleDocumentTypes</key><array><dict>
<key>CFBundleTypeName</key><string>{name} document</string>
<key>CFBundleTypeRole</key><string>Viewer</string>
<key>CFBundleTypeExtensions</key><array>{extensions}</array>
</dict></array></dict></plist>"#
        ),
    )?;
    owned_tree::write_manifest(&next, owned_tree::DEFAULT_MAX_MANIFEST_BYTES)
        .map_err(io::Error::other)?;
    if existing {
        replace(app, &next, &dest, LAUNCHER_SWAP)?;
    } else {
        fs_ops::rename(&next, &dest)?;
    }
    Ok(Vec::new())
}

pub(super) fn register(app: &AppSpec, _dir: &Path, _version: &str) -> io::Result<Vec<PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        entries(app, _dir, false)
    }
    #[cfg(target_os = "macos")]
    {
        bundle(app, Some(_version))
    }
}

pub(super) fn unregister(app: &AppSpec, _dir: &Path) -> io::Result<Vec<PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        entries(app, _dir, true)
    }
    #[cfg(target_os = "macos")]
    {
        bundle(app, None)
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn launcher_is_always_in_the_users_applications() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user");
    let shared = launcher_path(root.path(), "Nosos");
    fs::create_dir_all(&shared).unwrap();
    assert_eq!(
        launcher_path(&user, "Nosos"),
        user.join("Applications/Nosos.app")
    );
    assert!(shared.is_dir());
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn edited_desktop_resources_and_links_are_preserved() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    for file in ["app.desktop", "app.png", "app.xml"] {
        let path = temp.path().join(file);
        update_entry(&path, b"official", &[], false).unwrap();
        fs::write(&path, b"NoDisplay=true").unwrap();
        for remove in [false, true] {
            assert_eq!(
                update_entry(&path, b"official", &[], remove)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(fs::read(&path).unwrap(), b"NoDisplay=true");
        }
    }
    let link = temp.path().join("link");
    symlink(temp.path().join("app.png"), &link).unwrap();
    assert!(update_entry(&link, b"NoDisplay=true", &[], true).is_err());
    assert!(link.is_symlink());
}
