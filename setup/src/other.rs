// SPDX-License-Identifier: MPL-2.0
//! Setup is for Windows. On other systems this stands in for `windows.rs`
//! so the crate builds and its tests run everywhere; macOS and Linux
//! releases ship archives instead.
use std::{
    path::{Path, PathBuf},
    process::Command,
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

#[cfg(target_os = "linux")]
pub fn register_linux_desktop(
    paths: &maktab_kit::update::install_paths::AppPaths,
    dir: &Path,
    desktop_id: &str,
) -> Result<(), String> {
    let folder = maktab_kit::update::install_paths::AppPaths::base("XDG_DATA_HOME")
        .or_else(|_| {
            maktab_kit::update::install_paths::AppPaths::base("HOME")
                .map(|h| h.join(".local/share"))
        })
        .map_err(|e| e.to_string())?
        .join("applications");
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let path = dir.to_str().ok_or("Invalid installation path")?;
    if path.contains(['\n', '\r', '"', '\x60', '$', '\\', '%']) {
        return Err("Unsupported desktop entry path".into());
    }
    let base = dir.parent().ok_or("Missing install parent directory")?;
    let scratch = tempfile::tempdir_in(base).map_err(|e| e.to_string())?;
    let launcher = scratch.path().join("launcher");
    let exe = paths.executable(dir);
    if std::fs::hard_link(&exe, &launcher).is_err() {
        std::fs::copy(&exe, &launcher).map_err(|e| e.to_string())?;
    }
    use maktab_kit::update::{fs_ops, owned_tree};
    let recover = paths.recover_launcher(dir);
    if std::fs::symlink_metadata(&recover).is_ok() {
        fs_ops::rename(&recover, &owned_tree::collision_free_path(&recover))
            .map_err(|e| e.to_string())?;
    }
    fs_ops::rename(&launcher, &recover).map_err(|e| e.to_string())?;
    let recover_str = recover.to_str().ok_or("Invalid installation path")?;
    let categories = if paths.stem == "bareed" {
        "Network;Email;"
    } else {
        "Office;"
    };
    let file = tempfile::NamedTempFile::new_in(&folder).map_err(|e| e.to_string())?;
    std::fs::write(
        file.path(),
        format!(
            "[Desktop Entry]\nName={}\nType=Application\nExec=\"{recover_str}\" --launch\nIcon={path}/logo.png\nCategories={categories}\nTerminal=false\n",
            paths.app_name
        ),
    )
    .map_err(|e| e.to_string())?;
    let desktop = folder.join(format!("{desktop_id}.desktop"));
    if std::fs::symlink_metadata(&desktop).is_ok() {
        if maktab_kit::update::install_paths::plain(&desktop, false)
            && owned_tree::sha256_regular_file(&desktop).ok()
                == Some(owned_tree::sha256_regular_file(file.path()).map_err(|e| e.to_string())?)
        {
            return Ok(());
        }
        return Err(format!("Kept existing desktop entry {}", desktop.display()));
    }
    file.persist_noclobber(desktop).map_err(|e| e.to_string())?;
    Ok(())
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
}
