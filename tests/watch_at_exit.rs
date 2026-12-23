// SPDX-License-Identifier: MPL-2.0
//! A program that still watches the shared settings when it ends has to end
//! well. On Windows the system stops the watching thread before the main
//! thread drops its last values.
//!
//! No test harness: only the end of a program's main thread shows it.
use maktab_kit::shared::{Store, Watch};
use std::cell::RefCell;

thread_local! {
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

fn main() {
    let folder = tempfile::tempdir().unwrap();
    WATCH.set(Some(Store::at(folder.path()).watch(|_| {})));
    println!("the program ends while it watches");
}
