// SPDX-License-Identifier: MPL-2.0
//! What the window tells when printing or saving ends in another way than the
//! user meant it to: stopped, refused, or too late.
mod sample;

use maktab_print::session::{Config, Extra, Outcome, Printers, Session, View};
use maktab_print::system::{JobOptions, Printer};
use maktab_print::{Cancel, Error, Printout, Result, Setup, Source};
use sample::Report;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Keeps a job for as long as `busy`, whoever cancels it, and then answers.
struct Stubborn {
    began: AtomicBool,
    busy: AtomicBool,
    answer: Result<()>,
}

impl Printers for Stubborn {
    fn list(&self) -> Result<Vec<Printer>> {
        Ok(vec![Printer {
            name: "Office".into(),
            title: "Office".into(),
            ..Printer::default()
        }])
    }
    fn one_paper(&self) -> bool {
        true
    }
    fn print(&self, _: &Printout, _: &JobOptions, _: &Cancel) -> Result<()> {
        self.began.store(true, Ordering::Relaxed);
        while self.busy.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.answer.clone()
    }
}

/// With `never` on, a document that is only ready once it is cancelled. With
/// `second`, its second sheet has that size.
#[derive(Default)]
struct Paper {
    second: Option<(f32, f32)>,
}
impl Source for Paper {
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout> {
        while setup.option("never") == 1 {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut job = Report.build(setup, cancel)?;
        if let Some(size) = self.second {
            job.sheets[1] = size;
        }
        Ok(job)
    }
}

struct Bed {
    session: Session,
    printer: Arc<Stubborn>,
}

fn bed(arabic: bool, busy: bool, answer: Result<()>, source: Paper) -> Bed {
    let printer = Arc::new(Stubborn {
        began: AtomicBool::new(false),
        busy: AtomicBool::new(busy),
        answer,
    });
    let mut config = Config::new(arabic, "Report");
    config.extras.push(Extra {
        id: "never",
        label: ("Never", "أبدًا"),
        choices: Vec::new(),
    });
    let session = Session::open(config, Arc::new(source), printer.clone(), || {});
    let bed = Bed { session, printer };
    bed.until("ready", |v| !v.busy && v.can_print);
    bed
}

fn wait(what: &str, ready: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < end, "never {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Bed {
    fn until(&self, what: &str, ready: impl Fn(&View) -> bool) -> View {
        wait(what, || ready(&self.session.view()));
        self.session.view()
    }
    fn print(&self) {
        self.session.print();
        wait("begun", || self.printer.began.load(Ordering::Relaxed));
    }
    fn release(&self) {
        self.printer.busy.store(false, Ordering::Relaxed);
    }
}

#[test]
fn a_pdf_that_waits_for_the_last_choice_counts_as_work() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("a.pdf");
    let bed = bed(false, false, Ok(()), Paper::default());
    bed.session.choose("paper", 2);
    bed.session.save(path.clone());
    bed.until("saved", |v| v.outcome == Outcome::Saved(path.clone()));
    assert!(!bed.session.busy_with_action());

    let late = folder.path().join("b.pdf");
    bed.session.switch("never", true);
    bed.session.save(late.clone());
    assert!(bed.session.busy_with_action() && bed.session.saving());
    assert!(!bed.session.printing() && bed.session.view().saving);
    assert_eq!(bed.session.stop(), Some(Outcome::None));
    assert!(!bed.session.busy_with_action());
    bed.session.switch("never", false);
    bed.until("ready again", |v| !v.busy);
    assert!(!late.exists());
}

#[test]
fn a_job_that_ended_is_not_stopped() {
    let stopped = bed(false, true, Ok(()), Paper::default());
    stopped.print();
    assert_eq!(stopped.session.stop(), Some(Outcome::Stopped));
    // The printer took it all the same, and that is known now.
    stopped.release();
    stopped.until("printed", |v| v.outcome == Outcome::Printed);
    assert_eq!(stopped.session.stop(), Some(Outcome::Printed));

    let refused = Err(Error::Printer("Out of paper".into()));
    let bed = bed(false, false, refused, Paper::default());
    bed.print();
    let view = bed.until("failed", |v| v.failed);
    assert_eq!(bed.session.stop(), None, "the window has to tell this");
    assert!(view.message.ends_with("Out of paper"));
}

#[test]
fn a_job_cancelled_in_the_queue_is_told() {
    for (arabic, message) in [(false, "Printing was canceled."), (true, "أُلغيت الطباعة.")]
    {
        let bed = bed(arabic, false, Err(Error::Cancelled), Paper::default());
        bed.print();
        let view = bed.until("told", |v| v.message == message);
        assert!(!view.failed && view.can_print);
        assert_eq!(view.outcome, Outcome::None);
    }
}

#[test]
fn a_pdf_that_cannot_be_saved_now_is_told() {
    const MISSED: &str = "The PDF was not saved. Save it again.";
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("a.pdf");
    let bed = bed(false, true, Ok(()), Paper::default());
    // The mistake is known only once the pages are counted.
    bed.session.write("pages", "12");
    bed.session.save(path.clone());
    let view = bed.until("told", |v| v.failed);
    assert_eq!(view.message, MISSED);
    // It is known already.
    bed.session.write("percent", "100");
    bed.session.save(path.clone());
    assert_eq!(bed.session.view().message, MISSED);
    bed.session.write("pages", "");
    let view = bed.until("right again", |v| !v.busy && v.can_save);
    assert_eq!((view.message.as_str(), view.failed), ("", false));

    // The answer comes after a print job has started.
    bed.print();
    bed.session.save(path.clone());
    bed.release();
    let view = bed.until("printed", |v| !v.printing);
    assert_eq!(view.message, format!("Sent to the printer. {MISSED}"));
    assert!(view.failed);
    assert_eq!(view.outcome, Outcome::None, "the window stays to tell it");
    assert!(!path.exists());
    bed.session.save(path.clone());
    bed.until("saved", |v| v.outcome == Outcome::Saved(path.clone()));
}

#[test]
fn says_when_one_paper_is_for_all_pages() {
    let message = |arabic, second| {
        let source = Paper {
            second: Some(second),
        };
        bed(arabic, false, Ok(()), source).session.view().message
    };
    let a3 = (841.89, 1190.55);
    assert_eq!(
        message(false, a3),
        "The printer uses one paper size for all pages. Larger pages become smaller."
    );
    assert!(message(true, a3).contains("مقاس ورق واحدًا"));
    assert_eq!(message(false, (841.89, 595.276)), "", "only turned");
}
