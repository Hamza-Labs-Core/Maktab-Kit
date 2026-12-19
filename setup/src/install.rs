// SPDX-License-Identifier: MPL-2.0
//! Putting the app's folder in place and taking it away, under
//! `<base>\<App>` (on Windows `%LOCALAPPDATA%\Programs\<App>`). Only files:
//! the Start menu shortcut and the Installed apps entry are in `platform`.
//!
//! An install unpacks into a fresh `.<App>-new-*` folder beside the target,
//! then swaps it in with two renames, so a failure never leaves half an app
//! behind: the previous version stays (or comes back) until the new one is
//! complete. Leftover `.<App>-new-*` and `.<App>-old-*` folders from an
//! interrupted run are removed the next time.
use flate2::read::GzDecoder;
use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

/// Why an install or removal stopped.
#[derive(Debug)]
pub enum Error {
    /// The app is running from the install folder.
    AppOpen,
    /// Anything else, in the system's words.
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::AppOpen => f.write_str("The app is open. Close it, then try again."),
            Error::Other(message) => f.write_str(message),
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Other(e.to_string())
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Error::Other(message)
    }
}

/// Where one app lives: `<base>\<app>\<app>.exe`.
#[derive(Clone, Debug)]
pub struct Layout {
    pub base: PathBuf,
    pub app: String,
}

impl Layout {
    pub fn dir(&self) -> PathBuf {
        self.base.join(&self.app)
    }

    pub fn exe(&self) -> PathBuf {
        self.dir().join(format!("{}.exe", self.app))
    }

    pub fn icon(&self) -> PathBuf {
        self.dir().join(format!("{}.ico", self.app))
    }

    pub fn uninstaller(&self) -> PathBuf {
        self.dir().join("uninstall.exe")
    }

    pub fn installed(&self) -> bool {
        self.exe().is_file()
    }

    fn scratch(&self, kind: &str) -> String {
        format!(".{}-{kind}-", self.app)
    }

    /// Remove what an interrupted install or removal left beside the app.
    fn tidy(&self) {
        let Ok(entries) = fs::read_dir(&self.base) else {
            return;
        };
        let prefixes = [self.scratch("new"), self.scratch("old")];
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Real folders only: never follow a link or junction out of here.
            let plain = entry.file_type().is_ok_and(|t| t.is_dir());
            if plain && prefixes.iter().any(|p| name.starts_with(p.as_str())) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    /// Rename the install folder out of the way, waiting a little for
    /// Windows (or a virus scan) to let go of it.
    fn set_aside(&self) -> Result<PathBuf, Error> {
        let aside = tempfile::Builder::new()
            .prefix(&self.scratch("old"))
            .tempdir_in(&self.base)?
            .keep();
        fs::remove_dir(&aside)?;
        settle(|| fs::rename(self.dir(), &aside))?;
        Ok(aside)
    }
}

/// Whether the app's executable is running: Windows refuses to open a
/// running program for writing.
pub fn running(exe: &Path) -> bool {
    match fs::OpenOptions::new().write(true).open(exe) {
        Ok(_) => false,
        Err(e) => cfg!(windows) && busy(&e),
    }
}

fn busy(e: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// Retry a step that fails while a file is still in use, for up to 5 s.
fn settle(mut step: impl FnMut() -> io::Result<()>) -> Result<(), Error> {
    for tries in 0.. {
        match step() {
            Err(e) if busy(&e) && tries < 20 => thread::sleep(Duration::from_millis(250)),
            Err(e) if busy(&e) => return Err(Error::AppOpen),
            other => return other.map_err(Error::from),
        }
    }
    unreachable!()
}

fn wait_closed(exe: &Path) -> Result<(), Error> {
    for _ in 0..12 {
        if !running(exe) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(Error::AppOpen)
}

/// Refuse a folder at the app's place that does not hold the app, so that
/// install and remove never move or delete someone else's files.
fn check_holds_app(layout: &Layout, action: &str) -> Result<(), Error> {
    let dir = layout.dir();
    if !fs::symlink_metadata(&dir)?.is_dir()
        || !(layout.exe().is_file() || layout.uninstaller().is_file())
    {
        return Err(format!(
            "{} does not hold {}; nothing was {action}.",
            dir.display(),
            layout.app
        )
        .into());
    }
    Ok(())
}

/// Install or update: unpack `payload` (a .tgz of the app folder, with
/// `<App>.exe` at its root) and swap it in.
pub fn install(layout: &Layout, payload: &[u8]) -> Result<(), Error> {
    fs::create_dir_all(&layout.base)?;
    if layout.dir().exists() {
        check_holds_app(layout, "installed")?;
    }
    layout.tidy();
    let stage = tempfile::Builder::new()
        .prefix(&layout.scratch("new"))
        .tempdir_in(&layout.base)?;
    tar::Archive::new(GzDecoder::new(payload))
        .unpack(stage.path())
        .map_err(|e| format!("Unable to unpack the app: {e}"))?;
    let exe = format!("{}.exe", layout.app);
    if !stage.path().join(&exe).is_file() {
        return Err(format!("This setup has no {exe}.").into());
    }
    let aside = if layout.dir().exists() {
        wait_closed(&layout.exe())?;
        Some(layout.set_aside()?)
    } else {
        None
    };
    let stage = stage.keep();
    if let Err(e) = fs::rename(&stage, layout.dir()) {
        // Put the previous version back.
        if let Some(aside) = &aside {
            let _ = fs::rename(aside, layout.dir());
        }
        let _ = fs::remove_dir_all(&stage);
        return Err(e.into());
    }
    if let Some(aside) = aside {
        let _ = fs::remove_dir_all(aside);
    }
    Ok(())
}

/// Remove the app's folder. Only a folder that holds the app is removed.
pub fn remove(layout: &Layout) -> Result<(), Error> {
    let dir = layout.dir();
    if !dir.exists() {
        return Ok(());
    }
    check_holds_app(layout, "removed")?;
    wait_closed(&layout.exe())?;
    let aside = layout.set_aside()?;
    fs::remove_dir_all(&aside).map_err(|e| format!("Unable to remove {}: {e}", aside.display()))?;
    Ok(())
}

/// The size of the installed folder in KiB, for Installed apps.
pub fn size_kib(dir: &Path) -> u64 {
    fn walk(dir: &Path) -> u64 {
        let Ok(entries) = fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .map(|e| match e.file_type() {
                Ok(t) if t.is_dir() => walk(&e.path()),
                Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
                _ => 0,
            })
            .sum()
    }
    walk(dir).div_ceil(1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    fn payload(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (name, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, *data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn layout(base: &Path) -> Layout {
        Layout {
            base: base.join("Programs"),
            app: "Demo".into(),
        }
    }

    #[test]
    fn installs_updates_and_removes() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"one"),
                ("uninstall.exe", b"u"),
                ("old.txt", b"x"),
            ]),
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert!(layout.installed());

        // An update replaces the whole folder: files the new version lacks go.
        install(
            &layout,
            &payload(&[("./Demo.exe", b"two"), ("./uninstall.exe", b"u")]),
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"two");
        assert!(!layout.dir().join("old.txt").exists());
        // Nothing left beside it.
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 1);

        remove(&layout).unwrap();
        assert!(!layout.dir().exists());
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 0);
        // Removing again is fine.
        remove(&layout).unwrap();
    }

