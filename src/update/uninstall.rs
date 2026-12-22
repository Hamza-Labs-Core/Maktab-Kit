// SPDX-License-Identifier: MPL-2.0
//! Safe per-user Windows uninstallation engine shared by Bareed and the
//! Maktab suite.
//!
//! Generalizes Bareed's `packaging/uninstall.rs`:
//! - HKCU Installed apps registration/removal (`Software\...\Uninstall\<Key>`)
//! - Throwaway test registry key guard (`BAREED_TEST_REGISTRY_ROOT` and
//!   `MAKTAB_SETUP_TEST_REGISTRY_ROOT`)
//! - Cooperative app closing via [`super::closing`]
//! - Safe self-relocation to `%TEMP%`, parking of the running image, and
//!   rollback if removing any program file or the registry key fails
//! - Safe symlink/reparse-point-aware optional user data removal
//! - Optional Windows AppContainer profile cleanup (e.g. Bareed's attachment
//!   viewer container)

use super::{
    closing,
    install_paths::{AppPaths, SETTLE_DELAY, SETTLE_RETRIES, plain},
};
#[cfg(windows)]
use std::env;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    thread,
    time::Duration,
};

/// The HKCU key listing per-user installed applications.
pub const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

/// Environment variable pointing tests at a throwaway HKCU root (`Software\BareedTest-*`
/// or `Software\MaktabTest-*`).
pub const BAREED_TEST_ROOT: &str = "BAREED_TEST_REGISTRY_ROOT";

/// Kit-wide alias for the throwaway HKCU test root.
pub const MAKTAB_TEST_ROOT: &str = "MAKTAB_SETUP_TEST_REGISTRY_ROOT";

/// Standard cancellation string returned when the user cancels uninstall.
pub const CANCELLED: &str = closing::CANCELLED;

/// A registry string or DWORD value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Text(String),
    Number(u32),
}

/// Formatter hook for localized messages: `say(english_template, arg)`.
pub type Say = fn(&str, &str) -> String;

/// Default English formatter.
pub fn english(text: &str, arg: &str) -> String {
    text.replace("{0}", arg)
}

/// Every translatable template passed to [`Plan::say`].
pub const TEXT: &[&str] = &[
    "Some files could not be removed: {0}",
    "another program is using it",
    "access was denied",
    "Unable to delete the attachment viewer's container. {0}",
    "Windows answered {0}.",
    "Bareed could not be taken off the list of installed apps. {0}",
    "{0} could not be taken off the list of installed apps. {1}",
    "Windows could not finish this step.",
];

/// Converts forward slashes to Windows backslashes for registry/shell paths.
pub fn windows_path(path: &Path) -> String {
    path.display().to_string().replace('/', "\\")
}

/// Formats a path without the `\\?\` verbatim prefix for user messages.
pub fn shown(path: &Path) -> String {
    let text = windows_path(path);
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
}

/// Application-specific parameters for [`Plan`] and HKCU registration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppUninstallConfig {
    /// Path & lock configuration for the app.
    pub paths: AppPaths,
    /// Version string written to `DisplayVersion`.
    pub version: String,
    /// Publisher name written to `Publisher` (`"Hamza Labs"`).
    pub publisher: String,
    /// Homepage URL written to `URLInfoAbout`.
    pub url: String,
    /// Subkey name under `UNINSTALL_KEY` (e.g. `"Bareed"` or `"HamzaLabs.Nosos"`).
    pub registry_key: String,
    /// Uninstaller filename inside the app folder (e.g. `"BareedUninstall.exe"` or `"uninstall.exe"`).
    pub uninstaller_name: String,
    /// Temp folder prefix for the relocated uninstaller copy (e.g. `"BareedUninstall-"`).
    pub worker_prefix: String,
    /// Optional Windows AppContainer prefix to delete on uninstall (e.g. `"hamzalabs.bareed.attachmentviewer"`).
    pub app_container: Option<String>,
    /// Allowed profile entry names when deleting a symlinked user profile folder.
    pub allowed_profile_names: Vec<String>,
    /// Allowed prefix for temporary files inside a symlinked profile folder.
    pub allowed_profile_tmp_prefix: Option<String>,
    /// Optional extra fixed sibling entries in the app's parent folder (e.g. `"providers"`).
    pub extra_program_entries: Vec<String>,
}

