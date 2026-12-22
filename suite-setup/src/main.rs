// SPDX-License-Identifier: MPL-2.0
//! Unified Maktab Suite Setup (`MaktabSetup-windows-x64.exe`):
//! installs and updates Bareed, Nosos, Jadawel, Wathaeq, Rosoom, and Shara2e7
//! per-user from each app's official signed release feed, running each app's
//! own setup quietly so every app keeps its own folder, Installed apps entry,
//! uninstaller, and self-updater.
//!
//! Command-line options:
//!   `MaktabSetup.exe`                        interactive window
//!   `MaktabSetup.exe --quiet`                headless install/update of all 6 apps
//!   `MaktabSetup.exe --apps=bareed,nosos`    select specific apps
//!   `MaktabSetup.exe --lang=ar|en`           override UI language
//!   `MaktabSetup.exe --close`                allow closing open apps in `--quiet` mode
//!                                            (only for apps whose setup supports `--close`)
//!
//! Exit codes:
//!   0 = all requested apps installed / updated / already up to date
//!   1 = all attempted apps failed
//!   2 = partial failure (some succeeded, at least one failed)
//!   3 = cancelled by user
//!   4 = invalid command-line arguments
//!   5 = offline (unable to reach release feeds)
//!   6 = incomplete (no hard failures, but at least one app was skipped or unconfirmed)
#![cfg_attr(windows, windows_subsystem = "windows")]

mod catalog;
mod engine;
mod platform;
mod source;

#[cfg(test)]
mod tests;

use catalog::{
    AppId, AppSpec, SUITE_LATEST_RELEASE_API_URL, SUITE_OFFICIAL_DOWNLOAD_URL, SUITE_VERSION,
    SystemInspector, official_catalog,
};
use engine::{
    AppEntry, AppRunState, CliArgs, OpenAppDecision, PresentationPhase, ProgressObserver,
    QuietObserver, RetryAction, SuiteCancel, SuiteEngine, SuiteExitCode, default_log_path,
    entry_progress, evaluate_suite_presentation, format_entry_badge, format_size,
    parse_newer_suite_version,
};
use maktab_kit::update::status::Lang;
use semver::Version;
use slint::{Color, ComponentHandle, Image, ModelRc, VecModel};
use source::{OnlinePackageSource, SUITE_TARGET, SystemInstallerRunner};
use std::{
    env,
    process::ExitCode,
    sync::{Arc, Mutex, mpsc},
};

slint::include_modules!();

/// Y1: Default logical window size tall enough to display all 6 rows cleanly on
/// standard screens; `fit_and_center_window` clamps it to fit small screens
/// (e.g. 1366x768 @ 125% => ~1092x574 logical px) with scrollbar & edge fade.
const DEFAULT_WIN_W: f32 = 680.0;
const DEFAULT_WIN_H: f32 = 650.0;

fn main() -> ExitCode {
    platform::restrict_dll_search();
    let _ = env::set_current_dir(env::temp_dir());

    let cli = match CliArgs::parse(env::args_os().skip(1)) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("Maktab Setup: {e}");
            return ExitCode::from(SuiteExitCode::InvalidArgs as u8);
        }
    };

    let lang = cli.lang.unwrap_or_else(|| {
        if platform::system_arabic() {
            Lang::Ar
        } else {
            Lang::En
        }
    });

    // Z6: Allow only one Maktab Setup instance per user session at a time
    // (named `Local\MaktabSetup-SingleInstance` mutex on Windows; never falls
    // back to a second location).
    let _instance_lock = match platform::SingleInstanceLock::acquire_for_user() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            if !cli.quiet && !platform::focus_existing_window() {
                platform::notify_already_running(lang.is_rtl());
            }
            eprintln!("Maktab Setup is already running.");
            return ExitCode::from(SuiteExitCode::Incomplete as u8);
        }
        Err(e) => {
            if !cli.quiet {
                platform::notify_already_running(lang.is_rtl());
            }
            eprintln!("Maktab Setup could not acquire its single-instance lock: {e}");
            return ExitCode::from(SuiteExitCode::Incomplete as u8);
        }
    };

    // Z7: Clean up orphaned `maktab-suite-stage-*` folders from prior crashes
    // (skipping symlinks/junctions and any locked active staging directory).
    let _ = platform::cleanup_stale_staging_dirs(&std::env::temp_dir());

    if cli.quiet {
        return run_quiet(&cli, lang);
    }

    run_window(&cli, lang)
}

fn run_quiet(cli: &CliArgs, lang: Lang) -> ExitCode {
    let log_file = Some(default_log_path());
    let mut engine = SuiteEngine::new(
        official_catalog(),
        cli.apps.as_deref(),
        SUITE_TARGET,
        OnlinePackageSource {
            allow_localhost_http: false,
            log_file: log_file.clone(),
        },
        SystemInstallerRunner {
            log_file: log_file.clone(),
            ..SystemInstallerRunner::default()
        },
        SystemInspector,
        log_file,
    )
    .with_watermark_root(Some(platform::default_watermark_root()));
    let refresh = engine.refresh_all(lang);
    if refresh.all_offline {
        for (id, reason) in &refresh.feed_errors {
            eprintln!("Maktab Setup: {} offline: {reason}", id.slug());
        }
        return ExitCode::from(SuiteExitCode::Offline as u8);
    }
    let cancel = SuiteCancel::new();
    let mut observer = QuietObserver {
        allow_close: cli.close,
    };
    let summary = engine.run_batch_with_cancel(lang, false, &cancel, &mut observer);
    for (id, reason) in &summary.failed {
        eprintln!("Maktab Setup: {} failed: {reason}", id.slug());
    }
    for id in &summary.skipped {
        eprintln!("Maktab Setup: {} skipped (incomplete)", id.slug());
    }
    for id in &summary.unconfirmed {
        eprintln!(
            "Maktab Setup: {} could not be confirmed after install",
            id.slug()
        );
    }
    ExitCode::from(summary.exit_code)
}

