// SPDX-License-Identifier: MPL-2.0
use super::*;
use ed25519_dalek::SigningKey;
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    sync::atomic::AtomicBool,
    time::Duration,
};

fn test_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn sha256_hex(data: &[u8]) -> String {
    encode_hex(&Sha256::digest(data))
}

fn sample_manifest(
    version: &str,
    target: &str,
    bytes: &[u8],
    published: Option<u64>,
) -> ReleaseManifest {
    let mut assets = BTreeMap::new();
    assets.insert(
        target.to_owned(),
        ReleaseAsset {
            size: bytes.len() as u64,
            sha256: sha256_hex(bytes),
            url: None,
            filename: None,
        },
    );
    ReleaseManifest {
        version: version.to_owned(),
        published,
        assets,
    }
}

fn signed_feed_bytes(manifest: &ReleaseManifest, key: &SigningKey) -> Vec<u8> {
    let env = sign_manifest(manifest, key).unwrap();
    serde_json::to_vec(&env).unwrap()
}

fn build_tar_gz(entries: &[(&str, tar::EntryType, &[u8], Option<&str>)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (path, kind, data, link) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(*kind);
        header.set_mode(0o755);
        header.set_size(if kind.is_file() { data.len() as u64 } else { 0 });
        if let Some(target) = link {
            // Write raw path bytes so we can test malicious paths (`..`, `/abs`).
            let raw_name = path.as_bytes();
            header.as_gnu_mut().unwrap().name[..raw_name.len()].copy_from_slice(raw_name);
            let raw_link = target.as_bytes();
            header.as_gnu_mut().unwrap().linkname[..raw_link.len()].copy_from_slice(raw_link);
            header.set_cksum();
            builder.append(&header, std::io::empty()).unwrap();
        } else if path.contains("..") || path.starts_with('/') {
            let raw_name = path.as_bytes();
            header.as_gnu_mut().unwrap().name[..raw_name.len()].copy_from_slice(raw_name);
            header.set_cksum();
            builder.append(&header, *data).unwrap();
        } else {
            header.set_cksum();
            builder.append_data(&mut header, path, *data).unwrap();
        }
    }
    builder.into_inner().unwrap().finish().unwrap()
}

// ---------------------------------------------------------------------------
// 1. Feed signature, schema, semver, and anti-rollback tests
// ---------------------------------------------------------------------------

#[test]
fn valid_ed25519_feed_verifies_and_matches_bareed_format() {
    let key = test_key(7);
    let payload = b"signed installer bytes";
    let manifest = sample_manifest("0.8.0", "windows-x64", payload, Some(1_750_000_000));
    let feed = signed_feed_bytes(&manifest, &key);
    let temp = tempfile::tempdir().unwrap();
    let opts = VerifyOptions {
        watermark_dir: Some(temp.path().to_path_buf()),
        release_floor: 1_700_000_000,
        ..VerifyOptions::default()
    };

    let verified = verify_feed_bytes(&feed, &key.verifying_key(), "0.7.0", "windows-x64", &opts)
        .unwrap()
        .expect("should report newer version");
    assert_eq!(verified.version, semver::Version::new(0, 8, 0));
    assert_eq!(verified.asset.size, payload.len() as u64);
    assert_eq!(verified.asset.sha256, sha256_hex(payload));

    // Retrying the exact same signed release remains valid (e.g. after network drop).
    let retry = verify_feed_bytes(&feed, &key.verifying_key(), "0.7.0", "windows-x64", &opts)
        .unwrap()
        .expect("retry of identical release succeeds");
    assert_eq!(retry.version, verified.version);

    // An older publication timestamp is rejected as rollback.
    let older = sample_manifest("0.8.1", "windows-x64", payload, Some(1_749_999_999));
    let older_feed = signed_feed_bytes(&older, &key);
    assert_eq!(
        verify_feed_bytes(
            &older_feed,
            &key.verifying_key(),
            "0.7.0",
            "windows-x64",
            &opts
        )
        .unwrap_err(),
        UpdateError::OutdatedRelease
    );
}

#[test]
fn tampered_wrong_key_truncated_and_invalid_hex_signatures_are_rejected() {
    let key = test_key(11);
    let other_key = test_key(22);
    let payload = b"hello";
    let manifest = sample_manifest("1.0.0", "windows-x64", payload, Some(1_750_000_000));
    let env = sign_manifest(&manifest, &key).unwrap();
    let opts = VerifyOptions::default();

    // Tampered payload
    let tampered = ReleaseEnvelope {
        body: env.body.replace("1.0.0", "1.0.1"),
        signature: env.signature.clone(),
    };
    assert_eq!(
        verify_feed_bytes(
            &serde_json::to_vec(&tampered).unwrap(),
            &key.verifying_key(),
            "0.9.0",
            "windows-x64",
            &opts
        )
        .unwrap_err(),
        UpdateError::InvalidSignature
    );

    // Wrong verifying key
    let raw = serde_json::to_vec(&env).unwrap();
    assert_eq!(
        verify_feed_bytes(
            &raw,
            &other_key.verifying_key(),
            "0.9.0",
            "windows-x64",
            &opts
        )
        .unwrap_err(),
        UpdateError::InvalidSignature
    );

    // Truncated signature
    let truncated = ReleaseEnvelope {
        body: env.body.clone(),
        signature: env.signature[..64].to_owned(),
    };
    assert_eq!(
        verify_feed_bytes(
            &serde_json::to_vec(&truncated).unwrap(),
            &key.verifying_key(),
            "0.9.0",
            "windows-x64",
            &opts
        )
        .unwrap_err(),
        UpdateError::MalformedSignature
    );

    // Invalid hex characters
    let bad_hex = ReleaseEnvelope {
        body: env.body.clone(),
        signature: "z".repeat(128),
    };
    assert_eq!(
        verify_feed_bytes(
            &serde_json::to_vec(&bad_hex).unwrap(),
            &key.verifying_key(),
            "0.9.0",
            "windows-x64",
            &opts
        )
        .unwrap_err(),
        UpdateError::MalformedSignature
    );
}

#[test]
fn downgrade_same_version_malformed_semver_and_prerelease_rules() {
    let key = test_key(33);
    let payload = b"bin";
    let opts = VerifyOptions::default();

    // Downgrade returns None.
    let older = signed_feed_bytes(
        &sample_manifest("0.6.9", "windows-x64", payload, Some(100)),
        &key,
    );
    assert_eq!(
        verify_feed_bytes(&older, &key.verifying_key(), "0.7.0", "windows-x64", &opts).unwrap(),
        None
    );

    // Same version returns None.
    let same = signed_feed_bytes(
        &sample_manifest("0.7.0", "windows-x64", payload, Some(100)),
        &key,
    );
    assert_eq!(
        verify_feed_bytes(&same, &key.verifying_key(), "0.7.0", "windows-x64", &opts).unwrap(),
        None
    );

    // Malformed semver & build metadata rejected.
    for bad in ["v0.8.0", "0.8", "not-a-version", "0.8.0+meta"] {
        let feed = signed_feed_bytes(
            &sample_manifest(bad, "windows-x64", payload, Some(100)),
            &key,
        );
        assert!(
            matches!(
                verify_feed_bytes(&feed, &key.verifying_key(), "0.7.0", "windows-x64", &opts),
                Err(UpdateError::InvalidVersion(_))
            ),
            "expected InvalidVersion for {bad}"
        );
    }

    // Pre-release ignored when current is stable and allow_prerelease is false.
    let pre = signed_feed_bytes(
        &sample_manifest("0.8.0-beta.1", "windows-x64", payload, Some(100)),
        &key,
    );
    assert_eq!(
        verify_feed_bytes(&pre, &key.verifying_key(), "0.7.0", "windows-x64", &opts).unwrap(),
        None
    );

    // Pre-release accepted when current is already a pre-release.
    assert!(
        verify_feed_bytes(
            &pre,
            &key.verifying_key(),
            "0.8.0-alpha.1",
            "windows-x64",
            &opts
        )
        .unwrap()
        .is_some()
    );

    // Pre-release accepted when explicitly opted in.
    let opt_in = VerifyOptions {
        allow_prerelease: true,
        ..VerifyOptions::default()
    };
    assert!(
        verify_feed_bytes(&pre, &key.verifying_key(), "0.7.0", "windows-x64", &opt_in)
            .unwrap()
            .is_some()
    );
}

#[test]
fn oversized_feed_and_invalid_asset_sizes_are_rejected() {
    let key = test_key(44);
    let opts = VerifyOptions {
        max_feed_bytes: 128,
        max_asset_bytes: 1024,
        ..VerifyOptions::default()
    };
    let huge_feed = vec![b' '; 129];
    assert_eq!(
        verify_feed_bytes(
            &huge_feed,
            &key.verifying_key(),
            "0.7.0",
            "windows-x64",
            &opts
        )
        .unwrap_err(),
        UpdateError::FeedTooLarge
    );

    // Asset exceeding max_asset_bytes or zero size rejected.
    let mut m = sample_manifest("0.8.0", "windows-x64", b"x", Some(100));
    m.assets.get_mut("windows-x64").unwrap().size = 2048;
    let env = sign_manifest(&m, &key).unwrap();
    let opts_big_feed = VerifyOptions {
        max_asset_bytes: 1024,
        ..VerifyOptions::default()
    };
    assert_eq!(
        verify_feed_bytes(
            &serde_json::to_vec(&env).unwrap(),
            &key.verifying_key(),
            "0.7.0",
            "windows-x64",
            &opts_big_feed
        )
        .unwrap_err(),
        UpdateError::InvalidAssetSize(2048)
    );
}

// ---------------------------------------------------------------------------
// 2. URL security, host allowlist, private IP, and streaming download tests
// ---------------------------------------------------------------------------

#[test]
fn url_validation_enforces_https_public_ips_and_host_allowlist() {
    let allowed: Vec<String> = DEFAULT_ALLOWED_DOWNLOAD_HOSTS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();

    // Non-HTTPS rejected.
    for bad in [
        "http://github.com/Hamza-Labs-Core/Nosos/releases/latest/download/release.json",
        "file:///C:/release.json",
        "ftp://github.com/release.json",
        "https://user:pass@github.com/release.json",
        "not a url",
    ] {
        assert!(
            matches!(
                validate_feed_url(bad, false),
                Err(UpdateError::InvalidUrl(_))
            ),
            "expected InvalidUrl for {bad}"
        );
        assert!(
            matches!(
                validate_download_url(bad, &allowed, false),
                Err(UpdateError::InvalidUrl(_))
            ),
            "expected InvalidUrl for {bad}"
        );
    }

    // Private/local addresses rejected without test override.
    for priv_url in [
        "https://127.0.0.1/release.json",
        "https://10.0.0.1/release.json",
        "https://192.168.1.5/release.json",
        "https://169.254.169.254/latest/meta-data",
        "https://[::1]/release.json",
        "https://[fe80::1]/release.json",
        "https://localhost/release.json",
    ] {
        assert!(
            matches!(
                validate_feed_url(priv_url, false),
                Err(UpdateError::PrivateAddress(_))
            ),
            "expected PrivateAddress for {priv_url}"
        );
    }

    // Disallowed download host rejected.
    assert!(matches!(
        validate_download_url("https://evil.example/NososSetup.exe", &allowed, false),
        Err(UpdateError::DisallowedHost(_))
    ));

    // Allowed GitHub download hosts accepted.
    for ok in [
        "https://github.com/Hamza-Labs-Core/Nosos/releases/download/v0.8.0/NososSetup-0.8.0-windows-x64.exe",
        "https://objects.githubusercontent.com/some/path",
        "https://release-assets.githubusercontent.com/some/path",
    ] {
        validate_download_url(ok, &allowed, false).unwrap();
    }
}

fn spawn_one_shot_server(responses: Vec<Vec<u8>>) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        for resp in responses {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = [0u8; 2048];
            let _ = sock.read(&mut req);
            let _ = sock.write_all(&resp);
            let _ = sock.flush();
        }
    });
    (format!("http://{addr}"), handle)
}

