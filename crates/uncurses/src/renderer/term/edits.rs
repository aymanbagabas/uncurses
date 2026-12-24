//! Edits that change cells of one row without writing glyphs: erases, and
//! shifts of the rest of the row.

use super::wire::erase_pen;
use super::*;
use crate::ansi::sequence::wire;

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
    /// Move the rest of the row left, deleting as many cells (`DCH`), or
    /// right for a negative count, inserting as many default blanks
    /// (`ICH`). Glyphs start at the columns the move cuts at.
    Shift(isize),
}

wire! {
    EditOp {
        Self::EraseRest { .. } => El::Right,
        Self::Erase { n, .. } => Ech::new(n),
        Self::Shift(by) => (Dch::new(by.max(0) as u16), Ich::new((-by).max(0) as u16)),
    }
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
    pub fn blank(self) -> Pen {
        match self.op {
            EditOp::EraseRest { blank, .. } | EditOp::Erase { blank, .. } => blank,
            EditOp::Shift(_) => Pen::DEFAULT,
        }
    }

    /// The pen to write it with when the terminal's is `wire`.
    pub fn pen(self, wire: Option<Pen>) -> Pen {
        erase_pen(wire, self.blank())
    }

    /// Whether it changes any of columns `cols`.
    pub fn reaches(self, cols: Range<u16>) -> bool {
        cols.end > self.first()
            && match self.op {
                EditOp::Erase { n, .. } => cols.start < self.x + n,
                _ => true,
            }
    }

    /// The cells of a row `width` wide it leaves blank, written from column
    /// `x`.
    fn opened(self, x: u16, width: usize) -> Block {
        let x = usize::from(x);
        let cols = match self.op {
            EditOp::EraseRest { .. } => x..width,
            EditOp::Erase { n, .. } => x..x + usize::from(n),
            EditOp::Shift(by) => moved(&(x..width), by).opened,
        };
        Block::row(self.y.into(), cols)
    }
}

impl Term {
    /// Make `edit`: write it, and take it into the image.
    pub fn edit(&mut self, o: &mut Out<'_>, edit: Edit) {
        self.take(edit);
        self.write(o, edit, edit.pen(self.pen));
    }

    /// Take `edit` into the image of the screen, ahead of writing it.
    pub fn take(&mut self, edit: Edit) {
        let (y, w) = (usize::from(edit.y), self.w());
        if let EditOp::Shift(by) = edit.op {
            let Moved { from, to, .. } = moved(&(usize::from(edit.x)..w), by);
            self.shown.carry(&Block::row(y, from), (y, to.start));
        }
        self.shown
            .blank(&edit.opened(edit.first(), w), edit.blank());
    }

    /// Write `edit`, which the image already holds, from the column it may
    /// start from that is the cheapest to reach. The terminal's pen changes
    /// to `pen` unless it serves already.
    pub fn write(&mut self, o: &mut Out<'_>, edit: Edit, pen: Pen) {
        let from = self.cursor;
        let x = from.map_or(edit.x, |from| {
            Target::edit(edit).land(&mut self.ways, from, false).start
        });
        self.place(o, x, edit.y);
        // Terminals give the cells an edit opens the background, or none.
        if !self.pen.is_some_and(|wire| wire.erases_to(edit.blank())) {
            self.set_pen(o, pen);
        }
        o.bytes.emit(edit.op);
        self.shown.note_erased(&edit.opened(x, self.w()), self.pen);
    }

    /// Erase from the start of row `y` to the end of the screen, leaving
    /// blanks that look like `blank`, which must be
    /// [erasable](Self::erasable).
    pub fn erase_below(&mut self, o: &mut Out<'_>, y: u16, blank: Pen) {
        self.move_to(o, 0, y, false);
        self.use_erase(o, blank);
        o.bytes.emit(Ed::Below);
        let below = Block {
            rows: y.into()..self.height.into(),
            cols: 0..self.w(),
        };
        self.shown.blank(&below, blank);
        self.shown.note_erased(&below, self.pen);
    }

    /// Erase the frame to default blanks: the whole screen, or a band and
    /// everything below it.
    pub fn erase_all(&mut self, o: &mut Out<'_>) {
        if !self.band() {
            // From the first cell, erasing below takes the whole screen.
            self.use_erase(o, Pen::DEFAULT);
            o.bytes.emit(Cup::HOME);
            self.cursor = Some(Cursor::HOME);
        }
        self.erase_below(o, 0, Pen::DEFAULT);
    }
}
