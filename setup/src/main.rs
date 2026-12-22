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
#![cfg_attr(windows, windows_subsystem = "windows")]

mod install;
#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(windows), path = "other.rs")]
mod platform;
#[allow(dead_code)]
mod theme;
mod versioned;

use install::{Error, Layout};
use maktab_kit::update::{
    closing::CANCELLED,
    install_paths::{AppPaths, InstallLayout, LAUNCH_WAIT, UPDATE_FAILED},
};
use slint::ComponentHandle;
use std::{
    env,
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

slint::include_modules!();

const APP: &str = env!("MAKTAB_SETUP_APP");
const APP_AR: &str = env!("MAKTAB_SETUP_APP_AR");
const VERSION: &str = env!("MAKTAB_SETUP_VERSION");
#[allow(dead_code)]
const URL: &str = env!("MAKTAB_SETUP_URL");
const LAYOUT_MODE: &str = env!("MAKTAB_SETUP_LAYOUT");
const REGISTRY_KEY: &str = env!("MAKTAB_SETUP_REGISTRY_KEY");
const UNINSTALLER_NAME: &str = env!("MAKTAB_SETUP_UNINSTALLER_NAME");
const FAILURE_FLAG_MIN_VERSION: &str = env!("MAKTAB_SETUP_FAILURE_FLAG_MIN_VERSION");
#[allow(dead_code)]
const LINUX_DESKTOP_ID: &str = env!("MAKTAB_SETUP_LINUX_DESKTOP_ID");
const PAYLOAD_SUBDIR: &str = env!("MAKTAB_SETUP_PAYLOAD_SUBDIR");
/// The app folder as a .tgz; empty in the uninstaller.
/// `static` (not `const`) so the payload is never duplicated in the binary.
static PAYLOAD: &[u8] = include_bytes!(env!("MAKTAB_SETUP_PAYLOAD_FILE"));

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

/// Install for flat layout, writing shortcut and Installed apps entry.
fn install_flat(layout: &Layout) -> Result<Option<String>, Error> {
    install::install(layout, PAYLOAD)?;
    Ok(register_installed(&layout.dir()))
}

/// Remove flat layout app folder, shortcut, and Installed apps entry.
fn remove_flat(layout: &Layout, checked: Option<install::Checked>) -> Result<(), Error> {
    install::remove(layout, checked)?;
    platform::unregister(APP, REGISTRY_KEY).map_err(Error::Other)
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

/// Drop guard that ensures the installed app is relaunched after a supervised
/// update even if a thread panics or setup stops unexpectedly.
struct Relaunch {
    paths: AppPaths,
    dir: PathBuf,
    armed: bool,
}

impl Relaunch {
    fn launch(&mut self, failure: Option<&str>) -> Result<std::process::Child, String> {
        self.armed = false;
        let _guard = self
            .paths
            .launch_guard(&self.dir, LAUNCH_WAIT)
            .map_err(|e| e.to_string())?;
        let installed = self.paths.managed_version(&self.dir)?;
        let mut command = Command::new(self.paths.executable(&self.dir));
        if let Some(reason) = failure
            && accepts_failure_flag(&installed)
        {
            let _ = self.paths.write_failure(&self.dir, reason);
            command.arg(UPDATE_FAILED);
        }
        command.spawn().map_err(|e| e.to_string())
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
fn remove_private_image(exe: &Path, temp: &Path) {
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
        let _ = std::fs::remove_file(exe);
        let _ = std::fs::remove_dir(dir);
    }
}

fn worker_result(child: std::process::Child) -> Result<(), String> {
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let prefix_a = format!("{APP} Setup failed. ");
        let prefix_b = format!("{APP} setup failed. ");
        let message = message
            .trim()
            .trim_start_matches(&prefix_a)
            .trim_start_matches(&prefix_b);
        return Err(if message.is_empty() {
            "Setup stopped unexpectedly.".to_owned()
        } else {
            message.to_owned()
        });
    }
    Ok(())
}

fn apply_supervised_update(dir: &Path) -> Result<(), String> {
    if is_versioned() {
        versioned::run_bounded(
            &app_paths(),
            dir,
            PAYLOAD,
            PAYLOAD_SUBDIR,
            VERSION,
            UNINSTALLER_NAME,
            &AtomicBool::new(false),
            true,
            Some(Duration::from_secs(90)),
            register_installed,
            |_, _| {},
        )?;
        Ok(())
    } else {
        let layout = flat_layout()?;
        install_flat(&layout).map(|_| ()).map_err(|e| e.to_string())
    }
}

fn supervise(_dir: &Path, expected: Option<&str>) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    if expected.is_none() {
        return apply_supervised_update(_dir);
    }
    #[cfg(target_os = "linux")]
    let exe = PathBuf::from("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let child = with_worker_image(&exe, expected, |image| {
        Command::new(image)
            .arg("--apply-update")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())
    });
    #[cfg(target_os = "macos")]
    remove_private_image(&exe, &env::temp_dir());
    worker_result(child?)
}

