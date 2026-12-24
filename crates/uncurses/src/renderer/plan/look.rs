//! What is left to draw of a row, from one look at its cells.
//!
//! A row is drawn from its first column to its last, and a write changes no
//! cell past its own, so what a look finds holds for the rest of the row
//! until a shift moves it. Runs of changes, and the gaps between them, are
//! then bit scans.

use std::ops::Range;

use super::super::lanes::{self, below};
use super::diff::{Pair, end_of};

/// Which cells of a row differ between the frames, and which continue a
/// wide glyph in each.
#[derive(Debug, Clone, Default)]
pub(crate) struct Look {
    words: Vec<Word>,
}

/// The same of 64 cells, a bit each.
#[derive(Debug, Clone, Copy, Default)]
struct Word {
    changed: u64,
    next: u64,
    shown: u64,
}

impl Look {
    /// Nothing differs in a row of `width` columns, but for what is
    /// [taken](Self::take) after.
    #[inline]
    pub(super) fn clear(&mut self, width: usize) {
        self.words.clear();
        self.words.resize(width.div_ceil(64), Word::default());
    }

    /// Look at columns `cols` of `row`.
    #[inline]
    pub(super) fn take(&mut self, row: Pair<'_>, cols: Range<usize>) {
        if cols.is_empty() {
            return;
        }
        let mut at = cols.start & !7;
        row.get(at..row.len().min(cols.end.next_multiple_of(8)))
            .each_eight(
                #[inline(always)]
                |eight| {
                    let word = &mut self.words[at / 64];
                    word.changed |= eight.changed << (at % 64);
                    word.next |= eight.next << (at % 64);
                    word.shown |= eight.shown << (at % 64);
                    at += 8;
                },
            );
    }

    /// Drop the changes that nothing shows: the pen of a continuation whose
    /// glyph stands, which draws with its owner's pen, or as its owner's
    /// blank when the owner is cut by the edge. Gives `each` of them.
    #[inline]
    pub(super) fn drop_hidden(&mut self, mut each: impl FnMut(usize)) {
        for (at, word) in self.words.iter_mut().enumerate() {
            let hidden = word.changed & word.next & word.shown;
            word.changed &= !hidden;
            lanes::ones(hidden).for_each(|x| each(64 * at + x));
        }
    }

    /// Whether column `x` differs.
    #[inline(always)]
    pub(super) fn changed(&self, x: usize) -> bool {
        self.words[x / 64].changed >> (x % 64) & 1 == 1
    }

    /// Whether column `x` continues a wide glyph in either frame.
    #[inline(always)]
    pub(super) fn straddles(&self, x: usize) -> bool {
        let word = self.words[x / 64];
        (word.next | word.shown) >> (x % 64) & 1 == 1
    }

    /// The first column among `cols` that differs, or their end.
    #[inline(always)]
    pub(super) fn first_change(&self, cols: Range<usize>) -> usize {
        self.first(cols, |word| word.changed)
    }

    /// The first column among `cols` that is the same and starts a glyph,
    /// or their end: where a changed stretch ends, with the continuations
    /// of its glyphs taken in, which agree in both frames whenever a wide
    /// glyph replaces another.
    #[inline(always)]
    pub(super) fn first_settled(&self, cols: Range<usize>) -> usize {
        self.first(cols, |word| !(word.changed | word.next))
    }

    /// The column after the last among `cols` that differs, or their start.
    #[inline]
    pub(super) fn last_change(&self, cols: Range<usize>) -> usize {
        let mut end = cols.end;
        while end > cols.start {
            let at = (end - 1) & !63;
            let hits = self.words[at / 64].changed & below(end - at);
            if hits != 0 {
                return cols.start.max(at + end_of(hits));
            }
            end = at;
        }
        cols.start
    }

    #[inline(always)]
    fn first(&self, cols: Range<usize>, hits: impl Fn(&Word) -> u64) -> usize {
        let mut at = cols.start;
        while at < cols.end {
            let hits = hits(&self.words[at / 64]) >> (at % 64);
            if hits != 0 {
                return cols.end.min(at + hits.trailing_zeros() as usize);
            }
            at = (at | 63) + 1;
        }
        cols.end
    }
}
