// SPDX-License-Identifier: MPL-2.0
//! Signed `release.json` parsing, Ed25519 signature verification, strict
//! semver comparison, and anti-rollback watermark enforcement.
//!
//! The wire format matches Bareed's `release.json` envelope:
//! ```json
//! {
//!   "body": "{\"assets\":{\"windows-x64\":{\"sha256\":\"...\",\"size\":12345}},\"published\":1735000000,\"version\":\"0.8.0\"}",
//!   "signature": "<128 lowercase hex chars>"
//! }
//! ```

use super::status::{UpdateError, log_event};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

/// Maximum accepted size of `release.json` (64 KiB, matching Bareed).
pub const DEFAULT_MAX_FEED_BYTES: usize = 64 * 1024;

/// Maximum accepted installer/archive size (100 MiB, matching Bareed).
pub const DEFAULT_MAX_ASSET_BYTES: u64 = 100 * 1024 * 1024;

/// Platform target identifier used as the key inside `manifest.assets`.
#[cfg(all(windows, target_arch = "x86_64"))]
pub const CURRENT_TARGET: &str = "windows-x64";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const CURRENT_TARGET: &str = "linux-x64";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const CURRENT_TARGET: &str = "macos-arm64";
#[cfg(not(any(
    all(windows, target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
)))]
pub const CURRENT_TARGET: &str = "unsupported";

/// Outer signed JSON envelope stored in `release.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseEnvelope {
    /// Canonical JSON string of [`ReleaseManifest`] that was signed.
    pub body: String,
    /// Hex-encoded 64-byte Ed25519 signature over `body.as_bytes()`.
    pub signature: String,
}

/// Inner release manifest inside [`ReleaseEnvelope::body`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    /// Release version (`major.minor.patch` or pre-release semver).
    pub version: String,
    /// Unix timestamp in seconds when the feed was signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<u64>,
    /// Platform assets keyed by target (`windows-x64`, `macos-arm64`, `linux-x64`).
    pub assets: BTreeMap<String, ReleaseAsset>,
}

/// One platform's signed release artifact metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAsset {
    /// Exact expected size in bytes.
    pub size: u64,
    /// Hex-encoded 32-byte SHA-256 digest of the artifact.
    pub sha256: String,
    /// Optional explicit HTTPS download URL (still checked against host allowlist).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Optional asset file name (e.g. `NososSetup-0.8.0-windows-x64.exe`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

/// A cryptographically verified update newer than the running version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedUpdate {
    /// Parsed newer semver version.
    pub version: Version,
    /// Signed Unix publication timestamp, if present.
    pub published: Option<u64>,
    /// Target platform key that matched (e.g. `windows-x64`).
    pub target: String,
    /// Signed asset metadata with normalized lowercase SHA-256 hex.
    pub asset: ReleaseAsset,
}

/// Options governing [`verify_feed_bytes`].
#[derive(Clone, Debug)]
pub struct VerifyOptions {
    /// Maximum accepted feed payload size in bytes.
    pub max_feed_bytes: usize,
    /// Maximum accepted asset size in bytes.
    pub max_asset_bytes: u64,
    /// Whether to accept pre-release versions even when `current_version` is stable.
    pub allow_prerelease: bool,
    /// Require a positive `published` timestamp in the signed manifest.
    pub require_published: bool,
    /// Minimum accepted Unix timestamp (anti-rollback floor).
    pub release_floor: u64,
    /// Directory storing the persisted `release-watermark` anti-rollback state.
    pub watermark_dir: Option<PathBuf>,
    /// Optional file path for diagnostic trace logging.
    pub log_file: Option<PathBuf>,
}

impl Default for VerifyOptions {
    fn default() -> Self {
        Self {
            max_feed_bytes: DEFAULT_MAX_FEED_BYTES,
            max_asset_bytes: DEFAULT_MAX_ASSET_BYTES,
            allow_prerelease: false,
            require_published: true,
            release_floor: 0,
            watermark_dir: None,
            log_file: None,
        }
    }
}

/// Encodes bytes as lowercase hexadecimal.
pub fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Decodes an exact-length hexadecimal string into a fixed byte array.
pub fn decode_hex<const N: usize>(s: &str) -> Result<[u8; N], UpdateError> {
    if s.len() != 2 * N || !s.is_ascii() {
        return Err(UpdateError::MalformedSignature);
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .map_err(|_| UpdateError::MalformedSignature)?;
    }
    Ok(out)
}

