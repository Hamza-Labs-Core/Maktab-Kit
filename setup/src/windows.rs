// SPDX-License-Identifier: MPL-2.0
//! The Windows side of setup: per-user folders, the Start menu shortcut, the
//! Installed apps entry (HKCU, so no administrator rights), the system's
//! language and theme, and the uninstaller's hand-off to a temporary copy.
use std::{
    env,
    ffi::{OsStr, OsString},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
    ptr,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_SUCCESS, POINT},
    Globalization::GetUserDefaultUILanguage,
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint},
    System::{
        Com::CoTaskMemFree,
        Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
            RRF_RT_REG_DWORD, RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW,
        },
        Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    },
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        Input::KeyboardAndMouse::ReleaseCapture,
        Shell::{
            FOLDERID_Documents, SHCNE_ASSOCCHANGED, SHCNE_UPDATEITEM, SHCNF_FLUSH, SHCNF_IDLIST,
            SHCNF_PATHW, SHChangeNotify, SHGetKnownFolderPath,
        },
        WindowsAndMessaging::{
            GetCursorPos, GetMessagePos, HTCAPTION, PostMessageW, WM_LBUTTONUP, WM_NCLBUTTONDOWN,
        },
    },
};

const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A string as Windows wants it: UTF-16, ending in a 0. Exactly as given.
fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

/// A file system path for the shell: as `wide`, with any forward slash
/// from joined parts turned into a backslash. Only for paths: a URL or a
/// description keeps its slashes.
fn wide_path(path: impl AsRef<OsStr>) -> Vec<u16> {
    let slash = u16::from(b'/');
    wide(path)
        .into_iter()
        .map(|c| if c == slash { u16::from(b'\\') } else { c })
        .collect()
}

fn known(name: &str) -> Result<PathBuf, String> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| format!("{name} is not set"))
}

/// `%LOCALAPPDATA%\Programs`, where per-user apps live.
pub fn programs() -> Result<PathBuf, String> {
    Ok(known("LOCALAPPDATA")?.join("Programs"))
}

/// Selects the first existing absolute directory from `candidates` that does
/// not lie inside any directory in `managed_dirs` (checking symlinks,
/// junctions, case-insensitivity, and `\\?\` normalization).
fn working_dir_from(candidates: &[PathBuf], managed_dirs: &[&Path]) -> Option<PathBuf> {
    for candidate in candidates {
        if !candidate.is_absolute() || !candidate.is_dir() {
            continue;
        }
        if managed_dirs
            .iter()
            .any(|managed| crate::install::path_is_inside_dir(candidate, managed))
        {
            continue;
        }
        return Some(candidate.clone());
    }
    None
}

fn known_documents_dir() -> Option<PathBuf> {
    let mut raw: *mut u16 = ptr::null_mut();
    // SAFETY: `SHGetKnownFolderPath` allocates a NUL-terminated UTF-16 buffer
    // via COM task allocator when it returns S_OK (0); we free it with `CoTaskMemFree`.
    let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_Documents, 0, ptr::null_mut(), &mut raw) };
    if hr == 0 && !raw.is_null() {
        let path = unsafe {
            let mut len = 0usize;
            while *raw.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(raw, len);
            let p = PathBuf::from(OsString::from_wide(slice));
            CoTaskMemFree(raw.cast());
            p
        };
        Some(path)
    } else {
        if !raw.is_null() {
            unsafe { CoTaskMemFree(raw.cast()) };
        }
        None
    }
}

fn system_drive_root() -> Option<PathBuf> {
    let mut raw = env::var_os("SystemDrive")?;
    if raw.is_empty() {
        return None;
    }
    let s = raw.to_string_lossy();
    if !s.ends_with('\\') && !s.ends_with('/') {
        raw.push("\\");
    }
    let path = PathBuf::from(raw);
    path.is_absolute().then_some(path)
}

fn working_dir_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(5);
    if let Some(docs) = known_documents_dir() {
        candidates.push(docs);
    }
    if let Ok(profile) = known("USERPROFILE") {
        candidates.push(profile.join("Documents"));
        candidates.push(profile);
    }
    candidates.push(env::temp_dir());
    if let Some(root) = system_drive_root() {
        candidates.push(root);
    }
    candidates
}