fn parse_hex_color(hex: &str) -> Color {
    let s = hex.trim().trim_start_matches('#');
    if s.len() == 6
        && let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&s[0..2], 16),
            u8::from_str_radix(&s[2..4], 16),
            u8::from_str_radix(&s[4..6], 16),
        )
    {
        return Color::from_rgb_u8(r, g, b);
    }
    Color::from_rgb_u8(0x6d, 0x8e, 0xf0)
}

fn icon_for(ui: &SuiteSetup, id: AppId) -> Image {
    let icons = ui.global::<AppIcons>();
    match id {
        AppId::Bareed => icons.get_bareed(),
        AppId::Nosos => icons.get_nosos(),
        AppId::Jadawel => icons.get_jadawel(),
        AppId::Wathaeq => icons.get_wathaeq(),
        AppId::Rosoom => icons.get_rosoom(),
        AppId::Shara2e7 => icons.get_shara2e7(),
    }
}

/// Structured, language-independent UI snapshot (S11) so switching English /
/// Arabic mid-run NEVER loses refreshes to `engine.try_lock()` and ALWAYS
/// re-localizes every row, overall status, error detail, and active banner.
#[derive(Clone, Debug)]
enum ActiveBanner {
    None,
    Offline,
    OpenApp {
        app_en: String,
        app_ar: String,
        supports_close: bool,
    },
    UnknownVersion {
        app_en: String,
        app_ar: String,
        target: Version,
    },
    PartialFail {
        succeeded: usize,
        failed: usize,
        skipped: usize,
        unconfirmed: usize,
    },
    /// M4: Batch was cancelled midway; user can continue incomplete apps or close.
    Cancelled {
        succeeded: usize,
        remaining: usize,
    },
    /// Z8: Feed uses a rotated key or newer schema unsupported by this binary,
    /// OR a newer Maktab Setup release is available.
    SuiteUpgradeRequired {
        newer_version: Option<Version>,
    },
}

fn to_presentation_phase(phase: SuitePhase) -> PresentationPhase {
    match phase {
        SuitePhase::Checking => PresentationPhase::Checking,
        SuitePhase::Ready => PresentationPhase::Ready,
        SuitePhase::Running => PresentationPhase::Running,
        SuitePhase::OpenApp => PresentationPhase::OpenApp,
        SuitePhase::UnknownVersion => PresentationPhase::UnknownVersion,
        SuitePhase::PartialFail => PresentationPhase::PartialFail,
        SuitePhase::Cancelled => PresentationPhase::Cancelled,
        SuitePhase::Offline => PresentationPhase::Offline,
        SuitePhase::Done => PresentationPhase::Done,
    }
}

#[derive(Clone, Debug)]
enum OverallActivity {
    None,
    RunningApp {
        app_en: String,
        app_ar: String,
        state: AppRunState,
    },
    PartialFail,
    Done,
}

#[derive(Clone, Debug)]
struct UiSnapshot {
    entries: Vec<AppEntry>,
    expanded: Vec<bool>,
    phase: SuitePhase,
    overall_progress: f32,
    activity: OverallActivity,
    banner: ActiveBanner,
    cancelling: bool,
}

impl UiSnapshot {
    fn new(entries: Vec<AppEntry>) -> Self {
        let len = entries.len();
        Self {
            entries,
            expanded: vec![false; len],
            phase: SuitePhase::Checking,
            overall_progress: 0.0,
            activity: OverallActivity::None,
            banner: ActiveBanner::None,
            cancelling: false,
        }
    }

    fn sync_row_auto_expand(&mut self, idx: usize) {
        if let Some(entry) = self.entries.get(idx)
            && (entry.is_failed() || entry.is_incomplete())
            && let Some(slot) = self.expanded.get_mut(idx)
        {
            *slot = true;
        }
    }
}