/// Parses a 64-character hex-encoded Ed25519 public key into a [`VerifyingKey`].
pub fn verifying_key_from_hex(hex_key: &str) -> Result<VerifyingKey, UpdateError> {
    let raw = decode_hex::<32>(hex_key.trim())?;
    VerifyingKey::from_bytes(&raw).map_err(|_| UpdateError::MalformedSignature)
}

/// Parses a 32-byte raw Ed25519 public key into a [`VerifyingKey`].
pub fn verifying_key_from_bytes(bytes: &[u8; 32]) -> Result<VerifyingKey, UpdateError> {
    VerifyingKey::from_bytes(bytes).map_err(|_| UpdateError::MalformedSignature)
}

/// Signs `manifest` into a Bareed-compatible [`ReleaseEnvelope`].
pub fn sign_manifest(
    manifest: &ReleaseManifest,
    signing_key: &SigningKey,
) -> Result<ReleaseEnvelope, UpdateError> {
    let body =
        serde_json::to_string(manifest).map_err(|e| UpdateError::MalformedFeed(e.to_string()))?;
    let sig = signing_key.sign(body.as_bytes());
    Ok(ReleaseEnvelope {
        body,
        signature: encode_hex(&sig.to_bytes()),
    })
}

/// Returns `true` when `candidate` is strictly newer than `current` and
/// allowed by the pre-release policy (pre-releases are ignored unless
/// `current` itself is a pre-release or `allow_prerelease` is true).
pub fn is_allowed_upgrade(current: &Version, candidate: &Version, allow_prerelease: bool) -> bool {
    if !candidate.pre.is_empty() && current.pre.is_empty() && !allow_prerelease {
        return false;
    }
    candidate > current
}

/// Verifies a raw `release.json` payload against `verifying_key` and checks
/// whether it advertises a valid, newer update for `target`.
pub fn verify_feed_bytes(
    data: &[u8],
    verifying_key: &VerifyingKey,
    current_version: &str,
    target: &str,
    options: &VerifyOptions,
) -> Result<Option<VerifiedUpdate>, UpdateError> {
    let _span =
        tracing::info_span!("verify_feed_bytes", current = current_version, target).entered();
    let log = options.log_file.as_deref();
    if data.len() > options.max_feed_bytes {
        log_event(
            log,
            "WARN",
            "feed_too_large",
            &format!("{} > {}", data.len(), options.max_feed_bytes),
        );
        return Err(UpdateError::FeedTooLarge);
    }

    let envelope: ReleaseEnvelope = serde_json::from_slice(data).map_err(|e| {
        log_event(log, "WARN", "feed_parse_failed", &e.to_string());
        UpdateError::MalformedFeed(e.to_string())
    })?;

    let sig_bytes = decode_hex::<64>(envelope.signature.trim())?;
    let signature = Signature::from_bytes(&sig_bytes);
    verifying_key
        .verify_strict(envelope.body.as_bytes(), &signature)
        .map_err(|_| {
            log_event(
                log,
                "ERROR",
                "signature_rejected",
                "Ed25519 verify_strict failed",
            );
            UpdateError::InvalidSignature
        })?;

    let mut manifest: ReleaseManifest = serde_json::from_str(&envelope.body).map_err(|e| {
        log_event(log, "WARN", "manifest_parse_failed", &e.to_string());
        UpdateError::MalformedFeed(e.to_string())
    })?;

    let version = Version::parse(&manifest.version).map_err(|e| {
        log_event(log, "WARN", "invalid_manifest_version", &e.to_string());
        UpdateError::InvalidVersion(manifest.version.clone())
    })?;
    if !version.build.is_empty() {
        log_event(log, "WARN", "rejected_build_metadata", &manifest.version);
        return Err(UpdateError::InvalidVersion(manifest.version.clone()));
    }

    let current = Version::parse(current_version)
        .map_err(|_| UpdateError::InvalidVersion(current_version.to_owned()))?;

    let mut asset = manifest
        .assets
        .remove(target)
        .ok_or_else(|| UpdateError::NoBuildForPlatform(target.to_owned()))?;

    // Validate exact 32-byte hex SHA-256 and normalize to lowercase.
    let sha_bytes = decode_hex::<32>(asset.sha256.trim())?;
    asset.sha256 = encode_hex(&sha_bytes);

    if asset.size == 0 || asset.size > options.max_asset_bytes {
        log_event(
            log,
            "WARN",
            "invalid_asset_size",
            &format!("size={} max={}", asset.size, options.max_asset_bytes),
        );
        return Err(UpdateError::InvalidAssetSize(asset.size));
    }

    if options.require_published {
        let published = manifest
            .published
            .filter(|t| *t > 0)
            .ok_or(UpdateError::MissingPublishedTime)?;
        if published < options.release_floor {
            log_event(
                log,
                "WARN",
                "release_below_floor",
                &format!("published={published} floor={}", options.release_floor),
            );
            return Err(UpdateError::OutdatedRelease);
        }
        if let Some(dir) = &options.watermark_dir {
            remember_release(dir, &version, published)?;
        }
    } else if let (Some(published), Some(dir)) = (
        manifest.published.filter(|t| *t > 0),
        &options.watermark_dir,
    ) {
        if published < options.release_floor {
            return Err(UpdateError::OutdatedRelease);
        }
        remember_release(dir, &version, published)?;
    }

    if !is_allowed_upgrade(&current, &version, options.allow_prerelease) {
        log_event(
            log,
            "INFO",
            "no_upgrade",
            &format!("current={current} candidate={version}"),
        );
        return Ok(None);
    }

    log_event(
        log,
        "INFO",
        "update_verified",
        &format!("version={version} target={target} size={}", asset.size),
    );
    Ok(Some(VerifiedUpdate {
        version,
        published: manifest.published,
        target: target.to_owned(),
        asset,
    }))
}