fn forward_uninstall(dir: &Path, extra: &[OsString]) -> ExitCode {
    #[cfg(windows)]
    {
        let uninstaller = dir.join(UNINSTALLER_NAME);
        if !uninstaller.is_file() {
            return fail(&format!("{APP} is not installed for this user."));
        }
        match Command::new(uninstaller).args(extra).status() {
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

    if let Some(ref extra) = args.uninstall_forward {
        return forward_uninstall(&dir, extra);
    }

    if PAYLOAD.is_empty() {
        let layout = match flat_layout() {
            Ok(layout) => layout,
            Err(e) => return fail(&e),
        };
        return uninstaller(&args, &layout);
    }

    if args.apply_update {
        let result = apply_supervised_update(&dir);
        if !supervisor_present(std::io::stdout().lock()) {
            let reason = result.as_ref().err().map(String::as_str);
            let _ = Relaunch {
                paths: app_paths(),
                dir,
                armed: true,
            }
            .launch(reason);
        }
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&e),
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
                .unwrap_or_else(|_| Err("Setup stopped unexpectedly.".into()));
            let _ = guard.launch(result.as_ref().err().map(String::as_str));
            return match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e),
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
            .unwrap_or_else(|_| Err("Setup stopped unexpectedly.".into()));
        let _ = guard.launch(result.as_ref().err().map(String::as_str));
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&e),
        };
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let target = dir.clone();
    let spawned = std::thread::Builder::new().spawn(move || {
        let result = std::panic::catch_unwind(|| supervise(&target, expected.as_deref()))
            .unwrap_or_else(|_| Err("Setup stopped unexpectedly.".into()));
        let launch = guard
            .launch(result.as_ref().err().map(String::as_str))
            .map(|_| ());
        let _ = tx.send((result, launch));
        let _ = slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        });
    });
    if let Err(e) = spawned {
        return fail(&e.to_string());
    }
    let _ = slint::run_event_loop();
    let Ok((result, launch)) = rx.recv() else {
        return fail("Setup stopped unexpectedly.");
    };
    match launch {
        Ok(()) => match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&e),
        },
        Err(launch_err) => {
            let message = format!("Setup failed. {}", result.err().unwrap_or(launch_err));
            window(
                args,
                dir,
                false,
                InitialWindow::Failed(Error::Other(message)),
            )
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

    let result: Result<Option<String>, Error> = if is_versioned() {
        versioned::run_bounded(
            &app_paths(),
            &dir,
            PAYLOAD,
            PAYLOAD_SUBDIR,
            VERSION,
            UNINSTALLER_NAME,
            &AtomicBool::new(false),
            args.close,
            None,
            register_installed,
            |_, _| {},
        )
        .map_err(Error::Other)
    } else {
        match flat_layout() {
            Ok(layout) => {
                if args.close && layout.dir().exists() {
                    let paths = app_paths();
                    match maktab_kit::update::closing::close(
                        &paths,
                        &layout.dir(),
                        &AtomicBool::new(false),
                        true,
                        Some(Duration::from_secs(60)),
                        &mut |_, _| {},
                    ) {
                        Ok(_lock) => install_flat(&layout),
                        Err(e) => Err(Error::Other(e)),
                    }
                } else {
                    install_flat(&layout)
                }
            }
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
                    let mut command = Command::new(&exe);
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
        Err(e) if args.relaunch => window(args, dir, false, InitialWindow::Failed(e)),
        Err(e) => fail(&e.to_string()),
    }
}

fn run_quiet_relaunch_with_compact(args: &Args, dir: PathBuf) -> ExitCode {
    let layout = match flat_layout() {
        Ok(layout) => layout,
        Err(e) => return fail(&e),
    };
    let do_install = move || -> (Result<Option<String>, Error>, Option<String>) {
        let res = install_flat(&layout);
        if let Ok(ref notice) = res {
            if let Some(notice) = notice {
                eprintln!("{APP} installed. {notice}");
            }
            let exe = layout.exe();
            let launch_res = platform::safe_launch_working_dir(&layout.dir()).and_then(|cwd| {
                let mut command = Command::new(&exe);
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

    // Try showing the compact "Updating <App>…" window; if headless (e.g. CI
    // without a display), run directly without delaying or failing.
    let Ok(ui) = Setup::new() else {
        let (res, relaunch_notice) = do_install();
        return match (res, relaunch_notice) {
            (Ok(_), None) => ExitCode::SUCCESS,
            (Ok(_), Some(msg)) => window(args, dir, false, InitialWindow::InstalledWithNotice(msg)),
            (Err(e), _) => window(args, dir, false, InitialWindow::Failed(e)),
        };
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
    ui.window()
        .on_close_requested(|| slint::CloseRequestResponse::KeepWindowShown);
    platform::center_window(ui.window(), 340.0, 112.0);
    if ui.show().is_err() {
        let (res, relaunch_notice) = do_install();
        return match (res, relaunch_notice) {
            (Ok(_), None) => ExitCode::SUCCESS,
            (Ok(_), Some(msg)) => window(args, dir, false, InitialWindow::InstalledWithNotice(msg)),
            (Err(e), _) => window(args, dir, false, InitialWindow::Failed(e)),
        };
    }

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome = do_install();
        let _ = tx.send(outcome);
        let _ = slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        });
    });
    let _ = slint::run_event_loop();
    let Ok((res, relaunch_notice)) = rx.recv() else {
        return fail("Setup stopped unexpectedly.");
    };
    match (res, relaunch_notice) {
        (Ok(_), None) => ExitCode::SUCCESS,
        (Ok(_), Some(msg)) => window(args, dir, false, InitialWindow::InstalledWithNotice(msg)),
        (Err(e), _) => window(args, dir, false, InitialWindow::Failed(e)),
    }
}

/// A quiet uninstall reports how the removal went, so it removes in this
/// process instead of handing over to a detached copy.
fn remove_quietly(layout: &Layout) -> Option<ExitCode> {
    let me = env::current_exe().ok()?;
    if let Some(cwd) = platform::working_dir(&layout.dir()) {
        let _ = env::set_current_dir(cwd);
    }
    let inside = match (me.canonicalize(), layout.dir().canonicalize()) {
        (Ok(me), Ok(dir)) => me.starts_with(dir),
        _ => false,
    };
    let checked = if inside {
        match install::check(layout) {
            Ok(checked) => Some(checked),
            Err(e) => return Some(fail(&e.to_string())),
        }
    } else {
        None
    };
    let parked = if inside {
        let parked = platform::worker_copy(APP);
        std::fs::rename(&me, &parked).ok()?;
        Some((me, parked))
    } else {
        None
    };
    let result = remove_flat(layout, checked);
    if let Some((me, parked)) = parked {
        if result.is_err() && layout.dir().is_dir() {
            let _ = std::fs::rename(&parked, &me);
        }
        if parked.exists() {
            platform::delete_self_later(&parked);
        }
    }
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(&e.to_string()),
    })
}