impl AppUninstallConfig {
    /// Standard Bareed uninstall configuration matching Bareed's `packaging/uninstall.rs`.
    pub fn bareed(version: impl Into<String>) -> Self {
        Self {
            paths: AppPaths::bareed(),
            version: version.into(),
            publisher: "Hamza Labs".into(),
            url: "https://bareed.hamzalabs.dev/".into(),
            registry_key: "Bareed".into(),
            uninstaller_name: "BareedUninstall.exe".into(),
            worker_prefix: "BareedUninstall-".into(),
            app_container: Some("hamzalabs.bareed.attachmentviewer".into()),
            allowed_profile_names: vec![
                "vault".into(),
                "vault.lock".into(),
                "mail.rocks".into(),
                "updates".into(),
                "theme.txt".into(),
                "Print".into(),
                "Opened attachments".into(),
            ],
            allowed_profile_tmp_prefix: Some(".bareed-vault-tmp-".into()),
            extra_program_entries: vec!["providers".into()],
        }
    }

    /// Registry values for Settings > Apps / Programs and Features.
    pub fn entry(&self, dir: &Path, size_kib: u32) -> Vec<(&'static str, Value)> {
        use Value::*;
        let install_location = match self.paths.layout {
            super::install_paths::InstallLayout::Versioned => dir.parent().unwrap_or(dir),
            super::install_paths::InstallLayout::Flat => dir,
        };
        let uninstaller = windows_path(&dir.join(&self.uninstaller_name));
        vec![
            ("DisplayName", Text(self.paths.app_name.clone())),
            ("DisplayVersion", Text(self.version.clone())),
            ("Publisher", Text(self.publisher.clone())),
            (
                "DisplayIcon",
                Text(format!(
                    "{},0",
                    windows_path(&dir.join(format!("{}.exe", self.paths.app_name)))
                )),
            ),
            ("InstallLocation", Text(windows_path(install_location))),
            ("EstimatedSize", Number(size_kib)),
            ("UninstallString", Text(format!("\"{uninstaller}\""))),
            (
                "QuietUninstallString",
                Text(format!("\"{uninstaller}\" --quiet")),
            ),
            ("URLInfoAbout", Text(self.url.clone())),
            ("NoModify", Number(1)),
            ("NoRepair", Number(1)),
        ]
    }
}

fn dir_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path).map_or(0, |entries| {
        entries.flatten().map(|e| dir_bytes(&e.path())).sum()
    })
}

/// Computes `dir`'s size in KiB for `EstimatedSize`.
pub fn size_kib(dir: &Path) -> u32 {
    dir_bytes(dir).div_ceil(1024).min(u32::MAX as u64) as u32
}

/// What setup and the uninstaller may modify outside the install folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scope {
    /// Parent of the Uninstall entry under HKCU.
    pub registry: Option<String>,
    /// Whether to delete Windows AppContainer profiles.
    pub container: bool,
    /// Desktop folder for cleaning up a matching shortcut.
    pub desktop: Option<PathBuf>,
}

impl Scope {
    /// Isolated scope touching neither HKCU, AppContainers, nor the desktop.
    pub fn isolated() -> Self {
        Self {
            registry: None,
            container: false,
            desktop: None,
        }
    }

    /// Live Windows scope, redirecting to a throwaway HKCU root when
    /// `BAREED_TEST_REGISTRY_ROOT` or `MAKTAB_SETUP_TEST_REGISTRY_ROOT` is set.
    #[cfg(windows)]
    pub fn system() -> Self {
        use windows_sys::Win32::UI::Shell::FOLDERID_Desktop;
        if let Some(root) = env::var(BAREED_TEST_ROOT)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                env::var(MAKTAB_TEST_ROOT)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
        {
            return Self {
                registry: test_parent(&root),
                ..Self::isolated()
            };
        }
        Self {
            registry: Some(UNINSTALL_KEY.into()),
            container: true,
            desktop: known_folder(&FOLDERID_Desktop),
        }
    }
}

/// Validates a throwaway HKCU test root (`Software\BareedTest-<alnum/dash>` or
/// `Software\MaktabTest-<alnum/dash>`), refusing anything else so real keys
/// can never be targeted by accident.
pub fn test_parent(root: &str) -> Option<String> {
    let root = root
        .strip_prefix(r"HKCU\")
        .unwrap_or(root)
        .trim_end_matches('\\');
    let name = root
        .strip_prefix(r"Software\BareedTest-")
        .or_else(|| root.strip_prefix(r"Software\MaktabTest-"))?;
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        .then(|| format!(r"{root}\Uninstall"))
}

#[cfg(windows)]
fn known_folder(folder: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{System::Com::CoTaskMemFree, UI::Shell::SHGetKnownFolderPath};
    // SAFETY: `SHGetKnownFolderPath` allocates a NUL-terminated UTF-16 buffer
    // via COM task allocator on success; freed via `CoTaskMemFree`.
    unsafe {
        let mut path = std::ptr::null_mut();
        let found = SHGetKnownFolderPath(folder, 0, std::ptr::null_mut(), &mut path) >= 0
            && !path.is_null();
        let result = found.then(|| {
            let len = (0..).take_while(|&i| *path.add(i) != 0).count();
            PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(
                path, len,
            )))
        });
        if !path.is_null() {
            CoTaskMemFree(path.cast());
        }
        result
    }
}

