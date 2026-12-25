// SPDX-License-Identifier: MPL-2.0
//! Real installs beside each other. They change the account they run in, so CI
//! starts them by name, on Linux and macOS with a home folder made for them.
//! Anywhere else they refuse to run.

use super::*;
use crate::{
    catalog::{InstallInspector, SystemInspector},
    engine::PrivateStagingDir,
    source::SUITE_TARGET,
};
use maktab_kit::update::verify::{VerifyOptions, verify_feed_bytes};
use std::{collections::VecDeque, time::Instant};

/// A machine that GitHub made for this one job, never somebody's own runner.
/// Returns its folder for temporary files.
fn only_on_a_throwaway_machine() -> PathBuf {
    for (name, wanted) in [
        ("GITHUB_ACTIONS", "true"),
        ("RUNNER_ENVIRONMENT", "github-hosted"),
    ] {
        let value = std::env::var(name).unwrap_or_default();
        assert_eq!(value, wanted, "{name}: this test runs in CI only");
    }
    let temp = PathBuf::from(std::env::var_os("RUNNER_TEMP").expect("RUNNER_TEMP"));
    temp.canonicalize().unwrap()
}

/// An account without any of the apps, and on Unix a home folder made for the
/// test, with everything the installs write inside it.
fn only_where_nothing_can_be_lost() {
    let temp = only_on_a_throwaway_machine();
    assert!(temp.is_dir());
    #[cfg(unix)]
    {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        assert!(
            home != temp && home.starts_with(&temp),
            "{} is not a home folder for a test",
            home.display()
        );
        assert!(home.join(".trial").is_file());
        for name in ["XDG_DATA_HOME", "XDG_STATE_HOME", "TMPDIR"] {
            let folder = PathBuf::from(std::env::var_os(name).expect(name));
            assert!(folder.starts_with(&home), "{name}={}", folder.display());
        }
        for app in official_catalog() {
            assert!(app.paths.destination().unwrap().starts_with(&home));
        }
    }
    for app in official_catalog() {
        let state = inspect(&app);
        assert_eq!(state, InstalledState::NotInstalled, "{}", app.name_en);
    }
}

fn inspect(app: &AppSpec) -> InstalledState {
    SystemInspector.inspect(app)
}

/// What the desktop knows about each app, beside its folder.
fn assert_registered(apps: &[AppSpec], there: bool) {
    #[cfg(target_os = "linux")]
    {
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        let cache =
            fs::read_to_string(data.join("applications/mimeinfo.cache")).unwrap_or_default();
        for app in apps {
            let id = format!("dev.hamzalabs.{}", app.id.slug());
            let entry = data.join(format!("applications/{id}.desktop"));
            let icon = data.join(format!("icons/hicolor/512x512/apps/{id}.png"));
            assert_eq!(entry.is_file(), there, "{}", entry.display());
            assert_eq!(icon.is_file(), there, "{}", icon.display());
            assert_eq!(cache.contains(&id), there, "{id} in\n{cache}");
        }
        if apps.iter().any(|app| app.id == AppId::Rosoom) {
            let globs = fs::read_to_string(data.join("mime/globs2")).unwrap_or_default();
            assert_eq!(globs.contains("*.drawio"), there, "{globs}");
        }
    }
    #[cfg(target_os = "macos")]
    {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        for app in apps {
            let bundle = home.join(format!("Applications/{}.app", app.name_en));
            let info = bundle.join("Contents/Info.plist");
            assert_eq!(bundle.exists(), there, "{}", bundle.display());
            // The fixture of Bareed is its program alone.
            if app.id != AppId::Bareed {
                assert_eq!(info.is_file(), there, "{}", info.display());
            }
        }
    }
    #[cfg(windows)]
    {
        let menu = PathBuf::from(std::env::var_os("APPDATA").unwrap())
            .join(r"Microsoft\Windows\Start Menu\Programs");
        for app in apps {
            let link = menu.join(format!("{}.lnk", app.name_en));
            assert_eq!(link.is_file(), there, "{}", link.display());
            let version = platform::read_installed_registry_version(&app.registry_key);
            assert_eq!(version.is_some(), there, "{}", app.name_en);
        }
    }
}

/// Removes all apps, each with its own uninstaller, at the same time.
#[cfg(unix)]
fn uninstall_all(apps: &[AppSpec]) {
    std::thread::scope(|scope| {
        for app in apps {
            scope.spawn(move || {
                let kept = crate::unix::uninstall(app, false).unwrap();
                assert!(kept.is_empty(), "{}: {kept:?}", app.name_en);
            });
        }
    });
}

