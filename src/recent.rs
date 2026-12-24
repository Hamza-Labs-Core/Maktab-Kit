// SPDX-License-Identifier: MPL-2.0
//! The files this app opened last, for its File menu and command field.
//!
//! The list is one small file in the app's own data folder, the one "Delete
//! my data" removes. It holds paths, which of them are pinned, and the last
//! folder a file was opened from: no times, no content, and nothing leaves
//! the computer.
//!
//! Several windows and processes may change it at once: every change reads the
//! file again under a lock, then swaps the new one in whole. A damaged file
//! counts as an empty list and is replaced by the next change.
//!
//! A file under the system's folder for temporary files, or on Windows under the
//! one of Outlook's attachments, is not listed: it is soon gone. One that the
//! user pinned stays.
//!
//! [`install_recent_files!`](crate::install_recent_files) joins it to the
//! `RecentFiles` global of `ui/titlebar.slint`.
use serde_json::{Map, Value, json};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// How many files are listed. More pinned files than this all stay, and one
/// that is not pinned with them.
pub const SHOWN: usize = 10;

const FILE: &str = "recent.json";
const LOCK: &str = "recent.lock";
/// Far more than the file ever needs; anything longer is not ours.
const LONGEST: u64 = 1024 * 1024;
/// How many entries of the file are read. The app never writes as many.
const MOST: usize = 300;
/// How long a change waits for another window that is writing.
const PATIENCE: Duration = Duration::from_millis(1000);

/// One file of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub pinned: bool,
    /// What a newer version keeps with the file: see [`List::other`].
    other: Map<String, Value>,
}

impl Entry {
    fn new(path: PathBuf, pinned: bool) -> Self {
        Self {
            path,
            pinned,
            other: Map::new(),
        }
    }
}

/// The list as it is shown: the pinned files, then the others, each newest
/// first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct List {
    pub files: Vec<Entry>,
    /// Where a file was opened last.
    pub folder: Option<PathBuf>,
    /// Fields of the file this version does not know. They are written back
    /// as they were.
    other: Map<String, Value>,
}

impl List {
    fn opened(&mut self, path: PathBuf) {
        self.folder = path.parent().map(Path::to_owned);
        let old = self.files.iter().position(|e| same(&e.path, &path));
        let mut entry = match old {
            Some(at) => self.files.remove(at),
            None => Entry::new(PathBuf::new(), false),
        };
        entry.path = path;
        self.files.insert(0, entry);
        self.settle();
    }

    /// A file to pin that is not listed any more comes back: another window
    /// that opened one since has pushed it out, but the user saw it and wants
    /// it kept.
    fn pin(&mut self, path: &Path, pinned: bool) {
        match self.files.iter_mut().find(|e| same(&e.path, path)) {
            Some(entry) => entry.pinned = pinned,
            None if pinned => self.files.insert(0, Entry::new(path.to_owned(), true)),
            None => {}
        }
        self.settle();
    }

    /// Forgets the last folder and every file that is not pinned.
    fn clear(&mut self) {
        self.files.retain(|e| e.pinned);
        self.folder = None;
    }

    /// Pinned files first, and no more than are shown.
    fn settle(&mut self) {
        self.files.sort_by_key(|e| !e.pinned);
        let pinned = self.files.iter().filter(|e| e.pinned).count();
        self.files.truncate(SHOWN.max(pinned + 1));
    }

    /// Reads what [`List::text`] wrote, of the files those that `keep` wants.
    /// `None`: it is damaged.
    fn parse(text: &[u8], keep: impl Fn(&Entry) -> bool) -> Option<Self> {
        let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
        let mut value: Map<String, Value> = serde_json::from_slice(text).ok()?;
        let absolute = |v: &Value| from_json(v).filter(|p| p.is_absolute());
        let Value::Array(files) = value.remove("files")? else {
            return None;
        };
        let folder = value.remove("folder").as_ref().and_then(absolute);
        if value.get("version") == Some(&json!(1)) {
            value.remove("version");
        }
        let mut list = Self {
            files: vec![],
            folder,
            other: value,
        };
        for entry in files.into_iter().take(MOST) {
            // An entry that is not one is left out; the others stay.
            let Value::Object(mut other) = entry else {
                continue;
            };
            let Some(path) = other.remove("path").as_ref().and_then(absolute) else {
                continue;
            };
            let pinned = other.remove("pinned") == Some(Value::Bool(true));
            let entry = Entry {
                path,
                pinned,
                other,
            };
            if keep(&entry) && !list.files.iter().any(|e| same(&e.path, &entry.path)) {
                list.files.push(entry);
            }
        }
        list.settle();
        Some(list)
    }

    fn text(&self) -> Vec<u8> {
        let file = |e: &Entry| {
            let mut fields = e.other.clone();
            fields.insert("path".into(), to_json(&e.path));
            fields.insert("pinned".into(), e.pinned.into());
            Value::Object(fields)
        };
        let mut fields = self.other.clone();
        fields.entry("version").or_insert(json!(1));
        let folder = self.folder.as_deref().map(to_json);
        fields.insert("folder".into(), folder.into());
        fields.insert("files".into(), self.files.iter().map(file).collect());
        Value::Object(fields).to_string().into_bytes()
    }
}

/// A path as text. One that is not text, which Linux and Windows allow, is
/// kept as the numbers it is made of.
fn to_json(path: &Path) -> Value {
    if let Some(text) = path.to_str() {
        return text.into();
    }
    #[cfg(windows)]
    let units: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(path.as_os_str()).collect();
    #[cfg(not(windows))]
    let units = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    json!(units)
}

