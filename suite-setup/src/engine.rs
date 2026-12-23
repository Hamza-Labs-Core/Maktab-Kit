// SPDX-License-Identifier: MPL-2.0
//! Core orchestration engine for Maktab Setup (`MaktabSetup-windows-x64.exe`):
//! feed discovery, state classification (not installed / up to date / update
//! available / unknown newer / unknown installed version), safe private
//! staging, open-app & unknown-version prompting, post-install version
//! verification, cancellation, partial failure isolation, retry-failed-only
//! (including refetched feeds & skipped/unconfirmed apps), structured
//! language-independent state for live EN/AR switching, CLI parsing, and clear
//! exit codes.

use crate::{
    catalog::{AppId, AppSpec, InstallInspector, InstalledState, SUITE_OFFICIAL_DOWNLOAD_URL},
    platform::{
        STAGE_LOCK_FILE, STAGE_MARKER_FILE, cleanup_app_stage_dir, generate_stage_dir_name,
        write_stage_marker_to,
    },
    source::{InstallerRunner, PackageSource, RunQuietError},
};
use maktab_kit::update::{
    closing::CancelGate,
    handoff::StagedUpdate,
    status::{Lang, UpdateError},
    verify::{ReleaseAsset, VerifyOptions, verify_feed_bytes},
};
use semver::Version;
use std::{
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Z3: Coordinated cancellation handle for a Maktab Setup batch.
///
/// Combines a batch-level `AtomicBool` (for downloads and blocking subsequent
/// apps) with the active per-app `CancelGate` (`Preparing -> Cancelled | Committing`)
/// so cancelling right before `Command::status` aborts cleanly without launching
/// the child process, while cancelling after `begin_commit()` lets the current
/// child finish and prevents remaining apps from starting.
#[derive(Default)]
pub struct SuiteCancel {
    batch: AtomicBool,
    active_gate: Mutex<Option<Arc<CancelGate>>>,
}

impl SuiteCancel {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn reset(&self) {
        self.batch.store(false, Ordering::Release);
        *self.active_gate.lock().unwrap() = None;
    }

    pub fn request_cancel(&self) {
        self.batch.store(true, Ordering::Release);
        if let Some(gate) = self.active_gate.lock().unwrap().as_ref() {
            let _ = gate.request_cancel();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.batch.load(Ordering::Acquire)
    }

    /// Registers a fresh per-app `CancelGate` in `Preparing` (immediately
    /// transitioning it to `Cancelled` if the batch is already cancelled).
    pub fn begin_app_gate(&self) -> Arc<CancelGate> {
        let gate = Arc::new(CancelGate::new());
        let mut slot = self.active_gate.lock().unwrap();
        if self.batch.load(Ordering::Acquire) {
            let _ = gate.request_cancel();
        }
        *slot = Some(gate.clone());
        gate
    }

    pub fn clear_app_gate(&self) {
        *self.active_gate.lock().unwrap() = None;
    }
}

/// Appends one structured trace record to `log_file` (never failing the install).
pub fn log_suite_event(log_file: Option<&Path>, level: &str, event: &str, detail: &str) {
    tracing::info!(level, event, detail);
    let Some(path) = log_file else { return };
    #[cfg(unix)]
    if let Err(error) = maktab_kit::update::fs_ops::pin_parents(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let clean: String = detail
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    if let Ok(mut f) = opts.open(path) {
        let _ = writeln!(f, "{ts} [{level}] {event}: {clean}");
    }
}

/// Well-defined process exit codes for `--quiet` and interactive runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SuiteExitCode {
    /// All requested apps installed, updated, or were already up to date.
    Success = 0,
    /// All attempted apps failed.
    Failed = 1,
    /// Some apps succeeded and at least one failed.
    PartialFailure = 2,
    /// User cancelled installation midway.
    Cancelled = 3,
    /// Invalid command-line arguments.
    InvalidArgs = 4,
    /// Offline: unable to reach any release feed.
    Offline = 5,
    /// Incomplete: no hard errors, but at least one selected app was skipped
    /// (open app / unknown installed version) or could not be confirmed after
    /// setup exited 0.
    Incomplete = 6,
}

/// Parsed command-line options (`--quiet`, `--apps=a,b`, `--lang=ar|en`, `--close`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CliArgs {
    pub quiet: bool,
    pub apps: Option<Vec<AppId>>,
    pub lang: Option<Lang>,
    /// Allow closing open apps in `--quiet` mode (only passed to setups whose
    /// version supports `--close`; others still skip cleanly so unsaved work is
    /// never lost and v0.9.2 setups never fail with "Unknown option").
    pub close: bool,
}

impl CliArgs {
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut out = Self::default();
        for arg in args {
            let Some(s) = arg.to_str() else {
                return Err("Non-UTF-8 command-line argument".into());
            };
            match s {
                "--quiet" | "/quiet" | "/S" => out.quiet = true,
                "--close" => out.close = true,
                "--lang=ar" => out.lang = Some(Lang::Ar),
                "--lang=en" => out.lang = Some(Lang::En),
                _ if s.starts_with("--apps=") => {
                    let list = &s["--apps=".len()..];
                    let mut selected = Vec::new();
                    for item in list.split(',').filter(|p| !p.trim().is_empty()) {
                        let id = AppId::parse(item)
                            .ok_or_else(|| format!("Unknown app '{item}' in --apps"))?;
                        if !selected.contains(&id) {
                            selected.push(id);
                        }
                    }
                    if selected.is_empty() {
                        return Err("--apps requires at least one app name".into());
                    }
                    out.apps = Some(selected);
                }
                _ => return Err(format!("Unknown option '{s}'")),
            }
        }
        Ok(out)
    }
}

/// Decision made when a selected app is running or has an unknown installed version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenAppDecision {
    /// Proceed (for open apps: close cooperatively if supported, or recheck
    /// after user manually closed it; for unknown version: replace & continue).
    CloseAndContinue,
    /// Skip this app for now and continue with the remaining apps.
    Skip,
    /// Cancel the entire suite installation.
    Cancel,
}

/// Structured, language-independent reason stored in [`AppAvailability`] and
/// [`AppRunState`] so switching English/Arabic mid-run re-localizes everything
/// cleanly without mixed languages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SuiteReason {
    #[cfg(target_os = "linux")]
    MissingLibrary(crate::unix::libraries::Missing),
    Update(UpdateError),
    OpenAppSkipped {
        app_en: String,
        app_ar: String,
    },
    UnknownVersionSkipped {
        app_en: String,
        app_ar: String,
    },
    UnconfirmedInstall {
        expected: Version,
        observed: InstalledState,
    },
    StagingIo(String),
    /// Z8: Feed uses a rotated signing key or newer schema unsupported by this
    /// Maktab Setup binary; user should download the latest Maktab Setup.
    SuiteUpgradeRequired {
        detail: String,
    },
}

impl SuiteReason {
    fn disk_full(&self) -> bool {
        let (Self::Update(UpdateError::Io(detail)) | Self::StagingIo(detail)) = self else {
            return false;
        };
        let low = detail.to_ascii_lowercase();
        [
            "no space",
            "not enough space",
            "insufficient disk space",
            "disk full",
            "disk is full",
            "storagefull",
            "os error 28",
            "os error 112",
            "os error 39",
        ]
        .iter()
        .any(|pattern| low.contains(pattern))
    }

    pub fn localize(&self, lang: Lang) -> String {
        match self {
            #[cfg(target_os = "linux")]
            SuiteReason::MissingLibrary(lib) => match lang {
                Lang::En => format!(
                    "This app needs {} to open. Install it, then try again.",
                    lib.package
                ),
                Lang::Ar => format!(
                    "يحتاج هذا التطبيق إلى {} ليفتح. ثبّت الحزمة ثم أعد المحاولة.",
                    lib.package
                ),
            },
            SuiteReason::Update(UpdateError::Io(d)) if self.disk_full() => match lang {
                Lang::En => format!(
                    "Not enough free disk space to complete the download. Free some space and retry. ({d})"
                ),
                Lang::Ar => format!(
                    "لا توجد مساحة كافية على القرص لإكمال التنزيل. أفرغ بعض المساحة ثم أعد المحاولة. ({d})"
                ),
            },
            SuiteReason::Update(err) => {
                let summary = err.message(lang);
                let detail = match err {
                    UpdateError::AuthenticodeFailed(d)
                    | UpdateError::LaunchFailed(d)
                    | UpdateError::Network(d)
                    | UpdateError::Io(d)
                    | UpdateError::InvalidUrl(d)
                    | UpdateError::DisallowedHost(d)
                    | UpdateError::PrivateAddress(d)
                    | UpdateError::InvalidVersion(d)
                        if !d.is_empty() && !summary.contains(d.as_str()) =>
                    {
                        Some(d.as_str())
                    }
                    _ => None,
                };
                match detail {
                    Some(d) => format!("{summary} ({d})"),
                    None => summary,
                }
            }
            SuiteReason::OpenAppSkipped { app_en, app_ar } => match lang {
                Lang::En => format!("Skipped because {app_en} is still open. Close it and retry."),
                Lang::Ar => format!("تم التخطي لأن {app_ar} ما يزال مفتوحاً. أغلقه ثم أعد المحاولة."),
            },
            SuiteReason::UnknownVersionSkipped { app_en, app_ar } => match lang {
                Lang::En => format!(
                    "Skipped because the installed version of {app_en} could not be determined."
                ),
                Lang::Ar => {
                    format!("تم التخطي لتعذّر معرفة الإصدار المثبّت حالياً من {app_ar}.")
                }
            },
            SuiteReason::UnconfirmedInstall { expected, observed } => match (lang, observed) {
                (Lang::En, InstalledState::NotInstalled) => format!(
                    "Setup exited normally, but version {expected} was not found after installation."
                ),
                (Lang::En, InstalledState::Installed(found)) => format!(
                    "Setup exited normally, but installed version is still {found} instead of {expected}."
                ),
                (Lang::En, InstalledState::InstalledUnknownVersion) => format!(
                    "Setup exited normally, but the installed version could not be confirmed as {expected}."
                ),
                (Lang::Ar, InstalledState::NotInstalled) => format!(
                    "انتهى المثبّت دون خطأ، لكن تعذّر العثور على الإصدار {expected} بعد التثبيت."
                ),
                (Lang::Ar, InstalledState::Installed(found)) => format!(
                    "انتهى المثبّت دون خطأ، لكن الإصدار المثبّت ما يزال {found} بدلاً من {expected}."
                ),
                (Lang::Ar, InstalledState::InstalledUnknownVersion) => {
                    format!("انتهى المثبّت دون خطأ، لكن تعذّر تأكيد تثبيت الإصدار {expected}.")
                }
            },
            SuiteReason::StagingIo(msg) => match lang {
                Lang::En => format!("Could not prepare private staging folder: {msg}"),
                Lang::Ar => format!("تعذّر تجهيز مجلد التجهيز المؤقت: {msg}"),
            },
            SuiteReason::SuiteUpgradeRequired { detail } => match lang {
                Lang::En => format!(
                    "This release feed requires a newer Maktab Setup ({detail}). Download the latest Maktab Setup from {SUITE_OFFICIAL_DOWNLOAD_URL}."
                ),
                Lang::Ar => format!(
                    "يتطلب موجز الإصدار هذا نسخة أحدث من إعداد مكتب ({detail}). نزّل أحدث إعداد مكتب من {SUITE_OFFICIAL_DOWNLOAD_URL}."
                ),
            },
        }
    }
}

