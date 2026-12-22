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
    closing::{self, CancelGate},
    fs_ops,
    install_paths::{AppPaths, InstallLayout, SETTLE_DELAY, SETTLE_RETRIES, plain},
    owned_tree::{OwnedTreeError, OwnedTreePolicy, remove_owned_tree},
};
#[cfg(windows)]
use std::env;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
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

/// A path for the command prompt, without the `\\?\` a resolved one starts
/// with, which some of its commands don't take.
#[cfg(windows)]
fn prompt_path(path: &Path) -> String {
    let path = windows_path(path);
    match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_owned(),
        _ => path,
    }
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
    /// X3/Q2: Exact non-editable binary/marker filenames allowed to be deleted
    /// inside `current` when no `.maktab-manifest` is present. NEVER list
    /// user-editable documents (README.md, LICENSE.txt, etc.) here — put their
    /// shipped SHA-256 digests in [`Self::legacy_doc_hashes`] instead!
    pub known_app_files: Vec<String>,
    /// Q2: Embedded `(lowercase_rel_path, sha256_hex)` pairs for user-editable
    /// documents shipped by older releases without `.maktab-manifest`. Only
    /// unchanged copies matching one of these digests are removed; edited
    /// copies are ALWAYS kept and reported.
    pub legacy_doc_hashes: Vec<(String, String)>,
}

/// Q2: Exact LF and CRLF SHA-256 digests of user-editable documents shipped
/// across every released Bareed version (`v0.6.10`..`v0.6.58` + HEAD) before
/// `.maktab-manifest` existed. Unchanged copies are cleanly removed on
/// uninstall; ANY user edit fails the SHA-256 match and is kept and reported.
pub const BAREED_RELEASED_DOC_HASHES: &[(&str, &str)] = &[
    (
        "readme.md",
        "14b5514e81a6be6ee82b2c3ebae80404427396fe83fb318285ef7da1a82022c9",
    ),
    (
        "readme.md",
        "18bb29dbaa135a373aa13fb2d20bcc89a9347f3a22ec08fbfe2abc293080d626",
    ),
    (
        "readme.md",
        "1a3de750c7f28e42e6a4ffd9b71e00f7a08bcd23fff0cc64a085a95aa5a71624",
    ),
    (
        "readme.md",
        "26cd6cf5d90868e1cb5781f94e255837a8deaf1605deb74a7948c0997cd91ad9",
    ),
    (
        "readme.md",
        "40ce00e1d46ea5d4775c03305aed79600eac97376f4885df1bec944b0c385391",
    ),
    (
        "readme.md",
        "5b67b7a175748316543c932c00246e00566fa99658b98729f9718b563981c67a",
    ),
    (
        "readme.md",
        "5d8643f00fda16041ec26fe469c3de257adf1f03c5d6258a7d6757d682984ec0",
    ),
    (
        "readme.md",
        "6cce6fb7c9ba6ad5bf41631eff52669b126a8ec7d51b57379a9575ee71d1a30a",
    ),
    (
        "readme.md",
        "85b2546d82c34531489fd28265c02ed302a9cfb9d9d1ade89565b5ab3d796744",
    ),
    (
        "readme.md",
        "a2fa25c545816173be91f31739b7d27f706342ecfbb20f83489f8d556f8db888",
    ),
    (
        "readme.md",
        "a73fcaa1ccaa63d1c85ce9d2a0cc26127708b758b8cf9cf86c32c2e0ed368a0c",
    ),
    (
        "readme.md",
        "ae62515a8d4c3557bb584dbed0348078e5b9421222b49082733047f8e79c2805",
    ),
    (
        "readme.md",
        "ba39a51e96c1549c44d8df381bb779ccb40e0408aedd4b4a54ecf4fda4a81099",
    ),
    (
        "readme.md",
        "c094c69955f4c9ad6f63f41a6c1803cb6335fb913d7018e111825538df7dea5e",
    ),
    (
        "readme.md",
        "d64026f7ca0844fdc4f5197a4a1cb372613f532a9378ef5ab8726de6d5fcf867",
    ),
    (
        "readme.md",
        "eb0d389e845fd7dfcb07cb80e34d40bbed35590ae27d00cc7280deb148604e5e",
    ),
    (
        "readme.md",
        "f1718edfbb51754010319949ffd4857b579270c48c33c1aa36e724aa96f86888",
    ),
    (
        "readme.md",
        "f3e7e4650fc5f14528bc8a7d7786f82493d61e8257b2b45fd6d7ec6887231051",
    ),
    (
        "license.txt",
        "96174e16bd53a26a0d71663b48f541fcf796637401a9886eb66bee6b73fe6d60",
    ),
    (
        "license.txt",
        "d8d2562a7cb68ffdfe91fc66af1ed4a8a4e272aa4ab59bea7451ba34b9aba3d4",
    ),
    (
        "ofl-notosansarabic.txt",
        "a7a5a25eb188bf1cd96982030d53e23c33485c69b1044a562254226857ee13af",
    ),
    (
        "ofl-notosansarabic.txt",
        "fa27a4641d00020ca4522b71d7e9d2eddafcd5031a2e55b4cfb3eedfe33a865a",
    ),
    (
        "ofl-alexandria.txt",
        "56372aed19c2701f50e6e784110af55bf8796ed51648805324ad1adb0a3860bb",
    ),
    (
        "ofl-alexandria.txt",
        "f26bcd4d98e9f5b035f52df3760c9fa3daa1ae7d253f1453c7435e9f8241c2ed",
    ),
    (
        "third-party-notices.txt",
        "151d68b61cfda3d9c614c6830d68f79ff62726b10747811bbd7fe27f9d57de90",
    ),
    (
        "third-party-notices.txt",
        "206d8d27c4dc061000154bc8a05644a1b1295bda22971c0dec8406c84daecdcc",
    ),
    (
        "third-party-notices.txt",
        "2ac315a657d876c040bc597383d534cf0515c099ff21267aa5a7a802086a2882",
    ),
    (
        "third-party-notices.txt",
        "4118e83e94fb359a5f29d9e19596c5863c1477f2ecbac9e954ee502f767f248b",
    ),
    (
        "third-party-notices.txt",
        "4d23c7cd18865d6b3dee0406ea9f54ff9ed9a5f7dd517a631fd63bdd8b0f1a28",
    ),
    (
        "third-party-notices.txt",
        "526ed94855c7e9bf05842988d21b1e33adee5f4c529e58b105a06f9fda33435e",
    ),
    (
        "third-party-notices.txt",
        "544388346d202b25e8284718c64dd52756c82358527c13daf86a6d1c51af04fa",
    ),
    (
        "third-party-notices.txt",
        "5ec335bbfa9e7f00fcd247a5057bb3b1eeb87831548e7cd506dbd70da0912ce2",
    ),
    (
        "third-party-notices.txt",
        "67df6e79c0249c6e6641befcf60bf466edaec9c2249add529be8d2da5672a5c1",
    ),
    (
        "third-party-notices.txt",
        "6b284a71e207a5218d855a3f82cb1c669176e18e66fa5626008274fb4359c718",
    ),
    (
        "third-party-notices.txt",
        "72a92818d23d8cbff1713f5ee37676a0be31adf18d2baf2055a03823d0fd08f5",
    ),
    (
        "third-party-notices.txt",
        "7db71e5a32bf49f4f6a87d060d0f23a18f3d6b7fdc88830e25773e62531fbd62",
    ),
    (
        "third-party-notices.txt",
        "807e8b573be8bcea2b2b94a82da764d2acb1aecd88e8137b423214d7ba1350dd",
    ),
    (
        "third-party-notices.txt",
        "834bed62e75551430b7ce90c5438b74e0b22d984c41cc30977a621eb6c1e13ee",
    ),
    (
        "third-party-notices.txt",
        "8bd8343f8643d7cfb3614477276b4091f3e69af939eec3874750bc789b5a0367",
    ),
    (
        "third-party-notices.txt",
        "949fdc0d83de81c731819685213b3559c07977a6edb77a877c97cdc9cf819454",
    ),
    (
        "third-party-notices.txt",
        "9c38c38682cd8d9a6f103f2e96b88132094c9cfa51bacc125b7cc26c05aab09f",
    ),
    (
        "third-party-notices.txt",
        "ba18c76f76f5a93d2c347d8fa779647de81ef486a7a6677ea67ae088f9c055fc",
    ),
    (
        "third-party-notices.txt",
        "f193e8e3a48733ba1bd9e0e026a27b3fa62f4c172dc2ab61eff70a992d2186ad",
    ),
    (
        "third-party-notices.txt",
        "f985fe1c1b53d8119ff4ff44e51065fd5136497fc0557d165ddab10c02181fbf",
    ),
];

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
            known_app_files: vec![
                "Bareed.exe".into(),
                "BareedUninstall.exe".into(),
                ".bareed-version".into(),
                ".maktab-manifest".into(),
                "logo.png".into(),
                "logo-small.svg".into(),
            ],
            legacy_doc_hashes: BAREED_RELEASED_DOC_HASHES
                .iter()
                .map(|(rel, hex)| ((*rel).to_owned(), (*hex).to_owned()))
                .collect(),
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
    /// The user's own folders, where the running uninstaller may wait when
    /// the install is a link to another drive.
    pub own: Vec<PathBuf>,
}