/// Removes all apps, each with its own uninstaller, at the same time.
#[cfg(windows)]
fn uninstall_all(apps: &[AppSpec]) {
    use std::time::Duration;
    const RUN: &str = r#"
        $ErrorActionPreference = 'Stop'
        $key = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$env:TOGETHER_KEY"
        $line = (Get-ItemProperty -LiteralPath $key).QuietUninstallString
        if ($line -notmatch '^"([^"]+)"\s*(.+)$') { throw "Unexpected command: $line" }
        $p = Start-Process $Matches[1] -ArgumentList $Matches[2] -Wait -PassThru
        exit $p.ExitCode"#;
    let running: Vec<_> = apps
        .iter()
        .map(|app| {
            std::process::Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", RUN])
                .env("TOGETHER_KEY", &app.registry_key)
                .spawn()
                .unwrap()
        })
        .collect();
    for (app, mut child) in apps.iter().zip(running) {
        assert!(child.wait().unwrap().success(), "{}", app.name_en);
    }
    // A copy in the temp folder finishes after the uninstaller itself.
    let start = Instant::now();
    let gone = |app: &AppSpec| {
        !app.paths.destination().unwrap().exists()
            && platform::read_installed_registry_version(&app.registry_key).is_none()
    };
    while !apps.iter().all(gone) {
        assert!(start.elapsed() < Duration::from_secs(90), "not removed");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(unix)]
mod fixtures {
    use super::*;
    use std::{
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        process::Command,
        sync::Barrier,
    };

    const VERSION: &str = "99.0.0";

    /// Stands in for Bareed's own installer: it installs itself.
    const INSTALLER: &str = r#"
fn main() {
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let (program, version) = if cfg!(target_os = "macos") {
        let app = home.join("Applications/Bareed.app/Contents");
        (app.join("MacOS/Bareed"), app.join("Resources/.bareed-version"))
    } else {
        let app = home.join(".local/opt/Bareed/current");
        (app.join("Bareed"), app.join(".bareed-version"))
    };
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::create_dir_all(version.parent().unwrap()).unwrap();
    let itself = if cfg!(target_os = "linux") {
        "/proc/self/exe".into()
    } else {
        std::env::current_exe().unwrap()
    };
    std::fs::write(&program, std::fs::read(itself).unwrap()).unwrap();
    let mode = <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755);
    std::fs::set_permissions(&program, mode).unwrap();
    std::fs::write(version, "99.0.0\n").unwrap();
}
"#;

    fn run(command: &mut Command) {
        assert!(command.status().unwrap().success(), "{command:?}");
    }

    /// The package of one app: a program, and enough files to take a moment.
    fn package(app: &AppSpec, work: &Path) -> Vec<u8> {
        if app.id == AppId::Bareed {
            let source = work.join("installer.rs");
            let exe = work.join("installer");
            fs::write(&source, INSTALLER).unwrap();
            run(Command::new("rustc")
                .args(["--edition", "2024", "-o"])
                .args([&exe, &source]));
            return fs::read(exe).unwrap();
        }
        let root = work.join(&app.name_en);
        fs::create_dir(&root).unwrap();
        let program = root.join(app.id.slug());
        fs::write(&program, fs::read("/usr/bin/true").unwrap()).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        for n in 0..150u32 {
            fs::write(root.join(format!("part-{n}")), n.to_le_bytes().repeat(8192)).unwrap();
        }
        let archive = work.join(format!("{}.tar.gz", app.name_en));
        run(Command::new("tar")
            .env("COPYFILE_DISABLE", "1")
            .args(["--format", "ustar", "-czf"])
            .arg(&archive)
            .arg("-C")
            .arg(work)
            .arg(&app.name_en));
        fs::read(archive).unwrap()
    }

    /// Hands out the packages, and no download ends before all have begun.
    struct Shelf {
        feeds: HashMap<AppId, Vec<u8>>,
        packages: HashMap<AppId, Vec<u8>>,
        start: Barrier,
    }

    impl PackageSource for Shelf {
        fn fetch_feed(&self, app: &AppSpec) -> Result<Vec<u8>, UpdateError> {
            Ok(self.feeds[&app.id].clone())
        }
        fn fetch_installer(
            &self,
            app: &AppSpec,
            _version: &str,
            _target: &str,
            _asset: &ReleaseAsset,
            staging_dir: &Path,
            _cancel: &AtomicBool,
            _on_progress: &mut dyn FnMut(u64, u64),
        ) -> Result<PathBuf, UpdateError> {
            fs::DirBuilder::new().mode(0o700).create(staging_dir)?;
            let path = staging_dir.join("package");
            fs::write(&path, &self.packages[&app.id])?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            self.start.wait();
            Ok(path)
        }
    }

    fn catalog() -> Vec<AppSpec> {
        let mut apps = test_catalog_with_keys(&signing_keys_for_all());
        for app in &mut apps {
            app.min_version = Some(Version::new(1, 0, 0));
        }
        apps
    }

    /// The packages that the test left in `folder`.
    fn shelf(folder: &Path) -> Shelf {
        let keys = signing_keys_for_all();
        let packages: HashMap<_, _> = AppId::ALL
            .iter()
            .map(|id| (*id, fs::read(folder.join(id.slug())).unwrap()))
            .collect();
        let feeds = packages
            .iter()
            .map(|(id, bytes)| {
                let feed = signed_feed_json(
                    &keys[id],
                    VERSION,
                    1_760_000_000,
                    SUITE_TARGET,
                    bytes,
                    None,
                    None,
                );
                (*id, feed)
            })
            .collect();
        Shelf {
            feeds,
            packages,
            start: Barrier::new(6),
        }
    }

    /// Six packages go through the same batch as in the window, again and
    /// again. Every round has a home folder of its own, made here, where all
    /// six want the same new folders. The home is set for a process of the
    /// round, never for this one.
    #[test]
    #[ignore = "installs apps; CI runs it"]
    fn six_real_installs_and_uninstalls_at_once() {
        let temp = only_on_a_throwaway_machine();
        let work = tempfile::tempdir_in(&temp).unwrap();
        let shelf = tempfile::tempdir_in(&temp).unwrap();
        for app in catalog() {
            let bytes = package(&app, work.path());
            fs::write(shelf.path().join(app.id.slug()), bytes).unwrap();
        }
        for round in 0..15 {
            let own = tempfile::Builder::new()
                .prefix("home-")
                .tempdir_in(&temp)
                .unwrap();
            let home = own.path();
            fs::write(home.join(".trial"), "").unwrap();
            for name in ["tmp", "run"] {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(home.join(name))
                    .unwrap();
            }
            println!("Round {round} in {}", home.display());
            run(Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "--nocapture"])
                .arg("tests::together::fixtures::one_round_in_a_new_home")
                .env("TOGETHER_SHELF", shelf.path())
                .env("HOME", home)
                .env("CFFIXED_USER_HOME", home)
                .env("TMPDIR", home.join("tmp"))
                .env("XDG_RUNTIME_DIR", home.join("run"))
                .env("XDG_DATA_HOME", home.join(".local/share"))
                .env("XDG_STATE_HOME", home.join(".local/state"))
                .env("XDG_CACHE_HOME", home.join(".cache")));
            // A name that matches no test would end well too.
            assert!(home.join("round-done").is_file(), "round {round} never ran");
        }
    }

    #[test]
    #[ignore = "a part of the test above"]
    fn one_round_in_a_new_home() {
        only_where_nothing_can_be_lost();
        let shelf = PathBuf::from(std::env::var_os("TOGETHER_SHELF").expect("TOGETHER_SHELF"));
        let apps = catalog();
        let mut engine = SuiteEngine::new(
            catalog(),
            None,
            SUITE_TARGET,
            self::shelf(&shelf),
            SystemInstallerRunner::default(),
            SystemInspector,
            None,
        );
        engine.refresh_all(Lang::En);
        let mut quiet = QuietObserver { allow_close: false };
        let summary =
            engine.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut quiet);
        assert_eq!(
            summary.exit_code,
            SuiteExitCode::Success as u8,
            "{summary:?}"
        );
        for app in &apps {
            assert_eq!(
                inspect(app),
                InstalledState::Installed(VERSION.parse().unwrap()),
                "{}",
                app.name_en
            );
            let folder = app.paths.destination().unwrap();
            assert!(app.paths.executable(&folder).is_file());
            if app.id != AppId::Bareed {
                let part = fs::read(folder.join("part-149")).unwrap();
                assert_eq!(part, 149u32.to_le_bytes().repeat(8192));
            }
        }
        assert_registered(&apps, true);
        uninstall_all(&apps);
        for app in &apps {
            assert_eq!(inspect(app), InstalledState::NotInstalled);
        }
        assert_registered(&apps, false);
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        fs::write(home.join("round-done"), "").unwrap();
    }
}

