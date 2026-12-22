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
        "37de9a099f0467a1824a494444d4db0ba05aaceb67abed056227caff4753a499",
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
        "eebe200615267d74aae58e6f4f82687417383127ff5fd218b2b655a460eb73d3",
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
#[cfg(any(windows, test))]
pub fn register(cfg: &AppUninstallConfig, dir: &Path, scope: &Scope) -> io::Result<()> {
    if let Some(parent) = &scope.registry {
        registry::write(parent, &cfg.registry_key, &cfg.entry(dir, size_kib(dir)))?;
    }
    Ok(())
}

/// Returns `true` iff `HKCU\<parent>\<key>` exists AND resolves to THIS
/// installation (`InstallLocation` or `UninstallString` matches `(layout, dir)`).
///
/// Publisher alone NEVER proves ownership: an entry with matching `Publisher`
/// whose `InstallLocation` points elsewhere (or with no location/uninstall
/// match) is refused. When `Publisher` is present, it is additionally checked
/// against `expected_publisher`.
#[cfg(any(windows, test))]
pub fn registry_entry_owned(
    parent: &str,
    key: &str,
    expected_publisher: &str,
    layout: InstallLayout,
    dir: &Path,
) -> bool {
    let publisher = registry::read(parent, key, "Publisher");
    let location = registry::read(parent, key, "InstallLocation");
    let uninstall_str = registry::read(parent, key, "UninstallString");
    if publisher.is_none() && location.is_none() && uninstall_str.is_none() {
        return false;
    }
    if let Some(Value::Text(pub_text)) = &publisher {
        let trimmed = pub_text.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case(expected_publisher) {
            return false;
        }
    }

    let install_loc = match layout {
        InstallLayout::Versioned => dir.parent().unwrap_or(dir),
        InstallLayout::Flat => dir,
    };
    let normalize = |raw: &str| {
        let s = raw
            .trim()
            .strip_prefix(r"\\?\")
            .unwrap_or(raw.trim())
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_owned();
        if cfg!(windows) { s.to_lowercase() } else { s }
    };
    let path_candidates = |p: &Path| -> Vec<String> {
        let mut out = vec![normalize(&windows_path(p))];
        if let Ok(canon) = fs::canonicalize(p) {
            let c = normalize(&shown(&canon));
            if !c.is_empty() && !out.contains(&c) {
                out.push(c);
            }
        }
        out
    };

    let loc_candidates = path_candidates(install_loc);
    let dir_candidates = path_candidates(dir);

    let mut loc_matches = false;
    if let Some(Value::Text(loc)) = &location {
        let norm_loc = normalize(loc);
        if !norm_loc.is_empty() {
            if loc_candidates
                .iter()
                .any(|c| !c.is_empty() && c == &norm_loc)
            {
                loc_matches = true;
            } else {
                // Explicit InstallLocation points to a different installation.
                return false;
            }
        }
    }

    let mut uninstall_matches = false;
    if let Some(Value::Text(cmd)) = &uninstall_str {
        let trimmed = cmd.trim();
        let exe_str = if let Some(rest) = trimmed.strip_prefix('"') {
            rest.split_once('"').map(|(exe, _)| exe).unwrap_or("")
        } else {
            trimmed.split_whitespace().next().unwrap_or("")
        };
        let norm_exe = normalize(exe_str);
        if !norm_exe.is_empty() {
            // Require the uninstaller executable itself to sit directly inside `dir`
            // (or for flat recovery, be the exact `<base>\.<App>-uninstall-recovery.exe`).
            let exe_parent = norm_exe
                .rsplit_once('\\')
                .map(|(parent, _)| parent)
                .unwrap_or("");
            if dir_candidates
                .iter()
                .any(|d| !d.is_empty() && d == exe_parent)
            {
                uninstall_matches = true;
            } else if layout == InstallLayout::Flat
                && let Some(base) = dir.parent()
                && let Some(app_name) = dir.file_name().and_then(|n| n.to_str())
            {
                let recovery = base.join(format!(".{app_name}-uninstall-recovery.exe"));
                let rec_candidates = path_candidates(&recovery);
                if rec_candidates
                    .iter()
                    .any(|r| !r.is_empty() && r == &norm_exe)
                {
                    uninstall_matches = true;
                }
            }
        }
    }

    loc_matches || uninstall_matches
}

/// Expected filesystem kind of a managed sibling entry in `base`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProgramEntryKind {
    StateFile,
    ManagedDir,
    StageDir,
    ExtraDir,
}

fn entry_name_eq(a: &str, b: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn strip_entry_prefix<'a>(name: &'a str, prefix: &str, case_insensitive: bool) -> Option<&'a str> {
    if !case_insensitive {
        return name.strip_prefix(prefix);
    }
    if name.len() >= prefix.len()
        && name.is_char_boundary(prefix.len())
        && name[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&name[prefix.len()..])
    } else {
        None
    }
}

fn classify_program_entry_for(
    cfg: &AppUninstallConfig,
    base: &Path,
    name: &str,
    case_insensitive: bool,
) -> Option<ProgramEntryKind> {
    let stem = &cfg.paths.stem;
    let state_files = [
        format!(".{stem}-quit"),
        format!(".{stem}-update-failed"),
        format!(".{stem}-recover"),
    ];
    if state_files
        .iter()
        .any(|f| entry_name_eq(f, name, case_insensitive))
    {
        return Some(ProgramEntryKind::StateFile);
    }
    match cfg.paths.layout {
        InstallLayout::Versioned => {
            let versioned_dirs = [
                "current".to_owned(),
                format!(".{stem}-previous"),
                format!(".{stem}-unfinished-uninstall"),
            ];
            let stage_prefix = format!(".{stem}-stage-");
            if strip_entry_prefix(name, &stage_prefix, case_insensitive).is_some_and(|suffix| {
                suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            }) {
                Some(ProgramEntryKind::StageDir)
            } else if versioned_dirs
                .iter()
                .any(|f| entry_name_eq(f, name, case_insensitive))
            {
                Some(ProgramEntryKind::ManagedDir)
            } else if cfg
                .extra_program_entries
                .iter()
                .any(|e| entry_name_eq(e, name, case_insensitive))
            {
                Some(ProgramEntryKind::ExtraDir)
            } else {
                None
            }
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
                strip_entry_prefix(name, prefix, case_insensitive).is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
                })
            };
            if is_flat_scratch(&stage_prefix) {
                Some(ProgramEntryKind::StageDir)
            } else if entry_name_eq(name, &cfg.paths.app_name, case_insensitive)
                || entry_name_eq(name, &removing_name, case_insensitive)
                || is_flat_scratch(&old_prefix)
                || is_flat_scratch(&new_prefix)
            {
                Some(ProgramEntryKind::ManagedDir)
            } else {
                None
            }
        }
    }
}

fn classify_program_entry(
    cfg: &AppUninstallConfig,
    base: &Path,
    name: &str,
) -> Option<ProgramEntryKind> {
    classify_program_entry_for(cfg, base, name, cfg!(windows))
}

