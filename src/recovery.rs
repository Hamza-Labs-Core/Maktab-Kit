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
use crate::{plural::ArabicForms, store::retry_while_in_use};
use std::{
    fs::{self, File, TryLockError},
    io::{self, Write},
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
pub const LAST_COPY: Duration = Duration::from_secs(10);

/// The folder where `app` keeps its copies, for this user only. "Delete my
/// data" of the uninstaller takes it away with the rest of the app's data.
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
    Some(base.join(app).join("recovery"))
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

fn note(kind: Kind, about: &About, lost: Option<&[String]>) -> String {
    let mut text = format!("{HEAD}{NOTE}\nformat {}\n", kind.format);
    if let Some(path) = &about.path {
        text += &format!("path {}\n", packed(&path.to_string_lossy()));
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
            "stamp" => about.stamp = Some(unpacked(rest)),
            "lost" => lost = Some(names(&unpacked(rest))),
            "more" => about.more = unpacked(rest),
            _ => {}
        }
    }
    (about, lost, newer)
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
        })
    }
}

/// The end of the name of a file that is being written.
const PART: &str = ".part";

impl Drop for Place {
    fn drop(&mut self) {
        // A copy that was not removed on purpose stays to be found.
        if !self.copy().exists() {
            let _ = fs::remove_file(self.file("lock"));
        }
    }
}

