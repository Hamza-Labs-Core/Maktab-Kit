// SPDX-License-Identifier: MPL-2.0
//! G1: Single owned-tree verification and removal implementation shared by
//! flat setup (`install/src/install.rs`), versioned setup (`install/src/versioned.rs`),
//! standalone uninstaller (`uninstaller/` -> `src/update/uninstall.rs`), and
//! in-setup removal (`setup/src/main.rs`).
//!
//! Rules enforced everywhere:
//! - Root is validated via `symlink_metadata` before touching anything (never
//!   follows symlinks or Windows directory junctions/reparse points).
//! - Manifests (`.maktab-manifest`, `maktab-manifest-v1`) record exact SHA-256
//!   digests for every installer-shipped regular file.
//! - Only files that are listed in the manifest AND match their SHA-256 digest
//!   (or explicit legacy pre-manifest known files/paths when `require_manifest`
//!   is `false` and no manifest exists) are ever deleted.
//! - Unknown files, user-modified manifest files, symlinks/junctions, and
//!   unknown subdirectories are ALWAYS preserved untouched and reported in
//!   [`OwnedTreeOutcome::kept`].
//! - Directories are removed ONLY bottom-up via `fs::remove_dir` once empty
//!   (NEVER `fs::remove_dir_all`).

use crate::update::{
    closing, fs_ops,
    install_paths::{SETTLE_DELAY, SETTLE_RETRIES, plain},
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

/// Manifest file written inside every managed installation directory.
pub const INSTALL_MANIFEST: &str = ".maktab-manifest";
/// Version header line for `.maktab-manifest`.
pub const INSTALL_MANIFEST_HEADER: &str = "maktab-manifest-v1";
/// Default maximum size of `.maktab-manifest` (1 MiB).
pub const DEFAULT_MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
/// Default maximum directory recursion depth.
pub const DEFAULT_MAX_DEPTH: usize = 16;
/// Default maximum number of entries scanned in one owned tree.
pub const DEFAULT_MAX_ENTRIES: usize = 8192;

const PATIENCE: u32 = if cfg!(test) { 12 } else { SETTLE_RETRIES };

/// Policy controlling [`remove_owned_tree`].
#[derive(Clone, Debug)]
pub struct OwnedTreePolicy {
    /// File names in the root directory to skip (e.g. `BareedUninstall.exe`
    /// while the uninstaller is still preparing to park itself).
    pub skip_names: Vec<String>,
    /// Legacy pre-manifest known file names in the root directory (only used
    /// when `require_manifest == false` and no `.maktab-manifest` is present).
    pub legacy_known_files: Vec<String>,
    /// Legacy pre-manifest known nested paths **relative to the tree root**
    /// (e.g. `Contents/MacOS/<App>`, `Contents/Resources/.<stem>-version`).
    /// Resolved once against the normalized root inside [`remove_owned_tree`]
    /// so OS path spelling differences (`/var` vs `/private/var`, `\\?\`)
    /// can never cause mismatches.
    pub legacy_known_paths: Vec<PathBuf>,
    /// Q2: Pre-manifest SHA-256 allowlist for user-editable documents shipped
    /// by older releases without `.maktab-manifest` (e.g. `readme.md`,
    /// `license.txt`, `ofl-*.txt`, `third-party-notices.txt`). Each entry is
    /// `(lowercase_rel_path, sha256_bytes)`. A file matching the name is
    /// deleted ONLY when its SHA-256 matches one of the embedded digests; any
    /// edited copy is kept and reported.
    pub legacy_known_hashes: Vec<(String, [u8; 32])>,
    /// If `true`, a directory without a valid `.maktab-manifest` is treated as
    /// unowned and every entry inside it is kept untouched.
    pub require_manifest: bool,
    /// When `require_manifest` is `true` and no manifest is present, controls
    /// whether a completely empty directory tree (zero files/links) may be
    /// pruned. Default `true` (for empty stage dirs); set `false` for extra
    /// sibling dirs like `providers` so an empty user-created folder stays.
    pub prune_empty_without_manifest: bool,
    /// Whether to remove the root directory itself via `fs::remove_dir` when
    /// it is completely empty after removing owned files.
    pub remove_root_if_empty: bool,
    /// Maximum directory recursion depth.
    pub max_depth: usize,
    /// Maximum entries scanned before fail-closing and keeping remaining entries.
    pub max_entries: usize,
    /// Maximum `.maktab-manifest` file size in bytes.
    pub max_manifest_bytes: u64,
    /// Relative paths to unlink last (in order) within a directory, e.g.
    /// `[exe_rel, marker_rel]` so that if the executable is locked by another
    /// program, the version marker stays intact and the installation remains
    /// recoverable.
    pub defer_last_paths: Vec<PathBuf>,
    /// Relative paths to our app version marker file (e.g. `.bareed-version`,
    /// `.maktab-version`, or `Contents/Resources/.bareed-version`).
    ///
    /// A version marker is ALWAYS removed (even when personal files stay) ONLY
    /// when it still matches its manifest digest OR parses as a valid single-line
    /// semver version marker ([`is_valid_version_marker`]); an edited marker
    /// containing arbitrary text (e.g. `"mine"`) is kept and reported.
    pub version_marker_paths: Vec<PathBuf>,
}

impl OwnedTreePolicy {
    /// Builds the shared relative-path pre-manifest policy for an app's
    /// install, backup, unfinished-uninstall, or stage folder on an explicit
    /// `os` layout (so Windows, Linux, and macOS policies are all testable on
    /// every OS).
    ///
    /// Note: The uninstaller executable is intentionally NOT placed in
    /// `legacy_known_files` (missing manifest is no proof; only the running
    /// image or a manifest digest proves uninstaller ownership), and version
    /// markers are tracked in [`Self::version_marker_paths`] so edited markers
    /// are never deleted by name alone.
    pub fn for_app_paths_on(
        paths: &crate::update::install_paths::AppPaths,
        os: crate::update::install_paths::OsLayout,
        _uninstaller_name: &str,
        extra_known_files: &[String],
        include_stage_app: bool,
    ) -> Self {
        let mut legacy_known_files = vec![
            format!("{}.exe", paths.app_name),
            paths.app_name.clone(),
            paths.stem.clone(),
        ];
        legacy_known_files.extend(extra_known_files.iter().cloned());

        let rel_exe = paths.executable_for(Path::new(""), os);
        let rel_marker = paths.marker_for(Path::new(""), os);
        let mut legacy_known_paths = vec![rel_exe.clone()];
        let mut version_marker_paths = vec![rel_marker.clone()];
        if include_stage_app {
            legacy_known_paths.push(Path::new("app").join(&rel_exe));
            version_marker_paths.push(Path::new("app").join(&rel_marker));
        }

        Self {
            legacy_known_files,
            legacy_known_paths,
            defer_last_paths: vec![rel_exe, rel_marker],
            version_marker_paths,
            ..Self::default()
        }
    }

    /// Q2: Appends `(lowercase_rel_path, sha256_hex)` entries to
    /// [`Self::legacy_known_hashes`], ignoring malformed hex entries.
    pub fn add_legacy_known_hashes_hex<'a>(
        &mut self,
        entries: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) {
        for (rel, hex) in entries {
            if let (Some(norm), Some(digest)) =
                (normalize_manifest_rel(rel), decode_sha256_hex(hex))
            {
                self.legacy_known_hashes.push((norm, digest));
            }
        }
    }

    /// Builds the shared relative-path pre-manifest policy for the current OS.
    pub fn for_app_paths(
        paths: &crate::update::install_paths::AppPaths,
        uninstaller_name: &str,
        extra_known_files: &[String],
        include_stage_app: bool,
    ) -> Self {
        Self::for_app_paths_on(
            paths,
            crate::update::install_paths::OsLayout::CURRENT,
            uninstaller_name,
            extra_known_files,
            include_stage_app,
        )
    }
}

impl Default for OwnedTreePolicy {
    fn default() -> Self {
        Self {
            skip_names: Vec::new(),
            legacy_known_files: Vec::new(),
            legacy_known_paths: Vec::new(),
            legacy_known_hashes: Vec::new(),
            require_manifest: false,
            prune_empty_without_manifest: false,
            remove_root_if_empty: true,
            max_depth: DEFAULT_MAX_DEPTH,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_manifest_bytes: DEFAULT_MAX_MANIFEST_BYTES,
            defer_last_paths: Vec::new(),
            version_marker_paths: Vec::new(),
        }
    }
}

/// Result of [`remove_owned_tree`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnedTreeOutcome {
    /// Number of owned, unchanged files removed.
    pub removed_files: usize,
    /// Every unknown file, user-modified manifest file, symlink/junction, or
    /// unowned entry preserved untouched.
    pub kept: Vec<PathBuf>,
}

/// Fatal I/O or root-validation error from [`remove_owned_tree`].
#[derive(Debug)]
pub enum OwnedTreeError {
    /// The root path is a symlink, directory junction, or non-directory.
    UnsafeRoot(PathBuf),
    /// An I/O error occurred while inspecting or removing a specific owned path.
    /// `removed_files` reports how many files had already been removed before
    /// the error (0 means the directory is still completely untouched).
    Io {
        path: PathBuf,
        source: io::Error,
        removed_files: usize,
    },
}

impl std::fmt::Display for OwnedTreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OwnedTreeError::UnsafeRoot(p) => {
                write!(
                    f,
                    "Refusing to remove {}: path is a link or not a directory.",
                    p.display()
                )
            }
            OwnedTreeError::Io { path, source, .. } => write!(f, "{}: {source}", path.display()),
        }
    }
}

impl std::error::Error for OwnedTreeError {}

/// Returns `true` if `meta` represents a symlink or Windows reparse point.
pub fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    let reparse = {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    };
    #[cfg(not(windows))]
    let reparse = false;
    meta.file_type().is_symlink() || reparse
}

/// Normalizes a root path so trailing separators or `.` components cannot
/// cause `symlink_metadata` to dereference a symlink at the root itself.
pub fn normalize_root_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

/// Computes the SHA-256 digest of `data`.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

/// Computes the streaming SHA-256 digest of a plain regular file without
/// following symlinks.
pub fn sha256_regular_file(path: &Path) -> io::Result<[u8; 32]> {
    let meta = fs::symlink_metadata(path)?;
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a plain regular file",
        ));
    }
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

/// Import Bareed 0.6.61's receipt only for files also shipped in the new
/// payload. The receipt checksum detects damage, not authorship. Never let
/// receipt text nominate an arbitrary file for deletion.
pub fn bareed_receipt(
    old: &Path,
    new: &Path,
    exe: &str,
    policy: &mut OwnedTreePolicy,
) -> Option<(PathBuf, [u8; 32])> {
    apply_bareed_receipt(old, Some(new), exe, policy)
}

pub(crate) fn apply_bareed_receipt(
    old: &Path,
    new: Option<&Path>,
    exe: &str,
    policy: &mut OwnedTreePolicy,
) -> Option<(PathBuf, [u8; 32])> {
    if !matches!(exe, "Bareed" | "Bareed.exe")
        || fs::symlink_metadata(old.join(INSTALL_MANIFEST)).is_ok()
    {
        return None;
    }
    let hash = sha256_regular_file(&old.join(exe)).ok()?;
    let path = old.with_file_name(format!(".bareed-files-{}", encode_sha256_hex(&hash)));
    let metadata = fs::symlink_metadata(&path);
    if matches!(&metadata, Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return None;
    }
    // Once a receipt exists, never fall back to signature or historical hashes.
    policy.legacy_known_files.clear();
    policy.legacy_known_paths.clear();
    policy.legacy_known_hashes.clear();
    let meta = metadata.ok()?;
    if !meta.is_file() || is_symlink_or_reparse(&meta) || meta.len() > 65536 {
        return None;
    }
    let mut opts = fs::File::options();
    opts.read(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        &mut opts,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    );
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let mut text = String::new();
    opts.open(&path)
        .ok()?
        .take(65537)
        .read_to_string(&mut text)
        .ok()?;
    let (checksum, body) = text.split_once('\n')?;
    if text.len() > 65536
        || !body.ends_with(';')
        || decode_sha256_hex(checksum)? != sha256_bytes(body.as_bytes())
    {
        return None;
    }
    let mut files = BTreeMap::new();
    for item in body.split_terminator(';') {
        let (name, digest) = item.split_once(':')?;
        let key = normalize_manifest_rel(name)?;
        if files.insert(key, decode_sha256_hex(digest)?).is_some() {
            return None;
        }
    }
    if files.get(&normalize_manifest_rel(exe)?) != Some(&hash) {
        return None;
    }
    if let Some(new) = new {
        let payload = read_manifest(new, DEFAULT_MAX_MANIFEST_BYTES).ok()??;
        files.retain(|name, _| payload.contains_key(name));
    } else {
        // Uninstall has no new payload. Only use the released Windows file list.
        files.retain(|name, _| {
            matches!(
                name.as_str(),
                "bareed.exe"
                    | "bareeduninstall.exe"
                    | "readme.md"
                    | "ofl-notosansarabic.txt"
                    | "ofl-alexandria.txt"
                    | "license.txt"
                    | "third-party-notices.txt"
            )
        });
    }
    policy.legacy_known_hashes.extend(files);
    Some((path, sha256_bytes(text.as_bytes())))
}

pub(crate) fn decode_sha256_hex(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn encode_sha256_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn normalize_manifest_rel(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return None;
    }
    let mut parts = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains(':') {
            return None;
        }
        parts.push(seg.to_ascii_lowercase());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Standard relative path to Apple's sealed bundle resource digest file.
const MACOS_CODE_RESOURCES_REL: &str = "Contents/_CodeSignature/CodeResources";

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1u32 << bits) - 1;
        }
    }
    Some(out)
}

fn unescape_xml_text(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// P6: Reads sealed SHA-256 file hashes from a macOS `.app` bundle's
/// `Contents/_CodeSignature/CodeResources` plist (`<key>files2</key>`).
///
/// Returns `Ok(None)` when `CodeResources` does not exist; returns `Err` when
/// it exists as a symlink/non-regular file, exceeds `max_bytes`, or cannot be
/// parsed cleanly.
pub fn read_macos_code_resources(
    bundle_dir: &Path,
    max_bytes: u64,
) -> Result<Option<BTreeMap<String, [u8; 32]>>, String> {
    let path = bundle_dir.join(MACOS_CODE_RESOURCES_REL);
    let meta = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        Ok(m) => m,
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "{} exceeds maximum size ({max_bytes} bytes)",
            path.display()
        ));
    }
    let xml =
        fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let files2_tag = "<key>files2</key>";
    let Some(idx) = xml.find(files2_tag) else {
        return Err(format!("{} missing <key>files2</key>", path.display()));
    };
    let rest = &xml[idx + files2_tag.len()..];
    let Some(dict_start) = rest.find("<dict>") else {
        return Err(format!("{} missing files2 <dict>", path.display()));
    };
    let mut pos = dict_start + "<dict>".len();
    let bytes = rest.as_bytes();
    let mut entries = BTreeMap::new();

    // Parse top-level key/value pairs inside `<key>files2</key><dict>...</dict>`.
    while pos < bytes.len() {
        let slice = &rest[pos..];
        let trimmed_off = slice.len() - slice.trim_start().len();
        pos += trimmed_off;
        if rest[pos..].starts_with("</dict>") {
            break;
        }
        if !rest[pos..].starts_with("<key>") {
            let Some(next_lt) = rest[pos + 1..].find('<') else {
                break;
            };
            pos += 1 + next_lt;
            continue;
        }
        let key_start = pos + "<key>".len();
        let Some(key_end_rel) = rest[key_start..].find("</key>") else {
            return Err(format!("{} has unclosed <key>", path.display()));
        };
        let key_raw = unescape_xml_text(&rest[key_start..key_start + key_end_rel]);
        pos = key_start + key_end_rel + "</key>".len();
        let ws = rest[pos..].len() - rest[pos..].trim_start().len();
        pos += ws;

        let hash_b64: Option<&str> = if rest[pos..].starts_with("<data>") {
            let ds = pos + "<data>".len();
            let Some(de) = rest[ds..].find("</data>") else {
                return Err(format!("{} has unclosed <data>", path.display()));
            };
            pos = ds + de + "</data>".len();
            Some(&rest[ds..ds + de])
        } else if rest[pos..].starts_with("<dict>") {
            // Nested entry dict: find matching `</dict>` and extract `<key>hash2</key><data>...</data>`.
            let sub_start = pos + "<dict>".len();
            let Some(sub_end) = rest[sub_start..].find("</dict>") else {
                return Err(format!("{} has unclosed nested <dict>", path.display()));
            };
            let sub = &rest[sub_start..sub_start + sub_end];
            pos = sub_start + sub_end + "</dict>".len();
            sub.find("<key>hash2</key>").and_then(|h_idx| {
                let after = &sub[h_idx + "<key>hash2</key>".len()..];
                let ds = after.find("<data>")? + "<data>".len();
                let de = after[ds..].find("</data>")?;
                Some(&after[ds..ds + de])
            })
        } else {
            None
        };

        if let Some(b64) = hash_b64 {
            let decoded = decode_base64(b64)
                .filter(|v| v.len() == 32)
                .ok_or_else(|| {
                    format!("{} has invalid base64 sha256 for {key_raw}", path.display())
                })?;
            let mut sha = [0u8; 32];
            sha.copy_from_slice(&decoded);
            if let Some(rel) = normalize_manifest_rel(&format!("Contents/{key_raw}")) {
                entries.insert(rel, sha);
            }
        }
    }

    Ok(Some(entries))
}

