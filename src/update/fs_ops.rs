// SPDX-License-Identifier: MPL-2.0
//! Small internal file-operation layer used by install, update, rollback,
//! owned-tree cleanup, and uninstall.
//!
//! In release/production builds (without `test` or `fault-injection`), every
//! function compiles directly to `std::fs::*` / platform syscalls with zero
//! overhead.
//!
//! In test builds (`#[cfg(any(test, feature = "fault-injection"))]`), a
//! thread-local fault injector can:
//! - record every mutating operation (`rename`, `remove_file`, `remove_dir`,
//!   `create_dir`, `create_dir_all`, `create_file`, `write`, `write_streamed`,
//!   `copy`, `temp_dir_in`, `open_lock`, `exchange_dirs`, `deferred_delete`,
//!   `register_app`, `switch_uninstaller`, `unregister_app`) and report total
//!   operation count `K`,
//! - simulate an instant power loss (`PowerLossFault`) at operation `N`
//!   (disabling temporary-stage Drop cleanup during unwind so the exact
//!   crashed on-disk state is preserved), or
//! - return an injected I/O error at operation `N` with specific error kinds
//!   (`Other`, `PersistentAccessDenied`, `SharingViolation`,
//!   `DiskFullPartialWrite`).

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

#[cfg(any(test, feature = "fault-injection"))]
mod inject {
    use std::{
        cell::RefCell,
        io,
        path::{Path, PathBuf},
    };

