// SPDX-License-Identifier: MPL-2.0
//! What the system says about language and theme, for users who never chose.

/// Apps use the dark theme.
pub fn dark() -> bool {
    imp::dark()
}

/// The user's language is Arabic. As POSIX has it, the first of `LC_ALL`,
/// `LC_MESSAGES` and `LANG` that is set decides; without one, the system's
/// own setting (Windows, macOS).
pub fn arabic() -> bool {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].map(|name| std::env::var(name).ok());
    match locale.into_iter().flatten().find(|v| !v.is_empty()) {
        // macOS starts apps from the Finder without these, and terminals
        // there set a neutral one; its own list says more.
        Some(tag) if !cfg!(target_os = "macos") => is_arabic(&tag),
        _ => imp::arabic(),
    }
}

/// `ar`, `ar-SA`, `ar_EG.UTF-8`; not `arn`.
fn is_arabic(tag: &str) -> bool {
    tag.split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .is_some_and(|code| code.eq_ignore_ascii_case("ar"))
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows_sys::w;

    pub fn dark() -> bool {
        let mut light = 1u32;
        let mut size = 4u32;
        // SAFETY: both names end in a zero, and the value is at most `size`
        // bytes of a u32.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
                w!("AppsUseLightTheme"),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&raw mut light).cast(),
                &raw mut size,
            )
        };
        status == 0 && light == 0
    }

    pub fn arabic() -> bool {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        // The primary language is the low ten bits. Arabic is 1.
        // SAFETY: takes nothing and only reads a setting.
        unsafe { GetUserDefaultUILanguage() & 0x3ff == 1 }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    fn read(key: &str) -> Option<String> {
        let out = std::process::Command::new("/usr/bin/defaults")
            .args(["read", "-g", key])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub fn dark() -> bool {
        read("AppleInterfaceStyle").is_some_and(|style| style.trim() == "Dark")
    }

    pub fn arabic() -> bool {
        // The languages in the user's order: `(\n    "ar-SA",\n    en\n)`.
        read("AppleLanguages").is_some_and(|list| {
            list.split(|c: char| c.is_whitespace() || "()\",".contains(c))
                .find(|tag| !tag.is_empty())
                .is_some_and(super::is_arabic)
        })
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// What a system tool prints. A desktop that does not answer costs the
    /// start of the app a second at most.
    fn ask(program: &str, args: &[&str]) -> Option<String> {
        let path = ["/usr/bin", "/bin"]
            .iter()
            .map(|dir| std::path::Path::new(dir).join(program))
            .find(|path| path.is_file())?;
        let mut child = Command::new(path)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let mut text = String::new();
                    child.stdout.take()?.read_to_string(&mut text).ok()?;
                    return status.success().then_some(text);
                }
                Ok(None) if start.elapsed() < Duration::from_secs(1) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
    }

    pub fn dark() -> bool {
        let portal = ask(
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
        )
        .unwrap_or_default();
        if portal.contains("uint32 1>") {
            return true;
        }
        if portal.contains("uint32 2>") {
            return false;
        }
        std::env::var("GTK_THEME").is_ok_and(|s| s.to_ascii_lowercase().contains("dark"))
            || ask(
                "gsettings",
                &["get", "org.gnome.desktop.interface", "color-scheme"],
            )
            .is_some_and(|s| s.contains("prefer-dark"))
    }

    pub fn arabic() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn asking_the_system_never_fails() {
        let _ = (super::dark(), super::arabic());
    }

    #[test]
    fn only_arabic_tags_are_arabic() {
        for tag in ["ar", "AR", "ar-SA", "ar_EG.UTF-8", "ar.UTF-8"] {
            assert!(super::is_arabic(tag), "{tag}");
        }
        for tag in ["", "C", "POSIX", "en_US.UTF-8", "arn", "arn_CL", "fa"] {
            assert!(!super::is_arabic(tag), "{tag}");
        }
    }
}
