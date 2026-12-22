//! Comparing the painted frame with the shown one, and pricing what
//! differs.
//!
//! Every scan here reads whole words of both planes. Equal stretches are
//! skipped a chunk at a time, and a price is worked out from a mask of the
//! changed cells, sixty-four to a word: the changed runs and the gaps
//! between them are found with bit scans, so pricing a row costs about a
//! word comparison per cell however its changes fall.

use std::ops::Range;

use super::super::canvas::{Planes, View};

/// Cells compared per step when skipping an unchanged stretch.
const CHUNK: usize = 8;

/// Cells a scan looks at one at a time before it reads whole words: runs
/// of changes, and of blanks, are mostly shorter.
const PROBE: usize = 8;

/// About the bytes a cursor move between two stretches of a row costs.
pub(super) const MOVE: usize = 4;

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

    /// The glyph word of cell `x`.
    #[inline(always)]
    pub fn glyph(self, x: usize) -> u32 {
        self.glyphs[x]
    }

    /// The pen word of cell `x`.
    #[inline(always)]
    pub fn pen(self, x: usize) -> u64 {
        self.pens[x]
    }

    /// Whether cell `x` holds this glyph and pen.
    #[inline(always)]
    pub fn holds(self, x: usize, glyph: u32, pen: u64) -> bool {
        self.glyphs[x] == glyph && self.pens[x] == pen
    }

    /// Whether every cell is `glyph` with `pen`, eight cells to a step.
    #[inline]
    pub fn all_are(self, glyph: u32, pen: u64) -> bool {
        let ((gc, gr), (pc, pr)) = (self.glyphs.as_chunks::<8>(), self.pens.as_chunks::<8>());
        gc.iter().zip(pc).all(|(g, p)| {
            g.iter()
                .zip(p)
                .fold(true, |all, (&g, &p)| all & (g == glyph) & (p == pen))
        }) && gr.iter().zip(pr).all(|(&g, &p)| g == glyph && p == pen)
    }

    /// How many cells from the start are `glyph` with `pen`.
    #[inline]
    pub fn leading(self, glyph: u32, pen: u64) -> usize {
        // A short stretch is found one cell at a time.
        let probe = self.len().min(PROBE);
        if let Some(x) = (0..probe).find(|&x| !self.holds(x, glyph, pen)) {
            return x;
        }
        let mut at = probe;
        while at < self.len() {
            let len = (self.len() - at).min(64);
            let other = !self.get(at..at + len).matching(glyph, pen);
            let x = other.trailing_zeros() as usize;
            if x < len {
                return at + x;
            }
            at += len;
        }
        self.len()
    }

    /// How many cells at the end are `glyph` with `pen`.
    #[inline]
    pub fn trailing(self, glyph: u32, pen: u64) -> usize {
        let mut end = self.len();
        if end > 0 && !self.holds(end - 1, glyph, pen) {
            return 0;
        }
        while end > 0 {
            let at = end.saturating_sub(64);
            let other = !self.get(at..end).matching(glyph, pen) & below(end - at);
            if other != 0 {
                return self.len() - (at + 64 - other.leading_zeros() as usize);
            }
            end = at;
        }
        self.len()
    }

    /// The cells among the first `len.min(64)` that are not `glyph` with
    /// `pen`, whose bytes [`Drawn::bytes`] counts over any part of them.
    #[inline]
    pub fn drawn_mask(self, glyph: u32, pen: u64) -> Drawn<'a> {
        let n = self.len().min(64);
        let cells = self.get(0..n);
        let ((gc, gr), (pc, pr)) = (cells.glyphs.as_chunks::<8>(), cells.pens.as_chunks::<8>());
        let (mut same, mut wide) = (0, 0);
        for (k, (g, p)) in gc.iter().zip(pc).enumerate() {
            let (mut s, mut v) = (0, 0);
            for j in 0..8 {
                s |= u64::from((g[j] == glyph) & (p[j] == pen)) << j;
                v |= u64::from(g[j].wrapping_sub(1) >= 0x7F) << j;
            }
            same |= s << (8 * k);
            wide |= v << (8 * k);
        }
        let base = 8 * gc.len();
        for (j, (&g, &p)) in gr.iter().zip(pr).enumerate() {
            same |= u64::from((g == glyph) & (p == pen)) << (base + j);
            wide |= u64::from(g.wrapping_sub(1) >= 0x7F) << (base + j);
        }
        let drawn = !same & below(n);
        Drawn {
            cells,
            drawn,
            wide: drawn & wide,
        }
    }

    /// About the bytes drawing every cell that is not `glyph` with `pen`
    /// takes, as [`Price`] counts them.
    #[inline]
    pub fn drawn_bytes(self, glyph: u32, pen: u64) -> usize {
        let mut bytes = 0;
        let mut at = 0;
        while at < self.len() {
            let len = (self.len() - at).min(64);
            let cells = self.get(at..at + len);
            let other = !cells.matching(glyph, pen) & below(len);
            bytes += other.count_ones() as usize;
            let mut wide = other & cells.wide_bytes();
            while wide != 0 {
                bytes = (bytes + glyph_bytes(cells.glyph(wide.trailing_zeros() as usize)))
                    .saturating_sub(1);
                wide &= wide - 1;
            }
            at += len;
        }
        bytes
    }

    /// A bit for each of the first `len.min(64)` cells, from bit 0, set
    /// where the glyph is not one byte of printable ASCII: a scalar of
    /// several bytes, a cluster, or a continuation.
    #[inline(always)]
    fn wide_bytes(self) -> u64 {
        let n = self.len().min(64);
        let (chunks, rest) = self.glyphs[..n].as_chunks::<8>();
        let mut mask = 0;
        for (k, chunk) in chunks.iter().enumerate() {
            let mut byte = 0;
            for (j, &g) in chunk.iter().enumerate() {
                byte |= u64::from(g.wrapping_sub(1) >= 0x7F) << j;
            }
            mask |= byte << (8 * k);
        }
        for (j, &g) in rest.iter().enumerate() {
            mask |= u64::from(g.wrapping_sub(1) >= 0x7F) << (8 * chunks.len() + j);
        }
        mask
    }

    /// A bit for each of the first `len.min(64)` cells, from bit 0, set
    /// where the cell holds `glyph`, with any pen.
    #[inline(always)]
    pub fn glyph_mask(self, glyph: u32) -> u64 {
        let n = self.len().min(64);
        let (chunks, rest) = self.glyphs[..n].as_chunks::<8>();
        let mut mask = 0;
        for (k, chunk) in chunks.iter().enumerate() {
            let mut byte = 0;
            for (j, &g) in chunk.iter().enumerate() {
                byte |= u64::from(g == glyph) << j;
            }
            mask |= byte << (8 * k);
        }
        for (j, &g) in rest.iter().enumerate() {
            mask |= u64::from(g == glyph) << (8 * chunks.len() + j);
        }
        mask
    }

    /// A bit for each of the first `len.min(64)` cells, from bit 0, set
    /// where the cell is `glyph` with `pen`.
    #[inline(always)]
    pub fn matching(self, glyph: u32, pen: u64) -> u64 {
        let n = self.len().min(64);
        let (g, p) = (&self.glyphs[..n], &self.pens[..n]);
        let ((gc, gr), (pc, pr)) = (g.as_chunks::<8>(), p.as_chunks::<8>());
        let mut mask = 0;
        for (k, (g, p)) in gc.iter().zip(pc).enumerate() {
            let mut byte = 0;
            for j in 0..8 {
                byte |= u64::from((g[j] == glyph) & (p[j] == pen)) << j;
            }
            mask |= byte << (8 * k);
        }
        let base = 8 * gc.len();
        for (j, (&g, &p)) in gr.iter().zip(pr).enumerate() {
            mask |= u64::from((g == glyph) & (p == pen)) << (base + j);
        }
        mask
    }

    /// A bit for each of the first `len.min(64)` cells, from bit 0, set
    /// where the stretches differ. The cells are compared eight at a time
    /// into a byte of the mask, which vectorizes.
    #[inline(always)]
    fn changed(self, other: Self) -> u64 {
        self.changed_and_wide(other).0
    }

    /// The first stretch of more than eight equal cells from column `x` on,
    /// which a terminal erases or repeats in one sequence.
    pub fn next_run(self, mut x: usize) -> Option<Range<usize>> {
        while x + 1 < self.len() {
            let n = (self.len() - x - 1).min(64);
            // Bit `i`: cell `x + i` equals the one after it, and then, it
            // and the seven after it all do.
            let cells = self.get(x..self.len());
            let mut same = !cells.changed(cells.get(1..cells.len())) & below(n);
            for shift in [1, 2, 4] {
                same &= same >> shift;
            }
            if same != 0 {
                let start = x + same.trailing_zeros() as usize;
                let run = self.get(start..self.len());
                return Some(start..start + run.leading(self.glyph(start), self.pen(start)));
            }
            x += (n - 1).clamp(1, 57);
        }
        None
    }

    /// [`changed`](Self::changed), and from the same reads, a bit for each
    /// cell whose glyph is not one byte of printable ASCII: a scalar of
    /// several bytes, a cluster, or a continuation.
    #[inline(always)]
    fn changed_and_wide(self, other: Self) -> (u64, u64) {
        let n = self.len().min(other.len()).min(64);
        let (g, p) = (&self.glyphs[..n], &self.pens[..n]);
        let (sg, sp) = (&other.glyphs[..n], &other.pens[..n]);
        let ((gc, gr), (pc, pr)) = (g.as_chunks::<8>(), p.as_chunks::<8>());
        let ((sgc, sgr), (spc, spr)) = (sg.as_chunks::<8>(), sp.as_chunks::<8>());
        let (mut changed, mut wide) = (0, 0);
        for (k, (((g, p), sg), sp)) in gc.iter().zip(pc).zip(sgc).zip(spc).enumerate() {
            let (c, v) = crate::renderer::lanes::classify(g, p, sg, sp);
            changed |= c << (8 * k);
            wide |= v << (8 * k);
        }
        let base = 8 * gc.len();
        for (j, (((g, p), sg), sp)) in gr.iter().zip(pr).zip(sgr).zip(spr).enumerate() {
            changed |= u64::from((g != sg) | (p != sp)) << (base + j);
            wide |= u64::from(g.wrapping_sub(1) >= 0x7F) << (base + j);
        }
        (changed, wide)
    }
}

