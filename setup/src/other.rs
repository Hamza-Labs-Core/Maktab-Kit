// SPDX-License-Identifier: MPL-2.0
//! Setup is for Windows. On other systems this stands in for `windows.rs`
//! so the crate builds and its tests run everywhere; macOS and Linux
//! releases ship archives instead.
use std::{
    path::{Path, PathBuf},
    process::Command,
};

#[cfg(target_os = "linux")]
use maktab_kit::update::{
    fs_ops,
    install_paths::{AppPaths, plain},
    owned_tree,
    uninstall::BAREED_RELEASED_PROGRAM_HASHES,
};

pub fn programs() -> Result<PathBuf, String> {
    Err("This setup program is for Windows.".into())
}

fn working_dir_from(candidates: &[PathBuf], managed_dirs: &[&Path]) -> Option<PathBuf> {
    for candidate in candidates {
        if !candidate.is_absolute() || !candidate.is_dir() {
            continue;
        }
        if managed_dirs
            .iter()
            .any(|managed| crate::install::path_is_inside_dir(candidate, managed))
        {
            continue;
        }
        return Some(candidate.clone());
    }
    None
}

fn working_dir_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(4);
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        candidates.push(home.join("Documents"));
        candidates.push(home);
    }
    candidates.push(std::env::temp_dir());
    candidates.push(PathBuf::from("/"));
    candidates
}

fn safe_launch_working_dir_from(
    candidates: &[PathBuf],
    managed_dirs: &[&Path],
    inherited_cwd: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if let Some(dir) = working_dir_from(candidates, managed_dirs) {
        return Ok(Some(dir));
    }
    if let Some(cwd) = inherited_cwd
        && cwd.is_absolute()
        && cwd.is_dir()
        && !managed_dirs
            .iter()
            .any(|managed| crate::install::path_is_inside_dir(cwd, managed))
    {
        return Ok(None);
    }
    Err("no safe working directory outside the managed installation folder is available".into())
}

pub fn safe_launch_working_dir(install_dir: &Path) -> Result<Option<PathBuf>, String> {
    let candidates = working_dir_candidates();
    let inherited = std::env::current_dir().ok();
    safe_launch_working_dir_from(&candidates, &[install_dir], inherited.as_deref())
}

pub fn arabic() -> bool {
    std::env::var("LANG").is_ok_and(|l| l.starts_with("ar"))
}

#[cfg(target_os = "macos")]
pub fn dark() -> bool {
    Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleInterfaceStyle"])
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "Dark")
}

