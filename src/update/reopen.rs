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
// Long enough for a record that was busy, or for setup waiting on an open
// file, to reach the next plain start.
const EXPIRY: u64 = 24 * 60 * 60;

#[derive(Serialize, Deserialize)]
struct Record {
    app: String,
    version: String,
    created: u64,
    #[serde(default)]
    attempt: Option<[u8; 16]>,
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

pub(super) fn directory(dir: &Path, create: bool) -> io::Result<()> {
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
    if dir
        .file_name()
        .is_some_and(|n| n == "reopen" || n == "windows")
    {
        check(dir.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    }
    check(dir)?;
    Ok(())
}

/// Dropping this guard cancels just this window's request.
#[must_use]
pub struct Pending(Option<PathBuf>, Vec<Pending>);
impl Pending {
    /// After an in-place launch, the replacement may already be reading.
    /// Only setup that waits for this process can still be cancelled by UI guards.
    pub fn after_launch(mut self, already_started: bool) -> Self {
        if already_started {
            self.0 = None;
            for other in self.1.drain(..) {
                other.accepted();
            }
        }
        self
    }
    /// Leave the record for the replacement process.
    pub fn accepted(mut self) {
        self.0 = None;
        for other in self.1.drain(..) {
            other.accepted();
        }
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

// Create the file with its final protected DACL. Changing inherited
// permissions after writing would leave a window for other local users.
#[cfg(windows)]
fn private_file(dir: &Path) -> io::Result<tempfile::NamedTempFile> {
    use std::{
        os::windows::{ffi::OsStrExt, io::FromRawHandle},
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
        },
    };
    // OWNER RIGHTS and Local System only. D:P disables inheritance.
    let acl = windows_sys::w!("D:P(A;;FA;;;OW)(A;;FA;;;SY)");
    let mut sd = null_mut();
    // SAFETY: the SDDL is NUL terminated, and the descriptor is retained
    // throughout all CreateFileW attempts, then released exactly once.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl,
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let result = tempfile::Builder::new().make_in(dir, |path| {
            let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
            let h = CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_DELETE | FILE_SHARE_READ,
                &sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            );
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(fs::File::from_raw_handle(h))
        });
        LocalFree(sd);
        let file = result?;
        if !private_acl(file.as_file()) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    }
}

#[cfg(windows)]
fn private_acl(file: &fs::File) -> bool {
    use std::{os::windows::io::AsRawHandle, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl, SE_DACL_PROTECTED,
        },
    };
    let mut sd = null_mut();
    let mut dacl = null_mut();
    let (mut control, mut revision) = (0, 0);
    // SAFETY: the file handle is borrowed. The ACL belongs to sd and
    // remains valid until LocalFree. Unsupported filesystems fail closed.
    unsafe {
        if GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        ) != 0
        {
            return false;
        }
        let ok = !dacl.is_null()
            && (*dacl).AceCount == 2
            && GetSecurityDescriptorControl(sd, &mut control, &mut revision) != 0
            && control & SE_DACL_PROTECTED != 0;
        LocalFree(sd);
        ok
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
    directory(dir, true)?;
    prepare_for(
        dir,
        app,
        version,
        path,
        view,
        current_attempt(dir, app, version)?,
    )
}

/// A complete file that only this user can read, still under a temporary name.
fn private(dir: &Path, data: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    directory(dir, true)?;
    #[cfg(windows)]
    let mut file = private_file(dir)?;
    #[cfg(not(windows))]
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    Ok(file)
}

pub(super) fn publish(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let file = private(dir, &serde_json::to_vec(value)?)?;
    store(file, path, true)
}

/// Give a complete file its name. A scanner can hold a new file for a moment.
fn store(file: tempfile::NamedTempFile, path: &Path, replace: bool) -> io::Result<()> {
    let mut file = Some(file);
    retry_busy(claim_deadline(), || {
        let next = file.take().ok_or(io::ErrorKind::NotFound)?;
        let result = if replace {
            next.persist(path)
        } else {
            next.persist_noclobber(path)
        };
        result.map(|_| ()).map_err(|e| {
            file = Some(e.file);
            e.error
        })
    })
}

