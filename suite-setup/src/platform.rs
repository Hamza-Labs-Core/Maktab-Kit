// SPDX-License-Identifier: MPL-2.0
//! Platform helpers for `maktab-suite-setup`: Windows dark/light theme,
//! UI language, DLL search hardening, HKCU uninstall registry reading,
//! frameless window dragging & centering, and safe working directory selection.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

/// Z6: Single-instance per-user guard.
///
/// On Windows, uses one named kernel mutex in the user's logon session
/// (`Local\MaktabSetup-SingleInstance`) with NO fallback to a second path so
/// two copies for the same user can never hold different locks.
/// On non-Windows (and path-based unit tests), holds an OS file lock at one
/// deterministic per-user path with no fallback.
pub struct SingleInstanceLock {
    #[cfg(windows)]
    mutex_handle: Option<*mut core::ffi::c_void>,
    file: Option<fs::File>,
}

// SAFETY: The kernel mutex handle / file descriptor is owned exclusively by
// `SingleInstanceLock` and only closed on Drop.
unsafe impl Send for SingleInstanceLock {}
unsafe impl Sync for SingleInstanceLock {}

impl Drop for SingleInstanceLock {
    fn drop(&mut self) {
        if let Some(ref f) = self.file {
            let _ = f.unlock();
        }
        #[cfg(windows)]
        if let Some(handle) = self.mutex_handle.take() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(handle);
            }
        }
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(
        lp_mutex_attributes: *const core::ffi::c_void,
        b_initial_owner: i32,
        lp_name: *const u16,
    ) -> *mut core::ffi::c_void;
}

#[cfg(windows)]
#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteW(
        hwnd: *mut core::ffi::c_void,
        lp_operation: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show_cmd: i32,
    ) -> isize;
}

impl SingleInstanceLock {
    /// Acquires the one canonical per-user single-instance lock for this user
    /// session (named `Local\MaktabSetup-SingleInstance` mutex on Windows; one
    /// fixed file lock on non-Windows). Never falls back to a second location.
    pub fn acquire_for_user() -> std::io::Result<Option<Self>> {
        #[cfg(windows)]
        {
            Self::acquire_named_mutex(r"Local\MaktabSetup-SingleInstance")
        }
        #[cfg(not(windows))]
        {
            Self::try_acquire(&Self::default_path())
        }
    }

    /// Acquires a named Windows kernel mutex in the user's `Local\` session.
    /// Returns `Ok(None)` if the mutex already exists (another instance holds it).
    #[cfg(windows)]
    pub fn acquire_named_mutex(name: &str) -> std::io::Result<Option<Self>> {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(Self {
            mutex_handle: Some(handle),
            file: None,
        }))
    }

    /// Attempts to acquire an exclusive file lock at `path` (used on non-Windows
    /// and in cross-platform unit tests). Never unlinks the lock file on drop.
    #[cfg(any(not(windows), test))]
    pub fn try_acquire(path: &Path) -> std::io::Result<Option<Self>> {
        #[cfg(unix)]
        let path = &maktab_kit::update::fs_ops::resolve_user_path(path);
        if let Some(parent) = path.parent() {
            #[cfg(unix)]
            crate::unix::ensure_dir(parent)?;
            #[cfg(windows)]
            fs::create_dir_all(parent)?;
        }
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .mode(0o600);
        }
        let file = options
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                #[cfg(windows)]
                mutex_handle: None,
                file: Some(file),
            })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    /// Deterministic per-user lock path on non-Windows.
    #[cfg(not(windows))]
    pub fn default_path() -> PathBuf {
        std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("MaktabSetup")
            .join("instance.lock")
    }
}

/// Z9: Per-user root folder for Maktab Setup feed watermarks (stores the
/// newest verified `published` timestamp seen per app).
pub fn default_watermark_root() -> PathBuf {
    let root = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_DATA_HOME"))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share").into()))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("MaktabSetup")
        .join("watermarks");
    #[cfg(unix)]
    let root = maktab_kit::update::fs_ops::resolve_user_path(&root);
    root
}

