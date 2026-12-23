//! Edits that change cells without writing glyphs: erases, shifts of the
//! rest of a row, and scrolls.

use std::ops::Range;

use super::moves::Then;
use super::wire::erase_pen;
use super::*;
use crate::ansi::screen::FillRect;
use crate::renderer::pen::{Restyle, RestyleRect};
use crate::renderer::plan::fill::Fill;

/// A change to row `y` from a column on that writes no glyph and moves no
/// cell of another row or before that column. A batch may write one ahead
/// of the strokes it does not reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Edit {
    pub x: u16,
    pub y: u16,
    pub op: EditOp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditOp {
    /// `EL`: erase to the end of the row, from any column of `from..=x`,
    /// each of which already looks like `blank`.
    EraseRest { from: u16, blank: Pen },
    /// `ECH`: erase `n` cells to blanks that look like `blank`.
    Erase { n: u16, blank: Pen },
    /// `ICH`: insert `n` default blanks, moving the rest of the row right.
    /// The column and `width - n` each start a glyph.
    Insert(u16),
    /// `DCH`: delete `n` cells, moving the rest of the row left. The column
    /// and the one `n` past it each start a glyph.
    Delete(u16),
}

impl Edit {
    /// The first column it may change.
    pub fn first(self) -> u16 {
        match self.op {
            EditOp::EraseRest { from, .. } => from,
            _ => self.x,
        }
    }

    /// The look of the blanks it leaves, which must be erasable.
    fn blank(self) -> Pen {
        match self.op {
            EditOp::EraseRest { blank, .. } | EditOp::Erase { blank, .. } => blank,
            EditOp::Insert(_) | EditOp::Delete(_) => Pen::DEFAULT,
        }
    }

    /// The column it is written from with the cursor at `spot`.
    fn column(self, spot: Option<Spot>) -> u16 {
        match (self.op, spot) {
            (EditOp::EraseRest { from, .. }, Some(Spot::At { x, y }))
                if y == self.y && (from..=self.x).contains(&x) =>
            {
                x
            }
            _ => self.x,
        }
    }
}

/// How a scroll goes out.
#[derive(Debug, Clone, Copy)]
enum ScrollForm {
    /// `DECSTBM`, `SU` or `SD`, and the region reset.
    Region,
    /// Lines deleted, then lines inserted.
    Lines([Option<LineEdit>; 2]),
    /// Line feeds on the last row, or reverse indexes on the first, which
    /// scroll the whole screen as a terminal scrolls its own output.
    Edge,
    /// `SU` or `SD` with no region, which scroll the whole screen and leave
    /// the cursor where it is.
    Whole,
}

/// The cells `DECCARA` changes: a rectangle, or, as text is selected, the
/// cells from the first corner to the last through whole rows.
#[derive(Debug, Clone)]
pub(crate) struct Region {
    pub rows: Range<usize>,
    /// The first column and the end of the last; for text these are of the
    /// first row and of the last, in any order.
    cols: Range<usize>,
    text: bool,
}

/// How the terminal has to take the corners of a [`Region`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    /// Both ways name the same cells.
    Either,
    Rectangle,
    Text,
}

impl Region {
    pub fn rectangle(rows: Range<usize>, cols: Range<usize>) -> Self {
        Self {
            rows,
            cols,
            text: false,
        }
    }

    /// The text from column `cols.start` of the first row until `cols.end`
    /// of the last.
    pub fn text(rows: Range<usize>, cols: Range<usize>) -> Self {
        Self {
            rows,
            cols,
            text: true,
        }
    }

    pub fn shape(&self, width: usize) -> Shape {
        if self.rows.len() == 1 || self.cols == (0..width) {
            Shape::Either
        } else if self.text {
            Shape::Text
        } else {
            Shape::Rectangle
        }
    }

    /// The columns of row `y` it holds.
    pub fn cols(&self, y: usize, width: usize) -> Range<usize> {
        let inner = |on_edge: bool, edge: usize, open: usize| {
            if self.text && !on_edge { open } else { edge }
        };
        inner(y == self.rows.start, self.cols.start, 0)
            ..inner(y + 1 == self.rows.end, self.cols.end, width)
    }
}

