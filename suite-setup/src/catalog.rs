// SPDX-License-Identifier: MPL-2.0
//! Official Maktab suite app catalog: pinned Ed25519 public keys, signed
//! release feed URLs, allowed download hosts, expected Authenticode publisher,
//! install layout detection, and quiet-install flags for all six apps.

use ed25519_dalek::VerifyingKey;
#[cfg(any(windows, test))]
use maktab_kit::update::install_paths::{InstalledVersion, OsLayout};
use maktab_kit::update::{
    install_paths::{AppPaths, InstallLayout},
    status::{Lang, UpdateError},
    verify::{ReleaseAsset, verifying_key_from_hex},
};
use semver::Version;
#[cfg(any(windows, test))]
use std::path::Path;
use std::path::PathBuf;

/// M3: Single clearly marked post-new-kit version floor table shared with
/// `.github/scripts/publish_maktab_setup.sh` (`suite-setup/floors.json`).
pub const SUITE_FLOORS_JSON: &str = include_str!("../floors.json");

/// Parses `min_new_setup_version` for `slug` from [`SUITE_FLOORS_JSON`].
pub fn catalog_floor_for(slug: &str) -> Option<Version> {
    floors_version(slug, "\"min_new_setup_version\"")
}

/// First version of `slug` whose setup accepts `--close`.
pub fn close_flag_since_for(slug: &str) -> Option<Version> {
    floors_version(slug, "\"close_flag_since\"")
}

fn floors_version(slug: &str, field: &str) -> Option<Version> {
    let key = format!("\"{slug}\"");
    let idx = SUITE_FLOORS_JSON.find(&key)?;
    let rest = &SUITE_FLOORS_JSON[idx + key.len()..];
    // Stay inside this app's own object.
    let rest = &rest[..rest.find('}')?];
    let f_idx = rest.find(field)?;
    let after = rest[f_idx + field.len()..].trim_start();
    let after = after.strip_prefix(':')?.trim_start();
    if after.starts_with("null") {
        return None;
    }
    let after = after.strip_prefix('"')?;
    let end = after.find('"')?;
    Version::parse(after[..end].trim()).ok()
}

/// Expected Authenticode certificate subject substring for all official Hamza Labs
/// Certum-signed Windows installers.
pub const OFFICIAL_PUBLISHER: &str = "Open Source Developer Mahmoud Darwish";

/// Official download page for Maktab Setup (used when a newer Maktab Setup
/// is required due to key/format rotation or a newer release).
pub const SUITE_OFFICIAL_DOWNLOAD_URL: &str =
    "https://github.com/Hamza-Labs-Core/Maktab-Kit/releases/latest";

/// Official GitHub API endpoint used to check whether a newer Maktab Setup
/// release exists (Z8).
pub const SUITE_LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/Hamza-Labs-Core/Maktab-Kit/releases/latest";

/// Current version of this Maktab Setup binary.
pub const SUITE_VERSION: &str = env!("MAKTAB_SUITE_VERSION");