/// Z7/M1: Marker lock file held inside an active `maktab-suite-stage-<16hex>` folder.
pub const STAGE_LOCK_FILE: &str = ".maktab-stage.lock";

/// M1: Ownership marker written inside every staging directory created by
/// Maktab Setup so startup cleanup never touches unrelated folders matching
/// the prefix (such as `maktab-suite-stage-backup`).
pub const STAGE_MARKER_FILE: &str = ".maktab-suite-stage-owner";

/// M1: Exact fixed contents of [`STAGE_MARKER_FILE`].
pub const STAGE_MARKER_CONTENT: &str = "maktab-suite-setup-staging-v1\n";

/// M1: Exact staging directory prefix (`maktab-suite-stage-<16 lowercase hex>`).
pub const STAGE_DIR_PREFIX: &str = "maktab-suite-stage-";

/// M1: Returns `true` iff `name` matches our exact generated staging folder
/// format: `maktab-suite-stage-` followed by exactly 16 lowercase hex digits.
pub fn is_generated_stage_dir_name(name: &str) -> bool {
    name.strip_prefix(STAGE_DIR_PREFIX).is_some_and(|suffix| {
        suffix.len() == 16
            && suffix
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Generates a unique `maktab-suite-stage-<16 lowercase hex>` folder name.
pub fn generate_stage_dir_name(counter: u64) -> String {
    use sha2::{Digest, Sha256};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let mut h = Sha256::new();
    h.update(std::process::id().to_le_bytes());
    h.update(nanos.to_le_bytes());
    h.update(counter.to_le_bytes());
    let digest = h.finalize();
    let mut hex = String::with_capacity(STAGE_DIR_PREFIX.len() + 16);
    hex.push_str(STAGE_DIR_PREFIX);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Writes [`STAGE_MARKER_CONTENT`] to an arbitrary writer (used by staging
/// creation and by the disk-full writer-injection test).
pub fn write_stage_marker_to<W: std::io::Write>(writer: &mut W) -> std::io::Result<()> {
    writer.write_all(STAGE_MARKER_CONTENT.as_bytes())?;
    writer.flush()
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    let reparse = {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    };
    #[cfg(not(windows))]
    let reparse = false;
    meta.file_type().is_symlink() || reparse
}

/// A filename alone never identifies a download. The updater checks the
/// record, digest and publisher before deleting completed Windows transfers.
/// Partial downloads and unrecognized files survive this step; the proof for
/// those is in [`crate::stage`].
pub fn cleanup_app_stage_dir(app_stage: &Path) {
    use maktab_kit::update::{fs_ops, install_paths::plain};
    let Ok(_pins) = fs_ops::pin_parents(app_stage) else {
        return;
    };
    if !plain(app_stage, true) {
        return;
    }
    let Some(slug) = app_stage.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    let Some(name) = [
        "Bareed", "Nosos", "Jadawel", "Wathaeq", "Rosoom", "Shara2e7",
    ]
    .into_iter()
    .find(|n| n.eq_ignore_ascii_case(slug)) else {
        return;
    };
    maktab_kit::update::forget_partial(app_stage, name, "windows-x64");
    #[cfg(unix)]
    maktab_kit::update::forget_partial(app_stage, name, crate::source::SUITE_TARGET);
    let _ = fs_ops::remove_dir(app_stage);
}

/// Removes our own control files, each by its exact content, then the empty
/// folder. `note` is the download note, if any, with the digest it was read with.
pub(crate) fn remove_stage_controls(
    path: &Path,
    note: Option<(PathBuf, [u8; 32])>,
    lock: fs::File,
) -> bool {
    use maktab_kit::update::{fs_ops, owned_tree::sha256_bytes};
    if note.is_some_and(|(note, digest)| fs_ops::remove_verified(&note, digest).is_err()) {
        return false;
    }
    if fs_ops::remove_verified(
        &path.join(STAGE_MARKER_FILE),
        sha256_bytes(STAGE_MARKER_CONTENT.as_bytes()),
    )
    .is_err()
    {
        return false;
    }
    let _ = lock.unlock();
    drop(lock);
    fs_ops::remove_verified(&path.join(STAGE_LOCK_FILE), sha256_bytes(b"")).is_ok()
        && fs_ops::remove_dir(path).is_ok()
}

fn has_valid_stage_marker(dir: &Path) -> bool {
    let marker_path = dir.join(STAGE_MARKER_FILE);
    let Ok(meta) = fs::symlink_metadata(&marker_path) else {
        return false;
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() || meta.len() > 64 {
        return false;
    }
    fs::read_to_string(&marker_path).is_ok_and(|content| content == STAGE_MARKER_CONTENT)
}

/// Z7/M1: Cleans up stale `maktab-suite-stage-<16hex>` folders left in
/// `temp_root` after a crash or power loss.
///
/// Strict safety rules:
/// - Matches ONLY the exact generated name format `maktab-suite-stage-<16hex>`.
/// - Never follows symlinks or directory junctions.
/// - Requires a valid ownership marker ([`STAGE_MARKER_FILE`]) with exact
///   content [`STAGE_MARKER_CONTENT`].
/// - Requires opening [`STAGE_LOCK_FILE`] and holding its exclusive OS lock
///   THROUGH cleanup (skips whenever the lock file is missing, unreadable,
///   symlinked, or locked by another process).
/// - Deletes ONLY downloads that [`crate::stage`] can prove are ours, then
///   removes empty directories — NO recursive delete.
pub fn cleanup_stale_staging_dirs(temp_root: &Path, stop: &AtomicBool) -> usize {
    #[cfg(unix)]
    let temp_root = &maktab_kit::update::fs_ops::resolve_user_path(temp_root);
    #[cfg(unix)]
    if maktab_kit::update::fs_ops::pin_parents(&temp_root.join(STAGE_LOCK_FILE)).is_err() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(temp_root) else {
        return 0;
    };
    // Listed first, so folders of downloads that start meanwhile are left out.
    let left: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| is_generated_stage_dir_name(&entry.file_name().to_string_lossy()))
        .map(|entry| entry.path())
        .collect();
    let mut removed = 0usize;
    for path in left {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_symlink_or_reparse(&meta) || !meta.is_dir() {
            continue;
        }
        if !has_valid_stage_marker(&path) {
            continue;
        }
        let lock_path = path.join(STAGE_LOCK_FILE);
        let Ok(lock_meta) = fs::symlink_metadata(&lock_path) else {
            continue;
        };
        if is_symlink_or_reparse(&lock_meta) || !lock_meta.is_file() {
            continue;
        }
        let Ok(lock_file) = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        else {
            // If opening the lock fails, skip — NEVER delete!
            continue;
        };
        if lock_file.try_lock().is_err() {
            // Actively held by another running instance — skip!
            continue;
        }

        // The lock is held through the whole cleanup.
        if crate::stage::clean(&path, lock_file) {
            removed += 1;
        }
    }
    removed
}

/// Cleans folders of earlier runs without holding up this one.
pub struct BackgroundCleanup {
    stop: Arc<AtomicBool>,
    done: mpsc::Receiver<()>,
}

impl BackgroundCleanup {
    pub fn start(temp_root: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, done) = mpsc::channel();
        let stopped = Arc::clone(&stop);
        std::thread::spawn(move || {
            cleanup_stale_staging_dirs(&temp_root, &stopped);
            let _ = tx.send(());
        });
        Self { stop, done }
    }
}

impl Drop for BackgroundCleanup {
    /// Finishes the folder at hand if that is quick. The next start does the rest.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.done.recv_timeout(Duration::from_millis(200));
    }
}

/// Z8: Opens the official HTTPS Maktab Setup download URL in the user's browser.
pub fn open_official_download_page(url: &str) {
    if !url.starts_with("https://") {
        return;
    }
    #[cfg(windows)]
    {
        let op: Vec<u16> = "open".encode_utf16().chain([0]).collect();
        let target: Vec<u16> = url.encode_utf16().chain([0]).collect();
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1, // SW_SHOWNORMAL
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// Attempts to bring an existing Maktab Setup window to the foreground on Windows.
/// Returns `true` if a matching window was found and activated.
pub fn focus_existing_window() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            FindWindowW, SW_RESTORE, SetForegroundWindow, ShowWindow,
        };
        for title in ["Maktab Setup", "إعداد مكتب"] {
            let wide: Vec<u16> = title.encode_utf16().chain([0]).collect();
            let hwnd = unsafe { FindWindowW(std::ptr::null(), wide.as_ptr()) };
            if !hwnd.is_null() {
                unsafe {
                    ShowWindow(hwnd, SW_RESTORE);
                    SetForegroundWindow(hwnd);
                }
                return true;
            }
        }
        false
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Lets a program we started bring its window, or the one already open, to the
/// front. Windows allows that only to the program the person just used.
#[cfg(windows)]
pub fn let_come_forward(pid: u32) {
    // SAFETY: no pointers are passed.
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid) };
}

/// Whether the process shows a window.
#[cfg(windows)]
pub fn has_window(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM},
        UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible},
    };
    struct Search {
        pid: u32,
        found: bool,
    }
    unsafe extern "system" fn look(hwnd: HWND, search: LPARAM) -> i32 {
        // SAFETY: `search` is the live `Search` below, used by this thread only.
        let search = unsafe { &mut *(search as *mut Search) };
        let mut pid = 0;
        // SAFETY: `pid` is writable; a window that is gone only fails.
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        search.found = pid == search.pid && unsafe { IsWindowVisible(hwnd) } != 0;
        i32::from(!search.found)
    }
    let mut search = Search { pid, found: false };
    // SAFETY: `search` outlives the call, which returns when all are seen.
    unsafe { EnumWindows(Some(look), &raw mut search as LPARAM) };
    search.found
}

