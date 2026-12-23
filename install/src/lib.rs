// SPDX-License-Identifier: MPL-2.0
//! Puts a suite app on this computer for one user, updates it and removes it.
//! Used by the setup program (`setup/`); it has no window and no brand.
#[cfg(test)]
mod fault_tests;
/// The flat layout: `Programs\<App>`.
pub mod install;
/// Shortcuts, the Installed apps entry and the system's folders.
#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(windows), path = "other.rs")]
pub mod platform;
/// The versioned layout: `Programs\<App>\current`.
pub mod versioned;
