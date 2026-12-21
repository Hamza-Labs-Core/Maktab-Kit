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

const MAX_SCAN_DEPTH: usize = 16;
const MAX_SCAN_ENTRIES: usize = 8192;

const USER_DOCUMENT_EXTENSIONS: &[&str] = &[
    "docx", "doc", "docm", "dotx", "rtf", "odt", "txt", "md", "html", "htm", "xlsx", "xls", "xlsm",
    "xlsb", "csv", "tsv", "ods", "pptx", "ppt", "pptm", "odp", "vsdx", "vsd", "svg", "drawio",
    "pdf", "eml", "msg",
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum InstallDirSafety {
    Clean,
    ContainsUserFiles(Vec<PathBuf>),
    Incomplete(String),
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn has_user_document_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    USER_DOCUMENT_EXTENSIONS
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

fn scan_install_dir_safety(dir: &Path) -> InstallDirSafety {
    scan_install_dir_safety_with_limits(dir, MAX_SCAN_DEPTH, MAX_SCAN_ENTRIES)
}

fn scan_install_dir_safety_with_limits(
    dir: &Path,
    max_depth: usize,
    max_entries: usize,
) -> InstallDirSafety {
    let root_meta = match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return InstallDirSafety::Clean,
        Err(e) => {
            return InstallDirSafety::Incomplete(format!("cannot inspect {}: {e}", dir.display()));
        }
        Ok(meta) => meta,
    };
    if is_symlink_or_reparse(&root_meta) {
        return InstallDirSafety::Incomplete(format!(
            "symlink found in install directory: {}",
            dir.display()
        ));
    }
    if !root_meta.is_dir() {
        return InstallDirSafety::Incomplete(format!(
            "install path is not a directory: {}",
            dir.display()
        ));
    }

    let mut stack: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];
    let mut visited_entries: usize = 0;
    let mut user_files: Vec<PathBuf> = Vec::new();

    while let Some((current, depth)) = stack.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(e) => {
                return InstallDirSafety::Incomplete(format!(
                    "cannot read directory {}: {e}",
                    current.display()
                ));
            }
        };
        for entry_res in entries {
            let entry = match entry_res {
                Ok(entry) => entry,
                Err(e) => {
                    return InstallDirSafety::Incomplete(format!(
                        "error reading entry in {}: {e}",
                        current.display()
                    ));
                }
            };
            visited_entries += 1;
            if visited_entries > max_entries {
                return InstallDirSafety::Incomplete(format!(
                    "install directory exceeds maximum entry limit ({max_entries}): {}",
                    dir.display()
                ));
            }
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) => {
                    return InstallDirSafety::Incomplete(format!(
                        "cannot inspect {}: {e}",
                        path.display()
                    ));
                }
            };
            if is_symlink_or_reparse(&meta) {
                return InstallDirSafety::Incomplete(format!(
                    "symlink found in install directory: {}",
                    path.display()
                ));
            }
            if meta.is_dir() {
                let next_depth = depth + 1;
                if next_depth > max_depth {
                    return InstallDirSafety::Incomplete(format!(
                        "install directory exceeds maximum scan depth ({max_depth}): {}",
                        path.display()
                    ));
                }
                stack.push((path, next_depth));
            } else if meta.is_file() {
                if has_user_document_extension(&path) {
                    user_files.push(path);
                }
            } else {
                return InstallDirSafety::Incomplete(format!(
                    "unexpected non-regular entry in install directory: {}",
                    path.display()
                ));
            }
        }
    }

    if user_files.is_empty() {
        InstallDirSafety::Clean
    } else {
        user_files.sort();
        InstallDirSafety::ContainsUserFiles(user_files)
    }
}

fn describe_unsafety(safety: &InstallDirSafety) -> String {
    match safety {
        InstallDirSafety::Clean => "clean".to_owned(),
        InstallDirSafety::ContainsUserFiles(files) => {
            if let Some(first) = files.first() {
                if files.len() == 1 {
                    format!("contains user document file {}", first.display())
                } else {
                    format!(
                        "contains {} user document files (including {})",
                        files.len(),
                        first.display()
                    )
                }
            } else {
                "contains user document files".to_owned()
            }
        }
        InstallDirSafety::Incomplete(reason) => reason.clone(),
    }
}

