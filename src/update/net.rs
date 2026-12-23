// SPDX-License-Identifier: MPL-2.0
//! HTTPS-only feed retrieval and streaming download with host allowlisting,
//! private-IP blocking, redirect-downgrade protection, resumable partial
//! transfers, metered background pause cap, and SHA-256 verification.

use super::{
    schedule::TransferCause,
    status::{UpdateError, log_event},
    verify::{ReleaseAsset, encode_hex, ensure_private_dir, is_plain_object, open_private_file},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use url::{Host, Url};

/// Default allowed download hosts for Maktab GitHub releases.
pub const DEFAULT_ALLOWED_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Maximum HTTP redirects followed for a single request.
pub const MAX_REDIRECTS: usize = 5;

/// Default idle timeout for streaming downloads.
pub const DOWNLOAD_IDLE: Duration = Duration::from_secs(60);

/// Default global timeout for small feed JSON fetches.
pub const FEED_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum unasked background download bytes allowed per version, as a
/// multiple of the asset size (mirroring Bareed's `BACKGROUND_SHARE = 3`).
pub const BACKGROUND_SHARE: u64 = 3;

/// Persist partial accounting every 4 MiB so an interrupted download never
/// undercounts background bandwidth.
const SAVE_EVERY: u64 = 4 * 1024 * 1024;

/// A network or download error paired with its scheduling [`TransferCause`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferError {
    /// Underlying structured error.
    pub error: UpdateError,
    /// Classification for retry / pause scheduling.
    pub cause: TransferCause,
}

impl TransferError {
    pub(crate) fn settled(error: UpdateError) -> Self {
        Self {
            error,
            cause: TransferCause::Settled,
        }
    }

    pub(crate) fn offline(error: UpdateError) -> Self {
        Self {
            error,
            cause: TransferCause::Offline,
        }
    }

    pub(crate) fn stalled(error: UpdateError) -> Self {
        Self {
            error,
            cause: TransferCause::Stalled,
        }
    }

    pub(crate) fn paused() -> Self {
        Self {
            error: UpdateError::BackgroundPaused,
            cause: TransferCause::Paused,
        }
    }
}

impl From<UpdateError> for TransferError {
    fn from(error: UpdateError) -> Self {
        let cause = match &error {
            UpdateError::Network(_) => TransferCause::Offline,
            UpdateError::BackgroundPaused => TransferCause::Paused,
            _ => TransferCause::Settled,
        };
        Self { error, cause }
    }
}

impl From<std::io::Error> for TransferError {
    fn from(e: std::io::Error) -> Self {
        Self::settled(UpdateError::from(e))
    }
}

/// Returns `true` only for globally routable public IP addresses (matching
/// Bareed's `provider::net::is_public`).
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19)))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] == 0x2001 && s[1] == 0x0db8)
                || (s[0] == 0x0064 && s[1] == 0xff9b))
        }
    }
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(v4)) => v4.is_loopback(),
        Some(Host::Ipv6(v6)) => v6.is_loopback(),
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Validates an update feed URL: must be `https://` with a non-empty host, no
/// embedded credentials, and no private/local IP literal (unless
/// `allow_insecure_loopback` is explicitly set for local tests).
pub fn validate_feed_url(raw: &str, allow_insecure_loopback: bool) -> Result<Url, UpdateError> {
    let url = Url::parse(raw).map_err(|_| UpdateError::InvalidUrl(raw.to_owned()))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(UpdateError::InvalidUrl(raw.to_owned()));
    }
    let host = url
        .host()
        .ok_or_else(|| UpdateError::InvalidUrl(raw.to_owned()))?;

    let loopback_override = allow_insecure_loopback && is_loopback_host(&url);
    match url.scheme() {
        "https" => {}
        "http" if loopback_override => {}
        _ => return Err(UpdateError::InvalidUrl(raw.to_owned())),
    }

    match host {
        Host::Ipv4(v4) => {
            let ip = IpAddr::V4(v4);
            if !is_public_ip(ip) && !(loopback_override && v4.is_loopback()) {
                return Err(UpdateError::PrivateAddress(ip.to_string()));
            }
        }
        Host::Ipv6(v6) => {
            let ip = IpAddr::V6(v6);
            if !is_public_ip(ip) && !(loopback_override && v6.is_loopback()) {
                return Err(UpdateError::PrivateAddress(ip.to_string()));
            }
        }
        Host::Domain(d) => {
            if d.is_empty() {
                return Err(UpdateError::InvalidUrl(raw.to_owned()));
            }
            if (d.eq_ignore_ascii_case("localhost") || d.ends_with(".local")) && !loopback_override
            {
                return Err(UpdateError::PrivateAddress(d.to_owned()));
            }
        }
    }
    Ok(url)
}