/// Program entries in the install parent `base` that setup created (excluding
/// permanent lock files `.{stem}-install.lock` / `.<App>-setup.lock`), matched
/// by BOTH exact name AND expected kind (plain file for state files; real plain
/// directory for managed/stage/extra directories — never selecting a plain file
/// named `providers` or a symlink/junction), also returning any listing errors.
pub fn program_files_checked(
    cfg: &AppUninstallConfig,
    base: &Path,
) -> (Vec<PathBuf>, Vec<(PathBuf, io::Error)>) {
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
        let Some(kind) = classify_program_entry(cfg, base, &name) else {
            continue;
        };
        let path = entry.path();
        let kind_matches = match kind {
            ProgramEntryKind::StateFile => plain(&path, false),
            ProgramEntryKind::ManagedDir
            | ProgramEntryKind::StageDir
            | ProgramEntryKind::ExtraDir => plain(&path, true),
        };
        if kind_matches {
            found.push(path);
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

/// Staged updater files inside `updates` for `app_name` matching ONLY exact
/// updater-written filenames ([`super::install_paths::is_staged_update_artifact`]) that
/// are plain regular files (preserving `release-watermark`, user files like
/// `BareedSetup-notes.txt`, directories, and symlinks).
pub fn staged_updates(app_name: &str, updates: &Path) -> Vec<PathBuf> {
    if !plain(updates, true) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(updates) else {
        return Vec::new();
    };
    let mut found: Vec<_> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let path = entry.path();
            super::install_paths::is_staged_update_artifact(app_name, &name.to_string_lossy())
                && plain(&path, false)
        })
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
        let valid_subpath = !profile_subpath.is_empty()
            && !profile_subpath.starts_with(['\\', '/'])
            && !profile_subpath.ends_with(['\\', '/'])
            && !profile_subpath.contains(':')
            && profile_subpath
                .split(['\\', '/'])
                .all(|seg| !seg.is_empty() && seg != "." && seg != "..");
        if !valid_subpath {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid app profile subpath",
            ));
        }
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

    /// Shortcuts (Start menu and Desktop) verified to point to this installation's
    /// executable via [`shortcut_opens`] (never touching another app's `.lnk` or
    /// any symlinked `.lnk`).
    pub fn shortcuts(&self) -> Vec<PathBuf> {
        let link_name = format!("{}.lnk", self.config.paths.app_name);
        let exe = self.config.paths.executable(&self.dir);
        let mut links = Vec::new();
        for folder in self.start_menu.iter().chain(self.scope.desktop.iter()) {
            let link = folder.join(&link_name);
            if shortcut_opens(&link, &exe) {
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

const LNK_CLSID: [u8; 16] = [
    0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

fn read_lnk_c_ansi(buf: &[u8], offset: usize) -> Option<String> {
    if offset == 0 || offset >= buf.len() {
        return None;
    }
    let slice = &buf[offset..];
    let end = slice.iter().position(|&b| b == 0)?;
    Some(slice[..end].iter().map(|&b| b as char).collect())
}

fn read_lnk_c_utf16(buf: &[u8], offset: usize) -> Option<String> {
    if offset == 0 || offset >= buf.len() {
        return None;
    }
    let mut units = Vec::new();
    let mut pos = offset;
    while pos + 1 < buf.len() {
        let u = u16::from_le_bytes([buf[pos], buf[pos + 1]]);
        if u == 0 {
            return String::from_utf16(&units).ok();
        }
        units.push(u);
        pos += 2;
    }
    None
}

fn read_lnk_string_data(bytes: &[u8], pos: &mut usize, is_unicode: bool) -> Option<String> {
    if pos.checked_add(2)? > bytes.len() {
        return None;
    }
    let count = u16::from_le_bytes([bytes[*pos], bytes[*pos + 1]]) as usize;
    *pos += 2;
    if is_unicode {
        let byte_len = count.checked_mul(2)?;
        let end = pos.checked_add(byte_len)?;
        if end > bytes.len() {
            return None;
        }
        let units: Vec<u16> = bytes[*pos..end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        *pos = end;
        String::from_utf16(&units).ok()
    } else {
        let end = pos.checked_add(count)?;
        if end > bytes.len() {
            return None;
        }
        let s: String = bytes[*pos..end].iter().map(|&b| b as char).collect();
        *pos = end;
        Some(s)
    }
}

fn normalize_lnk_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    let unified = stripped.replace('/', "\\");
    let mut prefix = String::new();
    let mut rest = unified.as_str();
    let bytes = rest.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        prefix.push_str(&rest[..2]);
        rest = &rest[2..];
        if let Some(after) = rest.strip_prefix('\\') {
            prefix.push('\\');
            rest = after;
        }
    } else if let Some(after) = rest.strip_prefix('\\') {
        prefix.push('\\');
        rest = after;
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in rest.split('\\') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return String::new();
                }
            }
            other => parts.push(other),
        }
    }
    let joined = format!("{prefix}{}", parts.join("\\"));
    joined.to_lowercase()
}

fn resolve_lnk_relative(link_dir: &Path, rel: &str) -> Option<String> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let is_abs = trimmed.starts_with(['\\', '/'])
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':');
    let combined = if is_abs {
        trimmed.to_owned()
    } else {
        format!(
            "{}\\{}",
            windows_path(link_dir).trim_end_matches(['\\', '/']),
            trimmed
        )
    };
    let norm = normalize_lnk_path(&combined);
    (!norm.is_empty()).then_some(norm)
}

#[cfg(windows)]
fn resolve_lnk_target_com(link: &Path) -> Option<String> {
    use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr, ptr::NonNull};
    use windows_sys::{
        Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        core::{GUID, HRESULT},
    };
    const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
    const IID_SHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
    const IID_PERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);
    const RPC_E_CHANGED_MODE: HRESULT = 0x8001_0106u32 as i32;
    const SLGP_RAWPATH: u32 = 4;

    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
    type QueryFn = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
    type LoadFn = unsafe extern "system" fn(*mut c_void, *const u16, u32) -> HRESULT;
    type GetPathFn =
        unsafe extern "system" fn(*mut c_void, *mut u16, i32, *mut c_void, u32) -> HRESULT;

    unsafe fn vtable_fn<T: Copy>(obj: NonNull<c_void>, index: usize) -> T {
        unsafe {
            let table = *(obj.as_ptr() as *const *const usize);
            std::mem::transmute_copy(&*table.add(index))
        }
    }

    let wide_link: Vec<u16> = link.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        let init_hr = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let should_uninit = init_hr >= 0;
        if init_hr < 0 && init_hr != RPC_E_CHANGED_MODE {
            return None;
        }
        let result = (|| -> Option<String> {
            let mut shell: *mut c_void = ptr::null_mut();
            if CoCreateInstance(
                &CLSID_SHELL_LINK,
                ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_SHELL_LINK_W,
                &mut shell,
            ) < 0
            {
                return None;
            }
            let shell = NonNull::new(shell)?;
            let mut persist: *mut c_void = ptr::null_mut();
            let qhr =
                vtable_fn::<QueryFn>(shell, 0)(shell.as_ptr(), &IID_PERSIST_FILE, &mut persist);
            let out = if qhr >= 0
                && let Some(persist) = NonNull::new(persist)
            {
                // IPersistFile::Load = vtable index 5 (STGM_READ = 0).
                let lhr = vtable_fn::<LoadFn>(persist, 5)(persist.as_ptr(), wide_link.as_ptr(), 0);
                let path = if lhr >= 0 {
                    let mut buf = vec![0u16; 4096];
                    // IShellLinkW::GetPath = vtable index 3.
                    let ghr = vtable_fn::<GetPathFn>(shell, 3)(
                        shell.as_ptr(),
                        buf.as_mut_ptr(),
                        buf.len() as i32,
                        ptr::null_mut(),
                        SLGP_RAWPATH,
                    );
                    if ghr >= 0 {
                        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                        (len > 0).then(|| String::from_utf16_lossy(&buf[..len]))
                    } else {
                        None
                    }
                } else {
                    None
                };
                vtable_fn::<ReleaseFn>(persist, 2)(persist.as_ptr());
                path
            } else {
                None
            };
            vtable_fn::<ReleaseFn>(shell, 2)(shell.as_ptr());
            out
        })();
        if should_uninit {
            CoUninitialize();
        }
        result
    }
}