/// Parses `.maktab-manifest` (`maktab-manifest-v1`) inside `dir` as a map of
/// normalized lowercase relative path -> expected SHA-256 digest.
///
/// Returns `Ok(None)` when `.maktab-manifest` does not exist; returns `Err`
/// when it exists as a symlink/non-regular file, exceeds `max_bytes`, or is
/// malformed.
pub fn read_manifest(
    dir: &Path,
    max_bytes: u64,
) -> Result<Option<BTreeMap<String, [u8; 32]>>, String> {
    Ok(read_manifest_snapshot(dir, max_bytes)?.map(|snapshot| snapshot.entries))
}

struct ManifestSnapshot {
    entries: BTreeMap<String, [u8; 32]>,
    digest: [u8; 32],
}

fn read_manifest_snapshot(dir: &Path, max_bytes: u64) -> Result<Option<ManifestSnapshot>, String> {
    let path = dir.join(INSTALL_MANIFEST);
    let meta = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        Ok(m) => m,
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "{} exceeds maximum size ({max_bytes} bytes)",
            path.display()
        ));
    }
    let text =
        fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut lines = text.lines();
    if lines.next() != Some(INSTALL_MANIFEST_HEADER) {
        return Err(format!(
            "{} has invalid header (expected {INSTALL_MANIFEST_HEADER})",
            path.display()
        ));
    }
    let mut entries = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let bytes = line.as_bytes();
        if bytes.len() < 66 || bytes[64] != b' ' {
            return Err(format!("{} has malformed entry", path.display()));
        }
        let sha = decode_sha256_hex(&line[..64])
            .ok_or_else(|| format!("{} has invalid sha256 hex", path.display()))?;
        let rel = normalize_manifest_rel(&line[65..])
            .ok_or_else(|| format!("{} has unsafe relative path", path.display()))?;
        if rel == INSTALL_MANIFEST {
            return Err(format!("{} must not list itself", path.display()));
        }
        if entries.insert(rel, sha).is_some() {
            return Err(format!("{} has duplicate entry", path.display()));
        }
    }
    Ok(Some(ManifestSnapshot {
        entries,
        digest: sha256_bytes(text.as_bytes()),
    }))
}

/// Returns `true` iff `path` is a plain regular file whose entire contents
/// parse as our single-line semver version marker (`<= 64` bytes, optional
/// leading `v`, optional trailing `\r`/`\n`, no surrounding spaces or extra
/// lines). Arbitrary user text such as `"mine"` returns `false`.
pub fn is_valid_version_marker(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() || meta.len() == 0 || meta.len() > 64 {
        return false;
    }
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return false;
    };
    let line = text.trim_end_matches(['\r', '\n']);
    if line.is_empty() || line.contains(['\r', '\n']) {
        return false;
    }
    let ver = line.strip_prefix('v').unwrap_or(line);
    semver::Version::parse(ver).is_ok()
}

/// Returns the expected SHA-256 digest for `rel_name` recorded in
/// `dir/.maktab-manifest` WITHOUT reading `rel_name` itself.
///
/// Returns `None` if `.maktab-manifest` is missing, malformed, or does not
/// list `rel_name` (a missing manifest is never proof of ownership).
pub fn manifest_expected_digest(dir: &Path, rel_name: &str) -> Option<[u8; 32]> {
    let norm = normalize_root_path(dir);
    let manifest = read_manifest(&norm, DEFAULT_MAX_MANIFEST_BYTES).ok()??;
    let key = normalize_manifest_rel(rel_name)?;
    manifest.get(&key).copied()
}

/// Checks whether `rel_name` inside `dir` matches its SHA-256 entry in
/// `dir/.maktab-manifest`.
///
/// - `None` when `dir/.maktab-manifest` does not exist (pre-manifest install).
/// - `Some(true)` when `.maktab-manifest` is valid, lists `rel_name`, and the
///   plain regular file's current SHA-256 matches.
/// - `Some(false)` when `.maktab-manifest` exists but is malformed, omits
///   `rel_name`, or the file is missing/modified/non-plain.
pub fn file_matches_manifest(dir: &Path, rel_name: &str) -> Option<bool> {
    let norm = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let manifest = match read_manifest(&norm, DEFAULT_MAX_MANIFEST_BYTES) {
        Ok(Some(m)) => m,
        Ok(None) => return None,
        Err(_) => return Some(false),
    };
    let key = normalize_manifest_rel(rel_name)?;
    let Some(&expected) = manifest.get(&key) else {
        return Some(false);
    };
    let path = norm.join(rel_name);
    if !plain(&path, false) {
        return Some(false);
    }
    Some(sha256_regular_file(&path).is_ok_and(|actual| actual == expected))
}

/// Writes `.maktab-manifest` (`maktab-manifest-v1`) covering every plain
/// regular file inside `dir`. Refuses symlinks/reparse points or oversized
/// manifests.
pub fn write_manifest(dir: &Path, max_manifest_bytes: u64) -> Result<(), String> {
    let norm = normalize_root_path(dir);
    let meta = fs::symlink_metadata(&norm)
        .map_err(|e| format!("cannot inspect {}: {e}", norm.display()))?;
    if is_symlink_or_reparse(&meta) || !meta.is_dir() {
        return Err(format!("{} is not a plain directory", norm.display()));
    }
    let mut records: Vec<(String, String)> = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(norm.clone(), 0)];
    let mut count = 0usize;
    while let Some((cur, depth)) = stack.pop() {
        if depth > DEFAULT_MAX_DEPTH {
            return Err(format!("directory depth exceeds {DEFAULT_MAX_DEPTH}"));
        }
        let entries =
            fs::read_dir(&cur).map_err(|e| format!("cannot read {}: {e}", cur.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot read {}: {e}", cur.display()))?;
            count += 1;
            if count > DEFAULT_MAX_ENTRIES {
                return Err(format!("directory exceeds {DEFAULT_MAX_ENTRIES} entries"));
            }
            let path = entry.path();
            let name = entry.file_name();
            if cur == norm && name == INSTALL_MANIFEST {
                continue;
            }
            let m = fs::symlink_metadata(&path)
                .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
            if is_symlink_or_reparse(&m) {
                return Err(format!("symlink not allowed in {}", path.display()));
            }
            if m.is_dir() {
                stack.push((path, depth + 1));
            } else if m.is_file() {
                let rel = path
                    .strip_prefix(&norm)
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .replace('\\', "/");
                let digest = sha256_regular_file(&path)
                    .map_err(|e| format!("cannot hash {}: {e}", path.display()))?;
                records.push((rel, encode_sha256_hex(&digest)));
            } else {
                return Err(format!("special file not allowed: {}", path.display()));
            }
        }
    }
    records.sort_by(|a, b| a.0.cmp(&b.0));
    let mut content = String::from(INSTALL_MANIFEST_HEADER);
    content.push('\n');
    for (rel, hex) in records {
        let add = (hex.len() + 1 + rel.len() + 1) as u64;
        if (content.len() as u64).saturating_add(add) > max_manifest_bytes {
            return Err(format!(
                "manifest exceeds maximum size ({max_manifest_bytes} bytes)"
            ));
        }
        content.push_str(&hex);
        content.push(' ');
        content.push_str(&rel);
        content.push('\n');
    }
    fs_ops::write(&norm.join(INSTALL_MANIFEST), content)
        .map_err(|e| format!("cannot write manifest: {e}"))?;
    Ok(())
}

/// X1/G1: Returns `true` iff `dir` is a plain directory containing a valid,
/// complete `.maktab-manifest`, every required file in `required_rel_paths`
/// (lowercased) is listed, every listed file exists with its exact SHA-256
/// digest, and NO unknown files, modified files, symlinks, or junctions exist.
pub fn verify_complete_manifest(
    dir: &Path,
    required_rel_paths: &[&str],
    max_depth: usize,
    max_entries: usize,
    max_manifest_bytes: u64,
) -> bool {
    let norm = normalize_root_path(dir);
    let Ok(meta) = fs::symlink_metadata(&norm) else {
        return false;
    };
    if is_symlink_or_reparse(&meta) || !meta.is_dir() {
        return false;
    }
    let Ok(Some(manifest)) = read_manifest(&norm, max_manifest_bytes) else {
        return false;
    };
    if manifest.is_empty() {
        return false;
    }
    for req in required_rel_paths {
        let key = req.replace('\\', "/").to_ascii_lowercase();
        if !manifest.contains_key(&key) {
            return false;
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut stack = vec![(norm.clone(), 0usize)];
    let mut count = 0usize;
    while let Some((cur, depth)) = stack.pop() {
        if depth > max_depth {
            return false;
        }
        let Ok(entries) = fs::read_dir(&cur) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            count += 1;
            if count > max_entries {
                return false;
            }
            let path = entry.path();
            let Ok(m) = fs::symlink_metadata(&path) else {
                return false;
            };
            if is_symlink_or_reparse(&m) {
                return false;
            }
            if m.is_dir() {
                // Reject any unrelated subdirectory (including empty folders)
                // that is not a parent of any manifest-listed file.
                let Ok(rel) = path.strip_prefix(&norm) else {
                    return false;
                };
                let prefix = format!(
                    "{}/",
                    rel.to_string_lossy()
                        .replace('\\', "/")
                        .to_ascii_lowercase()
                );
                if !manifest.keys().any(|k| k.starts_with(&prefix)) {
                    return false;
                }
                stack.push((path, depth + 1));
            } else if m.is_file() {
                if cur == norm && entry.file_name() == INSTALL_MANIFEST {
                    continue;
                }
                let Ok(rel) = path.strip_prefix(&norm) else {
                    return false;
                };
                let Some(key) = normalize_manifest_rel(&rel.to_string_lossy()) else {
                    return false;
                };
                let Some(expected) = manifest.get(&key) else {
                    return false;
                };
                let Ok(actual) = sha256_regular_file(&path) else {
                    return false;
                };
                if &actual != expected {
                    return false;
                }
                seen.insert(key);
            } else {
                return false;
            }
        }
    }
    seen.len() == manifest.len()
}

pub(crate) fn patient<T>(mut step: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut tries = 0;
    loop {
        match step() {
            Err(e) if tries < PATIENCE && closing::busy(&e) => {
                tries += 1;
                fs_ops::sleep_retry(SETTLE_DELAY);
            }
            other => return other,
        }
    }
}

/// Outcome of [`park_verify_and_finalize`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedParkRemove {
    /// Target path was already absent (`NotFound`).
    AlreadyGone,
    /// Target was parked by rename, verified on the parked copy against the
    /// expected digest / predicate, and finalized (returning any deferred path
    /// left for post-exit cleanup).
    Removed(Option<PathBuf>),
    /// Target was not a plain regular file or its parked copy failed digest /
    /// predicate verification; the file was restored to its original path
    /// untouched so the caller keeps and reports it.
    Kept,
}

fn park_token() -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    let mut out = String::with_capacity(16);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// THE single TOCTOU-safe verified file removal helper shared by `owned_tree`,
/// `uninstall::finish`, and verified directory cleanup:
///
/// 1. Refuses symlinks / reparse points / non-regular files via `symlink_metadata`.
/// 2. Atomically parks `path` out of harm's way via `park_fn` (rename).
/// 3. Verifies the **parked** copy is a plain regular file, matches
///    `expected_sha256` (when `Some`), and satisfies `extra_verify`.
/// 4. If verification fails on the parked copy, atomically restores it to
///    `path`, cleans up the parking dir via `unpark_dir`, and returns
///    `Ok(VerifiedParkRemove::Kept)`.
/// 5. If verification succeeds, runs `finalize(&parked)` (restoring `parked`
///    to `path` if `finalize` fails before unlinking).
pub fn park_verify_and_finalize(
    path: &Path,
    expected_sha256: Option<[u8; 32]>,
    extra_verify: impl FnOnce(&Path) -> bool,
    park_fn: impl FnOnce(&Path) -> io::Result<PathBuf>,
    unpark_dir: impl FnOnce(&Path),
    finalize: impl FnOnce(&Path) -> Result<Option<PathBuf>, (PathBuf, io::Error)>,
) -> Result<VerifiedParkRemove, (PathBuf, io::Error)> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(VerifiedParkRemove::AlreadyGone);
        }
        Err(e) => return Err((path.to_owned(), e)),
        Ok(m) => m,
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return Ok(VerifiedParkRemove::Kept);
    }

    let parked = match park_fn(path) {
        Ok(p) => p,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(VerifiedParkRemove::AlreadyGone);
        }
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(VerifiedParkRemove::Kept),
        Err(e) => return Err((path.to_owned(), e)),
    };

    let restore = |parked: &Path| {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir(parent);
        }
        if patient(|| fs_ops::rename(parked, path)).is_ok() {
            unpark_dir(parked);
        }
    };

    let parked_ok = match fs::symlink_metadata(&parked) {
        Ok(m) if !is_symlink_or_reparse(&m) && m.is_file() => {
            let sha_ok = match expected_sha256 {
                Some(expected) => sha256_regular_file(&parked).is_ok_and(|a| a == expected),
                None => true,
            };
            sha_ok && extra_verify(&parked)
        }
        _ => false,
    };

    if !parked_ok {
        restore(&parked);
        return Ok(VerifiedParkRemove::Kept);
    }

    match finalize(&parked) {
        Ok(deferred) => Ok(VerifiedParkRemove::Removed(deferred)),
        Err(err) => {
            if fs::symlink_metadata(&parked).is_ok() {
                restore(&parked);
            }
            Err(err)
        }
    }
}

fn unlink_verified_regular_file(
    path: &Path,
    expected_sha256: Option<[u8; 32]>,
    extra_verify: impl Fn(&Path) -> bool,
) -> Result<bool, (PathBuf, io::Error)> {
    // Non-destructive fast pre-check: if the file is readable right now and
    // already fails verification (e.g. a user-edited file that may also be open
    // in another app), keep it without transiently renaming it. Never swallow
    // I/O errors such as SharingViolation so locked owned files still surface.
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err((path.to_owned(), e)),
        Ok(m) => m,
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return Ok(false);
    }
    if let Some(expected) = expected_sha256
        && let Ok(actual) = sha256_regular_file(path)
        && actual != expected
    {
        return Ok(false);
    }
    let Some(parent) = path.parent() else {
        return Ok(false);
    };
    let Some(digest) = expected_sha256.or_else(|| sha256_regular_file(path).ok()) else {
        return Ok(false);
    };
    let park_dest = parent.join(format!(".maktab-rm-{}", park_token()));
    match park_verify_and_finalize(
        path,
        expected_sha256,
        |p| extra_verify(p),
        |src| {
            patient(|| fs_ops::rename_verified(src, &park_dest, digest))?;
            Ok(park_dest.clone())
        },
        |_| {},
        |parked| match patient(|| fs_ops::remove_verified(parked, digest)) {
            Ok(()) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err((path.to_owned(), e)),
        },
    )? {
        VerifiedParkRemove::AlreadyGone | VerifiedParkRemove::Removed(_) => Ok(true),
        VerifiedParkRemove::Kept => Ok(false),
    }
}