/// Selects a safe working directory for launching a child process:
/// 1. Returns `Ok(Some(dir))` for the first explicit candidate outside
///    `managed_dirs`.
/// 2. If no explicit candidate is safe, checks `inherited_cwd`: returns
///    `Ok(None)` (permitting inherited CWD) ONLY if `inherited_cwd` is
///    `Some(cwd)` and `cwd` is an existing absolute directory verified outside
///    every directory in `managed_dirs`.
/// 3. Otherwise returns `Err(...)` so callers refuse launching with an unsafe
///    or unknown working directory.
fn safe_launch_working_dir_from(
    candidates: &[PathBuf],
    managed_dirs: &[&Path],
    inherited_cwd: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if let Some(dir) = working_dir_from(candidates, managed_dirs) {
        return Ok(Some(dir));
    }
    if let Some(cwd) = inherited_cwd
        && cwd.is_absolute()
        && cwd.is_dir()
        && !managed_dirs
            .iter()
            .any(|managed| crate::install::path_is_inside_dir(cwd, managed))
    {
        return Ok(None);
    }
    Err("no safe working directory outside the managed installation folder is available".into())
}

/// Safe working directory for Start menu shortcuts and directory step-out:
/// validates `FOLDERID_Documents`, `%USERPROFILE%\Documents`, `%USERPROFILE%`,
/// `%TEMP%`, and `%SystemDrive%\` against `install_dir` and
/// `%LOCALAPPDATA%\Programs`. Returns `None` if no candidate lies outside the
/// managed installation directories.
pub fn working_dir(install_dir: &Path) -> Option<PathBuf> {
    let candidates = working_dir_candidates();
    let progs = programs().ok();
    let mut excluded: Vec<&Path> = vec![install_dir];
    if let Some(ref p) = progs {
        excluded.push(p.as_path());
    }
    working_dir_from(&candidates, &excluded)
}

/// Safe working directory for launching child processes (`Command::current_dir`).
///
/// Returns `Ok(Some(dir))` when an explicit safe candidate exists, `Ok(None)`
/// only when `std::env::current_dir()` succeeds and is verified outside
/// `install_dir` and `%LOCALAPPDATA%\Programs`, and `Err` otherwise.
pub fn safe_launch_working_dir(install_dir: &Path) -> Result<Option<PathBuf>, String> {
    let candidates = working_dir_candidates();
    let progs = programs().ok();
    let mut excluded: Vec<&Path> = vec![install_dir];
    if let Some(ref p) = progs {
        excluded.push(p.as_path());
    }
    let inherited = env::current_dir().ok();
    safe_launch_working_dir_from(&candidates, &excluded, inherited.as_deref())
}

fn shortcut_path(app: &str) -> Result<PathBuf, String> {
    #[cfg(any(test, feature = "test-registry"))]
    if uninstall_parent().is_some_and(|p| p != UNINSTALL_KEY) {
        return Ok(known("APPDATA")?
            .join(r"Microsoft\Windows\Start Menu\Programs")
            .join(format!("{app}.lnk")));
    }
    maktab_kit::update::uninstall::known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Programs)
        .map(|folder| folder.join(format!("{app}.lnk")))
        .ok_or_else(|| "Unable to locate the Start menu".to_owned())
}

/// The user's Windows display language is Arabic.
pub fn arabic() -> bool {
    // PRIMARYLANGID: the low 10 bits. LANG_ARABIC = 0x01.
    unsafe { GetUserDefaultUILanguage() & 0x3ff == 0x01 }
}

/// Apps use the dark theme.
pub fn dark() -> bool {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let name = wide("AppsUseLightTheme");
    let mut value = 1u32;
    let mut size = 4u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            ptr::null_mut(),
            (&raw mut value).cast(),
            &mut size,
        )
    };
    status == ERROR_SUCCESS && value == 0
}

/// What Installed apps shows for the app.
pub struct Entry<'a> {
    pub app: &'a str,
    pub arabic: &'a str,
    pub version: &'a str,
    pub url: &'a str,
    pub registry_key: &'a str,
    pub install_location: &'a Path,
    pub dir: &'a Path,
    pub exe: &'a Path,
    pub icon: &'a Path,
    pub uninstaller: &'a Path,
    pub size_kib: u64,
}

fn uninstall_parent() -> Option<String> {
    #[cfg(any(test, feature = "test-registry"))]
    if let Some(root) = env::var(maktab_kit::update::uninstall::BAREED_TEST_ROOT)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            env::var(maktab_kit::update::uninstall::MAKTAB_TEST_ROOT)
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
    {
        return maktab_kit::update::uninstall::test_parent(&root);
    }
    Some(UNINSTALL_KEY.to_owned())
}

pub fn registered_at(key: &str, dir: &Path) -> bool {
    use maktab_kit::update::uninstall::{Value, read_registry_snapshot, same_path};
    uninstall_parent().is_some_and(|parent| {
        matches!(&read_registry_snapshot(&parent,key).values[1], Some(Value::Text(location)) if same_path(Path::new(location),dir,true))
    })
}

fn key_name(registry_key: &str) -> Option<String> {
    Some(format!(r"{}\{registry_key}", uninstall_parent()?))
}