fn build_row_models(
    ui: &SuiteSetup,
    entries: &[AppEntry],
    expanded: &[bool],
    lang: Lang,
) -> ModelRc<AppRowData> {
    let rtl = lang.is_rtl();
    let rows: Vec<AppRowData> = entries
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let (badge_text, badge_tone) = format_entry_badge(entry, lang);
            let (show_progress, progress, progress_meta) = entry_progress(entry, lang);
            let is_failed = entry.is_failed();
            let is_blocked = matches!(
                entry.run_state,
                AppRunState::WaitingClose
                    | AppRunState::WaitingUnknownConfirm
                    | AppRunState::Unconfirmed { .. }
                    | AppRunState::Skipped(_)
            );
            let error_detail = entry.detail_reason(lang).unwrap_or_default();
            let is_expanded = expanded.get(idx).copied().unwrap_or(false);
            AppRowData {
                id: entry.spec.id.slug().into(),
                name_en: entry.spec.name_en.clone().into(),
                name_ar: entry.spec.name_ar.clone().into(),
                desc_en: entry.spec.desc_en.clone().into(),
                desc_ar: entry.spec.desc_ar.clone().into(),
                accent: parse_hex_color(&entry.spec.accent_hex),
                icon: icon_for(ui, entry.spec.id),
                checked: entry.selected,
                can_select: entry.is_selectable(),
                size_text: format_size(entry.download_bytes(), rtl).into(),
                badge_text: badge_text.into(),
                badge_tone,
                show_progress,
                progress,
                progress_meta: progress_meta.into(),
                is_failed,
                is_blocked,
                error_detail: error_detail.into(),
                expanded: is_expanded,
            }
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

fn render_snapshot(ui: &SuiteSetup, snap: &UiSnapshot, lang: Lang) {
    let rtl = lang.is_rtl();
    let pres = evaluate_suite_presentation(
        &snap.entries,
        to_presentation_phase(snap.phase),
        snap.cancelling,
        snap.phase == SuitePhase::Cancelled,
        lang,
    );

    ui.set_apps(build_row_models(ui, &snap.entries, &snap.expanded, lang));
    ui.set_all_checked(pres.selectable_count > 0 && pres.selected_count == pres.selectable_count);
    ui.set_some_checked(pres.selected_count > 0);
    ui.set_selected_count(pres.selected_count as i32);
    ui.set_selectable_count(pres.selectable_count as i32);
    ui.set_actionable_count(pres.actionable_count as i32);
    ui.set_total_size_text(format_size(pres.total_download_bytes, rtl).into());
    ui.set_selection_summary(pres.selection_summary.into());
    ui.set_primary_button_label(pres.primary_button_label.into());
    ui.set_primary_enabled(pres.primary_enabled);
    ui.set_secondary_button_label(pres.secondary_button_label.into());
    ui.set_retry_button_label(pres.retry_button_label.into());
    ui.set_has_retryable(pres.retry_action != RetryAction::None);
    ui.set_has_installed_to_open(pres.has_installed_to_open);
    ui.set_selection_locked(pres.selection_locked);
    ui.set_is_cancelling(snap.cancelling);

    let pct_clamped = snap.overall_progress.clamp(0.0, 1.0);
    ui.set_overall_progress(pct_clamped);
    ui.set_overall_pct_text(format!("{:.0}%", pct_clamped * 100.0).into());

    let overall_status = match &snap.activity {
        OverallActivity::RunningApp {
            app_en,
            app_ar,
            state,
        } if matches!(
            snap.phase,
            SuitePhase::Running | SuitePhase::OpenApp | SuitePhase::UnknownVersion
        ) =>
        {
            let name = if rtl { app_ar } else { app_en };
            match state {
                AppRunState::Downloading { .. } => {
                    if rtl {
                        format!("جارٍ تنزيل {name}…")
                    } else {
                        format!("Downloading {name}…")
                    }
                }
                AppRunState::Verifying => {
                    if rtl {
                        format!("جارٍ التحقق من توقيع {name}…")
                    } else {
                        format!("Verifying signature for {name}…")
                    }
                }
                AppRunState::Installing => {
                    if rtl {
                        format!("جارٍ تثبيت {name}…")
                    } else {
                        format!("Installing {name}…")
                    }
                }
                _ => {
                    if rtl {
                        "جارٍ تثبيت التطبيقات المحددة…".into()
                    } else {
                        "Installing selected apps…".into()
                    }
                }
            }
        }
        _ => pres.overall_status,
    };
    ui.set_overall_status(overall_status.into());

    // Build combined copyable list of ALL failed/skipped/unconfirmed app reasons (S12).
    let mut all_errors = Vec::new();
    let mut problem_names = Vec::new();
    for entry in &snap.entries {
        if let Some(reason) = entry.detail_reason(lang) {
            let name = if rtl {
                &entry.spec.name_ar
            } else {
                &entry.spec.name_en
            };
            problem_names.push(name.as_str());
            all_errors.push(format!("{name}: {reason}"));
        }
    }
    ui.set_all_errors_text(all_errors.join("\n").into());

    let (title, desc, primary_label) = match &snap.banner {
        ActiveBanner::None => (String::new(), String::new(), String::new()),
        ActiveBanner::Offline => {
            if rtl {
                (
                    "لا يوجد اتصال بالإنترنت".into(),
                    "يحتاج إعداد مكتب للاتصال لتنزيل الحزم الموقّعة. أعد الاتصال وحاول مجدداً.".into(),
                    String::new(),
                )
            } else {
                (
                    "No internet connection".into(),
                    "Maktab Setup needs a connection to fetch signed installers. Reconnect and try again."
                        .into(),
                    String::new(),
                )
            }
        }
        ActiveBanner::OpenApp {
            app_en,
            app_ar,
            supports_close,
        } => {
            let name = if rtl { app_ar } else { app_en };
            if *supports_close {
                if rtl {
                    (
                        format!("تطبيق {name} قيد التشغيل حالياً"),
                        format!("احفظ عملك في {name} ثم اختر إغلاق ومتابعة، أو تخطّ التحديث الآن."),
                        "إغلاق ومتابعة".into(),
                    )
                } else {
                    (
                        format!("{name} is currently running"),
                        format!("Save your work in {name} before closing it, or skip it for now."),
                        "Close & continue".into(),
                    )
                }
            } else if rtl {
                (
                    format!("تطبيق {name} قيد التشغيل حالياً"),
                    format!("أغلق {name} بعد حفظ عملك ثم اضغط «تحقّق وتابع»، أو اختر تخطي."),
                    "تحقّق وتابع".into(),
                )
            } else {
                (
                    format!("{name} is currently running"),
                    format!(
                        "Save your work and close {name}, then click Check & continue — or skip it for now."
                    ),
                    "Check & continue".into(),
                )
            }
        }
        ActiveBanner::UnknownVersion {
            app_en,
            app_ar,
            target,
        } => {
            let name = if rtl { app_ar } else { app_en };
            if rtl {
                (
                    format!("الإصدار المثبّت من {name} غير معروف"),
                    format!(
                        "تعذّر قراءة الإصدار الحالي من {name}. هل تريد استبداله بالإصدار {target} أم تخطيه؟"
                    ),
                    "استبدال ومتابعة".into(),
                )
            } else {
                (
                    format!("Installed version of {name} is unknown"),
                    format!(
                        "Maktab Setup could not read the installed version of {name}. Replace it with {target}, or skip it?"
                    ),
                    "Replace & continue".into(),
                )
            }
        }
        ActiveBanner::PartialFail {
            succeeded,
            failed,
            skipped,
            unconfirmed,
        } => {
            let incomplete = failed + skipped + unconfirmed;
            let joined = problem_names.join(if rtl { "، " } else { ", " });
            if rtl {
                (
                    format!("اكتمل {succeeded} · لم يكتمل {incomplete}"),
                    if joined.is_empty() {
                        "راجع تفاصيل التطبيقات أدناه ثم أعد المحاولة.".into()
                    } else {
                        format!("التطبيقات غير المكتملة: {joined}. راجع التفاصيل أو انسخ الكل.")
                    },
                    String::new(),
                )
            } else {
                (
                    format!("{succeeded} completed · {incomplete} incomplete"),
                    if joined.is_empty() {
                        "Review the per-app details below and retry.".into()
                    } else {
                        format!("Needs attention: {joined}. Expand any row or use Copy all.")
                    },
                    String::new(),
                )
            }
        }
        ActiveBanner::Cancelled {
            succeeded,
            remaining,
        } => {
            if rtl {
                (
                    format!("تم الإلغاء · اكتمل {succeeded} · متبقٍ {remaining}"),
                    "يمكنك متابعة التطبيقات غير المكتملة أو إغلاق الإعداد.".into(),
                    String::new(),
                )
            } else {
                (
                    format!("Cancelled · {succeeded} completed · {remaining} remaining"),
                    "You can continue the remaining apps or close Maktab Setup.".into(),
                    String::new(),
                )
            }
        }
        ActiveBanner::SuiteUpgradeRequired { newer_version } => {
            if let Some(ver) = newer_version {
                if rtl {
                    (
                        format!("يتوفر إصدار أحدث من إعداد مكتب ({ver})"),
                        "نزّل أحدث نسخة من إعداد مكتب من الصفحة الرسمية للحصول على أحدث المفاتيح والتحديثات."
                            .into(),
                        String::new(),
                    )
                } else {
                    (
                        format!("A newer Maktab Setup ({ver}) is available"),
                        "Download the latest Maktab Setup from the official release page.".into(),
                        String::new(),
                    )
                }
            } else if rtl {
                (
                    "يلزم إصدار أحدث من إعداد مكتب".into(),
                    "يستخدم أحد موجزات الإصدار تنسيقاً أو مفتاح توقيع أحدث. نزّل أحدث إعداد مكتب من الصفحة الرسمية."
                        .into(),
                    String::new(),
                )
            } else {
                (
                    "A newer Maktab Setup is required".into(),
                    "A release feed uses a newer format or signing key. Download the latest Maktab Setup from the official page."
                        .into(),
                    String::new(),
                )
            }
        }
    };
    let show_download_latest = matches!(snap.banner, ActiveBanner::SuiteUpgradeRequired { .. })
        || snap.entries.iter().any(AppEntry::needs_suite_upgrade);
    ui.set_show_download_latest(show_download_latest);
    ui.set_banner_title(title.into());
    ui.set_banner_desc(desc.into());
    ui.set_banner_primary_label(primary_label.into());
    ui.set_phase(snap.phase);
}

/// Convenience helper for unit tests that sync a slice of entries directly.
#[cfg(test)]
fn sync_ui_from_entries(ui: &SuiteSetup, entries: &[AppEntry], lang: Lang) {
    let mut snap = UiSnapshot::new(entries.to_vec());
    snap.phase = ui.get_phase();
    render_snapshot(ui, &snap, lang);
}

/// Z5: Race-free coordinator between the worker's open-app/unknown-version
/// prompt and UI Cancel. Checking `cancelled` inside the SAME lock right after
/// registering `tx` guarantees a concurrent Cancel can never leave the worker
/// blocked in `rx.recv()`.
#[derive(Default)]
pub(crate) struct PromptCoordinator {
    state: Mutex<(bool, Option<mpsc::Sender<OpenAppDecision>>)>,
}

impl PromptCoordinator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn reset(&self) {
        let mut g = self.state.lock().unwrap();
        g.0 = false;
        g.1 = None;
    }

    /// Registers a prompt receiver or immediately returns `None` if already cancelled.
    pub(crate) fn register(&self) -> Option<mpsc::Receiver<OpenAppDecision>> {
        let mut g = self.state.lock().unwrap();
        if g.0 {
            return None;
        }
        let (tx, rx) = mpsc::channel();
        g.1 = Some(tx);
        Some(rx)
    }

    pub(crate) fn clear(&self) {
        self.state.lock().unwrap().1 = None;
    }

    pub(crate) fn respond(&self, decision: OpenAppDecision) {
        if let Some(tx) = self.state.lock().unwrap().1.take() {
            let _ = tx.send(decision);
        }
    }

    /// Atomically marks cancelled AND wakes any waiting prompt with `Cancel`.
    pub(crate) fn cancel_and_wake(&self) {
        let mut g = self.state.lock().unwrap();
        g.0 = true;
        if let Some(tx) = g.1.take() {
            let _ = tx.send(OpenAppDecision::Cancel);
        }
    }
}

