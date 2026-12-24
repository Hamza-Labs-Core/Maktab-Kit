// SPDX-License-Identifier: MPL-2.0
//! The state behind the print window, without any window: the rows of choices,
//! the preview, saving and printing. A worker thread builds the PDF, so the
//! window never waits.
//!
//! The window calls [`Session::choose`], [`Session::switch`] and
//! [`Session::write`] with the id of a row, and draws [`Session::view`] again
//! whenever `notify` is called.
use crate::preview::{Pixels, Preview};
use crate::setup::{Margins, Orientation, Paper, Scale};
use crate::system::{JobOptions, Printer, Sides};
use crate::{Cancel, Error, Printout, Result, Setup, Source, system};
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub use crate::save::save;
use crate::save::save_unless;

/// English and Arabic.
pub type Words = (&'static str, &'static str);

/// How long printing and saving wait for [`Source::look`].
const PATIENCE: Duration = Duration::from_secs(10);

/// Most apps have nothing to look for, or know it already. Their look ends
/// within this time, and nothing else is begun or said until then.
const BRIEF: Duration = Duration::from_millis(100);

/// Nothing is printed this soon after the first note about these pages, or
/// after a job was held back. A click or a key that was on its way before the
/// note was on screen is no answer to it.
const QUIET: Duration = Duration::from_millis(700);

/// Told when it did not end in that time and still goes on.
const NOT_YET_CHECKED: Words = (
    "Not all pages are checked yet. A picture or some text may be missing.",
    "لم تُفحص كل الصفحات بعد. قد تنقص صورة أو جزء من النص.",
);

/// Told when it failed.
const UNCHECKED: Words = (
    "Not all pages could be checked. A picture or some text may be missing.",
    "لم تُفحص كل الصفحات. قد تنقص صورة أو جزء من النص.",
);

/// Where the printers are. [`System`] is this computer; tests bring their own,
/// so that nothing reaches a real printer.
pub trait Printers: Send + Sync {
    /// The printers, at once: none is asked anything yet.
    fn list(&self) -> Result<Vec<Printer>>;
    /// The printer with what it can do, which may take it a while. Called for
    /// each one on a thread that nobody waits for.
    fn ask(&self, printer: &Printer) -> Printer {
        printer.clone()
    }
    /// Whether all pages of a job are printed on paper of one size.
    fn one_paper(&self) -> bool {
        false
    }
    /// Whether it writes a file and no paper, as far as the system knows. It
    /// does not get pages that are for paper only.
    fn makes_files(&self, _: &Printer) -> bool {
        false
    }
    /// Tells `cancel` of each sheet, if it knows.
    fn print(&self, job: &Printout, options: &JobOptions, cancel: &Cancel) -> Result<()>;
}

/// The printers of this computer.
pub struct System;
impl Printers for System {
    fn list(&self) -> Result<Vec<Printer>> {
        system::printers()
    }
    fn ask(&self, printer: &Printer) -> Printer {
        system::ask(printer)
    }
    fn one_paper(&self) -> bool {
        system::one_paper()
    }
    fn makes_files(&self, printer: &Printer) -> bool {
        system::makes_files(printer)
    }
    fn print(&self, job: &Printout, options: &JobOptions, cancel: &Cancel) -> Result<()> {
        system::print(job, options, cancel)
    }
}

/// A choice only this app has, kept in [`Setup::options`].
#[derive(Clone, Debug)]
pub struct Extra {
    pub id: &'static str,
    pub label: Words,
    /// Empty for a switch, which is 0 or 1.
    pub choices: Vec<Words>,
}

/// What the window of an app offers.
#[derive(Clone, Debug)]
pub struct Config {
    pub arabic: bool,
    /// The name of the document, for the queue of the printer.
    pub title: String,
    /// What is chosen at first.
    pub setup: Setup,
    /// The scales of the app, in order.
    pub scales: Vec<Scale>,
    /// Whether the app lays its pages out for other margins.
    pub margins: bool,
    pub extras: Vec<Extra>,
    /// The choice of `extras` that fits the document to a number of sheets.
    /// It and the scale are one decision: all but its first option put the
    /// scale to "Fit to page", and another scale brings back its first option,
    /// which in turn brings back the scale from before.
    pub fits: Option<&'static str>,
}

impl Config {
    pub fn new(arabic: bool, title: impl Into<String>) -> Self {
        Self {
            arabic,
            title: title.into(),
            setup: Setup::default(),
            scales: vec![Scale::Fit, Scale::Actual, Scale::Percent(100)],
            margins: true,
            extras: Vec::new(),
            fits: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    /// One of `options`.
    Choice,
    /// A number, typed or stepped.
    Number,
    Text,
    Switch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Printer,
    Page,
}

/// One line of the window. The rows never change places: those that do not
/// apply are not `shown`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: &'static str,
    pub group: Group,
    pub kind: RowKind,
    pub label: String,
    pub options: Vec<String>,
    pub index: usize,
    pub text: String,
    /// Shown in an empty text field.
    pub hint: String,
    pub checked: bool,
    pub enabled: bool,
    pub shown: bool,
    /// Why the value cannot be used.
    pub error: String,
}

/// What happened last that the window should tell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Outcome {
    #[default]
    None,
    Printed,
    /// The user stopped the print job, but the printer may have some of its
    /// pages, or even all.
    Stopped,
    Saved(PathBuf),
}

/// Everything the window draws.
#[derive(Clone, Debug)]
pub struct View {
    pub rows: Vec<Row>,
    /// The sheet in the preview, counted from 0.
    pub page: usize,
    pub pages: usize,
    /// "2 of 5".
    pub position: String,
    pub preview: Option<Arc<Pixels>>,
    /// Drawing, printing or saving.
    pub busy: bool,
    /// On the way to the printer: closing now would stop it.
    pub printing: bool,
    /// The PDF is not in its file yet: closing now would lose it.
    pub saving: bool,
    /// One of the two waits for the pages, and has not begun.
    pub checking: bool,
    /// One of the two was asked for and held back: `message` says that nothing
    /// was printed or saved yet, until the user asks again or chooses
    /// something else.
    pub print_held: bool,
    pub save_held: bool,
    pub message: String,
    /// The message is bad news.
    pub failed: bool,
    /// What to know about these pages, such as what is not on them. It stays
    /// while others are drawn.
    pub notes: String,
    /// Why these pages cannot be saved as a PDF. It is in `notes` too.
    pub paper_only: String,
    pub can_print: bool,
    pub can_save: bool,
    pub outcome: Outcome,
}

