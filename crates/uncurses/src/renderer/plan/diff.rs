//! Comparing the painted frame with the shown one, and pricing what
//! differs.
//!
//! Every scan here turns cells into masks, sixty-four to a word, a bit set
//! where a cell answers yes. Runs of changes and the gaps between them are
//! then bit scans, and pricing a row costs about a word comparison per cell
//! however its changes fall.

use std::ops::{Deref, Range};

use super::super::canvas::Planes;
use super::super::lanes::{self, Eight, below, ones};
use super::super::{Glyph, Pen};

/// Cells compared per step when skipping an unchanged stretch.
const CHUNK: usize = 8;

/// Cells a scan looks at one at a time before it reads whole words: runs
/// of changes, and of blanks, are mostly shorter.
const PROBE: usize = 8;

/// About the bytes a cursor move between two stretches of a row costs.
pub(super) const MOVE: usize = 4;

/// What one cell holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Cell(pub Glyph, pub Pen);

impl Cell {
    pub const BLANK: Self = Self::blank(Pen::DEFAULT);

    /// A blank that looks like `pen`.
    pub const fn blank(pen: Pen) -> Self {
        Self(Glyph::SPACE, pen)
    }
}

/// A stretch of cells of one frame, as the words of its two planes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Cells<'a> {
    glyphs: &'a [u32],
    pens: &'a [u64],
}

impl<'a> Cells<'a> {
    #[inline(always)]
    pub fn of(
        planes: &'a Planes<impl Deref<Target = [Glyph]>, impl Deref<Target = [Pen]>>,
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

    #[inline(always)]
    pub fn cell(self, x: usize) -> Cell {
        Cell(Glyph(self.glyphs[x]), Pen(self.pens[x]))
    }

    /// A bit for each of the first 64 cells whose words `holds` takes, from
    /// bit 0. Eight cells at a time fill a byte of it, which vectorizes.
    #[inline(always)]
    fn mask(self, holds: impl Fn(u32, u64) -> bool) -> u64 {
        let byte = |glyphs: &[u32], pens: &[u64]| {
            let cells = glyphs.iter().zip(pens).enumerate();
            cells.fold(0, |bits, (x, (&g, &p))| bits | u64::from(holds(g, p)) << x)
        };
        let cells = self.get(0..self.len().min(64));
        let ((glyphs, g), (pens, p)) = (cells.glyphs.as_chunks::<8>(), cells.pens.as_chunks::<8>());
        let rest = byte(g, p).checked_shl(8 * glyphs.len() as u32);
        let whole = glyphs.iter().zip(pens).enumerate();
        whole.fold(rest.unwrap_or(0), |mask, (k, (g, p))| {
            mask | byte(g, p) << (8 * k)
        })
    }

    /// The first 64 cells that hold `cell`.
    #[inline(always)]
    pub fn matching(self, cell: Cell) -> u64 {
        self.mask(|glyph, pen| (glyph == cell.0.0) & (pen == cell.1.0))
    }

    /// The first 64 cells that hold `glyph`, with any pen.
    #[inline(always)]
    pub fn glyph_mask(self, glyph: Glyph) -> u64 {
        let (glyphs, last) = self.glyphs[..self.len().min(64)].as_chunks::<8>();
        let rest = last
            .iter()
            .rev()
            .fold(0, |bits, &g| bits << 1 | u64::from(g == glyph.0));
        let rest = rest.checked_shl(8 * glyphs.len() as u32).unwrap_or(0);
        glyphs.iter().enumerate().fold(rest, |mask, (k, g)| {
            mask | lanes::holding(g, glyph.0) << (8 * k)
        })
    }

    /// The first 64 cells whose glyph is not one byte of printable ASCII: a
    /// scalar of several bytes, a cluster, or a continuation.
    #[inline(always)]
    pub fn wide(self) -> u64 {
        self.mask(|glyph, _| glyph.wrapping_sub(1) >= 0x7F)
    }

    /// The cell among `range` to look for elsewhere: the first of a word of
    /// them that is not a blank, which there are too many of to tell much.
    #[inline]
    pub fn telling(self, range: Range<usize>) -> usize {
        let blanks = self.get(range.clone()).glyph_mask(Glyph::SPACE);
        let x = range.start + blanks.trailing_ones() as usize;
        if range.contains(&x) { x } else { range.start }
    }

    /// Whether every one of them is `cell`.
    #[inline]
    pub fn all(self, cell: Cell) -> bool {
        self.leading(cell) == self.len()
    }

    /// How many from the start are `cell`.
    #[inline]
    pub fn leading(self, cell: Cell) -> usize {
        first(
            self.len(),
            |x| self.cell(x) != cell,
            |word| !self.get(word).matching(cell),
        )
    }

    /// How many at the end are `cell`.
    #[inline]
    pub fn trailing(self, cell: Cell) -> usize {
        self.len()
            - past_last(
                self.len(),
                |x| self.cell(x) != cell,
                |word| !self.get(word).matching(cell),
            )
    }

    /// How many of them are `cell`.
    #[inline]
    pub fn count(self, cell: Cell) -> usize {
        let word = |at: usize| self.get(at..self.len().min(at + 64)).matching(cell);
        let words = (0..self.len()).step_by(64);
        words.map(|at| word(at).count_ones() as usize).sum()
    }

    /// The first stretch of more than eight equal cells from column `x` on,
    /// which a terminal erases or repeats in one sequence.
    pub fn next_run(self, mut x: usize) -> Option<Range<usize>> {
        while x + 1 < self.len() {
            // Bit `i`: cell `x + i` equals the one after it, and then, it
            // and the seven after it all do.
            let beside = Pair {
                next: self.get(x..self.len() - 1),
                shown: self.get(x + 1..self.len()),
            };
            let n = beside.len().min(64);
            let mut same = !beside.changed() & below(n);
            for shift in [1, 2, 4] {
                same &= same >> shift;
            }
            if same != 0 {
                let start = x + same.trailing_zeros() as usize;
                let run = self.get(start..self.len());
                return Some(start..start + run.leading(self.cell(start)));
            }
            x += (n - 1).clamp(1, 57);
        }
        None
    }

    /// The first 64 cells that are not `blank`, whose bytes
    /// [`Drawn::bytes`] counts over any part of them.
    #[inline]
    pub fn drawn(self, blank: Cell) -> Drawn<'a> {
        let cells = self.get(0..self.len().min(64));
        Drawn {
            cells,
            drawn: !cells.matching(blank) & below(cells.len()),
            wide: cells.wide(),
        }
    }

