//! Comparing the painted frame with the shown one.
//!
//! Every scan here reads whole words of both planes: equal stretches are
//! skipped a chunk at a time, and changed ones are read from a mask of
//! sixty-four cells to a word.

use std::ops::Range;

use super::super::canvas::{Planes, View};

/// Cells compared per step when skipping an unchanged stretch.
const CHUNK: usize = 8;

/// Cells a scan looks at one at a time before it reads whole words: runs
/// of changes, and of blanks, are mostly shorter.
const PROBE: usize = 8;

/// A stretch of cells of one frame, as the words of its two planes.
#[derive(Debug, Clone, Copy)]
pub(super) struct Cells<'a> {
    glyphs: &'a [u32],
    pens: &'a [u64],
}

impl<'a> Cells<'a> {
    #[inline(always)]
    pub fn of(
        planes: &'a Planes<
            impl std::ops::Deref<Target = [super::Glyph]>,
            impl std::ops::Deref<Target = [super::Pen]>,
        >,
        range: Range<usize>,
    ) -> Self {
        Self {
            glyphs: planes.glyph_words(range.clone()),
            pens: planes.pen_words(range),
        }
    }

    #[inline(always)]
    pub fn len(self) -> usize {
        self.glyphs.len()
    }

    #[inline(always)]
    pub fn get(self, range: Range<usize>) -> Self {
        Self {
            glyphs: &self.glyphs[range.clone()],
            pens: &self.pens[range],
        }
    }

    /// Whether cell `x` is the same in both stretches.
    #[inline(always)]
    fn same_at(self, other: Self, x: usize) -> bool {
        self.glyphs[x] == other.glyphs[x] && self.pens[x] == other.pens[x]
    }

    /// A bit for each of the first `len.min(64)` cells, from bit 0, set
    /// where the stretches differ.
    #[inline(always)]
    fn changed(self, other: Self) -> u64 {
        let n = self.len().min(other.len()).min(64);
        (0..n).fold(0, |mask, j| mask | u64::from(!self.same_at(other, j)) << j)
    }
}

/// The first cell in `from..to` where the frames differ, or `to`.
///
/// Equal stretches are skipped a chunk at a time: each plane's chunk of
/// words compares as one block of bytes.
#[inline]
pub(super) fn first_difference(next: &View<'_>, shown: &Planes, from: usize, to: usize) -> usize {
    // The next change is often a few cells away.
    let probe = (from + PROBE).min(to);
    if let Some(i) =
        (from..probe).find(|&i| next.glyphs[i] != shown.glyphs[i] || next.pens[i] != shown.pens[i])
    {
        return i;
    }
    let from = probe;
    let (next_glyphs, _) = next.glyph_words(from..to).as_chunks::<CHUNK>();
    let (shown_glyphs, _) = shown.glyph_words(from..to).as_chunks::<CHUNK>();
    let (next_pens, _) = next.pen_words(from..to).as_chunks::<CHUNK>();
    let (shown_pens, _) = shown.pen_words(from..to).as_chunks::<CHUNK>();
    let mut i = from;
    for k in 0..next_glyphs.len() {
        if next_glyphs[k] != shown_glyphs[k] || next_pens[k] != shown_pens[k] {
            break;
        }
        i += CHUNK;
    }
    while i < to && next.glyphs[i] == shown.glyphs[i] && next.pens[i] == shown.pens[i] {
        i += 1;
    }
    i
}

/// The first cell in `from..to` where the frames agree, or `to`.
#[inline]
pub(super) fn first_unchanged(next: &View<'_>, shown: &Planes, from: usize, to: usize) -> usize {
    let (next, shown) = (Cells::of(next, from..to), Cells::of(shown, from..to));
    // Most changed runs are short: look at the first few cells one at a
    // time before reading whole words.
    let probe = next.len().min(PROBE);
    if let Some(x) = (0..probe).find(|&x| next.same_at(shown, x)) {
        return from + x;
    }
    let mut at = probe;
    while at < next.len() {
        let len = (next.len() - at).min(64);
        let same = !next.get(at..at + len).changed(shown.get(at..at + len));
        let x = same.trailing_zeros() as usize;
        if x < len {
            return from + at + x;
        }
        at += len;
    }
    to
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::{Glyph, Pen};

    #[test]
    fn masks_agree_with_cell_by_cell_scans() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..2000 {
            let n = (random() % 200) as usize;
            let shown = Planes::filled(n, Glyph::SPACE, Pen::DEFAULT);
            let mut next = shown.clone();
            // Changes in clumps, so gaps of every length occur.
            let density = random() % 8;
            for x in 0..n {
                if random() % 8 < density {
                    if random() % 7 == 0 {
                        next.glyphs[x] = Glyph::scalar('é', 1).unwrap();
                    } else if random() % 2 == 0 {
                        next.glyphs[x] = Glyph::ascii(b'x').unwrap();
                    } else {
                        next.pens[x] = Pen(1 << 52);
                    }
                }
            }
            for from in [0, n / 3, n / 2] {
                for to in [n, (2 * n / 3).max(from)] {
                    let differs = |i: usize| {
                        next.glyphs[i] != shown.glyphs[i] || next.pens[i] != shown.pens[i]
                    };
                    let first = (from..to).find(|&i| !differs(i)).unwrap_or(to);
                    assert_eq!(first_unchanged(&next.view(), &shown, from, to), first);
                    let first = (from..to).find(|&i| differs(i)).unwrap_or(to);
                    assert_eq!(first_difference(&next.view(), &shown, from, to), first);
                }
            }
        }
    }
}