struct UiObserver {
    weak: slint::Weak<SuiteSetup>,
    snapshot: Arc<Mutex<UiSnapshot>>,
    prompts: Arc<PromptCoordinator>,
    cancel: Arc<SuiteCancel>,
}

impl UiObserver {
    fn prompt(&self, phase: SuitePhase, banner: ActiveBanner) -> OpenAppDecision {
        // Z5: Check cancel atomically while registering the sender; if cancel
        // won before or during setup, return Cancel immediately without waiting.
        if self.cancel.is_cancelled() {
            return OpenAppDecision::Cancel;
        }
        let Some(rx) = self.prompts.register() else {
            return OpenAppDecision::Cancel;
        };
        if self.cancel.is_cancelled() {
            self.prompts.clear();
            return OpenAppDecision::Cancel;
        }
        {
            let mut snap = self.snapshot.lock().unwrap();
            snap.phase = phase;
            snap.banner = banner;
        }
        let snap_ref = self.snapshot.clone();
        let _ = self.weak.upgrade_in_event_loop(move |ui| {
            let lang = Lang::from_rtl(ui.get_rtl());
            let snap = snap_ref.lock().unwrap().clone();
            render_snapshot(&ui, &snap, lang);
        });
        let decision = rx.recv().unwrap_or(OpenAppDecision::Cancel);
        self.prompts.clear();
        {
            let mut snap = self.snapshot.lock().unwrap();
            if snap.phase == phase {
                snap.phase = SuitePhase::Running;
                snap.banner = ActiveBanner::None;
            }
        }
        let snap_ref = self.snapshot.clone();
        let _ = self.weak.upgrade_in_event_loop(move |ui| {
            let lang = Lang::from_rtl(ui.get_rtl());
            let snap = snap_ref.lock().unwrap().clone();
            render_snapshot(&ui, &snap, lang);
        });
        decision
    }
}

