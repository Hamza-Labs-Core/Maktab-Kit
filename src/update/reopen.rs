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
    #[cfg(windows)]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    network_proof: Vec<u8>,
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
    // The user profile may be redirected. Only the staging and reopen
    // directories are part of the updater's trust boundary.
    let check = |path: &Path| -> io::Result<()> {
        if create {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            if let Err(e) = path.symlink_metadata() {
                if e.kind() != io::ErrorKind::NotFound {
                    return Err(e);
                }
                builder.create(path)?;
            }
        }
        let m = path.symlink_metadata()?;
        if linked(&m) || !m.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(())
    };
    if dir.file_name().is_some_and(|n| n == "reopen") {
        check(dir.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    }
    check(dir)?;
    Ok(())
}

/// Dropping this guard cancels just this window's request.
#[must_use]
pub struct Pending(Option<PathBuf>);
impl Pending {
    /// After an in-place launch, the replacement may already be reading.
    /// Only setup that waits for this process can still be cancelled by UI guards.
    pub fn after_launch(mut self, already_started: bool) -> Self {
        if already_started {
            self.0 = None;
        }
        self
    }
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
        #[cfg(windows)]
        network_proof: if network(path) {
            protect(path.as_os_str().as_encoded_bytes(), true)?
        } else {
            Vec::new()
        },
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
        // SAFETY: geteuid has no preconditions.
        if m.nlink() != 1 || m.mode() & 0o077 != 0 || m.uid() != unsafe { libc::geteuid() } {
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

#[cfg(windows)]
fn network(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::UNC(..)|Prefix::VerbatimUNC(..)))
}

// Bind network paths to the Windows user who saved them. Reject plain JSON
// UNC paths before even asking the filesystem about them.
#[cfg(windows)]
fn protect(data: &[u8], seal: bool) -> io::Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };
    if data.is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: input is bounded and borrowed for the call. DPAPI allocates
    // output on success, and we copy it before releasing it with LocalFree.
    unsafe {
        let ok = if seal {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if output.pbData.is_null() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        Ok(bytes)
    }
}

