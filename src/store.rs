// SPDX-License-Identifier: MPL-2.0
//! Saving over the file a document was opened from.
//!
//! The new file is written beside the old one, flushed and read back, then the
//! two swap places. The old file stays until the new one is verified. After a
//! crash, [`Document::take_recovery`] offers what the save left behind.
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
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
        let path = resolve(path)?;
        let bytes = fs::read(&path)?;
        Ok(Self { path, bytes })
    }
}

/// How long one save may wait, in all its steps together, for another program to
/// let go of the file. A virus scanner or the search index needs a moment. The
/// app stands still meanwhile, so it is short.
struct Patience(Duration);

impl Patience {
    fn new() -> Self {
        Self(Duration::from_millis(800))
    }

    /// Run `attempt` again while its error is one that `held` knows. Between two
    /// attempts anything can happen to the file, so `attempt` has to look at it
    /// each time.
    fn run<T>(
        &mut self,
        held: fn(&io::Error) -> bool,
        mut attempt: impl FnMut() -> io::Result<T>,
    ) -> io::Result<T> {
        let mut since = None;
        let result = loop {
            match attempt() {
                Err(e)
                    if held(&e)
                        && since.map_or(Duration::ZERO, |s: Instant| s.elapsed()) < self.0 =>
                {
                    since.get_or_insert_with(Instant::now);
                    std::thread::sleep(Duration::from_millis(20));
                }
                result => break result,
            }
        };
        if let Some(since) = since {
            self.0 = self.0.saturating_sub(since.elapsed());
        }
        result
    }
}

/// ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION: another program has the
/// file open. Other systems replace an open file.
fn in_use(error: &io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33))
}

/// Windows may also answer a rename with ERROR_ACCESS_DENIED then.
fn in_use_or_denied(error: &io::Error) -> bool {
    in_use(error) || cfg!(windows) && error.raw_os_error() == Some(5)
}

/// Rename or replace a file, and try again for up to 0.8 s while another
/// program holds it (only on Windows). For files that an app writes by itself,
/// such as an export; [`Document::save`] and [`replace`] do it already.
/// `attempt` runs again from its start: whatever has to be true of the file
/// before it is replaced has to be checked in there, not before it.
pub fn retry_while_in_use<T>(attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    Patience::new().run(in_use_or_denied, attempt)
}

/// The file a path leads to, through any links. Some memory and virtual drives
/// cannot give a file's full name. There, links are followed by hand.
fn resolve(path: &Path) -> io::Result<PathBuf> {
    resolve_after(path, fs::canonicalize(path))
}

fn resolve_after(path: &Path, full: io::Result<PathBuf>) -> io::Result<PathBuf> {
    let error = match full {
        Err(e) if e.kind() != io::ErrorKind::NotFound => e,
        known => return known,
    };
    let mut at = std::path::absolute(path)?;
    for _ in 0..40 {
        if !fs::symlink_metadata(&at)?.file_type().is_symlink() {
            return Ok(at);
        }
        let target = fs::read_link(&at)?;
        at = match at.parent() {
            Some(folder) => folder.join(target),
            None => target,
        };
    }
    Err(error)
}

/// A stable per-document prefix keeps recovery copies discoverable across
/// launches without lengthening a near-limit original name.
fn recovery_prefix(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    // These systems find a file whatever the case of its name.
    #[cfg(any(windows, target_os = "macos"))]
    let name = std::ffi::OsString::from(name.to_string_lossy().to_lowercase());
    let id = name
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
pub(crate) struct FileId(u64, u64, u64);

pub(crate) fn identity(file: &fs::File) -> io::Result<FileId> {
    #[cfg(test)]
    if let Some(next) = tests::RENUMBERS.get() {
        tests::RENUMBERS.set(Some(next + 1));
        return Ok(FileId(0, next, file.metadata()?.len()));
    }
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
static PENDING: std::sync::Mutex<std::collections::BTreeMap<PathBuf, String>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// What tells a backup from another file that has its name later, and from the
/// same file with a change.
fn mark(file: &fs::File) -> io::Result<String> {
    let FileId(drive, number, size) = identity(file)?;
    let changed = file
        .metadata()?
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |t| t.as_nanos());
    Ok(format!("{drive:x} {number:x} {size:x} {changed:x}"))
}

/// The note beside a file that only waits to be deleted. It is for the next
/// start of the app, which must not offer that file as an interrupted save.
fn note_of(file: &Path) -> Option<PathBuf> {
    let rest = file.file_name()?.to_str()?;
    let rest = rest.strip_prefix("Maktab-recovery-")?;
    Some(file.with_file_name(format!("Maktab-working-{rest}")))
}

/// Another program holds a file that a save is done with. Delete it later.
fn delete_later(file: PathBuf, mark: Option<String>) {
    let (Some(mark), true) = (mark, file.exists()) else {
        return;
    };
    // Only a new file: a link that someone put there is not followed.
    if let Some(note) = note_of(&file) {
        let _ = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(note)
            .and_then(|mut f| f.write_all(mark.as_bytes()));
    }
    if let Ok(mut pending) = PENDING.lock() {
        pending.insert(file, mark);
    }
}

/// Delete this file if a save was done with it. True also while it is still
/// held: it is nothing to offer.
fn pending_backup(path: &Path) -> bool {
    let Ok(mut pending) = PENDING.lock() else {
        return false;
    };
    let note = note_of(path);
    let Some(noted) = pending
        .get(path)
        .cloned()
        .or_else(|| fs::read_to_string(note.as_ref()?).ok())
    else {
        return false;
    };
    let Ok(file) = fs::File::open(path) else {
        return true;
    };
    let same = mark(&file).ok() == Some(noted);
    drop(file);
    if same && fs::remove_file(path).is_err() {
        return true;
    }
    pending.remove(path);
    if let Some(note) = note {
        let _ = fs::remove_file(note);
    }
    same
}

/// The new file is in place. The version it displaced is not the one that was
/// checked, so it stays under this name.
#[derive(Debug)]
struct Displaced(PathBuf);
impl std::fmt::Display for Displaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "another version saved at {}", self.0.display())
    }
}
impl std::error::Error for Displaced {}

/// The document was deleted during the save. The new file is under this name.
#[derive(Debug)]
struct Orphaned(PathBuf);
impl std::fmt::Display for Orphaned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "document deleted; new file at {}", self.0.display())
    }
}
impl std::error::Error for Orphaned {}

/// Why a file was not replaced. It is as it was, except after
/// [`Refused::Kept`], when the new file is in place.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// Another program wrote the file since it was read.
    Changed,
    /// Another window is saving the same file.
    Busy,
    /// The file was moved or deleted before the save.
    Gone,
    /// The file or its folder may not be written.
    ReadOnly,
    /// Another program holds the file.
    InUse,
    /// No room for the new file.
    Full,
    /// Other links or properties that a replacement would lose.
    Linked,
    /// The save went through, and a version nobody had seen is kept here.
    Kept(PathBuf),
    /// The file was deleted during the save. The new version is kept here.
    Deleted(PathBuf),
    /// The new file could not be confirmed.
    Unverified,
    Failed,
}

