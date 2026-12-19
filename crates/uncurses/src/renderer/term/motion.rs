//! Moving the cursor: to a cell, and past clusters only the terminal can
//! measure.

use super::*;

impl Term {
    /// Move the cursor to `(x, y)` with the cheapest sequence. With
    /// `glyph_next`, a glyph follows right away, which lets a pending wrap
    /// carry the cursor to the next row for free.
    #[inline]
    pub fn move_to(&mut self, o: &mut Out<'_>, x: u16, y: u16, glyph_next: bool) {
        let (cr, from) = match self.cursor {
            Cursor::At { x: cx, y: cy } if (cx, cy) == (x, y) => return,
            Cursor::At { x: cx, y: cy } => (false, (cx, cy)),
            Cursor::PendingWrap { y: cy }
                if self.caps.autowrap && glyph_next && (x, y) == (0, cy + 1) =>
            {
                // The glyph wraps there itself.
                self.cursor = Cursor::At { x, y };
                return;
            }
            Cursor::PendingWrap { y: cy } => (true, (self.width - 1, cy)),
            Cursor::Adrift { y: cy } => (true, (0, cy)),
            Cursor::Unknown => {
                o.bytes.emit(Cup::new(y, x));
                self.cursor = Cursor::At { x, y };
                return;
            }
        };
        o.bytes
            .emit(self.caps.moves.step(cr, from, (x, y), self.width).1);
        self.cursor = Cursor::At { x, y };
    }
    /// The cursor after drawing up to column `end` of row `y`.
    #[inline(always)]
    pub(super) fn advance(&mut self, end: usize, y: u16) {
        self.cursor = if end == self.w() {
            Cursor::PendingWrap { y }
        } else {
            Cursor::At { x: end as u16, y }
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
