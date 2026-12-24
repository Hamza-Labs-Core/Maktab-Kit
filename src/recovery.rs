// SPDX-License-Identifier: MPL-2.0
//! Copies of unsaved work, for getting it back when the app or the computer
//! stops.
//!
//! While a document has unsaved changes, a copy of it is kept in a folder of
//! the app, written beside the window's thread. Saving or discarding removes
//! the copy. One that is still there when its window is gone is from a window
//! that never got to close, and the next start offers it. Each window holds a
//! lock on its copy, which the system lets go of however the window ends.
//!
//! What a copy holds is the app's: it hands over a closure that gives the
//! bytes. That closure must not give up because the ordinary save would.
//!
//! An update must never cost anyone their unsaved work. So every version reads
//! the copies of all versions before it, and leaves one of a newer version as
//! it is: [`Found::newer`] names those.
//!
//! ```
//! use maktab_kit::recovery::{self, About, Kind, Made, Recovery};
//! use std::{path::Path, time::Duration};
//!
//! // The ending never changes. `format` goes up when an older version of the app
//! // could not read what is in the copies.
//! const KIND: Kind = Kind { extension: "xlsx", format: 1 };
//!
//! struct Document { text: String, edits: u64, about: About, recovery: Option<Recovery> }
//!
//! // At the start of a window; `file` is the one it opens.
//! fn start(file: Option<&Path>) -> (recovery::Found, Option<Recovery>) {
//!     // `None` when the system names no place for the app's data.
//!     let Some(folder) = recovery::folder("Jadawel") else { return Default::default() };
//!     let mut found = recovery::found(&folder, KIND);     // before `start`
//!     found.only_of(file);                                // a window with a file offers only its copies
//!     (found, Recovery::start(&folder, KIND))             // `None` when it cannot be written
//! }
//!
//! impl Document {
//!     // In a timer that runs every two seconds, while there is something unsaved.
//!     fn keep(&mut self) {
//!         let state = (self.edits, 0);
//!         let Some(recovery) = &mut self.recovery else { return };
//!         if recovery.is_due(state) {
//!             let text = &self.text;
//!             recovery.copy(state, self.about.clone(), || {
//!                 let text = text.clone();                // on this thread
//!                 move || Ok(Made { bytes: text.into_bytes(), lost: None })   // beside it
//!             });
//!         }
//!     }
//!     // At the end of the session. Whether nothing is missing.
//!     fn keep_now(&mut self, left: Duration) -> bool {
//!         let Some(recovery) = &mut self.recovery else { return false };
//!         let text = self.text.clone();
//!         recovery.copy_now((self.edits, 0), self.about.clone(), left, || {
//!             move || Ok(Made { bytes: text.into_bytes(), lost: None })
//!         })
//!     }
//!     // After a save that worked: `state` is what it wrote.
//!     fn saved(&mut self, state: recovery::State) {
//!         if let Some(recovery) = &mut self.recovery { recovery.saved(state, (self.edits, 0)) }
//!     }
//! }
//! ```
use crate::{
    plural::ArabicForms,
    store::{identity, retry_while_in_use},
};
use std::{
    fs::{self, File, TryLockError},
    io::{self, Read, Seek, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

/// Starts the note beside a copy. A note without it is from before the notes
/// had versions.
const HEAD: &str = "maktab-unsaved ";
/// Raised with a change to the notes that this version could not read.
const NOTE: u32 = 1;
/// Starts the first line of an old note whose copy lacks something.
const OLD_PLAIN: &str = "plain";

/// The shortest time between two copies of one document.
const EVERY: Duration = Duration::from_secs(10);
/// The longest one, so that a slow drive does not stop the copies.
const MOST: Duration = Duration::from_secs(180);
/// At most one part in this many of the time goes into writing.
const SHARE: u32 = 20;
/// And one in this many of the time of the window's thread.
const WINDOW_SHARE: u32 = 200;
/// At least a second for every this many bytes, so that a large file does not
/// wear out the disk.
const BYTES_A_SECOND: u64 = 4 << 20;
/// How long the end of a window waits for a copy being written: one that takes
/// longer is on a drive that has stopped answering.
const CLOSING: Duration = Duration::from_secs(10);
/// A lock without a copy is not touched before it is this old: its window may
/// just be starting.
const YOUNG: Duration = Duration::from_secs(60);
/// The name of every folder with copies. Files are deleted in it, so no other
/// folder is taken for one.
const FOLDER: &str = "recovery";

/// The folder where `app` keeps its copies, for this user only. "Delete my
/// data" takes it away with the rest of the app's data: in the uninstaller on
/// Windows, and in Maktab Setup on every system.
pub fn folder(app: &str) -> Option<PathBuf> {
    let var = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let base = if cfg!(windows) {
        var("LOCALAPPDATA")?
    } else if cfg!(target_os = "macos") {
        var("HOME")?.join("Library/Application Support")
    } else {
        var("XDG_STATE_HOME").or_else(|| Some(var("HOME")?.join(".local/state")))?
    };
    Some(base.join(app).join(FOLDER))
}

/// Whether this may be a folder with copies. One that leads somewhere else is
/// none.
fn is_ours(folder: &Path) -> bool {
    folder.file_name().is_some_and(|name| name == FOLDER)
        && !fs::symlink_metadata(folder).is_ok_and(|m| m.file_type().is_symlink())
}

/// The names that [`Recovery::start`] makes: when, which process, which window.
/// Nothing else in the folder is ours.
fn is_id(name: &str) -> bool {
    let is = |part: &str, known: fn(u8) -> bool| !part.is_empty() && part.bytes().all(known);
    let digit = |b: u8| b.is_ascii_digit();
    let parts: Vec<&str> = name.split('-').collect();
    matches!(parts[..], [when, process, window]
        if is(when, |b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            && is(process, digit)
            && is(window, digit))
}

/// Whether there is a document with this name, of this kind or of another one.
/// When that cannot be told there may be.
fn has_document(folder: &Path, id: &str) -> bool {
    let Ok(entries) = fs::read_dir(folder) else {
        return true;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        name.to_str().is_some_and(|name| is_document(name, id))
    })
}

fn is_document(name: &str, id: &str) -> bool {
    let ending = name.strip_prefix(id).and_then(|n| n.strip_prefix('.'));
    ending.is_some_and(|ending| !matches!(ending, "txt" | "lock"))
}

/// What the copies of an app are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kind {
    /// The ending of their files, without the dot. It never changes.
    pub extension: &'static str,
    /// The version of what is in them. An app raises it when an older version
    /// of itself could not read them, or would lose something.
    pub format: u32,
}

/// Why no copy could be made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The app could not write the document, for this reason.
    Document(String),
    /// The folder cannot be written.
    Folder,
}