/// Q4: Reads Apple's embedded SHA-256 `CS_CodeDirectory` (`0xfade0c02`) from
/// `Contents/MacOS/<App>` (works on Windows, Linux, and macOS without spawning
/// external tools), returning `(info_plist_sha256, code_resources_sha256)`.
fn read_macho_code_directory_hashes(exe_path: &Path) -> Option<([u8; 32], [u8; 32])> {
    let meta = fs::symlink_metadata(exe_path).ok()?;
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return None;
    }
    // `LC_CODE_SIGNATURE` resides at the tail of a Mach-O image; read the tail
    // up to 1 MiB (or the whole file if smaller).
    let len = meta.len();
    let read_len = len.min(1024 * 1024) as usize;
    let mut file = fs::File::open(exe_path).ok()?;
    if len > read_len as u64 {
        use std::io::Seek;
        let _ = file.seek(io::SeekFrom::End(-(read_len as i64)));
    }
    let mut buf = vec![0u8; read_len];
    file.read_exact(&mut buf).ok()?;

    const CS_MAGIC_CODEDIRECTORY: [u8; 4] = [0xfa, 0xde, 0x0c, 0x02];
    let mut pos = 0usize;
    while pos + 44 <= buf.len() {
        if buf[pos..pos + 4] == CS_MAGIC_CODEDIRECTORY {
            let blob_len = u32::from_be_bytes(buf[pos + 4..pos + 8].try_into().ok()?) as usize;
            let hash_offset = u32::from_be_bytes(buf[pos + 16..pos + 20].try_into().ok()?) as usize;
            let n_special = u32::from_be_bytes(buf[pos + 24..pos + 28].try_into().ok()?) as usize;
            let hash_size = buf[pos + 36] as usize;
            let hash_type = buf[pos + 37];
            if blob_len >= 44
                && pos + blob_len <= buf.len()
                && hash_type == 2
                && hash_size == 32
                && n_special >= 3
                && hash_offset >= 3 * 32
                && hash_offset <= blob_len
            {
                let info_start = pos + hash_offset - 32;
                let cr_start = pos + hash_offset - 3 * 32;
                let mut info_hash = [0u8; 32];
                let mut cr_hash = [0u8; 32];
                info_hash.copy_from_slice(&buf[info_start..info_start + 32]);
                cr_hash.copy_from_slice(&buf[cr_start..cr_start + 32]);
                if info_hash != [0u8; 32] && cr_hash != [0u8; 32] {
                    return Some((info_hash, cr_hash));
                }
            }
        }
        pos += 1;
    }
    None
}

/// Q4: Atomic whole-bundle verification & removal for macOS `.app` bundles.
///
/// Pass 1 (READ-ONLY — zero files deleted):
/// - Verifies every entry inside the bundle is a plain file/dir (no symlinks/
///   reparse points, no depth/entry limit overflow).
/// - Verifies `Contents/Info.plist` against a cryptographic SHA-256 digest
///   (Mach-O `CS_CodeDirectory` slot `-2`, `CodeResources` `files2`, or
///   `policy.legacy_known_hashes`). If `Info.plist` is modified or has no
///   hash proof at all, keeps the ENTIRE bundle untouched!
/// - If Mach-O `CS_CodeDirectory` is present, verifies `CodeResources` SHA-256
///   against slot `-3`.
/// - Verifies EVERY file listed in `CodeResources` `files2` is present and
///   matches its exact SHA-256.
/// - Rejects ANY extra/unknown file anywhere in the bundle.
///
/// Pass 2 (ONLY if Pass 1 succeeded 100%):
/// - Removes all verified files (deferring main executable & `CodeResources`
///   to last) and removes empty directories bottom-up.
fn remove_macos_bundle_atomic(
    norm: &Path,
    policy: &OwnedTreePolicy,
    cr_manifest: &BTreeMap<String, [u8; 32]>,
    legacy_abs: &[PathBuf],
) -> Result<OwnedTreeOutcome, OwnedTreeError> {
    // Pass 1: collect all regular files & dirs under `norm` without modifying disk.
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(norm.to_path_buf(), 0)];
    let mut visited = 0usize;

    while let Some((cur, depth)) = stack.pop() {
        if depth > policy.max_depth {
            return Ok(OwnedTreeOutcome {
                removed_files: 0,
                kept: vec![norm.to_path_buf()],
            });
        }
        let rd = fs::read_dir(&cur).map_err(|e| OwnedTreeError::Io {
            path: cur.clone(),
            source: e,
            removed_files: 0,
        })?;
        let mut entries = Vec::new();
        for item in rd {
            let item = item.map_err(|e| OwnedTreeError::Io {
                path: cur.clone(),
                source: e,
                removed_files: 0,
            })?;
            visited += 1;
            if visited > policy.max_entries {
                return Ok(OwnedTreeOutcome {
                    removed_files: 0,
                    kept: vec![norm.to_path_buf()],
                });
            }
            entries.push(item.path());
        }
        entries.sort();
        for path in entries {
            let meta = match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(OwnedTreeError::Io {
                        path,
                        source: e,
                        removed_files: 0,
                    });
                }
                Ok(m) => m,
            };
            if is_symlink_or_reparse(&meta) {
                return Ok(OwnedTreeOutcome {
                    removed_files: 0,
                    kept: vec![norm.to_path_buf()],
                });
            }
            if meta.is_dir() {
                dirs.push(path.clone());
                stack.push((path, depth + 1));
            } else if meta.is_file() {
                let Some(key) = path
                    .strip_prefix(norm)
                    .ok()
                    .and_then(|r| normalize_manifest_rel(&r.to_string_lossy()))
                else {
                    return Ok(OwnedTreeOutcome {
                        removed_files: 0,
                        kept: vec![norm.to_path_buf()],
                    });
                };
                files.push((key, path));
            } else {
                return Ok(OwnedTreeOutcome {
                    removed_files: 0,
                    kept: vec![norm.to_path_buf()],
                });
            }
        }
    }

    // Locate the bundle's main executable (`Contents/MacOS/<App>`) to inspect
    // its embedded Mach-O `CS_CodeDirectory` if present.
    let main_exe_path = files
        .iter()
        .find(|(k, p)| k.starts_with("contents/macos/") && legacy_abs.iter().any(|l| l == p))
        .map(|(_, p)| p.clone());
    let cd_hashes = main_exe_path
        .as_deref()
        .and_then(read_macho_code_directory_hashes);

    // Verify every single file present in the bundle BEFORE deleting anything!
    let mut seen_cr_keys = std::collections::BTreeSet::new();
    let mut info_plist_verified = false;
    let mut has_info_plist = false;
    for (key, path) in &files {
        if let Some(&expected_sha) = cr_manifest.get(key) {
            match sha256_regular_file(path) {
                Ok(actual) if actual == expected_sha => {
                    seen_cr_keys.insert(key.clone());
                    if key == "contents/info.plist" {
                        has_info_plist = true;
                        info_plist_verified = true;
                    }
                }
                _ => {
                    return Ok(OwnedTreeOutcome {
                        removed_files: 0,
                        kept: vec![norm.to_path_buf()],
                    });
                }
            }
        } else if key == "contents/_codesignature/coderesources" {
            if let Some((_, expected_cr)) = cd_hashes {
                match sha256_regular_file(path) {
                    Ok(actual) if actual == expected_cr => {}
                    _ => {
                        return Ok(OwnedTreeOutcome {
                            removed_files: 0,
                            kept: vec![norm.to_path_buf()],
                        });
                    }
                }
            }
        } else if key == "contents/info.plist" {
            has_info_plist = true;
            let actual = match sha256_regular_file(path) {
                Ok(h) => h,
                Err(_) => {
                    return Ok(OwnedTreeOutcome {
                        removed_files: 0,
                        kept: vec![norm.to_path_buf()],
                    });
                }
            };
            let matches_cd = cd_hashes.is_some_and(|(info_sha, _)| info_sha == actual);
            let matches_policy = policy
                .legacy_known_hashes
                .iter()
                .any(|(rel, h)| rel == "contents/info.plist" && *h == actual);
            if matches_cd || matches_policy {
                info_plist_verified = true;
            } else {
                // Q4: Info.plist is modified or unverified -> keep ENTIRE bundle!
                return Ok(OwnedTreeOutcome {
                    removed_files: 0,
                    kept: vec![norm.to_path_buf()],
                });
            }
        } else if key.starts_with("contents/macos/") && legacy_abs.iter().any(|l| l == path) {
            // Main executable of this app; allowed once Info.plist & CodeResources match.
        } else {
            // Extra / unknown file anywhere inside bundle -> keep ENTIRE bundle!
            return Ok(OwnedTreeOutcome {
                removed_files: 0,
                kept: vec![norm.to_path_buf()],
            });
        }
    }

    // Require every file listed in `CodeResources` `files2` to be present, and
    // if `Info.plist` exists it must have passed cryptographic verification.
    if seen_cr_keys.len() != cr_manifest.len() || (has_info_plist && !info_plist_verified) {
        return Ok(OwnedTreeOutcome {
            removed_files: 0,
            kept: vec![norm.to_path_buf()],
        });
    }

    // Pass 2: 100% of the bundle is verified pristine & owned — remove atomically
    // (deferring main executable and CodeResources until last).
    files.sort_by_key(|(k, p)| {
        if k == "contents/_codesignature/coderesources" {
            2u8
        } else if main_exe_path.as_ref() == Some(p) {
            1u8
        } else {
            0u8
        }
    });
    let mut outcome = OwnedTreeOutcome::default();
    for (key, path) in files {
        let expected_sha = cr_manifest.get(&key).copied();
        match unlink_verified_regular_file(&path, expected_sha, |_| true) {
            Ok(true) => outcome.removed_files += 1,
            Ok(false) => {
                outcome.kept.push(path);
                return Ok(outcome);
            }
            Err((p, e)) => {
                return Err(OwnedTreeError::Io {
                    path: p,
                    source: e,
                    removed_files: outcome.removed_files,
                });
            }
        }
    }
    // Remove empty subdirectories deepest-first.
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for d in dirs {
        if let Err(e) = patient(|| fs_ops::remove_dir(&d))
            && e.kind() != io::ErrorKind::NotFound
            && e.kind() != io::ErrorKind::DirectoryNotEmpty
        {
            return Err(OwnedTreeError::Io {
                path: d,
                source: e,
                removed_files: outcome.removed_files,
            });
        }
    }
    if policy.remove_root_if_empty
        && let Err(e) = patient(|| fs_ops::remove_dir(norm))
        && e.kind() != io::ErrorKind::NotFound
        && e.kind() != io::ErrorKind::DirectoryNotEmpty
    {
        return Err(OwnedTreeError::Io {
            path: norm.to_path_buf(),
            source: e,
            removed_files: outcome.removed_files,
        });
    }
    Ok(outcome)
}

/// Q1: THE single stage-wrapper cleanup function shared by `install/src/versioned.rs`
/// and `src/update/uninstall.rs`.
///
/// Inspects `stage_dir` as a wrapper holding `ready` and `<payload_subdir>/`
/// (e.g. `app/`):
/// - Validates `stage_dir` is a plain directory (refuses links/junctions).
/// - Unlinks the known `ready` marker file if plain.
/// - Cleans `stage_dir/<payload_subdir>` at its REAL payload root via
///   [`remove_owned_tree`], so nested `app/.maktab-manifest` or macOS
///   `app/Contents/_CodeSignature/CodeResources` is verified (keeping any
///   edited or unknown file + keeping the manifest per N1).
/// - Keeps and reports any unknown file/folder directly in `stage_dir`.
/// - Removes `stage_dir` via `fs_ops::remove_dir` ONLY if empty.
pub fn clean_stage_dir(
    stage_dir: &Path,
    payload_subdir: &str,
    policy: &OwnedTreePolicy,
) -> Result<OwnedTreeOutcome, OwnedTreeError> {
    let norm = normalize_root_path(stage_dir);
    let meta = match fs::symlink_metadata(&norm) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(OwnedTreeOutcome::default()),
        Err(e) => {
            return Err(OwnedTreeError::Io {
                path: norm,
                source: e,
                removed_files: 0,
            });
        }
        Ok(m) => m,
    };
    if is_symlink_or_reparse(&meta) || !meta.is_dir() {
        return Err(OwnedTreeError::UnsafeRoot(norm));
    }

    let mut outcome = OwnedTreeOutcome::default();
    let rd = fs::read_dir(&norm).map_err(|e| OwnedTreeError::Io {
        path: norm.clone(),
        source: e,
        removed_files: 0,
    })?;
    let mut entries = Vec::new();
    for item in rd {
        let item = item.map_err(|e| OwnedTreeError::Io {
            path: norm.clone(),
            source: e,
            removed_files: 0,
        })?;
        entries.push(item.path());
    }
    entries.sort();

    for path in entries {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let entry_meta = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(OwnedTreeError::Io {
                    path,
                    source: e,
                    removed_files: outcome.removed_files,
                });
            }
            Ok(m) => m,
        };
        if is_symlink_or_reparse(&entry_meta) {
            outcome.kept.push(path);
            continue;
        }
        if name == "ready" && entry_meta.is_file() && entry_meta.len() == 0 {
            match unlink_verified_regular_file(&path, Some(sha256_bytes(b"")), |_| true) {
                Ok(true) => outcome.removed_files += 1,
                Ok(false) => outcome.kept.push(path),
                Err((p, e)) => {
                    return Err(OwnedTreeError::Io {
                        path: p,
                        source: e,
                        removed_files: outcome.removed_files,
                    });
                }
            }
        } else if !payload_subdir.is_empty()
            && name.eq_ignore_ascii_case(payload_subdir)
            && entry_meta.is_dir()
        {
            match remove_owned_tree(&path, policy) {
                Ok(sub) => {
                    outcome.removed_files += sub.removed_files;
                    outcome.kept.extend(sub.kept);
                }
                Err(OwnedTreeError::UnsafeRoot(p)) => outcome.kept.push(p),
                Err(OwnedTreeError::Io {
                    path: p,
                    source: e,
                    removed_files,
                }) => {
                    return Err(OwnedTreeError::Io {
                        path: p,
                        source: e,
                        removed_files: outcome.removed_files + removed_files,
                    });
                }
            }
        } else {
            outcome.kept.push(path);
        }
    }

    if outcome.kept.is_empty()
        && outcome.removed_files > 0
        && let Err(e) = patient(|| fs_ops::remove_dir(&norm))
        && e.kind() != io::ErrorKind::NotFound
        && e.kind() != io::ErrorKind::DirectoryNotEmpty
    {
        return Err(OwnedTreeError::Io {
            path: norm,
            source: e,
            removed_files: outcome.removed_files,
        });
    }
    outcome.kept.sort();
    outcome.kept.dedup();
    Ok(outcome)
}

