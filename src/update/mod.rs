// SPDX-License-Identifier: MPL-2.0
//! Shared signed in-app self-update support for Maktab suite applications.
//!
//! Gated behind the optional `update` Cargo feature (off by default) so crates
//! that only want UI tokens, Slint chrome, or the `console` helper stay lean.
//!
//! # Architecture
//!
//! - **Feed schema & verification** ([`verify`]): 100% compatible with
//!   Bareed's signed `release.json` envelope (`{"body": "<manifest>",
//!   "signature": "<hex>"}`), using strict Ed25519 verification, semver
//!   upgrade checks (no downgrade, pre-releases ignored by default), and
//!   monotonic publication-time watermark tracking.
//! - **HTTPS-only transport** ([`net`]): rejects non-HTTPS URLs, redirect
//!   downgrades, private/local IP literals and DNS answers, and hosts outside
//!   [`UpdateConfig::allowed_download_hosts`]. Streams downloads to a private
//!   file in `staging_dir` with exact size enforcement, resumable partial
//!   transfers, metered background download pause cap, and SHA-256
//!   verification before any handoff.
//! - **Background scheduling** ([`schedule`]): 4-hour cadence (±15 min
//!   jitter), 30-minute floor, exponential offline backoff, and sleep-wake
//!   recovery.
//! - **Bilingual status** ([`status`]): Arabic and English formatting for all
//!   [`StatusState`] variants and [`UpdateError`] messages.
//! - **Safe install handoff** ([`handoff`]):
//!   - Windows: re-verifies SHA-256 and optional Authenticode signature, then
//!     launches `<App>Setup-<version>-windows-x64.exe` with `maktab-setup`
//!     flags (`--quiet`, `--lang=ar|en`).
//!   - macOS / Linux: re-verifies SHA-256, safely unpacks `.tar.gz` (rejecting
//!     `..`, absolute paths, escaping links, and archive bombs), and swaps into
//!     the install directory atomically.

pub mod closing;
#[cfg(feature = "update")]
pub mod controller;
#[cfg(feature = "update")]
pub use controller::{
    Connection, InstallMode, UpdateController, UpdateHost, UpdatePhase, UpdateView, run_check,
};
pub mod fs_ops;
#[cfg(feature = "update")]
pub mod handoff;
pub mod install_paths;
#[cfg(feature = "update")]
pub mod net;
pub mod owned_tree;
#[cfg(feature = "update")]
pub mod peers;
#[cfg(feature = "update")]
pub mod reopen;
#[cfg(feature = "update")]
pub mod schedule;
#[cfg(feature = "update")]
pub mod status;
pub mod uninstall;
#[cfg(feature = "update")]
pub mod verify;

#[cfg(feature = "update")]
pub use handoff::{
    AuthenticodePolicy, DEFAULT_MAX_UNPACKED_BYTES, INSTALL_MANIFEST, INSTALL_MARKER,
    InstallDirSafety, MAX_INSTALL_SCAN_DEPTH, MAX_INSTALL_SCAN_ENTRIES, StagedUpdate,
    WindowsHandoffOptions, WindowsHandoffResult, build_windows_setup_args,
    build_windows_setup_args_for_options, default_install_dir, default_staging_dir,
    extract_tar_gz_safely, handoff_supervised_update, install_tar_gz_atomically,
    launch_windows_setup, path_is_inside_dir, publisher_subject_matches,
    recover_interrupted_install, scan_install_dir_safety, verify_authenticode,
    verify_authenticode_with_publisher,
};
#[cfg(feature = "update")]
pub use net::{
    BACKGROUND_SHARE, DEFAULT_ALLOWED_DOWNLOAD_HOSTS, DOWNLOAD_IDLE, DownloadRequest, FEED_TIMEOUT,
    MAX_REDIRECTS, TransferError, cleanup_stale_downloads, download_verified_asset,
    fetch_feed_bytes, forget_partial, is_public_ip, validate_download_url, validate_feed_url,
};
#[cfg(feature = "update")]
pub use schedule::{
    Gate, RECHECK_FLOOR, RECHECK_INTERVAL, RECHECK_JITTER, RECHECK_TICK, RETRY_FIRST,
    RETRY_LONGEST, Recheck, Skip, TransferCause, awake, clock, random_sample, recheck_delay,
    retry_delay, spread,
};
#[cfg(feature = "update")]
pub use status::{
    Lang, StatusState, UpdateError, format_status, format_status_ar, format_status_en,
};
#[cfg(feature = "update")]
pub use verify::{
    CURRENT_TARGET, DEFAULT_MAX_ASSET_BYTES, DEFAULT_MAX_FEED_BYTES, ReleaseAsset, ReleaseEnvelope,
    ReleaseManifest, VerifiedUpdate, VerifyOptions, decode_hex, encode_hex, is_allowed_upgrade,
    sign_manifest, verify_feed_bytes, verifying_key_from_bytes, verifying_key_from_hex,
};