/// Validates a download URL (or redirect target): enforces [`validate_feed_url`]
/// plus membership in `allowed_hosts` (case-insensitive exact host match).
pub fn validate_download_url(
    raw: &str,
    allowed_hosts: &[String],
    allow_insecure_loopback: bool,
) -> Result<Url, UpdateError> {
    let url = validate_feed_url(raw, allow_insecure_loopback)?;
    if allow_insecure_loopback && is_loopback_host(&url) {
        return Ok(url);
    }
    let host = url
        .host_str()
        .ok_or_else(|| UpdateError::InvalidUrl(raw.to_owned()))?;
    if !allowed_hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(host))
    {
        return Err(UpdateError::DisallowedHost(host.to_owned()));
    }
    Ok(url)
}

/// DNS resolver that rejects private/local IP answers to prevent SSRF and DNS
/// rebinding, unless `allow_loopback` is explicitly enabled for tests.
#[derive(Debug)]
struct SafeResolver {
    inner: ureq::unversioned::resolver::DefaultResolver,
    allow_loopback: bool,
}

impl ureq::unversioned::resolver::Resolver for SafeResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let addrs = self
            .inner
            .resolve(uri, config, timeout)
            .map_err(|e| match e {
                ureq::Error::Io(_) => ureq::Error::HostNotFound,
                other => other,
            })?;
        let allowed = addrs
            .iter()
            .all(|a| is_public_ip(a.ip()) || (self.allow_loopback && a.ip().is_loopback()));
        if allowed {
            Ok(addrs)
        } else {
            Err(ureq::Error::HostNotFound)
        }
    }
}

fn build_agent(
    allow_insecure_loopback: bool,
    global_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
    user_agent: &str,
) -> ureq::Agent {
    let mut builder = ureq::Agent::config_builder()
        .https_only(!allow_insecure_loopback)
        .http_status_as_error(false)
        .max_redirects(0)
        .user_agent(user_agent);
    if let Some(t) = global_timeout {
        builder = builder.timeout_global(Some(t));
    }
    if let Some(t) = idle_timeout {
        builder = builder
            .timeout_resolve(Some(t))
            .timeout_connect(Some(t))
            .timeout_recv_response(Some(t))
            .timeout_per_read(Some(t))
            .timeout_per_write(Some(t));
    }
    let config = builder.build();
    ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        SafeResolver {
            inner: ureq::unversioned::resolver::DefaultResolver::default(),
            allow_loopback: allow_insecure_loopback,
        },
    )
}

fn classify_ureq_error(e: ureq::Error) -> TransferError {
    match e {
        ureq::Error::Io(_)
        | ureq::Error::Timeout(_)
        | ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed => {
            TransferError::offline(UpdateError::Network(e.to_string()))
        }
        ureq::Error::RequireHttpsOnly(u) => TransferError::settled(UpdateError::InvalidUrl(u)),
        other => TransferError::settled(UpdateError::Network(other.to_string())),
    }
}

fn header_str<T>(response: &ureq::http::Response<T>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)?
        .to_str()
        .ok()
        .map(str::to_owned)
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

