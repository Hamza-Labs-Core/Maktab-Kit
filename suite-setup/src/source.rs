// SPDX-License-Identifier: MPL-2.0
//! Package source abstraction (designed so a future offline bundle provider
//! can plug in cleanly without changing the engine or UI) and verified
//! per-app installer execution.

use crate::{catalog::AppSpec, engine::log_suite_event};
use maktab_kit::update::{
    closing::{CancelGate, EXIT_CLOSE_MANUALLY},
    handoff::{AuthenticodePolicy, StagedUpdate, verify_authenticode_with_publisher},
    net::{
        DOWNLOAD_IDLE, DownloadRequest, FEED_TIMEOUT, download_verified_asset_with_progress,
        fetch_feed_bytes,
    },
    status::{Lang, UpdateError},
    verify::{CURRENT_TARGET, DEFAULT_MAX_FEED_BYTES, ReleaseAsset},
};
use semver::Version;
use std::{
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

/// Source of signed release feeds and verified installer binaries.
///
/// Today [`OnlinePackageSource`] fetches over HTTPS from each app's official
/// release feed. A future offline bundle can implement this trait reading from
/// an embedded or sibling bundle archive with zero changes to [`crate::engine`].
pub trait PackageSource: Send + Sync {
    /// Fetches raw signed `release.json` bytes for `app`.
    fn fetch_feed(&self, app: &AppSpec) -> Result<Vec<u8>, UpdateError>;

    /// Downloads (or extracts) the verified installer binary for `app` into
    /// `staging_dir`, enforcing exact size, SHA-256, host allowlist, redirect
    /// limits, and cooperative cancellation.
    #[allow(clippy::too_many_arguments)]
    fn fetch_installer(
        &self,
        app: &AppSpec,
        version: &str,
        target: &str,
        asset: &ReleaseAsset,
        staging_dir: &Path,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> Result<PathBuf, UpdateError>;
}

/// Official HTTPS-only online package source backed by `maktab_kit::update::net`.
#[derive(Default)]
pub struct OnlinePackageSource {
    pub allow_localhost_http: bool,
    pub log_file: Option<PathBuf>,
}

const USER_AGENT: &str = concat!("MaktabSetup/", env!("CARGO_PKG_VERSION"));

impl PackageSource for OnlinePackageSource {
    fn fetch_feed(&self, app: &AppSpec) -> Result<Vec<u8>, UpdateError> {
        let _span = tracing::info_span!("suite_fetch_feed", app = app.id.slug()).entered();
        fetch_feed_bytes(
            &app.feed_url,
            Some(&app.allowed_hosts),
            DEFAULT_MAX_FEED_BYTES,
            FEED_TIMEOUT,
            USER_AGENT,
            self.allow_localhost_http,
            self.log_file.as_deref(),
        )
        .map_err(|e| e.error)
    }

    fn fetch_installer(
        &self,
        app: &AppSpec,
        version: &str,
        target: &str,
        asset: &ReleaseAsset,
        staging_dir: &Path,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> Result<PathBuf, UpdateError> {
        let _span =
            tracing::info_span!("suite_fetch_installer", app = app.id.slug(), version).entered();
        let url = app.resolve_download_url(version, target, asset);
        let manual = AtomicBool::new(true);
        let req = DownloadRequest {
            app_name: &app.name_en,
            version,
            target,
            url: &url,
            asset,
            staging_dir,
            allowed_hosts: &app.allowed_hosts,
            asked: &manual,
            cancelled: Some(cancel),
            idle_timeout: DOWNLOAD_IDLE,
            user_agent: USER_AGENT,
            allow_insecure_loopback: self.allow_localhost_http,
            log_file: self.log_file.as_deref(),
        };
        let path = download_verified_asset_with_progress(&req, |received, total| {
            on_progress(received, total);
        })
        .map_err(|e| e.error)?;
        Ok(path)
    }
}

/// Outcome of attempting to run one app's quiet installer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunQuietError {
    #[cfg(target_os = "linux")]
    MissingLibrary(crate::unix::libraries::Missing),
    /// Cancelled atomically before `Command::status` via `CancelGate` (Z3).
    Cancelled,
    /// X6: The app's setup exited with `EXIT_CLOSE_MANUALLY` (7) because a
    /// running copy does not participate in cooperative closing.
    MustCloseManually,
    /// Standard updater/verification/launch error.
    Update(UpdateError),
}

#[cfg(unix)]
impl From<std::io::Error> for RunQuietError {
    fn from(err: std::io::Error) -> Self {
        Self::Update(err.into())
    }
}

impl From<UpdateError> for RunQuietError {
    fn from(err: UpdateError) -> Self {
        match err {
            UpdateError::Cancelled => Self::Cancelled,
            other => Self::Update(other),
        }
    }
}

/// Checks whether an app is open, verifies Authenticode signature + publisher,
/// executes an app's own setup quietly, and opens installed apps.
pub trait InstallerRunner: Send + Sync {
    /// Returns `true` if `app` is currently running and would need to close.
    fn is_running(&self, app: &AppSpec) -> bool;

    /// Verifies the staged executable's Authenticode signature and publisher
    /// before execution.
    fn verify_signature(&self, app: &AppSpec, exe: &Path) -> Result<(), UpdateError>;

    /// Runs `app`'s own verified setup executable quietly.
    /// Z3: Checks `gate.begin_commit()` AFTER hash & Authenticode verification
    /// and RIGHT BEFORE launching the child process while keeping the file and
    /// directory handles pinned open so the image cannot be swapped.
    fn run_quiet_setup(
        &self,
        app: &AppSpec,
        staged: &StagedUpdate,
        lang: Lang,
        allow_close: bool,
        gate: &CancelGate,
    ) -> Result<Vec<PathBuf>, RunQuietError>;

    /// Launches an already-installed application safely outside its install dir.
    fn open_app(&self, app: &AppSpec, exe: &Path) -> Result<(), String>;
}

/// Production runner enforcing Authenticode + publisher verification before
/// running each app's own setup quietly.
pub struct SystemInstallerRunner {
    pub authenticode: AuthenticodePolicy,
    pub log_file: Option<PathBuf>,
}

impl Default for SystemInstallerRunner {
    fn default() -> Self {
        Self {
            authenticode: AuthenticodePolicy::RequireValid,
            log_file: None,
        }
    }
}

impl InstallerRunner for SystemInstallerRunner {
    fn is_running(&self, app: &AppSpec) -> bool {
        let Ok(dir) = app.paths.destination() else {
            return false;
        };
        #[cfg(unix)]
        {
            crate::unix::running(app, &dir)
        }
        #[cfg(windows)]
        {
            if !dir.is_dir() {
                return false;
            }
            // Versioned apps (Bareed) hold an explicit shared install lock while running.
            if app.cli_style == crate::catalog::InstallerCliStyle::Bareed {
                return app.paths.is_running(&dir);
            }
            // For flat kit apps, check the shared install lock if present and also
            // check on Windows whether the executable is currently write-locked by a running copy.
            #[cfg(windows)]
            let exe_locked = {
                use std::os::windows::fs::OpenOptionsExt;
                let exe = app.paths.executable(&dir);
                exe.is_file()
                    && std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .share_mode(0)
                        .open(&exe)
                        .is_err_and(|err| matches!(err.raw_os_error(), Some(32 | 33)))
            };
            app.paths.is_running(&dir) || exe_locked
        }
    }

    fn verify_signature(&self, app: &AppSpec, exe: &Path) -> Result<(), UpdateError> {
        if cfg!(unix) {
            return Ok(());
        }
        verify_authenticode_with_publisher(exe, self.authenticode, Some(&app.expected_publisher))
    }

    fn run_quiet_setup(
        &self,
        app: &AppSpec,
        staged: &StagedUpdate,
        lang: Lang,
        allow_close: bool,
        gate: &CancelGate,
    ) -> Result<Vec<PathBuf>, RunQuietError> {
        self.run_quiet_setup_inner(app, staged, lang, allow_close, gate, || {})
    }

    fn open_app(&self, app: &AppSpec, exe: &Path) -> Result<(), String> {
        let avoid = app.paths.destination().unwrap_or_else(|_| PathBuf::new());
        let cwd = crate::platform::safe_working_dir(&avoid);
        maktab_kit::update::command_without_console(exe)
            .current_dir(cwd)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Unable to open {}: {e}", app.name_en))
    }
}

impl SystemInstallerRunner {
    /// Production quiet-setup execution path with an optional pre-commit hook
    /// (no-op in production; used by tests to cancel right between signature
    /// verification and `gate.begin_commit()` on the real launch path).
    pub(crate) fn run_quiet_setup_inner(
        &self,
        app: &AppSpec,
        staged: &StagedUpdate,
        lang: Lang,
        allow_close: bool,
        gate: &CancelGate,
        before_commit: impl FnOnce(),
    ) -> Result<Vec<PathBuf>, RunQuietError> {
        let _span = tracing::info_span!(
            "suite_run_quiet_setup",
            app = app.id.slug(),
            version = %staged.version,
            allow_close
        )
        .entered();
        let target_ver = Version::parse(&staged.version).unwrap_or_else(|_| Version::new(0, 0, 0));
        // M3 defense-in-depth: refuse to execute any installer whose app floor
        // is unset or whose version is below the post-new-kit floor.
        if let Err(floor) = app.check_version_floor(&target_ver) {
            let msg = match floor {
                Some(min) => format!(
                    "Refusing to run {} {target_ver}: below required new-setup floor {min}",
                    app.name_en
                ),
                None => format!(
                    "Refusing to run {}: post-new-kit version floor is not set yet",
                    app.name_en
                ),
            };
            return Err(RunQuietError::Update(UpdateError::LaunchFailed(msg)));
        }
        #[cfg(unix)]
        if staged.target == SUITE_TARGET {
            before_commit();
            if !gate.begin_commit() {
                return Err(UpdateError::Cancelled.into());
            }
            return crate::unix::install(app, staged);
        }
        let args = app.quiet_install_args(&target_ver, lang, allow_close);
        let res = staged.with_verified_image(|pinned_exe| {
            self.verify_signature(app, pinned_exe)?;
            before_commit();
            // Z3: Atomic Preparing -> Committing check right before spawning
            // the child process while `with_verified_image` keeps the verified
            // file and directory handles pinned open so it cannot be swapped.
            if !gate.begin_commit() {
                return Err(UpdateError::Cancelled);
            }
            log_suite_event(
                self.log_file.as_deref(),
                "INFO",
                "suite_exec_installer",
                &format!(
                    "app={} exe={} args={args:?}",
                    app.id.slug(),
                    pinned_exe.display()
                ),
            );
            let status = maktab_kit::update::command_without_console(pinned_exe)
                .args(&args)
                .current_dir(std::env::temp_dir())
                .status()
                .map_err(|e| UpdateError::LaunchFailed(e.to_string()))?;
            if status.code() == Some(i32::from(EXIT_CLOSE_MANUALLY)) {
                return Err(UpdateError::LaunchFailed(
                    "__MAKTAB_EXIT_CLOSE_MANUALLY__".into(),
                ));
            }
            if !status.success() {
                return Err(UpdateError::LaunchFailed(format!(
                    "{} Setup exited with {status}",
                    app.name_en
                )));
            }
            Ok(())
        });
        match res {
            Ok(()) => Ok(Vec::new()),
            Err(UpdateError::Cancelled) => Err(RunQuietError::Cancelled),
            Err(UpdateError::LaunchFailed(ref m)) if m == "__MAKTAB_EXIT_CLOSE_MANUALLY__" => {
                Err(RunQuietError::MustCloseManually)
            }
            Err(other) => Err(RunQuietError::Update(other)),
        }
    }
}

/// Target platform string used when looking up assets in each app's `release.json`.
pub const SUITE_TARGET: &str = CURRENT_TARGET;
