// SPDX-License-Identifier: MPL-2.0
//! Comprehensive TDD test suite for Maktab Suite Setup (`MaktabSetup-windows-x64.exe`):
//! - tampered feed, wrong key, wrong SHA-256 hash, wrong Authenticode publisher
//! - oversize feed & oversize download, bad redirect (disallowed host / HTTP)
//! - downgrade refused, unknown newer version preserved, already current unticked (V7)
//! - cancel midway, right before/after child, mid-child finish banner (S6)
//! - one app failing doesn't stop others; Retry refetches failed feeds & retries incomplete (S3, S4)
//! - post-install version verification & Unconfirmed state (S5)
//! - single-instance lock, concurrent self-update guard, unknown installed version prompt/skip (S7)
//! - v0.9.2 parser `--close` compatibility & manual close recheck loop (S2)
//! - real streamed download byte progress & no invented 45% on failure (S9)
//! - mid-run EN/AR re-localization from structured snapshot (S11)
//! - full expandable & copyable per-app error reasons (S12)
//! - 1366x768 @ 125% work-area fit & always-reachable footer (S8)
//! - mixed checkbox accessibility, live announcements, prompt focus & Arabic tab order (S13)
//! - titlebar clean of filename (V8) & EN/AR header/artwork non-overlap assertions (V3/V4)
//! - release workflow policy verification (S1, S10)

use crate::{
    ActiveBanner, AppRowData, DEFAULT_WIN_H, DEFAULT_WIN_W, OverallActivity, OwnUpdate,
    PromptCoordinator, SuitePhase, SuiteSetup, UiSnapshot, apply_cancel_or_close,
    catalog::{
        AppId, AppSpec, InstallInspector, InstalledState, InstallerCliStyle, OFFICIAL_PUBLISHER,
        inspect_dir, inspect_dir_for, official_catalog,
    },
    engine::{
        AppAvailability, AppEntry, AppRunState, BatchProgress, CliArgs, OpenAppDecision,
        PresentationPhase, ProgressObserver, QuietObserver, RetryAction, SessionMode, SuiteCancel,
        SuiteEngine, SuiteExitCode, SuiteReason, entry_progress, evaluate_suite_presentation,
        evaluate_suite_state, format_entry_badge, format_size, format_transfer_progress,
        parse_newer_suite_version,
    },
    icon_for, parse_hex_color, platform, render_snapshot,
    source::{
        InstallerRunner, OnlinePackageSource, PackageSource, RunQuietError, SystemInstallerRunner,
    },
    sync_ui_from_entries,
};
use ed25519_dalek::SigningKey;
use maktab_kit::update::{
    closing::CancelGate,
    handoff::{AuthenticodePolicy, StagedUpdate},
    install_paths::{FLAT_VERSION_FILE, OsLayout},
    status::{Lang, UpdateError},
    verify::{ReleaseAsset, ReleaseManifest, encode_hex, sign_manifest},
};
use semver::Version;
use sha2::{Digest, Sha256};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

mod leftovers;
mod look;
mod parallel;
mod together;

fn sha256_hex(bytes: &[u8]) -> String {
    encode_hex(&Sha256::digest(bytes))
}

fn signed_feed_json(
    key: &SigningKey,
    version: &str,
    published: u64,
    target: &str,
    payload: &[u8],
    url: Option<&str>,
    filename: Option<&str>,
) -> Vec<u8> {
    let mut assets = BTreeMap::new();
    assets.insert(
        target.to_owned(),
        ReleaseAsset {
            size: payload.len() as u64,
            sha256: sha256_hex(payload),
            url: url.map(str::to_owned),
            filename: filename.map(str::to_owned),
        },
    );
    let manifest = ReleaseManifest {
        version: version.to_owned(),
        published: Some(published),
        assets,
    };
    let env = sign_manifest(&manifest, key).unwrap();
    serde_json::to_vec(&env).unwrap()
}

fn test_catalog_with_keys(keys: &HashMap<AppId, SigningKey>) -> Vec<AppSpec> {
    official_catalog()
        .into_iter()
        .map(|mut spec| {
            if let Some(k) = keys.get(&spec.id) {
                spec.public_key_hex = encode_hex(k.verifying_key().as_bytes());
            }
            // Tests using synthetic keys configure a test floor so batch/download
            // scenarios can run. Gate tests override it explicitly.
            spec.min_version = Some(Version::new(0, 1, 0));
            spec.close_flag_since = Some(Version::new(0, 1, 0));
            spec
        })
        .collect()
}

struct FakeSource {
    feeds: Mutex<HashMap<AppId, Result<Vec<u8>, UpdateError>>>,
    installers: Mutex<HashMap<AppId, Result<Vec<u8>, UpdateError>>>,
    downloads_started: Mutex<Vec<AppId>>,
    feed_fetches: Mutex<Vec<AppId>>,
    cancel_on_app: Mutex<Option<AppId>>,
    /// Apps whose download only ends when the batch is cancelled.
    held: Mutex<Vec<AppId>>,
}

impl FakeSource {
    fn new() -> Self {
        Self {
            feeds: Mutex::new(HashMap::new()),
            installers: Mutex::new(HashMap::new()),
            downloads_started: Mutex::new(Vec::new()),
            feed_fetches: Mutex::new(Vec::new()),
            cancel_on_app: Mutex::new(None),
            held: Mutex::default(),
        }
    }
}

impl PackageSource for FakeSource {
    fn fetch_feed(&self, app: &AppSpec) -> Result<Vec<u8>, UpdateError> {
        self.feed_fetches.lock().unwrap().push(app.id);
        self.feeds
            .lock()
            .unwrap()
            .get(&app.id)
            .cloned()
            .unwrap_or_else(|| Err(UpdateError::Network("offline".into())))
    }

    fn fetch_installer(
        &self,
        app: &AppSpec,
        _version: &str,
        _target: &str,
        asset: &ReleaseAsset,
        staging_dir: &Path,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> Result<PathBuf, UpdateError> {
        self.downloads_started.lock().unwrap().push(app.id);
        if self
            .cancel_on_app
            .lock()
            .unwrap()
            .is_some_and(|id| id == app.id)
        {
            cancel.store(true, Ordering::Release);
            return Err(UpdateError::Cancelled);
        }
        while self.held.lock().unwrap().contains(&app.id) && !cancel.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        if cancel.load(Ordering::Acquire) {
            return Err(UpdateError::Cancelled);
        }
        let data = self
            .installers
            .lock()
            .unwrap()
            .get(&app.id)
            .cloned()
            .unwrap_or_else(|| Err(UpdateError::Network("missing installer".into())))?;
        if data.len() as u64 != asset.size || sha256_hex(&data) != asset.sha256 {
            return Err(UpdateError::ChecksumMismatch);
        }
        fs::create_dir_all(staging_dir)?;
        let out = staging_dir.join(format!("{}Setup.exe", app.name_en));
        fs::write(&out, &data)?;
        on_progress(asset.size / 2, asset.size);
        on_progress(asset.size, asset.size);
        Ok(out)
    }
}

type InstalledMap = Arc<Mutex<HashMap<AppId, InstalledState>>>;
type Hook = Arc<dyn Fn(AppId) + Send + Sync>;
type RunnerHook = Arc<Mutex<Option<Hook>>>;

struct FakeRunner {
    running: Arc<Mutex<Vec<AppId>>>,
    bad_publisher: Mutex<Vec<AppId>>,
    fail_install: Mutex<Vec<AppId>>,
    must_close_manually: Mutex<Vec<AppId>>,
    /// Apps where `run_quiet_setup` exits 0 WITHOUT updating `installed` (for S5).
    skip_version_update: Mutex<Vec<AppId>>,
    executed: Mutex<Vec<(AppId, Vec<String>)>>,
    opened: Mutex<Vec<AppId>>,
    installed: InstalledMap,
    on_verify: RunnerHook,
    on_before_commit: RunnerHook,
    on_run: RunnerHook,
}

impl FakeRunner {
    fn with_installed(installed: InstalledMap) -> Self {
        Self {
            running: Arc::new(Mutex::new(Vec::new())),
            bad_publisher: Mutex::new(Vec::new()),
            fail_install: Mutex::new(Vec::new()),
            must_close_manually: Mutex::new(Vec::new()),
            skip_version_update: Mutex::new(Vec::new()),
            executed: Mutex::new(Vec::new()),
            opened: Mutex::new(Vec::new()),
            installed,
            on_verify: Arc::new(Mutex::new(None)),
            on_before_commit: Arc::new(Mutex::new(None)),
            on_run: Arc::new(Mutex::new(None)),
        }
    }
}

/// Never holds the lock during the call: setups run side by side.
fn call(hook: &RunnerHook, id: AppId) {
    let hook = hook.lock().unwrap().clone();
    if let Some(hook) = hook {
        hook(id);
    }
}

impl InstallerRunner for FakeRunner {
    fn is_running(&self, app: &AppSpec) -> bool {
        self.running.lock().unwrap().contains(&app.id)
    }

    fn verify_signature(&self, app: &AppSpec, _exe: &Path) -> Result<(), UpdateError> {
        call(&self.on_verify, app.id);
        if self.bad_publisher.lock().unwrap().contains(&app.id) {
            return Err(UpdateError::AuthenticodeFailed(
                "unexpected Authenticode publisher: CN=Untrusted Corp".into(),
            ));
        }
        Ok(())
    }

    fn run_quiet_setup(
        &self,
        app: &AppSpec,
        staged: &StagedUpdate,
        lang: Lang,
        allow_close: bool,
        gate: &CancelGate,
    ) -> Result<Vec<PathBuf>, RunQuietError> {
        // Z3: Run hook simulating cancel arriving AFTER "Installing" / hash+signature
        // verification and RIGHT BEFORE `gate.begin_commit()` / `Command::status`.
        call(&self.on_before_commit, app.id);
        if !gate.begin_commit() {
            return Err(RunQuietError::Cancelled);
        }
        let target_ver = Version::parse(&staged.version).unwrap_or_else(|_| Version::new(0, 0, 0));
        // M3: Enforce app floor check before running any setup.
        if app.check_version_floor(&target_ver).is_err() {
            return Err(RunQuietError::Update(UpdateError::LaunchFailed(
                "version below post-new-kit floor".into(),
            )));
        }
        let args = app.quiet_install_args(&target_ver, lang, allow_close);
        self.executed.lock().unwrap().push((app.id, args));
        call(&self.on_run, app.id);
        if self.must_close_manually.lock().unwrap().contains(&app.id) {
            return Err(RunQuietError::MustCloseManually);
        }
        if self.fail_install.lock().unwrap().contains(&app.id) {
            return Err(RunQuietError::Update(UpdateError::LaunchFailed(
                "simulated installer failure".into(),
            )));
        }
        if !self.skip_version_update.lock().unwrap().contains(&app.id) {
            self.installed
                .lock()
                .unwrap()
                .insert(app.id, InstalledState::Installed(target_ver));
        }
        Ok(Vec::new())
    }

    fn open_app(&self, app: &AppSpec, _exe: &Path) -> Result<(), String> {
        self.opened.lock().unwrap().push(app.id);
        Ok(())
    }
}

struct FakeInspector {
    installed: InstalledMap,
    exe_root: PathBuf,
}

impl FakeInspector {
    fn new(exe_root: PathBuf) -> (Self, InstalledMap) {
        let map = Arc::new(Mutex::new(HashMap::new()));
        (
            Self {
                installed: map.clone(),
                exe_root,
            },
            map,
        )
    }
}

impl InstallInspector for FakeInspector {
    fn inspect(&self, app: &AppSpec) -> InstalledState {
        self.installed
            .lock()
            .unwrap()
            .get(&app.id)
            .cloned()
            .unwrap_or(InstalledState::NotInstalled)
    }

