// SPDX-License-Identifier: MPL-2.0
//! The state behind the print window, with printers that only take notes.
mod sample;

use maktab_print::session::{Config, Extra, Outcome, Printers, Row, Session, View, save};
use maktab_print::setup::Scale;
use maktab_print::system::{JobOptions, Printer, Sides};
use maktab_print::{Cancel, Error, Printout, Result, Setup, Source, Tell};
use sample::Report;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Fake {
    printers: Vec<Printer>,
    jobs: Mutex<Vec<(usize, JobOptions)>>,
    refuse: Option<&'static str>,
    /// The printer that makes files.
    files: &'static str,
    /// It takes no job for now.
    stuck: AtomicBool,
}

impl Printers for Fake {
    fn list(&self) -> Result<Vec<Printer>> {
        Ok(self.printers.clone())
    }
    fn makes_files(&self, printer: &Printer) -> bool {
        printer.name == self.files
    }
    fn print(&self, job: &Printout, options: &JobOptions, cancel: &Cancel) -> Result<()> {
        while self.stuck.load(Ordering::Relaxed) {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        if let Some(why) = self.refuse {
            return Err(Error::Printer(why.into()));
        }
        self.jobs
            .lock()
            .unwrap()
            .push((job.sheets.len(), options.clone()));
        Ok(())
    }
}

fn office() -> Vec<Printer> {
    vec![
        Printer {
            name: "Laser".into(),
            title: "Laser".into(),
            duplex: true,
            ..Printer::default()
        },
        Printer {
            name: "Studio".into(),
            title: "Studio".into(),
            default: true,
            color: true,
            duplex: true,
        },
    ]
}

struct Bed {
    session: Arc<Session>,
    printers: Arc<Fake>,
    changed: mpsc::Receiver<()>,
}

fn bed(config: Config, source: impl Source + 'static, printers: Fake) -> Bed {
    let printers = Arc::new(printers);
    let (tx, changed) = mpsc::channel();
    let tx = Mutex::new(tx);
    let session = Session::open(config, Arc::new(source), printers.clone(), move || {
        let _ = tx.lock().unwrap().send(());
    });
    Bed {
        session: Arc::new(session),
        printers,
        changed,
    }
}

impl Bed {
    /// Waits for the window to show what it should.
    fn until(&self, what: &str, ready: impl Fn(&View) -> bool) -> View {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let view = self.session.view();
            if ready(&view) {
                return view;
            }
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "never {what}: {view:?}");
            let _ = self.changed.recv_timeout(left);
        }
    }
    fn ready(&self) -> View {
        self.until("ready", |v| {
            !v.busy && v.pages > 0 && v.rows[0].options.len() == self.printers.printers.len()
        })
    }
}

/// Runs a test in which something must follow at once. It gives `false` when
/// this computer was too slow for that, and then it is run again.
fn in_time(test: impl Fn() -> bool) {
    assert!((0..20).any(|_| test()), "never fast enough");
}

/// For [`in_time`]: what followed `start` came so soon that the user cannot have
/// read what appeared after it.
fn at_once(start: Instant) -> bool {
    start.elapsed() < Duration::from_millis(700)
}

fn row<'a>(view: &'a View, id: &str) -> &'a Row {
    view.rows.iter().find(|r| r.id == id).unwrap()
}

/// Whether a text has Arabic letters.
fn arabic(text: &str) -> bool {
    text.contains(|c| matches!(c, '\u{620}'..='\u{64a}'))
}

/// Everything that is said follows the language, and the choices stay.
#[test]
fn speaks_the_language_of_the_window() {
    let mut config = Config::new(false, "Report");
    config.extras.push(Extra {
        id: "comments",
        label: ("Comments", "التعليقات"),
        choices: vec![("None", "بلا"), ("At the end", "في النهاية")],
    });
    let bed = bed(
        config,
        Report,
        Fake {
            printers: office(),
            ..Fake::default()
        },
    );
    bed.ready();
    bed.session.choose("paper", 5);
    bed.session.choose("comments", 1);
    bed.session.write("copies", "3");
    let english = bed.ready();
    bed.session.speak(true);
    let other = bed.session.view();
    assert!(!other.busy, "nothing is drawn again");
    assert_eq!(english.position, "1 of 3");
    assert_eq!(other.position, "1 من 3");
    assert_eq!(english.rows.len(), other.rows.len());
    for (a, b) in english.rows.iter().zip(&other.rows) {
        assert!(!arabic(&a.label) && arabic(&b.label), "{a:?} {b:?}");
        assert!(!a.options.iter().any(|o| arabic(o)), "{a:?}");
        assert_eq!((a.id, a.index, &a.text), (b.id, b.index, &b.text));
    }
    assert_eq!(row(&other, "comments").options, ["بلا", "في النهاية"]);
    bed.session.speak(false);
    assert_eq!(bed.session.view().rows, english.rows);
}

#[test]
fn prints_what_was_chosen() {
    let bed = bed(
        Config::new(false, "Report"),
        Report,
        Fake {
            printers: office(),
            ..Fake::default()
        },
    );
    let view = bed.ready();
    assert_eq!(view.position, "1 of 3");
    assert_eq!(row(&view, "printer").index, 1, "the default printer");
    assert!(view.can_print && view.can_save);

    bed.session.write("copies", "٣");
    bed.session.step("copies", true);
    bed.session.choose("sides", 1);
    bed.session.write("pages", "2-");
    bed.session.print();
    bed.until("printed", |v| v.outcome == Outcome::Printed);
    let jobs = bed.printers.jobs.lock().unwrap();
    assert_eq!(
        *jobs,
        [(
            2,
            JobOptions {
                printer: "Studio".into(),
                title: "Report".into(),
                copies: 4,
                sides: Sides::LongEdge,
                color: true,
                output: None,
            }
        )]
    );
}

/// Folds when asked to.
struct Folded;
impl Source for Folded {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        let mut job = Report.build(setup, cancel)?;
        job.sides = (setup.option("fold") == 1).then_some(Sides::ShortEdge);
        Ok(job)
    }
}