struct GetOptions<'a> {
    allowed_hosts: Option<&'a [String]>,
    allow_insecure_loopback: bool,
    global_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
    range: Option<(u64, &'a str)>,
    user_agent: &'a str,
    log_file: Option<&'a Path>,
}

/// Performs an HTTP GET with manual redirect validation: every redirect hop is
/// checked for HTTPS-only (no downgrade), public IP, and host allowlist.
fn get_validated(
    initial_url: &str,
    opts: &GetOptions<'_>,
) -> Result<ureq::http::Response<ureq::Body>, TransferError> {
    let mut current = match opts.allowed_hosts {
        Some(hosts) => validate_download_url(initial_url, hosts, opts.allow_insecure_loopback)?,
        None => validate_feed_url(initial_url, opts.allow_insecure_loopback)?,
    };
    let agent = build_agent(
        opts.allow_insecure_loopback,
        opts.global_timeout,
        opts.idle_timeout,
        opts.user_agent,
    );

    for hop in 0..=MAX_REDIRECTS {
        let mut req = agent.get(current.as_str());
        if let Some((have, tag)) = opts.range {
            req = req
                .header("Range", format!("bytes={have}-"))
                .header("If-Range", tag);
        }
        let response = req.call().map_err(classify_ureq_error)?;
        let status = response.status().as_u16();
        if is_redirect_status(status) {
            if hop == MAX_REDIRECTS {
                log_event(
                    opts.log_file,
                    "WARN",
                    "too_many_redirects",
                    current.as_str(),
                );
                return Err(TransferError::settled(UpdateError::TooManyRedirects));
            }
            let loc = header_str(&response, "location").ok_or_else(|| {
                TransferError::settled(UpdateError::InvalidUrl("missing Location header".into()))
            })?;
            let next = current
                .join(&loc)
                .map_err(|_| TransferError::settled(UpdateError::InvalidUrl(loc.clone())))?;
            // Never allow an HTTPS URL to redirect down to HTTP.
            if current.scheme() == "https" && next.scheme() != "https" {
                log_event(
                    opts.log_file,
                    "ERROR",
                    "redirect_downgrade_blocked",
                    next.as_str(),
                );
                return Err(TransferError::settled(UpdateError::InvalidUrl(
                    next.to_string(),
                )));
            }
            current = match opts.allowed_hosts {
                Some(hosts) => {
                    validate_download_url(next.as_str(), hosts, opts.allow_insecure_loopback)?
                }
                None => validate_feed_url(next.as_str(), opts.allow_insecure_loopback)?,
            };
            log_event(
                opts.log_file,
                "DEBUG",
                "following_redirect",
                current.as_str(),
            );
            continue;
        }
        return Ok(response);
    }
    Err(TransferError::settled(UpdateError::TooManyRedirects))
}

/// Fetches the signed `release.json` bytes with strict URL validation and size
/// cap (`max_feed_bytes`).
pub fn fetch_feed_bytes(
    feed_url: &str,
    allowed_hosts: Option<&[String]>,
    max_feed_bytes: usize,
    timeout: Duration,
    user_agent: &str,
    allow_insecure_loopback: bool,
    log_file: Option<&Path>,
) -> Result<Vec<u8>, TransferError> {
    let _span = tracing::info_span!("fetch_feed_bytes", url = feed_url).entered();
    log_event(log_file, "INFO", "fetch_feed_start", feed_url);
    let response = get_validated(
        feed_url,
        &GetOptions {
            allowed_hosts,
            allow_insecure_loopback,
            global_timeout: Some(timeout),
            idle_timeout: None,
            range: None,
            user_agent,
            log_file,
        },
    )?;
    let status = response.status().as_u16();
    if status != 200 {
        log_event(
            log_file,
            "WARN",
            "fetch_feed_http_status",
            &format!("status={status}"),
        );
        return Err(TransferError::settled(UpdateError::HttpStatus(status)));
    }
    let mut data = Vec::new();
    let cap = (max_feed_bytes as u64).saturating_add(1);
    response
        .into_body()
        .into_reader()
        .take(cap)
        .read_to_end(&mut data)
        .map_err(|e| TransferError::offline(UpdateError::Network(e.to_string())))?;
    if data.len() > max_feed_bytes {
        log_event(
            log_file,
            "WARN",
            "fetch_feed_too_large",
            &format!("bytes={} max={max_feed_bytes}", data.len()),
        );
        return Err(TransferError::settled(UpdateError::FeedTooLarge));
    }
    log_event(
        log_file,
        "INFO",
        "fetch_feed_ok",
        &format!("bytes={}", data.len()),
    );
    Ok(data)
}