/// How a scroll of one pane's columns goes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneForm {
    /// `DECCRA`: the rows that stay in the pane are copied to where they
    /// land, the rows it opens keep what they showed, and the cursor stays.
    Copy,
    /// Left and right margins (`DECLRMM` and `DECSLRM`) and a region around
    /// `SU` or `SD`, then both reset: the rows it opens are blank, and the
    /// cursor ends at the top.
    Margins,
}

/// Lines deleted or inserted at the start of a row.
#[derive(Debug, Clone, Copy)]
struct LineEdit {
    row: usize,
    insert: bool,
}

impl Term {
    /// Make `edit`: write it, and take it into the image.
    pub fn edit(&mut self, o: &mut Out<'_>, edit: Edit) {
        self.take(edit);
        self.write(o, edit);
    }

    /// Take `edit` into the image of the screen, ahead of writing it.
    pub fn take(&mut self, edit: Edit) {
        if self.shown.glyphs.is_empty() {
            return;
        }
        let row = usize::from(edit.y) * self.w();
        let (x, end) = (row + usize::from(edit.x), row + self.w());
        match edit.op {
            EditOp::EraseRest { from, blank } => {
                self.clear_shown(row + usize::from(from), end, blank)
            }
            EditOp::Erase { n, blank } => self.clear_shown(x, x + usize::from(n), blank),
            EditOp::Insert(n) => {
                let n = usize::from(n);
                self.move_shown(x..end - n, x + n);
                self.clear_shown(x, x + n, Pen::DEFAULT);
            }
            EditOp::Delete(n) => {
                let n = usize::from(n);
                self.move_shown(x + n..end, x);
                self.clear_shown(end - n, end, Pen::DEFAULT);
            }
        }
    }

    /// Write `edit`, which the image already holds, from where the cursor
    /// is: an erase to the end starts where the cursor stands, if it may.
    pub fn write(&mut self, o: &mut Out<'_>, edit: Edit) {
        let x = edit.column(self.cursor.spot());
        self.place(o, x, edit.y);
        // Terminals give the cells an edit opens the background, or none.
        self.use_erase(o, edit.blank());
        let n = match edit.op {
            EditOp::EraseRest { .. } => {
                o.bytes.emit(El::Right);
                self.width - x
            }
            EditOp::Erase { n, .. } => {
                o.bytes.emit(Ech::new(n));
                n
            }
            EditOp::Insert(n) => {
                o.bytes.emit(Ich::new(n));
                n
            }
            EditOp::Delete(n) => {
                o.bytes.emit(Dch::new(n));
                n
            }
        };
        if self.restyles_as_vt420() && !self.bare.is_empty() {
            let row = usize::from(edit.y) * self.w();
            let opened = match edit.op {
                EditOp::Delete(_) => self.width - n,
                _ => x,
            };
            let opened = row + usize::from(opened);
            self.note_blanks(opened, opened + usize::from(n));
        }
    }