fn from_json(value: &Value) -> Option<PathBuf> {
    if let Some(text) = value.as_str() {
        return Some(text.into());
    }
    let units = value.as_array()?.iter();
    #[cfg(windows)]
    let name = {
        let units = units.map(|n| u16::try_from(n.as_u64()?).ok());
        let units = units.collect::<Option<Vec<_>>>()?;
        <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&units)
    };
    #[cfg(not(windows))]
    let name = {
        let units = units.map(|n| u8::try_from(n.as_u64()?).ok());
        let units = units.collect::<Option<Vec<_>>>()?;
        <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(units)
    };
    Some(name.into())
}

/// Whether two paths name the same file, as far as the names tell. The disk is
/// not asked: it may be far away.
fn same(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a == b
            || matches!((a.to_str(), b.to_str()), (Some(a), Some(b)) if a.to_lowercase() == b.to_lowercase())
    } else {
        a == b
    }
}

/// The path as people know it: absolute, without the `\\?\` Windows puts
/// before a resolved one.
fn plain(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    if cfg!(windows)
        && let Some(text) = path.to_str()
    {
        if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(format!(r"\\{share}").into());
        }
        if let Some(rest) = text.strip_prefix(r"\\?\")
            && rest.as_bytes().get(1) == Some(&b':')
        {
            return Ok(rest.into());
        }
    }
    Ok(path)
}

/// The list kept in one folder, by every window of the app.
#[derive(Clone, Debug)]
pub struct Store {
    folder: PathBuf,
    /// See [`passing`].
    passing: Vec<PathBuf>,
}

/// Lets go of the lock before the file closes: on Unix a copy of the
/// descriptor in a program started meanwhile would keep it otherwise.
struct Held(Option<File>);

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            let _ = file.unlock();
        }
    }
}

impl Store {
    /// The list in the app's own data folder, `folder`.
    pub fn at(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
            passing: passing(),
        }
    }

    /// Lists made before temporary files were left out can still have some.
    /// They do not take the place of another one.
    fn keeps(&self, entry: &Entry) -> bool {
        entry.pinned || !under(&entry.path, &self.passing)
    }

    /// The list now. A file that is missing or damaged is an empty one.
    pub fn read(&self) -> List {
        self.load().ok().flatten().unwrap_or_default()
    }

    /// A file was opened, or saved under a new name: it comes first.
    pub fn opened(&self, path: &Path) -> io::Result<List> {
        let path = plain(path)?;
        self.change(|list| list.opened(path))
    }

    pub fn pin(&self, path: &Path, pinned: bool) -> io::Result<List> {
        self.change(|list| list.pin(path, pinned))
    }

    pub fn remove(&self, path: &Path) -> io::Result<List> {
        self.change(|list| list.files.retain(|e| !same(&e.path, path)))
    }

    /// Forgets the last folder and every file that is not pinned.
    pub fn clear(&self) -> io::Result<List> {
        self.change(List::clear)
    }

    fn load(&self) -> io::Result<Option<List>> {
        let mut text = Vec::new();
        match File::open(self.folder.join(FILE)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            file => file?.take(LONGEST + 1).read_to_end(&mut text)?,
        };
        Ok(Some(&text)
            .filter(|text| text.len() as u64 <= LONGEST)
            .and_then(|text| List::parse(text, |entry| self.keeps(entry))))
    }

    fn change(&self, edit: impl FnOnce(&mut List)) -> io::Result<List> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&self.folder)?;
        let _held = self.lock()?;
        // A list that cannot be read now is not written over.
        let mut list = retry(|| self.load())?.unwrap_or_default();
        let before = list.clone();
        edit(&mut list);
        // One that is not pinned any more.
        list.files.retain(|entry| self.keeps(entry));
        if list != before || list.files.is_empty() {
            self.swap_in(&list.text())?;
        }
        Ok(list)
    }

    /// Only one window writes at a time. The system frees the lock of one that
    /// ends, however it ends.
    fn lock(&self) -> io::Result<Held> {
        let mut options = File::options();
        options.read(true).write(true).create(true).truncate(false);
        let file = retry(|| options.open(self.folder.join(LOCK)))?;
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
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
        }
    }

    fn swap_in(&self, text: &[u8]) -> io::Result<()> {
        // Readable by this user only, and gone again if the write fails.
        let mut file = tempfile::NamedTempFile::new_in(&self.folder)?;
        file.write_all(text)?;
        file.as_file().sync_all()?;
        let mut file = file.into_temp_path();
        let target = self.folder.join(FILE);
        let start = Instant::now();
        loop {
            match file.persist(&target) {
                // On Windows a virus scanner can hold a file for a moment.
                Err(e) if held(&e.error) && start.elapsed() < PATIENCE => {
                    file = e.path;
                    std::thread::sleep(Duration::from_millis(15));
                }
                result => return result.map_err(|e| e.error),
            }
        }
    }
}