pub(crate) fn register_shortcut(
    target: &Path,
    icon: &Path,
    description: String,
    folder: &Path,
    link: PathBuf,
) -> Result<(), String> {
    let _pins = maktab_kit::update::fs_ops::pin_parents(&link).map_err(|e| e.to_string())?;
    if std::fs::symlink_metadata(&link).is_ok() && !remove_owned_shortcut(&link, target)? {
        return Err(format!("Kept existing shortcut {}", link.display()));
    }
    let (exe, icon, link, dir) = (
        target.to_path_buf(),
        icon.to_path_buf(),
        link,
        folder.to_path_buf(),
    );
    // COM wants a thread whose apartment it can own for the call.
    std::thread::spawn(move || {
        let parent = link.parent().ok_or("Missing shortcut parent")?;
        // The shell stores a relative target based on the save directory.
        // A staging subdirectory would leave one extra ".." after publication.
        let staged = tempfile::Builder::new()
            .suffix(".lnk")
            .tempfile_in(parent)
            .map_err(|e| e.to_string())?
            .into_temp_path();
        shortcut::create(&exe, &icon, &description, &staged, &dir)?;
        staged.persist_noclobber(&link).map_err(|e| e.to_string())?;
        Ok::<(), String>(())
    })
    .join()
    .map_err(|_| "The shortcut writer stopped.".to_string())?
}

/// Write the Start menu shortcut and the Installed apps entry. Both are
/// attempted; the error names what failed.
pub fn register(entry: &Entry) -> Result<(), String> {
    let mut failed = Vec::new();
    let icon = if entry.icon.is_file() {
        entry.icon
    } else {
        entry.exe
    };
    let description = format!("{} · {}", entry.app, entry.arabic);
    if let Err(e) = shortcut_path(entry.app).and_then(|link| {
        #[cfg(any(test, feature = "test-registry"))]
        if uninstall_parent().is_some_and(|p| p != UNINSTALL_KEY) {
            std::fs::create_dir_all(link.parent().unwrap()).map_err(|e| e.to_string())?;
        }
        register_shortcut(entry.exe, icon, description, entry.dir, link)
    }) {
        failed.push(format!("Start menu shortcut: {e}"));
    }
    if let Err(e) = write_entry(entry) {
        failed.push(format!("Installed apps entry: {e}"));
    }
    refresh_icons(entry.exe, entry.app);
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join(" "))
    }
}

/// Notify Windows Explorer that the executable and Start menu shortcut changed
/// so cached taskbar/Start menu icons refresh immediately after an update.
pub fn refresh_icons(exe: &Path, app: &str) {
    let mut paths = vec![exe.to_path_buf()];
    if let Ok(link) = shortcut_path(app) {
        paths.push(link);
    }
    for path in paths {
        let w = wide_path(&path);
        unsafe {
            SHChangeNotify(
                SHCNE_UPDATEITEM as i32,
                SHCNF_PATHW | SHCNF_FLUSH,
                w.as_ptr().cast(),
                ptr::null(),
            );
        }
    }
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST | SHCNF_FLUSH,
            ptr::null(),
            ptr::null(),
        );
    }
}

/// Centre a Slint window on the monitor currently holding the pointer.
pub fn center_window(window: &slint::Window, logical_w: f32, logical_h: f32) {
    unsafe {
        let mut cursor = POINT { x: 0, y: 0 };
        GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTOPRIMARY);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return;
        }
        let (mut dpi, mut unused) = (96, 96);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut unused) != 0 {
            dpi = 96;
        }
        let scale = dpi as f32 / 96.0;
        let width = (logical_w * scale).round() as i32;
        let height = (logical_h * scale).round() as i32;
        let work = info.rcWork;
        let x = work.left + (work.right - work.left - width).max(0) / 2;
        let y = work.top + (work.bottom - work.top - height).max(0) / 2;
        window.set_position(slint::PhysicalPosition::new(x, y));
    }
}

/// Start a native drag on a frameless window (used by Bareed's setup window).
pub fn drag_window(window: &slint::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let window_handle = window.window_handle();
    let Ok(handle) = window_handle.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let hwnd = handle.hwnd.get() as _;
    unsafe {
        let position = GetMessagePos() as isize;
        PostMessageW(hwnd, WM_LBUTTONUP, 0, 0);
        ReleaseCapture();
        PostMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as usize, position);
    }
}

