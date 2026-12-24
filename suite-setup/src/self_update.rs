// SPDX-License-Identifier: MPL-2.0
//! The installed copy keeps itself up to date: when the start check finds a
//! newer release, it downloads the new Maktab Setup, checks it and starts it.
//! That file then does what a download always does (`home.rs`): it asks this
//! window to close, takes its place and opens the installed copy again.
//!
//! Only on Windows so far, where the system itself vouches for the publisher.
use crate::engine::parse_newer_suite_version;
use maktab_kit::update::{
    status::UpdateError,
    verify::{ReleaseAsset, decode_hex},
};
use semver::Version;
use serde_json::Value;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

const SETUP_FILE: &str = "MaktabSetup-windows-x64.exe";
const DOWNLOADS: &str = "https://github.com/Hamza-Labs-Core/Maktab-Kit/releases/download";
/// Several times what it is today. A bigger file is not ours.
const MAX_SIZE: u64 = 100 * 1024 * 1024;
/// Tells the copy that opens next which version this update was for, so that
/// it does not try the same one again if it is still the old version.
const UPDATED_TO: &str = "MAKTAB_UPDATED_TO";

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
                url: Some(format!("{DOWNLOADS}/{tag}/{SETUP_FILE}")),
                filename: Some(SETUP_FILE.into()),
            })
        });
    Ok(Some(Release { version, setup }))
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

/// What this run knows about its own updates.
pub struct Updates {
    /// Only the installed copy replaces itself.
    installed: bool,
    /// `--lang` was given, so the next copy gets the language that way too.
    #[cfg_attr(not(windows), allow(dead_code))]
    asked_lang: bool,
    tried: Mutex<Option<Version>>,
    answered: AtomicBool,
}

impl Updates {
    pub fn new(installed: bool, asked_lang: bool) -> Self {
        let tried = std::env::var(UPDATED_TO).ok();
        Self {
            installed,
            asked_lang,
            tried: Mutex::new(tried.and_then(|version| version.parse().ok())),
            answered: AtomicBool::new(false),
        }
    }

    /// Whether GitHub has said in this run which release is the latest.
    pub fn answered(&self) -> bool {
        self.answered.load(Ordering::Acquire)
    }

