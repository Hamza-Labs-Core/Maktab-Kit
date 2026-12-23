// SPDX-License-Identifier: MPL-2.0
//! CUPS as this crate talks to it, with stand-ins for its commands.
#![cfg(unix)]
mod sample;

use maktab_print::system::cups::Cups;
use maktab_print::system::{JobOptions, Sides};
use maktab_print::{Cancel, Error, Setup, Source};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn command(folder: &Path, name: &str, script: &str) {
    let path = folder.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn lists_printers_and_hands_over_the_pdf() {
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
        r#"case "$2" in Photo) printf 'Duplex/2-Sided: *None\nColorModel/Color: Gray *RGB\n';; *) printf 'Duplex/2-Sided: *None DuplexNoTumble\nColorModel/Color: *Gray\n';; esac"#,
    );
    command(
        at,
        "lp",
        r#"here=$(dirname "$0"); printf '%s\n' "$@" > "$here/told"; for last; do :; done; cp "$last" "$here/got.pdf"; ls -l "$last" | cut -c1-10 > "$here/mode""#,
    );
    let cups = Cups::in_folder(at);
    let printers = cups.printers().unwrap();
    assert_eq!(printers.len(), 2);
    assert_eq!(printers[0].title, "Office Laser");
    assert!(printers[0].duplex && !printers[0].color && !printers[0].default);
    assert!(!printers[1].duplex && printers[1].color && printers[1].default);

    let job = sample::Report { rtl: true }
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
    // Nobody else reads the document, and it does not stay behind.
    let mode = std::fs::read_to_string(at.join("mode")).unwrap();
    assert_eq!(mode.trim(), "-rw-------");
    assert!(!Path::new(told.lines().last().unwrap()).exists());

    command(at, "lp", "echo 'lp: The printer is gone.' >&2; exit 1");
    assert_eq!(
        cups.print(&job, &options, &Cancel::default()),
        Err(Error::Printer("lp: The printer is gone.".into()))
    );
}

#[test]
fn without_cups_there_are_no_printers() {
    let folder = tempfile::tempdir().unwrap();
    assert_eq!(Cups::in_folder(folder.path()).printers(), Ok(Vec::new()));
}
