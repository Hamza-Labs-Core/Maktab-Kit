// SPDX-License-Identifier: MPL-2.0
//! The real way to a printer. Runs only where `MAKTAB_TEST_PRINTER` names a
//! printer that writes files, which CI sets up; elsewhere it does nothing, so
//! that a test never uses anyone's paper.
mod sample;

use maktab_print::pdf::{Paint, Writer};
use maktab_print::system::{self, JobOptions, Printer, Sides};
use maktab_print::{Cancel, Info, Printout, Setup, Source};

#[test]
fn prints_on_the_test_printer() {
    let Ok(printer) = std::env::var("MAKTAB_TEST_PRINTER") else {
        eprintln!("skipped: no test printer");
        return;
    };
    let printers = system::printers().unwrap();
    assert!(
        printers.iter().any(|p| p.name == printer),
        "{printer} in {printers:?}"
    );
    // "Microsoft Print to PDF" asks for a file. CUPS does not say.
    let makes_files = |name: &str| {
        system::makes_files(&Printer {
            name: name.into(),
            ..Printer::default()
        })
    };
    assert_eq!(makes_files(&printer), cfg!(windows));
    assert!(!makes_files("Maktab no such printer"));
    let job = sample::Report
        .build(&Setup::default(), &Cancel::default())
        .unwrap();
    let output = std::env::var_os("MAKTAB_TEST_PRINTER_OUT").map(std::path::PathBuf::from);
    let options = JobOptions {
        printer,
        title: "Maktab تقرير".into(),
        copies: 2,
        sides: Sides::One,
        color: true,
        output,
    };
    system::print(&job, &options, &Cancel::default()).unwrap();
}

/// A4, A3 and A4 on its side, each with a frame along its four edges, which
/// `.github/scripts/check_frames.py` looks for in what came out.
fn framed() -> Printout {
    let sheets: Vec<(f32, f32)> = vec![(595.28, 841.89), (841.89, 1190.55), (841.89, 595.28)];
    let mut writer = Writer::new(&Info::default());
    let ink = Paint::Solid([0, 0, 0, 255]);
    for &(w, h) in &sheets {
        // Inside what a printer can reach, on A3 also once it is smaller.
        let edge = if w.max(h) > 1000. { 64. } else { 44. };
        writer
            .page((w, h), |canvas| {
                let (across, down) = (w - 2. * edge, h - 2. * edge);
                canvas.fill_rect(edge, edge, across, 6., &ink);
                canvas.fill_rect(edge, h - edge - 6., across, 6., &ink);
                canvas.fill_rect(edge, edge, 6., down, &ink);
                canvas.fill_rect(w - edge - 6., edge, 6., down, &ink);
                Ok(())
            })
            .unwrap();
    }
    Printout {
        pdf: writer.finish().unwrap(),
        sheets,
        ..Printout::default()
    }
}

#[test]
fn prints_sheets_of_different_sizes() {
    let Ok(printer) = std::env::var("MAKTAB_TEST_PRINTER_MIXED") else {
        eprintln!("skipped: no test printer");
        return;
    };
    let output = std::env::var_os("MAKTAB_TEST_PRINTER_MIXED_OUT").map(std::path::PathBuf::from);
    let options = JobOptions {
        printer,
        title: "Maktab A4 A3".into(),
        copies: 1,
        sides: Sides::One,
        color: true,
        output,
    };
    let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = told.clone();
    let cancel = Cancel::default().telling(move |at, all| log.lock().unwrap().push((at, all)));
    system::print(&framed(), &options, &cancel).unwrap();
    if cfg!(windows) {
        assert_eq!(*told.lock().unwrap(), [(1, 3), (2, 3), (3, 3)]);
    }
}

#[test]
fn an_unknown_printer_is_an_error() {
    if std::env::var_os("MAKTAB_TEST_PRINTER").is_none() {
        return;
    }
    let job = sample::Report
        .build(&Setup::default(), &Cancel::default())
        .unwrap();
    let options = JobOptions {
        printer: "Maktab no such printer".into(),
        title: String::new(),
        copies: 1,
        sides: Sides::One,
        color: true,
        output: None,
    };
    assert!(matches!(
        system::print(&job, &options, &Cancel::default()),
        Err(maktab_print::Error::Printer(_))
    ));
}