#[cfg(feature = "update")]
use std::{path::PathBuf, sync::atomic::AtomicBool, time::Duration};
#[cfg(feature = "update")]
use url::Url;

/// Parameterized configuration for a suite application's self-updater.
#[cfg(feature = "update")]
#[derive(Clone, Debug)]
pub struct UpdateConfig {
    /// English application name (e.g. `"Nosos"`).
    pub app_name: String,
    /// Arabic application name (e.g. `"نصوص"`).
    pub app_name_ar: String,
    /// Currently running semver version (e.g. `env!("CARGO_PKG_VERSION")`).
    pub current_version: String,
    /// HTTPS URL of the signed `release.json` feed.
    pub feed_url: String,
    /// 32-byte Ed25519 verifying (public) key.
    pub verifying_key: [u8; 32],
    /// Exact hostnames permitted when downloading update payloads or following
    /// redirects. Automatically includes the GitHub release hosts and the feed
    /// host when built with [`UpdateConfig::new`].
    pub allowed_download_hosts: Vec<String>,
    /// Optional base URL used when a manifest asset omits an explicit `url`
    /// field, e.g. `"https://github.com/Hamza-Labs-Core/Nosos/releases/download"`.
    pub download_base_url: Option<String>,
    /// Per-user installation directory.
    pub install_dir: PathBuf,
    /// Private staging directory for partial downloads, watermarks, and logs.
    pub staging_dir: PathBuf,
    /// Target key in `release.json` (`windows-x64`, `macos-arm64`, `linux-x64`).
    pub target: String,
    /// Whether to consider pre-release versions when running a stable release.
    pub allow_prerelease: bool,
    /// Require a positive `published` timestamp in the signed feed.
    pub require_published_timestamp: bool,
    /// Minimum accepted Unix timestamp (anti-rollback floor).
    pub release_floor: u64,
    /// Maximum feed JSON size in bytes (default: 64 KiB).
    pub max_feed_bytes: usize,
    /// Maximum download size in bytes (default: 100 MiB).
    pub max_asset_bytes: u64,
    /// Feed HTTP request timeout (default: 15s).
    pub feed_timeout: Duration,
    /// Download per-read idle timeout (default: 60s).
    pub download_idle_timeout: Duration,
    /// Windows Authenticode verification policy (default: [`AuthenticodePolicy::VerifyIfSigned`]).
    pub authenticode_policy: AuthenticodePolicy,
    /// Optional expected Windows Authenticode signer subject substring
    /// (e.g. `"Open Source Developer Mahmoud Darwish"`). Checked whenever
    /// Authenticode verification runs and finds a signature (or always under
    /// [`AuthenticodePolicy::RequireValid`]).
    pub expected_publisher: Option<String>,
    /// Optional diagnostic log file path (defaults to `staging_dir/update.log`).
    pub log_file: Option<PathBuf>,
    /// Explicit test hook allowing `http://127.0.0.1:...` / `http://[::1]:...`
    /// loopback servers during unit tests. Always `false` by default.
    allow_insecure_loopback: bool,
}

#[cfg(feature = "update")]
impl UpdateConfig {
    /// Creates an [`UpdateConfig`] with secure defaults and standard per-user
    /// install/staging directories.
    pub fn new(
        app_name: impl Into<String>,
        app_name_ar: impl Into<String>,
        current_version: impl Into<String>,
        feed_url: impl Into<String>,
        verifying_key: [u8; 32],
    ) -> Result<Self, UpdateError> {
        let app_name = app_name.into();
        let app_name_ar = app_name_ar.into();
        let current_version = current_version.into();
        let feed_url = feed_url.into();
        let install_dir = default_install_dir(&app_name)?;
        let staging_dir = default_staging_dir(&app_name)?;
        Ok(Self::with_dirs(
            app_name,
            app_name_ar,
            current_version,
            feed_url,
            verifying_key,
            install_dir,
            staging_dir,
        ))
    }