    /// What writing `edit` from `spot` with `pen` costs, but for the edit's
    /// own sequence, and the cursor and pen it leaves.
    pub fn edit_price(&self, edit: Edit, spot: Spot, pen: Pen) -> (usize, Spot, Pen) {
        let x = edit.column(Some(spot));
        let at = Spot::At { x, y: edit.y };
        let motion = if spot == at {
            0
        } else {
            let to = (x, edit.y);
            self.caps
                .moves
                .step_from(spot, to, self.width, Then::Edit)
                .0
        };
        let to = erase_pen(Some(pen), edit.blank());
        let sgr = PenSgr::between(pen, to).map_or(0, PenSgr::encoded_len);
        (motion + sgr, at, to)
    }
    /// Erase from the start of row `y` to the end of the screen, leaving
    /// blanks that look like `blank`, which must be
    /// [erasable](Self::erasable).
    pub fn erase_below(&mut self, o: &mut Out<'_>, y: u16, blank: Pen) {
        self.move_to(o, 0, y, false);
        self.use_erase(o, blank);
        o.bytes.emit(Ed::Below);
        let from = usize::from(y) * self.w();
        let to = self.shown.glyphs.len();
        self.blank_shown(from, to, blank);
    }
    /// Erase the frame to default blanks: the whole screen, or a band and
    /// everything below it.
    pub fn erase_all(&mut self, o: &mut Out<'_>) {
        if self.band() {
            self.move_to(o, 0, 0, false);
            self.use_erase(o, Pen::DEFAULT);
            o.bytes.emit(Ed::Below);
        } else {
            self.use_erase(o, Pen::DEFAULT);
            // From the first cell, erasing below takes the whole screen.
            o.bytes.emit((Cup::HOME, Ed::Below));
            self.cursor = Cursor::At { x: 0, y: 0 };
        }
        let cells = self.shown.glyphs.len();
        self.blank_shown(0, cells, Pen::DEFAULT);
    }
    /// About the bytes [`scroll`](Self::scroll) writes to move rows
    /// `top..=bottom` by `distance` and reach the first row it opens.
    pub fn scroll_cost(&self, top: usize, bottom: usize, distance: isize) -> usize {
        self.scroll_plan(top, bottom, distance).0
    }
    /// The cheapest form of a scroll, priced with the move from where it
    /// leaves the cursor to the first row it opens, where drawing resumes.
    fn scroll_plan(&self, top: usize, bottom: usize, distance: isize) -> (usize, ScrollForm) {
        let (n, height) = (distance.unsigned_abs(), usize::from(self.height));
        let opened = if distance > 0 { bottom + 1 - n } else { top };
        let between = |from: usize, to: usize| {
            let (from, to) = (from as u16, to as u16);
            self.caps
                .moves
                .step(false, (0, from), (0, to), self.width)
                .0
        };
        let reach = |row: usize| between(row, opened);
        let mut best: Option<(usize, ScrollForm)> = None;
        let mut offer = |cost: usize, form| {
            if best.is_none_or(|(least, _)| cost < least) {
                best = Some((cost, form));
            }
        };
        if self.caps.has(Optimizations::CSR | Optimizations::SU_SD) {
            // The region, the scroll, and the reset to the whole screen,
            // which leaves the cursor at the top.
            let region = ScrollRegion {
                top: top as u16,
                bottom: self.last_row(bottom),
            };
            let scroll = Su::new(n as u16).map_or(0, Su::encoded_len);
            offer(
                region.encoded_len() + scroll + 3 + reach(0),
                ScrollForm::Region,
            );
        }
        if self.caps.has(Optimizations::IL_DL) {
            // Lines deleted where rows leave the block and inserted where
            // rows enter it; below the block, the insert undoes what the
            // delete moved, so a block that ends at the bottom needs one.
            let below = (bottom + 1 < height).then(|| bottom + 1 - n);
            let (delete, insert) = if distance > 0 {
                (Some(top), below)
            } else {
                (below, Some(top))
            };
            let edits = [
                delete.map(|row| LineEdit { row, insert: false }),
                insert.map(|row| LineEdit { row, insert: true }),
            ];
            let edit = Il::new(n as u16).map_or(0, Il::encoded_len);
            let (mut cost, mut at) = (0, None);
            for row in edits.iter().flatten().map(|e| e.row) {
                cost += edit
                    + match at {
                        None => self.move_cost(0, row as u16),
                        Some(from) => between(from, row),
                    };
                at = Some(row);
            }
            offer(cost + reach(at.unwrap_or(0)), ScrollForm::Lines(edits));
        }
        if top == 0 && bottom + 1 == height && !self.band() {
            // A line feed on the last row, or a reverse index on the first,
            // scrolls the screen a row; the canvas keeps the margins at the
            // screen's edges. Either leaves the cursor on that row.
            let (edge, each) = if distance > 0 {
                (height - 1, 1)
            } else {
                (0, 2)
            };
            offer(
                self.move_cost(0, edge as u16) + each * n + reach(edge),
                ScrollForm::Edge,
            );
            if self.caps.has(Optimizations::SU_SD) {
                let scroll = Su::new(n as u16).map_or(0, Su::encoded_len);
                offer(scroll + self.move_cost(0, opened as u16), ScrollForm::Whole);
            }
        }
        best.expect("a scroll is planned only with a way to write it")
    }
    /// The cheapest way to move columns `left..=right` of rows
    /// `top..=bottom` by `distance` rows, priced with the move to the first
    /// row it opens, or `None` when the terminal cannot confine a scroll to
    /// columns.
    pub fn pane_scroll_plan(
        &self,
        top: usize,
        bottom: usize,
        left: usize,
        right: usize,
        distance: isize,
    ) -> Option<(usize, PaneForm)> {
        let n = distance.unsigned_abs();
        let opened = (if distance > 0 { bottom + 1 - n } else { top }) as u16;
        let mut best: Option<(usize, PaneForm)> = None;
        if self.caps.has(Optimizations::RECT) {
            let copy = self.pane_copy(top, bottom, left, right, distance);
            best = Some((
                copy.encoded_len() + self.move_cost(left as u16, opened),
                PaneForm::Copy,
            ));
        }
        if self
            .caps
            .has(Optimizations::SLRM | Optimizations::CSR | Optimizations::SU_SD)
        {
            let margins = Margins {
                left: left as u16,
                right: self.last_column(right),
            };
            let region = ScrollRegion {
                top: top as u16,
                bottom: self.last_row(bottom),
            };
            let scroll = Su::new(n as u16).map_or(0, Su::encoded_len);
            let reach = self
                .caps
                .moves
                .step(false, (0, 0), (left as u16, opened), self.width)
                .0;
            // Mode 69 set and reset, the margins, the region, the scroll,
            // and the region reset.
            let cost = 2 * 6 + margins.encoded_len() + region.encoded_len() + scroll + 3 + reach;
            if best.is_none_or(|(least, _)| cost < least) {
                best = Some((cost, PaneForm::Margins));
            }
        }
        best
    }

