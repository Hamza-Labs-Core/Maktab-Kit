// SPDX-License-Identifier: MPL-2.0
//! Maktab-Kit: the desktop chrome shared by the Maktab suite apps.
//!
//! The `.slint` half lives in this crate's `ui` folder and is compiled by each
//! app's own build script (see the README). This Rust half is the behaviour
//! behind it, written against `slint::Window` and the generated component of
//! whichever app uses it (behind the `slint` feature, on by default):
//!
//! - `window`: move, resize, minimize, maximize and close for the frameless
//!   window, with double-click pairing on the empty title bar.
//! - `suite`: the seven apps, where to find them and how to launch them.
//! - `commands`: the command field's filter.
//! - `snap`: Windows 11 Snap Layouts on the custom maximize button.
//! - `drops`: files dragged from another program onto the window, with the
//!   place where they are let go.
//! - `session` (behind the `winit` feature): the end of the session, and Quit
//!   on macOS, so that neither loses unsaved work.
//! - `recovery` (behind the `recovery` feature; no Slint): copies of unsaved
//!   work, for getting it back when the app or the computer stops.
//! - `graphic`: whether a title bar can be read on a picture that covers it.
//! - `motion`: the system's reduce-motion setting, for the spinners.
//! - `names`: a long file name shortened in the middle, for the kit's
//!   sentences about a file.
//! - `console` (behind the `console` feature; pulls no external dependencies
//!   and no Slint): attach a GUI-subsystem Windows binary to its parent
//!   terminal, detach before showing the window, and fall back to a message
//!   box when standard error leads nowhere.
//! - `shared` (behind the `shared` feature; no Slint): the Maktab-wide
//!   language, theme and dark page, one file for all apps of the user.
//! - `settings` (behind the `settings` feature): the shared Settings window
//!   and what it changes in the app's windows.
//! - `caret` (behind the `caret` feature; no Slint): where the arrows, Home
//!   and End bring the caret in Arabic, English and mixed text.
//! - `guide`: an app's user guide, read from a small part of Markdown, with
//!   the search over it and the build script's half. No dependencies.
//! - `help` (behind the `help` feature): the shared help window's behaviour.
//! - `update` (behind the `update` feature, off by default): signed in-app
//!   self-update support matching Bareed's `release.json` format, with
//!   Ed25519 verification, HTTPS-only downloads, SHA-256 verification,
//!   bilingual Arabic/English status formatting, and safe install handoff.
//! - `print` (behind the `print` feature, off by default): the print window
//!   and "Save as PDF" of the document apps, on the `maktab-print` crate.
//!
//! - `recent` and `files` (behind the `files` feature, off by default): the
//!   files this app opened last, and the system's own windows for opening
//!   and saving files.
//!
//! Desktop crates only: nothing here is meant for an app's wasm32 crates.

#[cfg(feature = "caret")]
pub mod caret;
#[cfg(feature = "slint")]
pub mod commands;
#[cfg(feature = "console")]
pub mod console;
#[cfg(target_os = "macos")]
#[cfg(any(feature = "save", feature = "update", feature = "uninstall"))]
mod drive;
#[cfg(feature = "slint")]
pub mod drops;
#[cfg(feature = "files")]
pub mod files;
#[cfg(feature = "slint")]
pub mod graphic;
pub mod guide;
#[cfg(feature = "help")]
pub mod help;
pub mod motion;
pub mod names;
#[cfg(feature = "ooxml")]
pub mod ooxml;
pub mod paper;
pub mod plural;
#[cfg(feature = "print")]
pub mod print;
#[cfg(feature = "files")]
pub mod recent;
#[cfg(feature = "recovery")]
pub mod recovery;
#[cfg(feature = "winit")]
pub mod session;
#[cfg(feature = "settings")]
pub mod settings;
#[cfg(feature = "shared")]
pub mod shared;
#[cfg(feature = "slint")]
pub mod snap;
#[cfg(feature = "save")]
pub mod store;
#[cfg(feature = "slint")]
pub mod suite;
#[cfg(any(feature = "update", feature = "uninstall"))]
pub mod update;
#[cfg(feature = "slint")]
pub mod window;

#[cfg(feature = "slint")]
pub use suite::App;
