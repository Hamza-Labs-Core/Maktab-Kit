// SPDX-License-Identifier: MPL-2.0
//! The system's "reduce motion" setting, for `Tokens.reduced-motion`.
//!
//! ```ignore
//! ui.global::<Tokens>().set_reduced_motion(maktab_kit::motion::reduced());
//! ```
//!
//! On Windows this is "Show animations in Windows" (Settings → Accessibility
//! → Visual effects), read through `SPI_GETCLIENTAREAANIMATION`. Elsewhere,
//! and without the `winit` feature, it returns `false`; an app that has its
//! own reduce-motion setting can set the token from that instead.

/// The user asked the system for less motion.
pub fn reduced() -> bool {
    imp::reduced()
}

#[cfg(all(windows, feature = "winit"))]
mod imp {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };

    pub fn reduced() -> bool {
        let mut animate: i32 = 1;
        // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL to the pointer.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&mut animate as *mut i32).cast(),
                0,
            )
        };
        ok != 0 && animate == 0
    }
}

#[cfg(not(all(windows, feature = "winit")))]
mod imp {
    pub fn reduced() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reading_the_setting_never_fails() {
        // Whatever the machine's setting, the call answers.
        let _ = super::reduced();
    }
}