fn lock(folder: &Path, id: &str) -> Option<File> {
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join(format!("{id}.lock")))
        .ok()?;
    match file.try_lock() {
        Ok(()) => Some(file),
        // Some file systems have no locks. A copy there is found by the next
        // start even while its window is open, which is better than never.
        Err(TryLockError::Error(_)) => Some(file),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// How the last copy went.
#[derive(Default)]
struct Outcome {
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
    /// The state of the last copy.
    copied: Option<State>,
    /// A copy may be there: one was started or taken over, and not removed since.
    kept: bool,
    /// The copy was removed, and none was started since.
    cleared: bool,
    /// `finish` already settled this window, so `Drop` does not wait again.
    finished: bool,
}

impl Recovery {
    /// A place in `folder` for the copies of one document. `None` if the
    /// folder cannot be written: tell the person that there will be no copy.
    pub fn start(folder: &Path, kind: Kind) -> Option<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        fs::create_dir_all(folder).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let id = format!(
            "{now:x}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let lock = lock(folder, &id)?;
        Some(Self::at(Place {
            folder: folder.to_owned(),
            id,
            kind,
            _lock: lock,
        }))
    }

    fn at(place: Place) -> Self {
        Self {
            place: Arc::new(place),
            round: Arc::default(),
            busy: Arc::default(),
            outcome: Arc::default(),
            copied: None,
            kept: false,
            cleared: false,
            finished: false,
        }
    }

    fn outcome(&self) -> std::sync::MutexGuard<'_, Outcome> {
        self.outcome.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the last copy is of this state, and was written.
    pub fn has(&self, state: State) -> bool {
        self.copied == Some(state) && self.outcome().failure.is_none()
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

    /// Make a copy, unless the last one is of the same state or is still being
    /// written. `prepare` runs here and takes what the copy needs from the
    /// document; what it returns runs beside this thread and gives the bytes.
    pub fn copy<M>(&mut self, state: State, about: About, prepare: impl FnOnce() -> M)
    where
        M: FnOnce() -> Result<Made, String> + Send + 'static,
    {
        self.finished = false;
        if self.has(state) || self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let start = Instant::now();
        let make = prepare();
        let window = start.elapsed() * WINDOW_SHARE;
        self.copied = Some(state);
        self.kept = true;
        self.cleared = false;
        let round = self.round.load(Ordering::Acquire);
        let place = self.place.clone();
        let rounds = self.round.clone();
        let (busy, outcome) = (self.busy.clone(), self.outcome.clone());
        let work = move || {
            let current = || rounds.load(Ordering::Acquire) == round;
            let start = Instant::now();
            let mut size = 0;
            let made = catch_unwind(AssertUnwindSafe(make))
                .unwrap_or_else(|_| Err("the document cannot be written".into()));
            let failure = match made {
                Err(reason) => Some(Failure::Document(reason)),
                Ok(_) if !current() => None,
                Ok(made) => {
                    size = made.bytes.len() as u64;
                    let note = note(place.kind, &about, made.lost.as_deref());
                    // The note first: a copy is never without one.
                    let written = place
                        .write(note.as_bytes(), &place.file("txt"))
                        .and_then(|()| place.write(&made.bytes, &place.copy()));
                    // Saved or discarded while this was written. The copy goes,
                    // as the save took it away before it came.
                    if !current() {
                        place.remove();
                    }
                    written.err().map(|_| Failure::Folder)
                }
            };
            let pause = (start.elapsed() * SHARE)
                .max(window)
                .max(Duration::from_secs(size / BYTES_A_SECOND))
                .clamp(EVERY, MOST);
            *outcome.lock().unwrap_or_else(PoisonError::into_inner) = Outcome {
                failure,
                next: Some(Instant::now() + pause),
            };
            // An idle worker must not keep the copy of a closed window locked.
            drop(place);
            busy.store(false, Ordering::Release);
        };
        let worker = std::thread::Builder::new().name("unsaved copy".into());
        if worker.spawn(work).is_err() {
            self.busy.store(false, Ordering::Release);
            self.copied = None;
        }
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

    /// The work is saved, or not wanted.
    pub fn clear(&mut self) {
        self.copied = None;
        self.kept = false;
        self.cleared = true;
        self.outcome().next = None;
        self.round.fetch_add(1, Ordering::AcqRel);
        self.place.remove();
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
        self.settle(LAST_COPY);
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

/// Remove what windows that are gone left besides their copies: notes and
/// locks without a copy, and files that were being written.
fn sweep(folder: &Path, kind: Kind) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let part = owner_of_part(name);
        let Some(id) = part
            .or_else(|| name.strip_suffix(".lock"))
            .or_else(|| name.strip_suffix(".txt"))
            .filter(|id| !id.is_empty() && !id.starts_with('.'))
        else {
            continue;
        };
        let has_copy = folder.join(format!("{id}.{}", kind.extension)).exists();
        if part.is_none() && has_copy {
            continue;
        }
        // A window that is open holds its lock.
        let Some(lock) = lock(folder, id) else {
            continue;
        };
        if part.is_some() {
            let _ = fs::remove_file(entry.path());
        }
        let place = Place {
            folder: folder.to_owned(),
            id: id.to_owned(),
            kind,
            _lock: lock,
        };
        // The window may have written its copy just before it went.
        if !place.copy().exists() {
            place.remove();
            // Dropping it takes the lock away.
        }
    }
}

/// The unsaved work left in `folder`. That of a window which is still open is
/// not listed, and what is listed is held: another window does not offer it.
pub fn found(folder: &Path, kind: Kind) -> Found {
    sweep(folder, kind);
    let mut found = Found::default();
    let Ok(entries) = fs::read_dir(folder) else {
        return found;
    };
    let ending = format!(".{}", kind.extension);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_suffix(ending.as_str()))
            .filter(|id| !id.is_empty() && !id.starts_with('.'))
        else {
            continue;
        };
        let Some(lock) = lock(folder, id) else {
            continue;
        };
        let place = Place {
            folder: folder.to_owned(),
            id: id.to_owned(),
            kind,
            _lock: lock,
        };
        let note = match fs::read(place.file("txt")) {
            Ok(note) => String::from_utf8_lossy(&note).into_owned(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            // It cannot be told whose copy this is. The next start asks again.
            Err(_) => continue,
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
    use std::sync::mpsc;

    const KIND: Kind = Kind {
        extension: "xlsx",
        format: 2,
    };
    const LONG: Duration = Duration::from_secs(30);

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
        let folder = tempfile::tempdir().unwrap();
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
        let folder = tempfile::tempdir().unwrap();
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
        let folder = tempfile::tempdir().unwrap();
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
        let folder = tempfile::tempdir().unwrap();
        let mut window = start(folder.path());
        assert!(window.copy_now((1, 0), of("/a.xlsx"), LONG, || made("good")));
        assert!(!window.copy_now((2, 0), of("/a.xlsx"), LONG, || || Err("too large".into())));
        assert_eq!(window.failed(), Some(Failure::Document("too large".into())));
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

    #[test]
    fn copies_of_every_older_version_are_read() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let write = |name: &str, text: &str| fs::write(folder.join(name), text).unwrap();
        // Before the notes had versions: a stamp or what is missing, the path.
        write("a.txt", "8-00000000000000ff\n/documents/a.xlsx\n");
        write("a.xlsx", "a");
        write("b.txt", "plain charts notes\n\n");
        write("b.xlsx", "b");
        // Without any note.
        write("c.xlsx", "c");
        // The first notes with a version, and an older format of the app.
        write(
            "d.txt",
            "maktab-unsaved 1\nformat 1\npath /documents/d.xlsx\nstamp 1-ab\nlost charts\nmore x\\ny\nlater word\n",
        );
        write("d.xlsx", "d");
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
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        let files = [
            ("a.txt", "maktab-unsaved 2\npath /documents/a.xlsx\n"),
            ("a.xlsx", "a"),
            ("b.txt", "maktab-unsaved 1\nformat 3\n"),
            ("b.xlsx", "b"),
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
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path();
        for name in ["a1.txt", "a1.lock", "b2.txt", ".c3.x1.part", ".d4.y2.part"] {
            fs::write(folder.join(name), "x").unwrap();
        }
        fs::write(folder.join("d4.xlsx"), "whole").unwrap();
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
            "d4.lock".into(),
            "d4.xlsx".into(),
            "not ours.docx".into(),
        ];
        expected.sort();
        assert_eq!(names(folder), expected);
    }

    #[test]
    fn a_window_with_a_file_offers_only_its_copies() {
        let folder = tempfile::tempdir().unwrap();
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
        let folder = tempfile::tempdir().unwrap();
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