/// Persisted metadata for an in-progress or verified staged download.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PartialRecord {
    version: String,
    sha256: String,
    tag: Option<String>,
    used: u64,
}

fn partial_file_path(staging_dir: &Path, app_name: &str, target: &str) -> PathBuf {
    if target.starts_with("windows-") {
        staging_dir.join(format!("{app_name}Setup-partial.exe"))
    } else {
        staging_dir.join(format!("{app_name}-partial.tar.gz"))
    }
}

fn partial_record_path(staging_dir: &Path, app_name: &str) -> PathBuf {
    staging_dir.join(format!("{app_name}-partial.json"))
}

pub use super::install_paths::is_staged_update_artifact;

/// A record can authenticate a completed download, never arbitrary partial
/// bytes. Keep incomplete bytes until a new transfer needs the same name.
pub fn forget_partial(staging_dir: &Path, app_name: &str, target: &str) {
    let record = partial_record_path(staging_dir, app_name);
    let path = partial_file_path(staging_dir, app_name, target);
    let Ok(_pins) = super::fs_ops::pin_parents(&record) else {
        return;
    };
    if matches!(is_plain_object(&record, false), Ok(true))
        && let Ok(bytes) = fs::read(&record)
        && let Ok(saved) = serde_json::from_slice::<PartialRecord>(&bytes)
        && let Ok(digest) = super::owned_tree::sha256_regular_file(&path)
        && encode_hex(&digest).eq_ignore_ascii_case(&saved.sha256)
        && super::install_paths::verify_signed_by_publisher(
            &path,
            super::install_paths::OFFICIAL_SIGNING_PUBLISHER,
        )
        && super::fs_ops::remove_verified(&path, digest).is_ok()
    {
        let _ = super::fs_ops::remove_verified(&record, super::owned_tree::sha256_bytes(&bytes));
    }
}

/// Remove only signed stale setup downloads.
pub fn cleanup_stale_downloads(
    staging_dir: &Path,
    app_name: &str,
    target: &str,
    running_version: &str,
) {
    if !matches!(is_plain_object(staging_dir, true), Ok(true)) {
        return;
    }
    let record_path = partial_record_path(staging_dir, app_name);
    if matches!(is_plain_object(&record_path, false), Ok(true))
        && let Ok(file) = open_private_file(&record_path)
    {
        let kept = serde_json::from_reader::<_, PartialRecord>(file.take(4096)).ok();
        let older_or_same = kept.as_ref().is_none_or(|p| {
            semver::Version::parse(&p.version)
                .ok()
                .zip(semver::Version::parse(running_version).ok())
                .is_none_or(|(k, r)| k <= r)
        });
        if older_or_same {
            forget_partial(staging_dir, app_name, target);
        }
    }
    // Remove leftover staged artifacts for this app that aren't the active partial.
    let active_partial = partial_file_path(staging_dir, app_name, target);
    if let Ok(entries) = fs::read_dir(staging_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path == active_partial || path == record_path {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (is_staged_update_artifact(app_name, &name)
                || super::install_paths::is_legacy_random_download_name(app_name, &name))
                && let Ok(_pins) = super::fs_ops::pin_parents(&path)
                && matches!(is_plain_object(&path, false), Ok(true))
                && let Ok(digest) = super::owned_tree::sha256_regular_file(&path)
                && super::install_paths::verify_signed_by_publisher(
                    &path,
                    super::install_paths::OFFICIAL_SIGNING_PUBLISHER,
                )
            {
                let _ = super::fs_ops::remove_verified(&path, digest);
            }
        }
    }
}