pub(super) fn prepare_for(
    dir: &Path,
    app: &str,
    version: &str,
    path: &Path,
    view: &str,
    attempt: Option<[u8; 16]>,
) -> io::Result<Pending> {
    let view = if view.len() > VIEW { "" } else { view };
    if !path.is_absolute() || path.as_os_str().len() > LIMIT as usize {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let record = Record {
        app: app.into(),
        version: version.into(),
        created: now(),
        attempt,
        path: path.into(),
        view: view.into(),
        #[cfg(windows)]
        network_proof: if network(path) {
            protect(path.as_os_str().as_encoded_bytes(), true)?
        } else {
            Vec::new()
        },
    };
    write(dir, &record)
}

fn write(dir: &Path, record: &Record) -> io::Result<Pending> {
    let data = serde_json::to_vec(record)?;
    if data.len() > LIMIT as usize {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let file = private(dir, &data)?;
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("random identifier unavailable"))?;
    let id = u128::from_le_bytes(bytes);
    let p = dir.join(format!("{PREFIX}{id:032x}.json"));
    store(file, &p, false)?;
    Ok(Pending(Some(p), Vec::new()))
}

/// Why a file gave no answer. A busy one may still be complete.
#[derive(Debug, PartialEq)]
pub(super) enum Unreadable {
    Busy,
    Damaged,
}

fn read(path: &Path, deadline: std::time::Instant) -> Result<Record, Unreadable> {
    read_json(path, deadline)
}

pub(super) fn read_json<T: serde::de::DeserializeOwned>(
    path: &Path,
    deadline: std::time::Instant,
) -> Result<T, Unreadable> {
    let mut data = None;
    match retry_busy(deadline, || {
        data = read_private(path)?;
        Ok(())
    }) {
        Err(e) if super::closing::busy(&e) => return Err(Unreadable::Busy),
        Err(_) => return Err(Unreadable::Damaged),
        Ok(()) => {}
    }
    data.and_then(|data| serde_json::from_slice(&data).ok())
        .ok_or(Unreadable::Damaged)
}

fn read_private(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let m = path.symlink_metadata()?;
    if !m.is_file() || linked(&m) || m.len() > LIMIT {
        return Ok(None);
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
    let file = opts.open(path)?;
    let m = file.metadata()?;
    if !m.is_file() || linked(&m) {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        if m.nlink() != 1 || m.mode() & 0o077 != 0 || m.uid() != unsafe { libc::geteuid() } {
            return Ok(None);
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
                return Ok(None);
            }
        }
    }
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    Ok((data.len() as u64 <= LIMIT).then_some(data))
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

fn allowed(r: &Record) -> bool {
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
    r.path.is_absolute()
}

/// Keep the claimed windows whose document can open. The second result reports
/// that some did not come back.
///
/// No document filesystem calls under the claim lock. Mapped drives and Unix
/// mounts can also be offline, so all probes share one time limit. A document
/// that is only slow goes back to wait for the next plain start.
fn documents(dir: &Path, records: Vec<Record>) -> (Vec<Window>, bool) {
    probed_documents(dir, records, |path| path.symlink_metadata())
}

fn probed_documents(
    dir: &Path,
    records: Vec<Record>,
    check: fn(&Path) -> io::Result<fs::Metadata>,
) -> (Vec<Window>, bool) {
    let probes: Vec<_> = records
        .into_iter()
        .map(|r| {
            let path = r.path.clone();
            let found = allowed(&r).then(|| probe(move || check(&path)));
            (r, found)
        })
        .collect();
    let deadline = claim_deadline();
    let mut windows = Vec::new();
    let mut failed = false;
    for (r, found) in probes {
        match found.map_or(Probe::Unusable, |found| probed(&found, deadline)) {
            Probe::Usable => windows.push((r.path, r.view)),
            Probe::Unusable => failed = true,
            Probe::Slow => {
                failed = true;
                // The time it was saved is kept, so it still expires.
                if write(dir, &r).map(Pending::accepted).is_err() {
                    tracing::warn!("Could not keep an update window for later");
                }
            }
        }
    }
    (windows, failed)
}

#[derive(Debug, PartialEq)]
enum Probe {
    Usable,
    Unusable,
    Slow,
}

type Found = std::sync::mpsc::Receiver<io::Result<fs::Metadata>>;

fn probe(check: impl FnOnce() -> io::Result<fs::Metadata> + Send + 'static) -> Found {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    // Without a thread the sender is dropped, which counts as slow.
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = tx.send(check());
    });
    rx
}

