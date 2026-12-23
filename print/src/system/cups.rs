// SPDX-License-Identifier: MPL-2.0
//! Printing through CUPS, by its own `lp`, `lpstat` and `lpoptions`, which
//! macOS has and Linux installs with the printing system. CUPS takes the PDF
//! as it is, so text and lines stay sharp at the resolution of the printer.
use super::{JobOptions, Printer, Sides};
use crate::setup::Paper;
use crate::{Cancel, Error, Printout, Result};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

    fn ask(&self, name: &str, arguments: &[&str]) -> Option<String> {
        let output = self.command(name).args(arguments).output().ok()?;
        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    pub fn printers(&self) -> Result<Vec<Printer>> {
        // No CUPS, or no printer: both are an empty list.
        let Some(names) = self.ask("lpstat", &["-e"]) else {
            return Ok(Vec::new());
        };
        let default = self
            .ask("lpstat", &["-d"])
            .and_then(|answer| Some(answer.split_once(':')?.1.trim().to_string()));
        Ok(names
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| {
                let choices = self.ask("lpoptions", &["-p", name, "-l"]);
                let (duplex, color) = abilities(choices.as_deref().unwrap_or_default());
                Printer {
                    name: name.into(),
                    title: name.replace('_', " "),
                    default: default.as_deref() == Some(name),
                    duplex,
                    color,
                }
            })
            .collect())
    }

    pub fn print(&self, job: &Printout, options: &JobOptions, cancel: &Cancel) -> Result<()> {
        cancel.check()?;
        let failed = |e: std::io::Error| Error::Printer(e.to_string());
        // Readable by the user alone, and gone when this returns: `lp` has
        // copied it into the queue by then.
        let mut file = tempfile::Builder::new()
            .prefix("maktab-")
            .suffix(".pdf")
            .tempfile()
            .map_err(failed)?;
        file.write_all(&job.pdf)
            .and_then(|()| file.flush())
            .map_err(failed)?;
        let output = self
            .command("lp")
            .args(arguments(job, options))
            .arg("--")
            .arg(file.path())
            .output()
            .map_err(failed)?;
        if output.status.success() {
            Ok(())
        } else {
            let why = String::from_utf8_lossy(&output.stderr);
            Err(Error::Printer(why.trim().to_string()))
        }
    }
}

/// Whether the options of a printer, as `lpoptions -l` lists them, include
/// both sides and colour. One that says nothing may do both.
fn abilities(choices: &str) -> (bool, bool) {
    let line = |keys: &[&str]| {
        choices.lines().find_map(|line| {
            let (key, values) = line.split_once(':')?;
            let key = key.split('/').next()?.trim();
            keys.iter()
                .any(|k| k.eq_ignore_ascii_case(key))
                .then(|| values.to_ascii_lowercase())
        })
    };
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

/// What `lp` is told, before the file.
fn arguments(job: &Printout, options: &JobOptions) -> Vec<OsString> {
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
    if let Some(&(w, h)) = job.sheets.first() {
        option(format!("media={}", media(w, h)));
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
    // The sheets are already the size of the paper.
    option("print-scaling=none".into());
    out
}

fn media(width: f32, height: f32) -> String {
    match Paper::matching(width, height) {
        Some(Paper::A3) => "A3".into(),
        Some(Paper::A4) => "A4".into(),
        Some(Paper::A5) => "A5".into(),
        Some(Paper::B5) => "ISOB5".into(),
        Some(Paper::Letter) => "Letter".into(),
        Some(Paper::Legal) => "Legal".into(),
        Some(Paper::Tabloid) => "Tabloid".into(),
        Some(Paper::Document) | None => format!(
            "Custom.{}x{}",
            width.min(height).round(),
            width.max(height).round()
        ),
    }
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
        let job = Printout {
            sheets: vec![(841.9, 595.3)],
            ..Printout::default()
        };
        let told: Vec<_> = arguments(&job, &options())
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
        assert_eq!(media(960., 540.), "Custom.540x960");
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