/// Lists the app in Windows Settings > Apps under `scope.registry`.
#[cfg(windows)]
pub fn register(cfg: &AppUninstallConfig, dir: &Path, scope: &Scope) -> io::Result<()> {
    if let Some(parent) = &scope.registry {
        registry::write(parent, &cfg.registry_key, &cfg.entry(dir, size_kib(dir)))?;
    }
    Ok(())
}

/// Program entries in the install parent `base` that setup created (excluding
/// the install lock itself, which is removed last).
pub fn program_files(cfg: &AppUninstallConfig, base: &Path) -> Vec<PathBuf> {
    let stem = &cfg.paths.stem;
    let fixed = [
        "current".to_owned(),
        format!(".{stem}-previous"),
        format!(".{stem}-unfinished-uninstall"),
        format!(".{stem}-quit"),
        format!(".{stem}-update-failed"),
        format!(".{stem}-recover"),
    ];
    let stage_prefix = format!(".{stem}-stage-");
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut found: Vec<_> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            fixed.iter().any(|f| f == name.as_ref())
                || cfg.extra_program_entries.iter().any(|e| e == name.as_ref())
                || name.starts_with(&stage_prefix)
        })
        .map(|entry| entry.path())
        .collect();
    found.sort();
    found
}

/// Staged `<App>Setup-*` installer files inside `updates` (preserving the
/// release watermark).
pub fn staged_updates(app_name: &str, updates: &Path) -> Vec<PathBuf> {
    if !plain(updates, true) {
        return Vec::new();
    }
    let prefix = format!("{app_name}Setup-");
    let Ok(entries) = fs::read_dir(updates) else {
        return Vec::new();
    };
    let mut found: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect();
    found.sort();
    found
}

/// Complete uninstall execution plan (parameterized so tests target throwaway
/// folders and keys).
pub struct Plan {
    pub config: AppUninstallConfig,
    pub dir: PathBuf,
    pub scope: Scope,
    pub start_menu: Option<PathBuf>,
    pub profile: PathBuf,
    pub packages: Option<PathBuf>,
    pub worker: PathBuf,
    pub delete_data: bool,
    pub say: Say,
}

/// Summary of items kept or left behind after a completed uninstall.
#[derive(Debug, Default)]
pub struct Done {
    /// Non-fatal leftover items (e.g. a locked shortcut).
    pub problems: Vec<String>,
    /// Data paths kept because a symlink led to them and they may hold other files.
    pub kept: Vec<PathBuf>,
    /// Running uninstaller image parked outside the app folder for [`leave`].
    pub parked: Option<PathBuf>,
}

impl Plan {
    /// Builds a live Windows [`Plan`] for `config` and `dir`.
    #[cfg(windows)]
    pub fn system(
        config: AppUninstallConfig,
        dir: &Path,
        profile_subpath: &str,
    ) -> io::Result<Self> {
        let local = AppPaths::base("LOCALAPPDATA")?;
        let profile = local.join(profile_subpath);
        let worker = worker_dir(&config.worker_prefix).unwrap_or_else(env::temp_dir);
        Ok(Self {
            config,
            dir: dir.to_owned(),
            scope: Scope::system(),
            start_menu: AppPaths::base("APPDATA")
                .ok()
                .map(|a| a.join(r"Microsoft\Windows\Start Menu\Programs")),
            profile,
            packages: Some(local.join("Packages")),
            worker,
            delete_data: false,
            say: english,
        })
    }

    /// Shortcuts pointing to this installation.
    pub fn shortcuts(&self) -> Vec<PathBuf> {
        let link_name = format!("{}.lnk", self.config.paths.app_name);
        let mut links: Vec<_> = self
            .start_menu
            .iter()
            .map(|f| f.join(&link_name))
            .filter(|l| l.is_file())
            .collect();
        if let Some(desktop) = &self.scope.desktop {
            let link = desktop.join(&link_name);
            if shortcut_opens(&link, &self.config.paths.executable(&self.dir)) {
                links.push(link);
            }
        }
        links
    }