/// The released packages, downloaded once and checked as the window does it.
fn released(work: &Path) -> Vec<(AppSpec, StagedUpdate)> {
    let source = OnlinePackageSource::default();
    let fetch = |app: AppSpec| {
        let feed = source.fetch_feed(&app).unwrap();
        let options = VerifyOptions {
            require_published: true,
            ..Default::default()
        };
        let key = app.verifying_key().unwrap();
        let release = verify_feed_bytes(&feed, &key, "0.0.0", SUITE_TARGET, &options)
            .unwrap()
            .unwrap();
        let version = release.version.to_string();
        let path = source
            .fetch_installer(
                &app,
                &version,
                SUITE_TARGET,
                &release.asset,
                &work.join(app.id.slug()),
                &AtomicBool::new(false),
                &mut |_, _| {},
            )
            .unwrap();
        let staged = StagedUpdate {
            version,
            target: SUITE_TARGET.into(),
            asset: release.asset,
            path,
        };
        (app, staged)
    };
    official_catalog().into_iter().map(fetch).collect()
}

/// Installs all packages, at most `at_once` at a time, and says how long it
/// took. The packages lie in fresh private folders, as after a download.
fn install_all(packages: &[(AppSpec, StagedUpdate)], at_once: usize) -> f64 {
    let runner = SystemInstallerRunner::default();
    let mut stages = Vec::new();
    let line: VecDeque<_> = packages
        .iter()
        .map(|(app, package)| {
            let stage = PrivateStagingDir::create_in(&std::env::temp_dir()).unwrap();
            let mut fresh = package.clone();
            fresh.path = stage.path().join(package.path.file_name().unwrap());
            fs::copy(&package.path, &fresh.path).unwrap();
            stages.push(stage);
            (app, fresh)
        })
        .collect();
    let line = Mutex::new(line);
    let start = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..at_once {
            scope.spawn(|| {
                loop {
                    let Some((app, package)) = line.lock().unwrap().pop_front() else {
                        return;
                    };
                    let began = start.elapsed().as_secs_f64();
                    runner
                        .run_quiet_setup(app, &package, Lang::En, false, &CancelGate::new())
                        .unwrap_or_else(|e| panic!("{}: {e:?}", app.name_en));
                    let ended = start.elapsed().as_secs_f64();
                    println!("  {:9} {began:6.2} to {ended:6.2} s", app.name_en);
                }
            });
        }
    });
    start.elapsed().as_secs_f64()
}

