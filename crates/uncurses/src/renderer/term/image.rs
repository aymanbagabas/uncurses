//! What each cell of the terminal shows, as far as the canvas knows.

use std::ops::{Deref, Range};

use super::block::Block;
use crate::renderer::canvas::Planes;
use crate::renderer::pen::Restyle;
use crate::renderer::{Glyph, Pen};

/// What each cell shows: a glyph and a pen with the look the terminal gives
/// it, or [`Glyph::UNKNOWN`] where that is not known.
///
/// It reads as [`Planes`], and changes only by the operations here, which
/// keep what else it holds in step with the cells. An image of no cells, as
/// a terminal has that nothing is compared with, takes every operation and
/// stays empty.
#[derive(Debug, Clone, Default)]
pub(crate) struct Image {
    planes: Planes,
    width: usize,
    /// A hash of each row, as the scroll planner takes them, or zero where
    /// not known: what a frame painted, kept for the next frame to compare
    /// with. A write forgets its row's; rows that move take theirs along.
    hashes: Vec<u64>,
    /// Whether a blank in each cell is known to hold nothing it does not
    /// show, such as the foreground it was drawn with, which reverse video
    /// would bring out. Empty unless [tracked](Self::track_blanks).
    bare: Vec<bool>,
    tracks: bool,
}

impl Deref for Image {
    type Target = Planes;

    #[inline(always)]
    fn deref(&self) -> &Planes {
        &self.planes
    }
}

