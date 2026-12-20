//! Moving the cursor: to a cell, onto rows a band has yet to reach, and
//! past clusters only the terminal can measure.

use super::*;

impl Term {
    /// Move the cursor to `(x, y)` with the cheapest sequence. With
    /// `glyph_next`, a glyph follows right away, which lets a pending wrap
    /// carry the cursor to the next row for free.
    #[inline]
    pub fn move_to(&mut self, o: &mut Out<'_>, x: u16, y: u16, glyph_next: bool) {
        let from = match self.cursor {
            Cursor::At { x: cx, y: cy } if (cx, cy) == (x, y) => return,
            Cursor::At { x: cx, y: cy } => Some((false, (cx, cy))),
            Cursor::PendingWrap { y: cy }
                if self.caps.autowrap && glyph_next && (x, y) == (0, cy + 1) && self.holds(y) =>
            {
                // The glyph wraps there itself.
                self.cursor = Cursor::At { x, y };
                return;
            }
            Cursor::PendingWrap { y: cy } => Some((true, (self.width - 1, cy))),
            Cursor::Adrift { y: cy } => Some((true, (0, cy))),
            Cursor::Unknown => None,
        };
        let step = match (from, self.addressing) {
            (None, Addressing::Screen | Addressing::Shared) => {
                o.bytes.emit(Cup::new(y, x));
                self.cursor = Cursor::At { x, y };
                return;
            }
            // The band starts over on the cursor's row.
            (None, Addressing::Band { .. }) => (true, (0, 0)),
            (Some(from), _) => from,
        };
        if !self.holds(y) {
            return self.feed(o, step, x, y);
        }
        let (cr, from) = step;
        o.bytes
            .emit(self.caps.moves.step(cr, from, (x, y), self.width).1);
        self.cursor = Cursor::At { x, y };
    }
    /// The bytes [`move_to`](Self::move_to) writes to reach `(x, y)` of a
    /// screen with no glyph next.
    pub fn move_cost(&self, x: u16, y: u16) -> usize {
        let (cr, from) = match self.cursor {
            Cursor::At { x: cx, y: cy } if (cx, cy) == (x, y) => return 0,
            Cursor::At { x: cx, y: cy } => (false, (cx, cy)),
            Cursor::PendingWrap { y: cy } => (true, (self.width - 1, cy)),
            Cursor::Adrift { y: cy } => (true, (0, cy)),
            Cursor::Unknown => return Cup::new(y, x).encoded_len(),
        };
        self.caps.moves.step(cr, from, (x, y), self.width).0
    }
    /// Reach band row `y`, below the last the terminal holds, with line
    /// feeds from that last row's first column, then go on to column `x`.
    ///
    /// A feed at the foot of the screen scrolls, and with background color
    /// erase the row it brings in takes the pen's background, so the pen
    /// first becomes one that leaves default blanks.
    #[cold]
    fn feed(&mut self, o: &mut Out<'_>, (cr, from): (bool, (u16, u16)), x: u16, y: u16) {
        let Addressing::Band { reached } = self.addressing else {
            unreachable!("a screen holds every row");
        };
        let (moves, width) = (self.caps.moves, self.width);
        let last = reached.saturating_sub(1);
        let pen = self.erasing(Pen::DEFAULT);
        // Feed from the first column, or from the cursor's, which a line
        // feed keeps unless the host returns the carriage with it; then
        // cross the row by a move, or by printing again what it shows when
        // that is shorter still.
        let starts = [0, from.0].into_iter().filter(|&c| c == 0 || !cr).map(|c| {
            let (cost, down) = moves.step(cr, from, (c, last), width);
            (cost, down, if moves.onlcr() { 0 } else { c })
        });
        let moved = starts
            .clone()
            .map(|(cost, down, column)| {
                (
                    cost + moves.horizontal(column, x, width).0,
                    down,
                    column,
                    false,
                )
            })
            .min_by_key(|&(cost, ..)| cost)
            .unwrap();
        let printed = starts
            .filter_map(|(cost, down, column)| {
                let cells = self.reprint(pen, y, column, x)?;
                Some((cost + cells.len(), down, column, true))
            })
            .min_by_key(|&(cost, ..)| cost);
        let (_, down, column, reprint) = printed.filter(|p| p.0 < moved.0).unwrap_or(moved);
        o.bytes.emit(down);
        self.use_erase(o, Pen::DEFAULT);
        o.bytes
            .extend(std::iter::repeat_n(b'\n', usize::from(y - last)));
        match self.reprint(pen, y, column, x).filter(|_| reprint) {
            Some(cells) => o.bytes.emit(Scalars(cells)),
            None => o.bytes.emit(moves.horizontal(column, x, width).1),
        }
        self.addressing = Addressing::Band { reached: y + 1 };
        self.cursor = Cursor::At { x, y };
    }
    /// Cells `from..to` of row `y`, when printing them again with `pen`
    /// moves the cursor across them and changes nothing: each is a known
    /// one-byte glyph that `pen` draws as it is shown.
    fn reprint(&self, pen: Pen, y: u16, from: u16, to: u16) -> Option<&[Glyph]> {
        let row = usize::from(y) * self.w();
        let cells = row + usize::from(from)..row + usize::from(to);
        let glyphs = self.shown.glyphs.get(cells.clone())?;
        glyphs
            .iter()
            .zip(&self.shown.pens[cells])
            .all(|(&g, &p)| g.is_ascii() && pen.draws(g, p))
            .then_some(glyphs)
    }
    /// The cursor after drawing up to column `end` of row `y`: past the
    /// last column it waits to wrap, or without autowrap stays on it.
    #[inline(always)]
    pub(super) fn advance(&mut self, end: usize, y: u16) {
        self.cursor = if end < self.w() {
            Cursor::At { x: end as u16, y }
        } else if self.caps.autowrap {
            Cursor::PendingWrap { y }
        } else {
            Cursor::At {
                x: self.width - 1,
                y,
            }
        };
    }
    /// The first column left of `x` on row `y` that holds a cluster the
    /// terminal may draw at another width, past which no column has a name.
    pub(crate) fn uncertain_before(&self, clusters: &Clusters, x: u16, y: u16) -> Option<u16> {
        if !self.flow || !clusters.any_uncertain() {
            return None;
        }
        let row = usize::from(y) * self.w();
        let cells = self.shown.glyphs.get(row..row + usize::from(x))?;
        let at = cells
            .iter()
            .position(|g| g.cluster_index().is_some_and(|i| clusters.uncertain(i)))?;
        Some(at as u16)
    }
    /// Leave the cursor at column `x` of row `y`, past a cluster at column
    /// `from` that the terminal may draw at another width. Only such
    /// clusters are written again, so the terminal advances past each as
    /// it drew it; everything between moves the cursor by its width. A
    /// target inside a cluster stops at the cluster. Only the terminal knows
    /// the column the cursor ends on.
    pub(crate) fn walk(&mut self, o: &mut Out<'_>, from: u16, x: u16, y: u16) {
        self.move_to(o, from, y, false);
        let row = usize::from(y) * self.w();
        let mut x = row + usize::from(x);
        while x > row && self.shown.glyphs[x].is_continuation() {
            x -= 1;
        }
        let wrap = self.caps.autowrap;
        let mut at = row + usize::from(from);
        while at < x {
            let glyph = self.shown.glyphs[at];
            match glyph.cluster_index().filter(|&i| o.clusters.uncertain(i)) {
                Some(index) => {
                    if wrap {
                        crate::ansi::mode::Mode::AUTO_WRAP.push_reset(o.bytes);
                    }
                    self.set_pen(o, self.shown.pens[at]);
                    o.bytes.emit(ClusterText(o.clusters.get(index), glyph));
                    if wrap {
                        crate::ansi::mode::Mode::AUTO_WRAP.push_set(o.bytes);
                    }
                    at += usize::from(glyph.width());
                }
                None => {
                    let end = (at..x)
                        .find(|&i| {
                            self.shown.glyphs[i]
                                .cluster_index()
                                .is_some_and(|c| o.clusters.uncertain(c))
                        })
                        .unwrap_or(x);
                    o.bytes
                        .emit(crate::ansi::cursor::Cuf::new((end - at) as u16));
                    at = end;
                }
            }
        }
        self.reset_pen(o.bytes);
        self.cursor = Cursor::Adrift { y };
    }
}
