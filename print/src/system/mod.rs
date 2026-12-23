// SPDX-License-Identifier: MPL-2.0
//! The printers of this computer: Windows printers through GDI, and those of
//! macOS and Linux through CUPS.
//!
//! These calls can take seconds with a network printer. Call them on a worker.
use crate::{Cancel, Printout, Result};
use std::path::PathBuf;

#[cfg(any(unix, test))]
pub mod cups;
#[cfg(windows)]
mod gdi;

/// A printer the user can choose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Printer {
    /// What the system calls it.
    pub name: String,
    /// What people call it, when that differs.
    pub title: String,
    pub default: bool,
    /// It can print on both sides by itself.
    pub duplex: bool,
    /// It prints colours.
    pub color: bool,
}

/// Which sides of the sheets are printed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sides {
    #[default]
    One,
    /// Both, turned like a book.
    LongEdge,
    /// Both, turned like a calendar.
    ShortEdge,
}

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

/// The printers, the default one first. Empty when there is none.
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

/// Hands the job to the printer. Returns once the system has taken it, which
/// is before the paper comes out.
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