#[derive(Clone)]
enum Action {
    /// The printer, and whether it was asked what it can do.
    Print(JobOptions, Printer, bool),
    Save(PathBuf),
}

struct State {
    config: Config,
    setup: Setup,
    /// The scale that [`Config::fits`] took the place of.
    before_fits: Option<Scale>,
    percent: String,
    copies: String,
    sides: Sides,
    color: bool,
    /// `None` until the system has answered.
    printers: Option<Vec<Printer>>,
    /// Which of them have said what they can do.
    asked: Vec<bool>,
    printer: usize,
    /// Goes up with every change of `setup`.
    wanted: u64,
    /// The `wanted` that `job` or `error` is for.
    built: u64,
    job: Option<Arc<Printout>>,
    error: Option<Error>,
    page: usize,
    room: (u32, u32),
    preview: Option<Arc<Pixels>>,
    /// The page, room and colour of `preview`, and the job it is of.
    drawn: Option<Drawn>,
    action: Option<Action>,
    acting: bool,
    /// The action is a print job, and the sheet it is at.
    printing: bool,
    progress: Option<(usize, usize)>,
    outcome: Outcome,
    action_error: Option<Error>,
    /// A PDF was asked for that could not be saved then.
    missed: bool,
    /// What [`Source::look`] found so far, and what of it was ever told.
    late: Vec<(String, String)>,
    told: HashSet<u64>,
    /// It did not end in time, or failed, and whether that was ever told.
    unchecked: bool,
    told_unchecked: bool,
    /// Its thread. There is only one at a time.
    look_running: bool,
    /// The `built` that it was last started for, and that it is done with.
    looking: u64,
    looked: u64,
    /// The `built` for which nobody waits for it any more.
    skipped: u64,
    /// Since when the action waits for it. Nothing else that is done
    /// meanwhile, such as drawing another page, makes that later.
    since: Option<Instant>,
    /// When something new was found last, since the user asked to print or save.
    unread: Option<Instant>,
    /// An action was held back, for the user to read that first.
    held: bool,
    /// Where that one was to be saved.
    held_place: Option<PathBuf>,
    /// When the first new note about these pages appeared, or the last action
    /// was held back. Later notes do not count: the user could wait for ever.
    news_at: Option<Instant>,
    /// See [`Printers::one_paper`].
    one_paper: bool,
    look: Cancel,
    build: Cancel,
    act: Cancel,
    closed: bool,
}

type Drawn = (u64, usize, (u32, u32), bool);

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    notify: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// An open print window. Dropping it stops its work.
pub struct Session(Arc<Shared>);