#[test]
fn a_booklet_brings_its_own_sides() {
    let mut config = Config::new(false, "Booklet");
    config.extras.push(Extra {
        id: "fold",
        label: ("Booklet", "كتيّب"),
        choices: Vec::new(),
    });
    let printers = Fake {
        printers: office(),
        ..Fake::default()
    };
    let bed = bed(config, Folded, printers);
    let view = bed.ready();
    assert!(row(&view, "sides").enabled);
    bed.session.switch("fold", true);
    // At once, before the pages are laid out again.
    bed.session.print();
    let view = bed.until("printed", |v| v.outcome == Outcome::Printed);
    let sides = row(&view, "sides");
    assert_eq!((sides.enabled, sides.index), (false, 2));
    assert_eq!(
        bed.printers.jobs.lock().unwrap()[0].1.sides,
        Sides::ShortEdge
    );
    bed.session.switch("fold", false);
    let view = bed.until("free again", |v| row(v, "sides").enabled);
    assert_eq!(row(&view, "sides").index, 0);
}

#[test]
fn a_black_and_white_printer_has_no_colours_to_choose() {
    let bed = bed(
        Config::new(false, "Report"),
        Report,
        Fake {
            printers: office(),
            ..Fake::default()
        },
    );
    bed.session.resize(300, 400);
    let colored = bed.until("drawn", |v| {
        v.preview.is_some() && !v.rows[0].options.is_empty() && v.rows[0].enabled
    });
    let is_gray = |v: &View| {
        v.preview.as_ref().is_some_and(|p| {
            p.rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[0] == p[1] && p[1] == p[2])
        })
    };
    assert!(!is_gray(&colored));
    bed.session.choose("printer", 0);
    let view = bed.until("gray", is_gray);
    assert!(!row(&view, "color").enabled);
    assert_eq!(row(&view, "color").index, 1);
    // Back to colours with the other printer: the choice was not lost.
    bed.session.choose("printer", 1);
    bed.until("coloured", |v| v.preview.is_some() && !is_gray(v));
}

#[test]
fn says_what_is_wrong_and_goes_on() {
    let bed = bed(
        Config::new(true, "تقرير"),
        Report,
        Fake {
            printers: office(),
            ..Fake::default()
        },
    );
    bed.ready();
    bed.session.write("pages", "12");
    let view = bed.until("refused", |v| !row(v, "pages").error.is_empty());
    assert_eq!(row(&view, "pages").error, "لا توجد هذه الصفحات");
    assert!(!view.can_print && !view.can_save);
    assert_eq!(view.pages, 3, "the last pages stay in the preview");
    bed.session.write("pages", "٢");
    let view = bed.until("right again", |v| v.pages == 1 && !v.busy);
    assert_eq!(view.position, "1 من 1");

    bed.session.write("copies", "0");
    let view = bed.session.view();
    assert!(!view.can_print && view.can_save);
    assert_eq!(row(&view, "copies").error, "من 1 إلى 999");

    bed.session.choose("scale", 2);
    bed.session.write("percent", "5");
    let view = bed.session.view();
    assert!(!view.can_save && !row(&view, "percent").error.is_empty());
}

#[test]
fn a_printer_that_refuses() {
    for (arabic, why, message) in [
        (
            false,
            "Out of paper",
            "The printer did not take the job. Out of paper",
        ),
        // No English in the Arabic window, but the number to look up.
        (
            true,
            "start of the job (1801)",
            "لم تستقبل الطابعة المستند. (1801)",
        ),
        (true, "Out of paper", "لم تستقبل الطابعة المستند."),
    ] {
        let bed = bed(
            Config::new(arabic, "Report"),
            Report,
            Fake {
                printers: office(),
                refuse: Some(why),
                ..Fake::default()
            },
        );
        bed.ready();
        bed.session.print();
        let view = bed.until("failed", |v| v.failed);
        assert_eq!(view.message, message);
        assert!(view.can_print, "it can be tried again");
    }
}

/// One printer is switched off, and does not answer until `awake`.
#[derive(Default)]
struct Floor {
    awake: AtomicBool,
}
impl Printers for Floor {
    fn list(&self) -> Result<Vec<Printer>> {
        Ok(["Off", "Laser"]
            .map(|name| Printer {
                name: name.into(),
                title: name.into(),
                default: name == "Off",
                color: true,
                ..Printer::default()
            })
            .into())
    }
    fn ask(&self, printer: &Printer) -> Printer {
        while printer.name == "Off" && !self.awake.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Printer {
            duplex: true,
            ..printer.clone()
        }
    }
    fn print(&self, _: &Printout, _: &JobOptions, _: &Cancel) -> Result<()> {
        Ok(())
    }
}

#[test]
fn a_printer_that_is_off_holds_up_nobody() {
    let floor = Arc::new(Floor::default());
    let session = Session::open(
        Config::new(false, "Report"),
        Arc::new(Report),
        floor.clone(),
        || {},
    );
    let until = |what: &str, ready: &dyn Fn(&View) -> bool| {
        let end = Instant::now() + Duration::from_secs(60);
        while !ready(&session.view()) {
            assert!(Instant::now() < end, "never {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    until("listed", &|v| {
        row(v, "printer").options == ["Off", "Laser"] && v.can_print
    });
    assert!(!row(&session.view(), "sides").shown);
    session.choose("printer", 1);
    until("asked", &|v| row(v, "sides").shown);
    session.choose("printer", 0);
    assert!(!row(&session.view(), "sides").shown);
    floor.awake.store(true, Ordering::Relaxed);
    until("awake", &|v| row(v, "sides").shown);
}

#[test]
fn without_a_printer_there_is_still_a_pdf() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("تقرير.pdf");
    std::fs::write(&path, "old").unwrap();
    let bed = bed(Config::new(false, "Report"), Report, Fake::default());
    let view = bed.until("ready", |v| {
        !v.busy && v.pages == 3 && v.rows[0].options == ["No printer found"]
    });
    assert!(!view.can_print && view.can_save && !row(&view, "sides").shown);
    bed.session.save(path.clone());
    bed.until("saved", |v| v.outcome == Outcome::Saved(path.clone()));
    assert!(std::fs::read(&path).unwrap().starts_with(b"%PDF-"));
    // Nothing else is left in the folder.
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
}