/// Standard GitHub release hosts allowed for official suite downloads.
pub const GITHUB_ALLOWED_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Hosts allowed for Bareed (feed hosted on `bareed.hamzalabs.dev`, binaries on GitHub Releases).
pub const BAREED_ALLOWED_HOSTS: &[&str] = &[
    "bareed.hamzalabs.dev",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Identifiers of the six official Maktab desktop applications, in display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AppId {
    Bareed,
    Nosos,
    Jadawel,
    Wathaeq,
    Rosoom,
    Shara2e7,
}

impl AppId {
    /// All six suite applications in display order.
    #[allow(dead_code)]
    pub const ALL: [AppId; 6] = [
        AppId::Bareed,
        AppId::Nosos,
        AppId::Jadawel,
        AppId::Shara2e7,
        AppId::Rosoom,
        AppId::Wathaeq,
    ];

    /// Stable lowercase CLI identifier (`bareed`, `nosos`, `jadawel`, `wathaeq`, `rosoom`, `shara2e7`).
    pub const fn slug(self) -> &'static str {
        match self {
            AppId::Bareed => "bareed",
            AppId::Nosos => "nosos",
            AppId::Jadawel => "jadawel",
            AppId::Wathaeq => "wathaeq",
            AppId::Rosoom => "rosoom",
            AppId::Shara2e7 => "shara2e7",
        }
    }

    /// Parses a case-insensitive CLI app slug (or English/Arabic name).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bareed" => Some(AppId::Bareed),
            "nosos" => Some(AppId::Nosos),
            "jadawel" => Some(AppId::Jadawel),
            "wathaeq" => Some(AppId::Wathaeq),
            "rosoom" => Some(AppId::Rosoom),
            "shara2e7" | "sharaeh" => Some(AppId::Shara2e7),
            _ => match raw.trim() {
                "بريد" => Some(AppId::Bareed),
                "نصوص" => Some(AppId::Nosos),
                "جداول" => Some(AppId::Jadawel),
                "وثائق" => Some(AppId::Wathaeq),
                "رسوم" => Some(AppId::Rosoom),
                "شرائح" => Some(AppId::Shara2e7),
                _ => None,
            },
        }
    }

    /// 0-based index in [`AppId::ALL`].
    #[allow(dead_code)]
    pub const fn index(self) -> usize {
        match self {
            AppId::Bareed => 0,
            AppId::Nosos => 1,
            AppId::Jadawel => 2,
            AppId::Wathaeq => 5,
            AppId::Rosoom => 4,
            AppId::Shara2e7 => 3,
        }
    }
}

/// Quiet installer CLI family used when running an app's own setup executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallerCliStyle {
    /// Bareed's setup (both 0.6.57 and kit-based releases):
    /// `--quiet` normally, `--quiet --close` only after user confirms closing an open Bareed.
    Bareed,
    /// Maktab-Kit flat setup (`--quiet --lang=ar|en`, plus `--close` when confirmed).
    Kit,
}

/// Complete specification of one Maktab suite application.
#[derive(Clone, Debug)]
pub struct AppSpec {
    pub id: AppId,
    pub name_en: String,
    pub name_ar: String,
    pub desc_en: String,
    pub desc_ar: String,
    pub accent_hex: String,
    /// Official signed `release.json` URL (HTTPS only).
    pub feed_url: String,
    /// Fallback GitHub download base URL when `release.json` omits `url`/`filename`
    /// (e.g. Bareed's `release.json` format).
    pub download_base_url: String,
    /// Pinned 64-hex Ed25519 public key from `<repo>/packaging/release.pub`.
    pub public_key_hex: String,
    /// Exact hostname allowlist for feeds, downloads, and redirects.
    pub allowed_hosts: Vec<String>,
    /// Expected Authenticode publisher subject substring.
    pub expected_publisher: String,
    /// Per-user install paths & lock layout.
    pub paths: AppPaths,
    /// HKCU `Uninstall\<registry_key>` subkey name.
    #[cfg(any(windows, test))]
    pub registry_key: String,
    /// Command-line style for quiet execution.
    pub cli_style: InstallerCliStyle,
    /// M3/Z9: Oldest released version of this app Maktab Setup installs.
    /// Loaded from `suite-setup/floors.json`.
    /// When `None` (unset) or when a feed version is `< min_version`, Maktab
    /// Setup refuses to run that setup.
    pub min_version: Option<Version>,
    /// First version whose setup accepts `--close`. Older setups reject the
    /// unknown option, so it is never passed to them.
    pub close_flag_since: Option<Version>,
}

impl AppSpec {
    /// Whether the setup of `target_version` accepts `--close`.
    pub fn supports_close(&self, target_version: &Version) -> bool {
        self.close_flag_since
            .as_ref()
            .is_some_and(|since| target_version >= since)
    }

    /// Parses the pinned Ed25519 public key.
    pub fn verifying_key(&self) -> Result<VerifyingKey, UpdateError> {
        verifying_key_from_hex(&self.public_key_hex)
    }

    /// M3: Returns `Ok(())` iff this app has a configured post-new-kit floor
    /// AND `target_version >= floor`. Refuses to run any older setup.
    pub fn check_version_floor(&self, target_version: &Version) -> Result<(), Option<Version>> {
        match &self.min_version {
            Some(floor) if target_version >= floor => Ok(()),
            Some(floor) => Err(Some(floor.clone())),
            None => Err(None),
        }
    }