    fn executable_path(&self, app: &AppSpec) -> Option<PathBuf> {
        Some(self.exe_root.join(format!("{}.exe", app.name_en)))
    }
}

fn new_fake_pair(exe_root: PathBuf) -> (FakeRunner, FakeInspector) {
    let (inspector, installed) = FakeInspector::new(exe_root);
    let runner = FakeRunner::with_installed(installed);
    (runner, inspector)
}

fn signing_keys_for_all() -> HashMap<AppId, SigningKey> {
    AppId::ALL
        .iter()
        .enumerate()
        .map(|(i, &id)| (id, SigningKey::from_bytes(&[(i as u8) + 11; 32])))
        .collect()
}

fn populate_good_feeds(
    source: &FakeSource,
    keys: &HashMap<AppId, SigningKey>,
    versions: &[(AppId, &str)],
) {
    for &(id, ver) in versions {
        let payload = format!("installer-{}-{ver}", id.slug()).into_bytes();
        let feed = signed_feed_json(
            &keys[&id],
            ver,
            1_760_000_000,
            "windows-x64",
            &payload,
            None,
            None,
        );
        source.feeds.lock().unwrap().insert(id, Ok(feed));
        source.installers.lock().unwrap().insert(id, Ok(payload));
    }
}

// Thread-local headless software renderer platform for Slint UI layout & a11y tests.
struct SuiteHeadlessPlatform;
thread_local! {
    static SUITE_TEST_WINDOW: std::cell::RefCell<
        Option<std::rc::Rc<slint::platform::software_renderer::MinimalSoftwareWindow>>,
    > = const { std::cell::RefCell::new(None) };
}
impl slint::platform::Platform for SuiteHeadlessPlatform {
    fn create_window_adapter(
        &self,
    ) -> Result<std::rc::Rc<dyn slint::platform::WindowAdapter>, slint::platform::PlatformError>
    {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        let win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        SUITE_TEST_WINDOW.with(|slot| *slot.borrow_mut() = Some(win.clone()));
        Ok(win)
    }
}

fn new_test_suite_ui(
    w: u32,
    h: u32,
) -> (
    SuiteSetup,
    std::rc::Rc<slint::platform::software_renderer::MinimalSoftwareWindow>,
) {
    let _ = slint::platform::set_platform(Box::new(SuiteHeadlessPlatform));
    let ui = SuiteSetup::new().unwrap();
    let win = SUITE_TEST_WINDOW
        .with(|slot| slot.borrow().clone())
        .unwrap();
    win.set_size(slint::PhysicalSize::new(w, h));
    ui.show().unwrap();
    (ui, win)
}

fn render_suite_frame(
    win: &slint::platform::software_renderer::MinimalSoftwareWindow,
    w: u32,
    h: u32,
) -> Vec<slint::Rgb8Pixel> {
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
fn official_catalog_has_six_valid_keys_https_feeds_and_bareed_compatibility() {
    let catalog = official_catalog();
    assert_eq!(catalog.len(), 6);
    for spec in &catalog {
        assert!(spec.verifying_key().is_ok(), "bad key for {}", spec.name_en);
        assert!(spec.feed_url.starts_with("https://"));
        assert_eq!(spec.expected_publisher, OFFICIAL_PUBLISHER);
        assert!(!spec.allowed_hosts.is_empty());
    }
    let bareed = catalog.iter().find(|s| s.id == AppId::Bareed).unwrap();
    assert_eq!(bareed.cli_style, InstallerCliStyle::Bareed);
    assert_eq!(bareed.registry_key, "Bareed");
    let bareed_0657_asset = ReleaseAsset {
        size: 55_000_000,
        sha256: "ab".repeat(32),
        url: None,
        filename: None,
    };
    assert_eq!(
        bareed.resolve_download_url("0.6.57", "windows-x64", &bareed_0657_asset),
        "https://github.com/Hamza-Labs-Core/Bareed/releases/download/v0.6.57/BareedSetup-0.6.57-windows-x64.exe"
    );
    assert_eq!(
        bareed.quiet_install_args(&Version::new(0, 6, 59), Lang::Ar, false),
        vec!["--quiet"]
    );
    assert_eq!(
        bareed.quiet_install_args(&Version::new(0, 6, 61), Lang::Ar, true),
        vec!["--quiet", "--close"]
    );

    for spec in catalog.iter().filter(|s| s.id != AppId::Bareed) {
        let args = spec.quiet_install_args(&Version::new(0, 2, 0), Lang::En, true);
        assert_eq!(args, vec!["--quiet", "--lang=en", "--close"]);
        // The oldest version we install rejects `--close`: never pass it.
        let floor = spec.min_version.clone().unwrap();
        assert!(!spec.supports_close(&floor));
        let args = spec.quiet_install_args(&floor, Lang::En, true);
        assert_eq!(args, vec!["--quiet", "--lang=en"]);
    }
}

#[test]
fn every_app_has_an_install_floor_and_a_close_flag_version() {
    for spec in official_catalog() {
        let floor = spec.min_version.clone().expect("install floor");
        let close = spec.close_flag_since.clone().expect("close flag version");
        assert!(close >= floor, "{}", spec.name_en);
        assert_eq!(spec.check_version_floor(&floor), Ok(()));
    }
}

#[test]
fn an_open_app_whose_setup_cannot_close_it_waits_until_it_is_closed() {
    struct ClosesOnThirdAsk(Arc<Mutex<Vec<AppId>>>, AtomicUsize);
    impl ProgressObserver for ClosesOnThirdAsk {
        fn on_app_update(&self, _: usize, _: &AppEntry, _: BatchProgress) {}
        fn on_open_app(&self, _: &AppSpec, supports_close: bool) -> OpenAppDecision {
            assert!(!supports_close);
            if self.1.fetch_add(1, Ordering::SeqCst) == 2 {
                self.0.lock().unwrap().clear();
            }
            OpenAppDecision::CloseAndContinue
        }
    }
    let keys = signing_keys_for_all();
    let tmp = tempfile::tempdir().unwrap();
    let source = FakeSource::new();
    populate_good_feeds(&source, &keys, &[(AppId::Nosos, "0.2.0")]);
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    runner.running.lock().unwrap().push(AppId::Nosos);
    let mut observer = ClosesOnThirdAsk(Arc::clone(&runner.running), AtomicUsize::new(0));
    let mut specs = test_catalog_with_keys(&keys);
    for spec in &mut specs {
        spec.close_flag_since = Some(Version::new(0, 3, 0));
    }
    let mut engine = SuiteEngine::new(
        specs,
        Some(&[AppId::Nosos]),
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    let summary = engine.run_batch(Lang::En, false, &AtomicBool::new(false), &mut observer);
    assert_eq!(observer.1.into_inner(), 3);
    assert_eq!(summary.succeeded, vec![AppId::Nosos]);
    assert_eq!(
        *engine.runner.executed.lock().unwrap(),
        vec![(
            AppId::Nosos,
            vec!["--quiet".to_owned(), "--lang=en".to_owned()]
        )]
    );
}

#[test]
fn quiet_requested_floor_refusals_are_named_and_incomplete() {
    let keys = signing_keys_for_all();
    for floor in [None, Some(Version::new(0, 3, 0))] {
        let mut specs = test_catalog_with_keys(&keys);
        specs.retain(|s| matches!(s.id, AppId::Nosos | AppId::Jadawel));
        specs
            .iter_mut()
            .find(|s| s.id == AppId::Nosos)
            .unwrap()
            .min_version = floor;
        for request in [None, Some(vec![AppId::Nosos]), Some(vec![AppId::Jadawel])] {
            let source = FakeSource::new();
            populate_good_feeds(
                &source,
                &keys,
                &[(AppId::Nosos, "0.2.0"), (AppId::Jadawel, "0.2.0")],
            );
            let tmp = tempfile::tempdir().unwrap();
            let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
            let mut engine = SuiteEngine::new(
                specs.clone(),
                request.as_deref(),
                "windows-x64",
                source,
                runner,
                inspector,
                None,
            );
            engine.refresh_all(Lang::En);
            let batch = engine.run_batch_with_cancel(
                Lang::En,
                false,
                &SuiteCancel::new(),
                &mut QuietObserver { allow_close: false },
            );
            let report = crate::engine::quiet_result(
                &engine.entries,
                request.as_deref(),
                batch.cancelled,
                Lang::En,
            );
            assert!(
                !engine
                    .entries
                    .iter()
                    .find(|e| e.spec.id == AppId::Nosos)
                    .unwrap()
                    .selected
            );
            assert!(
                !engine
                    .source
                    .downloads_started
                    .lock()
                    .unwrap()
                    .contains(&AppId::Nosos)
            );
            if request.as_deref() == Some(&[AppId::Jadawel][..]) {
                assert_eq!(report.exit_code, SuiteExitCode::Success);
                assert!(report.batch_summary.skipped.is_empty());
            } else {
                assert_eq!(report.exit_code as u8, 6);
                assert_eq!(report.batch_summary.skipped, vec![AppId::Nosos]);
            }
            if request.is_none() {
                assert_eq!(report.batch_summary.succeeded, vec![AppId::Jadawel]);
            }
        }
    }
}

#[test]
fn recovery_guidance_is_localized_and_keeps_details_private() {
    let mut entry = AppEntry::new(official_catalog().remove(0), true);
    entry.run_state = AppRunState::Failed(SuiteReason::Update(UpdateError::Io(
        "disk full (raw-detail)".into(),
    )));
    assert!(
        entry
            .recovery_message(Lang::En)
            .unwrap()
            .contains("Free up")
    );
    entry.verified_asset = Some((
        Version::new(1, 0, 0),
        ReleaseAsset {
            size: 41 * 1024 * 1024 + 1,
            sha256: "00".repeat(32),
            url: None,
            filename: None,
        },
    ));
    for lang in [Lang::En, Lang::Ar] {
        let msg = entry.recovery_message(lang).unwrap();
        assert!(msg.contains("42") && !msg.contains("raw-detail"));
        assert!(entry.detail_reason(lang).unwrap().contains("raw-detail"));
    }
    entry.run_state = AppRunState::Failed(SuiteReason::Update(UpdateError::Network(
        "raw-detail".into(),
    )));
    for (lang, hint) in [
        (Lang::En, "internet connection"),
        (Lang::Ar, "اتصالك بالإنترنت"),
    ] {
        let msg = entry.recovery_message(lang).unwrap();
        assert!(msg.contains(hint) && !msg.contains("raw-detail"));
    }
}

#[test]
fn m3_unset_floor_and_below_floor_feeds_are_refused_in_engine_and_runner() {
    let keys = signing_keys_for_all();
    // Exercise an unset floor independently of the current release catalog.
    let mut unset_specs: Vec<AppSpec> = official_catalog()
        .into_iter()
        .filter(|s| s.id == AppId::Nosos)
        .map(|mut s| {
            s.min_version = None;
            s.public_key_hex = encode_hex(keys[&AppId::Nosos].verifying_key().as_bytes());
            s
        })
        .collect();
    assert_eq!(unset_specs[0].min_version, None);
    let source = FakeSource::new();
    populate_good_feeds(&source, &keys, &[(AppId::Nosos, "0.1.7")]);
    let tmp = tempfile::tempdir().unwrap();
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    let mut engine = SuiteEngine::new(
        unset_specs.clone(),
        None,
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    assert!(
        matches!(
            engine.entries[0].availability,
            AppAvailability::NotAvailableHereYet { .. }
        ),
        "M3/Minor: unset floor must mark NotAvailableHereYet unticked, got {:?}",
        engine.entries[0].availability
    );
    assert!(!engine.entries[0].selected);
    assert!(engine.entries[0].verified_asset.is_none());
    assert!(
        engine.entries[0]
            .download_page_url()
            .is_some_and(|u| u.starts_with("https://"))
    );

    // 2. Configured floor `0.2.0` must refuse v0.9.2-era `0.1.7` and mark NotAvailableHereYet.
    unset_specs[0].min_version = Some(Version::new(0, 2, 0));
    let source2 = FakeSource::new();
    populate_good_feeds(&source2, &keys, &[(AppId::Nosos, "0.1.7")]);
    let (runner2, inspector2) = new_fake_pair(tmp.path().to_owned());
    let mut engine2 = SuiteEngine::new(
        unset_specs.clone(),
        None,
        "windows-x64",
        source2,
        runner2,
        inspector2,
        None,
    );
    engine2.refresh_all(Lang::En);
    assert!(
        matches!(
            engine2.entries[0].availability,
            AppAvailability::NotAvailableHereYet { .. }
        ),
        "M3/Minor: feed below floor must mark NotAvailableHereYet, got {:?}",
        engine2.entries[0].availability
    );
    assert!(!engine2.entries[0].selected);
    assert!(engine2.entries[0].verified_asset.is_none());

    // 3. Defense-in-depth in real production `SystemInstallerRunner::run_quiet_setup_inner`:
    //    refuses unset floor AND below-floor version before touching the staged binary.
    let sys_runner = SystemInstallerRunner {
        authenticode: AuthenticodePolicy::Skip,
        log_file: None,
    };
    let dummy_staged = StagedUpdate {
        version: "0.1.7".into(),
        target: "windows-x64".into(),
        path: tmp.path().join("never-touched.exe"),
        asset: ReleaseAsset {
            size: 4,
            sha256: sha256_hex(b"test"),
            url: None,
            filename: None,
        },
    };
    let gate = CancelGate::new();
    let err_below = sys_runner
        .run_quiet_setup_inner(&unset_specs[0], &dummy_staged, Lang::En, true, &gate, || {})
        .unwrap_err();
    assert!(
        matches!(err_below, RunQuietError::Update(UpdateError::LaunchFailed(ref m)) if m.contains("below required new-setup floor")),
        "M3 runner defense-in-depth must refuse below-floor setup: {err_below:?}"
    );
    let mut no_floor = unset_specs[0].clone();
    no_floor.min_version = None;
    let err_unset = sys_runner
        .run_quiet_setup_inner(&no_floor, &dummy_staged, Lang::En, true, &gate, || {})
        .unwrap_err();
    assert!(
        matches!(err_unset, RunQuietError::Update(UpdateError::LaunchFailed(ref m)) if m.contains("floor is not set")),
        "M3 runner defense-in-depth must refuse unset floor: {err_unset:?}"
    );
}

#[test]
fn tampered_feed_and_wrong_key_are_rejected_and_never_executed() {
    let keys = signing_keys_for_all();
    let source = FakeSource::new();
    populate_good_feeds(
        &source,
        &keys,
        &[
            (AppId::Bareed, "0.6.57"),
            (AppId::Nosos, "0.2.0"),
            (AppId::Jadawel, "0.2.0"),
            (AppId::Wathaeq, "0.2.0"),
            (AppId::Rosoom, "0.2.0"),
            (AppId::Shara2e7, "0.2.0"),
        ],
    );
    let raw = source
        .feeds
        .lock()
        .unwrap()
        .get(&AppId::Bareed)
        .unwrap()
        .as_ref()
        .unwrap()
        .clone();
    let tampered = String::from_utf8(raw)
        .unwrap()
        .replace("0.6.57", "0.6.99")
        .into_bytes();
    source
        .feeds
        .lock()
        .unwrap()
        .insert(AppId::Bareed, Ok(tampered));

    let rogue_key = SigningKey::from_bytes(&[99u8; 32]);
    let wrong_key_feed = signed_feed_json(
        &rogue_key,
        "0.9.9",
        1_760_000_000,
        "windows-x64",
        b"rogue",
        None,
        None,
    );
    source
        .feeds
        .lock()
        .unwrap()
        .insert(AppId::Nosos, Ok(wrong_key_feed));

    let tmp = tempfile::tempdir().unwrap();
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        None,
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    let refresh = engine.refresh_all(Lang::En);
    assert!(!refresh.all_offline);
    assert!(matches!(
        engine.entries[AppId::Bareed.index()].availability,
        AppAvailability::FeedUpgradeRequired { .. }
    ));
    assert!(matches!(
        engine.entries[AppId::Nosos.index()].availability,
        AppAvailability::FeedUpgradeRequired { .. }
    ));

    let cancel = AtomicBool::new(false);
    let summary = engine.run_batch(
        Lang::En,
        false,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert_eq!(summary.exit_code, SuiteExitCode::PartialFailure as u8);
    assert_eq!(summary.succeeded.len(), 4);
    assert_eq!(summary.failed.len(), 2);
    let executed = engine.runner.executed.lock().unwrap();
    assert!(
        !executed
            .iter()
            .any(|(id, _)| *id == AppId::Bareed || *id == AppId::Nosos)
    );
}

#[test]
fn s4_feed_failed_app_is_refetched_on_retry_and_keeps_earlier_successes() {
    let keys = signing_keys_for_all();
    let source = FakeSource::new();
    populate_good_feeds(&source, &keys, &[(AppId::Bareed, "0.6.57")]);
    // Nosos feed fails initially (network hiccup).
    source.feeds.lock().unwrap().insert(
        AppId::Nosos,
        Err(UpdateError::Network("temporary outage".into())),
    );

    let tmp = tempfile::tempdir().unwrap();
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        Some(&[AppId::Bareed, AppId::Nosos]),
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    let cancel = AtomicBool::new(false);
    let first = engine.run_batch(
        Lang::En,
        false,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    // Bareed succeeded, Nosos had FeedFailed -> MUST be PartialFailure, NOT Success!
    assert_eq!(first.exit_code, SuiteExitCode::PartialFailure as u8);
    assert_eq!(first.succeeded, vec![AppId::Bareed]);
    assert_eq!(first.failed.len(), 1);
    assert_eq!(first.failed[0].0, AppId::Nosos);

    // Retry while Nosos feed is STILL broken -> must STILL report PartialFailure (never Success!).
    let still_broken = engine.run_batch(
        Lang::En,
        true,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert_eq!(still_broken.exit_code, SuiteExitCode::PartialFailure as u8);
    assert_eq!(still_broken.succeeded, vec![AppId::Bareed]);
    assert_eq!(still_broken.failed.len(), 1);

    // Now fix Nosos's feed and Retry -> refetches Nosos, installs ONLY Nosos, keeps Bareed!
    populate_good_feeds(&engine.source, &keys, &[(AppId::Nosos, "0.1.7")]);
    engine.runner.executed.lock().unwrap().clear();
    let retry = engine.run_batch(
        Lang::En,
        true,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert_eq!(retry.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(retry.succeeded, vec![AppId::Bareed, AppId::Nosos]);
    assert!(retry.failed.is_empty());
    let ran_on_retry: Vec<AppId> = engine
        .runner
        .executed
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(ran_on_retry, vec![AppId::Nosos]);
}

#[test]
fn wrong_hash_and_wrong_publisher_stop_execution_without_stopping_other_apps() {
    let keys = signing_keys_for_all();
    let source = FakeSource::new();
    populate_good_feeds(
        &source,
        &keys,
        &[
            (AppId::Bareed, "0.6.57"),
            (AppId::Nosos, "0.2.0"),
            (AppId::Jadawel, "0.2.0"),
            (AppId::Wathaeq, "0.2.0"),
            (AppId::Rosoom, "0.2.0"),
            (AppId::Shara2e7, "0.2.0"),
        ],
    );
    source
        .installers
        .lock()
        .unwrap()
        .insert(AppId::Wathaeq, Ok(b"corrupted-payload-bytes".to_vec()));

    let tmp = tempfile::tempdir().unwrap();
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    runner.bad_publisher.lock().unwrap().push(AppId::Rosoom);

    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        None,
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    let cancel = AtomicBool::new(false);
    let summary = engine.run_batch(
        Lang::En,
        false,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert_eq!(summary.exit_code, SuiteExitCode::PartialFailure as u8);
    assert_eq!(summary.succeeded.len(), 4);
    assert_eq!(summary.failed.len(), 2);

    // Fix both and Retry failed -> ONLY Wathaeq and Rosoom execute; summary reports all 6 succeeded!
    engine
        .source
        .installers
        .lock()
        .unwrap()
        .insert(AppId::Wathaeq, Ok(b"installer-wathaeq-0.2.0".to_vec()));
    engine.runner.bad_publisher.lock().unwrap().clear();
    engine.runner.executed.lock().unwrap().clear();

    let retry = engine.run_batch(
        Lang::En,
        true,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert_eq!(retry.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(retry.succeeded.len(), 6);
    let mut retried_ids: Vec<AppId> = engine
        .runner
        .executed
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| *id)
        .collect();
    retried_ids.sort_by_key(|id| id.index());
    let mut expected = vec![AppId::Rosoom, AppId::Wathaeq];
    expected.sort_by_key(|id| id.index());
    assert_eq!(retried_ids, expected);
}

#[test]
fn oversize_feed_and_bad_redirect_are_blocked_by_online_source() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut line = String::new();
        let mut reader = BufReader::new(&sock);
        while !line.ends_with("\r\n\r\n") {
            if reader.read_line(&mut line).unwrap() == 0 {
                break;
            }
        }
        let body = vec![b'a'; 70 * 1024];
        write!(
            sock,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        let _ = sock.write_all(&body);
    });
    let mut spec = official_catalog().into_iter().next().unwrap();
    spec.feed_url = format!("http://{addr}/release.json");
    spec.allowed_hosts = vec!["127.0.0.1".into()];
    let online = OnlinePackageSource {
        allow_localhost_http: true,
        log_file: None,
    };
    let err = online.fetch_feed(&spec).unwrap_err();
    assert!(matches!(err, UpdateError::FeedTooLarge), "got {err:?}");
    server.join().unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut line = String::new();
        let mut reader = BufReader::new(&sock);
        while !line.ends_with("\r\n\r\n") {
            if reader.read_line(&mut line).unwrap() == 0 {
                break;
            }
        }
        write!(
            sock,
            "HTTP/1.1 302 Found\r\nLocation: https://evil.example.test/payload.exe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
    });
    spec.feed_url = format!("http://{addr}/release.json");
    let err = online.fetch_feed(&spec).unwrap_err();
    assert!(matches!(err, UpdateError::DisallowedHost(_)), "got {err:?}");
    server.join().unwrap();
}

#[test]
fn s9_streamed_download_reports_real_incremental_bytes_and_failed_row_has_no_invented_progress() {
    let payload = vec![0x5Au8; 256 * 1024];
    let asset = ReleaseAsset {
        size: payload.len() as u64,
        sha256: sha256_hex(&payload),
        url: None,
        filename: Some("NososSetup.exe".into()),
    };
    let body_clone = payload.clone();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut line = String::new();
        let mut reader = BufReader::new(&sock);
        while !line.ends_with("\r\n\r\n") {
            if reader.read_line(&mut line).unwrap() == 0 {
                break;
            }
        }
        write!(
            sock,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body_clone.len()
        )
        .unwrap();
        for chunk in body_clone.chunks(32 * 1024) {
            let _ = sock.write_all(chunk);
            let _ = sock.flush();
        }
    });

    let mut spec = official_catalog().into_iter().nth(1).unwrap();
    spec.download_base_url = format!("http://{addr}");
    spec.allowed_hosts = vec!["127.0.0.1".into()];
    let online = OnlinePackageSource {
        allow_localhost_http: true,
        log_file: None,
    };
    let stage = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    let mut observed = Vec::new();
    let path = online
        .fetch_installer(
            &spec,
            "0.1.7",
            "windows-x64",
            &asset,
            stage.path(),
            &cancel,
            &mut |rx, total| observed.push((rx, total)),
        )
        .unwrap();
    server.join().unwrap();
    assert!(path.is_file());
    assert!(
        observed.iter().any(|&(rx, tot)| rx > 0 && rx < tot),
        "must observe intermediate streamed bytes, got {observed:?}"
    );
    assert_eq!(observed.last().copied(), Some((asset.size, asset.size)));
    assert_eq!(
        format_transfer_progress(12 * 1024 * 1024, 36 * 1024 * 1024, false),
        "12.0 / 36.0 MB (33%)"
    );

    // Failed row MUST NOT display an invented 45% progress bar!
    let mut failed_entry = AppEntry::new(spec, true);
    failed_entry.run_state =
        AppRunState::Failed(SuiteReason::Update(UpdateError::ChecksumMismatch));
    let (show_prog, pct, _) = entry_progress(&failed_entry, Lang::En);
    assert!(!show_prog && pct == 0.0);
}

#[test]
fn already_current_and_unknown_newer_versions_are_unticked_and_never_downgrade() {
    let keys = signing_keys_for_all();
    let source = FakeSource::new();
    populate_good_feeds(
        &source,
        &keys,
        &[
            (AppId::Bareed, "0.6.57"),
            (AppId::Nosos, "0.2.0"),
            (AppId::Jadawel, "0.2.0"),
            (AppId::Wathaeq, "0.2.0"),
            (AppId::Rosoom, "0.2.0"),
            (AppId::Shara2e7, "0.2.0"),
        ],
    );
    let tmp = tempfile::tempdir().unwrap();
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    inspector.installed.lock().unwrap().insert(
        AppId::Bareed,
        InstalledState::Installed(Version::new(0, 6, 56)),
    );
    inspector.installed.lock().unwrap().insert(
        AppId::Nosos,
        InstalledState::Installed(Version::new(0, 2, 0)),
    );
    inspector.installed.lock().unwrap().insert(
        AppId::Jadawel,
        InstalledState::Installed(Version::new(0, 9, 0)),
    );

    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        Some(&[AppId::Bareed, AppId::Nosos, AppId::Jadawel]),
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);

    // V7: Up-to-date and unknown-newer apps are automatically unticked!
    assert!(engine.entries[AppId::Bareed.index()].selected);
    assert!(!engine.entries[AppId::Nosos.index()].selected);
    assert!(!engine.entries[AppId::Nosos.index()].is_selectable());
    assert!(!engine.entries[AppId::Jadawel.index()].selected);
    assert!(!engine.entries[AppId::Jadawel.index()].is_selectable());
    let (nosos_badge, _) = format_entry_badge(&engine.entries[AppId::Nosos.index()], Lang::En);
    assert_eq!(nosos_badge, "Up to date · 0.2.0");

    let cancel = AtomicBool::new(false);
    let summary = engine.run_batch(
        Lang::En,
        false,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert_eq!(summary.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(summary.succeeded, vec![AppId::Bareed]);
    let executed: Vec<AppId> = engine
        .runner
        .executed
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(executed, vec![AppId::Bareed]);
}

#[test]
fn s5_post_install_reinspection_marks_unconfirmed_when_version_not_verified() {
    let keys = signing_keys_for_all();
    let source = FakeSource::new();
    populate_good_feeds(&source, &keys, &[(AppId::Bareed, "0.6.57")]);
    let tmp = tempfile::tempdir().unwrap();
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    // Child exits 0 without actually installing 0.6.57 on disk.
    runner
        .skip_version_update
        .lock()
        .unwrap()
        .push(AppId::Bareed);

    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        Some(&[AppId::Bareed]),
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    let cancel = AtomicBool::new(false);
    let summary = engine.run_batch(
        Lang::En,
        false,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert_eq!(summary.exit_code, SuiteExitCode::Incomplete as u8);
    assert_eq!(summary.unconfirmed, vec![AppId::Bareed]);
    assert!(summary.succeeded.is_empty());
    assert!(matches!(
        engine.entries[AppId::Bareed.index()].run_state,
        AppRunState::Unconfirmed { .. }
    ));
    let (badge, _) = format_entry_badge(&engine.entries[AppId::Bareed.index()], Lang::En);
    assert_eq!(badge, "Couldn't confirm");
    assert!(engine.entries[AppId::Bareed.index()].is_retryable());
}

#[test]
fn s6_cancel_checked_before_and_after_child_stops_remaining_apps() {
    let keys = signing_keys_for_all();
    let tmp = tempfile::tempdir().unwrap();

    // Case A: Cancel fires right after signature verification (before child starts) -> child never executes!
    let source = FakeSource::new();
    populate_good_feeds(&source, &keys, &[(AppId::Bareed, "0.6.57")]);
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_hook = cancel.clone();
    *runner.on_verify.lock().unwrap() = Some(Arc::new(move |_| {
        cancel_hook.store(true, Ordering::Release);
    }));
    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        Some(&[AppId::Bareed]),
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    let summary = engine.run_batch(
        Lang::En,
        false,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert!(summary.cancelled);
    assert_eq!(summary.exit_code, SuiteExitCode::Cancelled as u8);
    assert!(
        engine.runner.executed.lock().unwrap().is_empty(),
        "child must not launch when cancelled right before spawn"
    );

    // Case B: Cancel fires WHILE Bareed's child is running -> Bareed finishes, Nosos never starts!
    let source = FakeSource::new();
    populate_good_feeds(
        &source,
        &keys,
        &[(AppId::Bareed, "0.6.57"), (AppId::Nosos, "0.1.7")],
    );
    source.held.lock().unwrap().push(AppId::Nosos);
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_hook = cancel.clone();
    *runner.on_run.lock().unwrap() = Some(Arc::new(move |id| {
        if id == AppId::Bareed {
            cancel_hook.store(true, Ordering::Release);
        }
    }));
    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        Some(&[AppId::Bareed, AppId::Nosos]),
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    let summary = engine.run_batch(
        Lang::En,
        false,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert!(summary.cancelled);
    assert_eq!(summary.exit_code, SuiteExitCode::Cancelled as u8);
    assert_eq!(summary.succeeded, vec![AppId::Bareed]);
    assert!(matches!(
        engine.entries[AppId::Nosos.index()].run_state,
        AppRunState::Cancelled
    ));
    let ran: Vec<AppId> = engine
        .runner
        .executed
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(ran, vec![AppId::Bareed]);
}

#[test]
fn s7_single_instance_lock_self_update_guard_and_unknown_version_handling() {
    // 1. Per-user single-instance lock rejects a second instance while held.
    let tmp = tempfile::tempdir().unwrap();
    let lock_path = tmp.path().join("MaktabSetup/instance.lock");
    let first = platform::SingleInstanceLock::try_acquire(&lock_path)
        .unwrap()
        .expect("first instance acquires lock");
    assert!(
        platform::SingleInstanceLock::try_acquire(&lock_path)
            .unwrap()
            .is_none(),
        "second instance must be rejected while first holds lock"
    );
    drop(first);
    assert!(
        platform::SingleInstanceLock::try_acquire(&lock_path)
            .unwrap()
            .is_some(),
        "lock must be re-acquirable after first instance exits"
    );

    // 2. Concurrent self-update between refresh_all and install never downgrades!
    let keys = signing_keys_for_all();
    let source = FakeSource::new();
    populate_good_feeds(&source, &keys, &[(AppId::Bareed, "0.6.57")]);
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    inspector.installed.lock().unwrap().insert(
        AppId::Bareed,
        InstalledState::Installed(Version::new(0, 6, 56)),
    );
    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        Some(&[AppId::Bareed]),
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    // Simulate Bareed self-updating to 0.6.58 before Maktab Setup runs it!
    engine.inspector.installed.lock().unwrap().insert(
        AppId::Bareed,
        InstalledState::Installed(Version::new(0, 6, 58)),
    );
    let cancel = AtomicBool::new(false);
    let summary = engine.run_batch(
        Lang::En,
        false,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert_eq!(summary.exit_code, SuiteExitCode::Success as u8);
    assert!(
        engine.runner.executed.lock().unwrap().is_empty(),
        "must not downgrade an app that self-updated in the meantime"
    );

    // 3. Unknown installed version: quiet mode skips and reports incomplete (exit 6);
    // interactive prompt allows replacing when user explicitly confirms.
    let source = FakeSource::new();
    populate_good_feeds(&source, &keys, &[(AppId::Nosos, "0.1.7")]);
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    inspector
        .installed
        .lock()
        .unwrap()
        .insert(AppId::Nosos, InstalledState::InstalledUnknownVersion);
    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        Some(&[AppId::Nosos]),
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    let quiet_res = engine.run_batch(
        Lang::En,
        false,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert_eq!(quiet_res.exit_code, SuiteExitCode::Incomplete as u8);
    assert_eq!(quiet_res.skipped, vec![AppId::Nosos]);
    assert!(engine.runner.executed.lock().unwrap().is_empty());

    struct ConfirmReplace(AtomicUsize);
    impl ProgressObserver for ConfirmReplace {
        fn on_app_update(&self, _: usize, _: &AppEntry, _: BatchProgress) {}
        fn on_open_app(&self, _: &AppSpec, _: bool) -> OpenAppDecision {
            OpenAppDecision::Skip
        }
        fn on_unknown_version(&self, _: &AppSpec, _: &Version) -> OpenAppDecision {
            self.0.fetch_add(1, Ordering::SeqCst);
            OpenAppDecision::CloseAndContinue
        }
    }
    let mut confirm = ConfirmReplace(AtomicUsize::new(0));
    let retry_res = engine.run_batch(Lang::En, true, &cancel, &mut confirm);
    assert_eq!(confirm.0.into_inner(), 1);
    assert_eq!(retry_res.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(retry_res.succeeded, vec![AppId::Nosos]);
}

#[test]
fn open_app_asks_before_closing_and_skipped_app_is_incomplete_and_retryable() {
    struct Decider(OpenAppDecision, Mutex<Vec<AppId>>);
    impl ProgressObserver for Decider {
        fn on_app_update(&self, _: usize, _: &AppEntry, _: BatchProgress) {}
        fn on_open_app(&self, app: &AppSpec, _: bool) -> OpenAppDecision {
            self.1.lock().unwrap().push(app.id);
            self.0
        }
    }

    let keys = signing_keys_for_all();
    let tmp = tempfile::tempdir().unwrap();

    // S3: Case A — user chooses Skip -> Bareed is skipped (incomplete, nonzero exit 6, retryable!), Nosos installs!
    let source = FakeSource::new();
    populate_good_feeds(
        &source,
        &keys,
        &[(AppId::Bareed, "0.6.57"), (AppId::Nosos, "0.2.0")],
    );
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    runner.running.lock().unwrap().push(AppId::Bareed);
    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        Some(&[AppId::Bareed, AppId::Nosos]),
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    let cancel = AtomicBool::new(false);
    let mut decider = Decider(OpenAppDecision::Skip, Mutex::default());
    let summary = engine.run_batch(Lang::En, false, &cancel, &mut decider);
    assert_eq!(*decider.1.lock().unwrap(), vec![AppId::Bareed]);
    assert_eq!(summary.skipped, vec![AppId::Bareed]);
    assert_eq!(summary.succeeded, vec![AppId::Nosos]);
    assert_eq!(
        summary.exit_code,
        SuiteExitCode::Incomplete as u8,
        "S3: skipped open app must return nonzero Incomplete exit code, never 0"
    );
    assert!(engine.entries[AppId::Bareed.index()].is_retryable());

    // Case B: user saves work and chooses Close & continue -> Bareed receives `--quiet --close`!
    let mut close_decider = Decider(OpenAppDecision::CloseAndContinue, Mutex::default());
    let retry = engine.run_batch(Lang::En, true, &cancel, &mut close_decider);
    assert_eq!(retry.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(retry.succeeded, vec![AppId::Bareed, AppId::Nosos]);
    assert!(
        engine
            .runner
            .executed
            .lock()
            .unwrap()
            .contains(&(AppId::Bareed, vec!["--quiet".into(), "--close".into()]))
    );
}

#[test]
fn offline_reports_every_failed_feed_clearly_and_exits_with_offline_code() {
    let keys = signing_keys_for_all();
    let source = FakeSource::new();
    let tmp = tempfile::tempdir().unwrap();
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        None,
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    let refresh = engine.refresh_all(Lang::En);
    assert!(refresh.all_offline);
    assert_eq!(refresh.feed_errors.len(), 6);
    let cancel = AtomicBool::new(false);
    let summary = engine.run_batch(
        Lang::En,
        false,
        &cancel,
        &mut QuietObserver { allow_close: false },
    );
    assert_eq!(summary.exit_code, SuiteExitCode::Offline as u8);
    assert_eq!(summary.failed.len(), 6);
}

#[test]
fn cli_arguments_parse_quiet_apps_lang_close_and_reject_invalid() {
    let parse = |items: &[&str]| CliArgs::parse(items.iter().map(OsString::from));
    assert_eq!(parse(&[]).unwrap(), CliArgs::default());
    assert_eq!(
        parse(&[
            "--quiet",
            "--apps=bareed,Nosos,شرائح",
            "--lang=ar",
            "--close"
        ])
        .unwrap(),
        CliArgs {
            quiet: true,
            apps: Some(vec![AppId::Bareed, AppId::Nosos, AppId::Shara2e7]),
            lang: Some(Lang::Ar),
            close: true,
        }
    );
    assert!(parse(&["--apps="]).is_err());
    assert!(parse(&["--apps=unknownapp"]).is_err());
    assert!(parse(&["--bogus"]).is_err());
}

#[test]
fn v3_v7_v8_s8_layout_assertions_titlebar_and_uptodate_counts() {
    // V8: Titlebar must not contain "MaktabSetup.exe".
    let slint_src = include_str!("../ui/suite_setup.slint");
    assert!(
        !slint_src.contains("\"MaktabSetup.exe\""),
        "V8: titlebar must not display filename MaktabSetup.exe"
    );

    // S8: 1366x768 at 125% scaling (~1092x574 work area) clamps cleanly.
    let (w, h) = platform::clamp_to_work_area(DEFAULT_WIN_W, DEFAULT_WIN_H, 1092.0, 574.0);
    assert!(w <= 1092.0 && h <= 574.0 - 16.0, "got {w}x{h}");

    let (ui, win) = new_test_suite_ui(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    // V7: Nosos is UpToDate (unticked), 5 others need action (ticked) -> count, size, CTA all agree!
    let entries: Vec<AppEntry> = official_catalog()
        .into_iter()
        .map(|spec| {
            let is_nosos = spec.id == AppId::Nosos;
            let mut e = AppEntry::new(spec, !is_nosos);
            if is_nosos {
                e.availability = AppAvailability::UpToDate {
                    installed: Version::new(0, 1, 7),
                };
            } else {
                e.availability = AppAvailability::NotInstalled {
                    latest: Version::new(0, 1, 8),
                };
                e.verified_asset = Some((
                    Version::new(0, 1, 8),
                    ReleaseAsset {
                        size: 40 * 1024 * 1024,
                        sha256: "00".repeat(32),
                        url: None,
                        filename: None,
                    },
                ));
            }
            e
        })
        .collect();

    // --- English (LTR) ---
    ui.set_rtl(false);
    sync_ui_from_entries(&ui, &entries, Lang::En);
    let _ = render_suite_frame(&win, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);

    assert_eq!(ui.get_selected_count(), 5);
    assert_eq!(ui.get_selectable_count(), 5);
    assert_eq!(ui.get_actionable_count(), 5);
    assert_eq!(ui.get_total_size_text(), "200 MB");
    assert_eq!(ui.get_selection_summary(), "5 selected · 200 MB download");
    assert_eq!(ui.get_primary_button_label(), "Install 5 apps");
    assert!(
        !ui.get_apps()
            .row_data(AppId::Nosos.index())
            .unwrap()
            .checked
    );

    let hw = ui.get_layout_header_width();
    let tx = ui.get_layout_text_x();
    let tw = ui.get_layout_text_width();
    let cx = ui.get_layout_controls_x();
    let cy = ui.get_layout_controls_y();
    let ch = ui.get_layout_controls_height();
    let ax = ui.get_layout_artwork_x();
    let ay = ui.get_layout_artwork_y();
    let aw = ui.get_layout_artwork_width();
    let fy = ui.get_layout_footer_y();
    let fh = ui.get_layout_footer_height();
    let wh = ui.get_layout_window_height();

    assert!(
        aw > 0.0 && ax > hw / 2.0,
        "EN Maktab artwork must sit on right half: ax={ax}, aw={aw}"
    );
    assert!(
        tx + tw + 8.0 <= ax,
        "EN header text overlaps artwork: text_end={}, ax={ax}",
        tx + tw
    );
    assert!(
        tx + tw + 8.0 <= cx,
        "EN header text overlaps controls: text_end={}, cx={cx}",
        tx + tw
    );
    assert!(
        cy >= ay && cy + ch <= ui.get_layout_header_height(),
        "Theme controls must fit on the header artwork"
    );
    assert!(
        fy + fh <= wh + 1.0,
        "S8: footer must stay completely inside window height: {} <= {wh}",
        fy + fh
    );

    // --- Arabic (RTL) ---
    ui.set_rtl(true);
    sync_ui_from_entries(&ui, &entries, Lang::Ar);
    let _ = render_suite_frame(&win, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);

    let tx_ar = ui.get_layout_text_x();
    let cx_ar = ui.get_layout_controls_x();
    let cw_ar = ui.get_layout_controls_width();
    let ax_ar = ui.get_layout_artwork_x();
    let aw_ar = ui.get_layout_artwork_width();
    assert!(
        ax_ar + aw_ar < hw / 2.0,
        "V3: AR Maktab artwork must move to left half: art_end={}",
        ax_ar + aw_ar
    );
    assert!(
        ax_ar + aw_ar + 8.0 <= tx_ar,
        "V3/V4: AR artwork overlaps Arabic header text: art_end={}, tx_ar={tx_ar}",
        ax_ar + aw_ar
    );
    assert!(
        cx_ar + cw_ar + 8.0 <= tx_ar,
        "V4: AR controls overlap Arabic header text: ctrl_end={}, tx_ar={tx_ar}",
        cx_ar + cw_ar
    );
    assert_eq!(ui.get_primary_button_label(), "تثبيت 5 تطبيقات");
    assert_eq!(format_size(40 * 1024 * 1024, true), "40 م.ب");
}

#[test]
fn s11_s12_mid_run_language_switch_and_full_per_app_errors() {
    let (ui, _win) = new_test_suite_ui(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    let catalog = official_catalog();
    let mut entries: Vec<AppEntry> = catalog
        .into_iter()
        .map(|s| AppEntry::new(s, true))
        .collect();
    let long_reason_a = "Authenticode verification failed for WathaeqSetup-0.1.7-windows-x64.exe: unexpected signer subject CN=Untrusted Example Corp (expected Open Source Developer Mahmoud Darwish) — file deleted from private staging.";
    let long_reason_b = "Downloaded RosoomSetup-0.1.5-windows-x64.exe did not match the Ed25519-signed SHA-256 digest in release.json after retry; no installer was executed.";
    entries[AppId::Wathaeq.index()].run_state = AppRunState::Failed(SuiteReason::Update(
        UpdateError::AuthenticodeFailed(long_reason_a.into()),
    ));
    entries[AppId::Rosoom.index()].run_state = AppRunState::Failed(SuiteReason::Update(
        UpdateError::LaunchFailed(long_reason_b.into()),
    ));

    let mut snap = UiSnapshot::new(entries);
    snap.mode = SessionMode::AfterBatch { cancelled: false };
    snap.activity = OverallActivity::PartialFail;
    snap.banner = ActiveBanner::PartialFail {
        succeeded: 4,
        failed: 2,
        skipped: 0,
        unconfirmed: 0,
    };
    snap.sync_row_auto_expand(AppId::Wathaeq.index());
    snap.sync_row_auto_expand(AppId::Rosoom.index());

    // Render in English -> both long errors are full (untruncated) & present in Copy all!
    ui.set_rtl(false);
    render_snapshot(&ui, &snap, Lang::En);
    let row_w = ui.get_apps().row_data(AppId::Wathaeq.index()).unwrap();
    let row_r = ui.get_apps().row_data(AppId::Rosoom.index()).unwrap();
    assert!(row_w.expanded && row_w.error_detail.contains("CN=Untrusted Example Corp"));
    assert!(row_r.expanded && row_r.error_detail.contains("Ed25519-signed SHA-256"));
    let all_en = ui.get_all_errors_text();
    assert!(all_en.contains("Wathaeq:") && all_en.contains("Rosoom:"));
    assert!(ui.get_banner_title().contains("Wathaeq") && ui.get_banner_title().contains("Rosoom"));

    // S11: Switch language mid-state to Arabic -> every badge, status, banner, and error re-localizes!
    ui.set_rtl(true);
    render_snapshot(&ui, &snap, Lang::Ar);
    assert!(ui.get_overall_status().contains("اكتمل 4"));
    assert!(ui.get_banner_title().contains("وثائق") && ui.get_banner_title().contains("رسوم"));
    assert!(ui.get_banner_desc().contains("أعد المحاولة"));
    assert_eq!(
        ui.get_apps()
            .row_data(AppId::Wathaeq.index())
            .unwrap()
            .badge_text,
        "فشل · أعد المحاولة"
    );
}

#[test]
fn s13_accessible_mixed_checkbox_live_announcement_prompt_focus_and_rtl_tab_order() {
    let (ui, win) = new_test_suite_ui(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    let slint_src = include_str!("../ui/suite_setup.slint");
    assert!(slint_src.contains("accessible-role: checkbox;"));
    assert!(slint_src.contains("accessible-role: button;"));
    assert!(slint_src.contains("accessible-role: list;"));
    assert!(slint_src.contains("accessible-role: progress-indicator;"));
    assert!(slint_src.contains("accessible-value: root.indeterminate ? \"mixed\""));

    // Mixed state on "Select all" checkbox exposed to screen readers.
    ui.set_all_checked(false);
    ui.set_some_checked(true);
    assert_eq!(ui.get_probe_select_all_value(), "mixed");
    ui.set_all_checked(true);
    assert_eq!(ui.get_probe_select_all_value(), "checked");

    // Z10: Assert REAL phase-driven focus transitions (WITHOUT calling
    // `invoke_focus_prompt()` or `invoke_focus_primary()` manually!).
    ui.set_banner_title("Bareed is currently running".into());
    ui.set_banner_desc("Save your work first.".into());
    ui.set_phase(SuitePhase::OpenApp);
    let _ = render_suite_frame(&win, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    assert!(
        ui.get_live_announcement()
            .contains("Bareed is currently running")
    );
    assert!(
        ui.get_probe_prompt_focused(),
        "Z10: entering OpenApp phase must automatically focus the prompt primary button"
    );

    // Leaving prompt -> Done automatically focuses primary CTA.
    ui.set_has_installed_to_open(true);
    ui.set_phase(SuitePhase::Done);
    let _ = render_suite_frame(&win, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    assert!(
        ui.get_probe_primary_focused(),
        "Z10: entering Done phase must automatically focus footer primary CTA"
    );

    // Offline phase automatically focuses offline Retry button.
    ui.set_phase(SuitePhase::Offline);
    let _ = render_suite_frame(&win, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    assert!(
        ui.get_probe_prompt_focused(),
        "Z10: entering Offline phase must automatically focus offline Retry button"
    );

    // Z10: Real Tab and Shift+Tab (Backtab) focus traversal in BOTH English and Arabic!
    for rtl in [false, true] {
        let (ui_t, win_t) = new_test_suite_ui(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
        ui_t.set_rtl(rtl);
        ui_t.set_phase(SuitePhase::Ready);
        ui_t.set_actionable_count(5);
        let _ = render_suite_frame(&win_t, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
        let press = |key: slint::SharedString| {
            win_t.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: key.clone() });
            win_t.dispatch_event(slint::platform::WindowEvent::KeyReleased { text: key });
        };
        // First traverse both title-bar controls in visual reading order.
        press(slint::platform::Key::Tab.into());
        assert!(
            ui_t.get_probe_minimize_focused(),
            "Z10 (rtl={rtl}): first Tab must focus Minimize"
        );
        press(slint::platform::Key::Tab.into());
        assert!(
            ui_t.get_probe_close_focused(),
            "Z10 (rtl={rtl}): second Tab must focus Close button"
        );
        // Tab through header controls (2 buttons) -> Select-all checkbox.
        press(slint::platform::Key::Tab.into());
        press(slint::platform::Key::Tab.into());
        press(slint::platform::Key::Tab.into());
        assert!(
            ui_t.get_probe_select_all_focused(),
            "Z10 (rtl={rtl}): Tab must reach Select-all checkbox"
        );
        // Shift+Tab (Backtab) moves focus backwards off Select-all, and 2 more Backtabs return to Close!
        press(slint::platform::Key::Backtab.into());
        assert!(
            !ui_t.get_probe_select_all_focused(),
            "Z10 (rtl={rtl}): Shift+Tab must move focus backward from Select-all"
        );
        press(slint::platform::Key::Backtab.into());
        press(slint::platform::Key::Backtab.into());
        assert!(
            ui_t.get_probe_close_focused(),
            "Z10 (rtl={rtl}): Shift+Tab must walk focus back to Close button"
        );
        press(slint::platform::Key::Backtab.into());
        assert!(ui_t.get_probe_minimize_focused());
    }

    ui.set_rtl(true);
    ui.set_is_cancelling(true);
    assert!(ui.get_live_announcement().contains("جارٍ الإلغاء"));
}

#[test]
fn s1_and_s10_release_workflow_enforces_gh_repo_stable_tags_draft_verify_and_checksum_name() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workflow =
        fs::read_to_string(manifest_dir.join("../.github/workflows/maktab-setup-release.yml"))
            .expect("read maktab-setup-release.yml");
    let script =
        fs::read_to_string(manifest_dir.join("../.github/scripts/publish_maktab_setup.sh"))
            .expect("read publish_maktab_setup.sh");
    let docs = fs::read_to_string(manifest_dir.join("../docs/RELEASING.md"))
        .expect("read docs/RELEASING.md");

    // S1: GH_REPO is explicitly set in publish job env.
    assert!(workflow.contains("GH_REPO: ${{ github.repository }}"));
    assert!(workflow.contains("bash .github/scripts/publish_maktab_setup.sh"));
    // Minor: Every stable Kit release (including drafts before promotion) is checked.
    assert!(workflow.contains("verify-published-release"));
    assert!(workflow.contains("types: [created, edited, published]"));
    assert!(workflow.contains("draft release (before promotion)"));
    assert!(
        !workflow.contains("if [[ \"$IS_DRAFT\" == \"true\" || \"$IS_PRERELEASE\" == \"true\" ]]")
    );
    // Z4 + S10 + M3: Stable tag guard, draft-then-publish, already-public refusal,
    // checksum content verification, never mark older as Latest, M3 floor gate.
    assert!(script.contains("^v([0-9]+)\\.([0-9]+)\\.([0-9]+)$"));
    assert!(script.contains("--draft"));
    assert!(script.contains("already published; refusing to overwrite"));
    assert!(script.contains("MaktabSetup-SHA256SUMS.txt"));
    assert!(script.contains("verify_suite_floors.py"));
    assert!(script.contains("--latest=false"));
    assert!(script.contains("missing required asset MaktabSetup-windows-x64.exe"));
    assert!(docs.contains("MaktabSetup-windows-x64.exe"));
    assert!(docs.contains("MaktabSetup-SHA256SUMS.txt"));
    assert!(docs.contains("/releases/latest/download/MaktabSetup-windows-x64.exe"));
    assert!(docs.contains("Feed key rotation & format changes"));
    assert!(docs.contains("suite-setup/floors.json"));
}

#[test]
fn the_licenses_of_the_fonts_and_libraries_ship() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let read = |file: &str| fs::read_to_string(root.join(file)).unwrap();
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let notices = read("suite-setup/THIRD-PARTY-NOTICES.txt");
    assert!(words(&notices).contains(&words(&read("ui/fonts/Alexandria-OFL.txt"))));
    // winit draws window frames on Linux with a font of its own.
    assert!(read("Cargo.lock").contains("name = \"sctk-adwaita\""));
    for part in ["Cantarell", "Understanding Limited"] {
        assert!(notices.contains(part), "{part}");
    }
    let workflow = read(".github/workflows/maktab-setup-release.yml");
    for step in [
        "--from .:maktab-suite-setup --from .:maktab-uninstall",
        "--first suite-setup/THIRD-PARTY-NOTICES.txt --output \"$notices\"",
        "-C release \"$name\" MaktabSetup-NOTICES.txt",
        "\"$app/Contents/Resources/NOTICES.txt\"",
        "MaktabSetup-macos-arm64.zip MaktabSetup-NOTICES.txt \"$sums\"",
    ] {
        assert!(workflow.contains(step), "{step}");
    }
}

#[test]
fn z4_publish_script_matrix_with_fake_gh() {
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
    let script = manifest_dir.join("../.github/scripts/publish_maktab_setup.sh");
    let temp = tempfile::tempdir().unwrap();
    let assets_dir = temp.path().join("assets");
    fs::create_dir_all(&assets_dir).unwrap();
    let exe_bytes = b"signed-maktab-setup-exe";
    let exe_hash = sha256_hex(exe_bytes);
    fs::write(assets_dir.join("MaktabSetup-windows-x64.exe"), exe_bytes).unwrap();
    fs::write(
        assets_dir.join("MaktabSetup-SHA256SUMS.txt"),
        format!("{exe_hash} *MaktabSetup-windows-x64.exe\n"),
    )
    .unwrap();

    // Build M3 floors fixtures + real Ed25519-signed feeds for all 6 apps!
    let keys = signing_keys_for_all();
    let feed_dir = temp.path().join("feeds");
    fs::create_dir_all(&feed_dir).unwrap();
    let write_floors_and_feeds = |floors_path: &Path,
                                  unset_nosos: bool,
                                  nosos_live_ver: &str,
                                  tamper_sig: bool| {
        let mut apps_obj = serde_json::Map::new();
        for id in AppId::ALL {
            let slug = id.slug();
            let key = &keys[&id];
            let pub_hex = encode_hex(key.verifying_key().as_bytes());
            let floor = if id == AppId::Nosos && unset_nosos {
                serde_json::Value::Null
            } else {
                serde_json::Value::String("0.2.0".into())
            };
            let live_ver = if id == AppId::Nosos {
                nosos_live_ver
            } else {
                "0.2.0"
            };
            let mut feed_bytes = signed_feed_json(
                key,
                live_ver,
                2026_0601_0000,
                "windows-x64",
                b"payload",
                None,
                None,
            );
            if tamper_sig && id == AppId::Nosos {
                let mut v: serde_json::Value = serde_json::from_slice(&feed_bytes).unwrap();
                v["signature"] = serde_json::Value::String("00".repeat(64));
                feed_bytes = serde_json::to_vec(&v).unwrap();
            }
            fs::write(feed_dir.join(format!("{slug}.json")), &feed_bytes).unwrap();
            let mut entry = serde_json::Map::new();
            entry.insert("min_new_setup_version".into(), floor);
            entry.insert("public_key_hex".into(), serde_json::Value::String(pub_hex));
            entry.insert(
                "feed_url".into(),
                serde_json::Value::String(format!("https://example.invalid/{slug}/release.json")),
            );
            apps_obj.insert(slug.into(), serde_json::Value::Object(entry));
        }
        let mut root = serde_json::Map::new();
        root.insert("apps".into(), serde_json::Value::Object(apps_obj));
        fs::write(floors_path, serde_json::to_vec_pretty(&root).unwrap()).unwrap();
    };
    let good_floors = temp.path().join("floors-good.json");
    write_floors_and_feeds(&good_floors, false, "0.2.0", false);

    // Fake `gh` script tracking every command and simulating missing/draft/public,
    // interrupted upload (first upload fails leaving draft), and current Latest tag.
    let fake_gh = temp.path().join("fake_gh.sh");
    fs::write(
        &fake_gh,
        r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$FAKE_GH_LOG"
cmd="$1 $2"
case "$cmd" in
  "release view")
    if [[ "$*" == *"--json tagName"* ]]; then
      if [[ -n "${FAKE_CURRENT_LATEST:-}" ]]; then
        echo "$FAKE_CURRENT_LATEST"
      else
        echo "release not found (HTTP 404)" >&2
        exit 1
      fi
    elif [[ "$*" == *"--json isDraft"* ]]; then
      case "$FAKE_RELEASE_STATE" in
        missing)
          echo "release not found (HTTP 404)" >&2
          exit 1
          ;;
        draft) echo "true" ;;
        public) echo "false" ;;
      esac
    elif [[ "$*" == *"--json assets"* ]]; then
      if [[ "${FAKE_MISSING_EXE:-0}" == "1" ]]; then
        echo "MaktabSetup-SHA256SUMS.txt"
      else
        printf 'MaktabSetup-windows-x64.exe\nMaktabSetup-SHA256SUMS.txt\n'
      fi
    fi
    ;;
  "release create")
    exit 0
    ;;
  "release upload")
    if [[ "${FAKE_FAIL_UPLOAD:-0}" == "1" ]]; then
      echo "simulated interrupted upload" >&2
      exit 1
    fi
    exit 0
    ;;
  "release edit")
    exit 0
    ;;
  *)
    echo "unexpected gh args: $*" >&2
    exit 2
    ;;
esac
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_gh, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let run_case = |event: &str,
                    tag: &str,
                    publish: &str,
                    state: &str,
                    missing_exe: bool,
                    fail_upload: bool,
                    current_latest: &str,
                    floors: &Path,
                    assets: &Path| {
        let log = temp.path().join(format!(
            "log-{event}-{tag}-{publish}-{state}-{missing_exe}-{fail_upload}-{current_latest}.txt"
        ));
        let _ = fs::remove_file(&log);
        let out = maktab_kit::update::command_without_console(bash)
            .arg(&script)
            .env("GH_BIN", &fake_gh)
            .env("GH_REPO", "Hamza-Labs-Core/Maktab-Kit")
            .env("EVENT", event)
            .env("TAG", tag)
            .env("PUBLISH", publish)
            .env("ASSETS_DIR", assets)
            .env("FLOORS_FILE", floors)
            .env("FLOORS_FEED_DIR", &feed_dir)
            .env("FAKE_RELEASE_STATE", state)
            .env("FAKE_MISSING_EXE", if missing_exe { "1" } else { "0" })
            .env("FAKE_FAIL_UPLOAD", if fail_upload { "1" } else { "0" })
            .env("FAKE_CURRENT_LATEST", current_latest)
            .env("FAKE_GH_LOG", &log)
            .output()
            .expect("invoke bash publish_maktab_setup.sh");
        let calls = fs::read_to_string(&log).unwrap_or_default();
        (
            out.status.success(),
            calls,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // 1. push + stable + missing -> create draft, upload, verify, publish as Latest.
    let (ok, calls, err) = run_case(
        "push",
        "v0.9.3",
        "false",
        "missing",
        false,
        false,
        "v0.9.2",
        &good_floors,
        &assets_dir,
    );
    assert!(ok, "missing stable must succeed: {err}");
    assert!(calls.contains("release create v0.9.3 --draft"));
    assert!(calls.contains("release upload v0.9.3"));
    assert!(calls.contains("release edit v0.9.3 --draft=false --latest"));

    // 2. Older tag v0.9.3 when v0.10.0 is already Latest -> MUST use --latest=false!
    let (ok, calls, err) = run_case(
        "push",
        "v0.9.3",
        "false",
        "missing",
        false,
        false,
        "v0.10.0",
        &good_floors,
        &assets_dir,
    );
    assert!(
        ok,
        "older tag publish must succeed with --latest=false: {err}"
    );
    assert!(
        calls.contains("release edit v0.9.3 --draft=false --latest=false"),
        "older version must NEVER become Latest: {calls}"
    );

    // 3. Interrupted upload: first attempt creates draft & fails during upload
    //    (never publishes!); retry sees existing draft, uploads with --clobber, publishes!
    let (ok_int, calls_int, err_int) = run_case(
        "push",
        "v0.9.4",
        "false",
        "missing",
        false,
        true,
        "v0.9.3",
        &good_floors,
        &assets_dir,
    );
    assert!(!ok_int && err_int.contains("simulated interrupted upload"));
    assert!(calls_int.contains("release create v0.9.4 --draft"));
    assert!(
        !calls_int.contains("release edit"),
        "interrupted upload must never publish draft"
    );
    let (ok_retry, calls_retry, err_retry) = run_case(
        "push",
        "v0.9.4",
        "false",
        "draft",
        false,
        false,
        "v0.9.3",
        &good_floors,
        &assets_dir,
    );
    assert!(
        ok_retry,
        "retry after interrupted upload must succeed: {err_retry}"
    );
    assert!(!calls_retry.contains("release create"));
    assert!(calls_retry.contains("release upload v0.9.4") && calls_retry.contains("--clobber"));
    assert!(calls_retry.contains("release edit v0.9.4 --draft=false --latest"));

    // 4. push + stable + already public -> MUST FAIL without uploading or editing!
    let (ok, calls, err) = run_case(
        "push",
        "v0.9.3",
        "false",
        "public",
        false,
        false,
        "v0.9.3",
        &good_floors,
        &assets_dir,
    );
    assert!(!ok, "already public release must fail");
    assert!(err.contains("already published"), "{err}");
    assert!(!calls.contains("release upload"));
    assert!(!calls.contains("release edit"));

    // 5. suffixed tag (push AND manual workflow_dispatch with publish=true) -> REJECTED!
    let (ok_p, calls_p, _) = run_case(
        "push",
        "v0.9.3-rc1",
        "false",
        "missing",
        false,
        false,
        "",
        &good_floors,
        &assets_dir,
    );
    assert!(!ok_p && calls_p.is_empty());
    let (ok_m, calls_m, _) = run_case(
        "workflow_dispatch",
        "v0.9.3-rc1",
        "true",
        "missing",
        false,
        false,
        "",
        &good_floors,
        &assets_dir,
    );
    assert!(!ok_m && calls_m.is_empty());

    // 6. manual workflow_dispatch dry run (publish=false) -> exits 0 without touching gh.
    let (ok_d, calls_d, _) = run_case(
        "workflow_dispatch",
        "v0.9.3",
        "false",
        "missing",
        false,
        false,
        "",
        &good_floors,
        &assets_dir,
    );
    assert!(ok_d && calls_d.is_empty());

    // 7. Mismatched SHA-256 checksum content -> FAILS before touching gh!
    let bad_assets = temp.path().join("bad-assets");
    fs::create_dir_all(&bad_assets).unwrap();
    fs::write(bad_assets.join("MaktabSetup-windows-x64.exe"), exe_bytes).unwrap();
    fs::write(
        bad_assets.join("MaktabSetup-SHA256SUMS.txt"),
        format!("{} *MaktabSetup-windows-x64.exe\n", "ff".repeat(32)),
    )
    .unwrap();
    let (ok_sum, calls_sum, err_sum) = run_case(
        "push",
        "v0.9.5",
        "false",
        "missing",
        false,
        false,
        "",
        &good_floors,
        &bad_assets,
    );
    assert!(
        !ok_sum && err_sum.contains("MaktabSetup-SHA256SUMS.txt mismatch"),
        "{err_sum}"
    );
    assert!(
        calls_sum.is_empty(),
        "checksum mismatch must fail before gh calls"
    );

    // 8. missing MaktabSetup-windows-x64.exe asset on release -> fails BEFORE publish edit!
    let (ok_a, calls_a, err_a) = run_case(
        "push",
        "v0.9.3",
        "false",
        "draft",
        true,
        false,
        "",
        &good_floors,
        &assets_dir,
    );
    assert!(!ok_a && err_a.contains("missing required asset"));
    assert!(!calls_a.contains("release edit"));

    // 9. M3 floor gate: unset floor -> FAILS; live signed feed < floor -> FAILS; tampered sig -> FAILS!
    let unset_floors = temp.path().join("floors-unset.json");
    write_floors_and_feeds(&unset_floors, true, "0.2.0", false);
    let (ok_u, calls_u, err_u) = run_case(
        "push",
        "v0.9.6",
        "false",
        "missing",
        false,
        false,
        "",
        &unset_floors,
        &assets_dir,
    );
    assert!(
        !ok_u && err_u.contains("floor (min_new_setup_version) is unset"),
        "{err_u}"
    );
    assert!(calls_u.is_empty());

    let low_floors = temp.path().join("floors-low.json");
    write_floors_and_feeds(&low_floors, false, "0.1.7", false);
    let (ok_l, calls_l, err_l) = run_case(
        "push",
        "v0.9.6",
        "false",
        "missing",
        false,
        false,
        "",
        &low_floors,
        &assets_dir,
    );
    assert!(
        !ok_l && err_l.contains("below required new-setup floor"),
        "{err_l}"
    );
    assert!(calls_l.is_empty());

    let bad_sig_floors = temp.path().join("floors-badsig.json");
    write_floors_and_feeds(&bad_sig_floors, false, "0.2.0", true);
    let (ok_s, calls_s, err_s) = run_case(
        "push",
        "v0.9.6",
        "false",
        "missing",
        false,
        false,
        "",
        &bad_sig_floors,
        &assets_dir,
    );
    assert!(
        !ok_s && err_s.contains("Ed25519 signature verification failed"),
        "{err_s}"
    );
    assert!(calls_s.is_empty());
}

#[test]
fn z1_summarize_never_reports_success_when_selected_actionable_apps_stay_idle() {
    let key = SigningKey::from_bytes(&[91u8; 32]);
    let mut keys = HashMap::new();
    keys.insert(AppId::Bareed, key.clone());
    keys.insert(AppId::Nosos, key.clone());
    let specs: Vec<AppSpec> = test_catalog_with_keys(&keys)
        .into_iter()
        .filter(|s| matches!(s.id, AppId::Bareed | AppId::Nosos))
        .collect();
    let payload_b = b"bareed-ok".to_vec();
    let payload_n = b"nosos-ok".to_vec();
    let feed_n = signed_feed_json(
        &key,
        "0.2.0",
        2026_0501_0000,
        "windows-x64",
        &payload_n,
        None,
        None,
    );

    let source = FakeSource::new();
    source.feeds.lock().unwrap().insert(
        AppId::Bareed,
        Err(UpdateError::Network("temporary failure".into())),
    );
    source
        .feeds
        .lock()
        .unwrap()
        .insert(AppId::Nosos, Ok(feed_n));
    source
        .installers
        .lock()
        .unwrap()
        .insert(AppId::Bareed, Ok(payload_b.clone()));
    source
        .installers
        .lock()
        .unwrap()
        .insert(AppId::Nosos, Ok(payload_n));

    let installed = Arc::new(Mutex::new(HashMap::new()));
    let inspector = FakeInspector {
        installed: installed.clone(),
        exe_root: PathBuf::new(),
    };
    let runner = FakeRunner::with_installed(installed);
    let mut engine = SuiteEngine::new(specs, None, "windows-x64", source, runner, inspector, None);
    engine.refresh_all(Lang::En);
    // Z1: Even if Bareed were marked Done while Nosos is still selected + Idle + NotInstalled,
    // `summarize()` must NEVER silently drop Nosos into Success!
    engine.entries[0].run_state = AppRunState::Done {
        version: Version::new(0, 7, 0),
        was_update: false,
    };
    let direct_summary = engine.summarize(Lang::En, false);
    assert_eq!(
        direct_summary.skipped,
        vec![AppId::Nosos],
        "Z1: summarize must classify selected Idle actionable app as incomplete"
    );
    assert_eq!(
        direct_summary.exit_code,
        SuiteExitCode::Incomplete as u8,
        "Z1: selected Idle actionable app (Nosos) must never be reported as Success"
    );
    // Reset Bareed back to FeedFailed, fix its feed, and verify ReloadFailedFeeds
    // leaves Nosos Idle & Install available (Z1 Ready-screen behavior), while
    // ContinueBatch (`run_batch(..., true)`) installs BOTH Bareed and Nosos (M4)!
    engine.entries[0].run_state = AppRunState::Idle;
    let feed_b = signed_feed_json(
        &key,
        "0.7.0",
        2026_0501_0000,
        "windows-x64",
        &payload_b,
        None,
        None,
    );
    engine
        .source
        .feeds
        .lock()
        .unwrap()
        .insert(AppId::Bareed, Ok(feed_b));
    let reload = engine.retry_failed_feeds_with_cancel(Lang::En, &SuiteCancel::new());
    assert!(reload.feed_errors.is_empty());
    assert_eq!(engine.entries[1].run_state, AppRunState::Idle);
    let pres = evaluate_suite_presentation(
        &engine.entries,
        PresentationPhase::Ready,
        false,
        false,
        Lang::En,
    );
    assert!(pres.primary_enabled && pres.actionable_count == 2);

    let cancel = AtomicBool::new(false);
    let mut obs = QuietObserver { allow_close: false };
    let summary = engine.run_batch(Lang::En, true, &cancel, &mut obs);
    assert_eq!(summary.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(summary.succeeded, vec![AppId::Bareed, AppId::Nosos]);
}

#[test]
fn z2_pre_launch_recheck_handles_unreadable_unknown_version_before_installing() {
    let key = SigningKey::from_bytes(&[92u8; 32]);
    let mut keys = HashMap::new();
    keys.insert(AppId::Nosos, key.clone());
    let specs: Vec<AppSpec> = test_catalog_with_keys(&keys)
        .into_iter()
        .filter(|s| s.id == AppId::Nosos)
        .collect();
    let payload_n = b"nosos-0.2.0".to_vec();
    let feed_n = signed_feed_json(
        &key,
        "0.2.0",
        2026_0501_0000,
        "windows-x64",
        &payload_n,
        None,
        None,
    );

    let source = FakeSource::new();
    source
        .feeds
        .lock()
        .unwrap()
        .insert(AppId::Nosos, Ok(feed_n));
    source
        .installers
        .lock()
        .unwrap()
        .insert(AppId::Nosos, Ok(payload_n));

    struct FlippingInspector {
        calls: Arc<Mutex<usize>>,
    }
    impl InstallInspector for FlippingInspector {
        fn inspect(&self, _app: &AppSpec) -> InstalledState {
            let mut c = self.calls.lock().unwrap();
            *c += 1;
            if *c <= 2 {
                InstalledState::NotInstalled
            } else {
                InstalledState::InstalledUnknownVersion
            }
        }
        fn executable_path(&self, _app: &AppSpec) -> Option<PathBuf> {
            None
        }
    }

    let inspector = FlippingInspector {
        calls: Arc::new(Mutex::new(0)),
    };
    let runner = FakeRunner::with_installed(Arc::new(Mutex::new(HashMap::new())));
    let mut engine = SuiteEngine::new(specs, None, "windows-x64", source, runner, inspector, None);
    engine.refresh_all(Lang::En);
    let cancel = AtomicBool::new(false);
    let mut obs = QuietObserver { allow_close: false };
    let summary = engine.run_batch(Lang::En, false, &cancel, &mut obs);
    assert!(
        engine.runner.executed.lock().unwrap().is_empty(),
        "Z2: quiet mode must NOT silently install when pre-launch recheck sees InstalledUnknownVersion"
    );
    assert_eq!(summary.exit_code, SuiteExitCode::Incomplete as u8);
}

#[test]
fn z9_old_replayed_feed_below_builtin_min_version_is_rejected() {
    let key = SigningKey::from_bytes(&[93u8; 32]);
    let mut keys = HashMap::new();
    keys.insert(AppId::Bareed, key.clone());
    let mut specs: Vec<AppSpec> = test_catalog_with_keys(&keys)
        .into_iter()
        .filter(|s| s.id == AppId::Bareed)
        .collect();
    specs[0].min_version = Some(Version::new(0, 6, 58));
    let old_payload = b"old-bareed".to_vec();
    let old_feed = signed_feed_json(
        &key,
        "0.6.10",
        2025_0101_0000,
        "windows-x64",
        &old_payload,
        None,
        None,
    );
    let source = FakeSource::new();
    source
        .feeds
        .lock()
        .unwrap()
        .insert(AppId::Bareed, Ok(old_feed));
    let installed = Arc::new(Mutex::new(HashMap::new()));
    let inspector = FakeInspector {
        installed: installed.clone(),
        exe_root: PathBuf::new(),
    };
    let runner = FakeRunner::with_installed(installed);
    let mut engine = SuiteEngine::new(specs, None, "windows-x64", source, runner, inspector, None);
    engine.refresh_all(Lang::En);
    assert!(
        matches!(
            engine.entries[0].availability,
            AppAvailability::NotAvailableHereYet { .. }
        ),
        "Z9/Minor: replayed old feed below built-in min_version must be rejected as NotAvailableHereYet, got {:?}",
        engine.entries[0].availability
    );
    assert!(!engine.entries[0].selected);
    assert!(engine.entries[0].verified_asset.is_none());
}

#[test]
fn y3_partial_fail_cancel_button_says_close() {
    let (ui, win) = new_test_suite_ui(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    ui.set_rtl(false);
    ui.set_phase(SuitePhase::PartialFail);
    let _ = render_suite_frame(&win, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    // Titlebar Close button AND footer Close button must both expose "Close" (no "Cancel")!
    let close_en: Vec<_> =
        i_slint_backend_testing::ElementHandle::find_by_accessible_label(&ui, "Close").collect();
    assert!(
        close_en.len() >= 2,
        "Y3: PartialFail footer button must say Close (found {} Close buttons)",
        close_en.len()
    );
    assert!(
        i_slint_backend_testing::ElementHandle::find_by_accessible_label(&ui, "Cancel")
            .next()
            .is_none(),
        "Y3: PartialFail must not show Cancel"
    );

    ui.set_rtl(true);
    let _ = render_suite_frame(&win, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    let close_ar: Vec<_> =
        i_slint_backend_testing::ElementHandle::find_by_accessible_label(&ui, "إغلاق").collect();
    assert!(
        close_ar.len() >= 2,
        "Y3: PartialFail Arabic footer button must say إغلاق (found {})",
        close_ar.len()
    );
}

#[test]
fn y1_y2_y4_window_sizing_scroll_to_failed_and_banner_edge_alignment() {
    let catalog = official_catalog();
    let entries: Vec<AppEntry> = catalog
        .into_iter()
        .map(|spec| {
            let mut e = AppEntry::new(spec, true);
            e.availability = AppAvailability::NotInstalled {
                latest: Version::new(1, 0, 0),
            };
            e
        })
        .collect();

    // Y1: At normal default height (680x650), all 6 rows fit cleanly without clipping.
    let (ui, win) = new_test_suite_ui(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    ui.set_phase(SuitePhase::Ready);
    sync_ui_from_entries(&ui, &entries, Lang::En);
    let _ = render_suite_frame(&win, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    assert!(
        ui.get_layout_list_content_height() <= ui.get_layout_list_height() + 2.0,
        "Y1: normal 680x650 window must fit all 6 rows without cutting off the 6th (content={} > list={})",
        ui.get_layout_list_content_height(),
        ui.get_layout_list_height()
    );

    // Y1 + Y2: On a small screen (680x560), list scrolls cleanly and scroll-to-row moves to failed row!
    let (ui_sm, win_sm) = new_test_suite_ui(680, 560);
    ui_sm.set_phase(SuitePhase::PartialFail);
    sync_ui_from_entries(&ui_sm, &entries, Lang::En);
    let _ = render_suite_frame(&win_sm, 680, 560);
    assert!(
        ui_sm.get_layout_list_content_height() > ui_sm.get_layout_list_height(),
        "Y1: small screen must scroll when rows exceed list height"
    );
    ui_sm.invoke_scroll_to_row(4);
    let _ = render_suite_frame(&win_sm, 680, 560);
    assert!(
        ui_sm.get_layout_list_viewport_y() < 0.0,
        "Y2: scroll-to-row(4) must scroll the list down to reveal failed row"
    );

    // Y4: OpenApp banner actions align cleanly with the card's trailing edge in EN and AR!
    for rtl in [false, true] {
        ui.set_rtl(rtl);
        ui.set_phase(SuitePhase::OpenApp);
        ui.set_banner_title("Bareed is currently running".into());
        ui.set_banner_desc("Save your work first.".into());
        let _ = render_suite_frame(&win, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
        let card_w = ui.get_layout_banner_card_width();
        let act_x = ui.get_layout_banner_actions_x();
        let act_w = ui.get_layout_banner_actions_width();
        assert!(act_w > 60.0, "OpenApp action buttons must have real width");
        if !rtl {
            let right_gap = card_w - (act_x + act_w);
            assert!(
                (right_gap - 12.0).abs() <= 2.0,
                "Y4 EN: Close & continue must align with card right padding (12px), got gap={right_gap}"
            );
        } else {
            assert!(
                (act_x - 12.0).abs() <= 2.0,
                "Y4 AR: OpenApp buttons must align with card left padding (12px), got x={act_x}"
            );
        }
    }
}

#[test]
fn z3_cancel_between_verify_and_spawn_and_pinned_image_cannot_be_swapped() {
    let key = SigningKey::from_bytes(&[94u8; 32]);
    let mut keys = HashMap::new();
    keys.insert(AppId::Nosos, key.clone());
    let specs: Vec<AppSpec> = test_catalog_with_keys(&keys)
        .into_iter()
        .filter(|s| s.id == AppId::Nosos)
        .collect();
    let payload = b"nosos-0.2.0".to_vec();
    let feed = signed_feed_json(
        &key,
        "0.2.0",
        2026_0501_0000,
        "windows-x64",
        &payload,
        None,
        None,
    );

    let source = FakeSource::new();
    source.feeds.lock().unwrap().insert(AppId::Nosos, Ok(feed));
    source
        .installers
        .lock()
        .unwrap()
        .insert(AppId::Nosos, Ok(payload.clone()));
    let installed = Arc::new(Mutex::new(HashMap::new()));
    let inspector = FakeInspector {
        installed: installed.clone(),
        exe_root: PathBuf::new(),
    };
    let runner = FakeRunner::with_installed(installed);
    let cancel = Arc::new(SuiteCancel::new());
    let cancel_hook = cancel.clone();
    // Cancel arrives AFTER Installing is shown / after signature check, RIGHT BEFORE begin_commit!
    *runner.on_before_commit.lock().unwrap() = Some(Arc::new(move |_| {
        cancel_hook.request_cancel();
    }));

    let mut engine = SuiteEngine::new(specs, None, "windows-x64", source, runner, inspector, None);
    engine.refresh_all(Lang::En);
    let mut obs = QuietObserver { allow_close: false };
    let summary = engine.run_batch_with_cancel(Lang::En, false, &cancel, &mut obs);
    assert!(summary.cancelled);
    assert_eq!(summary.exit_code, SuiteExitCode::Cancelled as u8);
    assert!(
        engine.runner.executed.lock().unwrap().is_empty(),
        "Z3: cancel right before begin_commit must never spawn the child setup"
    );

    // Also prove StagedUpdate::with_verified_image keeps the file pinned & verifiable during execution,
    // staging it in a private 0700 folder with 0600 permissions just like production.
    let mut stage_builder = tempfile::Builder::new();
    stage_builder.prefix("maktab-z3-stage-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        stage_builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let tmp = stage_builder.tempdir().unwrap();
    let img = tmp.path().join("NososSetup.exe");
    fs::write(&img, &payload).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&img, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let staged = StagedUpdate {
        version: "0.2.0".into(),
        target: "windows-x64".into(),
        path: img.clone(),
        asset: ReleaseAsset {
            size: payload.len() as u64,
            sha256: sha256_hex(&payload),
            url: None,
            filename: None,
        },
    };
    let mut ran = false;
    staged
        .with_verified_image(|pinned| {
            ran = true;
            assert_eq!(fs::read(pinned).unwrap(), payload);
            #[cfg(windows)]
            {
                // On Windows, `open_image` holds the file open without FILE_SHARE_DELETE,
                // so attempting to delete or swap the file while pinned must fail!
                assert!(
                    fs::remove_file(&img).is_err(),
                    "Z3: pinned staged image must not be replaceable/deletable while held"
                );
            }
            Ok(())
        })
        .unwrap();
    assert!(ran);

    // Production launch-path cancel test (strengthened Z3): call the REAL
    // `SystemInstallerRunner::run_quiet_setup_inner` with our real `StagedUpdate`
    // and cancel right between `verify_signature` and `gate.begin_commit()` —
    // proves `Command::status` is NEVER spawned even when `staged` is verified!
    let prod_runner = SystemInstallerRunner {
        authenticode: AuthenticodePolicy::Skip,
        log_file: None,
    };
    let prod_gate = CancelGate::new();
    let prod_spec = engine.entries[0].spec.clone();
    let prod_err = prod_runner
        .run_quiet_setup_inner(&prod_spec, &staged, Lang::En, true, &prod_gate, || {
            assert!(prod_gate.request_cancel());
        })
        .unwrap_err();
    assert!(
        matches!(prod_err, RunQuietError::Cancelled),
        "Z3 production launch path must return Cancelled before Command::status, got {prod_err:?}"
    );

    // On Unix, with_verified_image must refuse group/world-writable staged files
    // and staged files reached through a symlink (never relaxing UnsafePath).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&img, fs::Permissions::from_mode(0o664)).unwrap();
        let bad_mode_err = staged.with_verified_image(|_| Ok(())).unwrap_err();
        assert!(
            matches!(bad_mode_err, UpdateError::UnsafePath(_)),
            "Z3/Unix: group-writable staged file must be refused with UnsafePath, got {bad_mode_err:?}"
        );

        let real_target = tmp.path().join("real-target.exe");
        fs::write(&real_target, &payload).unwrap();
        fs::set_permissions(&real_target, fs::Permissions::from_mode(0o600)).unwrap();
        let sym_path = tmp.path().join("sym-installer.exe");
        std::os::unix::fs::symlink(&real_target, &sym_path).unwrap();
        let sym_dir = tmp.path().join("sym-dir");
        std::os::unix::fs::symlink(tmp.path(), &sym_dir).unwrap();

        let sym_dir_staged = StagedUpdate {
            path: sym_dir.join("real-target.exe"),
            ..staged.clone()
        };
        let sym_dir_err = sym_dir_staged.with_verified_image(|_| Ok(())).unwrap_err();
        assert!(
            matches!(sym_dir_err, UpdateError::UnsafePath(_)),
            "Z3/Unix: staged file behind symlinked parent dir must be refused with UnsafePath, got {sym_dir_err:?}"
        );

        let sym_staged = StagedUpdate {
            path: sym_path,
            ..staged
        };
        let sym_err = sym_staged.with_verified_image(|_| Ok(())).unwrap_err();
        assert!(
            matches!(sym_err, UpdateError::UnsafePath(_) | UpdateError::Io(_)),
            "Z3/Unix: symlinked staged file must be refused (O_NOFOLLOW/UnsafePath), got {sym_err:?}"
        );
    }
}

#[test]
fn x6_must_close_manually_exit_code_marks_app_skipped_incomplete_and_retryable() {
    let key = SigningKey::from_bytes(&[95u8; 32]);
    let mut keys = HashMap::new();
    keys.insert(AppId::Nosos, key.clone());
    let specs: Vec<AppSpec> = test_catalog_with_keys(&keys)
        .into_iter()
        .filter(|s| s.id == AppId::Nosos)
        .collect();
    let payload = b"nosos-0.2.0".to_vec();
    let feed = signed_feed_json(
        &key,
        "0.2.0",
        2026_0501_0000,
        "windows-x64",
        &payload,
        None,
        None,
    );
    let source = FakeSource::new();
    source.feeds.lock().unwrap().insert(AppId::Nosos, Ok(feed));
    source
        .installers
        .lock()
        .unwrap()
        .insert(AppId::Nosos, Ok(payload));
    let installed = Arc::new(Mutex::new(HashMap::new()));
    let inspector = FakeInspector {
        installed: installed.clone(),
        exe_root: PathBuf::new(),
    };
    let runner = FakeRunner::with_installed(installed);
    runner
        .must_close_manually
        .lock()
        .unwrap()
        .push(AppId::Nosos);

    let mut engine = SuiteEngine::new(specs, None, "windows-x64", source, runner, inspector, None);
    engine.refresh_all(Lang::En);
    let cancel = SuiteCancel::new();
    let mut obs = QuietObserver { allow_close: true };
    let summary = engine.run_batch_with_cancel(Lang::En, false, &cancel, &mut obs);
    assert_eq!(summary.exit_code, SuiteExitCode::Incomplete as u8);
    assert_eq!(summary.skipped, vec![AppId::Nosos]);
    assert!(engine.entries[0].is_retryable());
}

#[test]
fn z5_prompt_coordinator_cancel_before_or_during_registration_never_hangs() {
    // 1. Cancel wins BEFORE register() -> returns None immediately.
    let coord = Arc::new(PromptCoordinator::new());
    coord.cancel_and_wake();
    assert!(coord.register().is_none());

    // 2. Worker registers & waits in rx.recv(), then UI calls cancel_and_wake() -> wakes with Cancel!
    coord.reset();
    let rx = coord
        .register()
        .expect("should register when not cancelled");
    let coord_bg = coord.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        coord_bg.cancel_and_wake();
    });
    let decision = rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("Z5: prompt must wake promptly on cancel without hanging");
    handle.join().unwrap();
    assert_eq!(decision, OpenAppDecision::Cancel);
}

#[cfg(windows)]
#[test]
fn z6_windows_named_session_mutex_blocks_second_instance_without_fallback() {
    let name = format!(
        r"Local\MaktabSetup-Test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let first = platform::SingleInstanceLock::acquire_named_mutex(&name)
        .unwrap()
        .expect("first mutex acquire must succeed");
    assert!(
        platform::SingleInstanceLock::acquire_named_mutex(&name)
            .unwrap()
            .is_none(),
        "Z6: second instance on same user session must be blocked by named mutex"
    );
    drop(first);
    assert!(
        platform::SingleInstanceLock::acquire_named_mutex(&name)
            .unwrap()
            .is_some(),
        "re-acquire after first drops must succeed"
    );
}

#[test]
fn z7_startup_cleans_stale_staging_dirs_skips_active_and_symlinks_and_reports_io() {
    let temp = tempfile::tempdir().unwrap();

    // M1: Unrelated name format (`maktab-suite-stage-backup`) MUST SURVIVE!
    let backup_named = temp.path().join("maktab-suite-stage-backup");
    fs::create_dir_all(&backup_named).unwrap();
    fs::write(backup_named.join("important.dat"), b"keep-backup").unwrap();

    // M1: Matching 16-hex name WITHOUT our ownership marker MUST SURVIVE!
    let unmarked = temp.path().join("maktab-suite-stage-0123456789abcdef");
    fs::create_dir_all(unmarked.join("nosos")).unwrap();
    fs::write(
        unmarked.join("nosos/NososSetup-0.2.0-windows-x64.exe"),
        b"unmarked",
    )
    .unwrap();
    fs::write(unmarked.join(platform::STAGE_LOCK_FILE), b"").unwrap();

    // M1: Matching 16-hex name WITH valid marker but WITHOUT lock file MUST SURVIVE!
    let no_lock = temp.path().join("maktab-suite-stage-fedcba9876543210");
    fs::create_dir_all(&no_lock).unwrap();
    fs::write(
        no_lock.join(platform::STAGE_MARKER_FILE),
        platform::STAGE_MARKER_CONTENT,
    )
    .unwrap();

    // M1: Active staging dir with valid marker + held exclusive lock MUST SURVIVE!
    let active = temp.path().join("maktab-suite-stage-1111222233334444");
    fs::create_dir_all(&active).unwrap();
    fs::write(
        active.join(platform::STAGE_MARKER_FILE),
        platform::STAGE_MARKER_CONTENT,
    )
    .unwrap();
    let active_lock = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(active.join(platform::STAGE_LOCK_FILE))
        .unwrap();
    active_lock.try_lock().unwrap();

    // M1: Valid stale staging dir (exact 16-hex + valid marker + unlocked lock +
    // known staged download) MUST BE CLEANED cleanly!
    let stale_clean = temp.path().join("maktab-suite-stage-aaaa0000bbbb1111");
    fs::create_dir_all(stale_clean.join("nosos")).unwrap();
    fs::write(
        stale_clean.join(platform::STAGE_MARKER_FILE),
        platform::STAGE_MARKER_CONTENT,
    )
    .unwrap();
    fs::write(stale_clean.join(platform::STAGE_LOCK_FILE), b"").unwrap();
    // A stale stage containing unsigned bytes must survive even when the
    // filename matches the updater convention.
    let stale_with_unknown = temp.path().join("maktab-suite-stage-cccc2222dddd3333");
    fs::create_dir_all(stale_with_unknown.join("nosos")).unwrap();
    fs::write(
        stale_with_unknown.join(platform::STAGE_MARKER_FILE),
        platform::STAGE_MARKER_CONTENT,
    )
    .unwrap();
    fs::write(stale_with_unknown.join(platform::STAGE_LOCK_FILE), b"").unwrap();
    fs::write(
        stale_with_unknown.join("nosos/NososSetup-partial.exe"),
        b"partial",
    )
    .unwrap();
    fs::write(stale_with_unknown.join("nosos/user-notes.txt"), b"keep-me").unwrap();

    // Symlink/junction target matching 16-hex format must NEVER be followed or deleted!
    let outside = temp.path().join("outside-victim");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("precious.txt"), b"keep").unwrap();
    fs::write(
        outside.join(platform::STAGE_MARKER_FILE),
        platform::STAGE_MARKER_CONTENT,
    )
    .unwrap();
    fs::write(outside.join(platform::STAGE_LOCK_FILE), b"").unwrap();
    let link_stage = temp.path().join("maktab-suite-stage-eeeeeeeeffffffff");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link_stage).unwrap();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link_stage)
            .arg(&outside)
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    let cleaned = platform::cleanup_stale_staging_dirs(temp.path(), &AtomicBool::new(false));
    assert_eq!(cleaned, 1, "only stale_clean should be completely removed");
    assert!(!stale_clean.exists(), "M1: valid stale dir must be cleaned");
    assert!(
        backup_named.join("important.dat").is_file(),
        "M1: non-matching maktab-suite-stage-backup must survive"
    );
    assert!(
        unmarked
            .join("nosos/NososSetup-0.2.0-windows-x64.exe")
            .is_file(),
        "M1: unmarked 16-hex staging dir must survive"
    );
    assert!(
        no_lock.exists(),
        "M1: staging dir without lock file must survive"
    );
    assert!(
        active.exists(),
        "M1: active locked staging dir must survive"
    );
    assert!(
        stale_with_unknown
            .join("nosos/NososSetup-partial.exe")
            .exists(),
        "M1: preserve partial files without proof"
    );
    assert_eq!(
        fs::read(stale_with_unknown.join("nosos/user-notes.txt")).unwrap(),
        b"keep-me",
        "M1: unknown file inside staging dir must never be recursively deleted"
    );
    assert_eq!(
        fs::read(outside.join("precious.txt")).unwrap(),
        b"keep",
        "M1: cleanup must never follow symlinks/junctions"
    );
    drop(active_lock);

    // Strengthened disk-full test: real failed `Write` through injected writer!
    struct DiskFullWriter;
    impl Write for DiskFullWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "no space left on device",
            ))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let write_err = platform::write_stage_marker_to(&mut DiskFullWriter).unwrap_err();
    assert_eq!(write_err.kind(), std::io::ErrorKind::StorageFull);
    let io_reason = SuiteReason::StagingIo(write_err.to_string());
    assert!(
        io_reason
            .localize(Lang::En)
            .contains("no space left on device")
    );
    assert!(io_reason.localize(Lang::Ar).contains("تعذّر تجهيز"));
}

#[test]
fn z8_unknown_format_or_rotated_key_prompts_download_latest_without_retry_and_detects_newer_suite()
{
    let wrong_key = SigningKey::from_bytes(&[88u8; 32]);
    let right_key = SigningKey::from_bytes(&[89u8; 32]);
    let mut keys = HashMap::new();
    keys.insert(AppId::Bareed, right_key);
    let specs: Vec<AppSpec> = test_catalog_with_keys(&keys)
        .into_iter()
        .filter(|s| s.id == AppId::Bareed)
        .collect();
    let payload = b"bareed-0.7.0".to_vec();
    let rotated_key_feed = signed_feed_json(
        &wrong_key,
        "0.7.0",
        2026_0501_0000,
        "windows-x64",
        &payload,
        None,
        None,
    );

    let source = FakeSource::new();
    source
        .feeds
        .lock()
        .unwrap()
        .insert(AppId::Bareed, Ok(rotated_key_feed));
    let installed = Arc::new(Mutex::new(HashMap::new()));
    let inspector = FakeInspector {
        installed: installed.clone(),
        exe_root: PathBuf::new(),
    };
    let runner = FakeRunner::with_installed(installed);
    let mut engine = SuiteEngine::new(specs, None, "windows-x64", source, runner, inspector, None);
    engine.refresh_all(Lang::En);

    assert!(
        matches!(
            engine.entries[0].availability,
            AppAvailability::FeedUpgradeRequired { .. }
        ),
        "Z8: rotated key / unknown format must classify as FeedUpgradeRequired, got {:?}",
        engine.entries[0].availability
    );
    assert!(
        !engine.entries[0].is_retryable(),
        "Z8: FeedUpgradeRequired must NOT offer endless Retry"
    );
    let msg = engine.entries[0].detail_reason(Lang::En).unwrap();
    assert!(msg.contains("releases/latest"), "{msg}");

    // Self-update version detection: stable newer tag -> Some, prerelease or same -> None.
    assert_eq!(
        parse_newer_suite_version("0.9.2", "v0.9.3"),
        Some(Version::new(0, 9, 3))
    );
    assert_eq!(parse_newer_suite_version("0.9.2", "v0.9.2"), None);
    assert_eq!(parse_newer_suite_version("0.9.2", "v0.9.3-rc1"), None);
}

#[test]
fn z9_per_user_watermark_blocks_replayed_older_published_timestamp() {
    let key = SigningKey::from_bytes(&[96u8; 32]);
    let mut keys = HashMap::new();
    keys.insert(AppId::Nosos, key.clone());
    let specs: Vec<AppSpec> = test_catalog_with_keys(&keys)
        .into_iter()
        .filter(|s| s.id == AppId::Nosos)
        .collect();
    let p_new = b"nosos-0.2.0".to_vec();
    let p_old = b"nosos-0.1.9".to_vec();
    let newer_feed = signed_feed_json(
        &key,
        "0.2.0",
        2026_0601_0000,
        "windows-x64",
        &p_new,
        None,
        None,
    );
    let replayed_feed = signed_feed_json(
        &key,
        "0.1.9",
        2026_0501_0000,
        "windows-x64",
        &p_old,
        None,
        None,
    );

    let wm_dir = tempfile::tempdir().unwrap();
    let source = FakeSource::new();
    source
        .feeds
        .lock()
        .unwrap()
        .insert(AppId::Nosos, Ok(newer_feed));
    let installed = Arc::new(Mutex::new(HashMap::new()));
    let inspector = FakeInspector {
        installed: installed.clone(),
        exe_root: PathBuf::new(),
    };
    let runner = FakeRunner::with_installed(installed);
    let mut engine = SuiteEngine::new(specs, None, "windows-x64", source, runner, inspector, None)
        .with_watermark_root(Some(wm_dir.path().to_path_buf()));
    engine.refresh_all(Lang::En);
    assert!(matches!(
        engine.entries[0].availability,
        AppAvailability::NotInstalled { .. }
    ));

    // Replaying an older validly signed feed (even above min_version) is rejected by watermark!
    engine
        .source
        .feeds
        .lock()
        .unwrap()
        .insert(AppId::Nosos, Ok(replayed_feed));
    engine.refresh_all(Lang::En);
    assert!(
        matches!(
            engine.entries[0].availability,
            AppAvailability::FeedFailed { .. }
        ),
        "Z9: per-user watermark must block replayed older published feed"
    );
}

/// Renders Maktab Setup states as PNG files into `$MAKTAB_SUITE_SCREENSHOTS`
/// using the headless software renderer:
/// - Normal screen (680x650) for EN/AR, light/dark across ready, progress,
///   open-app, partial-fail (scrolled to failed row), offline, and done
/// - Small screen (680x560) proving scrollbar + edge fade when overflowing (Y1)
///
/// `cargo test -p maktab-suite-setup -- --ignored --exact tests::screenshots`
#[test]
#[ignore = "writes PNG files; run on its own"]
fn screenshots() {
    let folder = PathBuf::from(
        std::env::var_os("MAKTAB_SUITE_SCREENSHOTS").unwrap_or_else(|| "screenshots/suite".into()),
    );
    fs::create_dir_all(&folder).unwrap();

    let (w, h) = (DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    let (ui, window) = new_test_suite_ui(w, h);

    let catalog = official_catalog();
    let sample_rows = |ui: &SuiteSetup, rtl: bool, mode: &str| -> ModelRc<AppRowData> {
        let sizes = [55, 38, 39, 38, 37, 38];
        let versions = ["0.6.59", "0.1.9", "0.1.10", "0.1.8", "0.1.7", "0.1.8"];
        let rows: Vec<AppRowData> = catalog
            .iter()
            .enumerate()
            .map(|(i, spec)| {
                let is_nosos = spec.id == AppId::Nosos;
                let (badge_en, badge_ar, tone, show_prog, prog, meta, failed, blocked, err_detail) =
                    match mode {
                        "open-app" => match spec.id {
                            AppId::Bareed => (
                                "App running",
                                "قيد التشغيل",
                                4,
                                false,
                                0.0,
                                "",
                                false,
                                true,
                                "",
                            ),
                            AppId::Nosos => (
                                "Up to date · 0.1.9",
                                "محدّث · 0.1.9",
                                2,
                                false,
                                0.0,
                                "",
                                false,
                                false,
                                "",
                            ),
                            AppId::Jadawel => (
                                "Installed (0.1.8)",
                                "تم التثبيت (0.1.8)",
                                3,
                                true,
                                1.0,
                                "100%",
                                false,
                                false,
                                "",
                            ),
                            _ => ("Waiting", "في الانتظار", 0, false, 0.0, "", false, false, ""),
                        },
                        "partial-fail" => match spec.id {
                            AppId::Wathaeq => (
                                "Failed · Retry",
                                "فشل · أعد المحاولة",
                                5,
                                false,
                                0.0,
                                "",
                                true,
                                false,
                                if rtl {
                                    "لم يطابق الملف المنزّل بصمة SHA-256 الموقّعة في release.json."
                                } else {
                                    "Downloaded file did not match the signed SHA-256 digest in release.json."
                                },
                            ),
                            AppId::Nosos => (
                                "Up to date · 0.1.9",
                                "محدّث · 0.1.9",
                                2,
                                false,
                                0.0,
                                "",
                                false,
                                false,
                                "",
                            ),
                            AppId::Bareed => (
                                "Updated (0.6.59)",
                                "تم التحديث (0.6.59)",
                                3,
                                false,
                                0.0,
                                "",
                                false,
                                false,
                                "",
                            ),
                            _ => ("Installed", "تم التثبيت", 3, false, 0.0, "", false, false, ""),
                        },
                        "offline" => (
                            "Offline",
                            "دون اتصال",
                            5,
                            false,
                            0.0,
                            "",
                            true,
                            false,
                            "",
                        ),
                        "done" => match spec.id {
                            AppId::Bareed => (
                                "Updated (0.6.59)",
                                "تم التحديث (0.6.59)",
                                3,
                                false,
                                0.0,
                                "",
                                false,
                                false,
                                "",
                            ),
                            AppId::Nosos => (
                                "Up to date · 0.1.9",
                                "محدّث · 0.1.9",
                                2,
                                false,
                                0.0,
                                "",
                                false,
                                false,
                                "",
                            ),
                            _ => ("Installed", "تم التثبيت", 3, false, 0.0, "", false, false, ""),
                        },
                        _ => match spec.id {
                            AppId::Bareed => (
                                "Update 0.6.58 → 0.6.59",
                                "تحديث من 0.6.58 إلى 0.6.59",
                                1,
                                false,
                                0.0,
                                "",
                                false,
                                false,
                                "",
                            ),
                            AppId::Nosos => (
                                "Up to date · 0.1.9",
                                "محدّث · 0.1.9",
                                2,
                                false,
                                0.0,
                                "",
                                false,
                                false,
                                "",
                            ),
                            _ => (
                                "Not installed",
                                "غير مثبّت",
                                0,
                                false,
                                0.0,
                                "",
                                false,
                                false,
                                "",
                            ),
                        },
                    };
                AppRowData {
                    removable: cfg!(unix) && matches!(tone, 1..=3),
                    id: spec.id.slug().into(),
                    name_en: spec.name_en.clone().into(),
                    name_ar: spec.name_ar.clone().into(),
                    desc_en: spec.desc_en.clone().into(),
                    desc_ar: spec.desc_ar.clone().into(),
                    accent: parse_hex_color(&spec.accent_hex),
                    icon: icon_for(ui, spec.id),
                    checked: !is_nosos,
                    can_select: !is_nosos,
                    version_text:format!("v{}",versions[i]).into(),
                    size_text: if rtl {
                        format!("{} م.ب", sizes[i]).into()
                    } else {
                        format!("{} MB", sizes[i]).into()
                    },
                    badge_text: if badge_en=="Not installed" {
                        format!("{} · {}",if rtl {"جديد"}else{"New"},versions[i]).into()
                    } else if tone==3 {
                        let label=match (rtl,i==0) {(true,true)=>"تم التحديث",(true,false)=>"تم التثبيت",(false,true)=>"Updated",_=>"Installed"};
                        format!("{label} · {}",versions[i]).into()
                    } else {if rtl {badge_ar}else{badge_en}.into()},
                    badge_tone: tone,
                    show_progress: show_prog,
                    progress: prog,
                    progress_meta: meta.into(),
                    is_failed: failed,
                    is_blocked: blocked,
                    error_summary: "".into(),
                    copy_command: Default::default(),
                    error_detail: err_detail.into(),
                    download_url: "".into(),
                    expanded: false,
                }
            })
            .collect();
        ModelRc::new(VecModel::from(rows))
    };

    let render_at = |name: &str, rw: u32, rh: u32| {
        let (rw, rh) = (rw * 2, rh * 2);
        window
            .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
        let pixels = render_suite_frame(&window, rw, rh);
        assert!(
            ui.get_layout_footer_y() + ui.get_layout_footer_height() <= rh as f32 / 2.0 + 1.0,
            "{name} footer outside visible window"
        );
        let file = fs::File::create(folder.join(format!("{name}.png"))).unwrap();
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), rw, rh);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&bytes)
            .unwrap();
    };

    let shots = [
        (
            "progress-en-dark",
            false,
            true,
            "progress",
            SuitePhase::Running,
            w,
            h,
        ),
        (
            "progress-ar-light",
            true,
            false,
            "progress",
            SuitePhase::Running,
            w,
            h,
        ),
        (
            "small-screen-en-dark",
            false,
            true,
            "ready",
            SuitePhase::Ready,
            680,
            560,
        ),
        (
            "small-screen-ar-light",
            true,
            false,
            "ready",
            SuitePhase::Ready,
            680,
            560,
        ),
        (
            "install-en-light",
            false,
            false,
            "ready",
            SuitePhase::Ready,
            w,
            h,
        ),
        (
            "install-en-dark",
            false,
            true,
            "ready",
            SuitePhase::Ready,
            w,
            h,
        ),
        (
            "install-ar-light",
            true,
            false,
            "ready",
            SuitePhase::Ready,
            w,
            h,
        ),
        (
            "install-ar-dark",
            true,
            true,
            "ready",
            SuitePhase::Ready,
            w,
            h,
        ),
        // Y1: Small-screen 680x560 screenshots showing scrollbar & bottom edge fade
        (
            "small-screen-en-light",
            false,
            false,
            "ready",
            SuitePhase::Ready,
            680,
            560,
        ),
        (
            "small-screen-ar-dark",
            true,
            true,
            "ready",
            SuitePhase::Ready,
            680,
            560,
        ),
        (
            "progress-en-light",
            false,
            false,
            "progress",
            SuitePhase::Running,
            w,
            h,
        ),
        (
            "progress-ar-dark",
            true,
            true,
            "progress",
            SuitePhase::Running,
            w,
            h,
        ),
        // Y: EN/AR + light/dark for open-app, partial-fail, offline, and done
        (
            "open-app-en-light",
            false,
            false,
            "open-app",
            SuitePhase::OpenApp,
            w,
            h,
        ),
        (
            "open-app-en-dark",
            false,
            true,
            "open-app",
            SuitePhase::OpenApp,
            w,
            h,
        ),
        (
            "open-app-ar-light",
            true,
            false,
            "open-app",
            SuitePhase::OpenApp,
            w,
            h,
        ),
        (
            "open-app-ar-dark",
            true,
            true,
            "open-app",
            SuitePhase::OpenApp,
            w,
            h,
        ),
        (
            "partial-fail-en-light",
            false,
            false,
            "partial-fail",
            SuitePhase::PartialFail,
            w,
            h,
        ),
        (
            "partial-fail-en-dark",
            false,
            true,
            "partial-fail",
            SuitePhase::PartialFail,
            w,
            h,
        ),
        (
            "partial-fail-ar-light",
            true,
            false,
            "partial-fail",
            SuitePhase::PartialFail,
            w,
            h,
        ),
        (
            "partial-fail-ar-dark",
            true,
            true,
            "partial-fail",
            SuitePhase::PartialFail,
            w,
            h,
        ),
        (
            "offline-en-light",
            false,
            false,
            "offline",
            SuitePhase::Offline,
            w,
            h,
        ),
        (
            "offline-en-dark",
            false,
            true,
            "offline",
            SuitePhase::Offline,
            w,
            h,
        ),
        (
            "offline-ar-light",
            true,
            false,
            "offline",
            SuitePhase::Offline,
            w,
            h,
        ),
        (
            "offline-ar-dark",
            true,
            true,
            "offline",
            SuitePhase::Offline,
            w,
            h,
        ),
        (
            "done-en-light",
            false,
            false,
            "done",
            SuitePhase::Done,
            w,
            h,
        ),
        ("done-en-dark", false, true, "done", SuitePhase::Done, w, h),
        ("done-ar-light", true, false, "done", SuitePhase::Done, w, h),
        ("done-ar-dark", true, true, "done", SuitePhase::Done, w, h),
        (
            "updating-en-light",
            false,
            false,
            "updating",
            SuitePhase::Ready,
            w,
            h,
        ),
        (
            "updating-en-dark",
            false,
            true,
            "updating",
            SuitePhase::Ready,
            w,
            h,
        ),
        (
            "updating-ar-light",
            true,
            false,
            "updating",
            SuitePhase::Ready,
            w,
            h,
        ),
        (
            "updating-ar-dark",
            true,
            true,
            "updating",
            SuitePhase::Ready,
            w,
            h,
        ),
        (
            "update-failed-en-light",
            false,
            false,
            "update-failed",
            SuitePhase::Ready,
            w,
            h,
        ),
        (
            "update-failed-en-dark",
            false,
            true,
            "update-failed",
            SuitePhase::Ready,
            w,
            h,
        ),
        (
            "update-failed-ar-light",
            true,
            false,
            "update-failed",
            SuitePhase::Ready,
            w,
            h,
        ),
        (
            "update-failed-ar-dark",
            true,
            true,
            "update-failed",
            SuitePhase::Ready,
            w,
            h,
        ),
    ];

    for (name, rtl, dark, mode, phase, rw, rh) in shots {
        ui.set_rtl(rtl);
        ui.set_dark(dark);
        ui.set_phase(phase);
        ui.set_is_cancelling(false);
        ui.set_show_download_latest(false);
        ui.set_update_text("".into());
        ui.set_all_checked(true);
        ui.set_some_checked(true);
        ui.set_selected_count(5);
        ui.set_selectable_count(5);
        ui.set_actionable_count(5);
        ui.set_total_size_text(if rtl { "207 م.ب" } else { "207 MB" }.into());
        #[cfg(unix)]
        {
            ui.set_destination(crate::unix::bareed_label(rtl).into());
            ui.set_second_destination(crate::unix::destination_label(rtl).into());
        }
        #[cfg(windows)]
        ui.set_destination(r"C:\Users\Name\AppData\Local\Programs".into());
        ui.set_selection_summary(
            if rtl {
                "5 محددة · تنزيل 207 م.ب"
            } else {
                "5 selected · 207 MB download"
            }
            .into(),
        );
        ui.set_primary_button_label(
            if mode == "ready" {
                if rtl {
                    "تثبيت 4 وتحديث 1"
                } else {
                    "Install 4 and update 1"
                }
            } else {
                ""
            }
            .into(),
        );
        ui.set_all_errors_text("".into());
        ui.set_banner_desc("".into());
        ui.set_banner_title("".into());
        ui.set_primary_enabled(mode == "ready" || mode == "done" || mode == "partial-fail");
        ui.set_has_retryable(mode == "partial-fail");
        ui.set_has_installed_to_open(mode == "done" || mode == "partial-fail");
        ui.set_apps(sample_rows(&ui, rtl, mode));
        ui.invoke_scroll_to_row(0);
        match mode {
            "updating" | "update-failed" => {
                let snap = if mode == "updating" {
                    updating_snapshot()
                } else {
                    update_failed_snapshot()
                };
                render_snapshot(&ui, &snap, Lang::from_rtl(rtl));
            }
            "progress" => {
                let lang = Lang::from_rtl(rtl);
                let snap = running_snapshot();
                render_snapshot(&ui, &snap, lang);
                #[cfg(windows)]
                ui.set_destination(r"C:\Users\Name\AppData\Local\Programs".into());
            }
            "open-app" => {
                ui.set_overall_progress(0.34);
                ui.set_overall_pct_text("34%".into());
                ui.set_overall_status(
                    if rtl {
                        "بانتظار إغلاق بريد…"
                    } else {
                        "Waiting for Bareed to close…"
                    }
                    .into(),
                );
                ui.set_banner_title(
                    if rtl {
                        "تطبيق بريد قيد التشغيل حالياً"
                    } else {
                        "Bareed is currently running"
                    }
                    .into(),
                );
                ui.set_banner_desc(
                    if rtl {
                        "احفظ عملك في بريد ثم اختر إغلاق ومتابعة، أو تخطّ التحديث الآن."
                    } else {
                        "Save your work in Bareed before closing it, or skip it for now."
                    }
                    .into(),
                );
                ui.set_banner_primary_label(
                    if rtl {
                        "إغلاق ومتابعة"
                    } else {
                        "Close & continue"
                    }
                    .into(),
                );
            }
            "partial-fail" => {
                ui.set_overall_progress(0.80);
                ui.set_overall_pct_text("80%".into());
                ui.set_overall_status(
                    if rtl {
                        "اكتمل 4 · فشل 1 (وثائق)"
                    } else {
                        "4 finished · 1 failed (Wathaeq)"
                    }
                    .into(),
                );
                ui.set_banner_title(
                    if rtl {
                        "تعذّر تثبيت وثائق"
                    } else {
                        "Wathaeq wasn't installed"
                    }
                    .into(),
                );
                ui.set_banner_desc(
                    if rtl {
                        "ملف التنزيل تالف. أعد المحاولة."
                    } else {
                        "The download was damaged. Try again."
                    }
                    .into(),
                );
                ui.set_all_errors_text(
                    "Wathaeq: Downloaded file did not match the signed SHA-256 digest in release.json."
                        .into(),
                );
                // Y2: Scroll to the first failed row (Wathaeq = index 5) so its error is visible!
                ui.invoke_scroll_to_row(AppId::Wathaeq.index() as i32);
            }
            "offline" => {
                ui.set_banner_title(
                    if rtl {
                        "لا يوجد اتصال بالإنترنت"
                    } else {
                        "No internet connection"
                    }
                    .into(),
                );
                ui.set_banner_desc(
                    if rtl {
                        "يحتاج إعداد مكتب للاتصال لتنزيل الحزم الموقّعة. أعد الاتصال وحاول مجدداً."
                    } else {
                        "Maktab Setup needs a connection to fetch signed installers. Reconnect and try again."
                    }
                    .into(),
                );
            }
            "done" => {
                ui.set_overall_progress(1.0);
                ui.set_overall_pct_text(
                    if rtl {
                        "التطبيقات الستة محدّثة"
                    } else {
                        "All 6 up to date"
                    }
                    .into(),
                );
                ui.set_overall_status(
                    if rtl {
                        "اكتمل تثبيت وتحديث 5 تطبيقات"
                    } else {
                        "5 apps installed and updated"
                    }
                    .into(),
                );
            }
            _ => {}
        }
        render_at(name, rw, rh);
        if cfg!(unix) && matches!(name, "install-en-dark" | "install-ar-light") {
            ui.set_removal_index(1);
            render_at(&name.replace("install", "uninstall"), rw, rh);
            ui.set_delete_data(true);
            render_at(&name.replace("install", "delete-data"), rw, rh);
            ui.set_delete_data(false);
            ui.set_removal_index(-1);
        }
    }

    ui.set_dark(true);
    for lang in [Lang::En, Lang::Ar] {
        ui.set_rtl(lang.is_rtl());
        for (name, snap) in changed_states(lang) {
            render_snapshot(&ui, &snap, lang);
            #[cfg(windows)]
            ui.set_destination(r"C:\Users\Name\AppData\Local\Programs".into());
            let first = snap.expanded.iter().position(|open| *open).unwrap_or(0);
            ui.invoke_scroll_to_row(first as i32);
            let suffix = if lang.is_rtl() { "ar" } else { "en" };
            render_at(&format!("{name}-{suffix}-dark"), w, h);
        }
        for (name, snap) in footer_states() {
            render_snapshot(&ui, &snap, lang);
            #[cfg(windows)]
            ui.set_destination(r"C:\Users\Name\AppData\Local\Programs".into());
            ui.invoke_scroll_to_row(0);
            let suffix = if lang.is_rtl() { "ar" } else { "en" };
            render_at(&format!("small-{name}-{suffix}-dark"), 620, 460);
        }
    }
    for (name, pixels) in notice_frames() {
        let file = fs::File::create(folder.join(format!("{name}.png"))).unwrap();
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), 800, 300);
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

/// The small window of a slow first run, at twice the size.
fn notice_frames() -> Vec<(String, Vec<slint::Rgb8Pixel>)> {
    let _ = slint::platform::set_platform(Box::new(SuiteHeadlessPlatform));
    let ui = crate::SetupNotice::new().unwrap();
    let window = SUITE_TEST_WINDOW
        .with(|slot| slot.borrow().clone())
        .unwrap();
    window.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
    ui.show().unwrap();
    let mut frames = Vec::new();
    for (language, rtl) in [("en", false), ("ar", true)] {
        for (theme, dark) in [("dark", true), ("light", false)] {
            for (state, waiting) in [("preparing", false), ("waiting", true)] {
                ui.set_rtl(rtl);
                ui.set_dark(dark);
                ui.set_waiting(waiting);
                let name = format!("notice-{state}-{language}-{theme}");
                frames.push((name.clone(), render_suite_frame(&window, 800, 300)));
                assert_eq!(ui.get_layout_message_cut(), 0.0, "{name} is cut off");
            }
        }
    }
    frames
}

#[test]
fn the_small_window_shows_every_message_in_full() {
    let frames = notice_frames();
    assert_eq!(frames.len(), 8);
    for (i, (name, pixels)) in frames.iter().enumerate() {
        assert!(
            frames[..i].iter().all(|(_, other)| other != pixels),
            "{name} looks like another state"
        );
    }
}

#[cfg(windows)]
#[test]
fn the_window_closes_by_itself_only_between_installs() {
    assert!(!crate::home::is_idle(&running_snapshot()));
    let mut snap = running_snapshot();
    for (mode, idle) in [
        (SessionMode::Checking, true),
        (SessionMode::AfterCheck { cancelled: false }, true),
        (SessionMode::Running, false),
        (SessionMode::PromptOpenApp, false),
        (SessionMode::PromptUnknownVersion, false),
        (SessionMode::AfterBatch { cancelled: false }, true),
        (SessionMode::AfterBatch { cancelled: true }, true),
    ] {
        snap.mode = mode;
        assert_eq!(crate::home::is_idle(&snap), idle, "{mode:?}");
    }
}

/// The moments of a run whose wording depends on what is going on, drawn by the
/// same code as the window.
fn changed_states(lang: Lang) -> Vec<(&'static str, UiSnapshot)> {
    let set = |snap: &mut UiSnapshot, from: usize, state: AppRunState| {
        for entry in &mut snap.entries[from..] {
            entry.run_state = state.clone();
        }
    };
    let everything = 245 * 1024 * 1024;
    let all_in = |snap: &mut UiSnapshot| {
        set(snap, 2, AppRunState::Ready);
        snap.overall_progress = 1.0;
        snap.activity = OverallActivity::Running(BatchProgress {
            received: everything,
            total: everything,
        });
    };

    let mut downloaded = running_snapshot();
    all_in(&mut downloaded);

    let mut failed = running_snapshot();
    all_in(&mut failed);
    set(
        &mut failed,
        0,
        AppRunState::Done {
            version: Version::new(0, 2, 0),
            was_update: false,
        },
    );
    failed.entries[5].run_state = AppRunState::Failed(SuiteReason::Update(
        maktab_kit::update::status::UpdateError::ChecksumMismatch,
    ));
    failed.mode = SessionMode::AfterBatch { cancelled: false };
    failed.activity = OverallActivity::PartialFail;
    failed.banner = ActiveBanner::PartialFail {
        succeeded: 5,
        failed: 1,
        skipped: 0,
        unconfirmed: 0,
    };

    let mut full_disk = failed.clone();
    full_disk.entries[5].run_state = AppRunState::Failed(SuiteReason::NoSpace {
        needed: 152 * 1024 * 1024,
        disk: "C".into(),
    });

    let mut cancelled = running_snapshot();
    all_in(&mut cancelled);
    cancelled.entries[1].run_state = cancelled.entries[0].run_state.clone();
    set(&mut cancelled, 2, AppRunState::Cancelled);
    cancelled.mode = SessionMode::AfterBatch { cancelled: true };
    cancelled.activity = OverallActivity::None;
    cancelled.banner = ActiveBanner::Cancelled {
        succeeded: 2,
        remaining: 4,
    };

    let mut question = running_snapshot();
    question.entries[1].run_state = AppRunState::WaitingClose;
    question.mode = SessionMode::PromptOpenApp;
    question.banner = ActiveBanner::OpenApp {
        app_en: question.entries[1].spec.name_en.clone(),
        app_ar: question.entries[1].spec.name_ar.clone(),
        supports_close: true,
    };

    let mut stop_install = running_snapshot();
    stop_install.cancelling = true;
    stop_install.finishing.insert(1);
    // Two and four setups had started; the one behind them never will.
    let mut stop_two = stop_install.clone();
    stop_two.entries[2].run_state = AppRunState::Installing;
    stop_two.entries[3].run_state = AppRunState::Installing;
    stop_two.finishing.insert(2);
    let mut stop_four = stop_two.clone();
    stop_four.entries[4].run_state = AppRunState::Installing;
    stop_four.finishing.extend([3, 4]);
    // Cancelled while its file was still being checked: it never starts.
    let mut stop_check = running_snapshot();
    stop_check.cancelling = true;
    let mut stop_download = running_snapshot();
    stop_download.entries[1].run_state = AppRunState::Ready;
    stop_download.cancelling = true;

    let mut states = vec![
        ("downloaded", downloaded),
        ("failed", failed),
        ("full-disk", full_disk),
        ("cancelled", cancelled),
        ("question", question),
        ("cancelling-install", stop_install),
        ("cancelling-two", stop_two),
        ("cancelling-four", stop_four),
        ("cancelling-check", stop_check),
        ("cancelling-download", stop_download),
    ];
    for (_, snap) in &mut states {
        for i in 0..snap.entries.len() {
            snap.sync_row_auto_expand(i);
        }
        assert!(!snap.presentation(lang).primary_button_label.is_empty());
    }
    states
}

#[test]
fn the_window_never_says_more_than_what_is_true() {
    let (ui, _window) = new_test_suite_ui(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    for lang in [Lang::En, Lang::Ar] {
        let rtl = lang.is_rtl();
        ui.set_rtl(rtl);
        for (name, snap) in changed_states(lang) {
            render_snapshot(&ui, &snap, lang);
            let bar = ui.get_overall_progress();
            let beside = ui.get_overall_pct_text().to_string();
            let button = ui.get_primary_button_label().to_string();
            let spoken = ui.get_live_announcement().to_string();
            let word = |en: &'static str, ar: &'static str| if rtl { ar } else { en };
            match name {
                "downloaded" => {
                    let want = word(
                        "100% downloaded · 245 / 245 MB",
                        "تم تنزيل 100% · 245 / 245 م.ب",
                    );
                    assert_eq!(beside, want);
                }
                "failed" | "full-disk" => {
                    assert!((bar - 5.0 / 6.0).abs() < 0.001, "{name}: {bar}");
                    assert_eq!(beside, word("5 of 6 done", "اكتمل 5 من 6"));
                }
                "cancelled" => {
                    assert!((bar - 2.0 / 6.0).abs() < 0.001, "{name}: {bar}");
                    assert_eq!(beside, word("2 of 6 done", "اكتمل 2 من 6"));
                }
                "question" => {
                    assert_eq!(button, word("Waiting for your answer", "بانتظار ردّك"));
                }
                "cancelling-install" => assert!(
                    spoken.contains(word("Nosos will finish installing", "سيكتمل تثبيت نصوص")),
                    "{spoken}"
                ),
                "cancelling-two" => assert!(
                    spoken.contains(word(
                        "Nosos and Jadawel will finish installing. Nothing else will start.",
                        "سيكتمل تثبيت نصوص وجداول، ولن يبدأ غيرهما.",
                    )),
                    "{spoken}"
                ),
                "cancelling-four" => assert!(
                    spoken.contains(word(
                        "4 apps will finish installing. Nothing else will start.",
                        "سيكتمل تثبيت 4 تطبيقات، ولن يبدأ غيرها.",
                    )),
                    "{spoken}"
                ),
                "cancelling-check" | "cancelling-download" => assert!(
                    spoken.contains(word("Nothing more will be installed", "لن يُثبَّت شيء آخر")),
                    "{spoken}"
                ),
                other => panic!("unchecked state {other}"),
            }
            if name == "full-disk" {
                let errors = ui.get_all_errors_text().to_string();
                assert!(
                    errors.contains(word("on drive C.", "على القرص \u{200e}C.")),
                    "{errors}"
                );
            }
        }
    }

    // One byte short of everything is not 100%.
    let mut snap = running_snapshot();
    snap.overall_progress = 0.999;
    render_snapshot(&ui, &snap, Lang::En);
    assert!(ui.get_overall_pct_text().starts_with("99% downloaded"));
    // The question is the news once nothing else is going on.
    let mut entries = running_snapshot().entries;
    for entry in &mut entries[1..] {
        entry.run_state = AppRunState::Ready;
    }
    entries[1].run_state = AppRunState::WaitingClose;
    assert_eq!(
        crate::running_status(&entries, false),
        "Waiting for your answer"
    );
}

/// Every set of footer buttons the window can show.
fn footer_states() -> Vec<(&'static str, UiSnapshot)> {
    let idle = |updates: usize, current: usize| {
        let mut snap = running_snapshot();
        for (i, entry) in snap.entries.iter_mut().enumerate() {
            entry.run_state = AppRunState::Idle;
            if i < updates {
                entry.availability = AppAvailability::UpdateAvailable {
                    installed: Version::new(0, 1, 0),
                    latest: Version::new(0, 2, 0),
                };
            } else if i < updates + current {
                entry.availability = AppAvailability::UpToDate {
                    installed: Version::new(0, 2, 0),
                };
            }
        }
        snap.activity = OverallActivity::None;
        snap.mode = SessionMode::AfterCheck { cancelled: false };
        snap
    };
    let offline = |entry: &mut AppEntry| {
        entry.availability = AppAvailability::FeedFailed {
            installed: InstalledState::NotInstalled,
            reason: SuiteReason::Update(UpdateError::Network("offline".into())),
            offline: true,
        };
    };
    let mut unchecked = idle(2, 0);
    offline(&mut unchecked.entries[5]);
    let mut no_network = idle(0, 0);
    no_network.entries.iter_mut().for_each(offline);
    no_network.banner = ActiveBanner::Offline;
    let mut none_chosen = idle(0, 0);
    for entry in &mut none_chosen.entries {
        entry.selected = false;
    }
    let mut checking = idle(0, 0);
    checking.mode = SessionMode::Checking;
    let mut stopped_check = idle(0, 0);
    stopped_check.mode = SessionMode::AfterCheck { cancelled: true };
    let mut done = running_snapshot();
    let finished = done.entries[0].run_state.clone();
    for entry in &mut done.entries {
        entry.run_state = finished.clone();
    }
    done.mode = SessionMode::AfterBatch { cancelled: false };
    done.activity = OverallActivity::Done;
    done.overall_progress = 1.0;

    let mut states = vec![
        ("ready", idle(0, 0)),
        ("ready-mixed", idle(2, 0)),
        ("ready-current", idle(0, 6)),
        ("ready-none", none_chosen),
        ("ready-unchecked", unchecked),
        ("offline", no_network),
        ("checking", checking),
        ("check-cancelled", stopped_check),
        ("done", done),
    ];
    states.extend(changed_states(Lang::En));
    states
}

#[test]
fn the_footer_shows_whole_words_at_the_smallest_size() {
    for (w, h) in [(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32), (620, 460)] {
        let (ui, window) = new_test_suite_ui(w, h);
        for lang in [Lang::En, Lang::Ar] {
            ui.set_rtl(lang.is_rtl());
            for (name, snap) in footer_states() {
                render_snapshot(&ui, &snap, lang);
                ui.set_destination(r"C:\Users\Name\AppData\Local\Programs".into());
                // Elsewhere this line is a folder, which may be shortened.
                ui.set_second_destination("".into());
                let _ = render_suite_frame(&window, w, h);
                let at = format!("{name} {lang:?} {w}x{h}");
                assert!(ui.get_layout_footer_note_cut() < 0.5, "note: {at}");
                assert!(ui.get_layout_footer_buttons_cut() < 0.5, "buttons: {at}");
                let (x, width) = (
                    ui.get_layout_footer_buttons_x(),
                    ui.get_layout_footer_buttons_width(),
                );
                assert!(
                    x >= 0.0 && x + width <= w as f32 - 49.0,
                    "buttons leave the window: {at} ({x} + {width})"
                );
            }
        }
    }
}

/// Every app is current, and Maktab downloads its own new version.
fn updating_snapshot() -> UiSnapshot {
    let entries = official_catalog().into_iter().map(|spec| {
        let mut entry = AppEntry::new(spec, true);
        entry.availability = AppAvailability::UpToDate {
            installed: Version::new(0, 2, 0),
        };
        entry
    });
    let mut snap = UiSnapshot::new(entries.collect());
    snap.mode = SessionMode::AfterCheck { cancelled: false };
    snap.own_update = OwnUpdate::Downloading {
        received: 9 * 1024 * 1024,
        total: 21 * 1024 * 1024,
    };
    snap
}

fn update_failed_snapshot() -> UiSnapshot {
    let mut snap = updating_snapshot();
    snap.own_update = OwnUpdate::None;
    snap.newer = ActiveBanner::UpdateFailed {
        version: Version::new(0, 9, 37),
    };
    snap
}

#[test]
fn maktab_shows_its_own_update_beside_a_usable_window() {
    let (ui, _window) = new_test_suite_ui(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    for (lang, status, failed) in [
        (
            Lang::En,
            "Updating Maktab… 42%",
            "Maktab could not update itself",
        ),
        (Lang::Ar, "جارٍ تحديث مكتب… 42%", "تعذّر على مكتب تحديث نفسه"),
    ] {
        ui.set_rtl(lang.is_rtl());
        let mut snap = updating_snapshot();
        snap.entries[1].availability = AppAvailability::NotInstalled {
            latest: Version::new(0, 2, 0),
        };
        // Without a checked download, nothing could be installed anyway.
        snap.entries[1].verified_asset = Some((
            Version::new(0, 2, 0),
            ReleaseAsset {
                size: 40 * 1024 * 1024,
                sha256: "00".repeat(32),
                url: None,
                filename: None,
            },
        ));
        snap.entries[1].selected = true;
        render_snapshot(&ui, &snap, lang);
        assert_eq!(ui.get_update_text(), status);
        assert!(ui.get_layout_update_height() > 0.0);
        assert!(ui.get_primary_enabled() && !ui.get_selection_locked());
        assert_eq!(ui.get_phase(), SuitePhase::Ready);

        // It shows beside a running install too, and waits for its end.
        let mut running = running_snapshot();
        running.own_update = OwnUpdate::Waiting;
        render_snapshot(&ui, &running, lang);
        assert!(!ui.get_update_text().is_empty());
        assert_eq!(ui.get_phase(), SuitePhase::Running);

        // Results with a failure: nothing runs that could finish.
        let finishing = ui.get_update_text();
        running.mode = SessionMode::AfterBatch { cancelled: true };
        render_snapshot(&ui, &running, lang);
        assert_ne!(ui.get_phase(), SuitePhase::Running);
        assert_ne!(ui.get_update_text(), finishing);
        assert!(ui.get_update_text().contains(if lang.is_rtl() {
            "المرة القادمة"
        } else {
            "next time"
        }));

        // Nothing new starts once the new version opens.
        snap.own_update = OwnUpdate::Opening;
        render_snapshot(&ui, &snap, lang);
        assert!(!ui.get_primary_enabled() && ui.get_selection_locked());

        render_snapshot(&ui, &update_failed_snapshot(), lang);
        assert_eq!(ui.get_update_text(), "");
        assert_eq!(ui.get_layout_update_height(), 0.0);
        assert!(ui.get_show_download_latest());
        assert_eq!(ui.get_banner_title(), failed);
        assert!(ui.get_banner_desc().contains("0.9.37"));
    }
}

#[test]
fn a_new_maktab_never_interrupts_an_install_or_a_question() {
    let mut snap = updating_snapshot();
    assert!(snap.may_make_way());
    for mode in [
        SessionMode::Running,
        SessionMode::PromptOpenApp,
        SessionMode::PromptUnknownVersion,
        SessionMode::AfterBatch { cancelled: true },
    ] {
        snap.mode = mode;
        assert!(!snap.may_make_way(), "{mode:?}");
    }
}

/// The person starts an install while Maktab still downloads.
#[cfg(windows)]
#[test]
fn an_update_waits_for_the_install_and_then_goes_on() {
    let mut snap = updating_snapshot();
    snap.mode = SessionMode::Running;
    let snapshot = Mutex::new(snap);
    let cancel = SuiteCancel::new();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let update =
            scope.spawn(|| crate::wait_for_way(&snapshot, &cancel, || tx.send(()).unwrap()));
        rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
        assert!(!update.is_finished());
        assert_ne!(snapshot.lock().unwrap().own_update, OwnUpdate::Opening);
        snapshot.lock().unwrap().mode = SessionMode::AfterCheck { cancelled: false };
        assert_eq!(update.join().unwrap(), Ok(()));
    });
    assert_eq!(snapshot.lock().unwrap().own_update, OwnUpdate::Opening);
    cancel.request_cancel();
    assert_eq!(
        crate::wait_for_way(&snapshot, &cancel, || ()),
        Err(UpdateError::Cancelled)
    );
}

/// A batch midway: one app done, one installing, one ready, two downloading and
/// one waiting for its turn.
fn running_snapshot() -> UiSnapshot {
    const MB: u64 = 1024 * 1024;
    let sizes = [55, 38, 39, 38, 37, 38];
    let mut entries: Vec<AppEntry> = official_catalog()
        .into_iter()
        .map(|spec| AppEntry::new(spec, true))
        .collect();
    for (i, entry) in entries.iter_mut().enumerate() {
        let version = Version::new(0, 2, i as u64);
        let total = sizes[i] * MB;
        entry.availability = AppAvailability::NotInstalled {
            latest: version.clone(),
        };
        entry.verified_asset = Some((
            version.clone(),
            ReleaseAsset {
                size: total,
                sha256: String::new(),
                url: None,
                filename: None,
            },
        ));
        entry.run_state = match i {
            0 => AppRunState::Done {
                version,
                was_update: true,
            },
            1 => AppRunState::Installing,
            2 => AppRunState::Ready,
            3 => AppRunState::Downloading {
                received: total * 64 / 100,
                total,
            },
            4 => AppRunState::Downloading {
                received: total * 21 / 100,
                total,
            },
            _ => AppRunState::Queued,
        };
    }
    let received = (55 + 38 + 39) * MB + 38 * MB * 64 / 100 + 37 * MB * 21 / 100;
    let total = sizes.iter().sum::<u64>() * MB;
    let mut snap = UiSnapshot::new(entries);
    snap.mode = SessionMode::Running;
    snap.overall_progress = received as f32 / total as f32;
    snap.activity = OverallActivity::Running(BatchProgress { received, total });
    snap
}

fn synthetic_pe_with_version(major: u16, minor: u16, patch: u16) -> Vec<u8> {
    let mut pe = vec![0u8; 1024];
    pe[0..2].copy_from_slice(b"MZ");
    pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    pe[0x80..0x84].copy_from_slice(b"PE\0\0");
    pe[0x80 + 6..0x80 + 8].copy_from_slice(&1u16.to_le_bytes());
    pe[0x80 + 20..0x80 + 22].copy_from_slice(&0xE0u16.to_le_bytes());
    let sec = 0x80 + 24 + 0xE0;
    pe[sec..sec + 8].copy_from_slice(b".rsrc\0\0\0");
    pe[sec + 16..sec + 20].copy_from_slice(&128u32.to_le_bytes());
    pe[sec + 20..sec + 24].copy_from_slice(&512u32.to_le_bytes());
    let rsrc = 512;
    pe[rsrc..rsrc + 8].copy_from_slice(&[0xBD, 0x04, 0xEF, 0xFE, 0x00, 0x00, 0x01, 0x00]);
    let ms = (u32::from(major) << 16) | u32::from(minor);
    let ls = u32::from(patch) << 16;
    pe[rsrc + 8..rsrc + 12].copy_from_slice(&ms.to_le_bytes());
    pe[rsrc + 12..rsrc + 16].copy_from_slice(&ls.to_le_bytes());
    pe
}

#[test]
fn m2_shared_version_reader_matches_real_installers_and_registry() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = official_catalog();

    // 1. Released v0.9.2 flat suite apps (no `.maktab-version`, PE version only)
    //    and new flat installs (`.maktab-version` overrides PE and stale registry).
    let flat_released = [
        (AppId::Nosos, (0u16, 1u16, 7u16)),
        (AppId::Jadawel, (0, 1, 8)),
        (AppId::Wathaeq, (0, 1, 7)),
        (AppId::Rosoom, (0, 1, 5)),
        (AppId::Shara2e7, (0, 1, 7)),
    ];
    for (id, (maj, min, pat)) in flat_released {
        let spec = catalog.iter().find(|s| s.id == id).unwrap();
        let dir = temp.path().join(spec.name_en.as_str());
        fs::create_dir_all(&dir).unwrap();
        // No exe yet -> NotInstalled even with stale registry!
        assert_eq!(
            inspect_dir(spec, &dir, Some("9.9.9")),
            InstalledState::NotInstalled
        );

        // Released PE exe without `.maktab-version` -> strong Executable version beats stale registry!
        let exe = spec.paths.executable_for(&dir, OsLayout::Windows);
        fs::write(&exe, synthetic_pe_with_version(maj, min, pat)).unwrap();
        assert_eq!(
            inspect_dir(spec, &dir, Some("0.0.1")),
            InstalledState::Installed(Version::new(u64::from(maj), u64::from(min), u64::from(pat)))
        );

        // Flat setup `.maktab-version` marker -> beats both PE and stale registry!
        fs::write(dir.join(FLAT_VERSION_FILE), "0.3.0\n").unwrap();
        assert_eq!(
            inspect_dir(spec, &dir, Some("0.0.1")),
            InstalledState::Installed(Version::new(0, 3, 0))
        );

        // No version in the exe or marker, as in the released apps -> the
        // Installed apps entry gives it.
        fs::write(&exe, b"non-pe").unwrap();
        fs::write(dir.join(FLAT_VERSION_FILE), "corrupt!").unwrap();
        assert_eq!(
            inspect_dir(spec, &dir, Some("0.3.0")),
            InstalledState::Installed(Version::new(0, 3, 0))
        );
        assert_eq!(
            inspect_dir(spec, &dir, None),
            InstalledState::InstalledUnknownVersion
        );
    }

    // 2. Released versioned Bareed across Windows, Linux, and macOS layouts.
    let bareed = catalog.iter().find(|s| s.id == AppId::Bareed).unwrap();
    for (os, dir_name, ver) in [
        (OsLayout::Windows, "Bareed-win/current", "0.6.58"),
        (OsLayout::Linux, "Bareed-lin/current", "0.6.57"),
        (OsLayout::Macos, "Bareed-mac/Bareed.app", "0.6.10"),
    ] {
        let dir = temp.path().join(dir_name);
        let exe = bareed.paths.executable_for(&dir, os);
        let marker = bareed.paths.marker_for(&dir, os);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&exe, b"bareed").unwrap();
        fs::write(&marker, format!("{ver}\n")).unwrap();
        assert_eq!(
            inspect_dir_for(bareed, &dir, Some("0.1.0"), os),
            InstalledState::Installed(Version::parse(ver).unwrap())
        );
    }
}

#[test]
fn m4_retry_after_cancelled_batch_continues_incomplete_and_keeps_finished() {
    let keys = signing_keys_for_all();
    let source = FakeSource::new();
    populate_good_feeds(
        &source,
        &keys,
        &[
            (AppId::Bareed, "0.6.59"),
            (AppId::Nosos, "0.2.0"),
            (AppId::Jadawel, "0.2.0"),
        ],
    );
    *source.held.lock().unwrap() = vec![AppId::Nosos, AppId::Jadawel];
    let tmp = tempfile::tempdir().unwrap();
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    let cancel = Arc::new(SuiteCancel::new());
    let cancel_hook = cancel.clone();
    // Cancel right after Bareed finishes, before Nosos runs!
    *runner.on_run.lock().unwrap() = Some(Arc::new(move |id| {
        if id == AppId::Bareed {
            cancel_hook.request_cancel();
        }
    }));

    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        Some(&[AppId::Bareed, AppId::Nosos, AppId::Jadawel]),
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    let mut obs = QuietObserver { allow_close: false };
    let first = engine.run_batch_with_cancel(Lang::En, false, &cancel, &mut obs);
    assert!(first.cancelled);
    assert_eq!(first.succeeded, vec![AppId::Bareed]);
    assert_eq!(first.exit_code, SuiteExitCode::Cancelled as u8);
    assert_eq!(
        engine.entries[AppId::Nosos.index()].run_state,
        AppRunState::Cancelled
    );
    assert_eq!(
        engine.entries[AppId::Jadawel.index()].run_state,
        AppRunState::Cancelled
    );

    // M4: Presentation in Cancelled phase offers ContinueBatch (NOT ReloadFailedFeeds).
    let pres = evaluate_suite_presentation(
        &engine.entries,
        PresentationPhase::Cancelled,
        false,
        true,
        Lang::En,
    );
    assert_eq!(pres.retry_action, RetryAction::ContinueBatch);
    assert!(pres.retry_button_label.contains("Continue"), "{pres:?}");

    // Clear cancel hook and continue the batch (retry_failed_only = true):
    // Bareed MUST NOT be re-run, while Nosos and Jadawel finish cleanly!
    *engine.runner.on_run.lock().unwrap() = None;
    engine.source.held.lock().unwrap().clear();
    engine.runner.executed.lock().unwrap().clear();
    cancel.reset();
    let resumed = engine.run_batch_with_cancel(Lang::En, true, &cancel, &mut obs);
    assert!(!resumed.cancelled);
    assert_eq!(resumed.exit_code, SuiteExitCode::Success as u8);
    assert_eq!(
        resumed.succeeded,
        vec![AppId::Bareed, AppId::Nosos, AppId::Jadawel]
    );
    let mut rerun_ids: Vec<AppId> = engine
        .runner
        .executed
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| *id)
        .collect();
    rerun_ids.sort_by_key(|id| id.index());
    assert_eq!(
        rerun_ids,
        vec![AppId::Nosos, AppId::Jadawel],
        "M4: continuing after cancel must keep Bareed untouched and finish Nosos + Jadawel"
    );
}

#[test]
fn m5_parallel_feed_fetch_and_cancel_during_retry_responds_under_one_second() {
    use std::time::{Duration, Instant};

    struct SlowOrHangingSource {
        delay: Duration,
        keys: HashMap<AppId, SigningKey>,
    }
    impl PackageSource for SlowOrHangingSource {
        fn fetch_feed(&self, app: &AppSpec) -> Result<Vec<u8>, UpdateError> {
            std::thread::sleep(self.delay);
            Ok(signed_feed_json(
                &self.keys[&app.id],
                "0.7.0",
                2026_0601_0000,
                "windows-x64",
                b"payload",
                None,
                None,
            ))
        }
        fn fetch_installer(
            &self,
            _: &AppSpec,
            _: &str,
            _: &str,
            _: &ReleaseAsset,
            _: &Path,
            _: &AtomicBool,
            _: &mut dyn FnMut(u64, u64),
        ) -> Result<PathBuf, UpdateError> {
            Err(UpdateError::Network("unused".into()))
        }
    }

    let keys = signing_keys_for_all();
    // 1. Parallel fetching: 6 feeds * 200ms each would take >= 1.2s serially,
    //    but in parallel completes well under 900ms!
    let tmp = tempfile::tempdir().unwrap();
    let (r1, i1) = new_fake_pair(tmp.path().to_owned());
    let mut par_engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        None,
        "windows-x64",
        SlowOrHangingSource {
            delay: Duration::from_millis(200),
            keys: keys.clone(),
        },
        r1,
        i1,
        None,
    );
    let t0 = Instant::now();
    let summary = par_engine.refresh_all(Lang::En);
    let par_elapsed = t0.elapsed();
    assert!(!summary.cancelled);
    assert!(summary.feed_errors.is_empty());
    assert!(
        par_elapsed < Duration::from_millis(950),
        "M5: 6 parallel 200ms feeds should finish concurrently (< 950ms), took {par_elapsed:?}"
    );

    // 2. Cancel during initial refresh with 15s hanging feeds responds in < 1s!
    let (r2, i2) = new_fake_pair(tmp.path().to_owned());
    let mut hang_engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        None,
        "windows-x64",
        SlowOrHangingSource {
            delay: Duration::from_secs(15),
            keys: keys.clone(),
        },
        r2,
        i2,
        None,
    );
    let cancel = Arc::new(SuiteCancel::new());
    let c_trigger = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(60));
        c_trigger.request_cancel();
    });
    let t1 = Instant::now();
    let ref_summary = hang_engine.refresh_all_with_cancel(Lang::En, &cancel);
    let cancel_refresh_elapsed = t1.elapsed();
    assert!(ref_summary.cancelled);
    assert!(
        cancel_refresh_elapsed < Duration::from_secs(1),
        "M5: cancel during refresh must respond within 1s, took {cancel_refresh_elapsed:?}"
    );

    // 3. Cancel during retry-failed-feeds inside `run_batch_with_cancel` with
    //    15s hanging feeds responds in < 1s and returns Cancelled (NOT Success on empty queue)!
    for e in &mut hang_engine.entries {
        e.availability = AppAvailability::FeedFailed {
            installed: InstalledState::NotInstalled,
            offline: false,
            reason: SuiteReason::Update(UpdateError::Network("timeout".into())),
        };
    }
    cancel.reset();
    let c_retry = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(60));
        c_retry.request_cancel();
    });
    let mut obs = QuietObserver { allow_close: false };
    let t2 = Instant::now();
    let retry_summary = hang_engine.run_batch_with_cancel(Lang::En, true, &cancel, &mut obs);
    let cancel_retry_elapsed = t2.elapsed();
    assert!(retry_summary.cancelled);
    assert_eq!(retry_summary.exit_code, SuiteExitCode::Cancelled as u8);
    assert!(
        cancel_retry_elapsed < Duration::from_secs(1),
        "M5: cancel during retry must respond within 1s, took {cancel_retry_elapsed:?}"
    );
}

#[test]
fn m6_single_presentation_function_table_covers_all_state_combinations() {
    let base_catalog = official_catalog();
    let dummy_asset = ReleaseAsset {
        size: 10 * 1024 * 1024,
        sha256: "ab".repeat(32),
        url: None,
        filename: None,
    };
    let make_entry = |id: AppId,
                      selected: bool,
                      availability: AppAvailability,
                      run_state: AppRunState,
                      has_asset: bool| {
        let spec = base_catalog.iter().find(|s| s.id == id).unwrap().clone();
        AppEntry {
            kept: Vec::new(),
            spec,
            selected,
            availability,
            verified_asset: has_asset.then(|| (Version::new(0, 2, 0), dummy_asset.clone())),
            run_state,
        }
    };

    // Case 1: All confirmed UpToDate -> ONLY case where "All apps are up to date" shows!
    let all_current = vec![
        make_entry(
            AppId::Bareed,
            false,
            AppAvailability::UpToDate {
                installed: Version::new(0, 6, 59),
            },
            AppRunState::Idle,
            false,
        ),
        make_entry(
            AppId::Nosos,
            false,
            AppAvailability::UnknownNewer {
                installed: Version::new(0, 9, 0),
                feed_latest: Version::new(0, 2, 0),
            },
            AppRunState::Idle,
            false,
        ),
    ];
    for lang in [Lang::En, Lang::Ar] {
        let p =
            evaluate_suite_presentation(&all_current, PresentationPhase::Ready, false, false, lang);
        assert!(p.all_confirmed_current);
        assert!(p.unchecked_apps.is_empty());
        assert_eq!(
            p.selection_summary,
            if lang == Lang::En {
                "All apps are up to date"
            } else {
                "جميع التطبيقات محدّثة"
            }
        );
        assert!(!p.primary_enabled);
        assert_eq!(p.retry_action, RetryAction::None);
        assert_eq!(p.exit_code, SuiteExitCode::Success);
    }

    // Case 2 (M6 bug!): 1 UpToDate + 1 FeedUpgradeRequired (selectable_count == 0!)
    // MUST NOT say "All apps are up to date"; MUST name the unchecked app!
    let mix_upgrade_req = vec![
        make_entry(
            AppId::Bareed,
            false,
            AppAvailability::UpToDate {
                installed: Version::new(0, 6, 59),
            },
            AppRunState::Idle,
            false,
        ),
        make_entry(
            AppId::Nosos,
            true,
            AppAvailability::FeedUpgradeRequired {
                installed: InstalledState::NotInstalled,
                reason: SuiteReason::SuiteUpgradeRequired {
                    detail: "rotated key".into(),
                },
            },
            AppRunState::Idle,
            false,
        ),
    ];
    for lang in [Lang::En, Lang::Ar] {
        let p = evaluate_suite_presentation(
            &mix_upgrade_req,
            PresentationPhase::Ready,
            false,
            false,
            lang,
        );
        assert!(!p.all_confirmed_current);
        assert_eq!(p.unchecked_apps, vec![AppId::Nosos]);
        assert!(!p.selection_summary.contains("All apps are up to date"));
        assert!(!p.selection_summary.contains("جميع التطبيقات محدّثة"));
        let expected_name = if lang == Lang::En {
            "Nosos"
        } else {
            "نصوص"
        };
        assert!(
            p.selection_summary.contains(expected_name),
            "M6: must name unchecked app '{expected_name}', got: {}",
            p.selection_summary
        );
        assert_eq!(p.retry_action, RetryAction::None);
        assert_eq!(p.exit_code, SuiteExitCode::Failed);
    }

    // Case 3: Ready with 1 NotInstalled + 1 FeedFailed -> ReloadFailedFeeds, names failed app.
    let ready_failed_feed = vec![
        make_entry(
            AppId::Bareed,
            true,
            AppAvailability::NotInstalled {
                latest: Version::new(0, 6, 59),
            },
            AppRunState::Idle,
            true,
        ),
        make_entry(
            AppId::Jadawel,
            true,
            AppAvailability::FeedFailed {
                installed: InstalledState::NotInstalled,
                offline: false,
                reason: SuiteReason::Update(UpdateError::Network("timeout".into())),
            },
            AppRunState::Idle,
            false,
        ),
    ];
    let p3 = evaluate_suite_presentation(
        &ready_failed_feed,
        PresentationPhase::Ready,
        false,
        false,
        Lang::En,
    );
    assert!(!p3.all_confirmed_current);
    assert!(
        p3.selection_summary.contains("Jadawel"),
        "{}",
        p3.selection_summary
    );
    assert_eq!(p3.retry_action, RetryAction::ReloadFailedFeeds);
    assert!(p3.primary_enabled && p3.primary_button_label.contains('1'));
    assert!(!p3.selection_locked);

    // Case 4: PartialFail with 1 Done + 1 Skipped -> Close, ContinueBatch, Incomplete exit code, selection frozen.
    let partial_skipped = vec![
        make_entry(
            AppId::Bareed,
            true,
            AppAvailability::UpToDate {
                installed: Version::new(0, 6, 59),
            },
            AppRunState::Done {
                version: Version::new(0, 6, 59),
                was_update: false,
            },
            false,
        ),
        make_entry(
            AppId::Nosos,
            true,
            AppAvailability::NotInstalled {
                latest: Version::new(0, 2, 0),
            },
            AppRunState::Skipped(SuiteReason::OpenAppSkipped {
                app_en: "Nosos".into(),
                app_ar: "نصوص".into(),
            }),
            true,
        ),
    ];
    let p4 = evaluate_suite_presentation(
        &partial_skipped,
        PresentationPhase::PartialFail,
        false,
        false,
        Lang::En,
    );
    assert_eq!(p4.secondary_button_label, "Close");
    assert_eq!(p4.retry_action, RetryAction::ContinueBatch);
    assert_eq!(p4.exit_code, SuiteExitCode::Incomplete);
    assert!(p4.selection_locked);
    assert!(p4.primary_enabled);

    // Case 5: PartialFail with 1 Done + 1 Failed -> PartialFailure exit code.
    let partial_hard_fail = vec![
        partial_skipped[0].clone(),
        make_entry(
            AppId::Wathaeq,
            true,
            AppAvailability::NotInstalled {
                latest: Version::new(0, 2, 0),
            },
            AppRunState::Failed(SuiteReason::Update(UpdateError::ChecksumMismatch)),
            true,
        ),
    ];
    let p5 = evaluate_suite_presentation(
        &partial_hard_fail,
        PresentationPhase::PartialFail,
        false,
        false,
        Lang::En,
    );
    assert_eq!(p5.exit_code, SuiteExitCode::PartialFailure);
    assert_eq!(p5.retry_action, RetryAction::ContinueBatch);
    assert!(p5.selection_locked);

    // Case 6: Done -> Success exit code, Close, selection frozen, no retry.
    let done_entries = vec![partial_skipped[0].clone()];
    let p6 = evaluate_suite_presentation(
        &done_entries,
        PresentationPhase::Done,
        false,
        false,
        Lang::En,
    );
    assert_eq!(p6.exit_code, SuiteExitCode::Success);
    assert_eq!(p6.secondary_button_label, "Close");
    assert_eq!(p6.retry_action, RetryAction::None);
    assert!(p6.selection_locked);

    // Case 7: Offline -> Offline exit code, Close, selection frozen.
    let offline_entries = vec![make_entry(
        AppId::Bareed,
        true,
        AppAvailability::FeedFailed {
            installed: InstalledState::NotInstalled,
            offline: true,
            reason: SuiteReason::Update(UpdateError::Network("offline".into())),
        },
        AppRunState::Idle,
        false,
    )];
    let p7 = evaluate_suite_presentation(
        &offline_entries,
        PresentationPhase::Offline,
        false,
        false,
        Lang::En,
    );
    assert_eq!(p7.exit_code, SuiteExitCode::Offline);
    assert_eq!(p7.secondary_button_label, "Close");
    assert!(p7.selection_locked);
    assert!(!p7.all_confirmed_current);
}

#[test]
fn minor_concurrent_newer_updater_shows_actual_found_version_and_no_update_needed() {
    let keys = signing_keys_for_all();
    let source = FakeSource::new();
    populate_good_feeds(&source, &keys, &[(AppId::Nosos, "0.2.0")]);
    let installed = Arc::new(Mutex::new(HashMap::new()));
    let inspector = FakeInspector {
        installed: installed.clone(),
        exe_root: PathBuf::new(),
    };
    let runner = FakeRunner::with_installed(installed.clone());
    // Simulate another updater installing 0.9.9 during verification right before launch!
    *runner.on_verify.lock().unwrap() = Some(Arc::new(move |id| {
        if id == AppId::Nosos {
            installed.lock().unwrap().insert(
                AppId::Nosos,
                InstalledState::Installed(Version::new(0, 9, 9)),
            );
        }
    }));

    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        Some(&[AppId::Nosos]),
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    let mut obs = QuietObserver { allow_close: false };
    let summary = engine.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut obs);
    assert_eq!(summary.exit_code, SuiteExitCode::Success as u8);
    assert!(
        engine.runner.executed.lock().unwrap().is_empty(),
        "must not run older installer over concurrent newer 0.9.9"
    );
    let entry = &engine.entries[AppId::Nosos.index()];
    assert_eq!(
        entry.run_state,
        AppRunState::AlreadyCurrent {
            version: Version::new(0, 9, 9)
        }
    );
    let (badge_en, tone) = format_entry_badge(entry, Lang::En);
    let (badge_ar, _) = format_entry_badge(entry, Lang::Ar);
    assert_eq!(tone, 3);
    assert!(
        badge_en.contains("0.9.9") && badge_en.contains("No update needed"),
        "must show actual found version 0.9.9 and no update needed: {badge_en}"
    );
    assert!(
        badge_ar.contains("0.9.9") && badge_ar.contains("لا حاجة للتحديث"),
        "AR must show actual found version 0.9.9 and no update needed: {badge_ar}"
    );
}

