// SPDX-License-Identifier: MPL-2.0
//! The ink of a page in small pieces. The queue of Windows keeps the pictures
//! as they are, so white paper and unused colours would fill the disk: a page
//! of text is over 100 MB in one piece, and a few MB like this.
use crate::preview::Pixels;

/// The most rows of a tile, so that a short line does not get the width of
/// the longest one of the page.
const ROWS: usize = 128;
/// So many white rows are worth a tile of their own less.
const GAP: usize = 8;

/// A part of a picture that has all of its ink.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Tile {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
    /// One byte to the pixel, or else blue, green and red.
    pub gray: bool,
    /// Rows from the top, each a multiple of 4 bytes long, as Windows wants.
    pub bytes: Vec<u8>,
}

/// The bytes in a row of this many pixels.
fn stride(width: usize, gray: bool) -> usize {
    (width * if gray { 1 } else { 3 }).next_multiple_of(4)
}

/// Calls `send` with each tile, from the top down. What is in none of them is
/// white.
pub(super) fn tiles<E>(
    picture: &Pixels,
    mut send: impl FnMut(&Tile) -> Result<(), E>,
) -> Result<(), E> {
    let width = picture.width as usize;
    let pixels = picture.rgba.as_chunks::<4>().0;
    let row = |y: usize| &pixels[y * width..(y + 1) * width];
    let inked = |p: &[u8; 4]| p[..3] != [255; 3];
    let height = if width == 0 { 0 } else { pixels.len() / width };
    let mut y = 0;
    while y < height {
        // The tile starts and ends with a row that has ink.
        let (mut end, mut left, mut right) = (y, width, 0);
        let mut at = y;
        while at < height && at < y + ROWS && at < end + GAP {
            let ink = row(at);
            if let Some(first) = ink.iter().position(inked) {
                if end == y && at > y {
                    // White above: start over from here.
                    y = at;
                }
                let last = ink.iter().rposition(inked).unwrap_or(first);
                left = left.min(first);
                right = right.max(last + 1);
                end = at + 1;
            }
            at += 1;
        }
        if right == 0 {
            y = at;
            continue;
        }
        let gray = (y..end).all(|y| {
            row(y)[left..right]
                .iter()
                .all(|p| p[0] == p[1] && p[1] == p[2])
        });
        let stride = stride(right - left, gray);
        let mut bytes = Vec::with_capacity(stride * (end - y));
        for y in y..end {
            let start = bytes.len();
            for p in &row(y)[left..right] {
                if gray {
                    bytes.push(p[0]);
                } else {
                    bytes.extend([p[2], p[1], p[0]]);
                }
            }
            bytes.resize(start + stride, 0);
        }
        send(&Tile {
            left: left as u32,
            top: y as u32,
            width: (right - left) as u32,
            height: (end - y) as u32,
            gray,
            bytes,
        })?;
        y = end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    fn all(picture: &Pixels) -> Vec<Tile> {
        let mut out = Vec::new();
        let Ok(()) = tiles(picture, |tile| {
            out.push(Tile {
                bytes: tile.bytes.clone(),
                ..*tile
            });
            Ok::<(), Infallible>(())
        });
        out
    }

    fn white(width: u32, height: u32) -> Pixels {
        Pixels {
            width,
            height,
            rgba: vec![255; (width * height * 4) as usize],
        }
    }

    fn dot(picture: &mut Pixels, x: u32, y: u32, color: [u8; 3]) {
        let at = ((y * picture.width + x) * 4) as usize;
        picture.rgba[at..at + 3].copy_from_slice(&color);
    }

    /// What the printer makes of the tiles.
    fn painted(like: &Pixels, tiles: &[Tile]) -> Pixels {
        let mut out = white(like.width, like.height);
        for tile in tiles {
            let stride = stride(tile.width as usize, tile.gray);
            assert_eq!(tile.bytes.len(), stride * tile.height as usize);
            for (y, row) in tile.bytes.chunks(stride).enumerate() {
                for x in 0..tile.width as usize {
                    let color = if tile.gray {
                        [row[x]; 3]
                    } else {
                        [row[x * 3 + 2], row[x * 3 + 1], row[x * 3]]
                    };
                    let (x, y) = (tile.left + x as u32, tile.top + y as u32);
                    dot(&mut out, x, y, color);
                }
            }
        }
        out
    }

    #[test]
    fn the_tiles_are_the_picture() {
        let mut picture = white(37, 700);
        for y in (3..90).chain(97..99).chain(300..650).chain(699..700) {
            for x in (y % 11)..(20 + y % 17) {
                let level = ((x * 7 + y) % 256) as u8;
                dot(&mut picture, x, y, [level; 3]);
            }
        }
        dot(&mut picture, 36, 400, [200, 10, 30]);
        let tiles = all(&picture);
        assert_eq!(painted(&picture, &tiles), picture);
        assert!(tiles.iter().all(|t| t.height <= ROWS as u32));
        assert_eq!(tiles.iter().filter(|t| !t.gray).count(), 1);
        assert_eq!(tiles[0].top, 3);
        assert!(all(&white(37, 700)).is_empty());
        assert!(all(&white(0, 0)).is_empty());
    }

    /// Lines of black text, 12 points high, with margins of an inch: A4 at 600
    /// dots to the inch, in bands as it is sent.
    #[test]
    fn a_page_of_text_stays_small() {
        const WIDTH: u32 = 4960;
        const HEIGHT: u32 = 7016;
        const BAND: u32 = 1024;
        let (mut sent, mut top) = (0, 0);
        while top < HEIGHT {
            let mut band = white(WIDTH, BAND.min(HEIGHT - top));
            for y in 0..band.height {
                let line = top + y;
                if (600..HEIGHT - 600).contains(&line) && line % 120 < 90 {
                    // Strokes of a letter with soft edges.
                    for x in (600..WIDTH - 600).step_by(12) {
                        dot(&mut band, x, y, [90; 3]);
                        dot(&mut band, x + 1, y, [0; 3]);
                    }
                }
            }
            sent += all(&band).iter().map(|t| t.bytes.len()).sum::<usize>();
            top += BAND;
        }
        assert!(sent > 10_000_000, "the text is there: {sent}");
        assert!(sent < 30_000_000, "{sent} bytes for one page");
    }
}