/// Z8: Returns `true` when an `UpdateError` indicates a rotated signing key or
/// newer unsupported feed format where retrying with the same binary cannot help.
pub fn is_feed_upgrade_required_error(err: &UpdateError) -> bool {
    matches!(
        err,
        UpdateError::InvalidSignature
            | UpdateError::MalformedSignature
            | UpdateError::MalformedFeed(_)
            | UpdateError::InvalidVersion(_)
    )
}

/// Z8: Compares the current Maktab Setup version against a latest GitHub
/// release tag (e.g. `"v0.9.3"`), returning `Some(newer)` when a newer stable
/// Maktab Setup exists.
pub fn parse_newer_suite_version(current: &str, latest_tag: &str) -> Option<Version> {
    let cur = Version::parse(current.trim().trim_start_matches('v')).ok()?;
    let trimmed = latest_tag.trim().trim_start_matches('v');
    let latest = Version::parse(trimmed).ok()?;
    if !latest.pre.is_empty() {
        return None;
    }
    (latest > cur).then_some(latest)
}

/// High-level availability/install status for one suite application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppAvailability {
    Checking,
    NotInstalled {
        latest: Version,
    },
    UpdateAvailable {
        installed: Version,
        latest: Version,
    },
    UpToDate {
        installed: Version,
    },
    /// Local install is newer than the official release feed — NEVER downgrade!
    UnknownNewer {
        installed: Version,
        feed_latest: Version,
    },
    /// Executable exists without a readable version; must ask before replacing
    /// (and skipped as incomplete in quiet mode).
    InstalledUnknownVersion {
        latest: Version,
    },
    /// Feed could not be reached or verified.
    FeedFailed {
        installed: InstalledState,
        offline: bool,
        reason: SuiteReason,
    },
    /// Z8: Feed uses a newer schema or rotated key; requires downloading a newer
    /// Maktab Setup instead of offering endless Retry.
    FeedUpgradeRequired {
        installed: InstalledState,
        reason: SuiteReason,
    },
    /// Minor: App cannot be installed through Maktab Setup yet (post-new-kit
    /// floor is unset or the signed feed is still on an older setup); shown
    /// unticked with plain wording and a link to its own official download page.
    NotAvailableHereYet {
        installed: InstalledState,
        download_url: String,
    },
}

/// Live execution status for one app during an install/update batch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AppRunState {
    #[default]
    Idle,
    Queued,
    Downloading {
        received: u64,
        total: u64,
    },
    Verifying,
    WaitingClose,
    WaitingUnknownConfirm,
    Installing,
    Done {
        version: Version,
        was_update: bool,
    },
    /// Another updater installed `version` (`>= target`) before this app ran;
    /// show the actual version found and note that nothing was needed.
    AlreadyCurrent {
        version: Version,
    },
    Unconfirmed {
        expected: Version,
        observed: InstalledState,
    },
    Skipped(SuiteReason),
    Cancelled,
    Failed(SuiteReason),
}

/// Full tracked entry for one app in the suite installer.
#[derive(Clone, Debug)]
pub struct AppEntry {
    pub kept: Vec<PathBuf>,
    pub spec: AppSpec,
    pub selected: bool,
    pub availability: AppAvailability,
    pub verified_asset: Option<(Version, ReleaseAsset)>,
    pub run_state: AppRunState,
}

impl AppEntry {
    pub fn new(spec: AppSpec, selected: bool) -> Self {
        Self {
            spec,
            selected,
            kept: Vec::new(),
            availability: AppAvailability::Checking,
            verified_asset: None,
            run_state: AppRunState::Idle,
        }
    }

    /// Actionable guidance without the underlying system or server text.
    pub fn recovery_message(&self, lang: Lang) -> Option<String> {
        if !self.kept.is_empty() && matches!(self.run_state, AppRunState::Done { .. }) {
            let files = self
                .kept
                .iter()
                .filter_map(|p| p.file_name())
                .map(|n| n.to_string_lossy())
                .collect::<Vec<_>>()
                .join(", ");
            return Some(match lang {
                Lang::En => format!("We kept your customized files ({files})."),
                Lang::Ar => format!("احتفظنا بملفاتك المعدّلة ({files})."),
            });
        }
        let reason = match &self.run_state {
            AppRunState::Failed(reason) => reason,
            AppRunState::Idle => match &self.availability {
                AppAvailability::FeedFailed { reason, .. } => reason,
                _ => return None,
            },
            _ => return None,
        };
        #[cfg(target_os = "linux")]
        if matches!(reason, SuiteReason::MissingLibrary(_)) {
            return Some(reason.localize(lang));
        }
        if reason.disk_full() {
            let mb = self.download_bytes().div_ceil(1024 * 1024);
            return Some(match (lang, mb) {
                (Lang::En, 0) => "The disk is full. Free up some space and try again.".into(),
                (Lang::Ar, 0) => "القرص ممتلئ. وفّر مساحة ثم أعد المحاولة.".into(),
                (Lang::En, _) => {
                    format!("The disk is full. Make room for the {mb} MB download and try again.")
                }
                (Lang::Ar, _) => format!("القرص ممتلئ. وفّر مساحة لتنزيل {mb} م.ب ثم أعد المحاولة."),
            });
        }
        if matches!(reason, SuiteReason::Update(UpdateError::Network(_))) {
            return Some(
                match lang {
                    Lang::En => "Couldn’t connect. Check your internet connection and try again.",
                    Lang::Ar => "تعذّر الاتصال. تحقّق من اتصالك بالإنترنت ثم أعد المحاولة.",
                }
                .into(),
            );
        }
        None
    }

    /// Download size in bytes when a verified feed asset is known.
    pub fn download_bytes(&self) -> u64 {
        self.verified_asset.as_ref().map_or(0, |(_, a)| a.size)
    }

    /// Whether this app can be ticked for install/update (already up-to-date and
    /// newer-than-feed apps are left unticked so counts and sizes stay accurate).
    pub fn is_selectable(&self) -> bool {
        matches!(
            self.availability,
            AppAvailability::Checking
                | AppAvailability::NotInstalled { .. }
                | AppAvailability::UpdateAvailable { .. }
                | AppAvailability::InstalledUnknownVersion { .. }
                | AppAvailability::FeedFailed { .. }
        )
    }

    /// Whether this app actually needs downloading/installing right now.
    pub fn needs_action(&self) -> bool {
        matches!(
            self.availability,
            AppAvailability::NotInstalled { .. }
                | AppAvailability::UpdateAvailable { .. }
                | AppAvailability::InstalledUnknownVersion { .. }
        ) && self.verified_asset.is_some()
    }

    /// Whether this app failed, had a failed feed, was skipped, or could not be
    /// confirmed — so Retry can re-attempt it.
    /// Z8: `FeedUpgradeRequired` is intentionally NOT retryable (no endless Retry).
    pub fn is_retryable(&self) -> bool {
        if matches!(
            self.availability,
            AppAvailability::FeedUpgradeRequired { .. }
        ) {
            return false;
        }
        matches!(
            self.run_state,
            AppRunState::Failed(_)
                | AppRunState::Skipped(_)
                | AppRunState::Unconfirmed { .. }
                | AppRunState::Cancelled
        ) || matches!(self.availability, AppAvailability::FeedFailed { .. })
    }

    /// Whether this app is in a hard failure state.
    pub fn is_failed(&self) -> bool {
        matches!(self.run_state, AppRunState::Failed(_))
            || matches!(
                self.availability,
                AppAvailability::FeedFailed { .. } | AppAvailability::FeedUpgradeRequired { .. }
            )
    }

    /// Z8: Whether this app requires downloading a newer Maktab Setup.
    pub fn needs_suite_upgrade(&self) -> bool {
        matches!(
            self.availability,
            AppAvailability::FeedUpgradeRequired { .. }
        )
    }

    /// Whether this app is incomplete (skipped or unconfirmed after exit 0).
    pub fn is_incomplete(&self) -> bool {
        matches!(
            self.run_state,
            AppRunState::Skipped(_) | AppRunState::Unconfirmed { .. }
        )
    }

    /// Whether this app is installed now so it can be offered in "Open installed apps".
    pub fn is_installed_now(&self) -> bool {
        matches!(
            self.run_state,
            AppRunState::Done { .. } | AppRunState::AlreadyCurrent { .. }
        ) || matches!(
            self.availability,
            AppAvailability::UpToDate { .. }
                | AppAvailability::UnknownNewer { .. }
                | AppAvailability::UpdateAvailable { .. }
                | AppAvailability::InstalledUnknownVersion { .. }
                | AppAvailability::NotAvailableHereYet {
                    installed: InstalledState::Installed(_)
                        | InstalledState::InstalledUnknownVersion,
                    ..
                }
        )
    }

    /// Official download page URL when this app is not available in Maktab Setup yet.
    pub fn download_page_url(&self) -> Option<&str> {
        match &self.availability {
            AppAvailability::NotAvailableHereYet { download_url, .. } => {
                Some(download_url.as_str())
            }
            _ => None,
        }
    }

    /// M6: Whether this app is confirmed up to date / current (or finished in this run).
    pub fn is_confirmed_current(&self) -> bool {
        matches!(
            self.run_state,
            AppRunState::Done { .. } | AppRunState::AlreadyCurrent { .. }
        ) || (matches!(self.run_state, AppRunState::Idle)
            && matches!(
                self.availability,
                AppAvailability::UpToDate { .. } | AppAvailability::UnknownNewer { .. }
            ))
    }

    /// M6: Whether this app's release feed could not be checked (or is still checking).
    pub fn could_not_be_checked(&self) -> bool {
        !matches!(
            self.run_state,
            AppRunState::Done { .. } | AppRunState::AlreadyCurrent { .. }
        ) && matches!(
            self.availability,
            AppAvailability::Checking
                | AppAvailability::FeedFailed { .. }
                | AppAvailability::FeedUpgradeRequired { .. }
        )
    }

    /// M4: Whether this app still needs work when continuing an incomplete or
    /// cancelled batch (leaves finished / already-current apps untouched).
    pub fn needs_batch_continue(&self) -> bool {
        if !self.selected
            || matches!(
                self.availability,
                AppAvailability::FeedUpgradeRequired { .. }
            )
        {
            return false;
        }
        if matches!(
            self.run_state,
            AppRunState::Done { .. } | AppRunState::AlreadyCurrent { .. }
        ) {
            return false;
        }
        self.is_retryable() || (matches!(self.run_state, AppRunState::Idle) && self.needs_action())
    }

    /// Full localized detail reason for failed/skipped/unconfirmed/feed-failed rows.
    pub fn detail_reason(&self, lang: Lang) -> Option<String> {
        match &self.run_state {
            AppRunState::Failed(r) | AppRunState::Skipped(r) => Some(r.localize(lang)),
            AppRunState::Unconfirmed { expected, observed } => Some(
                SuiteReason::UnconfirmedInstall {
                    expected: expected.clone(),
                    observed: observed.clone(),
                }
                .localize(lang),
            ),
            _ => match &self.availability {
                AppAvailability::FeedFailed { reason, .. }
                | AppAvailability::FeedUpgradeRequired { reason, .. } => {
                    Some(reason.localize(lang))
                }
                _ => None,
            },
        }
    }
}

