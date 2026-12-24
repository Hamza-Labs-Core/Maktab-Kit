// SPDX-License-Identifier: MPL-2.0
//! Maktab Setup puts itself on the computer, like the apps it installs:
//! `%LOCALAPPDATA%\Programs\Maktab\current\Maktab.exe`, a Start menu entry and
//! a row in Installed apps. The downloaded file does this and then opens the
//! installed copy. If anything fails it opens its own window instead, so the
//! apps can always be installed.
use crate::{
    CliArgs, SetupNotice, SuiteSetup, UiSnapshot,
    catalog::SUITE_VERSION,
    engine::{PresentationPhase, SuiteExitCode, default_log_path, log_suite_event},
    platform::{self, SingleInstanceLock},
};
use maktab_install::{
    install::size_kib,
    platform::{Entry, is_registered, register},
    versioned::{self, VersionedError},
};
use maktab_kit::update::{
    closing::CancelGate,
    command_without_console,
    install_paths::{AppPaths, FileLock, InstallLayout, plain},
    status::Lang,
    uninstall::sweep_workers,
};
use semver::Version;
use slint::ComponentHandle;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Child, ExitCode, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const APP: &str = "Maktab";
const APP_AR: &str = "مكتب";
const URL: &str = "https://maktab.hamzalabs.dev";
const REGISTRY_KEY: &str = "HamzaLabs.Maktab";
const UNINSTALLER_NAME: &str = "uninstall.exe";
/// One download at a time puts itself on the computer.
const INSTALLING: &str = r"Local\MaktabSetup-SelfInstall";
/// Empty in a build without an uninstaller, which never installs itself.
const UNINSTALLER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/uninstall.exe"));

/// What the program does next.
pub enum Next {
    /// Open the window. The installed copy also gets its [`Installed`].
    Window(Option<Installed>),
    Exit(ExitCode),
}

/// The running installed copy. While it lives no setup replaces its files.
pub struct Installed {
    paths: AppPaths,
    dir: PathBuf,
    _lock: FileLock,
}

impl Installed {
    /// Whether a newer download or the uninstaller asks this window to close.
    fn asked_to_close(&self) -> bool {
        let request = self.paths.quit_request(&self.dir);
        plain(&request, false)
            && fs::File::open(request)
                .is_ok_and(|f| matches!(f.try_lock_shared(), Err(fs::TryLockError::WouldBlock)))
    }

    /// Closes the window when asked, but not in the middle of an install, and
    /// only if `make_way` agrees.
    pub fn close_when_asked(
        self,
        ui: &SuiteSetup,
        snapshot: Arc<Mutex<UiSnapshot>>,
        make_way: impl Fn() -> bool + 'static,
    ) -> slint::Timer {
        let timer = slint::Timer::default();
        let weak = ui.as_weak();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(200),
            move || {
                if weak.upgrade().is_some()
                    && self.asked_to_close()
                    && snapshot.try_lock().is_ok_and(|snap| is_idle(&snap))
                    && make_way()
                {
                    let _ = slint::quit_event_loop();
                }
            },
        );
        timer
    }
}

/// Whether nothing is being installed, so the window may close by itself.
pub fn is_idle(snap: &UiSnapshot) -> bool {
    !matches!(
        snap.presentation(Lang::En).phase,
        PresentationPhase::Running | PresentationPhase::OpenApp | PresentationPhase::UnknownVersion
    )
}

/// Where this program installs itself, and what it puts there.
struct Home {
    paths: AppPaths,
    dir: PathBuf,
    version: Version,
    program: PathBuf,
    uninstaller: &'static [u8],
}

impl Home {
    fn system() -> Option<Self> {
        if UNINSTALLER.is_empty() {
            return None;
        }
        let paths = AppPaths::new(APP, InstallLayout::Versioned);
        Some(Self {
            dir: paths.destination().ok()?,
            paths,
            version: SUITE_VERSION.parse().ok()?,
            program: env::current_exe().ok()?,
            uninstaller: UNINSTALLER,
        })
    }

    /// Whether the installed copy is this version or a newer one.
    fn is_current(&self) -> bool {
        self.paths
            .managed_version(&self.dir)
            .is_ok_and(|installed| installed >= self.version)
    }