/// A document as a copy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Made {
    pub bytes: Vec<u8>,
    /// What the copy lacks, in names of the app without spaces. `None` for one
    /// that has everything.
    pub lost: Option<Vec<String>>,
}

/// What is written beside a copy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct About {
    /// The file the document is from, if it is from one.
    pub path: Option<PathBuf>,
    /// The [`stamp`] of what that file held.
    pub stamp: Option<String>,
    /// Whatever else the app needs to go on with the document.
    pub more: String,
}

/// Tells versions of one file apart. It is no protection against someone who
/// makes two files alike on purpose.
pub fn stamp(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{}-{hash:016x}", bytes.len())
}

fn is_stamp(text: &str) -> bool {
    text.split_once('-').is_some_and(|(length, hash)| {
        length.parse::<u64>().is_ok() && u64::from_str_radix(hash, 16).is_ok()
    })
}

/// One line, whatever is in it.
fn packed(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unpacked(line: &str) -> String {
    let mut text = String::with_capacity(line.len());
    let mut letters = line.chars();
    while let Some(letter) = letters.next() {
        text.push(match letter {
            '\\' => match letters.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some(other) => other,
                None => break,
            },
            other => other,
        });
    }
    text
}

/// A path that is no text, letter for letter. Every other path is `None`.
fn raw_path(path: &Path) -> Option<String> {
    if path.to_str().is_some() {
        return None;
    }
    #[cfg(windows)]
    let units = std::os::windows::ffi::OsStrExt::encode_wide(path.as_os_str());
    #[cfg(windows)]
    return Some(units.map(|unit| format!("{unit:04x}")).collect());
    #[cfg(not(windows))]
    {
        let bytes = path.as_os_str().as_encoded_bytes().iter();
        Some(bytes.map(|byte| format!("{byte:02x}")).collect())
    }
}

fn from_raw_path(text: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    const LETTERS: usize = 4;
    #[cfg(not(windows))]
    const LETTERS: usize = 2;
    if text.is_empty() || !text.len().is_multiple_of(LETTERS) || !text.is_ascii() {
        return None;
    }
    let units = text.as_bytes().chunks(LETTERS).map(|unit| {
        let unit = std::str::from_utf8(unit).ok()?;
        u16::from_str_radix(unit, 16).ok()
    });
    let units: Vec<u16> = units.collect::<Option<_>>()?;
    #[cfg(windows)]
    let path = <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&units);
    #[cfg(unix)]
    let path = <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(
        units.iter().map(|unit| *unit as u8).collect(),
    );
    Some(path.into())
}

fn note(kind: Kind, about: &About, lost: Option<&[String]>) -> String {
    let mut text = format!("{HEAD}{NOTE}\nformat {}\n", kind.format);
    if let Some(path) = &about.path {
        text += &format!("path {}\n", packed(&path.to_string_lossy()));
        if let Some(raw) = raw_path(path) {
            text += &format!("raw-path {raw}\n");
        }
    }
    if let Some(stamp) = &about.stamp {
        text += &format!("stamp {}\n", packed(stamp));
    }
    if let Some(lost) = lost {
        text += &format!("lost {}\n", packed(&lost.join(" ")));
    }
    if !about.more.is_empty() {
        text += &format!("more {}\n", packed(&about.more));
    }
    text
}

/// What a note says, and whether only a newer version understands the copy.
fn read_note(kind: Kind, text: &str) -> (About, Option<Vec<String>>, bool) {
    let mut about = About::default();
    let mut lost = None;
    let names = |line: &str| line.split_whitespace().map(str::to_owned).collect();
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default();
    let Some(version) = first.strip_prefix(HEAD) else {
        // The first notes: the stamp, or what is missing, and then the path.
        about.stamp = is_stamp(first).then(|| first.to_owned());
        lost = first.strip_prefix(OLD_PLAIN).map(names);
        let path = text.split_once('\n').map_or("", |(_, rest)| rest);
        let path = path.trim_end_matches('\n');
        about.path = (!path.is_empty()).then(|| PathBuf::from(path));
        return (about, lost, false);
    };
    // A number that cannot be read is not one of ours.
    let mut newer = version
        .trim()
        .parse::<u32>()
        .map_or(true, |found| found > NOTE);
    for line in lines {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        match word {
            "format" => newer |= rest.parse::<u32>().map_or(true, |f| f > kind.format),
            "path" => about.path = Some(PathBuf::from(unpacked(rest))),
            // After `path`, which is only like it.
            "raw-path" => about.path = from_raw_path(rest).or(about.path),
            "stamp" => about.stamp = Some(unpacked(rest)),
            "lost" => lost = Some(names(&unpacked(rest))),
            "more" => about.more = unpacked(rest),
            _ => {}
        }
    }
    (about, lost, newer)
}

/// The rest of the line of a note that starts with `word`.
fn line_of<'a>(note: &'a str, word: &str) -> Option<&'a str> {
    let mut lines = note.starts_with(HEAD).then(|| note.lines().skip(1))?;
    lines.find_map(|line| line.strip_prefix(word)?.strip_prefix(' '))
}

/// The note that belongs to the copy which is there. The computer can stop
/// between writing the note and the copy: the copy is the one before then, and
/// what was said about it stands in the new note. An error when the copy cannot
/// be read now, so that nobody can tell.
fn note_of(note: String, copy: &Path) -> io::Result<String> {
    let (Some(new), Some(before)) = (line_of(&note, "copy"), line_of(&note, "before")) else {
        return Ok(note);
    };
    let before = unpacked(before);
    let there = retry_while_in_use(|| fs::metadata(copy))?.len();
    let fits = |stamp: &str| {
        let length = stamp.split('-').next();
        length.and_then(|n| n.parse().ok()) == Some(there)
    };
    // The length tells nearly always, without reading the whole copy.
    let is_new = fits(new)
        && (line_of(&before, "copy").is_some_and(|old| !fits(old))
            || stamp(&retry_while_in_use(|| fs::read(copy))?) == new);
    Ok(if is_new { note } else { before })
}

/// Where one window keeps its copy.
struct Place {
    folder: PathBuf,
    id: String,
    kind: Kind,
    /// Held for as long as the window lives.
    _lock: File,
}

