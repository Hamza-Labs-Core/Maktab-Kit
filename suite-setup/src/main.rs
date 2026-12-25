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
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod catalog;
mod engine;
#[cfg(windows)]
mod home;
mod look;
mod platform;
mod self_update;
mod source;
mod stage;
#[cfg(unix)]
mod unix;

#[cfg(test)]
mod tests;

use catalog::{
    AppId, AppSpec, InstallInspector, SUITE_OFFICIAL_DOWNLOAD_URL, SystemInspector,
    official_catalog,
};
use engine::{
    AppEntry, AppRunState, BatchProgress, CliArgs, OpenAppDecision, PresentationPhase,
    ProgressObserver, QuietObserver, RetryAction, SessionMode, SuiteCancel, SuiteEngine,
    SuiteExitCode, SuitePresentation, default_log_path, entry_progress, evaluate_suite_state,
    format_entry_badge, format_size, log_suite_event,
};
use maktab_kit::shared::Choices;
use maktab_kit::update::status::{Lang, UpdateError};
use self_update::{Step, Updates};
use semver::Version;
use slint::{Color, ComponentHandle, Image, ModelRc, VecModel};
use source::{
    InstallerRunner, OnlinePackageSource, PackageSource, SUITE_TARGET, SystemInstallerRunner,
};
use std::{
    cell::RefCell,
    collections::BTreeSet,
    env,
    path::PathBuf,
    process::ExitCode,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

slint::include_modules!();

#[cfg(windows)]
use home::Installed;
/// Only the installed copy on Windows has one so far.
#[cfg(not(windows))]
type Installed = std::convert::Infallible;

/// Y1: Default logical window size tall enough to display all 6 rows cleanly on
/// standard screens; `fit_and_center_window` clamps it to fit small screens
/// (e.g. 1366x768 @ 125% => ~1092x574 logical px) with scrollbar & edge fade.
const DEFAULT_WIN_W: f32 = 680.0;
const DEFAULT_WIN_H: f32 = 650.0;

fn main() -> ExitCode {
    platform::restrict_dll_search();
    let temp = env::temp_dir();
    #[cfg(unix)]
    let temp = maktab_kit::update::fs_ops::resolve_user_path(&temp);
    let _ = env::set_current_dir(&temp);

    let mut args = env::args_os().skip(1).collect::<Vec<_>>();
    let uninstall = cfg!(unix) && args.iter().any(|arg| arg == "--uninstall");
    if uninstall {
        args.retain(|arg| arg != "--uninstall");
    }
    let cli = match CliArgs::parse(args) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("Maktab Setup: {e}");
            return ExitCode::from(SuiteExitCode::InvalidArgs as u8);
        }
    };

    let lang = cli.lang.unwrap_or_else(look::language);

    #[cfg(windows)]
    let installed = match home::start(&cli, lang) {
        home::Next::Window(installed) => installed,
        home::Next::Exit(code) => return code,
    };
    #[cfg(not(windows))]
    let installed = None;

    // Z6: Allow only one Maktab Setup instance per user session at a time
    // (named `Local\MaktabSetup-SingleInstance` mutex on Windows; never falls
    // back to a second location).
    let _instance_lock = match platform::SingleInstanceLock::acquire_for_user() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            if !cli.quiet && !platform::focus_existing_window() {
                platform::notify_already_running(lang.is_rtl());
            }
            // Opened again from the Start menu, or by a download.
            if !cli.quiet && installed.is_some() {
                return ExitCode::SUCCESS;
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

    #[cfg(unix)]
    if uninstall {
        let Some([id]) = cli.apps.as_deref().filter(|_| cli.quiet) else {
            return ExitCode::from(SuiteExitCode::InvalidArgs as u8);
        };
        let app = official_catalog()
            .into_iter()
            .find(|app| app.id == *id)
            .unwrap();
        let result = unix::uninstall(&app, false);
        println!("{}", unix::removal_message(&result, lang == Lang::Ar));
        return if result.is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    if cli.quiet {
        let _cleanup = platform::BackgroundCleanup::start(vec![temp]);
        return run_quiet(&cli, lang);
    }

    run_window(&cli, temp, installed)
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
    let check_pres = evaluate_suite_state(
        &engine.entries,
        SessionMode::AfterCheck {
            cancelled: refresh.cancelled,
        },
        false,
        lang,
    );
    if check_pres.phase == PresentationPhase::Offline {
        for (id, reason) in &refresh.feed_errors {
            eprintln!("Maktab Setup: {} offline: {reason}", id.slug());
        }
        return ExitCode::from(check_pres.exit_code as u8);
    }
    let cancel = SuiteCancel::new();
    let mut observer = QuietObserver {
        allow_close: cli.close,
    };
    let summary = engine.run_batch_with_cancel(lang, false, &cancel, &mut observer);
    engine::wait_for_stages(Duration::from_secs(1));
    let final_pres = engine::quiet_result(
        &engine.entries,
        cli.apps.as_deref(),
        summary.cancelled,
        lang,
    );
    for entry in &engine.entries {
        if !entry.kept.is_empty()
            && let Some(message) = entry.recovery_message(lang)
        {
            eprintln!("{} — {message}", entry.spec.name_en);
        }
    }
    for (id, reason) in &final_pres.batch_summary.failed {
        eprintln!("Maktab Setup: {} failed: {reason}", id.slug());
    }
    for id in &final_pres.batch_summary.skipped {
        eprintln!("Maktab Setup: {} skipped (incomplete)", id.slug());
    }
    for id in &final_pres.batch_summary.unconfirmed {
        eprintln!(
            "Maktab Setup: {} could not be confirmed after install",
            id.slug()
        );
    }
    ExitCode::from(final_pres.exit_code as u8)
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
    /// The installed copy could not update itself. It goes on, with a link to
    /// the download.
    UpdateFailed {
        version: Version,
    },
}

/// The installed copy's own update, which runs beside everything else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum OwnUpdate {
    None,
    Downloading {
        received: u64,
        total: u64,
    },
    /// Downloaded, but apps are being installed or a question is open.
    Waiting,
    /// The new version is starting and will close this window. Until then no
    /// install begins.
    Opening,
}

fn from_presentation_phase(phase: PresentationPhase) -> SuitePhase {
    match phase {
        PresentationPhase::Checking => SuitePhase::Checking,
        PresentationPhase::Ready => SuitePhase::Ready,
        PresentationPhase::Running => SuitePhase::Running,
        PresentationPhase::OpenApp => SuitePhase::OpenApp,
        PresentationPhase::UnknownVersion => SuitePhase::UnknownVersion,
        PresentationPhase::PartialFail => SuitePhase::PartialFail,
        PresentationPhase::Cancelled => SuitePhase::Cancelled,
        PresentationPhase::Offline => SuitePhase::Offline,
        PresentationPhase::Done => SuitePhase::Done,
    }
}