/// Shows a native message box explaining that Maktab Setup is already running.
pub fn notify_already_running(rtl: bool) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONINFORMATION, MB_OK, MB_RIGHT, MB_RTLREADING, MessageBoxW,
        };
        let (title, body) = if rtl {
            (
                "إعداد مكتب",
                "إعداد مكتب قيد التشغيل بالفعل. يرجى إكمال النسخة المفتوحة أو إغلاقها أولاً.",
            )
        } else {
            (
                "Maktab Setup",
                "Maktab Setup is already running. Finish or close the open window first.",
            )
        };
        let title_w: Vec<u16> = title.encode_utf16().chain([0]).collect();
        let body_w: Vec<u16> = body.encode_utf16().chain([0]).collect();
        let flags = MB_OK | MB_ICONINFORMATION | if rtl { MB_RTLREADING | MB_RIGHT } else { 0 };
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                body_w.as_ptr(),
                title_w.as_ptr(),
                flags,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = rtl;
        eprintln!("Maktab Setup is already running.");
    }
}

/// Restricts Windows DLL search to `System32` so downloaded copies never load
/// untrusted DLLs from the user's Downloads folder.
pub fn restrict_dll_search() {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::LibraryLoader::SetDefaultDllDirectories(
            windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
    }
}

/// Returns `true` when the OS UI language is Arabic.
pub fn system_arabic() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
        unsafe { (GetUserDefaultUILanguage() & 0x03ff) == 0x01 }
    }
    #[cfg(not(windows))]
    {
        std::env::var("LANG").is_ok_and(|l| l.starts_with("ar"))
    }
}

