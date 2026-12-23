// SPDX-License-Identifier: MPL-2.0
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct Document {
    current: Option<Version>,
    confirmed: Option<Version>,
    imported: bool,
}

#[derive(PartialEq)]
struct Version {
    path: PathBuf,
    bytes: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub enum Stop {
    Ask(String),
    Failed,
    Copy(String),
}

impl Version {
    fn read(path: &Path) -> io::Result<Self> {
        let path = fs::canonicalize(path)?;
        let bytes = fs::read(&path)?;
        Ok(Self { path, bytes })
    }
}

/// A stable per-document prefix keeps recovery copies discoverable across
/// launches without lengthening a near-limit original name.
fn recovery_prefix(path: &Path) -> String {
    let id = path
        .file_name()
        .unwrap_or_default()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
        });
    format!("Maktab-recovery-{id:016x}-")
}

// Never clean up a name alone. A sync client can reuse a staging or
// backup name while the editor is validating it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId(u64, u64, u64);

fn identity(file: &fs::File) -> io::Result<FileId> {
    #[cfg(windows)]
    {
        let info = file_info(file)?;
        Ok(FileId(
            u64::from(info.dwVolumeSerialNumber),
            u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
            u64::from(info.nFileSizeHigh) << 32 | u64::from(info.nFileSizeLow),
        ))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = file.metadata()?;
        Ok(FileId(m.dev(), m.ino(), m.len()))
    }
}

// Only backups already verified as the previous version qualify. A lock
// held by an indexer must not turn a successful save into crash recovery.
static PENDING: std::sync::Mutex<std::collections::BTreeMap<PathBuf, FileId>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn pending_backup(path: &Path) -> bool {
    let Ok(mut pending) = PENDING.lock() else {
        return false;
    };
    let Some(id) = pending.get(path) else {
        return false;
    };
    let Ok(file) = fs::File::open(path) else {
        return true;
    };
    if identity(&file).ok() != Some(*id) {
        pending.remove(path);
        return false;
    }
    if fs::remove_file(path).is_ok() {
        pending.remove(path);
    }
    true
}

#[derive(Debug)]
struct Displaced(PathBuf);
impl std::fmt::Display for Displaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "another version saved at {}", self.0.display())
    }
}
impl std::error::Error for Displaced {}