impl ProgressObserver for UiObserver {
    fn on_app_update(&mut self, index: usize, entry: &AppEntry, overall_pct: f32) {
        {
            let mut snap = self.snapshot.lock().unwrap();
            if index < snap.entries.len() {
                snap.entries[index] = entry.clone();
                snap.sync_row_auto_expand(index);
            }
            snap.overall_progress = overall_pct.clamp(0.0, 1.0);
            snap.activity = OverallActivity::RunningApp {
                app_en: entry.spec.name_en.clone(),
                app_ar: entry.spec.name_ar.clone(),
                state: entry.run_state.clone(),
            };
        }
        let snap_ref = self.snapshot.clone();
        let _ = self.weak.upgrade_in_event_loop(move |ui| {
            let lang = Lang::from_rtl(ui.get_rtl());
            let snap = snap_ref.lock().unwrap().clone();
            render_snapshot(&ui, &snap, lang);
        });
    }

    fn on_open_app(&mut self, app: &AppSpec, supports_close: bool) -> OpenAppDecision {
        self.prompt(
            SuitePhase::OpenApp,
            ActiveBanner::OpenApp {
                app_en: app.name_en.clone(),
                app_ar: app.name_ar.clone(),
                supports_close,
            },
        )
    }

    fn on_unknown_version(&mut self, app: &AppSpec, target: &Version) -> OpenAppDecision {
        self.prompt(
            SuitePhase::UnknownVersion,
            ActiveBanner::UnknownVersion {
                app_en: app.name_en.clone(),
                app_ar: app.name_ar.clone(),
                target: target.clone(),
            },
        )
    }
}

type LiveEngine = SuiteEngine<OnlinePackageSource, SystemInstallerRunner, SystemInspector>;

