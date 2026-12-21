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

    // Refuse to replace a non-empty directory that does not carry our ownership
    // marker, so an update never discards unrelated user data.
    if install_dir.exists() {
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

    let backup_path = if install_dir.exists() {
        let aside = unique_sibling_path(parent, &format!(".{app_name}-old-"));
        settle_fs(|| fs::rename(install_dir, &aside))?;
        Some(aside)
    } else {
        None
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

    if let Some(aside) = backup_path {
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