    /// Creates an [`UpdateConfig`] with explicit `install_dir` and `staging_dir`.
    pub fn with_dirs(
        app_name: impl Into<String>,
        app_name_ar: impl Into<String>,
        current_version: impl Into<String>,
        feed_url: impl Into<String>,
        verifying_key: [u8; 32],
        install_dir: PathBuf,
        staging_dir: PathBuf,
    ) -> Self {
        let feed_url = feed_url.into();
        let mut allowed_download_hosts: Vec<String> = DEFAULT_ALLOWED_DOWNLOAD_HOSTS
            .iter()
            .map(|h| (*h).to_owned())
            .collect();
        if let Ok(parsed) = Url::parse(&feed_url)
            && let Some(host) = parsed.host_str()
            && !allowed_download_hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(host))
        {
            allowed_download_hosts.push(host.to_owned());
        }
        let log_file = Some(staging_dir.join("update.log"));
        Self {
            app_name: app_name.into(),
            app_name_ar: app_name_ar.into(),
            current_version: current_version.into(),
            feed_url,
            verifying_key,
            allowed_download_hosts,
            download_base_url: None,
            install_dir,
            staging_dir,
            target: CURRENT_TARGET.to_owned(),
            allow_prerelease: false,
            require_published_timestamp: true,
            release_floor: 0,
            max_feed_bytes: DEFAULT_MAX_FEED_BYTES,
            max_asset_bytes: DEFAULT_MAX_ASSET_BYTES,
            feed_timeout: FEED_TIMEOUT,
            download_idle_timeout: DOWNLOAD_IDLE,
            authenticode_policy: AuthenticodePolicy::VerifyIfSigned,
            expected_publisher: None,
            log_file,
            allow_insecure_loopback: false,
        }
    }

    /// Convenience constructor for a Maktab GitHub repository (`owner/repo`,
    /// e.g. `"Hamza-Labs-Core/Nosos"`), pointing the feed at the repository's
    /// latest release `release.json` asset and downloads at its GitHub releases.
    pub fn for_github_repo(
        app_name: impl Into<String>,
        app_name_ar: impl Into<String>,
        current_version: impl Into<String>,
        github_repo: &str,
        verifying_key: [u8; 32],
    ) -> Result<Self, UpdateError> {
        let repo = github_repo.trim().trim_matches('/');
        let feed_url = format!("https://github.com/{repo}/releases/latest/download/release.json");
        let mut cfg = Self::new(
            app_name,
            app_name_ar,
            current_version,
            feed_url,
            verifying_key,
        )?;
        cfg.download_base_url = Some(format!("https://github.com/{repo}/releases/download"));
        Ok(cfg)
    }

    /// Explicit test hook allowing `http://127.0.0.1:<port>` or
    /// `http://[::1]:<port>` during local integration tests. Never enable this
    /// in production builds.
    pub fn set_allow_insecure_loopback_for_tests(&mut self, allow: bool) {
        self.allow_insecure_loopback = allow;
    }

    /// Returns whether the explicit loopback test hook is enabled.
    pub fn allows_insecure_loopback(&self) -> bool {
        self.allow_insecure_loopback
    }

    /// Default release asset filename matching `.github/workflows/release.yml`.
    pub fn default_asset_filename(&self, version: &str, target: &str) -> String {
        if target.starts_with("windows-") {
            format!("{}Setup-{version}-{target}.exe", self.app_name)
        } else {
            format!("{}-{version}-{target}.tar.gz", self.app_name)
        }
    }

    /// Resolves the download URL for a verified update, using `asset.url` if
    /// present, otherwise combining `download_base_url` with `asset.filename`
    /// or [`Self::default_asset_filename`].
    pub fn resolve_download_url(&self, update: &VerifiedUpdate) -> Result<String, UpdateError> {
        if let Some(url) = &update.asset.url {
            return Ok(url.clone());
        }
        let Some(base) = &self.download_base_url else {
            return Err(UpdateError::MissingDownloadUrl);
        };
        let version = update.version.to_string();
        let filename = update
            .asset
            .filename
            .clone()
            .unwrap_or_else(|| self.default_asset_filename(&version, &update.target));
        let base = base.trim_end_matches('/');
        Ok(format!("{base}/v{version}/{filename}"))
    }

    /// Formats `state` in `lang` using this config's English/Arabic app name.
    pub fn format_status(&self, state: &StatusState, lang: Lang) -> String {
        format_status(state, lang, &self.app_name, &self.app_name_ar)
    }

    /// User-Agent sent on update HTTP requests.
    pub fn user_agent(&self) -> String {
        format!("{}/{}", self.app_name, self.current_version)
    }

    /// Builds [`VerifyOptions`] from this configuration.
    pub fn verify_options(&self) -> VerifyOptions {
        VerifyOptions {
            max_feed_bytes: self.max_feed_bytes,
            max_asset_bytes: self.max_asset_bytes,
            allow_prerelease: self.allow_prerelease,
            require_published: self.require_published_timestamp,
            release_floor: self.release_floor,
            watermark_dir: Some(self.staging_dir.clone()),
            log_file: self.log_file.clone(),
        }
    }
}