fn probed(found: &Found, deadline: std::time::Instant) -> Probe {
    let usable =
        match found.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            Ok(Ok(m)) => m.is_file() && !linked(&m),
            Ok(Err(e)) => e.kind() == io::ErrorKind::NotFound,
            Err(_) => return Probe::Slow,
        };
    if usable {
        Probe::Usable
    } else {
        Probe::Unusable
    }
}

pub(super) fn record_dir(config: &super::UpdateConfig) -> PathBuf {
    config.staging_dir.join("reopen")
}

fn attempt_path(dir: &Path, app: &str, version: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let key = Sha256::digest(format!("{app}\0{version}").as_bytes());
    dir.join(format!(".attempt-{key:x}"))
}

pub(super) fn current_attempt(
    dir: &Path,
    app: &str,
    version: &str,
) -> io::Result<Option<[u8; 16]>> {
    let path = attempt_path(dir, app, version);
    if path.with_extension("pending").symlink_metadata().is_ok() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
        Ok(_) => read_json(&path, claim_deadline())
            .map(Some)
            .map_err(|_| io::ErrorKind::InvalidData.into()),
    }
}

// One atomic switch invalidates a cancelled attempt even when its files
// cannot be renamed. Distinct windows in this attempt may share a document.
pub(super) fn begin_attempt(dir: &Path, app: &str, version: &str) -> io::Result<[u8; 16]> {
    directory(dir, true)?;
    let _lock = scan_lock(dir, app, version)?;
    // If publishing fails, even a locked previous marker must stop being
    // authoritative. A later successful attempt clears this empty flag.
    let marker = attempt_path(dir, app, version);
    let pending = marker.with_extension("pending");
    match fs::File::create_new(&pending) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let m = pending.symlink_metadata()?;
            if linked(&m) || !m.is_file() || m.len() != 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Err(e) => return Err(e),
    }
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| io::Error::other("random identifier unavailable"))?;
    publish(&marker, &id)?;
    if !claim(&pending) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(id)
}

/// Save one window's record, then run the installer. This does not look at the
/// app's other windows; [`super::peers::Initiator`] does, and apps use that.
pub fn handoff(
    config: &super::UpdateConfig,
    version: &str,
    window: Option<(PathBuf, String)>,
    install: impl FnOnce() -> Result<(), super::UpdateError>,
) -> Result<Pending, super::UpdateError> {
    let dir = record_dir(config);
    let mut pending = Pending(None, Vec::new());
    let Ok(attempt) = begin_attempt(&dir, &config.app_name, version) else {
        tracing::warn!("Could not start window recovery for the update");
        install()?;
        return Ok(pending);
    };
    if let Some((path, view)) = window {
        match std::path::absolute(path)
            .and_then(|p| prepare_for(&dir, &config.app_name, version, &p, &view, Some(attempt)))
        {
            Ok(record) => pending.1.push(record),
            Err(_) => tracing::warn!("Could not save window state for the update"),
        }
    }
    install()?;
    Ok(pending)
}

pub(super) const CHILD: &str = "MAKTAB_UPDATE_WINDOW";
const MAX_SCAN: usize = 256;
pub(super) type Window = (PathBuf, String);

/// Documents saved for `version` by windows that have already closed.
pub(super) fn collect(
    config: &super::UpdateConfig,
    version: &str,
    attempt: Option<[u8; 16]>,
) -> Vec<Window> {
    let dir = record_dir(config);
    if attempt.is_none() || directory(&dir, false).is_err() {
        return Vec::new();
    }
    let Ok(entries) = dir.read_dir() else {
        return Vec::new();
    };
    let deadline = claim_deadline();
    let mut windows = Vec::new();
    for path in entries.flatten().map(|e| e.path()) {
        let ours = path
            .file_stem()
            .and_then(|s| s.to_str()?.strip_prefix(PREFIX))
            .is_some_and(valid_id)
            && path.extension().is_some_and(|e| e == "json");
        if ours
            && let Ok(r) = read(&path, deadline)
            && matches_config(&r, &config.app_name, version)
            && r.attempt == attempt
            && claim_until(&path, deadline)
        {
            windows.push((r.path, r.view));
        }
    }
    windows
}