fn write_entry(entry: &Entry) -> Result<(), String> {
    let Some(reg_path) = key_name(entry.registry_key) else {
        return Ok(());
    };
    let display_icon = if entry.icon.is_file() {
        entry.icon.display().to_string()
    } else {
        format!("{},0", entry.exe.display())
    };
    let uninstall = format!("\"{}\"", entry.uninstaller.display());
    // (name, value, a path whose slashes become backslashes)
    let strings = [
        ("DisplayName", entry.app.to_string(), false),
        ("DisplayVersion", entry.version.to_string(), false),
        ("Publisher", "Hamza Labs".to_string(), false),
        ("DisplayIcon", display_icon, true),
        (
            "InstallLocation",
            entry.install_location.display().to_string(),
            true,
        ),
        ("UninstallString", uninstall.clone(), true),
        ("QuietUninstallString", format!("{uninstall} --quiet"), true),
        ("URLInfoAbout", entry.url.to_string(), false),
        ("Comments", entry.arabic.to_string(), false),
    ];
    let dwords = [
        ("NoModify", 1u32),
        ("NoRepair", 1),
        (
            "EstimatedSize",
            u32::try_from(entry.size_kib).unwrap_or(u32::MAX),
        ),
    ];
    let path = wide(reg_path);
    let mut key: HKEY = ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            ptr::null(),
            &mut key,
            ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("the registry refused the key (error {status})"));
    }
    let mut result = Ok(());
    for (name, value, path) in strings {
        let data = if path {
            wide_path(&value)
        } else {
            wide(&value)
        };
        let status = unsafe {
            RegSetValueExW(
                key,
                wide(name).as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        };
        if status != ERROR_SUCCESS {
            result = Err(format!("the registry refused {name} (error {status})"));
        }
    }
    for (name, value) in dwords {
        let status = unsafe {
            RegSetValueExW(
                key,
                wide(name).as_ptr(),
                0,
                REG_DWORD,
                (&raw const value).cast(),
                4,
            )
        };
        if status != ERROR_SUCCESS {
            result = Err(format!("the registry refused {name} (error {status})"));
        }
    }
    unsafe { RegCloseKey(key) };
    result
}

/// Q3: Updates `UninstallString` and `QuietUninstallString` under
/// `HKCU\...\Uninstall\<registry_key>` to point to `uninstaller` (used to
/// switch registration to the fixed discoverable recovery uninstaller BEFORE
/// parking/moving `<dir>\uninstall.exe`).
pub fn switch_uninstaller(
    registry_key: &str,
    uninstaller: &Path,
    prepared: Option<&mut PreparedUnregister>,
) -> Result<(), String> {
    use maktab_kit::update::uninstall::{Value, read_registry_snapshot};
    // Removal captured ownership before parking the worker. Do not rewrite a
    // foreign entry, or one another installer has changed since that point.
    let snapshot = if let Some(prepared) = prepared {
        let Some((parent, expected)) = prepared.registry.as_mut() else {
            return Ok(());
        };
        if read_registry_snapshot(parent, registry_key) != *expected {
            return Ok(());
        }
        Some(expected)
    } else {
        None
    };
    let _ = maktab_kit::update::fs_ops::record_hook("switch_uninstaller", uninstaller);
    let Some(parent) = uninstall_parent() else {
        return Ok(());
    };
    let command = format!(
        "\"{}\"",
        maktab_kit::update::uninstall::windows_path(uninstaller)
    );
    let normal = Value::Text(command.clone());
    let quiet = Value::Text(format!("{command} --quiet"));
    maktab_kit::update::uninstall::registry::write(
        &parent,
        registry_key,
        &[
            ("UninstallString", normal.clone()),
            ("QuietUninstallString", quiet.clone()),
        ],
    )
    .map_err(|e| format!("Installed apps entry: {e}"))?;
    if let Some(expected) = snapshot {
        // Advance only the two fields we wrote. Never adopt a newly read key.
        expected.values[2] = Some(normal);
        expected.values[3] = Some(quiet);
    }
    Ok(())
}

/// Pre-removal ownership snapshot for flat Windows uninstallation so
/// shortcut targets and Uninstall registry entries are verified by OS volume
/// serial and file ID while `<dir>\<App>.exe` and `<dir>\uninstall.exe` still
/// exist on disk.
pub struct PreparedUnregister {
    shortcut: Option<(PathBuf, [u8; 32])>,
    registry: Option<(
        String,
        maktab_kit::update::uninstall::RegistryOwnershipSnapshot,
    )>,
}

/// Captures verified shortcut digest and registry ownership snapshot BEFORE
/// removing `dir`.
pub fn prepare_unregister(app: &str, registry_key: &str, dir: &Path) -> PreparedUnregister {
    let target_exe = dir.join(format!("{app}.exe"));
    let shortcut = shortcut_path(app).ok().and_then(|link| {
        maktab_kit::update::uninstall::shortcut_digest_if_opens(&link, &target_exe)
            .map(|sha| (link, sha))
    });
    let registry = uninstall_parent().and_then(|parent| {
        maktab_kit::update::uninstall::capture_owned_registry_snapshot(
            &parent,
            registry_key,
            "Hamza Labs",
            maktab_kit::update::install_paths::InstallLayout::Flat,
            dir,
            "uninstall.exe",
        )
        .map(|snap| (parent, snap))
    });
    PreparedUnregister { shortcut, registry }
}

