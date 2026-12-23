// SPDX-License-Identifier: MPL-2.0
//! Bilingual Arabic and English status states, error messages, and file trace
//! logging for the shared Maktab updater.

use std::{
    fmt,
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// Interface language used for user-facing update status and installer flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lang {
    /// Arabic (right-to-left).
    #[default]
    Ar,
    /// English (left-to-right).
    En,
}

impl Lang {
    /// BCP 47 language code (`"ar"` or `"en"`).
    pub const fn code(self) -> &'static str {
        match self {
            Lang::Ar => "ar",
            Lang::En => "en",
        }
    }

    /// Whether this language renders right-to-left.
    pub const fn is_rtl(self) -> bool {
        matches!(self, Lang::Ar)
    }

    /// Maps `Tokens.rtl` (`true` for Arabic, `false` for English) to [`Lang`].
    pub const fn from_rtl(rtl: bool) -> Self {
        if rtl { Lang::Ar } else { Lang::En }
    }

    /// The `--lang=<code >` flag accepted by `maktab-setup`.
    pub const fn setup_flag(self) -> &'static str {
        match self {
            Lang::Ar => "--lang=ar",
            Lang::En => "--lang=en",
        }
    }
}

/// Lifecycle state of the updater, mirroring Bareed's `StatusState`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum StatusState {
    /// Nothing to report yet.
    #[default]
    Idle,
    /// Fetching and verifying the signed release feed.
    Checking,
    /// Downloading and verifying the update file.
    Downloading,
    /// The installed version is already up to date.
    Latest,
    /// A newer signed version has been verified and is ready to install.
    Available(String),
    /// Background download reached its metered data share and waits for the user.
    Paused,
    /// The app asked the user to finish saving before updating.
    Blocked,
    /// Waiting for `n` background tasks before restarting to install.
    Waiting(usize),
    /// Closing the app so setup can replace the installation.
    Closing,
    /// Setup failed or the app could not relaunch after updating.
    RelaunchFailed,
    /// Checking, downloading, or starting setup failed with a localized reason.
    Failed(String),
}

/// Formats `state` in English using `app_name`.
pub fn format_status_en(state: &StatusState, app_name: &str) -> String {
    match state {
        StatusState::Idle => String::new(),
        StatusState::Checking => "Checking for updates…".to_owned(),
        StatusState::Downloading => "Downloading and verifying setup…".to_owned(),
        StatusState::Latest => "You have the latest version.".to_owned(),
        StatusState::Available(v) => format!("{app_name} {v} is available."),
        StatusState::Paused => {
            "An update is ready to download. Choose Check for updates to get it.".to_owned()
        }
        StatusState::Blocked => "Finish saving before updating.".to_owned(),
        StatusState::Waiting(0) => "No background tasks remaining.".to_owned(),
        StatusState::Waiting(1) => "Waiting for 1 background task.".to_owned(),
        StatusState::Waiting(n) => format!("Waiting for {n} background tasks."),
        StatusState::Closing => format!("Closing {app_name} to finish the update…"),
        StatusState::RelaunchFailed => "Setup failed. Check for updates to retry.".to_owned(),
        StatusState::Failed(reason) => {
            if reason.is_empty() {
                "Update failed.".to_owned()
            } else {
                format!("Update failed. {reason}")
            }
        }
    }
}

/// Formats `state` in Arabic using `app_name_ar`.
pub fn format_status_ar(state: &StatusState, app_name_ar: &str) -> String {
    const WAITING_TASKS_AR: crate::plural::ArabicForms<'static> = crate::plural::ArabicForms {
        zero: "لا توجد مهام في الخلفية.",
        one: "بانتظار اكتمال مهمة واحدة في الخلفية.",
        two: "بانتظار اكتمال مهمتين في الخلفية.",
        few: "بانتظار اكتمال {n} مهام في الخلفية.",
        many: "بانتظار اكتمال {n} مهمة في الخلفية.",
        other: "بانتظار اكتمال {n} مهمة في الخلفية.",
    };
    match state {
        StatusState::Idle => String::new(),
        StatusState::Checking => "جارٍ التحقق من وجود تحديثات…".to_owned(),
        StatusState::Downloading => "جارٍ تنزيل المثبّت والتحقق منه…".to_owned(),
        StatusState::Latest => "لديك أحدث إصدار.".to_owned(),
        StatusState::Available(v) => format!("الإصدار {v} من «{app_name_ar}» متاح الآن."),
        StatusState::Paused => {
            "يوجد تحديث جاهز للتنزيل. اختر «التحقق من وجود تحديثات» للحصول عليه.".to_owned()
        }
        StatusState::Blocked => "أكمل الحفظ قبل التحديث.".to_owned(),
        StatusState::Waiting(n) => WAITING_TASKS_AR.format(*n as u64),
        StatusState::Closing => format!("جارٍ إغلاق «{app_name_ar}» لإتمام التحديث…"),
        StatusState::RelaunchFailed => {
            "فشل التثبيت. تحقق من وجود تحديثات لإعادة المحاولة.".to_owned()
        }
        StatusState::Failed(reason) => {
            if reason.is_empty() {
                "فشل التحديث.".to_owned()
            } else {
                format!("فشل التحديث. {reason}")
            }
        }
    }
}

