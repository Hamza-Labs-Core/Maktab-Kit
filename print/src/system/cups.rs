// SPDX-License-Identifier: MPL-2.0
//! Printing through CUPS, by its own `lp`, `lpstat` and `lpoptions`, which
//! macOS has and Linux installs with the printing system. CUPS takes the PDF
//! as it is, so text and lines stay sharp at the resolution of the printer.
use super::fit::{SLACK, fitted};
use super::region::usual_paper;
use super::{JobOptions, Printer, Sides};
use crate::setup::Paper;
use crate::{Cancel, Error, Printout, Result};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Where the CUPS commands are.
pub struct Cups {
    folder: Option<PathBuf>,
}

impl Cups {
    /// Those of the system.
    pub fn system() -> Self {
        let usual = Path::new("/usr/bin");
        Self {
            folder: usual.join("lp").exists().then(|| usual.to_path_buf()),
        }
    }

    /// Those in another folder, for the tests.
    pub fn in_folder(folder: &Path) -> Self {
        Self {
            folder: Some(folder.to_path_buf()),
        }
    }

    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(match &self.folder {
            Some(folder) => folder.join(name),
            None => PathBuf::from(name),
        });
        // The answers are read, so they have to be in one language.
        command.env("LC_ALL", "C").stdin(Stdio::null());
        command
    }

    fn answer(&self, name: &str, arguments: &[&str]) -> Option<String> {
        let output = self.command(name).args(arguments).output().ok()?;
        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// The printers by name. What each can do is for [`Cups::ask`].
    pub fn printers(&self) -> Result<Vec<Printer>> {
        // No CUPS, or no printer: both are an empty list.
        let Some(names) = self.answer("lpstat", &["-e"]) else {
            return Ok(Vec::new());
        };
        let default = self
            .answer("lpstat", &["-d"])
            .and_then(|answer| Some(answer.split_once(':')?.1.trim().to_string()));
        Ok(names
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| Printer {
                name: name.into(),
                title: name.replace('_', " "),
                default: default.as_deref() == Some(name),
                duplex: false,
                color: true,
            })
            .collect())
    }

    fn choices(&self, printer: &str) -> String {
        self.answer("lpoptions", &["-p", printer, "-l"])
            .unwrap_or_default()
    }

    /// The printer with what it can do.
    pub fn ask(&self, printer: &Printer) -> Printer {
        let (duplex, color) = abilities(&self.choices(&printer.name));
        Printer {
            duplex,
            color,
            ..printer.clone()
        }
    }

    pub fn print(&self, job: &Printout, options: &JobOptions, cancel: &Cancel) -> Result<()> {
        let &first = job.sheets.first().ok_or(Error::NoPages)?;
        cancel.check()?;
        let paper = loaded(&self.choices(&options.printer), first, usual_paper);
        cancel.check()?;
        let fitted = fitted(job, paper.size)?;
        let pdf = fitted.as_deref().unwrap_or(&job.pdf);
        let mut command = self.command("lp");
        command.args(arguments(options, paper.media.as_deref()));
        hand_over(command, pdf, cancel)
    }
}

/// Runs `lp` with the PDF as its input, so that the document is in no file
/// that could stay behind.
fn hand_over(mut lp: Command, pdf: &[u8], cancel: &Cancel) -> Result<()> {
    let failed = |e: std::io::Error| Error::Printer(e.to_string());
    cancel.check()?;
    let mut lp = lp
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    let (input, complaints) = (lp.stdin.take(), lp.stderr.take());
    std::thread::scope(|scope| {
        // Beside the wait: a queue that does not move takes no more, and the
        // user can still cancel. The input closes with the thread.
        scope.spawn(move || {
            // One that gave up says why itself.
            input.map(|mut input| input.write_all(pdf))
        });
        let why = scope.spawn(move || {
            let mut why = Vec::new();
            if let Some(mut complaints) = complaints {
                let _ = complaints.read_to_end(&mut why);
            }
            String::from_utf8_lossy(&why).trim().to_string()
        });
        let status = loop {
            if cancel.is_cancelled() {
                // A job that is not complete is not printed.
                let _ = lp.kill();
                let _ = lp.wait();
                return Err(Error::Cancelled);
            }
            if let Some(status) = lp.try_wait().map_err(failed)? {
                break status;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if status.success() {
            Ok(())
        } else {
            Err(Error::Printer(why.join().unwrap_or_default()))
        }
    })
}

/// The values of the first of these options that `lpoptions -l` lists.
fn values<'a>(choices: &'a str, keys: &[&str]) -> Option<&'a str> {
    choices.lines().find_map(|line| {
        let (key, values) = line.split_once(':')?;
        let key = key.split('/').next()?.trim();
        keys.iter()
            .any(|k| k.eq_ignore_ascii_case(key))
            .then_some(values)
    })
}