impl Session {
    /// Starts drawing at once. `notify` is called from other threads after
    /// every change; it must only wake the window.
    pub fn open(
        mut config: Config,
        source: Arc<dyn Source>,
        printers: Arc<dyn Printers>,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let percent = match config.setup.scale {
            Scale::Percent(p) => p,
            _ => 100,
        };
        let mut before_fits = None;
        if let Some(fits) = config.fits {
            if !config.scales.contains(&Scale::Fit) {
                config.scales.insert(0, Scale::Fit);
            }
            if config.setup.option(fits) > 0 && config.setup.scale != Scale::Fit {
                before_fits = Some(config.setup.scale);
                config.setup.scale = Scale::Fit;
            }
        }
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                setup: config.setup.clone(),
                config,
                before_fits,
                percent: percent.to_string(),
                copies: "1".into(),
                sides: Sides::One,
                color: true,
                printers: None,
                asked: Vec::new(),
                printer: 0,
                wanted: 1,
                built: 0,
                job: None,
                error: None,
                page: 0,
                room: (0, 0),
                preview: None,
                drawn: None,
                action: None,
                acting: false,
                printing: false,
                progress: None,
                outcome: Outcome::None,
                action_error: None,
                missed: false,
                late: Vec::new(),
                told: HashSet::new(),
                unchecked: false,
                told_unchecked: false,
                look_running: false,
                looking: 0,
                looked: 0,
                skipped: 0,
                since: None,
                unread: None,
                held: false,
                held_place: None,
                news_at: None,
                one_paper: printers.one_paper(),
                look: Cancel::default(),
                build: Cancel::default(),
                act: Cancel::default(),
                closed: false,
            }),
            changed: Condvar::new(),
            notify: Box::new(notify),
        });
        let (listed, backend) = (shared.clone(), printers.clone());
        std::thread::spawn(move || list(&listed, &backend));
        let worker = shared.clone();
        std::thread::spawn(move || work(&worker, &source, &*printers));
        Self(shared)
    }

    fn change(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.0.lock();
        if state.acting || state.action.is_some() {
            // The job on its way keeps the choices it was made with.
            return;
        }
        let before = state.setup.clone();
        state.outcome = Outcome::None;
        state.action_error = None;
        state.missed = false;
        state.held = false;
        change(&mut state);
        if state.setup != before {
            state.wanted += 1;
            state.build.cancel();
            state.look.cancel();
        }
        drop(state);
        self.0.changed.notify_all();
        (self.0.notify)();
    }

    /// The language of the window has changed. Only the words do: the choices
    /// stay, and so does a job that is on its way. Nothing happens when it is
    /// the language already.
    pub fn speak(&self, arabic: bool) {
        self.0.lock().config.arabic = arabic;
    }

    /// Picks an option of a choice.
    pub fn choose(&self, id: &str, index: usize) {
        self.change(|s| match id {
            "printer" => {
                if s.printers.as_ref().is_some_and(|p| index < p.len()) {
                    s.printer = index;
                }
            }
            "color" => s.color = index == 0,
            "sides" => {
                s.sides = [Sides::One, Sides::LongEdge, Sides::ShortEdge][index.min(2)];
            }
            "paper" => s.setup.paper = Paper::ALL[index.min(Paper::ALL.len() - 1)],
            "orientation" => {
                s.setup.orientation = [
                    Orientation::Document,
                    Orientation::Portrait,
                    Orientation::Landscape,
                ][index.min(2)];
            }
            "margins" => s.setup.margins = Margins::ALL[index.min(Margins::ALL.len() - 1)],
            "scale" => {
                if let Some(&scale) = s.config.scales.get(index) {
                    s.setup.scale = match scale {
                        Scale::Percent(_) => Scale::Percent(percent(&s.percent).unwrap_or(100)),
                        scale => scale,
                    };
                    s.before_fits = None;
                    if let Some(fits) = s.config.fits.filter(|_| scale != Scale::Fit) {
                        s.setup.options.insert(fits, 0);
                    }
                }
            }
            _ => {
                let extra = s.config.extras.iter().find(|e| e.id == id);
                if let Some(id) = extra.filter(|e| index < e.choices.len()).map(|e| e.id) {
                    s.setup.options.insert(id, index);
                    let fits = s.config.fits == Some(id);
                    if fits && index == 0 {
                        s.setup.scale = s.before_fits.take().unwrap_or(s.setup.scale);
                    } else if fits && s.setup.scale != Scale::Fit {
                        s.before_fits = Some(s.setup.scale);
                        s.setup.scale = Scale::Fit;
                    }
                }
            }
        });
    }

    /// Turns a switch on or off.
    pub fn switch(&self, id: &str, on: bool) {
        self.change(|s| {
            let extra = s.config.extras.iter().find(|e| e.id == id);
            if let Some(id) = extra.filter(|e| e.choices.is_empty()).map(|e| e.id) {
                s.setup.options.insert(id, on.into());
            }
        });
    }

    /// Takes what was typed in a row, also while it is not a value yet.
    pub fn write(&self, id: &str, text: &str) {
        self.change(|s| match id {
            "pages" => s.setup.pages = text.chars().take(1000).collect(),
            "copies" => s.copies = text.chars().take(8).collect(),
            "percent" => {
                s.percent = text.chars().take(8).collect();
                if let (Some(p), Scale::Percent(_)) = (percent(&s.percent), s.setup.scale) {
                    s.setup.scale = Scale::Percent(p);
                }
            }
            _ => {}
        });
    }

    /// One more, or one less, in a number row.
    pub fn step(&self, id: &str, up: bool) {
        let text = {
            let state = self.0.lock();
            let (value, step, range) = match id {
                "copies" => (copies(&state.copies), 1, (1, JobOptions::MAX_COPIES)),
                "percent" => (
                    percent(&state.percent),
                    5,
                    (*Scale::RANGE.start(), *Scale::RANGE.end()),
                ),
                _ => return,
            };
            match value {
                None => range.0.max(if id == "percent" { 100 } else { 1 }),
                Some(v) if up => (v + step).min(range.1),
                Some(v) => v.saturating_sub(step).max(range.0),
            }
            .to_string()
        };
        self.write(id, &text);
    }

    /// Shows another sheet.
    pub fn go_to(&self, page: usize) {
        let mut state = self.0.lock();
        let last = state
            .job
            .as_ref()
            .map_or(0, |j| j.sheets.len().saturating_sub(1));
        let page = page.min(last);
        if state.page == page {
            return;
        }
        state.page = page;
        drop(state);
        self.0.changed.notify_all();
        (self.0.notify)();
    }

    /// The room for the preview in physical pixels.
    pub fn resize(&self, width: u32, height: u32) {
        let mut state = self.0.lock();
        let room = (width.min(4096), height.min(4096));
        if state.room != room {
            state.room = room;
            drop(state);
            self.0.changed.notify_all();
        }
    }

    /// Prints, unless [`View::can_print`] says it cannot, or the first new note
    /// appeared only just now. When a later one did, the job is held back once
    /// ([`View::print_held`]), for the user to read it.
    pub fn print(&self) {
        let mut state = self.0.lock();
        let too_soon = state.news_at.is_some_and(|at| at.elapsed() < QUIET);
        if too_soon || !state.can_print() {
            return;
        }
        let Some(options) = state.job_options() else {
            return;
        };
        let Some(printer) = state.chosen_printer().cloned() else {
            return;
        };
        let asked = state.asked.get(state.printer) == Some(&true);
        let unread = state.unread.is_some_and(|at| at.elapsed() < QUIET);
        // Asked again for the same pages, it prints them anyway.
        let unread = unread && state.skipped != state.built;
        state.start(Action::Print(options, printer, asked));
        if unread {
            state.hold();
        }
        drop(state);
        self.0.changed.notify_all();
        (self.0.notify)();
    }

    /// The user looks for a place to save. What is found out about the pages
    /// meanwhile is told before [`Session::save`] saves them.
    pub fn choosing(&self) {
        let mut state = self.0.lock();
        // One that has only just appeared was not read before the click.
        state.unread = state.unread.filter(|at| at.elapsed() < QUIET);
    }

    /// Writes the PDF to a file, in the colours of the document. The choices
    /// can have changed while the user looked for a place; when
    /// [`View::can_save`] says it cannot be saved now, the message tells so.
    pub fn save(&self, path: PathBuf) {
        let mut state = self.0.lock();
        // Asked again for the same pages, it saves them anyway.
        let unread = state.unread.is_some() && state.skipped != state.built;
        if state.can_save() {
            state.start(Action::Save(path));
            if unread {
                state.hold();
            }
        } else {
            state.missed = true;
        }
        drop(state);
        self.0.changed.notify_all();
        (self.0.notify)();
    }

    /// Where the PDF was to go that was held back ([`View::save_held`]): the
    /// place to suggest when the user asks again.
    pub fn held_place(&self) -> Option<PathBuf> {
        let state = self.0.lock();
        state.held_place.clone().filter(|_| state.held)
    }

    /// A job is on its way to the printer.
    pub fn printing(&self) -> bool {
        self.0.lock().is_printing()
    }

    /// A PDF is on its way to its file.
    pub fn saving(&self) -> bool {
        self.0.lock().is_saving()
    }

    /// One of the two waits for the pages, and has not begun.
    pub fn checking(&self) -> bool {
        self.0.lock().is_checking()
    }

    /// One of the two, also while it still waits for the last choices.
    pub fn busy_with_action(&self) -> bool {
        self.0.lock().is_acting()
    }

    /// Stops it, and says what there is to tell when the window closes now:
    /// it can have ended before. `None`: it ended with an error, which the
    /// window still has to show.
    pub fn stop(&self) -> Option<Outcome> {
        let mut state = self.0.lock();
        if state.outcome != Outcome::None {
            return Some(state.outcome.clone());
        }
        if !state.is_acting() {
            let well = state.action_error.is_none() && state.error.is_none();
            return well.then_some(Outcome::None);
        }
        // What the printer has already is not brought back. A job that waits
        // for the last choices has not begun.
        let begun = state.acting && state.printing;
        state.act.cancel();
        state.action = None;
        drop(state);
        self.0.changed.notify_all();
        Some(if begun {
            Outcome::Stopped
        } else {
            Outcome::None
        })
    }

    /// Tells that there is no window to choose a file in.
    pub fn no_picker(&self) {
        self.change(|s| s.action_error = Some(Error::NoPicker));
    }

    pub fn view(&self) -> View {
        self.0.lock().view()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.closed = true;
        state.look.cancel();
        state.build.cancel();
        state.act.cancel();
        drop(state);
        self.0.changed.notify_all();
    }
}