fn http_ok(body: &[u8], etag: Option<&str>) -> Vec<u8> {
    let mut head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(tag) = etag {
        head.push_str(&format!("ETag: {tag}\r\n"));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

#[test]
fn end_to_end_check_and_stage_verifies_sha256_and_logs_to_file() {
    let key = test_key(55);
    let payload = b"MZ-verified-setup-payload-bytes-0123456789";
    let manifest = sample_manifest("0.8.0", "windows-x64", payload, Some(1_760_000_000));
    let feed_bytes = signed_feed_bytes(&manifest, &key);

    let (base, server) = spawn_one_shot_server(vec![
        http_ok(&feed_bytes, None),
        http_ok(payload, Some("\"v080\"")),
    ]);

    let temp = tempfile::tempdir().unwrap();
    let mut cfg = UpdateConfig::with_dirs(
        "Nosos",
        "نصوص",
        "0.7.0",
        format!("{base}/release.json"),
        key.verifying_key().to_bytes(),
        temp.path().join("install"),
        temp.path().join("staging"),
    );
    cfg.target = "windows-x64".to_owned();
    cfg.download_base_url = Some(format!("{base}/releases/download"));
    cfg.set_allow_insecure_loopback_for_tests(true);

    let updater = Updater::new(cfg.clone());
    let staged = updater
        .check_and_stage(&AtomicBool::new(true))
        .unwrap()
        .expect("update staged");
    server.join().unwrap();

    assert_eq!(staged.version, "0.8.0");
    assert_eq!(fs::read(&staged.path).unwrap(), payload);

    // Diagnostic log file was written.
    let log_text = fs::read_to_string(cfg.log_file.as_ref().unwrap()).unwrap();
    assert!(log_text.contains("fetch_feed_ok"), "{log_text}");
    assert!(log_text.contains("download_verified"), "{log_text}");
}

#[test]
fn sha256_mismatch_and_oversized_download_clean_up_partial_file() {
    let expected_payload = b"expected installer contents";
    let bad_payload = b"tampered installer contents";
    let asset = ReleaseAsset {
        size: expected_payload.len() as u64,
        sha256: sha256_hex(expected_payload),
        url: None,
        filename: None,
    };

    // 1. Wrong bytes of same length -> ChecksumMismatch and partial file deleted.
    let (base, server) = spawn_one_shot_server(vec![http_ok(bad_payload, Some("\"bad\""))]);
    let temp = tempfile::tempdir().unwrap();
    let staging = temp.path().join("staging");
    let err = download_verified_asset(&DownloadRequest {
        app_name: "Nosos",
        version: "0.8.0",
        target: "windows-x64",
        url: &format!("{base}/setup.exe"),
        asset: &asset,
        staging_dir: &staging,
        allowed_hosts: &[],
        asked: &AtomicBool::new(true),
        cancelled: None,
        idle_timeout: Duration::from_secs(5),
        user_agent: "Nosos/0.7.0",
        allow_insecure_loopback: true,
        log_file: None,
    })
    .unwrap_err();
    server.join().unwrap();
    assert_eq!(err.error, UpdateError::ChecksumMismatch);
    assert!(!staging.join("NososSetup-partial.exe").exists());
    // Accounting record stays (with resume tag cleared) so background bandwidth
    // limits cannot be bypassed by repeated checksum failures.
    let kept: serde_json::Value =
        serde_json::from_slice(&fs::read(staging.join("Nosos-partial.json")).unwrap()).unwrap();
    assert!(kept["tag"].is_null());

    // 2. Oversized server response -> ChecksumMismatch and partial file deleted.
    let oversized = vec![b'X'; expected_payload.len() + 1024];
    let (base2, server2) = spawn_one_shot_server(vec![http_ok(&oversized, Some("\"big\""))]);
    let err2 = download_verified_asset(&DownloadRequest {
        app_name: "Nosos",
        version: "0.8.0",
        target: "windows-x64",
        url: &format!("{base2}/setup.exe"),
        asset: &asset,
        staging_dir: &staging,
        allowed_hosts: &[],
        asked: &AtomicBool::new(true),
        cancelled: None,
        idle_timeout: Duration::from_secs(5),
        user_agent: "Nosos/0.7.0",
        allow_insecure_loopback: true,
        log_file: None,
    })
    .unwrap_err();
    server2.join().unwrap();
    assert_eq!(err2.error, UpdateError::ChecksumMismatch);
    assert!(!staging.join("NososSetup-partial.exe").exists());
}

#[test]
fn redirect_to_disallowed_host_is_blocked() {
    let redirect = b"HTTP/1.1 302 Found\r\nLocation: https://evil.example/payload.exe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
    let (base, server) = spawn_one_shot_server(vec![redirect]);
    let allowed = vec!["github.com".to_owned()];
    let temp = tempfile::tempdir().unwrap();
    let asset = ReleaseAsset {
        size: 10,
        sha256: sha256_hex(&[0u8; 10]),
        url: None,
        filename: None,
    };
    let err = download_verified_asset(&DownloadRequest {
        app_name: "Nosos",
        version: "0.8.0",
        target: "windows-x64",
        url: &format!("{base}/setup.exe"),
        asset: &asset,
        staging_dir: &temp.path().join("staging"),
        allowed_hosts: &allowed,
        asked: &AtomicBool::new(true),
        cancelled: None,
        idle_timeout: Duration::from_secs(5),
        user_agent: "Nosos/0.7.0",
        allow_insecure_loopback: true,
        log_file: None,
    })
    .unwrap_err();
    server.join().unwrap();
    assert!(
        matches!(err.error, UpdateError::DisallowedHost(ref h) if h == "evil.example"),
        "got {err:?}"
    );
}

fn write_private(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[test]
fn metered_background_download_pauses_at_cap_and_manual_click_resumes() {
    let payload: Vec<u8> = (0..1024u32).map(|i| (i & 0xff) as u8).collect();
    let asset = ReleaseAsset {
        size: payload.len() as u64,
        sha256: sha256_hex(&payload),
        url: None,
        filename: None,
    };
    let temp = tempfile::tempdir().unwrap();
    let staging = temp.path().join("staging");
    fs::create_dir_all(&staging).unwrap();

    // Pre-seed a partial record whose background usage already hit 3x asset size.
    let seeded = serde_json::json!({
        "version": "0.8.0",
        "sha256": asset.sha256,
        "tag": "\"t1\"",
        "used": asset.size * BACKGROUND_SHARE,
    });
    write_private(
        &staging.join("Nosos-partial.json"),
        &serde_json::to_vec(&seeded).unwrap(),
    );
    write_private(&staging.join("NososSetup-partial.exe"), &payload[..512]);

    // Unasked background call pauses without even making an HTTP request.
    let err = download_verified_asset(&DownloadRequest {
        app_name: "Nosos",
        version: "0.8.0",
        target: "windows-x64",
        url: "http://127.0.0.1:1/never-called",
        asset: &asset,
        staging_dir: &staging,
        allowed_hosts: &[],
        asked: &AtomicBool::new(false),
        cancelled: None,
        idle_timeout: Duration::from_secs(5),
        user_agent: "Nosos/0.7.0",
        allow_insecure_loopback: true,
        log_file: None,
    })
    .unwrap_err();
    assert_eq!(err.cause, TransferCause::Paused);
    assert_eq!(err.error, UpdateError::BackgroundPaused);

    // Manual user request (`asked = true`) resumes via 206 Partial Content and finishes.
    let mut resp = b"HTTP/1.1 206 Partial Content\r\nContent-Length: 512\r\nContent-Range: bytes 512-1023/1024\r\nETag: \"t1\"\r\nConnection: close\r\n\r\n".to_vec();
    resp.extend_from_slice(&payload[512..]);
    let (base, server) = spawn_one_shot_server(vec![resp]);
    let path = download_verified_asset(&DownloadRequest {
        app_name: "Nosos",
        version: "0.8.0",
        target: "windows-x64",
        url: &format!("{base}/setup.exe"),
        asset: &asset,
        staging_dir: &staging,
        allowed_hosts: &[],
        asked: &AtomicBool::new(true),
        cancelled: None,
        idle_timeout: Duration::from_secs(5),
        user_agent: "Nosos/0.7.0",
        allow_insecure_loopback: true,
        log_file: None,
    })
    .unwrap();
    server.join().unwrap();
    assert_eq!(fs::read(&path).unwrap(), payload);
}

#[test]
fn cleanup_stale_downloads_keeps_unsigned_artifacts_and_unproven_partials() {
    let temp = tempfile::tempdir().unwrap();
    let staging = temp.path();
    let old_record = serde_json::json!({
        "version": "0.7.0",
        "sha256": "0".repeat(64),
        "tag": null,
        "used": 0,
    });
    write_private(
        &staging.join("Nosos-partial.json"),
        &serde_json::to_vec(&old_record).unwrap(),
    );
    write_private(&staging.join("NososSetup-partial.exe"), b"old");
    write_private(&staging.join("NososSetup-0.6.0-windows-x64.exe"), b"stale");

    cleanup_stale_downloads(staging, "Nosos", "windows-x64", "0.7.0");
    assert!(staging.join("NososSetup-partial.exe").exists());
    assert!(staging.join("Nosos-partial.json").exists());
    assert!(staging.join("NososSetup-0.6.0-windows-x64.exe").exists());
}

// ---------------------------------------------------------------------------
// 3. Bilingual Arabic + English status and error formatting tests
// ---------------------------------------------------------------------------

#[test]
fn bilingual_status_formatting_covers_all_states_in_arabic_and_english() {
    let cases = [
        (StatusState::Idle, "", ""),
        (
            StatusState::Checking,
            "Checking for updates…",
            "جارٍ التحقق من وجود تحديثات…",
        ),
        (
            StatusState::Downloading,
            "Downloading and verifying setup…",
            "جارٍ تنزيل المثبّت والتحقق منه…",
        ),
        (
            StatusState::Latest,
            "You have the latest version.",
            "لديك أحدث إصدار.",
        ),
        (
            StatusState::Available("0.8.0".into()),
            "Nosos 0.8.0 is available.",
            "الإصدار 0.8.0 من «نصوص» متاح الآن.",
        ),
        (
            StatusState::Paused,
            "An update is ready to download. Choose Check for updates to get it.",
            "يوجد تحديث جاهز للتنزيل. اختر «التحقق من وجود تحديثات» للحصول عليه.",
        ),
        (
            StatusState::Blocked,
            "Finish saving before updating.",
            "أكمل الحفظ قبل التحديث.",
        ),
        (
            StatusState::Waiting(0),
            "No background tasks remaining.",
            "لا توجد مهام في الخلفية.",
        ),
        (
            StatusState::Waiting(1),
            "Waiting for 1 background task.",
            "بانتظار اكتمال مهمة واحدة في الخلفية.",
        ),
        (
            StatusState::Waiting(2),
            "Waiting for 2 background tasks.",
            "بانتظار اكتمال مهمتين في الخلفية.",
        ),
        (
            StatusState::Waiting(3),
            "Waiting for 3 background tasks.",
            "بانتظار اكتمال 3 مهام في الخلفية.",
        ),
        (
            StatusState::Waiting(11),
            "Waiting for 11 background tasks.",
            "بانتظار اكتمال 11 مهمة في الخلفية.",
        ),
        (
            StatusState::Waiting(100),
            "Waiting for 100 background tasks.",
            "بانتظار اكتمال 100 مهمة في الخلفية.",
        ),
        (
            StatusState::Closing,
            "Closing Nosos to finish the update…",
            "جارٍ إغلاق «نصوص» لإتمام التحديث…",
        ),
        (
            StatusState::RelaunchFailed,
            "Setup failed. Check for updates to retry.",
            "فشل التثبيت. تحقق من وجود تحديثات لإعادة المحاولة.",
        ),
        (
            StatusState::Failed("Network error".into()),
            "Update failed. Network error",
            "فشل التحديث. Network error",
        ),
    ];

    for (state, expected_en, expected_ar) in cases {
        assert_eq!(
            format_status(&state, Lang::En, "Nosos", "نصوص"),
            expected_en
        );
        assert_eq!(
            format_status(&state, Lang::Ar, "Nosos", "نصوص"),
            expected_ar
        );
        assert_eq!(format_status_en(&state, "Nosos"), expected_en);
        assert_eq!(format_status_ar(&state, "نصوص"), expected_ar);
    }

    // Dynamic values / placeholders must appear in both English and Arabic outputs.
    for (state, value) in [
        (StatusState::Available("1.2.3".into()), "1.2.3"),
        (StatusState::Waiting(3), "3"),
        (StatusState::Waiting(11), "11"),
        (StatusState::Waiting(100), "100"),
        (StatusState::Failed("E_TIMEOUT".into()), "E_TIMEOUT"),
    ] {
        let en = format_status(&state, Lang::En, "Nosos", "نصوص");
        let ar = format_status(&state, Lang::Ar, "Nosos", "نصوص");
        assert!(en.contains(value), "EN missing {value}: {en}");
        assert!(ar.contains(value), "AR missing {value}: {ar}");
    }
    let http_err = UpdateError::HttpStatus(503);
    assert!(http_err.message(Lang::En).contains("503"));
    assert!(http_err.message(Lang::Ar).contains("503"));

    // Verify all UpdateError variants have distinct non-empty English and Arabic messages.
    let errors = [
        UpdateError::InvalidUrl("x".into()),
        UpdateError::PrivateAddress("127.0.0.1".into()),
        UpdateError::DisallowedHost("evil.test".into()),
        UpdateError::TooManyRedirects,
        UpdateError::Network("timeout".into()),
        UpdateError::HttpStatus(503),
        UpdateError::FeedTooLarge,
        UpdateError::MalformedFeed("eof".into()),
        UpdateError::MalformedSignature,
        UpdateError::InvalidSignature,
        UpdateError::InvalidVersion("bad".into()),
        UpdateError::NoBuildForPlatform("x".into()),
        UpdateError::InvalidAssetSize(0),
        UpdateError::MissingPublishedTime,
        UpdateError::OutdatedRelease,
        UpdateError::ChecksumMismatch,
        UpdateError::BackgroundPaused,
        UpdateError::AuthenticodeFailed("sig".into()),
        UpdateError::UnsafeArchive("..".into()),
        UpdateError::UnsafePath("link".into()),
        UpdateError::MissingDownloadUrl,
        UpdateError::LaunchFailed("err".into()),
        UpdateError::Io("disk".into()),
    ];
    for err in errors {
        let en = err.message(Lang::En);
        let ar = err.message(Lang::Ar);
        assert!(!en.is_empty(), "{err:?} missing English");
        assert!(!ar.is_empty(), "{err:?} missing Arabic");
        assert_ne!(en, ar, "{err:?} Arabic should differ from English");
    }
}

// ---------------------------------------------------------------------------
// 4. Scheduler tests
// ---------------------------------------------------------------------------

#[test]
fn scheduler_enforces_floor_backoff_and_wake_reset() {
    let ready = Gate {
        installed: true,
        ..Gate::default()
    };
    let mut r = Recheck::new();
    let t0 = Duration::from_secs(10_000);
    assert_eq!(r.allow_background(t0, ready), Ok(()));
    assert_eq!(
        r.allow_background(t0 + RECHECK_FLOOR - Duration::from_secs(1), ready),
        Err(Skip::TooSoon)
    );
    assert_eq!(r.allow_background(t0 + RECHECK_FLOOR, ready), Ok(()));

    // Offline exponential backoff: 1, 2, 4, 8, 16, 30 min.
    let mut now = t0 + RECHECK_FLOOR;
    for mins in [1u64, 2, 4, 8, 16, 30] {
        r.plan(now, TransferCause::Offline, 0);
        assert_eq!(r.next_check(), Some(now + Duration::from_secs(mins * 60)));
        now += Duration::from_secs(mins * 60);
    }

    // Waking after sleep resets pending offline retry to run immediately.
    r.due(now, now);
    let slept = now + Duration::from_secs(15 * 60);
    let awake_after = now + Duration::from_secs(60);
    assert!(r.due(slept, awake_after));
    assert_eq!(r.consecutive_failures(), 0);
}

// ---------------------------------------------------------------------------
// 5. Handoff argument & tar safety tests
// ---------------------------------------------------------------------------

#[test]
fn windows_setup_handoff_args_match_maktab_setup_cli() {
    assert_eq!(build_windows_setup_args(false, Lang::Ar), vec!["--lang=ar"]);
    assert_eq!(build_windows_setup_args(false, Lang::En), vec!["--lang=en"]);
    assert_eq!(
        build_windows_setup_args(true, Lang::Ar),
        vec!["--quiet", "--lang=ar"]
    );
    assert_eq!(
        build_windows_setup_args(true, Lang::En),
        vec!["--quiet", "--lang=en"]
    );
    let in_app =
        WindowsHandoffOptions::for_in_app_update(Lang::Ar, AuthenticodePolicy::RequireValid);
    assert_eq!(
        build_windows_setup_args_for_options(in_app),
        vec![
            "--quiet".to_owned(),
            "--lang=ar".to_owned(),
            "--wait-pid".to_owned(),
            std::process::id().to_string(),
            "--relaunch".to_owned(),
        ]
    );
}

#[test]
fn download_stops_cooperatively_when_cancelled() {
    use std::io::{Read, Write};
    use std::sync::{Arc, atomic::Ordering, mpsc};
    use std::thread;

    let payload: Vec<u8> = (0..131_072u32).map(|i| ((i * 31) & 0xff) as u8).collect();
    let asset = ReleaseAsset {
        size: payload.len() as u64,
        sha256: sha256_hex(&payload),
        url: None,
        filename: None,
    };
    let temp = tempfile::tempdir().unwrap();
    let staging = temp.path().join("staging");

    // 1. Pre-cancelled request for a different version must NOT touch or delete
    //    existing resumable progress in `staging`.
    fs::create_dir_all(&staging).unwrap();
    let sentinel_partial = staging.join("NososSetup-partial.exe");
    let sentinel_meta = staging.join("Nosos-partial.json");
    write_private(&sentinel_partial, b"keep-me");
    write_private(&sentinel_meta, br#"{"version":"0.8.9","sha256":"00"}"#);
    let cancel = AtomicBool::new(true);
    let err = download_verified_asset(&DownloadRequest {
        app_name: "Nosos",
        version: "0.9.0",
        target: "windows-x64",
        url: "http://127.0.0.1:1/never-called",
        asset: &asset,
        staging_dir: &staging,
        allowed_hosts: &[],
        asked: &AtomicBool::new(true),
        cancelled: Some(&cancel),
        idle_timeout: Duration::from_secs(5),
        user_agent: "Nosos/0.8.0",
        allow_insecure_loopback: true,
        log_file: None,
    })
    .unwrap_err();
    assert_eq!(err.cause, TransferCause::Stalled);
    assert_eq!(err.error, UpdateError::Cancelled);
    assert_eq!(fs::read(&sentinel_partial).unwrap(), b"keep-me");
    assert_eq!(
        fs::read(&sentinel_meta).unwrap(),
        br#"{"version":"0.8.9","sha256":"00"}"#
    );
    assert!(!err.error.message(Lang::En).is_empty());
    assert!(!err.error.message(Lang::Ar).is_empty());

    // 2. Mid-stream cancellation in background mode preserves partial bytes,
    //    ETag validator, and bandwidth accounting, then resumes cleanly via 206.
    fs::remove_file(&sentinel_partial).unwrap();
    fs::remove_file(&sentinel_meta).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let cancel_arc = Arc::new(AtomicBool::new(false));
    let cancel_srv = Arc::clone(&cancel_arc);
    let payload_srv = payload.clone();
    let partial_srv = sentinel_partial.clone();
    let (range_tx, range_rx) = mpsc::channel::<String>();

    let server = thread::spawn(move || {
        // Request 1: send headers + first 65_536 bytes, wait until the client
        // has actually written those bytes to the partial file, then trigger
        // cancellation and send a small chunk so reader.read() returns and
        // receive_stream observes cancel deterministically.
        let (mut s1, _) = listener.accept().unwrap();
        let mut req_buf = [0u8; 2048];
        let _ = s1.read(&mut req_buf);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"mid-cancel-v1\"\r\nConnection: close\r\n\r\n",
            payload_srv.len()
        );
        let _ = s1.write_all(head.as_bytes());
        let _ = s1.write_all(&payload_srv[..65_536]);
        let _ = s1.flush();
        let wait_start = std::time::Instant::now();
        while fs::metadata(&partial_srv).map(|m| m.len()).unwrap_or(0) < 65_536
            && wait_start.elapsed() < Duration::from_secs(3)
        {
            thread::sleep(Duration::from_millis(5));
        }
        cancel_srv.store(true, Ordering::Release);
        let _ = s1.write_all(&payload_srv[65_536..65_536 + 1024]);
        let _ = s1.flush();
        drop(s1);

        // Request 2: serve HTTP 206 from the exact Range offset requested.
        let (mut s2, _) = listener.accept().unwrap();
        let n = s2.read(&mut req_buf).unwrap_or(0);
        let req_text = String::from_utf8_lossy(&req_buf[..n]).into_owned();
        let start = req_text
            .lines()
            .find_map(|line| {
                let lower = line.to_ascii_lowercase();
                lower
                    .strip_prefix("range: bytes=")
                    .and_then(|rest| rest.trim().strip_suffix('-'))
                    .and_then(|num| num.parse::<usize>().ok())
            })
            .unwrap_or(0);
        let _ = range_tx.send(format!("{start}"));
        let tail = &payload_srv[start..];
        let head2 = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"mid-cancel-v1\"\r\nConnection: close\r\n\r\n",
            tail.len(),
            start,
            payload_srv.len() - 1,
            payload_srv.len()
        );
        let _ = s2.write_all(head2.as_bytes());
        let _ = s2.write_all(tail);
        let _ = s2.flush();
    });

    let err_mid = download_verified_asset(&DownloadRequest {
        app_name: "Nosos",
        version: "0.9.0",
        target: "windows-x64",
        url: &format!("{base}/setup.exe"),
        asset: &asset,
        staging_dir: &staging,
        allowed_hosts: &[],
        asked: &AtomicBool::new(false),
        cancelled: Some(&cancel_arc),
        idle_timeout: Duration::from_secs(5),
        user_agent: "Nosos/0.8.0",
        allow_insecure_loopback: true,
        log_file: None,
    })
    .unwrap_err();
    assert_eq!(err_mid.cause, TransferCause::Stalled);
    assert_eq!(err_mid.error, UpdateError::Cancelled);

    let saved_len = fs::metadata(&sentinel_partial).unwrap().len();
    assert!(
        saved_len >= 65_536 && saved_len < payload.len() as u64,
        "expected partial bytes kept on cancel, got {saved_len}"
    );
    let meta: serde_json::Value =
        serde_json::from_slice(&fs::read(&sentinel_meta).unwrap()).unwrap();
    assert_eq!(meta["tag"].as_str(), Some("\"mid-cancel-v1\""));
    assert!(
        meta["used"].as_u64().unwrap_or(0) >= saved_len,
        "expected background bandwidth accounting retained, got {meta}"
    );

    // Clear cancellation and resume via HTTP 206 to verified completion.
    cancel_arc.store(false, Ordering::Release);
    let finished = download_verified_asset(&DownloadRequest {
        app_name: "Nosos",
        version: "0.9.0",
        target: "windows-x64",
        url: &format!("{base}/setup.exe"),
        asset: &asset,
        staging_dir: &staging,
        allowed_hosts: &[],
        asked: &AtomicBool::new(true),
        cancelled: Some(&cancel_arc),
        idle_timeout: Duration::from_secs(5),
        user_agent: "Nosos/0.8.0",
        allow_insecure_loopback: true,
        log_file: None,
    })
    .unwrap();
    server.join().unwrap();
    let resumed_from: u64 = range_rx.recv().unwrap().parse().unwrap();
    assert_eq!(resumed_from, saved_len);
    assert_eq!(fs::read(&finished).unwrap(), payload);
}

#[test]
fn authenticode_policy_handles_unsigned_file() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("UnsignedSetup.exe");
    // Use a real unsigned PE executable on Windows so WinVerifyTrust returns
    // TRUST_E_NOSIGNATURE rather than TRUST_E_SUBJECT_FORM_UNKNOWN.
    #[cfg(windows)]
    fs::copy(std::env::current_exe().unwrap(), &file).unwrap();
    #[cfg(not(windows))]
    fs::write(&file, b"unsigned executable bytes").unwrap();

    verify_authenticode(&file, AuthenticodePolicy::Skip).unwrap();
    verify_authenticode(&file, AuthenticodePolicy::VerifyIfSigned).unwrap();
    assert!(matches!(
        verify_authenticode(&file, AuthenticodePolicy::RequireValid),
        Err(UpdateError::AuthenticodeFailed(_))
    ));

    // On Windows, a malformed non-PE file is rejected even under VerifyIfSigned.
    #[cfg(windows)]
    {
        let garbage = temp.path().join("Garbage.exe");
        fs::write(&garbage, b"not a PE binary").unwrap();
        assert!(matches!(
            verify_authenticode(&garbage, AuthenticodePolicy::VerifyIfSigned),
            Err(UpdateError::AuthenticodeFailed(_))
        ));
    }
}

#[test]
fn tar_extraction_rejects_traversal_absolute_and_escaping_links() {
    // 1. Path traversal `..`
    let temp = tempfile::tempdir().unwrap();
    let traversal = build_tar_gz(&[("../escape.txt", tar::EntryType::Regular, b"pwn", None)]);
    let archive = temp.path().join("traversal.tar.gz");
    fs::write(&archive, traversal).unwrap();
    let dest = temp.path().join("out1");
    assert!(matches!(
        extract_tar_gz_safely(&archive, &dest, DEFAULT_MAX_UNPACKED_BYTES, None),
        Err(UpdateError::UnsafeArchive(_))
    ));
    assert!(!temp.path().join("escape.txt").exists());

    // 2. Absolute path
    let abs = build_tar_gz(&[("/etc/evil", tar::EntryType::Regular, b"pwn", None)]);
    let archive2 = temp.path().join("abs.tar.gz");
    fs::write(&archive2, abs).unwrap();
    assert!(matches!(
        extract_tar_gz_safely(
            &archive2,
            &temp.path().join("out2"),
            DEFAULT_MAX_UNPACKED_BYTES,
            None
        ),
        Err(UpdateError::UnsafeArchive(_))
    ));

    // 3. Symlink escaping root
    let sym = build_tar_gz(&[(
        "app/link",
        tar::EntryType::Symlink,
        b"",
        Some("../../outside"),
    )]);
    let archive3 = temp.path().join("sym.tar.gz");
    fs::write(&archive3, sym).unwrap();
    assert!(matches!(
        extract_tar_gz_safely(
            &archive3,
            &temp.path().join("out3"),
            DEFAULT_MAX_UNPACKED_BYTES,
            None
        ),
        Err(UpdateError::UnsafeArchive(_))
    ));

    // 4. Hard link rejected
    let hard = build_tar_gz(&[("app/hard", tar::EntryType::Link, b"", Some("app/bin"))]);
    let archive4 = temp.path().join("hard.tar.gz");
    fs::write(&archive4, hard).unwrap();
    assert!(matches!(
        extract_tar_gz_safely(
            &archive4,
            &temp.path().join("out4"),
            DEFAULT_MAX_UNPACKED_BYTES,
            None
        ),
        Err(UpdateError::UnsafeArchive(_))
    ));

    // 5. Decompression bomb / size limit rejected
    let big = build_tar_gz(&[("app/big.bin", tar::EntryType::Regular, &[0u8; 4096], None)]);
    let archive5 = temp.path().join("big.tar.gz");
    fs::write(&archive5, big).unwrap();
    assert!(matches!(
        extract_tar_gz_safely(&archive5, &temp.path().join("out5"), 1024, None),
        Err(UpdateError::UnsafeArchive(_))
    ));
}

#[test]
fn atomic_tar_gz_install_replaces_existing_version_cleanly() {
    let temp = tempfile::tempdir().unwrap();
    let install_dir = temp.path().join("opt").join("Nosos");
    fs::create_dir_all(&install_dir).unwrap();
    fs::write(
        install_dir.join(INSTALL_MARKER),
        b"app=Nosos\nversion=0.7.0\n",
    )
    .unwrap();
    fs::write(install_dir.join("nosos"), b"v0.7.0").unwrap();
    fs::write(install_dir.join("old-file.dat"), b"remove-me").unwrap();
    handoff::write_install_manifest(&install_dir).unwrap();

    let archive_bytes = build_tar_gz(&[
        (
            "Nosos-0.8.0-linux-x64/nosos",
            tar::EntryType::Regular,
            b"v0.8.0",
            None,
        ),
        (
            "Nosos-0.8.0-linux-x64/LICENSE",
            tar::EntryType::Regular,
            b"MPL-2.0",
            None,
        ),
    ]);
    let archive_path = temp.path().join("Nosos-partial.tar.gz");
    fs::write(&archive_path, &archive_bytes).unwrap();

    let staged = StagedUpdate {
        version: "0.8.0".to_owned(),
        target: "linux-x64".to_owned(),
        path: archive_path,
        asset: ReleaseAsset {
            size: archive_bytes.len() as u64,
            sha256: sha256_hex(&archive_bytes),
            url: None,
            filename: None,
        },
    };

    install_tar_gz_atomically(
        &staged,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();

    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.8.0");
    assert_eq!(fs::read(install_dir.join("LICENSE")).unwrap(), b"MPL-2.0");
    assert!(install_dir.join(INSTALL_MARKER).is_file());
    assert!(!install_dir.join("old-file.dat").exists());
}

#[test]
fn atomic_tar_gz_install_refuses_unmanaged_directory_and_recovers_backup() {
    let temp = tempfile::tempdir().unwrap();
    let install_dir = temp.path().join("user-data").join("Nosos");
    fs::create_dir_all(&install_dir).unwrap();
    fs::write(install_dir.join("important-document.docx"), b"keep-me").unwrap();

    let archive_bytes = build_tar_gz(&[(
        "Nosos-0.8.0-linux-x64/nosos",
        tar::EntryType::Regular,
        b"v0.8.0",
        None,
    )]);
    let archive_path = temp.path().join("Nosos-partial.tar.gz");
    fs::write(&archive_path, &archive_bytes).unwrap();
    let staged = StagedUpdate {
        version: "0.8.0".to_owned(),
        target: "linux-x64".to_owned(),
        path: archive_path,
        asset: ReleaseAsset {
            size: archive_bytes.len() as u64,
            sha256: sha256_hex(&archive_bytes),
            url: None,
            filename: None,
        },
    };

    // Unmanaged non-empty directory must be refused without touching user files.
    let err = install_tar_gz_atomically(
        &staged,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap_err();
    assert!(
        matches!(err, UpdateError::Io(_)),
        "expected Io refusal, got {err:?}"
    );
    assert_eq!(
        fs::read(install_dir.join("important-document.docx")).unwrap(),
        b"keep-me"
    );

    // Interrupted backup recovery restores `.Nosos-old-*` when install_dir is missing,
    // ignores unmarked directories, and fails safely when multiple marked backups exist.
    let recovery_parent = temp.path().join("recovery");
    fs::create_dir_all(&recovery_parent).unwrap();
    let missing_install = recovery_parent.join("app");
    let unmarked = recovery_parent.join(".Nosos-old-unmarked");
    fs::create_dir_all(&unmarked).unwrap();
    fs::write(unmarked.join("other.txt"), b"leave-alone").unwrap();
    assert!(!recover_interrupted_install(&missing_install, "Nosos").unwrap());
    assert!(!missing_install.exists());

    let backup = recovery_parent.join(".Nosos-old-abcdef123456");
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join("nosos"), b"v0.7.0").unwrap();
    fs::write(backup.join(INSTALL_MARKER), b"app=Nosos\nversion=0.7.0\n").unwrap();

    assert!(recover_interrupted_install(&missing_install, "Nosos").unwrap());
    assert_eq!(fs::read(missing_install.join("nosos")).unwrap(), b"v0.7.0");
    assert!(!backup.exists());

    // Multiple marked backups refuse ambiguously picking a random one.
    let multi_parent = temp.path().join("recovery-multi");
    fs::create_dir_all(&multi_parent).unwrap();
    for suffix in ["111111111111", "222222222222"] {
        let dir = multi_parent.join(format!(".Nosos-old-{suffix}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(INSTALL_MARKER), b"app=Nosos\nversion=0.7.0\n").unwrap();
    }
    assert!(matches!(
        recover_interrupted_install(&multi_parent.join("app"), "Nosos"),
        Err(UpdateError::Io(_))
    ));
}

#[test]
fn background_bandwidth_accounting_survives_checksum_mismatch() {
    let expected = vec![0x5Au8; 256];
    let bad = vec![0xA5u8; 256];
    let asset = ReleaseAsset {
        size: expected.len() as u64,
        sha256: sha256_hex(&expected),
        url: None,
        filename: None,
    };
    let temp = tempfile::tempdir().unwrap();
    let staging = temp.path().join("staging");
    fs::create_dir_all(&staging).unwrap();

    let make_bad_resp = || {
        let mut r = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bad.len()
        )
        .into_bytes();
        r.extend_from_slice(&bad);
        r
    };
    let (base, server) =
        spawn_one_shot_server(vec![make_bad_resp(), make_bad_resp(), make_bad_resp()]);

    for _ in 0..BACKGROUND_SHARE {
        let err = download_verified_asset(&DownloadRequest {
            app_name: "Nosos",
            version: "0.8.0",
            target: "windows-x64",
            url: &format!("{base}/setup.exe"),
            asset: &asset,
            staging_dir: &staging,
            allowed_hosts: &[],
            asked: &AtomicBool::new(false),
            cancelled: None,
            idle_timeout: Duration::from_secs(5),
            user_agent: "Nosos/0.7.0",
            allow_insecure_loopback: true,
            log_file: None,
        })
        .unwrap_err();
        assert_eq!(err.error, UpdateError::ChecksumMismatch);
    }
    server.join().unwrap();

    // Next unasked attempt must pause because cumulative usage reached 3x asset size.
    let paused = download_verified_asset(&DownloadRequest {
        app_name: "Nosos",
        version: "0.8.0",
        target: "windows-x64",
        url: "http://127.0.0.1:1/never-called",
        asset: &asset,
        staging_dir: &staging,
        allowed_hosts: &[],
        asked: &AtomicBool::new(false),
        cancelled: None,
        idle_timeout: Duration::from_secs(5),
        user_agent: "Nosos/0.7.0",
        allow_insecure_loopback: true,
        log_file: None,
    })
    .unwrap_err();
    assert_eq!(paused.cause, TransferCause::Paused);
    assert_eq!(paused.error, UpdateError::BackgroundPaused);
}

#[test]
fn workflow_sign_feed_py_output_verifies_with_rust_updater() {
    // Generated verbatim by `.github/release-feed/sign_feed.py` with seed = [7u8; 32].
    let pub_hex = "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c";
    let key = verifying_key_from_hex(pub_hex).unwrap();
    assert_eq!(key, test_key(7).verifying_key());
    let feed = br#"{"body":"{\"assets\":{\"linux-x64\":{\"filename\":\"Nosos-0.8.0-linux-x64.tar.gz\",\"sha256\":\"2f48b881ea7073f1c6f083b296a360bd4c9cf51edaacba1cd9c34d8ae3d994ec\",\"size\":3},\"macos-arm64\":{\"filename\":\"Nosos-0.8.0-macos-arm64.tar.gz\",\"sha256\":\"348a629f5ceed032c3e8706ec47d9bfafb00fb4250b018dd965435ca50cb836e\",\"size\":3},\"windows-x64\":{\"filename\":\"NososSetup-0.8.0-windows-x64.exe\",\"sha256\":\"823a3180dad3c9c3c4dea43ab2baf9f04bac9c3a7711745ff5f702551496d735\",\"size\":3}},\"published\":1750000000,\"version\":\"0.8.0\"}","signature":"42d0a90d6dba8cef1829862dc1a4120f897456177dadfcb56de3f7d944183832c90544d5b4b739b5ff4bc45c3def729245d57299a7b61f4e14fa41c697d2e909"}"#;
    let verified = verify_feed_bytes(
        feed,
        &key,
        "0.7.0",
        "windows-x64",
        &VerifyOptions::default(),
    )
    .unwrap()
    .expect("workflow-signed feed must verify");
    assert_eq!(verified.version, semver::Version::new(0, 8, 0));
    assert_eq!(
        verified.asset.filename.as_deref(),
        Some("NososSetup-0.8.0-windows-x64.exe")
    );
    assert_eq!(verified.asset.size, 3);

    // When CI runs sign_feed.py live, also verify the freshly signed output directly.
    if let (Ok(live_path), Ok(live_pub)) = (
        std::env::var("MAKTAB_LIVE_FEED_JSON"),
        std::env::var("MAKTAB_LIVE_FEED_PUB"),
    ) {
        let live_key = verifying_key_from_hex(live_pub.trim()).unwrap();
        let live_bytes = fs::read(&live_path).unwrap();
        let live_verified = verify_feed_bytes(
            &live_bytes,
            &live_key,
            "0.7.0",
            "windows-x64",
            &VerifyOptions::default(),
        )
        .unwrap()
        .expect("live sign_feed.py output must verify with Rust updater");
        assert_eq!(live_verified.version, semver::Version::new(0, 8, 0));
    }
}

// ---------------------------------------------------------------------------
// 6. Fail-closed install-dir safety scanner & path_is_inside_dir tests
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub(super) fn create_windows_junction(target: &Path, link: &Path) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let status = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .expect("invoke cmd mklink /J");
    assert!(
        status.status.success(),
        "mklink /J failed: stdout={} stderr={}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
}

#[cfg(windows)]
fn try_create_file_symlink(target: &Path, link: &Path) -> bool {
    match std::os::windows::fs::symlink_file(target, link) {
        Ok(()) => true,
        Err(e) if e.raw_os_error() == Some(1314) => false,
        Err(e) => panic!("unexpected symlink_file error: {e}"),
    }
}

#[test]
fn scan_install_dir_safety_handles_clean_user_files_limits_and_symlinks() {
    let temp = tempfile::tempdir().unwrap();

    // Nonexistent path -> Clean.
    assert_eq!(
        scan_install_dir_safety(&temp.path().join("does-not-exist")),
        InstallDirSafety::Clean
    );

    // Non-directory path -> Incomplete.
    let regular_file = temp.path().join("not-a-dir.bin");
    fs::write(&regular_file, b"bytes").unwrap();
    assert!(matches!(
        scan_install_dir_safety(&regular_file),
        InstallDirSafety::Incomplete(_)
    ));

    // Clean managed install directory (binaries, DLLs, LICENSE, assets, marker).
    let clean_dir = temp.path().join("clean");
    fs::create_dir_all(clean_dir.join("assets")).unwrap();
    fs::write(
        clean_dir.join(INSTALL_MARKER),
        b"app=Nosos\nversion=0.9.0\n",
    )
    .unwrap();
    fs::write(clean_dir.join("Nosos.exe"), b"exe").unwrap();
    fs::write(clean_dir.join("helper.dll"), b"dll").unwrap();
    fs::write(clean_dir.join("LICENSE"), b"MPL-2.0").unwrap();
    fs::write(clean_dir.join("assets").join("Nosos.ico"), b"ico").unwrap();
    handoff::write_install_manifest(&clean_dir).unwrap();
    assert_eq!(scan_install_dir_safety(&clean_dir), InstallDirSafety::Clean);

    // Unlisted files of ANY type (documents AND .zip/.json/.db) must fail closed!
    let user_dir = temp.path().join("with-user-docs");
    fs::create_dir_all(user_dir.join("nested")).unwrap();
    fs::write(user_dir.join("Nosos.exe"), b"exe").unwrap();
    handoff::write_install_manifest(&user_dir).unwrap();
    let pptx = user_dir.join("REPORT.PPTX");
    let docx = user_dir.join("nested").join("thesis.docx");
    let drawio = user_dir.join("nested").join("arch.drawio");
    let zip = user_dir.join("personal.zip");
    let json = user_dir.join("personal.json");
    let db = user_dir.join("personal.db");
    fs::write(&pptx, b"slides").unwrap();
    fs::write(&docx, b"doc").unwrap();
    fs::write(&drawio, b"xml").unwrap();
    fs::write(&zip, b"zip").unwrap();
    fs::write(&json, b"{}").unwrap();
    fs::write(&db, b"sqlite").unwrap();
    match scan_install_dir_safety(&user_dir) {
        InstallDirSafety::ContainsUserFiles(found) => {
            assert_eq!(found.len(), 6, "{found:?}");
            for p in [&pptx, &docx, &drawio, &zip, &json, &db] {
                assert!(found.contains(p), "missing {} in {found:?}", p.display());
            }
        }
        other => panic!("expected ContainsUserFiles, got {other:?}"),
    }

    // Non-UTF-8 stem with an ASCII user-document extension must still be detected on Linux,
    // while a non-UTF-8 extension itself must fail closed as Incomplete.
    #[cfg(target_os = "linux")]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let non_utf8_dir = temp.path().join("non-utf8-doc");
        fs::create_dir_all(&non_utf8_dir).unwrap();
        let bad_name = non_utf8_dir.join(OsStr::from_bytes(b"\xff\xfe-notes.docx"));
        fs::write(&bad_name, b"doc").unwrap();
        match scan_install_dir_safety(&non_utf8_dir) {
            InstallDirSafety::ContainsUserFiles(found) => assert_eq!(found, vec![bad_name]),
            other => panic!("expected ContainsUserFiles for non-UTF-8 .docx, got {other:?}"),
        }

        let non_utf8_ext_dir = temp.path().join("non-utf8-ext");
        fs::create_dir_all(&non_utf8_ext_dir).unwrap();
        let bad_ext = non_utf8_ext_dir.join(OsStr::from_bytes(b"export.\xff\xfe"));
        fs::write(&bad_ext, b"data").unwrap();
        assert!(matches!(
            scan_install_dir_safety(&non_utf8_ext_dir),
            InstallDirSafety::Incomplete(ref msg) if msg.contains("non-UTF-8 extension")
        ));
    }

    // Special file (FIFO) inside install dir must fail closed as Incomplete on Unix.
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let fifo_dir = temp.path().join("with-fifo");
        fs::create_dir_all(&fifo_dir).unwrap();
        let fifo_path = fifo_dir.join("pipe");
        let c_path = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path for `mkfifo`.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");
        assert!(matches!(
            scan_install_dir_safety(&fifo_dir),
            InstallDirSafety::Incomplete(ref msg) if msg.contains("non-regular entry")
        ));
    }

    // Depth cap exceeded (> MAX_INSTALL_SCAN_DEPTH = 16) -> Incomplete.
    let deep_root = temp.path().join("deep");
    let mut cur = deep_root.clone();
    for i in 0..=MAX_INSTALL_SCAN_DEPTH {
        cur = cur.join(format!("d{i}"));
    }
    fs::create_dir_all(&cur).unwrap();
    assert!(matches!(
        scan_install_dir_safety(&deep_root),
        InstallDirSafety::Incomplete(ref msg) if msg.contains("depth")
    ));

    // Entry cap exceeded -> Incomplete.
    let many_dir = temp.path().join("many");
    fs::create_dir_all(&many_dir).unwrap();
    for i in 0..7 {
        fs::write(many_dir.join(format!("f{i}.bin")), b"x").unwrap();
    }
    handoff::write_install_manifest(&many_dir).unwrap();
    assert_eq!(
        handoff::scan_install_dir_safety_with_limits(&many_dir, 16, 8),
        InstallDirSafety::Clean
    );
    assert!(matches!(
        handoff::scan_install_dir_safety_with_limits(&many_dir, 16, 5),
        InstallDirSafety::Incomplete(ref msg) if msg.contains("entry limit")
    ));

    // Symlink / junction inside install directory -> Incomplete (never Clean!).
    let target_dir = temp.path().join("outside-target");
    fs::create_dir_all(&target_dir).unwrap();
    let target_bin = target_dir.join("real.bin");
    fs::write(&target_bin, b"ok").unwrap();

    let sym_dir = temp.path().join("with-symlink");
    fs::create_dir_all(&sym_dir).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target_bin, sym_dir.join("resolvable.bin")).unwrap();
        assert!(matches!(
            scan_install_dir_safety(&sym_dir),
            InstallDirSafety::Incomplete(ref msg) if msg.contains("symlink found in install directory")
        ));

        // Broken symlink also fails closed.
        let broken_dir = temp.path().join("with-broken-symlink");
        fs::create_dir_all(&broken_dir).unwrap();
        std::os::unix::fs::symlink(temp.path().join("missing"), broken_dir.join("broken.bin"))
            .unwrap();
        assert!(matches!(
            scan_install_dir_safety(&broken_dir),
            InstallDirSafety::Incomplete(ref msg) if msg.contains("symlink found in install directory")
        ));

        // Symlink as root `dir` itself fails closed, including with trailing `/` and `/.`.
        let root_link = temp.path().join("root-link");
        std::os::unix::fs::symlink(&clean_dir, &root_link).unwrap();
        for variant in [
            root_link.clone(),
            PathBuf::from(format!("{}/", root_link.display())),
            PathBuf::from(format!("{}///", root_link.display())),
            PathBuf::from(format!("{}/.", root_link.display())),
            PathBuf::from(format!("{}/./.", root_link.display())),
        ] {
            assert!(
                matches!(
                    scan_install_dir_safety(&variant),
                    InstallDirSafety::Incomplete(ref msg)
                        if msg.contains("symlink found in install directory")
                ),
                "expected Incomplete for symlink root variant {}",
                variant.display()
            );
        }
    }
    #[cfg(windows)]
    {
        // Windows directory junction inside install dir always works without admin.
        create_windows_junction(&target_dir, &sym_dir.join("sub-junction"));
        assert!(matches!(
            scan_install_dir_safety(&sym_dir),
            InstallDirSafety::Incomplete(ref msg) if msg.contains("symlink found in install directory")
        ));

        // Junction as root `dir` itself fails closed, including with trailing `\` and `\.`.
        let root_junc = temp.path().join("root-junction");
        create_windows_junction(&clean_dir, &root_junc);
        for variant in [
            root_junc.clone(),
            PathBuf::from(format!("{}\\", root_junc.display())),
            PathBuf::from(format!("{}\\.", root_junc.display())),
        ] {
            assert!(
                matches!(
                    scan_install_dir_safety(&variant),
                    InstallDirSafety::Incomplete(ref msg)
                        if msg.contains("symlink found in install directory")
                ),
                "expected Incomplete for junction root variant {}",
                variant.display()
            );
        }

        // Also test a resolvable `.bin` file symlink when privileges permit.
        let file_sym_dir = temp.path().join("with-file-symlink");
        fs::create_dir_all(&file_sym_dir).unwrap();
        if try_create_file_symlink(&target_bin, &file_sym_dir.join("resolvable.bin")) {
            assert!(matches!(
                scan_install_dir_safety(&file_sym_dir),
                InstallDirSafety::Incomplete(ref msg) if msg.contains("symlink found in install directory")
            ));
        }
    }
}

