// SPDX-License-Identifier: MPL-2.0
//! Per-user install paths, Windows `maktab-setup` handoff (with SHA-256 and
//! optional Authenticode verification), and safe `.tar.gz` extraction / atomic
//! install swap for macOS and Linux.

use super::{
    net::verify_file_sha256,
    status::{Lang, UpdateError, log_event},
    verify::{ReleaseAsset, ensure_private_dir, is_plain_object},
};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    process::{Child, ExitStatus},
};

/// Default maximum total unpacked size when extracting a `.tar.gz` update
/// archive (512 MiB) to guard against decompression bombs.
pub const DEFAULT_MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;

/// How Windows Authenticode signatures are checked before launching a
/// downloaded `<App>Setup-<version>-windows-x64.exe`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthenticodePolicy {
    /// Reject unsigned files and any file with an invalid/untrusted signature.
    /// Recommended for production Certum-signed releases.
    RequireValid,
    /// If an Authenticode signature is present, it must verify as valid and
    /// trusted; unsigned files still pass SHA-256 verification.
    #[default]
    VerifyIfSigned,
    /// Skip Authenticode verification (rely solely on Ed25519 + SHA-256).
    Skip,
}

/// Options for launching a verified Windows `maktab-setup` installer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowsHandoffOptions {
    /// Pass `--quiet` to `maktab-setup` (install without a window).
    pub quiet: bool,
    /// Language passed via `--lang=ar` or `--lang=en`.
    pub lang: Lang,
    /// Wait for setup to exit before returning (for non-self or quiet runs).
    /// Leave `false` when the running app must exit immediately so setup can
    /// replace `%LOCALAPPDATA%\Programs\<App>`.
    pub wait_for_exit: bool,
    /// Authenticode verification policy on Windows.
    pub authenticode: AuthenticodePolicy,
    /// Optional parent process id (`--wait-pid <PID>`) for `maktab-setup` to
    /// wait on before swapping the installation directory.
    pub wait_pid: Option<u32>,
    /// Pass `--relaunch` so `maktab-setup` relaunches `<App>.exe` after a
    /// quiet update succeeds and opens the setup error UI if it fails.
    pub relaunch: bool,
}

impl Default for WindowsHandoffOptions {
    fn default() -> Self {
        Self {
            quiet: false,
            lang: Lang::Ar,
            wait_for_exit: false,
            authenticode: AuthenticodePolicy::VerifyIfSigned,
            wait_pid: None,
            relaunch: false,
        }
    }
}

impl WindowsHandoffOptions {
    /// Recommended options for an in-app self-update handoff: quiet install
    /// that waits for the current process to exit, relaunches the updated app
    /// on success, and surfaces the setup window if installation fails.
    pub fn for_in_app_update(lang: Lang, authenticode: AuthenticodePolicy) -> Self {
        Self {
            quiet: true,
            lang,
            wait_for_exit: false,
            authenticode,
            wait_pid: Some(std::process::id()),
            relaunch: true,
        }
    }
}

/// Result of launching a verified Windows `maktab-setup` installer.
#[derive(Debug)]
pub enum WindowsHandoffResult {
    /// Setup was spawned; the caller should close its window and exit so setup
    /// can replace the install directory.
    Launched(Child),
    /// Setup ran to completion with exit status 0 (`wait_for_exit = true`).
    Completed(ExitStatus),
}

/// A downloaded, SHA-256-verified update artifact on disk ready for install
/// handoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedUpdate {
    /// Target version string (e.g. `"0.8.0"`).
    pub version: String,
    /// Target platform key (`windows-x64`, `macos-arm64`, `linux-x64`).
    pub target: String,
    /// Path to the verified staged installer or archive.
    pub path: PathBuf,
    /// Signed asset metadata used to re-verify right before execution/extract.
    pub asset: ReleaseAsset,
}

fn env_abs_dir(var: &str) -> Result<PathBuf, UpdateError> {
    let path = env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| UpdateError::Io(format!("{var} is not set")))?;
    #[cfg(unix)]
    let path = super::fs_ops::resolve_user_path(&path);
    Ok(path)
}

/// Marker written inside managed Unix/archive installation directories so an
/// updater swap never replaces an arbitrary directory containing user data.
pub const INSTALL_MARKER: &str = ".maktab-install";

/// Manifest written inside managed installation directories listing the
/// SHA-256 hash and normalized relative path of every regular file unpacked
/// from the release archive. Allows unchanged installer-shipped files (such as
/// `NOTICE.txt` or `README.md`) to update cleanly while protecting user-created
/// or user-modified files.
pub const INSTALL_MANIFEST: &str = ".maktab-manifest";

const INSTALL_MANIFEST_HEADER: &str = "maktab-manifest-v1";
const MAX_INSTALL_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_SYMLINK_HOPS: usize = 32;

/// Maximum directory recursion depth permitted by [`scan_install_dir_safety`].
pub const MAX_INSTALL_SCAN_DEPTH: usize = 16;

/// Maximum total directory entries permitted by [`scan_install_dir_safety`].
pub const MAX_INSTALL_SCAN_ENTRIES: usize = 8192;

/// Result of fail-closed scanning of an installation directory before
/// destructive replacement.
///
/// Only [`InstallDirSafety::Clean`] permits removing an old installation
/// directory after an atomic rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallDirSafety {
    /// The directory does not exist, or every entry inside it was scanned
    /// cleanly with no symlinks/reparse points and no unlisted or modified files.
    Clean,
    /// One or more unlisted or user-modified regular files were found.
    ContainsUserFiles(Vec<PathBuf>),
    /// The directory could not be verified clean (symlink/junction/reparse
    /// point present, I/O error, non-directory, special file, non-UTF-8
    /// extension, invalid manifest, or depth/entry limit exceeded).
    Incomplete(String),
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn has_non_utf8_extension(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.to_str().is_none())
}

/// Normalizes a root directory path before calling `fs::symlink_metadata` so
/// trailing separators (`/`, `\`) or trailing `.` segments cannot cause the OS
/// to dereference a symlink at `dir` itself, while preserving filesystem roots
/// (`/` or `C:\`). Never calls `fs::canonicalize`.
fn normalize_root_path(dir: &Path) -> PathBuf {
    let mut comps: Vec<Component<'_>> = dir.components().collect();
    while comps.len() > 1 && matches!(comps.last(), Some(Component::CurDir)) {
        comps.pop();
    }
    let normalized: PathBuf = comps.into_iter().collect();
    if normalized.as_os_str().is_empty() {
        dir.to_path_buf()
    } else {
        normalized
    }
}

fn manifest_rel_display(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_str()?;
                if s.is_empty()
                    || s == "."
                    || s == ".."
                    || s.contains('/')
                    || s.contains('\\')
                    || s.contains('\n')
                    || s.contains('\r')
                    || s.contains('\0')
                {
                    return None;
                }
                parts.push(s);
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn manifest_lookup_key(rel_display: &str) -> String {
    #[cfg(windows)]
    {
        rel_display.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        rel_display.to_owned()
    }
}

fn validate_manifest_rel_str(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains('\\')
        || raw.contains('\0')
        || raw.contains('\r')
        || raw.contains('\n')
    {
        return None;
    }
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
    }
    Some(manifest_lookup_key(raw))
}

fn sha256_regular_file(path: &Path) -> Result<[u8; 32], String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if is_symlink_or_reparse(&meta) {
        return Err(format!(
            "symlink found in install directory: {}",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    let mut file =
        fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)
        .map_err(|e| format!("cannot hash {}: {e}", path.display()))?;
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ScanLimits {
    pub(crate) max_depth: usize,
    pub(crate) max_entries: usize,
    pub(crate) max_manifest_bytes: u64,
}

impl ScanLimits {
    pub(crate) const DEFAULT: Self = Self {
        max_depth: MAX_INSTALL_SCAN_DEPTH,
        max_entries: MAX_INSTALL_SCAN_ENTRIES,
        max_manifest_bytes: MAX_INSTALL_MANIFEST_BYTES,
    };
}

fn load_install_manifest(
    dir: &Path,
    limits: ScanLimits,
) -> Result<Option<BTreeMap<String, [u8; 32]>>, InstallDirSafety> {
    let manifest_path = dir.join(INSTALL_MANIFEST);
    let meta = match fs::symlink_metadata(&manifest_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(InstallDirSafety::Incomplete(format!(
                "cannot inspect install manifest {}: {e}",
                manifest_path.display()
            )));
        }
        Ok(meta) => meta,
    };
    if is_symlink_or_reparse(&meta) {
        return Err(InstallDirSafety::Incomplete(format!(
            "symlink found in install directory: {}",
            manifest_path.display()
        )));
    }
    if !meta.is_file() {
        return Err(InstallDirSafety::Incomplete(format!(
            "install manifest is not a regular file: {}",
            manifest_path.display()
        )));
    }
    if meta.len() > limits.max_manifest_bytes {
        return Err(InstallDirSafety::Incomplete(format!(
            "install manifest exceeds maximum size: {}",
            manifest_path.display()
        )));
    }
    let file = fs::File::open(&manifest_path).map_err(|e| {
        InstallDirSafety::Incomplete(format!(
            "cannot read install manifest {}: {e}",
            manifest_path.display()
        ))
    })?;
    let mut raw = Vec::new();
    file.take(limits.max_manifest_bytes.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|e| {
            InstallDirSafety::Incomplete(format!(
                "cannot read install manifest {}: {e}",
                manifest_path.display()
            ))
        })?;
    if raw.len() as u64 > limits.max_manifest_bytes {
        return Err(InstallDirSafety::Incomplete(format!(
            "install manifest exceeds maximum size: {}",
            manifest_path.display()
        )));
    }
    let text = String::from_utf8(raw).map_err(|_| {
        InstallDirSafety::Incomplete(format!(
            "malformed non-UTF-8 install manifest: {}",
            manifest_path.display()
        ))
    })?;
    let mut lines = text.lines();
    if lines.next() != Some(INSTALL_MANIFEST_HEADER) {
        return Err(InstallDirSafety::Incomplete(format!(
            "malformed install manifest header: {}",
            manifest_path.display()
        )));
    }
    let mut entries = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if entries.len() >= limits.max_entries {
            return Err(InstallDirSafety::Incomplete(format!(
                "install manifest exceeds maximum entry limit: {}",
                manifest_path.display()
            )));
        }
        let bytes = line.as_bytes();
        if bytes.len() < 66 || bytes[64] != b' ' {
            return Err(InstallDirSafety::Incomplete(format!(
                "malformed install manifest entry in {}",
                manifest_path.display()
            )));
        }
        let hex_part = &line[..64];
        let rel_part = &line[65..];
        let digest: [u8; 32] = super::verify::decode_hex(hex_part).map_err(|_| {
            InstallDirSafety::Incomplete(format!(
                "malformed SHA-256 in install manifest {}",
                manifest_path.display()
            ))
        })?;
        let key = validate_manifest_rel_str(rel_part).ok_or_else(|| {
            InstallDirSafety::Incomplete(format!(
                "invalid relative path in install manifest {}",
                manifest_path.display()
            ))
        })?;
        if entries.insert(key, digest).is_some() {
            return Err(InstallDirSafety::Incomplete(format!(
                "duplicate entry in install manifest {}",
                manifest_path.display()
            )));
        }
    }
    Ok(Some(entries))
}