#[test]
fn minor_selection_frozen_on_finished_screens_and_small_work_areas_never_overflow() {
    // 1. Very small work areas: clamp_to_work_area must NEVER exceed work_w or work_h!
    for (work_w, work_h) in [(400.0f32, 360.0f32), (300.0, 240.0), (500.0, 480.0)] {
        let (w, h) = platform::clamp_to_work_area(DEFAULT_WIN_W, DEFAULT_WIN_H, work_w, work_h);
        assert!(
            w <= work_w && h <= work_h && w > 0.0 && h > 0.0,
            "clamp({work_w}x{work_h}) overflowed: got {w}x{h}"
        );
    }

    // 2. Selection checkboxes are frozen (disabled) on Done, PartialFail, Cancelled, Offline!
    let (ui, win) = new_test_suite_ui(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    let make_finished_entries = |mode_tag: &str| -> Vec<AppEntry> {
        official_catalog()
            .into_iter()
            .map(|s| {
                let mut e = AppEntry::new(s, true);
                match mode_tag {
                    "done" => {
                        e.availability = AppAvailability::UpToDate {
                            installed: Version::new(0, 2, 0),
                        };
                        e.run_state = AppRunState::Done {
                            version: Version::new(0, 2, 0),
                            was_update: false,
                        };
                    }
                    "partial" => {
                        e.availability = AppAvailability::NotInstalled {
                            latest: Version::new(0, 2, 0),
                        };
                        e.run_state =
                            AppRunState::Failed(SuiteReason::Update(UpdateError::ChecksumMismatch));
                    }
                    "cancelled" => {
                        e.availability = AppAvailability::NotInstalled {
                            latest: Version::new(0, 2, 0),
                        };
                        e.run_state = AppRunState::Cancelled;
                    }
                    "offline" => {
                        e.availability = AppAvailability::FeedFailed {
                            installed: InstalledState::NotInstalled,
                            offline: true,
                            reason: SuiteReason::Update(UpdateError::Network("offline".into())),
                        };
                    }
                    _ => {
                        e.availability = AppAvailability::NotInstalled {
                            latest: Version::new(0, 2, 0),
                        };
                    }
                }
                e
            })
            .collect()
    };
    for (tag, mode, expected_phase) in [
        (
            "done",
            SessionMode::AfterBatch { cancelled: false },
            SuitePhase::Done,
        ),
        (
            "partial",
            SessionMode::AfterBatch { cancelled: false },
            SuitePhase::PartialFail,
        ),
        (
            "cancelled",
            SessionMode::AfterBatch { cancelled: true },
            SuitePhase::Cancelled,
        ),
        (
            "offline",
            SessionMode::AfterCheck { cancelled: false },
            SuitePhase::Offline,
        ),
    ] {
        let mut snap = UiSnapshot::new(make_finished_entries(tag));
        snap.mode = mode;
        render_snapshot(&ui, &snap, Lang::En);
        let _ = render_suite_frame(&win, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
        assert_eq!(ui.get_phase(), expected_phase);
        assert!(
            ui.get_selection_locked(),
            "selection must be locked in {expected_phase:?}"
        );
        assert!(
            ui.get_probe_select_all_disabled(),
            "select-all checkbox must be disabled in {expected_phase:?}"
        );
    }
    // Verify Ready unlocks selection again.
    let mut ready_snap = UiSnapshot::new(make_finished_entries("ready"));
    ready_snap.mode = SessionMode::AfterCheck { cancelled: false };
    render_snapshot(&ui, &ready_snap, Lang::En);
    let _ = render_suite_frame(&win, DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    assert_eq!(ui.get_phase(), SuitePhase::Ready);
    assert!(!ui.get_selection_locked());
    assert!(!ui.get_probe_select_all_disabled());
}

#[test]
fn m1_suite_setup_production_code_has_no_remove_dir_all() {
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for file in [
        "main.rs",
        "engine.rs",
        "engine/pipeline.rs",
        "catalog.rs",
        "platform.rs",
        "source.rs",
    ] {
        let content = fs::read_to_string(src_dir.join(file)).unwrap();
        let code_only: String = content
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !code_only.contains("remove_dir_all"),
            "M1: suite-setup/src/{file} must not use recursive remove_dir_all"
        );
    }
}

#[test]
fn o1_cancel_stalled_connect_and_stalled_body_responds_under_one_second_and_isolates_newer_run() {
    use std::io::Write as _;
    use std::net::TcpListener;

    let keys = signing_keys_for_all();
    let payload_ok = b"good-installer-bytes-for-second-run";

    // Case A: server accepts TCP connection and sends NOTHING (stalled connect/headers).
    let stall_accept = TcpListener::bind("127.0.0.1:0").unwrap();
    let stall_accept_addr = stall_accept.local_addr().unwrap();
    let (stop_tx1, stop_rx1) = std::sync::mpsc::channel::<()>();
    let (ready_tx1, ready_rx1) = std::sync::mpsc::channel();
    let t1 = std::thread::spawn(move || {
        if let Ok((stream, _)) = stall_accept.accept() {
            let _ = ready_tx1.send(());
            // Keep socket open without sending any response until test drops stop_tx1.
            let _ = stop_rx1.recv_timeout(std::time::Duration::from_secs(10));
            drop(stream);
        }
    });

    // Case B: server sends HTTP headers + first chunk, then stalls mid-body.
    let stall_body = TcpListener::bind("127.0.0.1:0").unwrap();
    let stall_body_addr = stall_body.local_addr().unwrap();
    let (stop_tx2, stop_rx2) = std::sync::mpsc::channel::<()>();
    let (ready_tx2, ready_rx2) = std::sync::mpsc::channel();
    let t2 = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = stall_body.accept() {
            let mut req_buf = [0u8; 512];
            let _ = std::io::Read::read(&mut stream, &mut req_buf);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 10000\r\nConnection: close\r\n\r\nhello-partial"
            );
            let _ = stream.flush();
            let _ = ready_tx2.send(());
            let _ = stop_rx2.recv_timeout(std::time::Duration::from_secs(10));
            drop(stream);
        }
    });

    // Helper: run a real OnlinePackageSource download against a stalled URL,
    // Cancel only once the fixture has reached the intended stall. A fixed
    // delay can cancel before accept(), leaving the server thread stuck.
    let run_stalled_case =
        |label: &str, installer_url: String, ready: std::sync::mpsc::Receiver<()>| {
            let mut spec = test_catalog_with_keys(&keys)
                .into_iter()
                .find(|s| s.id == AppId::Nosos)
                .unwrap();
            spec.allowed_hosts = vec!["127.0.0.1".into()];
            let feed_server = TcpListener::bind("127.0.0.1:0").unwrap();
            let feed_addr = feed_server.local_addr().unwrap();
            spec.feed_url = format!("http://{feed_addr}/release.json");

            let feed_bytes = signed_feed_json(
                &keys[&AppId::Nosos],
                "0.2.0",
                2026_0601_0000,
                "windows-x64",
                &[b'x'; 10000],
                Some(&installer_url),
                Some("NososSetup-0.2.0-windows-x64.exe"),
            );
            let feed_thread = std::thread::spawn(move || {
                if let Ok((mut s, _)) = feed_server.accept() {
                    let mut buf = [0u8; 512];
                    let _ = std::io::Read::read(&mut s, &mut buf);
                    let _ = write!(
                        s,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        feed_bytes.len()
                    );
                    let _ = s.write_all(&feed_bytes);
                    let _ = s.flush();
                }
            });

            let installed = Arc::new(Mutex::new(HashMap::new()));
            let inspector = FakeInspector {
                installed: installed.clone(),
                exe_root: PathBuf::new(),
            };
            let runner = FakeRunner::with_installed(installed);
            let mut engine = SuiteEngine::new(
                vec![spec],
                None,
                "windows-x64",
                OnlinePackageSource {
                    allow_localhost_http: true,
                    log_file: None,
                },
                runner,
                inspector,
                None,
            );
            engine.refresh_all(Lang::En);
            let _ = feed_thread.join();
            assert!(
                matches!(
                    engine.entries[0].availability,
                    AppAvailability::NotInstalled { .. }
                ),
                "{label}: feed must load cleanly: {:?}",
                engine.entries[0].availability
            );

            let cancel = Arc::new(SuiteCancel::new());
            let cancel_bg = cancel.clone();
            let trigger = std::thread::spawn(move || {
                let stalled = ready.recv_timeout(std::time::Duration::from_secs(10));
                let started = std::time::Instant::now();
                cancel_bg.request_cancel();
                stalled.map(|_| started)
            });
            let mut obs = QuietObserver { allow_close: false };
            let summary = engine.run_batch_with_cancel(Lang::En, false, &cancel, &mut obs);
            let finished = std::time::Instant::now();
            let started = trigger
                .join()
                .unwrap()
                .expect("fixture never reached its stall");
            let elapsed = finished.duration_since(started);
            assert!(
                summary.cancelled && summary.exit_code == SuiteExitCode::Cancelled as u8,
                "{label}: expected Cancelled summary, got {summary:?}"
            );
            assert!(
                elapsed < std::time::Duration::from_secs(1),
                "O1 ({label}): cancel must respond in < 1s (took {elapsed:?})"
            );
            assert!(
                engine.runner.executed.lock().unwrap().is_empty(),
                "O1 ({label}): cancelled download must never launch child installer"
            );
        };

    run_stalled_case(
        "stalled-connect",
        format!("http://{stall_accept_addr}/NososSetup-0.2.0-windows-x64.exe"),
        ready_rx1,
    );
    run_stalled_case(
        "stalled-body",
        format!("http://{stall_body_addr}/NososSetup-0.2.0-windows-x64.exe"),
        ready_rx2,
    );

    // Also verify a brand-new run succeeds immediately while abandoned threads are still open!
    let good_srv = TcpListener::bind("127.0.0.1:0").unwrap();
    let good_addr = good_srv.local_addr().unwrap();
    let good_feed = signed_feed_json(
        &keys[&AppId::Nosos],
        "0.2.0",
        2026_0601_0000,
        "windows-x64",
        payload_ok,
        Some(&format!(
            "http://{good_addr}/NososSetup-0.2.0-windows-x64.exe"
        )),
        Some("NososSetup-0.2.0-windows-x64.exe"),
    );
    let good_srv_thread = std::thread::spawn(move || {
        for _ in 0..2 {
            if let Ok((mut s, _)) = good_srv.accept() {
                let mut buf = [0u8; 512];
                let n = std::io::Read::read(&mut s, &mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body: &[u8] = if req.contains("release.json") {
                    &good_feed
                } else {
                    payload_ok
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(body);
                let _ = s.flush();
            }
        }
    });
    let mut spec_ok = test_catalog_with_keys(&keys)
        .into_iter()
        .find(|s| s.id == AppId::Nosos)
        .unwrap();
    spec_ok.allowed_hosts = vec!["127.0.0.1".into()];
    spec_ok.feed_url = format!("http://{good_addr}/release.json");
    let installed_ok = Arc::new(Mutex::new(HashMap::new()));
    let inspector_ok = FakeInspector {
        installed: installed_ok.clone(),
        exe_root: PathBuf::new(),
    };
    let runner_ok = FakeRunner::with_installed(installed_ok);
    let mut engine_ok = SuiteEngine::new(
        vec![spec_ok],
        None,
        "windows-x64",
        OnlinePackageSource {
            allow_localhost_http: true,
            log_file: None,
        },
        runner_ok,
        inspector_ok,
        None,
    );
    engine_ok.refresh_all(Lang::En);
    let mut obs_ok = QuietObserver { allow_close: false };
    let res_ok = engine_ok.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut obs_ok);
    assert_eq!(res_ok.exit_code, SuiteExitCode::Success as u8);
    let _ = good_srv_thread.join();

    drop(stop_tx1);
    drop(stop_tx2);
    let _ = t1.join();
    let _ = t2.join();
}