/// The low `n` bits, for `n` up to 64.
#[inline(always)]
fn below(n: usize) -> u64 {
    1u64.checked_shl(n as u32).map_or(u64::MAX, |bit| bit - 1)
}

/// The cells of a stretch of at most 64 that are drawn, those that are
/// not a given blank, so the bytes of any part of them are a popcount away.
#[derive(Debug, Clone, Copy)]
pub(super) struct Drawn<'a> {
    cells: Cells<'a>,
    drawn: u64,
    /// The drawn cells whose glyphs are not ASCII.
    wide: u64,
}

impl Drawn<'_> {
    /// The drawn cells among `range`, from the first to past the last.
    #[inline]
    pub fn ends(&self, range: Range<usize>) -> Option<Range<usize>> {
        let drawn = self.drawn & below(range.end) & !below(range.start);
        (drawn != 0).then(|| drawn.trailing_zeros() as usize..64 - drawn.leading_zeros() as usize)
    }

    /// About the bytes crossing the stretches of blanks between the drawn
    /// cells among `range` takes: each printed again, or passed by a move
    /// of `per_move` bytes, whichever is fewer.
    #[inline]
    pub fn gaps(&self, range: Range<usize>, per_move: usize) -> usize {
        let mut drawn = self.drawn & below(range.end) & !below(range.start);
        let mut cost = 0;
        let mut last = drawn.trailing_zeros();
        drawn &= drawn.wrapping_sub(1);
        while drawn != 0 {
            let at = drawn.trailing_zeros();
            cost += ((at - last - 1) as usize).min(per_move);
            last = at;
            drawn &= drawn - 1;
        }
        cost
    }

    /// About the bytes drawing the drawn cells among `range` takes.
    #[inline]
    pub fn bytes(&self, range: Range<usize>) -> usize {
        let part = below(range.end) & !below(range.start);
        let mut bytes = (self.drawn & part).count_ones() as usize;
        let mut wide = self.wide & part;
        while wide != 0 {
            bytes = (bytes + glyph_bytes(self.cells.glyph(wide.trailing_zeros() as usize)))
                .saturating_sub(1);
            wide &= wide - 1;
        }
        bytes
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

/// The first cell in `from..to` where the frames agree and the painted one
/// starts a glyph, or `to`: where a changed stretch ends, with the
/// continuations of its glyphs taken in, which agree in both frames
/// whenever a wide glyph replaces another.
#[inline]
pub(super) fn first_settled(next: &View<'_>, shown: &Planes, from: usize, to: usize) -> usize {
    const CONTINUATION: u32 = super::Glyph::CONTINUATION.0;
    let (next, shown) = (Cells::of(next, from..to), Cells::of(shown, from..to));
    let probe = next.len().min(PROBE);
    if let Some(x) = (0..probe).find(|&x| next.same_at(shown, x) && next.glyph(x) != CONTINUATION) {
        return from + x;
    }
    let mut at = probe;
    while at < next.len() {
        let len = (next.len() - at).min(64);
        let cells = next.get(at..at + len);
        let settled =
            !cells.changed(shown.get(at..at + len)) & !cells.glyph_mask(CONTINUATION) & below(len);
        if settled != 0 {
            return from + at + settled.trailing_zeros() as usize;
        }
        at += len;
    }
    to
}

/// The cell after the last one in `from..to` where the frames differ, or
/// `from`.
#[inline]
pub(super) fn last_difference(next: &View<'_>, shown: &Planes, from: usize, to: usize) -> usize {
    let (next, shown) = (Cells::of(next, from..to), Cells::of(shown, from..to));
    let mut end = next.len();
    if end > 0 && !next.same_at(shown, end - 1) {
        return to;
    }
    while end > 0 {
        let at = end.saturating_sub(64);
        let changed = next.get(at..end).changed(shown.get(at..end));
        if changed != 0 {
            return from + at + 64 - changed.leading_zeros() as usize;
        }
        end = at;
    }
    from
}

/// About the bytes drawing what differs in `from..to` takes; see
/// [`cost_between`].
#[inline]
pub(super) fn change_cost(
    next: &View<'_>,
    shown: &Planes,
    range: Range<usize>,
    per_move: usize,
    limit: usize,
) -> usize {
    cost_between(
        Cells::of(next, range.clone()),
        Cells::of(shown, range),
        per_move,
        limit,
    )
}

/// About the bytes drawing what differs between two stretches takes: the
/// bytes of each changed cell's glyph, and for each unchanged gap between
/// two of them, the cheaper of printing it again and a move, `per_move`.
///
/// The stretches need not be aligned in their frames. Once the price passes
/// `limit`, the count stops and some price above `limit` comes back.
#[inline]
pub(super) fn cost_between(next: Cells, shown: Cells, per_move: usize, limit: usize) -> usize {
    let mut price = Price::new(next, shown, per_move, 0);
    while !price.done() && price.cost() <= limit {
        price.step();
    }
    price.cost()
}

/// A [`cost_between`] worked out a word of cells at a time. The price so
/// far only grows, so it bounds the whole price from below, and several
/// prices can be raced: the cheapest so far takes the next step, and once
/// one is done, every other still at or above it has lost.
#[derive(Debug, Clone, Copy)]
pub(super) struct Price<'a> {
    next: Cells<'a>,
    shown: Cells<'a>,
    per_move: usize,
    at: usize,
    /// The cells the next step prices, which double up to a word: a price
    /// that loses the race early has read few of them.
    stride: usize,
    cost: usize,
    /// The unchanged cells since the last change, or `None` before the
    /// first.
    gap: Option<usize>,
    /// The first changed cell, once found.
    first: Option<usize>,
}