/// Whether the options of a printer, as `lpoptions -l` lists them, include
/// both sides and colour. One that says nothing may do both.
fn abilities(choices: &str) -> (bool, bool) {
    let line = |keys: &[&str]| values(choices, keys).map(str::to_ascii_lowercase);
    let duplex = line(&["Duplex", "sides", "EFDuplex", "KD03Duplex"]);
    let color = line(&["ColorModel", "print-color-mode", "ColorMode"]);
    (
        duplex
            .is_none_or(|v| v.contains("tumble") || v.contains("two-sided") || v.contains("edge")),
        color.is_none_or(|v| {
            v.split_whitespace()
                .map(|v| v.trim_start_matches('*'))
                .any(|v| {
                    v.starts_with("rgb") || v.starts_with("cmy") || v == "color" || v == "auto"
                })
        }),
    )
}

/// What `lp` is told.
fn arguments(options: &JobOptions, media: Option<&str>) -> Vec<OsString> {
    let mut out: Vec<OsString> = vec!["-d".into(), options.printer.as_str().into()];
    let copies = options.copies.clamp(1, JobOptions::MAX_COPIES);
    out.extend(["-n".into(), copies.to_string().into()]);
    let title: String = options
        .title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(120)
        .collect();
    out.extend(["-t".into(), title.into()]);
    let mut option = |value: String| out.extend(["-o".into(), value.into()]);
    if let Some(media) = media {
        option(format!("media={media}"));
    }
    option(
        match options.sides {
            Sides::One => "sides=one-sided",
            Sides::LongEdge => "sides=two-sided-long-edge",
            Sides::ShortEdge => "sides=two-sided-short-edge",
        }
        .into(),
    );
    option(
        if options.color {
            "print-color-mode=color"
        } else {
            "print-color-mode=monochrome"
        }
        .into(),
    );
    if copies > 1 {
        option("collate=true".into());
    }
    // No sheet is larger than the paper, and none is scaled with another.
    option("print-scaling=none".into());
    out
}

/// The paper for a job.
#[derive(Debug, PartialEq)]
struct Loaded {
    /// What CUPS calls it. `None` leaves it to the printer.
    media: Option<String>,
    /// Its size, upright.
    size: (f32, f32),
}

/// The paper of the printer for a sheet of this size: the same one if the
/// printer has it, or else the one it usually takes. A size made for the sheet
/// would stop the printer until someone brings such paper. `usual` is the paper
/// of the region, when nothing else is known.
fn loaded(choices: &str, sheet: (f32, f32), usual: impl FnOnce() -> (f32, f32)) -> Loaded {
    let sheet = (sheet.0.min(sheet.1), sheet.0.max(sheet.1));
    let listed = values(choices, &["PageSize", "media"]).unwrap_or_default();
    let mut papers = Vec::new();
    for name in listed.split_whitespace() {
        let (usual, name) = match name.strip_prefix('*') {
            Some(name) => (true, name),
            None => (false, name),
        };
        if let Some((w, h)) = paper_size(name) {
            papers.push((usual, name, (w.min(h), w.max(h))));
        }
    }
    let same =
        |size: (f32, f32)| (size.0 - sheet.0).abs() <= SLACK && (size.1 - sheet.1).abs() <= SLACK;
    let found = papers
        .iter()
        .filter(|(_, _, size)| same(*size))
        // "A4" rather than "A4.Borderless", unless that is what is loaded.
        .min_by_key(|(usual, name, _)| (!usual, plain(name) != *name))
        .or_else(|| papers.iter().find(|(usual, ..)| *usual));
    if let Some(&(_, name, size)) = found {
        return Loaded {
            media: Some(name.into()),
            size,
        };
    }
    // A printer that does not tell.
    let silent = listed.trim().is_empty();
    let known = Paper::matching(sheet.0, sheet.1).filter(|_| silent);
    let media = known.and_then(|paper| match paper {
        Paper::A3 => Some("A3"),
        Paper::A4 => Some("A4"),
        Paper::A5 => Some("A5"),
        Paper::B5 => Some("ISOB5"),
        Paper::Letter => Some("Letter"),
        Paper::Legal => Some("Legal"),
        Paper::Tabloid => Some("Tabloid"),
        Paper::Document => None,
    });
    match media {
        Some(media) => Loaded {
            media: Some(media.into()),
            size: sheet,
        },
        None => Loaded {
            media: None,
            size: usual(),
        },
    }
}

/// The name without what follows about its margins or direction.
fn plain(name: &str) -> &str {
    match name.split_once('.') {
        Some((plain, more)) if more.starts_with(|c: char| c.is_ascii_alphabetic()) => plain,
        _ => name,
    }
}