    /// Panic payload raised when a simulated power loss triggers at op `N`.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct PowerLossFault {
        pub op_index: usize,
        pub kind: &'static str,
        pub path: PathBuf,
    }

    /// Specific OS/I/O error classes injected by fault-injection tests.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum InjectedErrorKind {
        /// Generic I/O failure on op `N`.
        Other,
        /// Persistent `AccessDenied` (raw OS error 5 on Windows / `PermissionDenied`
        /// on Unix) that keeps failing on subsequent retries on the same path
        /// so settle loops exhaust cleanly.
        PersistentAccessDenied,
        /// Windows sharing violation (raw OS error 32 / `ResourceBusy` on Unix)
        /// that keeps failing on subsequent retries on the same path.
        SharingViolation,
        /// Simulates disk full AFTER writing a partial prefix to disk.
        DiskFullPartialWrite,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum FaultMode {
        /// Count operations without injecting any fault.
        RecordOnly,
        /// Both exchange and exclusive rename flags are unavailable.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        UnsupportedRenameFlags(i32),
        /// Trigger simulated power loss right BEFORE executing 1-based op `N`.
        PowerLossAt(usize),
        /// Return a generic I/O error instead of executing 1-based op `N`.
        ErrorAt(usize),
        /// Return a specific [`InjectedErrorKind`] at 1-based op `N`.
        ErrorKindAt(usize, InjectedErrorKind),
    }

    #[derive(Default)]
    struct InjectorState {
        active: bool,
        scope_root: Option<PathBuf>,
        mode: Option<FaultMode>,
        count: usize,
        ops: Vec<(&'static str, PathBuf)>,
        power_loss_tripped: bool,
        fired: bool,
        /// When a persistent error (`PersistentAccessDenied` / `SharingViolation`)
        /// triggers on a path, keep failing retries on that same path so retry
        /// loops genuinely exhaust instead of succeeding on attempt 2.
        persistent_err: Option<(PathBuf, InjectedErrorKind)>,
    }

    thread_local! {
        static STATE: RefCell<InjectorState> = RefCell::new(InjectorState::default());
    }

    /// Guard that installs a thread-local fault injector for operations inside
    /// `scope_root` (or all paths if `None`) and restores clean state on drop.
    pub struct FaultGuard;

    impl FaultGuard {
        pub fn install(scope_root: Option<PathBuf>, mode: FaultMode) -> Self {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.active = true;
                st.scope_root = scope_root;
                st.mode = Some(mode);
                st.count = 0;
                st.ops.clear();
                st.power_loss_tripped = false;
                st.fired = false;
                st.persistent_err = None;
            });
            Self
        }

        pub fn count(&self) -> usize {
            STATE.with(|s| s.borrow().count)
        }

        pub fn fired(&self) -> bool {
            STATE.with(|s| s.borrow().fired)
        }

        pub fn ops(&self) -> Vec<(&'static str, PathBuf)> {
            STATE.with(|s| s.borrow().ops.clone())
        }
    }

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            STATE.with(|s| {
                *s.borrow_mut() = InjectorState::default();
            });
        }
    }

    /// Returns `true` while unwinding from a simulated power loss so stage
    /// `Drop` guards do not clean up crash state (faithfully modelling SIGKILL
    /// / sudden power cut).
    pub fn is_power_loss_active() -> bool {
        STATE.with(|s| s.borrow().power_loss_tripped)
    }

    /// Returns `true` while a `FaultGuard` is installed on the current thread.
    pub fn is_fault_guard_active() -> bool {
        STATE.with(|s| s.borrow().active)
    }

    fn make_io_error(
        kind: InjectedErrorKind,
        n: usize,
        op: &'static str,
        path: &Path,
    ) -> io::Error {
        match kind {
            InjectedErrorKind::Other => io::Error::other(format!(
                "injected fs fault at op #{n} ({op} {})",
                path.display()
            )),
            InjectedErrorKind::PersistentAccessDenied => {
                #[cfg(windows)]
                {
                    io::Error::from_raw_os_error(5)
                }
                #[cfg(not(windows))]
                {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "injected access denied at op #{n} ({op} {})",
                            path.display()
                        ),
                    )
                }
            }
            InjectedErrorKind::SharingViolation => {
                #[cfg(windows)]
                {
                    io::Error::from_raw_os_error(32)
                }
                #[cfg(not(windows))]
                {
                    io::Error::new(
                        io::ErrorKind::ResourceBusy,
                        format!(
                            "injected sharing violation at op #{n} ({op} {})",
                            path.display()
                        ),
                    )
                }
            }
            InjectedErrorKind::DiskFullPartialWrite => io::Error::new(
                io::ErrorKind::StorageFull,
                format!("injected disk full at op #{n} ({op} {})", path.display()),
            ),
        }
    }

    /// Outcome of `before_op_detailed`: either proceed normally, perform a
    /// partial write and then return `StorageFull`, or fail immediately.
    pub enum PreOp {
        Proceed,
        PartialWriteThenStorageFull(io::Error),
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn rename_flag_error(path: &Path) -> Option<io::Error> {
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            if st.active
                && st
                    .scope_root
                    .as_ref()
                    .is_none_or(|root| path.starts_with(root))
                && let Some(FaultMode::UnsupportedRenameFlags(code)) = st.mode
            {
                st.fired = true;
                return Some(io::Error::from_raw_os_error(code));
            }
            None
        })
    }

    /// Checks and records one mutating filesystem operation.
    pub fn before_op_detailed(
        kind: &'static str,
        path: &Path,
        supports_partial_write: bool,
    ) -> io::Result<PreOp> {
        let action: Option<Result<PowerLossFault, Result<io::Error, io::Error>>> =
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                if !st.active || st.power_loss_tripped {
                    return None;
                }
                if let Some(ref root) = st.scope_root
                    && !path.starts_with(root)
                {
                    return None;
                }
                // If a persistent error already triggered on this exact path, keep
                // failing retries on it without advancing the op counter.
                if let Some((ref stuck_path, err_kind)) = st.persistent_err
                    && stuck_path == path
                {
                    let n = st.count;
                    return Some(Err(Err(make_io_error(err_kind, n, kind, path))));
                }
                st.count += 1;
                let n = st.count;
                st.ops.push((kind, path.to_path_buf()));
                match st.mode {
                    Some(FaultMode::PowerLossAt(target)) if n == target => {
                        st.power_loss_tripped = true;
                        st.fired = true;
                        Some(Ok(PowerLossFault {
                            op_index: n,
                            kind,
                            path: path.to_path_buf(),
                        }))
                    }
                    Some(FaultMode::ErrorAt(target)) if n == target => {
                        st.fired = true;
                        Some(Err(Err(make_io_error(
                            InjectedErrorKind::Other,
                            n,
                            kind,
                            path,
                        ))))
                    }
                    Some(FaultMode::ErrorKindAt(target, err_kind)) if n == target => {
                        st.fired = true;
                        if matches!(
                            err_kind,
                            InjectedErrorKind::PersistentAccessDenied
                                | InjectedErrorKind::SharingViolation
                        ) {
                            st.persistent_err = Some((path.to_path_buf(), err_kind));
                        }
                        let err = make_io_error(err_kind, n, kind, path);
                        if err_kind == InjectedErrorKind::DiskFullPartialWrite
                            && supports_partial_write
                        {
                            Some(Err(Ok(err)))
                        } else {
                            Some(Err(Err(err)))
                        }
                    }
                    _ => None,
                }
            });
        match action {
            Some(Ok(fault)) => std::panic::panic_any(fault),
            Some(Err(Ok(storage_full_err))) => {
                Ok(PreOp::PartialWriteThenStorageFull(storage_full_err))
            }
            Some(Err(Err(err))) => Err(err),
            None => Ok(PreOp::Proceed),
        }
    }

    pub fn before_op(kind: &'static str, path: &Path) -> io::Result<()> {
        let _ = before_op_detailed(kind, path, false)?;
        Ok(())
    }
}