#[test]
fn a_file_that_cannot_be_written_leaves_nothing() {
    let folder = tempfile::tempdir().unwrap();
    let missing = folder.path().join("no such folder").join("a.pdf");
    assert!(matches!(save(&missing, b"%PDF-"), Err(Error::File(_))));
    // A folder with the name of the file stays, and so does what is in it.
    let taken = folder.path().join("taken.pdf");
    std::fs::create_dir(&taken).unwrap();
    std::fs::write(taken.join("in it"), "").unwrap();
    assert!(matches!(save(&taken, b"%PDF-"), Err(Error::File(_))));
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    assert!(taken.join("in it").exists());
}

/// Breaks on one choice, waits for ever on another until it is cancelled.
struct Trouble;
impl Source for Trouble {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        match setup.option("trouble") {
            1 => panic!("a damaged document"),
            2 => loop {
                cancel.check()?;
                std::thread::sleep(Duration::from_millis(1));
            },
            _ => Report.build(setup, cancel),
        }
    }
}

#[test]
fn a_crash_or_a_slow_document_does_not_stop_the_window() {
    let mut config = Config::new(false, "Report");
    config.extras.push(Extra {
        id: "trouble",
        label: ("Trouble", "مشكلة"),
        choices: vec![("None", "بلا"), ("Crash", "عطل"), ("Slow", "بطيء")],
    });
    let bed = bed(
        config,
        Trouble,
        Fake {
            printers: office(),
            ..Fake::default()
        },
    );
    bed.ready();
    bed.session.choose("trouble", 1);
    let view = bed.until("failed", |v| v.failed);
    assert_eq!(view.message, "This document could not be prepared.");
    assert!(!view.can_save);
    bed.session.choose("trouble", 2);
    bed.until("busy", |v| v.busy);
    bed.session.choose("trouble", 0);
    let view = bed.ready();
    assert!(view.can_print && !view.failed);
}

#[test]
fn turns_the_pages_of_the_preview() {
    let bed = bed(Config::new(false, "Report"), Report, Fake::default());
    bed.session.resize(400, 400);
    let first = bed.until("drawn", |v| v.preview.is_some());
    let size = first.preview.as_ref().map(|p| (p.width, p.height)).unwrap();
    assert_eq!(size, (283, 400), "as large as the room allows");
    bed.session.go_to(99);
    let last = bed.until("turned", |v| {
        v.preview
            .as_ref()
            .is_some_and(|p| !Arc::ptr_eq(p, first.preview.as_ref().unwrap()))
    });
    assert_eq!((last.page, last.position.as_str()), (2, "3 of 3"));
    bed.session.write("pages", "1");
    let one = bed.until("fewer pages", |v| v.pages == 1 && v.page == 0 && !v.busy);
    assert!(
        !Arc::ptr_eq(
            one.preview.as_ref().unwrap(),
            last.preview.as_ref().unwrap()
        ),
        "done only when the page of the new job is shown"
    );
}

#[test]
fn a_number_of_sheets_and_a_scale_take_each_other_back() {
    let mut config = Config::new(false, "Poster");
    config.extras.push(Extra {
        id: "sheets",
        label: ("Fit to", "ملاءمة على"),
        choices: vec![("One sheet", "ورقة واحدة"), ("2 sheets", "ورقتان")],
    });
    config.fits = Some("sheets");
    let bed = bed(config, Report, Fake::default());
    let chosen = || {
        let view = bed.session.view();
        (row(&view, "scale").index, row(&view, "sheets").index)
    };
    bed.session.choose("scale", 1);
    assert_eq!(chosen(), (1, 0));
    bed.session.choose("sheets", 1);
    assert_eq!(chosen(), (0, 1), "the sheets decide the scale");
    bed.session.choose("scale", 0);
    assert_eq!(chosen(), (0, 1), "that is their scale already");
    bed.session.choose("scale", 2);
    assert_eq!(chosen(), (2, 0), "a percentage decides the sheets");
    bed.session.choose("sheets", 0);
    assert_eq!(chosen(), (2, 0), "one sheet goes with every scale");
    bed.session.write("percent", "140");
    bed.session.choose("sheets", 1);
    assert_eq!(chosen(), (0, 1));
    bed.session.choose("sheets", 0);
    assert_eq!(chosen(), (2, 0), "the scale from before is back");
    assert_eq!(row(&bed.session.view(), "percent").text, "140");
    bed.session.choose("sheets", 1);
    bed.session.choose("scale", 1);
    bed.session.choose("sheets", 0);
    assert_eq!(chosen(), (1, 0), "a scale chosen since then stays");
}

/// What the app starts with cannot be against itself, and "Fit to page" is
/// there when the sheets need it.
#[test]
fn a_number_of_sheets_at_the_start_decides_the_scale() {
    let mut config = Config::new(false, "Poster");
    config.extras.push(Extra {
        id: "sheets",
        label: ("Fit to", "ملاءمة على"),
        choices: vec![("One sheet", "ورقة واحدة"), ("2 sheets", "ورقتان")],
    });
    config.fits = Some("sheets");
    config.scales = vec![Scale::Actual, Scale::Percent(100)];
    config.setup.scale = Scale::Actual;
    config.setup.options.insert("sheets", 1);
    let bed = bed(config, Report, Fake::default());
    let chosen = || {
        let view = bed.session.view();
        let scale = row(&view, "scale");
        (
            scale.options[scale.index].clone(),
            row(&view, "sheets").index,
        )
    };
    assert_eq!(chosen(), ("Fit to page".into(), 1));
    bed.session.choose("sheets", 0);
    assert_eq!(chosen(), ("Actual size".into(), 0));
}

/// Leaves something out, and says so.
struct Noted(bool);
impl Source for Noted {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        let mut job = Report.build(setup, cancel)?;
        job.partial = self.0;
        job.notes = vec![
            (
                "2 comments are not printed.".into(),
                "لا يُطبع تعليقان.".into(),
            ),
            ("One field is empty.".into(), "حقل واحد فارغ.".into()),
        ];
        Ok(job)
    }
}