/// Best-effort HTTPS check for whether a newer Maktab Setup release exists (Z8),
/// running on a detached thread so Cancel/Close never waits for it (M5).
fn check_newer_suite_release_online_with_cancel(cancel: &SuiteCancel) -> Option<Version> {
    if cancel.is_cancelled() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let hosts = ["api.github.com".to_owned()];
        let res = maktab_kit::update::net::fetch_feed_bytes(
            SUITE_LATEST_RELEASE_API_URL,
            Some(&hosts),
            64 * 1024,
            std::time::Duration::from_secs(6),
            concat!("MaktabSetup/", env!("CARGO_PKG_VERSION")),
            false,
            None,
        )
        .ok()
        .and_then(|bytes| {
            let text = std::str::from_utf8(&bytes).ok()?;
            let idx = text.find("\"tag_name\"")?;
            let after = &text[idx + "\"tag_name\"".len()..];
            let q1 = after.find('"')?;
            let rest = &after[q1 + 1..];
            let q2 = rest.find('"')?;
            parse_newer_suite_version(SUITE_VERSION, &rest[..q2])
        });
        let _ = tx.send(res);
    });
    loop {
        if cancel.is_cancelled() {
            return None;
        }
        match rx.recv_timeout(std::time::Duration::from_millis(20)) {
            Ok(v) => return v,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn spawn_refresh(
    weak: slint::Weak<SuiteSetup>,
    engine: Arc<Mutex<LiveEngine>>,
    snapshot: Arc<Mutex<UiSnapshot>>,
    cancel: Arc<SuiteCancel>,
    lang: Lang,
    failed_only: bool,
) {
    cancel.reset();
    {
        let mut snap = snapshot.lock().unwrap();
        snap.phase = SuitePhase::Checking;
        snap.cancelling = false;
        snap.banner = ActiveBanner::None;
    }
    let snap_init = snapshot.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        ui.set_can_cancel(true);
        let lang = Lang::from_rtl(ui.get_rtl());
        let snap = snap_init.lock().unwrap().clone();
        render_snapshot(&ui, &snap, lang);
    });
    std::thread::spawn(move || {
        let (summary, entries) = {
            let mut guard = engine.lock().unwrap();
            let s = if failed_only {
                guard.retry_failed_feeds_with_cancel(lang, &cancel)
            } else {
                guard.refresh_all_with_cancel(lang, &cancel)
            };
            (s, guard.entries.clone())
        };
        if summary.cancelled || cancel.is_cancelled() {
            {
                let mut snap = snapshot.lock().unwrap();
                snap.entries = entries;
                snap.cancelling = false;
                snap.phase = SuitePhase::Ready;
                snap.banner = ActiveBanner::None;
            }
            let snap_ref = snapshot.clone();
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_can_cancel(true);
                let lang = Lang::from_rtl(ui.get_rtl());
                let snap = snap_ref.lock().unwrap().clone();
                render_snapshot(&ui, &snap, lang);
            });
            return;
        }
        let newer_suite = if summary.all_offline {
            None
        } else {
            check_newer_suite_release_online_with_cancel(&cancel)
        };
        {
            let mut snap = snapshot.lock().unwrap();
            snap.entries = entries;
            snap.cancelling = false;
            snap.expanded = vec![false; snap.entries.len()];
            for i in 0..snap.entries.len() {
                snap.sync_row_auto_expand(i);
            }
            let any_upgrade_required = snap.entries.iter().any(AppEntry::needs_suite_upgrade);
            if summary.all_offline {
                snap.phase = SuitePhase::Offline;
                snap.banner = ActiveBanner::Offline;
            } else if any_upgrade_required || newer_suite.is_some() {
                snap.phase = SuitePhase::Ready;
                snap.banner = ActiveBanner::SuiteUpgradeRequired {
                    newer_version: newer_suite,
                };
            } else {
                snap.phase = SuitePhase::Ready;
                snap.banner = ActiveBanner::None;
            }
        }
        let snap_ref = snapshot.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let lang = Lang::from_rtl(ui.get_rtl());
            let snap = snap_ref.lock().unwrap().clone();
            render_snapshot(&ui, &snap, lang);
        });
    });
}

fn spawn_install(
    weak: slint::Weak<SuiteSetup>,
    engine: Arc<Mutex<LiveEngine>>,
    snapshot: Arc<Mutex<UiSnapshot>>,
    cancel: Arc<SuiteCancel>,
    prompts: Arc<PromptCoordinator>,
    lang: Lang,
    retry_failed_only: bool,
) {
    cancel.reset();
    prompts.reset();
    {
        let mut snap = snapshot.lock().unwrap();
        snap.phase = SuitePhase::Running;
        snap.cancelling = false;
        snap.overall_progress = 0.0;
        snap.banner = ActiveBanner::None;
    }
    let snap_init = snapshot.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        ui.set_can_cancel(true);
        let lang = Lang::from_rtl(ui.get_rtl());
        let snap = snap_init.lock().unwrap().clone();
        render_snapshot(&ui, &snap, lang);
    });
    std::thread::spawn(move || {
        let mut observer = UiObserver {
            weak: weak.clone(),
            snapshot: snapshot.clone(),
            prompts,
            cancel: cancel.clone(),
        };
        let (summary, entries) = {
            let mut guard = engine.lock().unwrap();
            let s = guard.run_batch_with_cancel(lang, retry_failed_only, &cancel, &mut observer);
            (s, guard.entries.clone())
        };
        let mut first_failed_idx: Option<usize> = None;
        {
            let mut snap = snapshot.lock().unwrap();
            snap.entries = entries;
            snap.cancelling = false;
            for i in 0..snap.entries.len() {
                snap.sync_row_auto_expand(i);
                if first_failed_idx.is_none()
                    && (snap.entries[i].is_failed() || snap.entries[i].is_incomplete())
                {
                    first_failed_idx = Some(i);
                }
            }
            if summary.cancelled {
                let remaining = snap
                    .entries
                    .iter()
                    .filter(|e| e.needs_batch_continue())
                    .count();
                let done_count = summary.succeeded.len();
                let total = done_count + remaining;
                snap.overall_progress = if total > 0 {
                    (done_count as f32 / total as f32).min(0.95)
                } else {
                    0.0
                };
                snap.phase = SuitePhase::Cancelled;
                snap.banner = ActiveBanner::Cancelled {
                    succeeded: done_count,
                    remaining,
                };
                snap.activity = OverallActivity::None;
            } else if !summary.failed.is_empty()
                || !summary.skipped.is_empty()
                || !summary.unconfirmed.is_empty()
            {
                let done_count = summary.succeeded.len();
                let total = done_count
                    + summary.failed.len()
                    + summary.skipped.len()
                    + summary.unconfirmed.len();
                snap.overall_progress = if total > 0 {
                    (done_count as f32 / total as f32).min(0.95)
                } else {
                    0.0
                };
                snap.phase = SuitePhase::PartialFail;
                snap.activity = OverallActivity::PartialFail;
                snap.banner = ActiveBanner::PartialFail {
                    succeeded: summary.succeeded.len(),
                    failed: summary.failed.len(),
                    skipped: summary.skipped.len(),
                    unconfirmed: summary.unconfirmed.len(),
                };
            } else {
                snap.overall_progress = 1.0;
                snap.phase = SuitePhase::Done;
                snap.activity = OverallActivity::Done;
                snap.banner = ActiveBanner::None;
            }
        }
        let snap_ref = snapshot.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_can_cancel(true);
            let lang = Lang::from_rtl(ui.get_rtl());
            let snap = snap_ref.lock().unwrap().clone();
            render_snapshot(&ui, &snap, lang);
            // Y2: Scroll to the first failed/incomplete row so its expanded error is visible.
            if let Some(idx) = first_failed_idx {
                ui.invoke_scroll_to_row(idx as i32);
            }
        });
    });
}

