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
use std::{
    env, fs,
    io::Read,
    path::{Component, Path, PathBuf},
    process::{Child, Command, ExitStatus},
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
    env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| UpdateError::Io(format!("{var} is not set")))
}

/// Marker written inside managed Unix/archive installation directories so an
/// updater swap never replaces an arbitrary directory containing user data.
pub const INSTALL_MARKER: &str = ".maktab-install";

/// Maximum directory recursion depth permitted by [`scan_install_dir_safety`].
pub const MAX_INSTALL_SCAN_DEPTH: usize = 16;

/// Maximum total directory entries permitted by [`scan_install_dir_safety`].
pub const MAX_INSTALL_SCAN_ENTRIES: usize = 8192;

/// User-document file extensions (lowercase, without leading dot) that must
/// never be silently deleted when replacing a managed installation directory.
const USER_DOCUMENT_EXTENSIONS: &[&str] = &[
    "docx", "doc", "docm", "dotx", "rtf", "odt", "txt", "md", "html", "htm", "xlsx", "xls", "xlsm",
    "xlsb", "csv", "tsv", "ods", "pptx", "ppt", "pptm", "odp", "vsdx", "vsd", "svg", "drawio",
    "pdf", "eml", "msg",
];

/// Result of fail-closed scanning of an installation directory before
/// destructive replacement.
///
/// Only [`InstallDirSafety::Clean`] permits removing an old installation
/// directory after an atomic rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallDirSafety {
    /// The directory does not exist, or every entry inside it was scanned
    /// cleanly with no symlinks/reparse points and no user-document files.
    Clean,
    /// One or more regular files with user-document extensions were found.
    ContainsUserFiles(Vec<PathBuf>),
    /// The directory could not be verified clean (symlink/junction/reparse
    /// point present, I/O error, non-directory, special file, or depth/entry
    /// limit exceeded).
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

fn has_user_document_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    USER_DOCUMENT_EXTENSIONS
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

fn describe_install_dir_unsafety(safety: &InstallDirSafety) -> String {
    match safety {
        InstallDirSafety::Clean => "clean".to_owned(),
        InstallDirSafety::ContainsUserFiles(files) => {
            if let Some(first) = files.first() {
                if files.len() == 1 {
                    format!("contains user document file {}", first.display())
                } else {
                    format!(
                        "contains {} user document files (including {})",
                        files.len(),
                        first.display()
                    )
                }
            } else {
                "contains user document files".to_owned()
            }
        }
        InstallDirSafety::Incomplete(reason) => reason.clone(),
    }
}

/// Fail-closed scanner verifying that `dir` contains no symlinks, Windows
/// junctions/reparse points, unreadable entries, excessive nesting/size, or
/// user-document files before an updater replaces or removes it.
pub fn scan_install_dir_safety(dir: &Path) -> InstallDirSafety {
    scan_install_dir_safety_with_limits(dir, MAX_INSTALL_SCAN_DEPTH, MAX_INSTALL_SCAN_ENTRIES)
}