/// Shows the printers, and then asks each of them what it can do. One that is
/// switched off holds up nobody else.
fn list(shared: &Arc<Shared>, printers: &Arc<dyn Printers>) {
    let found = printers.list().unwrap_or_default();
    let default = found.iter().position(|p| p.default).unwrap_or(0);
    let mut waiting: Vec<(usize, Printer)> = found.iter().cloned().enumerate().collect();
    // Taken from the end: the one that is chosen now comes first.
    waiting.sort_by_key(|(index, _)| std::cmp::Reverse((*index != default, *index)));
    let mut state = shared.lock();
    if state.closed {
        return;
    }
    state.printer = default;
    state.asked = vec![false; found.len()];
    state.printers = Some(found);
    drop(state);
    shared.changed.notify_all();
    (shared.notify)();
    let threads = waiting.len().min(16);
    let queue = Arc::new(Mutex::new(waiting));
    for _ in 0..threads {
        let (shared, printers, queue) = (shared.clone(), printers.clone(), queue.clone());
        std::thread::spawn(move || {
            loop {
                let next = queue.lock().unwrap_or_else(PoisonError::into_inner).pop();
                let Some((at, printer)) = next else { return };
                let known = printers.ask(&printer);
                let mut state = shared.lock();
                if state.closed {
                    return;
                }
                if let Some(place) = state.printers.as_mut().and_then(|p| p.get_mut(at)) {
                    *place = known;
                    state.asked[at] = true;
                }
                drop(state);
                shared.changed.notify_all();
                (shared.notify)();
            }
        });
    }
}

/// Lets the app look closely at the pages, on a thread of its own.
fn look(shared: &Arc<Shared>, source: &Arc<dyn Source>, state: &mut State) {
    let cancel = Cancel::default();
    state.look = cancel.clone();
    state.looking = state.built;
    state.look_running = true;
    let (built, setup, sheet) = (state.built, state.setup.clone(), state.page);
    let (shared, source) = (shared.clone(), source.clone());
    let thread = std::thread::Builder::new().name("print-look".into());
    let started = thread.spawn(move || {
        let tell = |found: Vec<(String, String)>| {
            let mut state = shared.lock();
            // Other pages by now, or none.
            if state.closed || state.wanted != built {
                return;
            }
            state.tell(found);
            drop(state);
            shared.changed.notify_all();
            (shared.notify)();
        };
        let result = guarded(|| source.look(&setup, sheet, &cancel, &tell));
        let mut state = shared.lock();
        state.look_running = false;
        if !state.closed && state.wanted == built {
            match result {
                Ok(()) => {
                    if std::mem::take(&mut state.unchecked) {
                        // It was taken back, so the next time it is news.
                        state.told_unchecked = false;
                    }
                }
                Err(_) => state.cannot_check(),
            }
            state.looked = built;
            if state.late.is_empty() && !state.unchecked {
                // There is nothing left to read. A job that was held back is
                // still not done, and the window goes on saying so.
                state.unread = None;
                state.news_at = None;
            }
        }
        drop(state);
        shared.changed.notify_all();
        (shared.notify)();
    });
    if started.is_err() {
        state.look_running = false;
        state.cannot_check();
        state.looked = built;
    }
}