/// G1: The single owned-tree removal routine for all Maktab install locations
/// (app folders, backups, previous folders, stage folders, unfinished-uninstall
/// folders, and extra managed directories).
///
/// - Validates `dir` via `symlink_metadata` (refuses symlinks/junctions).
/// - If a valid `.maktab-manifest` is present: deletes ONLY listed regular
///   files whose SHA-256 still matches the manifest (keeping & reporting any
///   unknown file, user-modified file, or link).
/// - If NO manifest is present (and `policy.require_manifest == false`):
///   deletes ONLY files matching `policy.legacy_known_files` /
///   `policy.legacy_known_paths` (keeping & reporting everything else).
/// - If `policy.require_manifest == true` and manifest is missing/corrupt:
///   deletes NOTHING and reports the directory in `outcome.kept`.
/// - Removes directories ONLY bottom-up via `fs::remove_dir` once empty.
pub fn remove_owned_tree(
    dir: &Path,
    policy: &OwnedTreePolicy,
) -> Result<OwnedTreeOutcome, OwnedTreeError> {
    let norm = normalize_root_path(dir);
    let root_meta = match fs::symlink_metadata(&norm) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(OwnedTreeOutcome::default()),
        Err(e) => {
            return Err(OwnedTreeError::Io {
                path: norm,
                source: e,
                removed_files: 0,
            });
        }
        Ok(m) => m,
    };
    if is_symlink_or_reparse(&root_meta) || !root_meta.is_dir() {
        return Err(OwnedTreeError::UnsafeRoot(norm));
    }

    // P6: For signed macOS `.app` bundles, NEVER expect `.maktab-manifest`
    // inside the bundle (which would break Apple codesign seal). Instead, read
    // sealed SHA-256 hashes directly from `Contents/_CodeSignature/CodeResources`
    // (`files2`), handling the 3 un-listed macOS seal files (`Contents/Info.plist`,
    // `Contents/MacOS/<App>`, and `Contents/_CodeSignature/CodeResources`)
    // explicitly, and keeping `CodeResources` intact if ANY file stays (N1).
    let mut from_code_resources = false;
    let manifest = match read_manifest(&norm, policy.max_manifest_bytes) {
        Ok(Some(m)) => Some(m),
        Ok(None) => match read_macos_code_resources(&norm, policy.max_manifest_bytes) {
            Ok(Some(cr)) => {
                from_code_resources = true;
                Some(cr)
            }
            Ok(None) => None,
            Err(_) => {
                return Ok(OwnedTreeOutcome {
                    removed_files: 0,
                    kept: vec![norm],
                });
            }
        },
        Err(_) => {
            // Corrupt/unreadable manifest: keep the whole folder untouched!
            return Ok(OwnedTreeOutcome {
                removed_files: 0,
                kept: vec![norm],
            });
        }
    };

    if policy.require_manifest && manifest.is_none() {
        // An empty directory tree (only empty plain subdirectories, zero files
        // or links — e.g. a crashed stage dir before files were written) can
        // be pruned cleanly when `prune_empty_without_manifest` is enabled;
        // anything else is kept untouched!
        if policy.prune_empty_without_manifest
            && prune_if_only_empty_dirs(&norm, policy.remove_root_if_empty, 0, policy.max_depth)?
        {
            return Ok(OwnedTreeOutcome::default());
        }
        return Ok(OwnedTreeOutcome {
            removed_files: 0,
            kept: vec![norm],
        });
    }

    let mut outcome = OwnedTreeOutcome::default();
    let mut visited = 0usize;
    let resolve_rel = |p: &Path| -> Option<PathBuf> {
        if p.is_absolute()
            || p.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return None;
        }
        Some(norm.join(p))
    };
    let legacy_abs: Vec<PathBuf> = policy
        .legacy_known_paths
        .iter()
        .filter_map(|p| resolve_rel(p))
        .collect();
    let defer_abs: Vec<PathBuf> = policy
        .defer_last_paths
        .iter()
        .filter_map(|p| resolve_rel(p))
        .collect();
    let version_marker_abs: Vec<PathBuf> = policy
        .version_marker_paths
        .iter()
        .filter_map(|p| resolve_rel(p))
        .collect();

    // Q4: Treat macOS `.app` bundles (`from_code_resources == true`) as ONE
    // atomic unit: verify EVERY file (including `Info.plist` SHA-256 and zero
    // extra/unknown files) BEFORE removing anything; if anything is modified,
    // extra, missing, or unverified, keep the ENTIRE bundle untouched!
    if from_code_resources && let Some(ref cr_manifest) = manifest {
        return remove_macos_bundle_atomic(&norm, policy, cr_manifest, &legacy_abs);
    }

    let mut ctx = CleanCtx {
        root: &norm,
        policy,
        manifest: manifest.as_ref(),
        legacy_abs: &legacy_abs,
        defer_abs: &defer_abs,
        version_marker_abs: &version_marker_abs,
        visited: &mut visited,
        outcome: &mut outcome,
    };

    let (root_kept_anything, _) = clean_dir_recursive(&norm, 0, &mut ctx)?;

    // N1: Keep `.maktab-manifest` whenever ANY file stays behind in `dir`
    // (`!outcome.kept.is_empty()` OR `root_kept_anything`, e.g. `skip_names`
    // holds `BareedUninstall.exe` until `finish()` verifies and removes it!),
    // so a retry after an interrupted run still sees the recorded digests.
    if manifest.is_some() && outcome.kept.is_empty() && !root_kept_anything {
        let manifest_path = norm.join(INSTALL_MANIFEST);
        if plain(&manifest_path, false) {
            match unlink_verified_regular_file(&manifest_path, None, |_| true) {
                Ok(true) => outcome.removed_files += 1,
                Ok(false) => outcome.kept.push(manifest_path),
                Err((p, e)) => {
                    return Err(OwnedTreeError::Io {
                        path: p,
                        source: e,
                        removed_files: outcome.removed_files,
                    });
                }
            }
        }
    }

    if policy.remove_root_if_empty
        && !root_kept_anything
        && outcome.kept.is_empty()
        && (manifest.is_some() || outcome.removed_files > 0)
        && let Err(e) = patient(|| fs_ops::remove_dir(&norm))
        && e.kind() != io::ErrorKind::NotFound
        && e.kind() != io::ErrorKind::DirectoryNotEmpty
    {
        return Err(OwnedTreeError::Io {
            path: norm,
            source: e,
            removed_files: outcome.removed_files,
        });
    }

    outcome.kept.sort();
    outcome.kept.dedup();
    Ok(outcome)
}

struct CleanCtx<'a> {
    root: &'a Path,
    policy: &'a OwnedTreePolicy,
    manifest: Option<&'a BTreeMap<String, [u8; 32]>>,
    legacy_abs: &'a [PathBuf],
    defer_abs: &'a [PathBuf],
    version_marker_abs: &'a [PathBuf],
    visited: &'a mut usize,
    outcome: &'a mut OwnedTreeOutcome,
}

fn clean_dir_recursive(
    cur: &Path,
    depth: usize,
    ctx: &mut CleanCtx<'_>,
) -> Result<(bool, bool), OwnedTreeError> {
    if depth > ctx.policy.max_depth {
        ctx.outcome.kept.push(cur.to_owned());
        return Ok((true, false));
    }
    let read = fs::read_dir(cur).map_err(|e| OwnedTreeError::Io {
        path: cur.to_owned(),
        source: e,
        removed_files: ctx.outcome.removed_files,
    })?;
    let mut entries = Vec::new();
    for item in read {
        let item = item.map_err(|e| OwnedTreeError::Io {
            path: cur.to_owned(),
            source: e,
            removed_files: ctx.outcome.removed_files,
        })?;
        *ctx.visited += 1;
        if *ctx.visited > ctx.policy.max_entries {
            ctx.outcome.kept.push(cur.to_owned());
            return Ok((true, false));
        }
        entries.push(item.path());
    }
    entries.sort();

    let mut kept_here = false;
    let mut removed_any = false;
    let mut deferred_files: Vec<(PathBuf, Option<[u8; 32]>, bool)> = Vec::new();

    for path in entries {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if cur == ctx.root && name.eq_ignore_ascii_case(INSTALL_MANIFEST) {
            continue;
        }
        if cur == ctx.root
            && ctx
                .policy
                .skip_names
                .iter()
                .any(|s| name.eq_ignore_ascii_case(s))
        {
            kept_here = true;
            continue;
        }
        let meta = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(OwnedTreeError::Io {
                    path,
                    source: e,
                    removed_files: ctx.outcome.removed_files,
                });
            }
            Ok(m) => m,
        };
        if is_symlink_or_reparse(&meta) {
            ctx.outcome.kept.push(path);
            kept_here = true;
            continue;
        }
        if meta.is_dir() {
            let should_descend = if let Some(m) = ctx.manifest {
                if let Ok(rel) = path.strip_prefix(ctx.root) {
                    let prefix = format!(
                        "{}/",
                        rel.to_string_lossy()
                            .replace('\\', "/")
                            .to_ascii_lowercase()
                    );
                    m.keys().any(|k| k.starts_with(&prefix))
                        || ctx
                            .version_marker_abs
                            .iter()
                            .any(|vm| vm.strip_prefix(&path).is_ok())
                } else {
                    false
                }
            } else {
                // Pre-manifest: descend ONLY into explicit legacy known paths
                // (e.g. `Contents/MacOS/<App>`), version marker parents
                // (`Contents/Resources/.<stem>-version`), or parent folders of
                // `legacy_known_hashes` entries. Stage wrappers (`app/`) go
                // through `clean_stage_dir` (Q1), NEVER legacy name matching!
                let rel_prefix = path.strip_prefix(ctx.root).ok().map(|r| {
                    format!(
                        "{}/",
                        r.to_string_lossy().replace('\\', "/").to_ascii_lowercase()
                    )
                });
                ctx.legacy_abs.iter().any(|k| k.strip_prefix(&path).is_ok())
                    || ctx
                        .version_marker_abs
                        .iter()
                        .any(|vm| vm.strip_prefix(&path).is_ok())
                    || rel_prefix.as_ref().is_some_and(|pref| {
                        ctx.policy
                            .legacy_known_hashes
                            .iter()
                            .any(|(rel, _)| rel.starts_with(pref))
                    })
            };
            if should_descend {
                let (sub_kept, sub_removed) = clean_dir_recursive(&path, depth + 1, ctx)?;
                if sub_removed {
                    removed_any = true;
                }
                // Only remove empty directories the manifest says we created, or
                // parents of files we actually removed; unrelated empty folders stay.
                let may_remove_dir = !sub_kept && (ctx.manifest.is_some() || sub_removed);
                if may_remove_dir {
                    if let Err(e) = patient(|| fs_ops::remove_dir(&path))
                        && e.kind() != io::ErrorKind::NotFound
                    {
                        if e.kind() == io::ErrorKind::DirectoryNotEmpty {
                            kept_here = true;
                        } else {
                            return Err(OwnedTreeError::Io {
                                path,
                                source: e,
                                removed_files: ctx.outcome.removed_files,
                            });
                        }
                    }
                } else {
                    if !sub_kept {
                        ctx.outcome.kept.push(path);
                    }
                    kept_here = true;
                }
            } else {
                // Unrelated directory (even if empty): never created by our
                // manifest and holds no files we removed -> keep and report.
                ctx.outcome.kept.push(path);
                kept_here = true;
            }
            continue;
        }

        if !meta.is_file() {
            ctx.outcome.kept.push(path);
            kept_here = true;
            continue;
        }

        // Plain regular file: decide ownership strictly by manifest hash (or
        // valid semver version marker / Q2 embedded release SHA-256 hashes /
        // non-editable binary legacy paths).
        let is_version_marker_path = ctx.version_marker_abs.iter().any(|vm| vm == &path);
        if is_version_marker_path {
            let manifest_match = ctx.manifest.and_then(|m| {
                let key = path
                    .strip_prefix(ctx.root)
                    .ok()
                    .and_then(|r| normalize_manifest_rel(&r.to_string_lossy()))?;
                let &expected = m.get(&key)?;
                (sha256_regular_file(&path).ok() == Some(expected)).then_some(expected)
            });
            if let Some(expected_sha) = manifest_match {
                deferred_files.push((path, Some(expected_sha), false));
            } else if is_valid_version_marker(&path) {
                deferred_files.push((path, None, true));
            } else {
                ctx.outcome.kept.push(path);
                kept_here = true;
            }
        } else if let Some(m) = ctx.manifest {
            let rel_key = path
                .strip_prefix(ctx.root)
                .ok()
                .and_then(|r| normalize_manifest_rel(&r.to_string_lossy()));
            if let Some(key) = rel_key
                && let Some(&expected_sha) = m.get(&key)
            {
                deferred_files.push((path, Some(expected_sha), false));
            } else {
                ctx.outcome.kept.push(path);
                kept_here = true;
            }
        } else {
            let rel_key = path
                .strip_prefix(ctx.root)
                .ok()
                .and_then(|r| normalize_manifest_rel(&r.to_string_lossy()));
            // Q2: An embedded release digest proves a shipped file. Otherwise
            // only a signed executable qualifies; an edited document is kept.
            let released = rel_key.as_ref().and_then(|rk| {
                let mut candidates = ctx
                    .policy
                    .legacy_known_hashes
                    .iter()
                    .filter(|(rel, _)| rel == rk)
                    .peekable();
                candidates.peek()?;
                let actual = sha256_regular_file(&path).ok()?;
                candidates.any(|(_, h)| *h == actual).then_some(actual)
            });
            let legacy_match = (cur == ctx.root
                && ctx
                    .policy
                    .legacy_known_files
                    .iter()
                    .any(|known| name.eq_ignore_ascii_case(known)))
                || ctx.legacy_abs.iter().any(|k| k == &path);
            if let Some(digest) =
                released.or_else(|| legacy_match.then(|| signed_legacy_digest(&path)).flatten())
            {
                deferred_files.push((path, Some(digest), false));
            } else {
                ctx.outcome.kept.push(path);
                kept_here = true;
            }
        }
    }

    deferred_files.sort_by_key(|(p, _, _)| {
        ctx.defer_abs
            .iter()
            .position(|d| d == p)
            .map_or((0usize, 0usize), |idx| (1usize, idx))
    });

    for (path, expected_sha, require_valid_marker) in deferred_files {
        let res = if require_valid_marker {
            unlink_verified_regular_file(&path, expected_sha, is_valid_version_marker)
        } else {
            unlink_verified_regular_file(&path, expected_sha, |_| true)
        };
        match res {
            Ok(true) => {
                ctx.outcome.removed_files += 1;
                removed_any = true;
            }
            Ok(false) => {
                ctx.outcome.kept.push(path);
                kept_here = true;
            }
            Err((p, e)) => {
                return Err(OwnedTreeError::Io {
                    path: p,
                    source: e,
                    removed_files: ctx.outcome.removed_files,
                });
            }
        }
    }

    Ok((kept_here, removed_any))
}

/// Outcome of carrying unowned personal files from an old installation folder
/// into the new version's installation folder after an update swap.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CarryOverOutcome {
    /// Destination paths in `new_dir` that were moved from `old_dir`.
    pub moved: Vec<PathBuf>,
    /// Destination paths that collided with an existing entry in `new_dir` and
    /// were placed beside it with a ` (kept)` / ` (kept N)` suffix.
    pub renamed_collisions: Vec<PathBuf>,
    /// Source paths left untouched in `old_dir` because moving them failed
    /// (e.g. a locked file).
    pub left_in_old: Vec<PathBuf>,
    /// Error descriptions for any entries that could not be moved.
    pub errors: Vec<String>,
}

/// Computes a non-colliding sibling path beside `dest` with a clear ` (kept)`
/// or ` (kept N)` suffix (preserving any file extension for regular files).
pub fn collision_free_path(dest: &Path) -> PathBuf {
    let parent = dest.parent().unwrap_or_else(|| Path::new(""));
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    // Split stem + extension while keeping leading dotfiles like `.env` whole.
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => (&name[..dot], Some(&name[dot..])),
        _ => (name.as_str(), None),
    };
    let make = |n: usize| -> PathBuf {
        let suffix = if n == 1 {
            " (kept)".to_owned()
        } else {
            format!(" (kept {n})")
        };
        let candidate_name = match ext {
            Some(e) => format!("{stem}{suffix}{e}"),
            None => format!("{stem}{suffix}"),
        };
        parent.join(candidate_name)
    };
    for n in 1usize..=10_000 {
        let cand = make(n);
        if fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }
    parent.join(format!("{name}-kept-{}", park_token()))
}

fn ensure_plain_dest_parent(new_root: &Path, rel_parent: &Path) -> io::Result<PathBuf> {
    let mut cur = new_root.to_path_buf();
    for comp in rel_parent.components() {
        let std::path::Component::Normal(part) = comp else {
            continue;
        };
        let next = cur.join(part);
        match fs::symlink_metadata(&next) {
            Ok(meta) => {
                if !is_symlink_or_reparse(&meta) && meta.is_dir() {
                    cur = next;
                } else {
                    // Existing file or symlink at parent directory path: never
                    // overwrite or traverse it; place the personal subtree in a
                    // sibling `(kept)` directory beside it.
                    let alt = collision_free_path(&next);
                    fs::create_dir(&alt)?;
                    cur = alt;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&next)?;
                cur = next;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(cur)
}

// Legacy names identify candidates only. Bind the signature check to the
// digest that will be rechecked after parking the file.
/// Call only for an exact expected executable in a pre-manifest installation.
/// A trusted suite publisher alone cannot identify a file's purpose or app.
pub fn signed_legacy_executable(path: &Path, app: &str) -> Option<[u8; 32]> {
    #[cfg(not(windows))]
    {
        let _ = (path, app);
        None
    }
    #[cfg(windows)]
    {
        use super::install_paths::{OFFICIAL_SIGNING_PUBLISHER, verify_signed_by_publisher};
        legacy_executable_with(path, app, |p| {
            verify_signed_by_publisher(p, OFFICIAL_SIGNING_PUBLISHER)
        })
    }
}

#[cfg(windows)]
fn legacy_executable_with(
    path: &Path,
    app: &str,
    verified: impl FnOnce(&Path) -> bool,
) -> Option<[u8; 32]> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    let name = path.file_name()?.to_str()?;
    if !name.eq_ignore_ascii_case(&format!("{app}.exe"))
        && !name.eq_ignore_ascii_case("uninstall.exe")
    {
        return None;
    }
    let _pins = fs_ops::pin_parents(path).ok()?;
    let file = fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || is_symlink_or_reparse(&meta)
        || !verified(path)
        || !matching_pe(path, app, name)
    {
        return None;
    }
    sha256_regular_file(path).ok()
}

#[cfg(windows)]
fn matching_pe(path: &Path, app: &str, name: &str) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetBinaryTypeW, GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
    };
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut kind = 0;
    // SCS_32BIT_BINARY and SCS_64BIT_BINARY exclude DOS and other formats.
    if unsafe { GetBinaryTypeW(wide.as_ptr(), &mut kind) } == 0 || !matches!(kind, 0 | 6) {
        return false;
    }
    let len = unsafe { GetFileVersionInfoSizeW(wide.as_ptr(), std::ptr::null_mut()) };
    if len == 0 {
        // Bareed shipped without a VERSIONINFO resource.
        return matches!(io::Error::last_os_error().raw_os_error(), Some(1812..=1815));
    }
    if len > 1024 * 1024 {
        return false;
    }
    let mut block = vec![0u32; (len as usize).div_ceil(4)];
    if unsafe { GetFileVersionInfoW(wide.as_ptr(), 0, len, block.as_mut_ptr().cast()) } == 0 {
        return false;
    }
    let query = |key: &str, bytes: bool| -> Option<&[u16]> {
        let key: Vec<_> = key.encode_utf16().chain([0]).collect();
        let mut ptr = std::ptr::null_mut();
        let mut count = 0;
        if unsafe { VerQueryValueW(block.as_ptr().cast(), key.as_ptr(), &mut ptr, &mut count) } == 0
        {
            return None;
        }
        let n = if bytes {
            count as usize / 2
        } else {
            count as usize
        };
        let offset = (ptr as usize).checked_sub(block.as_ptr() as usize)?;
        if !offset.is_multiple_of(2) || offset.checked_add(n.checked_mul(2)?)? > len as usize {
            return None;
        }
        // VerQueryValueW points into the version block kept alive by this closure.
        Some(unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), n) })
    };
    let translations = query(r"\VarFileInfo\Translation", true).unwrap_or(&[0x409, 1200]);
    if translations.is_empty() || !translations.len().is_multiple_of(2) {
        return false;
    }
    for pair in translations.as_chunks::<2>().0 {
        for (field, expected) in [("ProductName", app), ("OriginalFilename", name)] {
            let key = format!(r"\StringFileInfo\{:04x}{:04x}\{field}", pair[0], pair[1]);
            if let Some(value) = query(&key, false) {
                let value = String::from_utf16_lossy(value);
                let value = value.trim_end_matches('\0');
                if !value.is_empty() && !value.eq_ignore_ascii_case(expected) {
                    return false;
                }
            }
        }
    }
    true
}