#[cfg(any(test, feature = "fault-injection"))]
pub use inject::{FaultGuard, FaultMode, InjectedErrorKind, PowerLossFault, is_power_loss_active};

/// Returns `false` in production builds; `true` during simulated power-loss
/// unwinds in fault-injection tests so `Drop` guards preserve crash state.
#[cfg(not(any(test, feature = "fault-injection")))]
#[inline]
pub fn is_power_loss_active() -> bool {
    false
}

/// Records an external state-changing operation (such as registration,
/// shortcut update, or deferred delete) through the same fault layer.
#[inline]
pub fn record_hook(kind: &'static str, path: &Path) -> io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op(kind, path)?;
    #[cfg(not(any(test, feature = "fault-injection")))]
    let _ = (kind, path);
    Ok(())
}

/// Keep every Windows ancestor pinned without FILE_SHARE_DELETE while
/// inspecting the leaf. A known folder redirected by Windows is already
/// supplied as its actual destination by SHGetKnownFolderPath.
pub fn pin_parents(path: &Path) -> io::Result<Vec<fs::File>> {
    #[cfg(windows)]
    let mut pins = Vec::new();
    #[cfg(not(windows))]
    let pins = Vec::new();
    let absolute = std::path::absolute(path)?;
    let mut dirs: Vec<_> = absolute.ancestors().skip(1).collect();
    dirs.reverse();
    for parent in dirs {
        #[cfg(target_os = "macos")]
        if parent == Path::new("/var") || parent == Path::new("/tmp") {
            continue;
        }
        #[cfg(windows)]
        let meta = {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::*;
            let handle = fs::File::options()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .open(parent)?;
            let meta = handle.metadata()?;
            pins.push(handle);
            meta
        };
        #[cfg(not(windows))]
        let meta = fs::symlink_metadata(parent)?;
        if !meta.is_dir() || super::owned_tree::is_symlink_or_reparse(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "linked parent directory",
            ));
        }
    }
    Ok(pins)
}

fn check_digest(file: &mut fs::File, expected: [u8; 32]) -> io::Result<()> {
    use sha2::{Digest, Sha256};
    let meta = file.metadata()?;
    if !meta.is_file() || super::owned_tree::is_symlink_or_reparse(&meta) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut hash = Sha256::new();
    io::copy(file, &mut hash)?;
    if <[u8; 32]>::from(hash.finalize()) != expected {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file changed"));
    }
    Ok(())
}