fn uninstaller(args: &Args, layout: &Layout) -> ExitCode {
    if args.quiet
        && args.worker.is_none()
        && let Some(code) = remove_quietly(layout)
    {
        return code;
    }
    let Some(parent) = args.worker else {
        let copy = platform::worker_copy(APP);
        let started = env::current_exe()
            .map_err(|e| e.to_string())
            .and_then(|me| std::fs::copy(me, &copy).map_err(|e| e.to_string()))
            .and_then(|_| {
                let cwd = platform::safe_launch_working_dir(&layout.dir())?;
                let mut command = Command::new(&copy);
                command
                    .arg("--uninstall-worker")
                    .arg(std::process::id().to_string());
                if args.quiet {
                    command.arg("--quiet");
                }
                match args.arabic {
                    Some(true) => command.arg("--lang=ar"),
                    Some(false) => command.arg("--lang=en"),
                    None => &mut command,
                };
                if let Some(cwd) = cwd {
                    command.current_dir(cwd);
                }
                platform::spawn_detached(&mut command).map_err(|e| e.to_string())
            });
        return match started {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&format!("Unable to start the uninstaller: {e}")),
        };
    };
    platform::wait_for(parent, 15);
    let code = if args.quiet {
        match remove_flat(layout, None) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&e.to_string()),
        }
    } else {
        window(args, layout.dir(), true, InitialWindow::Ready)
    };
    if let Ok(me) = env::current_exe() {
        platform::delete_self_later(&me);
    }
    code
}