fn work(shared: &Arc<Shared>, source: &Arc<dyn Source>, printers: &dyn Printers) {
    let mut open: Option<(u64, Preview)> = None;
    let mut state = shared.lock();
    loop {
        if state.closed {
            return;
        }
        if state.built != state.wanted {
            // Someone who types gets one build, not one for every key.
            if state.built != 0 {
                let wanted = state.wanted;
                state = shared
                    .changed
                    .wait_timeout_while(state, Duration::from_millis(150), |s| {
                        !s.closed && s.wanted == wanted && s.action.is_none()
                    })
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                if state.closed || state.wanted != wanted {
                    continue;
                }
            }
            let wanted = state.wanted;
            let (setup, cancel) = (state.setup.clone(), Cancel::default());
            state.build = cancel.clone();
            drop(state);
            let result = guarded(|| {
                let job = source.build(&setup, &cancel)?;
                let preview = Preview::open(Arc::new(job.pdf.clone()))?;
                Ok((Arc::new(job), preview))
            });
            state = shared.lock();
            if state.closed {
                return;
            }
            if state.wanted != wanted {
                continue;
            }
            state.built = wanted;
            match result {
                Ok((job, preview)) => {
                    state.page = state.page.min(job.sheets.len().saturating_sub(1));
                    state.job = Some(job);
                    state.error = None;
                    // That was about the pages from before.
                    state.late.clear();
                    state.unchecked = false;
                    state.unread = None;
                    state.news_at = None;
                    open = Some((wanted, preview));
                }
                // The last good preview stays; the row says what is wrong.
                Err(error) => {
                    if error != Error::NoPages {
                        state.job = None;
                        state.preview = None;
                        state.drawn = None;
                    }
                    let action = state.action.take();
                    // One that was held back cannot be asked for again now.
                    let held = std::mem::take(&mut state.held) && !state.printing;
                    let saving = held || matches!(action, Some(Action::Save(_)));
                    // Its row says what is wrong, but not that.
                    state.missed |= error == Error::NoPages && saving;
                    state.error = Some(error);
                }
            }
        } else if let Some(action) = state.next_action() {
            let job = state.job.clone();
            // It was asked for before the last choices were built.
            if matches!(action, Action::Save(_)) && state.is_paper_only() {
                state.missed = true;
                drop(state);
                (shared.notify)();
                state = shared.lock();
                continue;
            }
            state.acting = true;
            let watched = Arc::downgrade(shared);
            let cancel = state.act.telling(move |at, all| {
                let Some(shared) = watched.upgrade() else {
                    return;
                };
                shared.lock().progress = Some((at, all));
                (shared.notify)();
            });
            drop(state);
            (shared.notify)();
            let result = guarded(|| {
                let job = job.ok_or(Error::NoPages)?;
                match action {
                    Action::Print(mut options, mut printer, asked) => {
                        if job.paper_only.is_some() && printers.makes_files(&printer) {
                            return Err(Error::MakesFile);
                        }
                        // Known only now that the last choices are built.
                        if let Some(sides) = job.sides {
                            if !asked {
                                printer = printers.ask(&printer);
                                cancel.check()?;
                            }
                            if printer.duplex {
                                options.sides = sides;
                            }
                        }
                        printers.print(&job, &options, &cancel)?;
                        Ok(Outcome::Printed)
                    }
                    Action::Save(path) => {
                        save_unless(&path, &job.pdf, &cancel)?;
                        Ok(Outcome::Saved(path))
                    }
                }
            });
            state = shared.lock();
            state.acting = false;
            match result {
                Ok(outcome) => state.outcome = outcome,
                Err(error) => state.action_error = Some(error),
            }
        } else if state.wants_look() {
            look(shared, source, &mut state);
        } else if state.action.is_some() && state.since.is_none() {
            // It waits for the look at the pages. Often that ends at once, and
            // then neither the preview nor another message comes before the job.
            state.since = Some(Instant::now());
            state = shared
                .changed
                .wait_timeout_while(state, BRIEF, |s| {
                    !s.closed && s.action.is_some() && s.waits_for_look()
                })
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        } else if state.action.is_some() && state.patience().is_zero() {
            // But not for ever.
            state.cannot_check();
            state.skipped = state.built;
        } else if let Some((drawn, scale)) = state.stale_preview(open.as_ref()) {
            let cancel = Cancel::default();
            state.build = cancel.clone();
            drop(state);
            let pixels = open.as_ref().map(|(_, preview)| {
                guarded(|| {
                    let mut pixels = preview.page(drawn.1, scale, &cancel)?;
                    if !drawn.3 {
                        pixels.to_gray();
                    }
                    Ok(pixels)
                })
            });
            state = shared.lock();
            match pixels {
                Some(Ok(pixels)) => {
                    state.preview = Some(Arc::new(pixels));
                    state.drawn = Some(drawn);
                }
                Some(Err(Error::Cancelled)) => continue,
                // Not again for the same page: the PDF itself is still good.
                _ => {
                    state.preview = None;
                    state.drawn = Some(drawn);
                }
            }
        } else if state.action.is_some() {
            let left = state.patience();
            state = shared
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            continue;
        } else {
            state = shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            continue;
        }
        drop(state);
        (shared.notify)();
        state = shared.lock();
    }
}

/// A damaged document must not leave the window waiting for a thread that is
/// gone.
fn guarded<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err(Error::Document(String::new())))
}

/// Enough to know a note again. A look can tell a long sentence once more with
/// every page that it adds.
fn mark(note: &(String, String)) -> u64 {
    let mut hasher = DefaultHasher::new();
    note.hash(&mut hasher);
    hasher.finish()
}

fn whole(text: &str) -> Option<u16> {
    let text: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '%' | '٪' | '\u{200e}' | '\u{200f}'))
        .map(|c| match c {
            '٠'..='٩' => char::from(b'0' + (c as u32 - '٠' as u32) as u8),
            '۰'..='۹' => char::from(b'0' + (c as u32 - '۰' as u32) as u8),
            c => c,
        })
        .collect();
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
}

fn copies(text: &str) -> Option<u16> {
    whole(text).filter(|n| (1..=JobOptions::MAX_COPIES).contains(n))
}

fn percent(text: &str) -> Option<u16> {
    whole(text).filter(|n| Scale::RANGE.contains(n))
}

impl State {
    fn say(&self, words: Words) -> String {
        if self.config.arabic { words.1 } else { words.0 }.into()
    }

    fn start(&mut self, action: Action) {
        self.outcome = Outcome::None;
        self.action_error = None;
        self.missed = false;
        self.held = false;
        self.held_place = None;
        self.unread = None;
        self.since = None;
        self.act = Cancel::default();
        self.printing = matches!(action, Action::Print(..));
        self.progress = None;
        self.action = Some(action);
    }

    /// Takes the action back until the user asks again. Then these pages are
    /// not waited for any more, so the window says that they are not checked
    /// yet. A look that ends well takes only that back.
    fn hold(&mut self) {
        self.held_place = match self.action.take() {
            Some(Action::Save(path)) => Some(path),
            _ => None,
        };
        self.held = true;
        self.skipped = self.built;
        self.news_at = Some(Instant::now());
        if self.is_unseen() {
            self.unchecked = true;
            self.told_unchecked = true;
        }
    }

    /// Something new is on screen that belongs before printing and saving.
    fn found_news(&mut self) {
        let now = Instant::now();
        self.news_at = self.news_at.or(Some(now));
        if self.action.is_none() {
            self.unread = Some(now);
        } else if self.waits_for_look() {
            // Not when the user has asked again.
            self.hold();
        }
    }

    /// Shows all that the look at the pages found so far.
    fn tell(&mut self, found: Vec<(String, String)>) {
        let mut news = false;
        for note in &found {
            news |= self.told.insert(mark(note));
        }
        if news {
            self.found_news();
        }
        self.late = found;
    }

    fn cannot_check(&mut self) {
        self.unchecked = true;
        if !std::mem::replace(&mut self.told_unchecked, true) {
            self.found_news();
        }
    }