    /// Formats an `io::Error` without Rust's English `(os error N)` suffix.
    pub fn reason(&self, e: &io::Error) -> String {
        match e.raw_os_error() {
            Some(32 | 33) => (self.say)("another program is using it", ""),
            Some(5) => (self.say)("access was denied", ""),
            Some(_) => {
                let text = e.to_string();
                (self.say)(
                    text.split(" (os error ").next().unwrap_or_default().trim(),
                    "",
                )
            }
            None if e.kind() == io::ErrorKind::PermissionDenied => {
                (self.say)("access was denied", "")
            }
            None => {
                const GENERAL: &str = "Windows could not finish this step.";
                let text = e.to_string();
                let said = (self.say)(&text, "");
                if said == text && (self.say)(GENERAL, "") != GENERAL {
                    (self.say)(GENERAL, "")
                } else {
                    said
                }
            }
        }
    }

    fn item(&self, path: &Path, e: &io::Error) -> String {
        format!("{} ({})", shown(path), self.reason(e))
    }

    /// Explains any uninstall error in the window's language, keeping
    /// [`CANCELLED`] verbatim.
    pub fn explain_str(&self, err: &str) -> String {
        if err == CANCELLED {
            CANCELLED.into()
        } else {
            (self.say)(err, "")
        }
    }

    fn unfinished(&self, left: &[String]) -> String {
        (self.say)("Some files could not be removed: {0}", &left.join("; "))
    }

    fn profile_name_allowed(&self, name: &str) -> bool {
        self.config.allowed_profile_names.iter().any(|n| n == name)
            || self
                .config
                .allowed_profile_tmp_prefix
                .as_deref()
                .is_some_and(|prefix| name.starts_with(prefix))
    }
}

fn shortcut_opens(link: &Path, target: &Path) -> bool {
    let Ok(bytes) = fs::read(link) else {
        return false;
    };
    let wanted = windows_path(target).to_lowercase();
    let narrow = String::from_utf8_lossy(&bytes).to_lowercase();
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    narrow.contains(&wanted)
        || String::from_utf16_lossy(&units)
            .to_lowercase()
            .contains(&wanted)
}

const PATIENCE: u32 = if cfg!(test) { 12 } else { SETTLE_RETRIES };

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

fn folder_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        std::os::windows::fs::FileTypeExt::is_symlink_dir(&meta.file_type())
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

fn remove_entry(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    match patient(|| {
        if folder_link(&meta) {
            fs::remove_dir(path)
        } else if meta.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        }
    }) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn remove_profile_data(plan: &Plan) -> Result<Vec<PathBuf>, (PathBuf, io::Error)> {
    let profile = &plan.profile;
    let at = |path: &Path| {
        let path = path.to_owned();
        move |e| (path, e)
    };
    let meta = match fs::symlink_metadata(profile) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other.map_err(at(profile))?,
    };
    let linked = meta.file_type().is_symlink();
    let folder = if linked {
        match fs::canonicalize(profile) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return remove_entry(profile)
                    .map(|()| Vec::new())
                    .map_err(at(profile));
            }
            other => other.map_err(at(profile))?,
        }
    } else {
        profile.to_owned()
    };
    if linked && (!folder.is_dir() || folder.parent().is_none()) {
        return Ok(vec![folder]);
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(&folder).map_err(at(&folder))? {
        names.push(entry.map_err(at(&folder))?.file_name());
    }
    if linked && !names.is_empty() {
        let ours = plain(&folder.join("vault"), false) || plain(&folder.join("mail.rocks"), true);
        if !ours
            || !names
                .iter()
                .all(|n| n.to_str().is_some_and(|s| plan.profile_name_allowed(s)))
        {
            return Ok(vec![folder]);
        }
    }
    let kept = names
        .iter()
        .map(|n| folder.join(n))
        .filter(|p| p.is_symlink())
        .filter_map(|p| fs::canonicalize(p).ok())
        .collect();
    names.sort_by_key(|n| (n == "vault", n == "mail.rocks"));
    for name in &names {
        let path = folder.join(name);
        remove_entry(&path).map_err(at(&path))?;
    }
    if linked && !names.is_empty() {
        let _ = fs::remove_dir(&folder);
    }
    remove_entry(profile).map_err(at(profile))?;
    Ok(kept)
}

fn remove_empty_parent(parent: &Path) {
    if plain(parent, true) {
        let _ = fs::remove_dir(parent);
    } else if let Ok(folder) = fs::canonicalize(parent)
        && fs::remove_dir(folder).is_ok()
    {
        let _ = remove_entry(parent);
    }
}

