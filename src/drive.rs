// SPDX-License-Identifier: MPL-2.0
//! What a drive can really do on macOS.
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Whether the drive of a file or folder that is there swaps two names. The
/// driver for FAT32 says that it did, but lets one replace the other, so only
/// the drives of macOS itself are trusted: not USB sticks or network folders.
pub(crate) fn swaps_names(path: &Path) -> bool {
    matches!(kind(path).as_deref(), Some("apfs" | "hfs"))
}

/// The file system, such as `apfs`, `msdos` or `smbfs`.
pub(crate) fn kind(path: &Path) -> Option<String> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: all zeros is a valid value, the name ends in a zero, and both
    // live for the call.
    let (done, about) = unsafe {
        let mut about: libc::statfs = std::mem::zeroed();
        (libc::statfs(path.as_ptr(), &mut about), about)
    };
    let name = about.f_fstypename.iter().take_while(|c| **c != 0);
    (done == 0).then(|| name.map(|c| char::from(*c as u8)).collect())
}
