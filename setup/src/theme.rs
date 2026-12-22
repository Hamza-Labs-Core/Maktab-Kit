// SPDX-License-Identifier: MPL-2.0
//! Per-app setup branding, WCAG AA shade derivation, and suite presets.
//!
//! Included by both `setup/build.rs` (to generate `@setup-brand/brand.slint`)
//! and `setup/src/main.rs` (for unit tests and preset introspection).

use std::fmt;

/// 8-bit sRGB color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn parse_hex(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        let hex = s.strip_prefix('#').unwrap_or(s);
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("expected #rrggbb color, got '{raw}'"));
        }
        let r = u8::from_str_radix(&hex[0..2], 16).unwrap();
        let g = u8::from_str_radix(&hex[2..4], 16).unwrap();
        let b = u8::from_str_radix(&hex[4..6], 16).unwrap();
        Ok(Self { r, g, b })
    }

    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    /// Blend `self` toward `other` by `t` in `0.0..=1.0`.
    pub fn mix(self, other: Self, t: f64) -> Self {
        let t = t.clamp(0.0, 1.0);
        let lerp = |a: u8, b: u8| -> u8 {
            ((a as f64) * (1.0 - t) + (b as f64) * t)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Self {
            r: lerp(self.r, other.r),
            g: lerp(self.g, other.g),
            b: lerp(self.b, other.b),
        }
    }

    /// Standard WCAG 2.1 relative luminance in `0.0..=1.0`.
    pub fn relative_luminance(self) -> f64 {
        fn channel(c: u8) -> f64 {
            let s = (c as f64) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(self.r) + 0.7152 * channel(self.g) + 0.0722 * channel(self.b)
    }

    /// WCAG 2.1 contrast ratio between `self` and `other` (`1.0..=21.0`).
    pub fn contrast_ratio(self, other: Self) -> f64 {
        let l1 = self.relative_luminance();
        let l2 = other.relative_luminance();
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }
}

impl fmt::Display for Rgb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

const WHITE: Rgb = Rgb::new(0xff, 0xff, 0xff);
const DARK_BUTTON_INK: Rgb = Rgb::new(0x09, 0x11, 0x1a);
const LIGHT_TEXT: Rgb = Rgb::new(0x0f, 0x17, 0x2a);
const LIGHT_MUTED: Rgb = Rgb::new(0x47, 0x55, 0x69);
const DARK_TEXT: Rgb = Rgb::new(0xf5, 0xf7, 0xfa);
const DARK_MUTED: Rgb = Rgb::new(0x9b, 0xa7, 0xb6);

/// WCAG AA normal-text minimum contrast ratio.
pub const WCAG_AA_TEXT: f64 = 4.5;
/// WCAG AA UI-component minimum contrast ratio.
pub const WCAG_AA_UI: f64 = 3.0;

/// One mode's (light or dark) resolved palette for the setup window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModePalette {
    pub bg: Rgb,
    pub header_bg: Rgb,
    pub surface: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub text: Rgb,
    pub text_muted: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_active: Rgb,
    pub button_text: Rgb,
    pub accent_ink: Rgb,
    pub track: Rgb,
    pub focus: Rgb,
}

/// Complete light + dark palette derived from one accent color (with optional
/// per-slot overrides).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupPalette {
    pub accent: Rgb,
    pub light: ModePalette,
    pub dark: ModePalette,
}

/// Pick white or dark ink for `fill`, nudging `fill` toward darker/lighter if
/// needed so contrast is strictly >= `min_ratio` (WCAG AA 4.5:1).
fn accessible_button_pair(base: Rgb, min_ratio: f64) -> (Rgb, Rgb) {
    let dark_ink = DARK_BUTTON_INK.mix(base, 0.08);
    let white_c = base.contrast_ratio(WHITE);
    let dark_c = base.contrast_ratio(dark_ink);
    if white_c >= min_ratio && white_c >= dark_c {
        return (base, WHITE);
    }
    if dark_c >= min_ratio {
        return (base, dark_ink);
    }
    // Mid-luminance accent where neither pure white nor near-black hits 4.5:1:
    // choose the closer pole (preferring dark text for lighter accents, white
    // text for darker accents) and nudge the fill just enough to clear AA.
    let target_ink = if dark_c >= white_c { dark_ink } else { WHITE };
    let nudge_toward = if target_ink == WHITE {
        Rgb::new(0x04, 0x08, 0x10)
    } else {
        WHITE
    };
    for step in 1..=100 {
        let candidate = base.mix(nudge_toward, f64::from(step) / 100.0);
        if candidate.contrast_ratio(target_ink) >= min_ratio {
            return (candidate, target_ink);
        }
    }
    (nudge_toward, target_ink)
}