/// Returns `true` when the OS app theme is dark.
pub fn system_dark() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_DWORD, RegCloseKey, RegGetValueW,
            RegOpenKeyExW,
        };
        let subkey: Vec<u16> = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"
            .encode_utf16()
            .chain([0])
            .collect();
        let value_name: Vec<u16> = "AppsUseLightTheme".encode_utf16().chain([0]).collect();
        let mut hkey: HKEY = std::ptr::null_mut();
        let opened =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
        if opened != 0 {
            return false;
        }
        let mut data: u32 = 1;
        let mut size = size_of::<u32>() as u32;
        let rc = unsafe {
            RegGetValueW(
                hkey,
                std::ptr::null(),
                value_name.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&raw mut data).cast(),
                &mut size,
            )
        };
        unsafe { RegCloseKey(hkey) };
        rc == 0 && data == 0
    }
    #[cfg(unix)]
    {
        #[cfg(target_os = "macos")]
        let probe = std::process::Command::new("/usr/bin/defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output();
        #[cfg(target_os = "linux")]
        let probe = std::process::Command::new("/usr/bin/gsettings")
            .args(["get", "org.gnome.desktop.interface", "color-scheme"])
            .output();
        probe.is_ok_and(|out| {
            out.status.success()
                && String::from_utf8_lossy(&out.stdout)
                    .to_lowercase()
                    .contains("dark")
        })
    }
}