/// Removes a Start menu `.lnk` file ONLY when it is a plain shortcut file
/// pointing to `target_exe` (verified by volume serial + file ID and pinned by
/// SHA-256 across parking before removal).
pub(crate) fn remove_owned_shortcut(link: &Path, target_exe: &Path) -> Result<bool, String> {
    let Some(expected_sha) =
        maktab_kit::update::uninstall::shortcut_digest_if_opens(link, target_exe)
    else {
        return Ok(false);
    };
    match maktab_kit::update::uninstall::remove_verified_shortcut(link, expected_sha) {
        Ok(maktab_kit::update::owned_tree::VerifiedParkRemove::Removed(_)) => Ok(true),
        Ok(maktab_kit::update::owned_tree::VerifiedParkRemove::AlreadyGone)
        | Ok(maktab_kit::update::owned_tree::VerifiedParkRemove::Kept) => Ok(false),
        Err((_, e)) => Err(format!("Start menu shortcut: {e}")),
    }
}

/// Remove the Start menu shortcut (only if verified to point to this
/// installation and unchanged since verification) and the Installed apps entry
/// (only if verified to belong to this installation and unchanged since
/// verification).
pub fn unregister_prepared(
    app: &str,
    registry_key: &str,
    dir: &Path,
    prepared: Option<PreparedUnregister>,
) -> Result<Option<String>, String> {
    let prepared = prepared.unwrap_or_else(|| prepare_unregister(app, registry_key, dir));
    let mut failed = Vec::new();
    if let Some((link, expected_sha)) = prepared.shortcut
        && let Err((_, e)) =
            maktab_kit::update::uninstall::remove_verified_shortcut(&link, expected_sha)
    {
        failed.push(format!("Start menu shortcut: {e}"));
    }
    if let Some((parent, expected_snap)) = prepared.registry
        && maktab_kit::update::uninstall::read_registry_snapshot(&parent, registry_key)
            == expected_snap
        && let Err(e) = maktab_kit::update::uninstall::registry::delete(&parent, registry_key)
    {
        failed.push(format!("Installed apps entry: {e}"));
    }
    if failed.is_empty() {
        let kept = uninstall_parent().is_some_and(|parent| {
            maktab_kit::update::uninstall::registry::entry_present(&parent, registry_key)
        });
        Ok(kept.then(|| format!("Kept Installed apps entry: {registry_key}")))
    } else {
        Err(failed.join(" "))
    }
}

/// Wait up to `seconds` for a process to exit.
pub fn wait_for(pid: u32, seconds: u32) {
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !process.is_null() {
            WaitForSingleObject(process, seconds * 1000);
            CloseHandle(process);
        }
    }
}

/// The name of the uninstaller's temporary copy.
pub fn worker_copy(app: &str) -> PathBuf {
    env::temp_dir().join(format!("{app}-uninstall-{}.exe", std::process::id()))
}

/// Start `exe` hidden, detached from this process.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<()> {
    command.creation_flags(CREATE_NO_WINDOW).spawn().map(|_| ())
}

/// Delete this temporary copy of the uninstaller once it has exited.
pub fn delete_self_later(exe: &Path) {
    use maktab_kit::update::{fs_ops, owned_tree, uninstall::same_path};
    if let Ok(me) = env::current_exe()
        && same_path(&me, exe, false)
        && let Ok(digest) = owned_tree::sha256_regular_file(&me)
        && let Err(e) = fs_ops::remove_verified(exe, digest)
    {
        eprintln!("Kept in-use setup worker {}: {e}", exe.display());
    }
}

/// Writes a .lnk through the Windows shell (IShellLinkW + IPersistFile),
/// without a script host or PowerShell that policies may block. From Bareed.
mod shortcut {
    use super::{wide, wide_path};
    use std::{ffi::c_void, path::Path, ptr, ptr::NonNull};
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
    type Call = unsafe extern "system" fn(*mut c_void) -> u32;
    type SetText = unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT;
    type SetIcon = unsafe extern "system" fn(*mut c_void, *const u16, i32) -> HRESULT;
    type Query = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
    type Save = unsafe extern "system" fn(*mut c_void, *const u16, i32) -> HRESULT;

    /// The method at `index` in a COM object's vtable.
    // SAFETY: `object` is non-null by type and must be a live COM interface
    // pointer whose vtable has more than `index` entries.
    unsafe fn method<T: Copy>(object: NonNull<c_void>, index: usize) -> T {
        unsafe {
            let table = *(object.as_ptr() as *const *const usize);
            std::mem::transmute_copy(&*table.add(index))
        }
    }