fn remove_app_files(cfg: &AppUninstallConfig, dir: &Path) -> Result<(), (PathBuf, io::Error)> {
    if !plain(dir, true) {
        return Ok(());
    }
    let entries = fs::read_dir(dir).map_err(|e| (dir.to_owned(), e))?;
    let (app, marker) = (cfg.paths.executable(dir), cfg.paths.marker(dir));
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| (dir.to_owned(), e))?.path();
        if !path
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(&cfg.uninstaller_name))
        {
            paths.push(path);
        }
    }
    paths.sort_by_key(|p| (*p == marker, *p == app));
    for path in paths {
        remove_entry(&path).map_err(|e| (path, e))?;
    }
    Ok(())
}

fn random_token() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn park(path: &Path, worker_prefix: &str, worker: &Path) -> io::Result<PathBuf> {
    let name = format!("{worker_prefix}{}.exe", random_token());
    let beside = worker.join(&name);
    if fs::rename(path, &beside).is_ok() {
        return Ok(beside);
    }
    let base = path.ancestors().nth(2).ok_or(io::ErrorKind::NotFound)?;
    let mut places: Vec<PathBuf> = base.parent().map(Path::to_owned).into_iter().collect();
    if let Ok(real) = fs::canonicalize(base) {
        let top = real.ancestors().last().unwrap_or(&real);
        if top != real && Some(top) != real.parent() {
            places.push(top.to_owned());
        }
    }
    let mut last = io::Error::from(io::ErrorKind::NotFound);
    for place in places {
        let folder = place.join(format!("{worker_prefix}{}", random_token()));
        if let Err(e) = fs::create_dir(&folder) {
            last = e;
            continue;
        }
        let parked = folder.join(&name);
        match patient(|| fs::rename(path, &parked)) {
            Ok(()) => return Ok(parked),
            Err(e) => {
                let _ = fs::remove_dir(&folder);
                last = e;
            }
        }
    }
    Err(last)
}

fn unpark(parked: &Path, worker: &Path) {
    if let Some(folder) = parked.parent().filter(|f| *f != worker) {
        let _ = fs::remove_dir(folder);
    }
}

fn finish(plan: &Plan) -> Result<Option<PathBuf>, String> {
    let dir = &plan.dir;
    let running = dir.join(&plan.config.uninstaller_name);
    let failed = |path: &Path, e: &io::Error| plan.unfinished(&[plan.item(path, e)]);
    let parked = if running.is_file() {
        Some(
            park(&running, &plan.config.worker_prefix, &plan.worker)
                .map_err(|e| failed(&running, &e))?,
        )
    } else {
        None
    };
    let restore = || {
        if let Some(parked) = &parked {
            let _ = fs::create_dir(dir);
            if patient(|| fs::rename(parked, &running)).is_ok() {
                unpark(parked, &plan.worker);
            }
        }
    };
    if let Err(e) = match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(_) => patient(|| fs::remove_dir(dir)),
    } {
        restore();
        return Err(failed(dir, &e));
    }
    #[cfg(windows)]
    if let Some(parent) = &plan.scope.registry
        && let Err(e) = registry::delete(parent, &plan.config.registry_key)
    {
        restore();
        let _ = register(&plan.config, dir, &plan.scope);
        let reason = plan.reason(&e);
        if plan.config.paths.app_name == "Bareed" {
            return Err((plan.say)(
                "Bareed could not be taken off the list of installed apps. {0}",
                &reason,
            ));
        }
        return Err(format!(
            "{} could not be taken off the list of installed apps. {reason}",
            plan.config.paths.app_name
        ));
    }
    Ok(parked.filter(|parked| {
        let gone = fs::remove_file(parked).is_ok();
        if gone {
            unpark(parked, &plan.worker);
        }
        !gone
    }))
}