impl Refused {
    fn of(error: &io::Error, path: &Path) -> Self {
        let inner = error.get_ref();
        if let Some(d) = inner.and_then(|e| e.downcast_ref::<Displaced>()) {
            return Self::Kept(d.0.clone());
        }
        if let Some(d) = inner.and_then(|e| e.downcast_ref::<Orphaned>()) {
            return Self::Deleted(d.0.clone());
        }
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION and
        // ERROR_USER_MAPPED_FILE.
        if cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33 | 1224)) {
            return Self::InUse;
        }
        match error.kind() {
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => Self::ReadOnly,
            _ if path.metadata().is_ok_and(|m| m.permissions().readonly()) => Self::ReadOnly,
            io::ErrorKind::NotFound => Self::Gone,
            io::ErrorKind::AlreadyExists => Self::Changed,
            io::ErrorKind::WouldBlock => Self::Busy,
            // Ours says that something would be lost. One of the system only
            // says that the drive cannot do something.
            io::ErrorKind::Unsupported if error.raw_os_error().is_none() => Self::Linked,
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::Full,
            io::ErrorKind::Other | io::ErrorKind::InvalidData => Self::Unverified,
            _ => Self::Failed,
        }
    }

    /// What happened and what to do, for the save dialog.
    pub fn message(&self, rtl: bool) -> String {
        let named = |en: &str, ar: &str, path: &Path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let name = format!("\u{2068}{name}\u{2069}");
            if rtl { ar } else { en }.replace("{}", &name)
        };
        let (en, ar) = match self {
            Self::Changed => (
                "The file changed during saving. Replace the other changes?",
                "تغيّر الملف أثناء الحفظ. هل تريد استبدال التغييرات الأخرى؟",
            ),
            Self::Busy => (
                "The file is changing in another window. Try again to review the changes.",
                "جارٍ حفظ الملف في نافذة أخرى. أعد المحاولة لمراجعة التغييرات.",
            ),
            Self::Gone => (
                "The file was moved or deleted. Save a copy to keep your work.",
                "نُقل الملف أو حُذف. احفظ نسخة للاحتفاظ بعملك.",
            ),
            Self::ReadOnly => (
                "The file or its folder is read-only. Save a copy somewhere else.",
                "الملف أو مجلده للقراءة فقط. احفظ نسخة في مكان آخر.",
            ),
            Self::InUse => (
                "Close the file in the other program or save a copy.",
                "أغلق الملف في البرنامج الآخر أو احفظ نسخة.",
            ),
            Self::Full => (
                "There is not enough space to save here. Free some space or save a copy on another drive.",
                "لا توجد مساحة كافية للحفظ هنا. وفّر مساحة أو احفظ نسخة على قرص آخر.",
            ),
            Self::Linked => (
                "This file has other links or properties that cannot be kept here. Save a copy.",
                "للملف روابط أخرى أو خصائص لا يمكن الاحتفاظ بها هنا. احفظ نسخة.",
            ),
            Self::Kept(path) => {
                return named(
                    "Your work was saved. The file changed during saving. The other version is beside it in {}.",
                    "حُفظ عملك. تغيّر الملف أثناء الحفظ، فاحتفظنا بالتغييرات الأخرى بجواره في {}.",
                    path,
                );
            }
            Self::Deleted(path) => {
                return named(
                    "The file was deleted during saving. Your work is in {} in the same folder.",
                    "حُذف الملف أثناء الحفظ. تجد عملك في {} في المجلد نفسه.",
                    path,
                );
            }
            Self::Unverified => (
                "Could not confirm the save. Save a copy to keep your work.",
                "تعذّر التحقق من الحفظ. احفظ نسخة للاحتفاظ بعملك.",
            ),
            Self::Failed => return failure(rtl).into(),
        };
        if rtl { ar } else { en }.into()
    }
}

/// Replace the file at `path` with `bytes` when `known` recognizes what it
/// holds now. For apps that keep a stamp of the opened file and not the file.
pub fn replace(
    path: &Path,
    bytes: &[u8],
    known: impl FnOnce(&[u8]) -> bool,
    verify: impl FnOnce(&[u8]) -> bool,
    rtl: bool,
) -> Result<(), Refused> {
    let mut patience = Patience::new();
    let now = patience
        .run(in_use, || Version::read(path))
        .map_err(|e| Refused::of(&e, path))?;
    if !known(&now.bytes) {
        return Err(Refused::Changed);
    }
    replace_version(&now, bytes, verify, rtl, &mut patience)
}

fn replace_version(
    now: &Version,
    bytes: &[u8],
    verify: impl FnOnce(&[u8]) -> bool,
    rtl: bool,
    patience: &mut Patience,
) -> Result<(), Refused> {
    let refused = |e: io::Error| match Refused::of(&e, &now.path) {
        Refused::Kept(path) => Refused::Kept(give_plain_name(&now.path, &path, rtl)),
        Refused::Deleted(path) => Refused::Deleted(give_plain_name(&now.path, &path, rtl)),
        other => other,
    };
    let claim = claim(&now.path).map_err(refused)?;
    if claim.exclusive() {
        sweep(&now.path);
    }
    publish_in(now, bytes, verify, |_| Ok(()), patience).map_err(refused)
}

/// Rename a kept version so that people can find it and open it with a double
/// click. When the name cannot be given, the old one still holds the version.
fn give_plain_name(document: &Path, kept: &Path, rtl: bool) -> PathBuf {
    let stem = document.file_stem().unwrap_or_default().to_string_lossy();
    let label = if rtl {
        "نسخة مستردة"
    } else {
        "recovered"
    };
    for n in 1..100 {
        let mut name = if n == 1 {
            format!("{stem} ({label})")
        } else {
            format!("{stem} ({label} {n})")
        };
        if let Some(ext) = document.extension() {
            name.push('.');
            name.push_str(&ext.to_string_lossy());
        }
        let to = document.with_file_name(name);
        if to.symlink_metadata().is_ok() {
            continue;
        }
        if move_new(kept, &to).is_ok() {
            return to;
        }
        if kept.symlink_metadata().is_err() {
            break;
        }
    }
    kept.to_owned()
}

