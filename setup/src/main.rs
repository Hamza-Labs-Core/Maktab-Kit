// SPDX-License-Identifier: MPL-2.0
//! The suite's per-user setup program and uninstaller, shared by all six
//! Maktab apps (Bareed, Nosos, Jadawel, Wathaeq, Rosoom, Shara2e7).
//!
//! Supported command-line options:
//!   `<App>Setup.exe`                            interactive window (Install / Update / Open)
//!   `<App>Setup.exe --quiet`                    headless install; exit code 1 on failure
//!   `<App>Setup.exe --quiet --close`            headless install, closing a running copy safely
//!   `<App>Setup.exe --quiet --wait-pid <PID> --relaunch`
//!                                               in-app update: compact progress window (when display
//!                                               is available), wait for PID, install, relaunch, or
//!                                               expand to full error window on failure
//!   `<App>Setup.exe --update [<lang> <Dark|Light> <sha256:size>]`
//!                                               supervised in-app update with compact progress window,
//!                                               worker image verification, and Drop relaunch guard
//!   `<App>Setup.exe --apply-update`             supervised worker invoked by `--update`
//!   `<App>Setup.exe --uninstall [--quiet]`      forwards to the installed uninstaller
//!   `<App>Setup.exe --launch`                   (Unix) recover interrupted swap and launch app
//!   `uninstall.exe [--quiet]`                   interactive or quiet uninstaller
//!
//! Both `--lang=ar` and `--lang=en` override the Windows UI language.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod data;
#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(windows), path = "other.rs")]
mod platform;
#[allow(dead_code)]
mod theme;

use maktab_install::{
    install::{self, Error, Layout},
    versioned,
};
use maktab_kit::update::{
    closing::{self, CANCELLED, CancelGate, EXIT_CLOSE_MANUALLY},
    install_paths::{AppPaths, InstallLayout, LAUNCH_WAIT, UPDATE_FAILED},
};
use slint::ComponentHandle;
use std::{
    env,
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

slint::include_modules!();

const APP: &str = env!("MAKTAB_SETUP_APP");
const APP_AR: &str = env!("MAKTAB_SETUP_APP_AR");
/// What the app's uninstaller calls its own file in the temp folder.
#[cfg(windows)]
const WORKER_PREFIX: &str = concat!(env!("MAKTAB_SETUP_APP"), "Uninstall-");
const VERSION: &str = env!("MAKTAB_SETUP_VERSION");
#[allow(dead_code)]
const URL: &str = env!("MAKTAB_SETUP_URL");
const LAYOUT_MODE: &str = env!("MAKTAB_SETUP_LAYOUT");
/// The uninstaller offers to delete `%LOCALAPPDATA%\<App>` too.
const DELETES_DATA: &str = env!("MAKTAB_SETUP_DELETES_DATA");
const REGISTRY_KEY: &str = env!("MAKTAB_SETUP_REGISTRY_KEY");
const UNINSTALLER_NAME: &str = env!("MAKTAB_SETUP_UNINSTALLER_NAME");
const FAILURE_FLAG_MIN_VERSION: &str = env!("MAKTAB_SETUP_FAILURE_FLAG_MIN_VERSION");
#[allow(dead_code)]
const LINUX_DESKTOP_ID: &str = env!("MAKTAB_SETUP_LINUX_DESKTOP_ID");
const PAYLOAD_SUBDIR: &str = env!("MAKTAB_SETUP_PAYLOAD_SUBDIR");
/// The app folder as a .tgz; empty in the uninstaller.
#[cfg(not(maktab_payload_later))]
fn payload() -> &'static [u8] {
    // A `static`, so that the program has it only once.
    static PAYLOAD: &[u8] = include_bytes!(env!("MAKTAB_SETUP_PAYLOAD_FILE"));
    PAYLOAD
}
/// The app folder as a .tgz, put into the finished program as a resource.
#[cfg(maktab_payload_later)]
fn payload() -> &'static [u8] {
    platform::payload()
}

/// A setup that did not get its app.
const NO_APP: &str = "The app is missing from this setup. Download it again.";

/// Compile-time verification that `Setup` (whether the shared `ui/setup.slint`
/// or a custom `MAKTAB_SETUP_WINDOW` replacement) exposes every required
/// property and callback with the exact expected types. Any mismatch fails
/// compilation immediately.
#[allow(dead_code, clippy::type_complexity)]
fn verify_setup_window_contract(ui: &Setup) {
    let _: bool = ui.get_dark();
    ui.set_dark(true);
    let _: bool = ui.get_rtl();
    ui.set_rtl(false);
    let _: bool = ui.get_compact();
    ui.set_compact(false);
    let _: bool = ui.get_uninstall();
    ui.set_uninstall(false);
    let _: bool = ui.get_updating();
    ui.set_updating(false);
    let _: slint::SharedString = ui.get_app();
    ui.set_app(slint::SharedString::default());
    let _: slint::SharedString = ui.get_app_ar();
    ui.set_app_ar(slint::SharedString::default());
    let _: slint::SharedString = ui.get_version();
    ui.set_version(slint::SharedString::default());
    let _: slint::SharedString = ui.get_location();
    ui.set_location(slint::SharedString::default());
    let _: slint::SharedString = ui.get_data_folder();
    ui.set_data_folder(slint::SharedString::default());
    let _: bool = ui.get_delete_data();
    ui.set_delete_data(false);
    let _: Phase = ui.get_phase();
    ui.set_phase(Phase::Ready);
    let _: bool = ui.get_app_open();
    ui.set_app_open(false);
    let _: bool = ui.get_confirm();
    ui.set_confirm(false);
    let _: bool = ui.get_can_cancel();
    ui.set_can_cancel(true);
    let _: slint::SharedString = ui.get_progress_text();
    ui.set_progress_text(slint::SharedString::default());
    let _: f32 = ui.get_progress();
    ui.set_progress(0.0);
    let _: slint::SharedString = ui.get_detail();
    ui.set_detail(slint::SharedString::default());
    let _: slint::SharedString = ui.get_notice();
    ui.set_notice(slint::SharedString::default());
    let _: slint::SharedString = ui.get_heading();
    let _: slint::SharedString = ui.get_status();
    ui.on_go(|| {});
    ui.on_open_app(|| {});
    ui.on_quit(|| {});
    ui.on_drag(|| {});
    let _tokens = ui.global::<Tokens>();
}

const _: fn(&Setup) = verify_setup_window_contract;

fn is_versioned() -> bool {
    LAYOUT_MODE == "versioned"
}

fn app_paths() -> AppPaths {
    AppPaths::new(
        APP,
        if is_versioned() {
            InstallLayout::Versioned
        } else {
            InstallLayout::Flat
        },
    )
}

/// Parsed command-line mode and flags.
#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    quiet: bool,
    /// `--quiet --close`: close a running app cooperatively instead of failing.
    close: bool,
    /// Some(true) for Arabic, Some(false) for English.
    arabic: Option<bool>,
    /// Optional theme override (`Some(true)` Dark, `Some(false)` Light).
    dark: Option<bool>,
    /// The uninstaller's temporary copy, started by the installed one.
    worker: Option<u32>,
    /// Optional parent app process id to wait for before swapping.
    wait_pid: Option<u32>,
    /// After a quiet install succeeds, relaunch the installed app; on failure
    /// show the setup error window.
    relaunch: bool,
    /// Forward to the installed uninstaller (`--uninstall [extra...]`).
    uninstall_forward: Option<Vec<OsString>>,
    /// Supervised automatic update mode (`--update [lang theme digest]`).
    supervised_update: bool,
    /// Expected `sha256:size` digest for modern `--update`; `None` for legacy bare `--update`.
    update_digest: Option<String>,
    /// Supervised worker mode (`--apply-update`).
    apply_update: bool,
    /// Unix recovery launcher mode (`--launch`).
    launch: bool,
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Args, String> {
    let raw: Vec<OsString> = args.into_iter().collect();
    if let Some(first) = raw.first().and_then(|s| s.to_str()) {
        match first {
            "--uninstall" => {
                return Ok(Args {
                    uninstall_forward: Some(raw.into_iter().skip(1).collect()),
                    ..Args::default()
                });
            }
            "--apply-update" => {
                if raw.len() != 1 {
                    return Err("Unexpected arguments after --apply-update".into());
                }
                return Ok(Args {
                    apply_update: true,
                    ..Args::default()
                });
            }
            "--launch" => {
                if raw.len() != 1 {
                    return Err("Unexpected arguments after --launch".into());
                }
                return Ok(Args {
                    launch: true,
                    ..Args::default()
                });
            }
            "--update" => {
                let rest = &raw[1..];
                let mut parsed = Args {
                    supervised_update: true,
                    ..Args::default()
                };
                match rest {
                    [] => return Ok(parsed),
                    [lang, theme_arg, digest] if !digest.is_empty() => {
                        parsed.arabic = Some(lang == "ar");
                        parsed.dark = match theme_arg.to_str() {
                            Some("Dark") => Some(true),
                            Some("Light") => Some(false),
                            _ => None,
                        };
                        let digest_str = digest
                            .to_str()
                            .ok_or_else(|| "Installer verification failed".to_owned())?;
                        parsed.update_digest = Some(digest_str.to_owned());
                        return Ok(parsed);
                    }
                    _ => return Err("Installer verification failed".into()),
                }
            }
            _ => {}
        }
    }

    let mut parsed = Args::default();
    let mut iter = raw.into_iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--quiet" | "/quiet" | "/S") => parsed.quiet = true,
            Some("--close") => parsed.close = true,
            Some("--relaunch") => parsed.relaunch = true,
            Some("--lang=ar") => parsed.arabic = Some(true),
            Some("--lang=en") => parsed.arabic = Some(false),
            Some("--uninstall-worker") => {
                let pid = iter.next().and_then(|p| p.to_str()?.parse().ok());
                parsed.worker = Some(pid.ok_or("--uninstall-worker needs a process id")?);
            }
            Some("--wait-pid") => {
                let pid = iter.next().and_then(|p| p.to_str()?.parse().ok());
                parsed.wait_pid = Some(pid.ok_or("--wait-pid needs a process id")?);
            }
            _ => return Err(format!("Unknown option {}", arg.to_string_lossy())),
        }
    }
    Ok(parsed)
}

fn accepts_failure_flag(installed: &semver::Version) -> bool {
    if FAILURE_FLAG_MIN_VERSION.is_empty() {
        return true;
    }
    semver::Version::parse(FAILURE_FLAG_MIN_VERSION)
        .map(|min| installed >= &min)
        .unwrap_or(true)
}

fn flat_layout() -> Result<Layout, String> {
    Ok(Layout {
        base: platform::programs()?,
        app: APP.into(),
    })
}

fn target_dir() -> Result<PathBuf, String> {
    if is_versioned() {
        app_paths().destination().map_err(|e| e.to_string())
    } else {
        Ok(flat_layout()?.dir())
    }
}

fn target_exe(dir: &Path) -> PathBuf {
    if is_versioned() {
        app_paths().executable(dir)
    } else {
        dir.join(format!("{APP}.exe"))
    }
}

fn register_installed(dir: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        let exe = target_exe(dir);
        let icon = dir.join(format!("{APP}.ico"));
        let uninstaller = dir.join(UNINSTALLER_NAME);
        let install_location = if is_versioned() {
            dir.parent().unwrap_or(dir)
        } else {
            dir
        };
        let entry = platform::Entry {
            app: APP,
            arabic: APP_AR,
            version: VERSION,
            url: URL,
            registry_key: REGISTRY_KEY,
            install_location,
            dir,
            exe: &exe,
            icon: &icon,
            uninstaller: &uninstaller,
            size_kib: install::size_kib(dir),
        };
        platform::register(&entry).err()
    }
    #[cfg(target_os = "linux")]
    {
        if is_versioned() {
            platform::register_linux_desktop(&app_paths(), dir, LINUX_DESKTOP_ID).err()
        } else {
            None
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = dir;
        None
    }
}

/// Q3: Production [`install::RegistrationStore`] bridging Windows registry /
/// Start-menu registration cleanly into flat install, update, and recovery
/// uninstall.
struct LiveRegistration {
    #[cfg(windows)]
    quiet_parent: Option<u32>,
    dir: PathBuf,
    #[cfg(windows)]
    prepared: std::cell::RefCell<Option<platform::PreparedUnregister>>,
}

impl LiveRegistration {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            #[cfg(windows)]
            prepared: std::cell::RefCell::new(None),
            #[cfg(windows)]
            quiet_parent: None,
        }
    }
}

impl install::RegistrationStore for LiveRegistration {
    fn worker_digest(&self) -> Option<[u8; 32]> {
        maktab_kit::update::owned_tree::sha256_regular_file(&env::current_exe().ok()?).ok()
    }
    #[cfg(windows)]
    fn owns_install_dir(&self, dir: &Path) -> bool {
        platform::registered_at(REGISTRY_KEY, dir)
    }

    fn register_app(&self, dir: &Path, uninstaller: &Path) -> Result<(), String> {
        let _ = maktab_kit::update::fs_ops::record_hook("register_app", uninstaller);
        #[cfg(windows)]
        {
            let paths = app_paths();
            let exe = paths.executable(dir);
            let icon = dir.join(format!("{APP}.ico"));
            let entry = platform::Entry {
                app: APP,
                arabic: APP_AR,
                version: VERSION,
                url: URL,
                registry_key: REGISTRY_KEY,
                install_location: dir,
                dir,
                exe: &exe,
                icon: &icon,
                uninstaller,
                size_kib: install::size_kib(dir),
            };
            platform::register(&entry)
        }
        #[cfg(not(windows))]
        {
            let _ = dir;
            Ok(())
        }
    }

    fn switch_uninstaller(&self, uninstaller: &Path) -> Result<(), String> {
        #[cfg(windows)]
        {
            platform::switch_uninstaller(
                REGISTRY_KEY,
                uninstaller,
                self.prepared.borrow_mut().as_mut(),
            )
        }
        #[cfg(not(windows))]
        {
            let _ = maktab_kit::update::fs_ops::record_hook("switch_uninstaller", uninstaller);
            Ok(())
        }
    }

    fn prepare_unregister(&self) {
        #[cfg(windows)]
        {
            *self.prepared.borrow_mut() =
                Some(platform::prepare_unregister(APP, REGISTRY_KEY, &self.dir));
        }
    }

    fn unregister_app(&self) -> Result<Option<String>, String> {
        let _ = maktab_kit::update::fs_ops::record_hook("unregister_app", Path::new(REGISTRY_KEY));
        #[cfg(windows)]
        {
            let prepared = self.prepared.borrow_mut().take();
            let notice = platform::unregister_prepared(APP, REGISTRY_KEY, &self.dir, prepared)?;
            if let Some(parent) = self.quiet_parent {
                maktab_kit::update::uninstall::release_launcher(parent);
            }
            Ok(notice)
        }
        #[cfg(not(windows))]
        {
            let _ = &self.dir;
            Ok(None)
        }
    }
}

/// X4/X5/X6/X8/G4/Q3: Install for flat layout while holding the persistent setup
/// lock across shared `closing::close_app`, install, Windows registration, and
/// recovery-uninstaller reconciliation.
fn install_flat(
    layout: &Layout,
    allow_close: bool,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
    on_committing: impl FnOnce(),
) -> Result<Option<String>, Error> {
    let lock = layout.wait_for_setup_lock(closing::SETUP_WAIT, gate, notify)?;
    notify("Preparing application files...", true);
    let reg = LiveRegistration::new(layout.dir());
    install::install_with_registration(
        layout,
        &lock,
        payload(),
        Some(VERSION),
        allow_close,
        gate,
        &reg,
        notify,
        on_committing,
    )
}

/// X4/X5/G4/Q3: Remove flat layout app folder, shortcut, and Installed apps entry
/// while holding `lock` across shared `closing::close_app`, recovery uninstaller
/// handoff, and unregistration.
fn remove_flat_locked(
    layout: &Layout,
    lock: &install::SetupLock,
    checked: Option<install::Checked>,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
    on_committing: impl FnOnce(),
) -> Result<Option<String>, Error> {
    notify(&format!("Removing {APP}..."), true);
    let reg = LiveRegistration::new(layout.dir());
    let (kept_notice, deferred) = install::remove_with_recovery_uninstaller(
        layout,
        lock,
        checked,
        false,
        false,
        gate,
        &reg,
        notify,
        on_committing,
    )?;
    #[cfg(windows)]
    for path in deferred {
        platform::delete_self_later(&path);
    }
    #[cfg(not(windows))]
    let _ = deferred;
    Ok(kept_notice)
}