    fn check(hr: HRESULT, what: &str) -> Result<(), String> {
        if hr < 0 {
            return Err(format!("{what} failed (0x{:08X}).", hr as u32));
        }
        Ok(())
    }

    pub fn create(
        target: &Path,
        icon: &Path,
        description: &str,
        link: &Path,
        install_dir: &Path,
    ) -> Result<(), String> {
        if let Ok(meta) = std::fs::symlink_metadata(link)
            && (meta.file_type().is_symlink() || meta.is_dir())
        {
            return Err("Refusing to write shortcut through a symlink or directory.".into());
        }
        // Avoid concurrent shell initialization/teardown in parallel tests.
        static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            check(
                CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32),
                "Starting the Windows shell",
            )?;
            let result = (|| {
                let mut shell: *mut c_void = ptr::null_mut();
                check(
                    CoCreateInstance(
                        &CLSID_SHELL_LINK,
                        ptr::null_mut(),
                        CLSCTX_INPROC_SERVER,
                        &IID_SHELL_LINK_W,
                        &mut shell,
                    ),
                    "Opening the shortcut writer",
                )?;
                // SAFETY: a success HRESULT should come with an object, but a null
                // one is refused here so no null pointer reaches `method`.
                let shell = NonNull::new(shell)
                    .ok_or_else(|| "Opening the shortcut writer failed (no object).".to_string())?;
                let release = |o: NonNull<c_void>| {
                    method::<Call>(o, 2)(o.as_ptr());
                };
                let folder = super::working_dir(install_dir);
                let steps = (|| {
                    // IShellLinkW: SetDescription = 7, SetWorkingDirectory = 9,
                    // SetIconLocation = 17, SetPath = 20.
                    check(
                        method::<SetText>(shell, 20)(shell.as_ptr(), wide_path(target).as_ptr()),
                        "Setting the shortcut target",
                    )?;
                    if let Some(ref folder) = folder {
                        check(
                            method::<SetText>(shell, 9)(shell.as_ptr(), wide_path(folder).as_ptr()),
                            "Setting the shortcut folder",
                        )?;
                    }
                    check(
                        method::<SetText>(shell, 7)(shell.as_ptr(), wide(description).as_ptr()),
                        "Setting the shortcut description",
                    )?;
                    check(
                        method::<SetIcon>(shell, 17)(shell.as_ptr(), wide_path(icon).as_ptr(), 0),
                        "Setting the shortcut icon",
                    )?;
                    let mut file: *mut c_void = ptr::null_mut();
                    check(
                        method::<Query>(shell, 0)(shell.as_ptr(), &IID_PERSIST_FILE, &mut file),
                        "Preparing the shortcut file",
                    )?;
                    // SAFETY: as above, a null interface is refused before use.
                    let file = NonNull::new(file).ok_or_else(|| {
                        "Preparing the shortcut file failed (no object).".to_string()
                    })?;
                    // IPersistFile::Save = 6.
                    let saved = check(
                        method::<Save>(file, 6)(file.as_ptr(), wide_path(link).as_ptr(), 1),
                        "Saving the shortcut",
                    );
                    release(file);
                    saved
                })();
                release(shell);
                steps
            })();
            CoUninitialize();
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(units: &[u16]) -> String {
        let (last, rest) = units.split_last().unwrap();
        assert_eq!(*last, 0, "ends in a 0");
        assert!(!rest.contains(&0), "one 0, at the end");
        String::from_utf16(rest).unwrap()
    }

    #[test]
    fn flat_recovery_switch_preserves_foreign_and_changed_registrations() {
        use maktab_kit::update::{
            install_paths::InstallLayout,
            uninstall::{
                Value, capture_owned_registry_snapshot, read_registry_snapshot, registry,
                windows_path,
            },
        };
        let _memory = registry::use_memory_registry();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Nosos");
        std::fs::create_dir(&dir).unwrap();
        let exe = dir.join("uninstall.exe");
        let recovery = tmp.path().join(".Nosos-uninstall-recovery.exe");
        std::fs::write(&exe, b"worker").unwrap();
        std::fs::write(&recovery, b"worker").unwrap();
        let parent = uninstall_parent().unwrap();
        let key = "HamzaLabs.Nosos";
        for change in ["before", "during", "after", "none"] {
            let cmd = format!("\"{}\"", windows_path(&exe));
            registry::write(
                &parent,
                key,
                &[
                    ("Publisher", Value::Text("Hamza Labs".into())),
                    ("InstallLocation", Value::Text(windows_path(&dir))),
                    ("UninstallString", Value::Text(cmd.clone())),
                    (
                        "QuietUninstallString",
                        Value::Text(format!("{cmd} --quiet")),
                    ),
                ],
            )
            .unwrap();
            let foreign = || {
                registry::write(
                    &parent,
                    key,
                    &[("QuietUninstallString", Value::Text("foreign".into()))],
                )
                .unwrap()
            };
            if change == "before" {
                foreign();
            }
            let mut prepared = PreparedUnregister {
                shortcut: None,
                registry: capture_owned_registry_snapshot(
                    &parent,
                    key,
                    "Hamza Labs",
                    InstallLayout::Flat,
                    &dir,
                    "uninstall.exe",
                )
                .map(|snap| (parent.clone(), snap)),
            };
            if change == "during" {
                foreign();
            }
            switch_uninstaller(key, &recovery, Some(&mut prepared)).unwrap();
            if change == "after" {
                foreign();
            }
            let notice = unregister_prepared("Nosos", key, &dir, Some(prepared)).unwrap();
            if change == "none" {
                assert!(notice.is_none());
                assert!(!registry::entry_present(&parent, key));
            } else {
                assert!(notice.unwrap().contains(key));
                assert_eq!(
                    read_registry_snapshot(&parent, key).values[3],
                    Some(Value::Text("foreign".into()))
                );
            }
        }
    }

