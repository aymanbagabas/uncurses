//! Moving the cursor: to a cell, onto rows a band has yet to reach, and
//! past clusters only the terminal can measure.

use super::moves::Then;
use super::*;

use crate::ansi::cursor::Cuf;
use crate::ansi::screen::{ClearTabs, Hts};
use crate::ansi::sequence::Control;

impl Term {
    /// Move the cursor to `(x, y)` with the cheapest sequence. With
    /// `glyph_next`, a glyph follows right away, which lets a pending wrap
    /// carry the cursor to the next row for free.
    #[inline]
    pub fn move_to(&mut self, o: &mut Out<'_>, x: u16, y: u16, glyph_next: bool) {
        let target = Some(Cursor::At { x, y });
        if self.cursor == target {
            return;
        }
        if !self.holds(y) {
            return self.feed(o, x, y);
        }
        let then = if glyph_next { Then::Glyph } else { Then::Edit };
        let (_, step) = self.step_to(self.caps.moves, self.cursor, (x, y), then);
        o.bytes.emit(step);
        self.cursor = target;
    }

    /// The cheapest step with `moves` from `cursor` to `to`, and the bytes
    /// it takes, with `then` written next.
    #[inline]
    fn step_to(
        &self,
        moves: Moves,
        cursor: Option<Cursor>,
        to: (u16, u16),
        then: Then,
    ) -> (usize, Step) {
        match cursor {
            Some(from) => moves.step(from, to, self.width, then),
            // The band starts over on the cursor's row.
            None if self.band() => moves.step(Cursor::Adrift { y: 0 }, to, self.width, then),
            None => {
                let cup = Cup::new(to.1, to.0);
                (cup.encoded_len(), Step::Absolute(cup, None))
            }
        }
    }

    /// The bytes [`move_to`](Self::move_to) writes to take `cursor` to
    /// `to` with no glyph next.
    #[inline]
    pub fn reach(&self, cursor: Option<Cursor>, to: (u16, u16)) -> usize {
        if cursor == Some(to.into()) {
            return 0;
        }
        self.step_to(self.caps.moves, cursor, to, Then::Edit).0
    }

    /// Give the terminal tab stops at `stops` along the cursor's row: by
    /// setting (HTS) the stops it lacks, or by clearing them all first
    /// (TBC 3) when it holds a stop to lose or its stops are not known. A
    /// stop is never cleared alone: the Linux console sets one for `CSI g`.
    pub fn set_tabs(&mut self, o: &mut Out<'_>, stops: Stops) {
        let (clear, set) = self.tab_edits(stops);
        let y = self.cursor.map_or(0, Cursor::row);
        // No tab moves while the stops change.
        self.know_tabs(None);
        o.bytes.emit(clear);
        for x in set {
            self.move_to(o, x, y, false);
            o.bytes.emit(Hts);
        }
        self.know_tabs(Some(stops));
    }

    /// The bytes [`set_tabs`](Self::set_tabs) writes.
    pub fn set_tabs_cost(&self, stops: Stops) -> usize {
        let (clear, set) = self.tab_edits(stops);
        let moves = self.caps.moves.with_stops(None);
        let y = self.cursor.map_or(0, Cursor::row);
        let mut from = None;
        set.map(|x| {
            let step = match from.replace(x) {
                Some(from) => moves.horizontal(from, x, self.width).0,
                None => self.step_to(moves, self.cursor, (x, y), Then::Edit).0,
            };
            step + Hts.encoded_len()
        })
        .sum::<usize>()
            + clear.encoded_len()
    }

    /// Whether all stops are cleared on the way to `stops`, when one held is
    /// to go or the held ones are not known, and the stops to set then.
    fn tab_edits(&self, stops: Stops) -> (Option<ClearTabs>, impl Iterator<Item = u16> + use<>) {
        let width = self.width;
        let held = self
            .tabs
            .filter(|held| held.minus(stops) == Stops::default());
        let set = stops.minus(held.unwrap_or_default());
        (
            held.is_none().then_some(ClearTabs),
            set.iter().take_while(move |&x| x < width),
        )
    }