impl Place {
    fn file(&self, extension: &str) -> PathBuf {
        self.folder.join(format!("{}.{extension}", self.id))
    }
    fn copy(&self) -> PathBuf {
        self.file(self.kind.extension)
    }
    fn remove(&self) {
        // The copy first: a note alone brings nothing back.
        let _ = retry_while_in_use(|| match fs::remove_file(self.copy()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            done => done,
        });
        let _ = fs::remove_file(self.file("txt"));
    }
    /// What is said about the copy that is there now, if there is one.
    fn before(&self) -> Option<String> {
        let copy = self.copy();
        if !copy.is_file() {
            return None;
        }
        // If this fails, the new copy counts more than what was said before.
        let note = retry_while_in_use(|| fs::read(self.file("txt"))).ok()?;
        let note = note_of(String::from_utf8_lossy(&note).into_owned(), &copy).ok()?;
        let lines = note.lines().filter(|line| !line.starts_with("before "));
        Some(lines.flat_map(|line| [line, "\n"]).collect())
    }
    /// The note first: a copy is never without one. It says which copy it is
    /// for, and what the one before said, so that they are never mixed up.
    fn keep(&self, mut note: String, bytes: &[u8]) -> io::Result<()> {
        note += &format!("copy {}\n", stamp(bytes));
        if let Some(before) = self.before() {
            note += &format!("before {}\n", packed(&before));
        }
        self.write(note.as_bytes(), &self.file("txt"))?;
        self.write(bytes, &self.copy())
    }
    /// A file that is whole, or not there at all.
    fn write(&self, bytes: &[u8], target: &Path) -> io::Result<()> {
        let mut file = tempfile::Builder::new()
            .prefix(&format!(".{}.", self.id))
            .suffix(PART)
            .tempfile_in(&self.folder)?;
        file.write_all(bytes)?;
        file.as_file().sync_all()?;
        // Closed before it moves. It is deleted if it never does.
        let mut part = Some(file.into_temp_path());
        retry_while_in_use(|| {
            let Some(whole) = part.take() else {
                return Ok(());
            };
            whole.persist(target).map_err(|failed| {
                part = Some(failed.path);
                failed.error
            })
        })?;
        // The new name is on the disk too, and before that of the next file.
        #[cfg(unix)]
        crate::store::flush_folder(&self.folder);
        Ok(())
    }
}

/// The end of the name of a file that is being written.
const PART: &str = ".part";

impl Drop for Place {
    fn drop(&mut self) {
        // A copy that was not removed on purpose stays to be found.
        if !has_document(&self.folder, &self.id) {
            let _ = fs::remove_file(self.file("lock"));
        }
        held().retain(|lock| *lock != self.file("lock"));
    }
}

/// The locks that this process holds, for drives that know no locks.
fn held() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    static HELD: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Hold the lock of a window: a `new` one, or that of one which may be gone.
/// `None` if it is open, or if there is anything else in that place.
fn lock(folder: &Path, id: &str, new: bool) -> Option<File> {
    let path = folder.join(format!("{id}.lock"));
    if fs::symlink_metadata(&path).is_ok_and(|there| !there.is_file()) {
        return None;
    }
    let mut file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .create_new(new)
        .truncate(false)
        .open(&path)
        .ok()?;
    match try_lock(&file) {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return None,
        // Some drives have no locks. There the file says which process has it.
        Err(TryLockError::Error(_)) => {
            let mut text = String::new();
            let _ = file.read_to_string(&mut text);
            let own = std::process::id();
            let first = id
                .split('-')
                .nth(1)
                .and_then(|process| process.parse().ok());
            let open = match text.trim().parse().ok().or(first) {
                Some(process) if process == own => held().contains(&path),
                Some(process) => is_alive(process),
                None => true,
            };
            if open && !new {
                return None;
            }
            let _ = file
                .set_len(0)
                .and_then(|()| file.rewind())
                .and_then(|()| file.write_all(own.to_string().as_bytes()));
        }
    }
    // Between opening and locking, another program may have taken it for that
    // of a window which is gone, and deleted it. It protects nothing then.
    if !is_still(&file, &path) {
        return None;
    }
    held().push(path);
    Some(file)
}

fn is_still(file: &File, path: &Path) -> bool {
    let there = || {
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        identity(&File::open(path)?)
    };
    matches!((identity(file), there()), (Ok(a), Ok(b)) if a == b)
}

fn try_lock(file: &File) -> Result<(), TryLockError> {
    #[cfg(test)]
    if tests::NO_LOCKS.get() {
        return Err(TryLockError::Error(io::ErrorKind::Unsupported.into()));
    }
    file.try_lock()
}

/// Whether this process runs on this computer. A new one that got the number of
/// an old one counts too: its copy waits, and is not lost.
fn is_alive(process: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(process) = libc::pid_t::try_from(process) else {
            return false;
        };
        // SAFETY: signal 0 sends nothing and only looks.
        let there = unsafe { libc::kill(process, 0) } == 0;
        there || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        // SAFETY: plain calls, and the handle is closed once.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, process);
            if handle.is_null() {
                let error = io::Error::last_os_error().raw_os_error();
                return error != Some(ERROR_INVALID_PARAMETER as i32);
            }
            let ended = WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
            CloseHandle(handle);
            !ended
        }
    }
}

/// How the last copy went.
#[derive(Default)]
struct Outcome {
    /// The state of the copy that is there.
    written: Option<State>,
    failure: Option<Failure>,
    /// The next one is not made before.
    next: Option<Instant>,
}

/// Which state of a document a copy is of: any two numbers that change with
/// every edit.
pub type State = (u64, u64);

/// The copy of one document in one window.
pub struct Recovery {
    place: Arc<Place>,
    /// Goes up when the copy is removed, so that a worker which started before
    /// takes away what it wrote. Nothing waits for a worker while the window
    /// is open. Only the end of the window does, so that the end of the app
    /// does not stop a worker before it takes away a copy of saved work.
    round: Arc<AtomicU32>,
    busy: Arc<AtomicBool>,
    outcome: Arc<Mutex<Outcome>>,
    /// A copy may be there: one was started or taken over, and not removed since.
    kept: bool,
    /// The copy was removed, and none was started since.
    cleared: bool,
    /// `finish` already settled this window, so `Drop` does not wait again.
    finished: bool,
}