    fn payload(&self) -> std::io::Result<Vec<u8>> {
        let program = fs::read(&self.program)?;
        let version = self.version.to_string();
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::none(),
        ));
        for (name, bytes) in [
            (format!("{APP}.exe"), program.as_slice()),
            (UNINSTALLER_NAME.into(), self.uninstaller),
            (format!(".{}-version", self.paths.stem), version.as_bytes()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            tar.append_data(&mut header, format!("app/{name}"), bytes)?;
        }
        tar.into_inner()?.finish()
    }

    /// Asks an open installed copy to close, waits for it, and takes its place.
    /// Returns what could not be done around it, such as the Start menu entry.
    fn install(
        &self,
        gate: &CancelGate,
        register: impl FnOnce(&Path) -> Option<String>,
        notify: impl FnMut(&str, bool),
    ) -> Result<Option<String>, VersionedError> {
        let payload = self
            .payload()
            .map_err(|e| VersionedError::Other(e.to_string()))?;
        versioned::run_bounded_typed(
            &self.paths,
            &self.dir,
            &payload,
            "app",
            &self.version.to_string(),
            UNINSTALLER_NAME,
            gate,
            true,
            None,
            register,
            notify,
        )
    }

    /// Puts back a missing or outdated Start menu entry or Installed apps row
    /// of the copy that is there, which may be newer than this download.
    fn repair(
        &self,
        registered: impl FnOnce(&str) -> bool,
        register: impl FnOnce(&Path, &str) -> Option<String>,
    ) -> Option<String> {
        // Whoever holds it is updating or removing the copy.
        let lock = self.paths.lock(&self.dir).ok()?;
        lock.try_lock_shared().ok()?;
        let _lock = FileLock::new(lock);
        let version = self.paths.managed_version(&self.dir).ok()?.to_string();
        if registered(&version) {
            return None;
        }
        register(&self.dir, &version)
    }

    fn is_registered(&self, version: &str) -> bool {
        let location = self.dir.parent().unwrap_or(&self.dir);
        is_registered(APP, REGISTRY_KEY, location, version)
    }

    fn register(&self, dir: &Path, version: &str) -> Option<String> {
        register(&Entry {
            app: APP,
            arabic: APP_AR,
            version,
            url: URL,
            registry_key: REGISTRY_KEY,
            install_location: dir.parent().unwrap_or(dir),
            dir,
            exe: &self.paths.executable(dir),
            icon: &dir.join(format!("{APP}.ico")),
            uninstaller: &dir.join(UNINSTALLER_NAME),
            size_kib: size_kib(dir),
        })
        .err()
    }

    /// Opens the installed copy with the same options, or brings its open
    /// window forward. `false` when it does not start.
    fn open(&self) -> bool {
        let mut command = command_without_console(self.paths.executable(&self.dir));
        command
            .args(env::args_os().skip(1))
            .current_dir(platform::safe_working_dir(&self.dir))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match command.spawn() {
            Ok(mut child) => {
                platform::let_come_forward(child.id());
                is_open(&mut child, Duration::from_secs(30), platform::has_window)
            }
            Err(e) => {
                log(&format!("the installed copy did not start: {e}"));
                false
            }
        }
    }
}

/// Waits for the window of the installed copy. The download stays until then,
/// so that the person never ends up without a window. A copy that ends well
/// has brought an open window forward. One that is only slow is left alone:
/// opening another window now would show two.
fn is_open(child: &mut Child, limit: Duration, has_window: impl Fn(u32) -> bool) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    log(&format!("the installed copy ended with {status}"));
                }
                return status.success();
            }
            Ok(None) if has_window(child.id()) => return true,
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return true,
        }
    }
    true
}

fn log(detail: &str) {
    log_suite_event(Some(&default_log_path()), "warn", "self-install", detail);
}

