// SPDX-License-Identifier: MPL-2.0
//! G1: Single owned-tree verification and removal implementation shared by
//! flat setup (`setup/src/install.rs`), versioned setup (`setup/src/versioned.rs`),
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
    closing,
    install_paths::{SETTLE_DELAY, SETTLE_RETRIES, plain},
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    thread,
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
    /// (e.g. `Contents/MacOS/<App>`, `Contents/Resources/.<stem>-version`,
    /// `app/Contents/MacOS/<App>`, `app/Contents/Resources/.<stem>-version`).
    /// Resolved once against the normalized root inside [`remove_owned_tree`]
    /// so OS path spelling differences (`/var` vs `/private/var`, `\\?\`)
    /// can never cause mismatches.
    pub legacy_known_paths: Vec<PathBuf>,
    /// If `true`, a directory without a valid `.maktab-manifest` is treated as
    /// unowned and every entry inside it is kept untouched.
    pub require_manifest: bool,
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
}

impl OwnedTreePolicy {
    /// Builds the shared relative-path pre-manifest policy for an app's
    /// install, backup, unfinished-uninstall, or stage folder across Windows,
    /// Linux, and macOS bundle layouts.
    pub fn for_app_paths(
        paths: &crate::update::install_paths::AppPaths,
        uninstaller_name: &str,
        extra_known_files: &[String],
        include_stage_app: bool,
    ) -> Self {
        let mut legacy_known_files = vec![
            format!("{}.exe", paths.app_name),
            paths.app_name.clone(),
            uninstaller_name.to_owned(),
            format!(".{}-version", paths.stem),
            ".maktab-version".to_owned(),
            "README.md".to_owned(),
            "LICENSE".to_owned(),
            "THIRD-PARTY-NOTICES.txt".to_owned(),
        ];
        legacy_known_files.extend(extra_known_files.iter().cloned());

        let rel_exe = paths.executable(Path::new(""));
        let rel_marker = paths.marker(Path::new(""));
        let mut legacy_known_paths = vec![rel_exe.clone(), rel_marker.clone()];
        if include_stage_app {
            legacy_known_paths.push(Path::new("app").join(&rel_exe));
            legacy_known_paths.push(Path::new("app").join(&rel_marker));
        }

        Self {
            legacy_known_files,
            legacy_known_paths,
            defer_last_paths: vec![rel_exe, rel_marker],
            ..Self::default()
        }
    }
}