/// Access denied, sharing violation, lock violation.
fn held(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

fn retry<T>(mut run: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let start = Instant::now();
    loop {
        match run() {
            Err(e) if held(&e) && start.elapsed() < PATIENCE => {
                std::thread::sleep(Duration::from_millis(15));
            }
            result => return result,
        }
    }
}

thread_local! {
    static PASSING: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// For tests, whose files are in the system's folder for temporary files
/// themselves: from now on, windows of this thread take `folder` for it.
pub fn stand_in_temporary(folder: impl Into<PathBuf>) {
    PASSING.set(Some(folder.into()));
}

/// The folders for temporary files, under each name they have: on macOS the
/// folder is behind a link, and on Windows it can be written in the short way.
/// A path under one of them is known by its name: the disk is not asked again.
fn passing() -> Vec<PathBuf> {
    let folders = match PASSING.with_borrow(Clone::clone) {
        Some(folder) => vec![folder],
        None => {
            // Where Outlook puts the attachments that it opens.
            let cache = std::env::var_os("LOCALAPPDATA").filter(|_| cfg!(windows));
            let cache = cache.map(|data| Path::new(&data).join(r"Microsoft\Windows\INetCache"));
            cache.into_iter().chain([std::env::temp_dir()]).collect()
        }
    };
    let names = folders.iter().flat_map(|folder| {
        let real = folder.canonicalize().and_then(|f| plain(&f));
        plain(folder).into_iter().chain(real)
    });
    let home = std::env::home_dir();
    names
        .filter(|name| only_passing(name, home.as_deref()))
        .collect()
}

/// Windows gives the user's own folder when it knows none for temporary files.
/// That one, or a whole disk, has files that stay.
fn only_passing(folder: &Path, home: Option<&Path>) -> bool {
    let holds_home = home.is_some_and(|home| home.ancestors().any(|f| same(f, folder)));
    folder.parent().is_some() && !holds_home
}

fn under(path: &Path, folders: &[PathBuf]) -> bool {
    path.ancestors()
        .any(|folder| folders.iter().any(|f| same(folder, f)))
}

/// The list as one window shows it. What the user does to a row is done to
/// the file they saw in it, even if another window changed the list since.
/// Without a store (a test, or no user profile) it lives in this window only.
#[derive(Clone, Default)]
pub struct Shown(Rc<Inner>);

#[derive(Default)]
struct Inner {
    store: Option<Store>,
    passing: Vec<PathBuf>,
    list: RefCell<List>,
    missing: RefCell<Option<PathBuf>>,
    known: RefCell<HashMap<PathBuf, Known>>,
    /// The file the user chose, while its drive has not answered.
    opening: RefCell<Option<PathBuf>>,
    /// Goes up with each file that opens or is asked for: an answer about an
    /// older one is late.
    turn: Cell<u64>,
    draw: RefCell<Option<Draw>>,
}

type Draw = Rc<dyn Fn(&Shown)>;

/// What the drives have said about a file.
#[derive(Clone, Copy, Default)]
struct Known {
    /// It is asked for, and there is no answer yet.
    asked: bool,
    /// Something may have changed since it was asked for: once the answer is
    /// there, it is asked again.
    again: bool,
    /// The last answer was that it is not there.
    gone: bool,
}

/// One row, ready to draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub folder: String,
    pub pinned: bool,
    /// Its drive said that it is not where it was.
    pub gone: bool,
    /// The user chose it, and its drive has not answered yet.
    pub opening: bool,
}

impl Row {
    /// The name and the folder on one line, for the command field. Beside a
    /// long name less of the folder is shown, so that its end stays in view.
    pub fn line(&self) -> String {
        const MOST: usize = 50;
        let room = MOST.saturating_sub(self.name.chars().count()).max(16);
        let folder = shorter(Path::new(&self.folder), room);
        format!("\u{2068}{}\u{2069} · \u{2066}{folder}\u{2069}", self.name)
    }
}

impl Shown {
    pub fn new(store: Option<Store>) -> Self {
        let list = store.as_ref().map(Store::read).unwrap_or_default();
        Self(Rc::new(Inner {
            passing: store.as_ref().map_or_else(passing, |s| s.passing.clone()),
            store,
            list: RefCell::new(list),
            ..Inner::default()
        }))
    }

    /// `draw` shows the rows, now and after every change. It gets the list
    /// and must not keep it.
    pub fn on_change(&self, draw: impl Fn(&Shown) + 'static) {
        *self.0.draw.borrow_mut() = Some(Rc::new(draw));
        self.changed();
    }

    fn changed(&self) {
        let draw = self.0.draw.borrow().clone();
        if let Some(draw) = draw {
            draw(self);
        }
    }

    /// Reads the list again, which another window may have changed, and asks
    /// which files are still there.
    pub fn refresh(&self) {
        if let Some(store) = &self.0.store {
            *self.0.list.borrow_mut() = store.read();
        }
        self.look();
        self.changed();
    }

    /// Asks beside the window: a drive that sleeps must not hold it up.
    fn look(&self) {
        // Nobody would see the answers.
        if self.0.draw.borrow().is_none() {
            return;
        }
        let paths: Vec<_> = {
            let (list, mut known) = (self.0.list.borrow(), self.0.known.borrow_mut());
            let listed = |path: &PathBuf| list.files.iter().any(|e| e.path == *path);
            known.retain(|path, k| k.asked || listed(path));
            let mut waits = |path: &PathBuf| match known.get_mut(path) {
                Some(k) => {
                    k.again = k.asked;
                    k.asked
                }
                None => false,
            };
            let paths = list.files.iter().map(|e| e.path.clone());
            paths.filter(|path| !waits(path)).collect()
        };
        self.ask(paths);
    }

    fn ask(&self, paths: Vec<PathBuf>) {
        let weak = Rc::downgrade(&self.0);
        let asked = crate::files::look_for(paths.clone(), move |path, found| {
            let Some(shown) = weak.upgrade().map(Shown) else {
                return;
            };
            let before = shown.0.known.borrow_mut().remove(&path);
            shown.learn(&path, found);
            shown.changed();
            if before.is_some_and(|k| k.again) {
                shown.ask(vec![path]);
            }
        });
        for path in paths.into_iter().filter(|_| asked) {
            self.0.known.borrow_mut().entry(path).or_default().asked = true;
        }
    }

    /// An answer that is still to come is older than this.
    fn learn(&self, path: &Path, found: bool) {
        let mut known = self.0.known.borrow_mut();
        let known = known.entry(path.to_owned()).or_default();
        (known.gone, known.again) = (!found, known.asked);
    }

    /// Opens the file in this row: calls `then` with its path and whether it
    /// is there, once its drive has said so. That can take a minute; until then
    /// the row and [`Shown::opening`] say so. When the user opens something
    /// else meanwhile, or [`Shown::stop`] is called, `then` is not called.
    pub fn open(&self, row: i32, then: impl FnOnce(PathBuf, bool) + 'static) {
        let Some(path) = self.path(row) else { return };
        self.settle();
        let turn = self.0.turn.get();
        *self.0.opening.borrow_mut() = Some(path.clone());
        let shown = self.clone();
        crate::files::when_found(path, move |path, found| {
            if shown.0.turn.get() != turn {
                return;
            }
            shown.settle();
            shown.learn(&path, found);
            shown.changed();
            then(path, found);
        });
        if self.0.turn.get() == turn {
            self.changed();
        }
    }

    /// The name of the file that is waited for.
    pub fn opening(&self) -> Option<String> {
        self.0.opening.borrow().as_deref().map(name)
    }

    /// Do not wait any longer for the file that was chosen: the user went on
    /// to something else, such as a new document. [`Shown::opened`] does this
    /// too.
    pub fn stop(&self) {
        self.settle();
        self.changed();
    }

    fn settle(&self) {
        self.0.turn.set(self.0.turn.get() + 1);
        *self.0.opening.borrow_mut() = None;
    }

    pub fn path(&self, row: i32) -> Option<PathBuf> {
        let row = usize::try_from(row).ok()?;
        Some(self.0.list.borrow().files.get(row)?.path.clone())
    }

    /// Where a file was opened last, for the system's open window.
    pub fn folder(&self) -> Option<PathBuf> {
        self.0.list.borrow().folder.clone()
    }

    /// A change that cannot be kept still shows in this window. The document
    /// itself is open or saved by then: a list is not worth an alarm.
    fn change(&self, kept: impl FnOnce(&Store) -> io::Result<List>, here: impl FnOnce(&mut List)) {
        let list = self.0.store.as_ref().and_then(|store| kept(store).ok());
        match list {
            Some(list) => *self.0.list.borrow_mut() = list,
            None => here(&mut self.0.list.borrow_mut()),
        }
        self.changed();
    }

    /// A file was opened: it comes first, unless it is a temporary one. No
    /// other file is waited for any longer.
    pub fn opened(&self, path: &Path) {
        self.settle();
        self.saved(path);
    }

    /// The document was saved under a new name: that file comes first, unless
    /// it is a temporary one. A file that is waited for still opens.
    pub fn saved(&self, path: &Path) {
        let Ok(path) = plain(path) else {
            return self.changed();
        };
        self.learn(&path, true);
        if under(&path, &self.0.passing) {
            return self.changed();
        }
        self.change(|s| s.opened(&path), |l| l.opened(path.clone()));
    }

    /// Pins the file in this row, or lets it go.
    pub fn pin(&self, row: i32) {
        let Some(path) = self.path(row) else { return };
        let pinned = !self.0.list.borrow().files[row as usize].pinned;
        self.change(|s| s.pin(&path, pinned), |l| l.pin(&path, pinned));
    }

    pub fn remove(&self, row: i32) {
        if let Some(path) = self.path(row) {
            if self.0.opening.borrow().as_ref() == Some(&path) {
                self.settle();
            }
            self.forget(&path);
        }
    }

    fn forget(&self, path: &Path) {
        self.change(
            |s| s.remove(path),
            |l| l.files.retain(|e| !same(&e.path, path)),
        );
    }

    pub fn clear(&self) {
        self.change(Store::clear, List::clear);
    }

    /// The file is not there. Returns its name, to ask about it.
    pub fn missing(&self, path: PathBuf) -> String {
        let name = name(&path);
        *self.0.missing.borrow_mut() = Some(path);
        name
    }

    /// The answer about the missing file.
    pub fn answer(&self, remove: bool) {
        let path = self.0.missing.borrow_mut().take();
        if let Some(path) = path.filter(|_| remove) {
            self.forget(&path);
        }
    }

    pub fn rows(&self) -> Vec<Row> {
        let (list, known) = (self.0.list.borrow(), self.0.known.borrow());
        let opening = self.0.opening.borrow();
        let row = |e: &Entry| {
            let opening = opening.as_ref() == Some(&e.path);
            Row {
                name: name(&e.path),
                folder: e.path.parent().map(|f| shorter(f, 44)).unwrap_or_default(),
                pinned: e.pinned,
                gone: !opening && known.get(&e.path).is_some_and(|k| k.gone),
                opening,
            }
        };
        list.files.iter().map(row).collect()
    }

    /// The rows whose name or folder matches what was typed in the command
    /// field, with their places. The start of a long folder is not shown, but
    /// it is searched. The user's own folder is not: its name is in the path of
    /// almost every file.
    pub fn matching(&self, query: &str) -> Vec<(i32, Row)> {
        let rows = (0..).zip(self.rows());
        let list = self.0.list.borrow();
        let home = std::env::home_dir();
        let found = rows.zip(&list.files).filter(|((_, row), entry)| {
            let folder = entry.path.parent().unwrap_or(Path::new(""));
            let folder = within(folder, home.as_deref());
            crate::commands::matches(query, &[&*row.name, &*folder.to_string_lossy()])
        });
        found.map(|(row, _)| row).collect()
    }
}

fn name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

/// The part of a folder that is inside the user's own one, or all of it.
fn within(folder: &Path, home: Option<&Path>) -> PathBuf {
    match home.filter(|home| folder.ancestors().any(|f| same(f, home))) {
        Some(home) => folder
            .components()
            .skip(home.components().count())
            .collect(),
        None => folder.to_owned(),
    }
}

/// The folder, with the start of a long one left out: its end is what tells
/// two files of one name apart.
fn shorter(folder: &Path, most: usize) -> String {
    let text = folder.to_string_lossy();
    if text.chars().count() <= most {
        return text.into_owned();
    }
    let mark = std::path::MAIN_SEPARATOR;
    let mut end = String::new();
    for part in folder.components().rev() {
        let part = part.as_os_str().to_string_lossy();
        // It was shortened before.
        if part == "…" || !end.is_empty() && end.chars().count() + part.chars().count() + 2 > most
        {
            break;
        }
        end.insert_str(0, &format!("{mark}{part}"));
    }
    format!("…{end}")
}

/// Joins `RecentFiles` of the window `ui` to the list in `folder`, an
/// `Option<PathBuf>`: the app's own data folder. `open` shows a file; it is
/// called only for one that is there. On what this returns the app calls `opened`
/// once a file really opened, `saved` once it was saved under a new name, and
/// `stop` for a new document. The menu and the command field read the list again
/// each time they open.
///
/// ```ignore
/// let recent = maktab_kit::install_recent_files!(
///     &ui, crate, settings_folder(),
///     |ui: &EditorWindow, path: PathBuf| ui.invoke_open_file(path)
/// );
/// recent.opened(&path);
/// ```
#[macro_export]
macro_rules! install_recent_files {
    ($window:expr, $types:path, $folder:expr, $open:expr) => {{
        use slint::{ComponentHandle as _, Model as _};
        use types::{PaletteItem, RecentFile, RecentFiles};
        use $crate::recent::{Shown, Store};
        use $types as types;
        let shown = Shown::new($folder.map(Store::at));
        let view = $window.global::<RecentFiles>();
        let weak = $window.as_weak();
        {
            let weak = weak.clone();
            shown.on_change(move |shown| {
                let Some(ui) = weak.upgrade() else { return };
                let view = ui.global::<RecentFiles>();
                view.set_opening(shown.opening().unwrap_or_default().into());
                let rows = shown.rows().into_iter().map(|row| RecentFile {
                    name: row.name.into(),
                    folder: row.folder.into(),
                    pinned: row.pinned,
                    gone: row.gone,
                    opening: row.opening,
                });
                let rows = rows.collect::<Vec<_>>();
                // The same rows stay: a new list would draw them all anew.
                if !view.get_files().iter().eq(rows.iter().cloned()) {
                    view.set_files(std::rc::Rc::new(slint::VecModel::from(rows)).into());
                }
            });
        }
        {
            let shown = shown.clone();
            view.on_refresh(move || shown.refresh());
        }
        {
            let shown = shown.clone();
            view.on_pin(move |row| shown.pin(row));
        }
        {
            let shown = shown.clone();
            view.on_remove(move |row| shown.remove(row));
        }
        {
            let shown = shown.clone();
            view.on_clear(move || shown.clear());
        }
        {
            let shown = shown.clone();
            view.on_stop(move || shown.stop());
        }
        {
            let (shown, weak) = (shown.clone(), weak.clone());
            view.on_answer(move |remove| {
                shown.answer(remove);
                if let Some(ui) = weak.upgrade() {
                    ui.global::<RecentFiles>().set_missing("".into());
                }
            });
        }
        {
            let (shown, open) = (shown.clone(), std::rc::Rc::new($open));
            view.on_open(move |row| {
                let (gone, open, weak) = (shown.clone(), open.clone(), weak.clone());
                shown.open(row, move |path, found| {
                    let Some(ui) = weak.upgrade() else { return };
                    if found {
                        open(&ui, path);
                    } else {
                        let name = gone.missing(path);
                        ui.global::<RecentFiles>().set_missing(name.into());
                    }
                });
            });
        }
        {
            let shown = shown.clone();
            view.on_commands(move |base, query, first| {
                let mut rows = base.iter().collect::<Vec<_>>();
                for (place, row) in shown.matching(&query) {
                    let text = row.line();
                    rows.push(PaletteItem {
                        id: first + place,
                        ar: format!("فتح {text}").into(),
                        en: format!("Open {text}").into(),
                        keys: "".into(),
                    });
                }
                std::rc::Rc::new(slint::VecModel::from(rows)).into()
            });
        }
        shown
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        PathBuf::from(if cfg!(windows) { r"C:\work" } else { "/work" })
    }
    fn at(name: &str) -> PathBuf {
        root().join(name)
    }
    fn names(list: &List) -> Vec<String> {
        let mark = |e: &Entry| format!("{}{}", if e.pinned { "*" } else { "" }, name(&e.path));
        list.files.iter().map(mark).collect()
    }

    #[test]
    fn the_newest_comes_first_and_ten_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("Data"));
        assert_eq!(store.read(), List::default());
        for i in 0..12 {
            store.opened(&at(&format!("{i}.docx"))).unwrap();
        }
        let list = store.opened(&at("7.docx")).unwrap();
        assert_eq!(list.files.len(), SHOWN);
        assert_eq!(names(&list)[..3], ["7.docx", "11.docx", "10.docx"]);
        assert_eq!(names(&list)[9], "2.docx");
        assert_eq!(list.folder, Some(root()));
        // What is on the disk is what is shown, for the next start.
        assert_eq!(store.read(), list);
        // Nothing but paths is written.
        let text = fs::read_to_string(dir.path().join("Data").join(FILE)).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        let fields = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(fields(&value), ["files", "folder", "version"]);
        assert_eq!(fields(&value["files"][0]), ["path", "pinned"]);
    }

    #[test]
    fn a_pinned_file_stays_on_top_and_is_never_pushed_out() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        store.opened(&at("plan.docx")).unwrap();
        store.pin(&at("plan.docx"), true).unwrap();
        for i in 0..20 {
            store.opened(&at(&format!("{i}.docx"))).unwrap();
        }
        let list = store.read();
        assert_eq!(names(&list)[..2], ["*plan.docx", "19.docx"]);
        assert_eq!(list.files.len(), SHOWN);
        // Opening it again keeps the pin.
        let list = store.opened(&at("plan.docx")).unwrap();
        assert_eq!(names(&list)[..2], ["*plan.docx", "19.docx"]);
        // With every place pinned, the newest is still listed.
        for entry in list.files {
            store.pin(&entry.path, true).unwrap();
        }
        let list = store.opened(&at("new.docx")).unwrap();
        assert_eq!(list.files.len(), SHOWN + 1);
        assert_eq!(names(&list)[SHOWN], "new.docx");
        let list = store.pin(&at("plan.docx"), false).unwrap();
        assert!(names(&list).contains(&"plan.docx".into()));
        // Removing and clearing.
        let list = store.remove(&at("new.docx")).unwrap();
        assert!(!names(&list).contains(&"new.docx".into()));
        let list = store.clear().unwrap();
        assert_eq!((list.files.len(), &list.folder), (SHOWN - 1, &None));
        assert!(list.files.iter().all(|e| e.pinned));
        for entry in list.files {
            store.pin(&entry.path, false).unwrap();
        }
        assert_eq!(store.clear().unwrap(), List::default());
        let text = fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert!(!text.contains("docx") && !text.contains("work"), "{text}");
    }

    #[test]
    fn a_damaged_list_is_empty_and_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        for text in ["", "{", "[]", "{\"files\":3}", "\0\0\0"] {
            fs::write(dir.path().join(FILE), text).unwrap();
            assert_eq!(store.read(), List::default(), "{text:?}");
        }
        assert_eq!(names(&store.opened(&at("a.docx")).unwrap()), ["a.docx"]);
        // One bad entry does not take the others with it.
        let good = at("good.docx");
        let text = json!({"files": [{"path": 3}, {"path": "relative.docx"},
            {"path": good, "pinned": "yes"}, {"path": good}], "new": true});
        fs::write(dir.path().join(FILE), text.to_string()).unwrap();
        assert_eq!(names(&store.read()), ["good.docx"]);
        let long = vec![b' '; LONGEST as usize + 1];
        fs::write(dir.path().join(FILE), long).unwrap();
        assert_eq!(store.read(), List::default());
    }

    #[test]
    fn a_file_another_window_pushed_out_can_still_be_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        for i in 0..SHOWN {
            let path = at(&format!("{i}.docx"));
            store.opened(&path).unwrap();
            store.pin(&path, true).unwrap();
        }
        // This window opens one; before it is pinned another window opens
        // the next, and there is room for one that is not pinned.
        store.opened(&at("ours.docx")).unwrap();
        let shown = Shown::new(Some(store.clone()));
        let list = store.opened(&at("theirs.docx")).unwrap();
        assert!(!names(&list).contains(&"ours.docx".to_owned()));
        // Letting go of one that is not listed adds nothing.
        assert_eq!(store.pin(&at("ours.docx"), false).unwrap(), list);
        shown.pin(SHOWN as i32);
        let list = store.read();
        assert_eq!(list.files.len(), SHOWN + 2);
        let ours = list.files.iter().find(|e| e.path == at("ours.docx"));
        assert!(ours.unwrap().pinned);
    }

    #[test]
    fn what_a_newer_version_keeps_survives_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let text = json!({"version": 2, "groups": ["work"], "files": [
            {"path": at("a.docx"), "pinned": false, "color": "red"},
            {"path": at("b.docx"), "pinned": true, "color": "blue"},
        ]});
        fs::write(dir.path().join(FILE), text.to_string()).unwrap();
        // After every kind of change, the fields of the list and of each file
        // that is still in it.
        let kept = |change: &str, list: io::Result<List>, files: &[(&str, Value)]| {
            list.unwrap();
            let text = fs::read(dir.path().join(FILE)).unwrap();
            let text: Value = serde_json::from_slice(&text).unwrap();
            assert_eq!(text["version"], 2, "{change}");
            assert_eq!(text["groups"], json!(["work"]), "{change}");
            let found = text["files"].as_array().unwrap().iter();
            let found: Vec<_> = found.map(|f| (&f["path"], &f["color"])).collect();
            let paths: Vec<_> = files.iter().map(|(name, _)| json!(at(name))).collect();
            let files: Vec<_> = paths.iter().zip(files.iter().map(|f| &f.1)).collect();
            assert_eq!(found, files, "{change}");
        };
        let (a, b) = (("a.docx", json!("red")), ("b.docx", json!("blue")));
        let c = ("c.docx", Value::Null);
        let all = [b.clone(), c.clone(), a.clone()];
        kept("add", store.opened(&at("c.docx")), &all);
        let all = [b.clone(), a.clone(), c.clone()];
        kept("open again", store.opened(&at("a.docx")), &all);
        // A file that is pinned now comes after those that were.
        kept("pin", store.pin(&at("a.docx"), true), &all);
        kept(
            "remove",
            store.remove(&at("c.docx")),
            &[b.clone(), a.clone()],
        );
        kept("clear", store.clear(), &[b.clone(), a.clone()]);
        let all = [a.clone(), b.clone()];
        kept("unpin", store.pin(&at("b.docx"), false), &all);
        kept("clear", store.clear(), &[a]);
        kept("remove", store.remove(&at("a.docx")), &[]);
    }

    #[test]
    fn a_file_with_endless_entries_is_read_only_so_far() {
        let entry = |i| json!({"path": at(&format!("{i}.docx")), "pinned": true});
        let files: Vec<_> = (0..MOST + 50).map(entry).collect();
        let text = json!({"files": files}).to_string();
        let list = List::parse(text.as_bytes(), |_| true).unwrap();
        assert_eq!(list.files.len(), MOST);
    }

    /// Set for the copies of this test program that act as other windows.
    const OTHER: &str = "MAKTAB_RECENT_TEST";

    #[test]
    fn several_windows_at_once_lose_nothing() {
        const EACH: usize = 12;
        if let Some(folder) = std::env::var_os(OTHER) {
            let store = Store::at(folder);
            for i in 0..EACH {
                let path = at(&format!("{}-{i}.docx", std::process::id()));
                retry_busy(|| store.opened(&path));
                retry_busy(|| store.pin(&path, true));
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut windows: Vec<_> = (0..4)
            .map(|_| {
                std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "recent::tests::several_windows_at_once_lose_nothing",
                    ])
                    .env(OTHER, dir.path())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for window in &mut windows {
            assert!(window.wait().unwrap().success());
        }
        let list = Store::at(dir.path()).read();
        assert_eq!(list.files.len(), 4 * EACH);
        assert!(list.files.iter().all(|e| e.pinned));
        // Nothing unfinished is left behind.
        let mut left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [FILE, LOCK]);
    }

    /// A slow machine may keep a window waiting longer than it is patient.
    fn retry_busy(mut change: impl FnMut() -> io::Result<List>) {
        while let Err(e) = change() {
            assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
        }
    }

    #[test]
    fn a_row_acts_on_the_file_it_shows() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        store.opened(&at("a.docx")).unwrap();
        store.opened(&at("b.docx")).unwrap();
        let shown = Shown::new(Some(store.clone()));
        // Another window opens a file; this one still shows a.docx second.
        store.opened(&at("c.docx")).unwrap();
        shown.pin(1);
        assert_eq!(names(&store.read()), ["*a.docx", "c.docx", "b.docx"]);
        assert_eq!(shown.rows()[0].name, "a.docx");
        shown.pin(0);
        assert!(store.read().files.iter().all(|e| !e.pinned));
        // A file that is gone is removed only when the user says so.
        assert_eq!(shown.missing(at("b.docx")), "b.docx");
        shown.answer(false);
        assert_eq!(store.read().files.len(), 3);
        shown.missing(at("b.docx"));
        shown.answer(true);
        assert_eq!(store.read().files.len(), 2);
        shown.answer(true);
        assert_eq!(store.read().files.len(), 2);
        assert_eq!((shown.path(-1), shown.path(9)), (None, None));
    }

    #[test]
    fn without_a_folder_the_list_lives_in_the_window() {
        let shown = Shown::new(None);
        shown.opened(&at("a.docx"));
        shown.opened(&at("b.docx"));
        shown.pin(1);
        shown.refresh();
        let rows = shown.rows();
        assert_eq!((rows[0].name.as_str(), rows[0].pinned), ("a.docx", true));
        assert_eq!(shown.folder(), Some(root()));
        // Clearing keeps what is pinned.
        shown.clear();
        assert_eq!((shown.rows().len(), shown.folder()), (1, None));
        shown.pin(0);
        shown.clear();
        assert!(shown.rows().is_empty());
    }

    #[test]
    fn a_temporary_file_is_not_listed_unless_it_is_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let passing = dir.path().join("passing");
        fs::create_dir_all(passing.join("mail")).unwrap();
        // From before temporary files were left out.
        stand_in_temporary(dir.path().join("none"));
        let store = Store::at(dir.path().join("Data"));
        let letter = passing.join("mail").join("letter.docx");
        let kept = passing.join("kept.docx");
        for path in [&letter, &kept] {
            store.opened(path).unwrap();
        }
        store.pin(&kept, true).unwrap();
        stand_in_temporary(&passing);
        let store = Store::at(dir.path().join("Data"));
        let shown = Shown::new(Some(store.clone()));
        let names = || shown.rows().into_iter().map(|r| r.name).collect::<Vec<_>>();
        assert_eq!(names(), ["kept.docx"]);
        for path in [&letter, &at("a.docx"), &dir.path().join("passing on.docx")] {
            shown.opened(path);
        }
        assert_eq!(names(), ["kept.docx", "passing on.docx", "a.docx"]);
        assert_eq!(shown.folder().as_deref(), Some(dir.path()));
        // By another name of the folder.
        fs::write(&letter, "x").unwrap();
        shown.opened(&letter.canonicalize().unwrap());
        assert_eq!(names(), ["kept.docx", "passing on.docx", "a.docx"]);
        if cfg!(windows) {
            shown.opened(Path::new(&letter.to_str().unwrap().to_uppercase()));
            assert_eq!(names().len(), 3);
        }
    }

    #[test]
    fn a_temporary_file_takes_no_place_from_another() {
        let dir = tempfile::tempdir().unwrap();
        let passing = dir.path().join("passing");
        // Written by a version that listed them, with more than are shown.
        let path = |i: usize| match i % 2 {
            0 => passing.join(format!("{i}.docx")),
            _ => at(&format!("{i}.docx")),
        };
        let files: Vec<_> = (0..2 * SHOWN).map(|i| json!({"path": path(i)})).collect();
        let text = json!({"files": files}).to_string();
        fs::write(dir.path().join(FILE), text).unwrap();
        stand_in_temporary(&passing);
        let store = Store::at(dir.path());
        assert_eq!(store.read().files.len(), SHOWN);
        let list = store.opened(&at("new.docx")).unwrap();
        assert_eq!(list.files.len(), SHOWN);
        assert_eq!(names(&list)[..3], ["new.docx", "1.docx", "3.docx"]);
        // One that is not pinned any more goes.
        let list = store.pin(&path(0), true).unwrap();
        assert_eq!(names(&list)[0], "*0.docx");
        let list = store.pin(&path(0), false).unwrap();
        assert!(!names(&list).contains(&"0.docx".to_owned()));
    }

    #[test]
    fn the_folder_of_the_user_is_not_a_temporary_one() {
        let home = root().join("someone");
        let passes = |folder: &Path| only_passing(folder, Some(&home));
        assert!(passes(&home.join("Temp")));
        assert!(passes(&at("Temp")));
        assert!(!passes(&home));
        assert!(!passes(&root()));
        assert!(!passes(root().ancestors().last().unwrap()));
        if cfg!(windows) {
            assert!(!passes(Path::new(&home.to_str().unwrap().to_uppercase())));
        }
        assert!(only_passing(&home, None));
    }

    #[test]
    fn the_name_of_the_user_is_not_searched() {
        let home = root().join("someone");
        let part = |folder: &Path| within(folder, Some(&home));
        assert_eq!(
            part(&home.join("Taxes").join("2026")),
            Path::new("Taxes").join("2026")
        );
        assert_eq!(part(&home), Path::new(""));
        assert_eq!(part(&at("someone else")), at("someone else"));
        assert_eq!(within(&home, None), home);
    }

    #[test]
    fn the_whole_folder_of_a_file_is_searched() {
        let shown = Shown::new(None);
        let long = "a folder with quite a long name";
        shown.opened(&at("Taxes").join(long).join(long).join("budget.docx"));
        shown.opened(&at("letter.docx"));
        assert!(!shown.rows()[1].folder.contains("Taxes"));
        let found = |query: &str| {
            let rows = shown.matching(query).into_iter();
            rows.map(|(place, row)| (place, row.name))
                .collect::<Vec<_>>()
        };
        assert_eq!(found("taxes"), [(1, "budget.docx".to_owned())]);
        assert_eq!(found("LETTER"), [(0, "letter.docx".to_owned())]);
        assert_eq!(found("").len(), 2);
        assert!(found("nothing").is_empty());
    }

    #[test]
    fn a_long_folder_keeps_its_end() {
        let short = root().join("reports");
        assert_eq!(shorter(&short, 44), short.to_string_lossy());
        let long = root()
            .join("a folder with quite a long name")
            .join("تقارير")
            .join("2026");
        let text = shorter(&long, 44);
        assert!(text.starts_with('…') && text.ends_with("2026"), "{text}");
        assert!(text.contains("تقارير") && !text.contains("quite"), "{text}");
        // One name that is too long by itself is still shown.
        let one = root().join("x".repeat(80));
        assert!(shorter(&one, 44).ends_with("xxx"));
        // On one line with the name, two files of one name differ, and a long
        // name leaves less room for the folder.
        let line = |name: &str, folder: &Path| {
            let (name, folder, pinned) = (name.to_owned(), shorter(folder, 44), false);
            let row = Row {
                name,
                folder,
                pinned,
                gone: false,
                opening: false,
            };
            row.line()
        };
        assert_eq!(
            line("a.docx", &short),
            format!(
                "\u{2068}a.docx\u{2069} · \u{2066}{}\u{2069}",
                short.display()
            )
        );
        assert_ne!(line("a.docx", &short), line("a.docx", &long));
        let long = root()
            .join("reports of the first quarter")
            .join("budgets of the north")
            .join("2026");
        assert!(shorter(&long, 44).contains("budgets"));
        let text = line(&"n".repeat(40), &long);
        assert!(
            text.ends_with("2026\u{2069}") && !text.contains("budgets"),
            "{text}"
        );
        assert!(text.chars().count() <= 40 + 16 + 7, "{text}");
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_name_that_is_not_text_is_kept_as_it_is() {
        #[cfg(windows)]
        let odd: std::ffi::OsString =
            std::os::windows::ffi::OsStringExt::from_wide(&[0x61, 0xd800, 0x62]);
        #[cfg(not(windows))]
        let odd: std::ffi::OsString = std::os::unix::ffi::OsStringExt::from_vec(vec![0x61, 0xff]);
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let path = root().join(odd).join("a.docx");
        store.opened(&path).unwrap();
        let list = store.opened(&path).unwrap();
        assert_eq!(list.files.len(), 1);
        assert_eq!(store.read().files[0].path, path);
        assert_eq!(store.read().folder.as_deref(), path.parent());
    }

    #[cfg(windows)]
    #[test]
    fn one_file_is_listed_once_however_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        store.opened(Path::new(r"C:\Work\Plan.docx")).unwrap();
        let list = store.opened(Path::new(r"\\?\c:\work\plan.docx")).unwrap();
        assert_eq!(list.files.len(), 1);
        assert_eq!(list.files[0].path, Path::new(r"c:\work\plan.docx"));
        let list = store.opened(Path::new(r"\\?\UNC\server\share\a.docx"));
        let first = &list.unwrap().files[0].path;
        assert_eq!(first, Path::new(r"\\server\share\a.docx"));
    }
}