impl PartialRecord {
    fn load(
        staging_dir: &Path,
        app_name: &str,
        target: &str,
        version: &str,
        asset: &ReleaseAsset,
    ) -> Result<Self, UpdateError> {
        let path = partial_record_path(staging_dir, app_name);
        if is_plain_object(&path, false)? {
            let saved =
                serde_json::from_reader::<_, PartialRecord>(open_private_file(&path)?.take(4096))
                    .ok();
            if let Some(saved) = saved.filter(|p| p.version == version && p.sha256 == asset.sha256)
            {
                return Ok(saved);
            }
        }
        forget_partial(staging_dir, app_name, target);
        if fs::symlink_metadata(&path).is_ok() {
            super::fs_ops::rename(&path, &super::owned_tree::collision_free_path(&path))?;
        }
        let partial = Self {
            version: version.to_owned(),
            sha256: asset.sha256.clone(),
            tag: None,
            used: 0,
        };
        partial.save(staging_dir, app_name)?;
        Ok(partial)
    }

    fn save(&self, staging_dir: &Path, app_name: &str) -> Result<(), UpdateError> {
        let mut out = tempfile::NamedTempFile::new_in(staging_dir)?;
        serde_json::to_writer(&mut out, self).map_err(|e| UpdateError::Io(e.to_string()))?;
        out.as_file().sync_all()?;
        let path = partial_record_path(staging_dir, app_name);
        if is_plain_object(&path, false)? {
            let bytes = fs::read(&path)?;
            if !serde_json::from_slice::<PartialRecord>(&bytes)
                .is_ok_and(|r| r.version == self.version && r.sha256 == self.sha256)
            {
                return Err(UpdateError::UnsafePath(path.display().to_string()));
            }
            super::fs_ops::remove_verified(&path, super::owned_tree::sha256_bytes(&bytes))?;
        }
        out.persist_noclobber(path)
            .map_err(|e| UpdateError::Io(e.to_string()))?;
        Ok(())
    }
}

fn file_tag<T>(response: &ureq::http::Response<T>) -> Option<String> {
    header_str(response, "etag")
        .filter(|tag| !tag.starts_with("W/"))
        .or_else(|| header_str(response, "last-modified"))
}

fn continues_range<T>(
    response: &ureq::http::Response<T>,
    have: u64,
    size: u64,
    tag: Option<&str>,
) -> bool {
    let expected = format!("bytes {have}-{}/{size}", size.saturating_sub(1));
    header_str(response, "content-range").as_deref() == Some(expected.as_str())
        && file_tag(response).is_none_or(|t| Some(t.as_str()) == tag)
}

/// Computes SHA-256 over the full file and verifies exact length and digest.
pub(crate) fn verify_file_sha256(
    file: &mut fs::File,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<(), UpdateError> {
    file.seek(SeekFrom::Start(0))?;
    let mut digest = Sha256::new();
    let count = std::io::copy(
        &mut (&mut *file).take(expected_size.saturating_add(1)),
        &mut digest,
    )?;
    let actual = encode_hex(&digest.finalize());
    if count != expected_size || !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(UpdateError::ChecksumMismatch);
    }
    Ok(())
}

/// Options for [`download_verified_asset`].
pub struct DownloadRequest<'a> {
    pub app_name: &'a str,
    pub version: &'a str,
    pub target: &'a str,
    pub url: &'a str,
    pub asset: &'a ReleaseAsset,
    pub staging_dir: &'a Path,
    pub allowed_hosts: &'a [String],
    pub asked: &'a AtomicBool,
    pub cancelled: Option<&'a AtomicBool>,
    pub idle_timeout: Duration,
    pub user_agent: &'a str,
    pub allow_insecure_loopback: bool,
    pub log_file: Option<&'a Path>,
}