/// Executes `plan`, closing a running copy cooperatively, removing program
/// files, shortcuts, staged updates, optional user profile data, optional
/// Windows AppContainer profiles, and the Installed apps entry (rolling back
/// on failure).
pub fn run(
    plan: &Plan,
    cancel: &AtomicBool,
    limit: Option<Duration>,
    mut notify: impl FnMut(&str, bool),
) -> Result<Done, String> {
    let dir = &plan.dir;
    let base = dir.parent().unwrap_or(dir);
    let mut done = Done::default();
    let lock = if base.is_dir() {
        Some(
            closing::close(&plan.config.paths, dir, cancel, true, limit, &mut notify)
                .map_err(|e| plan.explain_str(&e))?,
        )
    } else {
        None
    };
    let removing_msg = format!("Removing {}...", plan.config.paths.app_name);
    notify(&removing_msg, false);
    let mut left = Vec::new();
    for path in program_files(&plan.config, base)
        .into_iter()
        .filter(|p| p != dir)
    {
        if let Err(e) = remove_entry(&path) {
            left.push(plan.item(&path, &e));
        }
    }
    if left.is_empty()
        && let Err((path, e)) = remove_app_files(&plan.config, dir)
    {
        left.push(plan.item(&path, &e));
    }
    if !left.is_empty() {
        return Err(plan.unfinished(&left));
    }
    let updates = plan.profile.join("updates");
    for path in plan
        .shortcuts()
        .into_iter()
        .chain(staged_updates(&plan.config.paths.app_name, &updates))
    {
        if let Err(e) = remove_entry(&path) {
            done.problems.push(plan.item(&path, &e));
        }
    }
    if plain(&updates, true) {
        let _ = fs::remove_dir(&updates);
    }
    if plan.delete_data {
        done.kept = remove_profile_data(plan)
            .map_err(|(path, e)| plan.unfinished(&[plan.item(&path, &e)]))?;
        if let Some(parent) = plan.profile.parent() {
            remove_empty_parent(parent);
        }
    }
    let container_list = containers(
        plan.config.app_container.as_deref(),
        plan.packages.as_deref(),
    );
    #[cfg(windows)]
    if plan.scope.container {
        for name in &container_list {
            if let Err(hr) = delete_container(name) {
                let answer = (plan.say)("Windows answered {0}.", &format!("0x{hr:08X}"));
                done.problems.push((plan.say)(
                    "Unable to delete the attachment viewer's container. {0}",
                    &answer,
                ));
            }
        }
    }
    if let Some(packages) = &plan.packages {
        for name in &container_list {
            let leftover = packages.join(name);
            if plain(&leftover, true)
                && let Err(e) = remove_entry(&leftover)
            {
                done.problems.push(plan.item(&leftover, &e));
            }
        }
    }
    done.parked = finish(plan)?;
    if let Some(lock) = lock {
        drop(lock);
        let _ = fs::remove_file(plan.config.paths.lock_path(dir));
        remove_empty_parent(base);
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::Shell::{
            SHCNE_ASSOCCHANGED, SHCNF_FLUSH, SHCNF_IDLIST, SHChangeNotify,
        };
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST | SHCNF_FLUSH,
            std::ptr::null(),
            std::ptr::null(),
        );
    }
    for problem in &done.problems {
        eprintln!("{} uninstall: {problem}", plan.config.paths.app_name);
    }
    Ok(done)
}

/// Copies the running uninstaller to `%TEMP%` when invoked from inside the
/// install tree and waits for the copy to finish, returning its exit code.
#[cfg(windows)]
pub fn relocate(cfg: &AppUninstallConfig, dir: &Path) -> io::Result<Option<i32>> {
    let exe = env::current_exe()?;
    let base = dir.parent().unwrap_or(dir);
    let inside = match (exe.canonicalize(), base.canonicalize()) {
        (Ok(exe), Ok(base)) => exe.starts_with(base),
        _ => false,
    };
    if !inside {
        return Ok(None);
    }
    let folder = env::temp_dir().join(format!("{}{}", cfg.worker_prefix, random_token()));
    fs::create_dir(&folder)?;
    let copy = folder.join(&cfg.uninstaller_name);
    fs::copy(&exe, &copy)?;
    let status = std::process::Command::new(&copy)
        .args(env::args_os().skip(1))
        .current_dir(env::temp_dir())
        .status()?;
    Ok(Some(status.code().unwrap_or(1)))
}

#[cfg(windows)]
fn worker_dir(worker_prefix: &str) -> Option<PathBuf> {
    let folder = env::current_exe().ok()?.parent()?.to_owned();
    folder
        .file_name()?
        .to_string_lossy()
        .starts_with(worker_prefix)
        .then_some(folder)
}

#[cfg(windows)]
fn delete_at_restart(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    unsafe { MoveFileExW(wide.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) != 0 }
}

#[cfg(windows)]
fn system_folder() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let mut buffer = [0u16; 260];
    let n = unsafe {
        windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
            buffer.as_mut_ptr(),
            buffer.len() as u32,
        )
    } as usize;
    (n > 0 && n < buffer.len()).then(|| std::ffi::OsString::from_wide(&buffer[..n]).into())
}

#[cfg(windows)]
fn cleanup_cmd(system: &Path, folders: &[PathBuf]) -> Option<std::process::Command> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut line = format!(
        "\"{}\" -n 6 127.0.0.1 >nul",
        windows_path(&system.join("ping.exe"))
    );
    for folder in folders {
        line.push_str(&format!(" & rd /s /q \"{}\"", windows_path(folder)));
    }
    if line.contains('%') {
        return None;
    }
    let mut command = std::process::Command::new(system.join("cmd.exe"));
    command
        .raw_arg(format!("/d /q /v:off /s /c \"{line}\""))
        .current_dir(system)
        .creation_flags(CREATE_NO_WINDOW);
    Some(command)
}