fn dir_entry_exists(path: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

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
        let new_prefix = self.scratch("new");
        let old_prefix = self.scratch("old");
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let path = entry.path();
            // Real folders only: never follow a link or junction out of here.
            let plain =
                fs::symlink_metadata(&path).is_ok_and(|m| !is_symlink_or_reparse(&m) && m.is_dir());
            if !plain {
                continue;
            }
            let safe_to_remove = name.starts_with(new_prefix.as_str())
                || (name.starts_with(old_prefix.as_str())
                    && scan_install_dir_safety(&path) == InstallDirSafety::Clean);
            if safe_to_remove {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }

    /// Rename the install folder out of the way, waiting a little for
    /// Windows (or a virus scan) to let go of it.
    fn set_aside(&self, ops: &impl Ops) -> Result<PathBuf, Error> {
        let aside = tempfile::Builder::new()
            .prefix(&self.scratch("old"))
            .tempdir_in(&self.base)?
            .keep();
        fs::remove_dir(&aside)?;
        settle(ops, || ops.rename(&self.dir(), &aside)).map_err(in_use)?;
        Ok(aside)
    }
}

/// The file system steps that Windows (or a virus scan) can hold up for a
/// moment. Tests put failures in here.
trait Ops {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove_all(&self, dir: &Path) -> io::Result<()> {
        fs::remove_dir_all(dir)
    }

    /// The wait between two tries.
    fn pause(&self) {
        thread::sleep(Duration::from_millis(250));
    }
}

/// The real file system.
struct Real;

impl Ops for Real {}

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

/// Retry a step that fails while a file is still in use, for up to 5 s
/// (20 pauses). The last error comes back.
fn settle(ops: &impl Ops, mut step: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mut tries = 0;
    loop {
        match step() {
            Err(e) if busy(&e) && tries < 20 => {
                tries += 1;
                ops.pause();
            }
            other => return other,
        }
    }
}