#[test]
fn what_is_left_out_is_told_in_the_language_of_the_window() {
    for (arabic, partial, message, notes) in [
        (
            false,
            false,
            "",
            "2 comments are not printed. One field is empty.",
        ),
        (true, false, "", "لا يُطبع تعليقان. حقل واحد فارغ."),
        (
            false,
            true,
            "Some parts of this document could not be drawn.",
            "2 comments are not printed. One field is empty.",
        ),
    ] {
        let printers = Fake {
            printers: office(),
            ..Fake::default()
        };
        let bed = bed(Config::new(arabic, "Report"), Noted(partial), printers);
        let view = bed.ready();
        assert_eq!((view.message.as_str(), view.failed), (message, partial));
        assert_eq!((view.notes.as_str(), view.paper_only.as_str()), (notes, ""));
        assert!(view.can_print && view.can_save);
    }
}

/// A printer that makes a file would be a way around it.
#[test]
fn what_is_for_paper_only_does_not_go_to_a_printer_that_makes_files() {
    for arabic_window in [false, true] {
        let mut config = Config::new(arabic_window, "Report");
        config.extras.push(Extra {
            id: "open",
            label: ("Without the password", "دون كلمة المرور"),
            choices: Vec::new(),
        });
        let printers = Fake {
            printers: office(),
            files: "Studio",
            ..Fake::default()
        };
        let bed = bed(config, Locked, printers);
        bed.ready();
        bed.session.print();
        let view = bed.until("refused", |v| v.failed && !v.printing);
        assert_eq!(arabic(&view.message), arabic_window);
        assert!(arabic_window || view.message.starts_with("This printer makes a file"));
        assert!(bed.printers.jobs.lock().unwrap().is_empty());
        // Another printer takes them, and that one takes other pages.
        bed.session.choose("printer", 0);
        assert!(!bed.session.view().failed);
        bed.session.print();
        bed.until("printed", |v| v.outcome == Outcome::Printed);
        bed.session.choose("printer", 1);
        bed.session.switch("open", true);
        bed.until("open", |v| v.can_save);
        bed.session.print();
        bed.until("printed too", |v| v.outcome == Outcome::Printed);
        assert_eq!(bed.printers.jobs.lock().unwrap().len(), 2);
    }
}

/// A locked file, unless its switch is on.
struct Locked;
impl Source for Locked {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        let mut job = Report.build(setup, cancel)?;
        let why = || {
            (
                "The PDF would be open.".into(),
                "سيكون الملف مفتوحًا.".into(),
            )
        };
        job.paper_only = (setup.option("open") == 0).then(why);
        Ok(job)
    }
}

#[test]
fn what_is_for_paper_only_is_not_saved() {
    let mut config = Config::new(false, "Report");
    config.extras.push(Extra {
        id: "open",
        label: ("Without the password", "دون كلمة المرور"),
        choices: Vec::new(),
    });
    let printers = Fake {
        printers: office(),
        ..Fake::default()
    };
    let bed = bed(config, Locked, printers);
    let to = std::env::temp_dir().join(format!("maktab-locked-{}.pdf", std::process::id()));
    let view = bed.ready();
    assert!(view.can_print && !view.can_save && !view.failed);
    let why = "The PDF would be open.";
    assert_eq!((view.notes.as_str(), view.paper_only.as_str()), (why, why));
    assert_eq!(view.message, "");
    bed.session.save(to.clone());
    let view = bed.until("told", |v| v.failed);
    assert_eq!(
        view.message, "The PDF was not saved.",
        "again would not help"
    );

    // Nothing changes until the other pages are there.
    bed.session.choose("paper", 3);
    let view = bed.session.view();
    if view.busy {
        assert_eq!((view.notes.as_str(), view.can_save), (why, false));
        assert_eq!(
            (view.message.as_str(), view.failed),
            ("Preparing pages…", false)
        );
    }
    bed.ready();
    bed.session.switch("open", true);
    let view = bed.until("open", |v| !v.busy && v.can_save);
    assert_eq!((view.notes, view.paper_only), Default::default());
    // Asked for at once after the choice was taken back.
    bed.session.switch("open", false);
    bed.session.save(to.clone());
    bed.until("told again", |v| v.failed && !v.busy);
    assert!(!to.exists());

    bed.session.switch("open", true);
    bed.until("open again", |v| v.can_save);
    bed.session.save(to.clone());
    bed.until("saved", |v| v.outcome == Outcome::Saved(to.clone()));
    std::fs::remove_file(to).unwrap();
}

/// Looks closely only when it may, and finds something on the pages from the
/// second one on.
struct Closer {
    may: Arc<AtomicBool>,
    asked: Arc<Mutex<Vec<usize>>>,
}
impl Source for Closer {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        Report.build(setup, cancel)
    }
    fn look(&self, setup: &Setup, sheet: usize, cancel: &Cancel, tell: &Tell<'_>) -> Result<()> {
        self.asked.lock().unwrap().push(sheet);
        while !self.may.load(Ordering::Relaxed) {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        let found = ("Page 2 has a broken picture.", "في الصفحة 2 صورة تالفة.");
        if setup.pages != "1" {
            tell(vec![(found.0.into(), found.1.into())]);
        }
        Ok(())
    }
}

fn closer(arabic: bool) -> (Bed, Arc<AtomicBool>, Arc<Mutex<Vec<usize>>>) {
    let (may, asked) = (Arc::new(AtomicBool::new(false)), Arc::default());
    let source = Closer {
        may: may.clone(),
        asked: Arc::clone(&asked),
    };
    let printers = Fake {
        printers: office(),
        ..Fake::default()
    };
    let bed = bed(Config::new(arabic, "Report"), source, printers);
    (bed, may, asked)
}

const BROKEN: &str = "Page 2 has a broken picture.";

/// Looks at its own window when it is asked to look at the pages.
#[derive(Default)]
struct Order {
    build: AtomicBool,
    window: OnceLock<Weak<Session>>,
    /// For each look, whether the preview of its pages was there.
    drawn: Mutex<Vec<bool>>,
}
struct Ordered(Arc<Order>);
impl Source for Ordered {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        while !self.0.build.load(Ordering::Relaxed) {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        Report.build(setup, cancel)
    }
    fn look(&self, _: &Setup, _: usize, _: &Cancel, _: &Tell<'_>) -> Result<()> {
        let window = self.0.window.get().and_then(Weak::upgrade);
        let view = window.map(|window| window.view());
        let drawn = view.is_some_and(|v| v.preview.is_some() && !v.busy);
        self.0.drawn.lock().unwrap().push(drawn);
        Ok(())
    }
}