impl Image {
    /// Whether it holds no cell.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.planes.glyphs.is_empty()
    }

    /// Hold `height` rows of `width` cells: those there were, as far as they
    /// remain, when the width is as it was, and any gained as `gained`, or
    /// none known.
    pub fn resize(&mut self, width: usize, height: usize, gained: Glyph) {
        let cells = width * height;
        if width == self.width {
            self.planes.glyphs.resize(cells, gained);
            self.planes.pens.resize(cells, Pen::DEFAULT);
        } else {
            self.planes = Planes::filled(cells, Glyph::UNKNOWN, Pen::DEFAULT);
        }
        self.width = width;
        self.hashes.clear();
        self.hashes.resize(height, 0);
        self.track_blanks(self.tracks);
    }

    /// Keep whether blanks are bare, from none known to be, or do not.
    pub fn track_blanks(&mut self, on: bool) {
        self.tracks = on;
        self.bare.clear();
        if on {
            self.bare.resize(self.planes.glyphs.len(), false);
        }
    }

    /// Whether a blank in cell `i` is known to hold no more than it shows.
    #[inline(always)]
    pub fn bare(&self, i: usize) -> bool {
        self.bare.get(i).is_some_and(|&bare| bare)
    }

    /// The pen cell `i` shows `glyph` with, if it does.
    #[inline(always)]
    pub fn kept(&self, i: usize, glyph: Glyph) -> Option<Pen> {
        (self.planes.glyphs[i] == glyph).then(|| self.planes.pens[i])
    }

    /// The first 64 of cells `range` that are [bare](Self::bare) if they are
    /// blank.
    #[inline]
    pub fn bare_mask(&self, range: Range<usize>) -> u64 {
        let bare = self.bare.get(range).unwrap_or_default();
        let bits = bare.iter().take(64).enumerate();
        bits.fold(0, |mask, (x, &bare)| mask | u64::from(bare) << x)
    }

    /// The hash [kept](Self::keep_hash) of row `y`, if it shows what it did
    /// then.
    pub fn hash(&self, y: usize) -> Option<u64> {
        self.hashes.get(y).copied().filter(|&hash| hash != 0)
    }

    /// Keep `hash` as that of what row `y` shows.
    pub fn keep_hash(&mut self, y: usize, hash: u64) {
        if let Some(kept) = self.hashes.get_mut(y) {
            *kept = hash;
        }
    }

    /// Every cell shows a default blank, bare.
    pub fn clear(&mut self) {
        self.planes.glyphs.fill(Glyph::SPACE);
        self.planes.pens.fill(Pen::DEFAULT);
        self.hashes.fill(0);
        self.bare.fill(true);
    }

    /// What any cell shows is not known.
    pub fn forget(&mut self) {
        self.planes.glyphs.fill(Glyph::UNKNOWN);
        self.hashes.fill(0);
    }

    /// What `cols` of row `y` show is not known, nor the rest of any wide
    /// glyph among them.
    pub fn forget_cells(&mut self, y: usize, cols: Range<usize>) {
        let row = y * self.width;
        let (mut lo, mut hi) = (row + cols.start, row + cols.end.min(self.width));
        if y >= self.hashes.len() || lo >= hi {
            return;
        }
        let glyphs = &mut self.planes.glyphs[..row + self.width];
        while lo > row && glyphs[lo].is_continuation() {
            lo -= 1;
        }
        while glyphs.get(hi).is_some_and(|glyph| glyph.is_continuation()) {
            hi += 1;
        }
        glyphs[lo..hi].fill(Glyph::UNKNOWN);
        self.hashes[y] = 0;
    }

    /// Row `y` shows `glyphs` in `pens` from column `x` on.
    #[inline(always)]
    pub fn write(&mut self, x: usize, y: usize, glyphs: &[Glyph], pens: &[Pen]) {
        if self.is_empty() {
            return;
        }
        self.keep_hash(y, 0);
        let i = y * self.width + x;
        if let ([glyph], [pen]) = (glyphs, pens) {
            // A lone cell is two moves, not two copy calls.
            self.planes.glyphs[i] = *glyph;
            self.planes.pens[i] = *pen;
            return;
        }
        self.planes.glyphs[i..i + glyphs.len()].copy_from_slice(glyphs);
        self.planes.pens[i..i + pens.len()].copy_from_slice(pens);
    }

    /// Cell `i` shows its glyph in `pen`, as it did, for all anyone sees.
    #[inline(always)]
    pub fn set_pen(&mut self, i: usize, pen: Pen) {
        self.planes.pens[i] = pen;
    }

    /// The blanks among `glyphs`, which go to `cells`, are bare or are not:
    /// a blank keeps the fields of the pen that writes it.
    #[inline]
    pub fn note_text(&mut self, cells: Range<usize>, glyphs: &[Glyph], bare: bool) {
        if !self.bare.is_empty() {
            note(&mut self.bare[cells], glyphs, bare);
        }
    }

    /// The blanks `cells` show were printed again, bare or not.
    pub fn note_reprint(&mut self, cells: Range<usize>, bare: bool) {
        if !self.bare.is_empty() {
            let glyphs = &self.planes.glyphs[cells.clone()];
            note(&mut self.bare[cells], glyphs, bare);
        }
    }

    /// `block` was erased with `pen`, which its blanks may hold.
    #[inline]
    pub fn note_erased(&mut self, block: &Block, pen: Option<Pen>) {
        if !self.bare.is_empty() {
            let bare = pen.is_some_and(|pen| !pen.hides());
            for cells in block.stretches(self.width) {
                self.bare[cells].fill(bare);
            }
        }
    }

    /// `block` shows blanks that look like `blank`.
    #[inline]
    pub fn blank(&mut self, block: &Block, blank: Pen) {
        self.cover(block, Glyph::SPACE, blank);
    }

    /// `block` shows `glyph` in `pen`.
    #[inline]
    fn cover(&mut self, block: &Block, glyph: Glyph, pen: Pen) {
        if self.is_empty() {
            return;
        }
        for cells in block.stretches(self.width) {
            self.planes.glyphs[cells.clone()].fill(glyph);
            self.planes.pens[cells].fill(pen);
        }
        self.hashes[block.rows.clone()].fill(0);
    }

    /// `block` shows `glyph` in `pen`, but a blank may keep the foreground
    /// of the cell it replaces.
    pub fn fill(&mut self, block: &Block, glyph: Glyph, pen: Pen, drawn: Pen) {
        if !self.bare.is_empty() {
            for i in block.stretches(self.width).flatten() {
                let (was, held) = (self.planes.glyphs[i], self.planes.pens[i]);
                self.bare[i] =
                    (was != Glyph::SPACE || self.bare[i]) && !drawn.hides() && !held.hides();
            }
        }
        self.cover(block, glyph, pen);
    }

    /// The cells of `block` also show from the row and column `to` on, as
    /// if they went through a buffer.
    pub fn carry(&mut self, block: &Block, to: (usize, usize)) {
        if self.is_empty() {
            return;
        }
        let w = self.width;
        if block.cols.len() == w {
            self.hashes.copy_within(block.rows.clone(), to.0);
            return self.carry_cells(block.rows.start * w..block.rows.end * w, to.0 * w);
        }
        // Rows go in order from the side the target overlaps, and each
        // row's copy takes care of its own overlap.
        let rows = block.rows.len();
        for k in 0..rows {
            let k = if to.0 > block.rows.start {
                rows - 1 - k
            } else {
                k
            };
            let from = block.cells(block.rows.start + k, w);
            self.carry_cells(from, (to.0 + k) * w + to.1);
        }
        self.hashes[to.0..to.0 + rows].fill(0);
    }

    #[inline(always)]
    fn carry_cells(&mut self, from: Range<usize>, to: usize) {
        self.planes.glyphs.copy_within(from.clone(), to);
        self.planes.pens.copy_within(from.clone(), to);
        if !self.bare.is_empty() {
            self.bare.copy_within(from, to);
        }
    }

    /// `change` was made to the look of `cols` of row `y`.
    pub fn restyle(&mut self, y: usize, cols: Range<usize>, change: Restyle) {
        let row = y * self.width;
        // Cells next to each other mostly look alike, and change alike.
        let (mut last, mut restyled, mut stays_bare) = (None, None, false);
        for i in row + cols.start..row + cols.end {
            let (glyph, pen, bare) = (self.planes.glyphs[i], self.planes.pens[i], self.bare(i));
            let blank = glyph == Glyph::SPACE;
            if last.replace((pen, blank, bare)) != Some((pen, blank, bare)) {
                restyled = change.apply(glyph, pen, bare);
                stays_bare = change
                    .held(glyph, pen, bare)
                    .is_some_and(|pen| !pen.hides());
            }
            if blank && bare {
                self.bare[i] = stays_bare;
            }
            match restyled {
                Some(pen) => self.planes.pens[i] = pen,
                None => self.planes.glyphs[i] = Glyph::UNKNOWN,
            }
        }
        self.keep_hash(y, 0);
    }

    /// The top `rows` rows left the image, which starts below them.
    pub fn release(&mut self, rows: usize) {
        if self.is_empty() {
            return;
        }
        let cells = ..rows * self.width;
        self.planes.glyphs.drain(cells);
        self.planes.pens.drain(cells);
        self.hashes.drain(..rows);
        if !self.bare.is_empty() {
            self.bare.drain(cells);
        }
    }

    /// The cells, for their glyphs and pens to be named anew; each is to
    /// show what it did.
    pub fn renamed(&mut self) -> &mut Planes {
        self.hashes.fill(0);
        &mut self.planes
    }
}

/// Each blank among `glyphs` is `bare` or is not.
fn note(held: &mut [bool], glyphs: &[Glyph], bare: bool) {
    for (held, _) in (held.iter_mut().zip(glyphs)).filter(|(_, glyph)| **glyph == Glyph::SPACE) {
        *held = bare;
    }
}

impl Block {
    /// The fewest stretches of cells it makes in a frame `width` wide: one,
    /// or one for each of its rows.
    #[inline(always)]
    fn stretches(&self, width: usize) -> impl Iterator<Item = Range<usize>> + use<> {
        let Range { start, end } = self.cols;
        let (step, rows) = if end - start == width {
            (self.rows.len().max(1), self.rows.clone())
        } else {
            (1, self.rows.clone())
        };
        rows.step_by(step)
            .map(move |y| y * width + start..(y + step - 1) * width + end)
    }
}