/// A step on the app's own folder that stays held: the app is most likely
/// open.
fn in_use(e: io::Error) -> Error {
    if busy(&e) { Error::AppOpen } else { e.into() }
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
    let meta = fs::symlink_metadata(&dir)?;
    if is_symlink_or_reparse(&meta)
        || !meta.is_dir()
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

/// The app's folder was found to hold the app, before the caller changed
/// it (the quiet uninstaller moves itself out of the folder it removes).
pub struct Checked(());

/// Check that the app's folder holds the app, ahead of `remove`.
pub fn check(layout: &Layout) -> Result<Checked, Error> {
    check_holds_app(layout, "removed").map(|()| Checked(()))
}

/// Install or update: unpack `payload` (a .tgz of the app folder, with
/// `<App>.exe` at its root) and swap it in.
pub fn install(layout: &Layout, payload: &[u8]) -> Result<(), Error> {
    install_with(layout, payload, &Real)
}

fn install_with(layout: &Layout, payload: &[u8], ops: &impl Ops) -> Result<(), Error> {
    fs::create_dir_all(&layout.base)?;
    if dir_entry_exists(&layout.dir())? {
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
    let dir = layout.dir();
    let aside = if dir_entry_exists(&dir)? {
        wait_closed(&layout.exe())?;
        Some(layout.set_aside(ops)?)
    } else {
        None
    };
    // Post-rename fail-closed scan: once `aside` is moved out of `dir`, no
    // concurrent writer targeting `dir` can race new files into `aside`.
    let aside_clean = if let Some(ref aside) = aside {
        match scan_install_dir_safety(aside) {
            InstallDirSafety::Clean => true,
            unsafe_state => {
                let reason = describe_unsafety(&unsafe_state);
                let mut message = format!(
                    "Refusing to replace {}: {reason}. Move your files out of the app folder, then try again.",
                    dir.display()
                );
                if let Err(back) = settle(ops, || ops.rename(aside, &dir)) {
                    message += &format!(
                        " The previous version could not be put back either ({back}); it is in {}.",
                        aside.display()
                    );
                }
                let stage = stage.keep();
                let _ = ops.remove_all(&stage);
                return Err(Error::Other(message));
            }
        }
    } else {
        false
    };
    let stage = stage.keep();
    // The new folder is setup's own: if it stays held, the app is not why.
    if let Err(e) = settle(ops, || ops.rename(&stage, &dir)) {
        let mut message = format!("Unable to put the new version in {}: {e}", dir.display());
        // Put the previous version back.
        if let Some(aside) = &aside
            && let Err(back) = settle(ops, || ops.rename(aside, &dir))
        {
            message += &format!(
                " The previous version could not be put back either ({back}); it is in {}.",
                aside.display()
            );
        }
        let _ = ops.remove_all(&stage);
        return Err(Error::Other(message));
    }
    // Whatever stays behind is tidied on the next run.
    if aside_clean && let Some(aside) = aside {
        let _ = settle(ops, || ops.remove_all(&aside));
    }
    Ok(())
}

/// Remove the app's folder. Only a folder that holds the app is removed:
/// `checked` says it was found to hold it before the caller changed it,
/// otherwise it is checked here.
pub fn remove(layout: &Layout, checked: Option<Checked>) -> Result<(), Error> {
    remove_with(layout, checked, &Real)
}

fn remove_with(layout: &Layout, checked: Option<Checked>, ops: &impl Ops) -> Result<(), Error> {
    let dir = layout.dir();
    layout.tidy();
    if !dir_entry_exists(&dir)? {
        return Ok(());
    }
    if checked.is_none() {
        check_holds_app(layout, "removed")?;
    }
    wait_closed(&layout.exe())?;
    let aside = layout.set_aside(ops)?;
    // Post-rename fail-closed scan: refuse deletion and restore the folder if
    // any user document, symlink, or unreadable entry is present.
    match scan_install_dir_safety(&aside) {
        InstallDirSafety::Clean => {}
        unsafe_state => {
            let reason = describe_unsafety(&unsafe_state);
            let mut message = format!(
                "Refusing to remove {}: {reason}. Move your files out of the app folder, then try again.",
                dir.display()
            );
            if let Err(back) = settle(ops, || ops.rename(&aside, &dir)) {
                message += &format!(" What is left is in {} ({back}).", aside.display());
            }
            return Err(Error::Other(message));
        }
    }
    if let Err(e) = settle(ops, || ops.remove_all(&aside)) {
        // Put what is left back, so the app stays registered and removing
        // again finds it, instead of an orphaned folder beside it.
        let mut message = format!("Unable to remove {}: {e}", dir.display());
        if let Err(back) = settle(ops, || ops.rename(&aside, &dir)) {
            message += &format!(" What is left is in {} ({back}).", aside.display());
        }
        return Err(Error::Other(message));
    }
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
                ("old.dat", b"x"),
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
        assert!(!layout.dir().join("old.dat").exists());
        // Nothing left beside it.
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 1);

        remove(&layout, None).unwrap();
        assert!(!layout.dir().exists());
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 0);
        // Removing again is fine.
        remove(&layout, None).unwrap();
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
        assert!(remove(&layout, None).is_err());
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

    /// The real file system, except for the steps `fault` fails. It is
    /// asked with the step ("rename" or "remove") and the folder it acts on.
    struct Faulty<F>(F);

    impl<F: Fn(&str, &Path) -> Option<io::Error>> Ops for Faulty<F> {
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            match (self.0)("rename", from) {
                Some(e) => Err(e),
                None => fs::rename(from, to),
            }
        }

        fn remove_all(&self, dir: &Path) -> io::Result<()> {
            match (self.0)("remove", dir) {
                Some(e) => Err(e),
                None => fs::remove_dir_all(dir),
            }
        }

        fn pause(&self) {}
    }

    /// The folder is one of setup's scratch folders of this kind.
    fn scratch(path: &Path, kind: &str) -> bool {
        let name = path.file_name().unwrap().to_string_lossy();
        name.starts_with(&format!(".Demo-{kind}-"))
    }

    fn broken() -> io::Error {
        io::Error::other("injected failure")
    }

    /// ERROR_SHARING_VIOLATION, as a virus scan holding a file gives.
    #[cfg(windows)]
    fn held() -> io::Error {
        io::Error::from_raw_os_error(32)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_failed_swap_puts_the_previous_version_back() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let ops =
            Faulty(|step: &str, dir: &Path| (step == "rename" && scratch(dir, "new")).then(broken));
        let error = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &ops).unwrap_err();
        assert!(matches!(error, Error::Other(_)), "{error}");
        assert!(error.to_string().contains("injected failure"), "{error}");
        assert!(!error.to_string().contains("put back"), "{error}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert_eq!(names(&layout.base), ["Demo"]);
    }

    #[test]
    fn a_failed_rollback_is_reported_and_tidied_later() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let ops = Faulty(|step: &str, dir: &Path| {
            (step == "rename" && (scratch(dir, "new") || scratch(dir, "old"))).then(broken)
        });
        let error = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &ops).unwrap_err();
        assert!(
            error.to_string().contains("could not be put back"),
            "{error}"
        );
        assert!(!layout.dir().exists());
        // The previous version is where the message says.
        let left = names(&layout.base);
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].starts_with(".Demo-old-"), "{left:?}");
        assert!(error.to_string().contains(&left[0]), "{error}");
        // The next install tidies it.
        install(&layout, &payload(&[("Demo.exe", b"two")])).unwrap();
        assert_eq!(names(&layout.base), ["Demo"]);
    }

    #[test]
    fn a_failed_removal_puts_the_app_back() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[("Demo.exe", b"one"), ("uninstall.exe", b"u")]),
        )
        .unwrap();
        let ops =
            Faulty(|step: &str, dir: &Path| (step == "remove" && scratch(dir, "old")).then(broken));
        let error = remove_with(&layout, None, &ops).unwrap_err();
        assert!(error.to_string().contains("injected failure"), "{error}");
        assert!(layout.installed());
        assert!(layout.uninstaller().is_file());
        assert_eq!(names(&layout.base), ["Demo"]);
        // Removing again works.
        remove(&layout, None).unwrap();
        assert_eq!(names(&layout.base), Vec::<String>::new());
    }

    #[test]
    fn a_failed_removal_that_cannot_go_back_says_where_it_is() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let ops = Faulty(|step: &str, dir: &Path| {
            (scratch(dir, "old") && (step == "remove" || step == "rename")).then(broken)
        });
        let error = remove_with(&layout, None, &ops).unwrap_err();
        let left = names(&layout.base);
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(error.to_string().contains(&left[0]), "{error}");
        // The next removal tidies it.
        remove(&layout, None).unwrap();
        assert_eq!(names(&layout.base), Vec::<String>::new());
    }

    #[test]
    fn removal_tidies_leftovers_even_without_the_app() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        fs::create_dir_all(layout.base.join(".Demo-old-abc123/sub")).unwrap();
        fs::create_dir_all(layout.base.join(".Demo-new-def456")).unwrap();
        fs::create_dir_all(layout.base.join("Other")).unwrap();
        remove(&layout, None).unwrap();
        assert_eq!(names(&layout.base), ["Other"]);
    }

    #[test]
    fn a_checked_folder_with_only_the_uninstaller_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        // A partial install: only the uninstaller made it.
        fs::create_dir_all(layout.dir()).unwrap();
        fs::write(layout.uninstaller(), b"u").unwrap();
        let checked = check(&layout).unwrap();
        // The quiet uninstaller then moves itself out of the folder.
        fs::rename(layout.uninstaller(), temp.path().join("parked.exe")).unwrap();
        remove(&layout, Some(checked)).unwrap();
        assert!(!layout.dir().exists());
        // Unchecked, the same empty folder is refused.
        fs::create_dir_all(layout.dir()).unwrap();
        assert!(remove(&layout, None).is_err());
        assert!(check(&layout).is_err());
        assert!(layout.dir().exists());
    }

    #[cfg(windows)]
    #[test]
    fn held_steps_are_retried() {
        use std::cell::Cell;
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        // Each step is held three times, then lets go.
        let tries = Cell::new(0);
        let ops = Faulty(|step: &str, dir: &Path| {
            let held_step = (step == "rename" && (scratch(dir, "new") || dir == layout.dir()))
                || (step == "remove" && scratch(dir, "old"));
            if held_step && tries.get() % 4 < 3 {
                tries.set(tries.get() + 1);
                return Some(held());
            }
            if held_step {
                tries.set(tries.get() + 1);
            }
            None
        });
        // Update: set aside, swap in, remove the old folder.
        install_with(&layout, &payload(&[("Demo.exe", b"two")]), &ops).unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"two");
        assert_eq!(names(&layout.base), ["Demo"]);
        assert_eq!(tries.get(), 12);
        // Remove: set aside, remove.
        remove_with(&layout, None, &ops).unwrap();
        assert!(!layout.dir().exists());
        assert_eq!(names(&layout.base), Vec::<String>::new());
        assert_eq!(tries.get(), 20);
    }

    #[cfg(windows)]
    #[test]
    fn a_new_folder_that_stays_held_is_not_reported_as_the_open_app() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let ops =
            Faulty(|step: &str, dir: &Path| (step == "rename" && scratch(dir, "new")).then(held));
        let error = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &ops).unwrap_err();
        assert!(matches!(error, Error::Other(_)), "{error}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert_eq!(names(&layout.base), ["Demo"]);
    }

    #[cfg(windows)]
    #[test]
    fn an_app_folder_that_stays_held_is_reported_as_the_open_app() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let ops =
            Faulty(|step: &str, dir: &Path| (step == "rename" && dir == layout.dir()).then(held));
        let error = remove_with(&layout, None, &ops).unwrap_err();
        assert!(matches!(error, Error::AppOpen), "{error}");
        assert!(layout.installed());
    }

    #[test]
    fn install_and_remove_roll_back_and_preserve_user_files() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[("Demo.exe", b"one"), ("uninstall.exe", b"u")]),
        )
        .unwrap();
        fs::create_dir_all(layout.dir().join("sub")).unwrap();
        let report = layout.dir().join("sub").join("report.docx");
        fs::write(&report, b"important user file").unwrap();

        // Update refuses replacement, rolls back, and preserves the user file.
        let err = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &Real).unwrap_err();
        assert!(matches!(err, Error::Other(_)), "{err}");
        assert!(err.to_string().contains("Refusing to replace"), "{err}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert_eq!(fs::read(&report).unwrap(), b"important user file");
        assert_eq!(names(&layout.base), ["Demo"]);

        // Uninstall also refuses removal, rolls back, and preserves the user file.
        let err = remove_with(&layout, None, &Real).unwrap_err();
        assert!(matches!(err, Error::Other(_)), "{err}");
        assert!(err.to_string().contains("Refusing to remove"), "{err}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert_eq!(fs::read(&report).unwrap(), b"important user file");
        assert_eq!(names(&layout.base), ["Demo"]);
    }

    #[test]
    fn install_and_remove_roll_back_when_symlink_present() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[("Demo.exe", b"one"), ("uninstall.exe", b"u")]),
        )
        .unwrap();

        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let outside_bin = outside.join("external.bin");
        fs::write(&outside_bin, b"keep").unwrap();

        #[cfg(unix)]
        let link = {
            let p = layout.dir().join("link.bin");
            std::os::unix::fs::symlink(&outside_bin, &p).unwrap();
            p
        };
        #[cfg(windows)]
        let link = {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let p = layout.dir().join("link.bin");
            match std::os::windows::fs::symlink_file(&outside_bin, &p) {
                Ok(()) => p,
                Err(e) if e.raw_os_error() == Some(1314) => {
                    let j = layout.dir().join("linked-dir");
                    let out = std::process::Command::new("cmd.exe")
                        .args(["/d", "/c", "mklink", "/J"])
                        .arg(&j)
                        .arg(&outside)
                        .creation_flags(CREATE_NO_WINDOW)
                        .output()
                        .unwrap();
                    assert!(out.status.success(), "{out:?}");
                    j
                }
                Err(e) => panic!("unexpected symlink error: {e}"),
            }
        };

        let err = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &Real).unwrap_err();
        assert!(
            err.to_string()
                .contains("symlink found in install directory"),
            "{err}"
        );
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert!(fs::symlink_metadata(&link).is_ok());
        assert_eq!(fs::read(&outside_bin).unwrap(), b"keep");
        assert_eq!(names(&layout.base), ["Demo"]);

        let err = remove_with(&layout, None, &Real).unwrap_err();
        assert!(
            err.to_string()
                .contains("symlink found in install directory"),
            "{err}"
        );
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert!(fs::symlink_metadata(&link).is_ok());
        assert_eq!(names(&layout.base), ["Demo"]);
    }

    #[test]
    fn tidy_preserves_old_leftover_containing_user_files() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let old_with_doc = layout.base.join(".Demo-old-keepme");
        fs::create_dir_all(&old_with_doc).unwrap();
        fs::write(old_with_doc.join("notes.md"), b"important").unwrap();
        let old_clean = layout.base.join(".Demo-old-clean");
        fs::create_dir_all(&old_clean).unwrap();
        fs::write(old_clean.join("Demo.exe"), b"old").unwrap();

        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        assert!(old_with_doc.join("notes.md").is_file());
        assert!(!old_clean.exists());
    }
}