/// Checks that `path` is a plain file or directory (never a symlink or
/// Windows reparse point).
pub(crate) fn is_plain_object(path: &Path, directory: bool) -> Result<bool, UpdateError> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
        Ok(meta) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(UpdateError::UnsafePath(path.display().to_string()));
                }
            }
            if meta.file_type().is_symlink() {
                return Err(UpdateError::UnsafePath(path.display().to_string()));
            }
            if (directory && meta.is_dir()) || (!directory && meta.is_file()) {
                Ok(true)
            } else {
                Err(UpdateError::UnsafePath(path.display().to_string()))
            }
        }
    }
}

/// Ensures `dir` exists as a private user-owned directory.
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), UpdateError> {
    #[cfg(unix)]
    if let Err(e) = super::fs_ops::pin_parents(dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(UpdateError::UnsafePath(dir.display().to_string()));
    }
    if !is_plain_object(dir, true)? {
        fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    if !is_plain_object(dir, true)? {
        return Err(UpdateError::UnsafePath(dir.display().to_string()));
    }
    Ok(())
}

/// Opens a private file without following symlinks/reparse points.
pub(crate) fn open_private_file(path: &Path) -> Result<fs::File, UpdateError> {
    let mut opts = fs::File::options();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
            return Err(UpdateError::UnsafePath(path.display().to_string()));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(UpdateError::UnsafePath(path.display().to_string()));
        }
    }
    Ok(file)
}

/// Persists the monotonic `(version, published)` watermark inside `dir`.
fn remember_release(dir: &Path, version: &Version, published: u64) -> Result<(), UpdateError> {
    ensure_private_dir(dir)?;
    let lock = open_private_file(&dir.join("release.lock"))?;
    lock.lock()?;
    let path = dir.join("release-watermark");
    if is_plain_object(&path, false)? {
        let file = open_private_file(&path)?;
        let (last, time): (String, u64) = serde_json::from_reader(file.take(512))
            .map_err(|e| UpdateError::MalformedFeed(e.to_string()))?;
        // Retrying the same signed release after a failed download stays allowed.
        if published == time && last == version.to_string() {
            return Ok(());
        }
        if published <= time {
            return Err(UpdateError::OutdatedRelease);
        }
    }
    let mut out = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut out, &(version.to_string(), published))
        .map_err(|e| UpdateError::Io(e.to_string()))?;
    out.as_file().sync_all()?;
    out.persist(&path)
        .map_err(|e| UpdateError::Io(e.to_string()))?;
    Ok(())
}
