//! Edits that change cells without writing glyphs: erases, shifts of the
//! rest of a row, and scrolls.

use super::*;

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

/// Lines deleted or inserted at the start of a row.
#[derive(Debug, Clone, Copy)]
struct LineEdit {
    row: usize,
    insert: bool,
}

impl Term {
    /// Erase from column `x` to the end of row `y`, leaving blanks that look
    /// like `blank`, which must be [erasable](Self::erasable).
    pub fn erase_right(&mut self, o: &mut Out<'_>, x: usize, y: u16, blank: Pen) {
        self.place(o, x as u16, y);
        self.use_erase(o, blank);
        o.bytes.emit(El::Right);
        let row = usize::from(y) * self.w();
        if !self.shown.glyphs.is_empty() {
            self.blank_shown(row + x, row + self.w(), blank);
        }
    }
    /// Erase `n` cells from column `x` of row `y` in place, leaving blanks
    /// that look like `blank`, which must be [erasable](Self::erasable).
    pub fn erase_chars(&mut self, o: &mut Out<'_>, x: usize, y: u16, n: usize, blank: Pen) {
        self.place(o, x as u16, y);
        self.use_erase(o, blank);
        o.bytes.emit(Ech::new(n as u16));
        let i = usize::from(y) * self.w() + x;
        self.blank_shown(i, i + n, blank);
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
            o.bytes.emit((Cup::HOME, Ed::All));
            self.cursor = Cursor::At { x: 0, y: 0 };
        }
        let cells = self.shown.glyphs.len();
        self.blank_shown(0, cells, Pen::DEFAULT);
    }
    /// Insert `n` default blanks at column `x` of row `y`, moving the rest
    /// of the row right; the cells pushed past the edge are lost.
    ///
    /// Column `x` and column `width - n` must each start a glyph, so no wide
    /// glyph is split.
    pub fn insert_chars(&mut self, o: &mut Out<'_>, x: usize, y: u16, n: usize) {
        self.place(o, x as u16, y);
        // Terminals give inserted cells the background, or none.
        self.use_erase(o, Pen::DEFAULT);
        o.bytes.emit(Ich::new(n as u16));
        let row = usize::from(y) * self.w();
        let (start, end) = (row + x, row + self.w());
        self.shown.glyphs.copy_within(start..end - n, start + n);
        self.shown.pens.copy_within(start..end - n, start + n);
        self.blank_shown(start, start + n, Pen::DEFAULT);
    }
    /// Delete `n` cells at column `x` of row `y`, moving the rest of the row
    /// left; default blanks come in at the edge.
    ///
    /// Columns `x` and `x + n` must each start a glyph.
    pub fn delete_chars(&mut self, o: &mut Out<'_>, x: usize, y: u16, n: usize) {
        self.place(o, x as u16, y);
        self.use_erase(o, Pen::DEFAULT);
        o.bytes.emit(Dch::new(n as u16));
        let row = usize::from(y) * self.w();
        let (start, end) = (row + x, row + self.w());
        self.shown.glyphs.copy_within(start + n..end, start);
        self.shown.pens.copy_within(start + n..end, start);
        self.blank_shown(end - n, end, Pen::DEFAULT);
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
                bottom: bottom as u16,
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
                    bottom: bottom as u16,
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
        self.shown.glyphs.copy_within(moved.clone(), dest);
        self.row_hashes
            .copy_within(moved.start / w..moved.end / w, dest / w);
        self.shown.pens.copy_within(moved, dest);
        self.blank_shown(exposed.start * w, exposed.end * w, Pen::DEFAULT);
    }
}