/// The preview does not wait for it, and the note comes by itself.
#[test]
fn a_closer_look_comes_after_the_preview() {
    let order = Arc::new(Order::default());
    let printers = Fake {
        printers: office(),
        ..Fake::default()
    };
    let config = Config::new(false, "Report");
    let bed = bed(config, Ordered(order.clone()), printers);
    order.window.set(Arc::downgrade(&bed.session)).unwrap();
    bed.session.resize(400, 400);
    order.build.store(true, Ordering::Relaxed);
    for (looks, paper) in [(1, 3), (2, 1)] {
        bed.until("looked", |_| order.drawn.lock().unwrap().len() == looks);
        bed.session.choose("paper", paper);
    }
    bed.until("looked", |_| order.drawn.lock().unwrap().len() == 3);
    assert_eq!(*order.drawn.lock().unwrap(), [true; 3]);

    let (bed, may, asked) = closer(false);
    bed.session.resize(400, 400);
    let view = bed.until("drawn", |v| v.preview.is_some() && !v.busy);
    assert!(view.can_save && !view.failed && view.notes.is_empty());
    may.store(true, Ordering::Relaxed);
    let view = bed.until("told", |v| !v.notes.is_empty());
    assert_eq!((view.notes.as_str(), view.failed), (BROKEN, true));
    assert!(view.message.starts_with("Some parts") && !view.message.contains("again"));
    // It is known now, so nothing is held back.
    bed.until("ready", |v| v.can_print);
    std::thread::sleep(Duration::from_millis(800));
    bed.session.print();
    bed.until("printed", |v| v.outcome == Outcome::Printed);
    // Other pages have nothing to tell, and it begins at the sheet on screen.
    bed.session.go_to(2);
    bed.session.write("copies", "2");
    bed.session.choose("paper", 3);
    bed.until("told again", |v| {
        asked.lock().unwrap().last() == Some(&2) && !v.notes.is_empty()
    });
    // The note goes with its pages, also before the new ones are looked at.
    may.store(false, Ordering::Relaxed);
    bed.session.write("pages", "1");
    let view = bed.until("one page", |v| !v.busy && v.pages == 1);
    assert_eq!((view.notes.as_str(), view.failed), ("", false));
}

/// What was asked for before that is done only after the user could read it.
#[test]
fn a_closer_look_is_told_before_printing_and_saving() {
    let to = std::env::temp_dir().join(format!("maktab-closer-{}.pdf", std::process::id()));
    for in_arabic in [false, true] {
        // Printing.
        let (bed, may, _) = closer(in_arabic);
        bed.ready();
        bed.session.print();
        let view = bed.until("checking", |v| v.printing && !v.message.contains("Sending"));
        assert_eq!(arabic(&view.message), in_arabic);
        assert!(view.checking && bed.printers.jobs.lock().unwrap().is_empty());
        may.store(true, Ordering::Relaxed);
        let view = bed.until("held", |v| !v.printing);
        assert!(view.print_held && !view.save_held);
        assert!(view.failed && view.can_print && view.outcome == Outcome::None);
        assert!(!view.notes.is_empty() && arabic(&view.message) == in_arabic);
        assert!(
            in_arabic
                || view
                    .message
                    .ends_with("To print anyway, click Print again.")
        );
        assert!(!view.checking);
        assert!(bed.printers.jobs.lock().unwrap().is_empty());
        std::thread::sleep(Duration::from_millis(800));
        bed.session.print();
        bed.until("printed", |v| v.outcome == Outcome::Printed);
        assert_eq!(bed.printers.jobs.lock().unwrap().len(), 1);

        // Saving, with the end of the look before or after the place is known.
        for early in [false, true] {
            let (bed, may, _) = closer(in_arabic);
            bed.ready();
            bed.session.choosing();
            if early {
                may.store(true, Ordering::Relaxed);
                bed.until("told", |v| !v.notes.is_empty());
            }
            bed.session.save(to.clone());
            may.store(true, Ordering::Relaxed);
            let view = bed.until("held", |v| !v.saving);
            assert!(view.failed && view.can_save && !view.notes.is_empty());
            assert!(view.save_held && !view.print_held);
            assert_eq!(bed.session.held_place().as_ref(), Some(&to));
            assert!(
                in_arabic
                    || view
                        .message
                        .ends_with("To save it anyway, click Save as PDF again.")
            );
            assert!(!to.exists());
            bed.session.choosing();
            bed.session.save(to.clone());
            bed.until("saved", |v| v.outcome == Outcome::Saved(to.clone()));
            std::fs::remove_file(&to).unwrap();
        }
    }
}

/// The second click of a double-click is no answer to what appeared after the
/// first one, and neither is a click that was on its way before the first note.
#[test]
fn a_click_on_its_way_confirms_nothing() {
    for asked in [false, true] {
        in_time(|| {
            let (bed, may, _) = closer(false);
            bed.ready();
            if asked {
                bed.session.print();
                bed.until("waiting", |v| v.checking);
            }
            let start = Instant::now();
            may.store(true, Ordering::Relaxed);
            bed.until("told", |v| v.notes.contains(BROKEN) && !v.printing);
            bed.session.print();
            let printing = bed.session.printing();
            if !at_once(start) {
                return false;
            }
            assert!(!printing && bed.printers.jobs.lock().unwrap().is_empty());
            true
        });
    }
}

/// Stopping while it still looks prints nothing, and pages without anything to
/// tell are printed without another question.
#[test]
fn a_closer_look_can_be_stopped() {
    let (bed, may, _) = closer(false);
    bed.ready();
    bed.session.print();
    assert_eq!(bed.session.stop(), Some(Outcome::None));
    let view = bed.until("stopped", |v| !v.printing);
    assert!(view.can_print);
    bed.session.write("pages", "1");
    bed.session.print();
    may.store(true, Ordering::Relaxed);
    bed.until("printed", |v| v.outcome == Outcome::Printed);
    assert_eq!(bed.printers.jobs.lock().unwrap().len(), 1);
}