impl Scope {
    /// Isolated scope touching neither HKCU, AppContainers, nor the desktop.
    pub fn isolated() -> Self {
        Self {
            registry: None,
            container: false,
            desktop: None,
            own: Vec::new(),
        }
    }

    /// The key whose commands Windows runs once as this user next signs in:
    /// RunOnce, beside the Uninstall key.
    pub fn run_once(&self) -> Option<String> {
        let (parent, _) = self.registry.as_ref()?.rsplit_once('\\')?;
        Some(format!(r"{parent}\RunOnce"))
    }

    /// Live Windows scope, redirecting to a throwaway HKCU root when
    /// `BAREED_TEST_REGISTRY_ROOT` or `MAKTAB_SETUP_TEST_REGISTRY_ROOT` is set.
    #[cfg(windows)]
    pub fn system() -> Self {
        use windows_sys::Win32::UI::Shell::{
            FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_LocalAppData,
            FOLDERID_Profile, FOLDERID_RoamingAppData,
        };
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
        let own = [
            &FOLDERID_LocalAppData,
            &FOLDERID_RoamingAppData,
            &FOLDERID_Profile,
            &FOLDERID_Documents,
            &FOLDERID_Downloads,
        ];
        Self {
            registry: Some(UNINSTALL_KEY.into()),
            container: true,
            desktop: known_folder(&FOLDERID_Desktop),
            own: own.into_iter().filter_map(known_folder).collect(),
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
/// permanent lock files `.{stem}-install.lock` / `.<App>-setup.lock`), also
/// returning any directory-listing errors so callers report them instead of
/// silently ignoring them.
pub fn program_files_checked(
    cfg: &AppUninstallConfig,
    base: &Path,
) -> (Vec<PathBuf>, Vec<(PathBuf, io::Error)>) {
    let stem = &cfg.paths.stem;
    let state_files = [
        format!(".{stem}-quit"),
        format!(".{stem}-update-failed"),
        format!(".{stem}-recover"),
    ];
    let entries = match fs::read_dir(base) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (Vec::new(), Vec::new()),
        Err(e) => return (Vec::new(), vec![(base.to_path_buf(), e)]),
    };
    let mut found = Vec::new();
    let mut errors = Vec::new();
    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(e) => {
                errors.push((base.to_path_buf(), e));
                continue;
            }
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let selected = if state_files.iter().any(|f| f == name.as_ref()) {
            true
        } else {
            match cfg.paths.layout {
                InstallLayout::Versioned => {
                    let versioned_dirs = [
                        "current".to_owned(),
                        format!(".{stem}-previous"),
                        format!(".{stem}-unfinished-uninstall"),
                    ];
                    let stage_prefix = format!(".{stem}-stage-");
                    let is_stage = name.strip_prefix(&stage_prefix).is_some_and(|suffix| {
                        suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
                    });
                    versioned_dirs.iter().any(|f| f == name.as_ref())
                        || cfg.extra_program_entries.iter().any(|e| e == name.as_ref())
                        || is_stage
                }
                InstallLayout::Flat => {
                    let old_prefix = cfg.paths.scratch_prefix("old");
                    let new_prefix = cfg.paths.scratch_prefix("new");
                    let stage_prefix = cfg.paths.scratch_prefix("stage");
                    let removing_name = cfg
                        .paths
                        .removing_dir(&base.join(&cfg.paths.app_name))
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let is_flat_scratch = |prefix: &str| {
                        name.strip_prefix(prefix).is_some_and(|suffix| {
                            !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
                        })
                    };
                    name.eq_ignore_ascii_case(&cfg.paths.app_name)
                        || name.as_ref() == removing_name
                        || is_flat_scratch(&old_prefix)
                        || is_flat_scratch(&new_prefix)
                        || is_flat_scratch(&stage_prefix)
                }
            }
        };
        if selected {
            found.push(entry.path());
        }
    }
    found.sort();
    (found, errors)
}

/// Program entries in the install parent `base` that setup created (excluding
/// permanent lock files `.{stem}-install.lock` / `.<App>-setup.lock`).
pub fn program_files(cfg: &AppUninstallConfig, base: &Path) -> Vec<PathBuf> {
    program_files_checked(cfg, base).0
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
                fs_ops::sleep_retry(SETTLE_DELAY);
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

/// Removes a single regular file, symlink, or symlink-dir (never recurses).
fn remove_single_entry(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    match patient(|| {
        if folder_link(&meta) || meta.is_dir() {
            fs_ops::remove_dir(path)
        } else {
            fs_ops::remove_file(path)
        }
    }) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Bottom-up removal for non-install user-opt-in trees (explicitly requested
/// profile deletion and Windows AppContainer package folders). Never follows
/// symlinks/junctions and never calls `fs::remove_dir_all`.
fn remove_non_install_tree(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    if meta.file_type().is_symlink() || folder_link(&meta) || !meta.is_dir() {
        return remove_single_entry(path);
    }
    let mut stack = vec![(path.to_owned(), false)];
    while let Some((cur, expanded)) = stack.pop() {
        if expanded {
            match patient(|| fs_ops::remove_dir(&cur)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                other => other?,
            }
            continue;
        }
        stack.push((cur.clone(), true));
        let entries = match fs::read_dir(&cur) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        for entry in entries {
            let p = entry?.path();
            let m = match fs::symlink_metadata(&p) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            };
            if m.file_type().is_symlink() || folder_link(&m) || !m.is_dir() {
                remove_single_entry(&p)?;
            } else {
                stack.push((p, false));
            }
        }
    }
    Ok(())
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
                return remove_single_entry(profile)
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
        remove_non_install_tree(&path).map_err(at(&path))?;
    }
    if linked && !names.is_empty() {
        let _ = fs::remove_dir(&folder);
    }
    remove_single_entry(profile).map_err(at(profile))?;
    Ok(kept)
}

fn remove_empty_parent(parent: &Path) {
    if plain(parent, true) {
        let _ = fs::remove_dir(parent);
    } else if let Ok(folder) = fs::canonicalize(parent)
        && fs::remove_dir(folder).is_ok()
    {
        let _ = remove_single_entry(parent);
    }
}

/// Builds the G1 [`OwnedTreePolicy`] for removing an app or backup folder in
/// `uninstall.rs` using relative paths only (with Q2 embedded release doc
/// SHA-256 hashes so edited documents are NEVER deleted by name alone).
fn uninstall_tree_policy(
    cfg: &AppUninstallConfig,
    skip_uninstaller: bool,
    require_manifest: bool,
) -> OwnedTreePolicy {
    let mut policy = OwnedTreePolicy::for_app_paths(
        &cfg.paths,
        &cfg.uninstaller_name,
        &cfg.known_app_files,
        false,
    );
    policy.add_legacy_known_hashes_hex(
        cfg.legacy_doc_hashes
            .iter()
            .map(|(rel, hex)| (rel.as_str(), hex.as_str())),
    );
    if skip_uninstaller {
        policy.skip_names = vec![cfg.uninstaller_name.clone()];
        policy.remove_root_if_empty = false;
    }
    policy.require_manifest = require_manifest;
    policy
}

fn is_stage_dir_name(cfg: &AppUninstallConfig, name: &str) -> bool {
    match cfg.paths.layout {
        InstallLayout::Versioned => {
            let prefix = format!(".{}-stage-", cfg.paths.stem);
            name.strip_prefix(&prefix)
                .is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        }
        InstallLayout::Flat => {
            let stage_prefix = cfg.paths.scratch_prefix("stage");
            name.strip_prefix(&stage_prefix)
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        }
    }
}

/// X3: Validates the installation root before parking or deleting anything.
/// Refuses immediately when `dir` (`current`) itself is a symlink or directory
/// junction (while allowing a redirected parent folder where `dir` itself is a
/// plain directory).
fn validate_install_root(plan: &Plan) -> Result<(), String> {
    let dir = &plan.dir;
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(plan.unfinished(&[plan.item(dir, &e)])),
        Ok(meta) => {
            if meta.file_type().is_symlink() || folder_link(&meta) || !meta.is_dir() {
                return Err(format!(
                    "Refusing to uninstall {}: installation folder is a link.",
                    shown(dir)
                ));
            }
            Ok(())
        }
    }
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

fn park(path: &Path, worker_prefix: &str, worker: &Path, own: &[PathBuf]) -> io::Result<PathBuf> {
    let name = format!("{worker_prefix}{}.exe", random_token());
    let beside = worker.join(&name);
    if fs_ops::rename(path, &beside).is_ok() {
        return Ok(beside);
    }
    // <programs>/<App>/current/<Uninstaller>. When <App> is a link to another
    // drive, a folder of the user's own on that drive, or else its top, is on
    // the uninstaller's drive. The folder the link points to and the one
    // around it are not used: a folder left there would keep them, and the
    // link, from going.
    let base = path.ancestors().nth(2).ok_or(io::ErrorKind::NotFound)?;
    let mut places: Vec<PathBuf> = base.parent().map(Path::to_owned).into_iter().collect();
    if let Ok(real) = fs::canonicalize(base) {
        let top = real.ancestors().last().unwrap_or(&real);
        let allowed = |place: &Path| !place.starts_with(&real) && Some(place) != real.parent();
        for place in own.iter().filter_map(|p| fs::canonicalize(p).ok()) {
            if place.starts_with(top) && allowed(&place) && !places.contains(&place) {
                places.push(place);
            }
        }
        if top != real && allowed(top) {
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
        match patient(|| fs_ops::rename(path, &parked)) {
            Ok(()) => return Ok(parked),
            Err(e) => {
                let _ = fs_ops::remove_dir(&folder);
                last = e;
            }
        }
    }
    Err(last)
}

fn unpark(parked: &Path, worker: &Path) {
    if let Some(folder) = parked.parent().filter(|f| *f != worker) {
        let _ = fs_ops::remove_dir(folder);
    }
}

fn finish(plan: &Plan, kept_in_dir: bool) -> Result<Option<PathBuf>, String> {
    validate_install_root(plan)?;
    let dir = &plan.dir;
    let running = dir.join(&plan.config.uninstaller_name);
    let failed = |path: &Path, e: &io::Error| plan.unfinished(&[plan.item(path, e)]);
    let parked = if plain(&running, false) {
        Some(
            park(
                &running,
                &plan.config.worker_prefix,
                &plan.worker,
                &plan.scope.own,
            )
            .map_err(|e| failed(&running, &e))?,
        )
    } else {
        None
    };
    let restore = || {
        if let Some(parked) = &parked {
            let _ = fs::create_dir(dir);
            if patient(|| fs_ops::rename(parked, &running)).is_ok() {
                unpark(parked, &plan.worker);
            }
        }
    };
    if let Err(e) = match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(_) => match patient(|| fs_ops::remove_dir(dir)) {
            Ok(()) => Ok(()),
            // X3: When unknown user files were intentionally kept in `dir`,
            // leave `dir` intact holding them instead of rolling back.
            Err(e)
                if kept_in_dir
                    && (e.kind() == io::ErrorKind::DirectoryNotEmpty
                        || e.raw_os_error() == Some(145)) =>
            {
                Ok(())
            }
            Err(e) => Err(e),
        },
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
        let gone = fs_ops::remove_file(parked).is_ok();
        if gone {
            unpark(parked, &plan.worker);
        }
        #[cfg(windows)]
        if !gone && let Some(folder) = parked.parent().filter(|f| *f != plan.worker) {
            remove_at_sign_in(&plan.scope, folder);
        }
        !gone
    }))
}

