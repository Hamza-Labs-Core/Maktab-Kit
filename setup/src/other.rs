// SPDX-License-Identifier: MPL-2.0
//! The setup window's side of macOS and Linux: the system's language and
//! theme, and moving the window. Installing is in `maktab-install`.
pub use maktab_install::platform::*;
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
use std::process::Command;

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