    /// About the bytes drawing every cell that is not `blank` takes, as
    /// [`Price`] counts them.
    #[inline]
    pub fn drawn_bytes(self, blank: Cell) -> usize {
        let word = |at: usize| self.get(at..self.len().min(at + 64)).drawn(blank);
        (0..self.len())
            .step_by(64)
            .map(|at| word(at).bytes(0..64))
            .sum()
    }

    /// About the bytes the glyphs of `cells` take, those of them in `wide`
    /// more or less than one.
    #[inline(always)]
    fn bytes(self, cells: u64, wide: u64) -> usize {
        let ascii = (cells & !wide).count_ones() as usize;
        ones(cells & wide).fold(ascii, |bytes, x| bytes + glyph_bytes(Glyph(self.glyphs[x])))
    }

    /// About the bytes passing from each of the cells `drawn` to the next
    /// takes: the gap printed again, or a move, whichever is less.
    #[inline(always)]
    fn gaps(self, drawn: u64, wide: u64) -> usize {
        if drawn == 0 {
            return 0;
        }
        let mut between = !drawn & below(end_of(drawn)) & !below(drawn.trailing_zeros() as usize);
        if between & wide != 0 {
            let mut bytes = 0;
            while between != 0 {
                let start = between.trailing_zeros() as usize;
                let gap = below(start + run_of(between >> start)) & !below(start);
                bytes += self.bytes(gap, wide).min(MOVE);
                between &= !gap;
            }
            return bytes;
        }
        // A byte a cell, up to a move: so many cells as are among the first
        // of their gap.
        let (mut next, mut printed) = (drawn, 0);
        for _ in 0..MOVE {
            next = next << 1 & between;
            printed |= next;
        }
        printed.count_ones() as usize
    }

    /// A hash of what the cells hold and in what order, never zero.
    ///
    /// Every cell adds the product of its two halves, each offset by its
    /// column, so all columns count, and the sum vectorizes.
    #[inline]
    pub fn hash(self) -> u64 {
        const COLUMN: [u32; 2] = [0x9E37_79B1, 0xC2B2_AE3D];
        const PEN: u32 = 0x85EB_CA77;
        let cells = self.glyphs.iter().zip(self.pens);
        let (hash, _) = cells.fold((0, COLUMN), |(hash, [a, b]), (&glyph, &pen)| {
            let ink = (pen as u32).wrapping_add(((pen >> 32) as u32).wrapping_mul(PEN));
            let (glyph, ink) = (glyph.wrapping_add(a), ink.wrapping_add(b));
            let hash = u64::wrapping_add(hash, u64::from(glyph) * u64::from(ink));
            (hash, [a.wrapping_add(COLUMN[0]), b.wrapping_add(COLUMN[1])])
        });
        hash.max(1)
    }
}