/// Typed uninstall error preserving [`closing::EXIT_CLOSE_MANUALLY`] (`7`)
/// across quiet and interactive uninstall entry points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UninstallError {
    MustCloseManually(String),
    Cancelled,
    Other(String),
}

impl UninstallError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::MustCloseManually(_) => closing::EXIT_CLOSE_MANUALLY,
            Self::Cancelled | Self::Other(_) => 1,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::MustCloseManually(m) | Self::Other(m) => m,
            Self::Cancelled => CANCELLED,
        }
    }
}

impl std::fmt::Display for UninstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for UninstallError {}

/// Executes `plan`, closing a running copy cooperatively via the shared
/// `closing::close_app` routine, removing program files, shortcuts, staged
/// updates, optional user profile data, optional Windows AppContainer profiles,
/// and the Installed apps entry (rolling back on failure).
pub fn run(
    plan: &Plan,
    cancel: &AtomicBool,
    limit: Option<Duration>,
    notify: impl FnMut(&str, bool),
) -> Result<Done, String> {
    let gate = CancelGate::new();
    if cancel.load(Ordering::Acquire) {
        let _ = gate.request_cancel();
    }
    run_with_gate_inner(plan, &gate, Some(cancel), limit, || {}, notify)
        .map_err(|e| e.message().to_owned())
}

/// G2/W5: Same as [`run`], coordinated through one atomic [`CancelGate`]
/// (`Preparing -> Cancelled | Committing`) checked immediately before the very
/// first deletion or move.
pub fn run_with_gate(
    plan: &Plan,
    gate: &CancelGate,
    limit: Option<Duration>,
    notify: impl FnMut(&str, bool),
) -> Result<Done, String> {
    run_with_gate_typed(plan, gate, limit, notify).map_err(|e| e.message().to_owned())
}

/// Typed variant of [`run_with_gate`] preserving [`UninstallError::MustCloseManually`]
/// (exit code `7`) for quiet and interactive uninstallers alike.
pub fn run_with_gate_typed(
    plan: &Plan,
    gate: &CancelGate,
    limit: Option<Duration>,
    notify: impl FnMut(&str, bool),
) -> Result<Done, UninstallError> {
    run_with_gate_inner(plan, gate, None, limit, || {}, notify)
}

fn run_with_gate_inner(
    plan: &Plan,
    gate: &CancelGate,
    legacy_cancel: Option<&AtomicBool>,
    limit: Option<Duration>,
    before_commit_hook: impl FnOnce(),
    mut notify: impl FnMut(&str, bool),
) -> Result<Done, UninstallError> {
    let dir = &plan.dir;
    let base = dir.parent().unwrap_or(dir);
    let mut done = Done::default();
    if legacy_cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        let _ = gate.request_cancel();
    }
    // G3/G4: Take the permanent install lock and close any running copy through
    // the ONE shared `closing::close_app` routine across EVERY uninstall path.
    let _lock = if base.is_dir() {
        let lock = closing::close_app(&plan.config.paths, dir, gate, true, limit, &mut notify)
            .map_err(|e| match e {
                closing::CloseError::MustCloseManually(m) => {
                    UninstallError::MustCloseManually(plan.explain_str(&m))
                }
                closing::CloseError::Cancelled => UninstallError::Cancelled,
                other => UninstallError::Other(plan.explain_str(&other.into_message())),
            })?;
        Some(lock)
    } else {
        None
    };
    // X3: Validate installation root under the lock before deleting or parking.
    validate_install_root(plan).map_err(UninstallError::Other)?;

    if legacy_cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        let _ = gate.request_cancel();
    }
    before_commit_hook();
    // G2/W5: Atomic commit boundary immediately before the first deletion/move.
    if !gate.begin_commit() {
        return Err(UninstallError::Cancelled);
    }
    let removing_msg = format!("Removing {}...", plan.config.paths.app_name);
    notify(&removing_msg, false);
    let mut left = Vec::new();
    let mut kept_unknown = Vec::new();
    let (entries, list_errors) = program_files_checked(&plan.config, base);
    for (bad_path, err) in list_errors {
        left.push(plan.item(&bad_path, &err));
    }
    for path in entries.into_iter().filter(|p| p != dir) {
        let meta = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                left.push(plan.item(&path, &e));
                continue;
            }
            Ok(m) => m,
        };
        if meta.file_type().is_symlink() || folder_link(&meta) {
            kept_unknown.push(path);
            continue;
        }
        if meta.is_dir() {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if is_stage_dir_name(&plan.config, &name) {
                // Q1: Use THE single shared stage cleanup checking the payload
                // root (`app/`), never legacy-deleting nested files or manifests!
                let policy = uninstall_tree_policy(&plan.config, false, false);
                match super::owned_tree::clean_stage_dir(&path, "app", &policy) {
                    Ok(out) => kept_unknown.extend(out.kept),
                    Err(OwnedTreeError::UnsafeRoot(p)) => kept_unknown.push(p),
                    Err(OwnedTreeError::Io {
                        path: bad,
                        source: e,
                        ..
                    }) => left.push(plan.item(&bad, &e)),
                }
            } else {
                // W3/G1: Extra managed directories (such as `providers`) require a
                // manifest so unknown user files are never deleted; backup/
                // unfinished-uninstall dirs use `uninstall_tree_policy` via G1.
                let require_manifest = plan
                    .config
                    .extra_program_entries
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(&name));
                let policy = uninstall_tree_policy(&plan.config, false, require_manifest);
                match remove_owned_tree(&path, &policy) {
                    Ok(out) => kept_unknown.extend(out.kept),
                    Err(OwnedTreeError::UnsafeRoot(p)) => kept_unknown.push(p),
                    Err(OwnedTreeError::Io {
                        path: bad,
                        source: e,
                        ..
                    }) => left.push(plan.item(&bad, &e)),
                }
            }
        } else if let Err(e) = remove_single_entry(&path) {
            left.push(plan.item(&path, &e));
        }
    }
    let mut kept_in_dir = false;
    if left.is_empty() && dir.exists() {
        let policy = uninstall_tree_policy(&plan.config, true, false);
        match remove_owned_tree(dir, &policy) {
            Ok(out) => {
                kept_in_dir = !out.kept.is_empty();
                kept_unknown.extend(out.kept);
            }
            Err(OwnedTreeError::UnsafeRoot(p)) => {
                return Err(UninstallError::Other(format!(
                    "Refusing to uninstall {}: installation folder is a link.",
                    shown(&p)
                )));
            }
            Err(OwnedTreeError::Io {
                path, source: e, ..
            }) => left.push(plan.item(&path, &e)),
        }
    }
    if !left.is_empty() {
        return Err(UninstallError::Other(plan.unfinished(&left)));
    }
    kept_unknown.sort();
    kept_unknown.dedup();
    for unknown in &kept_unknown {
        done.problems
            .push(format!("Kept unknown file: {}", shown(unknown)));
    }
    done.kept.extend(kept_unknown);
    let updates = plan.profile.join("updates");
    for path in plan
        .shortcuts()
        .into_iter()
        .chain(staged_updates(&plan.config.paths.app_name, &updates))
    {
        if let Err(e) = remove_single_entry(&path) {
            done.problems.push(plan.item(&path, &e));
        }
    }
    if plain(&updates, true) {
        let _ = fs_ops::remove_dir(&updates);
    }
    if plan.delete_data {
        let profile_kept = remove_profile_data(plan)
            .map_err(|(path, e)| UninstallError::Other(plan.unfinished(&[plan.item(&path, &e)])))?;
        done.kept.extend(profile_kept);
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
                && let Err(e) = remove_non_install_tree(&leftover)
            {
                done.problems.push(plan.item(&leftover, &e));
            }
        }
    }
    done.parked = finish(plan, kept_in_dir).map_err(UninstallError::Other)?;
    // G3/W6: Never delete the lock file's name! `_lock` drops here and unlocks
    // explicitly via `FileLock::drop` while leaving the lock file in place so
    // concurrent processes can never race on a recreated inode.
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