/// Downloads the signed asset to a private file in `staging_dir`, enforcing
/// HTTPS, host allowlist, public IPs, exact size cap, metered background pause
/// cap, and SHA-256 verification. On mismatch or fatal error, cleans up the
/// partial file before returning.
pub fn download_verified_asset(req: &DownloadRequest<'_>) -> Result<PathBuf, TransferError> {
    download_verified_asset_with_progress(req, |_, _| {})
}

/// Same as [`download_verified_asset`], calling `on_progress(received, total)`
/// incrementally as real streamed chunks are written to disk.
pub fn download_verified_asset_with_progress(
    req: &DownloadRequest<'_>,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<PathBuf, TransferError> {
    let _span = tracing::info_span!(
        "download_verified_asset",
        app = req.app_name,
        version = req.version,
        target = req.target
    )
    .entered();
    if req.cancelled.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(TransferError::stalled(UpdateError::Cancelled));
    }
    ensure_private_dir(req.staging_dir)?;
    // Validate the initial URL before touching partial files.
    validate_download_url(req.url, req.allowed_hosts, req.allow_insecure_loopback)?;

    let mut partial = PartialRecord::load(
        req.staging_dir,
        req.app_name,
        req.target,
        req.version,
        req.asset,
    )?;
    let partial_path = partial_file_path(req.staging_dir, req.app_name, req.target);
    let _pins = super::fs_ops::pin_parents(&partial_path)?;
    // Always write to a file created by this call. Existing bytes can seed a
    // range request but never become a truncation or deletion target.
    let previous = if is_plain_object(&partial_path, false)? {
        let old = open_private_file(&partial_path)?;
        super::fs_ops::rename(
            &partial_path,
            &super::owned_tree::collision_free_path(&partial_path),
        )?;
        Some(old)
    } else {
        None
    };
    let mut opts = fs::File::options();
    opts.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&partial_path)?;
    if let Some(mut old) = previous
        && partial.tag.is_some()
        && old.metadata()?.len() <= req.asset.size
    {
        std::io::copy(&mut old, &mut file)?;
    }
    let discard = |mut file: fs::File| -> std::io::Result<()> {
        file.rewind()?;
        let mut hash = Sha256::new();
        std::io::copy(&mut file, &mut hash)?;
        drop(file);
        super::fs_ops::remove_verified(&partial_path, hash.finalize().into())
    };
    let share = req.asset.size.saturating_mul(BACKGROUND_SHARE);
    let mut fresh = false;

    loop {
        if req.cancelled.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(TransferError::stalled(UpdateError::Cancelled));
        }
        let mut have = file.metadata()?.len();
        if have > req.asset.size || fresh || (have < req.asset.size && partial.tag.is_none()) {
            file.set_len(0)?;
            have = 0;
        }
        fresh = have == 0;

        if have < req.asset.size {
            if !req.asked.load(Ordering::Acquire) && partial.used >= share {
                log_event(
                    req.log_file,
                    "INFO",
                    "download_paused",
                    &format!("used={} share={share}", partial.used),
                );
                return Err(TransferError::paused());
            }

            let range = if have > 0 {
                partial.tag.as_deref().map(|t| (have, t))
            } else {
                None
            };
            let response = get_validated(
                req.url,
                &GetOptions {
                    allowed_hosts: Some(req.allowed_hosts),
                    allow_insecure_loopback: req.allow_insecure_loopback,
                    global_timeout: None,
                    idle_timeout: Some(req.idle_timeout),
                    range,
                    user_agent: req.user_agent,
                    log_file: req.log_file,
                },
            )?;
            let status = response.status().as_u16();
            if req.cancelled.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err(TransferError::stalled(UpdateError::Cancelled));
            }
            if status == 416 && !fresh {
                fresh = true;
                continue;
            }
            if status == 206 {
                if fresh {
                    let _ = discard(file);
                    partial.tag = None;
                    let _ = partial.save(req.staging_dir, req.app_name);
                    return Err(TransferError::settled(UpdateError::ChecksumMismatch));
                }
                if !continues_range(&response, have, req.asset.size, partial.tag.as_deref()) {
                    fresh = true;
                    continue;
                }
            } else if status == 200 {
                file.set_len(0)?;
                have = 0;
                fresh = true;
                partial.tag = file_tag(&response);
                partial.save(req.staging_dir, req.app_name)?;
            } else {
                log_event(
                    req.log_file,
                    "WARN",
                    "download_http_status",
                    &format!("status={status}"),
                );
                return Err(TransferError::settled(UpdateError::HttpStatus(status)));
            }

            let receive_res = receive_stream(
                response.into_body().into_reader(),
                &mut file,
                have,
                req.asset,
                &mut partial,
                req.staging_dir,
                req.app_name,
                req.asked,
                req.cancelled,
                &mut on_progress,
            );
            if let Err(err) = receive_res {
                if err.cause == TransferCause::Settled {
                    let _ = discard(file);
                    partial.tag = None;
                    let _ = partial.save(req.staging_dir, req.app_name);
                }
                return Err(err);
            }
        }

        match verify_file_sha256(&mut file, req.asset.size, &req.asset.sha256) {
            Ok(()) => {
                file.sync_all()?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(fs::Permissions::from_mode(0o600))?;
                }
                log_event(
                    req.log_file,
                    "INFO",
                    "download_verified",
                    &format!("path={} size={}", partial_path.display(), req.asset.size),
                );
                return Ok(partial_path);
            }
            Err(UpdateError::Io(msg)) => {
                return Err(TransferError::settled(UpdateError::Io(msg)));
            }
            Err(_) => {
                file.set_len(0)?;
                if fresh {
                    let _ = discard(file);
                    partial.tag = None;
                    let _ = partial.save(req.staging_dir, req.app_name);
                    log_event(
                        req.log_file,
                        "ERROR",
                        "download_checksum_mismatch",
                        &format!("expected={}", req.asset.sha256),
                    );
                    return Err(TransferError::settled(UpdateError::ChecksumMismatch));
                }
                fresh = true;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn receive_stream(
    mut reader: impl Read,
    file: &mut fs::File,
    mut have: u64,
    asset: &ReleaseAsset,
    partial: &mut PartialRecord,
    staging_dir: &Path,
    app_name: &str,
    asked: &AtomicBool,
    cancelled: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<(), TransferError> {
    file.seek(SeekFrom::Start(have))?;
    let share = asset.size.saturating_mul(BACKGROUND_SHARE);
    let mut buf = [0u8; 65536];
    let mut counted = partial.used;
    on_progress(have, asset.size);

    let end = loop {
        if cancelled.is_some_and(|c| c.load(Ordering::Acquire)) {
            break Err(TransferError::stalled(UpdateError::Cancelled));
        }
        // Stop immediately if the server sends more bytes than signed `asset.size`.
        if have > asset.size {
            break Err(TransferError::settled(UpdateError::ChecksumMismatch));
        }
        let unasked = !asked.load(Ordering::Acquire);
        if unasked && have < asset.size && partial.used >= share {
            break Err(TransferError::paused());
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => break Err(TransferError::stalled(UpdateError::Network(e.to_string()))),
        };
        if unasked {
            partial.used = partial.used.saturating_add(n as u64);
            if partial.used > counted {
                counted = partial.used.saturating_add(SAVE_EVERY);
                let ahead = PartialRecord {
                    used: counted,
                    ..partial.clone()
                };
                ahead.save(staging_dir, app_name)?;
            }
        }
        let next_have = have.saturating_add(n as u64);
        if next_have > asset.size {
            // Do not write unbounded excess bytes to disk.
            break Err(TransferError::settled(UpdateError::ChecksumMismatch));
        }
        file.write_all(&buf[..n])?;
        have = next_have;
        on_progress(have, asset.size);
    };
    let _ = partial.save(staging_dir, app_name);
    end
}