/// Open windows that closed for an update which then did not happen. One that
/// cannot start keeps its record for the next plain start.
pub(super) fn give_back(
    config: &super::UpdateConfig,
    windows: Vec<Window>,
    launch: impl Fn(&str) -> io::Result<()>,
) {
    let dir = record_dir(config);
    let (app, version) = (&config.app_name, &config.current_version);
    for (path, view) in windows {
        let saved = current_attempt(&dir, app, version)
            .and_then(|attempt| prepare_for(&dir, app, version, &path, &view, attempt));
        let Ok(Pending(Some(record), _)) = saved.as_ref() else {
            tracing::warn!("Could not save a window that closed for the update");
            continue;
        };
        if let Some(id) = record
            .file_stem()
            .and_then(|s| s.to_str()?.strip_prefix(PREFIX))
        {
            let child = dir.join(format!("child-{id}.json"));
            if fs::rename(record, &child).is_ok() && launch(id).is_err() {
                let _ = fs::rename(&child, record);
            }
        }
        if let Ok(saved) = saved {
            saved.accepted();
        }
    }
}

/// Start this program again for one reserved record.
pub(super) fn launch_window(id: &str) -> io::Result<()> {
    super::command_without_console(std::env::current_exe()?)
        .env(CHILD, id)
        .spawn()?;
    Ok(())
}

/// Only an argument-free launch is eligible. Leave explicit requests entirely
/// to the app parser, including commands, options with values and dash names.
/// The second result asks the app to display its one-line recovery notice.
pub fn plain_start<T>(
    args: &[T],
    config: impl FnOnce() -> Result<super::UpdateConfig, super::UpdateError>,
) -> (Option<Window>, bool) {
    if !args.is_empty() {
        return (None, false);
    }
    let Ok(config) = config() else {
        return (None, false);
    };
    restore(&config)
}

pub fn startup(config: &super::UpdateConfig, explicit: bool) -> Option<Window> {
    if explicit {
        return None;
    }
    restore(config).0
}

fn restore(config: &super::UpdateConfig) -> (Option<Window>, bool) {
    let dir = record_dir(config);
    if let Ok(id) = std::env::var(CHILD)
        && valid_id(&id)
        && directory(&dir, false).is_ok()
    {
        let path = dir.join(format!("child-{id}.json"));
        if path.symlink_metadata().is_ok() {
            return restore_child(config, &path);
        }
    }
    dispatch(config, launch_window)
}

fn restore_child(config: &super::UpdateConfig, path: &Path) -> (Option<Window>, bool) {
    let r = match read(path, claim_deadline()) {
        Ok(r) => r,
        Err(Unreadable::Damaged) => {
            claim(path);
            return (None, true);
        }
        Err(Unreadable::Busy) => {
            let _ = fs::File::create_new(path.with_extension("retry"));
            return (None, true);
        }
    };
    if !matches_config(&r, &config.app_name, &config.current_version)
        || current_attempt(
            &record_dir(config),
            &config.app_name,
            &config.current_version,
        )
        .ok()
            != Some(r.attempt)
    {
        return (None, true);
    }
    if !claim(path) {
        // Only this child can release its reservation. Plain starts must
        // leave a dispatched window alone while its child is starting up.
        let _ = fs::File::create_new(path.with_extension("retry"));
        return (None, true);
    }
    let (mut windows, failed) = documents(&record_dir(config), vec![r]);
    (windows.pop(), failed)
}

fn dispatch(
    config: &super::UpdateConfig,
    mut launch: impl FnMut(&str) -> io::Result<()>,
) -> (Option<Window>, bool) {
    let dir = record_dir(config);
    let mut primary = None;
    let mut children = Vec::new();
    let mut failed = false;
    let deadline = claim_deadline();
    let scan_failed = scan(
        &dir,
        &config.app_name,
        &config.current_version,
        deadline,
        |path, id, r| {
            // Claim the first window directly. A failed rename must leave
            // its original name visible to the next plain start.
            if primary.is_none() {
                if claim_until(path, deadline) {
                    primary = Some(r);
                } else {
                    failed = true;
                }
                return;
            }
            let child = dir.join(format!("child-{id}.json"));
            let reserved = if path == child {
                fs::remove_file(path.with_extension("retry"))
            } else {
                retry_busy(deadline, || fs::rename(path, &child))
            };
            if reserved.is_ok() {
                children.push((child, id.to_owned(), r));
            } else {
                failed = true;
            }
        },
    );
    failed |= scan_failed;
    let (mut first, unusable) = documents(&dir, primary.into_iter().collect());
    let first = first.pop();
    failed |= unusable;
    for (child, id, r) in children {
        if !allowed(&r) || launch(&id).is_err() {
            let _ = fs::remove_file(child);
            failed = true;
        }
    }
    if failed {
        tracing::warn!("Could not reopen one or more update windows");
    }
    (first, failed)
}