/// Another document gets nothing of it, and nothing goes on in the background.
#[test]
fn a_closer_look_ends_with_its_window() {
    let (first, may, asked) = closer(false);
    let end = Instant::now() + Duration::from_secs(60);
    while asked.lock().unwrap().is_empty() {
        assert!(Instant::now() < end, "never asked");
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(first);
    // The document is let go: only this test knows of the switch.
    while Arc::strong_count(&may) > 1 {
        assert!(Instant::now() < end, "still looking");
        std::thread::sleep(Duration::from_millis(1));
    }
    let printers = Fake {
        printers: office(),
        ..Fake::default()
    };
    let second = bed(Config::new(false, "Other"), Report, printers);
    let view = second.ready();
    assert!(view.notes.is_empty() && !view.failed);
}

/// Fails on a damaged page, or never ends.
struct Unsure(bool);
impl Source for Unsure {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        Report.build(setup, cancel)
    }
    fn look(&self, _: &Setup, _: usize, cancel: &Cancel, _: &Tell<'_>) -> Result<()> {
        assert!(!self.0, "a damaged page");
        loop {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

const NOT_ALL: &str = "Not all pages could be checked. A picture or some text may be missing.";
/// While the look still goes on.
const NOT_YET: &str = "Not all pages are checked yet. A picture or some text may be missing.";

/// A look that fails says so, and only once.
#[test]
fn a_closer_look_that_fails_blocks_nothing() {
    let printers = Fake {
        printers: office(),
        ..Fake::default()
    };
    let bed = bed(Config::new(false, "Report"), Unsure(true), printers);
    bed.ready();
    bed.until("failed", |v| v.notes == NOT_ALL);
    std::thread::sleep(Duration::from_millis(800));
    bed.session.print();
    bed.until("printed", |v| v.outcome == Outcome::Printed);
    // Other choices are not held back for the same reason.
    bed.session.choose("paper", 3);
    bed.session.print();
    bed.until("printed again", |v| v.outcome == Outcome::Printed);
    assert_eq!(bed.printers.jobs.lock().unwrap().len(), 2);
}

/// Printing waits for some seconds at most, and then only once.
#[test]
fn a_closer_look_that_does_not_end_blocks_nothing() {
    for in_arabic in [false, true] {
        let printers = Fake {
            printers: office(),
            ..Fake::default()
        };
        let bed = bed(Config::new(in_arabic, "Report"), Unsure(false), printers);
        bed.ready();
        bed.session.print();
        let view = bed.until("given up", |v| !v.printing);
        assert!(bed.printers.jobs.lock().unwrap().is_empty());
        assert!(view.can_print && view.failed && arabic(&view.notes) == in_arabic);
        if !in_arabic {
            assert_eq!(view.notes, NOT_YET);
            let words = "Nothing was printed yet. To print anyway, click Print again.";
            assert_eq!(view.message, words);
        }
        std::thread::sleep(Duration::from_millis(800));
        let start = Instant::now();
        bed.session.print();
        bed.until("printed", |v| v.outcome == Outcome::Printed);
        assert!(start.elapsed() < Duration::from_secs(8), "waits only once");
        assert_eq!(bed.printers.jobs.lock().unwrap().len(), 1);
    }
}

/// Turning pages and changing the size of the window, which draw the preview
/// again and again, do not make that longer.
#[test]
fn drawing_does_not_stretch_the_wait() {
    let printers = Fake {
        printers: office(),
        ..Fake::default()
    };
    let bed = bed(Config::new(false, "Report"), Unsure(false), printers);
    bed.ready();
    bed.session.print();
    let start = Instant::now();
    for turn in 0.. {
        if !bed.session.printing() {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(40), "still waiting");
        bed.session.resize(600 + turn % 50, 800);
        bed.session.go_to(turn as usize % 3);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(start.elapsed() > Duration::from_secs(8), "it has some time");
    let view = bed.session.view();
    assert!(view.print_held && view.notes == NOT_YET);
}

/// Has nothing to look for, but needs a moment to know that.
struct Quick;
impl Source for Quick {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        Report.build(setup, cancel)
    }
    fn look(&self, _: &Setup, _: usize, _: &Cancel, _: &Tell<'_>) -> Result<()> {
        std::thread::sleep(Duration::from_millis(20));
        Ok(())
    }
}

/// Builds nothing before it may.
struct Gated<S>(Arc<AtomicBool>, S);
impl<S: Source> Source for Gated<S> {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        while !self.0.load(Ordering::Relaxed) {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        self.1.build(setup, cancel)
    }
    fn look(&self, setup: &Setup, sheet: usize, cancel: &Cancel, tell: &Tell<'_>) -> Result<()> {
        self.1.look(setup, sheet, cancel, tell)
    }
}

/// Prints before the pages are built. Gives whether the job came before the
/// preview, and without a word about checking the pages.
fn prints_unnoticed(source: impl Source + 'static) -> bool {
    let printers = Fake {
        printers: office(),
        stuck: true.into(),
        ..Fake::default()
    };
    let gate = Arc::new(AtomicBool::new(false));
    let source = Gated(gate.clone(), source);
    let bed = bed(Config::new(false, "Report"), source, printers);
    bed.until("the printers", |v| v.rows[0].options.len() == 2);
    bed.session.resize(2000, 2000);
    bed.session.print();
    gate.store(true, Ordering::Relaxed);
    let noticed = AtomicBool::new(false);
    let view = bed.until("at the printer", |v| {
        if v.message.contains("Checking") {
            noticed.store(true, Ordering::Relaxed);
        }
        v.printing && !v.checking
    });
    bed.printers.stuck.store(false, Ordering::Relaxed);
    bed.until("printed", |v| v.outcome == Outcome::Printed);
    view.preview.is_none() && !noticed.into_inner()
}

/// An app without anything to look for does not wait for the preview when the
/// user prints before the pages are built.
#[test]
fn a_look_that_ends_at_once_is_not_noticed() {
    in_time(|| prints_unnoticed(Report));
    in_time(|| prints_unnoticed(Quick));
}

/// Builds and looks step by step, as the test lets it.
#[derive(Default)]
struct Steps {
    build: AtomicBool,
    /// How many looks may tell their part, and end.
    parts: AtomicUsize,
    end: AtomicBool,
    /// It ends with an error.
    fail: AtomicBool,
    /// Does not find anything.
    clean: bool,
    looks: AtomicUsize,
    /// The most looks at the same time.
    most: AtomicUsize,
    /// Ends only when it may, whatever `cancel` says.
    deaf: bool,
    /// The pages are for paper only.
    paper: bool,
}
struct Stepped(Arc<Steps>);
impl Source for Stepped {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        while !self.0.build.load(Ordering::Relaxed) {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut job = Report.build(setup, cancel)?;
        let why = || ("Only for paper.".into(), "للورق فقط.".into());
        job.paper_only = self.0.paper.then(why);
        Ok(job)
    }
    fn look(&self, _: &Setup, _: usize, cancel: &Cancel, tell: &Tell<'_>) -> Result<()> {
        let steps = &self.0;
        let now = steps.looks.fetch_add(1, Ordering::SeqCst) + 1;
        steps.most.fetch_max(now, Ordering::SeqCst);
        let mut told = 0;
        while !steps.end.load(Ordering::Relaxed) && (steps.deaf || !cancel.is_cancelled()) {
            let parts = steps.parts.load(Ordering::Relaxed);
            if parts > told && !steps.clean {
                told = parts;
                let pages: Vec<_> = (1..=told).map(|page| page.to_string()).collect();
                let pages = pages.join(", ");
                tell(vec![(
                    format!("Pages: {pages}."),
                    format!("صفحات: {pages}."),
                )]);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        steps.looks.fetch_sub(1, Ordering::SeqCst);
        if steps.fail.load(Ordering::Relaxed) {
            return Err(Error::Document("a damaged page".into()));
        }
        cancel.check()
    }
}

fn stepped(steps: Steps) -> (Bed, Arc<Steps>) {
    let steps = Arc::new(steps);
    let printers = Fake {
        printers: office(),
        ..Fake::default()
    };
    let source = Stepped(steps.clone());
    (bed(Config::new(false, "Report"), source, printers), steps)
}

/// Save as PDF can be asked for while the pages are still built, at first and
/// after every choice. What is found before the place is known is told.
#[test]
fn saving_before_the_pages_are_built_is_told_too() {
    let to = std::env::temp_dir().join(format!("maktab-early-{}.pdf", std::process::id()));
    for again in [false, true] {
        let (bed, steps) = stepped(Steps::default());
        if again {
            // These have nothing to tell.
            steps.build.store(true, Ordering::Relaxed);
            steps.end.store(true, Ordering::Relaxed);
            bed.ready();
            bed.session.print();
            bed.until("checked", |v| v.outcome == Outcome::Printed);
            steps.end.store(false, Ordering::Relaxed);
            steps.build.store(false, Ordering::Relaxed);
            bed.session.choose("paper", 3);
        }
        bed.session.choosing();
        steps.parts.store(1, Ordering::Relaxed);
        steps.build.store(true, Ordering::Relaxed);
        bed.until("told", |v| v.notes == "Pages: 1.");
        steps.end.store(true, Ordering::Relaxed);
        bed.session.save(to.clone());
        let view = bed.until("held", |v| !v.saving);
        assert!(view.message.contains("The PDF was not saved yet."));
        assert!(!to.exists());
        bed.session.choosing();
        bed.session.save(to.clone());
        bed.until("saved", |v| v.outcome == Outcome::Saved(to.clone()));
        std::fs::remove_file(&to).unwrap();
    }
}

/// Each finding is shown while the look goes on. Asking again prints, whatever
/// it finds after that.
#[test]
fn findings_are_told_one_by_one() {
    let (bed, steps) = stepped(Steps {
        build: true.into(),
        ..Steps::default()
    });
    bed.ready();
    steps.parts.store(1, Ordering::Relaxed);
    bed.until("first", |v| v.notes == "Pages: 1.");
    std::thread::sleep(Duration::from_millis(800));
    bed.session.print();
    bed.until("waiting", |v| v.checking);
    steps.parts.store(2, Ordering::Relaxed);
    let view = bed.until("held", |v| !v.printing);
    assert_eq!(view.notes, format!("Pages: 1, 2. {NOT_YET}"));
    // More of them do not keep the button from working.
    for parts in 3..=6 {
        std::thread::sleep(Duration::from_millis(200));
        steps.parts.store(parts, Ordering::Relaxed);
    }
    std::thread::sleep(Duration::from_millis(50));
    bed.session.print();
    bed.until("printed", |v| v.outcome == Outcome::Printed);
    assert_eq!(bed.printers.jobs.lock().unwrap().len(), 1);
}

/// A later note that appeared just before the click was not read either. The
/// job is held back for it, but only once.
#[test]
fn a_note_just_before_the_click_is_told_first() {
    in_time(|| {
        let (bed, steps) = stepped(Steps {
            build: true.into(),
            ..Steps::default()
        });
        bed.ready();
        steps.parts.store(1, Ordering::Relaxed);
        bed.until("first", |v| v.notes == "Pages: 1.");
        std::thread::sleep(Duration::from_millis(800));
        let start = Instant::now();
        steps.parts.store(2, Ordering::Relaxed);
        bed.until("second", |v| v.notes == "Pages: 1, 2.");
        bed.session.print();
        let view = bed.session.view();
        if !at_once(start) {
            return false;
        }
        assert!(!view.printing && view.print_held && view.can_print);
        assert!(view.message.contains("Nothing was printed yet."));
        assert_eq!(view.notes, format!("Pages: 1, 2. {NOT_YET}"));
        assert!(bed.printers.jobs.lock().unwrap().is_empty());
        std::thread::sleep(Duration::from_millis(800));
        steps.parts.store(3, Ordering::Relaxed);
        bed.until("third", |v| v.notes.starts_with("Pages: 1, 2, 3."));
        bed.session.print();
        bed.until("printed", |v| v.outcome == Outcome::Printed);
        assert_eq!(bed.printers.jobs.lock().unwrap().len(), 1);
        true
    });
}

/// Quick choices never have more than one look at work, also when it does not
/// stop at once. A look that ends late and well takes its warning back, but not
/// that nothing was printed.
#[test]
fn one_look_at_a_time() {
    let (bed, steps) = stepped(Steps {
        build: true.into(),
        deaf: true,
        clean: true,
        ..Steps::default()
    });
    for paper in [1, 2, 3, 4] {
        bed.session.choose("paper", paper);
        bed.ready();
    }
    assert_eq!(steps.most.load(Ordering::SeqCst), 1);
    bed.session.print();
    let view = bed.until("given up", |v| !v.printing);
    assert_eq!(view.notes, NOT_YET);
    assert!(view.message.starts_with("Nothing was printed yet."));
    steps.end.store(true, Ordering::Relaxed);
    let view = bed.until("checked", |v| v.notes.is_empty());
    let words = "Nothing was printed yet. Click Print again.";
    assert_eq!((view.message.as_str(), view.failed), (words, true));
    assert!(view.print_held && view.can_print);
    assert_eq!(steps.most.load(Ordering::SeqCst), 1);
    assert!(bed.printers.jobs.lock().unwrap().is_empty());
    bed.session.print();
    let view = bed.until("printed", |v| v.outcome == Outcome::Printed);
    assert_eq!(
        (view.message.as_str(), view.print_held),
        ("Sent to the printer.", false)
    );
}

/// The same for saving, in both languages, until the user does something.
#[test]
fn a_good_end_does_not_hide_that_nothing_was_saved() {
    let to = std::env::temp_dir().join(format!("maktab-good-{}.pdf", std::process::id()));
    let (bed, steps) = stepped(Steps {
        build: true.into(),
        clean: true,
        ..Steps::default()
    });
    bed.ready();
    bed.session.choosing();
    bed.session.save(to.clone());
    let view = bed.until("given up", |v| !v.saving);
    assert_eq!(view.notes, NOT_YET);
    steps.end.store(true, Ordering::Relaxed);
    let view = bed.until("checked", |v| v.notes.is_empty());
    let words = "The PDF was not saved yet. Click Save as PDF again.";
    assert_eq!((view.message.as_str(), view.failed), (words, true));
    assert!(view.save_held && !to.exists());
    // Another page is no answer.
    bed.session.go_to(1);
    bed.session.speak(true);
    let view = bed.session.view();
    assert!(arabic(&view.message) && view.message.contains("PDF"));
    assert_eq!(bed.session.held_place(), Some(to.clone()));
    // Another choice is one, and so is asking again.
    bed.session.write("copies", "2");
    let view = bed.session.view();
    assert!(view.message.is_empty() && !view.save_held);
    assert_eq!(bed.session.held_place(), None);
    bed.session.choosing();
    bed.session.save(to.clone());
    bed.until("saved", |v| v.outcome == Outcome::Saved(to.clone()));
    std::fs::remove_file(to).unwrap();
}

/// What is found while the user looks for a place is told before the PDF is
/// saved, and so is what appeared only just before the click. Asked again, it
/// saves, whatever is found after that.
#[test]
fn what_is_found_while_a_place_is_chosen_is_always_told() {
    let to = std::env::temp_dir().join(format!("maktab-later-{}.pdf", std::process::id()));
    for just_before in [false, true] {
        in_time(|| {
            let (bed, steps) = stepped(Steps {
                build: true.into(),
                ..Steps::default()
            });
            bed.ready();
            if !just_before {
                bed.session.choosing();
            }
            let start = Instant::now();
            steps.parts.store(1, Ordering::Relaxed);
            bed.until("found", |v| v.notes == "Pages: 1.");
            if just_before {
                bed.session.choosing();
                if !at_once(start) {
                    return false;
                }
            }
            bed.session.save(to.clone());
            let view = bed.session.view();
            assert!(!view.saving && view.message.contains("The PDF was not saved yet."));
            assert_eq!(view.notes, format!("Pages: 1. {NOT_YET}"));
            assert!(!to.exists());
            bed.session.choosing();
            steps.parts.store(2, Ordering::Relaxed);
            bed.until("more", |v| v.notes.starts_with("Pages: 1, 2."));
            bed.session.save(to.clone());
            bed.until("saved", |v| v.outcome == Outcome::Saved(to.clone()));
            std::fs::remove_file(&to).unwrap();
            true
        });
    }
}

/// A warning that was taken back is news again when the next look fails.
#[test]
fn a_look_that_fails_later_is_told_again() {
    let (bed, steps) = stepped(Steps {
        build: true.into(),
        ..Steps::default()
    });
    bed.ready();
    bed.session.print();
    bed.until("waiting", |v| v.checking);
    steps.parts.store(1, Ordering::Relaxed);
    bed.until("held", |v| !v.printing && v.notes.ends_with(NOT_YET));
    steps.end.store(true, Ordering::Relaxed);
    bed.until("checked", |v| v.notes == "Pages: 1.");
    steps.end.store(false, Ordering::Relaxed);
    steps.fail.store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(800));
    bed.session.choose("paper", 3);
    bed.session.print();
    bed.until("waiting again", |v| v.checking);
    steps.end.store(true, Ordering::Relaxed);
    let view = bed.until("held again", |v| !v.printing);
    assert!(view.notes.ends_with(NOT_ALL));
    assert!(view.message.contains("Nothing was printed yet."));
    assert!(bed.printers.jobs.lock().unwrap().is_empty());
}

/// A PDF that must not be saved is refused at once, and printing waits for the
/// look all the same.
#[test]
fn a_refused_pdf_does_not_skip_the_look() {
    let to = std::env::temp_dir().join(format!("maktab-refused-{}.pdf", std::process::id()));
    let (bed, steps) = stepped(Steps {
        paper: true,
        ..Steps::default()
    });
    bed.until("the printers", |v| v.rows[0].options.len() == 2);
    bed.session.save(to.clone());
    assert!(bed.session.saving());
    steps.build.store(true, Ordering::Relaxed);
    let view = bed.until("refused", |v| !v.saving);
    assert_eq!(view.message, "The PDF was not saved.");
    bed.ready();
    bed.session.print();
    bed.until("waiting", |v| v.checking);
    steps.parts.store(1, Ordering::Relaxed);
    bed.until("held", |v| !v.printing);
    assert!(!to.exists() && bed.printers.jobs.lock().unwrap().is_empty());
}