    #[test]
    fn wide_keeps_every_character() {
        for s in [
            "https://github.com/Hamza-Labs-Core/Bareed",
            "Bareed · بريد",
            r"Software\Microsoft\Windows",
            "",
        ] {
            assert_eq!(text(&wide(s)), s);
        }
    }

    #[test]
    fn wide_path_uses_backslashes_only() {
        assert_eq!(
            text(&wide_path(r"C:\Users\me/AppData/Local\Programs/بريد.exe")),
            r"C:\Users\me\AppData\Local\Programs\بريد.exe"
        );
        assert_eq!(
            text(&wide_path(Path::new(r"C:\a").join("b/c"))),
            r"C:\a\b\c"
        );
    }

    #[test]
    fn working_dir_is_outside_managed_programs_dir() {
        let progs = programs().unwrap_or_else(|_| PathBuf::from(r"C:\Managed\Programs"));
        let install_dir = progs.join("Demo");
        let dir = working_dir(&install_dir).expect("live system should provide a safe cwd");
        assert!(dir.is_absolute(), "expected absolute working dir: {dir:?}");
        assert!(
            !crate::install::path_is_inside_dir(&dir, &progs),
            "working_dir {dir:?} must never be inside {progs:?}"
        );
        assert!(
            !crate::install::path_is_inside_dir(&dir, &install_dir),
            "working_dir {dir:?} must never be inside {install_dir:?}"
        );
    }

    #[test]
    fn working_dir_from_rejects_all_candidates_inside_managed_dir() {
        let temp = tempfile::tempdir().unwrap();
        let managed = temp.path().join("Programs");
        let docs = managed.join("Demo").join("Documents");
        let profile = managed.join("Demo").join("Profile");
        let redirected_temp = managed.join("Temp");
        let safe_outside = temp.path().join("OutsideDocs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::create_dir_all(&redirected_temp).unwrap();
        std::fs::create_dir_all(&safe_outside).unwrap();

        // Also test a junction outside `managed` that redirects INTO `managed`.
        let junc_into_managed = temp.path().join("DocsJunction");
        let out = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&junc_into_managed)
            .arg(&docs)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");

        // Every candidate (Documents, junction -> managed, USERPROFILE, TEMP) inside
        // managed dir -> returns None (never falls back into managed dir!).
        let all_bad = vec![
            docs.clone(),
            junc_into_managed.clone(),
            profile.clone(),
            redirected_temp.clone(),
            managed.clone(),
        ];
        assert_eq!(working_dir_from(&all_bad, &[managed.as_path()]), None);

        // With uppercase / verbatim prefix variant of managed dir -> still rejected!
        let canon_managed = std::fs::canonicalize(&managed).unwrap();
        let upper_docs = PathBuf::from(docs.to_string_lossy().to_uppercase());
        assert_eq!(
            working_dir_from(&[upper_docs, redirected_temp.clone()], &[&canon_managed]),
            None
        );

        // Once a safe candidate outside managed dir is available, it is selected.
        let mut with_safe = all_bad;
        with_safe.push(safe_outside.clone());
        assert_eq!(
            working_dir_from(&with_safe, &[managed.as_path()]),
            Some(safe_outside)
        );
    }

    #[test]
    fn safe_launch_working_dir_checks_inherited_cwd_when_candidates_unsafe() {
        let temp = tempfile::tempdir().unwrap();
        let managed = temp.path().join("Programs");
        let app_dir = managed.join("Demo");
        let safe_outside = temp.path().join("OutsideCwd");
        let explicit_safe = temp.path().join("ExplicitDocs");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::create_dir_all(&safe_outside).unwrap();
        std::fs::create_dir_all(&explicit_safe).unwrap();

        let junc_into_managed = temp.path().join("InheritedJunction");
        let out = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&junc_into_managed)
            .arg(&app_dir)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");

