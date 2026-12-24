// SPDX-License-Identifier: MPL-2.0
//! CUPS as this crate talks to it, with stand-ins for its commands.
#![cfg(unix)]
mod sample;

use maktab_print::preview::Preview;
use maktab_print::setup::Paper;
use maktab_print::system::cups::Cups;
use maktab_print::system::{JobOptions, Sides};
use maktab_print::{Cancel, Error, Setup, Source};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// One test at a time: a script that is still open for writing in a process
/// another test starts cannot be run.
static ALONE: Mutex<()> = Mutex::new(());

fn command(folder: &Path, name: &str, script: &str) {
    let path = folder.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn lists_printers_and_hands_over_the_pdf() {
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let folder = tempfile::tempdir().unwrap();
    let at = folder.path();
    command(
        at,
        "lpstat",
        r#"case "$1" in -e) printf 'Office_Laser\nPhoto\n';; -d) echo 'system default destination: Photo';; esac"#,
    );
    command(
        at,
        "lpoptions",
        r#"case "$2" in Photo) printf 'Duplex/2-Sided: *None\nColorModel/Color: Gray *RGB\n';; *) printf 'PageSize/Media Size: Letter *A4\nDuplex/2-Sided: *None DuplexNoTumble\nColorModel/Color: *Gray\n';; esac"#,
    );
    command(
        at,
        "lp",
        r#"here=$(dirname "$0"); printf '%s\n' "$@" > "$here/told"; cat > "$here/got.pdf""#,
    );
    let cups = Cups::in_folder(at);
    let printers = cups.printers().unwrap();
    assert_eq!(printers.len(), 2);
    assert_eq!(printers[0].title, "Office Laser");
    assert!(!printers[0].default && printers[1].default);
    let known = cups.ask(&printers[0]);
    assert!(known.duplex && !known.color && known.title == "Office Laser");
    let known = cups.ask(&printers[1]);
    assert!(!known.duplex && known.color && known.default);

    let job = sample::Report
        .build(&Setup::default(), &Cancel::default())
        .unwrap();
    let options = JobOptions {
        printer: "Office_Laser".into(),
        title: "تقرير".into(),
        copies: 2,
        sides: Sides::ShortEdge,
        color: false,
        output: None,
    };
    cups.print(&job, &options, &Cancel::default()).unwrap();
    assert_eq!(std::fs::read(at.join("got.pdf")).unwrap(), job.pdf);
    let told = std::fs::read_to_string(at.join("told")).unwrap();
    for part in [
        "Office_Laser",
        "2",
        "تقرير",
        "media=A4",
        "sides=two-sided-short-edge",
    ] {
        assert!(told.lines().any(|l| l == part), "{part} in {told}");
    }
    // No file: one could stay behind for others to read.
    assert_eq!(told.lines().last(), Some("print-scaling=none"));

    // Sheets of A3 become as large as the paper this printer has.
    let setup = Setup {
        paper: Paper::A3,
        ..Setup::default()
    };
    let large = sample::Report.build(&setup, &Cancel::default()).unwrap();
    cups.print(&large, &options, &Cancel::default()).unwrap();
    let got = std::fs::read(at.join("got.pdf")).unwrap();
    let pdf = Preview::open(Arc::new(got.clone())).unwrap();
    assert_eq!(pdf.count(), large.sheets.len());
    for page in 0..pdf.count() {
        let (w, h) = pdf.size(page).unwrap();
        let is_a4 = (w - 595.3).abs() < 1. && (h - 841.9).abs() < 1.;
        assert!(is_a4, "{w} x {h}");
    }
    // Other programs read it later in CI.
    if let Some(folder) = std::env::var_os("MAKTAB_PRINT_OUT") {
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(Path::new(&folder).join("fitted.pdf"), got).unwrap();
    }

    command(at, "lp", "echo 'lp: The printer is gone.' >&2; exit 1");
    assert_eq!(
        cups.print(&job, &options, &Cancel::default()),
        Err(Error::Printer("lp: The printer is gone.".into()))
    );
}

#[test]
fn a_queue_that_does_not_move_can_be_left() {
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let folder = tempfile::tempdir().unwrap();
    command(folder.path(), "lpoptions", "");
    command(folder.path(), "lp", "exec sleep 60");
    let job = sample::Report
        .build(&Setup::default(), &Cancel::default())
        .unwrap();
    let options = JobOptions {
        printer: "Stuck".into(),
        title: String::new(),
        copies: 1,
        sides: Sides::One,
        color: true,
        output: None,
    };
    let (cancel, start) = (Cancel::default(), Instant::now());
    let later = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        later.cancel();
    });
    let result = Cups::in_folder(folder.path()).print(&job, &options, &cancel);
    assert_eq!(result, Err(Error::Cancelled));
    assert!(start.elapsed() < Duration::from_secs(30));
}

#[test]
fn without_cups_there_are_no_printers() {
    let folder = tempfile::tempdir().unwrap();
    assert_eq!(Cups::in_folder(folder.path()).printers(), Ok(Vec::new()));
}
