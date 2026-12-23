// SPDX-License-Identifier: MPL-2.0
//! Printing and "Save as PDF" for the Maktab document apps.
//!
//! An app implements [`Source`]: it turns a [`Setup`] (pages, paper, margins,
//! scale and its own options) into a finished PDF. Apps that draw their own
//! pages implement [`Pages`] and call [`compose`]; one that already holds a PDF
//! returns its own. That one PDF is what is saved, previewed and printed, so
//! the three cannot differ.
//!
//! - [`pdf`]: the canvas pages are drawn on. Text stays text, in reading order.
//! - [`setup`]: what the user chooses about the pages.
//! - [`preview`] (feature `preview`): the PDF as pixels.
//! - [`system`] (feature `system`): the printers of this computer.
//! - [`session`] (feature `system`): the state behind the print window.
//!
//! Lengths are points (1/72 inch) from the top left corner of the page.

mod compose;
pub mod pdf;
#[cfg(all(feature = "preview", not(target_arch = "wasm32")))]
pub mod preview;
#[cfg(all(feature = "system", not(target_arch = "wasm32")))]
pub mod session;
pub mod setup;
#[cfg(all(feature = "system", not(target_arch = "wasm32")))]
pub mod system;

pub use compose::{Pages, Printout, compose};
pub use setup::Setup;
pub use tiny_skia_path;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Why there is no PDF, or no print job.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The work was stopped because newer choices replaced it.
    Cancelled,
    /// The page range names no page of the document.
    NoPages,
    /// So many pages that it must be a mistake.
    TooManyPages,
    /// The document could not be drawn.
    Document(String),
    /// The file could not be written.
    File(String),
    /// The printer is gone, or refused the job.
    Printer(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::NoPages => f.write_str("no pages in the range"),
            Self::TooManyPages => f.write_str("too many pages"),
            Self::Document(why) | Self::File(why) | Self::Printer(why) => f.write_str(why),
        }
    }
}
impl std::error::Error for Error {}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Tells work on another thread that nobody waits for it any more.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    /// `Err(Cancelled)` once cancelled.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
    /// The flag itself, for renderers that take one.
    pub fn flag(&self) -> &AtomicBool {
        &self.0
    }
}

/// What a PDF says about itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    /// The document title, or its file name without the extension.
    pub title: String,
    /// The main language of the text, such as `ar` or `en`.
    pub language: Option<String>,
    /// The app, such as `Nosos`.
    pub app: String,
}

/// A document that can be printed. Taken when the print window opens, so it
/// holds the document as it was then.
pub trait Source: Send + Sync {
    /// The whole job as one PDF, with the real colours of the document.
    /// Called on a worker thread; check `cancel` between pages.
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout>;
}