/// The bit after the highest one set in `mask`.
#[inline(always)]
pub(super) fn end_of(mask: u64) -> usize {
    64 - mask.leading_zeros() as usize
}

/// How many of the lowest bits of `mask` are set in a row.
#[inline(always)]
fn run_of(mask: u64) -> usize {
    mask.trailing_ones() as usize
}

/// The first of `len` cells that is a hit, or `len`. `hit` looks at one,
/// for the few a scan mostly ends within, and `hits` at a word of them.
#[inline(always)]
fn first(len: usize, hit: impl Fn(usize) -> bool, hits: impl Fn(Range<usize>) -> u64) -> usize {
    let mut at = len.min(PROBE);
    if let Some(x) = (0..at).find(|&x| hit(x)) {
        return x;
    }
    while at < len {
        let end = len.min(at + 64);
        let hits = hits(at..end) & below(end - at);
        if hits != 0 {
            return at + hits.trailing_zeros() as usize;
        }
        at = end;
    }
    len
}

/// The cell after the last of `len` that is a hit, or 0, as [`first`].
#[inline(always)]
fn past_last(len: usize, hit: impl Fn(usize) -> bool, hits: impl Fn(Range<usize>) -> u64) -> usize {
    let mut end = len;
    if end > 0 && hit(end - 1) {
        return end;
    }
    while end > 0 {
        let at = end.saturating_sub(64);
        let hits = hits(at..end) & below(end - at);
        if hits != 0 {
            return at + end_of(hits);
        }
        end = at;
    }
    0
}

/// The cells of a stretch of at most 64 that are drawn, those that are
/// not a given blank, so the bytes of any part of them are a popcount away.
#[derive(Debug, Clone, Copy)]
pub(super) struct Drawn<'a> {
    cells: Cells<'a>,
    drawn: u64,
    /// The cells whose glyphs are not ASCII.
    wide: u64,
}

impl Drawn<'_> {
    #[inline(always)]
    fn among(&self, range: Range<usize>) -> u64 {
        self.drawn & below(range.end) & !below(range.start)
    }

    /// The drawn cells among `range`, from the first to past the last.
    #[inline]
    pub fn ends(&self, range: Range<usize>) -> Option<Range<usize>> {
        let drawn = self.among(range);
        (drawn != 0).then(|| drawn.trailing_zeros() as usize..end_of(drawn))
    }

    /// About the bytes crossing the blanks between the drawn cells among
    /// `range` takes.
    #[inline]
    pub fn gaps(&self, range: Range<usize>) -> usize {
        self.cells.gaps(self.among(range), self.wide)
    }

    /// About the bytes drawing the drawn cells among `range` takes.
    #[inline]
    pub fn bytes(&self, range: Range<usize>) -> usize {
        self.cells.bytes(self.among(range), self.wide)
    }
}

/// Where the cells of a [`Pair`] differ: a bit for each whose glyphs do, and
/// for each whose pens do.
#[derive(Debug, Clone, Copy)]
pub(super) struct Differences {
    pub glyphs: u64,
    pub pens: u64,
}

/// Cells to draw, and as many the terminal shows to draw them over. The two
/// stretches need not stand in the same place in their frames.
#[derive(Debug, Clone, Copy)]
pub(super) struct Pair<'a> {
    pub next: Cells<'a>,
    pub shown: Cells<'a>,
}

impl<'a> Pair<'a> {
    #[inline(always)]
    pub fn len(self) -> usize {
        self.next.len()
    }

    #[inline(always)]
    pub fn get(self, range: Range<usize>) -> Self {
        Self {
            next: self.next.get(range.clone()),
            shown: self.shown.get(range),
        }
    }

    /// Whether nothing is left to draw.
    #[inline(always)]
    pub fn same(self) -> bool {
        self.next == self.shown
    }

    #[inline(always)]
    fn differs(self, x: usize) -> bool {
        self.next.cell(x) != self.shown.cell(x)
    }