    /// These pages were built, and [`Source::look`] is not done with them.
    fn is_unseen(&self) -> bool {
        self.job.is_some() && self.error.is_none() && self.looked != self.built
    }

    fn waits_for_look(&self) -> bool {
        self.is_unseen() && self.skipped != self.built
    }

    /// How long the action still waits for it.
    fn patience(&self) -> Duration {
        let waited = self.since.map_or(Duration::ZERO, |since| since.elapsed());
        PATIENCE.saturating_sub(waited)
    }

    /// The preview comes first, unless the user does not wait for it.
    fn wants_look(&self) -> bool {
        self.is_unseen()
            && !self.look_running
            && self.looking != self.built
            && (self.action.is_some() || self.stale(self.built).is_none())
    }

    fn next_action(&mut self) -> Option<Action> {
        // A PDF that is refused anyway does not wait for them.
        let refused = matches!(self.action, Some(Action::Save(_))) && self.is_paper_only();
        if self.waits_for_look() && !refused {
            return None;
        }
        self.action.take()
    }

    fn is_acting(&self) -> bool {
        self.acting || self.action.is_some()
    }

    fn is_printing(&self) -> bool {
        self.printing && self.is_acting()
    }

    fn is_checking(&self) -> bool {
        !self.acting && self.action.is_some()
    }

    fn is_saving(&self) -> bool {
        !self.printing && self.is_acting()
    }

    fn chosen_printer(&self) -> Option<&Printer> {
        self.printers.as_ref()?.get(self.printer)
    }

    /// Those the job needs, or else those that were chosen.
    fn wanted_sides(&self) -> Sides {
        let needed = self.job.as_ref().and_then(|job| job.sides);
        needed.unwrap_or(self.sides)
    }

    fn in_color(&self) -> bool {
        self.color && self.chosen_printer().is_none_or(|p| p.color)
    }

    fn valid(&self) -> bool {
        // An old preview is not what would be printed now.
        self.error.is_none()
            && !self.is_acting()
            && (!matches!(self.setup.scale, Scale::Percent(_)) || percent(&self.percent).is_some())
    }

    /// There are pages, or there will be.
    fn has_pages(&self) -> bool {
        self.valid() && (self.job.is_some() || self.built != self.wanted)
    }

    /// The pages that are drawn, until others say that they are not.
    fn is_paper_only(&self) -> bool {
        let job = self.job.as_ref();
        job.is_some_and(|job| job.paper_only.is_some())
    }

    fn of_app(&self, (english, arabic): &(String, String)) -> String {
        if self.config.arabic { arabic } else { english }.clone()
    }

    fn paper_only(&self) -> String {
        let why = self.job.as_ref().and_then(|job| job.paper_only.as_ref());
        why.map_or_else(String::new, |why| self.of_app(why))
    }

    fn notes(&self) -> String {
        let Some(job) = &self.job else {
            return String::new();
        };
        let told = job.paper_only.iter().chain(&job.notes).chain(&self.late);
        let mut notes: Vec<String> = told.map(|words| self.of_app(words)).collect();
        if self.unchecked {
            notes.push(self.say(if self.is_unseen() {
                NOT_YET_CHECKED
            } else {
                UNCHECKED
            }));
        }
        if self.one_paper && self.chosen_printer().is_some() && self.mixed() {
            notes.push(self.say((
                "The printer uses one paper size for all pages. Larger pages become smaller.",
                "تستخدم الطابعة مقاس ورق واحدًا لكل الصفحات. تُصغَّر الصفحات الأكبر.",
            )));
        }
        notes.join(" ")
    }

    fn can_save(&self) -> bool {
        self.has_pages() && !self.is_paper_only()
    }

    fn can_print(&self) -> bool {
        self.has_pages() && self.chosen_printer().is_some() && copies(&self.copies).is_some()
    }

    fn job_options(&self) -> Option<JobOptions> {
        let printer = self.chosen_printer()?;
        Some(JobOptions {
            printer: printer.name.clone(),
            title: self.config.title.clone(),
            copies: copies(&self.copies)?,
            sides: if printer.duplex {
                self.sides
            } else {
                Sides::One
            },
            color: self.in_color(),
            output: None,
        })
    }

    /// The preview to draw next, and its scale, if the one shown is old.
    fn stale_preview(&self, open: Option<&(u64, Preview)>) -> Option<(Drawn, f32)> {
        self.stale(open?.0)
    }

    fn stale(&self, built: u64) -> Option<(Drawn, f32)> {
        let sheet = *self.job.as_ref()?.sheets.get(self.page)?;
        let (w, h) = self.room;
        if w == 0 || h == 0 {
            return None;
        }
        let wanted = (built, self.page, self.room, self.in_color());
        let scale = (w as f32 / sheet.0).min(h as f32 / sheet.1);
        (self.drawn != Some(wanted)).then_some((wanted, scale))
    }

    fn view(&self) -> View {
        let pages = self.job.as_ref().map_or(0, |j| j.sheets.len());
        let drawing = self.built != self.wanted;
        let acting = self.is_acting();
        let (message, failed) = self.message(acting, drawing);
        let held = self.held && !acting;
        View {
            rows: self.rows(acting),
            page: self.page,
            pages,
            position: match pages {
                0 => String::new(),
                // The numbers stay left to right around the Arabic word.
                _ if self.config.arabic => format!("{} من {pages}", self.page + 1),
                _ => format!("{} of {pages}", self.page + 1),
            },
            preview: self.preview.clone(),
            // Until its picture is there, the preview shows another page.
            busy: drawing || acting || (self.error.is_none() && self.stale(self.built).is_some()),
            printing: self.is_printing(),
            saving: self.is_saving(),
            checking: self.is_checking(),
            print_held: held && self.printing,
            save_held: held && !self.printing,
            message,
            failed,
            notes: self.notes(),
            paper_only: self.paper_only(),
            can_print: self.can_print(),
            can_save: self.can_save(),
            // The window closes with an outcome, and nobody would read this.
            outcome: if self.missed {
                Outcome::None
            } else {
                self.outcome.clone()
            },
        }
    }

