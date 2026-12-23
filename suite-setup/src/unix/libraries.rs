// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::source::RunQuietError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Missing {
    pub package: String,
    pub command: String,
}

impl Missing {
    fn for_library(soname: &str, os: &str) -> Self {
        let (deb, rpm, arch) = match soname {
            "libwebkit2gtk-4.1.so.0" | "libjavascriptcoregtk-4.1.so.0" => {
                ("libwebkit2gtk-4.1-0", "webkit2gtk4.1", "webkit2gtk-4.1")
            }
            "libgtk-3.so.0" | "libgdk-3.so.0" => ("libgtk-3-0", "gtk3", "gtk3"),
            "libdbus-1.so.3" => ("libdbus-1-3", "dbus-libs", "dbus"),
            "libfontconfig.so.1" => ("libfontconfig1", "fontconfig", "fontconfig"),
            "libxkbcommon.so.0" => ("libxkbcommon0", "libxkbcommon", "libxkbcommon"),
            "libxkbcommon-x11.so.0" => {
                ("libxkbcommon-x11-0", "libxkbcommon-x11", "libxkbcommon-x11")
            }
            _ => {
                return Self {
                    package: soname.into(),
                    command: String::new(),
                };
            }
        };
        let (manager, name) = if os.contains("arch") {
            ("sudo pacman -S", arch)
        } else if os.contains("fedora") || os.contains("rhel") {
            ("sudo dnf install", rpm)
        } else if os.contains("ubuntu") || os.contains("debian") {
            ("sudo apt install", deb)
        } else {
            return Self {
                package: format!("Debian/Ubuntu {deb}, Fedora {rpm}, Arch {arch}"),
                command: String::new(),
            };
        };
        Self {
            package: name.into(),
            command: format!("{manager} {name}"),
        }
    }
}

// Only inspect binaries from the authenticated, unpacked release in private staging.
pub fn check(exe: &Path) -> Result<(), RunQuietError> {
    let output = Command::new("/usr/bin/ldd")
        .env("LC_ALL", "C")
        .arg(exe)
        .output()?;
    let report = String::from_utf8_lossy(&output.stdout);
    if let Some(lib) = report
        .lines()
        .find_map(|line| line.trim().strip_suffix(" => not found"))
    {
        let os = fs::read_to_string("/etc/os-release").unwrap_or_default();
        let ids = os
            .lines()
            .filter(|s| s.starts_with("ID=") || s.starts_with("ID_LIKE="))
            .collect::<Vec<_>>()
            .join(" ");
        return Err(RunQuietError::MissingLibrary(Missing::for_library(
            lib, &ids,
        )));
    }
    if !output.status.success() {
        return Err(
            UpdateError::LaunchFailed("Could not check the app’s system libraries".into()).into(),
        );
    }
    Ok(())
}

#[test]
fn webkit_packages() {
    for (id, command) in [
        ("ubuntu", "sudo apt install libwebkit2gtk-4.1-0"),
        ("debian", "sudo apt install libwebkit2gtk-4.1-0"),
        ("fedora", "sudo dnf install webkit2gtk4.1"),
        ("arch", "sudo pacman -S webkit2gtk-4.1"),
    ] {
        assert_eq!(
            Missing::for_library("libwebkit2gtk-4.1.so.0", id).command,
            command
        );
    }
}