fn document(r: &Record) -> bool {
    if !r.path.is_absolute() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if network(&r.path) {
            if !protect(&r.network_proof, false)
                .is_ok_and(|p| p == r.path.as_os_str().as_encoded_bytes())
            {
                return false;
            }
        } else if !matches!(r.path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)|Prefix::VerbatimDisk(_)))
        {
            return false;
        }
        for part in r.path.components() {
            if let Component::Normal(n) = part {
                let n = n.to_string_lossy();
                let stem = n
                    .split('.')
                    .next()
                    .unwrap_or("")
                    .trim_end()
                    .to_ascii_uppercase();
                if n.contains(':')
                    || matches!(
                        stem.as_str(),
                        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                    )
                    || ["COM", "LPT"].iter().any(|p| {
                        stem.strip_prefix(p).is_some_and(|s| {
                            matches!(s, "¹" | "²" | "³")
                                || (s.len() == 1 && s.as_bytes()[0].is_ascii_digit())
                        })
                    })
                {
                    return false;
                }
            }
        }
    }
    // Missing files still reach the app's normal one-line error handling.
    match r.path.symlink_metadata() {
        Ok(m) => m.is_file() && !linked(&m),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

fn record_dir(config: &super::UpdateConfig) -> PathBuf {
    config.staging_dir.join("reopen")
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
        .unwrap_or_else(|_| {
            tracing::warn!("Could not save window state for the update");
            None
        });
    install()?;
    Ok(pending.unwrap_or(Pending(None)))
}

const CHILD: &str = "MAKTAB_UPDATE_WINDOW";
const MAX_SCAN: usize = 256;
type Window = (PathBuf, String);

/// Only an argument-free launch is eligible. Leave explicit requests entirely
/// to the app parser, including commands, options with values and dash names.
pub fn plain_start<T>(
    args: &[T],
    config: impl FnOnce() -> Result<super::UpdateConfig, super::UpdateError>,
) -> Option<Window> {
    if !args.is_empty() {
        return None;
    }
    startup(&config().ok()?, false)
}

pub fn startup(config: &super::UpdateConfig, explicit: bool) -> Option<Window> {
    if explicit {
        return None;
    }
    let dir = record_dir(config);
    if let Ok(id) = std::env::var(CHILD)
        && valid_id(&id)
        && directory(&dir, false).is_ok()
        && dir
            .join(format!("child-{id}.json"))
            .symlink_metadata()
            .is_ok()
    {
        let path = dir.join(format!("child-{id}.json"));
        let r = read(&path)?;
        if !matches_config(&r, &config.app_name, &config.current_version) || !claim(&path) {
            return None;
        }
        return document(&r).then_some((r.path, r.view));
    }
    dispatch(config, |id| {
        std::process::Command::new(std::env::current_exe()?)
            .env(CHILD, id)
            .spawn()?;
        Ok(())
    })
}

fn dispatch(
    config: &super::UpdateConfig,
    mut launch: impl FnMut(&str) -> io::Result<()>,
) -> Option<Window> {
    let dir = record_dir(config);
    let mut first = None;
    scan(
        &dir,
        &config.app_name,
        &config.current_version,
        |path, id, r| {
            if first.is_none() {
                if claim(path) {
                    first = Some((r.path, r.view))
                }
            } else {
                // A child can see only its assigned record. No document path
                // appears on the command line or in the environment.
                let child = dir.join(format!("child-{id}.json"));
                if fs::rename(path, &child).is_ok() && launch(id).is_err() {
                    let _ = fs::remove_file(child);
                    tracing::warn!("Could not restart an additional window");
                }
            }
        },
    );
    first
}

fn claim(path: &Path) -> bool {
    let claimed = path.with_extension("claimed");
    if fs::rename(path, &claimed).is_err() {
        return false;
    }
    let _ = fs::remove_file(claimed);
    true
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}
fn matches_config(r: &Record, app: &str, version: &str) -> bool {
    r.app == app
        && r.version == version
        && r.view.len() <= VIEW
        && r.created <= now() + 30
        && now().saturating_sub(r.created) <= 900
}

// Windows can report success to more than one delete/rename caller when
// handles to the same record overlap. Serialize discovery as well as claiming.
// A process exit releases this lock, even if setup interrupted a previous scan.
fn scan_lock(dir: &Path) -> io::Result<fs::File> {
    let path = dir.join(".claim");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000);
    }
    let file = options.open(path)?;
    let m = file.metadata()?;
    if !m.is_file() || linked(&m) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    file.try_lock().map_err(io::Error::from)?;
    Ok(file)
}

fn scan(dir: &Path, app: &str, version: &str, mut visit: impl FnMut(&Path, &str, Record)) {
    if directory(dir, false).is_err() {
        return;
    }
    let Ok(_lock) = scan_lock(dir) else { return };
    let Ok(entries) = dir.read_dir() else { return };
    for entry in entries
        .take(MAX_SCAN + 1)
        .flatten()
        .filter(|e| e.file_name() != ".claim")
        .take(MAX_SCAN)
    {
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".json")) else {
            continue;
        };
        let Some(id) = stem
            .strip_prefix(PREFIX)
            .or_else(|| stem.strip_prefix("child-"))
        else {
            continue;
        };
        if !valid_id(id) {
            continue;
        }
        let path = entry.path();
        let Some(r) = read(&path) else { continue };
        if now().saturating_sub(r.created) > 900 {
            let _ = fs::remove_file(path);
            continue;
        }
        if !stem.starts_with(PREFIX) || !matches_config(&r, app, version) {
            continue;
        }
        if document(&r) {
            visit(&path, id, r)
        } else {
            claim(&path);
        }
    }
}

