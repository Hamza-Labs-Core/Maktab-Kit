// SPDX-License-Identifier: MPL-2.0
//! The Maktab-wide settings: language, theme and dark page, one choice for
//! every Maktab app of this user.
//!
//! They live in one small file that belongs to the kit, outside every app's
//! own folder:
//!
//! | System | File |
//! | --- | --- |
//! | Windows | `%APPDATA%\Maktab\Shared\settings.json` |
//! | macOS | `~/Library/Application Support/Maktab/Shared/settings.json` |
//! | Linux | `$XDG_CONFIG_HOME/Maktab/Shared/settings.json` (`~/.config`) |
//!
//! No Slint in here, so an app with its own Settings window can use it too:
//!
//! ```no_run
//! use maktab_kit::shared::{Choices, Store, Theme};
//!
//! let store = Store::user().expect("a user profile");
//! // Once, at start: hand over the app's own choices. Whatever the shared
//! // file already says wins.
//! let own = Choices { theme: Some(Theme::Dark), ..Choices::default() };
//! let choices = store.adopt(&own).unwrap_or(own);
//! apply(choices.values());
//! // Follow the other apps, for as long as `watch` lives. The closure runs
//! // on the watching thread: send the values to the UI thread.
//! let watch = store.watch(|choices| apply(choices.values()));
//! // The user picked something in this app.
//! let picked = Choices { theme: Some(Theme::Light), ..Choices::default() };
//! if store.change(&picked).is_err() { /* applies in this app only: say so */ }
//! # fn apply(_: maktab_kit::shared::Values) {}
//! # drop(watch);
//! ```
//!
//! # The file
//!
//! ```json
//! {"version":1,"language":"arabic","theme":"dark","dark_page":"slate","dark_pages":true}
//! ```
//!
//! - A field that is absent was never chosen: the app follows the system.
//! - Writing changes only the fields that were picked, under a lock, in a
//!   new file that is swapped in whole. Fields this version does not know
//!   stay as they are.
//! - The meaning of a field never changes. A newer version adds fields or
//!   values; a value this version does not know counts as not chosen and
//!   stays in the file until the user picks another.
//! - A damaged file is read from the copy of the last good one next to it.
//!   A file that cannot be read never stops an app: it keeps what it has.
use serde_json::{Map, Value};
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

pub mod system;
mod watch;
pub use watch::Watch;

/// The layout this version writes.
const VERSION: u64 = 1;
const FILE: &str = "settings.json";
const BACKUP: &str = "settings.json.bak";
const LOCK: &str = "settings.lock";
/// Ends the name of a file on its way in; only the holder of the lock has one.
const INCOMING: &str = ".new";
/// Far more than the file ever needs; anything longer is not ours.
const LONGEST: u64 = 64 * 1024;
/// How long a write waits for another app that is writing.
const PATIENCE: Duration = Duration::from_millis(1500);

/// What [`Store::remove`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removed {
    /// The shared settings are gone, or never were there.
    Gone,
    /// Nothing was deleted: the folder is a link (a junction on Windows), or
    /// not a folder at all.
    Kept,
}

/// A symbolic link, or on Windows any reparse point such as a junction.
fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

/// The language of the interface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    System,
    Arabic,
    English,
}

/// Dark or light.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

/// The dark page, in the order of `paper::THEMES`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DarkPage {
    #[default]
    Graphite,
    Slate,
    WarmCharcoal,
}

/// A value kept as a word in the file.
trait Word: Copy + PartialEq + 'static {
    const WORDS: &'static [(&'static str, Self)];
    fn word(self) -> &'static str {
        let found = Self::WORDS.iter().find(|(_, v)| *v == self);
        found.expect("every value has a word").0
    }
    fn from_word(word: &str) -> Option<Self> {
        Self::WORDS
            .iter()
            .find(|(w, _)| *w == word)
            .map(|(_, v)| *v)
    }
}