fn write_install_manifest_with_limits(root: &Path, limits: ScanLimits) -> Result<(), UpdateError> {
    let norm_root = normalize_root_path(root);
    let manifest_path = norm_root.join(INSTALL_MANIFEST);
    match fs::symlink_metadata(&manifest_path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) || !meta.is_file() {
                return Err(UpdateError::UnsafePath(format!(
                    "refusing to overwrite non-regular manifest path {}",
                    manifest_path.display()
                )));
            }
            let digest = sha256_regular_file(&manifest_path)
                .map_err(|_| UpdateError::UnsafePath(manifest_path.display().to_string()))?;
            if !matches!(load_install_manifest(&norm_root, limits), Ok(Some(_))) {
                return Err(UpdateError::UnsafePath(manifest_path.display().to_string()));
            }
            super::fs_ops::remove_verified(&manifest_path, digest)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    // Reserve one entry slot for `.maktab-manifest` itself so the staged
    // directory stays within `limits.max_entries` after writing the manifest.
    let mut visited_entries: usize = 1;
    if visited_entries > limits.max_entries {
        return Err(UpdateError::UnsafeArchive(format!(
            "staged update exceeds maximum entry limit ({}): {}",
            limits.max_entries,
            norm_root.display()
        )));
    }

    let mut stack: Vec<(PathBuf, usize)> = vec![(norm_root.clone(), 0)];
    let mut records: Vec<(String, String)> = Vec::new();
    while let Some((current, depth)) = stack.pop() {
        for entry_res in fs::read_dir(&current)? {
            let entry = entry_res?;
            let path = entry.path();
            let rel = path
                .strip_prefix(&norm_root)
                .map_err(|e| UpdateError::Io(e.to_string()))?;
            if rel == Path::new(INSTALL_MANIFEST) {
                continue;
            }
            visited_entries += 1;
            if visited_entries > limits.max_entries {
                return Err(UpdateError::UnsafeArchive(format!(
                    "staged update exceeds maximum entry limit ({}): {}",
                    limits.max_entries,
                    norm_root.display()
                )));
            }
            let meta = fs::symlink_metadata(&path)?;
            if is_symlink_or_reparse(&meta) {
                return Err(UpdateError::UnsafeArchive(format!(
                    "symlink found in staged update: {}",
                    path.display()
                )));
            }
            if meta.is_dir() {
                let next_depth = depth + 1;
                if next_depth > limits.max_depth {
                    return Err(UpdateError::UnsafeArchive(format!(
                        "staged update exceeds maximum scan depth ({}): {}",
                        limits.max_depth,
                        path.display()
                    )));
                }
                stack.push((path, next_depth));
            } else if meta.is_file() {
                if has_non_utf8_extension(&path) {
                    return Err(UpdateError::UnsafeArchive(format!(
                        "file with non-UTF-8 extension in staged update: {}",
                        path.display()
                    )));
                }
                let rel_display = manifest_rel_display(rel).ok_or_else(|| {
                    UpdateError::UnsafeArchive(format!(
                        "invalid relative path in staged update: {}",
                        path.display()
                    ))
                })?;
                let digest = sha256_regular_file(&path).map_err(UpdateError::Io)?;
                records.push((rel_display, super::verify::encode_hex(&digest)));
            } else {
                return Err(UpdateError::UnsafeArchive(format!(
                    "unexpected non-regular entry in staged update: {}",
                    path.display()
                )));
            }
        }
    }
    records.sort_by(|a, b| a.0.cmp(&b.0));

    let mut content = String::from(INSTALL_MANIFEST_HEADER);
    content.push('\n');
    if content.len() as u64 > limits.max_manifest_bytes {
        return Err(UpdateError::UnsafeArchive(format!(
            "staged install manifest exceeds maximum size ({} bytes): {}",
            limits.max_manifest_bytes,
            manifest_path.display()
        )));
    }
    for (rel, hex) in records {
        let line_bytes = (hex.len() + 1 + rel.len() + 1) as u64;
        if (content.len() as u64).saturating_add(line_bytes) > limits.max_manifest_bytes {
            return Err(UpdateError::UnsafeArchive(format!(
                "staged install manifest exceeds maximum size ({} bytes): {}",
                limits.max_manifest_bytes,
                manifest_path.display()
            )));
        }
        content.push_str(&hex);
        content.push(' ');
        content.push_str(&rel);
        content.push('\n');
    }
    super::fs_ops::write_streamed(&manifest_path, &mut content.as_bytes())?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn write_install_manifest(root: &Path) -> Result<(), UpdateError> {
    write_install_manifest_with_limits(root, ScanLimits::DEFAULT)
}

#[derive(Debug)]
struct VerifiedFile {
    path: PathBuf,
    manifest_sha256: Option<[u8; 32]>,
}

#[derive(Debug, Default)]
struct VerifiedInstallSnapshot {
    files: Vec<VerifiedFile>,
    dirs_bottom_up: Vec<PathBuf>,
}

fn describe_install_dir_unsafety(safety: &InstallDirSafety) -> String {
    match safety {
        InstallDirSafety::Clean => "clean".to_owned(),
        InstallDirSafety::ContainsUserFiles(files) => {
            if let Some(first) = files.first() {
                if files.len() == 1 {
                    format!("contains user or modified file {}", first.display())
                } else {
                    format!(
                        "contains {} user or modified files (including {})",
                        files.len(),
                        first.display()
                    )
                }
            } else {
                "contains user or modified files".to_owned()
            }
        }
        InstallDirSafety::Incomplete(reason) => reason.clone(),
    }
}

/// Fail-closed scanner verifying that `dir` contains no symlinks, Windows
/// junctions/reparse points, unreadable entries, excessive nesting/size,
/// non-UTF-8 extensions, modified manifest-listed files, or unowned
/// user-document files before an updater replaces or removes it.
pub fn scan_install_dir_safety(dir: &Path) -> InstallDirSafety {
    scan_install_dir_safety_with_limits(dir, MAX_INSTALL_SCAN_DEPTH, MAX_INSTALL_SCAN_ENTRIES)
}

pub(crate) fn scan_install_dir_safety_with_limits(
    dir: &Path,
    max_depth: usize,
    max_entries: usize,
) -> InstallDirSafety {
    let limits = ScanLimits {
        max_depth,
        max_entries,
        max_manifest_bytes: MAX_INSTALL_MANIFEST_BYTES,
    };
    scan_install_dir_safety_for_limits(dir, limits)
}

fn scan_install_dir_safety_for_limits(dir: &Path, limits: ScanLimits) -> InstallDirSafety {
    match scan_install_dir_snapshot(dir, limits, None) {
        Ok(_) => InstallDirSafety::Clean,
        Err(unsafe_state) => unsafe_state,
    }
}

fn scan_install_dir_snapshot(
    dir: &Path,
    limits: ScanLimits,
    pre_manifest_exe: Option<&Path>,
) -> Result<VerifiedInstallSnapshot, InstallDirSafety> {
    let max_depth = limits.max_depth;
    let max_entries = limits.max_entries;
    let _span = tracing::debug_span!(
        "scan_install_dir_safety",
        dir = %dir.display(),
        max_depth,
        max_entries
    )
    .entered();

    let norm_dir = normalize_root_path(dir);
    let root_meta = match fs::symlink_metadata(&norm_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(VerifiedInstallSnapshot::default());
        }
        Err(e) => {
            return Err(InstallDirSafety::Incomplete(format!(
                "cannot inspect install directory {}: {e}",
                norm_dir.display()
            )));
        }
        Ok(meta) => meta,
    };
    if is_symlink_or_reparse(&root_meta) {
        return Err(InstallDirSafety::Incomplete(format!(
            "symlink found in install directory: {}",
            norm_dir.display()
        )));
    }
    if !root_meta.is_dir() {
        return Err(InstallDirSafety::Incomplete(format!(
            "install path is not a directory: {}",
            norm_dir.display()
        )));
    }

    let manifest = load_install_manifest(&norm_dir, limits)?;
    let manifest_path = norm_dir.join(INSTALL_MANIFEST);
    let marker_path = norm_dir.join(INSTALL_MARKER);

    let mut stack: Vec<(PathBuf, usize)> = vec![(norm_dir.clone(), 0)];
    let mut dirs_by_depth: Vec<(usize, PathBuf)> = vec![(0, norm_dir.clone())];
    let mut files: Vec<VerifiedFile> = Vec::new();
    let mut marker_file: Option<VerifiedFile> = None;
    let mut manifest_file: Option<VerifiedFile> = None;
    let mut visited_entries: usize = 0;
    let mut user_files: Vec<PathBuf> = Vec::new();

    while let Some((current, depth)) = stack.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(e) => {
                return Err(InstallDirSafety::Incomplete(format!(
                    "cannot read directory {}: {e}",
                    current.display()
                )));
            }
        };
        for entry_res in entries {
            let entry = match entry_res {
                Ok(entry) => entry,
                Err(e) => {
                    return Err(InstallDirSafety::Incomplete(format!(
                        "error reading entry in {}: {e}",
                        current.display()
                    )));
                }
            };
            visited_entries += 1;
            if visited_entries > max_entries {
                return Err(InstallDirSafety::Incomplete(format!(
                    "install directory exceeds maximum entry limit ({max_entries}): {}",
                    norm_dir.display()
                )));
            }
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) => {
                    return Err(InstallDirSafety::Incomplete(format!(
                        "cannot inspect {}: {e}",
                        path.display()
                    )));
                }
            };
            if is_symlink_or_reparse(&meta) {
                return Err(InstallDirSafety::Incomplete(format!(
                    "symlink found in install directory: {}",
                    path.display()
                )));
            }
            if meta.is_dir() {
                let is_manifest_file = manifest.as_ref().is_some_and(|map| {
                    let Some(rel) = path.strip_prefix(&norm_dir).ok() else {
                        return false;
                    };
                    let Some(display) = manifest_rel_display(rel) else {
                        return false;
                    };
                    map.contains_key(&manifest_lookup_key(&display))
                });
                if is_manifest_file {
                    return Err(InstallDirSafety::Incomplete(format!(
                        "manifest-listed file replaced by directory: {}",
                        path.display()
                    )));
                }
                let next_depth = depth + 1;
                if next_depth > max_depth {
                    return Err(InstallDirSafety::Incomplete(format!(
                        "install directory exceeds maximum scan depth ({max_depth}): {}",
                        path.display()
                    )));
                }
                let dir_owned = manifest.as_ref().is_none_or(|map| {
                    let Some(rel) = path.strip_prefix(&norm_dir).ok() else {
                        return false;
                    };
                    let Some(display) = manifest_rel_display(rel) else {
                        return false;
                    };
                    let prefix = format!("{}/", manifest_lookup_key(&display));
                    map.keys().any(|k| k.starts_with(&prefix))
                });
                if dir_owned {
                    dirs_by_depth.push((next_depth, path.clone()));
                }
                stack.push((path, next_depth));
            } else if meta.is_file() {
                if path == manifest_path {
                    manifest_file = Some(VerifiedFile {
                        manifest_sha256: Some(
                            sha256_regular_file(&path).map_err(InstallDirSafety::Incomplete)?,
                        ),
                        path,
                    });
                    continue;
                }
                if has_non_utf8_extension(&path) {
                    return Err(InstallDirSafety::Incomplete(format!(
                        "file with non-UTF-8 extension in install directory: {}",
                        path.display()
                    )));
                }
                let expected_digest = manifest.as_ref().and_then(|map| {
                    let rel = path.strip_prefix(&norm_dir).ok()?;
                    let display = manifest_rel_display(rel)?;
                    let key = manifest_lookup_key(&display);
                    map.get(&key).copied()
                });
                let is_marker = path == marker_path;
                if let Some(expected) = expected_digest {
                    let actual =
                        sha256_regular_file(&path).map_err(InstallDirSafety::Incomplete)?;
                    if actual == expected {
                        let vf = VerifiedFile {
                            path,
                            manifest_sha256: Some(expected),
                        };
                        if is_marker {
                            marker_file = Some(vf);
                        } else {
                            files.push(vf);
                        }
                    } else {
                        user_files.push(path);
                    }
                } else if manifest.is_none() && is_marker && is_valid_install_marker(&path) {
                    marker_file = Some(VerifiedFile {
                        manifest_sha256: Some(
                            sha256_regular_file(&path).map_err(InstallDirSafety::Incomplete)?,
                        ),
                        path,
                    });
                } else if manifest.is_none()
                    && let Some(rel_exe) = pre_manifest_exe
                    && path == norm_dir.join(rel_exe)
                    && let Some(app) = rel_exe.file_stem().and_then(|s| s.to_str())
                    && let Some(digest) = super::owned_tree::signed_legacy_executable(&path, app)
                {
                    files.push(VerifiedFile {
                        manifest_sha256: Some(digest),
                        path,
                    });
                } else {
                    // Unified rule: NEVER treat an unlisted file as removable
                    // based on its extension. `.zip`, `.json`, `.db`, `.txt`,
                    // `.pdf`, or any other unlisted file is kept untouched!
                    user_files.push(path);
                }
            } else {
                return Err(InstallDirSafety::Incomplete(format!(
                    "unexpected non-regular entry in install directory: {}",
                    path.display()
                )));
            }
        }
    }

    if !user_files.is_empty() {
        user_files.sort();
        return Err(InstallDirSafety::ContainsUserFiles(user_files));
    }

    if let Some(vf) = marker_file {
        files.push(vf);
    }
    if let Some(vf) = manifest_file {
        files.push(vf);
    }
    dirs_by_depth.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let dirs_bottom_up = dirs_by_depth.into_iter().map(|(_, p)| p).collect();
    Ok(VerifiedInstallSnapshot {
        files,
        dirs_bottom_up,
    })
}