/// Remove unfinished files of crashed saves, and checked old versions another
/// program was holding. Only called while no other window can be saving this
/// document. The age allows for clocks of shared folders.
fn sweep(path: &Path) {
    let Some(folder) = path.parent() else { return };
    let prefix = working_prefix(path);
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        pending_backup(&entry.path());
        let old = entry.metadata().is_ok_and(|m| {
            m.is_file()
                && m.modified()
                    .is_ok_and(|t| t.elapsed().is_ok_and(|age| age.as_secs() > 3600))
        });
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // A note is needed for as long as its file is there.
        let needed = folder
            .join(name.replacen("working", "recovery", 1))
            .exists();
        if old && name.starts_with(&prefix) && !needed {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn working_prefix(path: &Path) -> String {
    recovery_prefix(path).replace("recovery", "working")
}

/// Put a document back under its name when a save stopped between two moves,
/// which only drives without a real replacement need. Its name can be missing
/// then, or belong to an empty file. Call before opening.
pub fn restore_missing(path: &Path) -> bool {
    let empty = |path: &Path| path.metadata().is_ok_and(|m| m.is_file() && m.len() == 0);
    let emptied = empty(path);
    let path = if emptied {
        let Ok(path) = resolve(path) else {
            return false;
        };
        path
    } else {
        if !matches!(path.try_exists(), Ok(false)) || path.symlink_metadata().is_ok() {
            return false;
        }
        let (Some(name), Some(folder)) = (path.file_name(), path.parent()) else {
            return false;
        };
        let folder = if folder.as_os_str().is_empty() {
            Path::new(".")
        } else {
            folder
        };
        folder.join(name)
    };
    let Some(folder) = path.parent() else {
        return false;
    };
    let Ok(claim) = claim(&path) else {
        return false;
    };
    let prefix = recovery_prefix(&path);
    let previous = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|file| {
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with(&prefix)
                && name.ends_with(".previous")
                && fs::metadata(file).is_ok_and(|m| m.is_file() && m.len() > 0)
                && (!emptied || is_cut_short(file))
                // The old version of a completed save is not the document.
                && !pending_backup(file)
        })
        .max_by_key(|file| fs::metadata(file).and_then(|m| m.modified()).ok());
    let restored = previous.is_some_and(|file| {
        if emptied {
            // In one step, so that the name is never missing.
            empty(&path) && fs::rename(&file, &path).is_ok()
        } else {
            move_new(&file, &path).is_ok()
        }
    });
    #[cfg(unix)]
    if restored {
        flush_folder(folder);
    }
    drop(claim);
    restored
}

/// Whether the new file is still beside this old version: then the save never
/// gave it the name of the document. It is not so when a person or another
/// program emptied the document, nor while the save is still running.
fn is_cut_short(previous: &Path) -> bool {
    let new = previous.with_extension("");
    fs::metadata(&new).is_ok_and(|m| m.is_file()) && !active(&new)
}

/// Some drives cannot, and the files in it are there all the same.
#[cfg(unix)]
pub(crate) fn flush_folder(folder: &Path) {
    let _ = fs::File::open(folder).and_then(|f| f.sync_all());
}

/// Write a document and leave another version beside it, the way a save that
/// was cut short does. For the tests of the apps.
#[doc(hidden)]
pub fn simulate_interrupted(path: &Path, now: &[u8], other: &[u8]) -> io::Result<()> {
    fs::write(path, now)?;
    let name = format!("{}test", recovery_prefix(path));
    fs::write(path.with_file_name(name), other)
}

/// A version of the document that an interrupted save left beside it. It has a
/// plain name by the time it is offered, so it is offered only once.
#[derive(Debug)]
pub struct Recovered {
    path: PathBuf,
    id: Option<FileId>,
}

impl Recovered {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn message(&self, rtl: bool) -> String {
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        if rtl {
            format!(
                "توقف آخر حفظ لهذا الملف قبل أن يكتمل. احتفظنا بنسخة أخرى منه بجواره في \u{2068}{name}\u{2069}."
            )
        } else {
            format!(
                "The last save of this file was interrupted. Another version of it is beside it in \u{2068}{name}\u{2069}."
            )
        }
    }

    /// Delete the version, unless another file has its name by now.
    pub fn discard(&self) -> bool {
        let same = fs::File::open(&self.path).and_then(|f| identity(&f)).ok();
        self.id.is_some() && same == self.id && fs::remove_file(&self.path).is_ok()
    }
}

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
            current: resolve(path).ok().map(|path| Version { path, bytes }),
            imported: true,
            confirmed: None,
        }
    }
    /// The document of a recovery copy that was restored. The file at `path` may
    /// have changed since the copy was made: unless it still is the one with
    /// this [`stamp`](crate::recovery::stamp), the first save asks before it
    /// replaces the file. Do not take [`input`](Self::input) for what is on
    /// screen here.
    #[cfg(feature = "recovery")]
    pub fn restored(path: &Path, stamp: Option<&str>) -> Self {
        let now = Version::read(path).ok();
        let same = now.filter(|now| stamp == Some(crate::recovery::stamp(&now.bytes).as_str()));
        Self {
            // A file that no save takes for the one on disk.
            current: same.or_else(|| {
                let path = resolve(path).ok()?;
                Some(Version {
                    path,
                    bytes: Vec::new(),
                })
            }),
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

    /// What an interrupted save left beside the file, for the app to offer when
    /// it opens the document. Copies of the file as it is are removed.
    pub fn take_recovery(&self, rtl: bool) -> Option<Recovered> {
        let current = self.current.as_ref()?;
        if self.recovery_files().is_empty() {
            return None;
        }
        // The files of a save that is still running are not left over.
        let _claim = claim(&current.path).ok()?;
        let mut offered = None;
        for file in self.recovery_files() {
            if active(&file) {
                continue;
            }
            let Ok(open) = fs::File::open(&file) else {
                continue;
            };
            let id = identity(&open).ok();
            drop(open);
            // An empty one is only the name that a move had taken.
            if fs::read(&file).is_ok_and(|bytes| bytes.is_empty() || bytes == current.bytes) {
                let _ = fs::remove_file(file);
                continue;
            }
            let path = give_plain_name(&current.path, &file, rtl);
            offered.get_or_insert(Recovered { path, id });
        }
        offered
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
        let mut patience = Patience::new();
        let now = patience
            .run(in_use, || Version::read(path))
            .map_err(|e| Stop::Copy(Refused::of(&e, path).message(rtl)))?;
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
        if let Err(refused) = replace_version(&now, &bytes, verify, rtl, &mut patience) {
            let message = refused.message(rtl);
            return Err(match refused {
                Refused::Changed | Refused::Busy => {
                    self.confirmed = Version::read(path).ok();
                    Stop::Ask(message)
                }
                Refused::Failed => Stop::Failed,
                Refused::Kept(_) => {
                    // The file on disk is ours, so the next save compares with it.
                    self.current = Some(Version {
                        path: now.path,
                        bytes,
                    });
                    Stop::Copy(message)
                }
                _ => Stop::Copy(message),
            });
        }
        self.saved(now.path, bytes);
        Ok(())
    }

    pub fn saved(&mut self, path: PathBuf, bytes: Vec<u8>) {
        let path = resolve(&path).unwrap_or(path);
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

#[cfg(test)]
fn publish(
    old: &Version,
    bytes: &[u8],
    verify: impl FnOnce(&[u8]) -> bool,
    step: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    publish_in(old, bytes, verify, step, &mut Patience::new())
}

fn publish_in(
    old: &Version,
    bytes: &[u8],
    verify: impl FnOnce(&[u8]) -> bool,
    mut step: impl FnMut(&str) -> io::Result<()>,
    patience: &mut Patience,
) -> io::Result<()> {
    let path = &old.path;
    let permissions = fs::metadata(path)?.permissions();
    if permissions.readonly() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    drop(patience.run(in_use, || fs::OpenOptions::new().write(true).open(path))?);
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let working = working_prefix(path);
    let mut tmp = tempfile::Builder::new()
        .prefix(&working)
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
    // Another window that finds the new file in place must see it is not done.
    #[cfg(unix)]
    let _busy = lock(tmp.as_file().try_clone()?)?;
    #[cfg(unix)]
    keep_owner(path, tmp.as_file())?;
    tmp.as_file().set_permissions(permissions)?;
    // Advertise only fully verified copies. A concurrent save may still
    // be writing or validating its working file.
    let suffix = tmp.path().file_name().unwrap().to_string_lossy();
    let staged = folder.join(format!(
        "{}{}",
        recovery_prefix(path),
        suffix.trim_start_matches(&working)
    ));
    let staged_id = identity(tmp.as_file())?;
    // A scanner looks at new files first of all.
    let mut tmp = Some(tmp);
    drop(patience.run(in_use_or_denied, || {
        let file = tmp.take().ok_or(io::ErrorKind::NotFound)?;
        persist_new(file, &staged).map_err(|e| {
            tmp = Some(e.file);
            e.error
        })
    })?);
    // After a crash between two moves, the new file proves what happened. This
    // can be slow, so it is done before the last look at the document.
    #[cfg(unix)]
    flush_folder(folder);
    // The new file as it goes under the name of the document. Its time is
    // certain only now that it is closed.
    let mut ours = fs::File::open(&staged).and_then(|f| mark(&f)).ok();
    // Every attempt looks again whether the file is still the one that was
    // read. Nothing of ours is open between two attempts, so another program
    // can finish its own save, and then this one is refused.
    let (file, number, backup) = match patience.run(in_use_or_denied, || -> io::Result<_> {
        prepare(path, &fs::File::open(&staged)?)?;
        step("replace")?;
        #[cfg(windows)]
        let file = deny_writers(path)?;
        #[cfg(unix)]
        let file = fs::File::open(path)?;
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
        ours = Some(mark(&fs::File::open(&staged)?)?);
        let number = identity(&file).ok();
        let backup = exchange(path, &staged)?;
        Ok((file, number, backup))
    }) {
        Ok(pair) => pair,
        Err(e) => {
            if matches!(path.try_exists(), Ok(false)) && staged.exists() {
                return Err(io::Error::other(Orphaned(staged)));
            }
            match fs::File::open(&staged) {
                // Some network drives number a file anew after a rename.
                Ok(new)
                    if identity(&new).ok() == Some(staged_id)
                        || fs::read(&staged).is_ok_and(|now| now == bytes) =>
                {
                    let mark = mark(&new).ok();
                    drop(new);
                    if fs::remove_file(&staged).is_err() {
                        delete_later(staged, mark);
                    }
                }
                Ok(_) => {}
                // Held so that nobody can look at it.
                Err(_) => delete_later(staged, ours),
            }
            return Err(e);
        }
    };
    step("exchanged")?;
    // A drive that says yes to a swap and only renames has no old version left.
    // The document is saved under its name.
    #[cfg(unix)]
    if matches!(backup.try_exists(), Ok(false)) && fs::read(path).is_ok_and(|now| now == bytes) {
        flush_folder(folder);
        return Ok(());
    }
    // The pathname can change even with a live handle. Check both identities.
    #[cfg(windows)]
    let displaced_guard = patience
        .run(in_use, || deny_writers(&backup))
        .map_err(|_| io::Error::other("recovery copy retained"))?;
    #[cfg(unix)]
    let displaced_guard =
        fs::File::open(&backup).map_err(|_| io::Error::other("recovery copy retained"))?;
    let linked = single_link(&displaced_guard).is_err();
    let displaced = fs::read(&backup);
    let installed = patience.run(in_use, || fs::read(path));
    if installed
        .as_ref()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        // The outside deletion won after the exchange. The backup contains
        // the old document, so it cannot serve as recovery for this edit.
        let mut copy = tempfile::Builder::new()
            .prefix(&working)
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
            copy.path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .trim_start_matches(&working)
        ));
        persist_new(copy, &name).map_err(|e| e.error)?;
        if !linked && displaced.as_deref().ok() == Some(old.bytes.as_slice()) {
            let _ = fs::remove_file(backup);
        }
        return Err(io::Error::other(Orphaned(name)));
    }
    if installed.as_deref().ok() != Some(bytes) || linked {
        // Never leave an unverified installation in place. Keep unexpected
        // bytes under a recovery name rather than deleting a third party edit.
        let previous = mark(&displaced_guard).ok();
        // A drive may number a file anew when it gets another name. Then the
        // number does not tell whether the file in place is ours.
        let numbered = number.is_some() && identity(&displaced_guard).ok() == number;
        drop(displaced_guard);
        drop(file);
        // On Windows nobody can write it from here until it is swapped back. A
        // program that is writing it now makes this fail, and it stays too.
        let current = deny_writers(path).map_err(|_| io::Error::other("rollback failed"))?;
        if mark(&current).ok() != ours {
            // Another program saved the document after the swap. Its version
            // stays, and the save is refused like after any other change. The
            // old version goes only when a whole document is in its place: the
            // other program may have stopped halfway. Else the next opening
            // offers it.
            let mut again = Vec::new();
            let whole = (&current).read_to_end(&mut again).is_ok()
                && !again.is_empty()
                && installed.as_ref().is_ok_and(|bytes| *bytes == again);
            if whole
                && numbered
                && !linked
                && displaced.as_deref().ok() == Some(old.bytes.as_slice())
                && fs::remove_file(&backup).is_err()
            {
                delete_later(backup, previous);
            }
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let rejected = exchange(path, &backup).map_err(|_| io::Error::other("rollback failed"))?;
        drop(current);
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
    // The new file has to be on the drive before the old one goes.
    #[cfg(unix)]
    flush_folder(folder);
    let previous = identity(&displaced_guard)?;
    // Some network drives number a file anew each time. An old version that
    // stayed would be offered as unsaved work.
    let same = fs::File::open(&backup).and_then(|f| identity(&f)).ok() == Some(previous)
        || fs::read(&backup).is_ok_and(|now| now == old.bytes);
    if same && fs::remove_file(&backup).is_err() {
        // Another program holds the old version. The save is done all the same.
        delete_later(backup, mark(&displaced_guard).ok());
    }
    #[cfg(unix)]
    flush_folder(folder);
    Ok(())
}

/// Held while one window saves a document, so that no other window takes the
/// files of that save for leftovers. The system lets go of it after a crash.
struct Claim(Option<fs::File>);
impl Claim {
    /// Whether other windows really are kept out. Some drives cannot lock.
    fn exclusive(&self) -> bool {
        self.0.is_some()
    }
}

/// A program started during the save has a copy of the open file for a moment.
/// Closing ours would leave the lock with that copy, so let go of it by name.
#[cfg(unix)]
impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            let _ = file.unlock();
        }
    }
}

