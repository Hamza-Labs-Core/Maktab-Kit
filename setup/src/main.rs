// SPDX-License-Identifier: MPL-2.0
//! The suite's per-user Windows setup program, and its uninstaller.
//!
//! Setup (built with a payload):
//!   `<App>Setup.exe`               the window: Install or Update, then Open
//!   `<App>Setup.exe --quiet`       install without a window; exit code 1 on failure
//!
//! Uninstaller (built without one, installed as `uninstall.exe`):
//!   `uninstall.exe`                the window: Remove
//!   `uninstall.exe --quiet`        remove without a window; exit code 1 on failure
//!
//! Both take `--lang=ar` or `--lang=en`; otherwise they follow Windows.
//! The app goes to `%LOCALAPPDATA%\Programs\<App>\<App>.exe`, with a Start
//! menu shortcut and an Installed apps entry, all for the current user only.
//! The user's documents and the app's settings are never touched.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod install;
#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(windows), path = "other.rs")]
mod platform;

use install::{Error, Layout};
use slint::ComponentHandle;
use std::{
    env,
    ffi::OsString,
    process::{Command, ExitCode},
};

slint::include_modules!();

const APP: &str = env!("MAKTAB_SETUP_APP");
const APP_AR: &str = env!("MAKTAB_SETUP_APP_AR");
const VERSION: &str = env!("MAKTAB_SETUP_VERSION");
const URL: &str = env!("MAKTAB_SETUP_URL");
/// The app folder as a .tgz; empty in the uninstaller.
const PAYLOAD: &[u8] = include_bytes!(env!("MAKTAB_SETUP_PAYLOAD_FILE"));

/// The command line, parsed.
#[derive(Debug, Default, PartialEq)]
struct Args {
    quiet: bool,
    /// Some(true) for Arabic, Some(false) for English.
    arabic: Option<bool>,
    /// The uninstaller's temporary copy, started by the installed one,
    /// which has this process id.
    worker: Option<u32>,
    /// Optional parent app process id to wait for before swapping the
    /// installation during an in-app self-update.
    wait_pid: Option<u32>,
    /// After a quiet install succeeds, relaunch the installed app; if the
    /// quiet install fails (for example another instance is open), open the
    /// setup window showing the error so the failure is never invisible.
    relaunch: bool,
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Args, String> {
    let mut parsed = Args::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--quiet" | "/quiet" | "/S") => parsed.quiet = true,
            Some("--relaunch") => parsed.relaunch = true,
            Some("--lang=ar") => parsed.arabic = Some(true),
            Some("--lang=en") => parsed.arabic = Some(false),
            Some("--uninstall-worker") => {
                let pid = args.next().and_then(|p| p.to_str()?.parse().ok());
                parsed.worker = Some(pid.ok_or("--uninstall-worker needs a process id")?);
            }
            Some("--wait-pid") => {
                let pid = args.next().and_then(|p| p.to_str()?.parse().ok());
                parsed.wait_pid = Some(pid.ok_or("--wait-pid needs a process id")?);
            }
            _ => return Err(format!("Unknown option {}", arg.to_string_lossy())),
        }
    }
    Ok(parsed)
}

fn layout() -> Result<Layout, String> {
    Ok(Layout {
        base: platform::programs()?,
        app: APP.into(),
    })
}

/// Install, then write the shortcut and the Installed apps entry. The app
/// is installed even if those fail; their error comes back as a notice.
fn install(layout: &Layout) -> Result<Option<String>, Error> {
    install::install(layout, PAYLOAD)?;
    let (dir, exe, icon, uninstaller) = (
        layout.dir(),
        layout.exe(),
        layout.icon(),
        layout.uninstaller(),
    );
    let entry = platform::Entry {
        app: APP,
        arabic: APP_AR,
        version: VERSION,
        url: URL,
        dir: &dir,
        exe: &exe,
        icon: &icon,
        uninstaller: &uninstaller,
        size_kib: install::size_kib(&dir),
    };
    Ok(platform::register(&entry).err())
}

enum InitialWindow {
    Ready,
    Failed(Error),
    InstalledWithNotice(String),
}
/// Remove the app's folder, then its shortcut and Installed apps entry.
fn remove(layout: &Layout, checked: Option<install::Checked>) -> Result<(), Error> {
    install::remove(layout, checked)?;
    platform::unregister(APP).map_err(Error::Other)
}