    /// Move columns `left..=right` of rows `top..=bottom` by `distance`
    /// rows, up for a positive one, in the planned `form`.
    ///
    /// No wide glyph may cross either edge of the columns, in what is shown
    /// or in what moves there.
    pub fn scroll_pane(
        &mut self,
        o: &mut Out<'_>,
        (top, bottom): (usize, usize),
        (left, right): (usize, usize),
        distance: isize,
        form: PaneForm,
    ) {
        let n = distance.unsigned_abs();
        match form {
            PaneForm::Copy => o
                .bytes
                .emit(self.pane_copy(top, bottom, left, right, distance)),
            PaneForm::Margins => {
                // Opened cells take the background, or none.
                self.use_erase(o, Pen::DEFAULT);
                let margins = Margins {
                    left: left as u16,
                    right: self.last_column(right),
                };
                let region = ScrollRegion {
                    top: top as u16,
                    bottom: self.last_row(bottom),
                };
                let set: &[u8] = b"\x1b[?69h";
                if distance > 0 {
                    o.bytes.emit((set, margins, region, Su::new(n as u16)));
                } else {
                    o.bytes.emit((set, margins, region, Sd::new(n as u16)));
                }
                // Resetting mode 69 resets the margins; the region reset
                // homes the cursor.
                o.bytes.emit(*b"\x1b[?69l\x1b[r");
                self.cursor = Cursor::At { x: 0, y: 0 };
            }
        }
        let w = self.w();
        // Each row lands before the one it came from is overwritten.
        let mut land = |to: usize| {
            let from = to.checked_add_signed(distance).expect("inside the region");
            self.move_shown(from * w + left..from * w + right + 1, to * w + left);
        };
        if distance > 0 {
            (top..=bottom - n).for_each(&mut land);
        } else {
            (top + n..=bottom).rev().for_each(&mut land);
        }
        if form == PaneForm::Margins {
            let opened = if distance > 0 {
                bottom + 1 - n..bottom + 1
            } else {
                top..top + n
            };
            for y in opened {
                self.blank_shown(y * w + left, y * w + right + 1, Pen::DEFAULT);
            }
        }
        if !self.row_hashes.is_empty() {
            self.row_hashes[top..=bottom].fill(0);
        }
    }

    /// About the bytes [`slide`](Self::slide) writes to move columns `cols`
    /// of rows `rows` by `by` columns.
    pub fn slide_cost(&self, rows: &Range<usize>, cols: &Range<usize>, by: isize) -> usize {
        let n = by.unsigned_abs() as u16;
        let (margins, region) = self.slide_bounds(rows, cols);
        // Mode 69 set and reset, and the region reset.
        margins.map_or(0, |margins| 2 * 6 + margins.encoded_len())
            + region.map_or(0, |region| region.encoded_len() + 3)
            + if margins.is_none() && region.is_none() {
                self.move_cost(cols.start as u16, self.slide_row())
            } else {
                Cup::new(rows.start as u16, cols.start as u16).encoded_len()
            }
            + Decdc::new(n).map_or(0, Decdc::encoded_len)
    }