    pub fn set_answered(&self) {
        self.answered.store(true, Ordering::Release);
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
pub use windows::run;

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::{
        catalog::{GITHUB_ALLOWED_HOSTS, OFFICIAL_PUBLISHER},
        engine::{LiveTransfer, PrivateStagingDir, SuiteCancel},
        platform,
        source::SUITE_TARGET,
        stage::Note,
    };
    use maktab_kit::update::{
        command_without_console,
        handoff::{
            AuthenticodePolicy, StagedUpdate, require_authenticode_timestamp,
            verify_authenticode_with_publisher,
        },
        install_paths::read_pe_file_version,
        net::{DOWNLOAD_IDLE, DownloadRequest, download_verified_asset_with_progress},
        status::Lang,
    };
    use std::{
        env,
        ffi::OsString,
        path::Path,
        process::{Child, Stdio},
        time::{Duration, Instant},
    };

    const APP: &str = "Maktab";
    /// How long the new version gets to ask this window to close.
    const TAKE_OVER: Duration = Duration::from_secs(90);

    /// Downloads, checks and starts the new version. `Ok` once this window has
    /// been asked to close for it. Whatever goes wrong before, the download is
    /// deleted and this copy goes on as it is.
    pub fn run(
        version: &Version,
        asset: &ReleaseAsset,
        updates: &Updates,
        language: impl FnOnce() -> Lang,
        cancel: &SuiteCancel,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), UpdateError> {
        let hosts: Vec<String> = GITHUB_ALLOWED_HOSTS
            .iter()
            .map(|h| (*h).to_owned())
            .collect();
        let temp = env::temp_dir();
        let (stage, staged) = fetch(&temp, version, asset, &hosts, false, cancel, progress)?;
        let child = staged.with_verified_image(|exe| {
            check(exe, version)?;
            if cancel.is_cancelled() {
                return Err(UpdateError::Cancelled);
            }
            let lang = updates.asked_lang.then(language);
            start(exe, version, arguments(env::args_os().skip(1), lang))
        })?;
        hand_over(child, stage, cancel, TAKE_OVER)
    }

    /// Fetches the file into a private new folder, which is emptied and
    /// removed again when the returned guard is dropped.
    pub(super) fn fetch(
        temp: &Path,
        version: &Version,
        asset: &ReleaseAsset,
        hosts: &[String],
        loopback: bool,
        cancel: &SuiteCancel,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(PrivateStagingDir, StagedUpdate), UpdateError> {
        // The download, its copy in the making, and the installed one.
        let needed = asset.size.saturating_mul(4);
        if platform::available_space(temp).is_some_and(|free| free < needed) {
            return Err(UpdateError::Io("no space left for the update".into()));
        }
        let url = asset
            .url
            .as_deref()
            .ok_or(UpdateError::MissingDownloadUrl)?;
        let version = version.to_string();
        let stage = PrivateStagingDir::create_in(temp)?;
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

    /// The system must trust the signature, it must be ours and carry a
    /// timestamp, and the file itself must be the version of the release.
    pub(super) fn check(exe: &Path, version: &Version) -> Result<(), UpdateError> {
        verify_authenticode_with_publisher(
            exe,
            AuthenticodePolicy::RequireValid,
            Some(OFFICIAL_PUBLISHER),
        )?;
        require_authenticode_timestamp(exe)?;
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

    fn start(exe: &Path, version: &Version, args: Vec<OsString>) -> Result<Child, UpdateError> {
        let child = command_without_console(exe)
            .args(args)
            .env(UPDATED_TO, version.to_string())
            .current_dir(platform::safe_working_dir(exe.parent().unwrap_or(exe)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| UpdateError::LaunchFailed(e.to_string()))?;
        platform::let_come_forward(child.id());
        Ok(child)
    }

    /// Waits until the new version has this window closed, which cancels this
    /// run. A running file cannot be deleted, so its folder is left for the
    /// copy that opens next.
    pub(super) fn hand_over(
        mut child: Child,
        stage: PrivateStagingDir,
        cancel: &SuiteCancel,
        limit: Duration,
    ) -> Result<(), UpdateError> {
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    drop(stage);
                    return Err(UpdateError::LaunchFailed(format!(
                        "the new version ended with {status}"
                    )));
                }
                Ok(None) if cancel.is_cancelled() => {
                    stage.leave();
                    return Ok(());
                }
                Ok(None) if started.elapsed() < limit => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(None) => {
                    stage.leave();
                    return Err(UpdateError::LaunchFailed(
                        "the new version did not take over".into(),
                    ));
                }
                Err(e) => {
                    stage.leave();
                    return Err(UpdateError::LaunchFailed(e.to_string()));
                }
            }
        }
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

    #[cfg(windows)]
    mod windows {
        use super::super::windows::{arguments, check, fetch, hand_over};
        use super::*;
        use crate::engine::{PrivateStagingDir, SuiteCancel};
        use maktab_kit::update::{command_without_console, owned_tree::sha256_bytes};
        use maktab_kit::update::{status::Lang, verify::encode_hex};
        use std::{
            fs,
            io::{Read, Write},
            net::TcpListener,
            path::Path,
            time::Duration,
        };

        const BODY: &[u8] = b"a new version";

        /// Serves `BODY` once and says where.
        fn serve() -> String {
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
                let _ = socket.write_all(&[head.as_bytes(), BODY].concat());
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
        ) -> Result<(PrivateStagingDir, maktab_kit::update::handoff::StagedUpdate), UpdateError>
        {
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
            let asset = asset(serve(), sha256_bytes(BODY));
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
            let changed = asset(serve(), sha256_bytes(b"something else"));
            assert!(get(temp.path(), &changed, "127.0.0.1").is_err());
            assert!(is_empty(temp.path()));
            let elsewhere = asset(serve(), sha256_bytes(BODY));
            assert!(get(temp.path(), &elsewhere, "github.com").is_err());
            assert!(is_empty(temp.path()));
        }

        #[test]
        fn a_new_version_that_ends_or_hangs_leaves_this_window_open() {
            let temp = tempfile::tempdir().unwrap();
            let stage = || PrivateStagingDir::create_in(temp.path()).unwrap();
            let cancel = SuiteCancel::new();
            let ended = command_without_console("cmd.exe")
                .args(["/d", "/c", "exit 3"])
                .spawn()
                .unwrap();
            assert!(hand_over(ended, stage(), &cancel, Duration::from_secs(60)).is_err());
            assert!(is_empty(temp.path()));

            let waits = || {
                command_without_console("ping.exe")
                    .args(["-n", "4", "127.0.0.1"])
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            };
            assert!(hand_over(waits(), stage(), &cancel, Duration::ZERO).is_err());
            // Asked to close: the folder stays for the next copy to clean.
            cancel.request_cancel();
            assert!(hand_over(waits(), stage(), &cancel, Duration::from_secs(60)).is_ok());
            assert!(!is_empty(temp.path()));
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