fn fail(message: &str) -> ExitCode {
    eprintln!("{APP} Setup failed. {message}");
    ExitCode::FAILURE
}

/// Whether Cancel stays enabled immediately after clicking the primary action.
/// Only versioned installs have a cancellable pre-commit wait/stage phase;
/// flat installs and removals start irreversible work immediately and must
/// disable Cancel synchronously in the click event.
fn initial_can_cancel_on_go(uninstall: bool, versioned: bool) -> bool {
    !uninstall && versioned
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

    match initial {
        InitialWindow::Ready => {}
        InitialWindow::InstalledWithNotice(notice) => {
            ui.set_notice(notice.into());
            ui.set_phase(Phase::Done);
        }
        InitialWindow::Failed(Error::AppOpen) => {
            ui.set_app_open(true);
            ui.set_phase(Phase::Failed);
        }
        InitialWindow::Failed(Error::Other(message)) => {
            ui.set_detail(message.into());
            ui.set_phase(Phase::Failed);
        }
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let paths = app_paths();

    let weak = ui.as_weak();
    ui.on_drag(move || {
        if let Some(ui) = weak.upgrade() {
            platform::drag_window(ui.window());
        }
    });

    let weak = ui.as_weak();
    let target_dir = dir.clone();
    let cancel_go = cancel.clone();
    let paths_go = paths.clone();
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
        cancel_go.store(false, Ordering::Release);
        ui.set_phase(Phase::Busy);
        // Disable Cancel synchronously in the click event before any
        // irreversible operation (flat install or removal); only versioned
        // install has a genuinely cancellable pre-commit phase.
        ui.set_can_cancel(initial_can_cancel_on_go(uninstall, is_versioned()));
        ui.set_app_open(false);
        ui.set_detail("".into());
        ui.set_notice("".into());
        ui.set_progress(-1.0);
        let weak = weak.clone();
        let target = target_dir.clone();
        let cancel_worker = cancel_go.clone();
        let paths_worker = paths_go.clone();
        std::thread::spawn(move || {
            let result: Result<Option<String>, Error> = if uninstall {
                match flat_layout() {
                    Ok(layout) => remove_flat(&layout, None).map(|()| None),
                    Err(e) => Err(Error::Other(e)),
                }
            } else if is_versioned() {
                let mut prev = (String::new(), true);
                let weak_prog = weak.clone();
                versioned::run_bounded(
                    &paths_worker,
                    &target,
                    PAYLOAD,
                    PAYLOAD_SUBDIR,
                    VERSION,
                    UNINSTALLER_NAME,
                    &cancel_worker,
                    true,
                    None,
                    register_installed,
                    move |msg, can_cancel| {
                        if prev.0 == msg && prev.1 == can_cancel {
                            return;
                        }
                        prev = (msg.to_owned(), can_cancel);
                        let text = prev.0.clone();
                        let _ = weak_prog.upgrade_in_event_loop(move |ui| {
                            ui.set_progress_text(text.into());
                            ui.set_can_cancel(can_cancel);
                        });
                    },
                )
                .map_err(Error::Other)
            } else {
                match flat_layout() {
                    Ok(layout) => install_flat(&layout),
                    Err(e) => Err(Error::Other(e)),
                }
            };
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_can_cancel(true);
                ui.set_progress(1.0);
                match result {
                    Ok(notice) => {
                        ui.set_confirm(false);
                        if let Some(notice) = notice {
                            let text = if is_versioned() {
                                format!(
                                    "Installed for this user. Your existing data and settings were left untouched. {notice} Open {APP} from its folder: {}",
                                    target_exe(&target).display()
                                )
                            } else {
                                notice
                            };
                            ui.set_notice(text.into());
                        } else if is_versioned() {
                            ui.set_detail(
                                "Installed for this user. Your existing mail and settings were left untouched."
                                    .into(),
                            );
                        }
                        ui.set_phase(Phase::Done);
                    }
                    Err(Error::Other(ref msg)) if msg == CANCELLED => {
                        let _ = slint::quit_event_loop();
                    }
                    Err(Error::AppOpen) => {
                        ui.set_confirm(false);
                        ui.set_app_open(true);
                        ui.set_phase(Phase::Failed);
                    }
                    Err(Error::Other(message)) => {
                        ui.set_confirm(false);
                        let rtl = ui.get_rtl();
                        let full = format!("{message}{}", advice(&message, rtl));
                        ui.set_detail(full.into());
                        ui.set_phase(Phase::Failed);
                    }
                }
            });
        });
    });

    let weak = ui.as_weak();
    let exe = target_exe(&dir);
    let open_dir = dir.clone();
    ui.on_open_app(move || {
        let launch_res = platform::safe_launch_working_dir(&open_dir).and_then(|cwd| {
            let mut command = Command::new(&exe);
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
                    ui.set_notice(format!("Unable to open {APP}: {e}").into());
                    ui.set_phase(Phase::Done);
                }
            }
        }
    });

    let weak = ui.as_weak();
    let cancel_quit = cancel.clone();
    ui.on_quit(move || {
        if let Some(ui) = weak.upgrade() {
            if ui.get_phase() != Phase::Busy {
                let _ = slint::quit_event_loop();
            } else if ui.get_can_cancel() {
                cancel_quit.store(true, Ordering::Release);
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
        return fail(&e.to_string());
    }
    if ui.get_phase() == Phase::Failed {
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
    fn cancel_is_disabled_synchronously_on_flat_install_and_removal() {
        assert!(!initial_can_cancel_on_go(false, false));
        assert!(!initial_can_cancel_on_go(true, false));
        assert!(!initial_can_cancel_on_go(true, true));
        assert!(initial_can_cancel_on_go(false, true));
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
    fn layout_assertions_v1_to_v5_en_and_ar() {
        let (ui, win) = new_test_ui(520, 380);
        ui.set_compact(false);
        ui.set_dark(true);
        ui.set_app("Jadawel".into());
        ui.set_app_ar("جداول".into());
        ui.set_version("0.1.8".into());
        ui.set_location(r"C:\Users\Name\AppData\Local\Programs\Jadawel".into());

        // --- English (LTR) ---
        ui.set_rtl(false);
        let _ = render_frame(&win, 520, 380, 1.0);

        let header_w = ui.get_layout_header_width();
        let text_x = ui.get_layout_text_x();
        let text_w = ui.get_layout_text_width();
        let text_h = ui.get_layout_text_height();
        let text_content_h = ui.get_layout_text_content_height();
        let ctrl_x = ui.get_layout_controls_x();
        let ctrl_y = ui.get_layout_controls_y();
        let ctrl_w = ui.get_layout_controls_width();
        let ctrl_h = ui.get_layout_controls_height();
        let art_x = ui.get_layout_artwork_x();
        let art_y = ui.get_layout_artwork_y();
        let art_w = ui.get_layout_artwork_width();
        let footer_w = ui.get_layout_footer_width();
        let note_x = ui.get_layout_footer_note_x();
        let note_w = ui.get_layout_footer_note_width();
        let btns_x = ui.get_layout_footer_buttons_x();
        let btns_w = ui.get_layout_footer_buttons_width();
        let label_bottom = ui.get_layout_card_label_bottom();
        let path_top = ui.get_layout_card_path_top();

        // V1 (LTR): footer note at start edge, Cancel/Install pinned at trailing right edge.
        assert!(
            note_x <= 1.0,
            "EN footer note should be at start edge, got x={note_x}"
        );
        assert!(
            (footer_w - (btns_x + btns_w)).abs() <= 1.5,
            "EN footer buttons must be pinned to trailing edge: footer_w={footer_w}, btns_x={btns_x}, btns_w={btns_w}"
        );
        assert!(
            note_x + note_w + 8.0 <= btns_x,
            "EN footer note and buttons must not overlap: note_end={}, btns_x={btns_x}",
            note_x + note_w
        );

        // V2 (LTR): version pill + globe pinned at fixed trailing edge, clear of artwork.
        let ctrl_right_en = ctrl_x + ctrl_w;
        assert!(
            (ctrl_right_en - (header_w - 16.0)).abs() <= 1.5,
            "EN header controls must be pinned 16px from right edge: ctrl_right={ctrl_right_en}, header_w={header_w}"
        );
        assert!(
            ctrl_y + ctrl_h <= art_y,
            "EN header controls must sit clear above artwork: ctrl_bottom={}, art_y={art_y}",
            ctrl_y + ctrl_h
        );
        // Fixed trailing position does not shift when app name changes length.
        ui.set_app("Shara2e7".into());
        let _ = render_frame(&win, 520, 380, 1.0);
        let ctrl_right_en_long = ui.get_layout_controls_x() + ui.get_layout_controls_width();
        assert!(
            (ctrl_right_en - ctrl_right_en_long).abs() <= 0.5,
            "EN header controls trailing anchor shifted across app names: {ctrl_right_en} vs {ctrl_right_en_long}"
        );

        // V3 & V4 (LTR): artwork on right half, strictly disjoint from text box.
        assert!(
            art_w > 0.0 && art_x > header_w / 2.0,
            "EN artwork should be on right half, got x={art_x}, w={art_w}"
        );
        assert!(
            text_x + text_w + 8.0 <= art_x,
            "EN header text must not overlap artwork: text_end={}, art_x={art_x}",
            text_x + text_w
        );
        assert!(
            text_x + text_w + 8.0 <= ctrl_x,
            "EN header text must not overlap controls: text_end={}, ctrl_x={ctrl_x}",
            text_x + text_w
        );
        assert!(
            text_content_h <= text_h,
            "EN header text must fit inside header text box: content_h={text_content_h}, box_h={text_h}"
        );

        // V5: tight, even gap between location label and path input box.
        let gap = path_top - label_bottom;
        assert!(
            (4.0..=10.0).contains(&gap),
            "install card label-to-path gap should be tight (4..=10px), got {gap}px"
        );

        // --- Arabic (RTL) ---
        ui.set_rtl(true);
        let _ = render_frame(&win, 520, 380, 1.0);

        let text_x_ar = ui.get_layout_text_x();
        let text_w_ar = ui.get_layout_text_width();
        let text_h_ar = ui.get_layout_text_height();
        let text_content_h_ar = ui.get_layout_text_content_height();
        let ctrl_x_ar = ui.get_layout_controls_x();
        let ctrl_y_ar = ui.get_layout_controls_y();
        let ctrl_w_ar = ui.get_layout_controls_width();
        let ctrl_h_ar = ui.get_layout_controls_height();
        let art_x_ar = ui.get_layout_artwork_x();
        let art_y_ar = ui.get_layout_artwork_y();
        let art_w_ar = ui.get_layout_artwork_width();
        let footer_w_ar = ui.get_layout_footer_width();
        let note_x_ar = ui.get_layout_footer_note_x();
        let note_w_ar = ui.get_layout_footer_note_width();
        let btns_x_ar = ui.get_layout_footer_buttons_x();
        let btns_w_ar = ui.get_layout_footer_buttons_width();

        // V1 (RTL): footer note at right start edge, Cancel/Install pinned at left trailing edge.
        assert!(
            btns_x_ar <= 1.5,
            "AR footer buttons must be pinned to left trailing edge, got x={btns_x_ar}"
        );
        assert!(
            (footer_w_ar - (note_x_ar + note_w_ar)).abs() <= 1.5,
            "AR footer note must be at right start edge: footer_w={footer_w_ar}, note_end={}",
            note_x_ar + note_w_ar
        );
        assert!(
            btns_x_ar + btns_w_ar + 8.0 <= note_x_ar,
            "AR footer buttons and note must not overlap: btns_end={}, note_x={note_x_ar}",
            btns_x_ar + btns_w_ar
        );

        // V2 (RTL): version pill + globe pinned 16px from left trailing edge, clear of artwork.
        assert!(
            (ctrl_x_ar - 16.0).abs() <= 1.5,
            "AR header controls must be pinned 16px from left edge, got x={ctrl_x_ar}"
        );
        assert!(
            ctrl_y_ar + ctrl_h_ar <= art_y_ar,
            "AR header controls must sit clear above artwork: ctrl_bottom={}, art_y={art_y_ar}",
            ctrl_y_ar + ctrl_h_ar
        );

        // V3 (RTL): artwork moves to opposite (left) half in Arabic.
        assert!(
            art_x_ar + art_w_ar < header_w / 2.0,
            "AR artwork must move to left half: art_end={}, half={}",
            art_x_ar + art_w_ar,
            header_w / 2.0
        );

        // V4 (RTL): artwork and controls strictly clear of Arabic logo + text.
        assert!(
            text_x_ar + text_w_ar <= header_w,
            "AR header text must stay inside header bounds"
        );
        assert!(
            art_x_ar + art_w_ar + 8.0 <= text_x_ar,
            "AR artwork must not overlap header text: art_end={}, text_x={text_x_ar}",
            art_x_ar + art_w_ar
        );
        assert!(
            ctrl_x_ar + ctrl_w_ar + 8.0 <= text_x_ar,
            "AR controls must not overlap header text: ctrl_end={}, text_x={text_x_ar}",
            ctrl_x_ar + ctrl_w_ar
        );
        assert!(
            text_content_h_ar <= text_h_ar,
            "AR header text must fit inside header text box: content_h={text_content_h_ar}, box_h={text_h_ar}"
        );
    }

    /// U7: Verify actual rendered header background pixels behind the text area
    /// achieve WCAG AA (>= 4.5:1) contrast with the app's heading and tagline
    /// text colors in light & dark, English & Arabic — proving artwork never
    /// bleeds behind the text and rendered contrast holds.
    #[cfg(maktab_default_setup_window)]
    #[test]
    fn rendered_header_contrast_meets_wcag_aa_in_en_and_ar() {
        let (ui, win) = new_test_ui(520, 380);
        ui.set_compact(false);
        ui.set_app("".into());
        ui.set_app_ar("".into());
        ui.set_version(VERSION.into());
        let preset =
            theme::preset_for(env!("MAKTAB_SETUP_BRAND")).unwrap_or_else(theme::default_preset);
        let palette = theme::derive_palette(theme::Rgb::parse_hex(preset.accent_hex).unwrap());

        for (dark, mode) in [(false, palette.light), (true, palette.dark)] {
            for rtl in [false, true] {
                ui.set_dark(dark);
                ui.set_rtl(rtl);
                let pixels = render_frame(&win, 520, 380, 1.0);
                let x0 = (ui.get_layout_text_x().round() as usize).min(519);
                let x1 = ((ui.get_layout_text_x() + ui.get_layout_text_width()).round() as usize)
                    .min(520);
                for sample_y in [12usize, 84usize] {
                    for x in (x0..x1).step_by(6) {
                        let px = pixels[sample_y * 520 + x];
                        let rendered_bg = theme::Rgb::new(px.r, px.g, px.b);
                        let text_ratio = mode.text.contrast_ratio(rendered_bg);
                        let muted_ratio = mode.text_muted.contrast_ratio(rendered_bg);
                        assert!(
                            text_ratio >= theme::WCAG_AA_TEXT,
                            "dark={dark} rtl={rtl} at ({x},{sample_y}): heading contrast {text_ratio:.2} < 4.5 against rendered pixel {rendered_bg}"
                        );
                        assert!(
                            muted_ratio >= theme::WCAG_AA_TEXT,
                            "dark={dark} rtl={rtl} at ({x},{sample_y}): tagline contrast {muted_ratio:.2} < 4.5 against rendered pixel {rendered_bg}"
                        );
                    }
                }
            }
        }
    }

    #[cfg(not(maktab_default_setup_window))]
    #[test]
    fn bareed_window_supports_arabic_and_keyboard_while_preserving_english() {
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

        // U3: Verify keyboard Tab + Space operation on Bareed's full window.
        ui.set_phase(Phase::Ready);
        ui.set_updating(false);
        ui.set_rtl(false);
        let _ = render_frame(&win, 540, 380, 1.0);
        let quit_hits = Arc::new(AtomicBool::new(false));
        let quit_flag = quit_hits.clone();
        ui.on_quit(move || quit_flag.store(true, Ordering::Release));
        win.dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Tab.into(),
        });
        win.dispatch_event(slint::platform::WindowEvent::KeyReleased {
            text: slint::platform::Key::Tab.into(),
        });
        win.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: " ".into() });
        win.dispatch_event(slint::platform::WindowEvent::KeyReleased { text: " ".into() });
        assert!(
            quit_hits.load(Ordering::Acquire),
            "Tab + Space must activate Bareed's Close button via keyboard"
        );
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

        let render_scaled = |name: &str, logical_w: u32, logical_h: u32, scale: f32| {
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
        };
        let render = |name: &str, w: u32, h: u32| render_scaled(name, w, h, 1.0);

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
                "installed-en-light",
                false,
                false,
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
            ui.set_compact(compact);
            ui.set_rtl(rtl);
            ui.set_dark(dark);
            ui.set_uninstall(uninstall);
            ui.set_updating(updating);
            ui.set_confirm(false);
            ui.set_notice("".into());
            ui.set_app_open(phase == Phase::Failed);
            ui.set_detail(if phase == Phase::Failed {
                "Windows refused access (os error 5).".into()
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
                render(name, 340, 112);
            } else {
                render(name, full_w, full_h);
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

                // Update confirmation state
                ui.set_updating(true);
                ui.set_confirm(true);
                ui.set_notice("".into());
                ui.set_detail(
                    "Bareed is open. Setup will close it to finish, so save your work in Bareed first."
                        .into(),
                );
                ui.set_phase(Phase::Ready);
                render(&format!("confirm-en-{suffix}"), full_w, full_h);

                // Error state with Copy button
                ui.set_updating(false);
                ui.set_confirm(false);
                ui.set_notice("".into());
                ui.set_detail("Windows refused access to that folder (os error 5).".into());
                ui.set_phase(Phase::Failed);
                render(&format!("error-en-{suffix}"), full_w, full_h);

                // Finished with notice + Copy button
                ui.set_detail("".into());
                ui.set_notice(
                    "Installed for this user. Start menu shortcut could not be written.".into(),
                );
                ui.set_phase(Phase::Done);
                render(&format!("notice-en-{suffix}"), full_w, full_h);

                // Finished cleanly
                ui.set_notice("".into());
                ui.set_detail(
                    "Installed for this user. Your existing mail and settings were left untouched."
                        .into(),
                );
                ui.set_phase(Phase::Done);
                render(&format!("finished-en-{suffix}"), full_w, full_h);

                // High-DPI ready install states (125%, 150%, 200%)
                ui.set_detail("".into());
                ui.set_notice("".into());
                ui.set_phase(Phase::Ready);
                for (scale, pct) in [(1.25f32, "125"), (1.5f32, "150"), (2.0f32, "200")] {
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
        let output = Command::new(&copy)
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
            Command::new(image)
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
        let child = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "versioned::tests::abrupt_exit_during_swap_restores_managed_app",
            ])
            .env("BAREED_TEST_SWAP_ROOT", root)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let reason = worker_result(child).unwrap_err();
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
                desktop.try_wait().unwrap().is_none(),
                "restored desktop exited early"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(matches!(
            paths.lock(&dir).unwrap().try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
    }
}