    /// Where the first 64 cells differ, in each plane.
    #[inline(always)]
    pub fn differences(self) -> Differences {
        let Self { next, shown } = self.get(0..self.len().min(64));
        let (glyphs, last) = next.glyphs.as_chunks::<8>();
        let (pens, _) = next.pens.as_chunks::<8>();
        let (old, _) = shown.glyphs.as_chunks::<8>();
        let (saved, _) = shown.pens.as_chunks::<8>();
        let mut all = Differences { glyphs: 0, pens: 0 };
        for (k, (((g, p), old), saved)) in glyphs.iter().zip(pens).zip(old).zip(saved).enumerate() {
            let (glyphs, pens) = lanes::compare(g, p, old, saved);
            all.glyphs |= glyphs << (8 * k);
            all.pens |= pens << (8 * k);
        }
        for x in next.len() - last.len()..next.len() {
            all.glyphs |= u64::from(next.glyphs[x] != shown.glyphs[x]) << x;
            all.pens |= u64::from(next.pens[x] != shown.pens[x]) << x;
        }
        all
    }

    /// Give `each` eight cells of these in turn, and then what is left.
    #[inline(always)]
    pub fn each_eight(self, mut each: impl FnMut(Eight)) {
        let (g, g_rest) = self.next.glyphs.as_chunks();
        let (p, p_rest) = self.next.pens.as_chunks();
        let (old, old_rest) = self.shown.glyphs.as_chunks();
        let (saved, saved_rest) = self.shown.pens.as_chunks();
        for ((g, p), (old, saved)) in g.iter().zip(p).zip(old.iter().zip(saved)) {
            each(Eight::of(g, p, old, saved));
        }
        if !g_rest.is_empty() {
            let glyphs = |some: &[u32]| std::array::from_fn(|x| some.get(x).copied().unwrap_or(0));
            let pens = |some: &[u64]| std::array::from_fn(|x| some.get(x).copied().unwrap_or(0));
            each(Eight::of(
                &glyphs(g_rest),
                &pens(p_rest),
                &glyphs(old_rest),
                &pens(saved_rest),
            ));
        }
    }

    /// The first 64 cells that differ.
    #[inline(always)]
    pub fn changed(self) -> u64 {
        self.changed_and_wide().0
    }

    /// The first 64 cells that differ, and from the same reads, those whose
    /// glyph to draw is not one byte of printable ASCII.
    #[inline(always)]
    fn changed_and_wide(self) -> (u64, u64) {
        let Self { next, shown } = self.get(0..self.len().min(64));
        let (glyphs, _) = next.glyphs.as_chunks::<8>();
        let (pens, _) = next.pens.as_chunks::<8>();
        let (old, _) = shown.glyphs.as_chunks::<8>();
        let (saved, _) = shown.pens.as_chunks::<8>();
        let (mut changed, mut wide) = (0, 0);
        for (k, (((g, p), old), saved)) in glyphs.iter().zip(pens).zip(old).zip(saved).enumerate() {
            let (c, w) = lanes::classify(g, p, old, saved);
            changed |= c << (8 * k);
            wide |= w << (8 * k);
        }
        for (x, glyph) in next.glyphs.iter().enumerate().skip(8 * glyphs.len()) {
            changed |= u64::from(self.differs(x)) << x;
            wide |= u64::from(glyph.wrapping_sub(1) >= 0x7F) << x;
        }
        (changed, wide)
    }

    /// The first cell that differs, or the length.
    ///
    /// Equal stretches are skipped a chunk at a time: each plane's chunk of
    /// words compares as one block of bytes.
    #[inline]
    pub fn first_change(self) -> usize {
        // The next change is often a few cells away.
        let mut at = self.len().min(PROBE);
        if let Some(x) = (0..at).find(|&x| self.differs(x)) {
            return x;
        }
        while at + CHUNK <= self.len() && self.get(at..at + CHUNK).same() {
            at += CHUNK;
        }
        (at..self.len())
            .find(|&x| self.differs(x))
            .unwrap_or(self.len())
    }

    /// The cell after the last that differs, or 0.
    #[inline]
    pub fn last_change(self) -> usize {
        past_last(
            self.len(),
            |x| self.differs(x),
            |word| self.get(word).changed(),
        )
    }

