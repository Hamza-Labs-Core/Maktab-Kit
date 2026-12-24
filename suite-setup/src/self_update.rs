// SPDX-License-Identifier: MPL-2.0
//! The installed copy keeps itself up to date: when the start check finds a
//! newer release, it downloads the new Maktab Setup, checks it and starts it.
//! That file then does what a download always does (`home.rs`): it asks this
//! window to close, takes its place and opens the installed copy again.
//! Everything until then runs beside the window, which stays usable.
//!
//! Only on Windows so far, where the system itself vouches for the publisher.
use crate::{
    catalog::{SUITE_LATEST_RELEASE_API_URL, SUITE_VERSION},
    engine::{AppEntry, SuiteCancel, parse_newer_suite_version},
};
use maktab_kit::update::{
    net::fetch_feed_bytes,
    status::UpdateError,
    verify::{ReleaseAsset, decode_hex},
};
use semver::Version;
use serde_json::Value;
use std::{path::PathBuf, sync::Mutex, time::Duration};

const SETUP_FILE: &str = "MaktabSetup-windows-x64.exe";
const DOWNLOADS: &str = "https://github.com/Hamza-Labs-Core/Maktab-Kit/releases/download";
/// Several times what it is today. A bigger file is not ours.
const MAX_SIZE: u64 = 100 * 1024 * 1024;
/// Tells the copy that opens next which version this update was for, so that
/// it does not try the same one again if it is still the old version.
const UPDATED_TO: &str = "MAKTAB_UPDATED_TO";
/// Tells it which apps the person has ticked and unticked.
const TICKS: &str = "MAKTAB_TICKS";

/// Builds for `test-self-update.ps1` look on this computer instead of GitHub.
/// The release workflow refuses to build a release with it, and searches the
/// file for the start of such an address. It is only compared while compiling,
/// so that no other build contains it.
const TEST_FEED: Option<&str> = match option_env!("MAKTAB_SETUP_TEST_FEED") {
    Some(feed) => {
        assert!(is_on_this_computer(feed), "not a test address");
        Some(feed)
    }
    None => None,
};

const fn is_on_this_computer(url: &str) -> bool {
    let (url, start) = (url.as_bytes(), b"http://127.0.0.1:");
    let mut i = 0;
    while i < start.len() {
        if i >= url.len() || url[i] != start[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Where downloads and what they leave behind are, for this user only. The
/// temp folder can be one that others may change.
pub fn folder() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let data = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    data.is_absolute().then(|| data.join("MaktabSetup"))
}

/// A release that is newer than this program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// The Windows download, if this release describes one completely.
    setup: Option<ReleaseAsset>,
}

/// Reads GitHub's answer about the latest release. `None` when this program is
/// not older.
pub fn newer_release(answer: &[u8], current: &str) -> Result<Option<Release>, UpdateError> {
    let release: Value =
        serde_json::from_slice(answer).map_err(|e| UpdateError::MalformedFeed(e.to_string()))?;
    let tag = release["tag_name"]
        .as_str()
        .ok_or_else(|| UpdateError::MalformedFeed("no tag_name".into()))?;
    if release["prerelease"] == true || release["draft"] == true {
        return Ok(None);
    }
    let Some(version) = parse_newer_suite_version(current, tag) else {
        return Ok(None);
    };
    let setup = release["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|asset| asset["name"] == SETUP_FILE && tag == format!("v{version}"))
        .and_then(|asset| {
            let size = asset["size"].as_u64()?;
            let sha256 = asset["digest"].as_str()?.strip_prefix("sha256:")?;
            decode_hex::<32>(sha256).ok()?;
            (1..=MAX_SIZE).contains(&size).then(|| ReleaseAsset {
                size,
                sha256: sha256.to_ascii_lowercase(),
                url: Some(format!(
                    "{}/{tag}/{SETUP_FILE}",
                    TEST_FEED.unwrap_or(DOWNLOADS)
                )),
                filename: Some(SETUP_FILE.into()),
            })
        });
    Ok(Some(Release { version, setup }))
}

fn latest_release() -> Result<Option<Release>, UpdateError> {
    let feed = TEST_FEED.map(|feed| format!("{feed}/latest"));
    let hosts = [if feed.is_some() {
        "127.0.0.1".to_owned()
    } else {
        "api.github.com".to_owned()
    }];
    let answer = fetch_feed_bytes(
        feed.as_deref().unwrap_or(SUITE_LATEST_RELEASE_API_URL),
        Some(&hosts),
        256 * 1024,
        Duration::from_secs(6),
        concat!("MaktabSetup/", env!("CARGO_PKG_VERSION")),
        feed.is_some(),
        None,
    )
    .map_err(|e| e.error)?;
    newer_release(&answer, SUITE_VERSION)
}

/// What to do about a newer release.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// This copy cannot replace itself: show where the new version is.
    Hint,
    Try(ReleaseAsset),
    /// The one try for this version was made, now or by the copy before.
    Tried,
}

/// Who may close this window for a new version. Either the window makes way
/// or the update is given up, never both: then no window would be left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum Turn {
    /// No new version of ours runs. One that the person started may ask.
    Idle,
    /// Ours runs and may ask this window to close.
    Opening,
    /// Ours is being ended, so its request no longer counts.
    GivenUp,
    /// This window closes, and the new version goes on.
    Replaced,
}