impl Word for Language {
    const WORDS: &'static [(&'static str, Self)] = &[
        ("system", Self::System),
        ("arabic", Self::Arabic),
        ("english", Self::English),
    ];
}
impl Word for Theme {
    const WORDS: &'static [(&'static str, Self)] = &[
        ("system", Self::System),
        ("light", Self::Light),
        ("dark", Self::Dark),
    ];
}
impl Word for DarkPage {
    const WORDS: &'static [(&'static str, Self)] = &[
        ("graphite", Self::Graphite),
        ("slate", Self::Slate),
        ("warm-charcoal", Self::WarmCharcoal),
    ];
}

impl DarkPage {
    /// Its number in `paper::theme` and `PageView.choice`: 1, 2 or 3.
    pub fn number(self) -> i32 {
        self as i32 + 1
    }

    /// The page with this number in `paper::theme`.
    pub fn from_number(number: i32) -> Option<Self> {
        [Self::Graphite, Self::Slate, Self::WarmCharcoal]
            .into_iter()
            .find(|page| page.number() == number)
    }
}

/// What the user chose; `None` where nothing was ever chosen. Also a change:
/// the fields that are `Some` are the ones to set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Choices {
    pub language: Option<Language>,
    pub theme: Option<Theme>,
    pub dark_page: Option<DarkPage>,
    /// Show pages on the dark page in the dark theme.
    pub dark_pages: Option<bool>,
}

/// The choices with the defaults filled in: follow the system, dark pages on,
/// Graphite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Values {
    pub language: Language,
    pub theme: Theme,
    pub dark_page: DarkPage,
    pub dark_pages: bool,
}

impl Choices {
    pub fn values(self) -> Values {
        Values {
            language: self.language.unwrap_or_default(),
            theme: self.theme.unwrap_or_default(),
            dark_page: self.dark_page.unwrap_or_default(),
            dark_pages: self.dark_pages.unwrap_or(true),
        }
    }

    /// These choices, and `other`'s where nothing was chosen here.
    pub fn or(self, other: Self) -> Self {
        Self {
            language: self.language.or(other.language),
            theme: self.theme.or(other.theme),
            dark_page: self.dark_page.or(other.dark_page),
            dark_pages: self.dark_pages.or(other.dark_pages),
        }
    }

    pub fn is_empty(self) -> bool {
        self == Self::default()
    }

    fn read(fields: &Map<String, Value>) -> Self {
        fn word<T: Word>(fields: &Map<String, Value>, name: &str) -> Option<T> {
            fields.get(name)?.as_str().and_then(T::from_word)
        }
        Self {
            language: word(fields, "language"),
            theme: word(fields, "theme"),
            dark_page: word(fields, "dark_page"),
            dark_pages: fields.get("dark_pages").and_then(Value::as_bool),
        }
    }

    fn fields(self) -> impl Iterator<Item = (&'static str, Value)> {
        [
            ("language", self.language.map(|v| v.word().into())),
            ("theme", self.theme.map(|v| v.word().into())),
            ("dark_page", self.dark_page.map(|v| v.word().into())),
            ("dark_pages", self.dark_pages.map(Value::Bool)),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name, value?)))
    }
}

/// Why the shared choices could not be read.
#[derive(Debug)]
pub enum NotRead {
    /// No app has written any yet.
    Missing,
    /// The file is damaged and there is no good copy.
    Damaged,
    /// Something keeps the file from being read now; it may work later.
    Unreadable(io::Error),
}

impl std::fmt::Display for NotRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("no shared settings yet"),
            Self::Damaged => f.write_str("the shared settings file is damaged"),
            Self::Unreadable(e) => write!(f, "the shared settings file cannot be read: {e}"),
        }
    }
}

impl std::error::Error for NotRead {}

/// The shared settings file of one user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Store {
    folder: PathBuf,
}

/// Lets go of the lock before the file closes: on Unix a copy of the
/// descriptor in a child started meanwhile would keep it otherwise.
struct Held(Option<File>);

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            let _ = file.unlock();
        }
    }
}