#[cfg(test)]
fn mode_from_test_phase(phase: SuitePhase) -> SessionMode {
    match phase {
        SuitePhase::Checking => SessionMode::Checking,
        SuitePhase::Ready | SuitePhase::Offline => SessionMode::AfterCheck { cancelled: false },
        SuitePhase::Running => SessionMode::Running,
        SuitePhase::OpenApp => SessionMode::PromptOpenApp,
        SuitePhase::UnknownVersion => SessionMode::PromptUnknownVersion,
        SuitePhase::PartialFail | SuitePhase::Done => SessionMode::AfterBatch { cancelled: false },
        SuitePhase::Cancelled => SessionMode::AfterBatch { cancelled: true },
    }
}

/// O5: Computes the next [`SessionMode`] and whether the window should close
/// when the user activates Cancel or requests window close. All phase and exit
/// code decisions go through [`evaluate_suite_state`].
pub(crate) fn apply_cancel_or_close(snap: &mut UiSnapshot, lang: Lang) -> bool {
    let pres = snap.presentation(lang);
    match pres.phase {
        PresentationPhase::Checking => {
            snap.mode = SessionMode::AfterCheck { cancelled: true };
            snap.cancelling = false;
            true
        }
        PresentationPhase::Running
        | PresentationPhase::OpenApp
        | PresentationPhase::UnknownVersion => {
            snap.cancelling = true;
            false
        }
        PresentationPhase::Ready => {
            if !pres.all_confirmed_current && pres.actionable_count > 0 {
                snap.mode = SessionMode::AfterCheck { cancelled: true };
            }
            true
        }
        PresentationPhase::Done
        | PresentationPhase::PartialFail
        | PresentationPhase::Cancelled
        | PresentationPhase::Offline => true,
    }
}

#[derive(Clone, Debug)]
enum OverallActivity {
    None,
    Running(BatchProgress),
    PartialFail,
    Done,
}

#[derive(Clone, Debug)]
struct UiSnapshot {
    entries: Vec<AppEntry>,
    expanded: Vec<bool>,
    mode: SessionMode,
    overall_progress: f32,
    activity: OverallActivity,
    banner: ActiveBanner,
    /// What the window says about a newer Maktab when nothing is more urgent.
    newer: ActiveBanner,
    own_update: OwnUpdate,
    cancelling: bool,
    /// The rows whose setup had started when Cancel came. Those still finish.
    finishing: BTreeSet<usize>,
}

impl UiSnapshot {
    fn new(entries: Vec<AppEntry>) -> Self {
        let len = entries.len();
        Self {
            entries,
            expanded: vec![false; len],
            mode: SessionMode::Checking,
            overall_progress: 0.0,
            activity: OverallActivity::None,
            banner: ActiveBanner::None,
            newer: ActiveBanner::None,
            own_update: OwnUpdate::None,
            cancelling: false,
            finishing: BTreeSet::new(),
        }
    }

    fn presentation(&self, lang: Lang) -> SuitePresentation {
        evaluate_suite_state(&self.entries, self.mode, self.cancelling, lang)
    }

    /// Whether the window can make way for a new version: nothing is being
    /// installed, no question is open, and no failure is waiting to be read.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn may_make_way(&self) -> bool {
        matches!(
            self.presentation(Lang::En).phase,
            PresentationPhase::Checking
                | PresentationPhase::Ready
                | PresentationPhase::Done
                | PresentationPhase::Offline
        )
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
    #[cfg(unix)]
    {
        ui.set_destination(unix::bareed_label(rtl).into());
        ui.set_second_destination(unix::destination_label(rtl).into());
    }
    #[cfg(windows)]
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        ui.set_destination(
            std::path::PathBuf::from(local)
                .join("Programs")
                .display()
                .to_string()
                .into(),
        );
    }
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
            let kept =
                !entry.kept.is_empty() && matches!(entry.run_state, AppRunState::Done { .. });
            let error_detail = if kept {
                entry
                    .kept
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                entry.detail_reason(lang).unwrap_or_default()
            };
            #[cfg(not(target_os = "linux"))]
            let command = "";
            #[cfg(target_os = "linux")]
            let command = match &entry.run_state {
                AppRunState::Failed(engine::SuiteReason::MissingLibrary(lib)) => {
                    lib.command.as_str()
                }
                _ => "",
            };
            let download_url = entry.download_page_url().unwrap_or_default().to_owned();
            let is_expanded = expanded.get(idx).copied().unwrap_or(false);
            AppRowData {
                removable: cfg!(unix) && entry.is_installed_now(),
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
                version_text: entry
                    .verified_asset
                    .as_ref()
                    .map(|(v, _)| format!("v{v}"))
                    .unwrap_or_default()
                    .into(),
                badge_text: badge_text.into(),
                badge_tone,
                show_progress,
                progress,
                progress_meta: progress_meta.into(),
                is_failed,
                is_blocked,
                error_summary: entry
                    .recovery_message(lang)
                    .unwrap_or_else(|| match &entry.run_state {
                        AppRunState::Failed(engine::SuiteReason::Update(
                            maktab_kit::update::status::UpdateError::ChecksumMismatch,
                        )) => {
                            if rtl {
                                format!(
                                    "ملف التنزيل تالف، لذا لم يُثبّت {}. أعد المحاولة.",
                                    entry.spec.name_ar
                                )
                            } else {
                                format!(
                                    "The download was damaged, so {} wasn't installed. Try again.",
                                    entry.spec.name_en
                                )
                            }
                        }
                        _ if rtl => format!("لم يكتمل تثبيت {}. أعد المحاولة.", entry.spec.name_ar),
                        _ => format!(
                            "Setup could not finish installing {}. Try again.",
                            entry.spec.name_en
                        ),
                    })
                    .into(),
                error_detail: error_detail.into(),
                download_url: download_url.into(),
                copy_command: command.into(),
                expanded: is_expanded || !command.is_empty() || kept,
            }
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

fn downloaded_percent(part: f32, rtl: bool) -> String {
    // Only the last byte makes it 100%.
    let percent = (part * 100.0).floor();
    if rtl {
        format!("تم تنزيل {percent}%")
    } else {
        format!("{percent}% downloaded")
    }
}

