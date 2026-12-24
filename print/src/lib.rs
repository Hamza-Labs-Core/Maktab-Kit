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
mod save;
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
    /// This desktop has no window to ask for a file.
    NoPicker,
    /// The printer writes a file, and the pages are for paper only.
    MakesFile,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("canceled"),
            Self::NoPages => f.write_str("no pages in the range"),
            Self::TooManyPages => f.write_str("too many pages"),
            Self::NoPicker => f.write_str("no window to choose a file"),
            Self::MakesFile => {
                f.write_str("the printer makes a file, and the pages are for paper only")
            }
            Self::Document(why) | Self::File(why) | Self::Printer(why) => f.write_str(why),
        }
    }
}
impl std::error::Error for Error {}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Tells work on another thread that nobody waits for it any more, and takes
/// its word on how far it is.
#[derive(Clone, Default)]
pub struct Cancel {
    stop: Arc<AtomicBool>,
    progress: Option<Arc<Progress>>,
}

/// Takes the sheet the work is at, and how many there are.
type Progress = dyn Fn(usize, usize) + Send + Sync;

impl std::fmt::Debug for Cancel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Cancel").field(&self.is_cancelled()).finish()
    }
}

impl Cancel {
    /// The same one, with someone to tell how far the work is. Called on the
    /// thread of the work.
    pub fn telling(&self, progress: impl Fn(usize, usize) + Send + Sync + 'static) -> Self {
        Self {
            stop: self.stop.clone(),
            progress: Some(Arc::new(progress)),
        }
    }
    /// The work is at sheet `at` of `all`, counted from 1.
    pub fn tell(&self, at: usize, all: usize) {
        if let Some(progress) = &self.progress {
            progress(at, all);
        }
    }
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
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
        &self.stop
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

/// Takes what [`Source::look`] found so far, in English and Arabic. It can be
/// called from any thread.
pub type Tell<'a> = dyn Fn(Vec<(String, String)>) + Sync + 'a;

/// A document that can be printed. Taken when the print window opens, so it
/// holds the document as it was then.
pub trait Source: Send + Sync {
    /// The whole job as one PDF, with the real colours of the document.
    /// Called on a worker thread; check `cancel` between pages.
    fn build(&self, setup: &Setup, cancel: &Cancel) -> Result<Printout>;

    /// What only a closer look at the pages of `build` finds: what cannot be
    /// drawn, such as a damaged picture. Give `tell` a sentence each, in
    /// English and Arabic, as soon as something is found, and always all that
    /// is found so far: each call takes the place of the one before. The
    /// window adds them to its notes at once. Name the pages by their numbers
    /// ("Page 7 has…"): nothing else says which pages are meant.
    ///
    /// Called on another thread once the preview is shown, or once the user
    /// prints or saves. Both wait for it, but only for some seconds: then the
    /// window says that not all pages are checked yet, and when it fails, that
    /// not all could be checked.
    /// `sheet` is on screen, counted from 0: its pages come first. Check
    /// `cancel` between pages: it stops when the choices change or the window
    /// closes, and the next look begins only after this one ended. Keep what
    /// is known for the next choices.
    fn look(&self, setup: &Setup, sheet: usize, cancel: &Cancel, tell: &Tell<'_>) -> Result<()> {
        let _ = (setup, sheet, cancel, tell);
        Ok(())
    }
}