    /// Reach band row `y`, below the last the terminal holds, with line
    /// feeds from that last row, then go on to column `x`.
    ///
    /// A feed at the foot of the screen scrolls, and with background color
    /// erase the row it brings in takes the pen's background, so the pen
    /// first becomes one that leaves default blanks.
    #[cold]
    fn feed(&mut self, o: &mut Out<'_>, x: u16, y: u16) {
        let Addressing::Band { reached } = self.addressing else {
            unreachable!("a screen holds every row");
        };
        self.use_erase(o, Pen::DEFAULT);
        let (moves, width) = (self.caps.moves, self.width);
        let last = reached.saturating_sub(1);
        let from = self.cursor.unwrap_or(Cursor::Adrift { y: 0 });
        // Feed from the first column, or from the cursor's, which a line
        // feed keeps unless the host returns the carriage with it; then
        // cross the row by a move, or by printing again what it shows when
        // that is shorter still.
        let starts = [Some(0), from.cell().map(|(x, _)| x)];
        let ways = starts.into_iter().flatten().flat_map(|start| {
            let (cost, down) = moves.step(from, (start, last), width, Then::Edit);
            let column = if moves.onlcr() { 0 } else { start };
            let (across, step) = moves.horizontal(column, x, width);
            let shown = self.reprint(y, column, x);
            [
                Some((cost + across, down, step, None)),
                shown.map(|cells| (cost + cells.len(), down, None, Some(Scalars(cells)))),
            ]
        });
        let cheapest = ways.flatten().min_by_key(|way| (way.0, way.3.is_some()));
        if let Some((_, down, step, cells)) = cheapest {
            o.bytes.emit((down, Lf.times(y - last), step, cells));
        }
        self.addressing = Addressing::Band { reached: y + 1 };
        self.cursor = Some(Cursor::At { x, y });
    }

    /// Cells `from..to` of row `y`, when printing them again with the
    /// terminal's pen moves the cursor across them and changes nothing: each
    /// is a known one-byte glyph that the pen draws as it is shown.
    fn reprint(&self, y: u16, from: u16, to: u16) -> Option<&[Glyph]> {
        let row = usize::from(y) * self.w();
        let cells = row + usize::from(from)..row + usize::from(to);
        let (glyphs, pen) = (self.shown.glyphs.get(cells.clone())?, self.pen?);
        glyphs
            .iter()
            .zip(&self.shown.pens[cells])
            .all(|(&g, &p)| g.is_ascii() && pen.draws(g, p))
            .then_some(glyphs)
    }

    /// Note that the terminal drew up to column `end` of row `y`: past the
    /// last column the cursor waits to wrap, or without autowrap stays on
    /// it.
    #[inline(always)]
    pub(super) fn advance(&mut self, end: u16, y: u16) {
        self.cursor = Some(Cursor::after(end, y, self.width, self.caps.autowrap));
    }

    /// Write what `write` does without autowrap, if the terminal has it on
    /// and `off` is set, and turn it on again.
    pub(super) fn without_autowrap(
        &mut self,
        o: &mut Out<'_>,
        off: bool,
        write: impl FnOnce(&mut Self, &mut Out<'_>),
    ) {
        let off = off && self.caps.autowrap;
        o.bytes.emit(off.then_some(ResetMode(Mode::AUTO_WRAP)));
        write(self, o);
        o.bytes.emit(off.then_some(SetMode(Mode::AUTO_WRAP)));
    }

    /// The first column left of `x` on row `y` that holds a cluster the
    /// terminal may draw at another width, past which no column has a name.
    pub(crate) fn uncertain_before(&self, clusters: &Clusters, x: u16, y: u16) -> Option<u16> {
        if !self.flow || !clusters.any_uncertain() {
            return None;
        }
        let row = usize::from(y) * self.w();
        let cells = self.shown.glyphs.get(row..row + usize::from(x))?;
        let at = cells.iter().position(|&glyph| clusters.uncertain(glyph))?;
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
        let mut end = row + usize::from(x);
        while end > row && self.shown.glyphs[end].is_continuation() {
            end -= 1;
        }
        let mut at = row + usize::from(from);
        while at < end {
            let glyph = self.shown.glyphs[at];
            if let Some(index) = glyph.cluster_index()
                && o.clusters.uncertain(glyph)
            {
                self.without_autowrap(o, true, |term, o| {
                    term.set_pen(o, term.shown.pens[at]);
                    o.bytes.emit(ClusterText(o.clusters.get(index), glyph));
                });
                at += usize::from(glyph.width());
                continue;
            }
            let certain = self.shown.glyphs[at..end]
                .iter()
                .take_while(|&&glyph| !o.clusters.uncertain(glyph))
                .count();
            o.bytes.emit(Cuf::new(certain as u16));
            at += certain;
        }
        self.reset_pen(o.bytes);
        self.cursor = Some(Cursor::Adrift { y });
    }
}