fn is_valid_install_marker(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() || meta.len() == 0 || meta.len() > 256 {
        return false;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let mut has_app = false;
    let mut has_version = false;
    for line in text.lines() {
        if let Some(app) = line.strip_prefix("app=") {
            if app.is_empty() {
                return false;
            }
            has_app = true;
        } else if let Some(ver) = line.strip_prefix("version=") {
            if semver::Version::parse(ver.trim().trim_start_matches('v')).is_err() {
                return false;
            }
            has_version = true;
        } else {
            return false;
        }
    }
    has_app && has_version
}

fn verify_file_for_unlink(vf: &VerifiedFile) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(&vf.path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(format!(
                "cannot re-verify {} before removal: {e}",
                vf.path.display()
            ));
        }
        Ok(meta) => meta,
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return Err(format!(
            "refusing to unlink non-regular entry {}",
            vf.path.display()
        ));
    }
    if has_non_utf8_extension(&vf.path) {
        return Err(format!(
            "refusing to unlink file with non-UTF-8 extension {}",
            vf.path.display()
        ));
    }
    if let Some(expected) = vf.manifest_sha256 {
        let actual = sha256_regular_file(&vf.path)?;
        if actual != expected {
            return Err(format!(
                "refusing to unlink modified file {}",
                vf.path.display()
            ));
        }
    }
    Ok(true)
}