impl<'a> Price<'a> {
    /// The price of drawing `next` over `shown`, from `fixed` bytes.
    #[inline]
    pub fn new(next: Cells<'a>, shown: Cells<'a>, per_move: usize, fixed: usize) -> Self {
        let n = next.len().min(shown.len());
        Self {
            next: next.get(0..n),
            shown: shown.get(0..n),
            per_move,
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
        self.at >= self.next.len()
    }

    /// Price the next stride of cells: the changed runs in it and the gaps
    /// before them, found with bit scans. Both count bytes, a byte a cell
    /// and then the rest of the bytes of the few glyphs that are not ASCII.
    #[inline]
    pub fn step(&mut self) {
        let len = (self.next.len() - self.at).min(self.stride);
        self.stride = (2 * self.stride).min(64);
        let range = self.at..self.at + len;
        let next = self.next.get(range.clone());
        let (mut changed, wide) = next.changed_and_wide(self.shown.get(range));
        // The bytes of cells `lo..hi` beyond one each.
        let extra = |lo: usize, hi: usize| -> isize {
            let mut cells = wide & below(hi) & !below(lo);
            let mut extra = 0;
            while cells != 0 {
                extra += glyph_bytes(next.glyph(cells.trailing_zeros() as usize)) as isize - 1;
                cells &= cells - 1;
            }
            extra
        };
        if self.first.is_none() && changed != 0 {
            self.first = Some(self.at + changed.trailing_zeros() as usize);
        }
        let mut x = 0;
        while changed != 0 {
            let unchanged = changed.trailing_zeros() as usize;
            if let Some(gap) = self.gap {
                let gap = gap.saturating_add_signed(unchanged as isize + extra(x, x + unchanged));
                self.cost += gap.min(self.per_move);
            }
            changed >>= unchanged;
            // A run of changes, which may fill the word.
            let run = (!changed).trailing_zeros() as usize;
            let (lo, hi) = (x + unchanged, x + unchanged + run);
            self.cost = self
                .cost
                .saturating_add_signed(run as isize + extra(lo, hi));
            changed = changed.checked_shr(run as u32).unwrap_or(0);
            x = hi;
            self.gap = Some(0);
        }
        if let Some(gap) = &mut self.gap {
            *gap = gap.saturating_add_signed((len - x) as isize + extra(x, len));
        }
        self.at += len;
    }
}

/// About the bytes a cluster's text takes, which the glyph does not hold.
const CLUSTER_BYTES: usize = 4;

/// About the bytes drawing glyph word `glyph` writes: a scalar's UTF-8
/// bytes, none for a continuation, which its glyph draws, and
/// [`CLUSTER_BYTES`] for a cluster.
#[inline]
pub(super) fn glyph_bytes(glyph: u32) -> usize {
    let glyph = super::super::Glyph(glyph);
    match glyph.cluster_index() {
        Some(_) => CLUSTER_BYTES,
        None => glyph.utf8().1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::{Glyph, Pen};

    /// The price as a cell-at-a-time count.
    fn slow_cost(next: &Planes, shown: &Planes, per_move: usize) -> usize {
        let (mut cost, mut gap) = (0, None::<usize>);
        for x in 0..next.glyphs.len() {
            if next.glyphs[x] != shown.glyphs[x] || next.pens[x] != shown.pens[x] {
                cost += glyph_bytes(next.glyphs[x].0) + gap.map_or(0, |g| g.min(per_move));
                gap = Some(0);
            } else if let Some(g) = &mut gap {
                *g += glyph_bytes(next.glyphs[x].0);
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
            for per_move in [0, 1, 4, 9] {
                let all = Cells::of(&next, 0..n);
                let cost = cost_between(all, Cells::of(&shown, 0..n), per_move, usize::MAX);
                assert_eq!(cost, slow_cost(&next, &shown, per_move));
                let capped = cost_between(all, Cells::of(&shown, 0..n), per_move, 5);
                assert!(capped == cost || (cost > 5 && capped > 5));
            }
            let all = Cells::of(&next, 0..n);
            let is = |x: usize| next.glyphs[x] == Glyph::SPACE && next.pens[x] == Pen::DEFAULT;
            let (space, default) = (Glyph::SPACE.0, Pen::DEFAULT.0);
            assert_eq!(
                all.leading(space, default),
                (0..n).take_while(|&x| is(x)).count()
            );
            assert_eq!(all.all_are(space, default), (0..n).all(is));
            let drawn = (0..n)
                .filter(|&x| !is(x))
                .map(|x| glyph_bytes(next.glyphs[x].0));
            assert_eq!(all.drawn_bytes(space, default), drawn.sum::<usize>());
            let head = all.drawn_mask(space, default);
            for (lo, hi) in [(0, n.min(64)), (n.min(64) / 3, n.min(64) / 2)] {
                let part = all.get(lo..hi).drawn_bytes(space, default);
                assert_eq!(head.bytes(lo..hi), part);
                let marks: Vec<usize> = (lo..hi).filter(|&x| !is(x)).collect();
                let ends = marks.first().map(|&a| a..marks.last().unwrap() + 1);
                assert_eq!(head.ends(lo..hi), ends);
                let gaps: usize = marks.windows(2).map(|w| (w[1] - w[0] - 1).min(4)).sum();
                assert_eq!(head.gaps(lo..hi, 4), gaps);
            }
            for x in [0, n / 2] {
                let same = |i: usize| (next.glyphs[i], next.pens[i]);
                let run = (x..n).find_map(|lo| {
                    let len = (lo..n).take_while(|&i| same(i) == same(lo)).count();
                    (len > 8).then_some(lo..lo + len)
                });
                assert_eq!(all.next_run(x), run);
            }
            assert_eq!(
                all.trailing(space, default),
                (0..n).rev().take_while(|&x| is(x)).count()
            );
            for from in [0, n / 3, n / 2] {
                for to in [n, (2 * n / 3).max(from)] {
                    let differs = |i: usize| {
                        next.glyphs[i] != shown.glyphs[i] || next.pens[i] != shown.pens[i]
                    };
                    let first = (from..to)
                        .find(|&i| !differs(i) && !next.glyphs[i].is_continuation())
                        .unwrap_or(to);
                    assert_eq!(first_settled(&next.view(), &shown, from, to), first);
                    let last = (from..to)
                        .rev()
                        .find(|&i| differs(i))
                        .map_or(from, |i| i + 1);
                    assert_eq!(last_difference(&next.view(), &shown, from, to), last);
                    let first = (from..to).find(|&i| differs(i)).unwrap_or(to);
                    assert_eq!(first_difference(&next.view(), &shown, from, to), first);
                }
            }
        }
    }
}