#[cfg(target_os = "linux")]
fn system_tool(name: &str, dirs: &[&Path]) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    if name.contains('/') {
        return None;
    }
    dirs.iter().map(|dir| dir.join(name)).find(|path| {
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
}

#[cfg(target_os = "linux")]
fn probe(program: &str, args: &[&str]) -> Option<String> {
    let dirs = [Path::new("/usr/bin"), Path::new("/bin")];
    let out = Command::new(system_tool("timeout", &dirs)?)
        .arg("2s")
        .arg(system_tool(program, &dirs)?)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(target_os = "linux")]
pub fn dark() -> bool {
    if let Some(reply) = probe(
        "gdbus",
        &[
            "call",
            "--session",
            "--timeout",
            "1",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.Read",
            "org.freedesktop.appearance",
            "color-scheme",
        ],
    ) {
        if reply.contains("uint32 1>") {
            return true;
        }
        if reply.contains("uint32 2>") {
            return false;
        }
    }
    std::env::var("GTK_THEME").is_ok_and(|s| s.to_ascii_lowercase().contains("dark"))
        || probe(
            "gsettings",
            &["get", "org.gnome.desktop.interface", "color-scheme"],
        )
        .is_some_and(|s| s.contains("prefer-dark"))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn dark() -> bool {
    true
}

pub fn center_window(_window: &slint::Window, _logical_w: f32, _logical_h: f32) {}

pub fn drag_window(window: &slint::Window) {
    use slint::winit_030::WinitWindowAccessor;
    window.with_winit_window(|w| {
        let _ = w.drag_window();
    });
}

/// The launcher entry for an install at `dir`, and every entry an official
/// setup may have left there. Each is compared whole, never parsed, so an entry
/// with any other content is the user's.
#[cfg(target_os = "linux")]
struct LauncherEntries {
    current: String,
    /// Written by an earlier release: replaced.
    outdated: Vec<String>,
    /// Written by Maktab Setup, which also lists file types: left in place.
    equivalent: Vec<String>,
}

#[cfg(target_os = "linux")]
fn launcher_entries(
    paths: &AppPaths,
    dir: &Path,
    logical: &Path,
) -> Result<LauncherEntries, String> {
    let app = &paths.app_name;
    let bareed = paths.stem == "bareed";
    let categories = if bareed { "Network;Email;" } else { "Office;" };
    let render = |dir: &Path, exec: &str| -> Result<String, String> {
        let path = dir.to_str().ok_or("Invalid installation path")?;
        if path.contains(['\n', '\r', '"', '\x60', '$', '\\', '%']) {
            return Err("Unsupported desktop entry path".into());
        }
        Ok(format!(
            "[Desktop Entry]\nName={app}\nType=Application\nExec={exec}\nIcon={path}/logo.png\nCategories={categories}\nTerminal=false\n"
        ))
    };
    // Bareed 0.6.35 and later, and this Kit.
    let recovering = |dir: &Path| {
        render(
            dir,
            &format!("\"{}\" --launch", paths.recover_launcher(dir).display()),
        )
    };
    // Older setups wrote the home folder as configured, others its real path.
    let current = recovering(logical)?;
    let mut outdated = vec![recovering(dir)?];
    let mut equivalent = Vec::new();
    if bareed {
        for dir in [dir, logical] {
            let exe = paths.executable(dir);
            // Bareed 0.6.0 to 0.6.34 started the program directly.
            outdated.push(render(dir, &format!("\"{}\"", exe.display()))?);
            equivalent.push(format!(
                "[Desktop Entry]\nType=Application\nName=Bareed\nName[ar]=بريد\nExec=\"{}\"\nIcon=dev.hamzalabs.bareed\nTerminal=false\nCategories=Office;\nMimeType=message/rfc822;\n",
                exe.display()
            ));
        }
    }
    Ok(LauncherEntries {
        current,
        outdated,
        equivalent,
    })
}

/// Puts the stable launcher in place. The previous one is a second name for
/// an earlier release's program: retire it when a release digest or the
/// manifest of a retained backup proves that. Returns the path of a kept file.
#[cfg(target_os = "linux")]
fn publish_recover_launcher(paths: &AppPaths, dir: &Path) -> Result<Option<PathBuf>, String> {
    let base = dir.parent().ok_or("Missing install parent directory")?;
    let exe = paths.executable(dir);
    let recover = paths.recover_launcher(dir);
    let mut kept = None;
    if std::fs::symlink_metadata(&recover).is_ok() {
        let digest = plain(&recover, false)
            .then(|| owned_tree::sha256_regular_file(&recover).ok())
            .flatten();
        if digest.is_some() && digest == owned_tree::sha256_regular_file(&exe).ok() {
            return Ok(None);
        }
        let relative = paths.executable(Path::new(""));
        let relative = relative.to_str().ok_or("Invalid installation path")?;
        let owned = digest.filter(|digest| {
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            (paths.stem == "bareed" && BAREED_RELEASED_PROGRAM_HASHES.contains(&("bareed", &hex)))
                || paths
                    .pending_backups(dir)
                    .iter()
                    .any(|old| owned_tree::manifest_expected_digest(old, relative) == Some(*digest))
        });
        if owned.is_none_or(|digest| fs_ops::remove_verified(&recover, digest).is_err()) {
            let aside = owned_tree::collision_free_path(&recover);
            fs_ops::rename(&recover, &aside).map_err(|e| e.to_string())?;
            kept = Some(aside);
        }
    }
    let scratch = tempfile::tempdir_in(base).map_err(|e| e.to_string())?;
    let launcher = scratch.path().join("launcher");
    if std::fs::hard_link(&exe, &launcher).is_err() {
        std::fs::copy(&exe, &launcher).map_err(|e| e.to_string())?;
    }
    fs_ops::rename(&launcher, &recover).map_err(|e| e.to_string())?;
    Ok(kept)
}

/// Writes the menu entry. An entry an official setup wrote is replaced; any
/// other is the user's own, so it stays and the error names it.
#[cfg(target_os = "linux")]
fn publish_launcher_entry(entries: &LauncherEntries, desktop: &Path) -> Result<(), String> {
    use std::io::Write;
    let kept = || format!("Kept existing desktop entry {}", desktop.display());
    let folder = desktop.parent().ok_or("Missing applications folder")?;
    let is =
        |digest: [u8; 32], entry: &String| owned_tree::sha256_bytes(entry.as_bytes()) == digest;
    let old = if std::fs::symlink_metadata(desktop).is_ok() {
        if !plain(desktop, false) {
            return Err(kept());
        }
        let digest = owned_tree::sha256_regular_file(desktop).map_err(|e| e.to_string())?;
        if is(digest, &entries.current) || entries.equivalent.iter().any(|e| is(digest, e)) {
            return Ok(());
        }
        if !entries.outdated.iter().any(|e| is(digest, e)) {
            return Err(kept());
        }
        Some(digest)
    } else {
        None
    };
    fs_ops::pin_parents(desktop).map_err(|_| {
        format!(
            "Unable to add the menu entry: {} is a link",
            folder.display()
        )
    })?;
    let mut file = tempfile::NamedTempFile::new_in(folder).map_err(|e| e.to_string())?;
    file.write_all(entries.current.as_bytes())
        .map_err(|e| e.to_string())?;
    if let Some(digest) = old {
        // Fails if the entry changed since it was read.
        fs_ops::remove_verified(desktop, digest).map_err(|_| kept())?;
    }
    file.persist_noclobber(desktop).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn register_linux_desktop(
    paths: &AppPaths,
    dir: &Path,
    desktop_id: &str,
) -> Result<(), String> {
    let folder = AppPaths::base("XDG_DATA_HOME")
        .or_else(|_| AppPaths::base("HOME").map(|h| h.join(".local/share")))
        .map_err(|e| e.to_string())?;
    let folder = fs_ops::resolve_user_path(&folder).join("applications");
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    // Keep the entry valid when a linked home folder moves.
    let logical = paths
        .logical_destination()
        .ok()
        .filter(|logical| fs_ops::resolve_user_path(logical) == dir)
        .unwrap_or_else(|| dir.to_path_buf());
    let entries = launcher_entries(paths, dir, &logical)?;
    let kept = publish_recover_launcher(paths, dir)?;
    let entry = publish_launcher_entry(&entries, &folder.join(format!("{desktop_id}.desktop")));
    let mut notes: Vec<String> = kept
        .map(|path| format!("Kept: {}.", path.display()))
        .into_iter()
        .collect();
    notes.extend(entry.err());
    if notes.is_empty() {
        Ok(())
    } else {
        Err(notes.join("\n"))
    }
}

pub fn wait_for(_pid: u32, _seconds: u32) {}

pub fn worker_copy(app: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{app}-uninstall-{}", std::process::id()))
}

pub fn spawn_detached(command: &mut Command) -> std::io::Result<()> {
    command.spawn().map(|_| ())
}

pub fn delete_self_later(exe: &Path) {
    if !maktab_kit::update::install_paths::plain(exe, false) {
        return;
    }
    let Some(parent) = exe.parent() else {
        return;
    };
    if let (Ok(parent), Ok(temp)) = (parent.canonicalize(), std::env::temp_dir().canonicalize())
        && parent == temp
    {
        use maktab_kit::update::{fs_ops, owned_tree};
        if std::env::current_exe().is_ok_and(|me| me == exe)
            && let Ok(digest) = owned_tree::sha256_regular_file(exe)
        {
            let _ = fs_ops::remove_verified(exe, digest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_dir_from_rejects_all_candidates_inside_managed_dir() {
        let temp = tempfile::tempdir().unwrap();
        let managed = temp.path().join("Programs");
        let docs = managed.join("Demo").join("Documents");
        let profile = managed.join("Demo").join("Profile");
        let redirected_temp = managed.join("Temp");
        let safe_outside = temp.path().join("OutsideDocs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::create_dir_all(&redirected_temp).unwrap();
        std::fs::create_dir_all(&safe_outside).unwrap();

        let all_bad = vec![docs, profile, redirected_temp, managed.clone()];
        assert_eq!(working_dir_from(&all_bad, &[managed.as_path()]), None);

        let mut with_safe = all_bad;
        with_safe.push(safe_outside.clone());
        assert_eq!(
            working_dir_from(&with_safe, &[managed.as_path()]),
            Some(safe_outside)
        );
    }

    #[test]
    fn safe_launch_working_dir_checks_inherited_cwd_when_candidates_unsafe() {
        let temp = tempfile::tempdir().unwrap();
        let managed = temp.path().join("Programs");
        let app_dir = managed.join("Demo");
        let safe_outside = temp.path().join("OutsideCwd");
        let explicit_safe = temp.path().join("ExplicitDocs");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::create_dir_all(&safe_outside).unwrap();
        std::fs::create_dir_all(&explicit_safe).unwrap();

        let bad_candidates = vec![app_dir.clone(), managed.clone()];

        // All explicit candidates unsafe AND inherited CWD inside managed dir -> Err.
        assert!(
            safe_launch_working_dir_from(
                &bad_candidates,
                &[managed.as_path()],
                Some(app_dir.as_path())
            )
            .is_err()
        );
        // Inherited CWD unavailable (None) -> Err.
        assert!(safe_launch_working_dir_from(&bad_candidates, &[managed.as_path()], None).is_err());

        // Explicit candidates unsafe BUT inherited CWD safely outside -> Ok(None) (inherit).
        assert_eq!(
            safe_launch_working_dir_from(
                &bad_candidates,
                &[managed.as_path()],
                Some(safe_outside.as_path())
            ),
            Ok(None)
        );

        // Explicit safe candidate present -> Ok(Some(explicit_safe)).
        let mut with_safe = bad_candidates;
        with_safe.push(explicit_safe.clone());
        assert_eq!(
            safe_launch_working_dir_from(&with_safe, &[managed.as_path()], Some(app_dir.as_path())),
            Ok(Some(explicit_safe))
        );

        let live = safe_launch_working_dir(&app_dir).expect("live system has a safe launch cwd");
        if let Some(dir) = live {
            assert!(!crate::install::path_is_inside_dir(&dir, &app_dir));
        }
    }

    #[cfg(target_os = "linux")]
    fn linux_install(version: &str) -> (tempfile::TempDir, AppPaths, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let paths = AppPaths::bareed();
        let dir = temp.path().join("Bareed/current");
        let applications = temp.path().join("applications");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&applications).unwrap();
        std::fs::write(paths.executable(&dir), version).unwrap();
        (
            temp,
            paths,
            dir,
            applications.join("dev.hamzalabs.bareed.desktop"),
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn released_launcher_entries_are_replaced_silently_and_custom_ones_reported() {
        let (temp, paths, dir, desktop) = linux_install("new");
        let base = dir.parent().unwrap().display().to_string();
        let shown = dir.display();
        let logical = temp.path().join("linked/Bareed/current");
        let entries = launcher_entries(&paths, &dir, &dir).unwrap();
        // Spelled out as the released setups wrote them, not rendered here.
        let first = format!(
            "[Desktop Entry]\nName=Bareed\nType=Application\nExec=\"{shown}/Bareed\"\nIcon={shown}/logo.png\nCategories=Network;Email;\nTerminal=false\n"
        );
        let later = format!(
            "[Desktop Entry]\nName=Bareed\nType=Application\nExec=\"{base}/.bareed-recover\" --launch\nIcon={shown}/logo.png\nCategories=Network;Email;\nTerminal=false\n"
        );
        assert_eq!(entries.current, later);
        for old in [None, Some(&first), Some(&later)] {
            let _ = std::fs::remove_file(&desktop);
            if let Some(old) = old {
                std::fs::write(&desktop, old).unwrap();
            }
            publish_launcher_entry(&entries, &desktop).unwrap();
            assert_eq!(std::fs::read_to_string(&desktop).unwrap(), later);
        }
        // A home folder that is a link: both spellings are ours.
        let linked = launcher_entries(&paths, &dir, &logical).unwrap();
        publish_launcher_entry(&linked, &desktop).unwrap();
        let text = std::fs::read_to_string(&desktop).unwrap();
        assert!(text.contains("linked/Bareed/.bareed-recover"), "{text}");
        // Maktab Setup's entry also lists file types. It stays as it is.
        let suite = &entries.equivalent[0];
        std::fs::write(&desktop, suite).unwrap();
        publish_launcher_entry(&entries, &desktop).unwrap();
        assert_eq!(&std::fs::read_to_string(&desktop).unwrap(), suite);
        // One changed character makes any of them the user's.
        for custom in [
            first.replace("Name=Bareed", "Name=Mail"),
            format!("{later}NoDisplay=true\n"),
            String::new(),
        ] {
            std::fs::write(&desktop, &custom).unwrap();
            let note = publish_launcher_entry(&entries, &desktop).unwrap_err();
            assert!(note.starts_with("Kept existing desktop entry "), "{note}");
            assert_eq!(std::fs::read_to_string(&desktop).unwrap(), custom);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linked_launcher_entries_and_folders_are_never_followed() {
        use std::os::unix::fs::symlink;
        let (temp, paths, dir, desktop) = linux_install("new");
        let entries = launcher_entries(&paths, &dir, &dir).unwrap();
        let outside = temp.path().join("outside");
        std::fs::write(&outside, &entries.outdated[1]).unwrap();
        symlink(&outside, &desktop).unwrap();
        assert!(publish_launcher_entry(&entries, &desktop).is_err());
        assert!(desktop.is_symlink());
        let folder = temp.path().join("linked-folder");
        symlink(desktop.parent().unwrap(), &folder).unwrap();
        std::fs::remove_file(&desktop).unwrap();
        std::fs::write(&desktop, &entries.outdated[1]).unwrap();
        assert!(
            publish_launcher_entry(&entries, &folder.join(desktop.file_name().unwrap())).is_err()
        );
        for file in [&outside, &desktop] {
            assert_eq!(std::fs::read_to_string(file).unwrap(), entries.outdated[1]);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stable_launcher_is_retired_only_with_proof() {
        let (_temp, paths, dir, _) = linux_install("one");
        let recover = paths.recover_launcher(&dir);
        let aside = owned_tree::collision_free_path(&recover);
        assert_eq!(publish_recover_launcher(&paths, &dir).unwrap(), None);
        assert_eq!(publish_recover_launcher(&paths, &dir).unwrap(), None);
        // The next release: the retained backup's manifest proves the old one.
        owned_tree::write_manifest(&dir, 1 << 20).unwrap();
        std::fs::rename(&dir, paths.previous(&dir)).unwrap();
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(paths.executable(&dir), "two").unwrap();
        assert_eq!(publish_recover_launcher(&paths, &dir).unwrap(), None);
        assert_eq!(std::fs::read(&recover).unwrap(), b"two");
        assert!(!aside.exists());
        // No proof: kept beside the new one and reported.
        std::fs::remove_file(&recover).unwrap();
        std::fs::write(&recover, "mine").unwrap();
        assert_eq!(
            publish_recover_launcher(&paths, &dir).unwrap().as_ref(),
            Some(&aside)
        );
        assert_eq!(std::fs::read(&aside).unwrap(), b"mine");
        assert_eq!(std::fs::read(&recover).unwrap(), b"two");
    }
}