#[test]
fn o2_reload_failed_feeds_keeps_ready_while_healthy_apps_exist() {
    let keys = signing_keys_for_all();
    let source = FakeSource::new();
    populate_good_feeds(
        &source,
        &keys,
        &[
            (AppId::Bareed, "0.6.59"),
            (AppId::Nosos, "0.2.0"),
            (AppId::Jadawel, "0.2.0"),
            (AppId::Wathaeq, "0.2.0"),
            (AppId::Rosoom, "0.2.0"),
        ],
    );
    // Shara2e7 fails offline initially AND fails offline again when reloading failed feeds.
    source.feeds.lock().unwrap().insert(
        AppId::Shara2e7,
        Err(UpdateError::Network("connection refused".into())),
    );
    let tmp = tempfile::tempdir().unwrap();
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    let mut engine = SuiteEngine::new(
        test_catalog_with_keys(&keys),
        None,
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    let first = engine.refresh_all(Lang::En);
    assert!(
        !first.all_offline,
        "initial refresh with 5 healthy apps must not be all_offline"
    );

    // Retry failed feeds (only Shara2e7 is retried, and it is still offline).
    let retry = engine.retry_failed_feeds_with_cancel(Lang::En, &SuiteCancel::new());
    assert!(
        !retry.all_offline,
        "O2: retrying 1 failed feed must NOT turn all_offline=true while 5 healthy apps exist!"
    );
    let pres = evaluate_suite_presentation(
        &engine.entries,
        PresentationPhase::Ready,
        false,
        false,
        Lang::En,
    );
    assert!(
        pres.primary_enabled && pres.actionable_count == 5,
        "O2: all 5 healthy apps must stay installable: {pres:?}"
    );
}

#[test]
fn o4_publish_maktab_setup_fails_on_latest_lookup_error_and_handles_real_404() {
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
    let script = manifest_dir.join("../.github/scripts/publish_maktab_setup.sh");
    let temp = tempfile::tempdir().unwrap();
    let assets_dir = temp.path().join("assets");
    fs::create_dir_all(&assets_dir).unwrap();
    let exe_bytes = b"signed-maktab-setup-o4";
    let exe_hash = sha256_hex(exe_bytes);
    fs::write(assets_dir.join("MaktabSetup-windows-x64.exe"), exe_bytes).unwrap();
    fs::write(
        assets_dir.join("MaktabSetup-SHA256SUMS.txt"),
        format!("{exe_hash} *MaktabSetup-windows-x64.exe\n"),
    )
    .unwrap();

    let keys = signing_keys_for_all();
    let feed_dir = temp.path().join("feeds");
    fs::create_dir_all(&feed_dir).unwrap();
    let mut apps_obj = serde_json::Map::new();
    for id in AppId::ALL {
        let slug = id.slug();
        let key = &keys[&id];
        let feed_bytes = signed_feed_json(
            key,
            "0.2.0",
            2026_0601_0000,
            "windows-x64",
            b"payload",
            None,
            None,
        );
        fs::write(feed_dir.join(format!("{slug}.json")), &feed_bytes).unwrap();
        let mut entry = serde_json::Map::new();
        entry.insert(
            "min_new_setup_version".into(),
            serde_json::Value::String("0.2.0".into()),
        );
        entry.insert(
            "public_key_hex".into(),
            serde_json::Value::String(encode_hex(key.verifying_key().as_bytes())),
        );
        entry.insert(
            "feed_url".into(),
            serde_json::Value::String(format!("https://example.invalid/{slug}/release.json")),
        );
        apps_obj.insert(slug.into(), serde_json::Value::Object(entry));
    }
    let mut root = serde_json::Map::new();
    root.insert("apps".into(), serde_json::Value::Object(apps_obj));
    let floors_path = temp.path().join("floors.json");
    fs::write(&floors_path, serde_json::to_vec_pretty(&root).unwrap()).unwrap();

    let fake_gh = temp.path().join("fake_gh_o4.sh");
    fs::write(
        &fake_gh,
        r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$FAKE_GH_LOG"
case "$1 $2" in
  "release view")
    if [[ "$*" == *"--json tagName"* ]]; then
      case "$FAKE_LATEST_MODE" in
        http500) echo "HTTP 500: Internal Server Error" >&2; exit 1 ;;
        notfound) echo "release not found (HTTP 404)" >&2; exit 1 ;;
        garbage) echo "not-a-semver-tag"; exit 0 ;;
        v099) echo "v0.9.9"; exit 0 ;;
      esac
    elif [[ "$*" == *"--json isDraft"* ]]; then
      case "$FAKE_TAG_MODE" in
        http500) echo "HTTP 500: Internal Server Error" >&2; exit 1 ;;
        missing) echo "release not found (HTTP 404)" >&2; exit 1 ;;
        draft) echo "true"; exit 0 ;;
      esac
    elif [[ "$*" == *"--json assets"* ]]; then
      printf 'MaktabSetup-windows-x64.exe\nMaktabSetup-SHA256SUMS.txt\n'
    fi
    ;;
  "release create"|"release upload"|"release edit")
    exit 0
    ;;
