// SPDX-License-Identifier: MPL-2.0
//! Decides which apps may use the disk side by side. Every started app counts
//! with its download and its unpacked copy until it is done, so any number of
//! them may unpack at the same time.

use std::collections::{BTreeMap, BTreeSet};

/// How much larger than its download an unpacked app is taken to be. The feed
/// does not say; released apps are between 1.3 and 3 times as large.
const UNPACKED: u64 = 3;
/// The least an unpacked app takes: as much as its download.
const LEAST: u64 = 1;

/// What one app writes.
#[derive(Clone, Copy)]
pub struct Need {
    pub download: u64,
    /// The unpacked copy goes to the same disk as the download.
    pub same_disk: bool,
}

impl Need {
    fn total(self, unpacked: u64) -> u64 {
        let copies = if self.same_disk { 1 + unpacked } else { 1 };
        self.download.saturating_mul(copies)
    }
    pub fn estimate(self) -> u64 {
        self.total(UNPACKED)
    }
}

/// The apps of one batch that wait for room or are using it.
pub struct SpacePlan {
    needs: BTreeMap<usize, Need>,
    waiting: Vec<usize>,
    /// Bytes each started, unfinished app has written.
    written: BTreeMap<usize, u64>,
    /// Waiting apps that nothing after them may pass.
    next: BTreeSet<usize>,
}

impl SpacePlan {
    pub fn new(apps: impl IntoIterator<Item = (usize, Need)>) -> Self {
        let apps: Vec<_> = apps.into_iter().collect();
        Self {
            waiting: apps.iter().map(|(idx, _)| *idx).collect(),
            needs: apps.into_iter().collect(),
            written: BTreeMap::new(),
            next: BTreeSet::new(),
        }
    }

    pub fn is_done(&self) -> bool {
        self.waiting.is_empty() && self.written.is_empty()
    }

    pub fn has_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    pub fn wrote(&mut self, idx: usize, bytes: u64) {
        self.written.insert(idx, bytes);
    }

    pub fn finished(&mut self, idx: usize) {
        self.written.remove(&idx);
    }

    /// Whether a downloaded app may unpack beside those in `installing`. On the
    /// disk of the downloads that was settled when it was let in. An unpacked
    /// copy on another disk counts here, where `free` tells the room. Sizes are
    /// estimates, so they never hold up an app that is alone.
    pub fn may_unpack(
        &self,
        idx: usize,
        installing: &BTreeSet<usize>,
        free: impl FnOnce() -> Option<u64>,
    ) -> bool {
        let elsewhere = |idx: &usize| {
            let need = self.needs[idx];
            if need.same_disk {
                0
            } else {
                need.download.saturating_mul(UNPACKED)
            }
        };
        let own = elsewhere(&idx);
        let others = installing
            .iter()
            .fold(0u64, |sum, idx| sum.saturating_add(elsewhere(idx)));
        own == 0 || others == 0 || free().is_none_or(|free| own.saturating_add(others) <= free)
    }

    /// The next app to leave the queue: `true` when it may start, `false` when
    /// the disk cannot even hold its download with nothing else in progress.
    pub fn admit(&mut self, free: u64) -> Option<(usize, bool)> {
        let alone = self.written.is_empty();
        for at in 0..self.waiting.len() {
            let idx = self.waiting[at];
            let need = self.needs[&idx];
            let fits = |unpacked: u64| {
                let promised = self.written.iter().fold(0u64, |sum, (i, written)| {
                    sum.saturating_add(self.needs[i].total(unpacked).saturating_sub(*written))
                });
                need.total(unpacked).saturating_add(promised) <= free
            };
            // Unpacked sizes are estimates. They decide how many apps go side
            // by side, and never refuse one that is alone.
            let start = fits(UNPACKED) || (alone && need.download <= free);
            if start || alone {
                self.waiting.remove(at);
                if start {
                    self.written.insert(idx, 0);
                }
                return Some((idx, start));
            }
            // An app that might fit now keeps its place from here on: later
            // ones would use up the room it needs to unpack.
            if fits(LEAST) {
                self.next.insert(idx);
            }
            if self.next.contains(&idx) {
                return None;
            }
        }
        None
    }
}
