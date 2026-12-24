use super::{Color, XTERM_COLORS};

/// The channel levels of the 6x6x6 cube, colors `16..=231`.
const CUBE: [u8; 6] = [0, 0x5f, 0x87, 0xaf, 0xd7, 0xff];

/// The nearest cube level of every channel value, ties to the lower one:
/// its index in the low byte and the level in the high one.
const CUBE_OF: [u16; 256] = {
    let mut table = [0; 256];
    let mut v = 0;
    while v < 256 {
        let index = nearest_cube_index(v as u8);
        table[v] = index as u16 | (CUBE[index as usize] as u16) << 8;
        v += 1;
    }
    table
};

/// The nearest entry of the gray ramp, colors `232..=255`, of every level:
/// its index in the low byte and the level in the high one.
const GRAY_OF: [u16; 256] = {
    let mut table = [0; 256];
    let mut v = 0;
    while v < 256 {
        let index = nearest_gray(v as u8);
        table[v] = index as u16 | ((8 + 10 * (index - 232)) as u16) << 8;
        v += 1;
    }
    table
};

/// Every palette color as the 256-color profile draws it.
pub(crate) const ANSI256_OF_INDEX: [u8; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = rgb_to_ansi256_index(XTERM_COLORS[i]);
        i += 1;
    }
    table
};

/// Every palette color as the 16-color profile draws it.
pub(crate) const ANSI16_OF_INDEX: [u8; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = rgb_to_ansi16_index(XTERM_COLORS[i]);
        i += 1;
    }
    table
};

/// Convert an RGB color to the nearest xterm 256-color index.
pub(crate) fn rgb_to_ansi256(rgb: (u8, u8, u8)) -> Color {
    Color::Indexed(rgb_to_ansi256_index(rgb))
}

/// The index of the cube or gray-ramp color nearest an RGB color.
///
/// The nearest cube color is separable: each channel takes its nearest
/// level, read from a table. The gray ramp is searched at the mean of the
/// channels. The closer of the two wins, the cube on a tie.
#[inline(always)]
pub(crate) const fn rgb_to_ansi256_index((r, g, b): (u8, u8, u8)) -> u8 {
    let (rc, gc, bc) = (
        CUBE_OF[r as usize],
        CUBE_OF[g as usize],
        CUBE_OF[b as usize],
    );
    let cube = 16 + 36 * (rc as u8) + 6 * (gc as u8) + bc as u8;
    let cube_dist = color_distance_sq(
        (r, g, b),
        ((rc >> 8) as u8, (gc >> 8) as u8, (bc >> 8) as u8),
    );
    let mean = ((r as u16 + g as u16 + b as u16) / 3) as u8;
    let gray = GRAY_OF[mean as usize];
    let level = (gray >> 8) as u8;
    if color_distance_sq((r, g, b), (level, level, level)) < cube_dist {
        gray as u8
    } else {
        cube
    }
}

/// Convert an RGB color to the nearest 16-color ANSI color.
pub(crate) fn rgb_to_ansi16(rgb: (u8, u8, u8)) -> Color {
    Color::from_named(rgb_to_ansi16_index(rgb)).unwrap_or(Color::White)
}

/// The index of the named color nearest an RGB color, the first on a tie.
#[inline]
pub(crate) const fn rgb_to_ansi16_index(rgb: (u8, u8, u8)) -> u8 {
    let mut best_idx = 0u8;
    let mut best_dist = u32::MAX;
    let mut i = 0;
    while i < 16 {
        let d = color_distance_sq(rgb, XTERM_COLORS[i]);
        if d < best_dist {
            best_dist = d;
            best_idx = i as u8;
        }
        i += 1;
    }
    best_idx
}

const fn nearest_cube_index(v: u8) -> u8 {
    let mut best = 0u8;
    let mut best_dist = u8::MAX;
    let mut i = 0;
    while i < 6 {
        let d = v.abs_diff(CUBE[i]);
        if d < best_dist {
            best_dist = d;
            best = i as u8;
        }
        i += 1;
    }
    best
}