/// One mutation boundary. A move always requires a vacant destination.
/// Digest-bearing deletes re-read the exact open object. Unhashed removals
/// are reserved for private staging entries, empty directories and explicitly
/// authorized data removal.
fn mutate_entry(
    from: &Path,
    to: Option<&Path>,
    expected: Option<([u8; 32], Option<&fs::File>)>,
    directory: bool,
) -> io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op(
        if to.is_some() {
            "rename"
        } else if directory {
            "remove_dir"
        } else {
            "remove_file"
        },
        from,
    )?;
    #[cfg(windows)]
    {
        use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::*;
        let _source = pin_parents(from)?;
        let _destination = to.map(pin_parents).transpose()?;
        let mut file = fs::File::options()
            .access_mode(
                DELETE
                    | FILE_READ_ATTRIBUTES
                    | if expected.is_some() {
                        FILE_READ_DATA
                    } else {
                        0
                    },
            )
            .share_mode(
                FILE_SHARE_READ
                    | FILE_SHARE_DELETE
                    | if expected.is_some() {
                        0
                    } else {
                        FILE_SHARE_WRITE
                    },
            )
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(from)?;
        if let Some((digest, observed)) = expected {
            if let Some(original) = observed
                && super::uninstall::file_id(original)? != super::uninstall::file_id(&file)?
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            check_digest(&mut file, digest)?;
        }
        let ok = if let Some(dest) = to {
            let path = std::path::absolute(dest)?;
            let units: Vec<u16> = path.as_os_str().encode_wide().collect();
            if units.contains(&0) || units.is_empty() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let bytes = units.len() * 2;
            let len = size_of::<FILE_RENAME_INFO>() + bytes;
            let mut storage = vec![0usize; len.div_ceil(size_of::<usize>())];
            let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
            // SAFETY: aligned zeroed storage includes the entire UTF-16 name.
            // Zero flags prohibit replacement. The source handle stays open.
            unsafe {
                (*info).FileNameLength = bytes as u32;
                std::ptr::copy_nonoverlapping(
                    units.as_ptr(),
                    (&raw mut (*info).FileName).cast(),
                    units.len(),
                );
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileRenameInfo,
                    info.cast(),
                    len as u32,
                )
            }
        } else {
            let meta = file.metadata()?;
            if !super::owned_tree::is_symlink_or_reparse(&meta) && meta.is_dir() != directory {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: this is the inspected handle and exact disposition layout.
            unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const disposition).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            }
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        if let Some((digest, observed)) = expected {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let mut file = fs::File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(from)?;
            if let Some(original) = observed
                && super::uninstall::file_id(original)? != super::uninstall::file_id(&file)?
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            check_digest(&mut file, digest)?;
            let a = file.metadata()?;
            let b = fs::symlink_metadata(from)?;
            if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        let Some(to) = to else {
            return if directory {
                fs::remove_dir(from)
            } else {
                fs::remove_file(from)
            };
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::unix::ffi::OsStrExt;
            let a = std::ffi::CString::new(from.as_os_str().as_bytes())?;
            let b = std::ffi::CString::new(to.as_os_str().as_bytes())?;
            #[cfg(any(test, feature = "fault-injection"))]
            if let Some(error) = inject::rename_flag_error(from) {
                return move_without_flags(from, to, &a, &b, error);
            }
            #[cfg(target_os = "macos")]
            let rc = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_EXCL) };
            #[cfg(target_os = "linux")]
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    libc::AT_FDCWD,
                    a.as_ptr(),
                    libc::AT_FDCWD,
                    b.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            if rc != 0 {
                return move_without_flags(from, to, &a, &b, io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        Err(io::ErrorKind::Unsupported.into())
    }
}