/// Ensure `fg` has at least `min_ratio` contrast on every surface in `bgs` by
/// stepping it toward `pole` (dark for light mode, white for dark mode).
fn ensure_contrast(fg: Rgb, bgs: &[Rgb], pole: Rgb, min_ratio: f64) -> Rgb {
    if bgs.iter().all(|bg| fg.contrast_ratio(*bg) >= min_ratio) {
        return fg;
    }
    for step in 1..=100 {
        let candidate = fg.mix(pole, f64::from(step) / 100.0);
        if bgs
            .iter()
            .all(|bg| candidate.contrast_ratio(*bg) >= min_ratio)
        {
            return candidate;
        }
    }
    pole
}

/// Derive a full, WCAG AA-compliant light + dark setup palette from one app
/// accent color.
pub fn derive_palette(accent: Rgb) -> SetupPalette {
    // Light mode: crisp tinted canvas, gentle accent header band, white/tinted card.
    let light_bg = Rgb::new(0xf7, 0xf8, 0xfb).mix(accent, 0.04);
    let light_header = WHITE.mix(accent, 0.09);
    let light_surface = WHITE.mix(accent, 0.025);
    let light_border = Rgb::new(0xd9, 0xe0, 0xea).mix(accent, 0.14);
    let light_border_strong = Rgb::new(0xb8, 0xc4, 0xd4).mix(accent, 0.22);
    let light_text = ensure_contrast(
        LIGHT_TEXT.mix(accent, 0.06),
        &[light_bg, light_header, light_surface],
        Rgb::new(0x07, 0x0b, 0x12),
        7.0,
    );
    let light_muted = ensure_contrast(
        LIGHT_MUTED.mix(accent, 0.08),
        &[light_bg, light_header, light_surface],
        Rgb::new(0x11, 0x18, 0x27),
        WCAG_AA_TEXT,
    );
    let (light_btn, light_btn_text) = accessible_button_pair(accent, WCAG_AA_TEXT);
    let light_hover_target = if light_btn_text == WHITE {
        Rgb::new(0x06, 0x0a, 0x14)
    } else {
        WHITE
    };
    let light_btn_hover = ensure_contrast(
        light_btn.mix(light_hover_target, 0.12),
        &[light_btn_text],
        light_hover_target,
        WCAG_AA_TEXT,
    );
    let light_btn_active = ensure_contrast(
        light_btn.mix(light_hover_target, 0.22),
        &[light_btn_text],
        light_hover_target,
        WCAG_AA_TEXT,
    );
    let light_accent_ink = ensure_contrast(
        accent,
        &[light_bg, light_header, light_surface],
        Rgb::new(0x09, 0x11, 0x1a),
        WCAG_AA_TEXT,
    );
    let light_track = Rgb::new(0xe2, 0xe8, 0xf0).mix(accent, 0.20);
    let light_focus = ensure_contrast(
        accent,
        &[light_bg, light_surface],
        Rgb::new(0x09, 0x11, 0x1a),
        WCAG_AA_UI,
    );

    // Dark mode: deep slate subtly tinted with the app hue.
    let dark_bg = Rgb::new(0x13, 0x16, 0x1c).mix(accent, 0.05);
    let dark_header = Rgb::new(0x17, 0x1c, 0x24).mix(accent, 0.12);
    let dark_surface = Rgb::new(0x1b, 0x20, 0x28).mix(accent, 0.06);
    let dark_border = Rgb::new(0x2d, 0x35, 0x42).mix(accent, 0.16);
    let dark_border_strong = Rgb::new(0x45, 0x50, 0x62).mix(accent, 0.24);
    let dark_text = ensure_contrast(
        DARK_TEXT.mix(accent, 0.03),
        &[dark_bg, dark_header, dark_surface],
        WHITE,
        7.0,
    );
    let dark_muted = ensure_contrast(
        DARK_MUTED.mix(accent, 0.06),
        &[dark_bg, dark_header, dark_surface],
        WHITE,
        WCAG_AA_TEXT,
    );
    // In dark mode, lift very dark accents slightly so the primary button pops
    // clearly off dark_surface while maintaining >= 4.5:1 button text contrast.
    let dark_btn_seed = if accent.contrast_ratio(dark_surface) < WCAG_AA_UI {
        ensure_contrast(accent, &[dark_surface], WHITE, WCAG_AA_UI)
    } else {
        accent
    };
    let (dark_btn, dark_btn_text) = accessible_button_pair(dark_btn_seed, WCAG_AA_TEXT);
    let dark_hover_target = if dark_btn_text == WHITE {
        Rgb::new(0x08, 0x0c, 0x16)
    } else {
        WHITE
    };
    let dark_btn_hover = ensure_contrast(
        dark_btn.mix(dark_hover_target, 0.12),
        &[dark_btn_text],
        dark_hover_target,
        WCAG_AA_TEXT,
    );
    let dark_btn_active = ensure_contrast(
        dark_btn.mix(dark_hover_target, 0.22),
        &[dark_btn_text],
        dark_hover_target,
        WCAG_AA_TEXT,
    );
    let dark_accent_ink = ensure_contrast(
        accent.mix(WHITE, 0.22),
        &[dark_bg, dark_header, dark_surface],
        WHITE,
        WCAG_AA_TEXT,
    );
    let dark_track = Rgb::new(0x24, 0x2b, 0x36).mix(accent, 0.20);
    let dark_focus = ensure_contrast(
        accent.mix(WHITE, 0.18),
        &[dark_bg, dark_surface],
        WHITE,
        WCAG_AA_UI,
    );

    SetupPalette {
        accent,
        light: ModePalette {
            bg: light_bg,
            header_bg: light_header,
            surface: light_surface,
            border: light_border,
            border_strong: light_border_strong,
            text: light_text,
            text_muted: light_muted,
            button: light_btn,
            button_hover: light_btn_hover,
            button_active: light_btn_active,
            button_text: light_btn_text,
            accent_ink: light_accent_ink,
            track: light_track,
            focus: light_focus,
        },
        dark: ModePalette {
            bg: dark_bg,
            header_bg: dark_header,
            surface: dark_surface,
            border: dark_border,
            border_strong: dark_border_strong,
            text: dark_text,
            text_muted: dark_muted,
            button: dark_btn,
            button_hover: dark_btn_hover,
            button_active: dark_btn_active,
            button_text: dark_btn_text,
            accent_ink: dark_accent_ink,
            track: dark_track,
            focus: dark_focus,
        },
    }
}

