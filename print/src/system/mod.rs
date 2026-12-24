// SPDX-License-Identifier: MPL-2.0
//! The printers of this computer: Windows printers through GDI, and those of
//! macOS and Linux through CUPS.
//!
//! These calls can take seconds with a network printer. Call them on a worker.
use crate::{Cancel, Printout, Result};
use std::path::PathBuf;

#[cfg(any(unix, test))]
pub mod cups;
#[cfg(any(unix, test))]
mod fit;
#[cfg(windows)]
mod gdi;
#[cfg(any(unix, test))]
mod region;
#[cfg(any(windows, test))]
mod tiles;

/// A printer the user can choose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Printer {
    /// What the system calls it.
    pub name: String,
    /// What people call it, when that differs.
    pub title: String,
    pub default: bool,
    /// It can print on both sides by itself. Only [`ask`] knows for sure.
    pub duplex: bool,
    /// It prints colours. Only [`ask`] knows for sure.
    pub color: bool,
}

pub use crate::setup::Sides;

/// What the user chose about the printer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobOptions {
    /// [`Printer::name`].
    pub printer: String,
    /// The name of the document in the queue.
    pub title: String,
    pub copies: u16,
    pub sides: Sides,
    /// Without it the job is black and white.
    pub color: bool,
    /// Windows only: the file a printer that makes files writes to, in place
    /// of asking for one. The tests print this way.
    pub output: Option<PathBuf>,
}

impl JobOptions {
    /// The most copies that can be asked for.
    pub const MAX_COPIES: u16 = 999;
}

/// The printers, the default one first. Empty when there is none. No printer
/// is asked anything here, so one that is switched off does not hold up the
/// list: see [`ask`].
pub fn printers() -> Result<Vec<Printer>> {
    #[cfg(windows)]
    let found = gdi::printers();
    #[cfg(unix)]
    let found = cups::Cups::system().printers();
    #[cfg(not(any(windows, unix)))]
    let found = Ok(Vec::new());
    found.map(|mut printers: Vec<Printer>| {
        printers.sort_by_key(|p| (!p.default, p.title.to_lowercase()));
        printers
    })
}

/// Whether all pages of a job are printed on paper of one size, as CUPS does.
/// Larger ones become smaller.
pub fn one_paper() -> bool {
    cfg!(unix)
}

/// Whether a printer writes a file, or hands the pages to an app, where
/// paper would come out of another. Only Windows can say. This can take as
/// long as [`ask`].
pub fn makes_files(printer: &Printer) -> bool {
    #[cfg(windows)]
    return gdi::port(&printer.name).is_ok_and(|ports| is_file_port(&ports));
    #[cfg(not(windows))]
    {
        let _ = printer;
        false
    }
}

/// Whether one of these ports of Windows, with commas between them, is known
/// to end in a file.
#[cfg(any(windows, test))]
fn is_file_port(ports: &str) -> bool {
    ports.split(',').any(|port| {
        let port = port.trim().to_ascii_uppercase();
        if matches!(port.as_str(), "PORTPROMPT:" | "FILE:" | "XPSPORT:" | "NUL:")
            || matches!(port.as_bytes(), [b'A'..=b'Z', b':', b'\\', ..])
        {
            return true;
        }
        // An address can have PDF in it: a real printer in the PDF room.
        let name = port.strip_prefix(r"\\.\PIPE\").unwrap_or(&port);
        let address = [r"\\", "HTTP://", "HTTPS://", "IP_"];
        !address.iter().any(|start| name.starts_with(start))
            && (name.starts_with("PDF") || name.ends_with(".PDF"))
    })
}

/// Asks a printer what it can do. A network printer that is switched off can
/// take a minute over it.
pub fn ask(printer: &Printer) -> Printer {
    #[cfg(windows)]
    return gdi::ask(printer);
    #[cfg(unix)]
    return cups::Cups::system().ask(printer);
    #[cfg(not(any(windows, unix)))]
    printer.clone()
}

/// Hands the job to the printer. Returns once the system has taken it, which
/// is before the paper comes out. `cancel` is told of each sheet where the
/// system takes them one by one.
pub fn print(job: &Printout, options: &JobOptions, cancel: &Cancel) -> Result<()> {
    #[cfg(windows)]
    return gdi::print(job, options, cancel);
    #[cfg(unix)]
    return cups::Cups::system().print(job, options, cancel);
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (job, options, cancel);
        Err(crate::Error::Printer("no printers here".into()))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ports_that_end_in_a_file_are_known() {
        for port in [
            "PORTPROMPT:",
            "FILE:",
            "file:",
            "XPSPort:",
            "nul:",
            "Documents\\*.pdf",
            "C:\\Users\\Public\\out.prn",
            "USB001, PORTPROMPT:",
            "PDF24",
            r"\\.\pipe\PDFPrint",
        ] {
            assert!(super::is_file_port(port), "{port}");
        }
        for port in [
            "",
            "USB001",
            "LPT1:",
            "COM1:",
            "192.168.1.20",
            "IP_192.168.1.20",
            "WSD-9f0e",
            r"\\server\PDF-Office",
            "https://host/printers/pdf-room/.printer",
            "http://host/office.pdf",
            "IP_PDF",
            "HP_PDF_Floor3",
            "\\\\server\\office",
        ] {
            assert!(!super::is_file_port(port), "{port}");
        }
    }
}