/// High-level updater coordinating feed checks, streaming downloads,
/// scheduling, and safe install handoff.
#[cfg(feature = "update")]
#[derive(Debug)]
pub struct Updater {
    config: UpdateConfig,
    recheck: Recheck,
    status: StatusState,
}

#[cfg(feature = "update")]
impl Updater {
    /// Creates a new [`Updater`] for `config`.
    pub fn new(config: UpdateConfig) -> Self {
        Self {
            config,
            recheck: Recheck::new(),
            status: StatusState::Idle,
        }
    }

    /// Returns the active [`UpdateConfig`].
    pub fn config(&self) -> &UpdateConfig {
        &self.config
    }

    /// Returns a mutable reference to the active [`UpdateConfig`].
    pub fn config_mut(&mut self) -> &mut UpdateConfig {
        &mut self.config
    }

    /// Returns the background scheduler state.
    pub fn scheduler(&self) -> &Recheck {
        &self.recheck
    }

    /// Returns a mutable reference to the background scheduler state.
    pub fn scheduler_mut(&mut self) -> &mut Recheck {
        &mut self.recheck
    }

    /// Returns the current [`StatusState`].
    pub fn status(&self) -> &StatusState {
        &self.status
    }

    /// Sets the current [`StatusState`].
    pub fn set_status(&mut self, status: StatusState) {
        self.status = status;
    }

    /// Formats the current status in `lang`.
    pub fn formatted_status(&self, lang: Lang) -> String {
        self.config.format_status(&self.status, lang)
    }

    /// Removes stale downloaded files from older or current versions.
    pub fn cleanup_stale(&self) {
        cleanup_stale_downloads(
            &self.config.staging_dir,
            &self.config.app_name,
            &self.config.target,
            &self.config.current_version,
        );
    }

    /// Fetches and cryptographically verifies the remote signed feed.
    /// Returns `Ok(Some(update))` when a newer version is available, or
    /// `Ok(None)` when already up to date.
    pub fn check_for_update(&self) -> Result<Option<VerifiedUpdate>, TransferError> {
        self.check_for_update_internal(None)
    }