/// The size in points of a paper as CUPS names it: `A4`, `w612h792`, `4x6`,
/// or `iso_a4_210x297mm`.
fn paper_size(name: &str) -> Option<(f32, f32)> {
    const MM: f32 = 72. / 25.4;
    let name = plain(name).to_ascii_lowercase();
    let mm = |w: f32, h: f32| Some((w * MM, h * MM));
    match name.as_str() {
        "a0" => return mm(841., 1189.),
        "a1" => return mm(594., 841.),
        "a2" => return mm(420., 594.),
        "a3" => return mm(297., 420.),
        "a4" => return mm(210., 297.),
        "a5" => return mm(148., 210.),
        "a6" => return mm(105., 148.),
        // The plain names are the Japanese sizes.
        "b4" | "jisb4" => return mm(257., 364.),
        "b5" | "jisb5" => return mm(182., 257.),
        "isob4" => return mm(250., 353.),
        "isob5" => return mm(176., 250.),
        "letter" => return Some((612., 792.)),
        "legal" => return Some((612., 1008.)),
        "tabloid" | "ledger" => return Some((792., 1224.)),
        "executive" => return Some((522., 756.)),
        "statement" => return Some((396., 612.)),
        // The limits of a size of one's own.
        name if name.starts_with("custom") => return None,
        _ => {}
    }
    let points = |text: &str, sign: char| {
        let (w, h) = text.split_once(sign)?;
        let (w, h): (f32, f32) = (w.parse().ok()?, h.parse().ok()?);
        (w > 0. && h > 0. && w.is_finite() && h.is_finite()).then_some((w, h))
    };
    if let Some(size) = name.strip_prefix('w').and_then(|size| points(size, 'h')) {
        return Some(size);
    }
    let size = name.rsplit('_').next()?;
    if let Some(size) = size.strip_suffix("mm") {
        return points(size, 'x').map(|(w, h)| (w * MM, h * MM));
    }
    // Without a unit these are inches.
    let inches = size.strip_suffix("in").unwrap_or(size);
    points(inches, 'x').map(|(w, h)| (w * 72., h * 72.))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> JobOptions {
        JobOptions {
            printer: "Office".into(),
            title: "-تقرير\n1".into(),
            copies: 3,
            sides: Sides::LongEdge,
            color: false,
            output: None,
        }
    }

    #[test]
    fn tells_lp_what_was_chosen() {
        let told: Vec<_> = arguments(&options(), Some("A4"))
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(
            told,
            [
                "-d",
                "Office",
                "-n",
                "3",
                "-t",
                "-تقرير 1",
                "-o",
                "media=A4",
                "-o",
                "sides=two-sided-long-edge",
                "-o",
                "print-color-mode=monochrome",
                "-o",
                "collate=true",
                "-o",
                "print-scaling=none",
            ]
        );
    }

    #[test]
    fn takes_the_paper_the_printer_has() {
        let pick = |choices: &str, sheet| {
            let paper = loaded(choices, sheet, || (612., 792.));
            let size = (paper.size.0.round(), paper.size.1.round());
            (paper.media.unwrap_or_default(), size)
        };
        let office =
            "PageSize/Media Size: Letter *A4 A4.Borderless ISOB5 w283h425 Custom.WIDTHxHEIGHT\n";
        let a4 = || (String::from("A4"), (595., 842.));
        assert_eq!(pick(office, (595., 842.)), a4());
        assert_eq!(pick(office, (842., 595.)), a4(), "on its side");
        assert_eq!(pick(office, (842., 1191.)), a4(), "it has no A3");
        assert_eq!(pick(office, (960., 540.)), a4(), "a slide");
        assert_eq!(pick(office, (612., 792.)).0, "Letter");
        assert_eq!(pick(office, (499., 709.)).0, "ISOB5");
        assert_eq!(pick(office, (425., 283.)).0, "w283h425");
        let photo = "PageSize/Media Size: 4x6 *A4.Borderless A4\n";
        assert_eq!(pick(photo, (595., 842.)).0, "A4.Borderless");
        assert_eq!(pick(photo, (288., 432.)).0, "4x6");
        let network = "media/Media Size: *iso_a4_210x297mm na_letter_8.5x11in\n";
        assert_eq!(pick(network, (842., 1191.)).0, "iso_a4_210x297mm");
        assert_eq!(pick(network, (612., 792.)).0, "na_letter_8.5x11in");
        // One that does not tell.
        assert_eq!(pick("", (842., 1191.)).0, "A3");
        assert_eq!(pick("", (960., 540.)), (String::new(), (612., 792.)));
        let odd = "PageSize/Media Size: *Roll Label\n";
        assert_eq!(pick(odd, (595., 842.)), (String::new(), (612., 792.)));
    }

    #[test]
    fn reads_what_a_printer_can_do() {
        let laser = "PageSize/Media Size: *A4 Letter\nDuplex/2-Sided Printing: *None DuplexNoTumble DuplexTumble\nColorModel/Output Mode: *Gray\n";
        assert_eq!(abilities(laser), (true, false));
        let ink = "Duplex/Duplex: *None\nColorModel/Color Mode: Gray *RGB\n";
        assert_eq!(abilities(ink), (false, true));
        assert_eq!(abilities(""), (true, true));
    }
}