/// The quiet uninstall, under the setup lock. It never touches the user's data.
fn remove_quietly(layout: &Layout, close: bool, parent: u32) -> Result<Option<String>, Error> {
    let gate = CancelGate::new();
    let lock = layout.wait_for_setup_lock(closing::SETUP_WAIT, &gate, &mut |_, _| {})?;
    let reg = LiveRegistration::new(layout.dir());
    #[cfg(windows)]
    let reg = LiveRegistration {
        quiet_parent: Some(parent),
        ..reg
    };
    #[cfg(not(windows))]
    let _ = parent;
    let (notice, deferred) = install::remove_with_recovery_uninstaller(
        layout,
        &lock,
        None,
        close,
        true,
        &gate,
        &reg,
        &mut |_, _| {},
        || {},
    )?;
    for path in deferred {
        platform::delete_self_later(&path);
    }
    Ok(notice)
}

/// X9: Translates real runtime status/progress/error messages from `closing.rs`,
/// `versioned.rs`, and `install.rs` into Arabic when `rtl` is true.
fn localize_runtime_message(raw: &str, app: &str, app_ar: &str, rtl: bool) -> String {
    if !rtl || raw.is_empty() {
        return raw.to_owned();
    }
    // A notice can carry several notes, one per line.
    if raw.contains('\n') {
        let lines: Vec<_> = raw
            .lines()
            .map(|line| localize_runtime_message(line, app, app_ar, rtl))
            .collect();
        return lines.join("\n");
    }
    if raw == NO_APP {
        return "التطبيق غير موجود في برنامج الإعداد هذا. نزّل البرنامج من جديد.".into();
    }
    if raw == "Preparing application files..." || raw == "Preparing application files…" {
        return "جارٍ تجهيز ملفات التطبيق…".into();
    }
    if raw == "Finishing installation..." || raw == "Finishing installation…" {
        return "جارٍ إنهاء التثبيت…".into();
    }
    if raw == format!("Waiting for another {app} setup to finish...") {
        return format!("بانتظار انتهاء عملية إعداد أخرى لـ«{app_ar}»…");
    }
    if raw == closing::already_running(app) {
        return format!(
            "توجد عملية إعداد أخرى لـ«{app_ar}» قيد التشغيل. أكملها أو أغلقها ثم حاول مرة أخرى."
        );
    }
    if raw == format!("Removing {app}...") || raw == format!("Removing {app}…") {
        return format!("تجري إزالة «{app_ar}»…");
    }
    if raw == format!("Closing {app}. If an editor is open in {app}, save or cancel it.") {
        return format!(
            "جارٍ إغلاق «{app_ar}». إذا كانت هناك نافذة تحرير مفتوحة في «{app_ar}»، فاحفظ عملك أو ألغه."
        );
    }
    if raw == format!("Timed out waiting for {app} to close.") {
        return format!("انتهت مهلة انتظار إغلاق «{app_ar}».");
    }
    if raw == format!("Close {app} before installing.") {
        return format!("أغلق «{app_ar}» قبل التثبيت.");
    }
    if let Some(rest) = raw.strip_prefix("Waiting for Windows to release ")
        && let Some(path) = rest.strip_suffix(". Close any window or program using it.")
    {
        return format!("بانتظار تحرير Windows للملف {path}. أغلق أي نافذة أو برنامج يستخدمه.");
    }
    if let Some(rest) = raw.strip_prefix("Another program still uses ")
        && let Some(path) = rest.strip_suffix(". Close it or restart the computer, then try again.")
    {
        return format!(
            "ما زال برنامج آخر يستخدم {path}. أغلقه أو أعد تشغيل الحاسوب، ثم حاول مرة أخرى."
        );
    }
    if raw == "A newer version is already installed." {
        return "يوجد إصدار أحدث مثبّت بالفعل.".into();
    }
    if let Some(rest) = raw.strip_prefix("Kept: ") {
        return format!("تم الاحتفاظ بما يلي: {rest}");
    }
    if let Some(rest) = raw.strip_prefix("Unable to delete ") {
        return format!("تعذّر حذف {rest}");
    }
    if let Some(count) = raw.strip_prefix("Also not deleted: ") {
        return format!("عدد ما لم يُحذف غير ذلك: {count}");
    }
    if let Some(rest) = raw.strip_prefix("Your data was kept, because ") {
        if let Some(folder) = rest.strip_prefix("this folder may hold something else: ") {
            return format!("بقيت بياناتك لأن هذا المجلد قد يحوي أشياء أخرى: {folder}");
        }
        if let Some(folder) = rest.strip_prefix(&format!(
            "{app} was already removed. You can delete this folder yourself: "
        )) {
            return format!(
                "بقيت بياناتك لأن «{app_ar}» كان قد أُزيل من قبل. يمكنك حذف هذا المجلد بنفسك: {folder}"
            );
        }
        if let Some(folder) = rest.strip_prefix(&format!("{app} was not removed: ")) {
            return format!("بقيت بياناتك لأن «{app_ar}» لم يُزل: {folder}");
        }
    }
    if let Some(rest) = raw.strip_prefix("Kept existing desktop entry ") {
        return format!("تم الاحتفاظ بأيقونة التشغيل التي عدّلتها كما هي: {rest}");
    }
    if let Some(folder) = raw
        .strip_prefix("Unable to add the menu entry: ")
        .and_then(|rest| rest.strip_suffix(" is a link"))
    {
        return format!("تعذّرت إضافة التطبيق إلى القائمة لأن هذا المجلد رابط: {folder}");
    }
    if let Some(key) = raw.strip_prefix("Kept Installed apps entry: ") {
        return format!("تم الاحتفاظ بإدخال التطبيقات المثبتة: {key}");
    }
    if let Some(rest) = raw.strip_prefix("Kept unverified backup folder untouched: ") {
        return format!("أُبقِيَ على مجلد النسخ الاحتياطي غير المتحقَّق منه دون تعديل: {rest}");
    }
    if let Some(rest) = raw.strip_prefix("Kept ")
        && let Some((count, paths)) = rest.split_once(" unverified backup folders untouched: ")
    {
        const KEPT_BACKUPS_AR: maktab_kit::plural::ArabicForms<'static> =
            maktab_kit::plural::ArabicForms {
                zero: "أُبقِيَ على 0 مجلدات نسخ احتياطي غير متحقَّق منها دون تعديل",
                one: "أُبقِيَ على مجلد نسخ احتياطي واحد غير متحقَّق منه دون تعديل",
                two: "أُبقِيَ على مجلدَي نسخ احتياطي غير متحقَّق منهما دون تعديل",
                few: "أُبقِيَ على {n} مجلدات نسخ احتياطي غير متحقَّق منها دون تعديل",
                many: "أُبقِيَ على {n} مجلدًا من مجلدات النسخ الاحتياطي غير المتحقَّق منها دون تعديل",
                other: "أُبقِيَ على {n} مجلد نسخ احتياطي غير متحقَّق منه دون تعديل",
            };
        if let Ok(n) = count.trim().parse::<u64>() {
            return format!("{}: {paths}", KEPT_BACKUPS_AR.format(n));
        }
        return format!(
            "أُبقِيَ على {count} من مجلدات النسخ الاحتياطي غير المتحقَّق منها دون تعديل: {paths}"
        );
    }
    if let Some(rest) = raw.strip_prefix("Unable to open ")
        && let Some(err) = rest.strip_prefix(&format!("{app}: "))
    {
        return format!("تعذّر فتح «{app_ar}»: {err}");
    }
    raw.to_owned()
}

fn localize_error(err: &Error, app: &str, app_ar: &str, rtl: bool) -> String {
    match err {
        Error::FileInUse(path) => {
            let file = path.file_name().unwrap_or_default().to_string_lossy();
            if rtl {
                format!("الملف «\u{2068}{file}\u{2069}» قيد الاستخدام. أغلقه ثم حاول مرة أخرى.")
            } else {
                format!("“{file}” is in use. Close it, then try again.")
            }
        }
        Error::AppOpen => {
            if rtl {
                format!("«{app_ar}» مفتوح حاليًا. أغلقه ثم حاول مرة أخرى.")
            } else {
                format!("{app} is open. Close it, then try again.")
            }
        }
        Error::MustCloseManually => {
            if rtl {
                format!("لا يمكن إغلاق «{app_ar}» تلقائيًا. يرجى إغلاقه يدويًا ثم المحاولة مرة أخرى.")
            } else {
                format!("{app} cannot be closed automatically. Close it manually, then try again.")
            }
        }
        Error::Cancelled => {
            if rtl {
                "أُلغِيَ التثبيت.".into()
            } else {
                CANCELLED.into()
            }
        }
        Error::Downgrade {
            installed,
            incoming,
        } => {
            if rtl {
                format!(
                    "الإصدار {installed} من «{app_ar}» مثبّت بالفعل؛ لا يمكن الرجوع إلى الإصدار {incoming}."
                )
            } else {
                format!("{app} {installed} is already installed; cannot downgrade to {incoming}.")
            }
        }
        Error::Other(message) => {
            let base = localize_runtime_message(message, app, app_ar, rtl);
            format!("{base}{}", advice(message, rtl))
        }
    }
}

fn localize_done_detail(versioned: bool, rtl: bool) -> String {
    if !versioned {
        return String::new();
    }
    if rtl {
        "اكتمل التثبيت لهذا المستخدم. لم تتأثر رسائلك وإعداداتك الحالية.".into()
    } else {
        "Installed for this user. Your existing mail and settings were left untouched.".into()
    }
}

fn localize_done_notice(
    versioned: bool,
    notice: &str,
    app: &str,
    app_ar: &str,
    exe_display: &str,
    rtl: bool,
) -> String {
    let translated = localize_runtime_message(notice, app, app_ar, rtl);
    if !versioned {
        return translated;
    }
    if rtl {
        format!(
            "اكتمل التثبيت لهذا المستخدم. لم تتأثر بياناتك وإعداداتك الحالية. {translated} افتح «{app_ar}» من مجلده: {exe_display}"
        )
    } else {
        format!(
            "Installed for this user. Your existing data and settings were left untouched. {translated} Open {app} from its folder: {exe_display}"
        )
    }
}

/// X7: Whether a supervised update failure must open the setup failure window
/// instead of relying on the relaunched app's `--update-failed` banner.
///
/// Bareed 0.6.10–0.6.34 cannot accept `--update-failed`, so relaunching them
/// without showing the setup failure window would fail silently.
fn should_show_failure_window(
    update_failed: bool,
    relaunched_version: Option<&semver::Version>,
) -> bool {
    if !update_failed {
        return false;
    }
    match relaunched_version {
        Some(ver) => !accepts_failure_flag(ver),
        None => true,
    }
}

/// Plain next-steps advice for common Windows file-access errors.
fn advice(error: &str, rtl: bool) -> &'static str {
    if error.contains("(os error 5)") {
        if rtl {
            " رفض نظام Windows الوصول إلى هذا المجلد. تحقق من أذونات المجلد أو من حماية المجلدات في أمن Windows، ثم حاول مرة أخرى."
        } else {
            " Windows refused access to that folder. It may belong to another account, if setup was once run as administrator, or Controlled Folder Access may be blocking setup. Allow setup in Windows Security, or give the folder back to your account, then try again."
        }
    } else if error.contains("(os error 32)") || error.contains("(os error 33)") {
        if rtl {
            " ما يزال أحد الملفات في هذا المجلد قيد الاستخدام. أغلق التطبيق وانتظر لحظة ثم حاول مرة أخرى."
        } else {
            " A file in that folder is still in use. Close the app, wait a moment and try again."
        }
    } else {
        ""
    }
}

/// Result of relaunching the installed app after a supervised update.
struct RelaunchOutcome {
    #[allow(dead_code)]
    child: std::process::Child,
    installed_version: semver::Version,
}

/// Drop guard that ensures the installed app is relaunched after a supervised
/// update even if a thread panics or setup stops unexpectedly.
struct Relaunch {
    paths: AppPaths,
    dir: PathBuf,
    armed: bool,
}

impl Relaunch {
    fn launch(&mut self, failure: Option<&str>) -> Result<RelaunchOutcome, String> {
        self.armed = false;
        let guard = self
            .paths
            .launch_guard(&self.dir, LAUNCH_WAIT)
            .map_err(|e| e.to_string())?;
        let installed = self.paths.managed_version(&self.dir)?;
        let mut command =
            maktab_kit::update::command_without_console(self.paths.executable(&self.dir));
        if let Some(reason) = failure
            && accepts_failure_flag(&installed)
        {
            let combined;
            let reason = if let Some(kept) = guard.kept_backup() {
                combined = format!("Kept files in {}. {reason}", kept.display());
                &combined
            } else {
                reason
            };
            let _ = self.paths.write_failure(&self.dir, reason);
            command.arg(UPDATE_FAILED);
        }
        let child = command.spawn().map_err(|e| e.to_string())?;
        Ok(RelaunchOutcome {
            child,
            installed_version: installed,
        })
    }
}

impl Drop for Relaunch {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.launch(Some("Setup stopped unexpectedly."));
        }
    }
}

fn supervisor_present(mut pipe: impl Write) -> bool {
    pipe.write_all(b"finished\n")
        .and_then(|_| pipe.flush())
        .is_ok()
}

fn image_digest(file: &mut std::fs::File) -> Result<String, String> {
    use std::io::Read;
    let mut buf = [0u8; 65536];
    let mut size = 0u64;
    let mut state = [
        0x6a09_e667u32,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let mut block = [0u8; 64];
    let mut block_len = 0usize;
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let compress = |s: &mut [u32; 8], b: &[u8; 64]| {
        let mut w = [0u32; 64];
        for (i, ch) in b.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*ch);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *s;
        for (&k, &wi) in K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in s.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    };
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        size = size.wrapping_add(n as u64);
        let mut slice = &buf[..n];
        if block_len > 0 {
            let take = (64 - block_len).min(slice.len());
            block[block_len..block_len + take].copy_from_slice(&slice[..take]);
            block_len += take;
            slice = &slice[take..];
            if block_len == 64 {
                compress(&mut state, &block);
                block_len = 0;
            }
        }
        while slice.len() >= 64 {
            let chunk: &[u8; 64] = slice[..64].try_into().unwrap();
            compress(&mut state, chunk);
            slice = &slice[64..];
        }
        if !slice.is_empty() {
            block[..slice.len()].copy_from_slice(slice);
            block_len = slice.len();
        }
    }
    let total_bits = size.wrapping_mul(8);
    block[block_len] = 0x80;
    block_len += 1;
    if block_len > 56 {
        block[block_len..64].fill(0);
        compress(&mut state, &block);
        block_len = 0;
    }
    block[block_len..56].fill(0);
    block[56..64].copy_from_slice(&total_bits.to_be_bytes());
    compress(&mut state, &block);
    let mut hex = String::with_capacity(64);
    for word in state {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{word:08x}");
    }
    Ok(format!("{hex}:{size}"))
}