/// Cleans up the temporary relocated uninstaller folder (and any parked image)
/// after the uninstaller exits.
#[cfg(windows)]
pub fn leave(worker_prefix: &str, parked: Option<&Path>) {
    let mut folders: Vec<_> = worker_dir(worker_prefix).into_iter().collect();
    if let Some(folder) = parked.and_then(Path::parent) {
        let ours = folder
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(worker_prefix));
        if ours && !folders.iter().any(|f| f == folder) {
            folders.push(folder.to_owned());
        }
    }
    for folder in &folders {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            delete_at_restart(&entry.path());
        }
        delete_at_restart(folder);
    }
    if !folders.is_empty()
        && let Some(mut command) = system_folder().and_then(|sys| cleanup_cmd(&sys, &folders))
    {
        let _ = command.spawn();
    }
}

/// Returns all Windows AppContainer names matching `base_container` (exact +
/// `<base_container>.*` per-process leftovers found under `packages`).
pub fn containers(base_container: Option<&str>, packages: Option<&Path>) -> Vec<String> {
    let Some(base) = base_container else {
        return Vec::new();
    };
    let mut found = vec![base.to_owned()];
    if let Some(Ok(entries)) = packages.map(fs::read_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name
                .strip_prefix(base)
                .and_then(|rest| rest.strip_prefix('.'))
                .is_some_and(|rest| !rest.is_empty())
            {
                found.push(name);
            }
        }
    }
    found
}

/// Deletes a Windows AppContainer profile by name, treating missing profiles as
/// already deleted.
#[cfg(windows)]
pub fn delete_container(name: &str) -> Result<(), u32> {
    use windows_sys::Win32::Security::Isolation::DeleteAppContainerProfile;
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let hr = unsafe { DeleteAppContainerProfile(wide.as_ptr()) };
    if hr >= 0 || matches!(hr as u32, 0x8007_0002 | 0x8007_0003 | 0x8007_0490) {
        return Ok(());
    }
    Err(hr as u32)
}

