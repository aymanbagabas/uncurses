//! Scrolling rows that moved instead of repainting them.
//!
//! A log that grows by a line, a list that moves by one entry, and a pager
//! that scrolls all repaint every row they move, unless the terminal moves
//! them. Before the row pass, a render looks for a stretch of rows that the
//! painted frame holds a fixed distance from where the shown frame has
//! them, scrolls that, and leaves the row pass to paint what scrolling
//! exposed or failed to line up. When frames are presented at once,
//! separate stretches moving the same distance can share one scroll when
//! repairing the rows between them costs less than the extra rows save.
//!
//! Distances come from the [votes](Votes) of the rows that changed, and
//! what lands is then verified by comparing cells, so a hash collision
//! costs a wasted comparison and never a wrong frame.

use std::ops::Range;

use super::super::lanes::below;
use super::Pass;
use super::diff::{Cell, MOVE, Pair};
use super::votes::{Votes, best_start, best_stretch};
use crate::renderer::Optimizations;
use crate::renderer::term::{Block, Shift, ShiftPlan};

/// The fewest unchanged cells in a row that read as content the frame
/// keeps, rather than a few its new text shares by chance.
const MIN_KEPT: usize = 3;

/// The narrowest band of columns worth scrolling as a pane.
const MIN_PANE: usize = 4;

/// How many stretches of changed columns to each side of a pane may move
/// along with it.
const NEAR: usize = 2;

/// What repairing a row may cost beyond repainting it before how much more
/// no longer matters.
const SLACK: usize = 8 * MOVE;

/// The scrolls a frame may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scrolls {
    /// None: rows that moved are repainted.
    None,
    /// Blocks whose every row lands where it belongs. A scroll moves every
    /// column of its rows, so these move nothing that should stay, and a
    /// terminal showing the frame as it arrives shows nothing out of place.
    Exact,
    /// Also blocks joined across rows that the scroll leaves to repair,
    /// which only a frame presented at once hides.
    Repaired,
}

/// Rows that land where they belong when they scroll, `changed` of which
/// need not be painted then.
#[derive(Debug, Clone)]
struct Stretch {
    rows: Range<usize>,
    changed: usize,
    /// The bytes it saves once rows among them are repaired. Rows that all
    /// land exactly need no repair, and mostly pay without a price each.
    repaired: Option<usize>,
}

/// A scroll of `stretch` that saves `net` bytes.
struct Offer {
    stretch: Stretch,
    distance: isize,
    shift: Shift,
    plan: ShiftPlan,
    net: usize,
}

impl Offer {
    /// On equal savings, a repaired stretch that opens downward leaves the
    /// last repair at the end of the reading order.
    fn rank(&self) -> (usize, bool) {
        (
            self.net,
            self.stretch.repaired.is_some() && self.distance > 0,
        )
    }
}

/// Columns beside a pane that move along with it.
#[derive(Debug, Clone, Copy)]
struct Along {
    /// The edge of the scroll that takes them in.
    edge: usize,
    /// About the bytes that saves.
    saved: isize,
    /// Whether some of them are drawn again after.
    repairs: bool,
}