esac
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_gh, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let run = |latest_mode: &str, tag_mode: &str, tag: &str| {
        let log = temp.path().join(format!("o4-{latest_mode}-{tag_mode}.log"));
        let _ = fs::remove_file(&log);
        let out = maktab_kit::update::command_without_console(bash)
            .arg(&script)
            .env("GH_BIN", &fake_gh)
            .env("GH_REPO", "Hamza-Labs-Core/Maktab-Kit")
            .env("EVENT", "push")
            .env("TAG", tag)
            .env("PUBLISH", "false")
            .env("ASSETS_DIR", &assets_dir)
            .env("FLOORS_FILE", &floors_path)
            .env("FLOORS_FEED_DIR", &feed_dir)
            .env("FAKE_LATEST_MODE", latest_mode)
            .env("FAKE_TAG_MODE", tag_mode)
            .env("FAKE_GH_LOG", &log)
            .output()
            .expect("run publish_maktab_setup.sh");
        (
            out.status.success(),
            fs::read_to_string(&log).unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // 1. HTTP 500 when querying Latest MUST fail (never default to --latest!).
    let (ok, calls, err) = run("http500", "missing", "v0.9.5");
    assert!(
        !ok,
        "O4: Latest lookup HTTP 500 must fail rather than defaulting to --latest: calls={calls} err={err}"
    );
    assert!(
        !calls.contains("release edit"),
        "must never publish on lookup error"
    );

    // 2. Malformed tag from Latest lookup MUST fail!
    let (ok, calls, err) = run("garbage", "missing", "v0.9.5");
    assert!(
        !ok,
        "O4: unexpected Latest tag output must fail: calls={calls} err={err}"
    );
    assert!(!calls.contains("release edit"));

    // 3. HTTP 500 when querying target tag state MUST fail!
    let (ok, calls, err) = run("v099", "http500", "v0.9.5");
    assert!(
        !ok,
        "O4: target tag lookup HTTP 500 must fail: calls={calls} err={err}"
    );
    assert!(!calls.contains("release create"));

    // 4. Real 404 ("no releases yet") MUST succeed and promote --latest!
    let (ok, calls, err) = run("notfound", "missing", "v0.9.5");
    assert!(ok, "O4: real 404 no-releases-yet must succeed: {err}");
    assert!(calls.contains("release edit v0.9.5 --draft=false --latest"));
}

#[test]
fn minor_disk_full_through_real_batch_cleans_staging_and_reports_clear_message() {
    struct DiskFullSource {
        feed: Vec<u8>,
        staged_dir_seen: Arc<Mutex<Option<PathBuf>>>,
    }
    impl PackageSource for DiskFullSource {
        fn fetch_feed(&self, _app: &AppSpec) -> Result<Vec<u8>, UpdateError> {
            Ok(self.feed.clone())
        }
        fn fetch_installer(
            &self,
            app: &AppSpec,
            _version: &str,
            _target: &str,
            _asset: &ReleaseAsset,
            staging_dir: &Path,
            _cancel: &AtomicBool,
            on_progress: &mut dyn FnMut(u64, u64),
        ) -> Result<PathBuf, UpdateError> {
            fs::create_dir_all(staging_dir).unwrap();
            let partial = staging_dir.join(format!("{}Setup-partial.exe", app.name_en));
            fs::write(&partial, b"partial-before-disk-full").unwrap();
            *self.staged_dir_seen.lock().unwrap() = Some(staging_dir.to_path_buf());
            on_progress(24, 1024);
            let io_err = std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "No space left on device (disk full)",
            );
            Err(UpdateError::Io(io_err.to_string()))
        }
    }

    let keys = signing_keys_for_all();
    let feed = signed_feed_json(
        &keys[&AppId::Nosos],
        "0.2.0",
        2026_0601_0000,
        "windows-x64",
        b"installer-bytes",
        None,
        None,
    );
    let staged_seen = Arc::new(Mutex::new(None));
    let source = DiskFullSource {
        feed,
        staged_dir_seen: staged_seen.clone(),
    };
    let tmp = tempfile::tempdir().unwrap();
    let (runner, inspector) = new_fake_pair(tmp.path().to_owned());
    let spec = test_catalog_with_keys(&keys)
        .into_iter()
        .find(|s| s.id == AppId::Nosos)
        .unwrap();
    let mut engine = SuiteEngine::new(
        vec![spec],
        None,
        "windows-x64",
        source,
        runner,
        inspector,
        None,
    );
    engine.refresh_all(Lang::En);
    let mut obs = QuietObserver { allow_close: false };
    let summary = engine.run_batch_with_cancel(Lang::En, false, &SuiteCancel::new(), &mut obs);
    assert_eq!(summary.exit_code, SuiteExitCode::Failed as u8);
    assert_eq!(summary.failed.len(), 1);
    let seen = staged_seen
        .lock()
        .unwrap()
        .clone()
        .expect("fetch_installer must have run");
    assert!(
        !seen.exists(),
        "disk-full failure must clean per-app staging dir {}",
        seen.display()
    );
    if let Some(stage_root) = seen.parent() {
        assert!(
            !stage_root.exists(),
            "disk-full failure must clean private staging root {}",
            stage_root.display()
        );
    }
    let msg_en = engine.entries[0].detail_reason(Lang::En).unwrap();
    let msg_ar = engine.entries[0].detail_reason(Lang::Ar).unwrap();
    assert!(
        msg_en.to_ascii_lowercase().contains("space")
            || msg_en.to_ascii_lowercase().contains("disk"),
        "EN error must mention disk space: {msg_en}"
    );
    assert!(
        msg_ar.contains("مساحة") || msg_ar.contains("disk") || msg_ar.contains("space"),
        "AR error must explain disk space failure: {msg_ar}"
    );
}