/// Before any window: open the installed copy, or become it first.
/// Not for `--quiet` runs, which never change anything but the apps.
pub fn start(cli: &CliArgs, lang: Lang) -> Next {
    let Some(home) = Home::system() else {
        return Next::Window(None);
    };
    match home.paths.installed_lock() {
        Ok(Some(lock)) => {
            sweep_workers(&format!("{APP}Uninstall-"));
            return Next::Window(Some(Installed {
                paths: home.paths,
                dir: home.dir,
                _lock: lock,
            }));
        }
        Ok(None) => {}
        // A setup is replacing this copy and opens the new one, or an
        // uninstall is removing it.
        Err(e) if home.paths.is_running(&home.dir) => {
            if cli.quiet {
                eprintln!("Maktab Setup: {e}");
                return Next::Exit(ExitCode::from(SuiteExitCode::Incomplete as u8));
            }
            platform::focus_existing_window();
            return Next::Exit(ExitCode::SUCCESS);
        }
        Err(e) => {
            log(&e.to_string());
            return Next::Window(None);
        }
    }
    if cli.quiet {
        return Next::Window(None);
    }
    // Another download has the turn. Its window comes after a second, or it
    // ends and this one goes on, which brings the installed window forward.
    let started = Instant::now();
    let _turn = loop {
        match SingleInstanceLock::acquire_named_mutex(INSTALLING) {
            Ok(Some(turn)) => break turn,
            Ok(None) if platform::focus_existing_window() => {
                return Next::Exit(ExitCode::SUCCESS);
            }
            Ok(None) if started.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(None) => {
                platform::notify_already_running(lang.is_rtl());
                return Next::Exit(ExitCode::SUCCESS);
            }
            Err(e) => {
                log(&e.to_string());
                return Next::Window(None);
            }
        }
    };
    if home.is_current() {
        if let Some(left) = home.repair(
            |version| home.is_registered(version),
            |dir, version| home.register(dir, version),
        ) {
            log(&left);
        }
        if home.open() {
            return Next::Exit(ExitCode::SUCCESS);
        }
    }
    // Only the installed copy can be asked to close, not the window of a
    // download or a quiet run. Say so, then show that window if there is one.
    if matches!(SingleInstanceLock::acquire_for_user(), Ok(None))
        && !home.paths.is_running(&home.dir)
    {
        platform::notify_already_running(lang.is_rtl());
        platform::focus_existing_window();
        return Next::Exit(ExitCode::SUCCESS);
    }
    match install_with_notice(&home, lang) {
        Ok(left) => {
            if let Some(left) = left {
                log(&left);
            }
            if home.open() {
                return Next::Exit(ExitCode::SUCCESS);
            }
        }
        Err(VersionedError::Cancelled) => {
            platform::focus_existing_window();
            return Next::Exit(ExitCode::from(SuiteExitCode::Cancelled as u8));
        }
        Err(e) => log(&e.to_string()),
    }
    Next::Window(None)
}