    /// The cells around cell `x` a fill of blanks in `pen` may lie beneath:
    /// blanks that look like it, and text to draw on that ground.
    #[inline]
    pub fn ground_around(self, x: usize, pen: Pen) -> Range<usize> {
        let bits = pen.ground_bits();
        let off = |x: usize| {
            self.next.pens[x] & bits != pen.0
                || self.next.glyphs[x] != Glyph::SPACE.0 && !self.differs(x)
        };
        let all_off = |cells: Self| {
            let ground = cells.next.mask(|_, over| over & bits == pen.0);
            !ground | !cells.next.glyph_mask(Glyph::SPACE) & !cells.changed()
        };
        let (before, from) = (self.get(0..x), self.get(x..self.len()));
        past_last(x, off, |word| all_off(before.get(word)))
            ..x + first(from.len(), |i| off(x + i), |word| all_off(from.get(word)))
    }

    /// About the bytes drawing what differs takes: those of each changed
    /// cell's glyph, and for each unchanged gap between two of them, the
    /// cheaper of printing it again and a move.
    #[inline]
    pub fn cost(self) -> usize {
        self.cost_within(usize::MAX)
    }

    /// The [cost](Self::cost), or, once it passes `limit`, some lower price
    /// above it.
    #[inline]
    pub fn cost_within(self, limit: usize) -> usize {
        let mut price = Price::new(self, 0);
        while !price.done() && price.cost() <= limit {
            price.step();
        }
        price.cost()
    }

    /// About the bytes making the terminal show it takes: a move and what
    /// differs, or none when nothing does. Past `limit`, some price above it.
    #[inline]
    pub fn repair(self, limit: usize) -> usize {
        match self.cost_within(limit) {
            0 => 0,
            cost => MOVE + cost,
        }
    }
}

/// A [`Pair::cost`] worked out a word of cells at a time. The price so
/// far only grows, so it bounds the whole price from below, and several
/// prices can be raced: the cheapest so far takes the next step, and once
/// one is done, every other still at or above it has lost.
#[derive(Debug, Clone, Copy)]
pub(super) struct Price<'a> {
    cells: Pair<'a>,
    at: usize,
    /// The cells the next step prices, which double up to a word: a price
    /// that loses the race early has read few of them.
    stride: usize,
    cost: usize,
    /// The bytes of the unchanged cells since the last change, or `None`
    /// before the first.
    gap: Option<usize>,
    /// The first changed cell, once found.
    first: Option<usize>,
}

impl<'a> Price<'a> {
    /// The price of drawing `cells`, from `fixed` bytes.
    #[inline]
    pub fn new(cells: Pair<'a>, fixed: usize) -> Self {
        Self {
            cells,
            at: 0,
            stride: 16,
            cost: fixed,
            gap: None,
            first: None,
        }
    }

    /// The same price, with the cursor `gap` cells before the first one:
    /// reaching a change costs a move, or printing the gap again.
    #[inline]
    pub fn with_gap(mut self, gap: usize) -> Self {
        self.gap = Some(gap);
        self
    }

    /// The price so far.
    #[inline(always)]
    pub fn cost(&self) -> usize {
        self.cost
    }

    /// The first changed cell among those priced so far.
    #[inline(always)]
    pub fn first(&self) -> Option<usize> {
        self.first
    }

    /// Whether every cell is priced.
    #[inline(always)]
    pub fn done(&self) -> bool {
        self.at >= self.cells.len()
    }

    /// Price the next stride of cells: the changed ones, the gaps between
    /// them, and the one before them, which may have begun strides ago.
    #[inline]
    pub fn step(&mut self) {
        let cells = self
            .cells
            .get(self.at..self.cells.len().min(self.at + self.stride));
        let (changed, wide) = cells.changed_and_wide();
        let bytes = |range: Range<usize>| {
            cells
                .next
                .bytes(below(range.end) & !below(range.start), wide)
        };
        if changed == 0 {
            if let Some(gap) = &mut self.gap {
                *gap += bytes(0..cells.len());
            }
        } else {
            let first = changed.trailing_zeros() as usize;
            self.first.get_or_insert(self.at + first);
            self.cost += self.gap.map_or(0, |gap| (gap + bytes(0..first)).min(MOVE))
                + cells.next.bytes(changed, wide)
                + cells.next.gaps(changed, wide);
            self.gap = Some(bytes(end_of(changed)..cells.len()));
        }
        self.at += cells.len();
        self.stride = (2 * self.stride).min(64);
    }
}

/// About the bytes a cluster's text takes, which the glyph does not hold.
const CLUSTER_BYTES: usize = 4;

/// About the bytes drawing `glyph` writes: a scalar's UTF-8 bytes, none for
/// a continuation, which its glyph draws, and [`CLUSTER_BYTES`] for a
/// cluster.
#[inline]
pub(super) fn glyph_bytes(glyph: Glyph) -> usize {
    match glyph.cluster_index() {
        Some(_) => CLUSTER_BYTES,
        None => glyph.utf8().1,
    }
}