/// The ticks of the apps that can be ticked, for the next copy. It decides
/// about all others itself.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn ticks(entries: &[AppEntry]) -> String {
    let ticks = entries.iter().filter(|e| e.is_selectable()).map(|e| {
        let on = if e.selected { "on" } else { "off" };
        format!("{}={on}", e.spec.id.slug())
    });
    ticks.collect::<Vec<_>>().join(",")
}

/// Sets the ticks that the copy before this one had.
pub fn restore_ticks(entries: &mut [AppEntry]) {
    if let Ok(ticks) = std::env::var(TICKS) {
        set_ticks(entries, &ticks);
    }
}

fn set_ticks(entries: &mut [AppEntry], ticks: &str) {
    for (app, tick) in ticks.split(',').filter_map(|part| part.split_once('=')) {
        if let Some(entry) = entries.iter_mut().find(|e| e.spec.id.slug() == app) {
            entry.selected = tick == "on";
        }
    }
}

/// What this run knows about its own updates.
pub struct Updates {
    /// Only the installed copy replaces itself.
    installed: bool,
    /// `--lang` was given, so the next copy gets the language that way too.
    #[cfg_attr(not(windows), allow(dead_code))]
    asked_lang: bool,
    tried: Mutex<Option<Version>>,
    /// The person does not want the update now, or the window is closed.
    pub cancel: SuiteCancel,
    #[cfg_attr(not(windows), allow(dead_code))]
    turn: Mutex<Turn>,
}

impl Updates {
    pub fn new(installed: bool, asked_lang: bool) -> Self {
        let tried = std::env::var(UPDATED_TO).ok();
        Self {
            installed,
            asked_lang,
            tried: Mutex::new(tried.and_then(|version| version.parse().ok())),
            cancel: SuiteCancel::new(),
            turn: Mutex::new(Turn::Idle),
        }
    }

    /// Another version asks this window to close. `false` when that is the one
    /// this copy started and has given up: then the window stays.
    #[cfg(windows)]
    pub fn make_way(&self) -> bool {
        let mut turn = self.turn.lock().unwrap();
        let closes = match *turn {
            Turn::Idle | Turn::Replaced => true,
            Turn::Opening => !self.cancel.is_cancelled(),
            Turn::GivenUp => false,
        };
        if closes {
            *turn = Turn::Replaced;
        }
        closes
    }

    /// Moves on, unless this window already makes way.
    #[cfg(windows)]
    fn set_turn(&self, next: Turn) -> bool {
        let mut turn = self.turn.lock().unwrap();
        if *turn == Turn::Replaced {
            return false;
        }
        *turn = next;
        true
    }