// On filesystems without exclusive rename, a directory move still cannot
// replace a file, a symlink or a populated directory. Never use plain rename
// for leaf entries: linkat with flags zero links the entry itself exclusively.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn move_without_flags(
    from: &Path,
    to: &Path,
    a: &std::ffi::CStr,
    b: &std::ffi::CStr,
    error: io::Error,
) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !exchange_unsupported(&error) {
        return Err(error);
    }
    pin_parents(from)?;
    pin_parents(to)?;
    let source = fs::symlink_metadata(from)?;
    match fs::symlink_metadata(to) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
    }
    if source.is_dir() {
        // SAFETY: both paths are NUL-terminated and live through the call.
        if unsafe { libc::renameat(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        return Ok(());
    }
    // SAFETY: zero flags do not follow the source if it is a symlink.
    if unsafe { libc::linkat(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // A crash or concurrent change may leave an extra link, never a lost file.
    for path in [from, to] {
        let current = fs::symlink_metadata(path)?;
        if (current.dev(), current.ino()) != (source.dev(), source.ino()) {
            return Err(io::Error::other("Entry changed during move"));
        }
    }
    fs::remove_file(from)
}

pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    mutate_entry(from, Some(to), None, false)
}

pub fn rename_verified(from: &Path, to: &Path, digest: [u8; 32]) -> io::Result<()> {
    mutate_entry(from, Some(to), Some((digest, None)), false)
}

pub fn remove_verified(path: &Path, expected: [u8; 32]) -> io::Result<()> {
    mutate_entry(path, None, Some((expected, None)), false)
}

/// Also require the exact file observed during this transfer, even if a
/// replacement contains identical bytes.
pub fn remove_observed(path: &Path, expected: [u8; 32], original: &fs::File) -> io::Result<()> {
    mutate_entry(path, None, Some((expected, Some(original))), false)
}

pub fn remove_file(path: &Path) -> io::Result<()> {
    mutate_entry(path, None, None, false)
}

/// Deletes a read-only file, link or empty folder without changing the
/// attribute, which a hard link elsewhere shares.
#[cfg(windows)]
pub fn remove_read_only(path: &Path) -> io::Result<()> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::*;
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("remove_file", path)?;
    let _parents = pin_parents(path)?;
    let file = fs::File::options()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let disposition = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    // SAFETY: the handle is open and this is the exact disposition layout.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn remove_dir(path: &Path) -> io::Result<()> {
    mutate_entry(path, None, None, true)
}

#[inline]
pub fn create_dir(path: &Path) -> io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("create_dir", path)?;
    fs::create_dir(path)
}

#[inline]
pub fn create_dir_all(path: &Path) -> io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("create_dir_all", path)?;
    fs::create_dir_all(path)
}

#[inline]
pub fn create_file(path: &Path) -> io::Result<fs::File> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("create_file", path)?;
    fs::File::create(path)
}

#[inline]
pub fn write(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    let bytes = contents.as_ref();
    #[cfg(any(test, feature = "fault-injection"))]
    if let inject::PreOp::PartialWriteThenStorageFull(err) =
        inject::before_op_detailed("write", path, true)?
    {
        let half = (bytes.len() / 2).max(usize::from(!bytes.is_empty()));
        let _ = fs::write(path, &bytes[..half.min(bytes.len())]);
        return Err(err);
    }
    fs::write(path, bytes)
}

/// Streams `reader` into a newly created file at `path`. Under
/// `DiskFullPartialWrite` fault injection, writes a truncated prefix to `path`
/// and then returns `io::ErrorKind::StorageFull`.
pub fn write_streamed(path: &Path, reader: &mut impl Read) -> io::Result<u64> {
    #[cfg(any(test, feature = "fault-injection"))]
    let partial_err = match inject::before_op_detailed("write_streamed", path, true)? {
        inject::PreOp::Proceed => None,
        inject::PreOp::PartialWriteThenStorageFull(err) => Some(err),
    };
    let mut file = fs::File::create_new(path)?;
    #[cfg(any(test, feature = "fault-injection"))]
    if let Some(err) = partial_err {
        let mut buf = [0u8; 64];
        let n = reader.read(&mut buf)?;
        let half = (n / 2).max(usize::from(n > 0));
        if half > 0 {
            let _ = io::Write::write_all(&mut file, &buf[..half]);
        }
        return Err(err);
    }
    io::copy(reader, &mut file)
}