/// Optional explicit color overrides supplied at build time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaletteOverrides {
    pub bg_light: Option<Rgb>,
    pub bg_dark: Option<Rgb>,
    pub header_light: Option<Rgb>,
    pub header_dark: Option<Rgb>,
    pub surface_light: Option<Rgb>,
    pub surface_dark: Option<Rgb>,
    pub button_light: Option<Rgb>,
    pub button_dark: Option<Rgb>,
    pub button_text_light: Option<Rgb>,
    pub button_text_dark: Option<Rgb>,
    pub text_light: Option<Rgb>,
    pub text_dark: Option<Rgb>,
}

impl SetupPalette {
    pub fn with_overrides(mut self, ov: PaletteOverrides) -> Self {
        if let Some(c) = ov.bg_light {
            self.light.bg = c;
        }
        if let Some(c) = ov.bg_dark {
            self.dark.bg = c;
        }
        if let Some(c) = ov.header_light {
            self.light.header_bg = c;
        }
        if let Some(c) = ov.header_dark {
            self.dark.header_bg = c;
        }
        if let Some(c) = ov.surface_light {
            self.light.surface = c;
        }
        if let Some(c) = ov.surface_dark {
            self.dark.surface = c;
        }
        if let Some(c) = ov.button_light {
            let (btn, text) = accessible_button_pair(c, WCAG_AA_TEXT);
            self.light.button = c;
            self.light.button_hover = c.mix(
                if text == WHITE {
                    Rgb::new(0x06, 0x0a, 0x14)
                } else {
                    WHITE
                },
                0.12,
            );
            self.light.button_active = c.mix(
                if text == WHITE {
                    Rgb::new(0x06, 0x0a, 0x14)
                } else {
                    WHITE
                },
                0.22,
            );
            let _ = btn;
            self.light.button_text = ov.button_text_light.unwrap_or(text);
        } else if let Some(c) = ov.button_text_light {
            self.light.button_text = c;
        }
        if let Some(c) = ov.button_dark {
            let (_btn, text) = accessible_button_pair(c, WCAG_AA_TEXT);
            self.dark.button = c;
            self.dark.button_hover = c.mix(
                if text == WHITE {
                    Rgb::new(0x06, 0x0a, 0x14)
                } else {
                    WHITE
                },
                0.12,
            );
            self.dark.button_active = c.mix(
                if text == WHITE {
                    Rgb::new(0x06, 0x0a, 0x14)
                } else {
                    WHITE
                },
                0.22,
            );
            self.dark.button_text = ov.button_text_dark.unwrap_or(text);
        } else if let Some(c) = ov.button_text_dark {
            self.dark.button_text = c;
        }
        if let Some(c) = ov.text_light {
            self.light.text = c;
        }
        if let Some(c) = ov.text_dark {
            self.dark.text = c;
        }
        self
    }
}