    /// Official HTTPS download page for this application (shown when the app
    /// cannot be installed through Maktab Setup yet).
    pub fn download_page_url(&self) -> String {
        if self.id == AppId::Bareed {
            return "https://bareed.hamzalabs.dev/".to_owned();
        }
        let trimmed = self.download_base_url.trim_end_matches('/');
        if let Some(prefix) = trimmed.strip_suffix("/releases/download") {
            format!("{prefix}/releases/latest")
        } else {
            trimmed.to_owned()
        }
    }

    /// Resolves the installer HTTPS download URL for `version` and `target`.
    /// Works identically for Bareed 0.6.57 (which omits `url` and `filename` in
    /// `release.json`), Bareed's first kit release, and all five kit apps.
    pub fn resolve_download_url(
        &self,
        version: &str,
        target: &str,
        asset: &ReleaseAsset,
    ) -> String {
        if let Some(url) = &asset.url
            && !url.trim().is_empty()
        {
            return url.trim().to_owned();
        }
        let filename = asset
            .filename
            .as_deref()
            .filter(|f| !f.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let ext = if target.starts_with("windows") {
                    ".exe"
                } else {
                    ""
                };
                format!("{}Setup-{version}-{target}{ext}", self.name_en)
            });
        format!(
            "{}/v{version}/{filename}",
            self.download_base_url.trim_end_matches('/')
        )
    }

    /// Builds the quiet command-line arguments to invoke this app's own setup.
    /// `--close` is passed only to setups that accept it.
    pub fn quiet_install_args(
        &self,
        target_version: &Version,
        lang: Lang,
        allow_close: bool,
    ) -> Vec<String> {
        let allow_close = allow_close && self.supports_close(target_version);
        let mut args = vec!["--quiet".to_owned()];
        match self.cli_style {
            InstallerCliStyle::Bareed => {
                if allow_close {
                    args.push("--close".to_owned());
                }
            }
            InstallerCliStyle::Kit => {
                args.push(lang.setup_flag().to_owned());
                if allow_close {
                    args.push("--close".to_owned());
                }
            }
        }
        args
    }
}

