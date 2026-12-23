// SPDX-License-Identifier: MPL-2.0
//! The real way to a printer. Runs only where `MAKTAB_TEST_PRINTER` names a
//! printer that writes files, which CI sets up; elsewhere it does nothing, so
//! that a test never uses anyone's paper.
mod sample;

use maktab_print::system::{self, JobOptions, Sides};
use maktab_print::{Cancel, Setup, Source};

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
    let job = sample::Report { rtl: true }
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

#[test]
fn an_unknown_printer_is_an_error() {
    if std::env::var_os("MAKTAB_TEST_PRINTER").is_none() {
        return;
    }
    let job = sample::Report { rtl: true }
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