/// Summary produced after [`SuiteEngine::refresh_all`] or [`SuiteEngine::retry_failed_feeds`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefreshSummary {
    pub all_offline: bool,
    pub cancelled: bool,
    pub feed_errors: Vec<(AppId, String)>,
}

/// M6: UI phase mirrored in pure Rust so summary text, button labels, retry
/// action, and exit code are all derived from ONE function over per-app states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentationPhase {
    Checking,
    Ready,
    Running,
    OpenApp,
    UnknownVersion,
    PartialFail,
    Cancelled,
    Offline,
    Done,
}

/// O2/O5: Authoritative lifecycle mode passed into THE ONE presentation
/// function [`evaluate_suite_state`]. Every caller (interactive window,
/// `--quiet` mode, refresh completion, batch completion, retry button, close
/// handler) reads `phase`, `batch_summary`, labels, buttons, and `exit_code`
/// from [`evaluate_suite_state`] instead of deciding them separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionMode {
    Checking,
    AfterCheck { cancelled: bool },
    Running,
    PromptOpenApp,
    PromptUnknownVersion,
    AfterBatch { cancelled: bool },
}

/// M4: Distinct retry button semantics — reloading failed feeds on Ready vs
/// continuing an incomplete or cancelled install batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryAction {
    None,
    ReloadFailedFeeds,
    ContinueBatch,
}

/// M6/O2/O5: Single authoritative derivation of phase, batch summary, every
/// summary string, button label, retry action, selection lock, and exit code
/// from the per-app states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuitePresentation {
    pub phase: PresentationPhase,
    pub batch_summary: BatchSummary,
    pub selection_summary: String,
    pub primary_button_label: String,
    pub primary_enabled: bool,
    pub secondary_button_label: String,
    pub retry_action: RetryAction,
    pub retry_button_label: String,
    pub overall_status: String,
    pub exit_code: SuiteExitCode,
    pub all_confirmed_current: bool,
    pub unchecked_apps: Vec<AppId>,
    pub selectable_count: usize,
    pub selected_count: usize,
    pub actionable_count: usize,
    pub total_download_bytes: u64,
    pub has_installed_to_open: bool,
    pub selection_locked: bool,
}

/// M6: Classifies all selected entries into batch tallies & exit code — shared
/// by [`evaluate_suite_presentation`] and [`SuiteEngine::summarize`].
fn classify_selected_entries(entries: &[AppEntry], lang: Lang, cancelled: bool) -> BatchSummary {
    let mut summary = BatchSummary {
        cancelled,
        ..BatchSummary::default()
    };
    let mut selected_feed_offline = 0usize;
    let mut selected_total = 0usize;

    for e in entries {
        if !e.selected {
            continue;
        }
        selected_total += 1;
        match &e.run_state {
            AppRunState::Done { .. } | AppRunState::AlreadyCurrent { .. } => {
                summary.succeeded.push(e.spec.id);
            }
            AppRunState::Skipped(_) => summary.skipped.push(e.spec.id),
            AppRunState::Unconfirmed { .. } => summary.unconfirmed.push(e.spec.id),
            AppRunState::Failed(reason) => {
                summary.failed.push((e.spec.id, reason.localize(lang)));
            }
            AppRunState::Cancelled => {
                summary.cancelled = true;
            }
            _ => match &e.availability {
                AppAvailability::FeedFailed {
                    offline, reason, ..
                } => {
                    if *offline {
                        selected_feed_offline += 1;
                    }
                    summary.failed.push((e.spec.id, reason.localize(lang)));
                }
                AppAvailability::FeedUpgradeRequired { reason, .. } => {
                    summary.failed.push((e.spec.id, reason.localize(lang)));
                }
                AppAvailability::UpToDate { .. } | AppAvailability::UnknownNewer { .. } => {
                    summary.succeeded.push(e.spec.id);
                }
                // Z1: Any selected app that still needs action and has no
                // final state (Idle / Queued / Checking) is INCOMPLETE —
                // never silently dropped into Success!
                _ => {
                    summary.skipped.push(e.spec.id);
                }
            },
        }
    }

    let all_selected_offline = selected_total > 0 && selected_feed_offline == selected_total;
    summary.exit_code = if summary.cancelled {
        SuiteExitCode::Cancelled as u8
    } else if all_selected_offline {
        SuiteExitCode::Offline as u8
    } else if !summary.failed.is_empty() {
        if !summary.succeeded.is_empty() {
            SuiteExitCode::PartialFailure as u8
        } else {
            SuiteExitCode::Failed as u8
        }
    } else if !summary.skipped.is_empty() || !summary.unconfirmed.is_empty() {
        SuiteExitCode::Incomplete as u8
    } else {
        SuiteExitCode::Success as u8
    };
    summary
}

/// O2/O5: Returns `true` iff EVERY entry in `entries` is offline (never true
/// while any healthy app exists!).
pub fn all_entries_offline(entries: &[AppEntry]) -> bool {
    !entries.is_empty()
        && entries.iter().all(|e| {
            matches!(
                e.availability,
                AppAvailability::FeedFailed { offline: true, .. }
            )
        })
}

/// Quiet mode reports every requested app, including those the release
/// gate made unavailable. Never change the live checkbox or launch selection.
pub fn quiet_result(
    entries: &[AppEntry],
    requested: Option<&[AppId]>,
    cancelled: bool,
    lang: Lang,
) -> SuitePresentation {
    let mut report = entries.to_vec();
    for entry in &mut report {
        entry.selected = requested.is_none_or(|ids| ids.contains(&entry.spec.id));
    }
    evaluate_suite_state(&report, SessionMode::AfterBatch { cancelled }, false, lang)
}

/// O2/O5/M6: THE ONE authoritative presentation function deriving phase,
/// batch summary, summary strings, button labels, retry action, selection lock,
/// and process exit code from `entries` and `mode`.
pub fn evaluate_suite_state(
    entries: &[AppEntry],
    mode: SessionMode,
    cancelling: bool,
    lang: Lang,
) -> SuitePresentation {
    let (phase, batch_cancelled) = match mode {
        SessionMode::Checking => (PresentationPhase::Checking, false),
        SessionMode::AfterCheck { cancelled: true } => (PresentationPhase::Cancelled, true),
        SessionMode::AfterCheck { cancelled: false } => {
            if all_entries_offline(entries) {
                (PresentationPhase::Offline, false)
            } else {
                (PresentationPhase::Ready, false)
            }
        }
        SessionMode::Running => (PresentationPhase::Running, false),
        SessionMode::PromptOpenApp => (PresentationPhase::OpenApp, false),
        SessionMode::PromptUnknownVersion => (PresentationPhase::UnknownVersion, false),
        SessionMode::AfterBatch { cancelled } => {
            let bs = classify_selected_entries(entries, lang, cancelled);
            if bs.cancelled {
                (PresentationPhase::Cancelled, true)
            } else if bs.exit_code == SuiteExitCode::Offline as u8 {
                (PresentationPhase::Offline, false)
            } else if !bs.failed.is_empty() || !bs.skipped.is_empty() || !bs.unconfirmed.is_empty()
            {
                (PresentationPhase::PartialFail, false)
            } else {
                (PresentationPhase::Done, false)
            }
        }
    };
    evaluate_suite_presentation(entries, phase, cancelling, batch_cancelled, lang)
}