/// Returns the official six-app Maktab catalog with real pinned Ed25519 keys.
pub fn official_catalog() -> Vec<AppSpec> {
    let gh = || {
        GITHUB_ALLOWED_HOSTS
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<_>>()
    };
    let bareed_hosts = BAREED_ALLOWED_HOSTS
        .iter()
        .map(|s| (*s).to_owned())
        .collect::<Vec<_>>();

    vec![
        AppSpec {
            id: AppId::Bareed,
            name_en: "Bareed".into(),
            name_ar: "بريد".into(),
            desc_en: "Desktop email for your accounts".into(),
            desc_ar: "بريد إلكتروني لسطح المكتب".into(),
            accent_hex: "#a78bfa".into(),
            feed_url: "https://bareed.hamzalabs.dev/release.json".into(),
            download_base_url: "https://github.com/Hamza-Labs-Core/Bareed/releases/download".into(),
            public_key_hex: "6ebf2694857d8833b91359561ee2f750cdd42cd22b68ade892a0c4d7182acacc"
                .into(),
            allowed_hosts: bareed_hosts,
            expected_publisher: OFFICIAL_PUBLISHER.into(),
            paths: AppPaths::bareed(),
            #[cfg(any(windows, test))]
            registry_key: "Bareed".into(),
            cli_style: InstallerCliStyle::Bareed,
            min_version: catalog_floor_for("bareed"),
            close_flag_since: close_flag_since_for("bareed"),
        },
        AppSpec {
            id: AppId::Nosos,
            name_en: "Nosos".into(),
            name_ar: "نصوص".into(),
            desc_en: "Word files with per-paragraph RTL & LTR direction".into(),
            desc_ar: "مستندات Word باتجاه مستقل لكل فقرة".into(),
            accent_hex: "#60a5fa".into(),
            feed_url:
                "https://github.com/Hamza-Labs-Core/Nosos/releases/latest/download/release.json"
                    .into(),
            download_base_url: "https://github.com/Hamza-Labs-Core/Nosos/releases/download".into(),
            public_key_hex: "0de909a7f2f1380699a500036a82cd12ca305748e3c0edf12b32edc9c5a4c038"
                .into(),
            allowed_hosts: gh(),
            expected_publisher: OFFICIAL_PUBLISHER.into(),
            paths: AppPaths::new("Nosos", InstallLayout::Flat),
            #[cfg(any(windows, test))]
            registry_key: "HamzaLabs.Nosos".into(),
            cli_style: InstallerCliStyle::Kit,
            min_version: catalog_floor_for("nosos"),
            close_flag_since: close_flag_since_for("nosos"),
        },
        AppSpec {
            id: AppId::Jadawel,
            name_en: "Jadawel".into(),
            name_ar: "جداول".into(),
            desc_en: "Right-to-left spreadsheets with Umm al-Qura dates".into(),
            desc_ar: "جداول تبدأ من اليمين وتفهم تواريخ أم القرى".into(),
            accent_hex: "#34d399".into(),
            feed_url:
                "https://github.com/Hamza-Labs-Core/Jadawel/releases/latest/download/release.json"
                    .into(),
            download_base_url: "https://github.com/Hamza-Labs-Core/Jadawel/releases/download"
                .into(),
            public_key_hex: "c8e033d20fcd6e970f4af43d296ac9afdf0cff42c196aca0972d08ca127aa9bc"
                .into(),
            allowed_hosts: gh(),
            expected_publisher: OFFICIAL_PUBLISHER.into(),
            paths: AppPaths::new("Jadawel", InstallLayout::Flat),
            #[cfg(any(windows, test))]
            registry_key: "HamzaLabs.Jadawel".into(),
            cli_style: InstallerCliStyle::Kit,
            min_version: catalog_floor_for("jadawel"),
            close_flag_since: close_flag_since_for("jadawel"),
        },
        AppSpec {
            id: AppId::Shara2e7,
            name_en: "Shara2e7".into(),
            name_ar: "شرائح".into(),
            desc_en: "Slide decks with speaker notes while presenting".into(),
            desc_ar: "عروض شرائح تُظهر ملاحظاتك أثناء التقديم".into(),
            accent_hex: "#fb923c".into(),
            feed_url:
                "https://github.com/Hamza-Labs-Core/Shara2e7/releases/latest/download/release.json"
                    .into(),
            download_base_url: "https://github.com/Hamza-Labs-Core/Shara2e7/releases/download"
                .into(),
            public_key_hex: "4270b7b73dc50a417c3b0dbec9c2c04ae5182ca0900a831fc344202195a72464"
                .into(),
            allowed_hosts: gh(),
            expected_publisher: OFFICIAL_PUBLISHER.into(),
            paths: AppPaths::new("Shara2e7", InstallLayout::Flat),
            #[cfg(any(windows, test))]
            registry_key: "HamzaLabs.Shara2e7".into(),
            cli_style: InstallerCliStyle::Kit,
            min_version: catalog_floor_for("shara2e7"),
            close_flag_since: close_flag_since_for("shara2e7"),
        },
        AppSpec {
            id: AppId::Rosoom,
            name_en: "Rosoom".into(),
            name_ar: "رسوم".into(),
            desc_en: "Creates and edits draw.io diagrams and flowcharts".into(),
            desc_ar: "إنشاء وتعديل مخططات draw.io".into(),
            accent_hex: "#22d3ee".into(),
            feed_url:
                "https://github.com/Hamza-Labs-Core/Rosoom/releases/latest/download/release.json"
                    .into(),
            download_base_url: "https://github.com/Hamza-Labs-Core/Rosoom/releases/download".into(),
            public_key_hex: "7c81a3923c8c837da1d1b7c94a1bbed2e2a97fb6e557da7fe0717cd95d35c345"
                .into(),
            allowed_hosts: gh(),
            expected_publisher: OFFICIAL_PUBLISHER.into(),
            paths: AppPaths::new("Rosoom", InstallLayout::Flat),
            #[cfg(any(windows, test))]
            registry_key: "HamzaLabs.Rosoom".into(),
            cli_style: InstallerCliStyle::Kit,
            min_version: catalog_floor_for("rosoom"),
            close_flag_since: close_flag_since_for("rosoom"),
        },
        AppSpec {
            id: AppId::Wathaeq,
            name_en: "Wathaeq".into(),
            name_ar: "وثائق".into(),
            desc_en: "Reads PDFs and searches Arabic text inside pages".into(),
            desc_ar: "قراءة PDF والبحث في النص العربي داخل الصفحات".into(),
            accent_hex: "#fb7185".into(),
            feed_url:
                "https://github.com/Hamza-Labs-Core/Wathaeq/releases/latest/download/release.json"
                    .into(),
            download_base_url: "https://github.com/Hamza-Labs-Core/Wathaeq/releases/download"
                .into(),
            public_key_hex: "b7ff5b5ef64168a0338436de7e5b97017e73e613df98d78c722ab3e2fa5988db"
                .into(),
            allowed_hosts: gh(),
            expected_publisher: OFFICIAL_PUBLISHER.into(),
            paths: AppPaths::new("Wathaeq", InstallLayout::Flat),
            #[cfg(any(windows, test))]
            registry_key: "HamzaLabs.Wathaeq".into(),
            cli_style: InstallerCliStyle::Kit,
            min_version: catalog_floor_for("wathaeq"),
            close_flag_since: close_flag_since_for("wathaeq"),
        },
    ]
}