/// What happens after Cancel: the setups that have started are left to finish.
fn cancel_note(snap: &UiSnapshot, rtl: bool) -> String {
    let running: Vec<_> = snap
        .finishing
        .iter()
        .filter_map(|&idx| snap.entries.get(idx))
        .filter(|e| e.run_state == AppRunState::Installing)
        .map(|e| &e.spec)
        .collect();
    match (running.as_slice(), rtl) {
        ([], false) => "Stopping now. Nothing more will be installed.".into(),
        ([], true) => "يجري الإيقاف الآن، ولن يُثبَّت شيء آخر.".into(),
        ([app], false) => format!(
            "{} will finish installing. Nothing else will start.",
            app.name_en
        ),
        ([app], true) => format!("سيكتمل تثبيت {}، ولن يبدأ غيره.", app.name_ar),
        ([a, b], false) => format!(
            "{} and {} will finish installing. Nothing else will start.",
            a.name_en, b.name_en
        ),
        ([a, b], true) => format!(
            "سيكتمل تثبيت {} و{}، ولن يبدأ غيرهما.",
            a.name_ar, b.name_ar
        ),
        (apps, false) => format!(
            "{} apps will finish installing. Nothing else will start.",
            apps.len()
        ),
        (apps, true) => format!("سيكتمل تثبيت {} تطبيقات، ولن يبدأ غيرها.", apps.len()),
    }
}

/// One line for what is happening now: the running setups first, then downloads.
fn running_status(entries: &[AppEntry], rtl: bool) -> String {
    let chosen: Vec<_> = entries.iter().filter(|e| e.selected).collect();
    let name = |e: &AppEntry| {
        if rtl {
            e.spec.name_ar.clone()
        } else {
            e.spec.name_en.clone()
        }
    };
    let installing: Vec<_> = chosen
        .iter()
        .filter(|e| e.run_state == AppRunState::Installing)
        .collect();
    match (installing.as_slice(), rtl) {
        ([] | [_], _) => {}
        ([a, b], true) => return format!("جارٍ تثبيت {} و{}", name(a), name(b)),
        ([a, b], false) => return format!("Installing {} and {}", name(a), name(b)),
        (apps, true) => return format!("جارٍ تثبيت {} تطبيقات", apps.len()),
        (apps, false) => return format!("Installing {} apps", apps.len()),
    }
    if let [app] = installing.as_slice() {
        let finished = chosen
            .iter()
            .filter(|e| {
                matches!(
                    e.run_state,
                    AppRunState::Done { .. }
                        | AppRunState::AlreadyCurrent { .. }
                        | AppRunState::Unconfirmed { .. }
                        | AppRunState::Skipped(_)
                        | AppRunState::Failed(_)
                )
            })
            .count();
        let (index, total, name) = (finished + 1, chosen.len(), name(app));
        return if rtl {
            format!("جارٍ التثبيت {index} من {total} — {name}")
        } else {
            format!("Installing {index} of {total} — {name}")
        };
    }
    let downloading: Vec<_> = chosen
        .iter()
        .filter(|e| matches!(e.run_state, AppRunState::Downloading { .. }))
        .collect();
    match (downloading.as_slice(), rtl) {
        ([], _) => {}
        ([app], true) => return format!("جارٍ تنزيل {}", name(app)),
        ([app], false) => return format!("Downloading {}", name(app)),
        ([_, _], true) => return "جارٍ تنزيل تطبيقين".into(),
        (apps, true) => return format!("جارٍ تنزيل {} تطبيقات", apps.len()),
        (apps, false) => return format!("Downloading {} apps", apps.len()),
    }
    if let Some(app) = chosen
        .iter()
        .find(|e| e.run_state == AppRunState::Verifying)
    {
        return if rtl {
            format!("جارٍ فحص التنزيل — {}", name(app))
        } else {
            format!("Checking the download — {}", name(app))
        };
    }
    let asking = |e: &&AppEntry| {
        matches!(
            e.run_state,
            AppRunState::WaitingClose | AppRunState::WaitingUnknownConfirm
        )
    };
    if chosen.iter().any(asking) {
        return if rtl {
            "بانتظار ردّك".into()
        } else {
            "Waiting for your answer".into()
        };
    }
    if rtl {
        "جارٍ تثبيت التطبيقات المحددة…".into()
    } else {
        "Installing selected apps…".into()
    }
}