/// M6: Derives every summary string, button text, retry action, selection lock,
/// and exit code from ONE pure function over `entries` and `phase`.
///
/// Guarantees:
/// - "All apps are up to date" / "جميع التطبيقات محدّثة" is shown ONLY when
///   every app is confirmed current (`UpToDate` / `UnknownNewer` / `Done` /
///   `AlreadyCurrent`).
/// - Whenever any app could not be checked (`FeedFailed`, `FeedUpgradeRequired`,
///   etc.), its name is listed explicitly in `selection_summary`.
/// - `exit_code` matches [`SuiteEngine::summarize`] identically.
pub fn evaluate_suite_presentation(
    entries: &[AppEntry],
    phase: PresentationPhase,
    cancelling: bool,
    batch_cancelled: bool,
    lang: Lang,
) -> SuitePresentation {
    let rtl = lang.is_rtl();
    let selectable_count = entries.iter().filter(|e| e.is_selectable()).count();
    let selected_count = entries
        .iter()
        .filter(|e| e.selected && e.is_selectable())
        .count();
    let actionable_count = entries
        .iter()
        .filter(|e| e.selected && e.needs_action())
        .count();
    let installs = entries
        .iter()
        .filter(|e| {
            e.selected
                && e.needs_action()
                && matches!(e.availability, AppAvailability::NotInstalled { .. })
        })
        .count();
    let updates = actionable_count - installs;
    let total_download_bytes: u64 = entries
        .iter()
        .filter(|e| e.selected && e.needs_action())
        .map(AppEntry::download_bytes)
        .sum();
    let has_installed_to_open = entries.iter().any(|e| {
        matches!(
            e.run_state,
            AppRunState::Done { .. } | AppRunState::AlreadyCurrent { .. }
        ) || (e.selected && e.is_installed_now())
    });

    let all_confirmed_current =
        !entries.is_empty() && entries.iter().all(AppEntry::is_confirmed_current);
    let any_not_available_yet = entries
        .iter()
        .any(|e| matches!(e.availability, AppAvailability::NotAvailableHereYet { .. }));
    let unchecked_apps: Vec<AppId> = entries
        .iter()
        .filter(|e| e.could_not_be_checked())
        .map(|e| e.spec.id)
        .collect();
    let unchecked_names: Vec<&str> = entries
        .iter()
        .filter(|e| e.could_not_be_checked())
        .map(|e| {
            if rtl {
                e.spec.name_ar.as_str()
            } else {
                e.spec.name_en.as_str()
            }
        })
        .collect();
    let unchecked_joined = unchecked_names.join(if rtl { "، " } else { ", " });

    let size_text = format_size(total_download_bytes, rtl);
    let selection_summary = if phase == PresentationPhase::Checking {
        if rtl {
            "جارٍ فحص التطبيقات…".into()
        } else {
            "Checking apps…".into()
        }
    } else if all_confirmed_current {
        if rtl {
            "جميع التطبيقات محدّثة".into()
        } else {
            "All apps are up to date".into()
        }
    } else if selectable_count == 0 {
        if !unchecked_joined.is_empty() {
            if rtl {
                format!("تعذّر التحقق من: {unchecked_joined}")
            } else {
                format!("Could not check: {unchecked_joined}")
            }
        } else if any_not_available_yet {
            if rtl {
                "بعض التطبيقات غير متاحة هنا بعد — استخدم روابط التنزيل أدناه".into()
            } else {
                "Some apps are not available here yet — use their download links below".into()
            }
        } else if rtl {
            "لا توجد تطبيقات للتثبيت".into()
        } else {
            "No apps to install".into()
        }
    } else {
        let base = if rtl {
            format!("{selected_count} محددة · تنزيل {size_text}")
        } else {
            format!("{selected_count} selected · {size_text} download")
        };
        if !unchecked_joined.is_empty() {
            if rtl {
                format!("{base} · تعذّر التحقق: {unchecked_joined}")
            } else {
                format!("{base} · Could not check: {unchecked_joined}")
            }
        } else {
            base
        }
    };

    let has_failed_feeds = entries
        .iter()
        .any(|e| e.selected && matches!(e.availability, AppAvailability::FeedFailed { .. }));
    let has_batch_continue = entries.iter().any(AppEntry::needs_batch_continue);

    let (retry_action, retry_button_label) = match phase {
        PresentationPhase::Ready if has_failed_feeds => (
            RetryAction::ReloadFailedFeeds,
            if rtl {
                "إعادة فحص الموجزات".into()
            } else {
                "Reload failed feeds".into()
            },
        ),
        PresentationPhase::Cancelled if has_batch_continue => (
            RetryAction::ContinueBatch,
            if rtl {
                "متابعة غير المكتمل".into()
            } else {
                "Continue incomplete".into()
            },
        ),
        PresentationPhase::PartialFail if has_batch_continue => (
            RetryAction::ContinueBatch,
            if rtl {
                "إعادة المحاولة".into()
            } else {
                "Retry incomplete".into()
            },
        ),
        _ => (RetryAction::None, String::new()),
    };

    let (primary_button_label, primary_enabled) = match phase {
        PresentationPhase::Done => (if rtl { "تم" } else { "Done" }.into(), true),
        PresentationPhase::PartialFail | PresentationPhase::Cancelled => (
            if rtl {
                "فتح التطبيقات المثبّتة".into()
            } else {
                "Open installed apps".into()
            },
            has_installed_to_open,
        ),
        PresentationPhase::Running => (
            if cancelling {
                if rtl {
                    "جارٍ الإلغاء…".into()
                } else {
                    "Cancelling…".into()
                }
            } else if rtl {
                "جارٍ التثبيت…".into()
            } else {
                "Installing…".into()
            },
            false,
        ),
        PresentationPhase::OpenApp | PresentationPhase::UnknownVersion => (
            if rtl {
                "متوقف مؤقتاً".into()
            } else {
                "Paused".into()
            },
            false,
        ),
        PresentationPhase::Checking => (
            if rtl {
                "جارٍ التحقق…".into()
            } else {
                "Checking…".into()
            },
            false,
        ),
        PresentationPhase::Offline => (
            if rtl {
                "تثبيت وتحديث المحدد (0)".into()
            } else {
                "Install & update selected (0)".into()
            },
            false,
        ),
        PresentationPhase::Ready => (
            match (installs, updates, rtl) {
                (0, 0, true) => "اختر تطبيقًا للتثبيت".into(),
                (0, 0, false) => "Choose apps to install".into(),
                (0, n, true) => format!("تحديث {n}"),
                (0, n, false) => format!("Update {n}"),
                (1, 0, true) => "تثبيت تطبيق واحد".into(),
                (2, 0, true) => "تثبيت تطبيقين".into(),
                (n, 0, true) => format!("تثبيت {n} تطبيقات"),
                (1, 0, false) => "Install 1 app".into(),
                (n, 0, false) => format!("Install {n} apps"),
                (n, m, true) => format!("تثبيت {n} وتحديث {m}"),
                (n, m, false) => format!("Install {n} and update {m}"),
            },
            actionable_count > 0,
        ),
    };

    let secondary_button_label = match phase {
        PresentationPhase::Done
        | PresentationPhase::PartialFail
        | PresentationPhase::Cancelled
        | PresentationPhase::Offline => {
            if rtl {
                "إغلاق".into()
            } else {
                "Close".into()
            }
        }
        PresentationPhase::Checking
        | PresentationPhase::Ready
        | PresentationPhase::Running
        | PresentationPhase::OpenApp
        | PresentationPhase::UnknownVersion => {
            if rtl {
                "إلغاء".into()
            } else {
                "Cancel".into()
            }
        }
    };

    let is_cancelled_effective = batch_cancelled
        || matches!(
            phase,
            PresentationPhase::Cancelled
                | PresentationPhase::Checking
                | PresentationPhase::Running
                | PresentationPhase::OpenApp
                | PresentationPhase::UnknownVersion
        );
    let batch_summary = classify_selected_entries(entries, lang, is_cancelled_effective);
    let exit_code = match phase {
        PresentationPhase::Offline => SuiteExitCode::Offline,
        PresentationPhase::Cancelled
        | PresentationPhase::Checking
        | PresentationPhase::Running
        | PresentationPhase::OpenApp
        | PresentationPhase::UnknownVersion => SuiteExitCode::Cancelled,
        _ => match batch_summary.exit_code {
            0 => SuiteExitCode::Success,
            1 => SuiteExitCode::Failed,
            2 => SuiteExitCode::PartialFailure,
            3 => SuiteExitCode::Cancelled,
            4 => SuiteExitCode::InvalidArgs,
            5 => SuiteExitCode::Offline,
            _ => SuiteExitCode::Incomplete,
        },
    };

    let overall_status = match phase {
        PresentationPhase::Done => {
            let count = entries
                .iter()
                .filter(|e| matches!(e.run_state, AppRunState::Done { .. }))
                .count();
            match (count, rtl) {
                (0, true) => "التطبيقات محدّثة".into(),
                (0, false) => "Apps are up to date".into(),
                (1, true) => "اكتمل إعداد تطبيق واحد".into(),
                (1, false) => "1 app is ready".into(),
                (2, true) => "اكتمل إعداد تطبيقين".into(),
                (_, true) => format!("اكتمل إعداد {count} تطبيقات"),
                (_, false) => format!("{count} apps installed and updated"),
            }
        }
        PresentationPhase::PartialFail => {
            if rtl {
                "اكتمل مع عناصر غير مكتملة — استخدم إعادة المحاولة أدناه".into()
            } else {
                "Completed with incomplete items — use Retry incomplete below".into()
            }
        }
        PresentationPhase::Cancelled => {
            if rtl {
                "تم إلغاء التثبيت — يمكنك متابعة التطبيقات غير المكتملة أو الإغلاق".into()
            } else {
                "Installation cancelled — continue incomplete apps or close".into()
            }
        }
        PresentationPhase::Offline => {
            if rtl {
                "تعذّر الاتصال بموجزات الإصدار".into()
            } else {
                "Unable to reach release feeds".into()
            }
        }
        _ => String::new(),
    };

    // Freeze selection on busy and finished screens (Done / PartialFail / Cancelled / Offline).
    let selection_locked = phase != PresentationPhase::Ready;

    SuitePresentation {
        phase,
        batch_summary,
        selection_summary,
        primary_button_label,
        primary_enabled,
        secondary_button_label,
        retry_action,
        retry_button_label,
        overall_status,
        exit_code,
        all_confirmed_current,
        unchecked_apps,
        selectable_count,
        selected_count,
        actionable_count,
        total_download_bytes,
        has_installed_to_open,
        selection_locked,
    }
}

/// Summary produced after [`SuiteEngine::run_batch`], computed across EVERY
/// selected app's final state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchSummary {
    pub succeeded: Vec<AppId>,
    pub skipped: Vec<AppId>,
    pub unconfirmed: Vec<AppId>,
    pub failed: Vec<(AppId, String)>,
    pub cancelled: bool,
    pub exit_code: u8,
}

/// Callbacks emitted by [`SuiteEngine::run_batch`] for UI updates and prompts.
pub trait ProgressObserver {
    fn on_app_update(&mut self, index: usize, entry: &AppEntry, overall_pct: f32);

    /// Called when `app` is currently running.
    /// `supports_close` is `true` only when the target setup binary supports
    /// `--close`; when `false`, the user must
    /// close the app manually and the engine rechecks `is_running` before
    /// proceeding.
    fn on_open_app(&mut self, app: &AppSpec, supports_close: bool) -> OpenAppDecision;

    /// Called when `app` is already installed on disk but its version cannot be
    /// determined, asking before replacing it.
    fn on_unknown_version(&mut self, app: &AppSpec, target: &Version) -> OpenAppDecision {
        let _ = (app, target);
        OpenAppDecision::Skip
    }
}

/// Headless observer used in `--quiet` mode and unit tests.
pub struct QuietObserver {
    pub allow_close: bool,
}

impl ProgressObserver for QuietObserver {
    fn on_app_update(&mut self, _index: usize, _entry: &AppEntry, _overall_pct: f32) {}

    fn on_open_app(&mut self, _app: &AppSpec, supports_close: bool) -> OpenAppDecision {
        if self.allow_close && supports_close {
            OpenAppDecision::CloseAndContinue
        } else {
            OpenAppDecision::Skip
        }
    }

    fn on_unknown_version(&mut self, _app: &AppSpec, _target: &Version) -> OpenAppDecision {
        // S7: quiet mode never overwrites an unknown installed version; skips as incomplete.
        OpenAppDecision::Skip
    }
}

type FeedFetchResults = Vec<(usize, Result<Vec<u8>, UpdateError>)>;

/// Orchestrates feed checks, cryptographic verification, staging, and quiet
/// installation for the Maktab suite.
pub struct SuiteEngine<S: PackageSource + 'static, R: InstallerRunner, I: InstallInspector> {
    pub entries: Vec<AppEntry>,
    pub target: String,
    pub source: Arc<S>,
    pub runner: R,
    pub inspector: I,
    pub log_file: Option<PathBuf>,
    /// Z9: Optional per-user watermark root directory storing newest verified
    /// `published` timestamp per app (`<watermark_root>/<app_slug>`).
    pub watermark_root: Option<PathBuf>,
}

