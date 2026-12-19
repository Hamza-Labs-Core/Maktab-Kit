// SPDX-License-Identifier: MPL-2.0
//! Maktab-Kit: the desktop chrome shared by the Maktab suite apps.
//!
//! The `.slint` half lives in this crate's `ui` folder and is compiled by each
//! app's own build script (see the README). This Rust half is the behaviour
//! behind it, written against `slint::Window` and the generated component of
//! whichever app uses it:
//!
//! - [`window`]: move, resize, minimize, maximize and close for the
//!   frameless window, with double-click pairing on the empty title bar.
//! - [`suite`]: the seven apps, where to find them and how to launch them.
//! - [`commands`]: the command field's filter.
//! - [`snap`]: Windows 11 Snap Layouts on the custom maximize button.
//! - [`motion`]: the system's reduce-motion setting, for the spinners.
//!
//! Desktop UI crates only: nothing here is meant for an app's wasm32 crates.

pub mod commands;
pub mod motion;
pub mod snap;
pub mod suite;
pub mod window;

pub use suite::App;