#[test]
fn minor_floor_unset_or_old_feed_shows_not_available_here_yet_unticked_with_download_link() {
    let keys = signing_keys_for_all();
    // 1. Unset floor
    let mut unset_spec = official_catalog()
        .into_iter()
        .find(|s| s.id == AppId::Nosos)
        .unwrap();
    unset_spec.min_version = None;
    unset_spec.public_key_hex = encode_hex(keys[&AppId::Nosos].verifying_key().as_bytes());
    let src1 = FakeSource::new();
    populate_good_feeds(&src1, &keys, &[(AppId::Nosos, "0.1.7")]);
    let tmp = tempfile::tempdir().unwrap();
    let (r1, i1) = new_fake_pair(tmp.path().to_owned());
    let mut e1 = SuiteEngine::new(
        vec![unset_spec.clone()],
        None,
        "windows-x64",
        src1,
        r1,
        i1,
        None,
    );
    e1.refresh_all(Lang::En);
    assert!(
        !e1.entries[0].selected,
        "Minor: unset floor app must be unticked"
    );
    assert!(
        !e1.entries[0].is_failed(),
        "Minor: unset floor app must NOT show as a hard Check failed error"
    );
    let (badge_en, _) = format_entry_badge(&e1.entries[0], Lang::En);
    let (badge_ar, _) = format_entry_badge(&e1.entries[0], Lang::Ar);
    assert_eq!(badge_en, "Not available here yet");
    assert_eq!(badge_ar, "غير متاح هنا بعد");

    // 2. Feed older than floor
    let mut old_spec = unset_spec;
    old_spec.min_version = Some(Version::new(0, 2, 0));
    let src2 = FakeSource::new();
    populate_good_feeds(&src2, &keys, &[(AppId::Nosos, "0.1.7")]);
    let (r2, i2) = new_fake_pair(tmp.path().to_owned());
    let mut e2 = SuiteEngine::new(vec![old_spec], None, "windows-x64", src2, r2, i2, None);
    e2.refresh_all(Lang::En);
    assert!(
        !e2.entries[0].selected,
        "Minor: below-floor app must be unticked"
    );
    assert!(!e2.entries[0].is_failed());
    let (badge2_en, _) = format_entry_badge(&e2.entries[0], Lang::En);
    assert_eq!(badge2_en, "Not available here yet");
    assert!(
        e2.entries[0]
            .download_page_url()
            .is_some_and(|u| u == "https://github.com/Hamza-Labs-Core/Nosos/releases/latest"),
        "Minor: download link must point to the app's official download page"
    );
    assert!(
        e2.entries[0].detail_reason(Lang::En).is_none(),
        "Minor: NotAvailableHereYet must not show an internal Check failed explanation"
    );
}