/// Built-in branding definition for one Maktab suite app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrandSpec {
    pub id: &'static str,
    pub app: &'static str,
    pub app_ar: &'static str,
    pub accent_hex: &'static str,
    pub logo_rel: &'static str,
    pub artwork_rel: &'static str,
    pub tagline_en: &'static str,
    pub tagline_ar: &'static str,
    pub radius_px: u16,
    pub font: &'static str,
    /// Optional custom `.slint` window file relative to `setup/` (used only by
    /// Bareed to preserve its exact current setup window pixel for pixel).
    pub custom_window_rel: Option<&'static str>,
}

/// All seven built-in presets, keeping accents identical to `ui/tokens.slint`.
pub const PRESETS: &[BrandSpec] = &[
    BrandSpec {
        id: "maktab",
        app: "Maktab",
        app_ar: "مكتب",
        accent_hex: "#6d8ef0",
        logo_rel: "../ui/icons/suite/maktab.svg",
        artwork_rel: "ui/artwork/maktab.svg",
        tagline_en: "Arabic-first desktop suite, right on your device.",
        tagline_ar: "حزمة مكتب لسطح المكتب مباشرة على جهازك.",
        radius_px: 8,
        font: "Alexandria",
        custom_window_rel: None,
    },
    BrandSpec {
        id: "nosos",
        app: "Nosos",
        app_ar: "نصوص",
        accent_hex: "#2563eb",
        logo_rel: "../ui/icons/suite/nosos.svg",
        artwork_rel: "ui/artwork/nosos.svg",
        tagline_en: "Focused writing for Arabic and English documents.",
        tagline_ar: "كتابة منظمة لمستنداتك بالعربية والإنجليزية.",
        radius_px: 8,
        font: "Alexandria",
        custom_window_rel: None,
    },
    BrandSpec {
        id: "jadawel",
        app: "Jadawel",
        app_ar: "جداول",
        accent_hex: "#10b981",
        logo_rel: "../ui/icons/suite/jadawel.svg",
        artwork_rel: "ui/artwork/jadawel.svg",
        tagline_en: "Fast, clear spreadsheets stored on your device.",
        tagline_ar: "جداول بيانات سريعة وواضحة محفوظة على جهازك.",
        radius_px: 6,
        font: "Alexandria",
        custom_window_rel: None,
    },
    BrandSpec {
        id: "wathaeq",
        app: "Wathaeq",
        app_ar: "وثائق",
        accent_hex: "#e11d48",
        logo_rel: "../ui/icons/suite/wathaeq.svg",
        artwork_rel: "ui/artwork/wathaeq.svg",
        tagline_en: "Safe PDF reading and document verification.",
        tagline_ar: "قراءة آمنة لملفات PDF وتوثيق المستندات.",
        radius_px: 8,
        font: "Alexandria",
        custom_window_rel: None,
    },
    BrandSpec {
        id: "rosoom",
        app: "Rosoom",
        app_ar: "رسوم",
        accent_hex: "#06b6d4",
        logo_rel: "../ui/icons/suite/rosoom.svg",
        artwork_rel: "ui/artwork/rosoom.svg",
        tagline_en: "Clean diagrams and flowcharts in minutes.",
        tagline_ar: "مخططات ورسوم بيانية دقيقة بسهولة.",
        radius_px: 6,
        font: "Alexandria",
        custom_window_rel: None,
    },
    BrandSpec {
        id: "shara2e7",
        app: "Shara2e7",
        app_ar: "شرائح",
        accent_hex: "#f97316",
        logo_rel: "../ui/icons/suite/shara2e7.svg",
        artwork_rel: "ui/artwork/shara2e7.svg",
        tagline_en: "Sharp presentations, ready for any screen.",
        tagline_ar: "عروض تقديمية أنيقة وجاهزة للعرض.",
        radius_px: 10,
        font: "Alexandria",
        custom_window_rel: None,
    },
    BrandSpec {
        id: "bareed",
        app: "Bareed",
        app_ar: "بريد",
        accent_hex: "#7c3aed",
        logo_rel: "../ui/icons/suite/bareed.svg",
        artwork_rel: "ui/artwork/maktab.svg",
        tagline_en: "Private desktop email for your account.",
        tagline_ar: "بريد إلكتروني خاص لسطح المكتب.",
        radius_px: 10,
        font: "Alexandria",
        custom_window_rel: Some("ui/bareed_setup.slint"),
    },
];