impl Document {
    pub fn recovery_files(&self) -> Vec<PathBuf> {
        let Some(current) = &self.current else {
            return Vec::new();
        };
        let Some(folder) = current.path.parent() else {
            return Vec::new();
        };
        let prefix = recovery_prefix(&current.path);
        let mut files: Vec<_> = fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                e.file_name().to_string_lossy().starts_with(&prefix)
                    && e.file_type().is_ok_and(|t| t.is_file())
            })
            .map(|e| e.path())
            .filter(|p| !pending_backup(p))
            .collect();
        files.sort_by_key(|p| match p.extension().and_then(|s| s.to_str()) {
            Some("transfer") => 0,
            Some("previous") => 2,
            _ => 1,
        });
        files
    }

    /// A surgical save kept source-only parts. Retain the new baseline for
    /// the next edit, including a later edit requiring a lossy rebuild.
    pub fn keep_source(&mut self) {
        self.imported = self.current.is_some();
    }

    pub fn imported(&self) -> bool {
        self.imported
    }
    pub fn from_input(path: &Path, bytes: Vec<u8>) -> Self {
        Self {
            current: fs::canonicalize(path)
                .ok()
                .map(|path| Version { path, bytes }),
            imported: true,
            confirmed: None,
        }
    }
    /// Original parser input, only until the first successful save.
    pub fn input(&self) -> Option<&[u8]> {
        self.current
            .as_ref()
            .filter(|_| self.imported)
            .map(|v| v.bytes.as_slice())
    }

    pub fn recovery_notice(&self, rtl: bool) -> Option<String> {
        if self.current.is_some()
            && let Some(copy) = self.recovery_files().first()
        {
            let name = copy.file_name().unwrap_or_default().to_string_lossy();
            return Some(if rtl {
                format!(
                    "وجدنا نسخة استرداد بجوار الملف. افتح \u{2068}{name}\u{2069} لمراجعتها أو احفظ نسخة جديدة."
                )
            } else {
                format!(
                    "A recovery copy is beside this file. Open {name} to review it or save a new copy."
                )
            });
        }
        None
    }

    pub fn save(
        &mut self,
        path: &Path,
        bytes: Vec<u8>,
        loss: &str,
        rtl: bool,
        replace: bool,
        verify: impl FnOnce(&[u8]) -> bool,
    ) -> Result<(), Stop> {
        let now = Version::read(path).map_err(|_| Stop::Failed)?;
        // Claim the name before inspecting recovery files. Otherwise a second
        // window can mistake an active transaction for an interrupted one.
        #[cfg(windows)]
        let _claim = claim(&now.path).map_err(|e| {
            if matches!(e.raw_os_error(), Some(5 | 32 | 80 | 183)) {
                Stop::Ask(
                    if rtl {
                        "جارٍ حفظ الملف في نافذة أخرى. أعد المحاولة لمراجعة التغييرات."
                    } else {
                        "The file is changing in another window. Try again to review the changes."
                    }
                    .into(),
                )
            } else {
                Stop::Failed
            }
        })?;
        if let Some(notice) = self.recovery_notice(rtl) {
            return Err(Stop::Copy(notice));
        }
        let approved = replace && self.confirmed.as_ref() == Some(&now);
        self.confirmed = None;
        if !approved {
            let mut warning = String::new();
            if self.current.as_ref() != Some(&now) {
                warning.push_str(if rtl {"تغيّر الملف على القرص منذ فتحه. سيؤدي استبداله إلى فقدان التغييرات الأخرى. "} else {"The file changed on disk since you opened it. Replacing it will discard the other changes. "});
            }
            warning.push_str(loss);
            if !warning.is_empty() {
                self.confirmed = Some(now);
                return Err(Stop::Ask(warning));
            }
        }
        if let Err(error) = publish(&now, &bytes, verify, |_| Ok(())) {
            if let Some(other) = error.get_ref().and_then(|e| e.downcast_ref::<Displaced>()) {
                let name = other.0.file_name().unwrap_or_default().to_string_lossy();
                return Err(Stop::Copy(if rtl {
                    format!(
                        "حُفظ عملك. تغيّر الملف أثناء الحفظ، فاحتفظنا بالتغييرات الأخرى بجواره في \u{2068}{name}\u{2069}."
                    )
                } else {
                    format!(
                        "Your work was saved. The file changed during saving. The other version is beside it in {name}."
                    )
                }));
            }
            if error.kind() == io::ErrorKind::NotFound
                && let Some(copy) = self.recovery_files().first()
            {
                let name = copy.file_name().unwrap_or_default().to_string_lossy();
                return Err(Stop::Copy(if rtl {
                    format!(
                        "حُذف الملف أثناء الحفظ. تجد عملك في نسخة الاسترداد \u{2068}{name}\u{2069} بجواره."
                    )
                } else {
                    format!(
                        "The file was deleted during saving. Your work is in {name} in the same folder."
                    )
                }));
            }
            if path.metadata().is_ok_and(|m| m.permissions().readonly()) {
                return Err(Stop::Copy(
                    if rtl {
                        "الملف للقراءة فقط. احفظ نسخة."
                    } else {
                        "The file is read-only. Save a copy."
                    }
                    .into(),
                ));
            }
            if matches!(
                error.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::WouldBlock
            ) {
                self.confirmed = Version::read(path).ok();
                return Err(Stop::Ask(
                    if rtl {
                        "تغيّر الملف أثناء الحفظ. هل تريد استبدال التغييرات الأخرى؟"
                    } else {
                        "The file changed during saving. Replace the other changes?"
                    }
                    .into(),
                ));
            }
            #[cfg(windows)]
            if matches!(error.raw_os_error(), Some(32 | 33)) {
                return Err(Stop::Copy(
                    if rtl {
                        "أغلق الملف في البرنامج الآخر أو احفظ نسخة."
                    } else {
                        "Close the file in the other program or save a copy."
                    }
                    .into(),
                ));
            }
            if error.kind() == io::ErrorKind::Unsupported {
                return Err(Stop::Copy(if rtl {"للملف روابط أخرى أو خصائص لا يمكن الاحتفاظ بها هنا. احفظ نسخة."}else{"This file has other links or properties that cannot be kept here. Save a copy."}.into()));
            }
            if error.kind() == io::ErrorKind::Other {
                return Err(Stop::Copy(if rtl {"تعذّر التحقق من الحفظ. ابحث عن نسخة الاسترداد بجوار الملف قبل المتابعة."}else{"Could not verify the save. Check for a recovery file beside the document before continuing."}.into()));
            }
            return Err(Stop::Failed);
        }
        self.saved(now.path, bytes);
        Ok(())
    }

    pub fn saved(&mut self, path: PathBuf, bytes: Vec<u8>) {
        let path = fs::canonicalize(&path).unwrap_or(path);
        self.current = Some(Version { path, bytes });
        self.imported = false;
        self.confirmed = None;
    }
}