/// Reads `DisplayVersion` from HKCU Installed apps (`Software\Microsoft\Windows\CurrentVersion\Uninstall\<key>`),
/// respecting `MAKTAB_SETUP_TEST_REGISTRY_ROOT` / `BAREED_TEST_REGISTRY_ROOT` if set in CI.
#[cfg(windows)]
pub fn read_installed_registry_version(registry_key: &str) -> Option<String> {
    use maktab_kit::update::uninstall::{Scope, Value, registry};
    let parent = Scope::system().registry?;
    match registry::read(&parent, registry_key, "DisplayVersion")? {
        Value::Text(v) if !v.trim().is_empty() => Some(v.trim().to_owned()),
        _ => None,
    }
}

/// Initiates native window dragging for the frameless title bar.
pub fn drag_window(window: &slint::Window) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::UI::{
            Input::KeyboardAndMouse::ReleaseCapture,
            WindowsAndMessaging::{
                GetMessagePos, HTCAPTION, PostMessageW, WM_LBUTTONUP, WM_NCLBUTTONDOWN,
            },
        };
        let binding = window.window_handle();
        let Ok(handle) = binding.window_handle() else {
            return;
        };
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return;
        };
        let hwnd = handle.hwnd.get() as _;
        unsafe {
            let pos = GetMessagePos() as isize;
            PostMessageW(hwnd, WM_LBUTTONUP, 0, 0);
            ReleaseCapture();
            PostMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as usize, pos);
        }
    }
    #[cfg(not(windows))]
    {
        use slint::winit_030::WinitWindowAccessor;
        window.with_winit_window(|w| {
            let _ = w.drag_window();
        });
    }
}

/// Computes a clamped logical `(width, height)` that fits inside a monitor work
/// area of `(work_w, work_h)` logical pixels while NEVER exceeding the
/// available work area even on very small displays (letting the app list scroll).
#[cfg(any(windows, test))]
pub fn clamp_to_work_area(desired_w: f32, desired_h: f32, work_w: f32, work_h: f32) -> (f32, f32) {
    let work_w = work_w.max(1.0);
    let work_h = work_h.max(1.0);
    let margin = 16.0;
    let avail_w = if work_w > margin {
        (work_w - margin).min(work_w)
    } else {
        work_w
    };
    let avail_h = if work_h > margin {
        (work_h - margin).min(work_h)
    } else {
        work_h
    };
    let w = desired_w.min(avail_w).floor().min(work_w);
    let h = desired_h.min(avail_h).floor().min(work_h);
    (w.max(1.0), h.max(1.0))
}

