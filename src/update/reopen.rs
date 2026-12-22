// SPDX-License-Identifier: MPL-2.0
//! One record per window. Keep the guard until setup accepts the handoff.
//! Only the requested release may restore a record, including on Windows
//! where setup can be cancelled after the old process has exited.
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const LIMIT: u64 = 64 * 1024;
const VIEW: usize = 8192;
const PREFIX: &str = "update-window-";

#[derive(Serialize, Deserialize)]
struct Record {
    app: String,
    version: String,
    created: u64,
    path: PathBuf,
    view: String,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn linked(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        m.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        m.is_symlink()
    }
}

fn directory(dir: &Path, create: bool) -> io::Result<()> {
    if !dir.is_absolute()
        || dir
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut p = PathBuf::new();
    for c in dir.components() {
        p.push(c);
        if !matches!(c, std::path::Component::Normal(_)) {
            continue;
        }
        if create
            && let Err(e) = fs::create_dir(&p)
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e);
        }
        let m = p.symlink_metadata()?;
        if linked(&m) || !m.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    Ok(())
}

/// Dropping this guard cancels just this window's request.
#[must_use]
pub struct Pending(Option<PathBuf>);
impl Pending {
    /// Leave the record for the replacement process.
    pub fn accepted(mut self) {
        self.0 = None;
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(p) = self.0.take()
            && let Some(dir) = p.parent()
            && directory(dir, false).is_ok()
        {
            let _ = fs::remove_file(p);
        }
    }
}

/// Atomically publish an absolute document path and up to 8 KiB of app data.
pub fn prepare(
    dir: &Path,
    app: &str,
    version: &str,
    path: &Path,
    view: &str,
) -> io::Result<Pending> {
    if !path.is_absolute() || view.len() > VIEW || path.as_os_str().len() > LIMIT as usize {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let data = serde_json::to_vec(&Record {
        app: app.into(),
        version: version.into(),
        created: now(),
        path: path.into(),
        view: view.into(),
    })?;
    if data.len() > LIMIT as usize {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    directory(dir, true)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&data)?;
    file.as_file().sync_all()?;
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("random identifier unavailable"))?;
    let id = u128::from_le_bytes(bytes);
    let p = dir.join(format!("{PREFIX}{id:032x}.json"));
    file.persist_noclobber(&p)?;
    Ok(Pending(Some(p)))
}

fn read(path: &Path) -> Option<Record> {
    let m = path.symlink_metadata().ok()?;
    if !m.is_file() || linked(&m) || m.len() > LIMIT {
        return None;
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = opts.open(path).ok()?;
    let m = file.metadata().ok()?;
    if !m.is_file() || linked(&m) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if m.nlink() != 1 {
            return None;
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        // SAFETY: file owns the handle through this call. The OS writes the
        // entire output structure on success, which we check before reading.
        unsafe {
            if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0
                || info.assume_init().nNumberOfLinks != 1
            {
                return None;
            }
        }
    }
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data).ok()?;
    if data.len() as u64 > LIMIT {
        return None;
    }
    serde_json::from_slice(&data).ok()
}

// Darwin exposes its temporary folders under /var and /tmp. Address the
// system locations directly, without resolving links in user-controlled paths.
#[cfg(any(test, target_os = "macos"))]
fn system_location(path: &Path, alias: &Path, target: &Path) -> Option<PathBuf> {
    let suffix = path.strip_prefix(alias).ok()?;
    Some(target.join(suffix))
}

fn record_dir(config: &super::UpdateConfig) -> PathBuf {
    let dir = config.staging_dir.join("reopen");
    #[cfg(target_os = "macos")]
    for (alias, target) in [("/var", "/private/var"), ("/tmp", "/private/tmp")] {
        if let Some(path) = system_location(&dir, Path::new(alias), Path::new(target)) {
            return path;
        }
    }
    dir
}

/// Run the installer only after publishing the current saved window.
/// The staging directory is private to this app and survives replacement.
pub fn handoff(
    config: &super::UpdateConfig,
    version: &str,
    window: Option<(PathBuf, String)>,
    install: impl FnOnce() -> Result<(), super::UpdateError>,
) -> Result<Pending, super::UpdateError> {
    let pending = window
        .map(|(path, view)| {
            let path = std::path::absolute(path)?;
            prepare(&record_dir(config), &config.app_name, version, &path, &view)
        })
        .transpose()
        .map_err(|_| super::UpdateError::Io("Could not save the window for restart".into()))?;
    install()?;
    Ok(pending.unwrap_or(Pending(None)))
}

/// For apps with one window per process, claim one request per setup launch.
/// Starting with a document explicitly discards all outstanding requests.
pub fn startup(config: &super::UpdateConfig, explicit_file: bool) -> Option<(PathBuf, String)> {
    consume(
        &record_dir(config),
        &config.app_name,
        &config.current_version,
        explicit_file,
        true,
    )
    .pop()
}