fn signed_legacy_digest(path: &Path) -> Option<[u8; 32]> {
    signed_legacy_executable(path, path.file_stem()?.to_str()?)
}

fn is_provably_owned_file(
    old_root: &Path,
    path: &Path,
    manifest: Option<&BTreeMap<String, [u8; 32]>>,
    policy: &OwnedTreePolicy,
    legacy_abs: &[PathBuf],
    version_marker_abs: &[PathBuf],
) -> bool {
    if version_marker_abs.iter().any(|vm| vm == path) {
        if let Some(m) = manifest
            && let Some(key) = path
                .strip_prefix(old_root)
                .ok()
                .and_then(|r| normalize_manifest_rel(&r.to_string_lossy()))
            && let Some(&expected) = m.get(&key)
            && sha256_regular_file(path).ok() == Some(expected)
        {
            return true;
        }
        return is_valid_version_marker(path);
    }
    if let Some(m) = manifest {
        let Some(key) = path
            .strip_prefix(old_root)
            .ok()
            .and_then(|r| normalize_manifest_rel(&r.to_string_lossy()))
        else {
            return false;
        };
        return m
            .get(&key)
            .is_some_and(|expected| sha256_regular_file(path).ok().as_ref() == Some(expected));
    }
    let rel_key = path
        .strip_prefix(old_root)
        .ok()
        .and_then(|r| normalize_manifest_rel(&r.to_string_lossy()));
    if let Some(rk) = rel_key {
        let candidates: Vec<[u8; 32]> = policy
            .legacy_known_hashes
            .iter()
            .filter(|(rel, _)| rel == &rk)
            .map(|(_, h)| *h)
            .collect();
        // A signed executable can still prove itself below. No document can.
        if !candidates.is_empty()
            && sha256_regular_file(path).is_ok_and(|a| candidates.contains(&a))
        {
            return true;
        }
    }
    let at_root = path.parent() == Some(old_root);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    ((at_root
        && policy
            .legacy_known_files
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known)))
        || legacy_abs.iter().any(|k| k == path))
        && signed_legacy_digest(path).is_some()
}

/// Moves every entry left inside `old_dir` (after owned files were already
/// cleaned by [`remove_owned_tree`]) to the same relative path inside `new_dir`
/// via rename (never overwriting; colliding names are kept beside the new file
/// with a ` (kept)` suffix). If every entry moves cleanly, removes `old_dir`'s
/// stale `.maktab-manifest` and empty `old_dir`; if any move fails (e.g. a
/// locked file), leaves that entry and `old_dir` intact and reports them.
pub fn carry_over_unowned_entries(old_dir: &Path, new_dir: &Path) -> CarryOverOutcome {
    carry_over_unowned_entries_inner(old_dir, new_dir, None, true)
}

/// Moves ONLY entries in `old_dir` that are NOT provably owned by `policy` /
/// `old_dir/.maktab-manifest` into `new_dir` (leaving owned old binaries intact
/// inside `old_dir`, e.g. for versioned `.bareed-previous` rollback backups).
pub fn carry_over_unowned_from_backup(
    old_dir: &Path,
    new_dir: &Path,
    policy: &OwnedTreePolicy,
) -> CarryOverOutcome {
    carry_over_unowned_entries_inner(old_dir, new_dir, Some(policy), false)
}

fn carry_over_unowned_entries_inner(
    old_dir: &Path,
    new_dir: &Path,
    filter_policy: Option<&OwnedTreePolicy>,
    remove_old_dir_when_empty: bool,
) -> CarryOverOutcome {
    let mut outcome = CarryOverOutcome::default();
    let old_norm = normalize_root_path(old_dir);
    let new_norm = normalize_root_path(new_dir);
    let old_ok =
        fs::symlink_metadata(&old_norm).is_ok_and(|m| !is_symlink_or_reparse(&m) && m.is_dir());
    let new_ok =
        fs::symlink_metadata(&new_norm).is_ok_and(|m| !is_symlink_or_reparse(&m) && m.is_dir());
    if !old_ok || !new_ok {
        if old_norm.exists() {
            outcome.left_in_old.push(old_norm);
        }
        return outcome;
    }

    let manifest_path = old_norm.join(INSTALL_MANIFEST);
    // Only the exact bytes we successfully parsed can be removed as metadata.
    let (manifest, manifest_digest) = match read_manifest_snapshot(
        &old_norm,
        filter_policy.map_or(DEFAULT_MAX_MANIFEST_BYTES, |p| p.max_manifest_bytes),
    ) {
        Ok(Some(snapshot)) => (Some(snapshot.entries), Some(snapshot.digest)),
        Ok(None) => (None, None),
        // Block legacy ownership checks but carry the unrecognized file itself.
        Err(_) => (Some(BTreeMap::new()), None),
    };
    let resolve_rel = |p: &Path| -> Option<PathBuf> {
        if p.is_absolute()
            || p.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return None;
        }
        Some(old_norm.join(p))
    };
    let legacy_abs: Vec<PathBuf> = filter_policy
        .map(|p| {
            p.legacy_known_paths
                .iter()
                .filter_map(|r| resolve_rel(r))
                .collect()
        })
        .unwrap_or_default();
    let version_marker_abs: Vec<PathBuf> = filter_policy
        .map(|p| {
            p.version_marker_paths
                .iter()
                .filter_map(|r| resolve_rel(r))
                .collect()
        })
        .unwrap_or_default();

    // Collect leaf entries (files & links) and empty subdirectories to carry over.
    let mut leaf_moves: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut empty_dirs: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut visited_subdirs: Vec<PathBuf> = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(old_norm.clone(), 0)];
    let mut visited = 0usize;

    while let Some((cur, depth)) = stack.pop() {
        if depth > DEFAULT_MAX_DEPTH {
            outcome.left_in_old.push(cur);
            continue;
        }
        let entries = match fs::read_dir(&cur) {
            Ok(rd) => rd,
            Err(e) => {
                outcome
                    .errors
                    .push(format!("Could not read {}: {e}", cur.display()));
                outcome.left_in_old.push(cur);
                continue;
            }
        };
        let mut child_paths = Vec::new();
        for item in entries {
            match item {
                Ok(e) => {
                    visited += 1;
                    if visited > DEFAULT_MAX_ENTRIES {
                        outcome.left_in_old.push(cur.clone());
                        break;
                    }
                    child_paths.push(e.path());
                }
                Err(e) => {
                    outcome
                        .errors
                        .push(format!("Could not read entry in {}: {e}", cur.display()));
                    outcome.left_in_old.push(cur.clone());
                }
            }
        }
        child_paths.sort();

        if child_paths.is_empty() && cur != old_norm {
            let is_owned_empty_dir = manifest.as_ref().is_some_and(|m| {
                cur.strip_prefix(&old_norm).ok().is_some_and(|rel| {
                    let prefix = format!(
                        "{}/",
                        rel.to_string_lossy()
                            .replace('\\', "/")
                            .to_ascii_lowercase()
                    );
                    m.keys().any(|k| k.starts_with(&prefix))
                })
            });
            if !is_owned_empty_dir && let Ok(rel) = cur.strip_prefix(&old_norm) {
                empty_dirs.push((rel.to_path_buf(), cur));
            }
            continue;
        }

        for path in child_paths {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if cur == old_norm && name == INSTALL_MANIFEST && manifest_digest.is_some() {
                continue;
            }
            let meta = match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    outcome
                        .errors
                        .push(format!("Could not inspect {}: {e}", path.display()));
                    outcome.left_in_old.push(path);
                    continue;
                }
                Ok(m) => m,
            };
            if is_symlink_or_reparse(&meta) {
                if let Ok(rel) = path.strip_prefix(&old_norm) {
                    leaf_moves.push((rel.to_path_buf(), path));
                }
                continue;
            }
            if meta.is_dir() {
                // Move an unrelated subtree as a unit. Never enumerate its
                // contents or resolve junctions below it.
                let rel = path.strip_prefix(&old_norm).unwrap();
                let prefix = format!(
                    "{}/",
                    rel.to_string_lossy()
                        .replace('\\', "/")
                        .to_ascii_lowercase()
                );
                let tracked = filter_policy.is_some()
                    && manifest
                        .as_ref()
                        .is_some_and(|m| m.keys().any(|k| k.starts_with(&prefix)));
                let vacant = cur == old_norm
                    && matches!(fs::symlink_metadata(new_norm.join(rel)), Err(e) if e.kind() == io::ErrorKind::NotFound);
                if !tracked && vacant {
                    leaf_moves.push((rel.to_owned(), path));
                } else {
                    visited_subdirs.push(path.clone());
                    stack.push((path, depth + 1));
                }
            } else if meta.is_file() {
                if let Some(pol) = filter_policy
                    && is_provably_owned_file(
                        &old_norm,
                        &path,
                        manifest.as_ref(),
                        pol,
                        &legacy_abs,
                        &version_marker_abs,
                    )
                {
                    continue;
                }
                if let Ok(rel) = path.strip_prefix(&old_norm) {
                    leaf_moves.push((rel.to_path_buf(), path));
                }
            } else {
                outcome.left_in_old.push(path);
            }
        }
    }

    // Move every personal file or link (never overwriting; suffix on collision).
    for (rel, src) in leaf_moves {
        let parent_dir = match rel.parent() {
            Some(p) if !p.as_os_str().is_empty() => match ensure_plain_dest_parent(&new_norm, p) {
                Ok(dir) => dir,
                Err(e) => {
                    outcome.errors.push(format!(
                        "Could not prepare folder for {}: {e}",
                        src.display()
                    ));
                    outcome.left_in_old.push(src);
                    continue;
                }
            },
            _ => new_norm.clone(),
        };
        let Some(leaf_name) = rel.file_name() else {
            outcome.left_in_old.push(src);
            continue;
        };
        let desired = parent_dir.join(leaf_name);
        let (final_dest, collided) = if fs::symlink_metadata(&desired).is_ok() {
            (collision_free_path(&desired), true)
        } else {
            (desired, false)
        };
        match fs_ops::rename(&src, &final_dest) {
            Ok(()) => {
                if collided {
                    outcome.renamed_collisions.push(final_dest.clone());
                }
                outcome.moved.push(final_dest);
            }
            Err(e) => {
                outcome.errors.push(format!(
                    "Could not move {} to {}: {e}",
                    src.display(),
                    final_dest.display()
                ));
                outcome.left_in_old.push(src);
            }
        }
    }

    // Move unrelated empty directories into `new_dir`.
    for (rel, src_dir) in empty_dirs {
        let parent_dir = match rel.parent() {
            Some(p) if !p.as_os_str().is_empty() => match ensure_plain_dest_parent(&new_norm, p) {
                Ok(dir) => dir,
                Err(e) => {
                    outcome.errors.push(format!(
                        "Could not prepare folder for {}: {e}",
                        src_dir.display()
                    ));
                    outcome.left_in_old.push(src_dir);
                    continue;
                }
            },
            _ => new_norm.clone(),
        };
        let Some(leaf_name) = rel.file_name() else {
            outcome.left_in_old.push(src_dir);
            continue;
        };
        let desired = parent_dir.join(leaf_name);
        match fs::symlink_metadata(&desired) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match fs_ops::rename(&src_dir, &desired) {
                    Ok(()) => outcome.moved.push(desired),
                    Err(e) => {
                        outcome.errors.push(format!(
                            "Could not move {} to {}: {e}",
                            src_dir.display(),
                            desired.display()
                        ));
                        outcome.left_in_old.push(src_dir);
                    }
                }
            }
            Ok(meta) if !is_symlink_or_reparse(&meta) && meta.is_dir() => {
                let _ = fs_ops::remove_dir(&src_dir);
                outcome.moved.push(desired);
            }
            Ok(_) => {
                let alt = collision_free_path(&desired);
                match fs_ops::rename(&src_dir, &alt) {
                    Ok(()) => {
                        outcome.renamed_collisions.push(alt.clone());
                        outcome.moved.push(alt);
                    }
                    Err(e) => {
                        outcome.errors.push(format!(
                            "Could not move {} to {}: {e}",
                            src_dir.display(),
                            alt.display()
                        ));
                        outcome.left_in_old.push(src_dir);
                    }
                }
            }
            Err(e) => {
                outcome
                    .errors
                    .push(format!("Could not inspect {}: {e}", desired.display()));
                outcome.left_in_old.push(src_dir);
            }
        }
    }

    // Prune emptied subdirectories inside `old_dir` deepest-first.
    visited_subdirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for d in visited_subdirs {
        let _ = fs_ops::remove_dir(&d);
    }

    if remove_old_dir_when_empty && outcome.left_in_old.is_empty() {
        if let Some(digest) = manifest_digest {
            let _ = unlink_verified_regular_file(&manifest_path, Some(digest), |_| true);
        }
        if let Err(e) = patient(|| fs_ops::remove_dir(&old_norm))
            && e.kind() != io::ErrorKind::NotFound
        {
            outcome.left_in_old.push(old_norm);
            outcome
                .errors
                .push(format!("Could not remove old folder after carry-over: {e}"));
        }
    }

    outcome.moved.sort();
    outcome.renamed_collisions.sort();
    outcome.left_in_old.sort();
    outcome
}

