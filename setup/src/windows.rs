// SPDX-License-Identifier: MPL-2.0
//! The setup window's side of Windows: the system's language and theme, and
//! moving the window. Installing is in `maktab-install`.
pub use maktab_install::platform::*;
use std::ptr;
use windows_sys::Win32::{
    Foundation::{ERROR_SUCCESS, POINT},
    Globalization::GetUserDefaultUILanguage,
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint},
    System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        Input::KeyboardAndMouse::ReleaseCapture,
        WindowsAndMessaging::{
            GetCursorPos, GetMessagePos, HTCAPTION, PostMessageW, WM_LBUTTONUP, WM_NCLBUTTONDOWN,
        },
    },
};

/// A string as Windows wants it: UTF-16, ending in a 0.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// The app folder that `embed_payload.py` put into this program, or nothing.
#[cfg(maktab_payload_later)]
pub fn payload() -> &'static [u8] {
    use windows_sys::Win32::System::LibraryLoader::{
        FindResourceW, LoadResource, LockResource, SizeofResource,
    };
    const ID: *const u16 = ptr::without_provenance(1);
    const RT_RCDATA: *const u16 = ptr::without_provenance(10);
    // A resource of the program itself stays where it is until the program ends.
    unsafe {
        let found = FindResourceW(ptr::null_mut(), ID, RT_RCDATA);
        if found.is_null() {
            return &[];
        }
        let data = LockResource(LoadResource(ptr::null_mut(), found));
        if data.is_null() {
            return &[];
        }
        std::slice::from_raw_parts(data.cast(), SizeofResource(ptr::null_mut(), found) as usize)
    }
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