fn render_snapshot(ui: &SuiteSetup, snap: &UiSnapshot, lang: Lang) {
    let rtl = lang.is_rtl();
    let pres = snap.presentation(lang);
    let ui_phase = from_presentation_phase(pres.phase);

    ui.set_apps(build_row_models(ui, &snap.entries, &snap.expanded, lang));
    ui.set_all_checked(pres.selectable_count > 0 && pres.selected_count == pres.selectable_count);
    ui.set_some_checked(pres.selected_count > 0);
    ui.set_selected_count(pres.selected_count as i32);
    ui.set_selectable_count(pres.selectable_count as i32);
    ui.set_actionable_count(pres.actionable_count as i32);
    ui.set_total_size_text(format_size(pres.total_download_bytes, rtl).into());
    ui.set_selection_summary(pres.selection_summary.into());
    ui.set_primary_button_label(pres.primary_button_label.into());
    ui.set_close_only(
        cfg!(unix) && pres.phase == PresentationPhase::Ready && pres.all_confirmed_current,
    );
    ui.set_primary_enabled(pres.primary_enabled || ui.get_close_only());
    ui.set_secondary_button_label(pres.secondary_button_label.into());
    ui.set_retry_button_label(pres.retry_button_label.into());
    ui.set_has_retryable(pres.retry_action != RetryAction::None);
    ui.set_has_installed_to_open(pres.has_installed_to_open);
    ui.set_selection_locked(pres.selection_locked);
    ui.set_is_cancelling(snap.cancelling);
    ui.set_cancel_note(cancel_note(snap, rtl).into());

    let pct_clamped = snap.overall_progress.clamp(0.0, 1.0);
    ui.set_overall_progress(pct_clamped);
    ui.set_overall_pct_text(format!("{:.0}%", pct_clamped * 100.0).into());

    // A run that stopped early is measured in finished apps: its downloads may
    // all have arrived, and a full bar would read as finished.
    if matches!(
        pres.phase,
        PresentationPhase::PartialFail | PresentationPhase::Cancelled
    ) {
        let done = pres.batch_summary.succeeded.len();
        let total = snap.entries.iter().filter(|e| e.selected).count();
        ui.set_overall_progress(done as f32 / total.max(1) as f32);
        ui.set_overall_pct_text(
            if rtl {
                format!("اكتمل {done} من {total}")
            } else {
                format!("{done} of {total} done")
            }
            .into(),
        );
    }

    if pres.phase == PresentationPhase::Done
        && snap.entries.iter().all(AppEntry::is_confirmed_current)
    {
        let count = snap.entries.len();
        ui.set_overall_pct_text(
            if rtl {
                format!("كل التطبيقات محدّثة ({count})")
            } else {
                format!("All {count} up to date")
            }
            .into(),
        );
    }
    let overall_status = match &snap.activity {
        OverallActivity::Running(progress)
            if matches!(
                pres.phase,
                PresentationPhase::Running
                    | PresentationPhase::OpenApp
                    | PresentationPhase::UnknownVersion
            ) =>
        {
            if progress.total > 0 {
                let unit = if rtl { "م.ب" } else { "MB" };
                ui.set_overall_pct_text(
                    format!(
                        "{} · {} / {} {unit}",
                        downloaded_percent(pct_clamped, rtl),
                        progress.received / 1048576,
                        progress.total / 1048576
                    )
                    .into(),
                );
            }
            if snap.cancelling && snap.finishing.is_empty() {
                if rtl {
                    "جارٍ الإلغاء…"
                } else {
                    "Cancelling…"
                }
                .into()
            } else {
                running_status(&snap.entries, rtl)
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

    // Anything else the window has to say comes first.
    let banner = match (&snap.banner, &snap.newer) {
        (
            ActiveBanner::None
            | ActiveBanner::SuiteUpgradeRequired {
                newer_version: None,
            },
            newer,
        ) if !matches!(newer, ActiveBanner::None)
            && matches!(
                pres.phase,
                PresentationPhase::Ready | PresentationPhase::Done
            ) =>
        {
            newer
        }
        (banner, _) => banner,
    };
    let (title, desc, primary_label) = match banner {
        ActiveBanner::None => (String::new(), String::new(), String::new()),
        ActiveBanner::UpdateFailed { version } => (
            if rtl {
                "تعذّر على مكتب تحديث نفسه".into()
            } else {
                "Maktab could not update itself".into()
            },
            if rtl {
                format!("كل شيء يعمل كالمعتاد. يمكنك تنزيل الإصدار {version} بنفسك.")
            } else {
                format!("Everything still works. You can download version {version} yourself.")
            },
            String::new(),
        ),
        ActiveBanner::Offline => {
            if rtl {
                (
                    "لا يوجد اتصال بالإنترنت".into(),
                    "يحتاج إعداد مكتب للاتصال للتحقق من التنزيلات. أعد الاتصال وحاول مجدداً.".into(),
                    String::new(),
                )
            } else {
                (
                    "No internet connection".into(),
                    "Maktab Setup needs a connection to verify downloads. Reconnect and try again."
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
            let damaged = snap.entries.iter().any(|e| {
                matches!(
                    e.run_state,
                    AppRunState::Failed(engine::SuiteReason::Update(
                        maktab_kit::update::status::UpdateError::ChecksumMismatch
                    ))
                )
            });
            let status = if rtl {
                format!("اكتمل {succeeded} · لم يكتمل {incomplete}")
            } else {
                format!("{succeeded} finished · {incomplete} incomplete")
            };
            ui.set_overall_status(
                if incomplete == 1 && !joined.is_empty() {
                    format!("{status} ({joined})")
                } else {
                    status
                }
                .into(),
            );
            let title = match (rtl, joined.is_empty(), incomplete) {
                (true, true, _) => "لم يكتمل التثبيت".into(),
                (false, true, _) => "Setup didn’t finish".into(),
                (true, _, _) => format!("تعذّر تثبيت {joined}"),
                (false, _, 1) => format!("{joined} wasn't installed"),
                (false, _, _) => format!("Setup couldn't finish installing {joined}"),
            };
            let desc = match (rtl, damaged && incomplete == 1) {
                (true, true) => "ملف التنزيل تالف. أعد المحاولة.",
                (false, true) => "The download was damaged. Try again.",
                (true, false) => "راجع التفاصيل ثم أعد المحاولة.",
                (false, false) => "Check the details and try again.",
            };
            let desc = if incomplete == 1 {
                snap.entries.iter().find_map(|e| e.recovery_message(lang))
            } else {
                None
            }
            .unwrap_or_else(|| desc.into());
            (title, desc, String::new())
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
    let show_download_latest = matches!(
        banner,
        ActiveBanner::SuiteUpgradeRequired { .. } | ActiveBanner::UpdateFailed { .. }
    ) || snap.entries.iter().any(AppEntry::needs_suite_upgrade);
    ui.set_show_download_latest(show_download_latest);
    render_own_update(ui, snap, pres.phase, rtl);
    ui.set_banner_title(title.into());
    ui.set_banner_desc(desc.into());
    ui.set_banner_primary_label(primary_label.into());
    ui.set_phase(ui_phase);
}

fn render_own_update(ui: &SuiteSetup, snap: &UiSnapshot, phase: PresentationPhase, rtl: bool) {
    // Nothing runs, but the results stay until the person has dealt with them.
    let incomplete = matches!(
        phase,
        PresentationPhase::PartialFail | PresentationPhase::Cancelled
    );
    let (text, progress) = match (snap.own_update, rtl) {
        (OwnUpdate::None, _) => (String::new(), 0.0),
        (OwnUpdate::Downloading { received, total }, _) => {
            let part = received as f32 / total.max(1) as f32;
            let percent = (part * 100.0).floor();
            let text = if rtl {
                format!("جارٍ تحديث مكتب… {percent}%")
            } else {
                format!("Updating Maktab… {percent}%")
            };
            (text, part)
        }
        (OwnUpdate::Waiting, true) if incomplete => (
            "يُفتح الإصدار الجديد من مكتب بعد اكتمال التثبيت، أو في المرة القادمة".into(),
            1.0,
        ),
        (OwnUpdate::Waiting, false) if incomplete => (
            "The new Maktab opens once everything is installed, or next time".into(),
            1.0,
        ),
        (OwnUpdate::Waiting, true) => ("سيُفتح الإصدار الجديد من مكتب بعد الانتهاء".into(), 1.0),
        (OwnUpdate::Waiting, false) => ("The new Maktab opens when this is finished".into(), 1.0),
        (OwnUpdate::Opening, true) => ("جارٍ فتح الإصدار الجديد من مكتب…".into(), 1.0),
        (OwnUpdate::Opening, false) => ("Opening the new Maktab…".into(), 1.0),
    };
    ui.set_update_text(text.into());
    ui.set_update_progress(progress);
    if snap.own_update == OwnUpdate::Opening {
        ui.set_selection_locked(true);
        ui.set_primary_enabled(false);
        ui.set_has_retryable(false);
    }
}

/// Convenience helper for unit tests that sync a slice of entries directly.
#[cfg(test)]
fn sync_ui_from_entries(ui: &SuiteSetup, entries: &[AppEntry], lang: Lang) {
    let mut snap = UiSnapshot::new(entries.to_vec());
    snap.mode = mode_from_test_phase(ui.get_phase());
    render_snapshot(ui, &snap, lang);
}

/// Z5: Race-free coordinator between the worker's open-app/unknown-version
/// prompt and UI Cancel. Checking `cancelled` inside the SAME lock right after
/// registering `tx` guarantees a concurrent Cancel can never leave the worker
/// blocked in `rx.recv()`.
///
/// Only one question is open at a time: the batch asks them one by one.
#[derive(Default)]
pub(crate) struct PromptCoordinator {
    state: Mutex<(bool, Option<mpsc::Sender<OpenAppDecision>>)>,
}

impl PromptCoordinator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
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

/// O1: Monotonic run coordinator guaranteeing that an abandoned feed check or
/// download thread can NEVER mutate a newer run's UI snapshot or cancel state.
struct ActiveRun {
    id: AtomicU64,
    current: Mutex<(Arc<SuiteCancel>, Arc<PromptCoordinator>)>,
}

impl ActiveRun {
    fn new() -> Self {
        Self {
            id: AtomicU64::new(0),
            current: Mutex::new((
                Arc::new(SuiteCancel::new()),
                Arc::new(PromptCoordinator::new()),
            )),
        }
    }

    fn start_new(&self) -> (u64, Arc<SuiteCancel>, Arc<PromptCoordinator>) {
        let mut slot = self.current.lock().unwrap();
        slot.0.request_cancel();
        slot.1.cancel_and_wake();
        let next_id = self.id.fetch_add(1, Ordering::AcqRel) + 1;
        let cancel = Arc::new(SuiteCancel::new());
        let prompts = Arc::new(PromptCoordinator::new());
        *slot = (cancel.clone(), prompts.clone());
        (next_id, cancel, prompts)
    }

    fn is_current(&self, id: u64) -> bool {
        self.id.load(Ordering::Acquire) == id
    }

    /// Returns the rows whose setup has started and will still finish.
    fn cancel_current(&self) -> BTreeSet<usize> {
        let slot = self.current.lock().unwrap();
        slot.0.request_cancel();
        slot.1.cancel_and_wake();
        slot.0.running_installers()
    }

    fn respond_prompt(&self, decision: OpenAppDecision) {
        let slot = self.current.lock().unwrap();
        slot.1.respond(decision);
    }
}

/// The least time between an answer and the next question.
const ANSWER_GAP: Duration = Duration::from_millis(600);

struct UiObserver {
    run_id: u64,
    active_run: Arc<ActiveRun>,
    weak: slint::Weak<SuiteSetup>,
    snapshot: Arc<Mutex<UiSnapshot>>,
    prompts: Arc<PromptCoordinator>,
    cancel: Arc<SuiteCancel>,
    answered: Mutex<Option<Instant>>,
}

impl UiObserver {
    fn prompt(&self, mode: SessionMode, banner: ActiveBanner) -> OpenAppDecision {
        // Z5/O1: Check cancel and active run atomically while registering the sender;
        // if cancel won before or during setup, return Cancel immediately without waiting.
        if self.cancel.is_cancelled() || !self.active_run.is_current(self.run_id) {
            return OpenAppDecision::Cancel;
        }
        // The second click of a double-click must not answer the next question.
        let last = *self.answered.lock().unwrap();
        if let Some(rest) = last.and_then(|at| ANSWER_GAP.checked_sub(at.elapsed())) {
            std::thread::sleep(rest);
        }
        let Some(rx) = self.prompts.register() else {
            return OpenAppDecision::Cancel;
        };
        if self.cancel.is_cancelled() || !self.active_run.is_current(self.run_id) {
            self.prompts.clear();
            return OpenAppDecision::Cancel;
        }
        {
            let mut snap = self.snapshot.lock().unwrap();
            snap.mode = mode;
            snap.banner = banner;
        }
        let snap_ref = self.snapshot.clone();
        let active_ref = self.active_run.clone();
        let run_id = self.run_id;
        let _ = self.weak.upgrade_in_event_loop(move |ui| {
            if !active_ref.is_current(run_id) {
                return;
            }
            let lang = Lang::from_rtl(ui.get_rtl());
            let snap = snap_ref.lock().unwrap().clone();
            render_snapshot(&ui, &snap, lang);
        });
        let decision = rx.recv().unwrap_or(OpenAppDecision::Cancel);
        self.prompts.clear();
        *self.answered.lock().unwrap() = Some(Instant::now());
        if self.active_run.is_current(self.run_id) {
            {
                let mut snap = self.snapshot.lock().unwrap();
                if snap.mode == mode {
                    snap.mode = SessionMode::Running;
                    snap.banner = ActiveBanner::None;
                }
            }
            let snap_ref = self.snapshot.clone();
            let active_ref = self.active_run.clone();
            let _ = self.weak.upgrade_in_event_loop(move |ui| {
                if !active_ref.is_current(run_id) {
                    return;
                }
                let lang = Lang::from_rtl(ui.get_rtl());
                let snap = snap_ref.lock().unwrap().clone();
                render_snapshot(&ui, &snap, lang);
            });
        }
        decision
    }
}

impl ProgressObserver for UiObserver {
    fn on_app_update(&self, index: usize, entry: &AppEntry, progress: BatchProgress) {
        if !self.active_run.is_current(self.run_id) {
            return;
        }
        {
            let mut snap = self.snapshot.lock().unwrap();
            if index < snap.entries.len() {
                snap.entries[index] = entry.clone();
                snap.sync_row_auto_expand(index);
            }
            if progress.total > 0 {
                snap.overall_progress = progress.received as f32 / progress.total as f32;
            }
            snap.activity = OverallActivity::Running(progress);
        }
        let snap_ref = self.snapshot.clone();
        let active_ref = self.active_run.clone();
        let run_id = self.run_id;
        let _ = self.weak.upgrade_in_event_loop(move |ui| {
            if !active_ref.is_current(run_id) {
                return;
            }
            let lang = Lang::from_rtl(ui.get_rtl());
            let snap = snap_ref.lock().unwrap().clone();
            render_snapshot(&ui, &snap, lang);
        });
    }

    fn on_open_app(&self, app: &AppSpec, supports_close: bool) -> OpenAppDecision {
        self.prompt(
            SessionMode::PromptOpenApp,
            ActiveBanner::OpenApp {
                app_en: app.name_en.clone(),
                app_ar: app.name_ar.clone(),
                supports_close,
            },
        )
    }

    fn on_unknown_version(&self, app: &AppSpec, target: &Version) -> OpenAppDecision {
        self.prompt(
            SessionMode::PromptUnknownVersion,
            ActiveBanner::UnknownVersion {
                app_en: app.name_en.clone(),
                app_ar: app.name_ar.clone(),
                target: target.clone(),
            },
        )
    }
}

type LiveEngine = SuiteEngine<OnlinePackageSource, SystemInstallerRunner, SystemInspector>;

fn log_self_update(what: &str, error: &UpdateError) {
    log_suite_event(
        Some(&default_log_path()),
        "warn",
        "self-update",
        &format!("{what}: {error:?}"),
    );
}

/// Changes what the window says about the update, unless it was cancelled.
fn show_own_update(
    weak: &slint::Weak<SuiteSetup>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
    updates: &Updates,
    change: impl FnOnce(&mut UiSnapshot),
) {
    {
        let mut snap = snapshot.lock().unwrap();
        // Asked under the lock: Cancel clears the text under the same one.
        if updates.cancel.is_cancelled() {
            return;
        }
        change(&mut snap);
    }
    let snapshot = snapshot.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        let snap = snapshot.lock().unwrap().clone();
        render_snapshot(&ui, &snap, Lang::from_rtl(ui.get_rtl()));
    });
}

/// Looks for a newer Maktab while the window is in use. The installed copy
/// downloads it and makes way for it; any other only says that there is one.
fn spawn_self_update(
    weak: slint::Weak<SuiteSetup>,
    snapshot: Arc<Mutex<UiSnapshot>>,
    updates: Arc<Updates>,
    lang: Lang,
) {
    std::thread::spawn(move || {
        let show = |change: &dyn Fn(&mut UiSnapshot)| {
            show_own_update(&weak, &snapshot, &updates, change);
        };
        let Some(release) = updates.look() else {
            return;
        };
        let version = release.version.clone();
        let asset = match updates.step(&release) {
            Step::Hint => {
                return show(&|snap| {
                    snap.newer = ActiveBanner::SuiteUpgradeRequired {
                        newer_version: Some(version.clone()),
                    };
                });
            }
            Step::Tried => {
                return show(&|snap| {
                    snap.newer = ActiveBanner::UpdateFailed {
                        version: version.clone(),
                    };
                });
            }
            Step::Try(asset) => asset,
        };
        #[cfg(windows)]
        {
            let result = update_itself(&version, &asset, &weak, &snapshot, &updates, lang);
            let Err(e) = result else { return };
            if updates.cancel.is_cancelled() {
                return;
            }
            log_self_update(&format!("updating to {version}"), &e);
        }
        // Only the installed copy gets here, and there is none yet.
        #[cfg(not(windows))]
        let _ = (asset, lang);
        show(&|snap| {
            snap.own_update = OwnUpdate::None;
            snap.newer = ActiveBanner::UpdateFailed {
                version: version.clone(),
            };
        });
    });
}

/// `Ok` once this window has been asked to close for the new version.
#[cfg(windows)]
fn update_itself(
    version: &Version,
    asset: &maktab_kit::update::verify::ReleaseAsset,
    weak: &slint::Weak<SuiteSetup>,
    snapshot: &Arc<Mutex<UiSnapshot>>,
    updates: &Updates,
    lang: Lang,
) -> Result<(), UpdateError> {
    let show = |own_update| {
        show_own_update(weak, snapshot, updates, |snap| snap.own_update = own_update);
    };
    let total = asset.size;
    show(OwnUpdate::Downloading { received: 0, total });
    let mut shown = 0;
    let download = self_update::download(version, asset, &updates.cancel, &mut |received, _| {
        let percent = received * 100 / total.max(1);
        if percent != shown {
            shown = percent;
            show(OwnUpdate::Downloading { received, total });
        }
    })?;
    wait_for_way(snapshot, &updates.cancel, || show(OwnUpdate::Waiting))?;
    show(OwnUpdate::Opening);
    // The language the window shows now.
    let (tx, rx) = mpsc::channel();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        let _ = tx.send(Lang::from_rtl(ui.get_rtl()));
    });
    let lang = rx.recv_timeout(Duration::from_secs(2)).unwrap_or(lang);
    // The window no longer lets anyone change them.
    let ticks = self_update::ticks(&snapshot.lock().unwrap().entries);
    download.open(updates, lang, &ticks)
}

/// Waits until the window can make way, and keeps new installs from starting
/// from that moment on.
#[cfg(any(windows, test))]
fn wait_for_way(
    snapshot: &Mutex<UiSnapshot>,
    cancel: &SuiteCancel,
    waiting: impl Fn(),
) -> Result<(), UpdateError> {
    let mut said = false;
    loop {
        {
            let mut snap = snapshot.lock().unwrap();
            if cancel.is_cancelled() {
                return Err(UpdateError::Cancelled);
            }
            if snap.may_make_way() {
                snap.own_update = OwnUpdate::Opening;
                return Ok(());
            }
        }
        if !said {
            waiting();
            said = true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn spawn_refresh(
    weak: slint::Weak<SuiteSetup>,
    engine: Arc<Mutex<LiveEngine>>,
    snapshot: Arc<Mutex<UiSnapshot>>,
    active_run: Arc<ActiveRun>,
    lang: Lang,
    failed_only: bool,
) {
    let (run_id, cancel, _prompts) = {
        let mut snap = snapshot.lock().unwrap();
        if snap.own_update == OwnUpdate::Opening {
            return;
        }
        let run = active_run.start_new();
        snap.mode = SessionMode::Checking;
        snap.cancelling = false;
        snap.banner = ActiveBanner::None;
        run
    };
    let snap_init = snapshot.clone();
    let active_init = active_run.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        if !active_init.is_current(run_id) {
            return;
        }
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
        if !active_run.is_current(run_id) {
            return;
        }
        let was_cancelled = summary.cancelled || cancel.is_cancelled();
        {
            let mut snap = snapshot.lock().unwrap();
            if !active_run.is_current(run_id) {
                return;
            }
            snap.entries = entries;
            snap.cancelling = false;
            snap.mode = SessionMode::AfterCheck {
                cancelled: was_cancelled || cancel.is_cancelled(),
            };
            snap.expanded = vec![false; snap.entries.len()];
            for i in 0..snap.entries.len() {
                snap.sync_row_auto_expand(i);
            }
            let pres = snap.presentation(lang);
            let any_upgrade_required = snap.entries.iter().any(AppEntry::needs_suite_upgrade);
            snap.banner = match pres.phase {
                PresentationPhase::Offline => ActiveBanner::Offline,
                PresentationPhase::Ready if any_upgrade_required => {
                    ActiveBanner::SuiteUpgradeRequired {
                        newer_version: None,
                    }
                }
                _ => ActiveBanner::None,
            };
        }
        let snap_ref = snapshot.clone();
        let active_ref = active_run.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if !active_ref.is_current(run_id) {
                return;
            }
            ui.set_can_cancel(true);
            let lang = Lang::from_rtl(ui.get_rtl());
            let snap = snap_ref.lock().unwrap().clone();
            render_snapshot(&ui, &snap, lang);
        });
    });
}

fn spawn_install<S, R, I>(
    weak: slint::Weak<SuiteSetup>,
    engine: Arc<Mutex<SuiteEngine<S, R, I>>>,
    snapshot: Arc<Mutex<UiSnapshot>>,
    active_run: Arc<ActiveRun>,
    lang: Lang,
    retry_failed_only: bool,
) where
    S: PackageSource + 'static,
    R: InstallerRunner + 'static,
    I: InstallInspector + 'static,
{
    let (run_id, cancel, prompts) = {
        let mut snap = snapshot.lock().unwrap();
        // The new version is about to close this window.
        if snap.own_update == OwnUpdate::Opening {
            return;
        }
        let run = active_run.start_new();
        snap.mode = SessionMode::Running;
        snap.cancelling = false;
        snap.finishing.clear();
        snap.overall_progress = 0.0;
        snap.banner = ActiveBanner::None;
        run
    };
    let snap_init = snapshot.clone();
    let active_init = active_run.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        if !active_init.is_current(run_id) {
            return;
        }
        ui.set_can_cancel(true);
        let lang = Lang::from_rtl(ui.get_rtl());
        let snap = snap_init.lock().unwrap().clone();
        render_snapshot(&ui, &snap, lang);
    });
    std::thread::spawn(move || {
        let mut observer = UiObserver {
            run_id,
            active_run: active_run.clone(),
            weak: weak.clone(),
            snapshot: snapshot.clone(),
            prompts,
            cancel: cancel.clone(),
            answered: Mutex::default(),
        };
        let (summary, entries) = {
            let mut guard = engine.lock().unwrap();
            let s = guard.run_batch_with_cancel(lang, retry_failed_only, &cancel, &mut observer);
            (s, guard.entries.clone())
        };
        if !active_run.is_current(run_id) {
            return;
        }
        let mut first_failed_idx: Option<usize> = None;
        {
            let mut snap = snapshot.lock().unwrap();
            if !active_run.is_current(run_id) {
                return;
            }
            snap.entries = entries;
            snap.cancelling = false;
            snap.mode = SessionMode::AfterBatch {
                cancelled: summary.cancelled,
            };
            for i in 0..snap.entries.len() {
                snap.sync_row_auto_expand(i);
                if first_failed_idx.is_none()
                    && (snap.entries[i].is_failed() || snap.entries[i].is_incomplete())
                {
                    first_failed_idx = Some(i);
                }
            }
            let pres = snap.presentation(lang);
            let bs = &pres.batch_summary;
            match pres.phase {
                PresentationPhase::Cancelled => {
                    let remaining = snap
                        .entries
                        .iter()
                        .filter(|e| e.needs_batch_continue())
                        .count();
                    let done_count = bs.succeeded.len();
                    snap.banner = ActiveBanner::Cancelled {
                        succeeded: done_count,
                        remaining,
                    };
                    snap.activity = OverallActivity::None;
                }
                PresentationPhase::Offline => {
                    snap.overall_progress = 0.0;
                    snap.banner = ActiveBanner::Offline;
                    snap.activity = OverallActivity::None;
                }
                PresentationPhase::PartialFail => {
                    snap.activity = OverallActivity::PartialFail;
                    snap.banner = ActiveBanner::PartialFail {
                        succeeded: bs.succeeded.len(),
                        failed: bs.failed.len(),
                        skipped: bs.skipped.len(),
                        unconfirmed: bs.unconfirmed.len(),
                    };
                }
                _ => {
                    snap.overall_progress = 1.0;
                    snap.activity = OverallActivity::Done;
                    snap.banner = ActiveBanner::None;
                }
            }
        }
        let snap_ref = snapshot.clone();
        let active_ref = active_run.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if !active_ref.is_current(run_id) {
                return;
            }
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

fn run_window(cli: &CliArgs, temp: PathBuf, installed: Option<Installed>) -> ExitCode {
    let ui = match SuiteSetup::new() {
        Ok(ui) => ui,
        Err(e) => {
            eprintln!("Maktab Setup failed to open window: {e}");
            return ExitCode::FAILURE;
        }
    };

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
    let initial_entries = {
        let mut engine = engine.lock().unwrap();
        self_update::restore_ticks(&mut engine.entries);
        engine.entries.clone()
    };
    let official_download_urls: Vec<String> = official_catalog()
        .iter()
        .map(AppSpec::download_page_url)
        .collect();
    let snapshot = Arc::new(Mutex::new(UiSnapshot::new(initial_entries)));
    let active_run = Arc::new(ActiveRun::new());
    let updates = Arc::new(Updates::new(installed.is_some(), cli.lang.is_some()));

    maktab_kit::settings::start(Choices::default());
    look::connect(&ui, &snapshot, cli.lang);
    let initial_lang = Lang::from_rtl(ui.get_rtl());
    {
        let snap = snapshot.lock().unwrap().clone();
        render_snapshot(&ui, &snap, initial_lang);
    }

    let weak = ui.as_weak();
    ui.on_minimize_window(move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().set_minimized(true);
        }
    });

    let weak = ui.as_weak();
    ui.on_drag(move || {
        if let Some(ui) = weak.upgrade() {
            platform::drag_window(ui.window());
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
    let run_go = active_run.clone();
    ui.on_start_install(move || {
        if let Some(ui) = weak.upgrade() {
            let lang = Lang::from_rtl(ui.get_rtl());
            spawn_install(
                ui.as_weak(),
                engine_go.clone(),
                snap_go.clone(),
                run_go.clone(),
                lang,
                false,
            );
        }
    });

    let weak = ui.as_weak();
    let engine_retry = engine.clone();
    let snap_retry = snapshot.clone();
    let run_retry = active_run.clone();
    ui.on_retry_failed(move || {
        if let Some(ui) = weak.upgrade() {
            let lang = Lang::from_rtl(ui.get_rtl());
            // Z1/M4/O2/O5: Derive exact retry action from THE ONE presentation function.
            let action = snapshot_retry_action(&snap_retry, lang);
            match action {
                RetryAction::ReloadFailedFeeds => {
                    spawn_refresh(
                        ui.as_weak(),
                        engine_retry.clone(),
                        snap_retry.clone(),
                        run_retry.clone(),
                        lang,
                        true,
                    );
                }
                RetryAction::ContinueBatch => {
                    spawn_install(
                        ui.as_weak(),
                        engine_retry.clone(),
                        snap_retry.clone(),
                        run_retry.clone(),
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
    let run_online = active_run.clone();
    ui.on_retry_online(move || {
        if let Some(ui) = weak.upgrade() {
            let lang = Lang::from_rtl(ui.get_rtl());
            spawn_refresh(
                ui.as_weak(),
                engine_online.clone(),
                snap_online.clone(),
                run_online.clone(),
                lang,
                false,
            );
        }
    });

    let weak = ui.as_weak();
    let (snap_update, updates_cancel) = (snapshot.clone(), updates.clone());
    ui.on_cancel_update(move || {
        let mut snap = snap_update.lock().unwrap();
        updates_cancel.cancel.request_cancel();
        snap.own_update = OwnUpdate::None;
        if let Some(ui) = weak.upgrade() {
            render_snapshot(&ui, &snap, Lang::from_rtl(ui.get_rtl()));
        }
    });

    ui.on_open_official_download(move || {
        platform::open_official_download_page(SUITE_OFFICIAL_DOWNLOAD_URL);
    });

    ui.on_open_app_download(move |url| {
        let url_str = url.as_str();
        if official_download_urls.iter().any(|u| u == url_str) {
            platform::open_official_download_page(url_str);
        }
    });

    let run_close_prompt = active_run.clone();
    ui.on_close_open_app(move || {
        run_close_prompt.respond_prompt(OpenAppDecision::CloseAndContinue);
    });

    let run_skip_prompt = active_run.clone();
    ui.on_skip_open_app(move || {
        run_skip_prompt.respond_prompt(OpenAppDecision::Skip);
    });

    #[cfg(unix)]
    {
        let weak = ui.as_weak();
        let removal = engine.clone();
        ui.on_remove_app(move |idx| {
            if let Some(ui) = weak.upgrade()
                && let Ok(guard) = removal.try_lock()
                && let Some(entry) = guard.entries.get(idx as usize)
            {
                let result = unix::uninstall(&entry.spec, ui.get_delete_data());
                ui.set_removal_details(
                    result
                        .as_ref()
                        .err()
                        .map(ToString::to_string)
                        .unwrap_or_default()
                        .into(),
                );
                ui.set_removal_result(unix::removal_message(&result, ui.get_rtl()).into());
            }
        });
    }
    let single = engine.clone();
    ui.on_open_one(move |idx| {
        if let Ok(guard) = single.try_lock() {
            guard.open_confirmed(idx as usize);
        }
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
    let run_cancel = active_run.clone();
    ui.on_cancel_or_close(move || {
        if let Some(ui) = weak.upgrade() {
            let lang = Lang::from_rtl(ui.get_rtl());
            let mut snap = snap_cancel.lock().unwrap();
            let should_close = apply_cancel_or_close(&mut snap, lang);
            if should_close {
                run_cancel.cancel_current();
                drop(snap);
                let _ = slint::quit_event_loop();
            } else {
                snap.finishing = run_cancel.cancel_current();
                ui.set_can_cancel(false);
                render_snapshot(&ui, &snap, lang);
            }
        }
    });

    // S6/M5/O5: Alt+F4 / native window close goes through the exact same path!
    let weak = ui.as_weak();
    let snap_close = snapshot.clone();
    let run_close = active_run.clone();
    ui.window().on_close_requested(move || {
        if let Some(ui) = weak.upgrade() {
            let lang = Lang::from_rtl(ui.get_rtl());
            let mut snap = snap_close.lock().unwrap();
            let should_close = apply_cancel_or_close(&mut snap, lang);
            if should_close {
                run_close.cancel_current();
                return slint::CloseRequestResponse::HideWindow;
            }
            snap.finishing = run_close.cancel_current();
            ui.set_can_cancel(false);
            render_snapshot(&ui, &snap, lang);
            return slint::CloseRequestResponse::KeepWindowShown;
        }
        slint::CloseRequestResponse::HideWindow
    });

    spawn_refresh(
        ui.as_weak(),
        engine.clone(),
        snapshot.clone(),
        active_run.clone(),
        initial_lang,
        false,
    );
    spawn_self_update(
        ui.as_weak(),
        snapshot.clone(),
        updates.clone(),
        initial_lang,
    );
    let _ = platform::fit_and_center_window(ui.window(), DEFAULT_WIN_W, DEFAULT_WIN_H);
    #[cfg(windows)]
    let _close_when_asked = installed.map(|installed| {
        let (run, updates) = (active_run.clone(), updates.clone());
        installed.close_when_asked(&ui, snapshot.clone(), move || {
            let closes = updates.make_way();
            if closes {
                run.cancel_current();
            }
            closes
        })
    });
    #[cfg(not(windows))]
    let _ = installed;
    // Leftovers of earlier runs are cleaned once the window is up.
    let cleanup = Rc::new(RefCell::new(None));
    let slot = Rc::clone(&cleanup);
    slint::Timer::single_shot(Duration::from_millis(300), move || {
        let roots = [Some(temp), self_update::folder()];
        *slot.borrow_mut() = Some(platform::BackgroundCleanup::start(
            roots.into_iter().flatten().collect(),
        ));
    });
    if let Err(e) = ui.run() {
        eprintln!("Maktab Setup window error: {e}");
        return ExitCode::FAILURE;
    }
    // The person closed the window: a new version that is starting must not
    // open it again. It cannot have changed anything while this copy runs.
    updates.cancel.request_cancel();
    engine::wait_for_stages(Duration::from_secs(1));
    drop(cleanup.take());
    // O5: Interactive window returns the authoritative exit code of its final
    // presentation state (including Cancelled=3 when closed while Checking).
    let final_lang = Lang::from_rtl(ui.get_rtl());
    let final_pres = snapshot.lock().unwrap().presentation(final_lang);
    ExitCode::from(final_pres.exit_code as u8)
}

fn snapshot_retry_action(snapshot: &Mutex<UiSnapshot>, lang: Lang) -> RetryAction {
    snapshot.lock().unwrap().presentation(lang).retry_action
}