        let bad_candidates = vec![app_dir.clone(), managed.clone()];

        // All explicit candidates unsafe AND inherited CWD inside managed dir -> Err.
        assert!(
            safe_launch_working_dir_from(
                &bad_candidates,
                &[managed.as_path()],
                Some(app_dir.as_path())
            )
            .is_err()
        );
        // Inherited CWD via junction into managed dir -> Err.
        assert!(
            safe_launch_working_dir_from(
                &bad_candidates,
                &[managed.as_path()],
                Some(junc_into_managed.as_path())
            )
            .is_err()
        );
        // Inherited CWD unavailable (None) -> Err.
        assert!(safe_launch_working_dir_from(&bad_candidates, &[managed.as_path()], None).is_err());

        // Explicit candidates unsafe BUT inherited CWD safely outside -> Ok(None) (inherit).
        assert_eq!(
            safe_launch_working_dir_from(
                &bad_candidates,
                &[managed.as_path()],
                Some(safe_outside.as_path())
            ),
            Ok(None)
        );

        // Explicit safe candidate present -> Ok(Some(explicit_safe)).
        let mut with_safe = bad_candidates;
        with_safe.push(explicit_safe.clone());
        assert_eq!(
            safe_launch_working_dir_from(&with_safe, &[managed.as_path()], Some(app_dir.as_path())),
            Ok(Some(explicit_safe))
        );

        // Live wrapper returns a safe result outside `install_dir`.
        let live = safe_launch_working_dir(&app_dir).expect("live system has a safe launch cwd");
        if let Some(dir) = live {
            assert!(!crate::install::path_is_inside_dir(&dir, &app_dir));
        }
    }

    #[test]
    fn writes_a_start_menu_shortcut_without_powershell() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("app/Bareed.exe");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"x").unwrap();
        let link = tmp.path().join("Bareed.lnk");
        let work_dir = tmp.path().to_path_buf();
        std::thread::spawn({
            let (target, link, work_dir) = (target.clone(), link.clone(), work_dir.clone());
            move || shortcut::create(&target, &target, "Bareed", &link, &work_dir)
        })
        .join()
        .unwrap()
        .unwrap();
        let bytes = std::fs::read(&link).unwrap();
        // A Windows shell link starts with its 0x4C header size and carries the target path.
        assert_eq!(&bytes[..4], &[0x4c, 0, 0, 0]);
        let text: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let wanted: Vec<u16> = "Bareed.exe".encode_utf16().collect();
        assert!(
            text.windows(wanted.len()).any(|w| w == wanted.as_slice())
                || bytes.windows(10).any(|w| w == b"Bareed.exe")
        );
    }

    #[test]
    fn unregister_only_deletes_owned_start_menu_shortcut_including_arabic_path() {
        let tmp = tempfile::tempdir().unwrap();
        let arabic_dir = tmp.path().join("مستخدم/Programs/Bareed/current");
        let target = arabic_dir.join("Bareed.exe");
        std::fs::create_dir_all(&arabic_dir).unwrap();
        std::fs::write(&target, b"x").unwrap();

        // 1. Foreign shortcut text/target must NOT be deleted!
        let foreign_link = tmp.path().join("Foreign.lnk");
        std::fs::write(&foreign_link, b"other application").unwrap();
        assert!(!remove_owned_shortcut(&foreign_link, &target).unwrap());
        assert!(foreign_link.is_file());

        // 2. Real COM shortcut pointing to another app must NOT be deleted!
        let other_exe = tmp.path().join("OtherApp/Bareed.exe");
        std::fs::create_dir_all(other_exe.parent().unwrap()).unwrap();
        std::fs::write(&other_exe, b"y").unwrap();
        let other_link = tmp.path().join("Other.lnk");
        std::thread::spawn({
            let (other_exe, other_link, work) = (
                other_exe.clone(),
                other_link.clone(),
                tmp.path().to_path_buf(),
            );
            move || shortcut::create(&other_exe, &other_exe, "Other", &other_link, &work)
        })
        .join()
        .unwrap()
        .unwrap();
        assert!(!remove_owned_shortcut(&other_link, &target).unwrap());
        assert!(other_link.is_file());

        // 3. Real COM shortcut pointing to our Arabic-path exe IS deleted!
        let owned_link = tmp.path().join("Bareed.lnk");
        std::thread::spawn({
            let (target, owned_link, work) =
                (target.clone(), owned_link.clone(), tmp.path().to_path_buf());
            move || shortcut::create(&target, &target, "Bareed · بريد", &owned_link, &work)
        })
        .join()
        .unwrap()
        .unwrap();
        assert!(remove_owned_shortcut(&owned_link, &target).unwrap());
        assert!(!owned_link.exists());
    }
}