    /// Asks which release is the latest, a few times if there is no answer.
    pub fn look(&self) -> Option<Release> {
        for wait in [0, 60, 300] {
            for _ in 0..wait * 10 {
                if self.cancel.is_cancelled() {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            match latest_release() {
                Ok(newer) => return newer,
                Err(e) => crate::log_self_update("looking for a newer version", &e),
            }
        }
        None
    }

    /// Hands out each version once.
    pub fn step(&self, release: &Release) -> Step {
        let (true, Some(setup)) = (self.installed, &release.setup) else {
            return Step::Hint;
        };
        let mut tried = self.tried.lock().unwrap();
        if tried.as_ref() == Some(&release.version) {
            return Step::Tried;
        }
        *tried = Some(release.version.clone());
        Step::Try(setup.clone())
    }
}

#[cfg(windows)]
pub use windows::download;

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::{
        catalog::{GITHUB_ALLOWED_HOSTS, OFFICIAL_PUBLISHER},
        engine::{LiveTransfer, PrivateStagingDir},
        platform,
        source::SUITE_TARGET,
        stage::Note,
    };
    use maktab_kit::update::{
        command_without_console,
        handoff::{StagedUpdate, require_authenticode_timestamp, verify_authenticode_not_revoked},
        install_paths::read_pe_file_version,
        net::{DOWNLOAD_IDLE, DownloadRequest, download_verified_asset_with_progress},
        status::Lang,
    };
    use std::{
        env,
        ffi::OsString,
        path::Path,
        process::{Child, Stdio},
        sync::atomic::AtomicBool,
        time::Instant,
    };

    const APP: &str = "Maktab";
    /// How long the new version gets to ask this window to close.
    const TAKE_OVER: Duration = Duration::from_secs(90);

    /// A checked new version in a folder of its own, which is deleted with it.
    pub struct Download {
        version: Version,
        staged: StagedUpdate,
        stage: PrivateStagingDir,
    }

    /// Downloads and checks the new version. Whatever goes wrong here or in
    /// [`Download::open`], the download is deleted and this copy goes on.
    pub fn download(
        version: &Version,
        asset: &ReleaseAsset,
        cancel: &SuiteCancel,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<Download, UpdateError> {
        let folder = folder().ok_or_else(|| UpdateError::Io("no folder for updates".into()))?;
        std::fs::create_dir_all(&folder)?;
        let loopback = TEST_FEED.is_some();
        let mut hosts: Vec<String> = GITHUB_ALLOWED_HOSTS
            .iter()
            .map(|h| (*h).to_owned())
            .collect();
        if loopback {
            hosts = vec!["127.0.0.1".into()];
        }
        let (stage, staged) = fetch(&folder, version, asset, &hosts, loopback, cancel, progress)?;
        staged.with_verified_image(|exe| check(exe, version))?;
        Ok(Download {
            version: version.clone(),
            staged,
            stage,
        })
    }

    impl Download {
        /// Starts the new version. `Ok` once it has this window closed.
        pub fn open(self, updates: &Updates, lang: Lang, ticks: &str) -> Result<(), UpdateError> {
            let lang = updates.asked_lang.then_some(lang);
            let args = arguments(env::args_os().skip(1), lang);
            self.open_with(updates, TAKE_OVER, check, |exe, version| {
                start(exe, version, args, ticks)
            })
        }

        pub(super) fn open_with(
            self,
            updates: &Updates,
            limit: Duration,
            check: impl FnOnce(&Path, &Version) -> Result<(), UpdateError>,
            start: impl FnOnce(&Path, &Version) -> Result<Child, UpdateError>,
        ) -> Result<(), UpdateError> {
            // The file cannot be changed, moved or replaced until this window
            // closes. By then the new version has read what it installs.
            self.staged.with_verified_image(|exe| {
                check(exe, &self.version)?;
                if updates.cancel.is_cancelled() || !updates.set_turn(Turn::Opening) {
                    return Err(UpdateError::Cancelled);
                }
                let child = start(exe, &self.version).inspect_err(|_| {
                    updates.set_turn(Turn::Idle);
                })?;
                hand_over(child, updates, limit)
            })?;
            // It still runs and cannot be deleted: the next copy does that.
            self.stage.leave();
            Ok(())
        }

        #[cfg(test)]
        pub(super) fn new(
            version: Version,
            (stage, staged): (PrivateStagingDir, StagedUpdate),
        ) -> Self {
            Self {
                version,
                staged,
                stage,
            }
        }
    }

    /// Fetches the file into a private new folder, which is emptied and
    /// removed again when the returned guard is dropped.
    pub(super) fn fetch(
        folder: &Path,
        version: &Version,
        asset: &ReleaseAsset,
        hosts: &[String],
        loopback: bool,
        cancel: &SuiteCancel,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(PrivateStagingDir, StagedUpdate), UpdateError> {
        // The download, its copy in the making, and the installed one.
        let needed = asset.size.saturating_mul(4);
        if platform::available_space(folder).is_some_and(|free| free < needed) {
            return Err(UpdateError::Io("no space left for the update".into()));
        }
        let url = asset
            .url
            .as_deref()
            .ok_or(UpdateError::MissingDownloadUrl)?;
        let version = version.to_string();
        let stage = PrivateStagingDir::create_for_user(folder)?;
        let dir = stage.path().join(APP.to_ascii_lowercase());
        let note = Note::start(
            stage.path(),
            APP,
            SUITE_TARGET,
            &version,
            &asset.sha256,
            asset.size,
        );
        let mut transfer = LiveTransfer::new(&dir, APP, SUITE_TARGET, note);
        let asked = AtomicBool::new(true);
        let log = crate::engine::default_log_path();
        let request = DownloadRequest {
            app_name: APP,
            version: &version,
            target: SUITE_TARGET,
            url,
            asset,
            staging_dir: &dir,
            allowed_hosts: hosts,
            asked: &asked,
            cancelled: Some(cancel.flag()),
            idle_timeout: DOWNLOAD_IDLE,
            user_agent: concat!("MaktabSetup/", env!("CARGO_PKG_VERSION")),
            allow_insecure_loopback: loopback,
            log_file: Some(&log),
        };
        let fetched = download_verified_asset_with_progress(&request, |received, total| {
            transfer.observe(received);
            progress(received, total);
        });
        match fetched {
            Ok(path) => {
                drop(transfer);
                let staged = StagedUpdate {
                    version,
                    target: SUITE_TARGET.into(),
                    path,
                    asset: asset.clone(),
                };
                Ok((stage, staged))
            }
            Err(e) => {
                transfer.discard(&version, &asset.sha256);
                Err(e.error)
            }
        }
    }

    /// The system must trust the signature and know that it is not revoked. It
    /// must be ours and carry a timestamp, and the file itself must be the
    /// version of the release.
    pub(super) fn check(exe: &Path, version: &Version) -> Result<(), UpdateError> {
        // Only a debug build that was made for the test server takes a file
        // without a signature. Every release build checks it.
        if !(cfg!(debug_assertions) && TEST_FEED.is_some()) {
            verify_authenticode_not_revoked(exe, OFFICIAL_PUBLISHER)?;
            require_authenticode_timestamp(exe)?;
        }
        match read_pe_file_version(exe) {
            Some(found) if found == *version => Ok(()),
            Some(found) => Err(UpdateError::InvalidVersion(format!(
                "the file is {found}, not {version}"
            ))),
            None => Err(UpdateError::InvalidVersion("the file has none".into())),
        }
    }

    /// The options of this run. A language asked for with `--lang` becomes the
    /// one the window shows now; any other is in the shared settings.
    pub(super) fn arguments(
        args: impl Iterator<Item = OsString>,
        lang: Option<Lang>,
    ) -> Vec<OsString> {
        let Some(lang) = lang else {
            return args.collect();
        };
        let option = if lang.is_rtl() {
            "--lang=ar"
        } else {
            "--lang=en"
        };
        args.filter(|arg| !arg.to_str().is_some_and(|a| a.starts_with("--lang=")))
            .chain([option.into()])
            .collect()
    }

    fn start(
        exe: &Path,
        version: &Version,
        args: Vec<OsString>,
        ticks: &str,
    ) -> Result<Child, UpdateError> {
        let child = command_without_console(exe)
            .args(args)
            .env(UPDATED_TO, version.to_string())
            .env(TICKS, ticks)
            .current_dir(platform::safe_working_dir(exe.parent().unwrap_or(exe)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| UpdateError::LaunchFailed(e.to_string()))?;
        platform::let_come_forward(child.id());
        Ok(child)
    }

    /// Waits until the new version has this window closed. If it does not, or
    /// the person cancels or closes the window, it is ended. That is safe: it
    /// changes nothing while this copy runs and holds the install lock.
    pub(super) fn hand_over(
        mut child: Child,
        updates: &Updates,
        limit: Duration,
    ) -> Result<(), UpdateError> {
        let started = Instant::now();
        let failed = loop {
            if *updates.turn.lock().unwrap() == Turn::Replaced {
                return Ok(());
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    break UpdateError::LaunchFailed(format!(
                        "the new version ended with {status}"
                    ));
                }
                Ok(None) if updates.cancel.is_cancelled() => break UpdateError::Cancelled,
                Ok(None) if started.elapsed() < limit => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    break UpdateError::LaunchFailed("the new version did not take over".into());
                }
                Err(e) => break UpdateError::LaunchFailed(e.to_string()),
            }
        };
        if !updates.set_turn(Turn::GivenUp) {
            // This window has just been asked to close, and does.
            return Ok(());
        }
        let _ = child.kill();
        let _ = child.wait();
        updates.set_turn(Turn::Idle);
        Err(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "ab54d286f0a4b1f2c3d4e5f60718293a4b5c6d7e8f90112233445566778899aa";

    fn answer(tag: &str, size: u64, digest: &str) -> Vec<u8> {
        serde_json::json!({
            "tag_name": tag, "prerelease": false, "draft": false,
            "assets": [
                {"name": "MaktabSetup-SHA256SUMS.txt", "size": 95, "digest": format!("sha256:{SHA}")},
                {"name": SETUP_FILE, "size": size, "digest": digest,
                 "browser_download_url": "https://elsewhere.example/file.exe"},
            ],
        })
        .to_string()
        .into_bytes()
    }

    fn release(version: &str) -> Release {
        let digest = format!("sha256:{SHA}");
        newer_release(
            &answer(&format!("v{version}"), 22_027_688, &digest),
            "0.0.1",
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn a_newer_release_is_read_with_our_own_address() {
        let found = release("0.9.36");
        assert_eq!(found.version, Version::new(0, 9, 36));
        let setup = found.setup.unwrap();
        assert_eq!((setup.size, setup.sha256.as_str()), (22_027_688, SHA));
        assert_eq!(
            setup.url.as_deref(),
            Some(
                "https://github.com/Hamza-Labs-Core/Maktab-Kit/releases/download/v0.9.36/MaktabSetup-windows-x64.exe"
            )
        );
    }

    #[test]
    fn the_same_an_older_or_a_trial_release_is_no_update() {
        let digest = format!("sha256:{SHA}");
        for (tag, current) in [
            ("v0.9.36", "0.9.36"),
            ("v0.9.35", "0.9.36"),
            ("v0.9.37-rc1", "0.9.36"),
        ] {
            assert_eq!(newer_release(&answer(tag, 1, &digest), current), Ok(None));
        }
        let trial = br#"{"tag_name":"v0.9.37","prerelease":true}"#;
        assert_eq!(newer_release(trial, "0.9.36"), Ok(None));
        assert!(newer_release(b"<html>", "0.9.36").is_err());
        assert!(newer_release(br#"{"message":"rate limit"}"#, "0.9.36").is_err());
    }

    /// The new version is still named, with the link to its page.
    #[test]
    fn a_download_that_is_not_fully_described_is_only_a_hint() {
        let digest = format!("sha256:{SHA}");
        let updates = Updates::new(true, false);
        for answer in [
            answer("v0.9.37", 0, &digest),
            answer("v0.9.37", MAX_SIZE + 1, &digest),
            answer("v0.9.37", 1, "sha256:short"),
            answer("v0.9.37", 1, SHA),
            answer("0.9.37", 1, &digest),
            br#"{"tag_name":"v0.9.37"}"#.to_vec(),
        ] {
            let found = newer_release(&answer, "0.9.36").unwrap().unwrap();
            assert_eq!(found.version, Version::new(0, 9, 37));
            assert_eq!(updates.step(&found), Step::Hint);
        }
    }

    #[test]
    fn each_version_is_tried_once_and_only_by_the_installed_copy() {
        assert_eq!(
            Updates::new(false, false).step(&release("0.9.37")),
            Step::Hint
        );
        let updates = Updates::new(true, false);
        assert!(matches!(updates.step(&release("0.9.37")), Step::Try(_)));
        assert_eq!(updates.step(&release("0.9.37")), Step::Tried);
        assert!(matches!(updates.step(&release("0.9.38")), Step::Try(_)));
        // The copy that opens after an update and is still the old version.
        let updates = Updates {
            tried: Mutex::new(Some(Version::new(0, 9, 37))),
            ..Updates::new(true, false)
        };
        assert_eq!(updates.step(&release("0.9.37")), Step::Tried);
    }

    #[test]
    fn the_next_copy_has_the_same_ticks() {
        let entries = || -> Vec<_> {
            let apps = crate::catalog::official_catalog().into_iter();
            apps.map(|app| AppEntry::new(app, true)).collect()
        };
        let mut before = entries();
        before[1].selected = false;
        // This one is current and cannot be ticked, so nothing is said of it.
        before[2].selected = false;
        before[2].availability = crate::engine::AppAvailability::UpToDate {
            installed: Version::new(0, 2, 0),
        };
        let said = ticks(&before);
        assert!(!said.contains(before[2].spec.id.slug()), "{said}");
        let mut after = entries();
        after[0].selected = false;
        set_ticks(&mut after, &said);
        let selected: Vec<_> = after.iter().map(|e| e.selected).collect();
        assert_eq!(selected, [true, false, true, true, true, true]);
        set_ticks(&mut after, "another=off,,nonsense");
        assert_eq!(after.iter().filter(|e| e.selected).count(), 5);
    }

    #[test]
    fn a_test_address_is_on_this_computer() {
        assert!(is_on_this_computer("http://127.0.0.1:8080"));
        for url in [
            "",
            "http://127.0.0.1",
            "https://127.0.0.1:1",
            "http://127.0.0.11:1",
        ] {
            assert!(!is_on_this_computer(url), "{url}");
        }
    }

    #[cfg(windows)]
    mod windows {
        use super::super::windows::{Download, arguments, check, fetch, hand_over};
        use super::*;
        use crate::engine::PrivateStagingDir;
        use maktab_kit::update::{
            command_without_console, handoff::StagedUpdate, owned_tree::sha256_bytes, status::Lang,
            verify::encode_hex,
        };
        use std::{
            fs,
            io::{Read, Write},
            net::TcpListener,
            path::Path,
            process::{Child, Stdio},
            sync::atomic::{AtomicBool, AtomicU64, Ordering},
            time::Instant,
        };

        const BODY: &[u8] = b"a new version";
        const LONG: Duration = Duration::from_secs(60);

        /// Serves `BODY` once, with a pause before each byte, and says where.
        fn serve(pause: Duration) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") && socket.read(&mut byte).unwrap() == 1 {
                    request.push(byte[0]);
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    BODY.len()
                );
                let _ = socket.write_all(head.as_bytes());
                for byte in BODY {
                    std::thread::sleep(pause);
                    if socket.write_all(&[*byte]).is_err() {
                        break;
                    }
                }
            });
            format!("http://{address}/{SETUP_FILE}")
        }

        fn asset(url: String, sha256: [u8; 32]) -> ReleaseAsset {
            ReleaseAsset {
                size: BODY.len() as u64,
                sha256: encode_hex(&sha256),
                url: Some(url),
                filename: None,
            }
        }

        fn get(
            temp: &Path,
            asset: &ReleaseAsset,
            host: &str,
        ) -> Result<(PrivateStagingDir, StagedUpdate), UpdateError> {
            let version = Version::new(0, 9, 37);
            let hosts = [host.to_owned()];
            let cancel = SuiteCancel::new();
            fetch(temp, &version, asset, &hosts, true, &cancel, &mut |_, _| {})
        }

        fn is_empty(folder: &Path) -> bool {
            fs::read_dir(folder).unwrap().next().is_none()
        }

        #[test]
        fn an_unsigned_download_is_refused_and_leaves_nothing_behind() {
            let temp = tempfile::tempdir().unwrap();
            let asset = asset(serve(Duration::ZERO), sha256_bytes(BODY));
            let (stage, staged) = get(temp.path(), &asset, "127.0.0.1").unwrap();
            assert_eq!(fs::read(&staged.path).unwrap(), BODY);
            let refused = staged.with_verified_image(|exe| check(exe, &Version::new(0, 9, 37)));
            assert!(
                matches!(refused, Err(UpdateError::AuthenticodeFailed(_))),
                "{refused:?}"
            );
            drop(stage);
            assert!(is_empty(temp.path()));
        }

        #[test]
        fn a_changed_file_or_another_server_leaves_nothing_behind() {
            let temp = tempfile::tempdir().unwrap();
            let changed = asset(serve(Duration::ZERO), sha256_bytes(b"something else"));
            assert!(get(temp.path(), &changed, "127.0.0.1").is_err());
            assert!(is_empty(temp.path()));
            // Refused before anything connects to it.
            let url = format!("https://elsewhere.example/{SETUP_FILE}");
            let elsewhere = asset(url, sha256_bytes(BODY));
            assert_eq!(
                get(temp.path(), &elsewhere, "github.com").err(),
                Some(UpdateError::DisallowedHost("elsewhere.example".into()))
            );
            assert!(is_empty(temp.path()));
        }

        /// Runs for about a minute if nobody ends it.
        fn slow_program() -> Child {
            command_without_console("ping.exe")
                .args(["-n", "60", "127.0.0.1"])
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        }

        /// Whether the process with this ID still runs.
        fn runs(pid: u32) -> bool {
            let list = command_without_console("tasklist.exe")
                .args(["/nh", "/fi", &format!("PID eq {pid}")])
                .output()
                .unwrap();
            String::from_utf8_lossy(&list.stdout).contains(&pid.to_string())
        }

        fn end(pid: u32) {
            let ended = command_without_console("taskkill.exe")
                .args(["/f", "/pid", &pid.to_string()])
                .output();
            assert!(ended.unwrap().status.success());
        }

        #[test]
        fn a_new_version_that_ends_or_hangs_is_gone_before_the_update_fails() {
            let updates = Updates::new(true, false);
            let ended = command_without_console("cmd.exe")
                .args(["/d", "/c", "exit 3"])
                .spawn()
                .unwrap();
            assert!(hand_over(ended, &updates, LONG).is_err());

            let hangs = slow_program();
            let pid = hangs.id();
            assert!(runs(pid));
            let failed = hand_over(hangs, &updates, Duration::from_millis(100));
            assert!(matches!(failed, Err(UpdateError::LaunchFailed(_))));
            assert!(!runs(pid));
        }

        #[test]
        fn a_window_the_person_closes_does_not_open_again() {
            let updates = Updates::new(true, false);
            let child = slow_program();
            let pid = child.id();
            std::thread::scope(|scope| {
                let waits = scope.spawn(|| hand_over(child, &updates, LONG));
                std::thread::sleep(Duration::from_millis(200));
                updates.cancel.request_cancel();
                assert_eq!(waits.join().unwrap(), Err(UpdateError::Cancelled));
            });
            assert!(!runs(pid));

            // Asked to make way: the new version goes on.
            let updates = Updates::new(true, false);
            let child = slow_program();
            let pid = child.id();
            assert!(updates.make_way());
            updates.cancel.request_cancel();
            assert_eq!(hand_over(child, &updates, LONG), Ok(()));
            assert!(runs(pid));
            end(pid);
        }

        /// Cancel or the time limit, and the request of the new version to
        /// close this window, can come at the same moment.
        #[test]
        fn a_window_is_left_whichever_comes_first() {
            for by_cancel in [true, false] {
                let limit = if by_cancel { LONG } else { Duration::ZERO };
                let give_up = |updates: &Updates| {
                    if by_cancel {
                        updates.cancel.request_cancel();
                    }
                };
                // Given up first: the new version is gone, this window stays.
                let updates = Updates::new(true, false);
                assert!(updates.set_turn(Turn::Opening));
                let child = slow_program();
                let pid = child.id();
                give_up(&updates);
                assert_eq!(updates.make_way(), !by_cancel);
                if by_cancel {
                    assert!(hand_over(child, &updates, limit).is_err());
                    assert!(!runs(pid));
                    // Another download or the uninstaller may still ask.
                    assert!(updates.make_way());
                } else {
                    // Asked first: this window closes, the new version goes on.
                    assert_eq!(hand_over(child, &updates, limit), Ok(()));
                    assert!(runs(pid));
                    end(pid);
                }
            }

            // The limit has passed and the new version is just being ended.
            let updates = Updates::new(true, false);
            assert!(updates.set_turn(Turn::GivenUp));
            assert!(!updates.make_way());
            assert!(updates.set_turn(Turn::Idle));
            assert!(updates.make_way());
            // Now it is too late to give up.
            assert!(!updates.set_turn(Turn::GivenUp));
        }

        #[test]
        fn a_revoked_or_unanswered_signature_starts_nothing_and_leaves_nothing() {
            for reason in ["a certificate is revoked", "no answer"] {
                let temp = tempfile::tempdir().unwrap();
                let asset = asset(serve(Duration::ZERO), sha256_bytes(BODY));
                let got = get(temp.path(), &asset, "127.0.0.1").unwrap();
                let refused = UpdateError::AuthenticodeFailed(reason.into());
                let result = Download::new(Version::new(0, 9, 37), got).open_with(
                    &Updates::new(true, false),
                    LONG,
                    |_, _| Err(refused.clone()),
                    |_, _| panic!("started"),
                );
                assert_eq!(result, Err(refused));
                assert!(is_empty(temp.path()));
            }
        }

        #[test]
        fn the_download_cannot_be_changed_or_moved_while_it_opens() {
            let temp = tempfile::tempdir().unwrap();
            let asset = asset(serve(Duration::ZERO), sha256_bytes(BODY));
            let got = get(temp.path(), &asset, "127.0.0.1").unwrap();
            let updates = Updates::new(true, false);
            let result = Download::new(Version::new(0, 9, 37), got).open_with(
                &updates,
                LONG,
                |_, _| Ok(()),
                |exe, _| {
                    assert!(fs::write(exe, "another").is_err());
                    assert!(fs::rename(exe, exe.with_extension("old")).is_err());
                    assert!(fs::remove_file(exe).is_err());
                    assert!(updates.make_way());
                    Ok(command_without_console("cmd.exe")
                        .args(["/d", "/c", "exit 0"])
                        .spawn()
                        .unwrap())
                },
            );
            assert_eq!(result, Ok(()));
            // The next copy finds the folder and deletes it.
            assert!(!is_empty(temp.path()));
            let stop = AtomicBool::new(false);
            assert_eq!(
                crate::platform::cleanup_stale_staging_dirs(temp.path(), &stop),
                1
            );
            assert!(is_empty(temp.path()));
        }

        #[test]
        fn others_cannot_use_the_download_folder_even_below_an_open_one() {
            let temp = tempfile::tempdir().unwrap();
            let rights = |path: &Path| {
                let out = command_without_console("icacls.exe")
                    .arg(path)
                    .output()
                    .unwrap();
                assert!(out.status.success());
                String::from_utf8_lossy(&out.stdout).into_owned()
            };
            let opened = command_without_console("icacls.exe")
                .arg(temp.path())
                .args(["/grant", "*S-1-1-0:(OI)(CI)F"])
                .output()
                .unwrap();
            assert!(opened.status.success());
            let open_file = temp.path().join("file");
            fs::write(&open_file, "").unwrap();
            let everyone = rights(&open_file);
            fs::remove_file(open_file).unwrap();

            let asset = asset(serve(Duration::ZERO), sha256_bytes(BODY));
            let (stage, staged) = get(temp.path(), &asset, "127.0.0.1").unwrap();
            for path in [stage.path(), staged.path.as_path()] {
                let own = rights(path);
                // One entry for the owner and one for Windows.
                assert_eq!(own.matches(":(").count(), 2, "{own}");
            }
            assert!(everyone.matches(":(").count() > 2, "{everyone}");
            drop(staged);
            drop(stage);
            assert!(is_empty(temp.path()));
        }

        #[test]
        fn a_slow_download_can_be_cancelled_and_is_deleted() {
            let temp = tempfile::tempdir().unwrap();
            let asset = asset(serve(Duration::from_secs(1)), sha256_bytes(BODY));
            let (cancel, got) = (SuiteCancel::new(), AtomicU64::new(0));
            std::thread::scope(|scope| {
                let download = scope.spawn(|| {
                    fetch(
                        temp.path(),
                        &Version::new(0, 9, 37),
                        &asset,
                        &["127.0.0.1".to_owned()],
                        true,
                        &cancel,
                        &mut |received, _| got.store(received, Ordering::Release),
                    )
                    .map(|_| ())
                });
                let started = Instant::now();
                while got.load(Ordering::Acquire) == 0 {
                    assert!(started.elapsed() < LONG);
                    std::thread::sleep(Duration::from_millis(10));
                }
                cancel.request_cancel();
                assert_eq!(download.join().unwrap(), Err(UpdateError::Cancelled));
            });
            assert!(got.load(Ordering::Acquire) < BODY.len() as u64);
            assert!(is_empty(temp.path()));
        }

        #[test]
        fn the_new_version_gets_the_same_options_and_the_current_language() {
            let given = || ["--lang=en", "--apps=nosos"].into_iter().map(Into::into);
            assert_eq!(arguments(given(), None), ["--lang=en", "--apps=nosos"]);
            assert_eq!(
                arguments(given(), Some(Lang::Ar)),
                ["--apps=nosos", "--lang=ar"]
            );
        }

        /// The release workflow runs this on the file it has just signed, so
        /// that no release goes out which installed copies would refuse.
        #[test]
        #[ignore = "needs MAKTAB_SIGNED_SETUP"]
        fn a_signed_release_is_accepted() {
            let exe = std::env::var_os("MAKTAB_SIGNED_SETUP").unwrap();
            let version = env!("CARGO_PKG_VERSION").parse().unwrap();
            check(Path::new(&exe), &version).unwrap();
            assert!(check(Path::new(&exe), &Version::new(0, 0, 1)).is_err());
        }
    }
}