impl Default for OwnedTreePolicy {
    fn default() -> Self {
        Self {
            skip_names: Vec::new(),
            legacy_known_files: Vec::new(),
            legacy_known_paths: Vec::new(),
            require_manifest: false,
            remove_root_if_empty: true,
            max_depth: DEFAULT_MAX_DEPTH,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_manifest_bytes: DEFAULT_MAX_MANIFEST_BYTES,
            defer_last_paths: Vec::new(),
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
    Io(PathBuf, io::Error),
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
            OwnedTreeError::Io(p, e) => write!(f, "{}: {e}", p.display()),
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

fn decode_sha256_hex(hex: &str) -> Option<[u8; 32]> {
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
    Ok(Some(entries))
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
    fs::write(norm.join(INSTALL_MANIFEST), content)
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

fn patient<T>(mut step: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut tries = 0;
    loop {
        match step() {
            Err(e) if tries < PATIENCE && closing::busy(&e) => {
                tries += 1;
                thread::sleep(SETTLE_DELAY);
            }
            other => return other,
        }
    }
}

fn unlink_verified_regular_file(
    path: &Path,
    expected_sha256: Option<[u8; 32]>,
) -> Result<bool, (PathBuf, io::Error)> {
    // Re-verify plain regular file (and hash if manifest-tracked) right before unlinking.
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err((path.to_owned(), e)),
        Ok(m) => m,
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return Ok(false);
    }
    if let Some(expected) = expected_sha256 {
        match sha256_regular_file(path) {
            Ok(actual) if actual == expected => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err((path.to_owned(), e)),
        }
    }
    match patient(|| {
        let m = match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
            Ok(m) => m,
        };
        if is_symlink_or_reparse(&m) || !m.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "changed to link before unlink",
            ));
        }
        fs::remove_file(path)
    }) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(false),
        Err(e) => Err((path.to_owned(), e)),
    }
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
        Err(e) => return Err(OwnedTreeError::Io(norm, e)),
        Ok(m) => m,
    };
    if is_symlink_or_reparse(&root_meta) || !root_meta.is_dir() {
        return Err(OwnedTreeError::UnsafeRoot(norm));
    }

    let manifest = match read_manifest(&norm, policy.max_manifest_bytes) {
        Ok(m) => m,
        Err(_) => {
            // Corrupt/unreadable manifest: keep the whole folder untouched!
            return Ok(OwnedTreeOutcome {
                removed_files: 0,
                kept: vec![norm],
            });
        }
    };

    if policy.require_manifest && manifest.is_none() {
        // An empty directory with no manifest (e.g. an empty stale stage dir
        // created right before crash) can be pruned if truly empty; otherwise
        // keep untouched!
        let mut entries = fs::read_dir(&norm).map_err(|e| OwnedTreeError::Io(norm.clone(), e))?;
        if entries.next().is_none() {
            if policy.remove_root_if_empty {
                let _ = patient(|| fs::remove_dir(&norm));
            }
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

    let mut ctx = CleanCtx {
        root: &norm,
        policy,
        manifest: manifest.as_ref(),
        legacy_abs: &legacy_abs,
        defer_abs: &defer_abs,
        visited: &mut visited,
        outcome: &mut outcome,
    };

    let root_kept_anything = clean_dir_recursive(&norm, 0, &mut ctx)?;

    // Remove `.maktab-manifest` itself last once we finished scanning.
    let manifest_path = norm.join(INSTALL_MANIFEST);
    if manifest.is_some() && plain(&manifest_path, false) {
        match unlink_verified_regular_file(&manifest_path, None) {
            Ok(true) => outcome.removed_files += 1,
            Ok(false) => outcome.kept.push(manifest_path),
            Err((p, e)) => return Err(OwnedTreeError::Io(p, e)),
        }
    }

    if policy.remove_root_if_empty
        && !root_kept_anything
        && outcome.kept.is_empty()
        && let Err(e) = patient(|| fs::remove_dir(&norm))
        && e.kind() != io::ErrorKind::NotFound
        && e.kind() != io::ErrorKind::DirectoryNotEmpty
    {
        return Err(OwnedTreeError::Io(norm, e));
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
    visited: &'a mut usize,
    outcome: &'a mut OwnedTreeOutcome,
}

fn clean_dir_recursive(
    cur: &Path,
    depth: usize,
    ctx: &mut CleanCtx<'_>,
) -> Result<bool, OwnedTreeError> {
    if depth > ctx.policy.max_depth {
        ctx.outcome.kept.push(cur.to_owned());
        return Ok(true);
    }
    let read = fs::read_dir(cur).map_err(|e| OwnedTreeError::Io(cur.to_owned(), e))?;
    let mut entries = Vec::new();
    for item in read {
        let item = item.map_err(|e| OwnedTreeError::Io(cur.to_owned(), e))?;
        *ctx.visited += 1;
        if *ctx.visited > ctx.policy.max_entries {
            ctx.outcome.kept.push(cur.to_owned());
            return Ok(true);
        }
        entries.push(item.path());
    }
    entries.sort();

    let mut kept_here = false;
    let mut deferred_files: Vec<(PathBuf, Option<[u8; 32]>)> = Vec::new();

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
            Err(e) => return Err(OwnedTreeError::Io(path, e)),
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
                } else {
                    false
                }
            } else {
                // Pre-manifest: descend into `app/` inside stage folders OR
                // parent folders of explicit legacy bundle paths (e.g. macOS
                // `Contents/MacOS/<App>` and `Contents/Resources/.<stem>-version`).
                (cur == ctx.root
                    && name.eq_ignore_ascii_case("app")
                    && ctx.policy.skip_names.is_empty())
                    || ctx.legacy_abs.iter().any(|k| k.strip_prefix(&path).is_ok())
            };
            if should_descend {
                let sub_kept = clean_dir_recursive(&path, depth + 1, ctx)?;
                if sub_kept {
                    kept_here = true;
                } else if let Err(e) = patient(|| fs::remove_dir(&path))
                    && e.kind() != io::ErrorKind::NotFound
                {
                    if e.kind() == io::ErrorKind::DirectoryNotEmpty {
                        kept_here = true;
                    } else {
                        return Err(OwnedTreeError::Io(path, e));
                    }
                }
            } else {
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
        // explicit legacy pre-manifest known files/paths).
        if let Some(m) = ctx.manifest {
            let rel_key = path
                .strip_prefix(ctx.root)
                .ok()
                .and_then(|r| normalize_manifest_rel(&r.to_string_lossy()));
            if let Some(key) = rel_key
                && let Some(&expected_sha) = m.get(&key)
            {
                deferred_files.push((path, Some(expected_sha)));
            } else {
                ctx.outcome.kept.push(path);
                kept_here = true;
            }
        } else {
            let legacy_match = (cur == ctx.root
                && ctx
                    .policy
                    .legacy_known_files
                    .iter()
                    .any(|known| name.eq_ignore_ascii_case(known)))
                || (cur
                    .file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case("app"))
                    && cur.parent() == Some(ctx.root)
                    && ctx.policy.skip_names.is_empty()
                    && ctx
                        .policy
                        .legacy_known_files
                        .iter()
                        .any(|known| name.eq_ignore_ascii_case(known)))
                || ctx.legacy_abs.iter().any(|k| k == &path);
            if legacy_match {
                deferred_files.push((path, None));
            } else {
                ctx.outcome.kept.push(path);
                kept_here = true;
            }
        }
    }

    deferred_files.sort_by_key(|(p, _)| {
        ctx.defer_abs
            .iter()
            .position(|d| d == p)
            .map_or((0usize, 0usize), |idx| (1usize, idx))
    });

    for (path, expected_sha) in deferred_files {
        match unlink_verified_regular_file(&path, expected_sha) {
            Ok(true) => ctx.outcome.removed_files += 1,
            Ok(false) => {
                ctx.outcome.kept.push(path);
                kept_here = true;
            }
            Err((p, e)) => return Err(OwnedTreeError::Io(p, e)),
        }
    }

    Ok(kept_here)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn g1_require_manifest_keeps_unmanifested_non_empty_folder_and_prunes_empty() {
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

        let empty = tmp.path().join("empty-stage");
        fs::create_dir_all(&empty).unwrap();
        let out_empty = remove_owned_tree(&empty, &policy).unwrap();
        assert!(!empty.exists());
        assert!(out_empty.kept.is_empty());
    }

    #[test]
    fn g1_explicit_macos_and_linux_stage_and_bundle_layouts_work_on_every_os() {
        // Explicitly test macOS bundle layout (`Contents/MacOS/Bareed`,
        // `Contents/Resources/.bareed-version`) under BOTH root and `app/`
        // (stage layout), AND Linux layout (`Bareed`, `.bareed-version`,
        // `app/Bareed`, `app/.bareed-version`), using relative paths only so
        // this runs identically on Windows, Linux, and macOS!
        let macos_policy = OwnedTreePolicy {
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

        // 1. macOS stale stage folder (no manifest) containing only owned bundle -> cleanly removed!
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
        let out = remove_owned_tree(&mac_stage, &macos_policy).unwrap();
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
        let out_u = remove_owned_tree(&mac_stage_user, &macos_policy).unwrap();
        assert!(!mac_stage_user.join("app/Contents/MacOS").exists());
        assert_eq!(out_u.kept, vec![user_res.clone()]);
        assert_eq!(fs::read(&user_res).unwrap(), b"keep-me");

        // 3. Linux stale stage folder (`app/Bareed`, `app/.bareed-version`) -> cleanly removed!
        let linux_policy = OwnedTreePolicy {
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
        let out_l = remove_owned_tree(&lin_stage, &linux_policy).unwrap();
        assert!(out_l.kept.is_empty());
        assert!(!lin_stage.exists());
    }

    #[test]
    fn g1_no_production_remove_dir_all_in_kit_setup_or_uninstaller() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let dirs = [
            workspace_root.join("src"),
            workspace_root.join("setup/src"),
            workspace_root.join("uninstaller/src"),
        ];
        let mut violations = Vec::new();
        for dir in dirs {
            collect_remove_dir_all_violations(&dir, &mut violations);
        }
        assert!(
            violations.is_empty(),
            "G1: production code must never call remove_dir_all on install locations; violations:\n{}",
            violations.join("\n")
        );
    }

    fn collect_remove_dir_all_violations(dir: &Path, violations: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_remove_dir_all_violations(&path, violations);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let Ok(src) = fs::read_to_string(&path) else {
                    continue;
                };
                // Only inspect production code before the file's `#[cfg(test)]`
                // module (and skip comments).
                let prod = src.split("#[cfg(test)]").next().unwrap_or(&src);
                for (idx, line) in prod.lines().enumerate() {
                    let trimmed = line.trim();
                    if trimmed.starts_with("//") || trimmed.starts_with("/*") {
                        continue;
                    }
                    if line.contains("remove_dir_all") {
                        violations.push(format!("{}:{}: {}", path.display(), idx + 1, trimmed));
                    }
                }
            }
        }
    }
}
