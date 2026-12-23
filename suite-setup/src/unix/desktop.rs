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
        .ok_or_else(|| io::Error::other("Missing home folder"))
}

#[cfg(target_os = "linux")]
fn entries(app: &AppSpec, dir: &Path, remove: bool) -> io::Result<()> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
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
    for (file, bytes) in files {
        ensure_dir(file.parent().unwrap())?;
        if app.id == AppId::Bareed
            && file.extension().is_some_and(|s| s == "desktop")
            && regular(&file).is_ok()
            && owned_tree::sha256_regular_file(&file)?
                == owned_tree::sha256_bytes(legacy.as_bytes())
        {
            if remove {
                fs_ops::remove_verified(&file, owned_tree::sha256_bytes(legacy.as_bytes()))?;
            }
            continue;
        }
        match fs::symlink_metadata(&file) {
            Ok(m)
                if m.is_file()
                    && owned_tree::sha256_regular_file(&file)?
                        == owned_tree::sha256_bytes(bytes) =>
            {
                if remove {
                    fs_ops::remove_verified(&file, owned_tree::sha256_bytes(bytes))?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !remove {
                    use std::io::Write;
                    let mut temp = tempfile::NamedTempFile::new_in(file.parent().unwrap())?;
                    temp.write_all(bytes)?;
                    temp.persist_noclobber(&file).map_err(|e| e.error)?;
                }
            }
            _ => return Err(io::Error::other("Kept a different desktop file")),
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
    Ok(())
}

#[cfg(target_os = "macos")]
fn bundle(app: &AppSpec, version: Option<&str>) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if app.id == AppId::Bareed {
        return Ok(());
    }
    let name = &app.name_en;
    let filename = format!("{name}.app");
    let system = Path::new("/Applications").join(&filename);
    let parent = if fs::symlink_metadata(&system)
        .is_ok_and(|m| m.is_dir() && !m.permissions().readonly())
        && tempfile::NamedTempFile::new_in("/Applications").is_ok()
    {
        PathBuf::from("/Applications")
    } else {
        home()?.join("Applications")
    };
    ensure_dir(&parent)?;
    let dest = parent.join(filename);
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
        _ => return Err(io::Error::other("Kept a different application bundle")),
    };
    let Some(version) = version else {
        if existing {
            owned_tree::remove_owned_tree(&dest, &policy())
                .map_err(|e| io::Error::other(format!("{e:?}")))?;
        }
        return Ok(());
    };
    let work = tempfile::Builder::new()
        .prefix(".maktab-launcher-")
        .tempdir_in(&parent)?;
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
        let root = work.keep();
        exchange(&next, &dest)?;
        owned_tree::remove_owned_tree(&next, &policy())
            .map_err(|e| io::Error::other(format!("{e:?}")))?;
        let _ = fs::remove_dir(root);
    } else {
        fs_ops::rename(&next, &dest)?;
    }
    Ok(())
}

pub(super) fn register(app: &AppSpec, _dir: &Path, _version: &str) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        entries(app, _dir, false)
    }
    #[cfg(target_os = "macos")]
    {
        bundle(app, Some(_version))
    }
}

pub(super) fn unregister(app: &AppSpec, _dir: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        entries(app, _dir, true)
    }
    #[cfg(target_os = "macos")]
    {
        bundle(app, None)
    }
}
