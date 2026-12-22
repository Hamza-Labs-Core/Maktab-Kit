// SPDX-License-Identifier: MPL-2.0
//! Small internal file-operation layer used by install, update, rollback,
//! owned-tree cleanup, and uninstall.
//!
//! In release/production builds (without `test` or `fault-injection`), every
//! function compiles directly to `std::fs::*` with zero overhead.
//!
//! In test builds (`#[cfg(any(test, feature = "fault-injection"))]`), a
//! thread-local fault injector can:
//! - record every mutating operation (`rename`, `remove_file`, `remove_dir`,
//!   `write`, `create_dir_all`, `copy`) and report total operation count `K`,
//! - simulate an instant power loss (`PowerLossFault`) at operation `N`
//!   (disabling temporary-stage Drop cleanup during unwind so the exact
//!   crashed on-disk state is preserved), or
//! - return an injected I/O error at operation `N`.

use std::{fs, io, path::Path};

#[cfg(any(test, feature = "fault-injection"))]
mod inject {
    use std::{
        cell::RefCell,
        io,
        path::{Path, PathBuf},
    };

    /// Panic payload raised when a simulated power loss triggers at op `N`.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct PowerLossFault {
        pub op_index: usize,
        pub kind: &'static str,
        pub path: PathBuf,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum FaultMode {
        /// Count operations without injecting any fault.
        RecordOnly,
        /// Trigger simulated power loss right BEFORE executing 1-based op `N`.
        PowerLossAt(usize),
        /// Return an I/O error instead of executing 1-based op `N`.
        ErrorAt(usize),
    }

    #[derive(Default)]
    struct InjectorState {
        active: bool,
        scope_root: Option<PathBuf>,
        mode: Option<FaultMode>,
        count: usize,
        ops: Vec<(&'static str, PathBuf)>,
        power_loss_tripped: bool,
        fired: bool,
    }

    thread_local! {
        static STATE: RefCell<InjectorState> = RefCell::new(InjectorState::default());
    }

    /// Guard that installs a thread-local fault injector for operations inside
    /// `scope_root` (or all paths if `None`) and restores clean state on drop.
    pub struct FaultGuard;

    impl FaultGuard {
        pub fn install(scope_root: Option<PathBuf>, mode: FaultMode) -> Self {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.active = true;
                st.scope_root = scope_root;
                st.mode = Some(mode);
                st.count = 0;
                st.ops.clear();
                st.power_loss_tripped = false;
                st.fired = false;
            });
            Self
        }

        pub fn count(&self) -> usize {
            STATE.with(|s| s.borrow().count)
        }

        pub fn fired(&self) -> bool {
            STATE.with(|s| s.borrow().fired)
        }

        pub fn ops(&self) -> Vec<(&'static str, PathBuf)> {
            STATE.with(|s| s.borrow().ops.clone())
        }
    }

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            STATE.with(|s| {
                *s.borrow_mut() = InjectorState::default();
            });
        }
    }

    /// Returns `true` while unwinding from a simulated power loss so stage
    /// `Drop` guards do not clean up crash state (faithfully modelling SIGKILL
    /// / sudden power cut).
    pub fn is_power_loss_active() -> bool {
        STATE.with(|s| s.borrow().power_loss_tripped)
    }

    /// Checks and records one mutating filesystem operation.
    pub fn before_op(kind: &'static str, path: &Path) -> io::Result<()> {
        let action = STATE.with(|s| {
            let mut st = s.borrow_mut();
            if !st.active || st.power_loss_tripped {
                return None;
            }
            if let Some(ref root) = st.scope_root
                && !path.starts_with(root)
            {
                return None;
            }
            st.count += 1;
            let n = st.count;
            st.ops.push((kind, path.to_path_buf()));
            match st.mode {
                Some(FaultMode::PowerLossAt(target)) if n == target => {
                    st.power_loss_tripped = true;
                    st.fired = true;
                    Some(Ok(PowerLossFault {
                        op_index: n,
                        kind,
                        path: path.to_path_buf(),
                    }))
                }
                Some(FaultMode::ErrorAt(target)) if n == target => {
                    st.fired = true;
                    Some(Err(io::Error::other(format!(
                        "injected fs fault at op #{n} ({kind} {})",
                        path.display()
                    ))))
                }
                _ => None,
            }
        });
        match action {
            Some(Ok(fault)) => std::panic::panic_any(fault),
            Some(Err(e)) => Err(e),
            None => Ok(()),
        }
    }
}

#[cfg(any(test, feature = "fault-injection"))]
pub use inject::{FaultGuard, FaultMode, PowerLossFault, is_power_loss_active};

/// Returns `false` in production builds; `true` during simulated power-loss
/// unwinds in fault-injection tests so `Drop` guards preserve crash state.
#[cfg(not(any(test, feature = "fault-injection")))]
#[inline]
pub fn is_power_loss_active() -> bool {
    false
}

#[inline]
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("rename", from)?;
    fs::rename(from, to)
}

#[inline]
pub fn remove_file(path: &Path) -> io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("remove_file", path)?;
    fs::remove_file(path)
}

#[inline]
pub fn remove_dir(path: &Path) -> io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("remove_dir", path)?;
    fs::remove_dir(path)
}

#[inline]
pub fn write(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("write", path)?;
    fs::write(path, contents)
}

#[inline]
pub fn create_dir_all(path: &Path) -> io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("create_dir_all", path)?;
    fs::create_dir_all(path)
}

#[inline]
pub fn copy(from: &Path, to: &Path) -> io::Result<u64> {
    #[cfg(any(test, feature = "fault-injection"))]
    inject::before_op("copy", to)?;
    fs::copy(from, to)
}