    #[test]
    fn a_payload_without_the_app_changes_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let error = install(&layout, &payload(&[("Other.exe", b"x")])).unwrap_err();
        assert!(error.to_string().contains("Demo.exe"), "{error}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 1);
    }

    #[test]
    fn leftovers_of_an_interrupted_run_are_tidied() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        fs::create_dir_all(layout.base.join(".Demo-new-abc123/sub")).unwrap();
        fs::create_dir_all(layout.base.join(".Demo-old-def456")).unwrap();
        fs::create_dir_all(layout.base.join("Other")).unwrap();
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let mut names: Vec<_> = fs::read_dir(&layout.base)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["Demo", "Other"]);
    }

    #[test]
    fn refuses_to_remove_a_folder_that_is_not_the_app() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        fs::create_dir_all(layout.dir()).unwrap();
        fs::write(layout.dir().join("notes.txt"), b"mine").unwrap();
        assert!(remove(&layout).is_err());
        assert!(layout.dir().join("notes.txt").exists());
    }

    #[test]
    fn refuses_to_install_over_a_folder_that_is_not_the_app() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        fs::create_dir_all(layout.dir()).unwrap();
        fs::write(layout.dir().join("notes.txt"), b"mine").unwrap();
        let error = install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap_err();
        assert!(error.to_string().contains("does not hold Demo"), "{error}");
        assert!(layout.dir().join("notes.txt").exists());
        assert!(!layout.exe().exists());
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 1);
    }

    #[test]
    fn an_unreadable_payload_fails_cleanly() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        assert!(install(&layout, b"not a tgz").is_err());
        assert!(!layout.dir().exists());
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 0);
    }

    #[test]
    fn size_counts_every_file() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("a")).unwrap();
        fs::write(temp.path().join("a/b"), vec![0; 1500]).unwrap();
        fs::write(temp.path().join("c"), vec![0; 600]).unwrap();
        assert_eq!(size_kib(temp.path()), 3);
    }
}