#[cfg(windows)]
fn restrict_dll_search() {
    unsafe {
        windows_sys::Win32::System::LibraryLoader::SetDefaultDllDirectories(
            windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
    }
}

fn with_worker_image<T>(
    exe: &Path,
    expected: Option<&str>,
    spawn: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<T, String> {
    #[cfg(windows)]
    let (_directory, mut file, pinned_buf) =
        maktab_kit::update::install_paths::open_image(exe).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    let pinned: &Path = &pinned_buf;
    #[cfg(unix)]
    let (mut file, pinned) = (std::fs::File::open(exe).map_err(|e| e.to_string())?, exe);
    if let Some(expected) = expected
        && image_digest(&mut file)? != expected
    {
        return Err("Installer verification failed".into());
    }
    spawn(pinned)
}

#[cfg(target_os = "macos")]
fn remove_private_image(exe: &Path, temp: &Path, expected: &str) {
    let Some(dir) = exe.parent() else { return };
    let app_setup = format!("{APP}Setup");
    let exe_ok = exe
        .file_name()
        .is_some_and(|n| n == app_setup.as_str() || n == "MaktabSetup" || n == "BareedSetup");
    let dir_ok = dir.file_name().is_some_and(|n| {
        let b = n.as_encoded_bytes();
        b.starts_with(format!("{APP}Setup-").as_bytes())
            || b.starts_with(b"MaktabSetup-")
            || b.starts_with(b"BareedSetup-")
    });
    if !exe_ok || !dir_ok || !maktab_kit::update::install_paths::plain(dir, true) {
        return;
    }
    let Some(parent) = dir.parent() else { return };
    if let (Ok(parent), Ok(temp)) = (parent.canonicalize(), temp.canonicalize())
        && parent == temp
    {
        use maktab_kit::update::{fs_ops, owned_tree};
        if let Ok(digest) = owned_tree::sha256_regular_file(exe)
            && let Some((hex, size)) = expected.split_once(':')
            && install::encode_hex(&digest).eq_ignore_ascii_case(hex)
            && std::fs::symlink_metadata(exe).is_ok_and(|m| Some(m.len()) == size.parse().ok())
            && fs_ops::remove_verified(exe, digest).is_ok()
        {
            let _ = fs_ops::remove_dir(dir);
        }
    }
}

/// N7: Wire prefix written by `--apply-update` worker on stdout to carry
/// kept-backup / sweep notices back to the supervisor without dropping them.
const WORKER_NOTICE_PREFIX: &str = "MAKTAB_SETUP_NOTICE:";

fn encode_worker_notice(notice: &str) -> String {
    format!("{WORKER_NOTICE_PREFIX}{}", notice.replace('\n', "\\n"))
}

fn decode_worker_notice(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        line.strip_prefix(WORKER_NOTICE_PREFIX)
            .map(|rest| rest.replace("\\n", "\n"))
    })
}

/// N8: Single typed exit-code mapper used across every entry point (`--quiet`,
/// `--quiet --relaunch`, compact `--relaunch`, supervised `--apply-update`, and
/// interactive failure windows) so `MustCloseManually` ALWAYS exits with code 7.
fn exit_code_for_error(err: &Error) -> ExitCode {
    match err {
        Error::MustCloseManually => ExitCode::from(EXIT_CLOSE_MANUALLY),
        _ => ExitCode::FAILURE,
    }
}

fn fail_with_error(err: &Error) -> ExitCode {
    eprintln!("{APP} Setup failed. {err}");
    exit_code_for_error(err)
}

fn map_versioned_error(err: versioned::VersionedError) -> Error {
    match err {
        versioned::VersionedError::Cancelled => Error::Cancelled,
        versioned::VersionedError::MustCloseManually => Error::MustCloseManually,
        versioned::VersionedError::Other(msg) => Error::Other(msg),
    }
}