    /// The sheets are not all of one size, whichever way they are turned.
    fn mixed(&self) -> bool {
        let sheets = self
            .job
            .as_ref()
            .map_or(&[][..], |job| job.sheets.as_slice());
        let upright = |&(w, h): &(f32, f32)| (w.min(h), w.max(h));
        // CUPS takes paper that differs by less for the same.
        let same = |a: f32, b: f32| (a - b).abs() <= 5.;
        sheets.first().map(upright).is_some_and(|first| {
            sheets
                .iter()
                .map(upright)
                .any(|sheet| !same(sheet.0, first.0) || !same(sheet.1, first.1))
        })
    }

    fn message(&self, acting: bool, drawing: bool) -> (String, bool) {
        let (news, failed) = self.news(acting, drawing);
        if acting || !(self.missed || self.held) {
            return (news, failed);
        }
        // There may be nothing to print or save in spite of.
        let clean = self.late.is_empty() && !self.unchecked;
        let missed = self.say(if self.held && self.printing && clean {
            (
                "Nothing was printed yet. Click Print again.",
                "لم يُطبع شيء بعد. انقر على «طباعة» مرة أخرى.",
            )
        } else if self.held && self.printing {
            (
                "Nothing was printed yet. To print anyway, click Print again.",
                "لم يُطبع شيء بعد. للطباعة رغم ذلك، انقر على «طباعة» مرة أخرى.",
            )
        } else if self.held && !self.is_paper_only() && clean {
            (
                "The PDF was not saved yet. Click Save as PDF again.",
                "لم يُحفظ ملف PDF بعد. انقر على «حفظ بصيغة PDF» مرة أخرى.",
            )
        } else if self.held && !self.is_paper_only() {
            (
                "The PDF was not saved yet. To save it anyway, click Save as PDF again.",
                "لم يُحفظ ملف PDF بعد. للحفظ رغم ذلك، انقر على «حفظ بصيغة PDF» مرة أخرى.",
            )
        } else if self.is_paper_only() {
            // Saving these pages again would not help. The notes say why.
            ("The PDF was not saved.", "لم يُحفظ ملف PDF.")
        } else {
            (
                "The PDF was not saved. Save it again.",
                "لم يُحفظ ملف PDF. احفظه مرة أخرى.",
            )
        });
        if news.is_empty() {
            (missed, true)
        } else {
            (format!("{news} {missed}"), true)
        }
    }

    fn news(&self, acting: bool, drawing: bool) -> (String, bool) {
        if acting {
            let words = match self.progress {
                Some((at, all)) if self.config.arabic => format!("الصفحة {at} من {all}"),
                Some((at, all)) => format!("Page {at} of {all}"),
                None if !drawing
                    && self.waits_for_look()
                    && self.since.is_some_and(|since| since.elapsed() >= BRIEF) =>
                {
                    self.say(("Checking the pages…", "جارٍ فحص الصفحات…"))
                }
                None if self.printing => {
                    self.say(("Sending to the printer…", "جارٍ الإرسال إلى الطابعة…"))
                }
                None => self.say(("Saving…", "جارٍ الحفظ…")),
            };
            return (words, false);
        }
        let error = self
            .action_error
            .as_ref()
            .or(self.error.as_ref().filter(|_| !drawing));
        if let Some(error) = error {
            let (words, why): (Words, &str) = match error {
                // In the queue of Windows, or in the window of a printer that
                // makes files.
                Error::Cancelled if self.printing => {
                    return (
                        self.say(("Printing was canceled.", "أُلغيت الطباعة.")),
                        false,
                    );
                }
                // Its own row says it.
                Error::NoPages | Error::Cancelled => return (String::new(), false),
                Error::TooManyPages => (
                    (
                        "These are too many pages. Print less, or make it smaller.",
                        "عدد الصفحات كبير جدًا. اطبع جزءًا أصغر أو صغّر المقياس.",
                    ),
                    "",
                ),
                Error::Document(_) => (
                    (
                        "This document could not be prepared.",
                        "تعذّر تجهيز هذا المستند.",
                    ),
                    "",
                ),
                Error::NoPicker => (
                    (
                        "No window to choose a file. Install xdg-desktop-portal or zenity.",
                        "لا توجد نافذة لاختيار ملف. ثبّت xdg-desktop-portal أو zenity.",
                    ),
                    "",
                ),
                Error::MakesFile => (
                    (
                        "This printer makes a file, and these pages are only for paper. Choose another printer.",
                        "هذه الطابعة تحفظ في ملف، وهذه الصفحات للورق فقط. اختر طابعة أخرى.",
                    ),
                    "",
                ),
                Error::File(why) => (("The file could not be saved.", "تعذّر حفظ الملف."), why),
                Error::Printer(why) => (
                    (
                        "The printer did not take the job.",
                        "لم تستقبل الطابعة المستند.",
                    ),
                    why,
                ),
            };
            let words = self.say(words);
            let why = self.detail(why);
            return if why.is_empty() {
                (words, true)
            } else {
                (format!("{words} {why}"), true)
            };
        }
        if drawing {
            return (self.say(("Preparing pages…", "جارٍ تجهيز الصفحات…")), false);
        }
        let partial = |job: &Arc<Printout>| job.partial || !self.late.is_empty();
        if self.job.as_ref().is_some_and(partial) {
            let words = (
                "Some parts of this document could not be drawn.",
                "تعذّر رسم بعض أجزاء هذا المستند.",
            );
            return (self.say(words), true);
        }
        match &self.outcome {
            Outcome::Saved(_) => (self.say(("PDF saved.", "حُفظ ملف PDF.")), false),
            Outcome::Printed => (
                self.say(("Sent to the printer.", "أُرسل إلى الطابعة.")),
                false,
            ),
            Outcome::None | Outcome::Stopped => (String::new(), false),
        }
    }

    /// What the system said, for the window. An Arabic window keeps only the
    /// number of an English text.
    fn detail(&self, why: &str) -> String {
        let why = why.replace("os error ", "");
        if !self.config.arabic || !why.contains(|c: char| c.is_ascii_alphabetic()) {
            return why;
        }
        let last = why.rsplit_once('(').map_or("", |(_, last)| last);
        match last.split_once(')') {
            Some((code, _)) if whole(code).is_some() => format!("({code})"),
            _ => String::new(),
        }
    }

