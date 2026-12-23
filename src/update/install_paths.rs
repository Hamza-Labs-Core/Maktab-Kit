// SPDX-License-Identifier: MPL-2.0
//! Managed per-user installation paths, install/update locking, interrupted
//! swap recovery (`launch_guard`), failure-reason handoff (`--update-failed`),
//! and Windows image handle pinning (`open_image`).
//!
//! Generalizes Bareed's `src/install_paths.rs` so every Maktab suite app (both
//! `Versioned` layouts like Bareed's `Programs\Bareed\current` and `Flat`
//! layouts like `Programs\Nosos`) shares the exact same protections.

use super::fs_ops;
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Standard flat-layout version marker file written by `maktab-setup`.
pub const FLAT_VERSION_FILE: &str = ".maktab-version";

/// Where an installed version reading came from (strong on-disk evidence vs
/// weak registry fallback).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionSource {
    /// On-disk marker file (`.maktab-version` for flat installs,
    /// `.<stem>-version` or macOS `Contents/Resources/.<stem>-version` for
    /// versioned installs). Strong evidence.
    Marker,
    /// Windows PE `VS_FIXEDFILEINFO` embedded in the installed executable.
    /// Strong evidence.
    Executable,
    /// HKCU Uninstall `DisplayVersion` registry value. Weak evidence only:
    /// never overrides on-disk evidence and never alone confirms an install.
    Registry,
}

/// Result of inspecting an installation directory's version (shared M2 reader).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstalledVersion {
    /// Install directory or executable is not present as a plain file.
    NotInstalled,
    /// Executable exists and a version was found from `source`.
    Known {
        version: semver::Version,
        source: VersionSource,
    },
    /// Executable exists, but neither marker, PE resource, nor registry
    /// yielded a valid semver version.
    Unknown,
}

impl InstalledVersion {
    /// Returns the version only when backed by strong on-disk evidence
    /// (`Marker` or `Executable`), ignoring weak registry entries.
    pub fn strong_version(&self) -> Option<&semver::Version> {
        match self {
            InstalledVersion::Known {
                version,
                source: VersionSource::Marker | VersionSource::Executable,
            } => Some(version),
            _ => None,
        }
    }
}

/// Parses a Windows PE executable's `.rsrc` section for a `VS_FIXEDFILEINFO`
/// block (`dwSignature == 0xFEEF04BD`, `dwStrucVersion == 0x00010000`) and
/// extracts `major.minor.patch` as a `semver::Version`.
pub fn read_pe_file_version(exe: &Path) -> Option<semver::Version> {
    use io::{Read, Seek};
    let meta = fs::symlink_metadata(exe).ok()?;
    if !plain(exe, false) || meta.len() < 64 {
        return None;
    }
    let mut file = fs::File::open(exe).ok()?;
    let mut header = [0u8; 4096];
    let n = file.read(&mut header).ok()?;
    if n < 64 || &header[0..2] != b"MZ" {
        return None;
    }
    let pe_off = u32::from_le_bytes(header[60..64].try_into().ok()?) as usize;
    if pe_off + 24 > n || &header[pe_off..pe_off + 4] != b"PE\0\0" {
        return None;
    }
    let num_sections = u16::from_le_bytes(header[pe_off + 6..pe_off + 8].try_into().ok()?) as usize;
    let opt_size = u16::from_le_bytes(header[pe_off + 20..pe_off + 22].try_into().ok()?) as usize;
    let sec_table = pe_off + 24 + opt_size;
    for i in 0..num_sections {
        let off = sec_table + i * 40;
        if off + 40 > n {
            break;
        }
        let name = &header[off..off + 8];
        if name.starts_with(b".rsrc\0") || name == b".rsrc\0\0\0" {
            let raw_size = u32::from_le_bytes(header[off + 16..off + 20].try_into().ok()?) as u64;
            let raw_ptr = u32::from_le_bytes(header[off + 20..off + 24].try_into().ok()?) as u64;
            if raw_size == 0 || raw_size > 16 * 1024 * 1024 || raw_ptr + raw_size > meta.len() {
                return None;
            }
            file.seek(io::SeekFrom::Start(raw_ptr)).ok()?;
            let mut rsrc = vec![0u8; raw_size as usize];
            file.read_exact(&mut rsrc).ok()?;
            const SIG: [u8; 8] = [0xBD, 0x04, 0xEF, 0xFE, 0x00, 0x00, 0x01, 0x00];
            for pos in 0..rsrc.len().saturating_sub(52) {
                if rsrc[pos..pos + 8] == SIG {
                    let ms = u32::from_le_bytes(rsrc[pos + 8..pos + 12].try_into().ok()?);
                    let ls = u32::from_le_bytes(rsrc[pos + 12..pos + 16].try_into().ok()?);
                    let major = u64::from(ms >> 16);
                    let minor = u64::from(ms & 0xFFFF);
                    let patch = u64::from(ls >> 16);
                    if major == 0 && minor == 0 && patch == 0 {
                        continue;
                    }
                    return Some(semver::Version::new(major, minor, patch));
                }
            }
        }
    }
    None
}

fn read_marker_version(path: &Path) -> Option<semver::Version> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !plain(path, false) || meta.len() > 128 {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    semver::Version::parse(raw.trim().trim_start_matches('v')).ok()
}

/// Command-line flag passed when relaunching the app after a failed update.
pub const UPDATE_FAILED: &str = "--update-failed";

/// Maximum retry count for transient Windows sharing/access errors.
pub const SETTLE_RETRIES: u32 = 120;

/// Pause between settle retries.
pub const SETTLE_DELAY: Duration = Duration::from_millis(250);

/// Launch-guard wait budget: covers recovery, backup removal, both swap moves
/// and both rollback moves, plus extraction, registration, and lock handoff.
pub const LAUNCH_WAIT: Duration =
    Duration::from_secs(90).saturating_add(SETTLE_DELAY.saturating_mul(SETTLE_RETRIES * 6));

/// Operating-system path layout used to resolve per-app file names
/// (executable, version marker, manifest) as a runtime value instead of
/// `cfg!`, so Windows, Linux, and macOS layouts can all be tested on every OS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsLayout {
    Windows,
    Linux,
    Macos,
}

impl OsLayout {
    /// The OS layout for the host platform currently compiling this crate.
    pub const CURRENT: Self = {
        #[cfg(windows)]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::Macos
        }
        #[cfg(all(not(windows), not(target_os = "macos")))]
        {
            Self::Linux
        }
    };
}

/// Directory layout used by an application's per-user installation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InstallLayout {
    /// Flat per-user install folder (`%LOCALAPPDATA%\Programs\<App>\<App>.exe`).
    #[default]
    Flat,
    /// Versioned per-user install folder matching Bareed:
    /// - Windows: `%LOCALAPPDATA%\Programs\<App>\current\<App>.exe`
    /// - Linux: `$HOME/.local/opt/<App>/current/<App>`
    /// - macOS: `$HOME/Applications/<App>.app/Contents/MacOS/<App>`
    Versioned,
}