/// Returns `Ok(true)` and removes `dir` bottom-up ONLY if `dir` contains zero
/// files and zero symlinks/junctions (only empty plain subdirectories). Never
/// deletes any file or link.
fn prune_if_only_empty_dirs(
    dir: &Path,
    remove_self: bool,
    depth: usize,
    max_depth: usize,
) -> Result<bool, OwnedTreeError> {
    if depth > max_depth {
        return Ok(false);
    }
    let meta = match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => {
            return Err(OwnedTreeError::Io {
                path: dir.to_owned(),
                source: e,
                removed_files: 0,
            });
        }
        Ok(m) => m,
    };
    if is_symlink_or_reparse(&meta) || !meta.is_dir() {
        return Ok(false);
    }
    let entries = fs::read_dir(dir).map_err(|e| OwnedTreeError::Io {
        path: dir.to_owned(),
        source: e,
        removed_files: 0,
    })?;
    let mut subdirs = Vec::new();
    for item in entries {
        let item = item.map_err(|e| OwnedTreeError::Io {
            path: dir.to_owned(),
            source: e,
            removed_files: 0,
        })?;
        let p = item.path();
        let m = match fs::symlink_metadata(&p) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(OwnedTreeError::Io {
                    path: p,
                    source: e,
                    removed_files: 0,
                });
            }
            Ok(m) => m,
        };
        if is_symlink_or_reparse(&m) || !m.is_dir() {
            return Ok(false);
        }
        subdirs.push(p);
    }
    for sub in subdirs {
        if !prune_if_only_empty_dirs(&sub, true, depth + 1, max_depth)? {
            return Ok(false);
        }
    }
    if remove_self
        && let Err(e) = patient(|| fs_ops::remove_dir(dir))
        && e.kind() != io::ErrorKind::NotFound
    {
        if e.kind() == io::ErrorKind::DirectoryNotEmpty {
            return Ok(false);
        }
        return Err(OwnedTreeError::Io {
            path: dir.to_owned(),
            source: e,
            removed_files: 0,
        });
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carry_over_preserves_unrecognized_manifest_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("old");
        let new = tmp.path().join("new");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&new).unwrap();
        fs::write(old.join(INSTALL_MANIFEST), b"personal").unwrap();
        write_manifest(&new, DEFAULT_MAX_MANIFEST_BYTES).unwrap();
        let carry = carry_over_unowned_entries(&old, &new);
        assert_eq!(carry.renamed_collisions.len(), 1);
        assert_eq!(fs::read(&carry.renamed_collisions[0]).unwrap(), b"personal");
        assert!(
            read_manifest(&new, DEFAULT_MAX_MANIFEST_BYTES)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn invalid_backup_manifest_preserves_contents_and_blocks_legacy_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("old");
        let new = tmp.path().join("new");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&new).unwrap();
        fs::write(old.join(INSTALL_MANIFEST), b"personal").unwrap();
        fs::write(old.join("legacy.exe"), b"legacy").unwrap();
        let policy = OwnedTreePolicy {
            legacy_known_hashes: vec![("legacy.exe".into(), sha256_bytes(b"legacy"))],
            ..OwnedTreePolicy::default()
        };
        let carry = carry_over_unowned_from_backup(&old, &new, &policy);
        assert!(carry.errors.is_empty());
        assert_eq!(fs::read(new.join(INSTALL_MANIFEST)).unwrap(), b"personal");
        assert_eq!(fs::read(new.join("legacy.exe")).unwrap(), b"legacy");
    }

    #[test]
    fn rename_rejects_a_destination_created_after_collision_check() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("original");
        let destination = collision_free_path(&tmp.path().join("report.txt"));
        fs::write(&source, b"personal").unwrap();
        fs::write(&destination, b"concurrent").unwrap();
        assert!(fs_ops::rename(&source, &destination).is_err());
        assert_eq!(fs::read(source).unwrap(), b"personal");
        assert_eq!(fs::read(destination).unwrap(), b"concurrent");
    }

    #[test]
    fn g1_keeps_user_modified_manifest_file_and_unknown_files_while_removing_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("app");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("Demo.exe"), b"exe-bytes").unwrap();
        fs::write(dir.join("README.md"), b"original-readme").unwrap();
        fs::write(dir.join("sub/data.bin"), b"original-data").unwrap();
        write_manifest(&dir, DEFAULT_MAX_MANIFEST_BYTES).unwrap();

        // User modifies README.md and adds an unknown archive.db
        fs::write(dir.join("README.md"), b"user-edited-readme").unwrap();
        fs::write(dir.join("archive.db"), b"user-db").unwrap();

        let out = remove_owned_tree(&dir, &OwnedTreePolicy::default()).unwrap();
        assert!(!dir.join("Demo.exe").exists(), "unchanged exe removed");
        assert!(
            !dir.join("sub/data.bin").exists(),
            "unchanged nested file removed"
        );
        assert!(!dir.join("sub").exists(), "now-empty subdir pruned");
        assert_eq!(
            fs::read(dir.join("README.md")).unwrap(),
            b"user-edited-readme",
            "W4/G1: modified manifest-listed file must be preserved"
        );
        assert_eq!(
            fs::read(dir.join("archive.db")).unwrap(),
            b"user-db",
            "G1: unknown file must be preserved"
        );
        assert!(out.kept.contains(&dir.join("README.md")));
        assert!(out.kept.contains(&dir.join("archive.db")));
    }

    #[test]
    fn g1_require_manifest_keeps_unmanifested_non_empty_and_empty_folders_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        let non_empty = tmp.path().join("backup-no-manifest");
        fs::create_dir_all(&non_empty).unwrap();
        fs::write(non_empty.join("Demo.exe"), b"exe").unwrap();
        let policy = OwnedTreePolicy {
            require_manifest: true,
            ..OwnedTreePolicy::default()
        };
        let out = remove_owned_tree(&non_empty, &policy).unwrap();
        assert!(non_empty.join("Demo.exe").exists());
        assert_eq!(out.kept, vec![non_empty.clone()]);

        // Empty unmanifested folder has no manifest and zero removed files -> KEPT by default!
        let empty = tmp.path().join("empty-stage");
        fs::create_dir_all(&empty).unwrap();
        let out_empty = remove_owned_tree(&empty, &policy).unwrap();
        assert!(empty.is_dir());
        assert_eq!(out_empty.kept, vec![empty.clone()]);
    }

    #[test]
    fn g1_explicit_macos_and_linux_stage_and_bundle_layouts_work_on_every_os() {
        // Explicitly test macOS bundle layout (`Contents/MacOS/Bareed`,
        // `Contents/Resources/.bareed-version`) under BOTH root and `app/`
        // (stage layout), AND Linux layout (`Bareed`, `.bareed-version`,
        // `app/Bareed`, `app/.bareed-version`), using relative paths only so
        // this runs identically on Windows, Linux, and macOS!
        let macos_policy = OwnedTreePolicy {
            legacy_known_hashes: vec![
                ("contents/macos/bareed".into(), sha256_bytes(b"macho")),
                (
                    "contents/resources/.bareed-version".into(),
                    sha256_bytes(b"0.6.58"),
                ),
            ],
            legacy_known_files: vec!["Bareed".into(), ".bareed-version".into()],
            legacy_known_paths: vec![
                PathBuf::from("Contents/MacOS/Bareed"),
                PathBuf::from("Contents/Resources/.bareed-version"),
                PathBuf::from("app/Contents/MacOS/Bareed"),
                PathBuf::from("app/Contents/Resources/.bareed-version"),
            ],
            remove_root_if_empty: true,
            ..OwnedTreePolicy::default()
        };

        // 1. macOS stale stage folder (no manifest) containing only owned bundle -> cleanly removed via Q1 `clean_stage_dir`!
        let tmp = tempfile::tempdir().unwrap();
        let mac_stage = tmp.path().join(".bareed-stage-Zz99Aa");
        fs::create_dir_all(mac_stage.join("app/Contents/MacOS")).unwrap();
        fs::create_dir_all(mac_stage.join("app/Contents/Resources")).unwrap();
        fs::write(mac_stage.join("app/Contents/MacOS/Bareed"), b"macho").unwrap();
        fs::write(
            mac_stage.join("app/Contents/Resources/.bareed-version"),
            "0.6.58",
        )
        .unwrap();
        let out = clean_stage_dir(&mac_stage, "app", &macos_policy).unwrap();
        assert!(out.kept.is_empty());
        assert!(
            !mac_stage.exists(),
            "macOS pre-manifest stale stage must be removed completely"
        );

        // 2. macOS stale stage folder with an unknown file inside `app/Contents/Resources` -> unknown file KEPT!
        let mac_stage_user = tmp.path().join(".bareed-stage-Uu11Bb");
        fs::create_dir_all(mac_stage_user.join("app/Contents/MacOS")).unwrap();
        fs::create_dir_all(mac_stage_user.join("app/Contents/Resources")).unwrap();
        fs::write(mac_stage_user.join("app/Contents/MacOS/Bareed"), b"macho").unwrap();
        fs::write(
            mac_stage_user.join("app/Contents/Resources/.bareed-version"),
            "0.6.58",
        )
        .unwrap();
        let user_res = mac_stage_user.join("app/Contents/Resources/user-note.txt");
        fs::write(&user_res, b"keep-me").unwrap();
        let out_u = clean_stage_dir(&mac_stage_user, "app", &macos_policy).unwrap();
        assert!(!mac_stage_user.join("app/Contents/MacOS").exists());
        assert_eq!(out_u.kept, vec![user_res.clone()]);
        assert_eq!(fs::read(&user_res).unwrap(), b"keep-me");

        // 3. Linux stale stage folder (`app/Bareed`, `app/.bareed-version`) -> cleanly removed via Q1 `clean_stage_dir`!
        let linux_policy = OwnedTreePolicy {
            legacy_known_hashes: vec![
                ("bareed".into(), sha256_bytes(b"elf")),
                (".bareed-version".into(), sha256_bytes(b"0.6.58")),
            ],
            legacy_known_files: vec!["Bareed".into(), ".bareed-version".into()],
            legacy_known_paths: vec![
                PathBuf::from("Bareed"),
                PathBuf::from(".bareed-version"),
                PathBuf::from("app/Bareed"),
                PathBuf::from("app/.bareed-version"),
            ],
            remove_root_if_empty: true,
            ..OwnedTreePolicy::default()
        };
        let lin_stage = tmp.path().join(".bareed-stage-Ll22Cc");
        fs::create_dir_all(lin_stage.join("app")).unwrap();
        fs::write(lin_stage.join("app/Bareed"), b"elf").unwrap();
        fs::write(lin_stage.join("app/.bareed-version"), "0.6.58").unwrap();
        let out_l = clean_stage_dir(&lin_stage, "app", &linux_policy).unwrap();
        assert!(out_l.kept.is_empty());
        assert!(!lin_stage.exists());
    }

    #[test]
    fn n1_repeated_cleanup_keeps_manifest_and_never_deletes_edited_known_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Demo");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Demo.exe"), b"bin").unwrap();
        fs::write(dir.join("README.md"), b"original-readme").unwrap();
        write_manifest(&dir, DEFAULT_MAX_MANIFEST_BYTES).unwrap();

        // User edits README.md (a known legacy file name!).
        fs::write(dir.join("README.md"), b"user-edited-readme").unwrap();

        let policy = OwnedTreePolicy {
            legacy_known_files: vec!["Demo.exe".into(), "README.md".into()],
            require_manifest: false,
            prune_empty_without_manifest: true,
            remove_root_if_empty: true,
            ..OwnedTreePolicy::default()
        };

        // Run 1: Demo.exe is removed, edited README.md is kept, and
        // `.maktab-manifest` MUST remain so Run 2 still knows README.md is edited.
        let out1 = remove_owned_tree(&dir, &policy).unwrap();
        assert!(!dir.join("Demo.exe").exists());
        assert_eq!(
            fs::read(dir.join("README.md")).unwrap(),
            b"user-edited-readme"
        );
        assert!(out1.kept.iter().any(|p| p.ends_with("README.md")));
        assert!(
            dir.join(INSTALL_MANIFEST).is_file(),
            "N1: manifest must remain while any edited/unknown file stays"
        );

        // Run 2: Repeated cleanup must STILL keep the edited README.md!
        let out2 = remove_owned_tree(&dir, &policy).unwrap();
        assert_eq!(
            fs::read(dir.join("README.md")).unwrap(),
            b"user-edited-readme",
            "N1: second cleanup must never delete an edited file that run 1 kept"
        );
        assert!(out2.kept.iter().any(|p| p.ends_with("README.md")));
        assert!(dir.join(INSTALL_MANIFEST).is_file());
    }

    #[test]
    fn probe_6_marker_removed_even_when_personal_files_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Bareed.exe"), b"exe").unwrap();
        fs::write(dir.join(".bareed-version"), "0.6.60").unwrap();
        write_manifest(&dir, DEFAULT_MAX_MANIFEST_BYTES).unwrap();
        fs::write(dir.join("personal.txt"), b"mine").unwrap();
        let paths = crate::update::install_paths::AppPaths::bareed();
        let policy = OwnedTreePolicy::for_app_paths_on(
            &paths,
            crate::update::install_paths::OsLayout::Windows,
            "BareedUninstall.exe",
            &[],
            false,
        );
        let out1 = remove_owned_tree(&dir, &policy).unwrap();
        let out2 = remove_owned_tree(&dir, &policy).unwrap();
        assert!(!dir.join("Bareed.exe").exists());
        assert!(
            !dir.join(".bareed-version").exists(),
            "probe 6: .bareed-version must be removed even when personal files keep the folder"
        );
        assert_eq!(fs::read(dir.join("personal.txt")).unwrap(), b"mine");
        assert!(out1.kept.contains(&dir.join("personal.txt")));
        assert!(out2.kept.contains(&dir.join("personal.txt")));
    }

    #[cfg(windows)]
    #[test]
    fn legacy_signature_needs_matching_executable_and_pe_product() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("Bareed.exe");
        fs::write(&app, b"not a PE").unwrap();
        assert!(legacy_executable_with(&app, "Bareed", |_| true).is_none());
        fs::copy(std::env::current_exe().unwrap(), &app).unwrap();
        assert!(legacy_executable_with(&app, "Bareed", |_| false).is_none());
        assert!(legacy_executable_with(&app, "Bareed", |_| true).is_some());
        let icon = temp.path().join("Bareed.ico");
        fs::copy(&app, &icon).unwrap();
        assert!(
            legacy_executable_with(&icon, "Bareed", |_| panic!("icon must not be verified"))
                .is_none()
        );
        // Real version metadata from a Windows PE, with the signer stubbed.
        let system =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
        fs::copy(system, &app).unwrap();
        assert!(legacy_executable_with(&app, "Bareed", |_| true).is_none());
    }

    #[test]
    fn unproven_program_stays_but_valid_marker_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let exe = dir.join("Bareed.exe");
        let marker = dir.join(".bareed-version");
        fs::write(&exe, b"personal").unwrap();
        fs::write(&marker, b"0.6.60").unwrap();
        let policy = OwnedTreePolicy::for_app_paths_on(
            &crate::update::install_paths::AppPaths::bareed(),
            crate::update::install_paths::OsLayout::Windows,
            "BareedUninstall.exe",
            &[],
            false,
        );
        let out = remove_owned_tree(dir, &policy).unwrap();
        assert!(out.kept.contains(&exe));
        assert_eq!(fs::read(exe).unwrap(), b"personal");
        assert!(!marker.exists());
    }

    #[test]
    fn probe_7_only_manifest_or_removed_parent_empty_dirs_are_removed_and_unrelated_empty_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Demo");
        fs::create_dir_all(dir.join("assets/icons")).unwrap();
        fs::create_dir_all(dir.join("user-empty")).unwrap();
        fs::write(dir.join("Demo.exe"), b"bin").unwrap();
        fs::write(dir.join("assets/icons/app.png"), b"png").unwrap();
        write_manifest(&dir, DEFAULT_MAX_MANIFEST_BYTES).unwrap();

        let policy = OwnedTreePolicy {
            require_manifest: true,
            remove_root_if_empty: true,
            ..OwnedTreePolicy::default()
        };
        let out = remove_owned_tree(&dir, &policy).unwrap();
        assert!(!dir.join("Demo.exe").exists());
        assert!(
            !dir.join("assets").exists(),
            "empty directory created by manifest must be removed"
        );
        assert!(
            dir.join("user-empty").is_dir(),
            "probe 7: unrelated empty directory not in manifest must stay"
        );
        assert!(out.kept.contains(&dir.join("user-empty")));
    }

    #[test]
    fn p6_macos_code_resources_manifest_cleans_unchanged_and_preserves_edited_and_unknown_across_repeated_runs()
     {
        fn encode_base64(bytes: &[u8]) -> String {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for chunk in bytes.chunks(3) {
                let b0 = u32::from(chunk[0]);
                let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
                let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
                let n = (b0 << 16) | (b1 << 8) | b2;
                out.push(TABLE[((n >> 18) & 63) as usize] as char);
                out.push(TABLE[((n >> 12) & 63) as usize] as char);
                out.push(if chunk.len() > 1 {
                    TABLE[((n >> 6) & 63) as usize] as char
                } else {
                    '='
                });
                out.push(if chunk.len() > 2 {
                    TABLE[(n & 63) as usize] as char
                } else {
                    '='
                });
            }
            out
        }

        fn sha256_raw(data: &[u8]) -> [u8; 32] {
            let mut h = Sha256::new();
            h.update(data);
            h.finalize().into()
        }

        fn sha256_b64(data: &[u8]) -> String {
            encode_base64(&sha256_raw(data))
        }

        /// Builds a synthetic Mach-O binary containing an Apple SHA-256
        /// `CS_CodeDirectory` (`0xfade0c02`) sealing `Info.plist` (slot -1)
        /// and `CodeResources` (slot -3).
        fn make_macho_with_code_directory(info_plist: &[u8], code_resources: &[u8]) -> Vec<u8> {
            let mut exe = b"macho-bin-header-padding".to_vec();
            let n_special = 3u32;
            let header_len = 44u32;
            let hash_offset = header_len + n_special * 32;
            let blob_len = hash_offset;
            let mut cd = vec![0u8; blob_len as usize];
            cd[0..4].copy_from_slice(&[0xfa, 0xde, 0x0c, 0x02]);
            cd[4..8].copy_from_slice(&blob_len.to_be_bytes());
            cd[8..12].copy_from_slice(&0x0002_0400u32.to_be_bytes());
            cd[16..20].copy_from_slice(&hash_offset.to_be_bytes());
            cd[24..28].copy_from_slice(&n_special.to_be_bytes());
            cd[36] = 32; // hashSize = SHA-256
            cd[37] = 2; // hashType = SHA-256
            // Slot -3 = CSSLOT_RESOURCEDIR (`CodeResources`)
            let cr_start = (hash_offset - 3 * 32) as usize;
            cd[cr_start..cr_start + 32].copy_from_slice(&sha256_raw(code_resources));
            // Slot -1 = CSSLOT_INFOSLOT (`Info.plist`)
            let info_start = (hash_offset - 32) as usize;
            cd[info_start..info_start + 32].copy_from_slice(&sha256_raw(info_plist));
            exe.extend_from_slice(&cd);
            exe
        }

        fn make_signed_bundle(dir: &Path, sign_macho: bool) {
            fs::create_dir_all(dir.join("Contents/MacOS")).unwrap();
            fs::create_dir_all(dir.join("Contents/Resources")).unwrap();
            fs::create_dir_all(dir.join("Contents/_CodeSignature")).unwrap();
            let info_bytes =
                b"<plist><dict><key>CFBundleName</key><string>Bareed</string></dict></plist>";
            fs::write(dir.join("Contents/Info.plist"), info_bytes).unwrap();
            fs::write(dir.join("Contents/Resources/.bareed-version"), b"0.6.59\n").unwrap();
            fs::write(dir.join("Contents/Resources/LICENSE.txt"), b"mpl-2.0").unwrap();
            let cr = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                 <plist version=\"1.0\"><dict>\n\
                 <key>files2</key><dict>\n\
                   <key>Resources/.bareed-version</key><dict><key>hash2</key><data>{}</data></dict>\n\
                   <key>Resources/LICENSE.txt</key><data>{}</data>\n\
                 </dict>\n\
                 </dict></plist>\n",
                sha256_b64(b"0.6.59\n"),
                sha256_b64(b"mpl-2.0"),
            );
            fs::write(dir.join("Contents/_CodeSignature/CodeResources"), &cr).unwrap();
            let macho = if sign_macho {
                make_macho_with_code_directory(info_bytes, cr.as_bytes())
            } else {
                b"unsigned-macho".to_vec()
            };
            fs::write(dir.join("Contents/MacOS/Bareed"), macho).unwrap();
        }

        let tmp = tempfile::tempdir().unwrap();
        let policy = OwnedTreePolicy {
            legacy_known_paths: vec![
                PathBuf::from("Contents/MacOS/Bareed"),
                PathBuf::from("Contents/Resources/.bareed-version"),
            ],
            remove_root_if_empty: true,
            ..OwnedTreePolicy::default()
        };

        // 1. Clean signed bundle -> completely removed with zero `.maktab-manifest` needed!
        let clean = tmp.path().join("Clean.app");
        make_signed_bundle(&clean, true);
        let out_clean = remove_owned_tree(&clean, &policy).unwrap();
        assert!(out_clean.kept.is_empty(), "{:?}", out_clean.kept);
        assert!(
            !clean.exists(),
            "P6/Q4: clean signed bundle must be removed"
        );

        // 2. Q4: Bundle with EDITED `Info.plist` -> ENTIRE bundle kept atomically
        //    (`removed_files == 0`, zero half-deleted bundle) across repeated runs!
        let edited_info = tmp.path().join("EditedInfo.app");
        make_signed_bundle(&edited_info, true);
        let edited_plist = b"<plist><dict><key>UserEdited</key><true/></dict></plist>";
        fs::write(edited_info.join("Contents/Info.plist"), edited_plist).unwrap();
        for run in 1..=2 {
            let out = remove_owned_tree(&edited_info, &policy).unwrap();
            assert_eq!(
                out.removed_files, 0,
                "Q4 run {run}: edited Info.plist must keep ENTIRE bundle untouched"
            );
            assert_eq!(out.kept, vec![edited_info.clone()]);
            assert!(edited_info.join("Contents/MacOS/Bareed").is_file());
            assert!(
                edited_info
                    .join("Contents/Resources/.bareed-version")
                    .is_file()
            );
            assert!(edited_info.join("Contents/Resources/LICENSE.txt").is_file());
            assert_eq!(
                fs::read(edited_info.join("Contents/Info.plist")).unwrap(),
                edited_plist
            );
        }

        // 3. Q4: Bundle with edited sealed file OR unknown extra file -> ENTIRE
        //    bundle kept atomically across repeated runs (N1 + Q4)!
        let dirty = tmp.path().join("Dirty.app");
        make_signed_bundle(&dirty, true);
        fs::write(dirty.join("Contents/Resources/LICENSE.txt"), b"user-edited").unwrap();
        fs::write(dirty.join("Contents/Resources/user-note.txt"), b"unknown").unwrap();
        for run in 1..=2 {
            let out = remove_owned_tree(&dirty, &policy).unwrap();
            assert_eq!(
                out.removed_files, 0,
                "Q4 run {run}: dirty bundle must be kept as ONE unit (no half-bundle)"
            );
            assert_eq!(out.kept, vec![dirty.clone()]);
            assert!(dirty.join("Contents/MacOS/Bareed").is_file());
            assert!(dirty.join("Contents/Resources/.bareed-version").is_file());
            assert!(
                dirty
                    .join("Contents/_CodeSignature/CodeResources")
                    .is_file()
            );
            assert_eq!(
                fs::read(dirty.join("Contents/Resources/LICENSE.txt")).unwrap(),
                b"user-edited"
            );
            assert_eq!(
                fs::read(dirty.join("Contents/Resources/user-note.txt")).unwrap(),
                b"unknown"
            );
        }

        // 4. Q4: Bundle with unverified `Info.plist` (unsigned binary, no hash proof)
        //    -> ENTIRE bundle kept untouched!
        let unsigned = tmp.path().join("Unsigned.app");
        make_signed_bundle(&unsigned, false);
        let out_u = remove_owned_tree(&unsigned, &policy).unwrap();
        assert_eq!(out_u.removed_files, 0);
        assert_eq!(out_u.kept, vec![unsigned.clone()]);
        assert!(unsigned.join("Contents/Info.plist").is_file());
        assert!(unsigned.join("Contents/MacOS/Bareed").is_file());
    }

    /// N9: Strips ONLY the exact Rust item or block attached to each
    /// `#[cfg(test)]` attribute, returning `(masked_code, code_with_strings)`
    /// where `masked_code` blanks comments and string/char literals (for brace
    /// tracking and token matching) and `code_with_strings` blanks ONLY
    /// comments (so deferred shell commands like `del /f /q` or `rd /s /q`
    /// inside production string literals are STILL caught!).
    fn strip_cfg_test_items_with_strings(src: &str) -> (String, String) {
        let bytes = src.as_bytes();
        let mut mask = vec![b' '; bytes.len()];
        let mut no_comments = vec![b' '; bytes.len()];
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'\n' {
                mask[i] = b'\n';
                no_comments[i] = b'\n';
                i += 1;
            } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                i += 2;
                let mut nest = 1usize;
                while i < bytes.len() && nest > 0 {
                    if bytes[i] == b'\n' {
                        mask[i] = b'\n';
                        no_comments[i] = b'\n';
                        i += 1;
                    } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        nest += 1;
                        i += 2;
                    } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        nest -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            } else if b == b'r'
                && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
                && i + 1 < bytes.len()
                && (bytes[i + 1] == b'#' || bytes[i + 1] == b'"')
            {
                let mut j = i + 1;
                let mut hashes = 0usize;
                while j < bytes.len() && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    no_comments[i..=j].copy_from_slice(&bytes[i..=j]);
                    i = j + 1;
                    while i < bytes.len() {
                        no_comments[i] = bytes[i];
                        if bytes[i] == b'\n' {
                            mask[i] = b'\n';
                            i += 1;
                        } else if bytes[i] == b'"'
                            && i + hashes < bytes.len()
                            && bytes[i + 1..=i + hashes].iter().all(|&c| c == b'#')
                        {
                            no_comments[(i + 1)..=(i + hashes)]
                                .copy_from_slice(&bytes[(i + 1)..=(i + hashes)]);
                            i += 1 + hashes;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                } else {
                    mask[i] = b;
                    no_comments[i] = b;
                    i += 1;
                }
            } else if b == b'"' {
                no_comments[i] = b;
                i += 1;
                while i < bytes.len() {
                    no_comments[i] = bytes[i];
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        no_comments[i + 1] = bytes[i + 1];
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        if bytes[i] == b'\n' {
                            mask[i] = b'\n';
                        }
                        i += 1;
                    }
                }
            } else if b == b'\''
                && i + 2 < bytes.len()
                && (bytes[i + 1] == b'\\' || bytes[i + 2] == b'\'')
            {
                if bytes[i + 1] == b'\\' {
                    no_comments[i] = bytes[i];
                    no_comments[i + 1] = bytes[i + 1];
                    i += 2;
                    while i < bytes.len() && bytes[i] != b'\'' && bytes[i] != b'\n' {
                        no_comments[i] = bytes[i];
                        i += 1;
                    }
                    if i < bytes.len() && bytes[i] == b'\'' {
                        no_comments[i] = bytes[i];
                        i += 1;
                    }
                } else {
                    no_comments[i..i + 3].copy_from_slice(&bytes[i..i + 3]);
                    i += 3;
                }
            } else {
                mask[i] = b;
                no_comments[i] = b;
                i += 1;
            }
        }

        let mask_str = String::from_utf8_lossy(&mask);
        let nc_str = String::from_utf8_lossy(&no_comments);
        let mask_lines: Vec<&str> = mask_str.lines().collect();
        let nc_lines: Vec<&str> = nc_str.lines().collect();
        let mut out_mask = String::with_capacity(src.len());
        let mut out_nc = String::with_capacity(src.len());
        let mut idx = 0usize;
        while idx < mask_lines.len() {
            let trimmed = mask_lines.get(idx).map_or("", |l| l.trim());
            if trimmed == "#[cfg(test)]" || trimmed.starts_with("#[cfg(test)] ") {
                out_mask.push('\n');
                out_nc.push('\n');
                idx += 1;
                while idx < mask_lines.len()
                    && mask_lines
                        .get(idx)
                        .is_some_and(|l| l.trim().starts_with("#["))
                {
                    out_mask.push('\n');
                    out_nc.push('\n');
                    idx += 1;
                }
                let mut depth: i32 = 0;
                let mut saw_brace = false;
                while idx < mask_lines.len() {
                    let code = mask_lines.get(idx).copied().unwrap_or("");
                    out_mask.push('\n');
                    out_nc.push('\n');
                    for ch in code.chars() {
                        if ch == '{' {
                            depth += 1;
                            saw_brace = true;
                        } else if ch == '}' {
                            depth -= 1;
                        }
                    }
                    idx += 1;
                    if saw_brace && depth <= 0 {
                        break;
                    }
                    if !saw_brace && code.trim_end().ends_with(';') {
                        break;
                    }
                }
                continue;
            }
            out_mask.push_str(mask_lines.get(idx).copied().unwrap_or(""));
            out_mask.push('\n');
            out_nc.push_str(nc_lines.get(idx).copied().unwrap_or(""));
            out_nc.push('\n');
            idx += 1;
        }
        (out_mask, out_nc)
    }

    fn extract_fn_decl_name(line: &str) -> Option<String> {
        let trimmed = line.trim();
        // Match `fn <name>` (with optional `pub`, `pub(crate)`, `unsafe`, `const`, `async`, `extern "..."`).
        let bytes = trimmed.as_bytes();
        let mut pos = 0usize;
        while pos + 3 <= bytes.len() {
            if &bytes[pos..pos + 3] == b"fn " && (pos == 0 || bytes[pos - 1].is_ascii_whitespace())
            {
                let rest = &trimmed[pos + 3..].trim_start();
                let ident: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !ident.is_empty() {
                    return Some(ident);
                }
            }
            pos += 1;
        }
        None
    }

    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                collect_rs_files(&p, out);
            } else if p.extension().is_some_and(|e| e == "rs") {
                out.push(p);
            }
        }
    }

    #[test]
    fn g1_n9_production_fs_mutation_guard_covers_all_code_and_allowlist() {
        // Self-test: prove production code AFTER an inline `#[cfg(test)]` fn is
        // NOT skipped, AND deferred shell deletes inside strings ARE caught!
        let synthetic = concat!(
            "#[cfg(test)]\n",
            "fn helper_only_in_test() {\n",
            "    let _ = fs::remove_dir_all(ok_in_test);\n",
            "}\n",
            "pub fn real_prod_after_test_fn() {\n",
            "    let _ = fs::remove_dir_all(bad_in_prod);\n",
            "    let cmd = \"del /f /q foo\";\n",
            "}\n",
        );
        let (stripped, with_strings) = strip_cfg_test_items_with_strings(synthetic);
        assert!(!stripped.contains("ok_in_test"));
        assert!(
            stripped.contains("bad_in_prod"),
            "N9: production code after an inline #[cfg(test)] item must still be scanned"
        );
        assert!(
            with_strings.contains("del /f /q"),
            "guard must still inspect string literals for deferred shell deletes"
        );

        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        for rel in [
            "src",
            "install/src",
            "setup/src",
            "uninstaller/src",
            "suite-setup/src",
        ] {
            collect_rs_files(&workspace_root.join(rel), &mut files);
        }
        files.sort();

        // Explicit function-level allowlist keyed by `(rel_file, fn_name)` ->
        // exact set of permitted mutation ops (`remove_file`, `remove_dir`,
        // `rename`, `renamex_np`, `exchange_dirs`, `deferred_delete`).
        // Pinned by function (NOT count per file) so moving or adding a call in
        // ANY other production function immediately fails CI.
        let allowlist: BTreeMap<(&str, &str), std::collections::BTreeSet<&str>> = BTreeMap::from([
            // Document saves clean up verified staging and rollback files.
            // Retry only the identified backup left by a completed save.
            (("src/store.rs", "publish_in"), ["remove_file"].into()),
            (("src/store.rs", "pending_backup"), ["remove_file"].into()),
            // ReplaceFileW, which keeps the old file under a backup name.
            (("src/store.rs", "exchange"), ["replace"].into()),
            // Swaps the document and its verified new version, never one-way.
            (("src/store.rs", "swap"), ["renameat2"].into()),
            // The old version, over the empty file a cut-short save left there.
            (("src/store.rs", "restore_missing"), ["rename"].into()),
            (
                ("src/store.rs", "move_new"),
                ["MoveFileExW", "remove_file", "rename"].into(),
            ),
            // Unfinished files of crashed saves, by the document's own prefix
            // and age, while no other window can be saving it.
            (("src/store.rs", "sweep"), ["remove_file"].into()),
            // A leftover with the same bytes as the document beside it.
            (("src/store.rs", "take_recovery"), ["remove_file"].into()),
            // The person asked, and the file is still the one offered.
            (("src/store.rs", "discard"), ["remove_file"].into()),
            // Copies of unsaved work: only files named after one window, in the
            // form that the kit gives them, whose lock is held, in a folder with
            // the name `recovery` that is no link. `remove` runs
            // when the work is saved or not wanted, `drop` takes the lock file
            // away when no copy is there, and `sweep` clears what was being
            // written by a window that is gone.
            (("src/recovery.rs", "remove"), ["remove_file"].into()),
            (("src/recovery.rs", "write"), ["replace"].into()),
            (("src/recovery.rs", "drop"), ["remove_file"].into()),
            (("src/recovery.rs", "sweep"), ["remove_file"].into()),
            (
                ("suite-setup/src/platform.rs", "cleanup_app_stage_dir"),
                ["remove_dir"].into(),
            ),
            (
                ("suite-setup/src/platform.rs", "remove_stage_controls"),
                ["remove_dir", "remove_file"].into(),
            ),
            // Two files with fixed names inside our own locked, marked download
            // folder, and only by proof: the download by its signed digest or
            // the file identity noted while it was written (or when empty), its
            // record by the same version and digest. Links are refused, parents
            // are pinned, and both removals recheck the bytes.
            (
                ("suite-setup/src/stage.rs", "remove_noted_download"),
                ["remove_file"].into(),
            ),
            (
                ("suite-setup/src/engine.rs", "discard"),
                ["remove_file"].into(),
            ),
            // Unix commits use no-replace renames or one atomic exchange.
            // Retirement only unlinks a verified receipt and an empty folder.
            (("suite-setup/src/unix.rs", "install"), ["rename"].into()),
            (
                ("suite-setup/src/unix.rs", "recover_swap"),
                ["rename"].into(),
            ),
            (
                ("suite-setup/src/unix.rs", "replace"),
                ["rename", "exchange_dirs"].into(),
            ),
            (
                ("suite-setup/src/unix.rs", "retire"),
                ["remove_file", "remove_dir"].into(),
            ),
            (
                ("suite-setup/src/unix/desktop.rs", "update_entry"),
                ["remove_file"].into(),
            ),
            (
                ("suite-setup/src/unix/desktop.rs", "bundle"),
                ["rename"].into(),
            ),
            (
                ("src/update/fs_ops.rs", "move_without_flags"),
                ["renameat", "linkat", "remove_file"].into(),
            ),
            // Core fs_ops wrapper primitives (the single injectable layer)
            (
                ("src/update/fs_ops.rs", "mutate_entry"),
                [
                    "remove_dir",
                    "remove_file",
                    "renamex_np",
                    "renameat2",
                    "SetFileInformationByHandle",
                ]
                .into(),
            ),
            (
                ("src/update/fs_ops.rs", "remove_read_only"),
                ["SetFileInformationByHandle"].into(),
            ),
            (
                ("src/update/fs_ops.rs", "exchange_dirs"),
                ["renamex_np", "renameat2"].into(),
            ),
            (
                ("src/update/verify.rs", "remember_release"),
                ["replace"].into(),
            ),
            // Removes only the kit's own fixed file names, then the folder if
            // empty; a linked folder is kept, not followed.
            (
                ("src/shared/mod.rs", "remove"),
                ["remove_dir", "remove_file"].into(),
            ),
            // Swaps in one settings file whole; removes only its own new file.
            (
                ("src/shared/mod.rs", "swap_in"),
                ["remove_file", "rename"].into(),
            ),
            // Replaces only `recent.json` in the app's own data folder: the
            // name is fixed, never a path from the list, and a link of that
            // name is itself replaced, not what it leads to.
            (("src/recent.rs", "swap_in"), ["replace"].into()),
            // Under the lock, removes only unfinished `settings.json*.new` files.
            (("src/shared/mod.rs", "sweep"), ["remove_file"].into()),
            // Per-user update window records, requests and answers only.
            // These operations never target the install tree or documents.
            (("src/update/reopen.rs", "store"), ["replace"].into()),
            (("src/update/reopen.rs", "put_back"), ["rename"].into()),
            // Only the empty folder that this call has just made, if the
            // file system does not keep its access rights.
            (
                ("src/update/reopen.rs", "create_private_dir"),
                ["remove_dir"].into(),
            ),
            (
                ("src/update/peers.rs", "delete_request"),
                ["remove_file"].into(),
            ),
            (("src/update/reopen.rs", "cancel"), ["remove_file"].into()),
            (
                ("src/update/reopen.rs", "restore_child"),
                ["remove_file"].into(),
            ),
            (
                ("src/update/peers.rs", "new"),
                ["remove_file", "rename"].into(),
            ),
            (("src/update/peers.rs", "drop"), ["remove_file"].into()),
            (("src/update/peers.rs", "others"), ["remove_file"].into()),
            (("src/update/peers.rs", "sweep"), ["remove_file"].into()),
            (("src/update/reopen.rs", "drop"), ["remove_file"].into()),
            (
                ("src/update/reopen.rs", "reserve"),
                ["remove_file", "rename"].into(),
            ),
            (
                ("src/update/reopen.rs", "claim_until"),
                ["remove_file", "rename"].into(),
            ),
            (("src/update/reopen.rs", "scan"), ["remove_file"].into()),
            // Atomic staging & verified handoff helpers
            (("src/update/handoff.rs", "drop"), ["remove_dir"].into()),
            (
                ("src/update/handoff.rs", "extract_tar_gz_safely"),
                ["remove_file"].into(),
            ),
            (
                ("src/update/handoff.rs", "install_tar_gz_atomically_inner"),
                ["remove_dir", "rename"].into(),
            ),
            (
                ("src/update/handoff.rs", "recover_interrupted_install"),
                ["rename"].into(),
            ),
            (
                (
                    "src/update/handoff.rs",
                    "remove_verified_install_dir_with_hook_for",
                ),
                ["remove_dir", "remove_file"].into(),
            ),
            (
                (
                    "src/update/handoff.rs",
                    "write_install_manifest_with_limits",
                ),
                ["remove_file"].into(),
            ),
            (
                ("src/update/install_paths.rs", "write_failure"),
                ["rename"].into(),
            ),
            // Launch guard & failure marker
            (
                ("src/update/install_paths.rs", "launch_guard"),
                ["rename"].into(),
            ),
            (
                ("src/update/install_paths.rs", "take_failure"),
                ["remove_file"].into(),
            ),
            // Download temp cleanup (never touches install locations)
            (
                ("src/update/net.rs", "download_verified_asset_with_progress"),
                ["remove_file", "rename"].into(),
            ),
            (("src/update/net.rs", "load"), ["rename"].into()),
            (("src/update/net.rs", "save"), ["remove_file"].into()),
            (
                ("src/update/net.rs", "forget_partial"),
                ["remove_file"].into(),
            ),
            // G1 single owned-tree removal & update carry-over engine
            (
                (
                    "src/update/owned_tree.rs",
                    "carry_over_unowned_entries_inner",
                ),
                ["remove_dir", "rename"].into(),
            ),
            (
                ("src/update/owned_tree.rs", "clean_dir_recursive"),
                ["remove_dir"].into(),
            ),
            (
                ("src/update/owned_tree.rs", "clean_stage_dir"),
                ["remove_dir"].into(),
            ),
            (
                ("src/update/owned_tree.rs", "park_verify_and_finalize"),
                ["rename"].into(),
            ),
            (
                ("src/update/owned_tree.rs", "prune_if_only_empty_dirs"),
                ["remove_dir"].into(),
            ),
            (
                ("src/update/owned_tree.rs", "remove_macos_bundle_atomic"),
                ["remove_dir"].into(),
            ),
            (
                ("src/update/owned_tree.rs", "remove_owned_tree"),
                ["remove_dir"].into(),
            ),
            (
                ("src/update/owned_tree.rs", "unlink_verified_regular_file"),
                ["remove_file", "rename"].into(),
            ),
            (
                ("src/update/uninstall.rs", "relocate"),
                ["remove_file", "remove_dir"].into(),
            ),
            // Uninstaller (all install trees go through owned_tree; these handle
            // parking the running uninstaller, deferred self-delete, shortcuts,
            // and opt-in profile data removal)
            (
                ("src/update/uninstall.rs", "finish_with_verified"),
                ["remove_dir", "remove_file", "rename"].into(),
            ),
            (
                ("src/update/uninstall.rs", "park"),
                ["remove_dir", "rename"].into(),
            ),
            (
                ("src/update/uninstall.rs", "remove_empty_parent"),
                ["remove_dir"].into(),
            ),
            (
                (
                    "src/update/uninstall.rs",
                    "remove_non_install_tree_collecting_kept",
                ),
                ["remove_dir"].into(),
            ),
            // Only the data folder the user ticked, entry by entry.
            (
                ("src/update/uninstall.rs", "delete_data_entry"),
                ["remove_dir", "remove_file"].into(),
            ),
            (
                ("src/update/uninstall.rs", "remove_single_entry"),
                ["remove_dir", "remove_file"].into(),
            ),
            (
                ("src/update/uninstall.rs", "remove_verified_shortcut"),
                ["remove_file", "rename"].into(),
            ),
            (
                ("src/update/uninstall.rs", "run_with_gate_inner"),
                ["remove_dir", "remove_file"].into(),
            ),
            (("src/update/uninstall.rs", "unpark"), ["remove_dir"].into()),
            (
                ("install/src/install.rs", "stage_recovery_copy"),
                ["rename", "remove_dir"].into(),
            ),
            (
                ("install/src/install.rs", "finish_recovery"),
                ["remove_file"].into(),
            ),
            // Flat setup (install.rs): Real Ops delegates, VerifiedTempDir::drop,
            // atomic swaps, Q3 recovery reconciliation
            (
                ("install/src/install.rs", "drop"),
                ["remove_dir", "remove_file"].into(),
            ),
            (
                ("install/src/install.rs", "install_locked_inner"),
                ["remove_dir", "rename"].into(),
            ),
            (
                ("install/src/install.rs", "park_kept_dir"),
                ["remove_dir", "rename"].into(),
            ),
            (
                ("install/src/install.rs", "reconcile_recovery_uninstaller"),
                ["remove_file"].into(),
            ),
            (
                ("install/src/install.rs", "remove_dir"),
                ["remove_dir"].into(),
            ),
            (
                ("install/src/install.rs", "remove_file"),
                ["remove_file"].into(),
            ),
            (
                ("install/src/install.rs", "remove_locked_inner"),
                ["remove_dir", "rename"].into(),
            ),
            (("install/src/install.rs", "rename"), ["rename"].into()),
            (
                ("install/src/install.rs", "set_aside"),
                ["remove_dir", "rename"].into(),
            ),
            (
                (
                    "install/src/install.rs",
                    "write_install_manifest_with_limits",
                ),
                ["remove_file"].into(),
            ),
            // Setup worker cleanup & shortcuts
            (
                ("setup/src/main.rs", "remove_private_image"),
                ["remove_dir", "remove_file"].into(),
            ),
            (
                ("install/src/other.rs", "delete_self_later"),
                ["remove_file"].into(),
            ),
            (
                ("install/src/other.rs", "swap_launcher"),
                ["rename", "remove_file"].into(),
            ),
            (
                ("install/src/other.rs", "publish_launcher_entry"),
                ["remove_file"].into(),
            ),
            (
                ("install/src/versioned.rs", "finish_cleanup"),
                ["remove_dir"].into(),
            ),
            // Versioned setup atomic swaps & macOS bundle exchange
            (
                ("install/src/versioned.rs", "clean_or_park"),
                ["rename"].into(),
            ),
            (
                ("install/src/versioned.rs", "replace"),
                ["exchange_dirs", "rename"].into(),
            ),
            (
                ("install/src/versioned.rs", "restore_aside"),
                ["rename"].into(),
            ),
            // After commit, switch retires verified legacy Bareed receipts by digest.
            (
                ("install/src/versioned.rs", "switch"),
                ["rename", "remove_file"].into(),
            ),
            // The worker's own file and folder, the launcher's and earlier
            // workers' files by digest.
            (
                ("src/update/uninstall.rs", "leave"),
                ["remove_file", "rename", "remove_dir"].into(),
            ),
            (
                ("src/update/uninstall.rs", "finish"),
                ["remove_file"].into(),
            ),
            (
                ("src/update/uninstall.rs", "sweep_workers_in"),
                ["remove_file"].into(),
            ),
            (
                ("src/update/uninstall.rs", "retire_unused_lock"),
                ["SetFileInformationByHandle"].into(),
            ),
            // Worker cleanup
            (
                ("install/src/windows.rs", "delete_self_later"),
                ["remove_file"].into(),
            ),
        ]);

        let mut remove_dir_all_hits = Vec::new();
        let mut actual_by_fn: BTreeMap<(String, String), std::collections::BTreeSet<String>> =
            BTreeMap::new();

        for path in files {
            let rel = path
                .strip_prefix(workspace_root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if rel.ends_with("/tests.rs") || rel.ends_with("/fault_tests.rs") {
                continue;
            }
            let Ok(src) = fs::read_to_string(&path) else {
                continue;
            };
            let (prod, prod_with_strings) = strip_cfg_test_items_with_strings(&src);
            let mut brace_depth: i32 = 0;
            let mut sig_bracket_depth: i32 = 0;
            let mut fn_stack: Vec<(String, i32)> = Vec::new();
            let mut pending_fn: Option<String> = None;

            for (idx, (line, raw_line)) in prod.lines().zip(prod_with_strings.lines()).enumerate() {
                let trimmed = line.trim();
                let is_fn_decl = if let Some(name) = extract_fn_decl_name(trimmed)
                    && !trimmed.ends_with(';')
                {
                    pending_fn = Some(name);
                    sig_bracket_depth = 0;
                    true
                } else {
                    false
                };

                let cur_fn = fn_stack
                    .last()
                    .map(|(n, _)| n.as_str())
                    .or(pending_fn.as_deref())
                    .unwrap_or("<module>")
                    .to_owned();

                if !trimmed.is_empty() {
                    if trimmed.contains("remove_dir_all") {
                        remove_dir_all_hits.push(format!(
                            "{rel}:{} ({cur_fn}): {}",
                            idx + 1,
                            trimmed
                        ));
                    }
                    let mut ops_here: Vec<&str> = Vec::new();
                    if trimmed.contains("::remove_observed(")
                        || trimmed.contains("::remove_observed,")
                        || trimmed.contains("::remove_verified(")
                        || trimmed.contains("::remove_verified,")
                        || trimmed.contains("::remove_file(")
                        || trimmed.contains(".remove_file(")
                        || trimmed.contains("::remove_file,")
                    {
                        ops_here.push("remove_file");
                    }
                    if trimmed.contains("::remove_dir(")
                        || trimmed.contains(".remove_dir(")
                        || trimmed.contains("::remove_dir,")
                    {
                        ops_here.push("remove_dir");
                    }
                    if trimmed.contains("::rename(")
                        || trimmed.contains("::rename_verified(")
                        || trimmed.contains(".rename(")
                    {
                        ops_here.push("rename");
                    }
                    if trimmed.contains(".persist(") || trimmed.contains("ReplaceFileW(") {
                        ops_here.push("replace");
                    }
                    if trimmed.contains("SetFileInformationByHandle(") {
                        ops_here.push("SetFileInformationByHandle");
                    }
                    if trimmed.contains("MoveFileExW(") {
                        ops_here.push("MoveFileExW");
                    }
                    if trimmed.contains("::renameat(") {
                        ops_here.push("renameat");
                    }
                    if trimmed.contains("::linkat(") {
                        ops_here.push("linkat");
                    }
                    if trimmed.contains("SYS_renameat2") {
                        ops_here.push("renameat2");
                    }
                    if trimmed.contains("renamex_np(") && !is_fn_decl {
                        ops_here.push("renamex_np");
                    }
                    if trimmed.contains("exchange_dirs(") && !is_fn_decl {
                        ops_here.push("exchange_dirs");
                    }
                    let raw_lower = raw_line.to_ascii_lowercase();
                    if (trimmed.contains("schedule_deferred_delete(") && !is_fn_decl)
                        || raw_lower.contains("del /f /q")
                        || raw_lower.contains("rd /s /q")
                        || raw_lower.contains("rm -rf")
                    {
                        ops_here.push("deferred_delete");
                    }
                    for op in ops_here {
                        actual_by_fn
                            .entry((rel.clone(), cur_fn.clone()))
                            .or_default()
                            .insert(op.to_owned());
                    }
                }

                for ch in line.chars() {
                    if pending_fn.is_some() {
                        match ch {
                            '(' | '[' => sig_bracket_depth += 1,
                            ')' | ']' => sig_bracket_depth = (sig_bracket_depth - 1).max(0),
                            ';' if sig_bracket_depth == 0 => {
                                pending_fn = None;
                            }
                            _ => {}
                        }
                    }
                    if ch == '{' {
                        if let Some(name) = pending_fn.take() {
                            fn_stack.push((name, brace_depth));
                            sig_bracket_depth = 0;
                        }
                        brace_depth += 1;
                    } else if ch == '}' {
                        brace_depth -= 1;
                        while fn_stack.last().is_some_and(|&(_, d)| brace_depth <= d) {
                            fn_stack.pop();
                        }
                    }
                }
            }
        }

        assert!(
            remove_dir_all_hits.is_empty(),
            "G1/N9: production code must NEVER call remove_dir_all:\n{}",
            remove_dir_all_hits.join("\n")
        );

        let mut mismatches = Vec::new();
        for ((rel, fn_name), ops) in &actual_by_fn {
            let expected = allowlist.get(&(rel.as_str(), fn_name.as_str()));
            let ops_ref: std::collections::BTreeSet<&str> =
                ops.iter().map(String::as_str).collect();
            match expected {
                Some(exp) if exp == &ops_ref => {}
                Some(exp) => mismatches.push(format!(
                    "{rel}::{fn_name}: got {ops_ref:?}, allowlist expects {exp:?}"
                )),
                None => mismatches.push(format!(
                    "{rel}::{fn_name}: unallowlisted production fs mutations {ops_ref:?}"
                )),
            }
        }
        for (key, exp) in &allowlist {
            if !actual_by_fn.contains_key(&(key.0.to_owned(), key.1.to_owned())) {
                mismatches.push(format!(
                    "{}::{}: stale allowlist entry (expected {exp:?}, found none)",
                    key.0, key.1
                ));
            }
        }
        assert!(
            mismatches.is_empty(),
            "N9/Q-guard: production fs mutation allowlist mismatch (pinned by function):\n{}",
            mismatches.join("\n")
        );
    }
}