#[cfg(test)]
mod tests {
    use super::super::look::Look;
    use super::*;

    /// The price as a cell-at-a-time count.
    fn slow_cost(pair: Pair) -> usize {
        let (mut cost, mut gap) = (0, None::<usize>);
        for x in 0..pair.len() {
            let bytes = glyph_bytes(pair.next.cell(x).0);
            if pair.differs(x) {
                cost += bytes + gap.map_or(0, |gap| gap.min(MOVE));
                gap = Some(0);
            } else if let Some(gap) = &mut gap {
                *gap += bytes;
            }
        }
        cost
    }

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
            let mut shown = Planes::filled(n, Glyph::SPACE, Pen::DEFAULT);
            let mut next = shown.clone();
            // Changes in clumps, so gaps of every length occur.
            let density = random() % 8;
            for x in 0..n {
                // A wide glyph that replaced another leaves continuations
                // that agree in both frames.
                if random() % 13 == 0 {
                    next.glyphs[x] = Glyph::CONTINUATION;
                    shown.glyphs[x] = Glyph::CONTINUATION;
                    continue;
                }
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
            let all = Pair {
                next: Cells::of(&next, 0..n),
                shown: Cells::of(&shown, 0..n),
            };
            let cost = all.cost();
            assert_eq!(cost, slow_cost(all));
            let capped = all.cost_within(5);
            assert!(capped == cost || (cost > 5 && capped > 5));

            let cells = all.next;
            let (is, blank) = (|x: usize| cells.cell(x) == Cell::BLANK, Cell::BLANK);
            assert_eq!(cells.all(blank), (0..n).all(is));
            assert_eq!(cells.leading(blank), (0..n).take_while(|&x| is(x)).count());
            assert_eq!(
                cells.trailing(blank),
                (0..n).rev().take_while(|&x| is(x)).count()
            );
            let bytes = |range: Range<usize>| -> usize {
                let drawn = range.filter(|&x| !is(x));
                drawn.map(|x| glyph_bytes(next.glyphs[x])).sum()
            };
            assert_eq!(cells.drawn_bytes(blank), bytes(0..n));
            let head = cells.drawn(blank);
            for (lo, hi) in [(0, n.min(64)), (n.min(64) / 3, n.min(64) / 2)] {
                assert_eq!(head.bytes(lo..hi), bytes(lo..hi));
                let marks: Vec<usize> = (lo..hi).filter(|&x| !is(x)).collect();
                let ends = marks.first().map(|&a| a..marks.last().unwrap() + 1);
                assert_eq!(head.ends(lo..hi), ends);
                let gaps: usize = marks.windows(2).map(|w| (w[1] - w[0] - 1).min(MOVE)).sum();
                assert_eq!(head.gaps(lo..hi), gaps);
            }
            for x in [0, n / 2] {
                let run = (x..n).find_map(|lo| {
                    let same = |&x: &usize| cells.cell(x) == cells.cell(lo);
                    let len = (lo..n).take_while(same).count();
                    (len > 8).then_some(lo..lo + len)
                });
                assert_eq!(cells.next_run(x), run);
            }
            for from in [0, n / 3, n / 2] {
                for to in [n, (2 * n / 3).max(from)] {
                    let (part, len) = (all.get(from..to), to - from);
                    let last = (0..len).rev().find(|&x| part.differs(x));
                    assert_eq!(part.last_change(), last.map_or(0, |x| x + 1));
                    let first = (0..len).find(|&x| part.differs(x));
                    assert_eq!(part.first_change(), first.unwrap_or(len));
                    assert_eq!(part.same(), first.is_none());
                    // One look answers the same of the whole row.
                    let mut look = Look::default();
                    look.clear(n);
                    look.take(all, from..to);
                    let settled =
                        |&x: &usize| !part.differs(x) && !part.next.cell(x).0.is_continuation();
                    let settled = (0..len).find(settled).unwrap_or(len);
                    assert_eq!(look.first_settled(from..to), from + settled);
                    assert_eq!(look.first_change(from..to), from + first.unwrap_or(len));
                    assert_eq!(look.last_change(from..to), from + part.last_change());
                    // Any one change, and any swap, changes the hash.
                    assert_eq!(part.next.hash() == part.shown.hash(), part.same());
                }
            }
        }
    }
}