/// Explicit-unlock file lock guard.
///
/// Calls `File::unlock()` before closing the descriptor in `Drop` so that on
/// Unix (`flock`) a duplicate descriptor held briefly by a concurrently forked
/// child before `exec` (or via `try_clone`) can never keep the lock alive after
/// the guard is dropped.
#[derive(Debug)]
pub struct FileLock(fs::File, Option<PathBuf>);

impl FileLock {
    /// Wraps an already-locked [`fs::File`] so it unlocks explicitly on drop.
    pub fn new(file: fs::File) -> Self {
        Self(file, None)
    }

    /// A previous folder skipped when recovering a runnable rollback copy.
    pub fn kept_backup(&self) -> Option<&Path> {
        self.1.as_deref()
    }
}

impl std::ops::Deref for FileLock {
    type Target = fs::File;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Parameterized path and lock helpers for one Maktab suite application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    /// English application name (e.g. `"Bareed"`, `"Nosos"`).
    pub app_name: String,
    /// Lower-case stem used for hidden sibling state files (e.g. `"bareed"`).
    pub stem: String,
    /// Flat or Versioned install layout.
    pub layout: InstallLayout,
}

impl AppPaths {
    /// Creates [`AppPaths`] with `stem` derived as `app_name.to_ascii_lowercase()`.
    pub fn new(app_name: impl Into<String>, layout: InstallLayout) -> Self {
        let app_name = app_name.into();
        let stem = app_name.to_ascii_lowercase();
        Self {
            app_name,
            stem,
            layout,
        }
    }

    /// Standard Bareed path configuration (`Programs\Bareed\current`, `.bareed-*`).
    pub fn bareed() -> Self {
        Self::new("Bareed", InstallLayout::Versioned)
    }

