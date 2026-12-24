// SPDX-License-Identifier: MPL-2.0
//! Proof that a file in a private download folder is ours to delete.
//!
//! Before a download starts, a note in its folder says what will be fetched.
//! Once the file exists, the note gains the identity of that exact file. A
//! folder left behind by a crash or a closed window can then be cleaned later:
//! a finished file by its digest, an unfinished one by its identity. Anything
//! the note does not describe stays.

use crate::platform::{STAGE_LOCK_FILE, STAGE_MARKER_FILE, cleanup_app_stage_dir};
use maktab_kit::update::{fs_ops, install_paths::plain, owned_tree::sha256_bytes};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

/// Note about the one download a private folder is for.
pub const NOTE_FILE: &str = ".maktab-stage-download.json";
/// The six apps, and Maktab Setup's own new version.
pub const APPS: [&str; 7] = [
    "Bareed", "Nosos", "Jadawel", "Wathaeq", "Rosoom", "Shara2e7", "Maktab",
];

/// The names the updater gives an unfinished download and its record.
pub fn download_paths(app_stage: &Path, app: &str, target: &str) -> (PathBuf, PathBuf) {
    let file = if target.starts_with("windows-") {
        format!("{app}Setup-partial.exe")
    } else {
        format!("{app}-partial.tar.gz")
    };
    (
        app_stage.join(file),
        app_stage.join(format!("{app}-partial.json")),
    )
}

/// Opens a regular file without following a link in its place.
pub fn open_plain(path: &Path) -> Option<fs::File> {
    if !plain(path, false) {
        return None;
    }
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0020_0000);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    let file = options.open(path).ok()?;
    file.metadata().is_ok_and(|m| m.is_file()).then_some(file)
}

/// Tells this file from any other on the disk, also one that later takes its
/// name. `None` where the file system cannot promise that.
#[cfg(windows)]
fn identity(file: &fs::File) -> Option<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open and `info` is writable for the whole call.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    let created = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
        | u64::from(info.ftCreationTime.dwLowDateTime);
    (ok != 0 && index != 0).then(|| {
        format!(
            "{:08x}-{index:016x}-{created:016x}",
            info.dwVolumeSerialNumber
        )
    })
}

/// Tells this file from any other on the disk, also one that later takes its
/// name. `None` where the file system cannot promise that: an inode number is
/// used again after a delete, so the creation time is needed too.
#[cfg(unix)]
fn identity(file: &fs::File) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().ok()?;
    let created = meta
        .created()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(format!(
        "{:x}-{:x}-{:x}",
        meta.dev(),
        meta.ino(),
        created.as_nanos()
    ))
}

/// The open note of a running download.
pub struct Note(Option<fs::File>);

impl Note {
    /// Without a note the download still works; its leftovers just stay.
    pub fn start(
        stage: &Path,
        app: &str,
        target: &str,
        version: &str,
        sha256: &str,
        size: u64,
    ) -> Self {
        let line = json!({"app": app, "target": target, "version": version,
            "sha256": sha256, "size": size});
        let write = || -> io::Result<fs::File> {
            let mut file = fs::File::options()
                .create_new(true)
                .append(true)
                .open(stage.join(NOTE_FILE))?;
            file.write_all(format!("{line}\n").as_bytes())?;
            Ok(file)
        };
        Self(write().ok())
    }

    /// Adds the identity of the file the download writes to.
    pub fn add_file(&mut self, file: &fs::File) {
        if let (Some(note), Some(id)) = (self.0.as_mut(), identity(file)) {
            let _ = note.write_all(format!("{}\n", json!({"file": id})).as_bytes());
        }
    }
}

fn read_small(path: &Path) -> Option<Vec<u8>> {
    let file = open_plain(path)?;
    if file.metadata().ok()?.len() > 4096 {
        return None;
    }
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut io::Read::take(file, 4096), &mut bytes).ok()?;
    Some(bytes)
}

/// Removes the files the note describes. The caller holds the folder's lock.
fn remove_noted_download(stage: &Path, note: &[u8]) -> Option<()> {
    // A line cut short by a crash does not parse and proves nothing.
    let mut lines = note
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok());
    let what = lines.next()?;
    let file_id = lines
        .next()
        .and_then(|v| Some(v["file"].as_str()?.to_owned()));
    let app = APPS.into_iter().find(|app| what["app"] == **app)?;
    let sha256 = what["sha256"].as_str()?;
    let size = what["size"].as_u64()?;
    let app_stage = stage.join(app.to_ascii_lowercase());
    let (path, record) = download_paths(&app_stage, app, what["target"].as_str()?);
    if !plain(&app_stage, true) {
        return None;
    }
    {
        let _pins = fs_ops::pin_parents(&path).ok()?;
        if let Some(mut file) = open_plain(&path) {
            let length = file.metadata().ok()?.len();
            let whole = length == size
                && maktab_kit::update::verify::decode_hex(sha256)
                    .is_ok_and(|digest| fs_ops::remove_verified(&path, digest).is_ok());
            let same_file = file_id.is_some() && identity(&file) == file_id && length <= size;
            if !whole && (length == 0 || same_file) {
                let mut hash = Sha256::new();
                io::copy(&mut file, &mut hash).ok()?;
                let _ = fs_ops::remove_observed(&path, hash.finalize().into(), &file);
            }
        }
        if fs::symlink_metadata(&path).is_err()
            && let Some(bytes) = read_small(&record)
            && let Ok(saved) = serde_json::from_slice::<Value>(&bytes)
            && saved["sha256"] == what["sha256"]
            && saved["version"] == what["version"]
        {
            let _ = fs_ops::remove_verified(&record, sha256_bytes(&bytes));
        }
    }
    Some(())
}

/// Empties a private download folder of everything that is provably ours and
/// removes the folder when nothing else is in it. The caller owns `lock`, so no
/// running copy uses the folder. Returns whether the folder is gone.
pub fn clean(stage: &Path, lock: fs::File) -> bool {
    let note_path = stage.join(NOTE_FILE);
    let note = read_small(&note_path);
    if let Some(note) = &note {
        remove_noted_download(stage, note);
    }
    for app in APPS {
        cleanup_app_stage_dir(&stage.join(app.to_ascii_lowercase()));
    }
    let only_control = fs::read_dir(stage).is_ok_and(|entries| {
        entries.filter_map(Result::ok).all(|entry| {
            let name = entry.file_name();
            name == STAGE_MARKER_FILE
                || name == STAGE_LOCK_FILE
                || (name == NOTE_FILE && note.is_some())
        })
    });
    if only_control {
        let note = note.map(|bytes| (note_path, sha256_bytes(&bytes)));
        return crate::platform::remove_stage_controls(stage, note, lock);
    }
    let _ = lock.unlock();
    false
}
