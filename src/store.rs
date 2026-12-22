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

impl Document {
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
            if error.kind() == io::ErrorKind::AlreadyExists {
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
        .prefix("Maktab-recovery-")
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
    prepare(path, tmp.as_file())?;
    step("replace")?;
    if Version::read(path)? != *old {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    step("after-check")?;
    // Disarm tempfile cleanup before the exchange. After it, the temporary
    // name may be the only remaining copy of somebody else's edits.
    let (handle, staged) = tmp.keep().map_err(|e| e.error)?;
    drop(handle);
    let backup = exchange(path, &staged)?;
    let displaced = fs::read(&backup);
    let installed = fs::read(path);
    if installed.as_deref().ok() != Some(bytes) {
        return Err(io::Error::other("recovery copy retained"));
    }
    if displaced.as_deref().ok() != Some(old.bytes.as_slice()) {
        let replaced = exchange(path, &backup).map_err(|_| io::Error::other("rollback failed"))?;
        if displaced.is_ok()
            && fs::read(path).ok() == displaced.ok()
            && fs::read(&replaced).as_deref().ok() == Some(bytes)
        {
            let _ = fs::remove_file(replaced);
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        return Err(io::Error::other("verify recovery copy"));
    }
    let _ = fs::remove_file(backup);
    #[cfg(unix)]
    let _ = fs::File::open(folder).and_then(|f| f.sync_all());
    Ok(())
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

#[cfg(windows)]
fn prepare(path: &Path, _file: &fs::File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    let old = fs::File::open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: old is live, and info is valid writable storage.
    if unsafe { GetFileInformationByHandle(old.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.nNumberOfLinks != 1 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

#[cfg(windows)]
fn exchange(path: &Path, staged: &Path) -> io::Result<PathBuf> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::*;
    let mut name = staged.as_os_str().to_owned();
    name.push(".previous");
    let backup = PathBuf::from(name);
    if backup.try_exists()? {
        return Err(io::Error::other("backup already exists"));
    }
    let flags = path.metadata()?.file_attributes()
        & (FILE_ATTRIBUTE_HIDDEN
            | FILE_ATTRIBUTE_SYSTEM
            | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED
            | FILE_ATTRIBUTE_ARCHIVE);
    let new = wide(staged);
    // SAFETY: all names are nul terminated and live for the calls. Reserved pointers are null.
    unsafe {
        if flags != 0 && SetFileAttributesW(new.as_ptr(), flags) == 0 {
            return Err(io::ErrorKind::Unsupported.into());
        }
        if ReplaceFileW(
            wide(path).as_ptr(),
            new.as_ptr(),
            wide(&backup).as_ptr(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        ) == 0
        {
            let e = io::Error::last_os_error();
            if backup.exists() {
                if !path.exists() {
                    let _ = fs::rename(&backup, path);
                }
                return Err(io::Error::other("verify recovery copy"));
            }
            if matches!(e.raw_os_error(), Some(32 | 33)) {
                return Err(e);
            }
            return Err(io::ErrorKind::Unsupported.into());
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
                    fs::write(&p, b"two")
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
            .share_mode(1)
            .open(&path)
            .unwrap();
        assert!(publish(&old, b"new", |_| true, |_| Ok(())).is_err());
        drop(lock);
        assert_eq!(fs::read(path).unwrap(), b"one");
    }
}