#[inline]
pub fn copy(from: &Path, to: &Path) -> io::Result<u64> {
    #[cfg(any(test, feature = "fault-injection"))]
    if let inject::PreOp::PartialWriteThenStorageFull(err) =
        inject::before_op_detailed("copy", to, true)?
    {
        if let Ok(bytes) = fs::read(from) {
            let half = (bytes.len() / 2).max(usize::from(!bytes.is_empty()));
            let _ = fs::File::create_new(to)
                .and_then(|mut f| io::Write::write_all(&mut f, &bytes[..half.min(bytes.len())]));
        }
        return Err(err);
    }
    let _src = pin_parents(from)?;
    let _dst = pin_parents(to)?;
    let mut opts = fs::File::options();
    opts.read(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        &mut opts,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    );
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let mut input = opts.open(from)?;
    let meta = input.metadata()?;
    if !meta.is_file() || super::owned_tree::is_symlink_or_reparse(&meta) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut output = fs::File::create_new(to)?;
    let copied = io::copy(&mut input, &mut output)?;
    #[cfg(unix)]
    output.set_permissions(meta.permissions())?;
    Ok(copied)
}

/// Creates a persisted temporary directory inside `base` with `prefix`.
#[inline]
pub fn temp_dir_in(base: &Path, prefix: &str) -> io::Result<PathBuf> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("temp_dir_in", base)?;
    let dir = tempfile::Builder::new().prefix(prefix).tempdir_in(base)?;
    Ok(dir.keep())
}