#[test]
fn o5_unified_presentation_drives_interactive_and_quiet_exit_codes_including_cancel_while_checking()
{
    let cat = official_catalog();
    let make = |id: AppId, selected: bool, avail: AppAvailability, run: AppRunState| {
        let spec = cat.iter().find(|s| s.id == id).unwrap().clone();
        let mut e = AppEntry::new(spec, selected);
        if matches!(
            avail,
            AppAvailability::NotInstalled { .. } | AppAvailability::UpdateAvailable { .. }
        ) {
            e.verified_asset = Some((
                Version::new(0, 2, 0),
                ReleaseAsset {
                    size: 1024,
                    sha256: "ab".repeat(32),
                    url: None,
                    filename: None,
                },
            ));
        }
        e.availability = avail;
        e.run_state = run;
        e
    };

    // 1. Cancel/close while Checking -> closes immediately AND returns Cancelled (3)!
    let mut checking = UiSnapshot::new(vec![make(
        AppId::Bareed,
        true,
        AppAvailability::Checking,
        AppRunState::Idle,
    )]);
    checking.mode = SessionMode::Checking;
    assert!(
        apply_cancel_or_close(&mut checking, Lang::En),
        "O5: closing while Checking must close window immediately"
    );
    let p_check_cancel = checking.presentation(Lang::En);
    assert_eq!(p_check_cancel.phase, PresentationPhase::Cancelled);
    assert_eq!(p_check_cancel.exit_code, SuiteExitCode::Cancelled);

    // 2. Close on Ready with actionable apps -> Cancelled (3), never silent 0!
    let mut ready_actionable = UiSnapshot::new(vec![make(
        AppId::Nosos,
        true,
        AppAvailability::NotInstalled {
            latest: Version::new(0, 2, 0),
        },
        AppRunState::Idle,
    )]);
    ready_actionable.mode = SessionMode::AfterCheck { cancelled: false };
    assert!(apply_cancel_or_close(&mut ready_actionable, Lang::En));
    assert_eq!(
        ready_actionable.presentation(Lang::En).exit_code,
        SuiteExitCode::Cancelled
    );

    // 3. Close on Ready when ALL apps are confirmed current -> Success (0)!
    let mut ready_current = UiSnapshot::new(vec![make(
        AppId::Nosos,
        false,
        AppAvailability::UpToDate {
            installed: Version::new(0, 2, 0),
        },
        AppRunState::Idle,
    )]);
    ready_current.mode = SessionMode::AfterCheck { cancelled: false };
    assert!(apply_cancel_or_close(&mut ready_current, Lang::En));
    assert_eq!(
        ready_current.presentation(Lang::En).exit_code,
        SuiteExitCode::Success
    );

    // 4. AfterCheck with 5 healthy + 1 offline -> stays Ready (O2), NOT Offline!
    let five_healthy_one_offline = vec![
        make(
            AppId::Bareed,
            true,
            AppAvailability::NotInstalled {
                latest: Version::new(0, 6, 59),
            },
            AppRunState::Idle,
        ),
        make(
            AppId::Nosos,
            true,
            AppAvailability::FeedFailed {
                installed: InstalledState::NotInstalled,
                offline: true,
                reason: SuiteReason::Update(UpdateError::Network("offline".into())),
            },
            AppRunState::Idle,
        ),
    ];
    let p_o2 = evaluate_suite_state(
        &five_healthy_one_offline,
        SessionMode::AfterCheck { cancelled: false },
        false,
        Lang::En,
    );
    assert_eq!(p_o2.phase, PresentationPhase::Ready);
    assert_eq!(p_o2.retry_action, RetryAction::ReloadFailedFeeds);

    // 5. AfterBatch PartialFail -> PartialFail phase + PartialFailure exit code (2) on close!
    let mut partial = UiSnapshot::new(vec![
        make(
            AppId::Bareed,
            true,
            AppAvailability::UpToDate {
                installed: Version::new(0, 6, 59),
            },
            AppRunState::Done {
                version: Version::new(0, 6, 59),
                was_update: false,
            },
        ),
        make(
            AppId::Nosos,
            true,
            AppAvailability::NotInstalled {
                latest: Version::new(0, 2, 0),
            },
            AppRunState::Failed(SuiteReason::Update(UpdateError::ChecksumMismatch)),
        ),
    ]);
    partial.mode = SessionMode::AfterBatch { cancelled: false };
    assert!(apply_cancel_or_close(&mut partial, Lang::En));
    let p_partial = partial.presentation(Lang::En);
    assert_eq!(p_partial.phase, PresentationPhase::PartialFail);
    assert_eq!(p_partial.exit_code, SuiteExitCode::PartialFailure);

    // 6. AfterBatch Done -> Done phase + Success (0)!
    let done = evaluate_suite_state(
        &[make(
            AppId::Bareed,
            true,
            AppAvailability::UpToDate {
                installed: Version::new(0, 6, 59),
            },
            AppRunState::Done {
                version: Version::new(0, 6, 59),
                was_update: false,
            },
        )],
        SessionMode::AfterBatch { cancelled: false },
        false,
        Lang::En,
    );
    assert_eq!(done.phase, PresentationPhase::Done);
    assert_eq!(done.exit_code, SuiteExitCode::Success);
}