fn worker_result(child: std::process::Child) -> Result<Option<String>, Error> {
    let output = child
        .wait_with_output()
        .map_err(|e| Error::Other(e.to_string()))?;
    if !output.status.success() {
        if output.status.code() == Some(i32::from(EXIT_CLOSE_MANUALLY)) {
            return Err(Error::MustCloseManually);
        }
        let message = String::from_utf8_lossy(&output.stderr);
        let prefix_a = format!("{APP} Setup failed. ");
        let prefix_b = format!("{APP} setup failed. ");
        let message = message
            .trim()
            .trim_start_matches(&prefix_a)
            .trim_start_matches(&prefix_b);
        return Err(Error::Other(if message.is_empty() {
            "Setup stopped unexpectedly.".to_owned()
        } else {
            message.to_owned()
        }));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(decode_worker_notice(&stdout))
}

/// N7/N8: Carries kept-file/sweep notices AND typed close errors out of
/// supervised `--apply-update` runs.
fn apply_supervised_update(dir: &Path) -> Result<Option<String>, Error> {
    if is_versioned() {
        versioned::run_bounded_typed(
            &app_paths(),
            dir,
            payload(),
            PAYLOAD_SUBDIR,
            VERSION,
            UNINSTALLER_NAME,
            &CancelGate::new(),
            true,
            Some(Duration::from_secs(90)),
            register_installed,
            |_, _| {},
        )
        .map_err(map_versioned_error)
    } else {
        let layout = flat_layout().map_err(Error::Other)?;
        let gate = CancelGate::new();
        install_flat(&layout, true, &gate, &mut |_, _| {}, || {})
    }
}

fn supervise(_dir: &Path, expected: Option<&str>) -> Result<Option<String>, Error> {
    #[cfg(target_os = "macos")]
    if expected.is_none() {
        return apply_supervised_update(_dir);
    }
    #[cfg(target_os = "linux")]
    let exe = PathBuf::from("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let exe = env::current_exe().map_err(|e| Error::Other(e.to_string()))?;
    let child = with_worker_image(&exe, expected, |image| {
        maktab_kit::update::command_without_console(image)
            .arg("--apply-update")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())
    })
    .map_err(Error::Other);
    #[cfg(target_os = "macos")]
    remove_private_image(&exe, &env::temp_dir(), expected.unwrap_or_default());
    worker_result(child?)
}

fn forward_uninstall(dir: &Path, extra: &[OsString]) -> ExitCode {
    #[cfg(windows)]
    {
        let primary = dir.join(UNINSTALLER_NAME);

        let uninstaller = if primary.is_file() {
            primary
        } else {
            return fail(&format!("{APP} is not installed for this user."));
        };
        match maktab_kit::update::command_without_console(uninstaller)
            .args(extra)
            .status()
        {
            Ok(status) => ExitCode::from(status.code().unwrap_or(1) as u8),
            Err(e) => fail(&e.to_string()),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (dir, extra);
        fail(&format!(
            "To remove {APP}, quit it and move {APP} from the Applications folder in your home folder to the Trash."
        ))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = (dir, extra);
        fail(&format!(
            "To remove {APP}, quit it and delete its installation folder."
        ))
    }
}

enum InitialWindow {
    Ready,
    Failed(Error),
    InstalledWithNotice(String),
}

fn main() -> ExitCode {
    // Restrict DLL search order before any library loads from the download folder.
    #[cfg(windows)]
    restrict_dll_search();
    // Step out of any managed install folder immediately so Windows can rename it.
    let _ = env::set_current_dir(env::temp_dir());

    let args = match parse(env::args_os().skip(1)) {
        Ok(args) => args,
        Err(e) => return fail(&e),
    };

    if args.launch {
        #[cfg(unix)]
        {
            let paths = app_paths();
            return match paths
                .destination()
                .map_err(|e| e.to_string())
                .and_then(|dir| paths.launch_managed(&dir))
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e),
            };
        }
        #[cfg(not(unix))]
        {
            return fail("--launch is only supported on Unix");
        }
    }

    let dir = match target_dir() {
        Ok(dir) => dir,
        Err(e) => return fail(&e),
    };

    #[cfg(windows)]
    maktab_kit::update::uninstall::sweep_workers(WORKER_PREFIX);

    if let Some(ref extra) = args.uninstall_forward {
        return forward_uninstall(&dir, extra);
    }

    // Never the uninstaller: this is a setup that did not get its app. An update
    // that is supervised goes on, so that the app starts again when it fails.
    if cfg!(maktab_payload_later) && payload().is_empty() && !args.supervised_update {
        if args.quiet || args.apply_update {
            return fail(NO_APP);
        }
        let error = Error::Other(NO_APP.into());
        return window(&args, dir, false, InitialWindow::Failed(error));
    }
    if cfg!(not(maktab_payload_later)) && payload().is_empty() {
        let layout = match flat_layout() {
            Ok(layout) => layout,
            Err(e) => return fail(&e),
        };
        return uninstaller(&args, &layout);
    }

    if args.apply_update {
        let result = apply_supervised_update(&dir);
        if !supervisor_present(std::io::stdout().lock()) {
            let err_text = result.as_ref().err().map(ToString::to_string);
            let _ = Relaunch {
                paths: app_paths(),
                dir,
                armed: true,
            }
            .launch(err_text.as_deref());
        }
        return match result {
            Ok(notice) => {
                if let Some(notice) = notice {
                    println!("{}", encode_worker_notice(&notice));
                    eprintln!("{APP} updated. {notice}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail_with_error(&e),
        };
    }

    if args.supervised_update {
        return run_supervised_update(&args, dir);
    }

    if args.quiet {
        return run_quiet(&args, dir);
    }

    window(&args, dir, false, InitialWindow::Ready)
}

fn run_supervised_update(args: &Args, dir: PathBuf) -> ExitCode {
    let mut guard = Relaunch {
        paths: app_paths(),
        dir: dir.clone(),
        armed: true,
    };
    let dark = args.dark.unwrap_or_else(platform::dark);
    let rtl = args.arabic.unwrap_or_else(platform::arabic);
    let expected = args.update_digest.clone();

    let ui = match Setup::new() {
        Ok(ui) => ui,
        Err(_) => {
            // Headless fallback: never block a supervised update if display init fails.
            let result = std::panic::catch_unwind(|| supervise(&dir, expected.as_deref()))
                .unwrap_or_else(|_| Err(Error::Other("Setup stopped unexpectedly.".into())));
            let err_text = result.as_ref().err().map(ToString::to_string);
            let _ = guard.launch(err_text.as_deref());
            return match result {
                Ok(notice) => {
                    if let Some(notice) = notice {
                        eprintln!("{APP} updated. {notice}");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail_with_error(&e),
            };
        }
    };
    ui.set_dark(dark);
    ui.set_rtl(rtl);
    ui.set_compact(true);
    ui.set_app(APP.into());
    ui.set_app_ar(APP_AR.into());
    ui.set_version(VERSION.into());
    ui.set_location(dir.display().to_string().into());
    ui.set_updating(dir.exists());
    ui.set_phase(Phase::Busy);
    ui.set_can_cancel(false);
    ui.window()
        .on_close_requested(|| slint::CloseRequestResponse::KeepWindowShown);
    platform::center_window(ui.window(), 340.0, 112.0);
    if ui.show().is_err() {
        let result = std::panic::catch_unwind(|| supervise(&dir, expected.as_deref()))
            .unwrap_or_else(|_| Err(Error::Other("Setup stopped unexpectedly.".into())));
        let err_text = result.as_ref().err().map(ToString::to_string);
        let _ = guard.launch(err_text.as_deref());
        return match result {
            Ok(notice) => {
                if let Some(notice) = notice {
                    eprintln!("{APP} updated. {notice}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail_with_error(&e),
        };
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let target = dir.clone();
    let spawned = std::thread::Builder::new().spawn(move || {
        let result = std::panic::catch_unwind(|| supervise(&target, expected.as_deref()))
            .unwrap_or_else(|_| Err(Error::Other("Setup stopped unexpectedly.".into())));
        let err_text = result.as_ref().err().map(ToString::to_string);
        let launch = guard
            .launch(err_text.as_deref())
            .map(|out| out.installed_version);
        let _ = tx.send((result, launch));
        let _ = slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        });
    });
    if let Err(e) = spawned {
        return fail(&e.to_string());
    }
    let _ = slint::run_event_loop();
    // Otherwise the progress window stays open beside the one that reports the
    // result, and setup keeps running after the user closes that one.
    let _ = ui.hide();
    let Ok((result, launch)) = rx.recv() else {
        return fail("Setup stopped unexpectedly.");
    };
    match launch {
        Ok(relaunched_ver) => match result {
            Ok(Some(notice)) => {
                // N7: Carry kept-file / sweep notices to the user on supervised updates too.
                eprintln!("{APP} updated. {notice}");
                window(args, dir, false, InitialWindow::InstalledWithNotice(notice))
            }
            Ok(None) => ExitCode::SUCCESS,
            // X7/N8: Bareed 0.6.10–0.6.34 cannot accept `--update-failed`, so
            // show the setup failure window rather than failing silently, while
            // preserving typed exit codes (`EXIT_CLOSE_MANUALLY`).
            Err(e) if should_show_failure_window(true, Some(&relaunched_ver)) => {
                window(args, dir, false, InitialWindow::Failed(e))
            }
            Err(e) => fail_with_error(&e),
        },
        Err(launch_err) => {
            let err = match result {
                Err(Error::MustCloseManually) => Error::MustCloseManually,
                Err(e) => Error::Other(format!("Setup failed. {e}")),
                Ok(_) => Error::Other(format!("Setup failed. {launch_err}")),
            };
            window(args, dir, false, InitialWindow::Failed(err))
        }
    }
}

fn run_quiet(args: &Args, dir: PathBuf) -> ExitCode {
    if let Some(pid) = args.wait_pid {
        platform::wait_for(pid, 15);
    }

    // For kit in-app self-updates (`--quiet --relaunch`), show the compact
    // "Updating <App>..." window while installing if a display is available,
    // without delaying or breaking headless quiet updates.
    if args.relaunch && !is_versioned() {
        return run_quiet_relaunch_with_compact(args, dir);
    }

    let gate = CancelGate::new();
    let result: Result<Option<String>, Error> = if is_versioned() {
        versioned::run_bounded_typed(
            &app_paths(),
            &dir,
            payload(),
            PAYLOAD_SUBDIR,
            VERSION,
            UNINSTALLER_NAME,
            &gate,
            args.close,
            None,
            register_installed,
            |_, _| {},
        )
        .map_err(map_versioned_error)
    } else {
        match flat_layout() {
            Ok(layout) => install_flat(&layout, args.close, &gate, &mut |_, _| {}, || {}),
            Err(e) => Err(Error::Other(e)),
        }
    };

    match result {
        Ok(notice) => {
            if let Some(ref notice) = notice {
                eprintln!("{APP} installed. {notice}");
            }
            if args.relaunch {
                let exe = target_exe(&dir);
                let launch_res = platform::safe_launch_working_dir(&dir).and_then(|cwd| {
                    let mut command = maktab_kit::update::command_without_console(&exe);
                    if let Some(cwd) = cwd {
                        command.current_dir(cwd);
                    }
                    platform::spawn_detached(&mut command).map_err(|e| e.to_string())
                });
                if let Err(e) = launch_res {
                    let relaunch_err = format!("Unable to open {APP}: {e}");
                    let message = match notice {
                        Some(prev) => format!("{prev}\n{relaunch_err}"),
                        None => relaunch_err,
                    };
                    return window(
                        args,
                        dir,
                        false,
                        InitialWindow::InstalledWithNotice(message),
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) if args.relaunch => {
            // N8: Show failure window on relaunch, AND preserve typed exit code
            // (`EXIT_CLOSE_MANUALLY` = 7) when returning.
            let code = exit_code_for_error(&e);
            let _ = window(args, dir, false, InitialWindow::Failed(e));
            code
        }
        Err(e) => fail_with_error(&e),
    }
}

/// An in-app update has nobody left to press "try again": the app that started
/// it is closed. While another window of the app is open, say so and go on once
/// it is gone. `stop` returns the plain error, which offers a manual retry.
fn install_when_closed<T>(
    exe: &Path,
    pause: Duration,
    stop: &dyn Fn() -> bool,
    waiting: &mut dyn FnMut(bool),
    mut install: impl FnMut() -> Result<T, Error>,
) -> Result<T, Error> {
    loop {
        // Look first, so waiting does not unpack the files again and again.
        let result = if closing::is_exe_in_use(exe) {
            Err(Error::AppOpen)
        } else {
            waiting(false);
            install()
        };
        match result {
            Err(Error::AppOpen | Error::MustCloseManually) if !stop() => {
                waiting(true);
                std::thread::sleep(pause);
            }
            result => return result,
        }
    }
}

fn close_others_message(rtl: bool) -> String {
    if rtl {
        format!("أغلق نوافذ «{APP_AR}» الأخرى، وسيُستأنف التحديث تلقائيًا.")
    } else {
        format!("Close the other {APP} windows. The update will then continue.")
    }
}

fn run_quiet_relaunch_with_compact(args: &Args, dir: PathBuf) -> ExitCode {
    let layout = match flat_layout() {
        Ok(layout) => layout,
        Err(e) => return fail(&e),
    };
    let allow_close = args.close;
    let do_install = move |stop: &dyn Fn() -> bool,
                           waiting: &mut dyn FnMut(bool)|
          -> (Result<Option<String>, Error>, Option<String>) {
        // X6: Uses the exact same unified close + install routine as `--quiet`.
        let res = install_when_closed(
            &layout.exe(),
            Duration::from_millis(500),
            stop,
            waiting,
            || {
                let gate = CancelGate::new();
                install_flat(&layout, allow_close, &gate, &mut |_, _| {}, || {})
            },
        );
        if let Ok(ref notice) = res {
            if let Some(notice) = notice {
                eprintln!("{APP} installed. {notice}");
            }
            let exe = layout.exe();
            let launch_res = platform::safe_launch_working_dir(&layout.dir()).and_then(|cwd| {
                let mut command = maktab_kit::update::command_without_console(&exe);
                if let Some(cwd) = cwd {
                    command.current_dir(cwd);
                }
                platform::spawn_detached(&mut command).map_err(|e| e.to_string())
            });
            if let Err(e) = launch_res {
                let relaunch_err = format!("Unable to open {APP}: {e}");
                let message = match notice {
                    Some(prev) => format!("{prev}\n{relaunch_err}"),
                    None => relaunch_err,
                };
                return (Ok(Some(message.clone())), Some(message));
            }
        }
        (res, None)
    };

    let finish_relaunch =
        |res: Result<Option<String>, Error>, relaunch_notice: Option<String>| match (
            res,
            relaunch_notice,
        ) {
            (Ok(_), None) => ExitCode::SUCCESS,
            (Ok(_), Some(msg)) => window(
                args,
                dir.clone(),
                false,
                InitialWindow::InstalledWithNotice(msg),
            ),
            (Err(e), _) => {
                let code = exit_code_for_error(&e);
                let _ = window(args, dir.clone(), false, InitialWindow::Failed(e));
                code
            }
        };

    // Try showing the compact "Updating <App>…" window; if headless (e.g. CI
    // without a display), run directly without delaying or failing.
    let Ok(ui) = Setup::new() else {
        let (res, relaunch_notice) = do_install(&|| true, &mut |_| {});
        return finish_relaunch(res, relaunch_notice);
    };
    ui.set_dark(args.dark.unwrap_or_else(platform::dark));
    ui.set_rtl(args.arabic.unwrap_or_else(platform::arabic));
    ui.set_compact(true);
    ui.set_app(APP.into());
    ui.set_app_ar(APP_AR.into());
    ui.set_version(VERSION.into());
    ui.set_location(dir.display().to_string().into());
    ui.set_updating(true);
    ui.set_phase(Phase::Busy);
    ui.set_can_cancel(false);
    // Closing the window gives up only while it waits for the app to close.
    let stop = Arc::new(AtomicBool::new(false));
    let is_waiting = Arc::new(AtomicBool::new(false));
    ui.window().on_close_requested({
        let (stop, is_waiting) = (stop.clone(), is_waiting.clone());
        move || {
            stop.store(is_waiting.load(Ordering::Acquire), Ordering::Release);
            slint::CloseRequestResponse::KeepWindowShown
        }
    });
    platform::center_window(ui.window(), 340.0, 112.0);
    if ui.show().is_err() {
        let (res, relaunch_notice) = do_install(&|| true, &mut |_| {});
        return finish_relaunch(res, relaunch_notice);
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let outcome = do_install(&|| stop.load(Ordering::Acquire), &mut |now| {
            if is_waiting.swap(now, Ordering::AcqRel) != now {
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_progress_text(if now {
                        close_others_message(ui.get_rtl()).into()
                    } else {
                        Default::default()
                    });
                });
            }
        });
        let _ = tx.send(outcome);
        let _ = slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        });
    });
    let _ = slint::run_event_loop();
    let _ = ui.hide();
    let Ok((res, relaunch_notice)) = rx.recv() else {
        return fail("Setup stopped unexpectedly.");
    };
    finish_relaunch(res, relaunch_notice)
}

/// N3: Flat uninstaller entry point.
/// Both interactive AND quiet uninstall always run from a temporary worker copy
/// outside `layout.dir()`. For `--quiet`, the parent waits synchronously on the
/// worker so the caller receives the real exit code and stderr; inside the
/// worker, locks are acquired, the running app is closed, `CancelGate` is
/// committed FIRST, and ONLY THEN is `layout.uninstaller()` parked to a
/// recoverable backup until removal succeeds.
fn uninstaller(args: &Args, layout: &Layout) -> ExitCode {
    let Some(parent) = args.worker else {
        let mut copy = platform::worker_copy(APP);
        if std::fs::symlink_metadata(&copy).is_ok() {
            copy = maktab_kit::update::owned_tree::collision_free_path(&copy);
        }
        let prepared = env::current_exe()
            .map_err(|e| e.to_string())
            .and_then(|me| maktab_kit::update::fs_ops::copy(&me, &copy).map_err(|e| e.to_string()))
            .and_then(|_| {
                let cwd = platform::safe_launch_working_dir(&layout.dir())?;
                let mut command = maktab_kit::update::command_without_console(&copy);
                command
                    .arg("--uninstall-worker")
                    .arg(std::process::id().to_string());
                if args.quiet {
                    command.arg("--quiet");
                }
                if args.close {
                    command.arg("--close");
                }
                match args.arabic {
                    Some(true) => command.arg("--lang=ar"),
                    Some(false) => command.arg("--lang=en"),
                    None => &mut command,
                };
                if let Some(cwd) = cwd {
                    command.current_dir(cwd);
                }
                Ok(command)
            });
        let mut command = match prepared {
            Ok(cmd) => cmd,
            Err(e) => return fail(&format!("Unable to start the uninstaller: {e}")),
        };
        if args.quiet {
            #[cfg(windows)]
            let result = maktab_kit::update::uninstall::wait_for_uninstall(&mut command);
            #[cfg(not(windows))]
            let result = command.status().map(|status| status.code().unwrap_or(1));
            return match result {
                // Windows crash statuses are full DWORDs, not eight-bit codes.
                #[cfg(windows)]
                Ok(code) => std::process::exit(code),
                #[cfg(not(windows))]
                Ok(code) => ExitCode::from(code as u8),
                Err(e) => fail(&format!("Unable to start the uninstaller: {e}")),
            };
        }
        return match platform::spawn_detached(&mut command) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&format!("Unable to start the uninstaller: {e}")),
        };
    };
    let code = if args.quiet {
        match remove_quietly(layout, args.close, parent) {
            Ok(notice) => {
                if let Some(notice) = notice {
                    eprintln!("{APP} removed. {notice}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail_with_error(&e),
        }
    } else {
        platform::wait_for(parent, 15);
        window(args, layout.dir(), true, InitialWindow::Ready)
    };
    #[cfg(windows)]
    maktab_kit::update::uninstall::leave(WORKER_PREFIX, None, None);
    #[cfg(not(windows))]
    if let Ok(me) = env::current_exe() {
        platform::delete_self_later(&me);
    }
    code
}

fn fail(message: &str) -> ExitCode {
    eprintln!("{APP} Setup failed. {message}");
    ExitCode::FAILURE
}

/// X5: All three flows (flat install, versioned install, and removal) now use
/// the atomic `CancelGate` (`Preparing -> Cancelled | Committing`) so Cancel
/// starts enabled while preparing/unpacking/scanning and turns off atomically
/// right before `begin_commit()`.
fn initial_can_cancel_on_go(_uninstall: bool, _versioned: bool) -> bool {
    true
}

#[derive(Default)]
struct RawUiMessages {
    progress_raw: String,
    done_notice_raw: Option<String>,
    error_raw: Option<Error>,
    open_error_raw: Option<String>,
}

fn apply_localized_messages(ui: &Setup, raw: &RawUiMessages, target_dir: &Path) {
    let rtl = ui.get_rtl();
    if !raw.progress_raw.is_empty() {
        ui.set_progress_text(localize_runtime_message(&raw.progress_raw, APP, APP_AR, rtl).into());
    }
    if let Some(ref open_err) = raw.open_error_raw {
        ui.set_notice(localize_runtime_message(open_err, APP, APP_AR, rtl).into());
    } else if let Some(ref notice) = raw.done_notice_raw {
        let exe_display = target_exe(target_dir).display().to_string();
        ui.set_notice(
            localize_done_notice(is_versioned(), notice, APP, APP_AR, &exe_display, rtl).into(),
        );
    } else if ui.get_phase() == Phase::Done && is_versioned() {
        ui.set_detail(localize_done_detail(true, rtl).into());
    }
    if let Some(ref err) = raw.error_raw {
        match err {
            Error::AppOpen => ui.set_app_open(true),
            other => ui.set_detail(localize_error(other, APP, APP_AR, rtl).into()),
        }
    }
}

fn window(args: &Args, dir: PathBuf, uninstall: bool, initial: InitialWindow) -> ExitCode {
    let ui = match Setup::new() {
        Ok(ui) => ui,
        Err(e) => return fail(&e.to_string()),
    };
    let dark = args.dark.unwrap_or_else(platform::dark);
    let rtl = args.arabic.unwrap_or_else(platform::arabic);
    ui.set_dark(dark);
    ui.set_rtl(rtl);
    ui.set_compact(false);
    ui.set_uninstall(uninstall);
    let installed = if is_versioned() {
        dir.exists()
    } else {
        target_exe(&dir).is_file()
    };
    ui.set_updating(installed);
    ui.set_app(APP.into());
    ui.set_app_ar(APP_AR.into());
    ui.set_version(VERSION.into());
    ui.set_location(dir.display().to_string().into());
    ui.set_can_cancel(true);
    let data_folder = (uninstall.then(flat_layout))
        .and_then(Result::ok)
        .and_then(|layout| data::offered(&layout));
    if let Some(folder) = &data_folder {
        ui.set_data_folder(folder.display().to_string().into());
    }

    let raw_msgs = Arc::new(Mutex::new(RawUiMessages::default()));

    match initial {
        InitialWindow::Ready => {}
        InitialWindow::InstalledWithNotice(notice) => {
            if let Ok(mut guard) = raw_msgs.lock() {
                guard.done_notice_raw = Some(notice.clone());
            }
            let exe_display = target_exe(&dir).display().to_string();
            ui.set_notice(
                localize_done_notice(is_versioned(), &notice, APP, APP_AR, &exe_display, rtl)
                    .into(),
            );
            ui.set_phase(Phase::Done);
        }
        InitialWindow::Failed(Error::AppOpen) => {
            if let Ok(mut guard) = raw_msgs.lock() {
                guard.error_raw = Some(Error::AppOpen);
            }
            ui.set_app_open(true);
            ui.set_phase(Phase::Failed);
        }
        InitialWindow::Failed(err) => {
            ui.set_detail(localize_error(&err, APP, APP_AR, rtl).into());
            if let Ok(mut guard) = raw_msgs.lock() {
                guard.error_raw = Some(err);
            }
            ui.set_phase(Phase::Failed);
        }
    }

    let gate = Arc::new(CancelGate::new());
    let paths = app_paths();

    let weak = ui.as_weak();
    let reloc_msgs = raw_msgs.clone();
    let reloc_dir = dir.clone();
    ui.on_relocalize(move || {
        if let Some(ui) = weak.upgrade()
            && let Ok(guard) = reloc_msgs.lock()
        {
            apply_localized_messages(&ui, &guard, &reloc_dir);
        }
    });

    let weak = ui.as_weak();
    ui.on_drag(move || {
        if let Some(ui) = weak.upgrade() {
            platform::drag_window(ui.window());
        }
    });

    let weak = ui.as_weak();
    let target_dir = dir.clone();
    let gate_go = gate.clone();
    let paths_go = paths.clone();
    let msgs_go = raw_msgs.clone();
    ui.on_go(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_phase() == Phase::Busy {
            return;
        }
        if !uninstall
            && is_versioned()
            && ui.get_phase() != Phase::Done
            && !ui.get_confirm()
            && paths_go.is_running(&target_dir)
        {
            ui.set_phase(Phase::Ready);
            ui.set_confirm(true);
            let msg = if ui.get_rtl() {
                format!("{APP_AR} مفتوح. سيغلقه الإعداد لإكمال التحديث؛ احفظ عملك أولاً.")
            } else {
                format!("{APP} is open. Setup will close it to finish, so save your work in {APP} first.")
            };
            ui.set_detail(msg.into());
            return;
        }
        gate_go.reset();
        if let Ok(mut guard) = msgs_go.lock() {
            *guard = RawUiMessages::default();
        }
        ui.set_phase(Phase::Busy);
        ui.set_can_cancel(initial_can_cancel_on_go(uninstall, is_versioned()));
        ui.set_app_open(false);
        ui.set_detail("".into());
        ui.set_notice("".into());
        ui.set_progress(-1.0);
        let weak = weak.clone();
        let ticked = data_folder.clone().filter(|_| ui.get_delete_data());
        let target = target_dir.clone();
        let gate_worker = gate_go.clone();
        let paths_worker = paths_go.clone();
        let msgs_worker = msgs_go.clone();
        std::thread::spawn(move || {
            let mut prev = (String::new(), true);
            let weak_prog = weak.clone();
            let msgs_prog = msgs_worker.clone();
            let mut push_progress = move |msg: &str, can_cancel: bool| {
                if prev.0 == msg && prev.1 == can_cancel {
                    return;
                }
                prev = (msg.to_owned(), can_cancel);
                if let Ok(mut guard) = msgs_prog.lock() {
                    guard.progress_raw = prev.0.clone();
                }
                let raw_text = prev.0.clone();
                let _ = weak_prog.upgrade_in_event_loop(move |ui| {
                    let rtl = ui.get_rtl();
                    ui.set_progress_text(
                        localize_runtime_message(&raw_text, APP, APP_AR, rtl).into(),
                    );
                    ui.set_can_cancel(can_cancel);
                });
            };
            let result: Result<Option<String>, Error> = if uninstall {
                match flat_layout() {
                    Ok(layout) => data::uninstall(
                        &layout,
                        ticked.as_deref(),
                        &data::Places::now(),
                        &gate_worker,
                        &mut push_progress,
                    ),
                    Err(e) => Err(Error::Other(e)),
                }
            } else if is_versioned() {
                versioned::run_bounded_typed(
                    &paths_worker,
                    &target,
                    payload(),
                    PAYLOAD_SUBDIR,
                    VERSION,
                    UNINSTALLER_NAME,
                    &gate_worker,
                    true,
                    None,
                    register_installed,
                    &mut push_progress,
                )
                .map_err(map_versioned_error)
            } else {
                match flat_layout() {
                    Ok(layout) => install_flat(&layout, false, &gate_worker, &mut push_progress, || {}),
                    Err(e) => Err(Error::Other(e)),
                }
            };
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_can_cancel(true);
                ui.set_progress(1.0);
                let rtl = ui.get_rtl();
                match result {
                    Ok(notice) => {
                        ui.set_confirm(false);
                        if let Some(notice) = notice {
                            if let Ok(mut guard) = msgs_worker.lock() {
                                guard.done_notice_raw = Some(notice.clone());
                            }
                            let exe_display = target_exe(&target).display().to_string();
                            ui.set_notice(
                                localize_done_notice(
                                    is_versioned(),
                                    &notice,
                                    APP,
                                    APP_AR,
                                    &exe_display,
                                    rtl,
                                )
                                .into(),
                            );
                        } else if is_versioned() {
                            ui.set_detail(localize_done_detail(true, rtl).into());
                        }
                        ui.set_phase(Phase::Done);
                    }
                    Err(Error::Cancelled) => {
                        let _ = slint::quit_event_loop();
                    }
                    Err(Error::AppOpen) => {
                        ui.set_confirm(false);
                        // The box is out of sight now, so it is not left ticked.
                        ui.set_delete_data(false);
                        if let Ok(mut guard) = msgs_worker.lock() {
                            guard.error_raw = Some(Error::AppOpen);
                        }
                        ui.set_app_open(true);
                        ui.set_phase(Phase::Failed);
                    }
                    Err(err) => {
                        ui.set_confirm(false);
                        ui.set_delete_data(false);
                        ui.set_detail(localize_error(&err, APP, APP_AR, rtl).into());
                        if let Ok(mut guard) = msgs_worker.lock() {
                            guard.error_raw = Some(err);
                        }
                        ui.set_phase(Phase::Failed);
                    }
                }
            });
        });
    });

    let weak = ui.as_weak();
    let exe = target_exe(&dir);
    let open_dir = dir.clone();
    let msgs_open = raw_msgs.clone();
    ui.on_open_app(move || {
        let launch_res = platform::safe_launch_working_dir(&open_dir).and_then(|cwd| {
            let mut command = maktab_kit::update::command_without_console(&exe);
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
            command.spawn().map(|_| ()).map_err(|e| e.to_string())
        });
        match launch_res {
            Ok(()) => {
                let _ = slint::quit_event_loop();
            }
            Err(e) => {
                if let Some(ui) = weak.upgrade() {
                    let raw = format!("Unable to open {APP}: {e}");
                    if let Ok(mut guard) = msgs_open.lock() {
                        guard.open_error_raw = Some(raw.clone());
                    }
                    ui.set_notice(localize_runtime_message(&raw, APP, APP_AR, ui.get_rtl()).into());
                    ui.set_phase(Phase::Done);
                }
            }
        }
    });

    let weak = ui.as_weak();
    let gate_quit = gate.clone();
    ui.on_quit(move || {
        if let Some(ui) = weak.upgrade() {
            if ui.get_phase() != Phase::Busy {
                let _ = slint::quit_event_loop();
            } else if ui.get_can_cancel() && gate_quit.request_cancel() {
                ui.set_can_cancel(false);
            }
        }
    });

    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        if let Some(ui) = weak.upgrade()
            && ui.get_phase() == Phase::Busy
        {
            ui.invoke_quit();
            return slint::CloseRequestResponse::KeepWindowShown;
        }
        slint::CloseRequestResponse::HideWindow
    });

    let (w, h) = if is_versioned() {
        (540.0, 380.0)
    } else {
        (520.0, 380.0)
    };
    platform::center_window(ui.window(), w, h);
    if let Err(e) = ui.run() {
        if let Ok(guard) = raw_msgs.lock()
            && let Some(ref err) = guard.error_raw
        {
            return fail_with_error(err);
        }
        return fail(&e.to_string());
    }
    if ui.get_phase() == Phase::Failed {
        if let Ok(guard) = raw_msgs.lock()
            && let Some(ref err) = guard.error_raw
        {
            return exit_code_for_error(err);
        }
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Args, String> {
        parse(list.iter().map(OsString::from))
    }

    #[test]
    fn parses_the_command_line() {
        assert_eq!(args(&[]).unwrap(), Args::default());
        assert_eq!(
            args(&["--quiet", "--lang=ar"]).unwrap(),
            Args {
                quiet: true,
                arabic: Some(true),
                ..Args::default()
            }
        );
        assert_eq!(
            args(&["--quiet", "--close"]).unwrap(),
            Args {
                quiet: true,
                close: true,
                ..Args::default()
            }
        );
        assert_eq!(
            args(&["--quiet", "--lang=en", "--wait-pid", "1234", "--relaunch"]).unwrap(),
            Args {
                quiet: true,
                arabic: Some(false),
                wait_pid: Some(1234),
                relaunch: true,
                ..Args::default()
            }
        );
        assert_eq!(
            args(&["--uninstall-worker", "42", "--lang=en"]).unwrap(),
            Args {
                arabic: Some(false),
                worker: Some(42),
                ..Args::default()
            }
        );
        // Bareed supervised update CLI compatibility: bare --update (legacy)
        // and modern `--update <lang> <theme> <sha256:size>`, rejecting partial args.
        assert_eq!(
            args(&["--update"]).unwrap(),
            Args {
                supervised_update: true,
                ..Args::default()
            }
        );
        assert_eq!(
            args(&["--update", "ar", "Dark", "abc:123"]).unwrap(),
            Args {
                supervised_update: true,
                arabic: Some(true),
                dark: Some(true),
                update_digest: Some("abc:123".into()),
                ..Args::default()
            }
        );
        assert!(args(&["--update", "en", "Dark"]).is_err());
        assert!(args(&["--update", "en", "Dark", ""]).is_err());
        assert_eq!(
            args(&["--apply-update"]).unwrap(),
            Args {
                apply_update: true,
                ..Args::default()
            }
        );
        assert_eq!(
            args(&["--uninstall", "--quiet"]).unwrap(),
            Args {
                uninstall_forward: Some(vec![OsString::from("--quiet")]),
                ..Args::default()
            }
        );
        assert_eq!(
            args(&["--launch"]).unwrap(),
            Args {
                launch: true,
                ..Args::default()
            }
        );
        assert!(args(&["--uninstall-worker"]).is_err());
        assert!(args(&["--uninstall-worker", "x"]).is_err());
        assert!(args(&["--wait-pid"]).is_err());
        assert!(args(&["--wait-pid", "abc"]).is_err());
        assert!(args(&["--bogus"]).is_err());
    }

    #[test]
    fn detached_worker_detects_lost_supervisor() {
        struct Disconnected;
        impl Write for Disconnected {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(!supervisor_present(Disconnected));
        assert!(supervisor_present(Vec::new()));
    }

    struct TestHeadlessPlatform;
    thread_local! {
        static TEST_WINDOW: std::cell::RefCell<
            Option<std::rc::Rc<slint::platform::software_renderer::MinimalSoftwareWindow>>,
        > = const { std::cell::RefCell::new(None) };
    }
    impl slint::platform::Platform for TestHeadlessPlatform {
        fn create_window_adapter(
            &self,
        ) -> Result<std::rc::Rc<dyn slint::platform::WindowAdapter>, slint::platform::PlatformError>
        {
            use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
            let win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
            TEST_WINDOW.with(|slot| *slot.borrow_mut() = Some(win.clone()));
            Ok(win)
        }
    }

    fn new_test_ui(
        w: u32,
        h: u32,
    ) -> (
        Setup,
        std::rc::Rc<slint::platform::software_renderer::MinimalSoftwareWindow>,
    ) {
        // Slint 1.19's `set_platform` initializes a thread-local platform slot;
        // call it once per test thread so parallel tests never fall back to winit.
        let _ = slint::platform::set_platform(Box::new(TestHeadlessPlatform));
        let ui = Setup::new().unwrap();
        let win = TEST_WINDOW.with(|slot| slot.borrow().clone()).unwrap();
        win.set_size(slint::PhysicalSize::new(w, h));
        ui.show().unwrap();
        (ui, win)
    }

    fn render_frame(
        win: &slint::platform::software_renderer::MinimalSoftwareWindow,
        w: u32,
        h: u32,
        scale: f32,
    ) -> Vec<slint::Rgb8Pixel> {
        win.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        win.set_size(slint::PhysicalSize::new(w, h));
        slint::platform::update_timers_and_animations();
        let mut pixels = vec![slint::Rgb8Pixel::default(); (w * h) as usize];
        win.request_redraw();
        win.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, w as usize);
        });
        pixels
    }

    #[test]
    fn cancel_starts_enabled_for_preparing_phase_across_all_flows() {
        assert!(initial_can_cancel_on_go(false, false));
        assert!(initial_can_cancel_on_go(true, false));
        assert!(initial_can_cancel_on_go(true, true));
        assert!(initial_can_cancel_on_go(false, true));
    }

    #[test]
    fn x7_failed_update_shows_failure_window_below_0_6_35_and_delegates_at_or_above() {
        if FAILURE_FLAG_MIN_VERSION == "0.6.35" {
            // Bareed 0.6.10–0.6.34 cannot accept `--update-failed`: must show setup failure window.
            assert!(should_show_failure_window(
                true,
                Some(&semver::Version::new(0, 6, 10))
            ));
            assert!(should_show_failure_window(
                true,
                Some(&semver::Version::new(0, 6, 34))
            ));
            // Bareed 0.6.35+ handles `--update-failed` itself: no duplicate setup window.
            assert!(!should_show_failure_window(
                true,
                Some(&semver::Version::new(0, 6, 35))
            ));
            assert!(!should_show_failure_window(
                true,
                Some(&semver::Version::new(0, 6, 57))
            ));
            // Launch failure (no relaunched version) always shows failure window.
            assert!(should_show_failure_window(true, None));
            // Successful update never shows failure window.
            assert!(!should_show_failure_window(
                false,
                Some(&semver::Version::new(0, 6, 10))
            ));
        }
    }

    #[test]
    fn an_update_waits_until_the_app_is_closed() {
        let temp = tempfile::tempdir().unwrap();
        let exe = temp.path().join("App.exe");
        let shown = std::cell::RefCell::new(Vec::new());
        let mut tries = 0;
        let result = install_when_closed(
            &exe,
            Duration::ZERO,
            &|| false,
            &mut |now| shown.borrow_mut().push(now),
            || {
                tries += 1;
                match tries {
                    1 => Err(Error::AppOpen),
                    2 => Err(Error::MustCloseManually),
                    _ => Ok("installed"),
                }
            },
        );
        assert_eq!(result.unwrap(), "installed");
        assert_eq!(*shown.borrow(), [false, true, false, true, false]);

        // Giving up, or having no window to say so, returns the plain error.
        let result = install_when_closed(&exe, Duration::ZERO, &|| true, &mut |_| {}, || {
            Err::<(), _>(Error::AppOpen)
        });
        assert!(matches!(result, Err(Error::AppOpen)));
        // Other errors are not waited for.
        let result = install_when_closed(&exe, Duration::ZERO, &|| false, &mut |_| {}, || {
            Err::<(), _>(Error::Other("disk".into()))
        });
        assert!(matches!(result, Err(Error::Other(_))));
    }

    #[cfg(windows)]
    #[test]
    fn an_open_program_is_noticed_before_unpacking() {
        // This test program is running, like a second window of the app.
        let exe = env::current_exe().unwrap();
        let result = install_when_closed(&exe, Duration::ZERO, &|| true, &mut |_| {}, || {
            unreachable!("must not unpack while the app is open") as Result<(), Error>
        });
        assert!(matches!(result, Err(Error::AppOpen)));
    }

    #[test]
    fn x9_arabic_translates_all_real_runtime_and_done_messages() {
        let samples = [
            "Preparing application files...",
            "Finishing installation...",
            "Removing Demo...",
            "Closing Demo. If an editor is open in Demo, save or cancel it.",
            "Timed out waiting for Demo to close.",
            "Close Demo before installing.",
            "Waiting for another Demo setup to finish...",
            &closing::already_running("Demo"),
            r"Another program still uses C:\Programs\Demo. Close it or restart the computer, then try again.",
            r"Waiting for Windows to release C:\Users\Amir\AppData\Local\Programs\Demo\Demo.exe. Close any window or program using it.",
            "A newer version is already installed.",
            r"Kept unverified backup folder untouched: C:\tmp\.Demo-old-1.",
            "Unable to open Demo: access denied",
        ];
        for raw in samples {
            let ar = localize_runtime_message(raw, "Demo", "تجربة", true);
            assert_ne!(ar, raw, "X9: Arabic failed to translate '{raw}'");
            assert!(
                ar.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c)),
                "X9: translated message must contain Arabic text: '{ar}'"
            );
            assert_eq!(localize_runtime_message(raw, "Demo", "تجربة", false), raw);
        }

        let done_ar = localize_done_detail(true, true);
        assert!(done_ar.contains("اكتمل التثبيت"));
        let notice_ar = localize_done_notice(
            true,
            "Kept unverified backup folder untouched: C:\\b.",
            "Bareed",
            "بريد",
            r"C:\Programs\Bareed\current\Bareed.exe",
            true,
        );
        assert!(notice_ar.contains("اكتمل التثبيت"));
        assert!(notice_ar.contains("«بريد»"));

        let downgrade_ar = localize_error(
            &Error::Downgrade {
                installed: "0.2.0".into(),
                incoming: "0.1.9".into(),
            },
            "Nosos",
            "نصوص",
            true,
        );
        assert!(downgrade_ar.contains("«نصوص»") && downgrade_ar.contains("0.2.0"));

        let manual_ar = localize_error(&Error::MustCloseManually, "Nosos", "نصوص", true);
        assert!(manual_ar.contains("«نصوص»") && manual_ar.contains("يدويًا"));
    }

    #[cfg(windows)]
    #[test]
    fn x6_close_running_flat_returns_must_close_manually_for_non_cooperating_running_exe() {
        use std::os::windows::fs::OpenOptionsExt;
        assert_eq!(EXIT_CLOSE_MANUALLY, 7);
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout {
            base: temp.path().join("Programs"),
            app: "Nosos".into(),
        };
        std::fs::create_dir_all(layout.dir()).unwrap();
        std::fs::write(layout.exe(), b"v092-exe").unwrap();
        // Simulate a running v0.9.2 flat app: holds exclusive lock on Nosos.exe
        // (so write-open fails with ERROR_SHARING_VIOLATION) without holding
        // the cooperative `.nosos-install.lock`.
        let _running_handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(layout.exe())
            .unwrap();
        let gate = CancelGate::new();
        let err_close = install::close_flat_app(&layout, true, &gate, &mut |_, _| {}).unwrap_err();
        assert!(
            matches!(err_close, Error::MustCloseManually),
            "X6/G4: --close on running non-cooperating v0.9.2 app must return MustCloseManually, got: {err_close}"
        );
        let err_no_close =
            install::close_flat_app(&layout, false, &gate, &mut |_, _| {}).unwrap_err();
        assert!(matches!(err_no_close, Error::AppOpen), "{err_no_close}");
    }

    #[test]
    fn legacy_desktop_relaunch_uses_no_unknown_flags() {
        if FAILURE_FLAG_MIN_VERSION == "0.6.35" {
            assert!(!accepts_failure_flag(&semver::Version::new(0, 6, 33)));
            assert!(!accepts_failure_flag(&semver::Version::new(0, 6, 34)));
            assert!(accepts_failure_flag(&semver::Version::new(0, 6, 35)));
            assert!(accepts_failure_flag(&semver::Version::new(0, 6, 57)));
        }
    }

    #[test]
    fn the_window_builds_in_both_languages_and_compact_mode() {
        let (ui, _win) = new_test_ui(520, 380);
        verify_setup_window_contract(&ui);
        ui.set_app("Demo".into());
        ui.set_app_ar("تجربة".into());
        ui.set_rtl(true);
        if !is_versioned() {
            assert_eq!(ui.get_heading(), "تثبيت تجربة");
            ui.set_rtl(false);
            ui.set_updating(true);
            assert_eq!(ui.get_heading(), "Update Demo");
            ui.set_uninstall(true);
            ui.set_phase(Phase::Done);
            assert_eq!(ui.get_heading(), "Demo was removed");
            ui.set_phase(Phase::Failed);
            ui.set_app_open(true);
            assert_eq!(ui.get_status(), "Demo is open. Close it, then try again.");
        }
        ui.set_compact(true);
        assert!(ui.get_compact());
    }

    #[test]
    fn version_pill_uses_app_version_not_kit_version() {
        let (ui, _win) = new_test_ui(520, 380);
        ui.set_version(VERSION.into());
        assert_eq!(ui.get_version().as_str(), VERSION);
        if let Some(expected) = option_env!("MAKTAB_SETUP_EXPECT_VERSION") {
            assert_eq!(VERSION, expected);
        }
        #[cfg(maktab_default_setup_window)]
        {
            assert_eq!(ui.get_layout_version_text().as_str(), format!("v{VERSION}"));
            // Distinct app version overrides kit's CARGO_PKG_VERSION in the pill.
            ui.set_version("0.1.8".into());
            assert_eq!(ui.get_layout_version_text().as_str(), "v0.1.8");
            assert_ne!(
                ui.get_layout_version_text().as_str(),
                format!("v{}", env!("CARGO_PKG_VERSION"))
            );
        }
    }

    #[cfg(maktab_default_setup_window)]
    #[test]
    fn poster_and_actions_clear_the_text_in_both_directions() {
        let (ui, win) = new_test_ui(520, 380);
        ui.set_app(APP.into());
        ui.set_app_ar(APP_AR.into());
        ui.set_version(VERSION.into());
        for rtl in [false, true] {
            ui.set_rtl(rtl);
            for scale in [1.0, 1.25, 1.5, 2.0] {
                for phase in [Phase::Ready, Phase::Busy, Phase::Done, Phase::Failed] {
                    ui.set_phase(phase);
                    ui.set_app_open(phase == Phase::Failed);
                    let _ =
                        render_frame(&win, (520.0 * scale) as u32, (380.0 * scale) as u32, scale);
                    let text = ui.get_layout_text_x();
                    let art = ui.get_layout_artwork_x();
                    let close = ui.get_layout_controls_x();
                    assert_eq!(ui.get_layout_artwork_width(), 206.0);
                    if rtl {
                        assert_eq!(art, 0.0);
                        assert_eq!(close, 8.0);
                        assert!(art + ui.get_layout_artwork_width() + 24.0 <= text);
                    } else {
                        assert_eq!(art + ui.get_layout_artwork_width(), 520.0);
                        assert_eq!(close + ui.get_layout_controls_width(), 512.0);
                        assert!(text + ui.get_layout_text_width() + 24.0 <= art);
                    }
                    let bottom = ui.get_layout_text_y() + ui.get_layout_text_height();
                    assert!(
                        bottom <= ui.get_layout_action_y(),
                        "{phase:?} at {scale}x: text ends at {bottom}"
                    );
                }
            }
        }
    }

    /// U7 + X10 + W12: Read the REAL configured heading and tagline foreground
    /// colors directly from the Slint component (`layout-heading-color`,
    /// `layout-tagline-color`) and verify actual rendered header background
    /// pixels across the ENTIRE text bounding box achieve WCAG AA (>= 4.5:1)
    /// in light & dark, English & Arabic. Also prove that a foreground color
    /// equal to the rendered header fails the contrast check.
    #[cfg(maktab_default_setup_window)]
    #[test]
    fn rendered_header_contrast_meets_wcag_aa_in_en_and_ar() {
        fn check_box_contrast(
            pixels: &[slint::Rgb8Pixel],
            width: usize,
            x0: usize,
            x1: usize,
            y0: usize,
            y1: usize,
            fg: theme::Rgb,
        ) -> Result<(), (usize, usize, f64, theme::Rgb)> {
            for y in y0..y1 {
                for x in x0..x1 {
                    let px = pixels[y * width + x];
                    let bg = theme::Rgb::new(px.r, px.g, px.b);
                    let ratio = fg.contrast_ratio(bg);
                    if ratio < theme::WCAG_AA_TEXT {
                        return Err((x, y, ratio, bg));
                    }
                }
            }
            Ok(())
        }

        let (ui, win) = new_test_ui(520, 380);
        ui.set_compact(false);
        ui.set_app(APP.into());
        ui.set_app_ar(APP_AR.into());
        ui.set_version(VERSION.into());
        ui.set_hide_header_text(true);

        for dark in [false, true] {
            for rtl in [false, true] {
                ui.set_dark(dark);
                ui.set_rtl(rtl);
                let pixels = render_frame(&win, 520, 380, 1.0);
                // W12: Read real configured foreground colors directly from the Slint component.
                let heading_c = ui.get_layout_heading_color();
                let tagline_c = ui.get_layout_tagline_color();
                let heading_fg =
                    theme::Rgb::new(heading_c.red(), heading_c.green(), heading_c.blue());
                let tagline_fg =
                    theme::Rgb::new(tagline_c.red(), tagline_c.green(), tagline_c.blue());

                let x0 = (ui.get_layout_text_x().round() as usize).min(519);
                let x1 = ((ui.get_layout_text_x() + ui.get_layout_text_width()).round() as usize)
                    .min(520);
                let y0 = (ui.get_layout_text_y().round() as usize).min(379);
                let y1 = ((ui.get_layout_text_y() + ui.get_layout_text_height()).round() as usize)
                    .min(380);
                assert!(x1 > x0 && y1 > y0, "header text area must be non-empty");

                if let Err((x, y, ratio, bg)) =
                    check_box_contrast(&pixels, 520, x0, x1, y0, y1, heading_fg)
                {
                    panic!(
                        "W12/X10 dark={dark} rtl={rtl} at ({x},{y}): heading fg {heading_fg} contrast {ratio:.2} < 4.5 against rendered pixel {bg}"
                    );
                }
                if let Err((x, y, ratio, bg)) =
                    check_box_contrast(&pixels, 520, x0, x1, y0, y1, tagline_fg)
                {
                    panic!(
                        "W12/X10 dark={dark} rtl={rtl} at ({x},{y}): tagline fg {tagline_fg} contrast {ratio:.2} < 4.5 against rendered pixel {bg}"
                    );
                }

                // W12 negative assertion: a foreground color equal to the header
                // pixel MUST fail the contrast check.
                let sample = pixels[y0 * 520 + x0];
                let same_as_header = theme::Rgb::new(sample.r, sample.g, sample.b);
                assert!(
                    check_box_contrast(&pixels, 520, x0, x1, y0, y1, same_as_header).is_err(),
                    "W12: foreground equal to rendered header background must fail contrast check"
                );
            }
        }
    }

    #[cfg(not(maktab_default_setup_window))]
    #[test]
    fn bareed_window_supports_arabic_and_keyboard_while_preserving_english() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (ui, win) = new_test_ui(540, 380);
        ui.set_version(VERSION.into());
        ui.set_rtl(false);
        assert_eq!(ui.get_heading(), "Install Bareed Desktop");
        assert_eq!(ui.get_status(), "Mail and settings stay separate");
        ui.set_rtl(true);
        assert_eq!(ui.get_heading(), "تثبيت بريد لسطح المكتب");
        assert_eq!(ui.get_status(), "البريد والإعدادات تبقى منفصلة");
        ui.set_updating(true);
        assert_eq!(ui.get_heading(), "تحديث بريد لسطح المكتب");
        ui.set_phase(Phase::Done);
        assert_eq!(ui.get_heading(), "بريد جاهز");

        // U3 + X11: Verify Tab + Space, Tab + Enter, Arabic tab order,
        // mouse click showing no focus ring, and accessible labels.
        ui.set_phase(Phase::Ready);
        ui.set_updating(false);
        ui.set_rtl(false);
        let unfocused = render_frame(&win, 540, 380, 1.0);
        let quit_hits = Arc::new(AtomicBool::new(false));
        let go_hits = Arc::new(AtomicBool::new(false));
        let quit_flag = quit_hits.clone();
        let go_flag = go_hits.clone();
        ui.on_quit(move || quit_flag.store(true, Ordering::Release));
        ui.on_go(move || go_flag.store(true, Ordering::Release));

        // 1. Mouse click on Close button (x=500, y=32) invokes quit without showing focus ring.
        let pos = slint::LogicalPosition::new(500.0, 32.0);
        win.dispatch_event(slint::platform::WindowEvent::PointerMoved { position: pos });
        win.dispatch_event(slint::platform::WindowEvent::PointerPressed {
            position: pos,
            button: slint::platform::PointerEventButton::Left,
        });
        win.dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position: pos,
            button: slint::platform::PointerEventButton::Left,
        });
        win.dispatch_event(slint::platform::WindowEvent::PointerExited);
        assert!(quit_hits.swap(false, Ordering::AcqRel));
        let after_mouse = render_frame(&win, 540, 380, 1.0);
        assert_eq!(
            after_mouse, unfocused,
            "X11: mouse click must not leave a keyboard focus ring"
        );

        // 2. Keyboard Tab traversal in English:
        //    Tab #1 -> Close (Space activates quit)
        //    Tab #2 -> read-only details TextInput (selectable for Ctrl+C)
        //    Tab #3 -> Cancel (Enter activates quit)
        //    Tab #4 -> Install (Enter activates go)
        let press_key = |text: slint::SharedString| {
            win.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
            win.dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
        };
        press_key(slint::platform::Key::Tab.into());
        press_key(" ".into());
        assert!(
            quit_hits.swap(false, Ordering::AcqRel),
            "Tab #1 + Space must activate Bareed's Close button"
        );
        press_key(slint::platform::Key::Tab.into()); // details TextInput
        press_key(slint::platform::Key::Tab.into()); // Cancel
        press_key(slint::platform::Key::Return.into());
        assert!(
            quit_hits.swap(false, Ordering::AcqRel),
            "X11: Tab #3 + Enter must activate focused Cancel button"
        );
        press_key(slint::platform::Key::Tab.into()); // Install
        press_key(slint::platform::Key::Return.into());
        assert!(
            go_hits.swap(false, Ordering::AcqRel),
            "X11: Tab #4 + Enter must activate focused Install button"
        );

        // 3. Arabic tab order + accessible labels:
        //    Tab #1 -> Close (إغلاق)
        //    Tab #2 -> details-ar TextInput (selectable for Ctrl+C)
        //    Tab #3 -> Install (تثبيت)
        //    Tab #4 -> Cancel (إلغاء)
        let (ui_ar, win_ar) = new_test_ui(540, 380);
        ui_ar.set_version(VERSION.into());
        ui_ar.set_rtl(true);
        ui_ar.set_phase(Phase::Ready);
        let _ = render_frame(&win_ar, 540, 380, 1.0);
        let ar_quit = Arc::new(AtomicBool::new(false));
        let ar_go = Arc::new(AtomicBool::new(false));
        let aq = ar_quit.clone();
        let ag = ar_go.clone();
        ui_ar.on_quit(move || aq.store(true, Ordering::Release));
        ui_ar.on_go(move || ag.store(true, Ordering::Release));
        let press_ar = |text: slint::SharedString| {
            win_ar.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
            win_ar.dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
        };
        press_ar(slint::platform::Key::Tab.into()); // Close
        press_ar(slint::platform::Key::Return.into());
        assert!(
            ar_quit.swap(false, Ordering::AcqRel),
            "X11: Arabic Tab #1 + Enter must activate Close"
        );
        press_ar(slint::platform::Key::Tab.into()); // details-ar TextInput
        press_ar(slint::platform::Key::Tab.into()); // Install
        press_ar(slint::platform::Key::Return.into());
        assert!(
            ar_go.swap(false, Ordering::AcqRel),
            "X11: Arabic Tab #3 + Enter must activate Install"
        );
        press_ar(slint::platform::Key::Tab.into()); // Cancel
        press_ar(slint::platform::Key::Return.into());
        assert!(
            ar_quit.swap(false, Ordering::AcqRel),
            "X11: Arabic Tab #4 + Enter must activate Cancel"
        );

        // Verify accessible labels in EN and AR via ElementHandle.
        let ar_labels: Vec<String> =
            i_slint_backend_testing::ElementHandle::find_by_accessible_label(&ui_ar, "إغلاق")
                .map(|e| e.accessible_label().unwrap_or_default().to_string())
                .collect();
        assert!(
            !ar_labels.is_empty(),
            "X11: Arabic Close button must expose accessible label 'إغلاق'"
        );
        let en_labels: Vec<String> =
            i_slint_backend_testing::ElementHandle::find_by_accessible_label(&ui, "Close")
                .map(|e| e.accessible_label().unwrap_or_default().to_string())
                .collect();
        assert!(
            !en_labels.is_empty(),
            "X11: English Close button must expose accessible label 'Close'"
        );
    }

    #[cfg(maktab_default_setup_window)]
    #[test]
    fn x11_default_setup_accessible_labels_in_en_and_ar() {
        let (ui, win) = new_test_ui(520, 380);
        ui.set_app(APP.into());
        ui.set_app_ar(APP_AR.into());
        ui.set_version(VERSION.into());
        ui.set_rtl(false);
        let _ = render_frame(&win, 520, 380, 1.0);
        assert!(
            i_slint_backend_testing::ElementHandle::find_by_accessible_label(
                &ui,
                &format!("Install {APP}")
            )
            .next()
            .is_some(),
            "X11: English Install button must expose accessible label"
        );
        ui.set_rtl(true);
        let _ = render_frame(&win, 520, 380, 1.0);
        assert!(
            i_slint_backend_testing::ElementHandle::find_by_accessible_label(
                &ui,
                &format!("تثبيت {APP_AR}")
            )
            .next()
            .is_some(),
            "X11: Arabic Install button must expose accessible label"
        );
    }

    #[cfg(maktab_default_setup_window)]
    #[test]
    fn delete_my_data_is_offered_off_and_says_what_it_deletes() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle};
        let (ui, win) = new_test_ui(520, 380);
        ui.set_app(APP.into());
        ui.set_app_ar(APP_AR.into());
        for rtl in [false, true] {
            ui.set_rtl(rtl);
            ui.set_uninstall(true);
            ui.set_data_folder("".into());
            let _ = render_frame(&win, 520, 380, 1.0);
            let label = if rtl {
                "حذف بياناتي"
            } else {
                "Delete my data"
            };
            let find = |label: &str| ElementHandle::find_by_accessible_label(&ui, label).next();
            assert!(find(label).is_none(), "an app without the choice");

            ui.set_data_folder(r"C:\Users\Name\AppData\Local\Demo".into());
            let _ = render_frame(&win, 520, 380, 1.0);
            let tick = find(label).unwrap();
            assert_eq!(tick.accessible_role(), Some(AccessibleRole::Checkbox));
            assert_eq!(tick.accessible_checked(), Some(false));
            assert!(!ui.get_delete_data(), "off until the user ticks it");
            assert!(find(r"C:\Users\Name\AppData\Local\Demo").is_some());
            let whole = if rtl {
                "يحذف «حذف بياناتي» كل ما في مجلد البيانات، كالملفات الأخيرة ونسخ استرداد العمل غير المحفوظ. وتبقى الإعدادات المشتركة بين تطبيقات مكتب. لا يمكن التراجع عن ذلك."
            } else {
                "“Delete my data” deletes everything in the data folder, such as recent files and recovery copies of unsaved work. Settings shared by Maktab apps stay. This cannot be undone."
            };
            let said = find(whole).unwrap();
            // From top to bottom, each ends above the next, with some room
            // left at the end.
            let folder = find(r"C:\Users\Name\AppData\Local\Demo").unwrap();
            let box_of = |e: &ElementHandle| {
                let top = e.absolute_position().y;
                (top, top + e.size().height)
            };
            let message = ui.get_layout_text_y();
            let action = ui.get_layout_action_y();
            let parts = [
                ("message", (message, message + ui.get_layout_text_height())),
                ("box", box_of(&tick)),
                ("button", (action, action + 44.)),
                ("explanation", box_of(&said)),
                ("folder", box_of(&folder)),
                ("window", (380. - 8., 380.)),
            ];
            for pair in parts.windows(2) {
                let [(above, (_, bottom)), (below, (top, _))] = pair else {
                    unreachable!()
                };
                assert!(
                    *bottom <= top + 0.5,
                    "rtl {rtl}: {above} runs into {below}: {parts:?}"
                );
            }
            // A long one goes on below, whole.
            let short = folder.size().height;
            let long = r"C:\Users\A rather long account name\AppData\Local\Demo and more";
            ui.set_data_folder(long.into());
            let _ = render_frame(&win, 520, 380, 1.0);
            let folder = find(long).unwrap();
            assert!(folder.size().height > short * 1.5);
            assert!(box_of(&folder).1 <= 372., "{:?}", box_of(&folder));

            tick.invoke_accessible_default_action();
            assert!(ui.get_delete_data());
            tick.invoke_accessible_default_action();
            assert!(!ui.get_delete_data());
            // After a failure the box is shown again before anything is
            // removed.
            ui.set_phase(Phase::Failed);
            let _ = render_frame(&win, 520, 380, 1.0);
            assert!(find(label).is_none());
            let again = if rtl {
                "إعادة المحاولة"
            } else {
                "Try again"
            };
            find(again).unwrap().invoke_accessible_default_action();
            assert_eq!(ui.get_phase(), Phase::Ready);
            let _ = render_frame(&win, 520, 380, 1.0);
            assert_eq!(find(label).unwrap().accessible_checked(), Some(false));
            // Installing never offers it.
            ui.set_uninstall(false);
            let _ = render_frame(&win, 520, 380, 1.0);
            assert!(find(label).is_none());
        }
    }

    /// W1: Every supported non-install state must render visually distinct pixels
    /// from the plain install state (in both EN/AR and light/dark where applicable).
    #[test]
    fn state_renders_differ_from_plain_install() {
        let (full_w, full_h) = if is_versioned() {
            (540, 380)
        } else {
            (520, 376)
        };
        let (ui, win) = new_test_ui(full_w, full_h);
        ui.set_app(APP.into());
        ui.set_app_ar(APP_AR.into());
        ui.set_version(VERSION.into());
        ui.set_location(if is_versioned() {
            r"C:\Users\Amir\AppData\Local\Programs\Bareed\current".into()
        } else {
            format!(r"C:\Users\Amir\AppData\Local\Programs\{APP}").into()
        });
        let snapshot = |ui: &Setup,
                        rtl: bool,
                        dark: bool,
                        uninstall: bool,
                        phase: Phase,
                        detail: &str,
                        progress_text: &str| {
            ui.set_compact(false);
            ui.set_rtl(rtl);
            ui.set_dark(dark);
            ui.set_uninstall(uninstall);
            ui.set_updating(false);
            ui.set_confirm(false);
            ui.set_notice("".into());
            ui.set_app_open(phase == Phase::Failed);
            ui.set_detail(detail.into());
            ui.set_progress(if phase == Phase::Busy { 0.65 } else { 0.0 });
            ui.set_progress_text(progress_text.into());
            ui.set_phase(phase);
            render_frame(&win, full_w, full_h, 1.0)
                .into_iter()
                .flat_map(|p| [p.r, p.g, p.b])
                .collect::<Vec<u8>>()
        };

        let base_en_light = snapshot(&ui, false, false, false, Phase::Ready, "", "");
        let base_ar_light = snapshot(&ui, true, false, false, Phase::Ready, "", "");
        let base_ar_dark = snapshot(&ui, true, true, false, Phase::Ready, "", "");

        let busy_en_light = snapshot(
            &ui,
            false,
            false,
            false,
            Phase::Busy,
            "",
            "Preparing application files…",
        );
        assert_ne!(
            busy_en_light, base_en_light,
            "W1: busy-en-light must differ from install-en-light"
        );

        let installed_en_light = snapshot(&ui, false, false, false, Phase::Done, "", "");
        assert_ne!(
            installed_en_light, base_en_light,
            "W1: installed-en-light must differ from install-en-light"
        );

        let open_ar_light = snapshot(
            &ui,
            true,
            false,
            false,
            Phase::Failed,
            "التطبيق مفتوح حالياً. يرجى إغلاقه ثم المحاولة مرة أخرى.",
            "",
        );
        assert_ne!(
            open_ar_light, base_ar_light,
            "W1: open-ar-light must differ from install-ar-light"
        );

        if !is_versioned() {
            let uninstall_en_light = snapshot(&ui, false, false, true, Phase::Ready, "", "");
            assert_ne!(
                uninstall_en_light, base_en_light,
                "W1: uninstall-en-light must differ from install-en-light"
            );
            let uninstall_ar_dark = snapshot(&ui, true, true, true, Phase::Ready, "", "");
            assert_ne!(
                uninstall_ar_dark, base_ar_dark,
                "W1: uninstall-ar-dark must differ from install-ar-dark"
            );
        }
    }

    #[test]
    fn advice_explains_windows_access_and_sharing_errors() {
        assert!(advice("Denied (os error 5)", false).contains("Windows refused access"));
        assert!(advice("Busy (os error 32)", false).contains("still in use"));
        assert!(advice("Busy (os error 33)", true).contains("قيد الاستخدام"));
        assert_eq!(advice("Other error", false), "");
    }

    /// Render the window's states as PNG files into `$MAKTAB_SETUP_SCREENSHOTS`:
    /// `cargo test -p maktab-setup -- --ignored --exact tests::screenshots`.
    #[test]
    #[ignore = "writes PNG files; run on its own"]
    fn screenshots() {
        let folder = PathBuf::from(
            env::var_os("MAKTAB_SETUP_SCREENSHOTS").unwrap_or_else(|| "screenshots".into()),
        );
        std::fs::create_dir_all(&folder).unwrap();
        let (full_w, full_h) = if is_versioned() {
            (540u32, 380u32)
        } else {
            (520u32, 380u32)
        };
        let (ui, window) = new_test_ui(full_w, full_h);
        ui.set_app(APP.into());
        ui.set_app_ar(APP_AR.into());
        ui.set_version(VERSION.into());
        let install_loc = if is_versioned() {
            format!(r"C:\Users\Name\AppData\Local\Programs\{APP}\current")
        } else {
            format!(r"C:\Users\Name\AppData\Local\Programs\{APP}")
        };
        ui.set_location(install_loc.into());

        let render_scaled = |name: &str, logical_w: u32, logical_h: u32, scale: f32| -> Vec<u8> {
            let pw = (logical_w as f32 * scale).round() as u32;
            let ph = (logical_h as f32 * scale).round() as u32;
            let pixels = render_frame(&window, pw, ph, scale);
            let file = std::fs::File::create(folder.join(format!("{name}.png"))).unwrap();
            let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), pw, ph);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&bytes)
                .unwrap();
            bytes
        };
        let render = |name: &str, w: u32, h: u32| -> Vec<u8> { render_scaled(name, w, h, 1.0) };

        let mut install_baselines: std::collections::HashMap<(bool, bool), Vec<u8>> =
            std::collections::HashMap::new();

        let shots: &[(&str, bool, bool, bool, bool, Phase, bool)] = &[
            (
                "install-en-dark",
                false,
                true,
                false,
                false,
                Phase::Ready,
                false,
            ),
            (
                "install-en-light",
                false,
                false,
                false,
                false,
                Phase::Ready,
                false,
            ),
            (
                "install-ar-dark",
                true,
                true,
                false,
                false,
                Phase::Ready,
                false,
            ),
            (
                "install-ar-light",
                true,
                false,
                false,
                false,
                Phase::Ready,
                false,
            ),
            (
                "busy-en-light",
                false,
                false,
                false,
                false,
                Phase::Busy,
                false,
            ),
            (
                "busy-ar-light",
                true,
                false,
                false,
                false,
                Phase::Busy,
                false,
            ),
            ("busy-ar-dark", true, true, false, false, Phase::Busy, false),
            (
                "installed-en-light",
                false,
                false,
                false,
                false,
                Phase::Done,
                false,
            ),
            (
                "installed-ar-light",
                true,
                false,
                false,
                false,
                Phase::Done,
                false,
            ),
            (
                "installed-ar-dark",
                true,
                true,
                false,
                false,
                Phase::Done,
                false,
            ),
            (
                "open-ar-light",
                true,
                false,
                false,
                false,
                Phase::Failed,
                false,
            ),
            (
                "error-ar-dark",
                true,
                true,
                false,
                false,
                Phase::Failed,
                false,
            ),
            (
                "uninstall-en-light",
                false,
                false,
                true,
                false,
                Phase::Ready,
                false,
            ),
            (
                "uninstall-ar-dark",
                true,
                true,
                true,
                false,
                Phase::Ready,
                false,
            ),
            (
                "compact-en-dark",
                false,
                true,
                false,
                true,
                Phase::Busy,
                true,
            ),
            (
                "compact-en-light",
                false,
                false,
                false,
                true,
                Phase::Busy,
                true,
            ),
            (
                "compact-ar-dark",
                true,
                true,
                false,
                true,
                Phase::Busy,
                true,
            ),
            (
                "compact-ar-light",
                true,
                false,
                false,
                true,
                Phase::Busy,
                true,
            ),
        ];

        for &(name, rtl, dark, uninstall, updating, phase, compact) in shots {
            // W1: Bareed uninstalls via `BareedUninstall.exe` (native Windows
            // TaskDialog), never `bareed_setup.slint`; omit impossible states.
            if is_versioned() && uninstall {
                continue;
            }
            ui.set_compact(compact);
            ui.set_rtl(rtl);
            ui.set_dark(dark);
            ui.set_uninstall(uninstall);
            ui.set_updating(updating);
            ui.set_confirm(false);
            ui.set_notice("".into());
            ui.set_app_open(phase == Phase::Failed);
            ui.set_detail(if phase == Phase::Failed {
                if rtl {
                    "التطبيق مفتوح حالياً. يرجى إغلاقه ثم المحاولة مرة أخرى.".into()
                } else {
                    "Windows refused access (os error 5).".into()
                }
            } else {
                "".into()
            });
            ui.set_progress(if phase == Phase::Busy { 0.65 } else { 0.0 });
            ui.set_progress_text(if phase == Phase::Busy && !compact {
                if rtl {
                    "جارٍ تجهيز ملفات التطبيق…".into()
                } else {
                    "Preparing application files…".into()
                }
            } else {
                "".into()
            });
            ui.set_phase(phase);
            if compact {
                let _ = render(name, 340, 112);
            } else {
                let bytes = render(name, full_w, full_h);
                if name.starts_with("install-") {
                    install_baselines.insert((rtl, dark), bytes);
                } else if let Some(base) = install_baselines.get(&(rtl, dark)) {
                    // W1: Fail the gallery if any non-install state renders
                    // identically to the plain install picture!
                    assert_ne!(
                        &bytes, base,
                        "W1: screenshot '{name}' rendered identically to plain install (rtl={rtl}, dark={dark})"
                    );
                }
            }
        }

        // Complete the single-app matrix without changing the Bareed fixtures.
        #[cfg(maktab_default_setup_window)]
        for (rtl, lang) in [(false, "en"), (true, "ar")] {
            // Sample package metadata for captures without an embedded archive.
            ui.set_package_mb(match APP {
                "Jadawel" => 39,
                "Rosoom" | "Wathaeq" => 37,
                _ => 38,
            });
            for (dark, theme) in [(false, "light"), (true, "dark")] {
                ui.set_rtl(rtl);
                ui.set_dark(dark);
                for (state, phase) in [
                    ("install", Phase::Ready),
                    ("update", Phase::Ready),
                    ("confirm", Phase::Ready),
                    ("busy", Phase::Busy),
                    ("finishing", Phase::Busy),
                    ("installed", Phase::Done),
                    ("notice", Phase::Done),
                    ("error", Phase::Failed),
                    ("offline", Phase::Failed),
                    ("uninstall", Phase::Ready),
                    ("uninstall-data", Phase::Ready),
                    ("uninstall-data-ticked", Phase::Ready),
                    ("uninstall-data-long", Phase::Ready),
                    ("removed", Phase::Done),
                    ("compact", Phase::Busy),
                ] {
                    let compact = state == "compact";
                    ui.set_compact(compact);
                    ui.set_uninstall(state.starts_with("uninstall") || state == "removed");
                    let data = if state == "uninstall-data-long" {
                        format!(r"C:\Users\A rather long account name\AppData\Local\{APP}")
                    } else {
                        format!(r"C:\Users\Name\AppData\Local\{APP}")
                    };
                    let data = if state.starts_with("uninstall-data") {
                        data
                    } else {
                        String::new()
                    };
                    ui.set_data_folder(data.into());
                    ui.set_delete_data(state == "uninstall-data-ticked");
                    ui.set_updating(matches!(state, "update" | "confirm" | "compact"));
                    ui.set_confirm(state == "confirm");
                    ui.set_app_open(state == "error");
                    ui.set_can_cancel(state != "finishing");
                    ui.set_phase(phase);
                    ui.set_progress(if state == "finishing" { 0.98 } else { 0.64 });
                    ui.set_progress_text(
                        match state {
                            "busy" if rtl => "جارٍ نسخ الملفات",
                            "busy" => "Copying files",
                            "finishing" if rtl => "جارٍ إكمال التثبيت…",
                            "finishing" => "Finishing setup…",
                            _ => "",
                        }
                        .into(),
                    );
                    ui.set_detail(
                        match state {
                            "offline" if rtl => "تحقق من اتصالك بالإنترنت ثم أعد المحاولة.",
                            "offline" => "Check your internet connection and try again.",
                            _ => "",
                        }
                        .into(),
                    );
                    ui.set_notice(
                        match state {
                            "notice" if rtl => "تعذر إنشاء اختصار في قائمة ابدأ.",
                            "notice" => "Could not create a Start menu shortcut.",
                            _ => "",
                        }
                        .into(),
                    );
                    let (w, h) = if compact { (340, 112) } else { (520, 380) };
                    for (scale, suffix) in [(1.0, ""), (1.25, "-125"), (1.5, "-150"), (2.0, "-200")]
                    {
                        render_scaled(&format!("{state}-{lang}-{theme}{suffix}"), w, h, scale);
                    }
                }
            }
        }

        // U6: Extra Bareed parity states (confirm, error, notice, finished, high-DPI 125/150/200%).
        if is_versioned() {
            for (dark, suffix) in [(true, "dark"), (false, "light")] {
                ui.set_compact(false);
                ui.set_rtl(false);
                ui.set_dark(dark);
                ui.set_uninstall(false);
                ui.set_app_open(false);
                ui.set_progress(0.0);
                ui.set_progress_text("".into());

                let base = install_baselines.get(&(false, dark)).unwrap();

                // Update confirmation state
                ui.set_updating(true);
                ui.set_confirm(true);
                ui.set_notice("".into());
                ui.set_detail(
                    "Bareed is open. Setup will close it to finish, so save your work in Bareed first."
                        .into(),
                );
                ui.set_phase(Phase::Ready);
                let bytes = render(&format!("confirm-en-{suffix}"), full_w, full_h);
                assert_ne!(
                    &bytes, base,
                    "W1: confirm-en-{suffix} matches plain install"
                );

                // Error state with Copy button
                ui.set_updating(false);
                ui.set_confirm(false);
                ui.set_notice("".into());
                ui.set_detail("Windows refused access to that folder (os error 5).".into());
                ui.set_phase(Phase::Failed);
                let bytes = render(&format!("error-en-{suffix}"), full_w, full_h);
                assert_ne!(&bytes, base, "W1: error-en-{suffix} matches plain install");

                // Finished with notice + Copy button
                ui.set_detail("".into());
                ui.set_notice(
                    "Installed for this user. Start menu shortcut could not be written.".into(),
                );
                ui.set_phase(Phase::Done);
                let bytes = render(&format!("notice-en-{suffix}"), full_w, full_h);
                assert_ne!(&bytes, base, "W1: notice-en-{suffix} matches plain install");

                // Finished cleanly
                ui.set_notice("".into());
                ui.set_detail(
                    "Installed for this user. Your existing mail and settings were left untouched."
                        .into(),
                );
                ui.set_phase(Phase::Done);
                let bytes = render(&format!("finished-en-{suffix}"), full_w, full_h);
                assert_ne!(
                    &bytes, base,
                    "W1: finished-en-{suffix} matches plain install"
                );

                // High-DPI ready install states (125%, 150%, 200%)
                ui.set_detail("".into());
                ui.set_notice("".into());
                ui.set_phase(Phase::Ready);
                for (scale, pct) in [(1.25f32, "125"), (1.5f32, "150"), (2.0f32, "200")] {
                    let _ =
                        render_scaled(&format!("install-en-{suffix}-{pct}"), full_w, full_h, scale);
                }
            }
        }
    }

    /// Runs in a child process because `SetDefaultDllDirectories` changes the
    /// whole process's DLL search path.
    #[cfg(windows)]
    #[test]
    fn a_library_next_to_the_setup_is_not_loaded() {
        use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
        const NAME: &str = "maktab-setup-decoy.dll";
        if env::var_os("MAKTAB_SETUP_DLL_TEST").is_some() {
            let load = |name: &str| {
                let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
                !unsafe { LoadLibraryW(wide.as_ptr()) }.is_null()
            };
            restrict_dll_search();
            assert!(
                !load(NAME),
                "loaded from the setup's folder, working folder, or PATH"
            );
            assert!(load("version.dll"), "Windows system DLLs still load");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let windows = PathBuf::from(env::var_os("SystemRoot").unwrap()).join("System32");
        std::fs::copy(windows.join("version.dll"), temp.path().join(NAME)).unwrap();
        let copy = temp.path().join("tests.exe");
        std::fs::copy(env::current_exe().unwrap(), &copy).unwrap();
        let output = maktab_kit::update::command_without_console(&copy)
            .args([
                "--exact",
                "tests::a_library_next_to_the_setup_is_not_loaded",
            ])
            .env("MAKTAB_SETUP_DLL_TEST", "1")
            .env(
                "PATH",
                env::join_paths([temp.path().to_owned(), windows]).unwrap(),
            )
            .current_dir(temp.path())
            .output()
            .unwrap();
        let shown = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && shown.contains("1 passed"),
            "{shown}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn worker_rejects_replaced_setup_before_spawn() {
        if let Some(marker) = env::var_os("MAKTAB_SETUP_STUB_MARKER") {
            assert!(Path::new(&marker).starts_with(env::temp_dir()));
            std::fs::write(marker, b"unexpected").unwrap();
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let exe = temp.path().join("setup.exe");
        std::fs::write(&exe, b"original").unwrap();
        let expected = image_digest(&mut std::fs::File::open(&exe).unwrap()).unwrap();
        let marker = temp.path().join("started");
        std::fs::rename(&exe, temp.path().join("original")).unwrap();
        std::fs::copy(env::current_exe().unwrap(), &exe).unwrap();
        let result = with_worker_image(&exe, Some(&expected), |image| {
            maktab_kit::update::command_without_console(image)
                .args([
                    "--exact",
                    "tests::worker_rejects_replaced_setup_before_spawn",
                ])
                .env("MAKTAB_SETUP_STUB_MARKER", &marker)
                .status()
                .map_err(|e| e.to_string())
        });
        assert_eq!(result.unwrap_err(), "Installer verification failed");
        assert!(!marker.exists());
    }

    /// The child process of the test below.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn worker_that_stops_during_the_swap() {
        let Some(root) = env::var_os("BAREED_TEST_SWAP_ROOT").map(PathBuf::from) else {
            return;
        };
        let result = versioned::switch_for_tests(
            &app_paths(),
            VERSION,
            UNINSTALLER_NAME,
            &root.join("current"),
            &root.join("next"),
        );
        panic!("the swap was not interrupted: {result:?}");
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::zombie_processes)]
    fn interrupted_update_relaunches_managed_desktop() {
        // Optional CI integration fixture (run in an isolated temp home):
        // exits the worker at the rename checkpoint and proves Relaunch
        // restores `.bareed-previous` and starts the managed app cleanly.
        if env::var_os("BAREED_TEST_INTERRUPTED_UPDATE").is_none() {
            return;
        }
        let paths = app_paths();
        let dir = paths.destination().unwrap();
        let temp = env::temp_dir().canonicalize().unwrap();
        assert!(dir.canonicalize().unwrap().starts_with(&temp));
        let before = paths.managed_version(&dir).unwrap();
        let original = std::fs::read(paths.executable(&dir)).unwrap();
        let root = dir.parent().unwrap();
        let next = root.join("next");
        std::fs::create_dir(&next).unwrap();
        std::fs::write(paths.marker(&next), VERSION).unwrap();
        std::fs::write(paths.executable(&next), b"unused").unwrap();
        let child = maktab_kit::update::command_without_console(env::current_exe().unwrap())
            .args(["--exact", "tests::worker_that_stops_during_the_swap"])
            .env("BAREED_TEST_SWAP_ROOT", root)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let reason = worker_result(child).unwrap_err().to_string();
        assert_eq!(reason, "Setup stopped unexpectedly.");
        assert!(!dir.exists());
        let mut desktop = Relaunch {
            paths: paths.clone(),
            dir: dir.clone(),
            armed: true,
        }
        .launch(Some(&reason))
        .unwrap();
        assert_eq!(paths.managed_version(&dir).unwrap(), before);
        assert!(std::fs::read(paths.executable(&dir)).unwrap() == original);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            assert!(
                desktop.child.try_wait().unwrap().is_none(),
                "restored desktop exited early"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(matches!(
            paths.lock(&dir).unwrap().try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn failed_worker_preserves_unverified_image_through_temp_alias() {
        let temp = tempfile::tempdir().unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(temp.path(), &alias).unwrap();
        let dir = alias.join("BareedSetup-aBc123");
        std::fs::create_dir(&dir).unwrap();
        let image = dir.join("BareedSetup");
        std::fs::write(&image, b"not executable").unwrap();
        remove_private_image(&image, temp.path(), "wrong");
        assert!(image.exists());
    }

    #[test]
    fn w7_w8_release_workflow_allows_permanent_locks_and_refuses_bareed_brand() {
        let workflow = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/workflows/release.yml"),
        )
        .unwrap();
        let script = include_str!("../../.github/scripts/test-setup.ps1");
        let ci = include_str!("../../.github/workflows/ci.yml");
        let fixtures = include_str!("../../.github/scripts/build-setup-fixtures.ps1");
        assert!(
            workflow.contains("./.maktab-kit/.github/scripts/test-setup.ps1 -Setup")
                && !workflow.contains("-UnsignedFixture")
                && script.contains("simplysign.ps1")
                && script.contains(".$env:APP-setup.lock")
                && script.contains("$_.Name -notin $allowedLocks"),
            "Release verification must retain signatures and the permanent lock exception"
        );
        assert!(
            ci.contains("./.github/scripts/build-setup-fixtures.ps1")
                && fixtures.contains("'flat', 'versioned'")
                && fixtures.contains("$recovery in $false, $true")
                && fixtures.contains("test-setup.ps1"),
            "Windows CI must exercise both uninstallers from both entry points"
        );
        assert!(
            workflow.contains("MAKTAB_SETUP_BRAND.ToLowerInvariant() -eq 'bareed'")
                && workflow.contains("Hamza-Labs-Core/Bareed"),
            "W8: release.yml must explicitly refuse the versioned bareed brand with a clear error"
        );
        assert!(
            !workflow.contains("rust-cache")
                && !workflow.contains("actions/cache")
                && workflow.lines().any(|line| line == "cache-mode: read")
                && workflow.matches("cache-mode:").count() == 1,
            "release.yml must restore no build cache, and none of its jobs may save a cache"
        );
        assert!(
            workflow.contains("if ($env:MAKTAB_SETUP_TEST_UI)"),
            "release.yml must ensure MAKTAB_SETUP_TEST_UI is never set for shipped binaries"
        );
    }

    #[test]
    fn q5_release_workflow_every_script_and_input_available_under_all_combinations() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let workflow = std::fs::read_to_string(root.join(".github/workflows/release.yml")).unwrap();

        // 1. Collect all declared `on.workflow_call.inputs` names and assert
        //    EVERY `${{ inputs.<name> }}` referenced anywhere is declared!
        let mut declared_inputs = std::collections::BTreeSet::new();
        let mut in_inputs = false;
        for line in workflow.lines() {
            if line.trim() == "inputs:" && line.starts_with("    ") {
                in_inputs = true;
                continue;
            }
            if in_inputs {
                if !line.starts_with("      ") && !line.trim().is_empty() {
                    break;
                }
                if line.starts_with("      ")
                    && !line.starts_with("        ")
                    && let Some(name) = line.trim().strip_suffix(':')
                {
                    declared_inputs.insert(name.to_owned());
                }
            }
        }
        assert!(
            declared_inputs.contains("app-name")
                && declared_inputs.contains("publish")
                && declared_inputs.contains("publish-feed"),
            "failed to parse release.yml inputs: {declared_inputs:?}"
        );

        // Scan every `inputs.<ident>` token across the entire workflow!
        let mut cursor = workflow.as_str();
        while let Some(pos) = cursor.find("inputs.") {
            let after = &cursor[pos + "inputs.".len()..];
            let name: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            assert!(
                declared_inputs.contains(&name),
                "Q5: release.yml references undeclared input `inputs.{name}` (declared: {declared_inputs:?})"
            );
            cursor = &after[name.len()..];
        }

        // 2. Parse the `release:` job's steps and verify for EVERY combination of
        //    `(publish, publish-feed)` that every `.maktab-kit/...` script executed
        //    has `.maktab-kit` checked out in an earlier enabled step AND exists in repo!
        let release_pos = workflow.find("\n  release:\n").expect("release job");
        let release_job = &workflow[release_pos..];
        let mut steps: Vec<(Option<String>, String)> = Vec::new();
        let mut cur_if: Option<String> = None;
        let mut cur_body = String::new();
        let mut in_steps = false;
        for line in release_job.lines() {
            if line.trim() == "steps:" {
                in_steps = true;
                continue;
            }
            if !in_steps {
                continue;
            }
            if line.starts_with("      - ") {
                if !cur_body.is_empty() {
                    steps.push((cur_if.take(), std::mem::take(&mut cur_body)));
                }
                cur_if = None;
                cur_body.push_str(line);
                cur_body.push('\n');
            } else {
                let trimmed = line.trim();
                if let Some(cond) = trimmed.strip_prefix("if:") {
                    cur_if = Some(cond.trim().to_owned());
                }
                cur_body.push_str(line);
                cur_body.push('\n');
            }
        }
        if !cur_body.is_empty() {
            steps.push((cur_if, cur_body));
        }

        let eval_cond = |cond: Option<&str>, publish: bool, publish_feed: bool| -> bool {
            let Some(c) = cond else { return true };
            // Evaluate on a v* tag push (`startsWith(github.ref, 'refs/tags/v') == true`).
            match c {
                "inputs.publish-feed" => publish_feed,
                "inputs.publish-feed || inputs.publish"
                | "inputs.publish || inputs.publish-feed" => publish_feed || publish,
                "inputs.publish && startsWith(github.ref, 'refs/tags/v')" => publish,
                other => panic!("Q5: unhandled step condition in release job: `{other}`"),
            }
        };

        for publish in [false, true] {
            for publish_feed in [false, true] {
                let mut checked_out_kit = false;
                for (cond, body) in &steps {
                    if !eval_cond(cond.as_deref(), publish, publish_feed) {
                        continue;
                    }
                    if body.contains("uses: actions/checkout@")
                        && body.contains("path: .maktab-kit")
                    {
                        checked_out_kit = true;
                    }
                    // Any step referencing `.maktab-kit/<script>` MUST have `.maktab-kit`
                    // already checked out in this exact input combination, and the script
                    // must exist in this repository!
                    let mut scan = body.as_str();
                    while let Some(idx) = scan.find(".maktab-kit/") {
                        let after = &scan[idx + ".maktab-kit/".len()..];
                        let rel: String = after
                            .chars()
                            .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
                            .collect();
                        assert!(
                            checked_out_kit,
                            "Q5: release job runs `.maktab-kit/{rel}` with publish={publish}, publish-feed={publish_feed} without checking out `.maktab-kit`!"
                        );
                        assert!(
                            root.join(&rel).is_file(),
                            "Q5: referenced script `.maktab-kit/{rel}` does not exist in repository"
                        );
                        scan = &after[rel.len()..];
                    }
                }
            }
        }
    }

    #[test]
    fn w11_plural_and_singular_kept_backups_notices_translate_to_arabic() {
        let singular = localize_runtime_message(
            "Kept unverified backup folder untouched: C:\\Programs\\.Nosos-old-1.",
            "Nosos",
            "نصوص",
            true,
        );
        assert!(
            singular.contains("أُبقِيَ على مجلد النسخ الاحتياطي") && singular.contains(".Nosos-old-1"),
            "W11: singular Arabic notice: {singular}"
        );
        let plural = localize_runtime_message(
            "Kept 2 unverified backup folders untouched: C:\\Programs\\.Nosos-old-1, C:\\Programs\\.Nosos-old-2.",
            "Nosos",
            "نصوص",
            true,
        );
        assert!(
            plural.contains("أُبقِيَ على مجلدَي نسخ احتياطي")
                && plural.contains(".Nosos-old-1")
                && plural.contains(".Nosos-old-2"),
            "W11: dual Arabic notice via ArabicForms: {plural}"
        );
        let few = localize_runtime_message(
            "Kept 3 unverified backup folders untouched: C:\\a, C:\\b, C:\\c.",
            "Nosos",
            "نصوص",
            true,
        );
        assert!(
            few.contains("أُبقِيَ على 3 مجلدات نسخ احتياطي"),
            "W11: few Arabic notice via ArabicForms: {few}"
        );
    }

    #[test]
    fn n7_supervised_worker_notice_round_trips_through_stdout_protocol() {
        let original =
            "Kept unverified backup folder untouched: C:\\Programs\\.Bareed-kept-1.\nSecond line";
        let wire = format!("noise line\n{}\n", encode_worker_notice(original));
        assert_eq!(decode_worker_notice(&wire).as_deref(), Some(original));
        assert_eq!(decode_worker_notice("no notice here\n"), None);
    }

    #[test]
    fn n8_must_close_manually_preserves_exit_code_7_across_mappings() {
        assert_eq!(
            exit_code_for_error(&Error::MustCloseManually),
            ExitCode::from(EXIT_CLOSE_MANUALLY)
        );
        assert_eq!(
            exit_code_for_error(&Error::Other("boom".into())),
            ExitCode::FAILURE
        );
        assert!(matches!(
            map_versioned_error(versioned::VersionedError::MustCloseManually),
            Error::MustCloseManually
        ));
    }

    #[test]
    fn n10_publish_app_release_script_finishes_draft_and_refuses_published() {
        let bash = if cfg!(windows) {
            [
                r"C:\Program Files\Git\bin\bash.exe",
                r"C:\Program Files\Git\usr\bin\bash.exe",
                "bash",
            ]
            .into_iter()
            .find(|p| *p == "bash" || Path::new(p).is_file())
            .unwrap_or("bash")
        } else {
            "bash"
        };
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let script = manifest_dir.join("../.github/scripts/publish_app_release.sh");
        let temp = tempfile::tempdir().unwrap();
        let dist = temp.path().join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join("NososSetup-0.2.0-windows-x64.exe"), b"exe").unwrap();
        std::fs::write(dist.join("SHA256SUMS.txt"), b"abc *NososSetup\n").unwrap();
        let notes = temp.path().join("v0.2.0.md");
        std::fs::write(&notes, b"# Release 0.2.0\n").unwrap();

        let fake_gh = temp.path().join("fake_gh.sh");
        std::fs::write(
            &fake_gh,
            r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$FAKE_GH_LOG"
case "$1 $2" in
  "release view")
    if [[ "$*" == *"--json isDraft"* ]]; then
      case "$FAKE_STATE" in
        missing) echo "release not found" >&2; exit 1 ;;
        api_error) echo "HTTP 500 Internal Server Error" >&2; exit 1 ;;
        draft) echo "true" ;;
        public) echo "false" ;;
      esac
    elif [[ "$*" == *"--json assets"* ]]; then
      printf 'NososSetup-0.2.0-windows-x64.exe\nSHA256SUMS.txt\n'
    fi
    ;;
  "release create"|"release edit")
    exit 0
    ;;
  "release upload")
    if [[ "${FAKE_UPLOAD_FAIL:-0}" == "1" ]]; then
      echo "simulated upload disconnect" >&2
      exit 1
    fi
    exit 0
    ;;
  *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let run_case = |state: &str, fail_upload: bool| {
            let log = temp.path().join(format!("log-{state}-{fail_upload}.txt"));
            let _ = std::fs::remove_file(&log);
            let out = maktab_kit::update::command_without_console(bash)
                .arg(&script)
                .env("GH_BIN", &fake_gh)
                .env("TAG", "v0.2.0")
                .env("TITLE", "Nosos 0.2.0")
                .env("NOTES_FILE", &notes)
                .env("DIST_DIR", &dist)
                .env("FAKE_STATE", state)
                .env("FAKE_UPLOAD_FAIL", if fail_upload { "1" } else { "0" })
                .env("FAKE_GH_LOG", &log)
                .output()
                .expect("run publish_app_release.sh");
            (
                out.status.success(),
                std::fs::read_to_string(&log).unwrap_or_default(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };

        // 1. Missing + interrupted upload -> creates draft, fails upload, NEVER publishes!
        let (ok1, calls1, _) = run_case("missing", true);
        assert!(!ok1);
        assert!(calls1.contains("release create v0.2.0 --draft"));
        assert!(!calls1.contains("release edit v0.2.0 --draft=false"));

        // 2. Retry on the incomplete draft -> uploads with --clobber, verifies, publishes!
        let (ok2, calls2, err2) = run_case("draft", false);
        assert!(ok2, "retry on incomplete draft must succeed: {err2}");
        assert!(!calls2.contains("release create"));
        assert!(calls2.contains("release upload v0.2.0"));
        assert!(calls2.contains("release edit v0.2.0 --draft=false"));

        // 3. Already published -> refused without uploading or editing!
        let (ok3, calls3, err3) = run_case("public", false);
        assert!(!ok3);
        assert!(err3.contains("already published"), "{err3}");
        assert!(!calls3.contains("release upload"));
        assert!(!calls3.contains("release edit"));

        // 4. O4: Lookup error (not a real 404) -> fails cleanly without creating a draft!
        let (ok4, calls4, err4) = run_case("api_error", false);
        assert!(!ok4);
        assert!(err4.contains("Failed to query release state"), "{err4}");
        assert!(!calls4.contains("release create"));
        assert!(!calls4.contains("release edit"));
    }
}