fn run_window(cli: &CliArgs, initial_lang: Lang) -> ExitCode {
    let ui = match SuiteSetup::new() {
        Ok(ui) => ui,
        Err(e) => {
            eprintln!("Maktab Setup failed to open window: {e}");
            return ExitCode::FAILURE;
        }
    };
    ui.set_dark(platform::system_dark());
    ui.set_rtl(initial_lang.is_rtl());

    let log_file = Some(default_log_path());
    let engine = Arc::new(Mutex::new(
        SuiteEngine::new(
            official_catalog(),
            cli.apps.as_deref(),
            SUITE_TARGET,
            OnlinePackageSource {
                allow_localhost_http: false,
                log_file: log_file.clone(),
            },
            SystemInstallerRunner {
                log_file: log_file.clone(),
                ..SystemInstallerRunner::default()
            },
            SystemInspector,
            log_file,
        )
        .with_watermark_root(Some(platform::default_watermark_root())),
    ));
    let initial_entries = engine.lock().unwrap().entries.clone();
    let snapshot = Arc::new(Mutex::new(UiSnapshot::new(initial_entries)));
    let cancel = Arc::new(SuiteCancel::new());
    let prompts = Arc::new(PromptCoordinator::new());

    {
        let snap = snapshot.lock().unwrap().clone();
        render_snapshot(&ui, &snap, initial_lang);
    }

    let weak = ui.as_weak();
    ui.on_drag(move || {
        if let Some(ui) = weak.upgrade() {
            platform::drag_window(ui.window());
        }
    });

    let weak = ui.as_weak();
    ui.on_toggle_theme(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_dark(!ui.get_dark());
        }
    });

    // S11: Language toggle locks only the lightweight `snapshot` (never `engine`),
    // so mid-run language switches ALWAYS re-localize every row and banner cleanly.
    let weak = ui.as_weak();
    let snap_lang = snapshot.clone();
    ui.on_toggle_lang(move || {
        if let Some(ui) = weak.upgrade() {
            let next_rtl = !ui.get_rtl();
            ui.set_rtl(next_rtl);
            let lang = Lang::from_rtl(next_rtl);
            let snap = snap_lang.lock().unwrap().clone();
            render_snapshot(&ui, &snap, lang);
        }
    });

    let weak = ui.as_weak();
    let engine_toggle = engine.clone();
    let snap_toggle = snapshot.clone();
    ui.on_toggle_app(move |idx| {
        if let Some(ui) = weak.upgrade()
            && !ui.get_selection_locked()
            && let Ok(mut guard) = engine_toggle.try_lock()
            && let Some(entry) = guard.entries.get_mut(idx as usize)
            && entry.is_selectable()
        {
            entry.selected = !entry.selected;
            let entries = guard.entries.clone();
            drop(guard);
            let mut snap = snap_toggle.lock().unwrap();
            snap.entries = entries;
            let lang = Lang::from_rtl(ui.get_rtl());
            render_snapshot(&ui, &snap, lang);
        }
    });

    // S12: Expand/collapse per-app full error detail even while busy or after run.
    let weak = ui.as_weak();
    let snap_expand = snapshot.clone();
    ui.on_toggle_expand(move |idx| {
        if let Some(ui) = weak.upgrade() {
            let mut snap = snap_expand.lock().unwrap();
            if let Some(flag) = snap.expanded.get_mut(idx as usize) {
                *flag = !*flag;
            }
            let lang = Lang::from_rtl(ui.get_rtl());
            render_snapshot(&ui, &snap, lang);
        }
    });

    let weak = ui.as_weak();
    let engine_all = engine.clone();
    let snap_all = snapshot.clone();
    ui.on_toggle_all(move || {
        if let Some(ui) = weak.upgrade()
            && !ui.get_selection_locked()
            && let Ok(mut guard) = engine_all.try_lock()
        {
            let all_selected = guard
                .entries
                .iter()
                .filter(|e| e.is_selectable())
                .all(|e| e.selected);
            let target = !all_selected;
            for entry in &mut guard.entries {
                if entry.is_selectable() {
                    entry.selected = target;
                }
            }
            let entries = guard.entries.clone();
            drop(guard);
            let mut snap = snap_all.lock().unwrap();
            snap.entries = entries;
            let lang = Lang::from_rtl(ui.get_rtl());
            render_snapshot(&ui, &snap, lang);
        }
    });

    let weak = ui.as_weak();
    let engine_go = engine.clone();
    let snap_go = snapshot.clone();
    let cancel_go = cancel.clone();
    let prompts_go = prompts.clone();
    ui.on_start_install(move || {
        if let Some(ui) = weak.upgrade() {
            let lang = Lang::from_rtl(ui.get_rtl());
            spawn_install(
                ui.as_weak(),
                engine_go.clone(),
                snap_go.clone(),
                cancel_go.clone(),
                prompts_go.clone(),
                lang,
                false,
            );
        }
    });

    let weak = ui.as_weak();
    let engine_retry = engine.clone();
    let snap_retry = snapshot.clone();
    let cancel_retry = cancel.clone();
    let prompts_retry = prompts.clone();
    ui.on_retry_failed(move || {
        if let Some(ui) = weak.upgrade() {
            let lang = Lang::from_rtl(ui.get_rtl());
            // Z1/M4: Derive exact retry action from the single presentation
            // function: Ready -> reload failed feeds; PartialFail/Cancelled ->
            // continue the incomplete batch (keeping finished apps untouched).
            let action = {
                let snap = snap_retry.lock().unwrap();
                evaluate_suite_presentation(
                    &snap.entries,
                    to_presentation_phase(snap.phase),
                    snap.cancelling,
                    snap.phase == SuitePhase::Cancelled,
                    lang,
                )
                .retry_action
            };
            match action {
                RetryAction::ReloadFailedFeeds => {
                    spawn_refresh(
                        ui.as_weak(),
                        engine_retry.clone(),
                        snap_retry.clone(),
                        cancel_retry.clone(),
                        lang,
                        true,
                    );
                }
                RetryAction::ContinueBatch => {
                    spawn_install(
                        ui.as_weak(),
                        engine_retry.clone(),
                        snap_retry.clone(),
                        cancel_retry.clone(),
                        prompts_retry.clone(),
                        lang,
                        true,
                    );
                }
                RetryAction::None => {}
            }
        }
    });

    let weak = ui.as_weak();
    let engine_online = engine.clone();
    let snap_online = snapshot.clone();
    let cancel_online = cancel.clone();
    ui.on_retry_online(move || {
        if let Some(ui) = weak.upgrade() {
            let lang = Lang::from_rtl(ui.get_rtl());
            spawn_refresh(
                ui.as_weak(),
                engine_online.clone(),
                snap_online.clone(),
                cancel_online.clone(),
                lang,
                false,
            );
        }
    });

    ui.on_open_official_download(move || {
        platform::open_official_download_page(SUITE_OFFICIAL_DOWNLOAD_URL);
    });

    let prompts_close = prompts.clone();
    ui.on_close_open_app(move || {
        prompts_close.respond(OpenAppDecision::CloseAndContinue);
    });

    let prompts_skip = prompts.clone();
    ui.on_skip_open_app(move || {
        prompts_skip.respond(OpenAppDecision::Skip);
    });

    let engine_open = engine.clone();
    ui.on_open_installed_apps(move || {
        if let Ok(guard) = engine_open.try_lock() {
            let _ = guard.open_installed_selected();
        }
        let _ = slint::quit_event_loop();
    });

    let weak = ui.as_weak();
    let snap_cancel = snapshot.clone();
    let cancel_btn = cancel.clone();
    let prompts_cancel = prompts.clone();
    ui.on_cancel_or_close(move || {
        if let Some(ui) = weak.upgrade() {
            match ui.get_phase() {
                SuitePhase::Checking => {
                    // M5: Cancel parallel feed check immediately and close
                    // without waiting for any 15s network timeout!
                    cancel_btn.request_cancel();
                    let _ = slint::quit_event_loop();
                }
                SuitePhase::Running | SuitePhase::OpenApp | SuitePhase::UnknownVersion => {
                    cancel_btn.request_cancel();
                    ui.set_can_cancel(false);
                    {
                        let mut snap = snap_cancel.lock().unwrap();
                        snap.cancelling = true;
                        let lang = Lang::from_rtl(ui.get_rtl());
                        render_snapshot(&ui, &snap, lang);
                    }
                    // Z5: Atomically mark prompt coordinator cancelled and wake any waiting prompt!
                    prompts_cancel.cancel_and_wake();
                }
                _ => {
                    let _ = slint::quit_event_loop();
                }
            }
        }
    });

    // S6/M5: Alt+F4 / native window close goes through the exact same cancel path!
    let weak = ui.as_weak();
    let cancel_close = cancel.clone();
    ui.window().on_close_requested(move || {
        if let Some(ui) = weak.upgrade() {
            match ui.get_phase() {
                SuitePhase::Checking => {
                    cancel_close.request_cancel();
                    return slint::CloseRequestResponse::HideWindow;
                }
                SuitePhase::Running | SuitePhase::OpenApp | SuitePhase::UnknownVersion => {
                    ui.invoke_cancel_or_close();
                    return slint::CloseRequestResponse::KeepWindowShown;
                }
                _ => {}
            }
        }
        slint::CloseRequestResponse::HideWindow
    });

    spawn_refresh(
        ui.as_weak(),
        engine.clone(),
        snapshot.clone(),
        cancel.clone(),
        initial_lang,
        false,
    );
    let _ = platform::fit_and_center_window(ui.window(), DEFAULT_WIN_W, DEFAULT_WIN_H);
    if let Err(e) = ui.run() {
        eprintln!("Maktab Setup window error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
