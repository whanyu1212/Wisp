//! Pearl + Mist, drawn on the terminal's two-by-four Braille grid.
//!
//! The sheets store the approved animation as artwork. Each 125 ms frame
//! occupies a block of rows, with a blank line between frames. Each row has
//! three space-separated strips: Braille, one shade per cell, and the flat
//! Braille alternative. The latter thins the trails and omits the dim mist
//! that would otherwise be as bright as the pearl in monochrome.

use super::{Entrance, Paint, logo_line, sheen_tone};
use crate::theme::Palette;
use ratatui::{style::Color, text::Line};

/// Two seconds at the existing activity tick. Sheet index 16 is the still.
pub(super) const FRAMES: u8 = 16;

struct Sheet {
    width: usize,
    height: usize,
    artwork: &'static str,
}

const WISP_BRAILLE_FULL: Sheet = Sheet {
    width: 34,
    height: 16,
    artwork: include_str!("pearl_full.txt"),
};
const WISP_BRAILLE_NORMAL: Sheet = Sheet {
    width: 20,
    height: 10,
    artwork: include_str!("pearl_normal.txt"),
};
const WISP_BRAILLE_MINI: Sheet = Sheet {
    width: 8,
    height: 5,
    artwork: include_str!("pearl_mini.txt"),
};

const SIZES: [Sheet; 3] = [WISP_BRAILLE_FULL, WISP_BRAILLE_NORMAL, WISP_BRAILLE_MINI];

// Preserve the artwork's weighted sum before rounding. Rearranging this as
// a difference (theme::mix) changes half-way values in the light themes.
fn blend(from: Color, to: Color, t: f64) -> Color {
    let (Color::Rgb(r, g, b), Color::Rgb(u, v, w)) = (from, to) else {
        return from;
    };
    let channel = |a: u8, b: u8| (f64::from(a) * (1.0 - t) + f64::from(b) * t).round() as u8;
    Color::Rgb(channel(r, u), channel(g, v), channel(b, w))
}

/// Base-36 keys 0..w sample the mockup's light curve at 1/24 intervals.
/// 'x' is the moving reflection; '.' leaves a cell blank.
fn shades(palette: Palette, paint: Paint) -> [Color; 34] {
    let [tip, middle, base] = match paint {
        Paint::Flat(color) => return [color; 34],
        Paint::Gradient(stops) => stops,
    };
    let light_theme = sheen_tone(palette) == Some(palette.background);
    let highlight = if light_theme {
        palette.foreground
    } else {
        blend(tip, palette.foreground, 0.72)
    };
    std::array::from_fn(|index| {
        let t = index as f64 / 24.0;
        match index {
            0..=10 => blend(palette.background, base, 0.23 + 1.7 * t),
            11..=17 => blend(base, middle, (t - 0.45) / 0.3),
            18..=24 => blend(middle, tip, (t - 0.75) * 4.0),
            25..=32 => blend(tip, highlight, (t - 1.0) * 3.0),
            _ => blend(
                palette.foreground,
                if light_theme { base } else { tip },
                0.08,
            ),
        }
    })
}

pub(super) fn lines(
    width: usize,
    height: usize,
    palette: Palette,
    paint: Paint,
    entrance: Entrance,
) -> Vec<Line<'static>> {
    let Some(sheet) = SIZES
        .into_iter()
        .find(|s| s.width <= width && s.height <= height)
    else {
        return Vec::new();
    };
    let frame = match entrance {
        Entrance::Playing { frame, .. } => frame.min(FRAMES),
        Entrance::Finished => FRAMES,
    };
    let colors = shades(palette, paint);
    let left = (width - sheet.width) / 2;
    sheet
        .artwork
        .lines()
        .skip(usize::from(frame) * (sheet.height + 1))
        .take(sheet.height)
        .map(|row| {
            let (ink, rest) = row.split_once(' ').expect("sheet rows have a shade strip");
            let (keys, flat) = rest.split_once(' ').expect("sheet rows have a flat strip");
            let dots = if matches!(paint, Paint::Flat(_)) {
                flat
            } else {
                ink
            };
            let cells = dots.chars().zip(keys.chars()).map(|(cell, key)| {
                let index = key.to_digit(34).unwrap_or(0) as usize;
                (cell, colors[index])
            });
            logo_line(left, paint, cells)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sheets_have_complete_aligned_frames() {
        for sheet in SIZES {
            let mut rows = sheet.artwork.lines();
            for frame in 0..=FRAMES {
                if frame > 0 {
                    assert_eq!(rows.next(), Some(""));
                }
                for _ in 0..sheet.height {
                    let row = rows.next().unwrap();
                    let (ink, rest) = row.split_once(' ').unwrap();
                    let (keys, flat) = rest.split_once(' ').unwrap();
                    for strip in [ink, flat] {
                        assert_eq!(strip.chars().count(), sheet.width);
                        assert!(
                            strip
                                .chars()
                                .all(|c| ('\u{2800}'..='\u{28ff}').contains(&c))
                        );
                    }
                    assert_eq!(keys.len(), sheet.width);
                    for (cell, key) in ink.chars().zip(keys.chars()) {
                        assert_eq!(cell == '\u{2800}', key == '.', "{row}");
                        assert!(key == '.' || key.is_digit(34), "{row}");
                    }
                }
            }
            assert!(rows.next().is_none());
        }
    }
}