#[test]
fn install_tar_gz_atomically_updates_and_preserves_user_files() {
    let temp = tempfile::tempdir().unwrap();
    let install_dir = temp.path().join("opt").join("Nosos");
    fs::create_dir_all(install_dir.join("nested")).unwrap();
    fs::write(
        install_dir.join(INSTALL_MARKER),
        b"app=Nosos\nversion=0.9.0\n",
    )
    .unwrap();
    fs::write(install_dir.join("nosos"), b"v0.9.0").unwrap();
    fs::write(install_dir.join("report.pptx"), b"user-slides").unwrap();
    fs::write(install_dir.join("nested").join("doc.docx"), b"user-doc").unwrap();

    let archive_bytes = build_tar_gz(&[(
        "Nosos-0.9.1-linux-x64/nosos",
        tar::EntryType::Regular,
        b"v0.9.1",
        None,
    )]);
    let archive_path = temp.path().join("Nosos-0.9.1.tar.gz");
    fs::write(&archive_path, &archive_bytes).unwrap();
    let staged = StagedUpdate {
        version: "0.9.1".to_owned(),
        target: "linux-x64".to_owned(),
        path: archive_path,
        asset: ReleaseAsset {
            size: archive_bytes.len() as u64,
            sha256: sha256_hex(&archive_bytes),
            url: None,
            filename: None,
        },
    };

    install_tar_gz_atomically(
        &staged,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.9.1");
    assert_eq!(
        fs::read(install_dir.join("report.pptx")).unwrap(),
        b"user-slides"
    );
    assert_eq!(
        fs::read(install_dir.join("nested").join("doc.docx")).unwrap(),
        b"user-doc"
    );
    // No leftover staging or backup folders beside `install_dir`.
    let siblings: Vec<_> = fs::read_dir(install_dir.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(siblings, vec!["Nosos"]);
}

#[test]
fn install_tar_gz_atomically_updates_and_preserves_dir_with_symlink() {
    let temp = tempfile::tempdir().unwrap();
    let install_dir = temp.path().join("opt").join("Nosos");
    fs::create_dir_all(&install_dir).unwrap();
    fs::write(
        install_dir.join(INSTALL_MARKER),
        b"app=Nosos\nversion=0.9.0\n",
    )
    .unwrap();
    fs::write(install_dir.join("nosos"), b"v0.9.0").unwrap();

    let outside = temp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let outside_bin = outside.join("shared.bin");
    fs::write(&outside_bin, b"keep-outside").unwrap();

    #[cfg(unix)]
    let link_path = {
        let p = install_dir.join("resolvable.bin");
        std::os::unix::fs::symlink(&outside_bin, &p).unwrap();
        p
    };
    #[cfg(windows)]
    let link_path = {
        let p = install_dir.join("resolvable.bin");
        if try_create_file_symlink(&outside_bin, &p) {
            p
        } else {
            let j = install_dir.join("linked-dir");
            create_windows_junction(&outside, &j);
            j
        }
    };

    let archive_bytes = build_tar_gz(&[(
        "Nosos-0.9.1-linux-x64/nosos",
        tar::EntryType::Regular,
        b"v0.9.1",
        None,
    )]);
    let archive_path = temp.path().join("Nosos-0.9.1.tar.gz");
    fs::write(&archive_path, &archive_bytes).unwrap();
    let staged = StagedUpdate {
        version: "0.9.1".to_owned(),
        target: "linux-x64".to_owned(),
        path: archive_path,
        asset: ReleaseAsset {
            size: archive_bytes.len() as u64,
            sha256: sha256_hex(&archive_bytes),
            url: None,
            filename: None,
        },
    };

    install_tar_gz_atomically(
        &staged,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.9.1");
    assert!(fs::symlink_metadata(&link_path).is_ok());
    assert_eq!(fs::read(&outside_bin).unwrap(), b"keep-outside");
    let siblings: Vec<_> = fs::read_dir(install_dir.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(siblings, vec!["Nosos"]);
}

#[test]
fn path_is_inside_dir_checks_ancestors_symlinks_and_platform_normalization() {
    let temp = tempfile::tempdir().unwrap();
    let install_dir = temp.path().join("Programs").join("Nosos");
    let outside_dir = temp.path().join("Documents");
    let outside_sub = outside_dir.join("Sub");
    let sibling_dir = temp.path().join("Programs").join("Nosos2");
    fs::create_dir_all(&install_dir).unwrap();
    fs::create_dir_all(&outside_sub).unwrap();
    fs::create_dir_all(&sibling_dir).unwrap();

    let inside_existing = install_dir.join("existing.bin");
    fs::write(&inside_existing, b"a").unwrap();
    let outside_existing = outside_dir.join("real.docx");
    fs::write(&outside_existing, b"b").unwrap();

    // Basic containment & non-containment.
    assert!(path_is_inside_dir(&install_dir, &install_dir));
    assert!(path_is_inside_dir(&inside_existing, &install_dir));
    assert!(path_is_inside_dir(
        &install_dir.join("nonexistent/deep/report.docx"),
        &install_dir
    ));
    assert!(!path_is_inside_dir(&outside_existing, &install_dir));
    assert!(!path_is_inside_dir(
        &sibling_dir.join("report.docx"),
        &install_dir
    ));

    // Parent traversal (`..`) out of `install_dir` vs back inside.
    assert!(!path_is_inside_dir(&install_dir.join(".."), &install_dir));
    assert!(!path_is_inside_dir(
        &install_dir.join("nonexistent/../../Documents/report.docx"),
        &install_dir
    ));
    assert!(path_is_inside_dir(
        &install_dir.join("nonexistent/../report.docx"),
        &install_dir
    ));

    // Symlink / junction tests in both directions and with `..`.
    #[cfg(unix)]
    {
        // Symlink inside `install_dir` pointing outside -> true (parent is inside).
        let link_out = install_dir.join("link-out.docx");
        std::os::unix::fs::symlink(&outside_existing, &link_out).unwrap();
        assert!(path_is_inside_dir(&link_out, &install_dir));

        // Symlink outside `install_dir` pointing inside -> true (target is inside).
        let link_in = outside_dir.join("link-in.bin");
        std::os::unix::fs::symlink(&inside_existing, &link_in).unwrap();
        assert!(path_is_inside_dir(&link_in, &install_dir));

        // Directory symlink outside pointing to `install_dir` -> true even for nonexistent child.
        let dir_link_in = outside_dir.join("dir-link-in");
        std::os::unix::fs::symlink(&install_dir, &dir_link_in).unwrap();
        assert!(path_is_inside_dir(
            &dir_link_in.join("new_sub/report.docx"),
            &install_dir
        ));

        // Directory symlink inside `install_dir` pointing to `outside_sub`,
        // followed by `../escaped.docx`: resolves symlink FIRST, then `..` -> outside!
        let dir_link_out = install_dir.join("dir-link-out");
        std::os::unix::fs::symlink(&outside_sub, &dir_link_out).unwrap();
        assert!(!path_is_inside_dir(
            &dir_link_out.join("../escaped.docx"),
            &install_dir
        ));

        // Directory symlink outside pointing to `install_dir/sub`, followed by
        // `../into-install.docx`: resolves symlink FIRST, then `..` -> inside `install_dir`!
        let install_sub = install_dir.join("sub");
        fs::create_dir_all(&install_sub).unwrap();
        let alias_into_sub = outside_dir.join("alias-into-sub");
        std::os::unix::fs::symlink(&install_sub, &alias_into_sub).unwrap();
        assert!(path_is_inside_dir(
            &alias_into_sub.join("../into-install.docx"),
            &install_dir
        ));

        // Chained dangling symlinks: outside/a -> outside/b -> install/new.docx (nonexistent).
        let chain_b = outside_dir.join("chain-b");
        let chain_a = outside_dir.join("chain-a");
        std::os::unix::fs::symlink(install_dir.join("new.docx"), &chain_b).unwrap();
        std::os::unix::fs::symlink(&chain_b, &chain_a).unwrap();
        assert!(path_is_inside_dir(&chain_a, &install_dir));

        // Chained directory symlinks with `..`:
        // outside/dir_a -> outside/dir_b -> install/sub, path outside/dir_a/../new.docx -> true!
        let dir_b = outside_dir.join("dir-chain-b");
        let dir_a = outside_dir.join("dir-chain-a");
        std::os::unix::fs::symlink(&install_sub, &dir_b).unwrap();
        std::os::unix::fs::symlink(&dir_b, &dir_a).unwrap();
        assert!(path_is_inside_dir(&dir_a.join("../new.docx"), &install_dir));

        // Symlink cycles must return cleanly without hanging or panicking.
        let cyc_a = outside_dir.join("cyc-a");
        let cyc_b = outside_dir.join("cyc-b");
        std::os::unix::fs::symlink(&cyc_b, &cyc_a).unwrap();
        std::os::unix::fs::symlink(&cyc_a, &cyc_b).unwrap();
        assert!(!path_is_inside_dir(&cyc_a, &install_dir));

        let in_cyc_a = install_dir.join("in-cyc-a");
        let in_cyc_b = install_dir.join("in-cyc-b");
        std::os::unix::fs::symlink(&in_cyc_b, &in_cyc_a).unwrap();
        std::os::unix::fs::symlink(&in_cyc_a, &in_cyc_b).unwrap();
        assert!(path_is_inside_dir(&in_cyc_a, &install_dir));
    }
    #[cfg(windows)]
    {
        // Windows case-insensitive + verbatim `\\?\` prefix normalization.
        let canon = fs::canonicalize(&install_dir).unwrap();
        let upper = PathBuf::from(install_dir.to_string_lossy().to_uppercase()).join("REPORT.DOCX");
        assert!(path_is_inside_dir(&upper, &canon));
        assert!(path_is_inside_dir(
            &canon.join("nested\\doc.docx"),
            &install_dir
        ));

        // Directory junction outside pointing into `install_dir`.
        let junc_in = outside_dir.join("junc-in");
        create_windows_junction(&install_dir, &junc_in);
        assert!(path_is_inside_dir(
            &junc_in.join("new_sub\\report.docx"),
            &install_dir
        ));

        // Chained directory junctions with `..`:
        // outside/junc_a -> outside/junc_b -> install/sub, path outside/junc_a/../new.docx -> true!
        let install_sub = install_dir.join("sub");
        fs::create_dir_all(&install_sub).unwrap();
        let junc_b = outside_dir.join("junc-chain-b");
        let junc_a = outside_dir.join("junc-chain-a");
        create_windows_junction(&install_sub, &junc_b);
        create_windows_junction(&junc_b, &junc_a);
        assert!(path_is_inside_dir(
            &junc_a.join("..\\new.docx"),
            &install_dir
        ));

        // Junction inside `install_dir` pointing outside -> junction itself is inside,
        // AND Win32 collapses `junc-out\..` lexically before traversing the junction so
        // `Install\junc-out\..\sibling.xlsx` resolves to `Install\sibling.xlsx` (inside!).
        let junc_out = install_dir.join("junc-out");
        create_windows_junction(&outside_sub, &junc_out);
        assert!(path_is_inside_dir(&junc_out, &install_dir));
        assert!(path_is_inside_dir(
            &junc_out.join("..\\sibling.xlsx"),
            &install_dir
        ));

        // File symlinks (including chained dangling symlinks and cycles) when privileges permit.
        let link_in = outside_dir.join("link-in.bin");
        if try_create_file_symlink(&inside_existing, &link_in) {
            assert!(path_is_inside_dir(&link_in, &install_dir));

            let chain_b = outside_dir.join("chain-b");
            let chain_a = outside_dir.join("chain-a");
            assert!(try_create_file_symlink(
                &install_dir.join("new.docx"),
                &chain_b
            ));
            assert!(try_create_file_symlink(&chain_b, &chain_a));
            assert!(path_is_inside_dir(&chain_a, &install_dir));

            let cyc_a = outside_dir.join("cyc-a");
            let cyc_b = outside_dir.join("cyc-b");
            assert!(try_create_file_symlink(&cyc_b, &cyc_a));
            assert!(try_create_file_symlink(&cyc_a, &cyc_b));
            assert!(!path_is_inside_dir(&cyc_a, &install_dir));
        }
        let link_out = install_dir.join("link-out.docx");
        if try_create_file_symlink(&outside_existing, &link_out) {
            assert!(path_is_inside_dir(&link_out, &install_dir));
        }
    }
}

#[test]
fn image_exports_are_detected_and_trigger_rollback() {
    let temp = tempfile::tempdir().unwrap();
    let img_dir = temp.path().join("images");
    fs::create_dir_all(&img_dir).unwrap();
    let files = [
        img_dir.join("diagram.png"),
        img_dir.join("scan.JPG"),
        img_dir.join("photo.jpeg"),
        img_dir.join("page.webp"),
    ];
    for p in &files {
        fs::write(p, b"image-bytes").unwrap();
    }
    match scan_install_dir_safety(&img_dir) {
        InstallDirSafety::ContainsUserFiles(found) => {
            assert_eq!(found.len(), 4, "{found:?}");
            for p in &files {
                assert!(found.contains(p), "missing {} in {found:?}", p.display());
            }
        }
        other => panic!("expected ContainsUserFiles for image exports, got {other:?}"),
    }

    // End-to-end preservation during `install_tar_gz_atomically`.
    let install_dir = temp.path().join("opt").join("Rosoom");
    fs::create_dir_all(&install_dir).unwrap();
    fs::write(
        install_dir.join(INSTALL_MARKER),
        b"app=Rosoom\nversion=0.9.0\n",
    )
    .unwrap();
    fs::write(install_dir.join("rosoom"), b"v0.9.0").unwrap();
    let exported = install_dir.join("architecture.png");
    fs::write(&exported, b"png-export").unwrap();

    let archive_bytes = build_tar_gz(&[(
        "Rosoom-0.9.1-linux-x64/rosoom",
        tar::EntryType::Regular,
        b"v0.9.1",
        None,
    )]);
    let archive_path = temp.path().join("Rosoom-0.9.1.tar.gz");
    fs::write(&archive_path, &archive_bytes).unwrap();
    let staged = StagedUpdate {
        version: "0.9.1".to_owned(),
        target: "linux-x64".to_owned(),
        path: archive_path,
        asset: ReleaseAsset {
            size: archive_bytes.len() as u64,
            sha256: sha256_hex(&archive_bytes),
            url: None,
            filename: None,
        },
    };
    install_tar_gz_atomically(
        &staged,
        "Rosoom",
        &install_dir,
        Some(Path::new("rosoom")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(install_dir.join("rosoom")).unwrap(), b"v0.9.1");
    assert_eq!(fs::read(&exported).unwrap(), b"png-export");
}

#[test]
fn manifest_allows_unchanged_extra_files_and_preserves_user_edits() {
    let temp = tempfile::tempdir().unwrap();
    let install_dir = temp.path().join("opt").join("Nosos");

    let make_staged = |ver: &str, bin: &[u8], notice: &[u8]| {
        let bytes = build_tar_gz(&[
            (
                &format!("Nosos-{ver}-linux-x64/nosos"),
                tar::EntryType::Regular,
                bin,
                None,
            ),
            (
                &format!("Nosos-{ver}-linux-x64/NOTICE.txt"),
                tar::EntryType::Regular,
                notice,
                None,
            ),
            (
                &format!("Nosos-{ver}-linux-x64/README.md"),
                tar::EntryType::Regular,
                b"# Nosos\n",
                None,
            ),
        ]);
        let path = temp.path().join(format!("Nosos-{ver}.tar.gz"));
        fs::write(&path, &bytes).unwrap();
        StagedUpdate {
            version: ver.to_owned(),
            target: "linux-x64".to_owned(),
            path,
            asset: ReleaseAsset {
                size: bytes.len() as u64,
                sha256: sha256_hex(&bytes),
                url: None,
                filename: None,
            },
        }
    };

    // 1. Fresh install writes `.maktab-manifest` covering NOTICE.txt and README.md.
    let v1 = make_staged("0.9.0", b"v0.9.0", b"Third-party notices v1");
    install_tar_gz_atomically(
        &v1,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert!(install_dir.join(INSTALL_MANIFEST).is_file());
    assert_eq!(
        scan_install_dir_safety(&install_dir),
        InstallDirSafety::Clean
    );

    // 2. Updating while NOTICE.txt and README.md are untouched succeeds cleanly.
    let v2 = make_staged("0.9.1", b"v0.9.1", b"Third-party notices v2");
    install_tar_gz_atomically(
        &v2,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.9.1");
    assert_eq!(
        fs::read(install_dir.join("NOTICE.txt")).unwrap(),
        b"Third-party notices v2"
    );

    // 3. If the user edits NOTICE.txt, the hash no longer matches `.maktab-manifest` ->
    //    scan reports ContainsUserFiles and the update keeps the edited copy.
    fs::write(install_dir.join("NOTICE.txt"), b"User notes added here").unwrap();
    assert!(matches!(
        scan_install_dir_safety(&install_dir),
        InstallDirSafety::ContainsUserFiles(ref files) if files == &[install_dir.join("NOTICE.txt")]
    ));
    let v3 = make_staged("0.9.2", b"v0.9.2", b"Third-party notices v3");
    install_tar_gz_atomically(
        &v3,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.9.2");
    assert_eq!(
        fs::read(install_dir.join("NOTICE (kept).txt")).unwrap(),
        b"User notes added here"
    );

    // 4. Malformed manifest fails closed with Incomplete.
    fs::write(install_dir.join(INSTALL_MANIFEST), b"corrupt-manifest\n").unwrap();
    assert!(matches!(
        scan_install_dir_safety(&install_dir),
        InstallDirSafety::Incomplete(_)
    ));
}

#[test]
fn remove_verified_install_dir_preserves_concurrently_created_user_file() {
    let temp = tempfile::tempdir().unwrap();
    let aside = temp.path().join(".Nosos-old-abc123");
    fs::create_dir_all(aside.join("sub")).unwrap();
    fs::write(aside.join("nosos"), b"old-bin").unwrap();
    fs::write(aside.join("sub").join("data.bin"), b"old-data").unwrap();
    handoff::write_install_manifest(&aside).unwrap();

    let concurrent_doc = aside.join("sub").join("concurrent.docx");
    let concurrent_png = aside.join("export.png");
    let res = handoff::remove_verified_install_dir_with_hook(&aside, || {
        fs::write(&concurrent_doc, b"created after scan").unwrap();
        fs::write(&concurrent_png, b"png created after scan").unwrap();
    });
    assert!(res.is_err(), "expected non-empty dir error, got {res:?}");
    // Concurrently created user files MUST remain 100% intact on disk!
    assert_eq!(fs::read(&concurrent_doc).unwrap(), b"created after scan");
    assert_eq!(
        fs::read(&concurrent_png).unwrap(),
        b"png created after scan"
    );
}

#[test]
fn atomic_install_preserves_concurrent_file_in_aside_and_reports_rollback_failure() {
    let temp = tempfile::tempdir().unwrap();
    let install_dir = temp.path().join("opt").join("Nosos");
    fs::create_dir_all(&install_dir).unwrap();
    fs::write(
        install_dir.join(INSTALL_MARKER),
        b"app=Nosos\nversion=0.9.0\n",
    )
    .unwrap();
    fs::write(install_dir.join("nosos"), b"v0.9.0").unwrap();

    handoff::write_install_manifest(&install_dir).unwrap();
    let archive_bytes = build_tar_gz(&[(
        "Nosos-0.9.1-linux-x64/nosos",
        tar::EntryType::Regular,
        b"v0.9.1",
        None,
    )]);
    let archive_path = temp.path().join("Nosos-0.9.1.tar.gz");
    fs::write(&archive_path, &archive_bytes).unwrap();
    let staged = StagedUpdate {
        version: "0.9.1".to_owned(),
        target: "linux-x64".to_owned(),
        path: archive_path,
        asset: ReleaseAsset {
            size: archive_bytes.len() as u64,
            sha256: sha256_hex(&archive_bytes),
            url: None,
            filename: None,
        },
    };

    // 1. Concurrent file created inside `aside` right between scan and deletion
    //    is preserved intact while the new install succeeds.
    let log_file = temp.path().join("update.log");
    let created_path = std::cell::RefCell::new(None);
    let cb = |aside: &Path| {
        let p = aside.join("raced-export.png");
        fs::write(&p, b"concurrent-png").unwrap();
        *created_path.borrow_mut() = Some(p);
    };
    handoff::install_tar_gz_atomically_with_hooks(
        &staged,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        Some(&log_file),
        false,
        Some(&cb),
    )
    .unwrap();
    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.9.1");
    let raced = created_path.into_inner().expect("hook should run");
    assert_eq!(fs::read(&raced).unwrap(), b"concurrent-png");
    let log_text = fs::read_to_string(&log_file).unwrap();
    assert!(
        log_text.contains("old_install_cleanup_preserved"),
        "{log_text}"
    );

    // 2. Unsafe-scan rollback failure reports the recovery path (`aside`) clearly
    //    and preserves `aside` and its user file on disk.
    let install_dir2 = temp.path().join("opt2").join("Nosos");
    fs::create_dir_all(&install_dir2).unwrap();
    fs::write(
        install_dir2.join(INSTALL_MARKER),
        b"app=Nosos\nversion=0.9.0\n",
    )
    .unwrap();
    fs::write(install_dir2.join("nosos"), b"v0.9.0").unwrap();
    fs::write(install_dir2.join("contract.docx"), b"keep-me").unwrap();

    let err = handoff::install_tar_gz_atomically_with_hooks(
        &staged,
        "Nosos",
        &install_dir2,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
        true,
        None,
    )
    .unwrap_err();
    let msg = match err {
        UpdateError::Io(msg) => msg,
        other => panic!("expected swap error, got {other:?}"),
    };
    assert!(msg.contains("rollback from"), "{msg}");
    assert!(msg.contains(".Nosos-old-"), "{msg}");
    assert!(!install_dir2.exists());
    let preserved: Vec<PathBuf> = fs::read_dir(install_dir2.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".Nosos-old-"))
        })
        .collect();
    assert_eq!(preserved.len(), 1, "{preserved:?}");
    assert!(
        msg.contains(&preserved[0].display().to_string()),
        "{msg} missing {}",
        preserved[0].display()
    );
    assert_eq!(
        fs::read(preserved[0].join("contract.docx")).unwrap(),
        b"keep-me"
    );
}

#[test]
fn manifest_verifies_non_document_files_like_settings_json() {
    let temp = tempfile::tempdir().unwrap();
    let install_dir = temp.path().join("opt").join("Nosos");

    let make_staged = |ver: &str, bin: &[u8], settings: &[u8]| {
        let bytes = build_tar_gz(&[
            (
                &format!("Nosos-{ver}-linux-x64/nosos"),
                tar::EntryType::Regular,
                bin,
                None,
            ),
            (
                &format!("Nosos-{ver}-linux-x64/settings.json"),
                tar::EntryType::Regular,
                settings,
                None,
            ),
        ]);
        let path = temp.path().join(format!("Nosos-{ver}-settings.tar.gz"));
        fs::write(&path, &bytes).unwrap();
        StagedUpdate {
            version: ver.to_owned(),
            target: "linux-x64".to_owned(),
            path,
            asset: ReleaseAsset {
                size: bytes.len() as u64,
                sha256: sha256_hex(&bytes),
                url: None,
                filename: None,
            },
        }
    };

    // 1. Fresh install with shipped `settings.json` scans Clean (manifest covers
    //    `nosos`, `settings.json`, and `.maktab-install`).
    let v1 = make_staged("0.9.0", b"v0.9.0", br#"{"theme":"light"}"#);
    install_tar_gz_atomically(
        &v1,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert_eq!(
        scan_install_dir_safety(&install_dir),
        InstallDirSafety::Clean
    );

    // 2. Updating while `settings.json` is unmodified succeeds cleanly.
    let v2 = make_staged("0.9.1", b"v0.9.1", br#"{"theme":"dark"}"#);
    install_tar_gz_atomically(
        &v2,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.9.1");
    assert_eq!(
        fs::read(install_dir.join("settings.json")).unwrap(),
        br#"{"theme":"dark"}"#
    );

    // 3. If the user edits `settings.json`, the SHA-256 mismatch is caught even
    //    though `.json` is not in USER_DOCUMENT_EXTENSIONS and the update preserves the edit.
    fs::write(
        install_dir.join("settings.json"),
        br#"{"theme":"custom-user"}"#,
    )
    .unwrap();
    assert!(matches!(
        scan_install_dir_safety(&install_dir),
        InstallDirSafety::ContainsUserFiles(ref files) if files == &[install_dir.join("settings.json")]
    ));
    let v3 = make_staged("0.9.2", b"v0.9.2", br#"{"theme":"system"}"#);
    install_tar_gz_atomically(
        &v3,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.9.2");
    assert_eq!(
        fs::read(install_dir.join("settings (kept).json")).unwrap(),
        br#"{"theme":"custom-user"}"#
    );

    assert_eq!(
        fs::read(install_dir.join("settings.json")).unwrap(),
        br#"{"theme":"system"}"#
    );
    // 4. A second update also preserves both previous edits.
    fs::write(install_dir.join("settings.json"), br#"{"theme":"dark"}"#).unwrap();
    install_tar_gz_atomically(
        &v3,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.9.2");
    assert_eq!(
        fs::read(install_dir.join("settings (kept).json")).unwrap(),
        br#"{"theme":"custom-user"}"#
    );
    assert_eq!(
        fs::read(install_dir.join("settings (kept 2).json")).unwrap(),
        br#"{"theme":"dark"}"#
    );
}

#[test]
fn remove_verified_install_dir_revalidates_before_every_unlink_retry() {
    use std::cell::Cell;

    let temp = tempfile::tempdir().unwrap();
    let aside = temp.path().join(".Nosos-old-retry");
    fs::create_dir_all(&aside).unwrap();
    let settings = aside.join("settings.json");
    fs::write(aside.join("nosos"), b"bin").unwrap();
    fs::write(&settings, br#"{"v":1}"#).unwrap();
    handoff::write_install_manifest(&aside).unwrap();

    // First unlink of `settings.json` fails with a transient error; before retry
    // runs, `settings.json` is modified by the user. The retry MUST re-hash and
    // refuse to unlink it without ever calling `remove_file` a second time.
    let settings_attempts = Cell::new(0u32);
    let err = handoff::remove_verified_install_dir_for_retry_test(
        &aside,
        |path| {
            if path == settings {
                settings_attempts.set(settings_attempts.get() + 1);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "transient lock",
                ));
            }
            fs::remove_file(path)
        },
        |e| e.kind() == std::io::ErrorKind::PermissionDenied,
        |path, _attempt| {
            if path == settings {
                fs::write(&settings, br#"{"v":"user-edited-between-retries"}"#).unwrap();
            }
        },
    )
    .unwrap_err();
    assert!(err.contains("refusing to unlink modified file"), "{err}");
    assert_eq!(
        settings_attempts.get(),
        1,
        "must not attempt a second unlink after modification"
    );
    assert_eq!(
        fs::read(&settings).unwrap(),
        br#"{"v":"user-edited-between-retries"}"#
    );

    // Second case: file is replaced with a symlink/junction between retries ->
    // retry detects non-regular entry and refuses to unlink it.
    let aside2 = temp.path().join(".Nosos-old-retry-link");
    fs::create_dir_all(&aside2).unwrap();
    let target_dir = temp.path().join("retry-outside");
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("secret.bin"), b"keep").unwrap();
    let swapped = aside2.join("swapped.bin");
    fs::write(&swapped, b"orig").unwrap();
    handoff::write_install_manifest(&aside2).unwrap();

    let swapped_attempts = Cell::new(0u32);
    let err2 = handoff::remove_verified_install_dir_for_retry_test(
        &aside2,
        |path| {
            if path == swapped {
                swapped_attempts.set(swapped_attempts.get() + 1);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "transient lock",
                ));
            }
            fs::remove_file(path)
        },
        |e| e.kind() == std::io::ErrorKind::PermissionDenied,
        |path, _attempt| {
            if path == swapped {
                fs::remove_file(&swapped).unwrap();
                #[cfg(unix)]
                std::os::unix::fs::symlink(target_dir.join("secret.bin"), &swapped).unwrap();
                #[cfg(windows)]
                create_windows_junction(&target_dir, &swapped);
            }
        },
    )
    .unwrap_err();
    assert!(
        err2.contains("refusing to unlink non-regular entry"),
        "{err2}"
    );
    assert_eq!(
        swapped_attempts.get(),
        1,
        "must not attempt a second unlink after symlink/junction replacement"
    );
    assert!(fs::symlink_metadata(&swapped).is_ok());
    assert_eq!(fs::read(target_dir.join("secret.bin")).unwrap(), b"keep");
}

#[test]
fn staged_payload_exceeding_limits_fails_before_touching_install_dir() {
    let temp = tempfile::tempdir().unwrap();
    let install_dir = temp.path().join("opt").join("Nosos");
    fs::create_dir_all(&install_dir).unwrap();
    fs::write(
        install_dir.join(INSTALL_MARKER),
        b"app=Nosos\nversion=0.9.0\n",
    )
    .unwrap();
    fs::write(install_dir.join("nosos"), b"v0.9.0").unwrap();
    handoff::write_install_manifest(&install_dir).unwrap();

    // 1. Exceeding real default scan depth (> MAX_INSTALL_SCAN_DEPTH = 16).
    let mut deep_rel = String::from("Nosos-0.9.1/");
    for i in 0..=MAX_INSTALL_SCAN_DEPTH {
        deep_rel.push_str(&format!("d{i}/"));
    }
    deep_rel.push_str("deep.bin");
    let deep_bytes = build_tar_gz(&[
        (
            "Nosos-0.9.1/nosos",
            tar::EntryType::Regular,
            b"v0.9.1",
            None,
        ),
        (&deep_rel, tar::EntryType::Regular, b"x", None),
    ]);
    let deep_archive = temp.path().join("deep.tar.gz");
    fs::write(&deep_archive, &deep_bytes).unwrap();
    let staged_deep = StagedUpdate {
        version: "0.9.1".to_owned(),
        target: "linux-x64".to_owned(),
        path: deep_archive,
        asset: ReleaseAsset {
            size: deep_bytes.len() as u64,
            sha256: sha256_hex(&deep_bytes),
            url: None,
            filename: None,
        },
    };
    let err = install_tar_gz_atomically(
        &staged_deep,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap_err();
    assert!(
        matches!(err, UpdateError::UnsafeArchive(ref msg) if msg.contains("depth")),
        "expected depth limit UnsafeArchive error, got {err:?}"
    );
    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.9.0");

    // 2. Exceeding entry limit fails before touching `install_dir`.
    let many_bytes = build_tar_gz(&[
        (
            "Nosos-0.9.1/nosos",
            tar::EntryType::Regular,
            b"v0.9.1",
            None,
        ),
        ("Nosos-0.9.1/a.bin", tar::EntryType::Regular, b"a", None),
        ("Nosos-0.9.1/b.bin", tar::EntryType::Regular, b"b", None),
        ("Nosos-0.9.1/c.bin", tar::EntryType::Regular, b"c", None),
    ]);
    let many_archive = temp.path().join("many.tar.gz");
    fs::write(&many_archive, &many_bytes).unwrap();
    let staged_many = StagedUpdate {
        version: "0.9.1".to_owned(),
        target: "linux-x64".to_owned(),
        path: many_archive,
        asset: ReleaseAsset {
            size: many_bytes.len() as u64,
            sha256: sha256_hex(&many_bytes),
            url: None,
            filename: None,
        },
    };
    let err = handoff::install_tar_gz_atomically_with_limits(
        &staged_many,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        handoff::ScanLimits {
            max_depth: MAX_INSTALL_SCAN_DEPTH,
            max_entries: 4, // 4 payload files + .maktab-install + .maktab-manifest = 6 > 4
            max_manifest_bytes: 1024 * 1024,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, UpdateError::UnsafeArchive(ref msg) if msg.contains("entry limit")),
        "expected entry limit UnsafeArchive error, got {err:?}"
    );
    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.9.0");

    // 3. Exceeding manifest byte limit fails before touching `install_dir`.
    let err = handoff::install_tar_gz_atomically_with_limits(
        &staged_many,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        handoff::ScanLimits {
            max_depth: MAX_INSTALL_SCAN_DEPTH,
            max_entries: MAX_INSTALL_SCAN_ENTRIES,
            max_manifest_bytes: 64,
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, UpdateError::UnsafeArchive(ref msg) if msg.contains("maximum size")),
        "expected manifest size UnsafeArchive error, got {err:?}"
    );
    assert_eq!(fs::read(install_dir.join("nosos")).unwrap(), b"v0.9.0");
}

#[test]
fn manifest_listed_file_replaced_by_directory_and_wrapped_staging_drop_preserve_files() {
    let temp = tempfile::tempdir().unwrap();

    // 1. Manifest-listed file replaced by a directory must return Incomplete and block replacement.
    let install_dir = temp.path().join("opt").join("Nosos");
    let archive_v1 = build_tar_gz(&[
        (
            "Nosos-0.9.0-linux-x64/nosos",
            tar::EntryType::Regular,
            b"v0.9.0",
            None,
        ),
        (
            "Nosos-0.9.0-linux-x64/settings.json",
            tar::EntryType::Regular,
            b"{\"v\":1}",
            None,
        ),
    ]);
    let p1 = temp.path().join("v1.tar.gz");
    fs::write(&p1, &archive_v1).unwrap();
    let staged_v1 = StagedUpdate {
        version: "0.9.0".to_owned(),
        target: "linux-x64".to_owned(),
        path: p1,
        asset: ReleaseAsset {
            size: archive_v1.len() as u64,
            sha256: sha256_hex(&archive_v1),
            url: None,
            filename: None,
        },
    };
    install_tar_gz_atomically(
        &staged_v1,
        "Nosos",
        &install_dir,
        Some(Path::new("nosos")),
        DEFAULT_MAX_UNPACKED_BYTES,
        None,
    )
    .unwrap();
    let settings = install_dir.join("settings.json");
    fs::remove_file(&settings).unwrap();
    fs::create_dir_all(&settings).unwrap();
    fs::write(settings.join("custom.bin"), b"keep-me").unwrap();
    assert!(matches!(
        scan_install_dir_safety(&install_dir),
        InstallDirSafety::Incomplete(ref msg) if msg.contains("replaced by directory")
    ));

    // 2. Dropping a wrapped VerifiedTempDir whose payload subdir has a modified
    //    manifest-tracked settings.json must stop rather than rescanning parent!
    let mut stage = handoff::VerifiedTempDir::new_in(temp.path(), ".Nosos-new-").unwrap();
    let stage_root = stage.path().to_path_buf();
    let sub = stage_root.join("Nosos-0.9.1-linux-x64");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("nosos"), b"v0.9.1").unwrap();
    fs::write(sub.join("settings.json"), b"{\"v\":1}").unwrap();
    handoff::write_install_manifest(&sub).unwrap();
    stage.set_manifest_subdir(sub.clone());
    // User/external modification of settings.json inside wrapped subdir.
    fs::write(sub.join("settings.json"), b"{\"v\":2,\"user\":true}").unwrap();
    drop(stage);
    assert_eq!(
        fs::read(sub.join("settings.json")).unwrap(),
        b"{\"v\":2,\"user\":true}",
        "wrapped staging drop must NOT fall back to parent scan and delete modified settings.json"
    );
}

#[test]
fn presentation_slideshow_and_template_files_survive_updates() {
    for ext in [
        "ppsx", "pps", "potx", "otp", "odg", "fodg", "mxfile", "xml", "zip", "json", "db",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let install_dir = temp.path().join("opt").join("Shara2e7");
        fs::create_dir_all(&install_dir).unwrap();
        fs::write(
            install_dir.join(INSTALL_MARKER),
            b"app=Shara2e7\nversion=0.9.1\n",
        )
        .unwrap();
        fs::write(install_dir.join("shara2e7"), b"v0.9.1").unwrap();
        handoff::write_install_manifest(&install_dir).unwrap();
        let deck = install_dir.join(format!("slides.{ext}"));
        fs::write(&deck, b"keep-slides").unwrap();

        assert!(matches!(
            scan_install_dir_safety(&install_dir),
            InstallDirSafety::ContainsUserFiles(ref found) if found == &vec![deck.clone()]
        ));

        let archive_bytes = build_tar_gz(&[(
            "Shara2e7-0.9.2-linux-x64/shara2e7",
            tar::EntryType::Regular,
            b"v0.9.2",
            None,
        )]);
        let archive_path = temp.path().join(format!("update-{ext}.tar.gz"));
        fs::write(&archive_path, &archive_bytes).unwrap();
        let staged = StagedUpdate {
            version: "0.9.2".to_owned(),
            target: "linux-x64".to_owned(),
            path: archive_path,
            asset: ReleaseAsset {
                size: archive_bytes.len() as u64,
                sha256: sha256_hex(&archive_bytes),
                url: None,
                filename: None,
            },
        };
        install_tar_gz_atomically(
            &staged,
            "Shara2e7",
            &install_dir,
            Some(Path::new("shara2e7")),
            DEFAULT_MAX_UNPACKED_BYTES,
            None,
        )
        .unwrap();
        assert_eq!(fs::read(&deck).unwrap(), b"keep-slides");
        assert_eq!(fs::read(install_dir.join("shara2e7")).unwrap(), b"v0.9.2");
    }
}

#[test]
fn publisher_subject_matching_is_strict() {
    assert!(!publisher_subject_matches(
        "CN=Different, O=Example",
        "Example"
    ));
    assert!(!publisher_subject_matches("CN=Example Extra", "Example"));
    let certum_subject = "CN=Open Source Developer Mahmoud Darwish, O=Open Source Developer, L=Jersey City, S=New Jersey, C=US";
    assert!(publisher_subject_matches(
        certum_subject,
        "Open Source Developer Mahmoud Darwish"
    ));
    assert!(!publisher_subject_matches(
        "CN=Microsoft Windows, O=Microsoft Corporation, L=Redmond, S=Washington, C=US",
        "Open Source Developer Mahmoud Darwish"
    ));
    assert!(!publisher_subject_matches(certum_subject, ""));
    assert!(!publisher_subject_matches(certum_subject, "   "));
    assert!(!publisher_subject_matches(
        "CN=open source developer mahmoud darwish",
        "Open Source Developer Mahmoud Darwish"
    ));
}

/// The public certificate that signs the released setups. The publisher check
/// once compared against a subject string Windows never returns, and so
/// rejected every genuine release.
#[cfg(windows)]
#[test]
fn the_real_signing_certificate_has_the_official_publisher_name() {
    use windows_sys::Win32::Security::Cryptography::{
        CertCreateCertificateContext, CertFreeCertificateContext, X509_ASN_ENCODING,
    };
    let cert = include_bytes!("testdata/publisher.cer");
    let ctx = unsafe {
        CertCreateCertificateContext(X509_ASN_ENCODING, cert.as_ptr(), cert.len() as u32)
    };
    assert!(!ctx.is_null());
    let name = unsafe { super::install_paths::certificate_common_name(ctx) };
    unsafe { CertFreeCertificateContext(ctx) };
    assert_eq!(name, super::install_paths::OFFICIAL_SIGNING_PUBLISHER);
}

#[cfg(windows)]
#[test]
fn authenticode_publisher_check_rejects_unsigned_and_wrong_publisher() {
    let temp = tempfile::tempdir().unwrap();
    let unsigned = temp.path().join("unsigned.exe");
    fs::write(&unsigned, b"MZnot-signed").unwrap();
    assert!(matches!(
        verify_authenticode_with_publisher(
            &unsigned,
            AuthenticodePolicy::RequireValid,
            Some("Open Source Developer Mahmoud Darwish"),
        ),
        Err(UpdateError::AuthenticodeFailed(_))
    ));

    // A genuinely signed Windows binary (Microsoft-signed) must fail when
    // checked against our Certum publisher!
    let system_bin = Path::new(r"C:\Windows\System32\cmd.exe");
    if system_bin.is_file() {
        let err = verify_authenticode_with_publisher(
            system_bin,
            AuthenticodePolicy::RequireValid,
            Some("Open Source Developer Mahmoud Darwish"),
        )
        .unwrap_err();
        assert!(
            matches!(err, UpdateError::AuthenticodeFailed(ref msg) if msg.contains("unexpected signer subject") || msg.contains("WinVerifyTrust") || msg.contains("embedded Authenticode")),
            "expected publisher rejection on Microsoft-signed binary, got {err:?}"
        );
    }
}

#[test]
fn staged_update_with_verified_image_rejects_tampered_file() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("AppSetup.exe");
    fs::write(&file, b"original-installer").unwrap();
    let staged = StagedUpdate {
        version: "0.2.0".into(),
        target: CURRENT_TARGET.into(),
        path: file.clone(),
        asset: ReleaseAsset {
            size: b"original-installer".len() as u64,
            sha256: sha256_hex(b"original-installer"),
            url: None,
            filename: None,
        },
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let bytes = staged
        .with_verified_image(|p| {
            assert!(p.exists(), "verified image path must exist while pinned");
            Ok(fs::read(p)?)
        })
        .expect("verified image should pass");
    assert_eq!(bytes, b"original-installer");

    // Tamper with the file after staging: re-verification must reject it.
    fs::write(&file, b"tampered-installer").unwrap();
    assert!(matches!(
        staged.with_verified_image(|_| Ok(())),
        Err(UpdateError::ChecksumMismatch)
    ));
}

#[test]
fn review_cleanup_stale_downloads_keeps_user_files_and_symlinks() {
    let temp = tempfile::tempdir().unwrap();
    let staging = temp.path().join("updates");
    fs::create_dir_all(&staging).unwrap();

    // Unsigned artifacts with plausible release names must survive.
    fs::write(staging.join("NososSetup-0.1.6-windows-x64.exe"), b"old").unwrap();
    fs::write(staging.join("Nosos-0.1.6-linux-x64.tar.gz"), b"old").unwrap();

    // User files with overlapping prefixes (must be kept!), including unsigned
    // 6-character random names like `NososSetup-backup.exe` and unsigned
    // `NososSetup-a1b2c3.exe` (require publisher signature proof to remove!).
    fs::write(staging.join("NososSetup-a1b2c3.exe"), b"unsigned-6").unwrap();
    fs::write(staging.join("NososSetup-backup.exe"), b"user-backup").unwrap();
    fs::write(staging.join("NososSetup-notes.txt"), b"notes").unwrap();
    fs::write(staging.join("NososSetup-my-backup.exe"), b"backup").unwrap();
    fs::write(staging.join("Nosos-notes.tar.gz"), b"notes-tar").unwrap();
    fs::write(staging.join(".tmp-user-draft"), b"draft").unwrap();
    // Random-looking download nested in a subfolder must NOT be deleted (direct child only!).
    fs::create_dir_all(staging.join("subdir")).unwrap();
    fs::write(staging.join("subdir/NososSetup-a1b2c3.exe"), b"nested").unwrap();

    #[cfg(unix)]
    {
        let target = temp.path().join("external.exe");
        fs::write(&target, b"ext").unwrap();
        std::os::unix::fs::symlink(&target, staging.join("NososSetup-0.1.5-windows-x64.exe"))
            .unwrap();
    }

    cleanup_stale_downloads(&staging, "Nosos", "windows-x64", "0.2.0");

    assert!(staging.join("NososSetup-0.1.6-windows-x64.exe").exists());
    assert!(staging.join("Nosos-0.1.6-linux-x64.tar.gz").exists());
    assert_eq!(
        fs::read(staging.join("NososSetup-a1b2c3.exe")).unwrap(),
        b"unsigned-6"
    );
    assert_eq!(
        fs::read(staging.join("NososSetup-backup.exe")).unwrap(),
        b"user-backup"
    );
    assert_eq!(
        fs::read(staging.join("NososSetup-notes.txt")).unwrap(),
        b"notes"
    );
    assert_eq!(
        fs::read(staging.join("NososSetup-my-backup.exe")).unwrap(),
        b"backup"
    );
    assert_eq!(
        fs::read(staging.join("subdir/NososSetup-a1b2c3.exe")).unwrap(),
        b"nested"
    );
    assert_eq!(
        fs::read(staging.join("Nosos-notes.tar.gz")).unwrap(),
        b"notes-tar"
    );
    assert_eq!(fs::read(staging.join(".tmp-user-draft")).unwrap(), b"draft");
    #[cfg(unix)]
    assert!(fs::symlink_metadata(staging.join("NososSetup-0.1.5-windows-x64.exe")).is_ok());
}

#[test]
fn review_take_failure_keeps_invalid_or_oversized_user_file() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("Programs/Bareed/current");
    fs::create_dir_all(&dir).unwrap();
    let paths = crate::update::install_paths::AppPaths::bareed();
    let failure_file = paths.failure_path(&dir);

    // Oversized file (> 512 bytes) -> treated as not ours, NOT deleted!
    fs::write(&failure_file, vec![b'a'; 600]).unwrap();
    assert_eq!(paths.take_failure(&dir), None);
    assert!(failure_file.is_file(), "oversized file must not be deleted");

    // Control characters / binary -> NOT deleted!
    fs::write(&failure_file, b"binary\x00data").unwrap();
    assert_eq!(paths.take_failure(&dir), None);
    assert!(failure_file.is_file(), "binary file must not be deleted");

    // Valid failure notice written by setup -> read and consumed!
    paths.write_failure(&dir, "Checksum mismatch").unwrap();
    assert_eq!(
        paths.take_failure(&dir).as_deref(),
        Some("Checksum mismatch")
    );
    assert!(!failure_file.exists());
}

#[cfg(windows)]
#[test]
fn launch_windows_setup_pins_image_against_write_and_replace_and_refuses_tampered() {
    let temp = tempfile::tempdir().unwrap();
    let exe_path = temp.path().join("NososSetup-0.2.0-windows-x64.exe");
    // Copy a tiny signed-free/benign Windows system binary (`where.exe` / `cmd.exe`? Better:
    // use `cmd.exe` which accepts `/c exit 0` or test pin directly via `with_verified_image`
    // plus `launch_windows_setup` on a modified file and a non-executable payload!).
    let sys_cmd =
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()))
            .join(r"System32\cmd.exe");
    let bytes = fs::read(&sys_cmd).unwrap();
    fs::write(&exe_path, &bytes).unwrap();
    let staged = StagedUpdate {
        version: "0.2.0".into(),
        target: "windows-x64".into(),
        path: exe_path.clone(),
        asset: ReleaseAsset {
            size: bytes.len() as u64,
            sha256: sha256_hex(&bytes),
            url: None,
            filename: None,
        },
    };

    // 1. Prove that while `with_verified_image` runs (the exact pin `launch_windows_setup`
    //    uses around Authenticode + spawn), the staged file CANNOT be opened for write,
    //    deleted, or renamed!
    staged
        .with_verified_image(|pinned| {
            assert!(
                fs::OpenOptions::new().write(true).open(&exe_path).is_err(),
                "staged file must not be writable while pinned"
            );
            assert!(
                fs::remove_file(&exe_path).is_err(),
                "staged file must not be deletable while pinned"
            );
            assert!(
                fs::rename(&exe_path, temp.path().join("swapped.exe")).is_err(),
                "staged file must not be replaceable while pinned"
            );
            assert!(pinned.is_file());
            Ok(())
        })
        .unwrap();

    // 2. Once `with_verified_image` returns (as `launch_windows_setup` does before waiting),
    //    the pin is released so the staged file can be cleaned up cleanly!
    let mut modified = bytes.clone();
    modified[0] ^= 0xff;
    fs::write(&exe_path, &modified).unwrap();

    // 3. `launch_windows_setup` MUST refuse a file modified after staging with ChecksumMismatch
    //    (and NEVER spawn it)!
    let err = launch_windows_setup(
        &staged,
        WindowsHandoffOptions {
            quiet: true,
            lang: Lang::En,
            wait_pid: None,
            relaunch: false,
            wait_for_exit: true,
            authenticode: AuthenticodePolicy::Skip,
        },
        None,
    )
    .unwrap_err();
    assert!(
        matches!(err, UpdateError::ChecksumMismatch),
        "launch_windows_setup must refuse file modified after staging, got {err:?}"
    );
}

#[cfg(unix)]
#[test]
fn extract_tar_gz_refuses_symlink_chain_and_symlink_overwrite_while_allowing_macos_bundle() {
    let temp = tempfile::tempdir().unwrap();

    // 1. Exact symlink chain attack: `x -> .`, `x/y -> ..`, `y/escape.txt`
    let chain_archive = temp.path().join("chain.tar.gz");
    let chain_bytes = build_tar_gz(&[
        ("x", tar::EntryType::Symlink, b"", Some(".")),
        ("x/y", tar::EntryType::Symlink, b"", Some("..")),
        ("y/escape.txt", tar::EntryType::Regular, b"pwned", None),
    ]);
    fs::write(&chain_archive, chain_bytes).unwrap();
    let dest1 = temp.path().join("dest-chain");
    let err1 = extract_tar_gz_safely(&chain_archive, &dest1, DEFAULT_MAX_UNPACKED_BYTES, None)
        .unwrap_err();
    assert!(
        matches!(err1, UpdateError::UnsafeArchive(_)),
        "symlink chain must be refused: {err1:?}"
    );
    assert!(
        !temp.path().join("escape.txt").exists(),
        "symlink chain must NEVER write outside dest"
    );

    // 2. File entry whose own path is an earlier symlink: `link -> target.txt`, then regular `link`
    let overwrite_archive = temp.path().join("overwrite.tar.gz");
    let overwrite_bytes = build_tar_gz(&[
        ("target.txt", tar::EntryType::Regular, b"original", None),
        ("link", tar::EntryType::Symlink, b"", Some("target.txt")),
        ("link", tar::EntryType::Regular, b"overwritten", None),
    ]);
    fs::write(&overwrite_archive, overwrite_bytes).unwrap();
    let dest2 = temp.path().join("dest-overwrite");
    let err2 = extract_tar_gz_safely(&overwrite_archive, &dest2, DEFAULT_MAX_UNPACKED_BYTES, None)
        .unwrap_err();
    assert!(
        matches!(err2, UpdateError::UnsafeArchive(_)),
        "file entry overwriting earlier symlink must be refused: {err2:?}"
    );
    assert_eq!(
        fs::read(dest2.join("target.txt")).unwrap(),
        b"original",
        "target of earlier symlink must remain untouched"
    );

    // 3. Genuine macOS `.app` bundle with internal relative framework symlinks -> unpacks cleanly!
    let bundle_archive = temp.path().join("macos-bundle.tar.gz");
    let bundle_bytes = build_tar_gz(&[
        (
            "Bareed.app/Contents/Info.plist",
            tar::EntryType::Regular,
            b"<plist/>",
            None,
        ),
        (
            "Bareed.app/Contents/MacOS/Bareed",
            tar::EntryType::Regular,
            b"mach-o",
            None,
        ),
        (
            "Bareed.app/Contents/Frameworks/Foo.framework/Versions/A/Foo",
            tar::EntryType::Regular,
            b"dylib",
            None,
        ),
        (
            "Bareed.app/Contents/Frameworks/Foo.framework/Versions/Current",
            tar::EntryType::Symlink,
            b"",
            Some("A"),
        ),
        (
            "Bareed.app/Contents/Frameworks/Foo.framework/Foo",
            tar::EntryType::Symlink,
            b"",
            Some("Versions/Current/Foo"),
        ),
    ]);
    fs::write(&bundle_archive, bundle_bytes).unwrap();
    let dest3 = temp.path().join("dest-bundle");
    extract_tar_gz_safely(&bundle_archive, &dest3, DEFAULT_MAX_UNPACKED_BYTES, None).unwrap();
    assert_eq!(
        fs::read_link(dest3.join("Bareed.app/Contents/Frameworks/Foo.framework/Versions/Current"))
            .unwrap(),
        PathBuf::from("A")
    );
    assert_eq!(
        fs::read_link(dest3.join("Bareed.app/Contents/Frameworks/Foo.framework/Foo")).unwrap(),
        PathBuf::from("Versions/Current/Foo")
    );
    assert_eq!(
        fs::read(dest3.join("Bareed.app/Contents/Frameworks/Foo.framework/Foo")).unwrap(),
        b"dylib"
    );
}

#[cfg(windows)]
#[test]
fn extract_tar_gz_refuses_ancestor_junction_on_windows() {
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    let dest = temp.path().join("dest");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&dest).unwrap();
    let out = crate::update::command_without_console("cmd.exe")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(dest.join("x"))
        .arg(&outside)
        .output()
        .unwrap();
    assert!(out.status.success());

    let archive = temp.path().join("via-junction.tar.gz");
    let bytes = build_tar_gz(&[("x/escape.txt", tar::EntryType::Regular, b"pwned", None)]);
    fs::write(&archive, bytes).unwrap();
    let err = extract_tar_gz_safely(&archive, &dest, DEFAULT_MAX_UNPACKED_BYTES, None).unwrap_err();
    assert!(
        matches!(err, UpdateError::UnsafeArchive(_)),
        "extract_tar_gz_safely must refuse traversing a junction ancestor: {err:?}"
    );
    assert!(!outside.join("escape.txt").exists());
}

// Drive the same UI-thread pump as the Slint adapter against real signed feeds.
#[test]
fn controller_checks_and_stages_only_authenticated_updates() {
    use std::{cell::RefCell, rc::Rc, time::Instant};
    struct Host(Rc<RefCell<Vec<UpdateView>>>);
    impl UpdateHost for Host {
        fn language(&self) -> Lang {
            Lang::En
        }
        fn render(&self, view: UpdateView) {
            self.0.borrow_mut().push(view);
        }
        fn connection(&self) -> Connection {
            Connection::Metered
        }
        fn prepare(&self, answer: peers::Answer) {
            answer.refuse();
        }
        fn exit(&self) {
            panic!("unexpected handoff")
        }
    }
    for (version, signer, payload, expected) in [
        ("1.0.0", 1, None, UpdatePhase::Latest),
        ("2.0.0", 2, None, UpdatePhase::Failed),
        ("2.0.0", 1, Some(b"fake"), UpdatePhase::Failed),
        ("2.0.0", 1, Some(b"real"), UpdatePhase::Available),
    ] {
        let manifest = sample_manifest(version, "windows-x64", b"real", Some(1_760_000_000));
        let mut replies = vec![http_ok(
            &signed_feed_bytes(&manifest, &test_key(signer)),
            None,
        )];
        let metered = expected == UpdatePhase::Available;
        if metered {
            replies.push(replies[0].clone());
        }
        if let Some(data) = payload {
            replies.push(http_ok(data, None));
        }
        let (base, server) = spawn_one_shot_server(replies);
        let tmp = tempfile::tempdir().unwrap();
        let mut config = UpdateConfig::with_dirs(
            "App",
            "App",
            "1.0.0",
            format!("{base}/secret"),
            test_key(1).verifying_key().to_bytes(),
            tmp.path().join("install"),
            tmp.path().join("stage"),
        );
        config.target = "windows-x64".into();
        config.download_base_url = Some(base);
        config.set_allow_insecure_loopback_for_tests(true);
        let log = config.log_file.clone().unwrap();
        let views = Rc::new(RefCell::new(Vec::new()));
        let controller = UpdateController::new(
            config,
            metered,
            InstallMode::Platform("app".into()),
            Host(views.clone()),
        )
        .unwrap();
        if metered {
            let until = Instant::now() + Duration::from_secs(10);
            while controller.view().phase == UpdatePhase::Idle {
                assert!(Instant::now() < until);
                controller.poll();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(controller.view().phase, UpdatePhase::Paused);
            assert!(!controller.view().busy);
        }
        controller.check();
        assert_eq!(controller.view().phase, UpdatePhase::Checking);
        let until = Instant::now() + Duration::from_secs(10);
        while controller.view().busy {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
            controller.poll();
        }
        let view = controller.view();
        assert_eq!(view.phase, expected, "{}", view.message);
        assert_eq!(view.version == "2.0.0", expected == UpdatePhase::Available);
        assert_eq!(
            views
                .borrow()
                .iter()
                .any(|v| v.phase == UpdatePhase::Downloading && v.busy),
            payload.is_some()
        );
        assert!(!fs::read_to_string(log).unwrap().contains("secret"));
        server.join().unwrap();
    }
}