pub(super) fn claim_deadline() -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(1)
}

pub(super) fn retry_busy(
    deadline: std::time::Instant,
    mut step: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    // Indexers can read a new file without sharing delete access. Use one
    // budget for the whole scan, and never delay an uncontended rename.
    loop {
        match step() {
            Err(e) if super::closing::busy(&e) => {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(e);
                }
                std::thread::park_timeout(left.min(std::time::Duration::from_millis(20)));
            }
            result => return result,
        }
    }
}

fn claim(path: &Path) -> bool {
    claim_until(path, claim_deadline())
}

fn claim_until(path: &Path, deadline: std::time::Instant) -> bool {
    let claimed = path.with_extension("claimed");
    if retry_busy(deadline, || fs::rename(path, &claimed)).is_err() {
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
        && now().saturating_sub(r.created) <= EXPIRY
}

// Windows can report success to more than one delete/rename caller when
// handles to the same record overlap. Serialize discovery as well as claiming.
// A process exit releases this lock, even if setup interrupted a previous scan.
fn scan_lock(dir: &Path, app: &str, version: &str) -> io::Result<fs::File> {
    use sha2::{Digest, Sha256};
    let key = Sha256::digest(format!("{app}\0{version}").as_bytes());
    let path = dir.join(format!(".claim-{key:x}"));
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
    // Let the current scanner exhaust its rename budget before retiring records.
    let deadline = claim_deadline() + std::time::Duration::from_millis(400);
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::park_timeout(std::time::Duration::from_millis(10))
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(io::ErrorKind::TimedOut.into()),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(file)
}

fn scan(
    dir: &Path,
    app: &str,
    version: &str,
    deadline: std::time::Instant,
    mut visit: impl FnMut(&Path, &str, Record),
) -> bool {
    if directory(dir, false).is_err() {
        return false;
    }
    let lock = scan_lock(dir, app, version);
    let retire = lock.is_err();
    let Ok(attempt) = current_attempt(dir, app, version) else {
        return true;
    };

    let Ok(entries) = dir.read_dir() else {
        return false;
    };
    let mut failed = false;
    let mut valid = 0;
    for entry in entries.flatten() {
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
        let r = match read(&path, deadline) {
            Ok(r) => r,
            Err(why) => {
                if let Ok(m) = path.symlink_metadata()
                    && m.is_file()
                    && !linked(&m)
                {
                    // Whoever holds it may let go before the next start.
                    let old = || {
                        m.modified()
                            .ok()
                            .and_then(|t| t.elapsed().ok())
                            .is_some_and(|age| age.as_secs() > EXPIRY)
                    };
                    if why == Unreadable::Damaged || old() {
                        let _ = fs::remove_file(path);
                    }
                    failed = true;
                }
                continue;
            }
        };
        let child = stem.starts_with("child-");
        let retry = path.with_extension("retry");
        if now().saturating_sub(r.created) > EXPIRY
            || (r.app == app && r.version == version && r.attempt != attempt)
        {
            if fs::remove_file(&path).is_ok() && child {
                let _ = fs::remove_file(retry);
            }
            continue;
        }
        if !matches_config(&r, app, version)
            || (child
                && !retry
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && !linked(&m) && m.len() == 0))
        {
            continue;
        }
        if retire {
            // Another startup had the full lock timeout to claim its records.
            // Retire any leftovers rather than replay them on a later launch.
            claim_until(&path, std::time::Instant::now());
            failed = true;
            continue;
        }
        visit(&path, id, r);
        if child
            && path
                .symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            let _ = fs::remove_file(retry);
        }
        valid += 1;
        if valid == MAX_SCAN {
            break;
        }
    }
    failed
}