impl<S: PackageSource + 'static, R: InstallerRunner, I: InstallInspector> SuiteEngine<S, R, I> {
    pub fn new(
        catalog: Vec<AppSpec>,
        selected_filter: Option<&[AppId]>,
        target: impl Into<String>,
        source: S,
        runner: R,
        inspector: I,
        log_file: Option<PathBuf>,
    ) -> Self {
        let entries = catalog
            .into_iter()
            .map(|spec| {
                let selected = selected_filter.is_none_or(|list| list.contains(&spec.id));
                AppEntry::new(spec, selected)
            })
            .collect();
        Self {
            entries,
            target: target.into(),
            source: Arc::new(source),
            runner,
            inspector,
            log_file,
            watermark_root: None,
        }
    }

    /// Configures the per-user feed watermark directory root (Z9).
    pub fn with_watermark_root(mut self, root: Option<PathBuf>) -> Self {
        self.watermark_root = root;
        self
    }

    /// M5: Fetches feeds for `indices` in parallel on detached threads so the
    /// UI and batch never wait on a 15-second timeout when cancelled.
    /// Cancelled requests finish in the background with their result dropped.
    fn fetch_feeds_parallel(
        &self,
        indices: &[usize],
        is_cancelled: &dyn Fn() -> bool,
    ) -> (FeedFetchResults, bool) {
        if is_cancelled() {
            return (Vec::new(), true);
        }
        if indices.is_empty() {
            return (Vec::new(), false);
        }

        let (tx, rx) = mpsc::channel::<(usize, Result<Vec<u8>, UpdateError>)>();
        for &idx in indices {
            let source = Arc::clone(&self.source);
            let spec = self.entries[idx].spec.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let res = source.fetch_feed(&spec);
                let _ = tx.send((idx, res));
            });
        }
        drop(tx);

        let mut received = Vec::with_capacity(indices.len());
        let mut remaining = indices.len();
        while remaining > 0 {
            if is_cancelled() {
                drop(rx);
                return (Vec::new(), true);
            }
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(item) => {
                    if is_cancelled() {
                        drop(rx);
                        return (Vec::new(), true);
                    }
                    received.push(item);
                    remaining -= 1;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        received.sort_by_key(|(idx, _)| *idx);
        (received, is_cancelled())
    }

    /// Applies one fetched feed result to `self.entries[idx]`, enforcing
    /// Ed25519 signature, M3 minimum version floor, Z8 upgrade-required
    /// detection, Z9 watermark check, and M2 weak-registry handling.
    fn apply_feed_result(
        &mut self,
        idx: usize,
        feed_res: Result<Vec<u8>, UpdateError>,
        lang: Lang,
        auto_deselect_current: bool,
    ) -> (bool, Option<String>) {
        let entry = &mut self.entries[idx];
        let installed = self.inspector.inspect(&entry.spec);
        entry.run_state = AppRunState::Idle;
        entry.verified_asset = None;

        let feed_bytes = match feed_res {
            Ok(bytes) => bytes,
            Err(err) => {
                let is_offline = matches!(err, UpdateError::Network(_));
                let reason = SuiteReason::Update(err.clone());
                let msg = reason.localize(lang);
                log_suite_event(
                    self.log_file.as_deref(),
                    "WARN",
                    "suite_feed_fetch_failed",
                    &format!("app={} err={err}", entry.spec.id.slug()),
                );
                entry.availability = AppAvailability::FeedFailed {
                    installed,
                    offline: is_offline,
                    reason,
                };
                return (is_offline, Some(msg));
            }
        };

        let key = match entry.spec.verifying_key() {
            Ok(k) => k,
            Err(err) => {
                let reason = SuiteReason::Update(err);
                let msg = reason.localize(lang);
                entry.availability = AppAvailability::FeedFailed {
                    installed,
                    offline: false,
                    reason,
                };
                return (false, Some(msg));
            }
        };

        let watermark_dir = self
            .watermark_root
            .as_ref()
            .map(|root| root.join(entry.spec.id.slug()));
        let verify_opts = VerifyOptions {
            require_published: true,
            release_floor: 0,
            watermark_dir,
            log_file: self.log_file.clone(),
            ..VerifyOptions::default()
        };
        match verify_feed_bytes(&feed_bytes, &key, "0.0.0", &self.target, &verify_opts) {
            Ok(Some(verified)) => {
                let latest = verified.version;
                // M3/Z9/Minor: When an app's post-new-kit floor is unset OR its
                // signed feed is still below that floor, Maktab Setup refuses
                // to run it and presents plain wording ("Not available here yet")
                // unticked with a link to its own download page.
                if let Err(floor) = entry.spec.check_version_floor(&latest) {
                    let detail = match floor {
                        Some(min_version) => format!(
                            "feed={latest} < floor={min_version} (not available in Maktab Setup yet)"
                        ),
                        None => "post-new-kit floor unset (not available in Maktab Setup yet)"
                            .to_owned(),
                    };
                    log_suite_event(
                        self.log_file.as_deref(),
                        "INFO",
                        "suite_app_not_available_here_yet",
                        &format!("app={} {detail}", entry.spec.id.slug()),
                    );
                    entry.availability = AppAvailability::NotAvailableHereYet {
                        installed,
                        download_url: entry.spec.download_page_url(),
                    };
                    entry.selected = false;
                    return (false, None);
                }
                entry.availability = match installed {
                    InstalledState::NotInstalled => AppAvailability::NotInstalled {
                        latest: latest.clone(),
                    },
                    InstalledState::InstalledUnknownVersion => {
                        AppAvailability::InstalledUnknownVersion {
                            latest: latest.clone(),
                        }
                    }
                    InstalledState::Installed(cur) => match cur.cmp(&latest) {
                        std::cmp::Ordering::Less => AppAvailability::UpdateAvailable {
                            installed: cur,
                            latest: latest.clone(),
                        },
                        std::cmp::Ordering::Equal => AppAvailability::UpToDate { installed: cur },
                        std::cmp::Ordering::Greater => AppAvailability::UnknownNewer {
                            installed: cur,
                            feed_latest: latest.clone(),
                        },
                    },
                };
                if matches!(
                    entry.availability,
                    AppAvailability::NotInstalled { .. }
                        | AppAvailability::UpdateAvailable { .. }
                        | AppAvailability::InstalledUnknownVersion { .. }
                ) {
                    entry.verified_asset = Some((latest, verified.asset));
                } else if auto_deselect_current {
                    // V7: Leave already up-to-date and unknown-newer apps unticked
                    // by default so selection count, download size, and button agree.
                    entry.selected = false;
                }
                (false, None)
            }
            Ok(None) => {
                let reason = SuiteReason::Update(UpdateError::InvalidVersion("0.0.0".into()));
                let msg = reason.localize(lang);
                entry.availability = AppAvailability::FeedFailed {
                    installed,
                    offline: false,
                    reason,
                };
                (false, Some(msg))
            }
            Err(err) => {
                log_suite_event(
                    self.log_file.as_deref(),
                    "ERROR",
                    "suite_feed_verify_failed",
                    &format!("app={} err={err}", entry.spec.id.slug()),
                );
                if is_feed_upgrade_required_error(&err) {
                    // Z8: Unknown feed format or rotated signing key -> prompt
                    // to download the latest Maktab Setup with no endless Retry.
                    let reason = SuiteReason::SuiteUpgradeRequired {
                        detail: err.message(lang),
                    };
                    let msg = reason.localize(lang);
                    entry.availability = AppAvailability::FeedUpgradeRequired { installed, reason };
                    return (false, Some(msg));
                }
                let reason = SuiteReason::Update(err);
                let msg = reason.localize(lang);
                entry.availability = AppAvailability::FeedFailed {
                    installed,
                    offline: false,
                    reason,
                };
                (false, Some(msg))
            }
        }
    }

    fn refresh_indices_with_cancel(
        &mut self,
        indices: &[usize],
        lang: Lang,
        auto_deselect_current: bool,
        cancel: &SuiteCancel,
    ) -> RefreshSummary {
        let mut summary = RefreshSummary::default();
        let is_cancelled = || cancel.is_cancelled();
        let (results, was_cancelled) = self.fetch_feeds_parallel(indices, &is_cancelled);
        if was_cancelled {
            summary.cancelled = true;
            return summary;
        }
        for (idx, feed_res) in results {
            if is_cancelled() {
                summary.cancelled = true;
                return summary;
            }
            let (_is_offline, err_msg) =
                self.apply_feed_result(idx, feed_res, lang, auto_deselect_current);
            if let Some(msg) = err_msg {
                summary.feed_errors.push((self.entries[idx].spec.id, msg));
            }
        }
        // O2: Decide Offline from ALL apps after the refresh/retry so retrying
        // one failed feed never disables healthy apps!
        summary.all_offline = all_entries_offline(&self.entries);
        summary
    }

    /// Z1/M5: Refetches ONLY entries whose feed previously failed (called when
    /// pressing "Reload failed feeds" on the Ready screen before any install has
    /// started), in parallel and cancellable within `< 1s`.
    pub fn retry_failed_feeds_with_cancel(
        &mut self,
        lang: Lang,
        cancel: &SuiteCancel,
    ) -> RefreshSummary {
        let indices: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| {
                matches!(e.availability, AppAvailability::FeedFailed { .. }).then_some(idx)
            })
            .collect();
        self.refresh_indices_with_cancel(&indices, lang, true, cancel)
    }

    /// M5: Inspects installed versions and fetches + cryptographically verifies
    /// every app's signed `release.json` in parallel, responsive to `cancel`.
    pub fn refresh_all_with_cancel(&mut self, lang: Lang, cancel: &SuiteCancel) -> RefreshSummary {
        let _span = tracing::info_span!("suite_refresh_all", target = %self.target).entered();
        let indices: Vec<usize> = (0..self.entries.len()).collect();
        self.refresh_indices_with_cancel(&indices, lang, true, cancel)
    }

    /// Inspects installed versions and fetches + cryptographically verifies
    /// every app's signed `release.json` in parallel.
    pub fn refresh_all(&mut self, lang: Lang) -> RefreshSummary {
        let cancel = SuiteCancel::new();
        self.refresh_all_with_cancel(lang, &cancel)
    }

    /// Runs the install/update batch using a plain `AtomicBool` cancel flag.
    #[cfg(test)]
    pub fn run_batch(
        &mut self,
        lang: Lang,
        retry_failed_only: bool,
        cancel: &AtomicBool,
        observer: &mut dyn ProgressObserver,
    ) -> BatchSummary {
        let suite_cancel = SuiteCancel::new();
        if cancel.load(Ordering::Acquire) {
            suite_cancel.request_cancel();
        }
        self.run_batch_inner(
            lang,
            retry_failed_only,
            Some(cancel),
            &suite_cancel,
            observer,
        )
    }

    /// Z3: Runs the install/update batch with a coordinated [`SuiteCancel`]
    /// holding a per-app `CancelGate` (`Preparing -> Cancelled | Committing`).
    pub fn run_batch_with_cancel(
        &mut self,
        lang: Lang,
        retry_failed_only: bool,
        cancel: &SuiteCancel,
        observer: &mut dyn ProgressObserver,
    ) -> BatchSummary {
        self.run_batch_inner(lang, retry_failed_only, None, cancel, observer)
    }

    fn run_batch_inner(
        &mut self,
        lang: Lang,
        retry_failed_only: bool,
        legacy_cancel: Option<&AtomicBool>,
        cancel: &SuiteCancel,
        observer: &mut dyn ProgressObserver,
    ) -> BatchSummary {
        let _span = tracing::info_span!("suite_run_batch", retry_failed_only).entered();
        let is_cancelled = || {
            cancel.is_cancelled() || legacy_cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
        };
        let mut cancelled = false;

        // S4/M5: On continue/retry, refetch any selected app whose feed
        // previously failed in parallel, checking cancel before, during, and
        // after each request so cancel responds in < 1s without waiting for
        // 15s feed timeouts!
        let mut refetched_indices = Vec::new();
        if retry_failed_only {
            let to_refetch: Vec<usize> = self
                .entries
                .iter()
                .enumerate()
                .filter_map(|(idx, e)| {
                    (e.selected && matches!(e.availability, AppAvailability::FeedFailed { .. }))
                        .then_some(idx)
                })
                .collect();
            if !to_refetch.is_empty() {
                let (results, was_cancelled) =
                    self.fetch_feeds_parallel(&to_refetch, &is_cancelled);
                if was_cancelled {
                    return self.summarize(lang, true);
                }
                for (idx, feed_res) in results {
                    if is_cancelled() {
                        return self.summarize(lang, true);
                    }
                    let _ = self.apply_feed_result(idx, feed_res, lang, false);
                    refetched_indices.push(idx);
                    observer.on_app_update(idx, &self.entries[idx], 0.0);
                }
            }
        }

        // M5: Check cancel BEFORE summarizing even if the resulting queue is empty!
        if is_cancelled() {
            return self.summarize(lang, true);
        }

        let queue: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| {
                if retry_failed_only {
                    // M4: Continue batch covers cancelled, failed, skipped,
                    // unconfirmed, refetched, and unstarted Idle apps while
                    // leaving already-finished apps untouched.
                    ((e.needs_batch_continue() || (e.selected && refetched_indices.contains(&idx)))
                        && e.needs_action())
                    .then_some(idx)
                } else {
                    (e.selected && e.needs_action()).then_some(idx)
                }
            })
            .collect();

        if !queue.is_empty() {
            for &idx in &queue {
                self.entries[idx].run_state = AppRunState::Queued;
                observer.on_app_update(idx, &self.entries[idx], 0.0);
            }

            let total_apps = queue.len() as f32;
            for (pos, &idx) in queue.iter().enumerate() {
                let base_pct = (pos as f32) / total_apps;
                let step_span = 1.0 / total_apps;

                if is_cancelled() {
                    cancelled = true;
                    for &rest in &queue[pos..] {
                        self.entries[rest].run_state = AppRunState::Cancelled;
                        observer.on_app_update(rest, &self.entries[rest], base_pct);
                    }
                    break;
                }

                let Some((target_version, asset)) = self.entries[idx].verified_asset.clone() else {
                    continue;
                };
                let spec = self.entries[idx].spec.clone();

                // S7: Recheck installed version right before starting this app so a
                // self-update in the meantime is never downgraded, and an unknown
                // (or weak-registry-only) installed version asks before replacing.
                let fresh_installed = self.inspector.inspect(&spec);
                let mut unknown_version_confirmed = false;
                let was_update = match fresh_installed {
                    InstalledState::Installed(cur) if cur >= target_version => {
                        self.entries[idx].availability = if cur == target_version {
                            AppAvailability::UpToDate {
                                installed: cur.clone(),
                            }
                        } else {
                            AppAvailability::UnknownNewer {
                                installed: cur.clone(),
                                feed_latest: target_version,
                            }
                        };
                        self.entries[idx].verified_asset = None;
                        // Minor: Show the version actually found and say nothing was needed.
                        self.entries[idx].run_state = AppRunState::AlreadyCurrent { version: cur };
                        observer.on_app_update(idx, &self.entries[idx], base_pct + step_span);
                        continue;
                    }
                    InstalledState::Installed(_) => true,
                    InstalledState::NotInstalled => false,
                    InstalledState::InstalledUnknownVersion => {
                        self.entries[idx].run_state = AppRunState::WaitingUnknownConfirm;
                        observer.on_app_update(idx, &self.entries[idx], base_pct);
                        match observer.on_unknown_version(&spec, &target_version) {
                            OpenAppDecision::CloseAndContinue => {
                                unknown_version_confirmed = true;
                                true
                            }
                            OpenAppDecision::Skip => {
                                self.entries[idx].run_state =
                                    AppRunState::Skipped(SuiteReason::UnknownVersionSkipped {
                                        app_en: spec.name_en.clone(),
                                        app_ar: spec.name_ar.clone(),
                                    });
                                observer.on_app_update(
                                    idx,
                                    &self.entries[idx],
                                    base_pct + step_span,
                                );
                                continue;
                            }
                            OpenAppDecision::Cancel => {
                                cancel.request_cancel();
                                cancelled = true;
                                for &rest in &queue[pos..] {
                                    self.entries[rest].run_state = AppRunState::Cancelled;
                                    observer.on_app_update(rest, &self.entries[rest], base_pct);
                                }
                                break;
                            }
                        }
                    }
                };

                // Setups before `close_flag_since` reject `--close`: the person
                // closes the app, and it is checked again before going on.
                let supports_close = spec.supports_close(&target_version);
                let mut allow_close = false;
                let mut skip_app = false;
                while self.runner.is_running(&spec) {
                    self.entries[idx].run_state = AppRunState::WaitingClose;
                    observer.on_app_update(idx, &self.entries[idx], base_pct);
                    match observer.on_open_app(&spec, supports_close) {
                        OpenAppDecision::CloseAndContinue => {
                            if supports_close {
                                allow_close = true;
                                break;
                            }
                        }
                        OpenAppDecision::Skip => {
                            self.entries[idx].run_state =
                                AppRunState::Skipped(SuiteReason::OpenAppSkipped {
                                    app_en: spec.name_en.clone(),
                                    app_ar: spec.name_ar.clone(),
                                });
                            observer.on_app_update(idx, &self.entries[idx], base_pct + step_span);
                            skip_app = true;
                        }
                        OpenAppDecision::Cancel => {
                            cancel.request_cancel();
                            cancelled = true;
                            for &rest in &queue[pos..] {
                                self.entries[rest].run_state = AppRunState::Cancelled;
                                observer.on_app_update(rest, &self.entries[rest], base_pct);
                            }
                        }
                    }
                    if skip_app || cancelled {
                        break;
                    }
                }
                if cancelled {
                    break;
                }
                if skip_app {
                    continue;
                }

                // O1: Each download gets its OWN PrivateStagingDir and runs on
                // a detached worker thread polled every 20 ms so Cancel responds
                // in < 1s even when connecting or reading stalls! If abandoned,
                // the background thread drops its result and cleans up its own
                // staging folder without ever touching a newer run or spawning a child.
                let app_staging = match PrivateStagingDir::create_in(&std::env::temp_dir()) {
                    Ok(dir) => dir,
                    Err(err) => {
                        self.entries[idx].run_state =
                            AppRunState::Failed(SuiteReason::StagingIo(err.to_string()));
                        observer.on_app_update(idx, &self.entries[idx], base_pct + step_span);
                        continue;
                    }
                };
                self.entries[idx].run_state = AppRunState::Downloading {
                    received: 0,
                    total: asset.size,
                };
                observer.on_app_update(idx, &self.entries[idx], base_pct);

                enum DownloadMsg {
                    Progress(u64, u64),
                    Done(Result<PathBuf, UpdateError>, PrivateStagingDir),
                }

                let local_cancel = Arc::new(AtomicBool::new(is_cancelled()));
                let abandoned = Arc::new(AtomicBool::new(false));
                let (dl_tx, dl_rx) = mpsc::channel::<DownloadMsg>();
                {
                    let source = Arc::clone(&self.source);
                    let spec_bg = spec.clone();
                    let version_bg = target_version.to_string();
                    let target_bg = self.target.clone();
                    let asset_bg = asset.clone();
                    let local_cancel_bg = Arc::clone(&local_cancel);
                    let abandoned_bg = Arc::clone(&abandoned);
                    std::thread::spawn(move || {
                        let app_stage = app_staging.path().join(spec_bg.id.slug());
                        // Capture only this transfer's output in the new, locked stage.
                        // A stale stage never gets this proof from a filename alone.
                        let mut transfer =
                            LiveTransfer::new(&app_stage, &spec_bg.name_en, &target_bg);
                        let res = source.fetch_installer(
                            &spec_bg,
                            &version_bg,
                            &target_bg,
                            &asset_bg,
                            &app_stage,
                            &local_cancel_bg,
                            &mut |received, total| {
                                transfer.observe(received);
                                if !abandoned_bg.load(Ordering::Acquire) {
                                    let _ = dl_tx.send(DownloadMsg::Progress(received, total));
                                }
                            },
                        );
                        if res.is_err() {
                            transfer.discard(&version_bg, &asset_bg.sha256);
                        }
                        if abandoned_bg.load(Ordering::Acquire) {
                            cleanup_app_stage_dir(&app_stage);
                            drop(app_staging);
                            return;
                        }
                        if dl_tx.send(DownloadMsg::Done(res, app_staging)).is_err() {
                            cleanup_app_stage_dir(&app_stage);
                        }
                    });
                }

                let mut dl_outcome: Option<(Result<PathBuf, UpdateError>, PrivateStagingDir)> =
                    None;
                loop {
                    if is_cancelled() {
                        local_cancel.store(true, Ordering::Release);
                        abandoned.store(true, Ordering::Release);
                        drop(dl_rx);
                        break;
                    }
                    match dl_rx.recv_timeout(Duration::from_millis(20)) {
                        Ok(DownloadMsg::Progress(received, total)) => {
                            if is_cancelled() {
                                local_cancel.store(true, Ordering::Release);
                                abandoned.store(true, Ordering::Release);
                                drop(dl_rx);
                                break;
                            }
                            let frac = if total > 0 {
                                (received as f32 / total as f32).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            self.entries[idx].run_state =
                                AppRunState::Downloading { received, total };
                            observer.on_app_update(
                                idx,
                                &self.entries[idx],
                                base_pct + step_span * (frac * 0.7),
                            );
                        }
                        Ok(DownloadMsg::Done(res, staging)) => {
                            dl_outcome = Some((res, staging));
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }

                let (download_res, _app_staging_guard) = match dl_outcome {
                    Some(pair) => pair,
                    None => {
                        cancelled = true;
                        for &rest in &queue[pos..] {
                            self.entries[rest].run_state = AppRunState::Cancelled;
                            observer.on_app_update(rest, &self.entries[rest], base_pct);
                        }
                        break;
                    }
                };
                let app_stage = _app_staging_guard.path().join(spec.id.slug());

                let staged_path = match download_res {
                    Ok(p) => p,
                    Err(UpdateError::Cancelled) => {
                        cleanup_app_stage_dir(&app_stage);
                        cancelled = true;
                        for &rest in &queue[pos..] {
                            self.entries[rest].run_state = AppRunState::Cancelled;
                            observer.on_app_update(rest, &self.entries[rest], base_pct);
                        }
                        break;
                    }
                    Err(err) => {
                        cleanup_app_stage_dir(&app_stage);
                        log_suite_event(
                            self.log_file.as_deref(),
                            "ERROR",
                            "suite_download_failed",
                            &format!("app={} err={err}", spec.id.slug()),
                        );
                        self.entries[idx].run_state = AppRunState::Failed(SuiteReason::Update(err));
                        observer.on_app_update(idx, &self.entries[idx], base_pct + step_span);
                        continue;
                    }
                };

                if is_cancelled() {
                    cleanup_app_stage_dir(&app_stage);
                    cancelled = true;
                    for &rest in &queue[pos..] {
                        self.entries[rest].run_state = AppRunState::Cancelled;
                        observer.on_app_update(rest, &self.entries[rest], base_pct);
                    }
                    break;
                }

                // 3. Re-verify SHA-256 + Authenticode signature & publisher.
                self.entries[idx].run_state = AppRunState::Verifying;
                observer.on_app_update(idx, &self.entries[idx], base_pct + step_span * 0.75);

                let staged = StagedUpdate {
                    version: target_version.to_string(),
                    target: self.target.clone(),
                    path: staged_path,
                    asset: asset.clone(),
                };

                if let Err(err) = self.runner.verify_signature(&spec, &staged.path) {
                    log_suite_event(
                        self.log_file.as_deref(),
                        "ERROR",
                        "suite_signature_failed",
                        &format!("app={} err={err:?}", spec.id.slug()),
                    );
                    cleanup_app_stage_dir(&app_stage);
                    self.entries[idx].run_state = AppRunState::Failed(SuiteReason::Update(err));
                    observer.on_app_update(idx, &self.entries[idx], base_pct + step_span);
                    continue;
                }

                // S6: Recheck cancel right BEFORE launching the child installer!
                if is_cancelled() {
                    cleanup_app_stage_dir(&app_stage);
                    cancelled = true;
                    for &rest in &queue[pos..] {
                        self.entries[rest].run_state = AppRunState::Cancelled;
                        observer.on_app_update(rest, &self.entries[rest], base_pct);
                    }
                    break;
                }

                // Z2: Final pre-launch full version decision across ALL states:
                // concurrent self-update -> never downgrade and show actual version found;
                // unreadable/weak-registry installed version -> ask interactively or skip!
                match self.inspector.inspect(&spec) {
                    InstalledState::Installed(cur) if cur >= target_version => {
                        cleanup_app_stage_dir(&app_stage);
                        self.entries[idx].availability = if cur == target_version {
                            AppAvailability::UpToDate {
                                installed: cur.clone(),
                            }
                        } else {
                            AppAvailability::UnknownNewer {
                                installed: cur.clone(),
                                feed_latest: target_version,
                            }
                        };
                        self.entries[idx].verified_asset = None;
                        self.entries[idx].run_state = AppRunState::AlreadyCurrent { version: cur };
                        observer.on_app_update(idx, &self.entries[idx], base_pct + step_span);
                        continue;
                    }
                    InstalledState::InstalledUnknownVersion if !unknown_version_confirmed => {
                        self.entries[idx].run_state = AppRunState::WaitingUnknownConfirm;
                        observer.on_app_update(idx, &self.entries[idx], base_pct + step_span * 0.8);
                        match observer.on_unknown_version(&spec, &target_version) {
                            OpenAppDecision::CloseAndContinue => {}
                            OpenAppDecision::Skip => {
                                cleanup_app_stage_dir(&app_stage);
                                self.entries[idx].run_state =
                                    AppRunState::Skipped(SuiteReason::UnknownVersionSkipped {
                                        app_en: spec.name_en.clone(),
                                        app_ar: spec.name_ar.clone(),
                                    });
                                observer.on_app_update(
                                    idx,
                                    &self.entries[idx],
                                    base_pct + step_span,
                                );
                                continue;
                            }
                            OpenAppDecision::Cancel => {
                                cleanup_app_stage_dir(&app_stage);
                                cancel.request_cancel();
                                cancelled = true;
                                for &rest in &queue[pos..] {
                                    self.entries[rest].run_state = AppRunState::Cancelled;
                                    observer.on_app_update(rest, &self.entries[rest], base_pct);
                                }
                                break;
                            }
                        }
                    }
                    InstalledState::Installed(_)
                    | InstalledState::NotInstalled
                    | InstalledState::InstalledUnknownVersion => {}
                }

                // Z3: Per-app Preparing -> Committing/Cancelled gate checked right
                // before Command::status inside `run_quiet_setup`.
                let app_gate = cancel.begin_app_gate();
                if is_cancelled() {
                    let _ = app_gate.request_cancel();
                }
                self.entries[idx].run_state = AppRunState::Installing;
                observer.on_app_update(idx, &self.entries[idx], base_pct + step_span * 0.85);

                let install_res =
                    self.runner
                        .run_quiet_setup(&spec, &staged, lang, allow_close, &app_gate);
                cancel.clear_app_gate();
                cleanup_app_stage_dir(&app_stage);

                match install_res {
                    Ok(kept) => {
                        self.entries[idx].kept = kept;
                        // S5/M2: Reinspect installed version after child exits 0. Only
                        // report Installed/Updated when confirmed on disk (never weak registry)!
                        let observed = self.inspector.inspect(&spec);
                        let confirmed = matches!(
                            &observed,
                            InstalledState::Installed(v) if *v >= target_version
                        );
                        if confirmed {
                            let installed_ver = match observed {
                                InstalledState::Installed(v) => v,
                                _ => target_version.clone(),
                            };
                            log_suite_event(
                                self.log_file.as_deref(),
                                "INFO",
                                "suite_install_succeeded",
                                &format!("app={} version={installed_ver}", spec.id.slug()),
                            );
                            self.entries[idx].availability = AppAvailability::UpToDate {
                                installed: installed_ver.clone(),
                            };
                            self.entries[idx].verified_asset = None;
                            self.entries[idx].run_state = AppRunState::Done {
                                version: installed_ver,
                                was_update,
                            };
                        } else {
                            log_suite_event(
                                self.log_file.as_deref(),
                                "WARN",
                                "suite_install_unconfirmed",
                                &format!(
                                    "app={} expected={target_version} observed={observed:?}",
                                    spec.id.slug()
                                ),
                            );
                            self.entries[idx].run_state = AppRunState::Unconfirmed {
                                expected: target_version,
                                observed,
                            };
                        }
                        observer.on_app_update(idx, &self.entries[idx], base_pct + step_span);
                    }
                    Err(RunQuietError::Cancelled) => {
                        cancelled = true;
                        for &rest in &queue[pos..] {
                            self.entries[rest].run_state = AppRunState::Cancelled;
                            observer.on_app_update(rest, &self.entries[rest], base_pct);
                        }
                        break;
                    }
                    Err(RunQuietError::MustCloseManually) => {
                        // X6: Running app does not support cooperative `--close`
                        // (exit code 7); record as skipped/incomplete so the user
                        // is told to close it by hand and Retry is offered.
                        self.entries[idx].run_state =
                            AppRunState::Skipped(SuiteReason::OpenAppSkipped {
                                app_en: spec.name_en.clone(),
                                app_ar: spec.name_ar.clone(),
                            });
                        observer.on_app_update(idx, &self.entries[idx], base_pct + step_span);
                    }
                    #[cfg(target_os = "linux")]
                    Err(RunQuietError::MissingLibrary(lib)) => {
                        self.entries[idx].run_state =
                            AppRunState::Failed(SuiteReason::MissingLibrary(lib));
                        observer.on_app_update(idx, &self.entries[idx], base_pct + step_span);
                    }
                    Err(RunQuietError::Update(err)) => {
                        log_suite_event(
                            self.log_file.as_deref(),
                            "ERROR",
                            "suite_install_failed",
                            &format!("app={} err={err}", spec.id.slug()),
                        );
                        self.entries[idx].run_state = AppRunState::Failed(SuiteReason::Update(err));
                        observer.on_app_update(idx, &self.entries[idx], base_pct + step_span);
                    }
                }

                // S6: Check cancel immediately AFTER the child finishes so no
                // subsequent apps start when the user cancelled mid-child!
                if is_cancelled() {
                    cancelled = true;
                    for &rest in &queue[pos + 1..] {
                        self.entries[rest].run_state = AppRunState::Cancelled;
                        observer.on_app_update(rest, &self.entries[rest], base_pct + step_span);
                    }
                    break;
                }
            }
        }

        // S3 & S4 & Z1 & M6: Compute the final summary from EVERY selected app's final state.
        self.summarize(lang, cancelled)
    }

    /// Computes [`BatchSummary`] across all selected entries' current states
    /// using the exact same classifier as [`evaluate_suite_presentation`] (M6).
    pub fn summarize(&self, lang: Lang, cancelled: bool) -> BatchSummary {
        classify_selected_entries(&self.entries, lang, cancelled)
    }

    pub fn open_confirmed(&self, index: usize) {
        let Some(entry) = self.entries.get(index) else {
            return;
        };
        if entry.is_confirmed_current()
            && let Some(exe) = self.inspector.executable_path(&entry.spec)
        {
            let _ = self.runner.open_app(&entry.spec, &exe);
        }
    }

    /// Launches all currently installed selected apps (or any app installed in
    /// this run) for "Open installed apps".
    pub fn open_installed_selected(&self) -> Vec<(AppId, Result<(), String>)> {
        self.entries
            .iter()
            .filter(|e| {
                matches!(
                    e.run_state,
                    AppRunState::Done { .. } | AppRunState::AlreadyCurrent { .. }
                ) || (e.selected && e.is_installed_now())
            })
            .filter_map(|e| {
                let exe = self.inspector.executable_path(&e.spec)?;
                Some((e.spec.id, self.runner.open_app(&e.spec, &exe)))
            })
            .collect()
    }
}

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(1);

struct LiveTransfer {
    path: PathBuf,
    record: PathBuf,
    output: Option<fs::File>,
    created_here: bool,
}

impl LiveTransfer {
    fn new(stage: &Path, name: &str, target: &str) -> Self {
        Self {
            path: stage.join(if target.starts_with("windows-") {
                format!("{name}Setup-partial.exe")
            } else {
                format!("{name}-partial.tar.gz")
            }),
            record: stage.join(format!("{name}-partial.json")),
            output: None,
            created_here: matches!(fs::symlink_metadata(stage),Err(e) if e.kind()==std::io::ErrorKind::NotFound),
        }
    }

    fn observe(&mut self, received: u64) {
        use maktab_kit::update::{fs_ops, install_paths::plain};
        if !self.created_here || self.output.is_some() {
            return;
        }
        let Ok(_pins) = fs_ops::pin_parents(&self.path) else {
            return;
        };
        if !plain(&self.path, false) {
            return;
        }
        let mut options = fs::File::options();
        options.read(true);
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x00200000);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut options,
            libc::O_NOFOLLOW | libc::O_NONBLOCK,
        );
        if let Ok(file) = options.open(&self.path)
            && file
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() == received)
        {
            self.output = Some(file);
        }
    }

    fn discard(self, version: &str, hash: &str) {
        use maktab_kit::update::{fs_ops, install_paths::plain, owned_tree};
        use sha2::{Digest, Sha256};
        if !self.created_here {
            return;
        }
        if let Some(mut output) = self.output {
            let mut digest = Sha256::new();
            if std::io::copy(&mut output, &mut digest).is_ok() {
                let _ = fs_ops::remove_observed(&self.path, digest.finalize().into(), &output);
            }
        }
        if let Ok(_pins) = fs_ops::pin_parents(&self.record)
            && plain(&self.record, false)
            && fs::symlink_metadata(&self.record).is_ok_and(|m| m.len() <= 4096)
            && let Ok(bytes) = fs::read(&self.record)
            && let Ok(record) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && record["version"] == version
            && record["sha256"] == hash
        {
            let _ = fs_ops::remove_verified(&self.record, owned_tree::sha256_bytes(&bytes));
        }
    }
}