    /// Move columns `cols` of rows `rows` by `by` columns, left for a
    /// positive one, with `DECDC` or `DECIC`: what leaves the columns is
    /// lost, and default blanks open at their other edge.
    ///
    /// The columns reach the edge of the screen, or lie inside left and
    /// right margins; the rows are the screen's, or a scroll region. No wide
    /// glyph may cross an edge of what moves.
    pub fn slide(&mut self, o: &mut Out<'_>, rows: Range<usize>, cols: Range<usize>, by: isize) {
        let n = by.unsigned_abs();
        let (margins, region) = self.slide_bounds(&rows, &cols);
        // Opened cells take the background, or none.
        self.use_erase(o, Pen::DEFAULT);
        if let Some(margins) = margins {
            o.bytes.emit((*b"\x1b[?69h", margins));
        }
        o.bytes.emit(region);
        let y = if margins.is_some() || region.is_some() {
            // Both home the cursor, though not every terminal to one place.
            self.cursor = Cursor::Unknown;
            rows.start as u16
        } else {
            self.slide_row()
        };
        self.move_to(o, cols.start as u16, y, false);
        if by > 0 {
            o.bytes.emit(Decdc::new(n as u16));
        } else {
            o.bytes.emit(Decic::new(n as u16));
        }
        if margins.is_some() {
            o.bytes.extend_from_slice(b"\x1b[?69l");
            self.cursor = Cursor::Unknown;
        }
        if region.is_some() {
            o.bytes.extend_from_slice(b"\x1b[r");
            self.cursor = Cursor::At { x: 0, y: 0 };
        }
        let w = self.w();
        for row in rows.map(|y| y * w) {
            let (start, end) = (row + cols.start, row + cols.end);
            let (kept, to, opened) = if by > 0 {
                (start + n..end, start, end - n..end)
            } else {
                (start..end - n, start + n, start..start + n)
            };
            self.move_shown(kept, to);
            self.blank_shown(opened.start, opened.end, Pen::DEFAULT);
        }
    }

    /// The margins and the region that confine a slide to columns `cols` of
    /// rows `rows`, where the edges of the screen do not.
    fn slide_bounds(
        &self,
        rows: &Range<usize>,
        cols: &Range<usize>,
    ) -> (Option<Margins>, Option<ScrollRegion>) {
        let right = self.last_column(cols.end - 1);
        let margins = right.map(|_| Margins { left: 0, right });
        let bottom = self.last_row(rows.end - 1);
        let region = (rows.start > 0 || bottom.is_some()).then_some(ScrollRegion {
            top: rows.start as u16,
            bottom,
        });
        (margins, region)
    }

    /// The row a slide of the whole screen goes out from: any does, so the
    /// cursor's.
    fn slide_row(&self) -> u16 {
        match self.cursor {
            Cursor::At { y, .. } | Cursor::PendingWrap { y } | Cursor::Adrift { y } => y,
            Cursor::Unknown => 0,
        }
    }

    /// The copy that moves columns `left..=right` of rows `top..=bottom` by
    /// `distance` rows: the rows that stay in the block, to where they land.
    fn pane_copy(
        &self,
        top: usize,
        bottom: usize,
        left: usize,
        right: usize,
        distance: isize,
    ) -> CopyRect {
        let n = distance.unsigned_abs();
        let (from, to) = if distance > 0 {
            (top + n, top)
        } else {
            (top, top + n)
        };
        self.copy((from, left), (from + bottom - top - n, right), (to, left))
    }

    /// `bottom` as the last row of a region, `None` for the screen's.
    fn last_row(&self, bottom: usize) -> Option<u16> {
        (bottom + 1 < usize::from(self.height)).then_some(bottom as u16)
    }

    /// `right` as the last column of a rectangle, `None` for the screen's.
    fn last_column(&self, right: usize) -> Option<u16> {
        (right + 1 < self.w()).then_some(right as u16)
    }

    /// The copy of the cells from `(top, left)` to `(bottom, right)`,
    /// inclusive, whose first lands at `(to_top, to_left)`.
    pub fn copy(
        &self,
        (top, left): (usize, usize),
        (bottom, right): (usize, usize),
        (to_top, to_left): (usize, usize),
    ) -> CopyRect {
        CopyRect {
            top: top as u16,
            left: left as u16,
            bottom: self.last_row(bottom),
            right: self.last_column(right),
            to_top: to_top as u16,
            to_left: to_left as u16,
        }
    }