/// HKCU registry helpers via Win32 APIs.
#[cfg(windows)]
pub mod registry {
    use super::Value;
    use std::{io, ptr};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD,
        REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW,
        RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn check(code: u32) -> io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(code as i32))
        }
    }

    pub fn write(parent: &str, key: &str, values: &[(&str, Value)]) -> io::Result<()> {
        let path = wide(&format!(r"{parent}\{key}"));
        let mut handle: HKEY = ptr::null_mut();
        unsafe {
            check(RegCreateKeyExW(
                HKEY_CURRENT_USER,
                path.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                ptr::null(),
                &mut handle,
                ptr::null_mut(),
            ))?;
            let result = values.iter().try_for_each(|(name, value)| {
                let name = wide(name);
                check(match value {
                    Value::Text(text) => {
                        let data = wide(text);
                        RegSetValueExW(
                            handle,
                            name.as_ptr(),
                            0,
                            REG_SZ,
                            data.as_ptr().cast(),
                            (data.len() * 2) as u32,
                        )
                    }
                    Value::Number(n) => RegSetValueExW(
                        handle,
                        name.as_ptr(),
                        0,
                        REG_DWORD,
                        (&raw const *n).cast(),
                        4,
                    ),
                })
            });
            RegCloseKey(handle);
            result
        }
    }

    pub fn read(parent: &str, key: &str, name: &str) -> Option<Value> {
        let path = wide(&format!(r"{parent}\{key}"));
        let name = wide(name);
        let mut handle: HKEY = ptr::null_mut();
        unsafe {
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                path.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut handle,
            ) != 0
            {
                return None;
            }
            let (mut kind, mut size) = (0u32, 0u32);
            let mut value = None;
            if RegQueryValueExW(
                handle,
                name.as_ptr(),
                ptr::null(),
                &mut kind,
                ptr::null_mut(),
                &mut size,
            ) == 0
            {
                let mut data = vec![0u8; size as usize];
                if RegQueryValueExW(
                    handle,
                    name.as_ptr(),
                    ptr::null(),
                    &mut kind,
                    data.as_mut_ptr(),
                    &mut size,
                ) == 0
                {
                    value = match kind {
                        REG_DWORD if size == 4 => Some(Value::Number(u32::from_le_bytes(
                            data[..4].try_into().unwrap(),
                        ))),
                        REG_SZ => {
                            let units: Vec<u16> = data[..size as usize]
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|&c| u16::from_le_bytes(c))
                                .collect();
                            Some(Value::Text(
                                String::from_utf16_lossy(&units)
                                    .trim_end_matches('\0')
                                    .to_owned(),
                            ))
                        }
                        _ => None,
                    };
                }
            }
            RegCloseKey(handle);
            value
        }
    }

    pub fn delete(parent: &str, key: &str) -> io::Result<()> {
        let path = wide(&format!(r"{parent}\{key}"));
        match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path.as_ptr()) } {
            0 | 2 => Ok(()),
            code => check(code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(cfg: &AppUninstallConfig, dir: &Path) {
        let exe = cfg.paths.executable(dir);
        let marker = cfg.paths.marker(dir);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&exe, vec![7u8; 3000]).unwrap();
        fs::write(&marker, &cfg.version).unwrap();
        fs::write(dir.join(&cfg.uninstaller_name), vec![1u8; 5000]).unwrap();
    }

    #[test]
    fn bareed_entry_matches_settings_and_programs_and_features() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let dir = Path::new(r"C:\Users\someone\AppData\Local").join("Programs/Bareed/current");
        let values = cfg.entry(&dir, 2048);
        let get = |name: &str| {
            values
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        let text = |s: &str| Value::Text(s.into());
        assert_eq!(get("DisplayName"), text("Bareed"));
        assert_eq!(get("DisplayVersion"), text("0.6.57"));
        assert_eq!(get("Publisher"), text("Hamza Labs"));
        assert_eq!(
            get("DisplayIcon"),
            text(r"C:\Users\someone\AppData\Local\Programs\Bareed\current\Bareed.exe,0")
        );
        assert_eq!(
            get("InstallLocation"),
            text(r"C:\Users\someone\AppData\Local\Programs\Bareed")
        );
        assert_eq!(get("EstimatedSize"), Value::Number(2048));
        assert_eq!(
            get("UninstallString"),
            text(r#""C:\Users\someone\AppData\Local\Programs\Bareed\current\BareedUninstall.exe""#)
        );
        assert_eq!(
            get("QuietUninstallString"),
            text(
                r#""C:\Users\someone\AppData\Local\Programs\Bareed\current\BareedUninstall.exe" --quiet"#
            )
        );
    }

    #[test]
    fn test_parent_accepts_only_throwaway_keys() {
        assert_eq!(
            test_parent(r"HKCU\Software\BareedTest-1f2e").as_deref(),
            Some(r"Software\BareedTest-1f2e\Uninstall")
        );
        assert_eq!(
            test_parent(r"HKCU\Software\MaktabTest-abc9\").as_deref(),
            Some(r"Software\MaktabTest-abc9\Uninstall")
        );
        for wrong in [
            "",
            r"Software\Microsoft\Windows\CurrentVersion",
            r"Software\BareedTest-",
            r"Software\MaktabTest-x\..\Microsoft",
            r"HKLM\Software\BareedTest-1",
        ] {
            assert_eq!(test_parent(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn program_files_selects_only_managed_entries() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        for dir in [
            "current",
            ".bareed-previous",
            ".bareed-stage-aB3dE9",
            "providers",
        ] {
            fixture(&cfg, &base.join(dir));
        }
        for file in [
            ".bareed-quit",
            ".bareed-update-failed",
            ".bareed-install.lock",
            "notes.txt",
        ] {
            fs::write(base.join(file), b"x").unwrap();
        }
        fs::create_dir(base.join("Other")).unwrap();
        let names: Vec<_> = program_files(&cfg, base)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                ".bareed-previous",
                ".bareed-quit",
                ".bareed-stage-aB3dE9",
                ".bareed-update-failed",
                "current",
                "providers",
            ]
        );
    }

    #[test]
    fn run_removes_app_and_leaves_data_unless_requested() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let dir = base.join("current");
        let profile = temp.path().join("Profile/Desktop");
        fixture(&cfg, &dir);
        fs::create_dir_all(profile.join("updates")).unwrap();
        fs::write(profile.join("vault"), b"secret").unwrap();
        fs::write(profile.join("updates/BareedSetup-partial.exe"), b"old").unwrap();
        fs::write(profile.join("updates/release-watermark"), b"wm").unwrap();
        let plan = Plan {
            config: cfg,
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: profile.clone(),
            packages: None,
            worker: temp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done.problems.is_empty());
        assert!(!dir.exists());
        assert!(profile.join("vault").is_file());
        assert!(!profile.join("updates/BareedSetup-partial.exe").exists());
        assert!(profile.join("updates/release-watermark").is_file());
    }
}