/// A copy is being made. Dropping it says that this is over, also when the app
/// panics on the way there: without that no later copy would be made.
struct Busy(Arc<AtomicBool>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Recovery {
    /// A place in `folder` for the copies of one document: the one that
    /// [`folder`] gives, or another one with the name `recovery`. `None` if it
    /// has another name or cannot be written: tell the person that there will
    /// be no copy.
    pub fn start(folder: &Path, kind: Kind) -> Option<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        if !is_ours(folder) {
            return None;
        }
        fs::create_dir_all(folder).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        (0..8).find_map(|_| {
            let id = format!(
                "{now:x}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let lock = lock(folder, &id, true)?;
            Some(Self::at(Place {
                folder: folder.to_owned(),
                id,
                kind,
                _lock: lock,
            }))
        })
    }

    fn at(place: Place) -> Self {
        Self {
            place: Arc::new(place),
            round: Arc::default(),
            busy: Arc::default(),
            outcome: Arc::default(),
            kept: false,
            cleared: false,
            finished: false,
        }
    }

    fn outcome(&self) -> std::sync::MutexGuard<'_, Outcome> {
        self.outcome.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the copy that is there is of this state. Not yet while it is
    /// being written.
    pub fn has(&self, state: State) -> bool {
        self.outcome().written == Some(state)
    }

    /// Whether it is time for a copy of this state. Ask in a timer that runs
    /// every few seconds, and call [`copy`](Self::copy) if so.
    pub fn is_due(&self, state: State) -> bool {
        !self.busy.load(Ordering::Acquire)
            && !self.has(state)
            && self
                .outcome()
                .next
                .is_none_or(|next| Instant::now() >= next)
    }

    /// Make a copy, unless there is one of the same state, or one is still being
    /// written: [`is_due`](Self::is_due) then asks for this one later. `prepare`
    /// runs here and takes what the copy needs from the document; what it
    /// returns runs beside this thread and gives the bytes.
    pub fn copy<M>(&mut self, state: State, about: About, prepare: impl FnOnce() -> M)
    where
        M: FnOnce() -> Result<Made, String> + Send + 'static,
    {
        self.finished = false;
        if self.has(state) || self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let busy = Busy(self.busy.clone());
        let start = Instant::now();
        let make = prepare();
        let window = start.elapsed() * WINDOW_SHARE;
        self.kept = true;
        self.cleared = false;
        let round = self.round.load(Ordering::Acquire);
        let place = self.place.clone();
        let rounds = self.round.clone();
        let outcome = self.outcome.clone();
        let work = move || {
            let current = || rounds.load(Ordering::Acquire) == round;
            let start = Instant::now();
            let mut size = 0;
            let mut whole = false;
            let made = catch_unwind(AssertUnwindSafe(make))
                .unwrap_or_else(|_| Err("the document cannot be written".into()));
            let failure = match made {
                Err(reason) => Some(Failure::Document(reason)),
                Ok(_) if !current() => None,
                Ok(made) => {
                    size = made.bytes.len() as u64;
                    let note = note(place.kind, &about, made.lost.as_deref());
                    let written = place.keep(note, &made.bytes);
                    // Saved or discarded while this was written. The copy goes,
                    // as the save took it away before it came.
                    if !current() {
                        place.remove();
                    }
                    whole = written.is_ok();
                    written.err().map(|_| Failure::Folder)
                }
            };
            let pause = (start.elapsed() * SHARE)
                .max(window)
                .max(Duration::from_secs(size / BYTES_A_SECOND))
                .clamp(EVERY, MOST);
            {
                let mut outcome = outcome.lock().unwrap_or_else(PoisonError::into_inner);
                if whole && current() {
                    outcome.written = Some(state);
                }
                outcome.failure = failure;
                outcome.next = Some(Instant::now() + pause);
            }
            // An idle worker must not keep the copy of a closed window locked.
            drop(place);
            drop(busy);
        };
        let worker = std::thread::Builder::new().name("unsaved copy".into());
        // Without a thread `work` is dropped, and `busy` with it.
        let _ = worker.spawn(work);
    }

    /// Have a copy of this state when this returns, however short ago the last
    /// one was made: the session or the app ends. Waits for at most `limit`,
    /// and says whether the copy is there.
    pub fn copy_now<M>(
        &mut self,
        state: State,
        about: About,
        limit: Duration,
        prepare: impl FnOnce() -> M,
    ) -> bool
    where
        M: FnOnce() -> Result<Made, String> + Send + 'static,
    {
        let start = Instant::now();
        if !self.settle(limit) {
            return false;
        }
        self.copy(state, about, prepare);
        self.settle(limit.saturating_sub(start.elapsed())) && self.has(state)
    }

    /// The work is not wanted, or all of it is saved.
    pub fn clear(&mut self) {
        self.kept = false;
        self.cleared = true;
        // First, so that a worker which ends now does not say it is written.
        self.round.fetch_add(1, Ordering::AcqRel);
        {
            let mut outcome = self.outcome();
            outcome.written = None;
            outcome.next = None;
        }
        self.place.remove();
    }

    /// A save has written the state `saved`, and the document is in the state
    /// `now`. What was typed while a save ran beside the window is not in the
    /// file: the copy stays then, and the next one is due at once.
    pub fn saved(&mut self, saved: State, now: State) {
        if saved == now {
            self.clear();
        } else {
            self.outcome().next = None;
        }
    }

    /// A copy may be there, or on its way.
    pub fn is_kept(&self) -> bool {
        self.kept
    }

    /// Why the last copy could not be made.
    pub fn failed(&self) -> Option<Failure> {
        self.outcome().failure.clone()
    }

    /// Wait for a copy being written, for at most `limit`. Whether none is
    /// being written now.
    pub fn settle(&self, limit: Duration) -> bool {
        let start = Instant::now();
        while self.busy.load(Ordering::Acquire) {
            if start.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// The window is closed: a copy being written ends first, and one of work
    /// that was saved or discarded does not stay to be offered.
    pub fn finish(&mut self) {
        if std::mem::replace(&mut self.finished, true) {
            return;
        }
        self.settle(CLOSING);
        if self.cleared {
            self.place.remove();
        }
    }
}

impl Drop for Recovery {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Unsaved work of a window that did not get to close.
pub struct Recovered {
    place: Place,
    pub about: About,
    /// What the copy lacks: see [`Made::lost`].
    pub lost: Option<Vec<String>>,
    /// When the copy was made.
    pub when: SystemTime,
}

impl Recovered {
    pub fn read(&self) -> io::Result<Vec<u8>> {
        fs::read(self.place.copy())
    }

    /// The person does not want it.
    pub fn discard(self) {
        self.place.remove();
    }

    /// Go on keeping the copy, for the window that shows it now.
    pub fn adopt(self) -> Recovery {
        let mut recovery = Recovery::at(self.place);
        recovery.kept = true;
        recovery
    }

    /// The name of the file, or `untitled` for a document without one.
    pub fn name(&self, untitled: &str) -> String {
        name_of(&self.about, untitled)
    }

    /// Whether this is a copy of the file at `path`.
    pub fn is_of(&self, path: &Path) -> bool {
        let full = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
        self.about
            .path
            .as_deref()
            .is_some_and(|own| full(own) == full(path))
    }
}

fn name_of(about: &About, untitled: &str) -> String {
    about
        .path
        .as_deref()
        .and_then(Path::file_name)
        .map_or_else(|| untitled.to_owned(), |n| n.to_string_lossy().into_owned())
}

/// What windows that are gone left in the folder.
#[derive(Default)]
pub struct Found {
    /// To be offered, the latest first.
    pub offers: Vec<Recovered>,
    /// The files whose copies only a newer version of the app can read. They
    /// stay as they are. An empty name is a document without a file.
    pub newer: Vec<String>,
}

impl Found {
    /// A window that shows a file offers only the copies of that file. The
    /// others wait for a window without one.
    pub fn only_of(&mut self, path: Option<&Path>) {
        if let Some(path) = path {
            self.offers.retain(|found| found.is_of(path));
        }
    }
}

/// The document of a file being written, in our names for them.
fn owner_of_part(name: &str) -> Option<&str> {
    let (id, _) = name
        .strip_prefix('.')?
        .strip_suffix(PART)?
        .split_once('.')?;
    Some(id)
}

/// Whether the lock of this window was made only just now. One whose time is
/// in the future or cannot be read may be.
fn is_young(folder: &Path, id: &str) -> bool {
    match fs::metadata(folder.join(format!("{id}.lock"))) {
        Ok(lock) => lock
            .modified()
            .and_then(|made| made.elapsed().map_err(io::Error::other))
            .map_or(true, |age| age < YOUNG),
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

/// Remove what windows that are gone left besides their copies: notes and
/// locks without a document, and files that were being written.
fn sweep(folder: &Path, kind: Kind) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    for name in &names {
        let part = owner_of_part(name);
        let Some(id) = part
            .or_else(|| name.strip_suffix(".lock"))
            .or_else(|| name.strip_suffix(".txt"))
            .filter(|id| is_id(id))
        else {
            continue;
        };
        if part.is_none() && names.iter().any(|name| is_document(name, id)) {
            continue;
        }
        if is_young(folder, id) {
            continue;
        }
        // A window that is open holds its lock.
        let Some(lock) = lock(folder, id, false) else {
            continue;
        };
        if part.is_some() {
            let _ = fs::remove_file(folder.join(name));
        }
        let place = Place {
            folder: folder.to_owned(),
            id: id.to_owned(),
            kind,
            _lock: lock,
        };
        // The window may have written its copy just before it went.
        if !has_document(folder, id) {
            place.remove();
            // Dropping it takes the lock away.
        }
    }
}

/// The unsaved work left in `folder`. That of a window which is still open is
/// not listed, and what is listed is held: another window does not offer it.
///
/// A drive without file locks cannot tell that by itself. There the process of
/// the window counts, so a copy waits until that process has ended. Computers
/// that share such a drive for their recovery folders do not see each other.
pub fn found(folder: &Path, kind: Kind) -> Found {
    let mut found = Found::default();
    if !is_ours(folder) {
        return found;
    }
    sweep(folder, kind);
    let Ok(entries) = fs::read_dir(folder) else {
        return found;
    };
    let ending = format!(".{}", kind.extension);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_suffix(ending.as_str()))
            .filter(|id| is_id(id) && entry.file_type().is_ok_and(|t| t.is_file()))
        else {
            continue;
        };
        let Some(lock) = lock(folder, id, false) else {
            continue;
        };
        let place = Place {
            folder: folder.to_owned(),
            id: id.to_owned(),
            kind,
            _lock: lock,
        };
        // Its window may have saved the work since the folder was listed.
        if !place.copy().is_file() {
            continue;
        }
        let note = match retry_while_in_use(|| fs::read(place.file("txt"))) {
            Ok(note) => String::from_utf8_lossy(&note).into_owned(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            // It cannot be told whose copy this is. The next start asks again.
            Err(_) => continue,
        };
        let Ok(note) = note_of(note, &place.copy()) else {
            continue;
        };
        let (about, lost, newer) = read_note(kind, &note);
        if newer {
            found.newer.push(name_of(&about, ""));
            continue;
        }
        let when = entry.metadata().and_then(|m| m.modified());
        found.offers.push(Recovered {
            about,
            lost,
            when: when.unwrap_or_else(|_| SystemTime::now()),
            place,
        });
    }
    found.offers.sort_by_key(|o| std::cmp::Reverse(o.when));
    found.newer.sort();
    found
}

/// What to say when [`Found::newer`] has any: `app` in the language of the
/// sentence.
pub fn newer_text(app: &str, arabic: bool) -> String {
    if arabic {
        format!(
            "حفظ إصدار أحدث من «{app}» نسخة من عمل لم يُحفظ. حدّث التطبيق لاستعادته. لم تتغيّر النسخة."
        )
    } else {
        format!(
            "A newer version of {app} kept a copy of unsaved work. Update the app to get it back. The copy was left as it is."
        )
    }
}

/// How long ago something was, in words.
pub fn ago(when: SystemTime, arabic: bool) -> String {
    let minutes = when.elapsed().map_or(0, |d| d.as_secs() / 60);
    let (count, unit) = match minutes {
        0 => {
            return if arabic {
                "قبل لحظات"
            } else {
                "a moment ago"
            }
            .into();
        }
        1..=59 => (minutes, 0),
        60..=1439 => (minutes / 60, 1),
        _ => (minutes / 1440, 2),
    };
    if !arabic {
        let unit = ["minute", "hour", "day"][unit];
        let many = if count == 1 { "" } else { "s" };
        return format!("{count} {unit}{many} ago");
    }
    let forms = [
        ArabicForms {
            zero: "قبل لحظات",
            one: "قبل دقيقة",
            two: "قبل دقيقتين",
            few: "قبل {n} دقائق",
            many: "قبل {n} دقيقة",
            other: "قبل {n} دقيقة",
        },
        ArabicForms {
            zero: "قبل لحظات",
            one: "قبل ساعة",
            two: "قبل ساعتين",
            few: "قبل {n} ساعات",
            many: "قبل {n} ساعة",
            other: "قبل {n} ساعة",
        },
        ArabicForms {
            zero: "قبل لحظات",
            one: "قبل يوم",
            two: "قبل يومين",
            few: "قبل {n} أيام",
            many: "قبل {n} يومًا",
            other: "قبل {n} يوم",
        },
    ];
    forms[unit].format(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, sync::mpsc};

    thread_local! {
        /// This thread works on a drive without file locks.
        pub(super) static NO_LOCKS: Cell<bool> = const { Cell::new(false) };
    }

    const KIND: Kind = Kind {
        extension: "xlsx",
        format: 2,
    };
    const LONG: Duration = Duration::from_secs(30);

    /// A folder for copies, as an app has it.
    struct Home {
        // Dropping it deletes the folder.
        _whole: tempfile::TempDir,
        folder: PathBuf,
    }

    impl Home {
        fn path(&self) -> &Path {
            &self.folder
        }
    }

    fn home() -> Home {
        let whole = tempfile::tempdir().unwrap();
        let folder = whole.path().join(FOLDER);
        fs::create_dir(&folder).unwrap();
        Home {
            _whole: whole,
            folder,
        }
    }

    /// As if this file was written two minutes ago.
    fn age(path: &Path) {
        let file = File::options().write(true).open(path).unwrap();
        let before = SystemTime::now() - 2 * YOUNG;
        file.set_modified(before).unwrap();
    }

    fn made(text: &str) -> impl FnOnce() -> Result<Made, String> + Send + 'static {
        let bytes = text.as_bytes().to_vec();
        move || Ok(Made { bytes, lost: None })
    }

    fn of(path: &str) -> About {
        About {
            path: Some(path.into()),
            ..About::default()
        }
    }

    fn start(folder: &Path) -> Recovery {
        Recovery::start(folder, KIND).unwrap()
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The copies found once a window is closed. On macOS and Linux a process
    /// that another test starts at the same moment shares this one's locks
    /// until it runs its own program, so a copy may need a second look.
    fn after_close(folder: &Path, expected: usize) -> Vec<Recovered> {
        let start = Instant::now();
        loop {
            let offers = found(folder, KIND).offers;
            if offers.len() >= expected || start.elapsed() > Duration::from_secs(5) {
                return offers;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn work_is_found_only_when_its_window_is_gone() {
        let folder = home();
        let folder = folder.path();
        let mut window = start(folder);
        let about = About {
            path: Some("/documents/تقرير\nثانٍ.xlsx".into()),
            stamp: Some(stamp(b"original")),
            more: "sheet 2\\\ncell 3".into(),
        };
        assert!(window.is_due((1, 0)));
        window.copy((1, 0), about.clone(), || made("عمل لم يحفظ"));
        assert!(window.settle(LONG) && window.has((1, 0)));
        assert!(found(folder, KIND).offers.is_empty(), "the window is open");
        // It ends without saving or discarding, as in a crash.
        drop(window);
        let offer = after_close(folder, 1).remove(0);
        assert_eq!(offer.about, about);
        assert_eq!(offer.lost, None);
        assert_eq!(offer.read().unwrap(), "عمل لم يحفظ".as_bytes());
        assert!(found(folder, KIND).offers.is_empty(), "another offers it");
        // Taken over and then saved, it is gone.
        let mut mine = offer.adopt();
        assert!(mine.is_kept());
        mine.clear();
        assert!(!mine.is_kept());
        drop(mine);
        assert!(names(folder).is_empty());
    }

    #[test]
    fn the_last_seconds_are_copied_at_the_end() {
        let folder = home();
        let mut window = start(folder.path());
        window.copy((1, 0), About::default(), || made("one"));
        assert!(window.settle(LONG));
        // Too early for the timer, and not for the end of the session.
        assert!(!window.is_due((2, 0)));
        assert!(window.copy_now((2, 0), About::default(), LONG, || made("two")));
        assert!(
            window.copy_now((2, 0), About::default(), LONG, || made("no change")),
            "nothing is written twice"
        );
        // One that is still being written ends first.
        let (go, wait) = mpsc::channel();
        window.copy((3, 0), About::default(), || {
            move || {
                wait.recv().unwrap();
                made("three")()
            }
        });
        let short = Duration::from_millis(50);
        assert!(!window.copy_now((4, 0), About::default(), short, || made("four")));
        go.send(()).unwrap();
        assert!(window.copy_now((4, 0), About::default(), LONG, || made("four")));
        drop(window);
        let offer = after_close(folder.path(), 1).remove(0);
        assert_eq!(offer.read().unwrap(), b"four");
    }

    #[test]
    fn a_copy_that_comes_after_the_save_is_not_kept() {
        let folder = home();
        let mut window = start(folder.path());
        for round in 0..20 {
            window.copy((round, 0), About::default(), || made("late"));
            window.clear();
            assert!(window.settle(LONG));
            assert!(!window.place.copy().exists() && !window.is_kept());
        }
        // Discarded, and the window closes at once.
        window.copy((99, 0), About::default(), || {
            || {
                std::thread::sleep(Duration::from_millis(100));
                made("late")()
            }
        });
        window.clear();
        drop(window);
        assert!(names(folder.path()).is_empty());
    }

    #[test]
    fn a_copy_that_cannot_be_made_says_why_and_the_last_one_stays() {
        let folder = home();
        let mut window = start(folder.path());
        assert!(window.copy_now((1, 0), of("/a.xlsx"), LONG, || made("good")));
        assert!(!window.copy_now((2, 0), of("/a.xlsx"), LONG, || || Err("too large".into())));
        assert_eq!(window.failed(), Some(Failure::Document("too large".into())));
        // A mistake on the window's thread is the app's, and the next copy is made.
        let broken = catch_unwind(AssertUnwindSafe(|| {
            window.copy((3, 0), of("/a.xlsx"), || -> fn() -> Result<Made, String> {
                panic!("a mistake in the app")
            });
        }));
        assert!(broken.is_err() && !window.busy.load(Ordering::Acquire));
        let panics = || || -> Result<Made, String> { panic!("a mistake in the writer") };
        assert!(!window.copy_now((3, 0), of("/a.xlsx"), LONG, panics));
        assert_eq!(fs::read(window.place.copy()).unwrap(), b"good");
        // The same state is tried again.
        assert!(window.copy_now((3, 0), of("/a.xlsx"), LONG, || made("better")));
        assert_eq!(window.failed(), None);
        // Something is where the copy would go.
        fs::remove_file(window.place.copy()).unwrap();
        fs::create_dir(window.place.copy()).unwrap();
        assert!(!window.copy_now((4, 0), of("/a.xlsx"), LONG, || made("no room")));
        assert_eq!(window.failed(), Some(Failure::Folder));
        fs::remove_dir(window.place.copy()).unwrap();
        assert!(window.copy_now((4, 0), of("/a.xlsx"), LONG, || made("again")));
    }

    /// The computer stops after the note was written and before the copy was.
    #[test]
    fn a_note_is_never_taken_for_that_of_another_copy() {
        for (old, new) in [("old", "a longer one"), ("old", "new")] {
            let folder = home();
            let mut window = start(folder.path());
            assert!(window.copy_now((1, 0), of("/old.xlsx"), LONG, || made(old)));
            assert!(window.copy_now((2, 0), of("/new.xlsx"), LONG, || made(new)));
            let copy = window.place.copy();
            drop(window);
            let offer = after_close(folder.path(), 1).remove(0);
            assert_eq!(offer.about, of("/new.xlsx"));
            drop(offer);

            fs::write(&copy, old).unwrap();
            let offer = after_close(folder.path(), 1).remove(0);
            assert_eq!(offer.about, of("/old.xlsx"), "{new}");
            // And once more, for the window that goes on with it.
            let mut window = offer.adopt();
            assert!(window.copy_now((3, 0), of("/third.xlsx"), LONG, || made("the third")));
            drop(window);
            fs::write(&copy, old).unwrap();
            let offer = after_close(folder.path(), 1).remove(0);
            assert_eq!(offer.about, of("/old.xlsx"), "{new}");
        }
    }

    /// A copy that cannot be read now is not offered as the wrong file.
    #[test]
    fn a_copy_that_another_program_holds_waits_for_the_next_start() {
        let folder = home();
        let mut window = start(folder.path());
        assert!(window.copy_now((1, 0), of("/old.xlsx"), LONG, || made("old")));
        assert!(window.copy_now((2, 0), of("/new.xlsx"), LONG, || made("new")));
        let copy = window.place.copy();
        drop(window);
        drop(after_close(folder.path(), 1));
        #[cfg(windows)]
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            let mut alone = File::options();
            alone.read(true).share_mode(0).open(&copy).unwrap()
        };
        #[cfg(unix)]
        let may = |mode| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&copy, fs::Permissions::from_mode(mode)).unwrap();
        };
        #[cfg(unix)]
        may(0o000);
        // An administrator on Linux may read everything.
        if fs::read(&copy).is_err() {
            assert!(found(folder.path(), KIND).offers.is_empty());
        }
        #[cfg(windows)]
        drop(held);
        #[cfg(unix)]
        may(0o600);
        let offer = after_close(folder.path(), 1).remove(0);
        assert_eq!(offer.about, of("/new.xlsx"));
        assert_eq!(offer.read().unwrap(), b"new");
    }

    #[test]
    fn copies_of_every_older_version_are_read() {
        let folder = home();
        let folder = folder.path();
        let write = |name: &str, text: &str| fs::write(folder.join(name), text).unwrap();
        // Before the notes had versions: a stamp or what is missing, the path.
        write("a-1-0.txt", "8-00000000000000ff\n/documents/a.xlsx\n");
        write("a-1-0.xlsx", "a");
        write("b-1-0.txt", "plain charts notes\n\n");
        write("b-1-0.xlsx", "b");
        // Without any note.
        write("c-1-0.xlsx", "c");
        // The first notes with a version, and an older format of the app.
        write(
            "d-1-0.txt",
            "maktab-unsaved 1\nformat 1\npath /documents/d.xlsx\nstamp 1-ab\nlost charts\nmore x\\ny\nlater word\n",
        );
        write("d-1-0.xlsx", "d");
        let mut offers = found(folder, KIND).offers;
        offers.sort_by(|a, b| a.place.id.cmp(&b.place.id));
        let [a, b, c, d] = &offers[..] else {
            panic!("{} were found", offers.len())
        };
        assert_eq!(a.about.stamp.as_deref(), Some("8-00000000000000ff"));
        assert_eq!(a.name("Untitled"), "a.xlsx");
        assert_eq!(a.lost, None);
        assert_eq!(b.about, About::default());
        assert_eq!(b.lost, Some(vec!["charts".into(), "notes".into()]));
        assert_eq!(b.name("Untitled"), "Untitled");
        assert_eq!((&c.about, &c.lost), (&About::default(), &None));
        assert_eq!(d.name(""), "d.xlsx");
        assert_eq!(d.about.stamp.as_deref(), Some("1-ab"));
        assert_eq!(d.lost, Some(vec!["charts".into()]));
        assert_eq!(d.about.more, "x\ny");
    }

    #[test]
    fn a_copy_of_a_newer_version_is_named_and_left_alone() {
        let folder = home();
        let folder = folder.path();
        let files = [
            ("a-1-0.txt", "maktab-unsaved 2\npath /documents/a.xlsx\n"),
            ("a-1-0.xlsx", "a"),
            ("b-1-0.txt", "maktab-unsaved 1\nformat 3\n"),
            ("b-1-0.xlsx", "b"),
        ];
        for (name, text) in files {
            fs::write(folder.join(name), text).unwrap();
        }
        for _ in 0..2 {
            let found = found(folder, KIND);
            assert!(found.offers.is_empty());
            assert_eq!(found.newer, ["", "a.xlsx"]);
        }
        for (name, text) in files {
            assert_eq!(fs::read_to_string(folder.join(name)).unwrap(), text);
        }
        assert!(newer_text("Jadawel", false).contains("Update the app"));
        assert!(newer_text("جداول", true).contains("جداول"));
    }

    #[test]
    fn what_windows_that_are_gone_left_is_swept_away() {
        let folder = home();
        let folder = folder.path();
        let gone = [
            "a1-1-0.txt",
            "a1-1-0.lock",
            "b2-1-0.txt",
            ".c3-1-0.x1.part",
            ".d4-1-0.y2.part",
        ];
        for name in gone {
            fs::write(folder.join(name), "x").unwrap();
        }
        // Its window is only just starting, for all that can be told.
        for name in ["e5-1-0.txt", "e5-1-0.lock"] {
            fs::write(folder.join(name), "x").unwrap();
        }
        age(&folder.join("a1-1-0.lock"));
        fs::write(folder.join("d4-1-0.xlsx"), "whole").unwrap();
        fs::write(folder.join("not ours.docx"), "x").unwrap();
        let mut open = start(folder);
        assert!(open.copy_now((1, 0), About::default(), LONG, || made("open")));
        let busy = format!(".{}.z.part", open.place.id);
        fs::write(folder.join(&busy), "x").unwrap();
        let offers = found(folder, KIND).offers;
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].read().unwrap(), b"whole");
        let id = &open.place.id;
        let mut expected = vec![
            busy,
            format!("{id}.lock"),
            format!("{id}.txt"),
            format!("{id}.xlsx"),
            "d4-1-0.lock".into(),
            "d4-1-0.xlsx".into(),
            "e5-1-0.lock".into(),
            "e5-1-0.txt".into(),
            "not ours.docx".into(),
        ];
        expected.sort();
        assert_eq!(names(folder), expected);
    }

    #[test]
    fn files_of_others_stay_whatever_folder_an_app_gives() {
        let folder = home();
        let folder = folder.path();
        let mut keep = [
            "recent.txt",
            "app.lock",
            "~$1a-2-3.xlsx",
            "1a-2-4.odt",
            "1a-2-4.txt",
        ];
        keep.sort_unstable();
        for name in keep.iter().chain(&["1a-2-5.txt"]) {
            fs::write(folder.join(name), "x").unwrap();
            age(&folder.join(name));
        }
        assert!(found(folder, KIND).offers.is_empty());
        assert_eq!(names(folder), keep);

        // Not the folder for copies: nothing is touched, not even its own.
        let other = folder.with_file_name("documents");
        fs::create_dir(&other).unwrap();
        for name in ["1a-2-5.txt", "1a-2-6.xlsx"] {
            fs::write(other.join(name), "x").unwrap();
        }
        assert!(found(&other, KIND).offers.is_empty());
        assert!(Recovery::start(&other, KIND).is_none());
        assert_eq!(names(&other), ["1a-2-5.txt", "1a-2-6.xlsx"]);
        for name in ["", "1a-2", "1a-2-3-4", "1a-2-", "1A-2-3", "1a--3", "x-2-3"] {
            assert!(!is_id(name), "{name:?}");
        }
        assert!(is_id("18a3f-4242-0"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_leads_to_no_folder_and_is_no_lock() {
        use std::os::unix::fs::symlink;
        let folder = home();
        let aside = tempfile::tempdir().unwrap();
        let link = aside.path().join(FOLDER);
        symlink(folder.path(), &link).unwrap();
        assert!(Recovery::start(&link, KIND).is_none());
        let target = aside.path().join("target");
        symlink(&target, folder.path().join("1a-2-3.lock")).unwrap();
        fs::write(folder.path().join("1a-2-3.xlsx"), "x").unwrap();
        assert!(found(folder.path(), KIND).offers.is_empty());
        assert!(!target.exists());
    }

    #[test]
    fn a_copy_counts_only_once_it_is_written() {
        let folder = home();
        let mut window = start(folder.path());
        let (go, wait) = mpsc::channel();
        window.copy((1, 0), About::default(), || {
            move || {
                wait.recv().unwrap();
                made("one")()
            }
        });
        assert!(!window.has((1, 0)) && !window.is_due((1, 0)));
        go.send(()).unwrap();
        assert!(window.settle(LONG) && window.has((1, 0)));
        // One that fails changes nothing about the one that is there.
        assert!(!window.copy_now((2, 0), About::default(), LONG, || || Err("no".into())));
        assert!(window.has((1, 0)) && !window.has((2, 0)));
        window.clear();
        assert!(!window.has((1, 0)));
    }

    #[test]
    fn what_was_typed_during_a_save_keeps_its_copy() {
        let folder = home();
        let mut window = start(folder.path());
        assert!(window.copy_now((2, 0), About::default(), LONG, || made("typed since")));
        window.saved((1, 0), (2, 0));
        assert!(window.is_kept() && window.has((2, 0)));
        // Without a copy of it yet, the next one does not wait.
        assert!(!window.is_due((2, 0)) && window.is_due((3, 0)));
        window.saved((3, 0), (3, 0));
        assert!(!window.is_kept() && !window.place.copy().exists());
    }

    /// Another program can delete the lock file between its opening and its
    /// locking, when it takes the window for one that is gone.
    #[test]
    fn a_lock_whose_file_was_exchanged_protects_nothing() {
        let folder = home();
        let path = folder.path().join("1a-2-3.lock");
        let file = File::create_new(&path).unwrap();
        assert!(is_still(&file, &path));
        fs::rename(&path, folder.path().join("away")).unwrap();
        assert!(!is_still(&file, &path));
        fs::write(&path, "").unwrap();
        assert!(!is_still(&file, &path));
    }

    #[test]
    fn a_drive_without_locks_goes_by_the_process() {
        NO_LOCKS.set(true);
        let folder = home();
        let folder = folder.path();
        let mut window = start(folder);
        assert!(window.copy_now((1, 0), About::default(), LONG, || made("open")));
        // Of a process that runs, and is not this one: the first of the system.
        let first = if cfg!(windows) { 4 } else { 1 };
        fs::write(folder.join(format!("1a-{first}-0.xlsx")), "running").unwrap();
        // No process has this number.
        fs::write(folder.join("1a-4294967294-0.xlsx"), "gone").unwrap();
        let mut offers = found(folder, KIND).offers;
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].read().unwrap(), b"gone");
        // This process has it now, and says so to the others.
        let mine = offers.remove(0).adopt();
        assert!(found(folder, KIND).offers.is_empty());
        let holder = fs::read_to_string(mine.place.file("lock")).unwrap();
        assert_eq!(holder, std::process::id().to_string());
        drop((mine, window));
        assert_eq!(found(folder, KIND).offers.len(), 2);
    }

    #[test]
    fn a_path_that_is_no_text_comes_back_as_it_was() {
        #[cfg(unix)]
        let name: std::ffi::OsString =
            std::os::unix::ffi::OsStringExt::from_vec(b"/a/\xff\xfe b.xlsx".to_vec());
        #[cfg(windows)]
        let name: std::ffi::OsString =
            std::os::windows::ffi::OsStringExt::from_wide(&[0x43, 0x3a, 0x5c, 0xd800, 0x61]);
        let about = About {
            path: Some(name.into()),
            ..About::default()
        };
        assert!(about.path.as_ref().unwrap().to_str().is_none());
        let text = note(KIND, &about, None);
        assert_eq!(read_note(KIND, &text).0, about);
        for wrong in ["", "4", "zzzz", "\u{e9}\u{e9}"] {
            assert_eq!(from_raw_path(wrong), None, "{wrong}");
        }
        assert!(!note(KIND, &of("/a.xlsx"), None).contains("raw-path"));
    }

    #[test]
    fn a_window_with_a_file_offers_only_its_copies() {
        let folder = home();
        let (one, two) = (folder.path().join("one"), folder.path().join("two"));
        fs::write(&one, "1").unwrap();
        fs::write(&two, "2").unwrap();
        let copies = folder.path().join("recovery");
        for path in [&one, &two] {
            let about = of(path.to_str().unwrap());
            assert!(start(&copies).copy_now((1, 0), about, LONG, || made("work")));
        }
        assert_eq!(after_close(&copies, 2).len(), 2);
        let mut found = found(&copies, KIND);
        // Another way to write the same place.
        found.only_of(Some(&folder.path().join(".").join("two")));
        assert_eq!(found.offers.len(), 1);
        assert_eq!(found.offers[0].name(""), "two");
        found.only_of(None);
        assert_eq!(found.offers.len(), 1);
    }

    #[test]
    fn a_large_document_is_copied_less_often() {
        let folder = home();
        let mut window = start(folder.path());
        window.copy((1, 0), About::default(), || {
            std::thread::sleep(Duration::from_millis(200));
            made("took the window's thread long")
        });
        assert!(window.settle(LONG));
        let next = window.outcome().next.unwrap();
        assert!(next > Instant::now() + Duration::from_secs(30));
        assert!(next <= Instant::now() + MOST);
        // Saved: the next change is the first one again.
        window.clear();
        assert!(window.is_due((2, 0)));
    }

    #[test]
    fn times_are_told_in_words() {
        let at = |minutes: u64| SystemTime::now() - Duration::from_secs(minutes * 60 + 5);
        for (minutes, english, arabic) in [
            (0, "a moment ago", "قبل لحظات"),
            (1, "1 minute ago", "قبل دقيقة"),
            (3, "3 minutes ago", "قبل 3 دقائق"),
            (25, "25 minutes ago", "قبل 25 دقيقة"),
            (125, "2 hours ago", "قبل ساعتين"),
            (11 * 1440, "11 days ago", "قبل 11 يومًا"),
        ] {
            assert_eq!(ago(at(minutes), false), english);
            assert_eq!(ago(at(minutes), true), arabic);
        }
    }
}
