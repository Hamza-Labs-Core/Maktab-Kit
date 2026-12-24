// SPDX-License-Identifier: MPL-2.0
//! Whether a title bar can be read on a picture that covers it.
//!
//! The kit limits every other graphic of a title bar, but a `cover` is drawn as
//! it is (`BarGraphic` in `ui/titlebar-graphic.slint`). An app with a cover of
//! its own measures it in a test, once for each picture:
//!
//! ```ignore
//! let cloth = slint::Image::load_from_path("ui/bar-dark.png".as_ref()).unwrap();
//! maktab_kit::graphic::check_cover(&cloth, true).unwrap();
//! ```

/// What the bars draw on a graphic, in one theme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inks {
    /// Titles and all other text, quiet icons and focus rings.
    pub ink: [u8; 3],
    /// The border of the command field, which has a background of its own.
    pub border: [u8; 3],
    /// The marks for saved and unsaved work.
    pub saved: [u8; 3],
    pub unsaved: [u8; 3],
}

/// The bars' inks on a graphic, as `TitleBarGraphic` gives them.
pub const fn inks(dark: bool) -> Inks {
    if dark {
        Inks {
            ink: [0xf5, 0xf7, 0xfa],
            border: [0xc3, 0xcd, 0xda],
            saved: [0x6e, 0xe7, 0xb7],
            unsaved: [0xfc, 0xd3, 0x4d],
        }
    } else {
        Inks {
            ink: [0x11, 0x18, 0x27],
            border: [0x37, 0x41, 0x51],
            saved: [0x06, 0x4e, 0x3b],
            unsaved: [0x7c, 0x2d, 0x12],
        }
    }
}

/// The least contrast any pixel of a picture leaves.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Contrast {
    /// Of text, at least 4.5.
    pub text: f32,
    /// Of the marks and the border, at least 3. Icons and focus rings have the
    /// ink of the text.
    pub marks: f32,
}

/// Measure every pixel of a picture for the light or the dark theme against what
/// the bars draw on it: 4.5:1 for text and 3:1 for icons, marks, focus rings
/// and the command field's border (WCAG 2 AA). The error says what is too faint,
/// and where.
pub fn check_cover(picture: &slint::Image, dark: bool) -> Result<Contrast, String> {
    let pixels = picture
        .to_rgba8()
        .filter(|pixels| !pixels.as_slice().is_empty())
        .ok_or("the picture cannot be read")?;
    let light = std::array::from_fn(|value| linear(value as u8));
    let Inks {
        ink,
        border,
        saved,
        unsaved,
    } = inks(dark);
    let inks = [
        ("text", ink, 4.5),
        ("the command field's border", border, 3.),
        ("the saved mark", saved, 3.),
        ("the unsaved mark", unsaved, 3.),
    ]
    .map(|(name, color, needs)| (name, luminance(&light, color), needs));
    let mut least = [f32::INFINITY; 4];
    for (i, pixel) in pixels.as_slice().iter().enumerate() {
        let place = || (i as u32 % pixels.width(), i as u32 / pixels.width());
        if pixel.a != 255 {
            return Err(format!(
                "a cover has to be opaque, and is not at {:?}",
                place()
            ));
        }
        let under = luminance(&light, [pixel.r, pixel.g, pixel.b]);
        for (least, (name, ink, needs)) in least.iter_mut().zip(inks) {
            let has = (under.max(ink) + 0.05) / (under.min(ink) + 0.05);
            if has < needs {
                return Err(format!(
                    "{name} has only {has:.2}:1 of {needs}:1 on #{:02x}{:02x}{:02x} at {:?}",
                    pixel.r,
                    pixel.g,
                    pixel.b,
                    place()
                ));
            }
            *least = least.min(has);
        }
    }
    Ok(Contrast {
        text: least[0],
        marks: least[1].min(least[2]).min(least[3]),
    })
}

fn linear(value: u8) -> f32 {
    let value = f32::from(value) / 255.;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn luminance(light: &[f32; 256], [r, g, b]: [u8; 3]) -> f32 {
    let [r, g, b] = [r, g, b].map(|value| light[usize::from(value)]);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

    /// A picture of one colour, with one pixel of another at (2, 1).
    fn picture(all: [u8; 4], one: [u8; 4]) -> Image {
        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(4, 3);
        pixels.make_mut_slice().fill(all.into());
        pixels.make_mut_slice()[6] = one.into();
        Image::from_rgba8(pixels)
    }

    #[test]
    fn a_cover_is_measured_to_the_last_pixel() {
        const PALE: [u8; 4] = [0xb2, 0xc0, 0xda, 255];
        const DEEP: [u8; 4] = [0x27, 0x43, 0x7f, 255];
        for (cloth, dark) in [(PALE, false), (DEEP, true)] {
            let has = check_cover(&picture(cloth, cloth), dark).unwrap();
            assert!(has.text > 7. && has.marks > 3., "{has:?}");
            // In the wrong theme.
            assert!(check_cover(&picture(cloth, cloth), !dark).is_err());
            // One pixel is enough, and is named.
            let grey = check_cover(&picture(cloth, [120, 120, 120, 255]), dark).unwrap_err();
            assert!(
                grey.contains("(2, 1)") && grey.contains("#787878"),
                "{grey}"
            );
            let mut hole = cloth;
            hole[3] = 254;
            let hole = check_cover(&picture(cloth, hole), dark).unwrap_err();
            assert!(hole.contains("opaque") && hole.contains("(2, 1)"), "{hole}");
        }
        assert!(check_cover(&Image::default(), true).is_err());
    }
}