fn main() -> ExitCode {
    let args = match parse(env::args_os().skip(1)) {
        Ok(args) => args,
        Err(e) => return fail(&e),
    };
    let layout = match layout() {
        Ok(layout) => layout,
        Err(e) => return fail(&e),
    };
    if PAYLOAD.is_empty() {
        uninstaller(&args, &layout)
    } else if args.quiet {
        if let Some(pid) = args.wait_pid {
            platform::wait_for(pid, 15);
        }
        match install(&layout) {
            Ok(notice) => {
                if let Some(ref notice) = notice {
                    eprintln!("{APP} installed. {notice}");
                }
                if args.relaunch {
                    let exe = layout.exe();
                    let launch_res =
                        platform::safe_launch_working_dir(&layout.dir()).and_then(|cwd| {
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
                            &args,
                            layout,
                            false,
                            InitialWindow::InstalledWithNotice(message),
                        );
                    }
                }
                ExitCode::SUCCESS
            }
            Err(e) if args.relaunch => window(&args, layout, false, InitialWindow::Failed(e)),
            Err(e) => fail(&e.to_string()),
        }
    } else {
        window(&args, layout, false, InitialWindow::Ready)
    }
}

/// A quiet uninstall reports how the removal went, so it removes in this
/// process instead of handing over to a detached copy. Windows lets a running
/// program be renamed on its own volume, so it first moves itself out of the
/// folder it removes, to the temporary folder. None if it cannot: the caller
/// then hands over as the window does.
fn remove_quietly(layout: &Layout) -> Option<ExitCode> {
    let me = env::current_exe().ok()?;
    if let Some(cwd) = platform::working_dir(&layout.dir()) {
        let _ = env::set_current_dir(cwd);
    }
    let inside = match (me.canonicalize(), layout.dir().canonicalize()) {
        (Ok(me), Ok(dir)) => me.starts_with(dir),
        _ => false,
    };
    // Check the folder before moving out of it: a partial install that has
    // only this uninstaller would no longer look like the app afterwards.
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
    let result = remove(layout, checked);
    if let Some((me, parked)) = parked {
        if result.is_err() && layout.dir().is_dir() {
            // Still installed: put the uninstaller back for Installed apps.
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
        // Running from the folder it removes: hand over to a copy in the
        // temporary folder, which waits for this process to exit.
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
        match remove(layout, None) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&e.to_string()),
        }
    } else {
        window(args, layout.clone(), true, InitialWindow::Ready)
    };
    if let Ok(me) = env::current_exe() {
        platform::delete_self_later(&me);
    }
    code
}

fn fail(message: &str) -> ExitCode {
    eprintln!("{APP} setup failed. {message}");
    ExitCode::FAILURE
}