    /// Reads an absolute directory from environment variable `var`.
    pub fn base(var: &str) -> io::Result<PathBuf> {
        env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| io::Error::other(format!("Missing {var} directory")))
    }

    /// Per-user installation directory for this app on the current OS.
    pub fn destination(&self) -> io::Result<PathBuf> {
        let dir = self.logical_destination()?;
        #[cfg(unix)]
        let dir = super::fs_ops::resolve_user_path(&dir);
        Ok(dir)
    }

    /// Original spelling used by older desktop registrations.
    pub fn logical_destination(&self) -> io::Result<PathBuf> {
        match self.layout {
            InstallLayout::Flat => {
                #[cfg(windows)]
                {
                    Ok(Self::base("LOCALAPPDATA")?
                        .join("Programs")
                        .join(&self.app_name))
                }
                #[cfg(target_os = "macos")]
                {
                    Ok(Self::base("HOME")?
                        .join("Library/Application Support/HamzaLabs")
                        .join(&self.app_name)
                        .join("app"))
                }
                #[cfg(all(unix, not(target_os = "macos")))]
                {
                    if let Ok(xdg) = Self::base("XDG_DATA_HOME") {
                        return Ok(xdg.join("HamzaLabs").join(&self.app_name).join("app"));
                    }
                    Ok(Self::base("HOME")?
                        .join(".local/share/HamzaLabs")
                        .join(&self.app_name)
                        .join("app"))
                }
            }
            InstallLayout::Versioned => {
                #[cfg(windows)]
                {
                    Ok(Self::base("LOCALAPPDATA")?
                        .join("Programs")
                        .join(&self.app_name)
                        .join("current"))
                }
                #[cfg(target_os = "linux")]
                {
                    Ok(Self::base("HOME")?
                        .join(".local/opt")
                        .join(&self.app_name)
                        .join("current"))
                }
                #[cfg(target_os = "macos")]
                {
                    Ok(Self::base("HOME")?
                        .join("Applications")
                        .join(format!("{}.app", self.app_name)))
                }
                #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                {
                    Ok(Self::base("HOME")?
                        .join(".local/opt")
                        .join(&self.app_name)
                        .join("current"))
                }
            }
        }
    }

    /// Path to the app executable inside `dir` for the given OS layout.
    pub fn executable_for(&self, dir: &Path, os: OsLayout) -> PathBuf {
        match os {
            OsLayout::Windows => dir.join(format!("{}.exe", self.app_name)),
            OsLayout::Macos => match self.layout {
                InstallLayout::Versioned => dir.join("Contents/MacOS").join(&self.app_name),
                InstallLayout::Flat => dir.join(&self.stem),
            },
            OsLayout::Linux => match self.layout {
                InstallLayout::Versioned => dir.join(&self.app_name),
                InstallLayout::Flat => dir.join(&self.stem),
            },
        }
    }

    /// Path to the app executable inside `dir` on the current OS.
    pub fn executable(&self, dir: &Path) -> PathBuf {
        self.executable_for(dir, OsLayout::CURRENT)
    }

    /// Path to the managed version marker file inside `dir` for the given OS layout.
    pub fn marker_for(&self, dir: &Path, os: OsLayout) -> PathBuf {
        match self.layout {
            InstallLayout::Flat => dir.join(FLAT_VERSION_FILE),
            InstallLayout::Versioned => {
                let name = format!(".{}-version", self.stem);
                match os {
                    OsLayout::Macos => dir.join("Contents/Resources").join(name),
                    OsLayout::Windows | OsLayout::Linux => dir.join(name),
                }
            }
        }
    }

    /// Path to the managed version marker file inside `dir` on the current OS.
    pub fn marker(&self, dir: &Path) -> PathBuf {
        self.marker_for(dir, OsLayout::CURRENT)
    }

    /// Path to the integrity manifest inside `dir` for the given OS layout.
    /// For macOS `.app` versioned bundles this is the signed
    /// `Contents/_CodeSignature/CodeResources` seal; elsewhere `.maktab-manifest`.
    pub fn manifest_for(&self, dir: &Path, os: OsLayout) -> PathBuf {
        if self.layout == InstallLayout::Versioned && os == OsLayout::Macos {
            dir.join("Contents/_CodeSignature/CodeResources")
        } else {
            dir.join(super::owned_tree::INSTALL_MANIFEST)
        }
    }

    /// Path to the integrity manifest inside `dir` on the current OS.
    pub fn manifest(&self, dir: &Path) -> PathBuf {
        self.manifest_for(dir, OsLayout::CURRENT)
    }

    /// Prefix used for sibling scratch/backup folders beside `dir`
    /// (`kind` = `"old"`, `"new"`, `"stage"`, `"kept"`).
    pub fn scratch_prefix(&self, kind: &str) -> String {
        match self.layout {
            InstallLayout::Flat => format!(".{}-{kind}-", self.app_name),
            InstallLayout::Versioned => format!(".{}-{kind}-", self.stem),
        }
    }

    /// Setup serialization lock file beside `dir`:
    /// - `Flat`: `<parent>/.<App>-setup.lock`
    /// - `Versioned`: `<parent>/.<stem>-install.lock`
    pub fn setup_lock_path(&self, dir: &Path) -> PathBuf {
        match self.layout {
            InstallLayout::Flat => dir
                .parent()
                .unwrap_or(dir)
                .join(format!(".{}-setup.lock", self.app_name)),
            InstallLayout::Versioned => self.lock_path(dir),
        }
    }

    /// Interrupted-removal sibling folder beside `dir`:
    /// - `Flat`: `<parent>/.<App>-removing`
    /// - `Versioned`: `<parent>/.<stem>-unfinished-uninstall`
    pub fn removing_dir(&self, dir: &Path) -> PathBuf {
        match self.layout {
            InstallLayout::Flat => dir
                .parent()
                .unwrap_or(dir)
                .join(format!(".{}-removing", self.app_name)),
            InstallLayout::Versioned => self.unfinished_uninstall(dir),
        }
    }

    /// Q3: Fixed, discoverable recovery uninstaller path beside `dir`.
    /// During quiet uninstall, registration switches to this path BEFORE
    /// parking/removing `<dir>\uninstall.exe`, so the registered uninstall
    /// command ALWAYS points to an existing executable that can finish removal.
    pub fn recovery_uninstaller(&self, dir: &Path) -> PathBuf {
        let stem = match self.layout {
            InstallLayout::Flat => &self.app_name,
            InstallLayout::Versioned => &self.stem,
        };
        dir.parent()
            .unwrap_or(dir)
            .join(format!(".{stem}-uninstall-recovery.exe"))
    }

    /// Q3: Fixed sibling parking path used when moving `<dir>\uninstall.exe`
    /// aside after registration has already been switched to
    /// [`Self::recovery_uninstaller`].
    pub fn parked_uninstaller(&self, dir: &Path) -> PathBuf {
        let stem = match self.layout {
            InstallLayout::Flat => &self.app_name,
            InstallLayout::Versioned => &self.stem,
        };
        dir.parent()
            .unwrap_or(dir)
            .join(format!(".{stem}-uninstall-parked.exe"))
    }

    /// Sibling directory holding lock/state files (`dir.parent()`).
    fn state_parent(dir: &Path) -> io::Result<&Path> {
        dir.parent()
            .ok_or_else(|| io::Error::other("Missing install parent directory"))
    }

    /// Cooperative quit-request lock file (`<parent>/.<stem>-quit`).
    pub fn quit_request(&self, dir: &Path) -> PathBuf {
        dir.parent()
            .unwrap_or(dir)
            .join(format!(".{}-quit", self.stem))
    }

    /// Install/update coordination lock file (`<parent>/.<stem>-install.lock`).
    pub fn lock_path(&self, dir: &Path) -> PathBuf {
        dir.parent()
            .unwrap_or(dir)
            .join(format!(".{}-install.lock", self.stem))
    }

    /// Backup folder holding the previous installation during swap (`<parent>/.<stem>-previous`).
    pub fn previous(&self, dir: &Path) -> PathBuf {
        dir.parent()
            .unwrap_or(dir)
            .join(format!(".{}-previous", self.stem))
    }

    /// Side folder for an unfinished uninstall (`<parent>/.<stem>-unfinished-uninstall`).
    pub fn unfinished_uninstall(&self, dir: &Path) -> PathBuf {
        dir.parent()
            .unwrap_or(dir)
            .join(format!(".{}-unfinished-uninstall", self.stem))
    }

    /// Sanitized update-failure message file (`<parent>/.<stem>-update-failed`).
    pub fn failure_path(&self, dir: &Path) -> PathBuf {
        dir.parent()
            .unwrap_or(dir)
            .join(format!(".{}-update-failed", self.stem))
    }

    /// Linux desktop-entry recovery launcher (`<parent>/.<stem>-recover`).
    pub fn recover_launcher(&self, dir: &Path) -> PathBuf {
        dir.parent()
            .unwrap_or(dir)
            .join(format!(".{}-recover", self.stem))
    }

    /// Opens (creating if needed) the install coordination lock file for `dir`.
    pub fn lock(&self, dir: &Path) -> io::Result<fs::File> {
        let parent = Self::state_parent(dir)?;
        let open = || {
            if !parent.is_dir() {
                fs_ops::create_dir_all(parent)?;
            }
            fs_ops::open_lock(&self.lock_path(dir))
        };
        // A Windows uninstall may be retiring the last empty lock and parent.
        // If we opened first our handle prevents retirement. Otherwise repeat
        // both creation steps after the exclusive delete handle closes.
        #[cfg(windows)]
        for _ in 0..10 {
            match open() {
                Err(e) if matches!(e.raw_os_error(), Some(2 | 3 | 5 | 32 | 303)) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                result => return result,
            }
        }
        open()
    }

    /// Acquires a shared lock when the current executable is running from its
    /// managed per-user installation directory. Returns `Ok(None)` when running
    /// outside the managed install (e.g. a dev build).
    pub fn installed_lock(&self) -> io::Result<Option<FileLock>> {
        let dest = self.destination()?;
        if env::current_exe()?.canonicalize()?
            != self.executable(&dest).canonicalize().unwrap_or_default()
        {
            return Ok(None);
        }
        let guard = self.lock(&dest)?;
        guard.try_lock_shared().map_err(|_| {
            io::Error::other(format!(
                "{} Setup is updating the app. Try again when it finishes.",
                self.app_name
            ))
        })?;
        self.forget_set_aside(&dest);
        Ok(Some(FileLock::new(guard)))
    }

    /// Deletes what an earlier setup set aside after an unfinished uninstall
    /// once the managed app is safely back in place, routed through G1
    /// (`owned_tree::remove_owned_tree`) so unknown/modified files are never lost.
    pub fn forget_set_aside(&self, dir: &Path) {
        let aside = self.unfinished_uninstall(dir);
        if plain(&aside, true) && self.is_managed_folder(dir).is_ok() {
            let policy = super::owned_tree::OwnedTreePolicy::for_app_paths(
                self,
                &format!("{}Uninstall.exe", self.app_name),
                &["uninstall.exe".to_owned()],
                false,
            );
            let _ = super::owned_tree::remove_owned_tree(&aside, &policy);
        }
    }

    /// Returns `true` if a running copy of the app currently holds the install
    /// lock for `dir`.
    pub fn is_running(&self, dir: &Path) -> bool {
        dir.parent().is_some_and(|p| p.is_dir())
            && self.lock(dir).is_ok_and(|f| {
                if f.try_lock().is_ok() {
                    let _ = f.unlock();
                    false
                } else {
                    true
                }
            })
    }

    /// Writes a sanitized (<=512 bytes, no control chars) failure reason next
    /// to `dir` for the relaunched app to display and consume.
    pub fn write_failure(&self, dir: &Path, reason: &str) -> io::Result<()> {
        use io::Write;
        let parent = Self::state_parent(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        let mut text = String::new();
        for c in reason.chars().filter(|c| !c.is_control()) {
            if text.len() + c.len_utf8() > 512 {
                break;
            }
            text.push(c);
        }
        file.write_all(b"maktab-update-failure-v1\n")?;
        file.write_all(text.as_bytes())?;
        let path = self.failure_path(dir);
        if fs::symlink_metadata(&path).is_ok() {
            fs_ops::rename(&path, &super::owned_tree::collision_free_path(&path))?;
        }
        file.persist_noclobber(path).map_err(|e| e.error)?;
        Ok(())
    }

    /// Reads and deletes the update failure reason file if it is a plain file
    /// with valid sanitized text.
    pub fn take_failure(&self, dir: &Path) -> Option<String> {
        use io::Read;
        let path = self.failure_path(dir);
        if !plain(&path, false) {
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
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut opts,
            libc::O_NOFOLLOW | libc::O_NONBLOCK,
        );
        let mut reason = String::new();
        opts.open(&path)
            .ok()?
            .take(560)
            .read_to_string(&mut reason)
            .ok()?;
        let digest = super::owned_tree::sha256_bytes(reason.as_bytes());
        let reason = reason
            .strip_prefix("maktab-update-failure-v1\n")?
            .to_owned();
        let valid = !reason.is_empty() && reason.len() <= 512 && !reason.contains(char::is_control);
        if !valid {
            return None;
        }
        fs_ops::remove_verified(&path, digest).ok()?;
        Some(reason)
    }

    /// N5: Checks whether `dir` is a plain, managed installation folder for
    /// this app under `os`, separate from reading or parsing its version.
    ///
    /// Refuses symlinks/reparse points and folders that do not hold the app's
    /// executable. For versioned layouts, requires at least one plain
    /// management file (`.<stem>-version` — even if its contents are unreadable
    /// or corrupt — or the integrity manifest / bundle seal) so an unrelated
    /// folder is refused while a corrupted/unreadable version marker never
    /// blocks an update.
    pub fn is_managed_folder_for(&self, dir: &Path, os: OsLayout) -> Result<(), String> {
        if !plain(dir, true) || !plain(&self.executable_for(dir, os), false) {
            return Err("Unexpected installation directory".into());
        }
        let marker = self.marker_for(dir, os);
        if fs::symlink_metadata(&marker).is_ok() && !plain(&marker, false) {
            return Err("Unexpected installation directory".into());
        }
        if self.layout == InstallLayout::Versioned {
            let has_marker = plain(&marker, false);
            let has_manifest = plain(&self.manifest_for(dir, os), false)
                || plain(&dir.join(super::owned_tree::INSTALL_MANIFEST), false);
            let legacy_pair =
                self.app_name == "Bareed" && plain(&dir.join("BareedUninstall.exe"), false);
            if !has_marker && !has_manifest && !legacy_pair {
                return Err(format!(
                    "Existing folder is not managed by {} Setup",
                    self.app_name
                ));
            }
        }
        Ok(())
    }

    /// N5: Checks whether `dir` is a plain, managed installation folder on the
    /// current OS.
    pub fn is_managed_folder(&self, dir: &Path) -> Result<(), String> {
        self.is_managed_folder_for(dir, OsLayout::CURRENT)
    }

    /// M2: Single shared installed-version reader parameterized by `os` so
    /// flat setup, versioned setup, Maktab Suite Setup, and cross-OS tests
    /// all use the exact same path and precedence logic.
    ///
    /// Precedence:
    /// 1. On-disk marker file (`.maktab-version` for flat, `.<stem>-version` /
    ///    macOS `Contents/Resources/.<stem>-version` for versioned) — strong.
    /// 2. Executable PE `VS_FIXEDFILEINFO` version — strong.
    /// 3. Registry `DisplayVersion` (if provided) — weak evidence only.
    pub fn read_installed_version_for(
        &self,
        dir: &Path,
        registry_version: Option<&str>,
        os: OsLayout,
    ) -> InstalledVersion {
        let exe = self.executable_for(dir, os);
        if !plain(dir, true) || !plain(&exe, false) {
            return InstalledVersion::NotInstalled;
        }
        if let Some(ver) = read_marker_version(&self.marker_for(dir, os)) {
            return InstalledVersion::Known {
                version: ver,
                source: VersionSource::Marker,
            };
        }
        if self.layout == InstallLayout::Flat
            && let Some(ver) = read_marker_version(&dir.join(format!(".{}-version", self.stem)))
        {
            return InstalledVersion::Known {
                version: ver,
                source: VersionSource::Marker,
            };
        }
        if let Some(ver) = read_pe_file_version(&exe) {
            return InstalledVersion::Known {
                version: ver,
                source: VersionSource::Executable,
            };
        }
        if let Some(raw) = registry_version
            && let Ok(ver) = semver::Version::parse(raw.trim().trim_start_matches('v'))
        {
            return InstalledVersion::Known {
                version: ver,
                source: VersionSource::Registry,
            };
        }
        InstalledVersion::Unknown
    }

    /// M2: Single shared installed-version reader on the current OS.
    pub fn read_installed_version(
        &self,
        dir: &Path,
        registry_version: Option<&str>,
    ) -> InstalledVersion {
        self.read_installed_version_for(dir, registry_version, OsLayout::CURRENT)
    }

    /// Returns the installed version from strong on-disk evidence only (marker
    /// file, then executable PE version) for the given OS layout.
    pub fn read_disk_version_for(&self, dir: &Path, os: OsLayout) -> Option<semver::Version> {
        self.read_installed_version_for(dir, None, os)
            .strong_version()
            .cloned()
    }

    /// Returns the installed version from strong on-disk evidence only on the
    /// current OS.
    pub fn read_disk_version(&self, dir: &Path) -> Option<semver::Version> {
        self.read_disk_version_for(dir, OsLayout::CURRENT)
    }

    /// Reads and validates the installed semver version from `dir`, refusing
    /// unmanaged directories or symlink/reparse tricks.
    pub fn managed_version(&self, dir: &Path) -> Result<semver::Version, String> {
        self.is_managed_folder(dir)?;
        let marker = self.marker(dir);
        if !plain(&marker, false) {
            return Err("Unexpected installation directory".into());
        }
        let value = fs::read_to_string(&marker)
            .map_err(|_| format!("Existing folder is not managed by {} Setup", self.app_name))?;
        value
            .trim()
            .parse::<semver::Version>()
            .map_err(|e| e.to_string())
    }

    /// Setup and launch must agree on the rollback names written by Bareed
    /// 0.6.61 (simple UUID) and Kit (six alphanumeric characters).
    pub fn pending_backups(&self, dir: &Path) -> Vec<PathBuf> {
        let mut backups = vec![self.previous(dir)];
        if self.layout == InstallLayout::Versioned
            && !cfg!(target_os = "macos")
            && let Some(base) = dir.parent()
        {
            let prefix = format!(".{}-rollback", self.stem);
            backups.push(base.join(&prefix));
            if let Ok(entries) = fs::read_dir(base) {
                for entry in entries.flatten() {
                    if entry
                        .file_name()
                        .to_str()
                        .and_then(|n| n.strip_prefix(&prefix))
                        .and_then(|s| s.strip_prefix('-'))
                        .is_some_and(|id| {
                            (id.len() == 6 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
                                || (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
                        })
                    {
                        backups.push(entry.path());
                    }
                }
            }
            backups[2..].sort();
        }
        backups.retain(|p| plain(p, true));
        backups
    }

    /// Acquires a shared install lock that must outlive validation and process
    /// launch. If `dir` is missing because a previous swap was interrupted,
    /// promotes to an exclusive lock and restores a managed backup before
    /// re-acquiring the shared lock. Never restores a backup while another
    /// installer owns the swap.
    pub fn launch_guard(&self, dir: &Path, limit: Duration) -> io::Result<FileLock> {
        let guard = self.lock(dir)?;
        let mut kept = None;
        let start = Instant::now();
        let wait = || {
            let remaining = limit.saturating_sub(start.elapsed());
            std::thread::sleep(remaining.min(Duration::from_millis(25)));
        };
        loop {
            if start.elapsed() >= limit {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("Timed out waiting for {} Setup", self.app_name),
                ));
            }
            match guard.try_lock_shared() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => {
                    wait();
                    continue;
                }
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
            if dir.try_exists()? {
                return Ok(FileLock(guard, kept));
            }
            guard.unlock()?;
            match guard.try_lock() {
                Ok(()) => {
                    if !dir.try_exists()? {
                        let backup = self
                            .pending_backups(dir)
                            .into_iter()
                            .find(|p| self.managed_version(p).is_ok())
                            .ok_or_else(|| io::Error::other("Unexpected installation directory"))?;
                        match fs_ops::rename(&backup, dir) {
                            Ok(())
                                if backup != self.previous(dir)
                                    && plain(&self.previous(dir), true) =>
                            {
                                kept = Some(self.previous(dir));
                            }
                            Err(e)
                                if cfg!(windows)
                                    && matches!(e.raw_os_error(), Some(5 | 32 | 33)) =>
                            {
                                wait()
                            }
                            other => other?,
                        }
                    }
                    guard.unlock()?;
                }
                Err(fs::TryLockError::WouldBlock) => wait(),
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    /// Unix helper used by `.desktop` / `--launch` launchers to recover an
    /// interrupted swap under [`Self::launch_guard`] and spawn the managed app.
    #[cfg(unix)]
    pub fn launch_managed(&self, dir: &Path) -> Result<(), String> {
        let _guard = self
            .launch_guard(dir, LAUNCH_WAIT)
            .map_err(|e| e.to_string())?;
        self.managed_version(dir)?;
        crate::update::command_without_console(self.executable(dir))
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Returns `true` iff `path` is a real regular file (or directory when
/// `directory == true`) and NOT a symlink or Windows reparse point.
pub fn plain(path: &Path, directory: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    if std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x0000_0400 != 0 {
        return false;
    }
    if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    }
}

#[cfg(windows)]
fn resolved_final_path(file: &fs::File) -> io::Result<PathBuf> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut buf = vec![0u16; 32768];
    // SAFETY: `file` is an open Win32 handle; `buf` holds `buf.len()` u16 units.
    let n = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
    } as usize;
    if n == 0 || n >= buf.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(std::ffi::OsString::from_wide(&buf[..n]).into())
}

/// Pins an installer executable and its parent directory on Windows through
/// open handles without following reparse points, returning the verified final
/// path so a concurrent swap/link cannot redirect `CreateProcess`.
#[cfg(windows)]
pub fn open_image(path: &Path) -> io::Result<(fs::File, fs::File, PathBuf)> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing update directory"))?;
    let canonical = parent.canonicalize()?;
    let dir = fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(parent)?;
    if dir.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || resolved_final_path(&dir)? != canonical
    {
        return Err(io::Error::other("Unsafe update directory"));
    }
    let file = fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let exe = resolved_final_path(&file)?;
    if exe.parent() != Some(canonical.as_path())
        || file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(io::Error::other("Unsafe installer path"));
    }
    Ok((dir, file, exe))
}

/// Official Windows Authenticode signing publisher subject token for Maktab
/// releases (used to positively verify legacy v0.6.52 random download files
/// before removal).
pub const OFFICIAL_SIGNING_PUBLISHER: &str = "Open Source Developer Mahmoud Darwish";

fn is_valid_artifact_version(raw: &str) -> bool {
    !raw.is_empty() && !raw.contains('+') && semver::Version::parse(raw).is_ok()
}

/// Returns `true` ONLY for unambiguous filenames written by the updater for
/// `app_name`:
/// - `<App>Setup-partial.exe`, `<App>Setup-partial`, `<App>Setup-partial.json`,
///   `<App>-partial.tar.gz`, `<App>-partial.json`
/// - `<App>Setup-<semver>-<windows-target>.exe`
/// - `<App>Setup-<semver>-<unix-target>` or `<App>Setup-<semver>-<unix-target>.tar.gz`
/// - `<App>-<semver>-<unix-target>.tar.gz`
///
/// Never matches ambiguous 6-character words such as `BareedSetup-backup.exe`
/// or user files such as `BareedSetup-notes.txt`; legacy v0.6.52 random
/// downloads are identified separately by [`is_legacy_random_download_name`]
/// and MUST also pass [`verify_signed_by_publisher`].
pub fn is_staged_update_artifact(app_name: &str, file_name: &str) -> bool {
    if file_name == format!("{app_name}Setup-partial.exe")
        || file_name == format!("{app_name}Setup-partial")
        || file_name == format!("{app_name}Setup-partial.json")
        || file_name == format!("{app_name}-partial.tar.gz")
        || file_name == format!("{app_name}-partial.json")
    {
        return true;
    }
    if let Some(rest) = file_name.strip_prefix(&format!("{app_name}Setup-")) {
        if let Some(stem) = rest.strip_suffix(".exe") {
            return ["windows-x64", "windows-arm64"].iter().any(|target| {
                stem.strip_suffix(&format!("-{target}"))
                    .is_some_and(is_valid_artifact_version)
            });
        }
        let stem = rest.strip_suffix(".tar.gz").unwrap_or(rest);
        return ["macos-arm64", "macos-x64", "linux-x64", "linux-arm64"]
            .iter()
            .any(|target| {
                stem.strip_suffix(&format!("-{target}"))
                    .is_some_and(is_valid_artifact_version)
            });
    }
    if let Some(rest) = file_name.strip_prefix(&format!("{app_name}-"))
        && let Some(stem) = rest.strip_suffix(".tar.gz")
    {
        return ["macos-arm64", "macos-x64", "linux-x64", "linux-arm64"]
            .iter()
            .any(|target| {
                stem.strip_suffix(&format!("-{target}"))
                    .is_some_and(is_valid_artifact_version)
            });
    }
    false
}

/// Returns `true` for the legacy v0.6.52 `tempfile::Builder` random download
/// filename pattern `<App>Setup-<6 ASCII letters/digits>.exe`.
///
/// Because ordinary 6-letter words like `backup` also match this shape, callers
/// MUST NEVER delete a matching file on filename alone — require positive
/// content proof via [`verify_signed_by_publisher`].
pub fn is_legacy_random_download_name(app_name: &str, file_name: &str) -> bool {
    let Some(rest) = file_name.strip_prefix(&format!("{app_name}Setup-")) else {
        return false;
    };
    let Some(stem) = rest.strip_suffix(".exe") else {
        return false;
    };
    stem.len() == 6 && stem.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[cfg(feature = "update")]
pub(crate) fn publisher_common_name_matches(subject: &str, expected: &str) -> bool {
    let expected = expected.trim();
    !expected.is_empty()
        && subject
            .split(',')
            .any(|field| field.trim().strip_prefix("CN=") == Some(expected))
}

/// The subject common name of a certificate, or an empty string.
///
/// Asks for the CN attribute itself: the default subject string has no `CN=`
/// labels, and a labelled one can hold commas inside another field.
///
/// # Safety
/// `cert_ctx` must be a valid certificate context.
#[cfg(windows)]
pub(super) unsafe fn certificate_common_name(
    cert_ctx: *const windows_sys::Win32::Security::Cryptography::CERT_CONTEXT,
) -> String {
    use windows_sys::Win32::Security::Cryptography::{
        CERT_NAME_ATTR_TYPE, CertGetNameStringW, szOID_COMMON_NAME,
    };
    let oid = szOID_COMMON_NAME.cast();
    // SAFETY: a null buffer of length 0 asks for the needed length.
    let needed = unsafe {
        CertGetNameStringW(
            cert_ctx,
            CERT_NAME_ATTR_TYPE,
            0,
            oid,
            std::ptr::null_mut(),
            0,
        )
    };
    let mut name = vec![0u16; needed as usize];
    // SAFETY: `name` holds `needed` characters.
    let written = unsafe {
        CertGetNameStringW(
            cert_ctx,
            CERT_NAME_ATTR_TYPE,
            0,
            oid,
            name.as_mut_ptr(),
            needed,
        )
    };
    String::from_utf16_lossy(&name[..(written as usize).saturating_sub(1)])
}

/// Returns `true` iff `path` is a plain regular file on Windows carrying a
/// valid Authenticode signature (`WinVerifyTrust == 0`) whose embedded signer
/// certificate subject contains `expected_publisher`.
///
/// Off Windows (where Authenticode verification is unavailable), always returns
/// `false` so callers keep the file untouched.
pub fn verify_signed_by_publisher(path: &Path, expected_publisher: &str) -> bool {
    let expected = expected_publisher.trim();
    if expected.is_empty() || !plain(path, false) {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;
        use windows_sys::Win32::Security::Cryptography::{
            CERT_FIND_SUBJECT_CERT, CERT_INFO, CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED,
            CERT_QUERY_FORMAT_FLAG_BINARY, CERT_QUERY_OBJECT_FILE, CMSG_SIGNER_INFO,
            CMSG_SIGNER_INFO_PARAM, CertCloseStore, CertFindCertificateInStore,
            CertFreeCertificateContext, CryptMsgClose, CryptMsgGetParam, CryptQueryObject,
            PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
        };
        use windows_sys::Win32::Security::WinTrust::{
            WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
            WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY,
            WTD_UI_NONE, WinVerifyTrust,
        };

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
        let status =
            unsafe { WinVerifyTrust(ptr::null_mut(), &mut action, (&raw mut data).cast()) };
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        unsafe {
            let _ = WinVerifyTrust(ptr::null_mut(), &mut action, (&raw mut data).cast());
        }
        if status != 0 {
            return false;
        }

        let mut encoding = 0u32;
        let mut content_type = 0u32;
        let mut format_type = 0u32;
        let mut store: *mut core::ffi::c_void = ptr::null_mut();
        let mut msg: *mut core::ffi::c_void = ptr::null_mut();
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
            return false;
        }
        let matched = (|| -> bool {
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
                || (signer_len as usize) < size_of::<CMSG_SIGNER_INFO>()
            {
                return false;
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
                return false;
            }
            let signer = unsafe { &*(buf.as_ptr() as *const CMSG_SIGNER_INFO) };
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
                return false;
            }
            // SAFETY: `cert_ctx` is a valid certificate context until it is freed.
            let name = unsafe { certificate_common_name(cert_ctx) };
            unsafe { CertFreeCertificateContext(cert_ctx) };
            name == expected
        })();
        unsafe {
            CertCloseStore(store, 0);
            CryptMsgClose(msg);
        }
        matched
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(paths: &AppPaths, dir: &Path, version: &str) {
        let exe = paths.executable(dir);
        let marker = paths.marker(dir);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&exe, b"fixture").unwrap();
        fs::write(&marker, version).unwrap();
    }

    #[test]
    fn launch_deadline_covers_setup_and_recovery_contention() {
        let paths = AppPaths::bareed();
        let temp = tempfile::tempdir().unwrap();
        assert!(LAUNCH_WAIT >= Duration::from_secs(90) + SETTLE_DELAY * SETTLE_RETRIES * 6);
        let current = temp.path().join("current");
        let holder = paths.lock(&current).unwrap();
        for exclusive in [true, false] {
            if exclusive {
                holder.lock().unwrap();
            } else {
                holder.lock_shared().unwrap();
            }
            let error = paths
                .launch_guard(&current, Duration::from_millis(50))
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            holder.unlock().unwrap();
        }
    }

    #[test]
    fn launch_waits_for_swap_and_keeps_shared_lock_through_validation() {
        let paths = AppPaths::bareed();
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("current");
        let previous = paths.previous(&current);
        let swap = paths.lock(&current).unwrap();
        swap.lock().unwrap();
        fixture(&paths, &previous, "0.6.33");
        let pending = current.clone();
        let worker_paths = paths.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let launch = std::thread::spawn(move || {
            tx.send(()).unwrap();
            worker_paths.launch_guard(&pending, LAUNCH_WAIT).unwrap()
        });
        rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!current.exists() && !launch.is_finished());
        fixture(&paths, &current, "0.6.34");
        swap.unlock().unwrap();
        let guard = launch.join().unwrap();
        assert!(matches!(swap.try_lock(), Err(fs::TryLockError::WouldBlock)));
        assert_eq!(
            paths.managed_version(&current).unwrap().to_string(),
            "0.6.34"
        );
        drop(guard);
        swap.try_lock().unwrap();
        fs::rename(&current, temp.path().join("abandoned")).unwrap();
        swap.unlock().unwrap();
        let _guard = paths.launch_guard(&current, LAUNCH_WAIT).unwrap();
        assert_eq!(
            paths.managed_version(&current).unwrap().to_string(),
            "0.6.33"
        );
        assert!(!previous.exists());
    }

    #[test]
    fn write_and_take_failure_sanitizes_bounds_and_consumes() {
        let paths = AppPaths::bareed();
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("current");
        fs::create_dir_all(&current).unwrap();
        let noisy = format!("line1\n\x07{}", "x".repeat(2000));
        paths.write_failure(&current, &noisy).unwrap();
        let got = paths.take_failure(&current).unwrap();
        assert!(got.len() <= 512);
        assert!(!got.chars().any(char::is_control));
        assert!(got.starts_with("line1"));
        assert!(paths.take_failure(&current).is_none());
    }

    #[test]
    fn file_lock_unlocks_on_drop_even_while_duplicate_descriptor_remains_open() {
        let paths = AppPaths::bareed();
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("current");
        fs::create_dir_all(&current).unwrap();

        let file = paths.lock(&current).unwrap();
        file.try_lock().unwrap();
        let dup = file.try_clone().unwrap();
        let guard = FileLock::new(file);
        drop(guard);

        // Even while `dup` (simulating a forked child pre-exec) stays open,
        // `FileLock::drop` explicitly unlocked the open file description so a
        // new handle can acquire the lock immediately.
        let second = paths.lock(&current).unwrap();
        second
            .try_lock()
            .expect("lock must be acquirable immediately after FileLock drop despite open dup fd");
        let _ = second.unlock();
        drop(dup);
    }

    #[test]
    fn m2_shared_version_reader_precedence_and_n5_unreadable_version() {
        // Minimal valid PE with VS_FIXEDFILEINFO version 0.1.7.0.
        fn synthetic_pe(major: u16, minor: u16, patch: u16) -> Vec<u8> {
            let mut pe = vec![0u8; 1024];
            pe[0..2].copy_from_slice(b"MZ");
            pe[60..64].copy_from_slice(&0x80u32.to_le_bytes());
            pe[0x80..0x84].copy_from_slice(b"PE\0\0");
            pe[0x86..0x88].copy_from_slice(&1u16.to_le_bytes()); // 1 section
            pe[0x94..0x96].copy_from_slice(&0xE0u16.to_le_bytes()); // opt header size
            let sec = 0x80 + 24 + 0xE0;
            pe[sec..sec + 8].copy_from_slice(b".rsrc\0\0\0");
            pe[sec + 16..sec + 20].copy_from_slice(&128u32.to_le_bytes()); // raw_size
            pe[sec + 20..sec + 24].copy_from_slice(&512u32.to_le_bytes()); // raw_ptr
            let rsrc = 512;
            pe[rsrc..rsrc + 8].copy_from_slice(&[0xBD, 0x04, 0xEF, 0xFE, 0x00, 0x00, 0x01, 0x00]);
            let ms = (u32::from(major) << 16) | u32::from(minor);
            let ls = u32::from(patch) << 16;
            pe[rsrc + 8..rsrc + 12].copy_from_slice(&ms.to_le_bytes());
            pe[rsrc + 12..rsrc + 16].copy_from_slice(&ls.to_le_bytes());
            pe
        }

        let tmp = tempfile::tempdir().unwrap();
        // Flat app (e.g. Nosos): marker (.maktab-version) > PE exe > weak registry.
        let nosos = AppPaths::new("Nosos", InstallLayout::Flat);
        let dir = tmp.path().join("Nosos");
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            nosos.read_installed_version(&dir, Some("0.1.7")),
            InstalledVersion::NotInstalled
        );

        let exe = nosos.executable(&dir);
        fs::write(&exe, synthetic_pe(0, 1, 7)).unwrap();
        // No marker -> reads PE version (strong), ignoring stale registry 0.1.0!
        assert_eq!(
            nosos.read_installed_version(&dir, Some("0.1.0")),
            InstalledVersion::Known {
                version: semver::Version::new(0, 1, 7),
                source: VersionSource::Executable,
            }
        );

        // Marker written by flat setup -> beats both PE version and stale registry!
        fs::write(dir.join(FLAT_VERSION_FILE), "0.2.0\n").unwrap();
        assert_eq!(
            nosos.read_installed_version(&dir, Some("0.1.0")),
            InstalledVersion::Known {
                version: semver::Version::new(0, 2, 0),
                source: VersionSource::Marker,
            }
        );

        // Unreadable marker + non-PE exe -> registry is weak evidence only (strong_version == None)!
        fs::write(dir.join(FLAT_VERSION_FILE), "corrupt!!!").unwrap();
        fs::write(&exe, b"plain-binary").unwrap();
        let reg_only = nosos.read_installed_version(&dir, Some("0.1.7"));
        assert_eq!(
            reg_only,
            InstalledVersion::Known {
                version: semver::Version::new(0, 1, 7),
                source: VersionSource::Registry,
            }
        );
        assert!(reg_only.strong_version().is_none());
        assert_eq!(nosos.read_disk_version(&dir), None);
        // N5: Folder with unreadable version marker is still recognized as our managed folder!
        assert!(nosos.is_managed_folder(&dir).is_ok());

        // Versioned app (Bareed): unreadable marker does NOT fail is_managed_folder,
        // while missing executable DOES fail it.
        let bareed = AppPaths::bareed();
        let bdir = tmp.path().join("Bareed").join("current");
        let bexe = bareed.executable(&bdir);
        let bmarker = bareed.marker(&bdir);
        fs::create_dir_all(bexe.parent().unwrap()).unwrap();
        fs::create_dir_all(bmarker.parent().unwrap()).unwrap();
        fs::write(&bexe, b"bareed").unwrap();
        fs::write(&bmarker, "not-a-semver").unwrap();
        assert!(bareed.is_managed_folder(&bdir).is_ok());
        assert_eq!(bareed.read_disk_version(&bdir), None);

        let unrelated = tmp.path().join("Unrelated");
        fs::create_dir_all(&unrelated).unwrap();
        fs::write(unrelated.join("notes.txt"), b"hi").unwrap();
        assert!(bareed.is_managed_folder(&unrelated).is_err());
    }

    #[test]
    fn app_paths_all_os_layouts_flat_and_versioned_agree() {
        let tmp = tempfile::tempdir().unwrap();
        let flat = AppPaths::new("Nosos", InstallLayout::Flat);
        let versioned = AppPaths::bareed();

        // Explicitly exercise Windows, Linux, and macOS layouts on EVERY host OS.
        for os in [OsLayout::Windows, OsLayout::Linux, OsLayout::Macos] {
            let tag = format!("{os:?}");
            // 1. Flat layout
            let fdir = tmp.path().join(format!("flat-{tag}")).join("Nosos");
            let fexe = flat.executable_for(&fdir, os);
            let fmarker = flat.marker_for(&fdir, os);
            let fmanifest = flat.manifest_for(&fdir, os);
            fs::create_dir_all(&fdir).unwrap();
            assert_eq!(fmarker, fdir.join(FLAT_VERSION_FILE));
            assert_eq!(
                fmanifest,
                fdir.join(super::super::owned_tree::INSTALL_MANIFEST)
            );
            match os {
                OsLayout::Windows => assert_eq!(fexe, fdir.join("Nosos.exe")),
                OsLayout::Linux | OsLayout::Macos => assert_eq!(fexe, fdir.join("nosos")),
            }
            assert_eq!(
                flat.read_installed_version_for(&fdir, Some("0.1.7"), os),
                InstalledVersion::NotInstalled
            );
            fs::write(&fexe, b"bin").unwrap();
            fs::write(&fmarker, "0.2.3\n").unwrap();
            assert!(flat.is_managed_folder_for(&fdir, os).is_ok());
            assert_eq!(
                flat.read_disk_version_for(&fdir, os),
                Some(semver::Version::new(0, 2, 3))
            );
            assert_eq!(
                flat.setup_lock_path(&fdir),
                fdir.parent().unwrap().join(".Nosos-setup.lock")
            );
            assert_eq!(
                flat.removing_dir(&fdir),
                fdir.parent().unwrap().join(".Nosos-removing")
            );
            assert_eq!(flat.scratch_prefix("old"), ".Nosos-old-");
            assert_eq!(flat.scratch_prefix("new"), ".Nosos-new-");

            // 2. Versioned layout (Bareed)
            let vdir = tmp.path().join(format!("ver-{tag}")).join(match os {
                OsLayout::Macos => "Bareed.app",
                OsLayout::Windows | OsLayout::Linux => "current",
            });
            let vexe = versioned.executable_for(&vdir, os);
            let vmarker = versioned.marker_for(&vdir, os);
            let vmanifest = versioned.manifest_for(&vdir, os);
            fs::create_dir_all(vexe.parent().unwrap()).unwrap();
            fs::create_dir_all(vmarker.parent().unwrap()).unwrap();
            match os {
                OsLayout::Windows => {
                    assert_eq!(vexe, vdir.join("Bareed.exe"));
                    assert_eq!(vmarker, vdir.join(".bareed-version"));
                    assert_eq!(
                        vmanifest,
                        vdir.join(super::super::owned_tree::INSTALL_MANIFEST)
                    );
                }
                OsLayout::Linux => {
                    assert_eq!(vexe, vdir.join("Bareed"));
                    assert_eq!(vmarker, vdir.join(".bareed-version"));
                    assert_eq!(
                        vmanifest,
                        vdir.join(super::super::owned_tree::INSTALL_MANIFEST)
                    );
                }
                OsLayout::Macos => {
                    assert_eq!(vexe, vdir.join("Contents/MacOS/Bareed"));
                    assert_eq!(vmarker, vdir.join("Contents/Resources/.bareed-version"));
                    assert_eq!(
                        vmanifest,
                        vdir.join("Contents/_CodeSignature/CodeResources")
                    );
                }
            }
            fs::write(&vexe, b"bin").unwrap();
            fs::write(&vmarker, "0.6.59\n").unwrap();
            assert!(versioned.is_managed_folder_for(&vdir, os).is_ok());
            assert_eq!(
                versioned.read_disk_version_for(&vdir, os),
                Some(semver::Version::new(0, 6, 59))
            );
            // Unreadable version marker must STILL count as managed (N5).
            fs::write(&vmarker, "corrupt!!!").unwrap();
            assert!(versioned.is_managed_folder_for(&vdir, os).is_ok());
            assert_eq!(versioned.read_disk_version_for(&vdir, os), None);
            assert_eq!(versioned.setup_lock_path(&vdir), versioned.lock_path(&vdir));
            assert_eq!(
                versioned.removing_dir(&vdir),
                versioned.unfinished_uninstall(&vdir)
            );
            assert_eq!(versioned.scratch_prefix("stage"), ".bareed-stage-");
        }
    }

    #[cfg(windows)]
    #[test]
    fn open_image_pins_regular_file() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("Setup.exe");
        fs::write(&file, b"hello").unwrap();
        let (_dir, _fh, resolved) = open_image(&file).unwrap();
        assert_eq!(resolved, file.canonicalize().unwrap());
    }

    #[test]
    fn probe_4_is_staged_update_artifact_matches_v0652_random_downloads_only() {
        // 6-character random names (including words like `backup`) are NEVER
        // accepted on filename alone by `is_staged_update_artifact`.
        assert!(!is_staged_update_artifact(
            "Bareed",
            "BareedSetup-a1b2c3.exe"
        ));
        assert!(!is_staged_update_artifact(
            "Bareed",
            "BareedSetup-backup.exe"
        ));
        assert!(is_legacy_random_download_name(
            "Bareed",
            "BareedSetup-a1b2c3.exe"
        ));
        assert!(is_legacy_random_download_name(
            "Bareed",
            "BareedSetup-Z9x8Y7.exe"
        ));
        assert!(!is_legacy_random_download_name(
            "Bareed",
            "BareedSetup-notes.txt"
        ));
        assert!(!is_legacy_random_download_name(
            "Bareed",
            "BareedSetup-12345.exe"
        ));
        assert!(!is_legacy_random_download_name(
            "Bareed",
            "BareedSetup-1234567.exe"
        ));
        assert!(!is_legacy_random_download_name(
            "Bareed",
            "BareedSetup-a1b2c_.exe"
        ));
        assert!(!is_legacy_random_download_name(
            "Bareed",
            "BareedSetup-my-backup.exe"
        ));

        // Publisher proof rejects unsigned files (and off Windows returns false).
        let temp = tempfile::tempdir().unwrap();
        let unsigned = temp.path().join("BareedSetup-backup.exe");
        fs::write(&unsigned, b"personal backup").unwrap();
        assert!(!verify_signed_by_publisher(
            &unsigned,
            OFFICIAL_SIGNING_PUBLISHER
        ));
        #[cfg(windows)]
        {
            let sys_cmd = Path::new(r"C:\Windows\System32\cmd.exe");
            if sys_cmd.is_file() {
                assert!(!verify_signed_by_publisher(
                    sys_cmd,
                    OFFICIAL_SIGNING_PUBLISHER
                ));
            }
        }
    }
}