#[test]
fn minor_small_screens_rendered_all_controls_reachable_in_en_and_ar() {
    // Smallest supported work areas (e.g. 1366x768 @ 125%-150% and 1024x600).
    for (w, h) in [(680u32, 500u32), (620u32, 460u32)] {
        for rtl in [false, true] {
            let lang = Lang::from_rtl(rtl);
            let (ui, win) = new_test_suite_ui(w, h);
            ui.set_rtl(rtl);

            let make_entries = |with_failure: bool| -> Vec<AppEntry> {
                official_catalog()
                    .into_iter()
                    .map(|spec| {
                        let is_last = spec.id == AppId::Wathaeq;
                        let mut e = AppEntry::new(spec, true);
                        e.availability = AppAvailability::NotInstalled {
                            latest: Version::new(0, 2, 0),
                        };
                        e.verified_asset = Some((
                            Version::new(0, 2, 0),
                            ReleaseAsset {
                                size: 32 * 1024 * 1024,
                                sha256: "11".repeat(32),
                                url: None,
                                filename: None,
                            },
                        ));
                        if with_failure && is_last {
                            e.run_state = AppRunState::Failed(SuiteReason::Update(
                                UpdateError::Io("No space left on device".into()),
                            ));
                        } else if with_failure {
                            e.run_state = AppRunState::Done {
                                version: Version::new(0, 2, 0),
                                was_update: false,
                            };
                        }
                        e
                    })
                    .collect()
            };

            for (label, mode, banner, with_fail) in [
                (
                    "ready",
                    SessionMode::AfterCheck { cancelled: false },
                    ActiveBanner::None,
                    false,
                ),
                (
                    "open-app",
                    SessionMode::PromptOpenApp,
                    ActiveBanner::OpenApp {
                        app_en: "Bareed".into(),
                        app_ar: "بريد".into(),
                        supports_close: true,
                    },
                    false,
                ),
                (
                    "partial-fail",
                    SessionMode::AfterBatch { cancelled: false },
                    ActiveBanner::PartialFail {
                        succeeded: 5,
                        failed: 1,
                        skipped: 0,
                        unconfirmed: 0,
                    },
                    true,
                ),
            ] {
                let mut snap = UiSnapshot::new(make_entries(with_fail));
                snap.mode = mode;
                snap.banner = banner;
                if with_fail {
                    snap.sync_row_auto_expand(AppId::Wathaeq.index());
                }
                render_snapshot(&ui, &snap, lang);
                let _ = render_suite_frame(&win, w, h);

                let wh = ui.get_layout_window_height();
                let header_y = ui.get_layout_header_y();
                let header_h = ui.get_layout_header_height();
                let banner_y = ui.get_layout_banner_y();
                let banner_h = ui.get_layout_banner_height();
                let list_y = ui.get_layout_list_y();
                let list_h = ui.get_layout_list_height();
                let list_content_h = ui.get_layout_list_content_height();
                let footer_y = ui.get_layout_footer_y();
                let footer_h = ui.get_layout_footer_height();

                assert!(
                    header_h > 80.0 && header_y + header_h <= footer_y + 1.0,
                    "{w}x{h} rtl={rtl} {label}: header out of bounds ({header_y}+{header_h}, footer_y={footer_y})"
                );
                if label != "ready" {
                    assert!(
                        banner_h > 24.0
                            && banner_y >= header_y + header_h - 1.0
                            && banner_y + banner_h <= list_y + 1.0,
                        "{w}x{h} rtl={rtl} {label}: banner must be visible above list (banner={banner_y}+{banner_h}, list_y={list_y})"
                    );
                }
                assert!(
                    list_h >= 60.0 && list_y + list_h <= footer_y + 1.0,
                    "{w}x{h} rtl={rtl} {label}: scrollable list must fit between header/banner and footer (list={list_y}+{list_h}, footer_y={footer_y})"
                );
                assert!(
                    footer_h >= 40.0 && footer_y + footer_h <= wh + 1.5,
                    "{w}x{h} rtl={rtl} {label}: footer buttons must stay completely reachable inside {wh}px (footer={footer_y}+{footer_h})"
                );
                // Verify scrolling reaches the 6th row when content overflows the viewport.
                if list_content_h > list_h + 2.0 {
                    ui.invoke_scroll_to_row(5);
                    let _ = render_suite_frame(&win, w, h);
                    assert!(
                        ui.get_layout_list_viewport_y() < 0.0,
                        "{w}x{h} rtl={rtl} {label}: scroll_to_row(5) must scroll overflowing list"
                    );
                }
            }
        }
    }
}

#[cfg(unix)]
pub(crate) fn capture_live_install() {
    let folder = PathBuf::from(std::env::var_os("MAKTAB_SUITE_SCREENSHOTS").unwrap());
    let (w, h) = (DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    let (ui, window) = new_test_suite_ui(w, h);
    let mut engine = SuiteEngine::new(
        official_catalog(),
        None,
        crate::SUITE_TARGET,
        OnlinePackageSource::default(),
        SystemInstallerRunner::default(),
        crate::SystemInspector,
        None,
    );
    engine.refresh_all(Lang::En);
    assert!(engine.entries.iter().all(AppEntry::is_installed_now));
    let render_at = |name: &str, rw: u32, rh: u32| {
        let (rw, rh) = (rw * 2, rh * 2);
        window
            .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
        let pixels = render_suite_frame(&window, rw, rh);
        assert!(
            ui.get_layout_footer_y() + ui.get_layout_footer_height() <= rh as f32 / 2.0 + 1.0,
            "{name} footer outside visible window"
        );
        let file = fs::File::create(folder.join(format!("{name}.png"))).unwrap();
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), rw, rh);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&bytes)
            .unwrap();
    };

    ui.set_phase(SuitePhase::Ready);
    ui.set_dark(true);
    ui.set_rtl(false);
    sync_ui_from_entries(&ui, &engine.entries, Lang::En);
    render_at("installed-en-dark", w, h);
    ui.set_dark(false);
    ui.set_rtl(true);
    sync_ui_from_entries(&ui, &engine.entries, Lang::Ar);
    render_at("installed-ar-light", w, h);
}

#[cfg(target_os = "linux")]
pub(crate) fn capture_missing_library() {
    let (ui, _window) = new_test_suite_ui(DEFAULT_WIN_W as u32, DEFAULT_WIN_H as u32);
    let mut entry = AppEntry::new(
        official_catalog()
            .into_iter()
            .find(|app| app.id == AppId::Bareed)
            .unwrap(),
        true,
    );
    entry.run_state = AppRunState::Failed(SuiteReason::MissingLibrary(
        crate::unix::libraries::Missing {
            package: "libwebkit2gtk-4.1-0".into(),
            command: "sudo apt install libwebkit2gtk-4.1-0".into(),
        },
    ));
    for lang in [Lang::En, Lang::Ar] {
        let rows = crate::build_row_models(&ui, std::slice::from_ref(&entry), &[false], lang);
        let row = rows.row_data(0).unwrap();
        assert!(row.expanded && row.error_summary.contains("libwebkit2gtk-4.1-0"));
        assert_eq!(
            row.copy_command.as_str(),
            "sudo apt install libwebkit2gtk-4.1-0"
        );
    }
}