fn window(args: &Args, layout: Layout, uninstall: bool, initial: InitialWindow) -> ExitCode {
    let ui = match Setup::new() {
        Ok(ui) => ui,
        Err(e) => return fail(&e.to_string()),
    };
    let tokens = ui.global::<Tokens>();
    tokens.set_rtl(args.arabic.unwrap_or_else(platform::arabic));
    tokens.set_dark(platform::dark());
    ui.set_uninstall(uninstall);
    ui.set_updating(layout.installed());
    ui.set_app(APP.into());
    ui.set_app_ar(APP_AR.into());
    ui.set_version(VERSION.into());
    ui.set_location(layout.dir().display().to_string().into());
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

    let weak = ui.as_weak();
    let target = layout.clone();
    ui.on_go(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_phase() == Phase::Busy {
            return;
        }
        ui.set_phase(Phase::Busy);
        ui.set_app_open(false);
        ui.set_detail("".into());
        ui.set_notice("".into());
        let weak = weak.clone();
        let target = target.clone();
        std::thread::spawn(move || {
            let result = if uninstall {
                remove(&target, None).map(|()| None)
            } else {
                install(&target)
            };
            let _ = weak.upgrade_in_event_loop(move |ui| match result {
                Ok(notice) => {
                    ui.set_notice(notice.unwrap_or_default().into());
                    ui.set_phase(Phase::Done);
                }
                Err(Error::AppOpen) => {
                    ui.set_app_open(true);
                    ui.set_phase(Phase::Failed);
                }
                Err(Error::Other(message)) => {
                    ui.set_detail(message.into());
                    ui.set_phase(Phase::Failed);
                }
            });
        });
    });
    let weak = ui.as_weak();
    let exe = layout.exe();
    let dir = layout.dir();
    ui.on_open_app(move || {
        let launch_res = platform::safe_launch_working_dir(&dir).and_then(|cwd| {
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
    ui.on_quit(move || {
        if weak
            .upgrade()
            .is_some_and(|ui| ui.get_phase() != Phase::Busy)
        {
            let _ = slint::quit_event_loop();
        }
    });
    // Closing the window mid-install would leave the swap half done.
    let weak = ui.as_weak();
    ui.window()
        .on_close_requested(move || match weak.upgrade() {
            Some(ui) if ui.get_phase() == Phase::Busy => {
                slint::CloseRequestResponse::KeepWindowShown
            }
            _ => slint::CloseRequestResponse::HideWindow,
        });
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
                worker: None,
                wait_pid: None,
                relaunch: false,
            }
        );
        assert_eq!(
            args(&["--quiet", "--lang=en", "--wait-pid", "1234", "--relaunch"]).unwrap(),
            Args {
                quiet: true,
                arabic: Some(false),
                worker: None,
                wait_pid: Some(1234),
                relaunch: true,
            }
        );
        assert_eq!(
            args(&["--uninstall-worker", "42", "--lang=en"]).unwrap(),
            Args {
                quiet: false,
                arabic: Some(false),
                worker: Some(42),
                wait_pid: None,
                relaunch: false,
            }
        );
        assert!(args(&["--uninstall-worker"]).is_err());
        assert!(args(&["--uninstall-worker", "x"]).is_err());
        assert!(args(&["--wait-pid"]).is_err());
        assert!(args(&["--wait-pid", "abc"]).is_err());
        assert!(args(&["--bogus"]).is_err());
    }

    #[test]
    fn the_window_builds_in_both_languages() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Setup::new().unwrap();
        ui.set_app("Demo".into());
        ui.set_app_ar("تجربة".into());
        ui.global::<Tokens>().set_rtl(true);
        assert_eq!(ui.get_heading(), "تثبيت تجربة");
        ui.global::<Tokens>().set_rtl(false);
        ui.set_updating(true);
        assert_eq!(ui.get_heading(), "Update Demo");
        ui.set_uninstall(true);
        ui.set_phase(Phase::Done);
        assert_eq!(ui.get_heading(), "Demo was removed");
        ui.set_phase(Phase::Failed);
        ui.set_app_open(true);
        assert_eq!(ui.get_status(), "Demo is open. Close it, then try again.");
    }

    /// Render the window's states as PNG files into $MAKTAB_SETUP_SCREENSHOTS:
    /// `cargo test -p maktab-setup -- --ignored --exact tests::screenshots`.
    #[test]
    #[ignore = "writes PNG files; run on its own"]
    fn screenshots() {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        use slint::platform::{Platform, PlatformError, WindowAdapter};
        use std::rc::Rc;
        struct Headless(Rc<MinimalSoftwareWindow>);
        impl Platform for Headless {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(self.0.clone())
            }
        }
        let folder = std::path::PathBuf::from(
            env::var_os("MAKTAB_SETUP_SCREENSHOTS").unwrap_or_else(|| "screenshots".into()),
        );
        std::fs::create_dir_all(&folder).unwrap();
        let (width, height) = (520, 330);
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Headless(window.clone()))).unwrap();
        window.set_size(slint::PhysicalSize::new(width, height));
        let ui = Setup::new().unwrap();
        ui.show().unwrap();
        ui.set_app(APP.into());
        ui.set_app_ar(APP_AR.into());
        ui.set_version(VERSION.into());
        ui.set_location(r"C:\Users\Name\AppData\Local\Programs\App".into());
        let shots: [(&str, bool, bool, bool, Phase); 6] = [
            ("install-en-dark", false, true, false, Phase::Ready),
            ("install-ar-dark", true, true, false, Phase::Ready),
            ("installed-en-light", false, false, false, Phase::Done),
            ("open-ar-light", true, false, false, Phase::Failed),
            ("uninstall-en-light", false, false, true, Phase::Ready),
            ("uninstall-ar-dark", true, true, true, Phase::Ready),
        ];
        for (name, rtl, dark, uninstall, phase) in shots {
            let tokens = ui.global::<Tokens>();
            tokens.set_rtl(rtl);
            tokens.set_dark(dark);
            ui.set_uninstall(uninstall);
            ui.set_app_open(phase == Phase::Failed);
            ui.set_phase(phase);
            slint::platform::update_timers_and_animations();
            let mut pixels = vec![slint::Rgb8Pixel::default(); (width * height) as usize];
            window.request_redraw();
            window.draw_if_needed(|renderer| {
                renderer.render(&mut pixels, width as usize);
            });
            let file = std::fs::File::create(folder.join(format!("{name}.png"))).unwrap();
            let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&bytes)
                .unwrap();
        }
    }
}