/// Detected local installation status for one application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstalledState {
    NotInstalled,
    /// The executable exists, with its version from the marker file, the
    /// executable, or else the app's Installed apps entry. Released setups
    /// write only that entry, last, after the new files are in place.
    Installed(Version),
    /// Executable exists, but version could not be read from marker, exe, or registry.
    InstalledUnknownVersion,
}

/// Inspects local per-user install state (abstracted for safe isolated testing).
pub trait InstallInspector: Send + Sync {
    fn inspect(&self, app: &AppSpec) -> InstalledState;
    fn executable_path(&self, app: &AppSpec) -> Option<PathBuf>;
}

/// M2: Single shared on-disk + weak-registry version inspection helper delegating
/// directly to `maktab_kit::update::install_paths::AppPaths::read_installed_version_for`.
#[cfg(any(windows, test))]
pub fn inspect_dir_for(
    app: &AppSpec,
    dir: &Path,
    registry_version: Option<&str>,
    os: OsLayout,
) -> InstalledState {
    match app
        .paths
        .read_installed_version_for(dir, registry_version, os)
    {
        InstalledVersion::NotInstalled => InstalledState::NotInstalled,
        InstalledVersion::Known { version, .. } => InstalledState::Installed(version),
        InstalledVersion::Unknown => InstalledState::InstalledUnknownVersion,
    }
}

/// Inspects a Windows suite app installation directory via [`inspect_dir_for`]
/// (`MaktabSetup-windows-x64.exe` targets Windows `<App>.exe` / `current\<App>.exe`
/// on every host OS, including Linux/macOS CI tests).
#[cfg(any(windows, test))]
pub fn inspect_dir(app: &AppSpec, dir: &Path, registry_version: Option<&str>) -> InstalledState {
    inspect_dir_for(app, dir, registry_version, OsLayout::Windows)
}

/// Real per-user inspector reading `%LOCALAPPDATA%\Programs\...` and HKCU
/// Installed apps registry without ever modifying them.
pub struct SystemInspector;

impl InstallInspector for SystemInspector {
    fn inspect(&self, app: &AppSpec) -> InstalledState {
        let Ok(dir) = app.paths.destination() else {
            return InstalledState::NotInstalled;
        };
        #[cfg(unix)]
        {
            crate::unix::inspect_and_recover(app, &dir)
        }
        #[cfg(not(unix))]
        {
            let reg = crate::platform::read_installed_registry_version(&app.registry_key);
            inspect_dir(app, &dir, reg.as_deref())
        }
    }

    fn executable_path(&self, app: &AppSpec) -> Option<PathBuf> {
        let dir = app.paths.destination().ok()?;
        #[cfg(unix)]
        if !matches!(
            crate::unix::inspect(app, &dir),
            InstalledState::Installed(_)
        ) {
            return None;
        }
        let exe = app.paths.executable(&dir);
        exe.is_file().then_some(exe)
    }
}