const fn nearest_gray(v: u8) -> u8 {
    // Grayscale ramp: indices 232-255, values 8, 18, 28, ..., 238
    if v < 8 {
        // Lowest grayscale-ramp entry; cube black is considered separately.
        return 232;
    }
    if v > 243 {
        return 255;
    }
    // gray_value = 8 + 10 * (idx - 232)
    // idx = (v - 8) / 10 + 232, rounded
    let idx = (v as u16 - 8 + 5) / 10 + 232;
    if idx > 255 { 255 } else { idx as u8 }
}

/// Squared Euclidean distance in RGB space.
#[inline(always)]
const fn color_distance_sq(a: (u8, u8, u8), b: (u8, u8, u8)) -> u32 {
    let dr = a.0 as i32 - b.0 as i32;
    let dg = a.1 as i32 - b.1 as i32;
    let db = a.2 as i32 - b.2 as i32;
    // Weighted RGB distance (human perception)
    (2 * dr * dr + 4 * dg * dg + 3 * db * db) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pure_red_to_256() {
        let c = rgb_to_ansi256((255, 0, 0));
        assert_eq!(c, Color::Indexed(196)); // 6x6x6 cube: (5,0,0)
    }

    #[test]
    fn test_white_to_256() {
        let c = rgb_to_ansi256((255, 255, 255));
        assert_eq!(c, Color::Indexed(231));
    }

    #[test]
    fn test_gray_to_256() {
        let c = rgb_to_ansi256((128, 128, 128));
        assert_eq!(c, Color::Indexed(244));
    }

    #[test]
    fn dark_colors_select_the_nearest_ansi256_entry() {
        for (value, expected) in [(3, 16), (4, 16), (5, 232), (7, 232), (8, 232)] {
            assert_eq!(
                rgb_to_ansi256((value, value, value)),
                Color::Indexed(expected)
            );
        }
        assert_eq!(rgb_to_ansi256((4, 5, 6)), Color::Indexed(232));
    }

    /// The search the table-driven conversion replaced: every cube color
    /// and the nearest gray, compared in full.
    fn reference_ansi256((r, g, b): (u8, u8, u8)) -> u8 {
        let nearest = |v: u8| {
            (0..6u8)
                .min_by_key(|&i| v.abs_diff(CUBE[usize::from(i)]))
                .unwrap()
        };
        let (ri, gi, bi) = (nearest(r), nearest(g), nearest(b));
        let cube = 16 + 36 * ri + 6 * gi + bi;
        let cube_dist = color_distance_sq((r, g, b), XTERM_COLORS[usize::from(cube)]);
        let gray = if r == g && g == b {
            nearest_gray(r)
        } else {
            nearest_gray(((u16::from(r) + u16::from(g) + u16::from(b)) / 3) as u8)
        };
        if color_distance_sq((r, g, b), XTERM_COLORS[usize::from(gray)]) < cube_dist {
            gray
        } else {
            cube
        }
    }

    #[test]
    fn the_tables_agree_with_the_full_search() {
        for r in (0..=255u8).step_by(3).chain([1, 254]) {
            for g in (0..=255u8).step_by(3).chain([1, 254]) {
                for b in (0..=255u8).step_by(3).chain([1, 254]) {
                    assert_eq!(
                        rgb_to_ansi256_index((r, g, b)),
                        reference_ansi256((r, g, b)),
                        "{r} {g} {b}"
                    );
                }
            }
        }
        for v in 0..=255u8 {
            assert_eq!(
                rgb_to_ansi256_index((v, v, v)),
                reference_ansi256((v, v, v))
            );
        }
    }

    #[test]
    #[ignore = "every RGB color; run with --ignored --release"]
    fn the_tables_agree_with_the_full_search_everywhere() {
        for rgb in (0..1u32 << 24).map(|c| ((c >> 16) as u8, (c >> 8) as u8, c as u8)) {
            assert_eq!(rgb_to_ansi256_index(rgb), reference_ansi256(rgb), "{rgb:?}");
        }
    }

    #[test]
    fn test_pure_red_to_16() {
        let c = rgb_to_ansi16((255, 0, 0));
        assert_eq!(c, Color::BrightRed);
    }

    #[test]
    fn test_black_to_16() {
        let c = rgb_to_ansi16((0, 0, 0));
        assert_eq!(c, Color::Black);
    }
}