/// Formats `state` in `lang` using the matching English or Arabic app name.
pub fn format_status(state: &StatusState, lang: Lang, app_name: &str, app_name_ar: &str) -> String {
    match lang {
        Lang::En => format_status_en(state, app_name),
        Lang::Ar => format_status_ar(state, app_name_ar),
    }
}

/// Structured updater error with plain-language English and Arabic messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateError {
    /// The feed or download URL is malformed, not HTTPS, or uses credentials.
    InvalidUrl(String),
    /// A URL or redirect pointed to a private/local address.
    PrivateAddress(String),
    /// A download URL or redirect pointed to a host outside the allowlist.
    DisallowedHost(String),
    /// Too many HTTP redirects were encountered.
    TooManyRedirects,
    /// The server could not be reached or the connection broke off.
    Network(String),
    /// The server returned an unexpected HTTP status code.
    HttpStatus(u16),
    /// The release feed exceeded the configured maximum byte size.
    FeedTooLarge,
    /// The feed JSON envelope or manifest could not be parsed.
    MalformedFeed(String),
    /// Hex encoding or signature length was invalid.
    MalformedSignature,
    /// The Ed25519 signature over the release manifest was invalid.
    InvalidSignature,
    /// The version string was not valid semver or included build metadata.
    InvalidVersion(String),
    /// The release manifest had no asset for the current platform.
    NoBuildForPlatform(String),
    /// The signed asset size was zero or exceeded the configured ceiling.
    InvalidAssetSize(u64),
    /// The release publication timestamp was missing or zero.
    MissingPublishedTime,
    /// The release publication timestamp was older than the floor or watermark.
    OutdatedRelease,
    /// The downloaded bytes exceeded the signed size or failed SHA-256 verification.
    ChecksumMismatch,
    /// Background download reached its metered data cap and paused.
    BackgroundPaused,
    /// The check or download was cancelled before completion.
    Cancelled,
    /// Windows Authenticode signature verification failed.
    AuthenticodeFailed(String),
    /// An archive contained an unsafe path, escaping symlink, or exceeded the size cap.
    UnsafeArchive(String),
    /// A local path or file failed symlink / permission checks.
    UnsafePath(String),
    /// No download URL could be determined for the verified asset.
    MissingDownloadUrl,
    /// Launching or running the installer failed.
    LaunchFailed(String),
    /// A filesystem or environment operation failed.
    Io(String),
}