/// Consume before opening. The caller routes each result through normal open.
pub fn take(dir: &Path, app: &str, version: &str, explicit_file: bool) -> Vec<(PathBuf, String)> {
    consume(dir, app, version, explicit_file, false)
}

fn consume(
    dir: &Path,
    app: &str,
    version: &str,
    explicit_file: bool,
    one: bool,
) -> Vec<(PathBuf, String)> {
    let mut windows = Vec::new();
    if directory(dir, false).is_err() {
        return windows;
    }
    let Ok(entries) = dir.read_dir() else {
        return windows;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_prefix(PREFIX)?.strip_suffix(".json"))
        else {
            continue;
        };
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let path = entry.path();
        let record = read(&path);
        // Only the process winning removal can open this window.
        if fs::remove_file(path).is_err() || explicit_file {
            continue;
        }
        if let Some(r) = record
            && r.app == app
            && r.version == version
            && r.path.is_absolute()
            && r.view.len() <= VIEW
            && matches!(now().checked_sub(r.created), Some(0..=900))
        {
            windows.push((r.path, r.view));
            if one {
                break;
            }
        }
    }
    windows
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn system_aliases_are_lexical() {
        let target = Path::new("/private/var");
        let alias = Path::new("/var");
        assert_eq!(
            system_location(Path::new("/var/folders/a"), alias, target),
            Some(target.join("folders/a"))
        );
        assert!(system_location(Path::new("/variable"), alias, target).is_none());
    }

    #[test]
    fn fake_setup() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let cfg = super::super::UpdateConfig::with_dirs(
            "app",
            "app",
            "2",
            "https://example.org",
            [0; 32],
            root.join("bin"),
            root.clone(),
        );
        let path = root.join("missing");
        let window = || Some((path.clone(), "view".to_string()));
        let launch = || handoff(&cfg, "2", window(), || Ok(())).unwrap();
        let failed = handoff(&cfg, "2", window(), || {
            assert_eq!(root.join("reopen").read_dir().unwrap().count(), 1);
            Err(super::super::UpdateError::Io("failed".into()))
        });
        assert!(failed.is_err());
        drop(launch());
        assert!(startup(&cfg, false).is_none());
        launch().accepted();
        launch().accepted();
        for _ in 0..2 {
            let restored = startup(&cfg, false);
            assert_eq!(restored, window());
            assert!(fs::File::open(restored.unwrap().0).is_err());
        }
        assert!(startup(&cfg, false).is_none());
    }

    #[test]
    #[cfg(unix)]
    fn links_are_ignored() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let path = root.join("document");
        let link = root.join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert!(prepare(&link, "app", "2", &path, "").is_err());
        let pending = prepare(&root, "app", "2", &path, "").unwrap();
        let file = pending.0.as_ref().unwrap();
        fs::rename(file, &path).unwrap();
        std::os::unix::fs::symlink(&path, file).unwrap();
        pending.accepted();
        assert!(take(&root, "app", "2", false).is_empty());
        assert!(path.exists());
    }

    #[test]
    fn hard_links_do_not_open() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let doc = root.join("document");
        let pending = prepare(&root, "app", "2", &doc, "").unwrap();
        fs::hard_link(pending.0.as_ref().unwrap(), &doc).unwrap();
        pending.accepted();
        assert!(take(&root, "app", "2", false).is_empty());
        assert!(doc.is_file());
    }

    #[cfg(windows)]
    #[test]
    fn unc_path_is_data() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let path = Path::new(r"\\server\share\ملف جديد.docx");
        prepare(&root, "app", "2", path, "").unwrap().accepted();
        assert_eq!(take(&root, "app", "2", false)[0].0, path);
    }

    #[test]
    fn records() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let dir = root.as_path();
        let path = dir.join("ملف جديد");
        let request = |v| prepare(dir, "app", "2", &path, v).unwrap();
        let start = || take(dir, "app", "2", false);
        drop(request("failed"));
        assert!(start().is_empty());
        let a = request("a");
        let b = request("b");
        assert_eq!(dir.read_dir().unwrap().count(), 2);
        a.accepted();
        b.accepted();
        let mut got = start();
        got.sort();
        assert_eq!(
            got,
            vec![(path.clone(), "a".into()), (path.clone(), "b".into())]
        );
        assert!(start().is_empty());
        for (app, version, arg) in [
            ("other", "2", false),
            ("app", "1", false),
            ("app", "2", true),
        ] {
            request("").accepted();
            assert!(take(dir, app, version, arg).is_empty());
            assert!(start().is_empty());
        }
        for data in [
            vec![0],
            vec![0; LIMIT as usize + 1],
            serde_json::to_vec(&Record {
                app: "app".into(),
                version: "2".into(),
                created: now() - 901,
                path: path.clone(),
                view: String::new(),
            })
            .unwrap(),
        ] {
            let p = request("");
            fs::write(p.0.as_ref().unwrap(), data).unwrap();
            p.accepted();
            assert!(start().is_empty());
        }
        assert!(prepare(dir, "app", "2", &path, &"x".repeat(VIEW + 1)).is_err());
    }
}