#[cfg(windows)]
fn claim(path: &Path) -> io::Result<Claim> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
    let name = path.with_file_name(recovery_prefix(path).replace("recovery", "saving"));
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(&name)
        .map(|file| Claim(Some(file)))
        .map_err(|e| match e.raw_os_error() {
            Some(32 | 80 | 183) => io::ErrorKind::WouldBlock.into(),
            // The other window is letting go of it, or the folder is read-only.
            Some(5) if !matches!(name.try_exists(), Ok(false)) => io::ErrorKind::WouldBlock.into(),
            _ => e,
        })
}

#[cfg(unix)]
fn claim(path: &Path) -> io::Result<Claim> {
    match fs::File::open(path) {
        Ok(file) => lock(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Claim(None)),
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
fn lock(file: fs::File) -> io::Result<Claim> {
    match file.try_lock() {
        Ok(()) => Ok(Claim(Some(file))),
        Err(fs::TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
        Err(fs::TryLockError::Error(_)) => Ok(Claim(None)),
    }
}

/// Whether a running save holds this leftover. On Windows the claim says so.
fn active(_file: &Path) -> bool {
    #[cfg(unix)]
    return fs::File::open(_file)
        .and_then(lock)
        .is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock);
    #[cfg(not(unix))]
    false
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

/// Only Windows can keep writers out.
#[cfg(unix)]
fn deny_writers(path: &Path) -> io::Result<fs::File> {
    fs::File::open(path)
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

/// Give the new file the group of the old one. Its owner cannot be changed.
#[cfg(unix)]
fn keep_owner(path: &Path, new: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let gid = match path.metadata() {
        Ok(old) => old.gid(),
        // Deleted by now: go on, so that the verified new version is kept.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if new.metadata()?.gid() != gid {
        // A failure shows in `prepare`, which compares the two files.
        let _ = std::os::unix::fs::fchown(new, None, Some(gid));
    }
    Ok(())
}

#[cfg(unix)]
fn prepare(path: &Path, new: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let file = fs::File::open(path)?;
    single_link(&file)?;
    copy_marks(&file, new)?;
    let old = file.metadata()?;
    let new = new.metadata()?;
    if old.uid() != new.uid() || old.gid() != new.gid() || old.mode() != new.mode() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

/// Tags, access lists and where a file was downloaded from.
#[cfg(target_os = "macos")]
fn copy_marks(old: &fs::File, new: &fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: both descriptors are live and a null state is allowed.
    let done = unsafe {
        libc::fcopyfile(
            old.as_raw_fd(),
            new.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
        )
    };
    if done != 0 {
        let error = io::Error::last_os_error();
        // A drive without such marks has none to lose.
        if !matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EOPNOTSUPP)) {
            return Err(io::ErrorKind::Unsupported.into());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn copy_marks(old: &fs::File, new: &fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    /// Ask for the size, then for the value. It can grow in between.
    fn read(call: impl Fn(*mut libc::c_void, usize) -> isize) -> io::Result<Vec<u8>> {
        for _ in 0..4 {
            let size = call(std::ptr::null_mut(), 0);
            if size < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut value = vec![0u8; size as usize];
            if size == 0 {
                return Ok(value);
            }
            let size = call(value.as_mut_ptr().cast(), value.len());
            if size >= 0 {
                value.truncate(size as usize);
                return Ok(value);
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ERANGE) {
                return Err(error);
            }
        }
        Err(io::ErrorKind::Unsupported.into())
    }
    let (from, to) = (old.as_raw_fd(), new.as_raw_fd());
    // SAFETY: the descriptor is live and the size is that of the buffer.
    let names = match read(|p, n| unsafe { libc::flistxattr(from, p.cast(), n) }) {
        Ok(names) => names,
        // A drive without such marks has none to lose.
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::ENOSYS)) => return Ok(()),
        Err(e) => return Err(e),
    };
    for name in names.split_inclusive(|b| *b == 0) {
        let Ok(name) = std::ffi::CStr::from_bytes_with_nul(name) else {
            continue;
        };
        // SAFETY: as above, and the name ends in a zero.
        let get = |fd| read(|p, n| unsafe { libc::fgetxattr(fd, name.as_ptr(), p, n) });
        let value = get(from)?;
        if get(to).is_ok_and(|v| v == value) {
            continue;
        }
        // SAFETY: the name ends in a zero and the value is live.
        let set =
            unsafe { libc::fsetxattr(to, name.as_ptr(), value.as_ptr().cast(), value.len(), 0) };
        if set != 0 {
            return Err(io::ErrorKind::Unsupported.into());
        }
    }
    Ok(())
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn copy_marks(_: &fs::File, _: &fs::File) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Give a finished file its name, which must be free.
fn persist_new(
    file: tempfile::NamedTempFile,
    to: &Path,
) -> Result<fs::File, tempfile::PersistError> {
    // The driver for FAT32 may say yes and replace a file all the same.
    #[cfg(target_os = "macos")]
    if !to.parent().is_some_and(crate::drive::swaps_names) {
        return persist_new_with(file, to, |file, _| {
            let error = io::Error::from_raw_os_error(libc::ENOTSUP);
            Err(tempfile::PersistError { error, file })
        });
    }
    persist_new_with(file, to, |file, to| file.persist_noclobber(to))
}

fn persist_new_with(
    file: tempfile::NamedTempFile,
    to: &Path,
    persist: impl FnOnce(tempfile::NamedTempFile, &Path) -> Result<fs::File, tempfile::PersistError>,
) -> Result<fs::File, tempfile::PersistError> {
    match persist(file, to) {
        // Memory cards can lack both the move that replaces nothing and links.
        #[cfg(unix)]
        Err(e) if e.error.kind() != io::ErrorKind::AlreadyExists => {
            match move_new(e.file.path(), to) {
                Ok(()) => Ok(e.file.into_file()),
                Err(error) => Err(tempfile::PersistError {
                    error,
                    file: e.file,
                }),
            }
        }
        done => done,
    }
}

/// A move that never writes over a file which appeared at the new name.
#[cfg(unix)]
fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => fs::remove_file(from),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        // Memory cards and some shares have no links. An empty file takes the
        // name there, which fails when there is one, and is then replaced.
        Err(_) => {
            drop(fs::File::create_new(to)?);
            fs::rename(from, to).inspect_err(|_| {
                // Only the empty file from above is ours to remove.
                if fs::metadata(to).is_ok_and(|file| file.len() == 0) {
                    let _ = fs::remove_file(to);
                }
            })
        }
    }
}

/// For drives that cannot swap two names: the old file moves aside, then the
/// new one takes its name. The old one goes back if that fails.
#[cfg(unix)]
fn exchange_by_moves(path: &Path, staged: &Path) -> io::Result<PathBuf> {
    let mut name = staged.as_os_str().to_owned();
    name.push(".previous");
    let backup = PathBuf::from(name);
    move_new(path, &backup)?;
    if let Err(failure) = move_new(staged, path) {
        let _ = move_new(&backup, path);
        return Err(failure);
    }
    Ok(backup)
}

#[cfg(unix)]
fn exchange(path: &Path, staged: &Path) -> io::Result<PathBuf> {
    #[cfg(target_os = "macos")]
    if !crate::drive::swaps_names(path) {
        return exchange_by_moves(path, staged);
    }
    // In this order, a drive that only renames still leaves the new file under
    // the name of the document.
    match swap(staged, path) {
        Ok(()) => Ok(staged.to_owned()),
        // Network shares, memory cards and some disks have no exchange.
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)
            ) =>
        {
            exchange_by_moves(path, staged)
        }
        Err(e) => Err(e),
    }
}

/// Swap two names in one step, as far as the drive tells the truth.
#[cfg(unix)]
fn swap(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let a = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let b = std::ffi::CString::new(to.as_os_str().as_bytes())?;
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
    let status = {
        let _ = (a, b);
        return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Set, every look at a file gives it another number, as on some
        /// network drives.
        pub(super) static RENUMBERS: std::cell::Cell<Option<u64>> =
            const { std::cell::Cell::new(None) };
    }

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
        assert!(doc.take_recovery(false).is_none());
        drop(hold);
        doc.save(&path, b"later".to_vec(), "", false, false, |_| true)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"later");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(feature = "recovery")]
    #[test]
    fn a_restored_document_replaces_only_the_file_it_is_from() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"original").unwrap();
        let stamp = crate::recovery::stamp(b"original");
        let mut same = Document::restored(&path, Some(&stamp));
        let save = |document: &mut Document, yes| {
            document.save(&path, b"restored".to_vec(), "", false, yes, |_| true)
        };
        assert_eq!(save(&mut same, false), Ok(()));
        assert_eq!(fs::read(&path).unwrap(), b"restored");

        for stamp in [Some(stamp.as_str()), None] {
            fs::write(&path, b"changed").unwrap();
            let mut other = Document::restored(&path, stamp);
            assert!(matches!(save(&mut other, false), Err(Stop::Ask(_))));
            assert_eq!(fs::read(&path).unwrap(), b"changed");
            assert_eq!(save(&mut other, true), Ok(()));
            assert_eq!(fs::read(&path).unwrap(), b"restored");
        }

        fs::remove_file(&path).unwrap();
        let mut gone = Document::restored(&path, None);
        assert!(matches!(save(&mut gone, false), Err(Stop::Copy(_))));
        assert!(!path.exists());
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
    fn leftovers_are_offered_once_under_a_plain_name() {
        for (rtl, label) in [(false, "recovered"), (true, "نسخة مستردة")] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("تقرير.xlsx");
            fs::write(&path, b"now").unwrap();
            let left = |name: &str, bytes: &[u8]| {
                let name = format!("{}{name}", recovery_prefix(&path));
                fs::write(dir.path().join(name), bytes).unwrap();
            };
            left("a", b"work");
            left("b", b"now");
            // Someone already has a file by the name it would get.
            let taken = dir.path().join(format!("تقرير ({label}).xlsx"));
            fs::write(&taken, b"mine").unwrap();
            let mut doc = Document::from_input(&path, b"now".to_vec());
            let offer = doc.take_recovery(rtl).unwrap();
            let name = format!("تقرير ({label} 2).xlsx");
            assert_eq!(
                offer.path(),
                path.canonicalize().unwrap().with_file_name(&name)
            );
            assert!(offer.message(rtl).contains(&name));
            assert_eq!(fs::read(offer.path()).unwrap(), b"work");
            assert_eq!(fs::read(&taken).unwrap(), b"mine");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
            assert!(doc.take_recovery(rtl).is_none());
            doc.save(&path, b"next".to_vec(), "", rtl, false, |_| true)
                .unwrap();
            assert_eq!(fs::read(offer.path()).unwrap(), b"work");
            assert!(offer.discard());
            assert!(!offer.path().exists());
            // Another file under that name is not ours to delete.
            fs::write(offer.path(), b"another file").unwrap();
            assert!(!offer.discard());
            assert!(offer.path().exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_finished_save_is_not_busy_while_a_new_program_starts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let held = claim(&path).unwrap();
        // What a program has between its start and its first instruction.
        let copy = held.0.as_ref().unwrap().try_clone().unwrap();
        assert!(claim(&path).is_err());
        drop(held);
        assert!(claim(&path).unwrap().exclusive());
        drop(copy);
    }

    #[test]
    fn unfinished_files_of_crashed_saves_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let full = path.canonicalize().unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        let ours = dir.path().join(format!("{}x", working_prefix(&full)));
        let recent = dir.path().join(format!("{}y", working_prefix(&full)));
        let other = dir
            .path()
            .join(format!("{}z", working_prefix(Path::new("other"))));
        for file in [&ours, &recent, &other] {
            fs::write(file, b"half").unwrap();
        }
        for file in [&ours, &other] {
            fs::File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        Document::from_input(&path, b"old".to_vec())
            .save(&path, b"new".to_vec(), "", false, false, |_| true)
            .unwrap();
        assert!(!ours.exists() && recent.exists() && other.exists());
    }

    #[test]
    fn a_document_left_between_two_moves_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Report.docx");
        assert!(!restore_missing(&path));
        let prefix = recovery_prefix(&path);
        fs::write(dir.path().join(format!("{prefix}a")), b"new").unwrap();
        fs::write(dir.path().join(format!("{prefix}a.previous")), b"old").unwrap();
        assert!(restore_missing(&path));
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(!restore_missing(&path));
        let doc = Document::from_input(&path, b"old".to_vec());
        let offer = doc.take_recovery(false).unwrap();
        assert_eq!(fs::read(offer.path()).unwrap(), b"new");
    }

    #[test]
    fn a_document_left_empty_between_two_moves_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Report.docx");
        let prefix = recovery_prefix(&path);
        let staged = dir.path().join(format!("{prefix}a"));
        let previous = dir.path().join(format!("{prefix}a.previous"));
        fs::write(&path, b"").unwrap();
        fs::write(&staged, b"new").unwrap();
        // The first move had only taken the name.
        fs::write(&previous, b"").unwrap();
        assert!(!restore_missing(&path));
        fs::write(&previous, b"old").unwrap();
        // The save is still running in another window.
        #[cfg(unix)]
        {
            let _busy = lock(fs::File::open(&staged).unwrap()).unwrap();
            assert!(!restore_missing(&path));
            assert_eq!(fs::read(&path).unwrap(), b"");
        }
        assert!(restore_missing(&path));
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(staged.exists() && !previous.exists());
        assert!(!restore_missing(&path));
        // Without the new file, somebody else emptied the document.
        fs::remove_file(&staged).unwrap();
        fs::write(&path, b"").unwrap();
        fs::write(&previous, b"old").unwrap();
        assert!(!restore_missing(&path));
        assert_eq!(fs::read(&path).unwrap(), b"");
        assert!(previous.exists());
    }

    #[test]
    fn an_empty_leftover_is_not_offered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Report.docx");
        fs::write(&path, b"old").unwrap();
        let prefix = recovery_prefix(&path);
        fs::write(dir.path().join(format!("{prefix}a.previous")), b"").unwrap();
        let doc = Document::from_input(&path, b"old".to_vec());
        assert!(doc.take_recovery(false).is_none());
        fs::write(dir.path().join(format!("{prefix}b.previous")), b"").unwrap();
        fs::write(dir.path().join(format!("{prefix}b")), b"new").unwrap();
        let offer = doc.take_recovery(false).unwrap();
        assert_eq!(fs::read(offer.path()).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_drive_that_numbers_files_anew_keeps_the_old_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        RENUMBERS.set(Some(1));
        let mut doc = Document::from_input(&path, b"old".to_vec());
        doc.save(&path, b"mid".to_vec(), "", false, false, |_| true)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"mid");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        // The new file reads back wrong, and nothing tells that it is ours.
        let result = publish(
            &Version::read(&path).unwrap(),
            b"new",
            |_| true,
            |phase| {
                if phase == "exchanged" {
                    fs::write(&path, b"bad")?;
                }
                Ok(())
            },
        );
        RENUMBERS.set(None);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        let kept = doc.recovery_files();
        assert_eq!(kept.len(), 1);
        assert_eq!(fs::read(&kept[0]).unwrap(), b"mid");
    }

    #[test]
    fn replace_for_apps_that_keep_a_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let save =
            |known: &'static [u8]| replace(&path, b"new", |now| now == known, |_| true, false);
        assert_eq!(save(b"before"), Err(Refused::Changed));
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(save(b"old"), Ok(()));
        assert_eq!(fs::read(&path).unwrap(), b"new");
        fs::hard_link(&path, dir.path().join("alias")).unwrap();
        assert_eq!(save(b"new"), Err(Refused::Linked));
        fs::remove_file(&path).unwrap();
        assert_eq!(save(b"new"), Err(Refused::Gone));
    }

    #[test]
    fn every_refusal_says_what_to_do() {
        let kept = || PathBuf::from("تقرير (recovered).docx");
        for refused in [
            Refused::Changed,
            Refused::Busy,
            Refused::Gone,
            Refused::ReadOnly,
            Refused::InUse,
            Refused::Full,
            Refused::Linked,
            Refused::Kept(kept()),
            Refused::Deleted(kept()),
            Refused::Unverified,
            Refused::Failed,
        ] {
            let (en, ar) = (refused.message(false), refused.message(true));
            assert!(en.is_ascii() || en.contains("(recovered)"), "{en}");
            assert!(ar.starts_with(|c: char| !c.is_ascii()), "{ar}");
            assert!(!en.contains("{}") && !ar.contains("{}"));
        }
    }

    #[test]
    fn a_drive_without_full_names_still_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let unsupported = || Err(io::Error::from(io::ErrorKind::Unsupported));
        assert_eq!(resolve_after(&path, unsupported()).unwrap(), path);
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink("file", &link).unwrap();
            assert_eq!(resolve_after(&link, unsupported()).unwrap(), path);
            let ring = dir.path().join("ring");
            std::os::unix::fs::symlink("ring", &ring).unwrap();
            assert!(resolve_after(&ring, unsupported()).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_that_refuses_new_files_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("file");
        fs::write(&path, b"old").unwrap();
        let icacls = |args: &[&str]| {
            std::process::Command::new("icacls")
                .arg(&folder)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        };
        // Everyone, by its number, because its name is translated.
        assert!(icacls(&["/deny", "*S-1-1-0:(WD)"]));
        let result = Document::from_input(&path, b"old".to_vec()).save(
            &path,
            b"new".to_vec(),
            "",
            false,
            false,
            |_| true,
        );
        assert!(icacls(&["/remove:d", "*S-1-1-0"]));
        assert!(
            matches!(&result, Err(Stop::Copy(text)) if text.contains("read-only")),
            "{result:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_refuses_new_files_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        // The administrator may write anywhere.
        let limited = fs::write(dir.path().join("probe"), b"").is_err();
        let result = Document::from_input(&path, b"old".to_vec()).save(
            &path,
            b"new".to_vec(),
            "",
            false,
            false,
            |_| true,
        );
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        if limited {
            assert!(
                matches!(&result, Err(Stop::Copy(text)) if text.contains("read-only")),
                "{result:?}"
            );
            assert_eq!(fs::read(&path).unwrap(), b"old");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_new_file_gets_its_name_on_a_drive_that_only_renames() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("file");
        let made = |bytes: &[u8]| {
            let mut file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            file.write_all(bytes).unwrap();
            file
        };
        // What macOS says when the drive cannot promise to replace nothing.
        let refuse = |file, _: &Path| {
            Err(tempfile::PersistError {
                error: io::Error::from_raw_os_error(libc::ENOTSUP),
                file,
            })
        };
        persist_new_with(made(b"new"), &to, refuse).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        // A file that is there stays, and nothing is left beside it.
        assert!(persist_new_with(made(b"late"), &to, refuse).is_err());
        assert_eq!(fs::read(&to).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// On a real drive with exFAT or FAT32, which CI makes. The apps count on
    /// what is asked of the drive here for their new files.
    #[test]
    #[ignore = "needs MAKTAB_TEST_STICK, a folder on a USB stick"]
    fn saves_on_a_usb_stick() {
        let stick = std::env::var_os("MAKTAB_TEST_STICK").expect("MAKTAB_TEST_STICK");
        let dir = tempfile::tempdir_in(stick).unwrap();
        let path = dir.path().join("عقد report.docx");
        let names = || {
            fs::read_dir(dir.path())
                .unwrap()
                .map(|file| file.unwrap().file_name())
                // macOS keeps its marks in files of its own on such a drive.
                .filter(|name| !name.to_string_lossy().starts_with("._"))
                .collect::<Vec<_>>()
        };
        // A new file, the way the apps make one.
        let temp = dir.path().join("temp");
        fs::write(&temp, b"zero").unwrap();
        let link = fs::hard_link(&temp, dir.path().join("link"));
        assert!(link.is_err(), "a drive with hard links proves nothing");
        // Only to know: whether the drive has the move that replaces nothing,
        // without which every save failed before `persist_new`.
        let plain = dir.path().join("plain");
        match tempfile::NamedTempFile::new_in(dir.path())
            .unwrap()
            .persist_noclobber(&plain)
        {
            Ok(_) => println!("persist_noclobber alone: works"),
            Err(e) => println!("persist_noclobber alone: fails, {:?}", e.error),
        }
        let _ = fs::remove_file(&plain);
        move_new(&temp, &path).unwrap();
        // The next one does not replace it.
        fs::write(&temp, b"late").unwrap();
        assert_eq!(
            move_new(&temp, &path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        fs::remove_file(&temp).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"zero");
        // Only to know: no save fails when the drive refuses it.
        #[cfg(unix)]
        println!(
            "flushing the folder: {:?}",
            fs::File::open(dir.path()).and_then(|folder| folder.sync_all())
        );

        // What the drive answers to a swap, and what it did.
        #[cfg(unix)]
        {
            let (a, b) = (dir.path().join("a"), dir.path().join("b"));
            fs::write(&a, b"a").unwrap();
            fs::write(&b, b"b").unwrap();
            let answer = swap(&a, &b);
            let honest = answer.is_err()
                || fs::read(&a).is_ok_and(|now| now == b"b")
                    && fs::read(&b).is_ok_and(|now| now == b"a");
            println!("swap: {answer:?}, true: {honest}");
            #[cfg(target_os = "macos")]
            {
                println!("drive: {:?}", crate::drive::kind(dir.path()));
                assert!(!crate::drive::swaps_names(dir.path()));
            }
            // Elsewhere nothing asks before a swap.
            #[cfg(not(target_os = "macos"))]
            assert!(honest);
            let _ = (fs::remove_file(a), fs::remove_file(b));
        }

        // With its steps, so that the log tells which one a drive refuses.
        let old = Version::read(&path).unwrap();
        let saved = publish(
            &old,
            b"steps",
            |_| true,
            |step| {
                println!("saving: {step}");
                Ok(())
            },
        );
        println!("saved: {saved:?}, now there: {:?}", names());
        saved.unwrap();

        let mut doc = Document::from_input(&path, b"steps".to_vec());
        for bytes in [&b"one"[..], b"two, longer", b"3"] {
            doc.save(&path, bytes.to_vec(), "", false, false, |_| true)
                .unwrap_or_else(|stop| match stop {
                    Stop::Ask(why) | Stop::Copy(why) => panic!("not saved: {why}"),
                    Stop::Failed => panic!("not saved"),
                });
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(names(), [path.file_name().unwrap()]);
        }
        // Saved by another program meanwhile: its version stays.
        fs::write(&path, b"other").unwrap();
        let saved = doc.save(&path, b"mine".to_vec(), "", false, false, |_| true);
        assert!(matches!(saved, Err(Stop::Ask(_))));
        assert_eq!(fs::read(&path).unwrap(), b"other");
        assert_eq!(names(), [path.file_name().unwrap()]);
        // The stick was pulled out between two moves: one name is taken, and the
        // new file does not have it yet.
        let staged = dir.path().join(format!("{}a", recovery_prefix(&path)));
        fs::write(&staged, b"new").unwrap();
        move_new(&path, &staged.with_extension("previous")).unwrap();
        fs::write(&path, b"").unwrap();
        // A save that still runs holds the new file, and it counts here too.
        #[cfg(unix)]
        {
            let busy = lock(fs::File::open(&staged).unwrap()).unwrap();
            assert!(busy.exclusive() && active(&staged));
            assert!(!restore_missing(&path));
            assert_eq!(fs::read(&path).unwrap(), b"");
        }
        assert!(restore_missing(&path));
        assert_eq!(fs::read(&path).unwrap(), b"other");
        let doc = Document::from_input(&path, b"other".to_vec());
        let offer = doc.take_recovery(false).unwrap();
        assert_eq!(fs::read(offer.path()).unwrap(), b"new");
        assert_eq!(names().len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_drive_that_only_renames_keeps_the_document_under_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        // The new file has replaced the old one, which is gone.
        publish(
            &Version::read(&path).unwrap(),
            b"new",
            |_| true,
            |phase| {
                if phase == "exchanged" {
                    for file in fs::read_dir(dir.path())?.flatten() {
                        if file.file_name() != "file" {
                            fs::remove_file(file.path())?;
                        }
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_the_drives_of_macos_are_trusted_to_swap() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(crate::drive::kind(dir.path()).as_deref(), Some("apfs"));
        assert!(crate::drive::swaps_names(dir.path()));
        assert!(!crate::drive::swaps_names(Path::new("/dev")));
        assert!(!crate::drive::swaps_names(&dir.path().join("missing")));
    }

    #[cfg(unix)]
    #[test]
    fn a_drive_without_exchange_uses_two_moves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let staged = dir.path().join("stage");
        fs::write(&path, b"old").unwrap();
        fs::write(&staged, b"new").unwrap();
        let backup = exchange_by_moves(&path, &staged).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read(&backup).unwrap(), b"old");
        assert!(!staged.exists());
        // Without a new file, the old one goes back to its name.
        fs::remove_file(&backup).unwrap();
        assert!(exchange_by_moves(&path, &staged).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(!backup.exists());
        // A file that appears at the name first is never written over.
        fs::write(&staged, b"late").unwrap();
        assert!(move_new(&staged, &path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    /// Every file downloaded on a Mac has such marks, and every file on some
    /// Linux systems.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn marks_of_the_file_are_kept() {
        use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let name = c"user.maktab.test";
        let value = b"kept";
        let file = fs::File::open(&path).unwrap();
        // SAFETY: the descriptor, the name and the value are live.
        let set = unsafe {
            #[cfg(target_os = "linux")]
            let set = libc::fsetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            );
            #[cfg(target_os = "macos")]
            let set = libc::fsetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            );
            set
        };
        if set != 0 {
            eprintln!("skipped: the temporary folder keeps no marks");
            return;
        }
        drop(file);
        Document::from_input(&path, b"old".to_vec())
            .save(&path, b"new".to_vec(), "", false, false, |_| true)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        let full = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut got = [0u8; 16];
        // SAFETY: the path and the name are terminated, the buffer is live.
        let size = unsafe {
            #[cfg(target_os = "linux")]
            let size = libc::getxattr(
                full.as_ptr(),
                name.as_ptr(),
                got.as_mut_ptr().cast(),
                got.len(),
            );
            #[cfg(target_os = "macos")]
            let size = libc::getxattr(
                full.as_ptr(),
                name.as_ptr(),
                got.as_mut_ptr().cast(),
                got.len(),
                0,
                0,
            );
            size
        };
        assert_eq!(&got[..usize::try_from(size).unwrap()], value);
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
                    if step == "exchanged" {
                        // A window that opens the new file now is told to wait,
                        // and is offered nothing that belongs to this save.
                        let mut third = Document::from_input(&path, b"first".to_vec());
                        assert!(!third.recovery_files().is_empty());
                        assert!(third.take_recovery(false).is_none());
                        assert!(matches!(
                            third.save(&path, b"third".to_vec(), "", false, false, |_| true),
                            Err(Stop::Ask(_))
                        ));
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
                assert!(message.contains("file (recovered)"), "{message}");
                assert_eq!(
                    fs::read(dir.path().join("file (recovered)")).unwrap(),
                    b"new"
                );
                assert!(doc.recovery_files().is_empty());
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
                assert_eq!(fs::read(&doc.recovery_files()[0]).unwrap(), b"new");
            }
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
            // It is offered once and does not stand in the way of a save.
            let offer = next.take_recovery(false).unwrap();
            assert_eq!(fs::read(offer.path()).unwrap(), other);
            assert!(next.take_recovery(false).is_none());
            next.save(&path, vec![0], "", false, false, |_| true)
                .unwrap();
            assert_eq!(fs::read(&path).unwrap(), [0]);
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

    #[test]
    fn waiting_is_short_and_only_for_a_held_file() {
        let held: fn(&io::Error) -> bool = |e| e.kind() == io::ErrorKind::ResourceBusy;
        let busy = || io::Error::from(io::ErrorKind::ResourceBusy);
        let mut patience = Patience::new();
        // Let go of after a moment.
        let mut tries = 0;
        let done = patience.run(held, || {
            tries += 1;
            if tries < 4 { Err(busy()) } else { Ok(tries) }
        });
        assert_eq!(done.unwrap(), 4);
        // Any other error is final.
        let mut tries = 0;
        let error = patience.run(held, || -> io::Result<()> {
            tries += 1;
            Err(io::ErrorKind::AlreadyExists.into())
        });
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(tries, 1);
        // Never let go of: the error comes back, and the rest of the same save
        // does not wait again.
        assert!(patience.run(held, || Err::<(), _>(busy())).is_err());
        assert_eq!(patience.0, Duration::ZERO);
        let mut tries = 0;
        let error = patience.run(held, || {
            tries += 1;
            Err::<(), _>(busy())
        });
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        assert_eq!(tries, 1);
    }

    /// The file, open the way a program does that lets others read and write it
    /// but not replace it, or that lets nobody in.
    #[cfg(windows)]
    fn hold(path: &Path, share: u32) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .share_mode(share)
            .open(path)
            .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn a_file_held_for_a_moment_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let old = Version::read(&path).unwrap();
        let (mut holder, mut tries) = (None, 0);
        publish(
            &old,
            b"new",
            |_| true,
            |phase| {
                if phase == "replace" {
                    tries += 1;
                    match tries {
                        1 => holder = Some(hold(&path, 3)),
                        3 => drop(holder.take()),
                        _ => {}
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(tries, 3);
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn save_and_replace_wait_for_a_file_nobody_may_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let let_go_later = || {
            let holder = hold(&path, 0);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                drop(holder);
            })
        };
        let mut doc = Document::from_input(&path, b"old".to_vec());
        let other = let_go_later();
        doc.save(&path, b"new".to_vec(), "", false, false, |_| true)
            .unwrap();
        other.join().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        let other = let_go_later();
        replace(&path, b"last", |now| now == b"new", |_| true, false).unwrap();
        other.join().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"last");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn a_file_that_stays_held_is_refused_and_whole() {
        for share in [3, 0] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            fs::write(&path, b"old").unwrap();
            let holder = hold(&path, share);
            let start = Instant::now();
            let refused = replace(&path, b"new", |now| now == b"old", |_| true, false);
            assert_eq!(refused, Err(Refused::InUse), "share {share}");
            assert!(start.elapsed() < Duration::from_secs(4), "share {share}");
            drop(holder);
            assert_eq!(fs::read(&path).unwrap(), b"old");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
            // The work is not lost: the same save goes through now.
            replace(&path, b"new", |now| now == b"old", |_| true, false).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"new");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_change_made_while_the_file_was_held_is_not_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let old = Version::read(&path).unwrap();
        let (mut holder, mut tries) = (None, 0);
        let error = publish(
            &old,
            b"new",
            |_| true,
            |phase| {
                if phase == "replace" {
                    tries += 1;
                    if tries == 1 {
                        holder = Some(hold(&path, 3));
                    } else {
                        drop(holder.take());
                        fs::write(&path, b"theirs")?;
                    }
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(tries, 2);
        assert_eq!(Refused::of(&error, &path), Refused::Changed);
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// The file stays open in our save until the old version is dealt with, so
    /// another program can hold that version only this way: against deleting.
    #[cfg(windows)]
    #[test]
    fn a_held_backup_does_not_undo_the_save_and_goes_after_a_new_start() {
        for change in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            fs::write(&path, b"old").unwrap();
            let doc = Document::from_input(&path, b"old".to_vec());
            let (mut holder, mut backup) = (None, PathBuf::new());
            publish(
                &Version::read(&path).unwrap(),
                b"new",
                |_| true,
                |phase| {
                    if phase == "exchanged" {
                        backup = doc.recovery_files().pop().unwrap();
                        holder = Some(hold(&backup, 3));
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert!(backup.exists());
            // The app starts again and knows only what is in the folder.
            PENDING.lock().unwrap().remove(&backup);
            let doc = Document::from_input(&path, b"new".to_vec());
            assert!(doc.take_recovery(false).is_none(), "still held");
            assert!(backup.exists());
            drop(holder);
            if change {
                // Someone wrote in it since: that is not ours to delete.
                fs::write(&backup, b"theirs").unwrap();
                let offer = doc.take_recovery(false).unwrap();
                assert_eq!(fs::read(offer.path()).unwrap(), b"theirs");
                assert!(offer.discard());
            } else {
                assert!(doc.take_recovery(false).is_none());
            }
            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn a_save_of_another_program_after_the_swap_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let mut other = None;
        let error = publish(
            &Version::read(&path).unwrap(),
            b"new",
            |_| true,
            |phase| {
                if phase == "exchanged" {
                    let mut options = fs::OpenOptions::new();
                    options.write(true);
                    #[cfg(windows)]
                    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
                    let mut file = options.open(&path)?;
                    let mut save = move || {
                        file.set_len(0).unwrap();
                        file.write_all(b"theirs").unwrap();
                    };
                    if cfg!(windows) {
                        // Nobody may read it meanwhile, so our save waits.
                        other = Some(std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(150));
                            save();
                        }));
                    } else {
                        save();
                    }
                }
                Ok(())
            },
        )
        .unwrap_err();
        if let Some(other) = other {
            other.join().unwrap();
        }
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn the_old_version_stays_when_another_program_empties_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"old").unwrap();
        let error = publish(
            &Version::read(&path).unwrap(),
            b"new",
            |_| true,
            |phase| {
                if phase == "exchanged" {
                    drop(fs::File::create(&path)?);
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        let offer = Document::from_input(&path, Vec::new())
            .take_recovery(false)
            .unwrap();
        assert_eq!(fs::read(offer.path()).unwrap(), b"old");
    }

    #[cfg(windows)]
    #[test]
    fn the_held_new_file_of_a_failed_save_is_not_offered() {
        for share in [3, 0] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            fs::write(&path, b"old").unwrap();
            let doc = Document::from_input(&path, b"old".to_vec());
            let (mut holder, mut new) = (None, PathBuf::new());
            publish(
                &Version::read(&path).unwrap(),
                b"new",
                |_| true,
                |phase| {
                    if phase == "replace" && holder.is_none() {
                        new = doc.recovery_files().pop().unwrap();
                        holder = Some(hold(&new, share));
                    }
                    Ok(())
                },
            )
            .unwrap_err();
            assert_eq!(fs::read(&path).unwrap(), b"old");
            assert!(new.exists());
            // The app starts again and knows only what is in the folder.
            PENDING.lock().unwrap().remove(&new);
            let mut doc = Document::from_input(&path, b"old".to_vec());
            assert!(doc.take_recovery(false).is_none(), "held with {share}");
            drop(holder);
            doc.save(&path, b"next".to_vec(), "", false, false, |_| true)
                .unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"next");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_at_the_name_of_a_note_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let mine = dir.path().join("mine");
        fs::write(&mine, b"mine").unwrap();
        let backup = dir.path().join("Maktab-recovery-0-x.previous");
        fs::write(&backup, b"old").unwrap();
        std::os::unix::fs::symlink(&mine, note_of(&backup).unwrap()).unwrap();
        delete_later(backup.clone(), Some("note".into()));
        assert_eq!(fs::read(&mine).unwrap(), b"mine");
        PENDING.lock().unwrap().remove(&backup);
    }

    /// The same on every system, with the files as such a save leaves them.
    #[test]
    fn the_old_version_of_a_completed_save_does_not_come_back() {
        for next in ["save", "missing"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            fs::write(&path, b"new").unwrap();
            let full = path.canonicalize().unwrap();
            let name = format!("{}x.previous", recovery_prefix(&full));
            let backup = full.with_file_name(name);
            fs::write(&backup, b"old").unwrap();
            let note = note_of(&backup).unwrap();
            fs::write(&note, mark(&fs::File::open(&backup).unwrap()).unwrap()).unwrap();
            if next == "save" {
                Document::from_input(&path, b"new".to_vec())
                    .save(&path, b"last".to_vec(), "", false, false, |_| true)
                    .unwrap();
                assert_eq!(fs::read(&path).unwrap(), b"last");
            } else {
                // The person deleted the document, which is no interrupted save.
                fs::remove_file(&path).unwrap();
                assert!(!restore_missing(&full));
                assert!(!path.exists());
            }
            assert!(!backup.exists() && !note.exists(), "{next}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_shared_retry_renames_over_a_held_file() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        fs::write(&from, b"new").unwrap();
        fs::write(&to, b"old").unwrap();
        let mut holder = Some(hold(&to, 3));
        let mut tries = 0;
        retry_while_in_use(|| {
            tries += 1;
            if tries == 3 {
                drop(holder.take());
            }
            fs::rename(&from, &to)
        })
        .unwrap();
        assert_eq!(tries, 3);
        assert_eq!(fs::read(&to).unwrap(), b"new");
    }
}