/// Returns `true` iff `link` is a plain regular Windows `.lnk` file whose real
/// target (parsed from MS-SHLLINK `LinkInfo` and/or `RELATIVE_PATH` resolved
/// against `link.parent()`, never from `ICON_LOCATION`, `WORKING_DIR`, or raw
/// substring scanning) equals `target`. Unreadable or corrupt shortcuts return
/// `false` (keep).
pub fn shortcut_opens(link: &Path, target: &Path) -> bool {
    use io::Read;
    if !plain(link, false) {
        return false;
    }
    let Some(link_dir) = link.parent() else {
        return false;
    };
    let Ok(file) = fs::File::open(link) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.take(64 * 1024 + 1).read_to_end(&mut bytes).is_err() || bytes.len() > 64 * 1024 {
        return false;
    }
    if bytes.len() < 76 || bytes[..4] != [0x4c, 0x00, 0x00, 0x00] || bytes[4..20] != LNK_CLSID {
        return false;
    }

    const HAS_LINK_TARGET_ID_LIST: u32 = 0x0001;
    const HAS_LINK_INFO: u32 = 0x0002;
    const HAS_NAME: u32 = 0x0004;
    const HAS_RELATIVE_PATH: u32 = 0x0008;
    const IS_UNICODE: u32 = 0x0080;

    let flags = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    let mut pos = 76usize;

    if (flags & HAS_LINK_TARGET_ID_LIST) != 0 {
        if pos + 2 > bytes.len() {
            return false;
        }
        let id_size = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        pos = match pos.checked_add(2).and_then(|p| p.checked_add(id_size)) {
            Some(p) if p <= bytes.len() => p,
            _ => return false,
        };
    }

    let mut link_info_target: Option<String> = None;
    if (flags & HAS_LINK_INFO) != 0 {
        if pos + 28 > bytes.len() {
            return false;
        }
        let info_size =
            u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        let hdr_size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let info_flags = u32::from_le_bytes([
            bytes[pos + 8],
            bytes[pos + 9],
            bytes[pos + 10],
            bytes[pos + 11],
        ]);
        if info_size < 28 || hdr_size < 28 || hdr_size > info_size || pos + info_size > bytes.len()
        {
            return false;
        }
        let info = &bytes[pos..pos + info_size];
        if (info_flags & 1) != 0 {
            let base_ansi_off =
                u32::from_le_bytes([info[16], info[17], info[18], info[19]]) as usize;
            let suffix_ansi_off =
                u32::from_le_bytes([info[24], info[25], info[26], info[27]]) as usize;
            let unicode_pair = if hdr_size >= 36 {
                let base_uni_off =
                    u32::from_le_bytes([info[28], info[29], info[30], info[31]]) as usize;
                let suffix_uni_off =
                    u32::from_le_bytes([info[32], info[33], info[34], info[35]]) as usize;
                read_lnk_c_utf16(info, base_uni_off).map(|b| {
                    (
                        b,
                        read_lnk_c_utf16(info, suffix_uni_off).unwrap_or_default(),
                    )
                })
            } else {
                None
            };
            let (pair, is_unicode_li) = match unicode_pair {
                Some(p) => (Some(p), true),
                None => (
                    read_lnk_c_ansi(info, base_ansi_off).map(|b| {
                        (
                            b,
                            read_lnk_c_ansi(info, suffix_ansi_off).unwrap_or_default(),
                        )
                    }),
                    false,
                ),
            };
            if let Some((base_str, suffix_str)) = pair {
                let full = if suffix_str.is_empty() {
                    base_str
                } else {
                    format!(
                        "{}\\{}",
                        base_str.trim_end_matches(['\\', '/']),
                        suffix_str.trim_start_matches(['\\', '/'])
                    )
                };
                // Windows writes `?` in ANSI-only LinkInfo (`hdr_size < 36`) for
                // non-ASCII (e.g. Arabic) paths; treat lossy ANSI as absent so
                // Unicode `RELATIVE_PATH` / COM `GetPath` resolves the real target.
                if is_unicode_li || !full.contains('?') {
                    let norm = normalize_lnk_path(&full);
                    if !norm.is_empty() {
                        link_info_target = Some(norm);
                    }
                }
            }
        }
        pos += info_size;
    }

    let is_unicode = (flags & IS_UNICODE) != 0;
    if (flags & HAS_NAME) != 0 && read_lnk_string_data(&bytes, &mut pos, is_unicode).is_none() {
        return false;
    }
    let relative_target = if (flags & HAS_RELATIVE_PATH) != 0 {
        let Some(rel) = read_lnk_string_data(&bytes, &mut pos, is_unicode) else {
            return false;
        };
        let Some(resolved) = resolve_lnk_relative(link_dir, &rel) else {
            return false;
        };
        Some(resolved)
    } else {
        None
    };

    let mut target_candidates = vec![normalize_lnk_path(&windows_path(target))];
    if let Ok(canon) = fs::canonicalize(target) {
        let c = normalize_lnk_path(&shown(&canon));
        if !c.is_empty() && !target_candidates.contains(&c) {
            target_candidates.push(c);
        }
    }
    let matches_target = |candidate: &str| {
        !candidate.is_empty()
            && (target_candidates.iter().any(|t| t == candidate)
                || fs::canonicalize(Path::new(candidate))
                    .ok()
                    .map(|c| normalize_lnk_path(&shown(&c)))
                    .is_some_and(|c| !c.is_empty() && target_candidates.contains(&c)))
    };

    match (link_info_target.as_deref(), relative_target.as_deref()) {
        (Some(li), Some(rel)) => matches_target(li) && matches_target(rel),
        (Some(li), None) => matches_target(li),
        (None, Some(rel)) => matches_target(rel),
        (None, None) => {
            #[cfg(windows)]
            {
                resolve_lnk_target_com(link)
                    .map(|p| normalize_lnk_path(&p))
                    .is_some_and(|p| matches_target(&p))
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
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

fn is_current_running_image(path: &Path) -> bool {
    if !plain(path, false) {
        return false;
    }
    let Ok(cur) = env::current_exe() else {
        return false;
    };
    if let (Ok(a), Ok(b)) = (cur.canonicalize(), path.canonicalize())
        && a == b
    {
        return true;
    }
    // Relocated Windows uninstallers run from a `%TEMP%\<worker_prefix>*` copy
    // of `<dir>\<uninstaller_name>`: verify same filename + identical SHA-256.
    let same_name = match (cur.file_name(), path.file_name()) {
        (Some(a), Some(b)) => {
            entry_name_eq(&a.to_string_lossy(), &b.to_string_lossy(), cfg!(windows))
        }
        _ => false,
    };
    if !same_name {
        return false;
    }
    match (
        super::owned_tree::sha256_regular_file(&cur),
        super::owned_tree::sha256_regular_file(path),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn finish(
    plan: &Plan,
    kept_in_dir: bool,
    remove_uninstaller: bool,
) -> Result<Option<PathBuf>, String> {
    validate_install_root(plan)?;
    let dir = &plan.dir;
    let running = dir.join(&plan.config.uninstaller_name);
    let failed = |path: &Path, e: &io::Error| plan.unfinished(&[plan.item(path, e)]);
    let parked = if remove_uninstaller && plain(&running, false) {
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
    #[cfg(any(windows, test))]
    if let Some(parent) = &plan.scope.registry
        && registry_entry_owned(
            parent,
            &plan.config.registry_key,
            &plan.config.publisher,
            plan.config.paths.layout,
            dir,
        )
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
    let dir_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for path in entries.into_iter().filter(|p| {
        let same_as_dir = p == dir
            || p.file_name()
                .is_some_and(|n| entry_name_eq(&n.to_string_lossy(), &dir_name, cfg!(windows)));
        !same_as_dir
    }) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(kind) = classify_program_entry(&plan.config, base, &name) else {
            continue;
        };
        match kind {
            ProgramEntryKind::StateFile => {
                if !plain(&path, false) {
                    continue;
                }
                if let Err(e) = remove_single_entry(&path) {
                    left.push(plan.item(&path, &e));
                }
            }
            ProgramEntryKind::StageDir => {
                if !plain(&path, true) {
                    continue;
                }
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
            }
            ProgramEntryKind::ManagedDir => {
                if !plain(&path, true) {
                    continue;
                }
                let policy = uninstall_tree_policy(&plan.config, false, false);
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
            ProgramEntryKind::ExtraDir => {
                // Only touch extra directories (such as `providers`) when they
                // are a real plain directory with a valid `.maktab-manifest`;
                // leave plain files, links, and unmanifested empty or user dirs
                // completely intact!
                if !plain(&path, true) {
                    continue;
                }
                let mut policy = uninstall_tree_policy(&plan.config, false, true);
                policy.prune_empty_without_manifest = false;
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
        }
    }
    let mut kept_in_dir = false;
    let running_path = dir.join(&plan.config.uninstaller_name);
    // Remove the uninstaller ONLY if it is the running image or its contents
    // match `.maktab-manifest` (or pre-manifest legacy install without a
    // manifest). A modified uninstaller under a manifest is left untouched and
    // reported as kept.
    let remove_uninstaller = if !plain(&running_path, false) {
        false
    } else if is_current_running_image(&running_path) {
        true
    } else {
        match super::owned_tree::file_matches_manifest(dir, &plan.config.uninstaller_name) {
            Some(matched) => matched,
            None => true,
        }
    };
    if left.is_empty() && dir.exists() {
        let policy = uninstall_tree_policy(&plan.config, remove_uninstaller, false);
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
    done.parked = finish(plan, kept_in_dir, remove_uninstaller).map_err(UninstallError::Other)?;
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

/// HKCU registry helpers via Win32 APIs in production, backed by an injectable
/// thread-local in-memory store in tests so NO test ever touches the real HKCU
/// registry on any machine.
#[cfg(any(windows, test))]
pub mod registry {
    use super::Value;
    #[cfg(all(windows, not(test)))]
    use std::ptr;
    use std::{
        cell::RefCell,
        collections::BTreeMap,
        io,
        sync::{Arc, Mutex},
    };
    #[cfg(all(windows, not(test)))]
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD,
        REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW,
        RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };

    /// Thread-local in-memory HKCU registry store used by tests.
    #[derive(Clone, Default)]
    pub struct MemoryRegistry {
        keys: Arc<Mutex<BTreeMap<String, BTreeMap<String, Value>>>>,
    }

    impl MemoryRegistry {
        pub fn new() -> Self {
            Self::default()
        }

        fn full_key(parent: &str, key: &str) -> String {
            format!("{}\\{}", parent.trim_end_matches('\\'), key).to_ascii_lowercase()
        }

        fn write(&self, parent: &str, key: &str, values: &[(&str, Value)]) {
            let mut map = self.keys.lock().unwrap();
            let entry = map.entry(Self::full_key(parent, key)).or_default();
            for (name, val) in values {
                entry.insert(name.to_ascii_lowercase(), val.clone());
            }
        }

        fn read(&self, parent: &str, key: &str, name: &str) -> Option<Value> {
            let map = self.keys.lock().unwrap();
            map.get(&Self::full_key(parent, key))?
                .get(&name.to_ascii_lowercase())
                .cloned()
        }

        fn delete(&self, parent: &str, key: &str) {
            let mut map = self.keys.lock().unwrap();
            let prefix = Self::full_key(parent, key);
            let child_prefix = format!("{prefix}\\");
            map.retain(|k, _| k != &prefix && !k.starts_with(&child_prefix));
        }
    }

    thread_local! {
        static MEMORY_REGISTRY: RefCell<Option<MemoryRegistry>> = const { RefCell::new(None) };
    }

    /// RAII guard installing an isolated in-memory registry on the current
    /// thread so tests never touch the real Windows HKCU registry.
    pub struct MemoryRegistryGuard {
        prev: Option<MemoryRegistry>,
    }

    impl Drop for MemoryRegistryGuard {
        fn drop(&mut self) {
            MEMORY_REGISTRY.with(|slot| {
                *slot.borrow_mut() = self.prev.take();
            });
        }
    }

    /// Installs a fresh in-memory registry on the current thread until the
    /// returned guard is dropped.
    pub fn use_memory_registry() -> MemoryRegistryGuard {
        let prev = MEMORY_REGISTRY.with(|slot| slot.borrow_mut().replace(MemoryRegistry::new()));
        MemoryRegistryGuard { prev }
    }

    #[cfg(all(windows, not(test)))]
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    #[cfg(all(windows, not(test)))]
    fn check(code: u32) -> io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(code as i32))
        }
    }

    pub fn write(parent: &str, key: &str, values: &[(&str, Value)]) -> io::Result<()> {
        let mem = MEMORY_REGISTRY.with(|slot| slot.borrow().clone());
        if let Some(reg) = mem {
            reg.write(parent, key, values);
            return Ok(());
        }
        #[cfg(test)]
        {
            panic!(
                "tests must never write to real HKCU (attempted {parent}\\{key}); install registry::use_memory_registry()"
            );
        }
        #[cfg(all(windows, not(test)))]
        {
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
    }

    pub fn read(parent: &str, key: &str, name: &str) -> Option<Value> {
        let mem = MEMORY_REGISTRY.with(|slot| slot.borrow().clone());
        if let Some(reg) = mem {
            return reg.read(parent, key, name);
        }
        #[cfg(test)]
        {
            panic!(
                "tests must never read from real HKCU (attempted {parent}\\{key}\\{name}); install registry::use_memory_registry()"
            );
        }
        #[cfg(all(windows, not(test)))]
        {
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
    }

    pub fn delete(parent: &str, key: &str) -> io::Result<()> {
        let mem = MEMORY_REGISTRY.with(|slot| slot.borrow().clone());
        if let Some(reg) = mem {
            reg.delete(parent, key);
            return Ok(());
        }
        #[cfg(test)]
        {
            panic!(
                "tests must never delete from real HKCU (attempted {parent}\\{key}); install registry::use_memory_registry()"
            );
        }
        #[cfg(all(windows, not(test)))]
        {
            let path = wide(&format!(r"{parent}\{key}"));
            match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path.as_ptr()) } {
                0 | 2 => Ok(()),
                code => check(code),
            }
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
    fn review_keep_unowned_files() {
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
        let menu = temp.path().join("menu");
        fs::create_dir(&menu).unwrap();
        fs::write(menu.join("Bareed.lnk"), b"other application").unwrap();
        fs::write(base.join("providers"), b"user list").unwrap();
        fs::write(profile.join("updates/BareedSetup-notes.txt"), b"user notes").unwrap();
        let plan = Plan {
            config: cfg,
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: Some(menu.clone()),
            profile: profile.clone(),
            packages: None,
            worker: temp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done.problems.is_empty());
        assert!(!dir.exists());
        assert_eq!(
            (
                base.join("providers").exists(),
                profile.join("updates/BareedSetup-notes.txt").exists(),
                menu.join("Bareed.lnk").exists()
            ),
            (true, true, true)
        );
        assert!(profile.join("vault").is_file());
        assert!(!profile.join("updates/BareedSetup-partial.exe").exists());
        assert!(profile.join("updates/release-watermark").is_file());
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
        _reg: registry::MemoryRegistryGuard,
        temp: tempfile::TempDir,
    }

    #[cfg(windows)]
    impl Sandbox {
        fn new() -> Sandbox {
            let reg = registry::use_memory_registry();
            let temp = tempfile::tempdir().unwrap();
            let parent = format!(r"Software\MaktabTest-{}\Uninstall", random_token());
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
                _reg: reg,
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
            let manifest_path = self
                .plan
                .dir
                .join(crate::update::owned_tree::INSTALL_MANIFEST);
            if manifest_path.is_file() {
                let sha = crate::update::owned_tree::sha256_regular_file(&exe).unwrap();
                let mut hex = String::with_capacity(64);
                for b in sha {
                    use std::fmt::Write;
                    let _ = write!(&mut hex, "{b:02x}");
                }
                let key = self.plan.config.uninstaller_name.to_ascii_lowercase();
                let old = fs::read_to_string(&manifest_path).unwrap();
                let mut updated: String = old
                    .lines()
                    .map(|line| {
                        if let Some((_, rel)) = line.split_once(' ')
                            && rel.eq_ignore_ascii_case(&key)
                        {
                            format!("{hex} {rel}")
                        } else {
                            line.to_owned()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                updated.push('\n');
                fs::write(&manifest_path, updated).unwrap();
            }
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
        let with_reg = cleanup_cmd(
            &system_folder().unwrap(),
            &[folder.to_owned()],
            Some(&run_once),
        )
        .unwrap();
        let raw_args = format!("{with_reg:?}");
        assert!(raw_args.contains("reg.exe") && raw_args.contains(&run_once));
        // Execute cleanup_cmd WITHOUT RunOnce so tests never spawn reg.exe against real HKCU.
        let clean = || {
            cleanup_cmd(&system_folder().unwrap(), &[folder.to_owned()], None)
                .unwrap()
                .status()
                .unwrap()
        };
        assert!(clean().success());
        assert!(folder.exists() && asked().is_some());
        drop(running);
        assert!(clean().success());
        assert!(!folder.exists());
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
                None
            )
            .unwrap()
            .status()
            .unwrap()
            .success()
        );
        assert!(!folder.exists());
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
            let _ = cleanup_cmd(&system_folder().unwrap(), &[folder.to_path_buf()], None)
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
        let _reg = registry::use_memory_registry();
        let missing = format!("hamzalabs.maktab.missing.{}", random_token());
        assert!(delete_container(&missing).is_ok());

        let parent = format!(r"Software\MaktabTest-{}\Uninstall", random_token());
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
            !marker.exists(),
            "our own .bareed-version marker must always be removed even when user files stay"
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

    /// Builds a genuine MS-SHLLINK binary with `LinkInfo` (UTF-16LE Unicode local
    /// base path, optionally with a `LinkTargetIDList` padding byte to exercise
    /// odd offsets) pointing to `target`.
    fn synthetic_lnk(target: &Path, odd_offset: bool) -> Vec<u8> {
        let mut bytes = vec![0u8; 76];
        bytes[0..4].copy_from_slice(&76u32.to_le_bytes());
        bytes[4..20].copy_from_slice(&LNK_CLSID);
        let flags: u32 = if odd_offset { 0x0001 | 0x0002 } else { 0x0002 };
        bytes[20..24].copy_from_slice(&flags.to_le_bytes());
        if odd_offset {
            // 3-byte IDList (2-byte size + 3 bytes = 5 bytes -> odd offset before LinkInfo)
            bytes.extend_from_slice(&3u16.to_le_bytes());
            bytes.extend_from_slice(&[0x00, 0x00, 0x00]);
        }
        // Build LinkInfo with 36-byte header + ANSI base/suffix + UTF-16LE Unicode base/suffix.
        let path_str = windows_path(target);
        let ansi_bytes: Vec<u8> = path_str
            .chars()
            .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
            .chain([0])
            .collect();
        let uni_bytes: Vec<u8> = path_str
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        let hdr_size = 36u32;
        let vol_id_off = hdr_size;
        let vol_id_bytes = [16u8, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0];
        let base_ansi_off = vol_id_off + vol_id_bytes.len() as u32;
        let suffix_ansi_off = base_ansi_off + ansi_bytes.len() as u32;
        let base_uni_off = suffix_ansi_off + 1;
        let suffix_uni_off = base_uni_off + uni_bytes.len() as u32;
        let info_size = suffix_uni_off + 2;

        let mut info = Vec::with_capacity(info_size as usize);
        info.extend_from_slice(&info_size.to_le_bytes());
        info.extend_from_slice(&hdr_size.to_le_bytes());
        info.extend_from_slice(&1u32.to_le_bytes()); // VolumeIDAndLocalBasePath
        info.extend_from_slice(&vol_id_off.to_le_bytes());
        info.extend_from_slice(&base_ansi_off.to_le_bytes());
        info.extend_from_slice(&0u32.to_le_bytes());
        info.extend_from_slice(&suffix_ansi_off.to_le_bytes());
        info.extend_from_slice(&base_uni_off.to_le_bytes());
        info.extend_from_slice(&suffix_uni_off.to_le_bytes());
        info.extend_from_slice(&vol_id_bytes);
        info.extend_from_slice(&ansi_bytes);
        info.push(0); // empty ANSI CommonPathSuffix
        info.extend_from_slice(&uni_bytes);
        info.extend_from_slice(&[0, 0]); // empty Unicode CommonPathSuffix
        debug_assert_eq!(info.len(), info_size as usize);
        bytes.extend_from_slice(&info);
        bytes
    }

    /// Builds a genuine MS-SHLLINK binary with Unicode `RELATIVE_PATH` and
    /// `ICON_LOCATION` (matching `harness.rs::probe_shortcut`).
    fn synthetic_relative_lnk(rel_target: &str, icon_location: &str) -> Vec<u8> {
        let mut bytes = vec![0u8; 76];
        bytes[0..4].copy_from_slice(&76u32.to_le_bytes());
        bytes[4..20].copy_from_slice(&LNK_CLSID);
        // HAS_RELATIVE_PATH (0x08) | HAS_ICON_LOCATION (0x40) | IS_UNICODE (0x80) = 0xC8
        bytes[20..24].copy_from_slice(&0x0000_00C8u32.to_le_bytes());
        bytes[60..64].copy_from_slice(&1u32.to_le_bytes());
        for s in [rel_target, icon_location] {
            let units: Vec<u16> = s.encode_utf16().collect();
            bytes.extend_from_slice(&(units.len() as u16).to_le_bytes());
            bytes.extend(units.into_iter().flat_map(u16::to_le_bytes));
        }
        bytes.extend_from_slice(&[0; 4]);
        bytes
    }

    #[test]
    fn review_providers_file_link_empty_dir_and_manifested_dir() {
        let cfg = AppUninstallConfig::bareed("0.6.57");

        // 1. Plain file `providers` -> kept, zero problems.
        let t1 = tempfile::tempdir().unwrap();
        let b1 = t1.path().join("Programs/Bareed");
        let d1 = b1.join("current");
        fixture(&cfg, &d1);
        fs::write(b1.join("providers"), b"my-providers-file").unwrap();
        let p1 = Plan {
            config: cfg.clone(),
            dir: d1,
            scope: Scope::isolated(),
            start_menu: None,
            profile: t1.path().join("profile"),
            packages: None,
            worker: t1.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done1 = run(&p1, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done1.problems.is_empty());
        assert_eq!(
            fs::read(b1.join("providers")).unwrap(),
            b"my-providers-file"
        );

        // 2. Empty unmanifested directory `providers/` -> kept untouched!
        let t2 = tempfile::tempdir().unwrap();
        let b2 = t2.path().join("Programs/Bareed");
        let d2 = b2.join("current");
        fixture(&cfg, &d2);
        fs::create_dir(b2.join("providers")).unwrap();
        let p2 = Plan {
            config: cfg.clone(),
            dir: d2,
            scope: Scope::isolated(),
            start_menu: None,
            profile: t2.path().join("profile"),
            packages: None,
            worker: t2.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let _ = run(&p2, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            b2.join("providers").is_dir(),
            "empty user-created providers/ without manifest must stay"
        );

        // 3. Symlink / junction `providers` -> never followed or deleted!
        let t3 = tempfile::tempdir().unwrap();
        let b3 = t3.path().join("Programs/Bareed");
        let d3 = b3.join("current");
        let outside = t3.path().join("outside-providers");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"external").unwrap();
        fixture(&cfg, &d3);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, b3.join("providers")).unwrap();
        #[cfg(windows)]
        junction(&b3.join("providers"), &outside);
        let p3 = Plan {
            config: cfg.clone(),
            dir: d3,
            scope: Scope::isolated(),
            start_menu: None,
            profile: t3.path().join("profile"),
            packages: None,
            worker: t3.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let _ = run(&p3, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"external");
        assert!(fs::symlink_metadata(b3.join("providers")).is_ok());

        // 4. Manifested `providers/` (files we created) -> cleanly removed!
        let t4 = tempfile::tempdir().unwrap();
        let b4 = t4.path().join("Programs/Bareed");
        let d4 = b4.join("current");
        fixture(&cfg, &d4);
        let prov4 = b4.join("providers");
        fs::create_dir_all(&prov4).unwrap();
        fs::write(prov4.join("imap.json"), b"{}").unwrap();
        crate::update::owned_tree::write_manifest(
            &prov4,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        let p4 = Plan {
            config: cfg,
            dir: d4,
            scope: Scope::isolated(),
            start_menu: None,
            profile: t4.path().join("profile"),
            packages: None,
            worker: t4.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done4 = run(&p4, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done4.problems.is_empty());
        assert!(!prov4.exists(), "manifested providers/ should be removed");
    }

    #[test]
    fn review_staged_updates_matches_only_exact_updater_artifacts_for_every_app() {
        let tmp = tempfile::tempdir().unwrap();
        for app in [
            "Bareed", "Nosos", "Jadawel", "Wathaeq", "Rosoom", "Shara2e7",
        ] {
            let updates = tmp.path().join(app);
            fs::create_dir_all(&updates).unwrap();
            let owned = [
                format!("{app}Setup-partial.exe"),
                format!("{app}Setup-partial"),
                format!("{app}Setup-partial.json"),
                format!("{app}Setup-a1b2c3.exe"),
                format!("{app}-partial.tar.gz"),
                format!("{app}-partial.json"),
                format!("{app}Setup-0.6.58-windows-x64.exe"),
                format!("{app}Setup-0.2.0-rc1-windows-arm64.exe"),
                format!("{app}Setup-0.6.58-macos-arm64"),
                format!("{app}-0.2.0-linux-x64.tar.gz"),
            ];
            let unowned = [
                format!("{app}Setup-notes.txt"),
                format!("{app}Setup-my-backup.exe"),
                format!("{app}Setup-12345.exe"),
                format!("{app}Setup-1234567.exe"),
                format!("{app}Setup-custom-windows-x64.exe"),
                format!("{app}-notes.tar.gz"),
                "release-watermark".to_owned(),
                "ملاحظات.txt".to_owned(),
            ];
            for name in &owned {
                fs::write(updates.join(name), b"updater").unwrap();
            }
            for name in &unowned {
                fs::write(updates.join(name), b"user").unwrap();
            }
            // Directory named like an installer artifact must NOT be selected!
            fs::create_dir(updates.join(format!("{app}Setup-0.9.9-windows-x64.exe"))).unwrap();

            let found: Vec<String> = staged_updates(app, &updates)
                .into_iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
            let mut expected: Vec<String> = owned.to_vec();
            expected.sort();
            assert_eq!(found, expected, "staged_updates mismatch for {app}");
        }
    }

    #[test]
    fn review_start_menu_and_desktop_shortcuts_verify_target_including_arabic_and_links() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let tmp = tempfile::tempdir().unwrap();
        // Use an Arabic user/parent path to verify Unicode UTF-16LE matching at both even and odd offsets.
        let base = tmp.path().join("مستخدم/Programs/Bareed");
        let dir = base.join("current");
        let exe = cfg.paths.executable(&dir);
        let menu = tmp.path().join("StartMenu");
        let desktop = tmp.path().join("Desktop");
        fs::create_dir_all(&menu).unwrap();
        fs::create_dir_all(&desktop).unwrap();

        // 1. Plain non-.lnk text or another app's .lnk in Start Menu -> KEPT!
        fixture(&cfg, &dir);
        fs::write(menu.join("Bareed.lnk"), b"other application").unwrap();
        let foreign_target = tmp.path().join("OtherApp/Bareed.exe");
        fs::write(
            desktop.join("Bareed.lnk"),
            synthetic_lnk(&foreign_target, false),
        )
        .unwrap();
        let plan1 = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope {
                desktop: Some(desktop.clone()),
                ..Scope::isolated()
            },
            start_menu: Some(menu.clone()),
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done1 = run(&plan1, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done1.problems.is_empty());
        assert!(
            menu.join("Bareed.lnk").is_file(),
            "foreign Start Menu .lnk kept"
        );
        assert!(
            desktop.join("Bareed.lnk").is_file(),
            "foreign Desktop .lnk kept"
        );

        // 2. Genuine .lnk pointing to our Arabic-path exe (even offset on Start Menu, odd offset on Desktop) -> REMOVED!
        fixture(&cfg, &dir);
        fs::write(menu.join("Bareed.lnk"), synthetic_lnk(&exe, false)).unwrap();
        fs::write(desktop.join("Bareed.lnk"), synthetic_lnk(&exe, true)).unwrap();
        let done2 = run(&plan1, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done2.problems.is_empty());
        assert!(
            !menu.join("Bareed.lnk").exists(),
            "owned Start Menu .lnk removed"
        );
        assert!(
            !desktop.join("Bareed.lnk").exists(),
            "owned Desktop .lnk removed"
        );

        // 3. Symlinked `.lnk` pointing to our exe -> NEVER followed or deleted!
        #[cfg(unix)]
        {
            fixture(&cfg, &dir);
            let outside_lnk = tmp.path().join("real.lnk");
            fs::write(&outside_lnk, synthetic_lnk(&exe, false)).unwrap();
            std::os::unix::fs::symlink(&outside_lnk, menu.join("Bareed.lnk")).unwrap();
            let _ = run(&plan1, &AtomicBool::new(false), None, |_, _| {}).unwrap();
            assert!(outside_lnk.is_file());
            assert!(fs::symlink_metadata(menu.join("Bareed.lnk")).is_ok());
        }
    }

    #[test]
    fn review_registry_deletion_refuses_unowned_foreign_entry_and_blocks_real_hkcu_in_tests() {
        // 1. Without MemoryRegistryGuard, accessing registry MUST panic in tests (zero real HKCU touches!).
        let panicked = std::panic::catch_unwind(|| {
            let _ = registry::read(r"Software\MaktabTest-Guard", "Bareed", "DisplayName");
        })
        .is_err();
        assert!(
            panicked,
            "registry access without MemoryRegistryGuard must panic in tests"
        );

        // 2. Foreign entry under the same registry key must NOT be deleted!
        let _reg = registry::use_memory_registry();
        let parent = r"Software\MaktabTest-Mem\Uninstall";
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Programs/Bareed/current");
        fixture(&cfg, &dir);
        registry::write(
            parent,
            &cfg.registry_key,
            &[
                ("DisplayName", Value::Text("Some Other Bareed".into())),
                ("Publisher", Value::Text("Another Vendor".into())),
                ("InstallLocation", Value::Text(r"C:\OtherVendor\App".into())),
                (
                    "UninstallString",
                    Value::Text(r#""C:\OtherVendor\App\uninst.exe""#.into()),
                ),
            ],
        )
        .unwrap();
        let plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope {
                registry: Some(parent.into()),
                ..Scope::isolated()
            },
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done.problems.is_empty());
        assert_eq!(
            registry::read(parent, &cfg.registry_key, "Publisher"),
            Some(Value::Text("Another Vendor".into())),
            "foreign registry entry must NEVER be deleted"
        );

        // 3. Flat app under `Programs\Nosos` must NOT treat `Programs\OtherApp` as owned!
        let flat_dir = tmp.path().join("Programs/Nosos");
        let other_dir = tmp.path().join("Programs/OtherApp");
        registry::write(
            parent,
            "HamzaLabs.Nosos",
            &[
                ("Publisher", Value::Text("Other Corp".into())),
                ("InstallLocation", Value::Text(windows_path(&other_dir))),
                (
                    "UninstallString",
                    Value::Text(format!(
                        "\"{}\"",
                        windows_path(&other_dir.join("uninst.exe"))
                    )),
                ),
            ],
        )
        .unwrap();
        assert!(
            !registry_entry_owned(
                parent,
                "HamzaLabs.Nosos",
                "Hamza Labs",
                InstallLayout::Flat,
                &flat_dir,
            ),
            "flat registry ownership check must never match sibling Programs\\OtherApp"
        );

        // 4. Owned Hamza Labs entry IS deleted!
        fixture(&cfg, &dir);
        register(&cfg, &dir, &plan.scope).unwrap();
        assert_eq!(
            registry::read(parent, &cfg.registry_key, "Publisher"),
            Some(Value::Text("Hamza Labs".into()))
        );
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(registry::read(parent, &cfg.registry_key, "Publisher"), None);
    }

    #[test]
    fn review_state_files_never_delete_directories_or_links_and_old_bareed_uninstalls_fully() {
        let _reg = registry::use_memory_registry();
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Programs/Bareed");
        let dir = base.join("current");
        let menu = tmp.path().join("StartMenu");
        let profile = tmp.path().join("Profile/Desktop");
        fs::create_dir_all(&menu).unwrap();
        fs::create_dir_all(profile.join("updates")).unwrap();

        // Pre-manifest old Bareed install + owned Start Menu shortcut + staged installer + directory named `.bareed-quit`!
        fixture(&cfg, &dir);
        fs::create_dir(base.join(".bareed-quit")).unwrap();
        fs::write(base.join(".bareed-quit/user.txt"), b"keep").unwrap();
        let exe = cfg.paths.executable(&dir);
        fs::write(menu.join("Bareed.lnk"), synthetic_lnk(&exe, false)).unwrap();
        fs::write(
            profile.join("updates/BareedSetup-0.6.58-windows-x64.exe"),
            b"bin",
        )
        .unwrap();
        fs::write(profile.join("updates/BareedSetup-partial.exe"), b"part").unwrap();
        fs::write(profile.join("updates/BareedSetup-partial"), b"oldpart").unwrap();
        fs::write(profile.join("updates/BareedSetup-partial.json"), b"{}").unwrap();
        let parent = r"Software\MaktabTest-OldBareed\Uninstall";
        let scope = Scope {
            registry: Some(parent.into()),
            ..Scope::isolated()
        };
        register(&cfg, &dir, &scope).unwrap();

        let plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope,
            start_menu: Some(menu.clone()),
            profile: profile.clone(),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done.problems.is_empty(), "{:?}", done.problems);
        assert!(
            !dir.exists(),
            "old pre-manifest Bareed current/ fully removed"
        );
        assert!(
            !menu.join("Bareed.lnk").exists(),
            "owned Start Menu .lnk removed"
        );
        assert!(
            !profile
                .join("updates/BareedSetup-0.6.58-windows-x64.exe")
                .exists()
        );
        assert!(!profile.join("updates/BareedSetup-partial.exe").exists());
        assert!(!profile.join("updates/BareedSetup-partial").exists());
        assert!(!profile.join("updates/BareedSetup-partial.json").exists());
        assert!(registry::read(parent, &cfg.registry_key, "DisplayName").is_none());
        assert_eq!(
            fs::read(base.join(".bareed-quit/user.txt")).unwrap(),
            b"keep",
            "directory named .bareed-quit must not be deleted"
        );
    }

    #[test]
    fn probe_1_shortcut_keeps_foreign_target_with_our_icon_and_removes_relative_target_with_other_icon()
     {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Bareed");
        let dir = base.join("current");
        let menu = tmp.path().join("menu");
        fs::create_dir_all(&menu).unwrap();
        fs::write(tmp.path().join("Other.exe"), b"other").unwrap();

        // (a) Shortcut targeting `..\Other.exe` that uses our exe as its icon -> MUST STAY!
        fixture(&cfg, &dir);
        let exe = cfg.paths.executable(&dir);
        let exe_rel = exe.strip_prefix(tmp.path()).unwrap();
        let rel_target = format!(r"..\{}", exe_rel.to_string_lossy().replace('/', "\\"));
        let foreign_lnk = menu.join("Bareed.lnk");
        fs::write(
            &foreign_lnk,
            synthetic_relative_lnk(r"..\Other.exe", &windows_path(&exe)),
        )
        .unwrap();
        let plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: Some(menu.clone()),
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done.problems.is_empty());
        assert!(
            foreign_lnk.is_file(),
            "probe 1: foreign shortcut using Bareed icon must stay"
        );

        // (b) Relative shortcut targeting our exe with another icon -> MUST GO!
        fixture(&cfg, &dir);
        fs::write(
            &foreign_lnk,
            synthetic_relative_lnk(&rel_target, r"C:\Windows\System32\shell32.dll"),
        )
        .unwrap();
        let done2 = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done2.problems.is_empty());
        assert!(
            !foreign_lnk.exists(),
            "probe 1: relative shortcut targeting our exe with another icon must be removed"
        );

        // (c) Corrupt / truncated shortcut -> MUST STAY!
        fixture(&cfg, &dir);
        let mut corrupt = vec![0u8; 76];
        corrupt[0..4].copy_from_slice(&76u32.to_le_bytes());
        corrupt[4..20].copy_from_slice(&LNK_CLSID);
        corrupt[20..24].copy_from_slice(&0x0000_0008u32.to_le_bytes()); // HAS_RELATIVE_PATH but truncated
        fs::write(&foreign_lnk, &corrupt).unwrap();
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            foreign_lnk.is_file(),
            "probe 1: unreadable/truncated shortcut must stay"
        );
    }

    #[test]
    fn probe_2_publisher_alone_never_proves_registry_ownership() {
        let _reg = registry::use_memory_registry();
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);

        // (a) Matching Publisher, different InstallLocation -> NOT owned!
        registry::write(
            "fake",
            "Bareed",
            &[
                ("Publisher", Value::Text("Hamza Labs".into())),
                (
                    "InstallLocation",
                    Value::Text(windows_path(&tmp.path().join("another"))),
                ),
            ],
        )
        .unwrap();
        assert!(
            !registry_entry_owned("fake", "Bareed", "Hamza Labs", cfg.paths.layout, &dir),
            "probe 2: Publisher + foreign InstallLocation must not count as owned"
        );

        // (b) Matching Publisher ONLY (no InstallLocation / UninstallString) -> NOT owned!
        registry::write(
            "fake",
            "BareedOnlyPub",
            &[("Publisher", Value::Text("Hamza Labs".into()))],
        )
        .unwrap();
        assert!(
            !registry_entry_owned(
                "fake",
                "BareedOnlyPub",
                "Hamza Labs",
                cfg.paths.layout,
                &dir
            ),
            "probe 2: Publisher alone must never prove ownership"
        );

        // (c) Matching InstallLocation + different Publisher -> NOT owned!
        registry::write(
            "fake",
            "BareedWrongPub",
            &[
                ("Publisher", Value::Text("Other Vendor".into())),
                (
                    "InstallLocation",
                    Value::Text(windows_path(dir.parent().unwrap())),
                ),
            ],
        )
        .unwrap();
        assert!(
            !registry_entry_owned(
                "fake",
                "BareedWrongPub",
                "Hamza Labs",
                cfg.paths.layout,
                &dir
            ),
            "probe 2: conflicting Publisher must be rejected even when location matches"
        );

        // (d) Matching InstallLocation + matching Publisher -> owned!
        registry::write(
            "fake",
            "BareedOwned",
            &[
                ("Publisher", Value::Text("Hamza Labs".into())),
                (
                    "InstallLocation",
                    Value::Text(windows_path(dir.parent().unwrap())),
                ),
            ],
        )
        .unwrap();
        assert!(registry_entry_owned(
            "fake",
            "BareedOwned",
            "Hamza Labs",
            cfg.paths.layout,
            &dir
        ));
    }

    #[test]
    fn probe_3_changed_uninstaller_is_kept_and_reported_while_matching_is_removed() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        crate::update::owned_tree::write_manifest(
            &dir,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();

        // Replace BareedUninstall.exe with user content after manifest was written.
        let uninst = dir.join("BareedUninstall.exe");
        fs::write(&uninst, b"mine").unwrap();
        let plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(
            fs::read(&uninst).unwrap(),
            b"mine",
            "probe 3: modified uninstaller must be kept"
        );
        assert!(
            done.kept.iter().any(|p| p.ends_with("BareedUninstall.exe")),
            "probe 3: kept modified uninstaller must be reported in done.kept: {:?}",
            done.kept
        );
        assert!(
            done.problems
                .iter()
                .any(|p| p.contains("BareedUninstall.exe")),
            "probe 3: kept modified uninstaller must be reported in done.problems: {:?}",
            done.problems
        );

        // Second uninstall run must STILL keep it (N1: manifest stayed).
        let done2 = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(fs::read(&uninst).unwrap(), b"mine");
        assert!(
            done2
                .kept
                .iter()
                .any(|p| p.ends_with("BareedUninstall.exe")),
            "probe 3: second run must still keep and report modified uninstaller"
        );

        // Fresh manifest matching uninstaller -> cleanly removed!
        let tmp2 = tempfile::tempdir().unwrap();
        let dir2 = tmp2.path().join("Bareed/current");
        fixture(&cfg, &dir2);
        crate::update::owned_tree::write_manifest(
            &dir2,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        let plan2 = Plan {
            config: cfg,
            dir: dir2.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp2.path().join("profile"),
            packages: None,
            worker: tmp2.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done_ok = run(&plan2, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done_ok.problems.is_empty());
        assert!(!dir2.exists());
    }

    #[test]
    fn probe_4_legacy_random_download_removed_in_updates_while_notes_and_nested_survive() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        let updates = tmp.path().join("profile/updates");
        fs::create_dir_all(updates.join("nested")).unwrap();
        fixture(&cfg, &dir);
        let legacy = updates.join("BareedSetup-a1b2c3.exe");
        let notes = updates.join("BareedSetup-notes.txt");
        let nested = updates.join("nested/BareedSetup-a1b2c3.exe");
        fs::write(&legacy, b"fixture").unwrap();
        fs::write(&notes, b"user notes").unwrap();
        fs::write(&nested, b"nested").unwrap();
        let plan = Plan {
            config: cfg,
            dir,
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done.problems.is_empty());
        assert!(
            !legacy.exists(),
            "probe 4: legacy v0.6.52 random download directly in updates/ must be removed"
        );
        assert_eq!(fs::read(&notes).unwrap(), b"user notes");
        assert_eq!(
            fs::read(&nested).unwrap(),
            b"nested",
            "probe 4: nested file inside updates/subdir must survive"
        );
    }

    #[test]
    fn probe_5_case_insensitive_managed_folder_names_on_windows_only() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Bareed");

        // Windows policy matches `.BAREED-PREVIOUS` / `.BAREED-STAGE-Ab12Cd` case-insensitively;
        // Unix policy requires exact lowercase case!
        assert_eq!(
            classify_program_entry_for(&cfg, &base, ".BAREED-PREVIOUS", true),
            Some(ProgramEntryKind::ManagedDir)
        );
        assert_eq!(
            classify_program_entry_for(&cfg, &base, ".BAREED-PREVIOUS", false),
            None
        );
        assert_eq!(
            classify_program_entry_for(&cfg, &base, ".BAREED-STAGE-Ab12Cd", true),
            Some(ProgramEntryKind::StageDir)
        );
        assert_eq!(
            classify_program_entry_for(&cfg, &base, ".BAREED-STAGE-Ab12Cd", false),
            None
        );

        // End-to-end check on current OS:
        let dir = base.join("current");
        fixture(&cfg, &dir);
        fs::create_dir(base.join(".BAREED-PREVIOUS")).unwrap();
        fs::write(base.join(".BAREED-PREVIOUS/Bareed.exe"), b"old").unwrap();
        let plan = Plan {
            config: cfg,
            dir,
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        if cfg!(windows) {
            assert!(
                !base.join(".BAREED-PREVIOUS/Bareed.exe").exists(),
                "probe 5: Windows must remove .BAREED-PREVIOUS case-insensitively"
            );
        } else {
            assert!(
                base.join(".BAREED-PREVIOUS/Bareed.exe").is_file(),
                "probe 5: Unix must treat .BAREED-PREVIOUS case-sensitively and keep it"
            );
        }
    }

    #[test]
    fn probe_6_and_7_marker_always_removed_and_unrelated_empty_folder_stays() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        let personal = dir.join("personal.txt");
        let empty_user = dir.join("my-empty-folder");
        fs::write(&personal, b"user").unwrap();
        fs::create_dir(&empty_user).unwrap();
        let marker = cfg.paths.marker(&dir);
        assert!(marker.is_file(), "fixture must create version marker");
        let plan = Plan {
            config: cfg,
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done1 = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        let done2 = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(fs::read(&personal).unwrap(), b"user");
        assert!(
            !marker.exists(),
            "probe 6: .bareed-version must be removed even when personal files keep the folder"
        );
        assert!(
            empty_user.is_dir(),
            "probe 7: unrelated empty user folder must stay"
        );
        assert!(done1.kept.iter().any(|p| p.ends_with("my-empty-folder")));
        assert!(done2.kept.iter().any(|p| p.ends_with("personal.txt")));
    }

    #[test]
    fn probe_8_delete_data_ruling_default_off_and_removes_whole_app_folder_without_following_links()
    {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        let profile = tmp.path().join("profile/Bareed/Desktop");
        let outside = tmp.path().join("outside-docs");
        fs::create_dir_all(profile.join("updates")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("important.txt"), b"external").unwrap();
        let user_note = profile.join("updates/BareedSetup-notes.txt");
        fs::write(&user_note, b"mine").unwrap();

        // 1. Default (delete_data = false): leaves the entire profile folder intact.
        fixture(&cfg, &dir);
        let mut plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: profile.clone(),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(fs::read(&user_note).unwrap(), b"mine");

        // 2. When ticked (delete_data = true): removes the whole app data folder
        //    (including files someone put there), unlinks any link/junction inside
        //    WITHOUT following it or touching external files.
        fixture(&cfg, &dir);
        let link_inside = profile.join("linked-folder");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link_inside).unwrap();
        #[cfg(windows)]
        junction(&link_inside, &outside);
        plan.delete_data = true;
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            !profile.exists(),
            "ruling 8: delete_data=true removes the entire app data folder"
        );
        assert!(!user_note.exists());
        assert_eq!(
            fs::read(outside.join("important.txt")).unwrap(),
            b"external",
            "ruling 8: link/junction inside profile must never be followed"
        );
        let _ = done;
    }
}