fn is_transient_fs_error(e: &std::io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// Removes a verified installation directory without ever calling recursive
/// `fs::remove_dir_all`.
///
/// 1. Scans `dir` fail-closed and captures the exact snapshot of verified
///    regular files and subdirectories.
/// 2. Unlinks ONLY the files in that snapshot, re-verifying non-symlink regular
///    file status, extension safety, and manifest SHA-256 immediately before
///    EVERY `fs::remove_file` attempt (including retries).
/// 3. Removes subdirectories strictly bottom-up with `fs::remove_dir`,
///    re-verifying directory status before each attempt, so any concurrently
///    created file causes `DirectoryNotEmpty` and stays intact.
pub(crate) fn remove_verified_install_dir(dir: &Path) -> Result<(), String> {
    remove_verified_install_dir_with_hook_for(dir, None, || {})
}

#[cfg(test)]
pub(crate) fn remove_verified_install_dir_with_hook(
    dir: &Path,
    before_delete: impl FnOnce(),
) -> Result<(), String> {
    remove_verified_install_dir_with_hook_for(dir, None, before_delete)
}

pub(crate) fn remove_verified_install_dir_with_hook_for(
    dir: &Path,
    pre_manifest_exe: Option<&Path>,
    before_delete: impl FnOnce(),
) -> Result<(), String> {
    remove_verified_install_dir_inner(
        dir,
        pre_manifest_exe,
        before_delete,
        super::fs_ops::remove_verified,
        super::fs_ops::remove_dir,
        is_transient_fs_error,
        |_, _| super::fs_ops::sleep_retry(std::time::Duration::from_millis(100)),
    )
}

fn remove_verified_install_dir_inner(
    dir: &Path,
    pre_manifest_exe: Option<&Path>,
    before_delete: impl FnOnce(),
    mut remove_file_op: impl FnMut(&Path, [u8; 32]) -> std::io::Result<()>,
    mut remove_dir_op: impl FnMut(&Path) -> std::io::Result<()>,
    should_retry: impl Fn(&std::io::Error) -> bool,
    mut on_retry: impl FnMut(&Path, u32),
) -> Result<(), String> {
    let snapshot = scan_install_dir_snapshot(dir, ScanLimits::DEFAULT, pre_manifest_exe)
        .map_err(|unsafe_state| describe_install_dir_unsafety(&unsafe_state))?;
    before_delete();

    let mut removed_any = false;
    for vf in &snapshot.files {
        let mut tries = 0u32;
        loop {
            if !verify_file_for_unlink(vf)? {
                break;
            }
            match remove_file_op(
                &vf.path,
                vf.manifest_sha256.ok_or("Missing file ownership proof")?,
            ) {
                Ok(()) => {
                    removed_any = true;
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) if should_retry(&e) && tries < 20 => {
                    tries += 1;
                    on_retry(&vf.path, tries);
                }
                Err(e) => {
                    return Err(format!("cannot remove file {}: {e}", vf.path.display()));
                }
            }
        }
    }

    if !removed_any && !dir.join(INSTALL_MANIFEST).is_file() {
        // Never remove empty unmanifested directories when zero files were removed.
        return Ok(());
    }

    for sub_dir in &snapshot.dirs_bottom_up {
        let mut tries = 0u32;
        loop {
            let meta = match fs::symlink_metadata(sub_dir) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => {
                    return Err(format!(
                        "cannot re-verify directory {} before removal: {e}",
                        sub_dir.display()
                    ));
                }
                Ok(meta) => meta,
            };
            if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                return Err(format!(
                    "refusing to remove non-directory {}",
                    sub_dir.display()
                ));
            }
            match remove_dir_op(sub_dir) {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) if should_retry(&e) && tries < 20 => {
                    tries += 1;
                    on_retry(sub_dir, tries);
                }
                Err(e) => {
                    return Err(format!(
                        "cannot remove directory {}: {e}",
                        sub_dir.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn remove_verified_install_dir_for_retry_test(
    dir: &Path,
    mut remove_file_op: impl FnMut(&Path) -> std::io::Result<()>,
    should_retry: impl Fn(&std::io::Error) -> bool,
    on_retry: impl FnMut(&Path, u32),
) -> Result<(), String> {
    remove_verified_install_dir_inner(
        dir,
        None,
        || {},
        |p, _| remove_file_op(p),
        |p| fs::remove_dir(p),
        should_retry,
        on_retry,
    )
}

/// Ownership guard for staging directories that immediately disarms
/// `tempfile::TempDir`'s implicit `fs::remove_dir_all` via `TempDir::keep()`
/// and cleans up via [`remove_verified_install_dir`] on drop unless disarmed
/// by [`Self::into_path`].
pub(crate) struct VerifiedTempDir {
    path: Option<PathBuf>,
    manifest_subdir: Option<PathBuf>,
}

impl VerifiedTempDir {
    pub(crate) fn new_in(parent: &Path, prefix: &str) -> std::io::Result<Self> {
        let path = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(parent)?
            .keep();
        Ok(Self {
            path: Some(path),
            manifest_subdir: None,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("VerifiedTempDir path accessed after into_path")
    }

    pub(crate) fn set_manifest_subdir(&mut self, subdir: PathBuf) {
        self.manifest_subdir = Some(subdir);
    }

    fn into_path(mut self) -> PathBuf {
        self.manifest_subdir = None;
        self.path
            .take()
            .expect("VerifiedTempDir::into_path called twice")
    }
}

impl Drop for VerifiedTempDir {
    fn drop(&mut self) {
        let Some(root) = self.path.take() else {
            return;
        };
        if let Some(sub) = self.manifest_subdir.take() {
            if remove_verified_install_dir(&sub).is_err() {
                return;
            }
            // We just removed our own staged payload subdir; remove the now-empty
            // wrapper directory cleanly (will fail harmlessly if non-empty).
            let _ = super::fs_ops::remove_dir(&root);
            return;
        }
        let _ = remove_verified_install_dir(&root);
    }
}

fn absolutize(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        Some(env::current_dir().ok()?.join(path))
    }
}

#[derive(Clone, Debug)]
enum OwnedComp {
    Prefix(OsString),
    RootDir,
    CurDir,
    ParentDir,
    Normal(OsString),
}

fn to_owned_components(path: &Path) -> Vec<OwnedComp> {
    path.components()
        .map(|comp| match comp {
            Component::Prefix(p) => OwnedComp::Prefix(p.as_os_str().to_os_string()),
            Component::RootDir => OwnedComp::RootDir,
            Component::CurDir => OwnedComp::CurDir,
            Component::ParentDir => OwnedComp::ParentDir,
            Component::Normal(part) => OwnedComp::Normal(part.to_os_string()),
        })
        .collect()
}

fn build_path(prefix: Option<&OsStr>, has_root: bool, segments: &[OsString]) -> PathBuf {
    let mut out = PathBuf::new();
    if let Some(pre) = prefix {
        let mut root = pre.to_os_string();
        if has_root {
            root.push(std::path::MAIN_SEPARATOR_STR);
        }
        out.push(root);
    } else if has_root {
        out.push(std::path::MAIN_SEPARATOR_STR);
    }
    for seg in segments {
        out.push(seg);
    }
    out
}

/// Canonicalizes the deepest existing prefix of an already-symlink-resolved,
/// `..`-free path (normalizing platform representations like Windows 8.3 short
/// names and verbatim prefixes).
fn canonicalize_resolved_prefix(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut comps: Vec<Component<'_>> = path.components().collect();
    let mut tail: Vec<OsString> = Vec::new();
    while let Some(last) = comps.pop() {
        match last {
            Component::Normal(part) => tail.push(part.to_os_string()),
            _ => break,
        }
        if comps.is_empty() {
            break;
        }
        let prefix: PathBuf = comps.iter().collect();
        if let Ok(mut resolved) = fs::canonicalize(&prefix) {
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
    }
    path.to_path_buf()
}

/// Walks `path` component-by-component from root, following symlink/reparse
/// chains up to [`MAX_SYMLINK_HOPS`] even when the final target does not exist
/// yet, preserving `..` order relative to resolved symlink targets.
fn resolve_path_following_symlinks(path: &Path) -> Option<PathBuf> {
    let abs = absolutize(path)?;
    let mut queue: VecDeque<OwnedComp> = to_owned_components(&abs).into();
    let mut prefix: Option<OsString> = None;
    let mut has_root = false;
    let mut segments: Vec<OsString> = Vec::new();
    let mut hops: usize = 0;

    while let Some(comp) = queue.pop_front() {
        match comp {
            OwnedComp::Prefix(pre) => {
                prefix = Some(pre);
                has_root = false;
                segments.clear();
            }
            OwnedComp::RootDir => {
                has_root = true;
                segments.clear();
            }
            OwnedComp::CurDir => {}
            OwnedComp::ParentDir => {
                segments.pop();
            }
            OwnedComp::Normal(part) => {
                let mut candidate = build_path(prefix.as_deref(), has_root, &segments);
                candidate.push(&part);
                if fs::symlink_metadata(&candidate).is_ok_and(|m| is_symlink_or_reparse(&m))
                    && let Ok(target) = fs::read_link(&candidate)
                {
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS {
                        return None;
                    }
                    let target_comps = to_owned_components(&target);
                    for tc in target_comps.into_iter().rev() {
                        queue.push_front(tc);
                    }
                    continue;
                }
                segments.push(part);
            }
        }
    }

    let resolved = build_path(prefix.as_deref(), has_root, &segments);
    if resolved.as_os_str().is_empty() {
        return None;
    }
    Some(canonicalize_resolved_prefix(&resolved))
}

#[cfg(windows)]
pub(super) fn normalized_starts_with(candidate: &Path, base: &Path) -> bool {
    #[derive(PartialEq, Eq)]
    enum NormComp {
        Disk(u8),
        Unc(String, String),
        Verbatim(String),
        Device(String),
        Root,
        Normal(String),
        Parent,
    }
    fn normalize(path: &Path) -> Vec<NormComp> {
        use std::path::Prefix;
        let mut out = Vec::new();
        for comp in path.components() {
            match comp {
                Component::Prefix(p) => match p.kind() {
                    Prefix::VerbatimDisk(d) | Prefix::Disk(d) => {
                        out.push(NormComp::Disk(d.to_ascii_lowercase()));
                    }
                    Prefix::VerbatimUNC(srv, shr) | Prefix::UNC(srv, shr) => {
                        out.push(NormComp::Unc(
                            srv.to_string_lossy().to_lowercase(),
                            shr.to_string_lossy().to_lowercase(),
                        ));
                    }
                    Prefix::Verbatim(v) => {
                        out.push(NormComp::Verbatim(v.to_string_lossy().to_lowercase()));
                    }
                    Prefix::DeviceNS(v) => {
                        out.push(NormComp::Device(v.to_string_lossy().to_lowercase()));
                    }
                },
                Component::RootDir => out.push(NormComp::Root),
                Component::CurDir => {}
                Component::ParentDir => out.push(NormComp::Parent),
                Component::Normal(part) => {
                    out.push(NormComp::Normal(part.to_string_lossy().to_lowercase()));
                }
            }
        }
        out
    }
    let cand = normalize(candidate);
    let base = normalize(base);
    !base.is_empty() && cand.len() >= base.len() && cand[..base.len()] == base[..]
}

#[cfg(not(windows))]
pub(super) fn normalized_starts_with(candidate: &Path, base: &Path) -> bool {
    candidate.starts_with(base)
}

/// Returns `true` when `path` lies inside (or equals) `dir`.
///
/// Checks:
/// - the canonicalized target `path` itself when it exists,
/// - the full component-by-component symlink chain (bounded by
///   [`MAX_SYMLINK_HOPS`], catching chained dangling symlinks and chained
///   directory symlinks with `..` without hanging on cycles),
/// - the independently resolved parent directory without following a leaf
///   symlink (catching symlinks inside `dir` pointing outside `dir`), and
/// - on Windows, Win32 lexical `..`-collapsed resolution plus case-insensitive
///   and verbatim-prefix (`\\?\`) normalization.
pub fn path_is_inside_dir(path: &Path, dir: &Path) -> bool {
    let Some(canon_dir) = resolve_path_following_symlinks(dir) else {
        return false;
    };
    let Some(abs_path) = absolutize(path) else {
        return false;
    };

    // 1. Canonicalized target path itself when it exists (catches symlinks
    //    outside `dir` resolving to a target inside `dir`).
    if let Ok(canon_target) = fs::canonicalize(&abs_path)
        && normalized_starts_with(&canon_target, &canon_dir)
    {
        return true;
    }

    // 2. Bounded component-by-component symlink resolution (catches chained
    //    dangling symlinks and chained directory symlinks with `..`).
    if let Some(resolved) = resolve_path_following_symlinks(&abs_path)
        && normalized_starts_with(&resolved, &canon_dir)
    {
        return true;
    }

    // 3. Independently resolved parent directory without following a leaf
    //    symlink (catches symlinks inside `dir` pointing outside `dir`).
    let mut comps: Vec<Component<'_>> = abs_path.components().collect();
    while comps.len() > 1 && matches!(comps.last(), Some(Component::CurDir)) {
        comps.pop();
    }
    if matches!(comps.last(), Some(Component::Normal(_))) {
        comps.pop();
        if !comps.is_empty() {
            let parent: PathBuf = comps.iter().collect();
            if let Some(canon_parent) = resolve_path_following_symlinks(&parent)
                && normalized_starts_with(&canon_parent, &canon_dir)
            {
                return true;
            }
        }
    }

    // 4. On Windows, non-verbatim Win32 APIs (CreateFileW, etc.) collapse `..`
    //    lexically BEFORE traversing junctions/symlinks (so
    //    `Install\junc_out\..\sibling.xlsx` resolves to `Install\sibling.xlsx`).
    #[cfg(windows)]
    {
        if let Some(collapsed) = lexical_collapse_win32(&abs_path) {
            if let Some(resolved) = resolve_path_following_symlinks(&collapsed)
                && normalized_starts_with(&resolved, &canon_dir)
            {
                return true;
            }
            if let Some(parent) = collapsed.parent()
                && let Some(canon_parent) = resolve_path_following_symlinks(parent)
                && normalized_starts_with(&canon_parent, &canon_dir)
            {
                return true;
            }
        }
    }

    false
}

#[cfg(windows)]
fn lexical_collapse_win32(path: &Path) -> Option<PathBuf> {
    use std::path::Prefix;
    let mut has_parent = false;
    let mut out: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                if matches!(
                    p.kind(),
                    Prefix::Verbatim(_) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _)
                ) {
                    return None;
                }
                out.push(comp);
            }
            Component::RootDir => out.push(comp),
            Component::CurDir => {}
            Component::ParentDir => {
                has_parent = true;
                if matches!(out.last(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::Normal(_) => out.push(comp),
        }
    }
    if !has_parent || out.is_empty() {
        return None;
    }
    Some(out.into_iter().collect())
}

/// Default per-user installation folder for `app_name`:
/// - Windows: `%LOCALAPPDATA%\Programs\<App>` (matching `maktab-setup` and `suite.rs`)
/// - macOS: `$HOME/Library/Application Support/HamzaLabs/<App>/app`
///   (dedicated app directory; release `.tar.gz` ships the executable and supporting
///   files rather than a `.app` bundle layout)
/// - Linux: `$XDG_DATA_HOME/HamzaLabs/<App>/app` or `$HOME/.local/share/HamzaLabs/<App>/app`
///   (dedicated managed subfolder, separate from any user data)
pub fn default_install_dir(app_name: &str) -> Result<PathBuf, UpdateError> {
    #[cfg(windows)]
    {
        Ok(env_abs_dir("LOCALAPPDATA")?.join("Programs").join(app_name))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(env_abs_dir("HOME")?
            .join("Library/Application Support/HamzaLabs")
            .join(app_name)
            .join("app"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = env_abs_dir("XDG_DATA_HOME") {
            return Ok(xdg.join("HamzaLabs").join(app_name).join("app"));
        }
        Ok(env_abs_dir("HOME")?
            .join(".local/share/HamzaLabs")
            .join(app_name)
            .join("app"))
    }
}

/// If a previous archive swap was interrupted after moving `install_dir` aside
/// to a `.{app_name}-old-*` sibling backup, restores that backup into `install_dir`.
/// Returns `Ok(true)` if a backup was restored.
pub fn recover_interrupted_install(
    install_dir: &Path,
    app_name: &str,
) -> Result<bool, UpdateError> {
    if install_dir.exists() {
        return Ok(false);
    }
    let Some(parent) = install_dir.parent() else {
        return Ok(false);
    };
    if !parent.is_dir() {
        return Ok(false);
    }
    let prefix = format!(".{app_name}-old-");
    let mut backups: Vec<PathBuf> = fs::read_dir(parent)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix))
                && is_plain_object(p, true).unwrap_or(false)
                && is_plain_object(&p.join(INSTALL_MARKER), false).unwrap_or(false)
        })
        .collect();
    if backups.len() > 1 {
        return Err(UpdateError::Io(format!(
            "multiple interrupted install backups found for {app_name} under {}",
            parent.display()
        )));
    }
    if let Some(aside) = backups.pop() {
        settle_fs(|| super::fs_ops::rename(&aside, install_dir))?;
        return Ok(true);
    }
    Ok(false)
}

/// Default per-user update staging/cache folder for `app_name`:
/// - Windows: `%LOCALAPPDATA%\<App>\updates`
/// - macOS: `$HOME/Library/Caches/<App>/updates`
/// - Linux: `$XDG_CACHE_HOME/<App>/updates` or `$HOME/.cache/<App>/updates`
pub fn default_staging_dir(app_name: &str) -> Result<PathBuf, UpdateError> {
    #[cfg(windows)]
    {
        Ok(env_abs_dir("LOCALAPPDATA")?.join(app_name).join("updates"))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(env_abs_dir("HOME")?
            .join("Library/Caches")
            .join(app_name)
            .join("updates"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = env_abs_dir("XDG_CACHE_HOME") {
            return Ok(xdg.join(app_name).join("updates"));
        }
        Ok(env_abs_dir("HOME")?
            .join(".cache")
            .join(app_name)
            .join("updates"))
    }
}

/// Builds the exact command-line arguments accepted by `maktab-setup`
/// (`setup/src/main.rs`): optional `--quiet` followed by `--lang=ar` or
/// `--lang=en`.
pub fn build_windows_setup_args(quiet: bool, lang: Lang) -> Vec<String> {
    build_windows_setup_args_for_options(WindowsHandoffOptions {
        quiet,
        lang,
        ..WindowsHandoffOptions::default()
    })
}

/// Builds the full `maktab-setup` command-line arguments for `options`,
/// including optional `--wait-pid <PID>` and `--relaunch`.
pub fn build_windows_setup_args_for_options(options: WindowsHandoffOptions) -> Vec<String> {
    let mut args = Vec::with_capacity(5);
    if options.quiet {
        args.push("--quiet".to_owned());
    }
    args.push(options.lang.setup_flag().to_owned());
    if let Some(pid) = options.wait_pid {
        args.push("--wait-pid".to_owned());
        args.push(pid.to_string());
    }
    if options.relaunch {
        args.push("--relaunch".to_owned());
    }
    args
}

/// Checks whether an Authenticode signer X.500 subject string matches the
/// required publisher common name exactly.
pub fn publisher_subject_matches(subject: &str, expected_publisher: &str) -> bool {
    super::install_paths::publisher_common_name_matches(subject, expected_publisher)
}

/// Verifies the Windows Authenticode signature of `path` using `WinVerifyTrust`
/// according to `policy`. On non-Windows platforms this is a no-op under
/// `VerifyIfSigned`/`Skip` and returns `AuthenticodeFailed` under
/// `RequireValid`.
pub fn verify_authenticode(path: &Path, policy: AuthenticodePolicy) -> Result<(), UpdateError> {
    verify_authenticode_with_publisher(path, policy, None)
}

/// Verifies the Windows Authenticode signature of `path` using `WinVerifyTrust`
/// and, when `expected_publisher` is `Some`, extracts the signer certificate
/// subject from the embedded PKCS#7 signature and verifies it matches
/// `expected_publisher`.
pub fn verify_authenticode_with_publisher(
    path: &Path,
    policy: AuthenticodePolicy,
    expected_publisher: Option<&str>,
) -> Result<(), UpdateError> {
    verify_trust(path, policy, expected_publisher, false)
}

/// Like [`verify_authenticode_with_publisher`] with a required signature, and
/// Windows must also learn from the issuers that no certificate of the chain
/// is revoked. No answer is an error too. This may use the network.
pub fn verify_authenticode_not_revoked(path: &Path, publisher: &str) -> Result<(), UpdateError> {
    verify_trust(
        path,
        AuthenticodePolicy::RequireValid,
        Some(publisher),
        true,
    )?;
    #[cfg(windows)]
    require_not_revoked(path)?;
    Ok(())
}

/// What `WinVerifyTrust` is told about revocation: the checks and the flags.
#[cfg(windows)]
fn revocation_checks(ask: bool) -> (u32, u32) {
    use windows_sys::Win32::Security::WinTrust::{
        WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT, WTD_REVOKE_NONE, WTD_REVOKE_WHOLECHAIN,
    };
    if ask {
        (
            WTD_REVOKE_WHOLECHAIN,
            WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT,
        )
    } else {
        (WTD_REVOKE_NONE, 0)
    }
}

fn verify_trust(
    path: &Path,
    policy: AuthenticodePolicy,
    expected_publisher: Option<&str>,
    ask_revocation: bool,
) -> Result<(), UpdateError> {
    if policy == AuthenticodePolicy::Skip {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;
        use windows_sys::Win32::Security::WinTrust::{
            WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
            WTD_CHOICE_FILE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
            WinVerifyTrust,
        };

        // TRUST_E_NOSIGNATURE (0x800B0100) as i32.
        const TRUST_E_NOSIGNATURE: i32 = 0x800B_0100u32 as i32;

        let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut file_info = WINTRUST_FILE_INFO {
            cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: wide_path.as_ptr(),
            hFile: ptr::null_mut(),
            pgKnownSubject: ptr::null_mut(),
        };
        let (revocation, flags) = revocation_checks(ask_revocation);
        let mut data = WINTRUST_DATA {
            cbStruct: size_of::<WINTRUST_DATA>() as u32,
            pPolicyCallbackData: ptr::null_mut(),
            pSIPClientData: ptr::null_mut(),
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: revocation,
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 {
                pFile: &mut file_info,
            },
            dwStateAction: WTD_STATEACTION_VERIFY,
            hWVTStateData: ptr::null_mut(),
            pwszURLReference: ptr::null_mut(),
            dwProvFlags: flags,
            dwUIContext: 0,
            pSignatureSettings: ptr::null_mut(),
        };
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        // SAFETY: `action` and `data` are properly initialized structs whose
        // nested `wide_path` and `file_info` outlive both `WinVerifyTrust` calls.
        let status =
            unsafe { WinVerifyTrust(ptr::null_mut(), &mut action, (&raw mut data).cast()) };
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        // SAFETY: closes the state data handle allocated by the verify call.
        unsafe {
            let _ = WinVerifyTrust(ptr::null_mut(), &mut action, (&raw mut data).cast());
        }
        if status == 0 {
            if let Some(expected) = expected_publisher {
                let subject = read_authenticode_signer_name(&wide_path)?;
                if subject != expected.trim() {
                    return Err(UpdateError::AuthenticodeFailed(format!(
                        "unexpected signer subject '{subject}' (expected '{expected}')"
                    )));
                }
            }
            return Ok(());
        }
        if status == TRUST_E_NOSIGNATURE && policy == AuthenticodePolicy::VerifyIfSigned {
            return Ok(());
        }
        Err(UpdateError::AuthenticodeFailed(format!(
            "WinVerifyTrust returned 0x{:08X}",
            status as u32
        )))
    }
    #[cfg(not(windows))]
    {
        let _ = (path, expected_publisher, ask_revocation);
        if policy == AuthenticodePolicy::RequireValid {
            return Err(UpdateError::AuthenticodeFailed(
                "Authenticode verification is only available on Windows".into(),
            ));
        }
        Ok(())
    }
}

/// Requires the embedded signature of `path` to carry a timestamp, so that it
/// stays valid after the certificate ends. This only looks for one: call
/// [`verify_authenticode_with_publisher`] first.
#[cfg(windows)]
pub fn require_authenticode_timestamp(path: &Path) -> Result<(), UpdateError> {
    use std::os::windows::ffi::OsStrExt;
    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    with_authenticode_signer(&wide_path, |_, signer| {
        let attributes = &signer.UnauthAttrs;
        if !attributes.rgAttr.is_null() {
            // SAFETY: the signer's attribute list is alive for this whole call.
            let list =
                unsafe { std::slice::from_raw_parts(attributes.rgAttr, attributes.cAttr as usize) };
            for attribute in list {
                // SAFETY: Windows ends every object identifier with NUL.
                let id = unsafe { std::ffi::CStr::from_ptr(attribute.pszObjId.cast()) };
                // The older countersignature and the RFC 3161 one.
                if attribute.cValue > 0
                    && matches!(
                        id.to_bytes(),
                        b"1.2.840.113549.1.9.6" | b"1.3.6.1.4.1.311.3.3.1"
                    )
                {
                    return Ok(());
                }
            }
        }
        Err(UpdateError::AuthenticodeFailed(
            "the signature has no timestamp".into(),
        ))
    })
}

/// Reads the embedded signature of a file and hands its certificates and its
/// signer to `read`.
#[cfg(windows)]
fn with_authenticode_signer<T>(
    wide_path: &[u16],
    read: impl FnOnce(
        *mut core::ffi::c_void,
        &windows_sys::Win32::Security::Cryptography::CMSG_SIGNER_INFO,
    ) -> Result<T, UpdateError>,
) -> Result<T, UpdateError> {
    use std::ptr;
    use windows_sys::Win32::Security::Cryptography::{
        CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED, CERT_QUERY_FORMAT_FLAG_BINARY,
        CERT_QUERY_OBJECT_FILE, CMSG_SIGNER_INFO, CMSG_SIGNER_INFO_PARAM, CertCloseStore,
        CryptMsgClose, CryptMsgGetParam, CryptQueryObject,
    };

    let mut encoding = 0u32;
    let mut content_type = 0u32;
    let mut format_type = 0u32;
    let mut store: *mut core::ffi::c_void = ptr::null_mut();
    let mut msg: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: `wide_path` is NUL-terminated UTF-16; output pointers are valid locals.
    let ok = unsafe {
        CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            wide_path.as_ptr().cast(),
            CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED,
            CERT_QUERY_FORMAT_FLAG_BINARY,
            0,
            &mut encoding,
            &mut content_type,
            &mut format_type,
            &mut store,
            &mut msg,
            ptr::null_mut(),
        )
    };
    if ok == 0 || store.is_null() || msg.is_null() {
        unsafe {
            if !store.is_null() {
                CertCloseStore(store, 0);
            }
            if !msg.is_null() {
                CryptMsgClose(msg);
            }
        }
        return Err(UpdateError::AuthenticodeFailed(
            "unable to read embedded Authenticode certificate".into(),
        ));
    }

    let result = (|| {
        let mut signer_len = 0u32;
        if unsafe {
            CryptMsgGetParam(
                msg,
                CMSG_SIGNER_INFO_PARAM,
                0,
                ptr::null_mut(),
                &mut signer_len,
            )
        } == 0
            || signer_len < size_of::<CMSG_SIGNER_INFO>() as u32
        {
            return Err(UpdateError::AuthenticodeFailed(
                "missing Authenticode signer info".into(),
            ));
        }
        let mut buf = vec![0u8; signer_len as usize];
        if unsafe {
            CryptMsgGetParam(
                msg,
                CMSG_SIGNER_INFO_PARAM,
                0,
                buf.as_mut_ptr().cast(),
                &mut signer_len,
            )
        } == 0
        {
            return Err(UpdateError::AuthenticodeFailed(
                "unable to extract Authenticode signer info".into(),
            ));
        }
        // SAFETY: `buf` was populated by `CryptMsgGetParam` with a valid
        // `CMSG_SIGNER_INFO` header.
        let signer = unsafe { &*(buf.as_ptr() as *const CMSG_SIGNER_INFO) };
        read(store, signer)
    })();

    unsafe {
        CertCloseStore(store, 0);
        CryptMsgClose(msg);
    }
    result
}

/// Asks for the revocation state of every certificate but the root. The usual
/// settings of Windows let `WinVerifyTrust` pass when nobody answers.
#[cfg(windows)]
fn require_not_revoked(path: &Path) -> Result<(), UpdateError> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::Security::Cryptography::{
        CERT_CHAIN_PARA, CERT_CHAIN_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT, CertFreeCertificateChain,
        CertGetCertificateChain,
    };
    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    with_signer_certificate(&wide_path, |store, certificate| {
        let wanted = CERT_CHAIN_PARA {
            cbSize: size_of::<CERT_CHAIN_PARA>() as u32,
            ..Default::default()
        };
        let mut chain = ptr::null_mut();
        // SAFETY: the store and certificate live through the call, and the
        // chain is read before it is freed once.
        let status = unsafe {
            if CertGetCertificateChain(
                ptr::null_mut(),
                certificate,
                ptr::null(),
                store,
                &wanted,
                CERT_CHAIN_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT,
                ptr::null(),
                &mut chain,
            ) == 0
            {
                return Err(UpdateError::AuthenticodeFailed(
                    "the certificate chain could not be checked".into(),
                ));
            }
            let status = (*chain).TrustStatus.dwErrorStatus;
            CertFreeCertificateChain(chain);
            status
        };
        revocation_answer(status)
    })
}

/// Reads the revocation part of a certificate chain's error status.
#[cfg(windows)]
fn revocation_answer(status: u32) -> Result<(), UpdateError> {
    use windows_sys::Win32::Security::Cryptography::{
        CERT_TRUST_IS_OFFLINE_REVOCATION, CERT_TRUST_IS_REVOKED,
        CERT_TRUST_REVOCATION_STATUS_UNKNOWN,
    };
    let problem = if status & CERT_TRUST_IS_REVOKED != 0 {
        "a certificate is revoked"
    } else if status & (CERT_TRUST_REVOCATION_STATUS_UNKNOWN | CERT_TRUST_IS_OFFLINE_REVOCATION)
        != 0
    {
        "no answer whether a certificate is revoked"
    } else {
        return Ok(());
    };
    Err(UpdateError::AuthenticodeFailed(problem.into()))
}

#[cfg(all(test, windows))]
#[test]
fn only_the_strict_check_asks_about_revocation_and_needs_an_answer() {
    use windows_sys::Win32::Security::{Cryptography::*, WinTrust::*};
    assert_eq!(revocation_checks(false), (WTD_REVOKE_NONE, 0));
    assert_eq!(
        revocation_checks(true),
        (
            WTD_REVOKE_WHOLECHAIN,
            WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT
        )
    );
    assert!(revocation_answer(0).is_ok());
    for status in [
        CERT_TRUST_IS_REVOKED,
        CERT_TRUST_REVOCATION_STATUS_UNKNOWN,
        CERT_TRUST_IS_OFFLINE_REVOCATION,
        CERT_TRUST_REVOCATION_STATUS_UNKNOWN | CERT_TRUST_IS_OFFLINE_REVOCATION,
    ] {
        assert!(revocation_answer(status).is_err(), "{status:#x}");
    }
}

#[cfg(windows)]
fn read_authenticode_signer_name(wide_path: &[u16]) -> Result<String, UpdateError> {
    with_signer_certificate(wide_path, |_, certificate| {
        // SAFETY: the certificate is valid until this returns.
        let subject = unsafe { super::install_paths::certificate_common_name(certificate) };
        if subject.is_empty() {
            return Err(UpdateError::AuthenticodeFailed(
                "empty Authenticode signer name".into(),
            ));
        }
        Ok(subject)
    })
}

/// Hands the embedded certificates and the signer's own one to `read`.
#[cfg(windows)]
fn with_signer_certificate<T>(
    wide_path: &[u16],
    read: impl FnOnce(
        *mut core::ffi::c_void,
        *const windows_sys::Win32::Security::Cryptography::CERT_CONTEXT,
    ) -> Result<T, UpdateError>,
) -> Result<T, UpdateError> {
    use std::ptr;
    use windows_sys::Win32::Security::Cryptography::{
        CERT_FIND_SUBJECT_CERT, CERT_INFO, CertFindCertificateInStore, CertFreeCertificateContext,
        PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
    };
    with_authenticode_signer(wide_path, |store, signer| {
        let mut cert_info: CERT_INFO = unsafe { std::mem::zeroed() };
        cert_info.Issuer = signer.Issuer;
        cert_info.SerialNumber = signer.SerialNumber;
        let cert_ctx = unsafe {
            CertFindCertificateInStore(
                store,
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                0,
                CERT_FIND_SUBJECT_CERT,
                (&raw const cert_info).cast(),
                ptr::null(),
            )
        };
        if cert_ctx.is_null() {
            return Err(UpdateError::AuthenticodeFailed(
                "signer certificate not found in Authenticode store".into(),
            ));
        }
        let result = read(store, cert_ctx);
        // SAFETY: `cert_ctx` is valid until it is freed here, once.
        unsafe { CertFreeCertificateContext(cert_ctx) };
        result
    })
}

impl StagedUpdate {
    /// Pins/seals the staged setup image against concurrent modification
    /// (Windows `open_image` handle pinning, Linux sealed `memfd_create`, or
    /// macOS `0700` private directory copy), re-verifies exact size and
    /// SHA-256, and passes the verified executable path to `run`.
    pub fn with_verified_image<T>(
        &self,
        run: impl FnOnce(&Path) -> Result<T, UpdateError>,
    ) -> Result<T, UpdateError> {
        let cache = self
            .path
            .parent()
            .ok_or_else(|| UpdateError::UnsafePath("Missing update directory".into()))?;
        if !is_plain_object(cache, true)? {
            return Err(UpdateError::UnsafePath(cache.display().to_string()));
        }
        #[cfg(windows)]
        let (_dir_pin, mut file, exe) = super::install_paths::open_image(&self.path)
            .map_err(|e| UpdateError::UnsafePath(e.to_string()))?;
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let f = fs::File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .open(&self.path)?;
            let meta = f.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
                return Err(UpdateError::UnsafePath(self.path.display().to_string()));
            }
            f
        };
        #[cfg(target_os = "linux")]
        let (mut file, exe) = {
            use std::io::Seek;
            use std::os::fd::{AsRawFd, FromRawFd};
            let fd = unsafe {
                libc::memfd_create(
                    c"MaktabSetup".as_ptr(),
                    libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let mut image = unsafe { fs::File::from_raw_fd(fd) };
            std::io::copy(
                &mut file.take(self.asset.size.saturating_add(1)),
                &mut image,
            )?;
            let seals =
                libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
            if unsafe { libc::fcntl(image.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            image.rewind()?;
            let path = PathBuf::from(format!("/proc/self/fd/{}", image.as_raw_fd()));
            (image, path)
        };
        #[cfg(target_os = "macos")]
        let (private, mut file, exe) = {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let private = tempfile::Builder::new()
                .prefix("MaktabSetup-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()?;
            let path = private.path().join("MaktabSetup");
            let mut copy = fs::File::options()
                .create_new(true)
                .write(true)
                .mode(0o700)
                .open(&path)?;
            std::io::copy(&mut file.take(self.asset.size.saturating_add(1)), &mut copy)?;
            drop(copy);
            let f = fs::File::open(&path)?;
            (private, f, path)
        };
        #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
        let (mut file, exe) = (file, self.path.clone());

        verify_file_sha256(&mut file, self.asset.size, &self.asset.sha256)?;
        let result = run(&exe);
        #[cfg(target_os = "macos")]
        if result.is_ok() {
            let _ = private.keep();
        }
        result
    }
}

/// Launches a verified setup executable using the supervised update protocol
/// (`--update <lang> <Dark|Light> <sha256:size>`), pinning/sealing the image
/// and verifying Authenticode + optional publisher before spawning.
pub fn handoff_supervised_update(
    staged: &StagedUpdate,
    lang: Lang,
    dark: bool,
    authenticode: AuthenticodePolicy,
    expected_publisher: Option<&str>,
    log_file: Option<&Path>,
) -> Result<Child, UpdateError> {
    let theme = if dark { "Dark" } else { "Light" };
    let digest_arg = format!("{}:{}", staged.asset.sha256, staged.asset.size);
    staged.with_verified_image(|exe| {
        verify_authenticode_with_publisher(exe, authenticode, expected_publisher)?;
        log_event(
            log_file,
            "INFO",
            "handoff_supervised_update",
            &format!("exe={} lang={} theme={theme}", exe.display(), lang.code()),
        );
        let mut cmd = crate::update::command_without_console(exe);
        cmd.arg("--update")
            .arg(lang.code())
            .arg(theme)
            .arg(&digest_arg)
            .current_dir(env::temp_dir());
        cmd.spawn()
            .map_err(|e| UpdateError::LaunchFailed(e.to_string()))
    })
}

/// Re-verifies `staged` while holding the image pinned open against swap or
/// modification (`StagedUpdate::with_verified_image`), checks Authenticode and
/// spawns the `maktab-setup` executable inside the pin, and waits (when
/// requested) after releasing the pin so setup can clean up the staged file.
pub fn launch_windows_setup(
    staged: &StagedUpdate,
    options: WindowsHandoffOptions,
    log_file: Option<&Path>,
) -> Result<WindowsHandoffResult, UpdateError> {
    launch_setup_with_publisher(staged, options, None, log_file)
}

pub(super) fn launch_setup_with_publisher(
    staged: &StagedUpdate,
    options: WindowsHandoffOptions,
    expected_publisher: Option<&str>,
    log_file: Option<&Path>,
) -> Result<WindowsHandoffResult, UpdateError> {
    let _span = tracing::info_span!(
        "launch_windows_setup",
        version = %staged.version,
        quiet = options.quiet,
        lang = options.lang.code()
    )
    .entered();
    let args = build_windows_setup_args_for_options(options);
    let mut child = staged.with_verified_image(|exe| {
        verify_authenticode_with_publisher(exe, options.authenticode, expected_publisher)?;
        log_event(
            log_file,
            "INFO",
            "launch_windows_setup",
            &format!("exe={} args={args:?}", exe.display()),
        );
        let mut cmd = crate::update::command_without_console(exe);
        cmd.args(&args).current_dir(env::temp_dir());
        cmd.spawn()
            .map_err(|e| UpdateError::LaunchFailed(e.to_string()))
    })?;
    if options.wait_for_exit {
        let status = child
            .wait()
            .map_err(|e| UpdateError::LaunchFailed(e.to_string()))?;
        if !status.success() {
            return Err(UpdateError::LaunchFailed(format!(
                "setup exited with {status}"
            )));
        }
        return Ok(WindowsHandoffResult::Completed(status));
    }
    Ok(WindowsHandoffResult::Launched(child))
}

/// Validates a tar entry path against path traversal (`..`), absolute paths,
/// and Windows drive prefixes, returning the normalized relative path.
pub fn validate_tar_entry_path(raw: &Path) -> Result<PathBuf, UpdateError> {
    let mut clean = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(part) => {
                if part.as_encoded_bytes().contains(&0) {
                    return Err(UpdateError::UnsafeArchive(
                        "archive entry contains NUL byte".into(),
                    ));
                }
                clean.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(UpdateError::UnsafeArchive(format!(
                    "path traversal entry rejected: {}",
                    raw.display()
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(UpdateError::UnsafeArchive(format!(
                    "absolute path entry rejected: {}",
                    raw.display()
                )));
            }
        }
    }
    Ok(clean)
}

/// Validates that a symlink or hardlink target inside a tar archive cannot
/// escape `dest_root`.
pub fn validate_tar_link_target(
    entry_rel_path: &Path,
    link_target: &Path,
) -> Result<(), UpdateError> {
    if link_target.is_absolute()
        || link_target
            .components()
            .any(|c| matches!(c, Component::RootDir | Component::Prefix(_)))
    {
        return Err(UpdateError::UnsafeArchive(format!(
            "absolute link target rejected: {}",
            link_target.display()
        )));
    }
    let mut depth: isize = entry_rel_path
        .parent()
        .map(|p| {
            p.components()
                .filter(|c| matches!(c, Component::Normal(_)))
                .count() as isize
        })
        .unwrap_or(0);
    for component in link_target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(UpdateError::UnsafeArchive(format!(
                        "escaping link target rejected: {} -> {}",
                        entry_rel_path.display(),
                        link_target.display()
                    )));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(UpdateError::UnsafeArchive(format!(
                    "absolute link target rejected: {}",
                    link_target.display()
                )));
            }
        }
    }
    Ok(())
}

fn is_reparse_point_meta(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

/// Verifies every existing ancestor component of `rel` inside `dest_dir` via
/// `symlink_metadata`, refusing ANY symlink or reparse point along the parent
/// chain OR at the final path (stopping symlink chains like `x -> .`,
/// `x/y -> ..`, `y/file` and files overwriting earlier symlinks).
/// Creates missing plain intermediate directories (and final dir when
/// `final_is_dir` is true) component-by-component.
pub(crate) fn ensure_plain_extraction_path(
    dest_dir: &Path,
    rel: &Path,
    final_is_dir: bool,
) -> Result<PathBuf, UpdateError> {
    if !is_plain_object(dest_dir, true)? {
        return Err(UpdateError::UnsafePath(dest_dir.display().to_string()));
    }
    let components: Vec<_> = rel.components().collect();
    let mut cur = dest_dir.to_path_buf();
    for (idx, comp) in components.iter().enumerate() {
        let is_last = idx + 1 == components.len();
        let Component::Normal(part) = comp else {
            return Err(UpdateError::UnsafeArchive(format!(
                "invalid path component in {}",
                rel.display()
            )));
        };
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || is_reparse_point_meta(&meta) {
                    return Err(UpdateError::UnsafeArchive(format!(
                        "symlink traversal or overwrite rejected at {}",
                        cur.display()
                    )));
                }
                if !is_last || final_is_dir {
                    if !meta.is_dir() {
                        return Err(UpdateError::UnsafeArchive(format!(
                            "non-directory ancestor rejected at {}",
                            cur.display()
                        )));
                    }
                } else {
                    return Err(UpdateError::UnsafeArchive(format!(
                        "duplicate or conflicting archive entry at {}",
                        cur.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !is_last || final_is_dir {
                    fs::create_dir(&cur)?;
                }
            }
            Err(e) => return Err(UpdateError::Io(e.to_string())),
        }
    }
    Ok(cur)
}

/// Safely unpacks a `.tar.gz` archive into `dest_dir`, rejecting `..`,
/// absolute paths, symlinks/hardlinks escaping `dest_dir`, symlink parent
/// chains (`x -> .`, `x/y -> ..`), writes through existing symlinks,
/// device/fifo entries, and archives exceeding `max_unpacked_bytes`.
pub fn extract_tar_gz_safely(
    archive_path: &Path,
    dest_dir: &Path,
    max_unpacked_bytes: u64,
    log_file: Option<&Path>,
) -> Result<(), UpdateError> {
    let _span = tracing::info_span!(
        "extract_tar_gz_safely",
        archive = %archive_path.display(),
        dest = %dest_dir.display()
    )
    .entered();
    if !is_plain_object(archive_path, false)? {
        return Err(UpdateError::UnsafePath(archive_path.display().to_string()));
    }
    ensure_private_dir(dest_dir)?;
    let file = fs::File::open(archive_path)?;
    let decoder = GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let mut total_written: u64 = 0;

    let entries = archive
        .entries()
        .map_err(|e| UpdateError::UnsafeArchive(e.to_string()))?;

    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| UpdateError::UnsafeArchive(e.to_string()))?;
        let raw_path = entry
            .path()
            .map_err(|e| UpdateError::UnsafeArchive(e.to_string()))?
            .into_owned();
        let rel = validate_tar_entry_path(&raw_path)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let entry_type = entry.header().entry_type();

        if entry_type.is_dir() {
            let _ = ensure_plain_extraction_path(dest_dir, &rel, true)?;
            continue;
        }
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            let link_name = entry
                .link_name()
                .map_err(|e| UpdateError::UnsafeArchive(e.to_string()))?
                .ok_or_else(|| {
                    UpdateError::UnsafeArchive(format!(
                        "link entry without target: {}",
                        rel.display()
                    ))
                })?;
            validate_tar_link_target(&rel, &link_name)?;
            if entry_type.is_hard_link() {
                return Err(UpdateError::UnsafeArchive(format!(
                    "hard link entry rejected: {}",
                    rel.display()
                )));
            }
            let target_path = ensure_plain_extraction_path(dest_dir, &rel, false)?;
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&*link_name, &target_path)?;
                continue;
            }
            #[cfg(not(unix))]
            {
                let _ = target_path;
                return Err(UpdateError::UnsafeArchive(format!(
                    "symlink entry unsupported on this platform: {}",
                    rel.display()
                )));
            }
        }
        if !entry_type.is_file() {
            return Err(UpdateError::UnsafeArchive(format!(
                "unsupported archive entry type for {}",
                rel.display()
            )));
        }

        let declared_size = entry
            .header()
            .size()
            .map_err(|e| UpdateError::UnsafeArchive(e.to_string()))?;
        if total_written.saturating_add(declared_size) > max_unpacked_bytes {
            return Err(UpdateError::UnsafeArchive(
                "archive exceeds maximum unpacked size".into(),
            ));
        }

        let target_path = ensure_plain_extraction_path(dest_dir, &rel, false)?;
        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let mut out = opts.open(&target_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                UpdateError::UnsafeArchive(format!(
                    "refusing to overwrite existing entry at {}",
                    target_path.display()
                ))
            } else {
                UpdateError::Io(e.to_string())
            }
        })?;
        let remaining = max_unpacked_bytes.saturating_sub(total_written);
        let copied = std::io::copy(
            &mut (&mut entry).take(remaining.saturating_add(1)),
            &mut out,
        )?;
        if copied > remaining {
            use sha2::{Digest, Sha256};
            use std::io::Seek;
            out.rewind()?;
            let mut hash = Sha256::new();
            std::io::copy(&mut out, &mut hash)?;
            drop(out);
            let _ = super::fs_ops::remove_verified(&target_path, hash.finalize().into());
            return Err(UpdateError::UnsafeArchive(
                "archive exceeded maximum unpacked size during extraction".into(),
            ));
        }
        total_written = total_written.saturating_add(copied);

        #[cfg(unix)]
        if let Ok(mode) = entry.header().mode() {
            use std::os::unix::fs::PermissionsExt;
            // Keep executable bit for owner, strip setuid/setgid/sticky and
            // world-writable bits.
            let safe_mode = (mode & 0o755) | 0o600;
            let _ = out.set_permissions(fs::Permissions::from_mode(safe_mode));
        }
    }

    log_event(
        log_file,
        "INFO",
        "archive_extracted",
        &format!("dest={} bytes={total_written}", dest_dir.display()),
    );
    Ok(())
}

/// Re-verifies a staged `.tar.gz` update against its signed SHA-256 and swaps
/// it into `install_dir`, scanning the previous directory fail-closed before
/// replacement, rolling back on failure, and cleaning up the previous copy via
/// non-recursive verified file unlinking plus bottom-up `fs::remove_dir`.
///
/// If the archive contains a single top-level directory (such as
/// `Nosos-0.8.0-linux-x64/` produced by `.github/workflows/release.yml`), its
/// contents are promoted as the new `install_dir`.
pub fn install_tar_gz_atomically(
    staged: &StagedUpdate,
    app_name: &str,
    install_dir: &Path,
    expected_relative_exe: Option<&Path>,
    max_unpacked_bytes: u64,
    log_file: Option<&Path>,
) -> Result<PathBuf, UpdateError> {
    install_tar_gz_atomically_inner(
        staged,
        app_name,
        install_dir,
        expected_relative_exe,
        max_unpacked_bytes,
        log_file,
        ScanLimits::DEFAULT,
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn install_tar_gz_atomically_inner(
    staged: &StagedUpdate,
    app_name: &str,
    install_dir: &Path,
    expected_relative_exe: Option<&Path>,
    max_unpacked_bytes: u64,
    log_file: Option<&Path>,
    limits: ScanLimits,
    fail_rollback: bool,
    before_cleanup_delete: Option<&dyn Fn(&Path)>,
) -> Result<PathBuf, UpdateError> {
    if !is_plain_object(&staged.path, false)? {
        return Err(UpdateError::UnsafePath(staged.path.display().to_string()));
    }
    let mut file = fs::File::open(&staged.path)?;
    verify_file_sha256(&mut file, staged.asset.size, &staged.asset.sha256)?;
    drop(file);

    let norm_install_dir = normalize_root_path(install_dir);
    let parent = norm_install_dir
        .parent()
        .ok_or_else(|| UpdateError::UnsafePath(norm_install_dir.display().to_string()))?;
    fs::create_dir_all(parent)?;

    let mut stage_temp = VerifiedTempDir::new_in(parent, &format!(".{app_name}-new-"))?;

    extract_tar_gz_safely(
        &staged.path,
        stage_temp.path(),
        max_unpacked_bytes,
        log_file,
    )?;

    // Determine whether the archive wrapped its files in one single top-level directory.
    let entries: Vec<PathBuf> = fs::read_dir(stage_temp.path())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    let payload_root = if entries.len() == 1 && entries[0].is_dir() {
        stage_temp.set_manifest_subdir(entries[0].clone());
        entries[0].clone()
    } else {
        stage_temp.path().to_path_buf()
    };

    if let Some(rel_exe) = expected_relative_exe
        && !payload_root.join(rel_exe).is_file()
    {
        return Err(UpdateError::UnsafeArchive(format!(
            "archive is missing expected executable {}",
            rel_exe.display()
        )));
    }

    // Restore any backup left behind by an interrupted prior swap.
    let _ = recover_interrupted_install(&norm_install_dir, app_name)?;

    // Inspect normalized `install_dir` without following symlinks so a
    // symlink/junction (including one passed with trailing `/` or `/.`) is
    // rejected before any rename or swap.
    let existing_install_dir = match fs::symlink_metadata(&norm_install_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            return Err(UpdateError::UnsafePath(format!(
                "cannot inspect install directory {}: {e}",
                norm_install_dir.display()
            )));
        }
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(UpdateError::UnsafePath(format!(
                    "refusing to replace install directory {}: symlink found",
                    norm_install_dir.display()
                )));
            }
            if !meta.is_dir() {
                return Err(UpdateError::UnsafePath(format!(
                    "refusing to replace install directory {}: not a directory",
                    norm_install_dir.display()
                )));
            }
            true
        }
    };

    // Refuse to replace a non-empty directory that does not carry our ownership
    // marker, so an update never discards unrelated user data.
    if existing_install_dir {
        let is_empty = fs::read_dir(&norm_install_dir)?.next().is_none();
        if !is_empty
            && !fs::symlink_metadata(norm_install_dir.join(INSTALL_MARKER))
                .is_ok_and(|m| m.is_file() && !is_symlink_or_reparse(&m))
        {
            return Err(UpdateError::Io(format!(
                "refusing to replace unmanaged directory {} (missing {INSTALL_MARKER})",
                norm_install_dir.display()
            )));
        }
    }

    fs::write(
        payload_root.join(INSTALL_MARKER),
        format!("app={app_name}\nversion={}\n", staged.version),
    )?;
    write_install_manifest_with_limits(&payload_root, limits)?;

    // Validate the staged payload fail-closed BEFORE moving `install_dir`
    // aside, so an oversized or un-scannable payload fails during staging
    // without touching the existing installation.
    match scan_install_dir_safety_for_limits(&payload_root, limits) {
        InstallDirSafety::Clean => {}
        unsafe_state => {
            let reason = describe_install_dir_unsafety(&unsafe_state);
            return Err(UpdateError::UnsafeArchive(format!(
                "staged update failed safety verification: {reason}"
            )));
        }
    }

    let stage_path = stage_temp.path().to_path_buf();
    #[cfg(unix)]
    if existing_install_dir {
        super::fs_ops::sync_staged_tree(&stage_path)?;
    }
    let backup_path = if existing_install_dir {
        let aside = unique_sibling_path(parent, &format!(".{app_name}-old-"));
        settle_fs(|| super::fs_ops::rename(&norm_install_dir, &aside))?;
        Some(aside)
    } else {
        None
    };

    let swap_res = if fail_rollback {
        Err(std::io::Error::other("injected swap failure"))
    } else if payload_root == stage_path {
        settle_fs(|| super::fs_ops::rename(&stage_path, &norm_install_dir))
    } else {
        let res = settle_fs(|| super::fs_ops::rename(&payload_root, &norm_install_dir));
        if res.is_ok() {
            let _ = settle_fs(|| super::fs_ops::remove_dir(&stage_path));
        }
        res
    };

    if let Err(err) = swap_res {
        let mut detail = format!(
            "could not swap update into {}: {err}",
            norm_install_dir.display()
        );
        if let Some(aside) = &backup_path
            && let Err(rb_err) = if fail_rollback {
                Err(std::io::Error::other("injected rollback failure"))
            } else {
                settle_fs(|| super::fs_ops::rename(aside, &norm_install_dir))
            }
        {
            detail.push_str(&format!(
                "; rollback from {} also failed: {rb_err}",
                aside.display()
            ));
        }
        drop(stage_temp);
        return Err(UpdateError::Io(detail));
    }
    let _ = stage_temp.into_path();

    // The scan selects the cleanup strategy. An unverified old tree is never
    // discarded and personal files must not block installation.
    let aside_verified_clean = backup_path.as_ref().is_some_and(|aside| {
        scan_install_dir_snapshot(aside, limits, expected_relative_exe).is_ok()
    });

    if !aside_verified_clean && let Some(aside) = &backup_path {
        use super::owned_tree::{
            OwnedTreePolicy, carry_over_unowned_from_backup, remove_owned_tree,
        };
        let policy = OwnedTreePolicy::default();
        let carry = if super::owned_tree::read_manifest(aside, policy.max_manifest_bytes)
            .is_ok_and(|m| m.is_some())
        {
            carry_over_unowned_from_backup(aside, &norm_install_dir, &policy)
        } else {
            super::owned_tree::carry_over_unowned_entries(aside, &norm_install_dir)
        };
        if !carry.renamed_collisions.is_empty() {
            log_event(
                log_file,
                "INFO",
                "personal_files_renamed",
                &format!("{:?}", carry.renamed_collisions),
            );
        }
        if !carry.left_in_old.is_empty()
            || remove_owned_tree(aside, &policy).is_err()
            || aside.try_exists().unwrap_or(true)
        {
            log_event(
                log_file,
                "WARN",
                "old_install_cleanup_preserved",
                &aside.display().to_string(),
            );
        }
    }

    // Non-recursive verified cleanup of `aside`: unlinks only the verified
    // regular files and removes subdirectories strictly bottom-up via
    // `fs::remove_dir`. If a concurrent writer adds files or edits
    // user-document / manifest-tracked files inside `aside`, cleanup stops
    // rather than falling back to `remove_dir_all`, preserving concurrently
    // added files, user documents, and modified manifest-tracked files in the
    // leftover backup directory (while previously verified installer files may
    // have already been removed).
    if aside_verified_clean && let Some(aside) = backup_path {
        let cleanup_res = if let Some(cb) = before_cleanup_delete {
            remove_verified_install_dir_with_hook_for(&aside, expected_relative_exe, || cb(&aside))
        } else {
            remove_verified_install_dir_with_hook_for(&aside, expected_relative_exe, || {})
        };
        if let Err(reason) = cleanup_res {
            log_event(
                log_file,
                "WARN",
                "old_install_cleanup_preserved",
                &format!(
                    "preserved leftover backup {} (concurrently added files, user documents, or modified manifest-tracked files remain there): {reason}",
                    aside.display()
                ),
            );
        }
    }

    log_event(
        log_file,
        "INFO",
        "archive_installed",
        &format!(
            "dir={} version={}",
            norm_install_dir.display(),
            staged.version
        ),
    );
    Ok(norm_install_dir)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn install_tar_gz_atomically_with_hooks(
    staged: &StagedUpdate,
    app_name: &str,
    install_dir: &Path,
    expected_relative_exe: Option<&Path>,
    max_unpacked_bytes: u64,
    log_file: Option<&Path>,
    fail_rollback: bool,
    before_cleanup_delete: Option<&dyn Fn(&Path)>,
) -> Result<PathBuf, UpdateError> {
    install_tar_gz_atomically_inner(
        staged,
        app_name,
        install_dir,
        expected_relative_exe,
        max_unpacked_bytes,
        log_file,
        ScanLimits::DEFAULT,
        fail_rollback,
        before_cleanup_delete,
    )
}

#[cfg(test)]
pub(crate) fn install_tar_gz_atomically_with_limits(
    staged: &StagedUpdate,
    app_name: &str,
    install_dir: &Path,
    expected_relative_exe: Option<&Path>,
    max_unpacked_bytes: u64,
    limits: ScanLimits,
) -> Result<PathBuf, UpdateError> {
    install_tar_gz_atomically_inner(
        staged,
        app_name,
        install_dir,
        expected_relative_exe,
        max_unpacked_bytes,
        None,
        limits,
        false,
        None,
    )
}

fn unique_sibling_path(parent: &Path, prefix: &str) -> PathBuf {
    let mut rnd = [0u8; 6];
    let _ = getrandom::fill(&mut rnd);
    let suffix = super::verify::encode_hex(&rnd);
    parent.join(format!("{prefix}{suffix}"))
}

fn settle_fs(mut op: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    let mut tries = 0u32;
    loop {
        match op() {
            Err(e) if is_transient_fs_error(&e) && tries < 20 => {
                tries += 1;
                super::fs_ops::sleep_retry(std::time::Duration::from_millis(100));
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod verified_temp_dir_tests {
    use super::*;

    #[test]
    fn verified_temp_dir_cleans_safe_files_and_preserves_unmanifested_user_docs_on_drop() {
        let parent = tempfile::tempdir().unwrap();

        // Clean manifested staging dir is removed on drop.
        let clean_path = {
            let guard = VerifiedTempDir::new_in(parent.path(), ".App-new-").unwrap();
            let p = guard.path().to_path_buf();
            fs::write(p.join("app.bin"), b"bin").unwrap();
            write_install_manifest(&p).unwrap();
            p
        };
        assert!(!clean_path.exists());

        // Staging dir containing ANY unmanifested file (document OR .zip/.json/.db)
        // is preserved on drop (never deleted via `TempDir::drop`'s `fs::remove_dir_all`).
        for fname in [
            "precious.docx",
            "personal.zip",
            "personal.json",
            "personal.db",
        ] {
            let user_file;
            let guarded_path = {
                let guard = VerifiedTempDir::new_in(parent.path(), ".App-new-").unwrap();
                let p = guard.path().to_path_buf();
                user_file = p.join(fname);
                fs::write(&user_file, b"keep-me").unwrap();
                p
            };
            assert!(
                guarded_path.exists(),
                "must preserve staging dir holding {fname}"
            );
            assert_eq!(fs::read(&user_file).unwrap(), b"keep-me");
            fs::remove_file(&user_file).unwrap();
            fs::remove_dir(&guarded_path).unwrap();
        }

        // `into_path` disarms drop so promoted directories are never removed.
        let promoted = {
            let guard = VerifiedTempDir::new_in(parent.path(), ".App-new-").unwrap();
            fs::write(guard.path().join("app.bin"), b"promoted").unwrap();
            guard.into_path()
        };
        assert_eq!(fs::read(promoted.join("app.bin")).unwrap(), b"promoted");
    }

    #[test]
    fn handoff_fault_injection_exhaustive() {
        use crate::update::fs_ops::{FaultGuard, FaultMode, InjectedErrorKind, PowerLossFault};
        use flate2::{Compression, write::GzEncoder};

        fn make_tgz(ver: &str) -> Vec<u8> {
            let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
            let exe = format!("demo-exe-{ver}");
            let mut h = tar::Header::new_gnu();
            h.set_size(exe.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            tar.append_data(&mut h, "Demo.exe", exe.as_bytes()).unwrap();
            tar.into_inner().unwrap().finish().unwrap()
        }

        let tgz_v2 = make_tgz("2.0.0");
        let tgz_v3 = make_tgz("3.0.0");

        fn stage_tgz(dir: &Path, name: &str, ver: &str, bytes: &[u8]) -> StagedUpdate {
            let stage_dir = dir.join("stage");
            ensure_private_dir(&stage_dir).unwrap();
            let path = stage_dir.join(name);
            fs::write(&path, bytes).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            }
            let sha =
                crate::update::verify::encode_hex(&crate::update::owned_tree::sha256_bytes(bytes));
            StagedUpdate {
                version: ver.into(),
                target: "linux-x64".into(),
                path,
                asset: ReleaseAsset {
                    filename: Some(name.into()),
                    url: Some(format!("https://example.invalid/{name}")),
                    sha256: sha,
                    size: bytes.len() as u64,
                },
            }
        }

        let seed = |root: &Path| {
            let app_dir = root.join("Demo");
            fs::create_dir_all(&app_dir).unwrap();
            fs::write(app_dir.join("Demo.exe"), b"demo-exe-1.0.0").unwrap();
            fs::write(app_dir.join(INSTALL_MARKER), "Demo\n").unwrap();
            write_install_manifest(&app_dir).unwrap();
            app_dir
        };

        // Measure total ops K for `install_tar_gz_atomically`.
        let total_ops = {
            let tmp = tempfile::tempdir().unwrap();
            let app_dir = seed(tmp.path());
            let staged = stage_tgz(tmp.path(), "v2.tgz", "2.0.0", &tgz_v2);
            let guard = FaultGuard::install(Some(tmp.path().to_path_buf()), FaultMode::RecordOnly);
            install_tar_gz_atomically(
                &staged,
                "Demo",
                &app_dir,
                Some(Path::new("Demo.exe")),
                DEFAULT_MAX_UNPACKED_BYTES,
                None,
            )
            .unwrap();
            let k = guard.count();
            drop(guard);
            assert_eq!(
                fs::read(app_dir.join("Demo.exe")).unwrap(),
                b"demo-exe-2.0.0"
            );
            k
        };
        assert!(total_ops > 0);

        for n in 1..=total_ops {
            for mode in [
                FaultMode::PowerLossAt(n),
                FaultMode::ErrorKindAt(n, InjectedErrorKind::PersistentAccessDenied),
                FaultMode::ErrorKindAt(n, InjectedErrorKind::SharingViolation),
                FaultMode::ErrorKindAt(n, InjectedErrorKind::DiskFullPartialWrite),
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let app_dir = seed(tmp.path());
                let staged = stage_tgz(tmp.path(), "v2.tgz", "2.0.0", &tgz_v2);
                let guard = FaultGuard::install(Some(tmp.path().to_path_buf()), mode);
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = install_tar_gz_atomically(
                        &staged,
                        "Demo",
                        &app_dir,
                        Some(Path::new("Demo.exe")),
                        DEFAULT_MAX_UNPACKED_BYTES,
                        None,
                    );
                }));
                if let Err(payload) = res
                    && !payload.is::<PowerLossFault>()
                {
                    std::panic::resume_unwind(payload);
                }
                assert!(guard.fired(), "handoff {mode:?} must fire");
                drop(guard);

                // Recovery via `recover_interrupted_install` + next update to v3 must succeed!
                let _ = recover_interrupted_install(&app_dir, "Demo");
                let staged3 = stage_tgz(tmp.path(), "v3.tgz", "3.0.0", &tgz_v3);
                install_tar_gz_atomically(
                    &staged3,
                    "Demo",
                    &app_dir,
                    Some(Path::new("Demo.exe")),
                    DEFAULT_MAX_UNPACKED_BYTES,
                    None,
                )
                .unwrap_or_else(|e| panic!("handoff {mode:?} recovery failed: {e}"));
                assert_eq!(
                    fs::read(app_dir.join("Demo.exe")).unwrap(),
                    b"demo-exe-3.0.0"
                );
            }
        }
        eprintln!("HANDOFF_FAULT_INJECTION_SUMMARY: ops={total_ops}");
    }
}