    /// Copy the cells from `(top, left)` to `(bottom, right)`, inclusive,
    /// so the first lands at `(to_top, to_left)`, with `DECCRA`, which
    /// leaves the cursor and the pen as they are.
    ///
    /// No wide glyph may cross an edge of the source or the target.
    pub fn copy_rect(
        &mut self,
        o: &mut Out<'_>,
        (top, left): (usize, usize),
        (bottom, right): (usize, usize),
        (to_top, to_left): (usize, usize),
    ) {
        o.bytes
            .emit(self.copy((top, left), (bottom, right), (to_top, to_left)));
        let w = self.w();
        let (rows, cols) = (bottom + 1 - top, right + 1 - left);
        // As if through a buffer: rows copy away from the side the target
        // overlaps, and each row's copy takes care of its own overlap.
        let mut land = |k: usize| {
            let (from, at) = ((top + k) * w + left, (to_top + k) * w + to_left);
            self.move_shown(from..from + cols, at);
        };
        if to_top <= top {
            (0..rows).for_each(&mut land);
        } else {
            (0..rows).rev().for_each(&mut land);
        }
        for y in to_top..to_top + rows {
            if let Some(hash) = self.row_hashes.get_mut(y) {
                *hash = 0;
            }
        }
    }

    /// The fill of `fill`'s cells.
    pub fn fill_of(&self, fill: &Fill) -> FillRect {
        FillRect {
            glyph: fill.glyph.scalar_value().map_or(0, u32::from) as u16,
            top: fill.rows.start as u16,
            left: fill.cols.start as u16,
            bottom: self.last_row(fill.rows.end - 1),
            right: self.last_column(fill.cols.end - 1),
        }
    }

    /// The pen [`fill`](Self::fill) leaves.
    pub fn fill_pen(&self, fill: &Fill) -> Pen {
        match fill.glyph {
            Glyph::SPACE => self.erasing(fill.pen),
            _ => fill.pen,
        }
    }

    /// Whether a fill leaves the cells of `fill` as it says.
    ///
    /// xterm writes no color where the pen has the default: a cell keeps the
    /// one it had. So the cells are to show the defaults the pen has.
    pub fn takes_fill(&self, fill: &Fill) -> bool {
        let pen = fill.pen;
        if pen.in_table() || fill.glyph == Glyph::SPACE && !pen.erasable(true) {
            return false;
        }
        let w = self.w();
        fill.rows.clone().all(|y| {
            (y * w + fill.cols.start..y * w + fill.cols.end).all(|i| {
                let (glyph, shown) = (self.shown.glyphs[i], self.shown.pens[i]);
                glyph != Glyph::UNKNOWN
                    && !shown.in_table()
                    && shown.keeps_under(
                        pen,
                        fill.glyph == Glyph::SPACE,
                        glyph != Glyph::SPACE || self.bare(i),
                    )
            })
        })
    }

    /// Fill the cells of `fill` with its glyph with `DECFRA`, which draws
    /// with the terminal's pen and leaves the cursor as it is. The terminal
    /// [takes](Self::takes_fill) it.
    pub fn fill(&mut self, o: &mut Out<'_>, fill: &Fill) {
        let pen = self.fill_pen(fill);
        self.set_pen(o, pen);
        o.bytes.emit(self.fill_of(fill));
        let w = self.w();
        for y in fill.rows.clone() {
            let cells = y * w + fill.cols.start..y * w + fill.cols.end;
            if let Some(hash) = self.row_hashes.get_mut(y) {
                *hash = 0;
                // A blank may keep the foreground of the cell it replaces.
                for i in cells.clone() {
                    let (glyph, held) = (self.shown.glyphs[i], self.shown.pens[i]);
                    self.bare[i] =
                        (glyph != Glyph::SPACE || self.bare[i]) && !pen.hides() && !held.hides();
                }
            }
            self.shown.glyphs[cells.clone()].fill(fill.glyph);
            self.shown.pens[cells].fill(fill.pen);
        }
    }

    /// The sequence that changes the look of `region` with `change`, as the
    /// profile draws it.
    pub fn restyle_of(&self, region: &Region, change: Restyle) -> RestyleRect {
        RestyleRect {
            top: region.rows.start as u16,
            left: region.cols.start as u16,
            bottom: self.last_row(region.rows.end - 1),
            right: self.last_column(region.cols.end - 1),
            change: change.reduced(self.caps.profile),
        }
    }

