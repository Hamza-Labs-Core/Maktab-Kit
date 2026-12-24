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