/// Installs while a small window waits to show itself: a normal first run is
/// over before it does.
fn install_with_notice(home: &Home, lang: Lang) -> Result<Option<String>, VersionedError> {
    let failed = |e: slint::PlatformError| VersionedError::Other(e.to_string());
    let ui = SetupNotice::new().map_err(failed)?;
    ui.set_dark(crate::look::dark());
    ui.set_rtl(lang.is_rtl());
    let gate = Arc::new(CancelGate::new());
    let cancel = gate.clone();
    ui.on_cancel(move || {
        cancel.request_cancel();
    });
    let cancel = gate.clone();
    ui.window().on_close_requested(move || {
        cancel.request_cancel();
        slint::CloseRequestResponse::KeepWindowShown
    });
    let weak = ui.as_weak();
    ui.on_drag(move || {
        if let Some(ui) = weak.upgrade() {
            platform::drag_window(ui.window());
        }
    });
    let (waiting, can_cancel, done) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(false)),
    );
    let started = Instant::now();
    let mut waiting_since = None;
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(50), {
        let (weak, waiting) = (ui.as_weak(), waiting.clone());
        let (can_cancel, done) = (can_cancel.clone(), done.clone());
        move || {
            if done.load(Ordering::Acquire) {
                let _ = slint::quit_event_loop();
                return;
            }
            let Some(ui) = weak.upgrade() else { return };
            // An idle window closes at once. One that stays open is busy.
            if !waiting.load(Ordering::Acquire) {
                waiting_since = None;
            } else if waiting_since.is_none() {
                waiting_since = Some(Instant::now());
            }
            ui.set_waiting(waiting_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(2)));
            ui.set_can_cancel(can_cancel.load(Ordering::Acquire));
            if started.elapsed() >= Duration::from_secs(1) && !ui.window().is_visible() {
                let _ = platform::fit_and_center_window(ui.window(), 400.0, 150.0);
                let _ = ui.show();
            }
        }
    });
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let result = home.install(
                &gate,
                |dir| home.register(dir, &home.version.to_string()),
                |message, cancellable| {
                    waiting.store(message.starts_with("Closing "), Ordering::Release);
                    can_cancel.store(cancellable, Ordering::Release);
                },
            );
            done.store(true, Ordering::Release);
            result
        });
        if let Err(e) = slint::run_event_loop_until_quit() {
            log(&e.to_string());
            gate.request_cancel();
        }
        let _ = ui.hide();
        worker
            .join()
            .unwrap_or_else(|_| Err(VersionedError::Other("the installer stopped".into())))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    struct Fixture {
        temp: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                temp: tempfile::tempdir().unwrap(),
            }
        }
        /// A download of `version`.
        fn home(&self, version: &str) -> Home {
            let program = self.temp.path().join(format!("MaktabSetup-{version}.exe"));
            fs::write(&program, format!("program {version}")).unwrap();
            Home {
                paths: AppPaths::new(APP, InstallLayout::Versioned),
                dir: self.temp.path().join(r"Programs\Maktab\current"),
                version: version.parse().unwrap(),
                program,
                uninstaller: b"uninstaller",
            }
        }
        fn installed(&self) -> String {
            let dir = self.temp.path().join(r"Programs\Maktab\current");
            fs::read_to_string(dir.join("Maktab.exe")).unwrap()
        }
        /// An open window of the installed copy.
        fn window(&self, home: &Home) -> Installed {
            let lock = home.paths.lock(&home.dir).unwrap();
            lock.lock_shared().unwrap();
            Installed {
                paths: home.paths.clone(),
                dir: home.dir.clone(),
                _lock: FileLock::new(lock),
            }
        }
    }

    fn put(home: &Home) -> Result<Option<String>, VersionedError> {
        home.install(&CancelGate::new(), |_| None, |_, _| {})
    }

    fn until(what: &str, mut ready: impl FnMut() -> bool) {
        let started = Instant::now();
        while !ready() {
            assert!(started.elapsed() < Duration::from_secs(20), "{what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_first_run_puts_the_program_and_its_uninstaller_in_place() {
        let fixture = Fixture::new();
        let home = fixture.home("1.2.0");
        assert!(!home.is_current());
        let mut registered = None;
        let left = home
            .install(
                &CancelGate::new(),
                |dir| {
                    registered = Some(dir.to_owned());
                    Some("no Start menu".into())
                },
                |_, _| {},
            )
            .unwrap();
        assert_eq!(left.as_deref(), Some("no Start menu"));
        assert_eq!(registered.as_deref(), Some(home.dir.as_path()));
        assert!(home.is_current());
        assert_eq!(fixture.installed(), "program 1.2.0");
        assert_eq!(
            fs::read(home.dir.join(UNINSTALLER_NAME)).unwrap(),
            b"uninstaller"
        );
        // The proof the uninstaller needs that these files are ours.
        assert!(home.dir.join(".maktab-manifest").is_file());
        // The download stays where it was.
        assert!(home.program.is_file());
    }

    #[test]
    fn only_a_newer_download_replaces_the_installed_copy() {
        let fixture = Fixture::new();
        put(&fixture.home("1.2.0")).unwrap();
        assert!(fixture.home("1.2.0").is_current());
        assert!(fixture.home("1.1.9").is_current());
        assert!(put(&fixture.home("1.1.9")).is_err());
        assert_eq!(fixture.installed(), "program 1.2.0");
        let newer = fixture.home("1.10.0");
        assert!(!newer.is_current());
        put(&newer).unwrap();
        assert_eq!(fixture.installed(), "program 1.10.0");
    }

    #[test]
    fn a_folder_that_is_not_ours_is_left_alone() {
        let fixture = Fixture::new();
        let home = fixture.home("1.2.0");
        fs::create_dir_all(&home.dir).unwrap();
        fs::write(home.dir.join("Maktab.exe"), "somebody else's").unwrap();
        assert!(!home.is_current());
        assert!(put(&home).is_err());
        assert_eq!(fixture.installed(), "somebody else's");
    }

    /// Nothing below a linked folder can be moved or removed.
    #[test]
    fn a_linked_programs_folder_leaves_no_copies_behind() {
        let fixture = Fixture::new();
        let home = fixture.home("1.2.0");
        let real = tempfile::tempdir().unwrap();
        let out = command_without_console("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(fixture.temp.path().join("Programs"))
            .arg(real.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        for _ in 0..2 {
            assert!(put(&home).is_err());
        }
        // The folder is there, so the installs got as far as the check.
        let left: Vec<_> = fs::read_dir(real.path().join("Maktab"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with(".maktab-stage-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_missing_entry_of_the_installed_copy_is_put_back() {
        let fixture = Fixture::new();
        put(&fixture.home("1.3.0")).unwrap();
        // An older download names the version that is installed, not its own.
        let home = fixture.home("1.2.0");
        let mut put_back = None;
        let left = home.repair(
            |version| {
                assert_eq!(version, "1.3.0");
                false
            },
            |dir, version| {
                put_back = Some((dir.to_owned(), version.to_owned()));
                Some("no Start menu".into())
            },
        );
        assert_eq!(put_back, Some((home.dir.clone(), "1.3.0".into())));
        assert_eq!(left.as_deref(), Some("no Start menu"));
        // Not when all is well, nor while a setup or uninstall is at work.
        // An open window does not matter.
        let never = |_: &Path, _: &str| -> Option<String> { panic!("registered again") };
        let window = fixture.window(&home);
        assert_eq!(home.repair(|_| true, never), None);
        drop(window);
        let lock = home.paths.lock(&home.dir).unwrap();
        lock.lock().unwrap();
        assert_eq!(home.repair(|_| false, never), None);
    }

    #[test]
    fn an_idle_window_closes_for_a_newer_download() {
        let fixture = Fixture::new();
        put(&fixture.home("1.2.0")).unwrap();
        let newer = fixture.home("1.3.0");
        let window = fixture.window(&newer);
        assert!(!window.asked_to_close());
        thread::scope(|scope| {
            let update = scope.spawn(|| put(&newer));
            until("the request", || window.asked_to_close());
            assert_eq!(fixture.installed(), "program 1.2.0");
            drop(window);
            update.join().unwrap().unwrap();
        });
        assert_eq!(fixture.installed(), "program 1.3.0");
    }

    #[test]
    fn a_download_waits_for_a_busy_window_until_cancel() {
        let fixture = Fixture::new();
        put(&fixture.home("1.2.0")).unwrap();
        let newer = fixture.home("1.3.0");
        let window = fixture.window(&newer);
        let gate = CancelGate::new();
        let waiting = AtomicBool::new(false);
        thread::scope(|scope| {
            let update = scope.spawn(|| {
                newer.install(
                    &gate,
                    |_| None,
                    |message, can_cancel| {
                        waiting.store(
                            message.starts_with("Closing ") && can_cancel,
                            Ordering::Release,
                        );
                    },
                )
            });
            until("the wait", || waiting.load(Ordering::Acquire));
            assert!(!update.is_finished());
            assert!(gate.request_cancel());
            assert_eq!(update.join().unwrap(), Err(VersionedError::Cancelled));
        });
        assert_eq!(fixture.installed(), "program 1.2.0");
        assert!(!window.asked_to_close(), "nobody asks after Cancel");
    }

    #[test]
    fn the_download_stays_until_the_installed_window_is_there() {
        let start = |command: &str| {
            command_without_console("cmd.exe")
                .args(["/d", "/c", command])
                .spawn()
                .unwrap()
        };
        let long = Duration::from_secs(20);
        // It brought an open window forward, or it could not start.
        assert!(is_open(&mut start("exit 0"), long, |_| false));
        assert!(!is_open(&mut start("exit 3"), long, |_| false));
        let mut child = start("ping -n 6 127.0.0.1 >nul");
        let id = child.id();
        let looks = std::cell::Cell::new(0);
        let has_window = |pid| {
            assert_eq!(pid, id);
            looks.set(looks.get() + 1);
            looks.get() == 3
        };
        let watched = is_open(&mut child, long, has_window);
        let _ = child.kill();
        let _ = child.wait();
        assert!(watched);
        assert_eq!(looks.get(), 3);
    }
}