/// Look up a built-in brand preset by id or English app name (case-insensitive).
pub fn preset_for(name: &str) -> Option<&'static BrandSpec> {
    let trimmed = name.trim();
    PRESETS.iter().find(|spec| {
        spec.id.eq_ignore_ascii_case(trimmed) || spec.app.eq_ignore_ascii_case(trimmed)
    })
}

/// Default fallback preset (`maktab`).
pub fn default_preset() -> &'static BrandSpec {
    &PRESETS[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_mode_wcag_aa(label: &str, mode: &ModePalette) {
        assert!(
            mode.button.contrast_ratio(mode.button_text) >= WCAG_AA_TEXT,
            "{label}: button {} vs text {} = {:.2}",
            mode.button,
            mode.button_text,
            mode.button.contrast_ratio(mode.button_text)
        );
        assert!(
            mode.button_hover.contrast_ratio(mode.button_text) >= WCAG_AA_TEXT,
            "{label}: button_hover {} vs text {} = {:.2}",
            mode.button_hover,
            mode.button_text,
            mode.button_hover.contrast_ratio(mode.button_text)
        );
        assert!(
            mode.button_active.contrast_ratio(mode.button_text) >= WCAG_AA_TEXT,
            "{label}: button_active {} vs text {} = {:.2}",
            mode.button_active,
            mode.button_text,
            mode.button_active.contrast_ratio(mode.button_text)
        );
        for (surf_name, surf) in [
            ("bg", mode.bg),
            ("header_bg", mode.header_bg),
            ("surface", mode.surface),
        ] {
            assert!(
                mode.text.contrast_ratio(surf) >= WCAG_AA_TEXT,
                "{label}: text {} vs {surf_name} {} = {:.2}",
                mode.text,
                surf,
                mode.text.contrast_ratio(surf)
            );
            assert!(
                mode.text_muted.contrast_ratio(surf) >= WCAG_AA_TEXT,
                "{label}: text_muted {} vs {surf_name} {} = {:.2}",
                mode.text_muted,
                surf,
                mode.text_muted.contrast_ratio(surf)
            );
            assert!(
                mode.accent_ink.contrast_ratio(surf) >= WCAG_AA_TEXT,
                "{label}: accent_ink {} vs {surf_name} {} = {:.2}",
                mode.accent_ink,
                surf,
                mode.accent_ink.contrast_ratio(surf)
            );
        }
        assert!(
            mode.focus.contrast_ratio(mode.bg) >= WCAG_AA_UI
                && mode.focus.contrast_ratio(mode.surface) >= WCAG_AA_UI,
            "{label}: focus {} contrast too low",
            mode.focus
        );
    }

    #[test]
    fn all_suite_presets_meet_wcag_aa_in_light_and_dark() {
        for spec in PRESETS {
            let rgb = Rgb::parse_hex(spec.accent_hex).unwrap();
            let palette = derive_palette(rgb);
            assert_mode_wcag_aa(&format!("{}-light", spec.id), &palette.light);
            assert_mode_wcag_aa(&format!("{}-dark", spec.id), &palette.dark);
        }
    }

    #[test]
    fn light_and_extreme_accents_meet_wcag_aa_and_pick_dark_button_text() {
        for hex in [
            "#facc15", // bright yellow
            "#06b6d4", // cyan (Rosoom)
            "#10b981", // emerald (Jadawel)
            "#f97316", // orange (Shara2e7)
            "#a3e635", // lime
            "#e0f2fe", // very pale sky
            "#ffffff", // pure white
        ] {
            let rgb = Rgb::parse_hex(hex).unwrap();
            let palette = derive_palette(rgb);
            assert_mode_wcag_aa(&format!("{hex}-light"), &palette.light);
            assert_mode_wcag_aa(&format!("{hex}-dark"), &palette.dark);
            assert_ne!(
                palette.light.button_text, WHITE,
                "{hex} light button should use dark text, got {}",
                palette.light.button_text
            );
            assert_ne!(
                palette.dark.button_text, WHITE,
                "{hex} dark button should use dark text, got {}",
                palette.dark.button_text
            );
        }
        // Very dark accents must still pass AA in both light and dark modes.
        for hex in ["#000000", "#1e1b4b", "#14532d", "#2563eb", "#e11d48"] {
            let rgb = Rgb::parse_hex(hex).unwrap();
            let palette = derive_palette(rgb);
            assert_mode_wcag_aa(&format!("{hex}-light"), &palette.light);
            assert_mode_wcag_aa(&format!("{hex}-dark"), &palette.dark);
        }
    }

    #[test]
    fn presets_match_kit_tokens_single_source_of_truth() {
        let tokens = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../ui/tokens.slint"),
        )
        .expect("read ui/tokens.slint");
        for spec in PRESETS {
            let needle = format!("out property <color> {}: {};", spec.id, spec.accent_hex);
            assert!(
                tokens.contains(&needle),
                "preset {} accent {} does not match ui/tokens.slint ({needle})",
                spec.id,
                spec.accent_hex
            );
            let logo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(spec.logo_rel);
            assert!(logo.is_file(), "missing logo {}", logo.display());
            let art = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(spec.artwork_rel);
            assert!(art.is_file(), "missing artwork {}", art.display());
            assert!(!spec.tagline_en.is_empty());
            assert!(!spec.tagline_ar.is_empty());
        }
    }

    #[test]
    fn preset_lookup_and_overrides_work() {
        assert_eq!(preset_for("Nosos").unwrap().id, "nosos");
        assert_eq!(preset_for("SHARA2E7").unwrap().id, "shara2e7");
        assert_eq!(
            preset_for("bareed").unwrap().custom_window_rel,
            Some("ui/bareed_setup.slint")
        );
        assert!(preset_for("nosos").unwrap().custom_window_rel.is_none());
        assert!(preset_for("unknown").is_none());

        let base = derive_palette(Rgb::parse_hex("#2563eb").unwrap());
        let custom_bg = Rgb::parse_hex("#fafafa").unwrap();
        let overridden = base.with_overrides(PaletteOverrides {
            bg_light: Some(custom_bg),
            ..PaletteOverrides::default()
        });
        assert_eq!(overridden.light.bg, custom_bg);
        assert_eq!(overridden.dark.bg, base.dark.bg);
    }
}