impl UpdateError {
    /// Returns a plain-language message in `lang` without technical jargon.
    pub fn message(&self, lang: Lang) -> String {
        match (self, lang) {
            (UpdateError::InvalidUrl(_), Lang::En) => "Invalid update address.".to_owned(),
            (UpdateError::InvalidUrl(_), Lang::Ar) => "عنوان التحديث غير صالح.".to_owned(),

            (UpdateError::PrivateAddress(_), Lang::En) => {
                "The update address points to a local network.".to_owned()
            }
            (UpdateError::PrivateAddress(_), Lang::Ar) => {
                "يشير عنوان التحديث إلى شبكة محلية.".to_owned()
            }

            (UpdateError::DisallowedHost(_), Lang::En) => {
                "The update download source is not trusted.".to_owned()
            }
            (UpdateError::DisallowedHost(_), Lang::Ar) => {
                "مصدر تنزيل التحديث غير موثوق.".to_owned()
            }

            (UpdateError::TooManyRedirects, Lang::En) => {
                "The update server redirected too many times.".to_owned()
            }
            (UpdateError::TooManyRedirects, Lang::Ar) => {
                "أعاد خادم التحديثات التوجيه مرات كثيرة.".to_owned()
            }

            (UpdateError::Network(_), Lang::En) => "Could not reach the update server.".to_owned(),
            (UpdateError::Network(_), Lang::Ar) => "تعذّر الوصول إلى خادم التحديثات.".to_owned(),

            (UpdateError::HttpStatus(code), Lang::En) => {
                format!("The update server returned status {code}.")
            }
            (UpdateError::HttpStatus(code), Lang::Ar) => {
                format!("أعاد خادم التحديثات رمز الحالة {code}.")
            }

            (UpdateError::FeedTooLarge, Lang::En) => "Release information too large.".to_owned(),
            (UpdateError::FeedTooLarge, Lang::Ar) => "معلومات الإصدار كبيرة جدًا.".to_owned(),

            (UpdateError::MalformedFeed(_), Lang::En) => {
                "Release information could not be read.".to_owned()
            }
            (UpdateError::MalformedFeed(_), Lang::Ar) => "تعذّرت قراءة معلومات الإصدار.".to_owned(),

            (UpdateError::MalformedSignature, Lang::En) => {
                "Malformed release signature.".to_owned()
            }
            (UpdateError::MalformedSignature, Lang::Ar) => "توقيع الإصدار غير صالح.".to_owned(),

            (UpdateError::InvalidSignature, Lang::En) => "Release signature rejected.".to_owned(),
            (UpdateError::InvalidSignature, Lang::Ar) => "رُفض توقيع الإصدار.".to_owned(),

            (UpdateError::InvalidVersion(_), Lang::En) => "Invalid release version.".to_owned(),
            (UpdateError::InvalidVersion(_), Lang::Ar) => "رقم الإصدار غير صالح.".to_owned(),

            (UpdateError::NoBuildForPlatform(_), Lang::En) => {
                "No build for this platform.".to_owned()
            }
            (UpdateError::NoBuildForPlatform(_), Lang::Ar) => {
                "لا يتوفر إصدار لهذه المنصة.".to_owned()
            }

            (UpdateError::InvalidAssetSize(_), Lang::En) => "Invalid installer size.".to_owned(),
            (UpdateError::InvalidAssetSize(_), Lang::Ar) => "حجم المثبّت غير صالح.".to_owned(),

            (UpdateError::MissingPublishedTime, Lang::En) => {
                "Missing release publication time.".to_owned()
            }
            (UpdateError::MissingPublishedTime, Lang::Ar) => "وقت نشر الإصدار مفقود.".to_owned(),

            (UpdateError::OutdatedRelease, Lang::En) => "Outdated release information.".to_owned(),
            (UpdateError::OutdatedRelease, Lang::Ar) => "معلومات الإصدار قديمة.".to_owned(),

            (UpdateError::ChecksumMismatch, Lang::En) => {
                "Installer verification failed.".to_owned()
            }
            (UpdateError::ChecksumMismatch, Lang::Ar) => "فشل التحقق من المثبّت.".to_owned(),

            (UpdateError::BackgroundPaused, Lang::En) => {
                "An update is ready to download. Choose Check for updates to get it.".to_owned()
            }
            (UpdateError::BackgroundPaused, Lang::Ar) => {
                "يوجد تحديث جاهز للتنزيل. اختر «التحقق من وجود تحديثات» للحصول عليه.".to_owned()
            }

            (UpdateError::Cancelled, Lang::En) => "Update check was cancelled.".to_owned(),
            (UpdateError::Cancelled, Lang::Ar) => "أُلغي التحقق من التحديث.".to_owned(),

            (UpdateError::AuthenticodeFailed(_), Lang::En) => {
                "Installer digital signature could not be verified.".to_owned()
            }
            (UpdateError::AuthenticodeFailed(_), Lang::Ar) => {
                "تعذّر التحقق من التوقيع الرقمي للمثبّت.".to_owned()
            }

            (UpdateError::UnsafeArchive(_), Lang::En) => {
                "The update archive could not be unpacked safely.".to_owned()
            }
            (UpdateError::UnsafeArchive(_), Lang::Ar) => "تعذّر فك حزمة التحديث بأمان.".to_owned(),

            (UpdateError::UnsafePath(_), Lang::En) => {
                "Unsafe update folder or file permissions.".to_owned()
            }
            (UpdateError::UnsafePath(_), Lang::Ar) => {
                "مجلد التحديث أو أذونات الملف غير آمنة.".to_owned()
            }

            (UpdateError::MissingDownloadUrl, Lang::En) => {
                "No download address is configured for this update.".to_owned()
            }
            (UpdateError::MissingDownloadUrl, Lang::Ar) => {
                "لم يُضبط عنوان تنزيل لهذا التحديث.".to_owned()
            }

            (UpdateError::LaunchFailed(_), Lang::En) => {
                "Setup failed. Check for updates to retry.".to_owned()
            }
            (UpdateError::LaunchFailed(_), Lang::Ar) => {
                "فشل التثبيت. تحقق من وجود تحديثات لإعادة المحاولة.".to_owned()
            }

            (UpdateError::Io(_), Lang::En) => {
                "Could not save the update on this device.".to_owned()
            }
            (UpdateError::Io(_), Lang::Ar) => "تعذّر حفظ التحديث على هذا الجهاز.".to_owned(),
        }
    }
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message(Lang::En))
    }
}

impl std::error::Error for UpdateError {}

impl From<std::io::Error> for UpdateError {
    fn from(e: std::io::Error) -> Self {
        UpdateError::Io(e.to_string())
    }
}

/// Appends one sanitized diagnostic line to `path` (if configured) and emits a
/// `tracing` event. Failures to write the log never abort an update.
pub(crate) fn log_event(log_file: Option<&Path>, level: &str, event: &str, detail: &str) {
    match level {
        "ERROR" => tracing::error!(event, detail, "maktab_kit::update"),
        "WARN" => tracing::warn!(event, detail, "maktab_kit::update"),
        "DEBUG" => tracing::debug!(event, detail, "maktab_kit::update"),
        _ => tracing::info!(event, detail, "maktab_kit::update"),
    }
    let Some(path) = log_file else {
        return;
    };
    #[cfg(unix)]
    if let Err(error) = super::fs_ops::pin_parents(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let clean_detail: String = detail
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(512)
        .collect();
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    if let Ok(mut file) = opts.open(path) {
        let _ = writeln!(file, "{ts} [{level}] {event}: {clean_detail}");
    }
}