impl Pass<'_> {
    /// Scroll a block of rows that moved, when that is cheaper than
    /// repainting them.
    pub(super) fn scroll_moved_rows(&mut self, changed: usize, scrolls: Scrolls) {
        // A screen scrolls whole on any terminal; a band only by lines.
        if self.term.band() && !self.term.caps.has(Optimizations::IL_DL) {
            return;
        }
        if changed == 2 {
            // Two rows cannot cast two votes for a distance. Only a scroll
            // up leaves the lower row last, where the cursor goes on.
            let y = self.damage.iter().position(|s| s.changed());
            if let Some(y) = y
                && self.damage[y + 1].changed()
                && self.over(y, y + 1, 0..self.w()).same()
            {
                let pair = Stretch {
                    rows: y..y + 1,
                    changed: 1,
                    repaired: None,
                };
                if let Some(offer) = self.offer_scroll(pair, 1, scrolls) {
                    self.scroll(offer, scrolls, true);
                }
            }
            return;
        }
        let mut votes = std::mem::take(&mut self.scratch.votes);
        votes.open(self.h());
        for y in 0..self.h() {
            if self.damage[y].changed() {
                votes.note(y, self.shown_hash(y), self.painted_hash(y));
            }
        }
        // The best-voted distances get a verified stretch each, best first,
        // until one covers every changed row, those it exposes among them,
        // which are painted either way.
        let mut best: Option<Offer> = None;
        for distance in votes.distances() {
            let Some(stretch) = self.verified_stretch(&votes, distance, scrolls) else {
                continue;
            };
            let covers = stretch.changed + distance.unsigned_abs() >= changed;
            if let Some(offer) = self.offer_scroll(stretch, distance, scrolls)
                && best.as_ref().is_none_or(|best| offer.rank() > best.rank())
            {
                best = Some(offer);
            }
            if covers {
                break;
            }
        }
        self.scratch.votes = votes;
        if let Some(offer) = best {
            let mended = offer.stretch.repaired.is_some();
            self.scroll(offer, scrolls, mended);
        }
    }

    /// What scrolling `stretch` into place from `distance` rows away saves,
    /// if it does and `scrolls` lets it.
    fn offer_scroll(
        &mut self,
        stretch: Stretch,
        distance: isize,
        scrolls: Scrolls,
    ) -> Option<Offer> {
        let shift = Shift::onto(stretch.rows.clone(), 0..self.w(), distance);
        let opened = shift.moved().opened;
        if scrolls == Scrolls::Exact && self.blanks_kept_cells(&opened, distance) {
            return None;
        }
        let plan = self.term.plan_shift(&shift)?;
        let cost = plan.cost + self.exposure(&opened);
        // Repainting a changed row takes at least a move and a cell, which
        // settles most stretches without pricing their rows.
        let floor = stretch.changed * (MOVE + 1);
        let saved = if stretch.repaired.is_some() || floor <= cost {
            self.gain(&stretch)
        } else {
            floor
        };
        (saved > cost && self.owns(&shift.block)).then(|| Offer {
            stretch,
            distance,
            shift,
            plan,
            net: saved - cost,
        })
    }

    /// Scroll as `offer` has it. With `advance`, a blank that ended the
    /// changes of the bottom row it opens is still drawn, so the cursor goes
    /// on through it as it would have.
    fn scroll(&mut self, offer: Offer, scrolls: Scrolls, advance: bool) {
        let Offer {
            stretch,
            distance,
            shift,
            plan,
            ..
        } = offer;
        let (block, opened) = (&shift.block, shift.moved().opened);
        self.scratch.repaired |= scrolls == Scrolls::Repaired
            && (stretch.repaired.is_some() || self.blanks_kept_cells(&opened, distance));
        let bottom = block.rows.end - 1;
        let blank = (advance && distance > 0 && self.damage[bottom].changed())
            .then(|| self.row(bottom))
            .and_then(|row| {
                let last = row.last_change().checked_sub(1)?;
                (row.next.cell(last) == Cell::BLANK).then_some(last)
            });
        self.shift(&shift, plan);
        if let Some(x) = blank {
            self.term.shown.forget_cells(bottom, x..x + 1);
        }
        if stretch.repaired.is_some() {
            self.look_again(block.rows.clone());
        } else {
            self.damage[stretch.rows].fill(super::Span::CLEAN);
            self.look_again(opened.rows);
        }
    }

    /// Scroll the columns of each pane whose rows moved, where the terminal
    /// confines a scroll to columns: a file tree beside an editor, a
    /// message list beside its channels, one side of a split.
    ///
    /// Panes are found as bands of columns that changed on some row, with
    /// unchanged columns between them, such as a border. The rows of each
    /// that is not the whole width vote for the distance they moved, and
    /// only those that land where they belong scroll, as a scroll that goes
    /// out without synchronized output must.
    ///
    /// Any other terminal scrolls whole rows, and what stood still beside
    /// the pane is drawn again, when `scrolls` allows for repairs.
    pub(super) fn scroll_panes(&mut self, scrolls: Scrolls) {
        let caps = self.term.caps;
        // Rectangles and margins name rows, which a band's have not.
        let confined = !self.term.band()
            && (caps.has(Optimizations::RECT)
                || caps.has(Optimizations::SLRM | Optimizations::CSR | Optimizations::SU_SD));
        let whole =
            caps.has(Optimizations::CSR | Optimizations::SU_SD) || caps.has(Optimizations::IL_DL);
        if !confined && !(whole && scrolls == Scrolls::Repaired) {
            return;
        }
        let (w, h) = (self.w(), self.h());
        let mut columns = std::mem::take(&mut self.scratch.columns);
        columns.clear();
        columns.resize(w.div_ceil(64), 0);
        for y in 0..h {
            let cols = self.changed_cols(y);
            let row = self.row(y);
            let words = columns.iter_mut().zip((0..w).step_by(64));
            for (word, x) in (words.take(cols.end.div_ceil(64))).skip(cols.start / 64) {
                *word |= row.get(x..w.min(x + 64)).changed();
            }
        }
        let runs = |at: usize| set_run(&columns, at);
        let panes: Vec<_> = std::iter::successors(runs(0), |last| runs(last.end)).collect();
        let mut votes = std::mem::take(&mut self.scratch.votes);
        for (k, cols) in panes.iter().enumerate() {
            if cols.len() < MIN_PANE || cols.len() == w {
                continue;
            }
            votes.open(h);
            for y in 0..h {
                let band = self.over(y, y, cols.clone());
                if self.damage[y].changed() && !band.same() {
                    votes.note(y, band.shown.hash(), band.next.hash());
                }
            }
            // Of as many votes, only comparing cells tells which it was.
            votes.distances().any(|distance| {
                if confined {
                    self.scroll_pane(&votes, &panes, k, distance, scrolls)
                } else {
                    self.scroll_around_pane(distance)
                }
            });
        }
        self.scratch.votes = votes;
        self.scratch.columns = columns;
    }

    /// Scroll the longest stretch of rows of pane `k` of `panes` that moved
    /// `distance` rows, when that saves bytes, and return whether it does.
    ///
    /// What is beside the pane may move along. The blanks and borders up to
    /// an edge of the screen change nothing and leave the scroll fewer
    /// margins to name, and beyond them may stand columns that moved the
    /// same way: the line numbers of an editor.
    fn scroll_pane(
        &mut self,
        votes: &Votes,
        panes: &[Range<usize>],
        k: usize,
        distance: isize,
        scrolls: Scrolls,
    ) -> bool {
        let cols = &panes[k];
        let (mut rows, mut from) = (0..0, 0);
        while let Some(landed) = self.next_landed(votes, cols, distance, from) {
            from = landed.end;
            if landed.len() > rows.len() {
                rows = landed;
            }
        }
        if rows.is_empty() {
            return false;
        }
        // What comes along with the edge of the pane at `own` out at each of
        // the next panes' far edges, at that of the screen, and where it is.
        let along = |own: usize, edge: usize| {
            let beside = own.min(edge)..own.max(edge);
            self.along(edge, &rows, beside, distance, scrolls)
        };
        let within = along(cols.start, cols.end).map_or(0, |pane| pane.saved);
        let before = panes[..k].iter().rev().map(|pane| pane.start);
        let after = panes[k + 1..].iter().map(|pane| pane.end);
        let left = before.take(NEAR).chain([0, cols.start]);
        let left: Vec<_> = left.filter_map(|x| along(cols.start, x)).collect();
        let right = after.take(NEAR).chain([self.w(), cols.end]);
        let right: Vec<_> = right.filter_map(|x| along(cols.end, x)).collect();
        let mut best: Option<(usize, Shift, ShiftPlan, bool)> = None;
        for (left, right) in left.iter().flat_map(|l| right.iter().map(move |r| (l, r))) {
            let saved = (within + left.saved + right.saved) as usize;
            let least = best.as_ref().map_or(0, |&(saved, ..)| saved);
            let reached = left.edge..right.edge;
            let shift = Shift::onto(rows.clone(), reached.clone(), distance);
            let opened = shift.moved().opened;
            if saved <= least
                || reached != *cols
                    && scrolls == Scrolls::Exact
                    && self.blanks_kept_cells(&opened, distance)
            {
                continue;
            }
            let Some(plan) = self.term.plan_shift(&shift) else {
                continue;
            };
            let mut cost = plan.cost;
            if plan.blanks() {
                cost += self.exposure(&opened);
            }
            if saved > cost + least && self.owns(&shift.block) && !self.cuts(&shift.block) {
                best = Some((saved - cost, shift, plan, left.repairs || right.repairs));
            }
        }
        let Some((_, shift, plan, repairs)) = best else {
            return false;
        };
        self.scratch.repaired |= repairs;
        self.shift(&shift, plan);
        self.look_again(shift.block.rows);
        true
    }

    /// What it saves that the cells in `cols` of `rows` come along from
    /// `distance` rows away, for a pane's scroll to reach `edge`. `None`
    /// where it saves nothing but takes repairs, or takes some that
    /// `scrolls` leaves no room for.
    fn along(
        &self,
        edge: usize,
        rows: &Range<usize>,
        cols: Range<usize>,
        distance: isize,
        scrolls: Scrolls,
    ) -> Option<Along> {
        let mut along = Along {
            edge,
            saved: 0,
            repairs: false,
        };
        for y in rows.clone().filter(|_| !cols.is_empty()) {
            let from = self.source(y, distance)?;
            let left = self.over(y, from, cols.clone()).repair(usize::MAX);
            if left > 0 && scrolls == Scrolls::Exact {
                return None;
            }
            along.repairs |= left > 0;
            along.saved += self.over(y, y, cols.clone()).repair(usize::MAX) as isize;
            along.saved -= left as isize;
        }
        (along.saved > 0 || !along.repairs).then_some(along)
    }

    /// Scroll the whole rows that moving `distance` rows saves the most
    /// bytes on, though what stood still in them is drawn again: a file
    /// tree costs less than the text of the editor beside it. Returns
    /// whether any do.
    fn scroll_around_pane(&mut self, distance: isize) -> bool {
        let gains = (0..self.h()).map(|y| self.mended(y, distance, usize::MAX));
        let Some((rows, gain)) = best_stretch(gains) else {
            return false;
        };
        let shift = Shift::onto(rows.clone(), 0..self.w(), distance);
        let Some(plan) = self.term.plan_shift(&shift) else {
            return false;
        };
        let cost = plan.cost + self.exposure(&shift.moved().opened);
        if gain as usize <= cost || !self.owns(&shift.block) {
            return false;
        }
        // What stood still beside the pane moves too, to be drawn again.
        self.scratch.repaired = true;
        self.shift(&shift, plan);
        self.look_again(shift.block.rows);
        true
    }

    /// The row painted row `y` moves from, `distance` rows away.
    fn source(&self, y: usize, distance: isize) -> Option<usize> {
        y.checked_add_signed(distance).filter(|&y| y < self.h())
    }

    /// The bytes that moving row `y` into place from `distance` rows away
    /// and repairing it saves on repainting it. Beyond `slack` more than
    /// repainting costs, the loss is only known to be that.
    fn mended(&mut self, y: usize, distance: isize, slack: usize) -> Option<isize> {
        let from = self.source(y, distance)?;
        let before = self.repaint_cost(y);
        let moved = self.over(y, from, 0..self.w());
        Some(before as isize - moved.repair(before.saturating_add(slack)) as isize)
    }

    /// The next rows, from `start` on, whose cells in `cols` are those
    /// shown `distance` rows away. Only a changed row that moved from
    /// another starts such a stretch, which clean rows then join.
    fn next_landed(
        &self,
        votes: &Votes,
        cols: &Range<usize>,
        distance: isize,
        start: usize,
    ) -> Option<Range<usize>> {
        let lands = |&y: &usize| {
            self.source(y, distance)
                .is_some_and(|from| self.over(y, from, cols.clone()).same())
        };
        let seed = (start..self.h()).find(|y| {
            self.source(*y, distance)
                .is_some_and(|from| votes.lands(*y, from))
                && lands(y)
        })?;
        let before = (start..seed).rev().take_while(lands).count();
        let after = (seed + 1..self.h()).take_while(lands).count();
        Some(seed - before..seed + 1 + after)
    }

    /// The stretch of rows that saves the most of those that moved
    /// `distance`: one that lands exactly, or with repairs, several and the
    /// rows between and beside them.
    ///
    /// Stretches join from the first on: each either starts anew or extends
    /// the best that ends before it. One alone is never priced.
    fn verified_stretch(
        &mut self,
        votes: &Votes,
        distance: isize,
        scrolls: Scrolls,
    ) -> Option<Stretch> {
        let cols = 0..self.w();
        let next = |pass: &Self, from| {
            let rows = pass.next_landed(votes, &cols, distance, from)?;
            Some(Stretch {
                changed: rows.clone().filter(|&y| votes.changed(y)).count(),
                rows,
                repaired: None,
            })
        };
        let mut best = next(self, 0)?;
        let mut last = best.clone();
        while let Some(mut stretch) = next(self, last.rows.end) {
            if scrolls == Scrolls::Repaired {
                let credit = self.gain(&last);
                let repairs = self.repairs(last.rows.end..stretch.rows.start, distance, credit);
                if repairs < credit {
                    stretch.repaired = Some(self.gain(&stretch) + credit - repairs);
                    stretch.rows.start = last.rows.start;
                    stretch.changed += last.changed;
                }
            }
            if self.gain(&stretch) > self.gain(&best) {
                best = stretch.clone();
            }
            last = stretch;
        }
        if scrolls == Scrolls::Repaired {
            self.extend(&mut best, distance);
        }
        Some(best)
    }

    /// Grow `stretch` by the rows beside it that its scroll leaves cheaper
    /// to repair than they are to repaint, as rows of text that move beside
    /// a list that stays are: the text comes along and only the list is
    /// redrawn. Each side grows as far as the rows it takes in save the
    /// most bytes together.
    fn extend(&mut self, stretch: &mut Stretch, distance: isize) {
        let Range { start, end } = stretch.rows;
        let (up, above) = best_start(
            (0..start)
                .rev()
                .map_while(|y| self.mended(y, distance, SLACK)),
        );
        let (down, below) =
            best_start((end..self.h()).map_while(|y| self.mended(y, distance, SLACK)));
        if up + down > 0 {
            stretch.repaired = Some(self.gain(stretch) + above + below);
            stretch.rows = start - up..end + down;
            let taken = (start - up..start).chain(end..end + down);
            stretch.changed += taken.filter(|&y| self.damage[y].changed()).count();
        }
    }

    /// The bytes repainting `stretch` takes, less its repairs.
    fn gain(&mut self, stretch: &Stretch) -> usize {
        stretch.repaired.unwrap_or_else(|| {
            let rows = stretch.rows.clone();
            rows.map(|y| self.repaint_cost(y)).sum()
        })
    }

    /// What repairing each of `rows` after it moves `distance` takes beyond
    /// repainting it: a row that needed that anyway is cheaper to cross.
    /// Stops once that is `limit`, where starting a new stretch wins.
    fn repairs(&mut self, rows: Range<usize>, distance: isize, limit: usize) -> usize {
        let mut cost = 0;
        for y in rows {
            if cost >= limit {
                break;
            }
            let more = self.mended(y, distance, limit - cost);
            cost += more.map_or(limit, |saved| (-saved).max(0) as usize);
        }
        cost
    }

    /// About the bytes that blanking `opened` makes the row pass write
    /// beyond what it writes anyway: each painted cell there that is not
    /// blank is drawn, where otherwise only those that changed would be.
    fn exposure(&mut self, opened: &Block) -> usize {
        let mut cost = 0;
        for y in opened.rows.clone() {
            let cells = self.over(y, y, opened.cols.clone());
            let drawn = MOVE + cells.next.drawn_bytes(Cell::BLANK);
            cost += drawn.saturating_sub(if cells.len() == self.w() {
                self.repaint_cost(y)
            } else {
                cells.repair(usize::MAX)
            });
        }
        cost
    }

    /// Whether a scroll by `distance` that opens `opened` blanks a stretch
    /// of cells that the frame keeps: [`MIN_KEPT`] cells in a row that are
    /// not default blanks, which show nothing to lose, and stay as they are
    /// both there and on the row the scroll carries them to, as a label or
    /// a sidebar beside the scrolling text does. A terminal showing the
    /// frame as it arrives shows them vanish and return. Text that shares a
    /// few cells with what it replaces by chance rarely shares them with a
    /// second row, and only redraws with the rest of its row.
    fn blanks_kept_cells(&self, opened: &Block, distance: isize) -> bool {
        let stay = |row: Pair<'_>| !row.changed() & below(row.len());
        opened.rows.clone().any(|y| {
            let carried = self.source(y, -distance);
            // Words overlap, so no stretch falls between two.
            opened.cols.clone().step_by(65 - MIN_KEPT).any(|x| {
                let cols = x..opened.cols.end.min(x + 64);
                let row = self.over(y, y, cols.clone());
                let kept = stay(row) & !row.next.matching(Cell::BLANK);
                let kept = carried.map_or(kept, |r| kept & stay(self.over(r, r, cols)));
                (1..MIN_KEPT).fold(kept, |run, _| run & run >> 1) != 0
            })
        })
    }
}

/// The next stretch of bits set in `words`, from bit `at` on.
fn set_run(words: &[u64], at: usize) -> Option<Range<usize>> {
    let seek = |at: usize, flip: u64| {
        let mut skip = below(at % 64);
        (at / 64..words.len()).find_map(|k| {
            let word = (words[k] ^ flip) & !std::mem::take(&mut skip);
            (word != 0).then(|| 64 * k + word.trailing_zeros() as usize)
        })
    };
    let start = seek(at, 0)?;
    Some(start..seek(start, u64::MAX).unwrap_or(64 * words.len()))
}