pub fn failure(rtl: bool) -> &'static str {
    if rtl {
        "تعذّر الحفظ. تحقق من أن الملف موجود وقابل للكتابة، وأغلقه في البرامج الأخرى أو احفظ نسخة."
    } else {
        "Could not save. Check that the file is still there and writable. Close it in other programs or save a copy."
    }
}

fn publish(
    old: &Version,
    bytes: &[u8],
    verify: impl FnOnce(&[u8]) -> bool,
    mut step: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    let path = &old.path;
    let permissions = fs::metadata(path)?.permissions();
    if permissions.readonly() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let file = fs::OpenOptions::new().write(true).open(path)?;
    #[cfg(unix)]
    file.try_lock().map_err(io::Error::from)?;
    #[cfg(not(unix))]
    drop(file);
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut tmp = tempfile::Builder::new()
        .prefix("Maktab-working-")
        .tempfile_in(folder)?;
    step("write")?;
    tmp.write_all(bytes)?;
    step("flush")?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    step("check")?;
    let disk = fs::read(tmp.path())?;
    if disk != bytes || !verify(&disk) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    tmp.as_file().set_permissions(permissions)?;
    // Advertise only fully verified copies. A concurrent save may still
    // be writing or validating its working file.
    let suffix = tmp.path().file_name().unwrap().to_string_lossy();
    let staged = folder.join(format!(
        "{}{}",
        recovery_prefix(path),
        suffix.trim_start_matches("Maktab-working-")
    ));
    let staged_id = identity(tmp.as_file())?;
    drop(tmp.persist_noclobber(&staged).map_err(|e| e.error)?);
    let (file, backup) = match (|| -> io::Result<_> {
        prepare(path, &fs::File::open(&staged)?)?;
        step("replace")?;
        #[cfg(windows)]
        let file = deny_writers(path)?;
        if Version::read(path)? != *old {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        step("after-check")?;
        if Version::read(path)? != *old {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if path.metadata()?.permissions().readonly() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        single_link(&file)?;
        single_link(&fs::File::open(path)?)?;
        step("staged")?;
        let backup = exchange(path, &staged)?;
        Ok((file, backup))
    })() {
        Ok(pair) => pair,
        Err(e) => {
            if matches!(path.try_exists(), Ok(false)) {
                return Err(io::ErrorKind::NotFound.into());
            }
            if fs::File::open(&staged).and_then(|f| identity(&f)).ok() == Some(staged_id) {
                let _ = fs::remove_file(staged);
            }
            return Err(e);
        }
    };
    step("exchanged")?;
    // The pathname can change even with a live handle. Check both identities.
    #[cfg(windows)]
    let displaced_guard =
        deny_writers(&backup).map_err(|_| io::Error::other("recovery copy retained"))?;
    #[cfg(unix)]
    let displaced_guard =
        fs::File::open(&backup).map_err(|_| io::Error::other("recovery copy retained"))?;
    let linked = single_link(&displaced_guard).is_err();
    let displaced = fs::read(&backup);
    let installed = fs::read(path);
    if installed
        .as_ref()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        // The outside deletion won after the exchange. The backup contains
        // the old document, so it cannot serve as recovery for this edit.
        let mut copy = tempfile::Builder::new()
            .prefix("Maktab-working-")
            .tempfile_in(folder)?;
        copy.write_all(bytes)?;
        copy.flush()?;
        copy.as_file().sync_all()?;
        if fs::read(copy.path())? != bytes {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let name = folder.join(format!(
            "{}{}",
            recovery_prefix(path),
            copy.path().file_name().unwrap().to_string_lossy()
        ));
        copy.persist_noclobber(name).map_err(|e| e.error)?;
        if !linked && displaced.as_deref().ok() == Some(old.bytes.as_slice()) {
            let _ = fs::remove_file(backup);
        }
        return Err(io::ErrorKind::NotFound.into());
    }
    if installed.as_deref().ok() != Some(bytes) || linked {
        // Never leave an unverified installation in place. Keep unexpected
        // bytes under a recovery name rather than deleting a third party edit.
        drop(displaced_guard);
        drop(file);
        let rejected = exchange(path, &backup).map_err(|_| io::Error::other("rollback failed"))?;
        if displaced.is_err() || fs::read(path).ok() != displaced.ok() {
            return Err(io::Error::other("verify recovery copy"));
        }
        if fs::File::open(&rejected).and_then(|f| identity(&f)).ok() == Some(staged_id)
            && fs::read(&rejected).as_deref().ok() == Some(bytes)
        {
            let _ = fs::remove_file(rejected);
        }
        return Err(if linked {
            io::ErrorKind::Unsupported.into()
        } else {
            io::Error::other("verification failed; original restored")
        });
    }
    if displaced.as_deref().ok() != Some(old.bytes.as_slice()) {
        return Err(io::Error::other(Displaced(backup)));
    }
    let previous = identity(&displaced_guard)?;
    if fs::File::open(&backup).and_then(|f| identity(&f)).ok() == Some(previous)
        && fs::remove_file(&backup).is_err()
        && let Ok(mut pending) = PENDING.lock()
    {
        pending.insert(backup, previous);
    }
    #[cfg(unix)]
    let _ = fs::File::open(folder).and_then(|f| f.sync_all());
    Ok(())
}

#[cfg(windows)]
fn claim(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
    let name = recovery_prefix(path).replace("recovery", "saving");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(path.with_file_name(name))
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

#[cfg(windows)]
fn prepare(path: &Path, _file: &fs::File) -> io::Result<()> {
    single_link(&fs::File::open(path)?)
}

#[cfg(windows)]
fn deny_writers(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::*;
    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path)
}

#[cfg(unix)]
fn single_link(file: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if file.metadata()?.nlink() != 1 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

#[cfg(windows)]
fn file_info(
    old: &fs::File,
) -> io::Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: old is live, and info is valid writable storage.
    if unsafe { GetFileInformationByHandle(old.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

#[cfg(windows)]
fn single_link(old: &fs::File) -> io::Result<()> {
    if file_info(old)?.nNumberOfLinks != 1 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

#[cfg(windows)]
fn exchange(path: &Path, staged: &Path) -> io::Result<PathBuf> {
    exchange_with(path, staged, |backup| {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::*;
        let flags = path.metadata()?.file_attributes()
            & (FILE_ATTRIBUTE_HIDDEN
                | FILE_ATTRIBUTE_SYSTEM
                | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED
                | FILE_ATTRIBUTE_ARCHIVE);
        // A link made ahead of time is not the displaced version if a sync
        // client replaces the target between linking and renaming. Ask Windows
        // for the displaced file in the same operation, including on SMB.
        let new = wide(staged);
        // SAFETY: the terminated names live for each call. Reserved pointers are null.
        unsafe {
            if flags != 0 && SetFileAttributesW(new.as_ptr(), flags) == 0 {
                return Err(io::Error::last_os_error());
            }
            if ReplaceFileW(
                wide(path).as_ptr(),
                new.as_ptr(),
                wide(backup).as_ptr(),
                0,
                std::ptr::null(),
                std::ptr::null(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    })
}

#[cfg(windows)]
fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    // SAFETY: both names are terminated. Zero flags forbid replacing a
    // destination created by another writer during recovery.
    if unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn exchange_with(
    path: &Path,
    staged: &Path,
    replace: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    if path.parent() != staged.parent() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut name = staged.as_os_str().to_owned();
    name.push(".previous");
    let backup = PathBuf::from(name);
    if backup.try_exists()? {
        return Err(io::Error::other("backup already exists"));
    }
    if let Err(error) = replace(&backup) {
        // With a backup, 1175 and 1176 retain both names. On 1177 the
        // original is at the backup name. Never overwrite a newcomer.
        if error.raw_os_error() == Some(1177)
            || (backup.exists() && matches!(path.try_exists(), Ok(false)))
        {
            move_new(&backup, path)?;
            return Err(error);
        }
        if !matches!(error.raw_os_error(), Some(1 | 50 | 120)) {
            // Includes ACL and named stream merge failures.
            return Err(error);
        }
        // A few shares lack native replacement. Two same-directory moves
        // keep the actual old file, but cannot guarantee continuous name
        // visibility or merge Windows metadata like ReplaceFileW.
        move_new(path, &backup)?;
        if let Err(failure) = move_new(staged, path) {
            let _ = move_new(&backup, path);
            return Err(failure);
        }
    }
    Ok(backup)
}

#[cfg(unix)]
fn prepare(path: &Path, file: &fs::File) -> io::Result<()> {
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    let old = path.metadata()?;
    let new = file.metadata()?;
    if old.nlink() != 1
        || old.uid() != new.uid()
        || old.gid() != new.gid()
        || old.mode() != new.mode()
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the null output buffer requests only the size of the attribute list.
    #[cfg(target_os = "linux")]
    let count = unsafe { libc::listxattr(name.as_ptr(), std::ptr::null_mut(), 0) };
    #[cfg(target_os = "macos")]
    let count = unsafe { libc::listxattr(name.as_ptr(), std::ptr::null_mut(), 0, 0) };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let count = -1;
    if count != 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

#[cfg(unix)]
fn exchange(path: &Path, staged: &Path) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let a = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let b = std::ffi::CString::new(staged.as_os_str().as_bytes())?;
    // SAFETY: both absolute, terminated paths outlive the syscall.
    #[cfg(target_os = "linux")]
    let status = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    #[cfg(target_os = "macos")]
    let status = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let status = -1;
    if status != 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(staged.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn windows_partial_failures_restore_document_name() {
        for code in [1175, 1176, 1177] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            let staged = dir.path().join("new");
            fs::write(&path, b"original").unwrap();
            fs::write(&staged, b"updated").unwrap();
            let err = exchange_with(&path, &staged, |backup| {
                if code == 1177 {
                    move_new(&path, backup)?;
                }
                Err(io::Error::from_raw_os_error(code))
            })
            .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(code));
            assert_eq!(fs::read(&path).unwrap(), b"original");
            assert_eq!(fs::read(&staged).unwrap(), b"updated");
        }
    }

    #[cfg(windows)]
    #[test]
    fn unsupported_share_uses_unique_backup_and_no_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let staged = dir.path().join("stage");
        fs::write(&staged, b"updated").unwrap();
        // A newcomer wins even when it appears after the existence check.
        assert!(!path.exists());
        fs::write(&path, b"newcomer").unwrap();
        assert!(move_new(&staged, &path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"newcomer");
        let backup =
            exchange_with(&path, &staged, |_| Err(io::Error::from_raw_os_error(50))).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"updated");
        assert_eq!(fs::read(&backup).unwrap(), b"newcomer");
        let next = dir.path().join("second");
        fs::write(&next, b"last").unwrap();
        let previous =
            exchange_with(&path, &next, |_| Err(io::Error::from_raw_os_error(50))).unwrap();
        assert_ne!(previous, backup);
        assert_eq!(fs::read(previous).unwrap(), b"updated");
        assert_eq!(fs::read(backup).unwrap(), b"newcomer");
    }

    #[cfg(windows)]
    #[test]
    fn loopback_share() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().to_string_lossy();
        let Some((drive, tail)) = local.split_once(":\\") else {
            eprintln!("skipped loopback save: temporary folder has no drive letter");
            return;
        };
        let path = PathBuf::from(format!(r"\\127.0.0.1\{drive}$\{tail}\file.xlsx"));
        if let Err(e) = fs::write(&path, b"old") {
            eprintln!("skipped loopback save: administrative share unavailable ({e})");
            return;
        }
        let mut doc = Document::from_input(&path, b"old".to_vec());
        doc.save(&path, b"new".to_vec(), "", false, false, |_| true)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn delayed_backup_cleanup_does_not_block_retry() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let mut doc = Document::from_input(&path, b"old".to_vec());
        let mut hold = None;
        publish(
            &Version::read(&path).unwrap(),
            b"new",
            |_| true,
            |phase| {
                if phase == "exchanged" {
                    let backup = doc.recovery_files().pop().unwrap();
                    hold = Some(
                        fs::OpenOptions::new()
                            .read(true)
                            .share_mode(3)
                            .open(backup)?,
                    );
                }
                Ok(())
            },
        )
        .unwrap();
        doc.saved(path.clone(), b"new".to_vec());
        doc.keep_source();
        assert!(doc.recovery_notice(false).is_none());
        drop(hold);
        doc.save(&path, b"later".to_vec(), "", false, false, |_| true)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"later");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_final_check_restores_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let doc = Document::from_input(&path, b"old".to_vec());
        let result = publish(
            &Version::read(&path).unwrap(),
            b"new",
            |_| true,
            |phase| {
                if phase == "staged" {
                    fs::write(&doc.recovery_files()[0], b"bad")?;
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }

    #[test]
    fn sync_after_last_check_keeps_the_actual_displaced_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let other = dir.path().join("sync");
        fs::write(&other, b"external").unwrap();
        let err = publish(
            &Version::read(&path).unwrap(),
            b"local",
            |_| true,
            |phase| {
                if phase == "staged" {
                    fs::rename(&other, &path)?;
                }
                Ok(())
            },
        )
        .unwrap_err();
        let copy = err.get_ref().unwrap().downcast_ref::<Displaced>().unwrap();
        assert_eq!(fs::read(&copy.0).unwrap(), b"external");
        assert_eq!(fs::read(&path).unwrap(), b"local");
    }

    #[test]
    fn failed_save_does_not_remove_another_file_at_staging_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let doc = Document::from_input(&path, b"old".to_vec());
        let result = publish(
            &Version::read(&path).unwrap(),
            b"new",
            |_| true,
            |phase| {
                if phase == "replace" {
                    let incoming = dir.path().join("incoming");
                    fs::write(&incoming, b"alt")?;
                    fs::rename(incoming, &doc.recovery_files()[0])?;
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&doc.recovery_files()[0]).unwrap(), b"alt");
    }

    #[test]
    fn recovery_prefers_unfinished_transfer_over_previous_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let doc = Document::from_input(&path, b"old".to_vec());
        for ext in ["previous", "transfer"] {
            fs::write(
                dir.path()
                    .join(format!("{}test.{ext}", recovery_prefix(&path))),
                ext,
            )
            .unwrap();
        }
        assert!(
            doc.recovery_notice(false)
                .unwrap()
                .contains("test.transfer")
        );
    }

    #[cfg(windows)]
    #[test]
    fn shared_writer_cannot_be_displaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let mut writer = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let mut doc = Document::from_input(&path, b"old".to_vec());
        assert!(matches!(
            doc.save(&path, b"new".to_vec(), "", false, false, |_| true),
            Err(Stop::Copy(_))
        ));
        writer.write_all(b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
    }

    #[cfg(windows)]
    #[test]
    fn competing_window_cannot_enter_an_active_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"base").unwrap();
        let open = || Document::from_input(&path, b"base".to_vec());
        let mut second = open();
        {
            let version = Version::read(&path).unwrap();
            let _claim = claim(&version.path).unwrap();
            publish(
                &version,
                b"first",
                |_| true,
                |step| {
                    if step == "staged" {
                        // Both windows have seen the base version. The first has
                        // passed its last check and advertised a verified file.
                        // The second must not exchange it or treat it as a crash.
                        assert!(matches!(
                            second.save(&path, b"other".to_vec(), "", false, false, |_| true),
                            Err(Stop::Ask(_))
                        ));
                        assert_eq!(fs::read(&path).unwrap(), b"base");
                    }
                    Ok(())
                },
            )
            .unwrap();
        }
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert!(matches!(
            second.save(&path, b"other".to_vec(), "", false, false, |_| true),
            Err(Stop::Ask(_))
        ));
        second
            .save(&path, b"other".to_vec(), "", false, true, |_| true)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"other");
    }

    #[test]
    fn deletion_keeps_verified_work_and_names_it() {
        for phase in [
            "write",
            "flush",
            "check",
            "replace",
            "after-check",
            "staged",
            "exchanged",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            fs::write(&path, b"old").unwrap();
            let mut doc = Document::from_input(&path, b"old".to_vec());
            if phase == "check" {
                let result = doc.save(&path, b"new".to_vec(), "", false, false, |_| {
                    fs::remove_file(&path).unwrap();
                    true
                });
                let Err(Stop::Copy(message)) = result else {
                    panic!("{result:?}")
                };
                assert!(
                    message.contains(
                        doc.recovery_files()[0]
                            .file_name()
                            .unwrap()
                            .to_str()
                            .unwrap()
                    )
                );
            } else {
                publish(
                    &Version::read(&path).unwrap(),
                    b"new",
                    |_| true,
                    |step| {
                        if step == phase {
                            fs::remove_file(&path)?;
                        }
                        Ok(())
                    },
                )
                .unwrap_err();
            }
            assert_eq!(fs::read(&doc.recovery_files()[0]).unwrap(), b"new");
        }
    }

    #[test]
    fn late_read_only_is_explained_and_cleaned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let mut doc = Document::from_input(&path, b"old".to_vec());
        let original = path.metadata().unwrap().permissions();
        let result = doc.save(&path, b"new".to_vec(), "", false, false, |_| {
            let mut perms = original.clone();
            perms.set_readonly(true);
            fs::set_permissions(&path, perms).unwrap();
            true
        });
        fs::set_permissions(&path, original).unwrap();
        assert!(matches!(result,Err(Stop::Copy(text)) if text.contains("read-only")));
        assert!(doc.recovery_files().is_empty());
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }

    #[test]
    fn late_hard_link() {
        for phase in ["after-check", "exchanged"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            fs::write(&path, b"old").unwrap();
            let alias = dir.path().join("alias");
            let result = publish(
                &Version::read(&path).unwrap(),
                b"new",
                |_| true,
                |step| {
                    if step == phase {
                        let src = if phase == "exchanged" {
                            Document::from_input(&path, Vec::new())
                                .recovery_files()
                                .pop()
                                .unwrap()
                        } else {
                            path.clone()
                        };
                        fs::hard_link(src, &alias)?;
                    }
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert_eq!(fs::read(&path).unwrap(), b"old");
            assert_eq!(fs::read(&alias).unwrap(), b"old");
        }
    }

    #[test]
    fn interrupted_save() {
        const CHILD: &str = "MAKTAB_TEST_INTERRUPTED_SAVE";
        if let Some(dir) = std::env::var_os(CHILD) {
            let path = PathBuf::from(dir).join("file");
            let phase = std::env::var("MAKTAB_TEST_PHASE").unwrap();
            publish(
                &Version::read(&path).unwrap(),
                b"new",
                |_| true,
                |step| {
                    if step == phase {
                        std::process::exit(73);
                    }
                    Ok(())
                },
            )
            .unwrap();
            panic!("did not reach interruption");
        }
        for (phase, installed, other) in [("staged", b"old", b"new"), ("exchanged", b"new", b"old")]
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            fs::write(&path, b"old").unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            #[cfg(windows)]
            std::os::windows::process::CommandExt::creation_flags(&mut child, 0x08000000);
            let status = child
                .arg("interrupted_save")
                .env(CHILD, dir.path())
                .env("MAKTAB_TEST_PHASE", phase)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(73));
            assert_eq!(fs::read(&path).unwrap(), installed);
            let mut next = Document::from_input(&path, installed.to_vec());
            let copies = next.recovery_files();
            assert_eq!(copies.len(), 1);
            assert_eq!(fs::read(&copies[0]).unwrap(), other);
            assert!(matches!(
                next.save(&path, vec![0], "", false, false, |_| true),
                Err(Stop::Copy(_))
            ));
        }
    }

    #[test]
    fn after_check() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("file");
        fs::write(&p, b"one").unwrap();
        let old = Version::read(&p).unwrap();
        let err = publish(
            &old,
            b"new",
            |_| true,
            |s| {
                if s == "after-check" {
                    let other = dir.path().join("other");
                    fs::write(&other, b"two")?;
                    fs::rename(other, &p)
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(p).unwrap(), b"two");
    }

    #[test]
    fn stale_binding_and_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("file");
        fs::write(&p, b"two").unwrap();
        let mut doc = Document::from_input(&p, b"one".to_vec());
        assert!(matches!(
            doc.save(&p, vec![1], "", false, false, |_| true),
            Err(Stop::Ask(_))
        ));
        fs::hard_link(&p, dir.path().join("alias")).unwrap();
        assert!(matches!(
            doc.save(&p, vec![1], "", false, true, |_| true),
            Err(Stop::Copy(_))
        ));
        assert_eq!(fs::read(p).unwrap(), b"two");
    }

    #[cfg(windows)]
    #[test]
    fn streams_and_hidden() {
        use std::os::windows::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("file");
        fs::write(&p, b"one").unwrap();
        let created = p.metadata().unwrap().creation_time();
        let stream = dir.path().join("file:review");
        fs::write(&stream, b"annotation").unwrap();
        // SAFETY: wide returns a live nul-terminated path.
        assert_ne!(
            unsafe {
                windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(wide(&p).as_ptr(), 2)
            },
            0
        );
        publish(&Version::read(&p).unwrap(), b"new", |_| true, |_| Ok(())).unwrap();
        assert_eq!(fs::read(stream).unwrap(), b"annotation");
        assert_eq!(p.metadata().unwrap().creation_time(), created);
        assert_ne!(p.metadata().unwrap().file_attributes() & 2, 0);
    }

    #[test]
    fn errors_leave_only_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ملف");
        fs::write(&path, b"original").unwrap();
        let old = Version::read(&path).unwrap();
        for fail in ["write", "flush", "check", "replace", "reader"] {
            assert!(
                publish(
                    &old,
                    b"new",
                    |_| fail != "reader",
                    |s| if s == fail {
                        Err(io::Error::other(s.to_owned()))
                    } else {
                        Ok(())
                    }
                )
                .is_err()
            );
            assert_eq!(fs::read(&path).unwrap(), b"original");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn confirm_only_the_version_shown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ملف");
        fs::write(&path, b"one").unwrap();
        let mut doc = Document::from_input(&path, b"one".to_vec());
        let mut save = |yes| {
            let loss = if doc.imported() { "pictures" } else { "" };
            doc.save(&path, b"new".to_vec(), loss, false, yes, |_| true)
        };
        assert!(matches!(save(false),Err(Stop::Ask(s)) if s=="pictures"));
        fs::write(&path, b"two").unwrap();
        assert!(matches!(save(true),Err(Stop::Ask(s)) if s.contains("changed on disk")));
        assert_eq!(fs::read(&path).unwrap(), b"two");
        save(true).unwrap();
        save(false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn checks_again_after_validation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"one").unwrap();
        let old = Version::read(&path).unwrap();
        assert!(
            publish(
                &old,
                b"new",
                |_| {
                    fs::write(&path, b"two").unwrap();
                    true
                },
                |_| Ok(())
            )
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), b"two");
    }

    #[test]
    fn long_arabic_path_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir
            .path()
            .join("مجلد".repeat(22))
            .join("بيانات".repeat(16))
            .join("تجربة".repeat(18));
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("اختبار");
        fs::write(&path, b"one").unwrap();
        let old = Version::read(&path).unwrap();
        let original = fs::metadata(&path).unwrap().permissions();
        let mut locked = original.clone();
        locked.set_readonly(true);
        fs::set_permissions(&path, locked).unwrap();
        assert!(publish(&old, b"new", |_| true, |_| Ok(())).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"one");
        fs::set_permissions(&path, original.clone()).unwrap();
        publish(&old, b"new", |_| true, |_| Ok(())).unwrap();
        #[cfg(unix)]
        assert_eq!(fs::metadata(path).unwrap().permissions(), original);
    }

    #[cfg(unix)]
    #[test]
    fn save_through_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let link = dir.path().join("link");
        fs::write(&path, b"one").unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        Document::from_input(&link, b"one".to_vec())
            .save(&link, b"new".to_vec(), "", false, false, |_| true)
            .unwrap();
        assert!(link.is_symlink());
        assert_eq!(fs::read(path).unwrap(), b"new");
    }

    #[cfg(windows)]
    #[test]
    fn sharing_violation_leaves_original() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"one").unwrap();
        let old = Version::read(&path).unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&path)
            .unwrap();
        assert!(publish(&old, b"new", |_| true, |_| Ok(())).is_err());
        drop(lock);
        assert_eq!(fs::read(&path).unwrap(), b"one");
        let mut doc = Document::from_input(&path, b"one".to_vec());
        assert!(doc.recovery_files().is_empty());
        doc.save(&path, b"new".to_vec(), "", false, false, |_| true)
            .unwrap();
        assert_eq!(fs::read(path).unwrap(), b"new");
    }
}