#[cfg(test)]
#[test]
fn failed_transfer_preserves_same_content_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let stage = tmp.path().join("nosos");
    let mut transfer = LiveTransfer::new(&stage, "Nosos", "windows-x64");
    fs::create_dir(&stage).unwrap();
    let path = transfer.path.clone();
    fs::write(&path, b"partial").unwrap();
    transfer.observe(7);
    assert!(transfer.output.is_some());
    fs::rename(&path, stage.join("moved")).unwrap();
    fs::write(&path, b"partial").unwrap();
    transfer.discard("1", "hash");
    assert_eq!(fs::read(path).unwrap(), b"partial");
}

/// M1: RAII private staging directory (`maktab-suite-stage-<16hex>`) that holds
/// an exclusive lock on `.maktab-stage.lock` AND writes `.maktab-suite-stage-owner`,
/// and cleans up ONLY known staged files non-recursively on drop (zero `remove_dir_all`).
pub(crate) struct PrivateStagingDir {
    path: PathBuf,
    lock: Option<fs::File>,
}

fn create_private_dir_once(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)
    }
}

impl PrivateStagingDir {
    pub(crate) fn create_in(parent: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        let parent = &maktab_kit::update::fs_ops::resolve_user_path(parent);
        #[cfg(unix)]
        maktab_kit::update::fs_ops::pin_parents(&parent.join(STAGE_LOCK_FILE))?;
        let mut last_err = None;
        for _ in 0..16 {
            let n = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir_path = parent.join(generate_stage_dir_name(n));
            match create_private_dir_once(&dir_path) {
                Ok(()) => {
                    // Acquire exclusive OS lock FIRST, then write our ownership marker.
                    let lock_file = fs::OpenOptions::new()
                        .create_new(true)
                        .read(true)
                        .write(true)
                        .open(dir_path.join(STAGE_LOCK_FILE))?;
                    lock_file.try_lock().map_err(std::io::Error::other)?;
                    let mut marker = fs::OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(dir_path.join(STAGE_MARKER_FILE))?;
                    write_stage_marker_to(&mut marker)?;
                    return Ok(Self {
                        path: dir_path,
                        lock: Some(lock_file),
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not allocate unique staging directory",
            )
        }))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateStagingDir {
    fn drop(&mut self) {
        #[cfg(unix)]
        if maktab_kit::update::fs_ops::pin_parents(&self.path.join(STAGE_LOCK_FILE)).is_err() {
            return;
        }
        for slug in [
            "bareed", "nosos", "jadawel", "wathaeq", "rosoom", "shara2e7",
        ] {
            cleanup_app_stage_dir(&self.path.join(slug));
        }
        let only_control = fs::read_dir(&self.path).is_ok_and(|rd| {
            rd.filter_map(Result::ok).all(|e| {
                let n = e.file_name();
                let s = n.to_string_lossy();
                s == STAGE_MARKER_FILE || s == STAGE_LOCK_FILE
            })
        });
        if only_control {
            if let Some(lock) = self.lock.take() {
                crate::platform::remove_stage_controls(&self.path, lock);
            }
        } else if let Some(lock) = self.lock.take() {
            let _ = lock.unlock();
            drop(lock);
        }
    }
}

/// Formats a byte count cleanly for the UI (`55 MB`, `820 KB`, `—`).
pub fn format_size(bytes: u64, rtl: bool) -> String {
    if bytes == 0 {
        return "—".into();
    }
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1.0 {
        if rtl {
            format!("{:.0} م.ب", mb.round())
        } else {
            format!("{:.0} MB", mb.round())
        }
    } else {
        let kb = (bytes as f64 / 1024.0).max(1.0);
        if rtl {
            format!("{:.0} ك.ب", kb.round())
        } else {
            format!("{:.0} KB", kb.round())
        }
    }
}

/// Formats real streamed transfer progress (`12.4 / 36.0 MB (34%)`).
pub fn format_transfer_progress(received: u64, total: u64, rtl: bool) -> String {
    let pct = if total > 0 {
        ((received as f64 / total as f64) * 100.0)
            .clamp(0.0, 100.0)
            .round() as u64
    } else {
        0
    };
    if total >= 1024 * 1024 {
        let rx_mb = received as f64 / (1024.0 * 1024.0);
        let tot_mb = total as f64 / (1024.0 * 1024.0);
        if rtl {
            format!("{rx_mb:.1} / {tot_mb:.1} م.ب ({pct}%)")
        } else {
            format!("{rx_mb:.1} / {tot_mb:.1} MB ({pct}%)")
        }
    } else if total > 0 {
        let rx_kb = (received as f64 / 1024.0).round() as u64;
        let tot_kb = (total as f64 / 1024.0).max(1.0).round() as u64;
        if rtl {
            format!("{rx_kb} / {tot_kb} ك.ب ({pct}%)")
        } else {
            format!("{rx_kb} / {tot_kb} KB ({pct}%)")
        }
    } else {
        format!("{pct}%")
    }
}

/// Default per-user diagnostic log path in `%TEMP%`.
pub fn default_log_path() -> PathBuf {
    let temp = std::env::temp_dir();
    #[cfg(unix)]
    let temp = maktab_kit::update::fs_ops::resolve_user_path(&temp);
    temp.join("maktab-suite-setup.log")
}

/// Formats a short human-readable status badge for one app entry in `lang`.
pub fn format_entry_badge(entry: &AppEntry, lang: Lang) -> (String, i32) {
    // Badge tone: 0=neutral, 1=update, 2=installed, 3=done, 4=warn, 5=fail
    match &entry.run_state {
        AppRunState::Queued => (
            match lang {
                Lang::En => "Queued".into(),
                Lang::Ar => "في الانتظار".into(),
            },
            0,
        ),
        AppRunState::Downloading { received, total } => {
            let pct = if *total > 0 {
                ((*received as f64 / *total as f64) * 100.0)
                    .clamp(0.0, 100.0)
                    .round() as u64
            } else {
                0
            };
            (
                match lang {
                    Lang::En => format!("Downloading {pct}%"),
                    Lang::Ar => format!("جارٍ التنزيل {pct}%"),
                },
                0,
            )
        }
        AppRunState::Verifying => (
            match lang {
                Lang::En => "Checking the download".into(),
                Lang::Ar => "جارٍ التحقق…".into(),
            },
            0,
        ),
        AppRunState::WaitingClose => (
            match lang {
                Lang::En => "App running".into(),
                Lang::Ar => "قيد التشغيل".into(),
            },
            4,
        ),
        AppRunState::WaitingUnknownConfirm => (
            match lang {
                Lang::En => "Confirm replace".into(),
                Lang::Ar => "تأكيد الاستبدال".into(),
            },
            4,
        ),
        AppRunState::Installing => (
            match lang {
                Lang::En => "Installing…".into(),
                Lang::Ar => "جارٍ التثبيت…".into(),
            },
            0,
        ),
        AppRunState::Done {
            version,
            was_update,
        } => (
            match (lang, *was_update) {
                (Lang::En, true) => format!("Updated · {version}"),
                (Lang::En, false) => format!("Installed · {version}"),
                (Lang::Ar, true) => format!("تم التحديث · {version}"),
                (Lang::Ar, false) => format!("تم التثبيت · {version}"),
            },
            3,
        ),
        AppRunState::AlreadyCurrent { version } => (
            match lang {
                Lang::En => format!("Already {version} · No update needed"),
                Lang::Ar => format!("مثبّت بالفعل ({version}) · لا حاجة للتحديث"),
            },
            3,
        ),
        AppRunState::Unconfirmed { .. } => (
            match lang {
                Lang::En => "Couldn't confirm".into(),
                Lang::Ar => "تعذّر التأكيد".into(),
            },
            4,
        ),
        AppRunState::Skipped(_) => (
            match lang {
                Lang::En => "Skipped".into(),
                Lang::Ar => "تم التخطي".into(),
            },
            4,
        ),
        AppRunState::Cancelled => (
            match lang {
                Lang::En => "Cancelled".into(),
                Lang::Ar => "ملغى".into(),
            },
            0,
        ),
        AppRunState::Failed(_) => (
            match lang {
                Lang::En => "Failed · Retry".into(),
                Lang::Ar => "فشل · أعد المحاولة".into(),
            },
            5,
        ),
        AppRunState::Idle => match &entry.availability {
            AppAvailability::Checking => (
                match lang {
                    Lang::En => "Checking…".into(),
                    Lang::Ar => "جارٍ التحقق…".into(),
                },
                0,
            ),
            AppAvailability::NotInstalled { latest } => (
                match lang {
                    Lang::En => format!("New · {latest}"),
                    Lang::Ar => format!("جديد · {latest}"),
                },
                0,
            ),
            AppAvailability::UpdateAvailable { installed, latest } => (
                match lang {
                    Lang::En => format!("Update {installed} → {latest}"),
                    Lang::Ar => format!("تحديث من {installed} إلى {latest}"),
                },
                1,
            ),
            AppAvailability::UpToDate { installed } => (
                match lang {
                    Lang::En => format!("Up to date · {installed}"),
                    Lang::Ar => format!("محدّث · {installed}"),
                },
                2,
            ),
            AppAvailability::UnknownNewer { installed, .. } => (
                match lang {
                    Lang::En => format!("Newer ({installed})"),
                    Lang::Ar => format!("إصدار أحدث ({installed})"),
                },
                2,
            ),
            AppAvailability::InstalledUnknownVersion { latest } => (
                match lang {
                    Lang::En => format!("Unknown version → {latest}"),
                    Lang::Ar => format!("إصدار غير معروف ← {latest}"),
                },
                4,
            ),
            AppAvailability::FeedFailed { offline, .. } => (
                match (lang, *offline) {
                    (Lang::En, true) => "Offline".into(),
                    (Lang::En, false) => "Check failed".into(),
                    (Lang::Ar, true) => "دون اتصال".into(),
                    (Lang::Ar, false) => "تعذّر التحقق".into(),
                },
                5,
            ),
            AppAvailability::FeedUpgradeRequired { .. } => (
                match lang {
                    Lang::En => "Update Maktab Setup".into(),
                    Lang::Ar => "حدّث إعداد مكتب".into(),
                },
                5,
            ),
            AppAvailability::NotAvailableHereYet { .. } => (
                match lang {
                    Lang::En => "Not available here yet".into(),
                    Lang::Ar => "غير متاح هنا بعد".into(),
                },
                0,
            ),
        },
    }
}

/// Computes per-app progress bar value (`0.0..=1.0`), visibility, and real
/// streamed metadata. Failed / unconfirmed rows never show an invented progress
/// bar (S9); their full reason is shown via [`AppEntry::detail_reason`] (S12).
pub fn entry_progress(entry: &AppEntry, lang: Lang) -> (bool, f32, String) {
    let rtl = lang.is_rtl();
    match &entry.run_state {
        AppRunState::Queued => (true, 0.0, String::new()),
        AppRunState::Downloading { received, total } => {
            let frac = if *total > 0 {
                (*received as f32 / *total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            (
                true,
                frac * 0.7,
                format_transfer_progress(*received, *total, rtl),
            )
        }
        AppRunState::Verifying => (
            true,
            0.78,
            match lang {
                Lang::En => "Checking the download".into(),
                Lang::Ar => "جارٍ فحص التنزيل".into(),
            },
        ),
        AppRunState::WaitingClose | AppRunState::WaitingUnknownConfirm => {
            (false, 0.0, String::new())
        }
        AppRunState::Installing => (
            true,
            0.90,
            match lang {
                Lang::En => "Running setup…".into(),
                Lang::Ar => "جارٍ تشغيل المثبّت…".into(),
            },
        ),
        AppRunState::Done { .. } => (true, 1.0, "100%".into()),
        AppRunState::AlreadyCurrent { .. } => (
            true,
            1.0,
            match lang {
                Lang::En => "No update needed".into(),
                Lang::Ar => "لا حاجة للتحديث".into(),
            },
        ),
        AppRunState::Failed(_)
        | AppRunState::Unconfirmed { .. }
        | AppRunState::Idle
        | AppRunState::Skipped(_)
        | AppRunState::Cancelled => (false, 0.0, String::new()),
    }
}

/// Helper to check whether `staging_dir` exists as a plain private directory.
#[allow(dead_code)]
pub fn is_staging_dir_valid(path: &Path) -> bool {
    path.is_dir() && !path.is_symlink()
}