/// Fits the window to the current monitor work area and centers it.
pub fn fit_and_center_window(window: &slint::Window, logical_w: f32, logical_h: f32) -> (f32, f32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::POINT,
            Graphics::Gdi::{
                GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
            },
            UI::{
                HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
                WindowsAndMessaging::GetCursorPos,
            },
        };
        unsafe {
            let mut cursor = POINT { x: 0, y: 0 };
            GetCursorPos(&mut cursor);
            let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTOPRIMARY);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return (logical_w, logical_h);
            }
            let (mut dpi, mut unused) = (96u32, 96u32);
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut unused) != 0 {
                dpi = 96;
            }
            let scale = dpi as f32 / 96.0;
            let work = info.rcWork;
            let work_w_logical = (work.right - work.left) as f32 / scale;
            let work_h_logical = (work.bottom - work.top) as f32 / scale;
            let (fit_w, fit_h) =
                clamp_to_work_area(logical_w, logical_h, work_w_logical, work_h_logical);
            let phys_w = (fit_w * scale).round() as u32;
            let phys_h = (fit_h * scale).round() as u32;
            window.set_size(slint::PhysicalSize::new(phys_w, phys_h));
            let x = work.left + (work.right - work.left - phys_w as i32).max(0) / 2;
            let y = work.top + (work.bottom - work.top - phys_h as i32).max(0) / 2;
            window.set_position(slint::PhysicalPosition::new(x, y));
            (fit_w, fit_h)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        (logical_w, logical_h)
    }
}

/// Free bytes this user may still write on the disk that holds `path`.
#[cfg(windows)]
pub fn available_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: `wide` ends in NUL and `free` is writable for the whole call.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

/// Free bytes this user may still write on the disk that holds `path`.
#[cfg(unix)]
pub fn available_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` ends in NUL, and `statvfs` fills `stats` when it returns 0.
    let stats = unsafe {
        if libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) != 0 {
            return None;
        }
        stats.assume_init()
    };
    // The field widths differ between Linux and macOS.
    #[allow(clippy::unnecessary_cast)]
    let free = (stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64);
    Some(free)
}

/// Whether both paths, which may not exist yet, are on the same disk.
#[cfg(windows)]
pub fn same_volume(a: &Path, b: &Path) -> bool {
    use std::path::{Component, Prefix};
    let drive = |p: &Path| match p.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => Some(d.to_ascii_uppercase()),
            _ => None,
        },
        _ => None,
    };
    drive(a).is_some_and(|d| Some(d) == drive(b))
}

/// Whether both paths, which may not exist yet, are on the same disk.
#[cfg(unix)]
pub fn same_volume(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let device = |p: &Path| {
        p.ancestors()
            .find_map(|dir| fs::metadata(dir).ok())
            .map(|m| m.dev())
    };
    device(a).is_some_and(|d| Some(d) == device(b))
}

/// The drive letter of the disk that holds `path`.
#[cfg(windows)]
pub fn disk_name(path: &Path) -> String {
    use std::path::{Component, Prefix};
    if let Some(Component::Prefix(prefix)) = path.components().next()
        && let Prefix::Disk(d) | Prefix::VerbatimDisk(d) = prefix.kind()
    {
        return char::from(d.to_ascii_uppercase()).to_string();
    }
    path.display().to_string()
}

/// The folder where the disk that holds `path` is mounted.
#[cfg(unix)]
pub fn disk_name(path: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let device = |p: &Path| fs::metadata(p).ok().map(|m| m.dev());
    let own = device(&path);
    path.ancestors()
        .take_while(|p| device(p) == own)
        .last()
        .unwrap_or(&path)
        .display()
        .to_string()
}

/// Picks a safe working directory outside `avoid_dir` before spawning an app.
pub fn safe_working_dir(avoid_dir: &Path) -> PathBuf {
    let candidates = [
        std::env::var_os("USERPROFILE").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
        Some(std::env::temp_dir()),
    ];
    for candidate in candidates.into_iter().flatten() {
        if candidate.is_dir() && !candidate.starts_with(avoid_dir) {
            return candidate;
        }
    }
    std::env::temp_dir()
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[test]
    fn single_instance_file_lock_unlocks_on_drop_even_with_duplicate_fd() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("instance.lock");
        let first = SingleInstanceLock::try_acquire(&path).unwrap().unwrap();
        let dup = first.file.as_ref().unwrap().try_clone().unwrap();
        drop(first);

        let second = SingleInstanceLock::try_acquire(&path)
            .unwrap()
            .expect("SingleInstanceLock::drop must unlock explicitly despite open duplicate fd");
        drop(second);
        drop(dup);
    }
}