/// Retrieve records for apps that manage their own additional windows.
pub fn take(dir: &Path, app: &str, version: &str, explicit: bool) -> Vec<Window> {
    let mut windows = Vec::new();
    if !explicit {
        scan(dir, app, version, |p, _, r| {
            if claim(p) {
                windows.push((r.path, r.view))
            }
        })
    }
    windows
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_scan_and_explicit_skip() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let p = dir.join("file");
        prepare(dir, "app", "2", &p, "").unwrap().accepted();
        let data = fs::read(dir.read_dir().unwrap().next().unwrap().unwrap().path()).unwrap();
        for id in 0..MAX_SCAN {
            let path = dir.join(format!("{PREFIX}{id:032x}.json"));
            fs::write(&path, &data).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            }
        }
        assert!(take(dir, "app", "2", true).is_empty());
        assert_eq!(take(dir, "app", "2", false).len(), MAX_SCAN);
    }

    #[test]
    fn rejects_non_documents() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("folder");
        fs::create_dir(&path).unwrap();
        prepare(d.path(), "app", "2", &path, "").unwrap().accepted();
        assert!(take(d.path(), "app", "2", false).is_empty());
    }

    #[test]
    fn plain_start_only() {
        for args in [
            vec!["edit"],
            vec!["new"],
            vec!["export"],
            vec!["--render-png", "out"],
            vec!["--sheet", "2"],
            vec!["-name"],
            vec!["--help"],
            vec!["info"],
        ] {
            assert!(plain_start(&args, || panic!("must not inspect records")).is_none());
        }
    }

    #[test]
    fn prepare_failure_does_not_block_setup() {
        let d = tempfile::tempdir().unwrap();
        let cfg = super::super::UpdateConfig::with_dirs(
            "app",
            "app",
            "2",
            "https://example.org",
            [0; 32],
            d.path().join("bin"),
            d.path().to_owned(),
        );
        let mut called = false;
        handoff(
            &cfg,
            "2",
            Some((d.path().join("file"), "x".repeat(VIEW + 1))),
            || {
                called = true;
                Ok(())
            },
        )
        .unwrap()
        .accepted();
        assert!(called);
    }

    #[test]
    fn skew_and_concurrent_claim() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("document");
        let pending = prepare(d.path(), "app", "2", &path, "").unwrap();
        let p = pending.0.as_ref().unwrap();
        let mut record = read(p).unwrap();
        record.created = now() + 2;
        fs::write(p, serde_json::to_vec(&record).unwrap()).unwrap();
        pending.accepted();
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| take(d.path(), "app", "2", false).len()))
                .collect();
            assert_eq!(
                threads
                    .into_iter()
                    .map(|t| t.join().unwrap())
                    .sum::<usize>(),
                1
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn private_directories_and_records() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let d = tempfile::tempdir().unwrap();
        let profile = d.path().join("profile");
        std::os::unix::fs::symlink(d.path(), &profile).unwrap();
        let dir = profile.join("stage/reopen");
        let pending = prepare(&dir, "app", "2", &d.path().join("file"), "").unwrap();
        for path in [dir.as_path(), dir.parent().unwrap()] {
            assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o700)
        }
        fs::set_permissions(
            pending.0.as_ref().unwrap(),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        pending.accepted();
        assert!(take(&dir, "app", "2", false).is_empty());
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
        drop(launch().after_launch(true));
        launch().accepted();
        let mut children = 0;
        let restored = dispatch(&cfg, |id| {
            let p = record_dir(&cfg).join(format!("child-{id}.json"));
            assert_eq!(read(&p).unwrap().path, path);
            assert!(claim(&p));
            children += 1;
            Ok(())
        });
        assert_eq!(children, 1);
        assert_eq!(restored, window());
        assert!(fs::File::open(restored.unwrap().0).is_err());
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
        let entry = root.read_dir().unwrap().next().unwrap().unwrap();
        let mut r = read(&entry.path()).unwrap();
        let proof = std::mem::take(&mut r.network_proof);
        assert!(!document(&r));
        r.path = PathBuf::from(r"C:\CON");
        assert!(!document(&r));
        assert_eq!(
            protect(&proof, false).unwrap(),
            path.as_os_str().as_encoded_bytes()
        );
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
        assert_eq!(
            dir.read_dir()
                .unwrap()
                .flatten()
                .filter(|p| p.path().extension().is_some_and(|ext| ext == "json"))
                .count(),
            2
        );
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
            assert_eq!(start().len(), 1);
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
                #[cfg(windows)]
                network_proof: Vec::new(),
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