pub(crate) fn scan_install_dir_safety_with_limits(
    dir: &Path,
    max_depth: usize,
    max_entries: usize,
) -> InstallDirSafety {
    let _span = tracing::debug_span!(
        "scan_install_dir_safety",
        dir = %dir.display(),
        max_depth,
        max_entries
    )
    .entered();

    let root_meta = match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return InstallDirSafety::Clean,
        Err(e) => {
            return InstallDirSafety::Incomplete(format!(
                "cannot inspect install directory {}: {e}",
                dir.display()
            ));
        }
        Ok(meta) => meta,
    };
    if is_symlink_or_reparse(&root_meta) {
        return InstallDirSafety::Incomplete(format!(
            "symlink found in install directory: {}",
            dir.display()
        ));
    }
    if !root_meta.is_dir() {
        return InstallDirSafety::Incomplete(format!(
            "install path is not a directory: {}",
            dir.display()
        ));
    }

    let mut stack: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];
    let mut visited_entries: usize = 0;
    let mut user_files: Vec<PathBuf> = Vec::new();

    while let Some((current, depth)) = stack.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(e) => {
                return InstallDirSafety::Incomplete(format!(
                    "cannot read directory {}: {e}",
                    current.display()
                ));
            }
        };
        for entry_res in entries {
            let entry = match entry_res {
                Ok(entry) => entry,
                Err(e) => {
                    return InstallDirSafety::Incomplete(format!(
                        "error reading entry in {}: {e}",
                        current.display()
                    ));
                }
            };
            visited_entries += 1;
            if visited_entries > max_entries {
                return InstallDirSafety::Incomplete(format!(
                    "install directory exceeds maximum entry limit ({max_entries}): {}",
                    dir.display()
                ));
            }
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) => {
                    return InstallDirSafety::Incomplete(format!(
                        "cannot inspect {}: {e}",
                        path.display()
                    ));
                }
            };
            if is_symlink_or_reparse(&meta) {
                return InstallDirSafety::Incomplete(format!(
                    "symlink found in install directory: {}",
                    path.display()
                ));
            }
            if meta.is_dir() {
                let next_depth = depth + 1;
                if next_depth > max_depth {
                    return InstallDirSafety::Incomplete(format!(
                        "install directory exceeds maximum scan depth ({max_depth}): {}",
                        path.display()
                    ));
                }
                stack.push((path, next_depth));
            } else if meta.is_file() {
                if has_user_document_extension(&path) {
                    user_files.push(path);
                }
            } else {
                return InstallDirSafety::Incomplete(format!(
                    "unexpected non-regular entry in install directory: {}",
                    path.display()
                ));
            }
        }
    }

    if user_files.is_empty() {
        InstallDirSafety::Clean
    } else {
        user_files.sort();
        InstallDirSafety::ContainsUserFiles(user_files)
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

/// Resolves `path` by canonicalizing the deepest existing ancestor via
/// `fs::canonicalize` BEFORE replaying nonexistent tail components, never
/// lexically stripping `..` before resolving symlinks.
fn resolve_path_preserving_symlinks(path: &Path) -> Option<PathBuf> {
    let abs = absolutize(path)?;
    if let Ok(canon) = fs::canonicalize(&abs) {
        return Some(canon);
    }
    let mut prefix_comps: Vec<Component<'_>> = abs.components().collect();
    let mut tail: Vec<Component<'_>> = Vec::new();
    while let Some(last) = prefix_comps.pop() {
        tail.push(last);
        if prefix_comps.is_empty() {
            break;
        }
        let prefix: PathBuf = prefix_comps.iter().collect();
        if let Ok(mut resolved) = fs::canonicalize(&prefix) {
            for comp in tail.into_iter().rev() {
                match comp {
                    Component::Normal(part) => resolved.push(part),
                    Component::CurDir => {}
                    Component::ParentDir => {
                        resolved.pop();
                    }
                    Component::RootDir | Component::Prefix(_) => return None,
                }
            }
            return Some(resolved);
        }
    }
    None
}

#[cfg(windows)]
fn normalized_starts_with(candidate: &Path, base: &Path) -> bool {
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
fn normalized_starts_with(candidate: &Path, base: &Path) -> bool {
    candidate.starts_with(base)
}

/// Returns `true` when `path` lies inside (or equals) `dir`.
///
/// Checks BOTH:
/// - the independently canonicalized parent directory of `path` (walking up
///   existing ancestors via `fs::canonicalize` before appending nonexistent
///   tail components, never lexically stripping `..` before resolving
///   symlinks), and
/// - the canonicalized target `path` itself when it exists (catching symlinks
///   in either direction), with case-insensitive and verbatim-prefix (`\\?\`)
///   normalization on Windows.
pub fn path_is_inside_dir(path: &Path, dir: &Path) -> bool {
    let Some(canon_dir) = resolve_path_preserving_symlinks(dir) else {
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

    // 2. If `abs_path` is a symlink/reparse point whose target does not exist
    //    yet, resolve the link target relative to its parent.
    if fs::symlink_metadata(&abs_path).is_ok_and(|m| is_symlink_or_reparse(&m))
        && let Ok(link_target) = fs::read_link(&abs_path)
    {
        let resolved_link = if link_target.is_absolute() {
            resolve_path_preserving_symlinks(&link_target)
        } else if let Some(parent) = abs_path.parent() {
            resolve_path_preserving_symlinks(&parent.join(link_target))
        } else {
            None
        };
        if let Some(target) = resolved_link
            && normalized_starts_with(&target, &canon_dir)
        {
            return true;
        }
    }

    // 3. Independently canonicalized parent directory when `abs_path` names a
    //    child entry (catches symlinks inside `dir` pointing outside `dir`).
    let mut comps: Vec<Component<'_>> = abs_path.components().collect();
    if matches!(comps.last(), Some(Component::Normal(_))) {
        comps.pop();
        if !comps.is_empty() {
            let parent: PathBuf = comps.iter().collect();
            if let Some(canon_parent) = resolve_path_preserving_symlinks(&parent)
                && normalized_starts_with(&canon_parent, &canon_dir)
            {
                return true;
            }
        }
    }

    // 4. Resolved path itself via its deepest existing ancestor.
    if let Some(resolved) = resolve_path_preserving_symlinks(&abs_path)
        && normalized_starts_with(&resolved, &canon_dir)
    {
        return true;
    }

    // 5. On Windows, non-verbatim Win32 APIs (CreateFileW, etc.) collapse `..`
    //    lexically BEFORE traversing junctions/symlinks (so
    //    `Install\junc_out\..\sibling.xlsx` resolves to `Install\sibling.xlsx`).
    #[cfg(windows)]
    {
        if let Some(collapsed) = lexical_collapse_win32(&abs_path) {
            if let Some(resolved) = resolve_path_preserving_symlinks(&collapsed)
                && normalized_starts_with(&resolved, &canon_dir)
            {
                return true;
            }
            if let Some(parent) = collapsed.parent()
                && let Some(canon_parent) = resolve_path_preserving_symlinks(parent)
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
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
                && p.join(INSTALL_MARKER).is_file()
        })
        .collect();
    if backups.len() > 1 {
        return Err(UpdateError::Io(format!(
            "multiple interrupted install backups found for {app_name} under {}",
            parent.display()
        )));
    }
    if let Some(aside) = backups.pop() {
        settle_fs(|| fs::rename(&aside, install_dir))?;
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

/// Verifies the Windows Authenticode signature of `path` using `WinVerifyTrust`
/// according to `policy`. On non-Windows platforms this is a no-op under
/// `VerifyIfSigned`/`Skip` and returns `AuthenticodeFailed` under
/// `RequireValid`.
pub fn verify_authenticode(path: &Path, policy: AuthenticodePolicy) -> Result<(), UpdateError> {
    if policy == AuthenticodePolicy::Skip {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;
        use windows_sys::Win32::Security::WinTrust::{
            WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
            WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY,
            WTD_UI_NONE, WinVerifyTrust,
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
        let mut data = WINTRUST_DATA {
            cbStruct: size_of::<WINTRUST_DATA>() as u32,
            pPolicyCallbackData: ptr::null_mut(),
            pSIPClientData: ptr::null_mut(),
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: WTD_REVOKE_NONE,
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 {
                pFile: &mut file_info,
            },
            dwStateAction: WTD_STATEACTION_VERIFY,
            hWVTStateData: ptr::null_mut(),
            pwszURLReference: ptr::null_mut(),
            dwProvFlags: 0,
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
        let _ = path;
        if policy == AuthenticodePolicy::RequireValid {
            return Err(UpdateError::AuthenticodeFailed(
                "Authenticode verification is only available on Windows".into(),
            ));
        }
        Ok(())
    }
}

/// Re-verifies `staged` (plain regular file, exact size, exact SHA-256, and
/// Authenticode policy) and launches the `maktab-setup` executable cleanly from
/// `std::env::temp_dir()`.
pub fn launch_windows_setup(
    staged: &StagedUpdate,
    options: WindowsHandoffOptions,
    log_file: Option<&Path>,
) -> Result<WindowsHandoffResult, UpdateError> {
    let _span = tracing::info_span!(
        "launch_windows_setup",
        version = %staged.version,
        quiet = options.quiet,
        lang = options.lang.code()
    )
    .entered();
    if !is_plain_object(&staged.path, false)? {
        return Err(UpdateError::UnsafePath(staged.path.display().to_string()));
    }
    let mut file = fs::File::open(&staged.path)?;
    verify_file_sha256(&mut file, staged.asset.size, &staged.asset.sha256)?;
    drop(file);

    verify_authenticode(&staged.path, options.authenticode)?;

    let args = build_windows_setup_args_for_options(options);
    log_event(
        log_file,
        "INFO",
        "launch_windows_setup",
        &format!("exe={} args={args:?}", staged.path.display()),
    );
    let mut cmd = Command::new(&staged.path);
    cmd.args(&args).current_dir(env::temp_dir());
    let mut child = cmd
        .spawn()
        .map_err(|e| UpdateError::LaunchFailed(e.to_string()))?;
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

/// Safely unpacks a `.tar.gz` archive into `dest_dir`, rejecting `..`,
/// absolute paths, symlinks/hardlinks escaping `dest_dir`, device/fifo
/// entries, and archives exceeding `max_unpacked_bytes`.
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
        let target_path = dest_dir.join(&rel);
        let entry_type = entry.header().entry_type();

        if entry_type.is_dir() {
            fs::create_dir_all(&target_path)?;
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
            // Even when relative, refuse symlinks/hardlinks into another entry
            // on platforms where unpacking links could create TOCTOU issues;
            // only recreate relative symlinks on Unix after validation.
            if entry_type.is_hard_link() {
                return Err(UpdateError::UnsafeArchive(format!(
                    "hard link entry rejected: {}",
                    rel.display()
                )));
            }
            #[cfg(unix)]
            {
                if let Some(parent) = target_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                std::os::unix::fs::symlink(&*link_name, &target_path)?;
                continue;
            }
            #[cfg(not(unix))]
            {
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

        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = fs::File::create(&target_path)?;
        let remaining = max_unpacked_bytes.saturating_sub(total_written);
        let copied = std::io::copy(
            &mut (&mut entry).take(remaining.saturating_add(1)),
            &mut out,
        )?;
        if copied > remaining {
            drop(out);
            let _ = fs::remove_file(&target_path);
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
/// it atomically into `install_dir`, rolling back if the swap fails.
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
    if !is_plain_object(&staged.path, false)? {
        return Err(UpdateError::UnsafePath(staged.path.display().to_string()));
    }
    let mut file = fs::File::open(&staged.path)?;
    verify_file_sha256(&mut file, staged.asset.size, &staged.asset.sha256)?;
    drop(file);

    let parent = install_dir
        .parent()
        .ok_or_else(|| UpdateError::UnsafePath(install_dir.display().to_string()))?;
    fs::create_dir_all(parent)?;

    let stage_temp = tempfile::Builder::new()
        .prefix(&format!(".{app_name}-new-"))
        .tempdir_in(parent)?;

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
    let _ = recover_interrupted_install(install_dir, app_name)?;

    // Inspect `install_dir` without following symlinks so a symlink/junction
    // (including a dangling one) is rejected before any rename or swap.
    let existing_install_dir = match fs::symlink_metadata(install_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            return Err(UpdateError::UnsafePath(format!(
                "cannot inspect install directory {}: {e}",
                install_dir.display()
            )));
        }
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(UpdateError::UnsafePath(format!(
                    "refusing to replace install directory {}: symlink found",
                    install_dir.display()
                )));
            }
            if !meta.is_dir() {
                return Err(UpdateError::UnsafePath(format!(
                    "refusing to replace install directory {}: not a directory",
                    install_dir.display()
                )));
            }
            true
        }
    };

    // Refuse to replace a non-empty directory that does not carry our ownership
    // marker, so an update never discards unrelated user data.
    if existing_install_dir {
        let is_empty = fs::read_dir(install_dir)?.next().is_none();
        if !is_empty && !install_dir.join(INSTALL_MARKER).is_file() {
            return Err(UpdateError::Io(format!(
                "refusing to replace unmanaged directory {} (missing {INSTALL_MARKER})",
                install_dir.display()
            )));
        }
    }

    fs::write(
        payload_root.join(INSTALL_MARKER),
        format!("app={app_name}\nversion={}\n", staged.version),
    )?;

    let backup_path = if existing_install_dir {
        let aside = unique_sibling_path(parent, &format!(".{app_name}-old-"));
        settle_fs(|| fs::rename(install_dir, &aside))?;
        Some(aside)
    } else {
        None
    };

    // Atomically post-rename: now that `aside` has been moved out of
    // `install_dir`, no concurrent writer targeting `install_dir` can race
    // a new file into `aside`. Scan fail-closed before swapping in the update.
    let aside_verified_clean = if let Some(ref aside) = backup_path {
        match scan_install_dir_safety(aside) {
            InstallDirSafety::Clean => true,
            unsafe_state => {
                let reason = describe_install_dir_unsafety(&unsafe_state);
                let mut detail = format!(
                    "refusing to replace install directory {}: {reason}",
                    install_dir.display()
                );
                if let Err(rb_err) = settle_fs(|| fs::rename(aside, install_dir)) {
                    detail.push_str(&format!(
                        "; rollback from {} also failed: {rb_err}",
                        aside.display()
                    ));
                }
                drop(stage_temp);
                log_event(log_file, "WARN", "install_dir_refused", &detail);
                return Err(UpdateError::UnsafePath(detail));
            }
        }
    } else {
        false
    };

    let stage_kept = stage_temp.keep();
    let swap_res = if payload_root == stage_kept {
        settle_fs(|| fs::rename(&stage_kept, install_dir))
    } else {
        let res = settle_fs(|| fs::rename(&payload_root, install_dir));
        let _ = settle_fs(|| fs::remove_dir_all(&stage_kept));
        res
    };

    if let Err(err) = swap_res {
        let mut detail = format!(
            "could not swap update into {}: {err}",
            install_dir.display()
        );
        if let Some(aside) = &backup_path
            && let Err(rb_err) = settle_fs(|| fs::rename(aside, install_dir))
        {
            detail.push_str(&format!(
                "; rollback from {} also failed: {rb_err}",
                aside.display()
            ));
        }
        let _ = settle_fs(|| fs::remove_dir_all(&stage_kept));
        return Err(UpdateError::Io(detail));
    }

    if aside_verified_clean && let Some(aside) = backup_path {
        let _ = settle_fs(|| fs::remove_dir_all(&aside));
    }

    log_event(
        log_file,
        "INFO",
        "archive_installed",
        &format!("dir={} version={}", install_dir.display(), staged.version),
    );
    Ok(install_dir.to_path_buf())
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
            Err(e)
                if cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33)) && tries < 20 =>
            {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            other => return other,
        }
    }
}