/// Whether `path` was removed but still has its name, because another program
/// has it open. Looking it up can succeed then, but opening it cannot.
pub fn being_removed(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        fs::File::options()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .is_err_and(|e| e.raw_os_error() == Some(5))
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// A name in `base` that nothing has: `prefix` and six random characters.
pub fn vacant_name(base: &Path, prefix: &str) -> io::Result<PathBuf> {
    const LETTERS: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    for _ in 0..100 {
        let mut bytes = [0u8; 6];
        getrandom::fill(&mut bytes).map_err(|_| io::Error::other("no random name"))?;
        let suffix: String = bytes
            .iter()
            .map(|b| char::from(LETTERS[usize::from(b % 32)]))
            .collect();
        let path = base.join(format!("{prefix}{suffix}"));
        // One that cannot be looked at is there.
        if matches!(fs::symlink_metadata(&path), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            return Ok(path);
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// Opens (creating if needed) a lock file through the fault layer.
#[inline]
pub fn open_lock(path: &Path) -> io::Result<fs::File> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("open_lock", path)?;
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

/// Resolve only user-configured roots. Never canonicalize a managed child.
/// Cache the physical bases for the entire run so retargeting a home link
/// cannot redirect cleanup or recovery. An XDG folder may not exist yet.
#[cfg(unix)]
pub fn resolve_user_path(path: &Path) -> PathBuf {
    use std::sync::OnceLock;
    static BASES: OnceLock<Vec<(PathBuf, PathBuf)>> = OnceLock::new();
    let bases = BASES.get_or_init(|| {
        let mut bases: Vec<_> = [
            "HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
            "XDG_RUNTIME_DIR",
        ]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .chain(std::iter::once(std::env::temp_dir()))
        .filter(|base| base.is_absolute())
        .map(|base| {
            let physical = resolve_base(&base).unwrap_or_else(|_| base.clone());
            (base, physical)
        })
        .collect();
        bases.sort_by_key(|(base, _)| std::cmp::Reverse(base.components().count()));
        bases
    });
    resolve_under(path, bases)
}

#[cfg(unix)]
fn resolve_under(path: &Path, bases: &[(PathBuf, PathBuf)]) -> PathBuf {
    for (base, physical) in bases {
        if let Ok(rest) = path.strip_prefix(base) {
            return if rest.as_os_str().is_empty() {
                physical.clone()
            } else {
                physical.join(rest)
            };
        }
    }
    path.to_owned()
}

#[cfg(unix)]
fn resolve_base(base: &Path) -> io::Result<PathBuf> {
    for ancestor in base.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let physical = ancestor.canonicalize()?;
                return if ancestor == base {
                    Ok(physical)
                } else {
                    Ok(physical.join(base.strip_prefix(ancestor).unwrap()))
                };
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

/// Flush the verified staging tree, including its directory entry, before
/// moving a working installation. Flush link entries via their parent, never their targets.
#[cfg(unix)]
pub fn sync_staged_tree(root: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    pin_parents(root)?;
    let open_dir = |dir: &Path| {
        fs::File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)
    };
    let sync_dir = |file: fs::File| match file.sync_all() {
        Err(e)
            if e.raw_os_error().is_some_and(|code| {
                [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code)
            }) =>
        {
            Ok(())
        }
        result => result,
    };
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let handle = open_dir(&dir)?;
        for item in fs::read_dir(&dir)? {
            let item = item?;
            let kind = item.file_type()?;
            if kind.is_dir() {
                pending.push(item.path())
            } else if kind.is_file() {
                fs::File::options()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(item.path())?
                    .sync_all()?;
            } else if !kind.is_symlink() {
                return Err(io::Error::other("Unexpected special file in staged update"));
            }
        }
        sync_dir(handle)?;
    }
    sync_dir(open_dir(root.parent().ok_or(io::ErrorKind::InvalidInput)?)?)
}

/// Only capability failures permit switching to a recoverable two-move
/// commit. EPERM may be a genuine policy denial and must be propagated.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn exchange_unsupported(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        [libc::ENOSYS, libc::EINVAL, libc::EOPNOTSUPP, libc::ENOTSUP].contains(&code)
    })
}

/// Exchange two directories atomically. The current install remains
/// launchable before and after this single fault-injection boundary.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn exchange_dirs(a: &Path, b: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("exchange_dirs", a)?;
    #[cfg(any(test, feature = "fault-injection"))]
    if let Some(error) = inject::rename_flag_error(a) {
        return Err(error);
    }
    let ca = std::ffi::CString::new(a.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let cb = std::ffi::CString::new(b.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // Some drives say that they did it, and lost one of the two.
    #[cfg(target_os = "macos")]
    if !crate::drive::swaps_names(a) {
        return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
    }
    // SAFETY: both C strings remain valid throughout the exchange.
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::renamex_np(ca.as_ptr(), cb.as_ptr(), libc::RENAME_SWAP) };
    #[cfg(target_os = "linux")]
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            ca.as_ptr(),
            libc::AT_FDCWD,
            cb.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Records a deferred shell delete in the fault layer and executes `schedule`.
#[inline]
pub fn schedule_deferred_delete(path: &Path, schedule: impl FnOnce(&Path)) -> io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("deferred_delete", path)?;
    schedule(path);
    Ok(())
}

/// Sleeps `delay` between filesystem retry attempts in production; under an
/// active thread-local `FaultGuard` in fault-injection tests, skips the wall
/// sleep while still letting every retry loop run all `SETTLE_RETRIES`
/// iterations and exhaust deterministically.
#[inline]
pub fn sleep_retry(delay: std::time::Duration) {
    #[cfg(any(test, feature = "fault-injection"))]
    if inject::is_fault_guard_active() {
        return;
    }
    std::thread::sleep(delay);
}