/// Retrieve records for apps that manage their own additional windows.
pub fn take(dir: &Path, app: &str, version: &str, explicit: bool) -> Vec<Window> {
    let mut windows = Vec::new();
    if !explicit {
        let deadline = claim_deadline();
        scan(dir, app, version, deadline, |p, _, r| {
            if claim_until(p, deadline) {
                windows.push(r)
            }
        });
    }
    documents(dir, windows).0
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

    /// Like a virus scanner that opens each new file without sharing deletes.
    #[cfg(windows)]
    #[test]
    fn a_scanned_new_record_is_still_saved() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = tempfile::tempdir().unwrap();
        for replace in [false, true] {
            let path = d.path().join("record");
            let file = private(d.path(), b"new").unwrap();
            let held = fs::OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(file.path())
                .unwrap();
            let release = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                drop(held);
            });
            store(file, &path, replace).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"new");
            release.join().unwrap();
            fs::remove_file(path).unwrap();
        }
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
            assert!(
                plain_start(&args, || panic!("must not inspect records"))
                    .0
                    .is_none()
            );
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
        fs::write(record_dir(&cfg), b"occupied").unwrap();
        let mut called = false;
        handoff(
            &cfg,
            "2",
            Some((d.path().join("file"), "view".into())),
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
        let mut record = read(p, claim_deadline()).unwrap();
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
        assert_eq!(
            pending.0.as_ref().unwrap().metadata().unwrap().mode() & 0o777,
            0o600
        );
        fs::set_permissions(
            pending.0.as_ref().unwrap(),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        pending.accepted();
        assert!(take(&dir, "app", "2", false).is_empty());
    }

    #[test]
    fn old_release_lock_cannot_delay_restore() {
        let d = tempfile::tempdir().unwrap();
        let cfg = review_config(d.path());
        let dir = record_dir(&cfg);
        prepare(&dir, "app", "2", &d.path().join("doc"), "")
            .unwrap()
            .accepted();
        let held = scan_lock(&dir, "app", "1").unwrap();
        assert!(startup(&cfg, false).is_some());
        drop(held);
        assert!(startup(&cfg, false).is_none());
    }

    /// A slow disk, or a drive that is offline for now, costs no document.
    #[test]
    fn a_slow_document_waits_for_the_next_plain_start() {
        let d = tempfile::tempdir().unwrap();
        let doc = d.path().join("doc");
        let pending = prepare(d.path(), "app", "2", &doc, "view").unwrap();
        let path = pending.0.as_ref().unwrap();
        let record = read(path, claim_deadline()).unwrap();
        let created = record.created;
        assert!(claim(path));
        let slow = |path: &Path| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            path.symlink_metadata()
        };
        let start = std::time::Instant::now();
        assert_eq!(
            probed_documents(d.path(), vec![record], slow),
            (Vec::new(), true)
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
        scan(d.path(), "app", "2", claim_deadline(), |_, _, r| {
            assert_eq!(r.created, created);
        });
        let saved = take(d.path(), "app", "2", false);
        assert_eq!(saved, [(doc, "view".to_owned())]);
        assert!(take(d.path(), "app", "2", false).is_empty());
    }

    #[test]
    fn damaged_notice_once() {
        let d = tempfile::tempdir().unwrap();
        let cfg = review_config(d.path());
        let p = prepare(&record_dir(&cfg), "app", "2", &d.path().join("file"), "").unwrap();
        fs::write(p.0.as_ref().unwrap(), b"{").unwrap();
        p.accepted();
        assert_eq!(restore(&cfg), (None, true));
        assert_eq!(restore(&cfg), (None, false));
    }

    #[test]
    fn held_release_does_not_replay() {
        let d = tempfile::tempdir().unwrap();
        let cfg = review_config(d.path());
        let dir = record_dir(&cfg);
        prepare(&dir, "app", "2", &d.path().join("doc"), "")
            .unwrap()
            .accepted();
        let held = scan_lock(&dir, "app", "2").unwrap();
        assert_eq!(restore(&cfg), (None, true));
        drop(held);
        assert!(startup(&cfg, false).is_none());
    }

    #[test]
    fn optional_view_does_not_cost_a_document() {
        let d = tempfile::tempdir().unwrap();
        let cfg = review_config(d.path());
        let path = d.path().join("doc");
        handoff(
            &cfg,
            "2",
            Some((path.clone(), "x".repeat(VIEW + 1))),
            || Ok(()),
        )
        .unwrap()
        .accepted();
        assert_eq!(startup(&cfg, false), Some((path, String::new())));
    }
    #[test]
    #[cfg(windows)]
    fn private_before_and_after_publish() {
        let d = tempfile::tempdir().unwrap();
        let file = private_file(d.path()).unwrap();
        assert!(private_acl(file.as_file()));
        let saved = prepare(d.path(), "app", "2", &d.path().join("doc"), "").unwrap();
        assert!(private_acl(
            &fs::File::open(saved.0.as_ref().unwrap()).unwrap()
        ));
    }
    fn review_config(dir: &Path) -> super::super::UpdateConfig {
        super::super::UpdateConfig::with_dirs(
            "app",
            "app",
            "2",
            "https://example.org",
            [0; 32],
            dir.join("bin"),
            dir.into(),
        )
    }
    #[test]
    fn cancelled_then_retried() {
        let d = tempfile::tempdir().unwrap();
        let cfg = review_config(d.path());
        let tick = now();
        for label in ["cancelled", "current"] {
            fs::write(d.path().join(label), b"document").unwrap();
            let pending = handoff(
                &cfg,
                "2",
                Some((d.path().join(label), label.into())),
                || Ok(()),
            )
            .unwrap();
            // Force both records into the same second, even on slow runners.
            let path = pending.1[0].0.as_ref().unwrap();
            let mut record = read(path, claim_deadline()).unwrap();
            record.created = tick;
            fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
            pending.accepted();
        }
        // On a busy machine it may take the next plain start.
        let mut saved = take(&record_dir(&cfg), "app", "2", false);
        saved.extend(take(&record_dir(&cfg), "app", "2", false));
        assert_eq!(saved, [(d.path().join("current"), "current".into())]);
    }
    #[cfg(windows)]
    fn deny_delete(path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
            .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn claim_retries_after_sharing_violation() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let doc = dir.join("current");
        let pending = prepare(dir, "app", "2", &doc, "view").unwrap();
        let path = pending.0.clone().unwrap();
        pending.accepted();
        let mut held = Some(deny_delete(&path));
        let mut restored = Vec::new();
        scan(dir, "app", "2", claim_deadline(), |p, _, r| {
            let dest = p.with_extension("claimed");
            let result = retry_busy(claim_deadline(), || {
                let result = fs::rename(p, &dest);
                if held.take().is_some() {
                    assert_eq!(result.as_ref().unwrap_err().raw_os_error(), Some(32));
                }
                result
            });
            if result.is_ok() {
                restored.push((r.path, r.view));
            }
        });
        assert_eq!(restored, vec![(doc, "view".into())]);
        assert!(take(dir, "app", "2", false).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn busy_record_survives_until_the_next_plain_start() {
        let d = tempfile::tempdir().unwrap();
        let cfg = review_config(d.path());
        let doc = d.path().join("current");
        let pending = prepare(&record_dir(&cfg), "app", "2", &doc, "view").unwrap();
        let held = deny_delete(pending.0.as_ref().unwrap());
        pending.accepted();
        assert_eq!(dispatch(&cfg, |_| unreachable!()), (None, true));
        drop(held);
        assert!(startup(&cfg, true).is_none());
        assert_eq!(startup(&cfg, false), Some((doc, "view".into())));
        assert!(startup(&cfg, false).is_none());
    }

    // Nobody else may even read the file. It must not count as damaged.
    #[cfg(windows)]
    #[test]
    fn unreadable_record_survives_until_the_next_plain_start() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = tempfile::tempdir().unwrap();
        let cfg = review_config(d.path());
        let doc = d.path().join("current");
        let pending = prepare(&record_dir(&cfg), "app", "2", &doc, "view").unwrap();
        // FILE_SHARE_DELETE: reading fails while removing would succeed.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(4)
            .open(pending.0.as_ref().unwrap())
            .unwrap();
        pending.accepted();
        let start = std::time::Instant::now();
        assert_eq!(dispatch(&cfg, |_| unreachable!()), (None, true));
        assert!(start.elapsed() >= std::time::Duration::from_millis(900));
        drop(held);
        assert_eq!(startup(&cfg, false), Some((doc, "view".into())));
        assert!(startup(&cfg, false).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn busy_cancelled_attempt_cannot_join_the_new_windows() {
        let d = tempfile::tempdir().unwrap();
        let cfg = review_config(d.path());
        let dir = record_dir(&cfg);
        let doc = d.path().join("doc");
        fs::write(&doc, b"file").unwrap();
        let publish =
            |view: &str| handoff(&cfg, "2", Some((doc.clone(), view.into())), || Ok(())).unwrap();
        let cancelled = publish("cancelled");
        let held = deny_delete(cancelled.1[0].0.as_ref().unwrap());
        cancelled.accepted();
        publish("new").accepted();
        drop(held);
        assert_eq!(take(&dir, "app", "2", false), [(doc, "new".into())]);
        assert!(take(&dir, "app", "2", false).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn only_a_failed_child_claim_is_available_to_a_later_start() {
        let d = tempfile::tempdir().unwrap();
        let cfg = review_config(d.path());
        let dir = record_dir(&cfg);
        let doc = d.path().join("doc");
        let pending = prepare(&dir, "app", "2", &doc, "B").unwrap();
        let path = dir.join(format!("child-{:032x}.json", 1));
        fs::rename(pending.0.as_ref().unwrap(), &path).unwrap();
        pending.accepted();
        assert!(take(&dir, "app", "2", false).is_empty());
        let held = deny_delete(&path);
        assert_eq!(restore_child(&cfg, &path), (None, true));
        drop(held);
        assert_eq!(take(&dir, "app", "2", false), [(doc, "B".into())]);
        assert!(take(&dir, "app", "2", false).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn busy_attempt_marker_never_blocks_setup_or_replays_the_previous_view() {
        let d = tempfile::tempdir().unwrap();
        let cfg = review_config(d.path());
        let dir = record_dir(&cfg);
        let doc = d.path().join("doc");
        let first = handoff(&cfg, "2", Some((doc.clone(), "old".into())), || Ok(())).unwrap();
        let record = deny_delete(first.1[0].0.as_ref().unwrap());
        first.accepted();
        let marker = deny_delete(&attempt_path(&dir, "app", "2"));
        let mut ran = false;
        handoff(&cfg, "2", Some((doc.clone(), "new".into())), || {
            ran = true;
            Ok(())
        })
        .unwrap()
        .accepted();
        assert!(ran);
        drop((marker, record));
        assert!(take(&dir, "app", "2", false).is_empty());
        handoff(&cfg, "2", Some((doc.clone(), "retry".into())), || Ok(()))
            .unwrap()
            .accepted();
        assert_eq!(take(&dir, "app", "2", false), [(doc, "retry".into())]);
        assert!(take(&dir, "app", "2", false).is_empty());
    }

    #[test]
    fn damaged_before_valid() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        for i in 0..MAX_SCAN {
            fs::write(dir.join(format!("{PREFIX}{i:032x}.json")), b"{").unwrap();
        }
        prepare(dir, "app", "2", &dir.join("good"), "")
            .unwrap()
            .accepted();
        assert_eq!(take(dir, "app", "2", false).len(), 1);
        assert!(!dir.join(format!("{PREFIX}{:032x}.json", 0)).exists());
    }
    #[cfg(windows)]
    #[test]
    fn per_user_staging() {
        let dir = super::super::default_staging_dir("Example").unwrap();
        let base = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
        assert_eq!(
            record_dir(&review_config(&dir)),
            base.join("Example/updates/reopen")
        );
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
            assert_eq!(
                root.join("reopen")
                    .read_dir()
                    .unwrap()
                    .flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                    .count(),
                1
            );
            Err(super::super::UpdateError::Io("failed".into()))
        });
        assert!(failed.is_err());
        drop(launch());
        assert!(startup(&cfg, false).is_none());
        drop(launch().after_launch(true));
        launch().accepted();

        let (restored, failed) = dispatch(&cfg, |_| panic!("cancelled attempt survived"));
        assert!(!failed);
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
        let mut r = read(&entry.path(), claim_deadline()).unwrap();
        let proof = std::mem::take(&mut r.network_proof);
        assert!(!allowed(&r));
        r.path = PathBuf::from(r"C:\CON");
        assert!(!allowed(&r));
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
                created: now() - EXPIRY - 1,
                attempt: None,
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
    }
}