    fn rows(&self, acting: bool) -> Vec<Row> {
        let row = |id, group, kind, label: Words| Row {
            id,
            group,
            kind,
            label: self.say(label),
            options: Vec::new(),
            index: 0,
            text: String::new(),
            hint: String::new(),
            checked: false,
            enabled: !acting,
            shown: true,
            error: String::new(),
        };
        let choice = |id, group, label, options: &[Words], index| Row {
            options: options.iter().map(|&w| self.say(w)).collect(),
            index,
            ..row(id, group, RowKind::Choice, label)
        };
        let printer = self.chosen_printer();
        let mut rows = Vec::new();
        rows.push(match &self.printers {
            Some(found) if !found.is_empty() => Row {
                options: found.iter().map(|p| p.title.clone()).collect(),
                index: self.printer,
                ..row(
                    "printer",
                    Group::Printer,
                    RowKind::Choice,
                    ("Printer", "الطابعة"),
                )
            },
            found => Row {
                enabled: false,
                ..choice(
                    "printer",
                    Group::Printer,
                    ("Printer", "الطابعة"),
                    &[if found.is_some() {
                        ("No printer found", "لا توجد طابعة")
                    } else {
                        ("Looking for printers…", "جارٍ البحث عن الطابعات…")
                    }],
                    0,
                )
            },
        });
        rows.push(Row {
            text: self.copies.clone(),
            error: if copies(&self.copies).is_none() {
                self.say(("From 1 to 999", "من 1 إلى 999"))
            } else {
                String::new()
            },
            ..row(
                "copies",
                Group::Printer,
                RowKind::Number,
                ("Copies", "النسخ"),
            )
        });
        rows.push(Row {
            enabled: !acting && printer.is_none_or(|p| p.color),
            ..choice(
                "color",
                Group::Printer,
                ("Color", "اللون"),
                &[("Color", "ملوّن"), ("Black and white", "أبيض وأسود")],
                usize::from(!self.in_color()),
            )
        });
        rows.push(Row {
            shown: printer.is_some_and(|p| p.duplex),
            enabled: !acting && self.job.as_ref().is_none_or(|job| job.sides.is_none()),
            ..choice(
                "sides",
                Group::Printer,
                ("Sides", "الوجهان"),
                &[
                    ("One side", "وجه واحد"),
                    (
                        "Both sides, flip on long edge",
                        "الوجهان، قلب على الحافة الطويلة",
                    ),
                    (
                        "Both sides, flip on short edge",
                        "الوجهان، قلب على الحافة القصيرة",
                    ),
                ],
                self.wanted_sides() as usize,
            )
        });
        rows.push(Row {
            text: self.setup.pages.clone(),
            hint: self.say(("All, or 1-3, 7", "الكل، أو 1-3، 7")),
            error: if self.error == Some(Error::NoPages) {
                self.say(("No such pages", "لا توجد هذه الصفحات"))
            } else {
                String::new()
            },
            ..row("pages", Group::Page, RowKind::Text, ("Pages", "الصفحات"))
        });
        rows.push(choice(
            "paper",
            Group::Page,
            ("Paper", "الورق"),
            &Paper::ALL.map(|p| match p {
                Paper::Document => ("As in the document", "كما في المستند"),
                Paper::A3 => ("A3", "A3"),
                Paper::A4 => ("A4", "A4"),
                Paper::A5 => ("A5", "A5"),
                Paper::B5 => ("B5", "B5"),
                Paper::Letter => ("Letter", "Letter"),
                Paper::Legal => ("Legal", "Legal"),
                Paper::Tabloid => ("Tabloid", "Tabloid"),
            }),
            position(&Paper::ALL, &self.setup.paper),
        ));
        rows.push(choice(
            "orientation",
            Group::Page,
            ("Orientation", "الاتجاه"),
            &[
                ("As in the document", "كما في المستند"),
                ("Portrait", "طولي"),
                ("Landscape", "عرضي"),
            ],
            self.setup.orientation as usize,
        ));
        rows.push(Row {
            shown: self.config.margins,
            ..choice(
                "margins",
                Group::Page,
                ("Margins", "الهوامش"),
                &Margins::ALL.map(|m| match m {
                    Margins::Document => ("As in the document", "كما في المستند"),
                    Margins::None => ("None", "بلا"),
                    Margins::Narrow => ("Narrow", "ضيقة"),
                    Margins::Normal => ("Normal", "عادية"),
                    Margins::Wide => ("Wide", "واسعة"),
                }),
                position(&Margins::ALL, &self.setup.margins),
            )
        });
        let names: Vec<Words> = self
            .config
            .scales
            .iter()
            .map(|scale| match scale {
                Scale::Fit => ("Fit to page", "ملاءمة الصفحة"),
                Scale::Width => ("Fit to width", "ملاءمة العرض"),
                Scale::Actual => ("Actual size", "الحجم الفعلي"),
                Scale::Percent(_) => ("Custom", "مخصص"),
            })
            .collect();
        let same =
            |a: &Scale| std::mem::discriminant(a) == std::mem::discriminant(&self.setup.scale);
        rows.push(Row {
            shown: names.len() > 1,
            ..choice(
                "scale",
                Group::Page,
                ("Scale", "التحجيم"),
                &names,
                self.config.scales.iter().position(same).unwrap_or(0),
            )
        });
        rows.push(Row {
            text: self.percent.clone(),
            shown: matches!(self.setup.scale, Scale::Percent(_)),
            error: if percent(&self.percent).is_none() {
                self.say(("From 10 to 400", "من 10 إلى 400"))
            } else {
                String::new()
            },
            ..row(
                "percent",
                Group::Page,
                RowKind::Number,
                ("Percent", "النسبة المئوية"),
            )
        });
        for extra in &self.config.extras {
            let value = self.setup.option(extra.id);
            rows.push(if extra.choices.is_empty() {
                Row {
                    checked: value != 0,
                    ..row(extra.id, Group::Page, RowKind::Switch, extra.label)
                }
            } else {
                choice(extra.id, Group::Page, extra.label, &extra.choices, value)
            });
        }
        rows
    }
}

fn position<T: PartialEq>(all: &[T], one: &T) -> usize {
    all.iter().position(|x| x == one).unwrap_or(0)
}