/// How long the released apps take to install one by one, a few at a time and
/// all at once. Downloads are not part of it.
#[test]
#[ignore = "changes the account and takes minutes; its own workflow runs it"]
fn measure_released_installs() {
    only_where_nothing_can_be_lost();
    let rounds: usize = std::env::var("MEASURE_ROUNDS").unwrap().parse().unwrap();
    let work = tempfile::tempdir().unwrap();
    let packages = released(work.path());
    let apps: Vec<_> = packages.iter().map(|(app, _)| app.clone()).collect();
    let limits = [1, 2, 3, 6];
    let mut times = vec![Vec::new(); limits.len()];
    // Round 0 warms up the system and is not counted. The order turns, so no
    // limit always comes first.
    for round in 0..=rounds {
        for turn in 0..limits.len() {
            let at = (turn + round) % limits.len();
            println!("Round {round}, {} at once", limits[at]);
            let seconds = install_all(&packages, limits[at]);
            println!("  all done after {seconds:.2} s");
            for (app, package) in &packages {
                let version = package.version.parse().unwrap();
                assert_eq!(inspect(app), InstalledState::Installed(version));
            }
            assert_registered(&apps, true);
            uninstall_all(&apps);
            assert_registered(&apps, false);
            if round > 0 {
                times[at].push(seconds);
            }
        }
    }
    let mut table = format!(
        "### {SUITE_TARGET}: six released apps, {rounds} rounds\n\n\
         | At once | Median | Fastest | Slowest |\n|---|---|---|---|\n"
    );
    for (limit, mut times) in limits.into_iter().zip(times) {
        times.sort_by(f64::total_cmp);
        table += &format!(
            "| {limit} | {:.2} s | {:.2} s | {:.2} s |\n",
            times[times.len() / 2],
            times[0],
            times[times.len() - 1]
        );
    }
    println!("{table}");
    if let Some(summary) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        let mut file = fs::File::options().append(true).open(summary).unwrap();
        file.write_all(table.as_bytes()).unwrap();
    }
}