impl Store {
    /// This user's settings. `None` when the system names no profile folder.
    /// `MAKTAB_SETTINGS_DIR` replaces the folder, for tests and trials.
    pub fn user() -> Option<Self> {
        let var = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        if let Some(folder) = var("MAKTAB_SETTINGS_DIR") {
            return Some(Self::at(folder));
        }
        let root = if cfg!(windows) {
            var("APPDATA")
        } else if cfg!(target_os = "macos") {
            var("HOME").map(|home| home.join("Library/Application Support"))
        } else {
            var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|home| home.join(".config")))
        }?;
        Some(Self::at(root.join("Maktab").join("Shared")))
    }

    /// The settings kept in `folder`, which holds nothing else.
    pub fn at(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// What the user chose, in any app.
    pub fn read(&self) -> Result<Choices, NotRead> {
        self.fields().map(|fields| Choices::read(&fields))
    }

    /// Set the fields of `change`, in the file as it is at that moment, and
    /// return every choice in it. Waits up to a second and a half for another
    /// app that is writing. On an error nothing in the file has changed.
    pub fn change(&self, change: &Choices) -> io::Result<Choices> {
        self.write(|fields| fields.extend(change.fields().map(|(k, v)| (k.to_owned(), v))))
    }

    /// At start: hand over the choices this app kept by itself. They are
    /// written only where no app has written a choice yet; a choice that is
    /// in the file always wins. An app without choices writes nothing.
    pub fn adopt(&self, own: &Choices) -> io::Result<Choices> {
        let wanted = |fields: &Map<String, Value>| {
            own.fields()
                .filter(|(name, _)| !fields.contains_key(*name))
                .map(|(name, value)| (name.to_owned(), value))
                .collect::<Vec<_>>()
        };
        match self.fields() {
            Ok(fields) if wanted(&fields).is_empty() => return Ok(Choices::read(&fields)),
            Err(NotRead::Unreadable(e)) => return Err(e),
            Err(_) if own.is_empty() => return Ok(Choices::default()),
            _ => {}
        }
        self.write(|fields| {
            // Asked again under the lock: another app may have been first.
            let own = wanted(fields);
            fields.extend(own);
        })
    }

    /// Call `changed` with the choices whenever another app (or this one)
    /// changed them, or the system's theme changed. The thread sleeps in the
    /// system until the folder changes, so watching costs nothing while
    /// nothing happens. On macOS and Linux, which do not tell it about a new
    /// theme, it asks every ten seconds, but only while the choice is to
    /// follow the system. Dropping the [`Watch`] ends it.
    ///
    /// `changed` runs on that thread and may repeat values it has given
    /// before. It is not called for the state at the start.
    pub fn watch(&self, changed: impl Fn(Choices) + Send + 'static) -> Watch {
        self.watch_until(move |choices, _| {
            changed(choices.unwrap_or_default());
            true
        })
    }

    /// As [`Store::watch`]; `changed` is asked again later while it says it
    /// could not take the choices. It gets the choices, unless the file could
    /// never be read, and whether the system is dark, where that is known.
    pub(crate) fn watch_until(
        &self,
        changed: impl Fn(Option<Choices>, Option<bool>) -> bool + Send + 'static,
    ) -> Watch {
        // The folder has to be there to be watched.
        let _ = self.make_folder();
        Watch::start(self.clone(), Box::new(changed))
    }

    /// Remove the shared settings, for the uninstaller of the last Maktab
    /// app, when the user asked to delete their data. Only what this module
    /// writes is removed; the folder goes when nothing else is in it. A folder
    /// that is a link is never followed: it stays, with what it leads to, and
    /// the uninstaller names it among what it kept.
    pub fn remove(&self) -> io::Result<Removed> {
        // Without a `/` at the end, which would look behind a link.
        let folder: PathBuf = self.folder.components().collect();
        match fs::symlink_metadata(&folder) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Removed::Gone),
            Err(e) => return Err(e),
            Ok(meta) if is_link(&meta) || !meta.is_dir() => return Ok(Removed::Kept),
            Ok(_) => {}
        }
        {
            let _held = self.lock()?;
            self.sweep();
            for name in [FILE, BACKUP] {
                match fs::remove_file(self.folder.join(name)) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
        }
        let _ = fs::remove_file(self.folder.join(LOCK));
        let _ = fs::remove_dir(&folder);
        Ok(Removed::Gone)
    }

    fn fields(&self) -> Result<Map<String, Value>, NotRead> {
        match load(&self.folder.join(FILE)) {
            Err(NotRead::Damaged) => load(&self.folder.join(BACKUP)).map_err(|_| NotRead::Damaged),
            other => other,
        }
    }

    fn write(&self, edit: impl FnOnce(&mut Map<String, Value>)) -> io::Result<Choices> {
        self.make_folder()?;
        let _held = self.lock()?;
        let mut fields = match retry(|| match self.fields() {
            Err(NotRead::Unreadable(e)) => Err(e),
            other => Ok(other),
        })? {
            Ok(fields) => fields,
            Err(_) => Map::new(),
        };
        let before = fields.clone();
        edit(&mut fields);
        // Damaged files are written anew even when nothing changed.
        if fields == before && load(&self.folder.join(FILE)).is_ok() {
            return Ok(Choices::read(&fields));
        }
        if !fields.get("version").is_some_and(Value::is_u64) {
            fields.insert("version".into(), VERSION.into());
        }
        let text = serde_json::to_vec(&fields)?;
        self.sweep();
        self.swap_in(FILE, &text, true)?;
        // Only ever read when the file is damaged, so it may fail or be lost.
        let _ = self.swap_in(BACKUP, &text, false);
        Ok(Choices::read(&fields))
    }

    fn make_folder(&self) -> io::Result<()> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        // On Windows the profile folder already gives access to its user only.
        builder.create(&self.folder)
    }

    /// Only one app writes at a time. The system frees the lock of an app
    /// that ends, however it ends.
    fn lock(&self) -> io::Result<Held> {
        let mut options = File::options();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let path = self.folder.join(LOCK);
        let file = retry(|| options.open(&path))?;
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Held(Some(file))),
                // A file system without locks (some network homes): the swap
                // alone still keeps the file whole.
                Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Unsupported => {
                    return Ok(Held(None));
                }
                Err(TryLockError::Error(e)) => return Err(e),
                Err(TryLockError::WouldBlock) if start.elapsed() < PATIENCE => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "another app keeps the shared settings locked",
                    ));
                }
            }
        }
    }

    /// Remove what an app that ended in the middle of a write left behind.
    /// Only under the lock, when no other write is under way.
    fn sweep(&self) {
        for entry in fs::read_dir(&self.folder).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(FILE) && name.ends_with(INCOMING) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn swap_in(&self, name: &str, text: &[u8], lasting: bool) -> io::Result<()> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let mut incoming = OsString::from(name);
        incoming.push(format!(".{}-{count}{INCOMING}", std::process::id()));
        let incoming = self.folder.join(incoming);
        let write = || {
            let mut options = File::options();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&incoming)?;
            file.write_all(text)?;
            if lasting {
                file.sync_all()?;
            }
            drop(file);
            retry(|| fs::rename(&incoming, self.folder.join(name)))
        };
        let result = write();
        if result.is_err() {
            let _ = fs::remove_file(&incoming);
        }
        result
    }
}

/// On Windows a virus scanner or a backup can hold a file for a moment.
fn retry<T>(mut run: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let start = Instant::now();
    loop {
        match run() {
            // Access denied, sharing violation, lock violation.
            Err(e)
                if cfg!(windows)
                    && matches!(e.raw_os_error(), Some(5 | 32 | 33))
                    && start.elapsed() < PATIENCE =>
            {
                std::thread::sleep(Duration::from_millis(15));
            }
            result => return result,
        }
    }
}

fn load(path: &Path) -> Result<Map<String, Value>, NotRead> {
    let mut text = Vec::new();
    match File::open(path).and_then(|file| file.take(LONGEST + 1).read_to_end(&mut text)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(NotRead::Missing),
        Err(e) => return Err(NotRead::Unreadable(e)),
        Ok(_) if text.len() as u64 > LONGEST => return Err(NotRead::Damaged),
        Ok(_) => {}
    }
    // Some editors put a byte order mark first.
    let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&text);
    match serde_json::from_slice(text) {
        Ok(Value::Object(fields)) => Ok(fields),
        _ => Err(NotRead::Damaged),
    }
}