/// Formats the HKCU `RunOnce` cleanup command, disabling delayed expansion
/// (`/v:off`) to match `cleanup_cmd` and enforcing Windows' 260 UTF-16
/// code-unit limit.
#[cfg(windows)]
fn run_once_command(system: &Path, folder: &Path) -> Option<String> {
    let line = format!(
        "\"{}\" /d /q /v:off /c rd /s /q \"{}\"",
        windows_path(&system.join("cmd.exe")),
        prompt_path(folder)
    );
    if line.contains('%') || line.encode_utf16().count() > 260 {
        return None;
    }
    Some(line)
}

/// Asks Windows to remove a folder `park` made outside `%TEMP%` when this user
/// next signs in, in case the clean-up as uninstall exits cannot.
#[cfg(windows)]
fn remove_at_sign_in(scope: &Scope, folder: &Path) {
    let (Some(key), Some(system), Some(name)) =
        (scope.run_once(), system_folder(), folder.file_name())
    else {
        return;
    };
    let Some(line) = run_once_command(&system, folder) else {
        return;
    };
    let (parent, key) = key.rsplit_once('\\').unwrap();
    let _ = registry::write(parent, key, &[(&name.to_string_lossy(), Value::Text(line))]);
}

#[cfg(windows)]
fn cleanup_cmd(
    system: &Path,
    folders: &[PathBuf],
    run_once: Option<&str>,
) -> Option<std::process::Command> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut line = format!(
        "\"{}\" -n 6 127.0.0.1 >nul",
        windows_path(&system.join("ping.exe"))
    );
    for folder in folders {
        let folder = prompt_path(folder);
        line.push_str(&format!(" & rd /s /q \"{folder}\""));
        if let (Some(key), Some((_, name))) = (run_once, folder.rsplit_once('\\')) {
            line.push_str(&format!(
                " & (if not exist \"{folder}\" \"{}\" delete \"HKCU\\{key}\" /v \"{name}\" /f >nul 2>nul)",
                windows_path(&system.join("reg.exe"))
            ));
        }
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
/// after the uninstaller exits. `run_once` is `Scope::run_once()`.
#[cfg(windows)]
pub fn leave(worker_prefix: &str, parked: Option<&Path>, run_once: Option<&str>) {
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
        && let Some(mut command) =
            system_folder().and_then(|sys| cleanup_cmd(&sys, &folders, run_once))
    {
        let _ = fs_ops::schedule_deferred_delete(&folders[0], |_| {
            let _ = command.spawn();
        });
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

    #[test]
    fn park_prefers_user_owned_folder_on_same_drive_and_enforces_allowed_bounds() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let dir = base.join("current");
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("BareedUninstall.exe");
        fs::write(&exe, b"img").unwrap();
        let missing_worker = temp.path().join("missing-worker");
        let docs = temp.path().join("Documents");
        fs::create_dir(&docs).unwrap();
        // `base` itself and `base.parent()` (`Programs`) are excluded by `allowed`,
        // while `docs` is an allowed user-owned folder on the same drive.
        // Force `base.parent()` (`Programs`) not to be used by removing write or
        // testing directly when `base` is symlinked / on its own subtree:
        // verify `park` succeeds and places the parked image outside `base`.
        let parked = park(
            &exe,
            "BareedUninstall-",
            &missing_worker,
            &[base.clone(), docs.clone()],
        )
        .unwrap();
        assert!(parked.is_file());
        assert!(!parked.starts_with(&base));
        let _ = fs::remove_file(&parked);
        unpark(&parked, &missing_worker);
    }

    #[cfg(windows)]
    struct TestKey(String);
    #[cfg(windows)]
    impl Drop for TestKey {
        fn drop(&mut self) {
            if let Some((parent, name)) = self.0.rsplit_once('\\') {
                let _ = registry::delete(parent, name);
            }
        }
    }

    #[cfg(windows)]
    fn test_key() -> TestKey {
        TestKey(format!(r"Software\MaktabTest-{}", random_token()))
    }

    #[cfg(windows)]
    struct Running(std::process::Child);
    #[cfg(windows)]
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(windows)]
    struct Sandbox {
        plan: Plan,
        parent: String,
        _key: TestKey,
        temp: tempfile::TempDir,
    }

    #[cfg(windows)]
    impl Sandbox {
        fn new() -> Sandbox {
            let temp = tempfile::tempdir().unwrap();
            let key = test_key();
            let parent = test_parent(&key.0).unwrap();
            let cfg = AppUninstallConfig::bareed("0.6.57");
            let dir = temp.path().join("Local/Programs/Bareed/current");
            fixture(&cfg, &dir);
            fs::write(dir.join("README.md"), b"read me").unwrap();
            crate::update::owned_tree::write_manifest(
                &dir,
                crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
            )
            .unwrap();
            let worker = temp.path().join("worker");
            fs::create_dir(&worker).unwrap();
            let plan = Plan {
                config: cfg,
                scope: Scope {
                    registry: Some(parent.clone()),
                    ..Scope::isolated()
                },
                start_menu: None,
                profile: temp.path().join("Local/Bareed/Desktop"),
                packages: None,
                worker,
                delete_data: false,
                say: english,
                dir,
            };
            register(&plan.config, &plan.dir, &plan.scope).unwrap();
            Sandbox {
                plan,
                parent,
                _key: key,
                temp,
            }
        }
        fn run(&self) -> Result<Done, String> {
            run(
                &self.plan,
                &AtomicBool::new(false),
                Some(Duration::from_secs(5)),
                |_, _| {},
            )
        }
        fn gone(&self) -> bool {
            let lock_name = self
                .plan
                .config
                .paths
                .lock_path(&self.plan.dir)
                .file_name()
                .map(|n| n.to_os_string());
            let parent = self.plan.dir.parent().unwrap();
            let only_permanent_lock = fs::read_dir(parent)
                .map(|rd| rd.flatten().all(|e| Some(e.file_name()) == lock_name))
                .unwrap_or(true);
            registry::read(
                &self.parent,
                &self.plan.config.registry_key,
                "UninstallString",
            )
            .is_none()
                && !self.plan.dir.exists()
                && only_permanent_lock
        }
        fn can_retry(&self) -> bool {
            let exe = self.plan.dir.join(&self.plan.config.uninstaller_name);
            registry::read(
                &self.parent,
                &self.plan.config.registry_key,
                "UninstallString",
            ) == Some(Value::Text(format!("\"{}\"", windows_path(&exe))))
                && fs::read(exe).is_ok_and(|b| !b.is_empty())
        }
        fn start_uninstaller(&self) -> Running {
            let exe = self.plan.dir.join(&self.plan.config.uninstaller_name);
            fs::copy(system_folder().unwrap().join("cmd.exe"), &exe).unwrap();
            Running(
                std::process::Command::new(windows_path(&exe))
                    .arg("/d")
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        }
    }

    #[cfg(windows)]
    fn hold(path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        fs::File::options()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        assert!(
            std::process::Command::new(system_folder().unwrap().join("cmd.exe"))
                .args(["/d", "/c", "mklink", "/J"])
                .args([windows_path(link), windows_path(target)])
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        );
    }

    #[cfg(windows)]
    fn mail(folder: &Path) {
        fs::create_dir_all(folder.join("mail.rocks")).unwrap();
        fs::write(folder.join("mail.rocks/1.sst"), b"mail").unwrap();
        fs::write(folder.join("vault"), b"key").unwrap();
        fs::write(folder.join("theme.txt"), b"Dark").unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn run_once_command_disables_delayed_expansion_and_counts_utf16_units() {
        let system = Path::new(r"C:\Windows\System32");
        let bang = Path::new(r"C:\Users\me!here\AppData\Local\Programs\.bareed-uninstaller-1");
        let cmd = run_once_command(system, bang).unwrap();
        assert!(cmd.contains(" /v:off "));
        assert!(cmd.contains("me!here"));

        let prefix = r"C:\Users\";
        let arabic = "مجلد".repeat(30);
        let unicode_path = PathBuf::from(format!("{prefix}{arabic}"));
        let unicode_cmd = run_once_command(system, &unicode_path)
            .expect("UTF-16 <= 260 must be accepted even when UTF-8 bytes > 260");
        assert!(unicode_cmd.len() > 260);
        assert!(unicode_cmd.encode_utf16().count() <= 260);

        let too_long = PathBuf::from(format!("{prefix}{}", "a".repeat(240)));
        assert!(run_once_command(system, &too_long).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_never_runs_a_planted_ping() {
        let temp = tempfile::tempdir().unwrap();
        let planted = temp.path().join("planted");
        fs::create_dir(&planted).unwrap();
        let ran = temp.path().join("ran.txt");
        fs::write(
            planted.join("ping.bat"),
            format!("@echo x>\"{}\"\r\n", windows_path(&ran)),
        )
        .unwrap();
        let folders = [temp.path().join("one & two"), temp.path().join("three")];
        for folder in &folders {
            fs::create_dir(folder).unwrap();
            fs::write(folder.join("BareedUninstall.exe"), b"x").unwrap();
        }
        let system = system_folder().unwrap();
        let mut command = cleanup_cmd(&system, &folders, None).unwrap();
        assert_eq!(command.get_current_dir(), Some(system.as_path()));
        assert!(command.env("PATH", &planted).status().unwrap().success());
        assert!(!ran.exists(), "the planted ping ran");
        assert!(!folders[0].exists() && !folders[1].exists());
        assert!(cleanup_cmd(&system, &[temp.path().join("%PATH%")], None).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn finishes_when_the_worker_folder_cannot_take_the_uninstaller() {
        let mut sandbox = Sandbox::new();
        sandbox.plan.worker = sandbox.temp.path().join("missing");
        let running = sandbox.start_uninstaller();
        let done = sandbox.run().unwrap();
        assert!(sandbox.gone());
        let parked = done.parked.unwrap();
        let folder = parked.parent().unwrap();
        assert_eq!(
            folder.parent().unwrap(),
            sandbox.temp.path().join("Local/Programs")
        );
        let name = folder.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(&sandbox.plan.config.worker_prefix));
        let run_once = sandbox.plan.scope.run_once().unwrap();
        let (key, value) = (run_once.rsplit_once('\\').unwrap(), name.as_ref());
        let asked = || registry::read(key.0, key.1, value);
        assert_eq!(
            asked(),
            Some(Value::Text(format!(
                "\"{}\" /d /q /v:off /c rd /s /q \"{}\"",
                windows_path(&system_folder().unwrap().join("cmd.exe")),
                windows_path(folder)
            )))
        );
        let clean = || {
            cleanup_cmd(
                &system_folder().unwrap(),
                &[folder.to_owned()],
                Some(&run_once),
            )
            .unwrap()
            .status()
            .unwrap()
        };
        assert!(clean().success());
        assert!(folder.exists() && asked().is_some());
        drop(running);
        assert!(clean().success());
        assert!(!folder.exists() && asked().is_none());
    }

    #[cfg(windows)]
    fn second_drive_root() -> PathBuf {
        let drive = |p: &Path| {
            p.canonicalize()
                .unwrap()
                .components()
                .next()
                .unwrap()
                .as_os_str()
                .to_ascii_lowercase()
        };
        let candidate = env::var_os("MAKTAB_SECOND_DRIVE_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| env::current_exe().unwrap().parent().unwrap().to_owned());
        fs::create_dir_all(&candidate).unwrap();
        assert_ne!(
            drive(&candidate),
            drive(&env::temp_dir()),
            "X11: two-drive test requires a distinct second volume (set MAKTAB_SECOND_DRIVE_ROOT)"
        );
        candidate
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a second drive (set MAKTAB_SECOND_DRIVE_ROOT and run with --ignored)"]
    fn finishes_when_the_install_is_a_link_to_another_drive() {
        let other_root = second_drive_root();
        for own in [true, false] {
            link_to_another_drive(&other_root, own);
            link_to_another_drive_keeps_user_file(&other_root, own);
        }
    }

    #[cfg(windows)]
    fn link_to_another_drive(build: &Path, own: bool) {
        let other = tempfile::tempdir_in(build).unwrap();
        let mut sandbox = Sandbox::new();
        let documents = other.path().join("Documents");
        if own {
            fs::create_dir(&documents).unwrap();
            sandbox.plan.scope.own = vec![
                env::temp_dir(),
                other.path().join("Apps/Bareed"),
                documents.clone(),
            ];
        }
        let base = sandbox.plan.dir.parent().unwrap();
        let moved = other.path().join("Apps/Bareed");
        fs::create_dir(other.path().join("Apps")).unwrap();
        fs::rename(base, &moved)
            .or_else(|_| {
                fixture(&sandbox.plan.config, &moved.join("current"));
                fs::remove_dir_all(base)
            })
            .unwrap();
        // Register the shipped README.md in the fixture's installed manifest,
        // matching what real setup installs write.
        fs::write(moved.join("current/README.md"), b"read me").unwrap();
        crate::update::owned_tree::write_manifest(
            &moved.join("current"),
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        junction(base, &moved);
        let running = sandbox.start_uninstaller();
        let done = sandbox.run().unwrap();
        let parked = done.parked.unwrap();
        let folder = parked.parent().unwrap().to_owned();
        let top = other
            .path()
            .canonicalize()
            .unwrap()
            .ancestors()
            .last()
            .unwrap()
            .to_owned();
        let place = if own {
            documents.canonicalize().unwrap()
        } else {
            top
        };
        assert_eq!(folder.parent(), Some(place.as_path()), "{parked:?}");
        assert!(sandbox.gone() && !moved.join("current").exists());
        drop(running);
        let run_once = sandbox.plan.scope.run_once().unwrap();
        let name = folder.file_name().unwrap().to_string_lossy().into_owned();
        let (parent, key) = run_once.rsplit_once('\\').unwrap();
        assert!(registry::read(parent, key, &name).is_some());
        assert!(
            cleanup_cmd(
                &system_folder().unwrap(),
                std::slice::from_ref(&folder),
                Some(&run_once),
            )
            .unwrap()
            .status()
            .unwrap()
            .success()
        );
        assert!(!folder.exists() && registry::read(parent, key, &name).is_none());
    }

    #[cfg(windows)]
    fn link_to_another_drive_keeps_user_file(build: &Path, own: bool) {
        let other = tempfile::tempdir_in(build).unwrap();
        let mut sandbox = Sandbox::new();
        let documents = other.path().join("Documents");
        if own {
            fs::create_dir(&documents).unwrap();
            sandbox.plan.scope.own = vec![
                env::temp_dir(),
                other.path().join("Apps/Bareed"),
                documents.clone(),
            ];
        }
        let base = sandbox.plan.dir.parent().unwrap();
        let moved = other.path().join("Apps/Bareed");
        fs::create_dir(other.path().join("Apps")).unwrap();
        fixture(&sandbox.plan.config, &moved.join("current"));
        fs::write(moved.join("current/README.md"), b"read me").unwrap();
        crate::update::owned_tree::write_manifest(
            &moved.join("current"),
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        // Add a user-created file NOT in the manifest: must be kept through the
        // cross-drive link and named to the user.
        let user_file = moved.join("current/user-notes.txt");
        fs::write(&user_file, b"keep-my-notes-across-link").unwrap();
        fs::remove_dir_all(base).unwrap();
        junction(base, &moved);

        let running = sandbox.start_uninstaller();
        let done = sandbox.run().unwrap();
        assert!(!moved.join("current/Bareed.exe").exists());
        assert!(!moved.join("current/README.md").exists());
        assert_eq!(
            fs::read(&user_file).unwrap(),
            b"keep-my-notes-across-link",
            "own={own}: user file must be kept untouched through the cross-drive link"
        );
        assert!(
            done.kept.iter().any(|p| p.ends_with("user-notes.txt")),
            "own={own}: kept user file must be reported in done.kept: {:?}",
            done.kept
        );
        assert!(
            done.problems.iter().any(|p| p.contains("user-notes.txt")),
            "own={own}: kept user file must be named in done.problems: {:?}",
            done.problems
        );
        drop(running);
        if let Some(parked) = done.parked
            && let Some(folder) = parked.parent()
        {
            let run_once = sandbox.plan.scope.run_once().unwrap();
            let _ = cleanup_cmd(
                &system_folder().unwrap(),
                &[folder.to_path_buf()],
                Some(&run_once),
            )
            .and_then(|mut c| c.status().ok());
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a second drive (set MAKTAB_SECOND_DRIVE_ROOT and run with --ignored)"]
    fn finishes_when_temp_is_on_another_drive() {
        let other_root = second_drive_root();
        let other = tempfile::tempdir_in(other_root).unwrap();
        let mut sandbox = Sandbox::new();
        sandbox.plan.worker = other.path().to_owned();
        let probe = sandbox.temp.path().join("probe");
        fs::write(&probe, b"x").unwrap();
        assert_eq!(
            fs::rename(&probe, other.path().join("probe"))
                .unwrap_err()
                .raw_os_error(),
            Some(17)
        );
        let running = sandbox.start_uninstaller();
        let done = sandbox.run().unwrap();
        assert!(sandbox.gone() && done.parked.unwrap().is_file());
        drop(running);
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_file_keeps_the_entry_and_its_uninstaller() {
        for locked in ["README.md", "Bareed.exe", "BareedUninstall.exe"] {
            let mut sandbox = Sandbox::new();
            let tick = locked != "BareedUninstall.exe";
            mail(&sandbox.plan.profile);
            sandbox.plan.delete_data = tick;
            let held = hold(&sandbox.plan.dir.join(locked));
            let error = sandbox.run().unwrap_err();
            assert!(
                error.contains(locked) && error.contains("another program is using it"),
                "{error}"
            );
            drop(held);
            assert!(sandbox.can_retry(), "{locked}");
            if tick {
                sandbox
                    .plan
                    .config
                    .paths
                    .managed_version(&sandbox.plan.dir)
                    .unwrap();
            }
            assert!(
                sandbox.plan.profile.join("mail.rocks/1.sst").is_file(),
                "{locked}"
            );
            let _running = sandbox.start_uninstaller();
            sandbox.run().unwrap();
            assert!(sandbox.gone(), "{locked}");
            assert_eq!(sandbox.plan.profile.exists(), !tick);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_linked_profile_goes_only_when_it_is_all_bareeds() {
        let mut sandbox = Sandbox::new();
        let moved = sandbox.temp.path().join("moved");
        mail(&moved);
        fs::create_dir_all(sandbox.plan.profile.parent().unwrap()).unwrap();
        junction(&sandbox.plan.profile, &moved);
        sandbox.run().unwrap();
        assert!(moved.join("mail.rocks/1.sst").is_file() && sandbox.plan.profile.is_symlink());
        sandbox.plan.delete_data = true;
        assert!(sandbox.run().unwrap().kept.is_empty());
        assert!(!moved.exists() && !sandbox.temp.path().join("Local/Bareed").exists());

        for stranger in [true, false] {
            let mut sandbox = Sandbox::new();
            let shared = sandbox.temp.path().join("shared");
            if stranger {
                mail(&shared);
                fs::write(shared.join("taxes.xlsx"), b"mine").unwrap();
            } else {
                fs::create_dir_all(shared.join("Print")).unwrap();
            }
            let before = fs::read_dir(&shared).unwrap().count();
            fs::create_dir_all(sandbox.plan.profile.parent().unwrap()).unwrap();
            junction(&sandbox.plan.profile, &shared);
            sandbox.plan.delete_data = true;
            let done = sandbox.run().unwrap();
            assert_eq!(done.kept, [shared.canonicalize().unwrap()]);
            assert!(!shown(&done.kept[0]).starts_with(r"\\?"));
            assert_eq!(fs::read_dir(&shared).unwrap().count(), before);
            assert!(sandbox.plan.profile.is_symlink() && sandbox.gone());
        }
    }

    #[cfg(windows)]
    #[test]
    fn links_inside_or_above_the_profile_are_never_followed() {
        let mut sandbox = Sandbox::new();
        let (outside, deep) = (
            sandbox.temp.path().join("outside"),
            sandbox.temp.path().join("deep"),
        );
        for folder in [&outside, &deep] {
            fs::create_dir(folder).unwrap();
            fs::write(folder.join("keep.txt"), b"mine").unwrap();
        }
        fs::write(outside.join("BareedSetup-x.exe"), b"mine").unwrap();
        let root = sandbox.temp.path().join("root");
        mail(&root.join("Desktop"));
        fs::write(root.join("keep.txt"), b"mine").unwrap();
        junction(sandbox.plan.profile.parent().unwrap(), &root);
        junction(&sandbox.plan.profile.join("updates"), &outside);
        junction(&sandbox.plan.profile.join("mail.rocks/link"), &deep);
        sandbox.run().unwrap();
        assert!(sandbox.plan.profile.join("updates").is_symlink());
        sandbox.plan.delete_data = true;
        assert_eq!(
            sandbox.run().unwrap().kept,
            [outside.canonicalize().unwrap()]
        );
        assert!(!root.join("Desktop").exists());
        assert!(
            root.join("keep.txt").is_file() && sandbox.plan.profile.parent().unwrap().is_symlink()
        );
        assert!(outside.join("keep.txt").is_file() && outside.join("BareedSetup-x.exe").is_file());
        assert!(deep.join("keep.txt").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_mail_file_keeps_the_entry_too() {
        let mut sandbox = Sandbox::new();
        mail(&sandbox.plan.profile);
        sandbox.plan.delete_data = true;
        let held = hold(&sandbox.plan.profile.join("mail.rocks/1.sst"));
        assert!(sandbox.run().is_err());
        assert!(sandbox.can_retry());
        drop(held);
        sandbox.run().unwrap();
        assert!(sandbox.gone() && !sandbox.temp.path().join("Local/Bareed").exists());
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_that_stays_puts_the_uninstaller_back() {
        for missing_worker in [false, true] {
            let mut sandbox = Sandbox::new();
            if missing_worker {
                sandbox.plan.worker = sandbox.temp.path().join("missing");
            }
            let inside = {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
                };
                fs::File::options()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(&sandbox.plan.dir)
                    .unwrap()
            };
            assert!(sandbox.run().is_err());
            assert!(sandbox.can_retry());
            let programs = sandbox.temp.path().join("Local/Programs");
            assert_eq!(
                fs::read_dir(programs).unwrap().count(),
                1,
                "a parking folder was left"
            );
            drop(inside);
            sandbox.run().unwrap();
            assert!(sandbox.gone());
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_running_bareed_keeps_its_files_until_it_closes() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("Programs/Bareed/current");
        fixture(&cfg, &dir);
        let running = cfg.paths.lock(&dir).unwrap();
        running.lock_shared().unwrap();
        let plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: env::temp_dir(),
            delete_data: false,
            say: english,
        };
        let error = run(
            &plan,
            &AtomicBool::new(false),
            Some(Duration::from_millis(400)),
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(error, "Timed out waiting for Bareed to close.");
        assert!(cfg.paths.executable(&dir).is_file());
        drop(running);
        run(
            &plan,
            &AtomicBool::new(false),
            Some(Duration::from_secs(5)),
            |_, _| {},
        )
        .unwrap();
        assert!(!dir.exists());
    }

    #[cfg(windows)]
    #[test]
    fn errors_without_a_windows_code_are_worded_too() {
        let mut plan = Sandbox::new().plan;
        let library = io::Error::other("failed to create temporary directory at C:\\x");
        assert_eq!(plan.reason(&library), library.to_string());
        let denied = io::Error::new(io::ErrorKind::PermissionDenied, "at C:\\x");
        assert_eq!(plan.reason(&denied), "access was denied");
        plan.say = |text, arg| {
            let arabic = [
                ("Windows could not finish this step.", "عربي"),
                ("access was denied", "مرفوض"),
            ];
            arabic
                .iter()
                .find(|(e, _)| *e == text)
                .map_or(text.replace("{0}", arg), |(_, a)| (*a).to_owned())
        };
        assert_eq!(plan.reason(&library), "عربي");
        assert_eq!(plan.reason(&denied), "مرفوض");
    }

    #[cfg(windows)]
    #[test]
    fn a_container_that_is_not_there_counts_as_deleted_and_registry_round_trips() {
        let missing = format!("hamzalabs.maktab.missing.{}", random_token());
        assert!(delete_container(&missing).is_ok());

        let key = test_key();
        let parent = test_parent(&key.0).unwrap();
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let dir = Path::new(r"C:\Users\someone\AppData\Local\Programs\Bareed\current");
        let scope = Scope {
            registry: Some(parent.clone()),
            ..Scope::isolated()
        };
        register(&cfg, dir, &scope).unwrap();
        assert_eq!(
            registry::read(&parent, &cfg.registry_key, "DisplayName"),
            Some(Value::Text("Bareed".into()))
        );
        registry::delete(&parent, &cfg.registry_key).unwrap();
        assert_eq!(
            registry::read(&parent, &cfg.registry_key, "DisplayName"),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn x3_refuses_when_current_itself_is_a_junction_without_parking_or_deleting() {
        let sandbox = Sandbox::new();
        let victim = sandbox.temp.path().join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("BareedUninstall.exe"), b"decoy-uninstaller").unwrap();
        fs::write(victim.join("keep.txt"), b"precious").unwrap();
        fs::remove_dir_all(&sandbox.plan.dir).unwrap();
        junction(&sandbox.plan.dir, &victim);

        let err = sandbox.run().unwrap_err();
        assert!(
            err.to_lowercase().contains("link") || err.to_lowercase().contains("refus"),
            "X3: expected refusal when current is a junction, got: {err}"
        );
        assert!(
            victim.join("BareedUninstall.exe").is_file(),
            "X3: finish must never park through a junctioned current"
        );
        assert!(
            victim.join("keep.txt").is_file(),
            "X3: must never delete inside a junctioned current"
        );
    }

    #[test]
    fn x3_keeps_unknown_files_in_current_and_stage_and_reports_them() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fs::create_dir_all(&current).unwrap();
        let exe = cfg.paths.executable(&current);
        if let Some(parent) = exe.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&exe, b"exe").unwrap();
        let marker = cfg.paths.marker(&current);
        if let Some(parent) = marker.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&marker, "0.6.57").unwrap();
        fs::write(current.join("README.md"), b"readme").unwrap();
        crate::update::owned_tree::write_manifest(
            &current,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        fs::write(current.join("archive.db"), b"user-db").unwrap();

        // Unknown non-6-char stage folder name must not be touched at all.
        let personal_stage = base.join(".bareed-stage-personal-data");
        fs::create_dir_all(&personal_stage).unwrap();
        fs::write(personal_stage.join("notes.txt"), b"keep").unwrap();

        // Valid 6-char stage folder containing an unknown file must keep the unknown file.
        let real_stage = base.join(".bareed-stage-Ab12Cd");
        fs::create_dir_all(&real_stage).unwrap();
        fs::write(real_stage.join("user-extra.db"), b"keep-stage").unwrap();

        let plan = Plan {
            config: cfg,
            dir: current.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(!exe.exists());
        assert!(!current.join("README.md").exists());
        assert_eq!(
            fs::read(current.join("archive.db")).unwrap(),
            b"user-db",
            "X3: unknown file archive.db in current must be preserved"
        );
        assert_eq!(
            fs::read(personal_stage.join("notes.txt")).unwrap(),
            b"keep",
            "X3: .bareed-stage-personal-data must not be selected by program_files"
        );
        assert_eq!(
            fs::read(real_stage.join("user-extra.db")).unwrap(),
            b"keep-stage",
            "X3: unknown file inside .bareed-stage-Ab12Cd must be preserved"
        );
        assert!(
            done.kept.iter().any(|p| p.ends_with("archive.db")),
            "X3: kept unknown files must be reported in done.kept: {:?}",
            done.kept
        );
        assert!(
            done.problems.iter().any(|p| p.contains("archive.db")),
            "X3: kept unknown files must be reported in done.problems: {:?}",
            done.problems
        );
    }

    #[test]
    fn x3_recognizes_unix_and_bundle_executables_while_keeping_unknown_bundle_files() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let temp = tempfile::tempdir().unwrap();
        let app_dir = temp.path().join("current");
        let contents = app_dir.join("Contents");
        let macos = contents.join("MacOS");
        let resources = contents.join("Resources");
        fs::create_dir_all(&macos).unwrap();
        fs::create_dir_all(&resources).unwrap();
        let exe = macos.join("Bareed");
        let marker = resources.join(".bareed-version");
        fs::write(&exe, b"mach-o").unwrap();
        fs::write(&marker, "0.6.57").unwrap();

        // Pass the macOS bundle layout explicitly using relative paths so Windows CI exercises the exact same path.
        let mut policy = uninstall_tree_policy(&cfg, false, false);
        policy.legacy_known_paths = vec![
            PathBuf::from("Contents/MacOS/Bareed"),
            PathBuf::from("Contents/Resources/.bareed-version"),
        ];
        policy.keep_marker_if_nonempty = Some(PathBuf::from("Contents/Resources/.bareed-version"));
        let out = remove_owned_tree(&app_dir, &policy).unwrap();
        assert!(out.kept.is_empty());
        assert!(!app_dir.exists());

        fs::create_dir_all(&macos).unwrap();
        fs::create_dir_all(&resources).unwrap();
        fs::write(&exe, b"mach-o").unwrap();
        fs::write(&marker, "0.6.57").unwrap();
        let extra = contents.join("user-note.txt");
        let extra_res = resources.join("user-extra.txt");
        fs::write(&extra, b"keep").unwrap();
        fs::write(&extra_res, b"keep-res").unwrap();
        let out = remove_owned_tree(&app_dir, &policy).unwrap();
        assert!(!exe.exists());
        assert!(
            marker.exists(),
            "N1 pre-manifest: version marker stays as ownership record while unknown user files stay"
        );
        assert!(!macos.exists(), "empty MacOS folder should be pruned");
        assert!(
            resources.exists(),
            "Resources folder with unknown user file must stay"
        );
        let mut expected = vec![extra.clone(), extra_res.clone()];
        expected.sort();
        assert_eq!(out.kept, expected);
        assert_eq!(fs::read(&extra).unwrap(), b"keep");
        assert_eq!(fs::read(&extra_res).unwrap(), b"keep-res");
    }

    #[test]
    fn w3_flat_uninstaller_never_touches_unrelated_current_and_providers_keeps_unknown_files() {
        // Part A: Flat app under `Programs\Nosos` must NEVER select or delete `Programs\current`.
        let temp = tempfile::tempdir().unwrap();
        let programs = temp.path().join("Programs");
        let nosos_dir = programs.join("Nosos");
        let unrelated_current = programs.join("current");
        fs::create_dir_all(&nosos_dir).unwrap();
        fs::create_dir_all(&unrelated_current).unwrap();
        fs::write(nosos_dir.join("Nosos.exe"), b"nosos").unwrap();
        fs::write(unrelated_current.join("important.txt"), b"do-not-delete").unwrap();
        let flat_cfg = AppUninstallConfig {
            paths: AppPaths::new("Nosos", InstallLayout::Flat),
            version: "0.1.7".into(),
            publisher: "Hamza Labs".into(),
            url: "https://maktab.hamzalabs.dev".into(),
            registry_key: "HamzaLabs.Nosos".into(),
            uninstaller_name: "uninstall.exe".into(),
            worker_prefix: "NososUninstall-".into(),
            app_container: None,
            allowed_profile_names: Vec::new(),
            allowed_profile_tmp_prefix: None,
            extra_program_entries: Vec::new(),
            known_app_files: vec!["Nosos.exe".into(), "uninstall.exe".into()],
            legacy_doc_hashes: Vec::new(),
        };
        let selected = program_files(&flat_cfg, &programs);
        assert!(
            !selected.iter().any(|p| p == &unrelated_current),
            "W3: flat program_files must never select unrelated Programs/current: {selected:?}"
        );
        let flat_plan = Plan {
            config: flat_cfg,
            dir: nosos_dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("nosos-profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        run(&flat_plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(
            fs::read(unrelated_current.join("important.txt")).unwrap(),
            b"do-not-delete",
            "W3: flat uninstaller must leave unrelated Programs/current untouched"
        );

        // Part B: Versioned `providers` and `.bareed-unfinished-uninstall` must go
        // through G1 ownership checks and keep unknown files untouched.
        let btemp = tempfile::tempdir().unwrap();
        let bbase = btemp.path().join("Programs/Bareed");
        let current = bbase.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture(&cfg, &current);
        let providers = bbase.join("providers");
        fs::create_dir_all(&providers).unwrap();
        fs::write(providers.join("user-provider.txt"), b"keep-prov").unwrap();
        let aside = bbase.join(".bareed-unfinished-uninstall");
        fs::create_dir_all(&aside).unwrap();
        fs::write(aside.join("BareedUninstall.exe"), b"old-uninst").unwrap();
        fs::write(aside.join("unknown.txt"), b"keep-aside").unwrap();
        let bplan = Plan {
            config: cfg,
            dir: current,
            scope: Scope::isolated(),
            start_menu: None,
            profile: btemp.path().join("profile"),
            packages: None,
            worker: btemp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let done = run(&bplan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(
            fs::read(providers.join("user-provider.txt")).unwrap(),
            b"keep-prov",
            "W3: unknown file in providers must be kept"
        );
        assert_eq!(
            fs::read(aside.join("unknown.txt")).unwrap(),
            b"keep-aside",
            "W3: unknown file in .bareed-unfinished-uninstall must be kept"
        );
        assert!(
            !aside.join("BareedUninstall.exe").exists(),
            "known uninstaller inside unfinished-uninstall should be cleaned"
        );
        assert!(!done.kept.is_empty());
        assert!(!done.problems.is_empty());
    }

    #[test]
    fn w4_uninstall_keeps_and_reports_user_modified_manifest_file() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture(&cfg, &current);
        crate::update::owned_tree::write_manifest(
            &current,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        // User modifies a manifest-listed file after installation.
        fs::write(current.join("README.md"), b"user-edited-readme").unwrap();

        let plan = Plan {
            config: cfg,
            dir: current.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(
            fs::read(current.join("README.md")).unwrap(),
            b"user-edited-readme",
            "W4: user-modified manifest file must never be deleted"
        );
        assert!(done.kept.contains(&current.join("README.md")));
        assert!(done.problems.iter().any(|p| p.contains("README.md")));
    }

    #[test]
    fn w5_cancel_at_commit_boundary_after_close_leaves_app_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture(&cfg, &current);
        let plan = Plan {
            config: cfg.clone(),
            dir: current.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let gate = CancelGate::new();
        let err = run_with_gate_inner(
            &plan,
            &gate,
            None,
            None,
            || {
                assert!(gate.request_cancel());
            },
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err, UninstallError::Cancelled);
        assert!(
            cfg.paths.executable(&current).is_file(),
            "W5: cancel before begin_commit must leave executable untouched"
        );
        assert!(
            cfg.paths.marker(&current).is_file() && current.join("BareedUninstall.exe").is_file(),
            "W5: cancel before begin_commit must leave all files untouched"
        );
    }

    #[test]
    fn w6_uninstall_never_deletes_the_install_lock_file_and_unlocks_it() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture(&cfg, &current);
        let lock_path = cfg.paths.lock_path(&current);
        let plan = Plan {
            config: cfg.clone(),
            dir: current.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done.problems.is_empty());
        assert!(!current.exists());
        assert!(
            lock_path.is_file(),
            "W6/G3: uninstall must never delete the permanent install lock file"
        );
        // And the lock must be cleanly unlocked so another process can lock it immediately.
        let reacquire = cfg.paths.lock(&current).unwrap();
        reacquire.try_lock().unwrap();
        let _ = reacquire.unlock();
    }

    #[test]
    fn q1_uninstaller_cleans_stage_via_payload_root_and_preserves_edited_readme_and_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture(&cfg, &current);

        // Leftover stage folder with real payload root `app/` containing
        // `.maktab-manifest`, an unchanged binary, AND a user-edited README.md.
        let stage = base.join(".bareed-stage-Q1Test");
        let stage_app = stage.join("app");
        let stage_exe = cfg.paths.executable(&stage_app);
        fs::create_dir_all(stage_exe.parent().unwrap()).unwrap();
        fs::write(&stage_exe, b"stage-exe").unwrap();
        fs::write(stage_app.join("README.md"), b"original-stage-readme").unwrap();
        crate::update::owned_tree::write_manifest(
            &stage_app,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        fs::write(stage_app.join("README.md"), b"user-edited-stage-readme").unwrap();
        fs::write(stage.join("ready"), b"").unwrap();

        let plan = Plan {
            config: cfg,
            dir: current,
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            !stage_exe.exists(),
            "Q1: unchanged stage executable should be removed"
        );
        assert_eq!(
            fs::read(stage_app.join("README.md")).unwrap(),
            b"user-edited-stage-readme",
            "Q1: uninstaller stage cleanup must preserve edited README.md under app/"
        );
        assert!(
            stage_app
                .join(crate::update::owned_tree::INSTALL_MANIFEST)
                .is_file(),
            "Q1/N1: uninstaller stage cleanup must preserve nested app/.maktab-manifest"
        );
        assert!(
            done.kept.iter().any(|p| p.ends_with("README.md")),
            "Q1: kept stage file must be reported in done.kept: {:?}",
            done.kept
        );
    }

    #[test]
    fn q2_uninstaller_pre_manifest_bareed_removes_unchanged_docs_and_keeps_edited_readme() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture(&cfg, &current);
        // No `.maktab-manifest` (exact layout of released Bareed 0.6.10..0.6.58).
        assert!(
            !current
                .join(crate::update::owned_tree::INSTALL_MANIFEST)
                .exists()
        );

        // User edited README.md -> MUST BE KEPT AND REPORTED!
        fs::write(current.join("README.md"), b"my-custom-notes-in-readme").unwrap();

        // Add a real unchanged doc hash entry to verify unchanged released docs ARE removed.
        let sample_doc = b"unchanged-released-license-bytes";
        let sample_hex = {
            use sha2::Digest;
            let h = sha2::Sha256::digest(sample_doc);
            let mut s = String::with_capacity(64);
            for b in h {
                use std::fmt::Write;
                let _ = write!(&mut s, "{b:02x}");
            }
            s
        };
        fs::write(current.join("LICENSE.txt"), sample_doc).unwrap();
        let mut cfg_with_sample = cfg;
        cfg_with_sample
            .legacy_doc_hashes
            .push(("LICENSE.txt".into(), sample_hex));

        let plan = Plan {
            config: cfg_with_sample,
            dir: current.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            !current.join("LICENSE.txt").exists(),
            "Q2: unchanged released doc matching embedded SHA-256 should be removed"
        );
        assert_eq!(
            fs::read(current.join("README.md")).unwrap(),
            b"my-custom-notes-in-readme",
            "Q2: edited README.md in pre-manifest Bareed must NEVER be deleted by name alone"
        );
        assert!(done.kept.iter().any(|p| p.ends_with("README.md")));
        assert!(done.problems.iter().any(|p| p.contains("README.md")));
    }

    #[test]
    fn q_exit_code_7_and_program_files_checked_listing_errors() {
        let err = UninstallError::MustCloseManually("close Bareed manually".into());
        assert_eq!(
            err.exit_code(),
            crate::update::closing::EXIT_CLOSE_MANUALLY,
            "typed MustCloseManually must preserve EXIT_CLOSE_MANUALLY (7)"
        );
        assert_eq!(UninstallError::Cancelled.exit_code(), 1);
        assert_eq!(UninstallError::Other("boom".into()).exit_code(), 1);

        // `program_files_checked` must surface listing errors (e.g. parent is a file).
        let temp = tempfile::tempdir().unwrap();
        let not_a_dir = temp.path().join("not-a-dir");
        fs::write(&not_a_dir, b"file").unwrap();
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let (entries, errors) = program_files_checked(&cfg, &not_a_dir);
        assert!(entries.is_empty());
        assert!(
            !errors.is_empty(),
            "listing errors from program_files_checked must be reported"
        );
    }
}