    /// Change the look of the cells of `region` with `DECCARA`, which leaves
    /// the glyphs, the cursor and the pen as they are. The terminal is to
    /// take the region in its shape, as `DECSACE` says.
    pub fn restyle_region(&mut self, o: &mut Out<'_>, region: &Region, change: Restyle) {
        o.bytes.emit(self.restyle_of(region, change));
        let w = self.w();
        for y in region.rows.clone() {
            let cols = region.cols(y, w);
            for i in y * w + cols.start..y * w + cols.end {
                let (glyph, pen, bare) = (self.shown.glyphs[i], self.shown.pens[i], self.bare(i));
                if glyph == Glyph::SPACE
                    && bare
                    && change.held(glyph, pen, bare).is_none_or(Pen::hides)
                {
                    self.bare[i] = false;
                }
                match change.apply(glyph, pen, bare) {
                    Some(pen) => self.shown.pens[i] = pen,
                    None => self.shown.glyphs[i] = Glyph::UNKNOWN,
                }
            }
            if let Some(hash) = self.row_hashes.get_mut(y) {
                *hash = 0;
            }
        }
    }

    /// Move rows `top..=bottom` up by `distance` rows, or down for a
    /// negative one; the rows it opens are default blanks.
    ///
    /// The cheapest form goes out: a scroll inside a scroll region
    /// (`DECSTBM`, `SU` or `SD`, and the region reset); with `IL_DL`, lines
    /// deleted and inserted at the block's edges; or, for the whole screen,
    /// `SU` or `SD` alone, or line feeds on its last row or reverse indexes
    /// on its first.
    pub fn scroll(&mut self, o: &mut Out<'_>, top: usize, bottom: usize, distance: isize) {
        let n = distance.unsigned_abs();
        // Opened rows take the background, or none.
        self.use_erase(o, Pen::DEFAULT);
        match self.scroll_plan(top, bottom, distance).1 {
            ScrollForm::Whole => {
                if distance > 0 {
                    o.bytes.emit(Su::new(n as u16));
                } else {
                    o.bytes.emit(Sd::new(n as u16));
                }
                // A cursor waiting to wrap, or adrift, may not wait or drift
                // the same way after the screen moves under it.
                if !matches!(self.cursor, Cursor::At { .. }) {
                    self.cursor = Cursor::Unknown;
                }
            }
            ScrollForm::Edge => {
                let edge = if distance > 0 { self.height - 1 } else { 0 };
                self.move_to(o, 0, edge, false);
                for _ in 0..n {
                    o.bytes
                        .extend_from_slice(if distance > 0 { b"\n" } else { b"\x1bM" });
                }
            }
            ScrollForm::Lines(edits) => {
                for LineEdit { row, insert } in edits.into_iter().flatten() {
                    self.move_to(o, 0, row as u16, false);
                    if insert {
                        o.bytes.emit(Il::new(n as u16));
                    } else {
                        o.bytes.emit(Dl::new(n as u16));
                    }
                    // Some terminals return the carriage; it is there already.
                    self.cursor = Cursor::At {
                        x: 0,
                        y: row as u16,
                    };
                }
            }
            ScrollForm::Region => {
                let region = ScrollRegion {
                    top: top as u16,
                    bottom: self.last_row(bottom),
                };
                if distance > 0 {
                    o.bytes.emit((region, Su::new(n as u16), *b"\x1b[r"));
                } else {
                    o.bytes.emit((region, Sd::new(n as u16), *b"\x1b[r"));
                }
                // Setting a region homes the cursor: to the top of the
                // region on some terminals, the top of the screen on most.
                // The reset to the whole screen ends at the top either way.
                self.cursor = Cursor::At { x: 0, y: 0 };
            }
        }

        let w = self.w();
        let (moved, exposed) = if distance > 0 {
            ((top + n) * w..(bottom + 1) * w, bottom + 1 - n..bottom + 1)
        } else {
            (top * w..(bottom + 1 - n) * w, top..top + n)
        };
        let dest = if distance > 0 { top * w } else { (top + n) * w };
        self.row_hashes
            .copy_within(moved.start / w..moved.end / w, dest / w);
        self.move_shown(moved, dest);
        self.blank_shown(exposed.start * w, exposed.end * w, Pen::DEFAULT);
    }
}