    fn check_for_update_internal(
        &self,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<VerifiedUpdate>, TransferError> {
        if cancelled.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(TransferError::stalled(UpdateError::Cancelled));
        }
        let key = verifying_key_from_bytes(&self.config.verifying_key)?;
        let data = fetch_feed_bytes(
            &self.config.feed_url,
            Some(&self.config.allowed_download_hosts),
            self.config.max_feed_bytes,
            self.config.feed_timeout,
            &self.config.user_agent(),
            self.config.allow_insecure_loopback,
            self.config.log_file.as_deref(),
        )?;
        if cancelled.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(TransferError::stalled(UpdateError::Cancelled));
        }
        let verified = verify_feed_bytes(
            &data,
            &key,
            &self.config.current_version,
            &self.config.target,
            &self.config.verify_options(),
        )?;
        if cancelled.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(TransferError::stalled(UpdateError::Cancelled));
        }
        if verified.is_none() {
            forget_partial(
                &self.config.staging_dir,
                &self.config.app_name,
                &self.config.target,
            );
        }
        Ok(verified)
    }

    /// Downloads and verifies the asset for `update` into `staging_dir`.
    pub fn download_update(
        &self,
        update: &VerifiedUpdate,
        asked: &AtomicBool,
    ) -> Result<StagedUpdate, TransferError> {
        self.download_update_internal(update, asked, None)
    }

    /// Downloads and verifies the asset for `update` into `staging_dir`,
    /// stopping cooperatively when `cancelled` becomes `true` while preserving
    /// partial progress for resume.
    pub fn download_update_with_cancel(
        &self,
        update: &VerifiedUpdate,
        asked: &AtomicBool,
        cancelled: &AtomicBool,
    ) -> Result<StagedUpdate, TransferError> {
        self.download_update_internal(update, asked, Some(cancelled))
    }

    fn download_update_internal(
        &self,
        update: &VerifiedUpdate,
        asked: &AtomicBool,
        cancelled: Option<&AtomicBool>,
    ) -> Result<StagedUpdate, TransferError> {
        let url = self.config.resolve_download_url(update)?;
        let version = update.version.to_string();
        let req = DownloadRequest {
            app_name: &self.config.app_name,
            version: &version,
            target: &update.target,
            url: &url,
            asset: &update.asset,
            staging_dir: &self.config.staging_dir,
            allowed_hosts: &self.config.allowed_download_hosts,
            asked,
            cancelled,
            idle_timeout: self.config.download_idle_timeout,
            user_agent: &self.config.user_agent(),
            allow_insecure_loopback: self.config.allow_insecure_loopback,
            log_file: self.config.log_file.as_deref(),
        };
        let path = download_verified_asset(&req)?;
        Ok(StagedUpdate {
            version,
            target: update.target.clone(),
            path,
            asset: update.asset.clone(),
        })
    }

    /// Checks the signed feed and, if a newer version is available, downloads
    /// and verifies it into `staging_dir`.
    pub fn check_and_stage(
        &self,
        asked: &AtomicBool,
    ) -> Result<Option<StagedUpdate>, TransferError> {
        self.cleanup_stale();
        let Some(update) = self.check_for_update()? else {
            return Ok(None);
        };
        self.download_update(&update, asked).map(Some)
    }

    /// Checks the signed feed and, if a newer version is available, downloads
    /// and verifies it into `staging_dir`, checking `cancelled` cooperatively.
    pub fn check_and_stage_with_cancel(
        &self,
        asked: &AtomicBool,
        cancelled: &AtomicBool,
    ) -> Result<Option<StagedUpdate>, TransferError> {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(TransferError::stalled(UpdateError::Cancelled));
        }
        self.cleanup_stale();
        let Some(update) = self.check_for_update_internal(Some(cancelled))? else {
            return Ok(None);
        };
        self.download_update_with_cancel(&update, asked, cancelled)
            .map(Some)
    }

    /// Launches a verified Windows `maktab-setup` update installer.
    pub fn handoff_windows(
        &self,
        staged: &StagedUpdate,
        quiet: bool,
        lang: Lang,
        wait_for_exit: bool,
    ) -> Result<WindowsHandoffResult, UpdateError> {
        launch_windows_setup(
            staged,
            WindowsHandoffOptions {
                quiet,
                lang,
                wait_for_exit,
                authenticode: self.config.authenticode_policy,
                wait_pid: None,
                relaunch: false,
            },
            self.config.log_file.as_deref(),
        )
    }

    /// Launches a verified Windows `maktab-setup` installer configured for an
    /// in-app self-update: waits for this process to exit (`--wait-pid`),
    /// installs quietly, relaunches the updated app on success (`--relaunch`),
    /// and shows the setup error window if installation fails.
    pub fn handoff_windows_in_app(
        &self,
        staged: &StagedUpdate,
        lang: Lang,
    ) -> Result<WindowsHandoffResult, UpdateError> {
        handoff::launch_setup_with_publisher(
            staged,
            WindowsHandoffOptions::for_in_app_update(lang, self.config.authenticode_policy),
            self.config.expected_publisher.as_deref(),
            self.config.log_file.as_deref(),
        )
    }

    /// Launches a verified Windows/Unix setup binary using the supervised
    /// `--update <lang> <Dark|Light> <sha256:size>` protocol (with Windows
    /// handle pinning, Linux `memfd_create` sealing, or macOS 0700 private
    /// copy).
    pub fn handoff_supervised_update(
        &self,
        staged: &StagedUpdate,
        lang: Lang,
        dark: bool,
    ) -> Result<std::process::Child, UpdateError> {
        handoff_supervised_update(
            staged,
            lang,
            dark,
            self.config.authenticode_policy,
            self.config.expected_publisher.as_deref(),
            self.config.log_file.as_deref(),
        )
    }

    /// Atomically extracts and installs a verified macOS/Linux `.tar.gz` update.
    pub fn handoff_unix_archive(
        &self,
        staged: &StagedUpdate,
        expected_relative_exe: Option<&std::path::Path>,
    ) -> Result<PathBuf, UpdateError> {
        install_tar_gz_atomically(
            staged,
            &self.config.app_name,
            &self.config.install_dir,
            expected_relative_exe,
            DEFAULT_MAX_UNPACKED_BYTES,
            self.config.log_file.as_deref(),
        )
    }
}

/// Start helpers without allocating a console. GUI windows and redirected streams still work.
pub fn command_without_console(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let command = std::process::Command::new(program);
    #[cfg(windows)]
    let command = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut hidden = command;
        hidden.creation_flags(CREATE_NO_WINDOW);
        hidden
    };
    command
}

#[cfg(all(test, feature = "update"))]
mod tests;
