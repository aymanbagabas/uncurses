//! Rectangles of cells copied, filled and restyled in place, without the
//! cursor.

use super::*;
use crate::ansi::screen::FillRect;
use crate::renderer::pen::{Restyle, RestyleRect};

/// A block to show one glyph in one pen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fill {
    pub block: Block,
    pub glyph: Glyph,
    pub pen: Pen,
}

/// The cells `DECCARA` changes: a rectangle, or, as text is selected, the
/// cells from the first corner to the last through whole rows.
#[derive(Debug, Clone, PartialEq, Eq)]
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

impl Term {
    /// `bottom` as the last row of a rectangle or a region, `None` for the
    /// screen's.
    pub(super) fn last_row(&self, bottom: usize) -> Option<u16> {
        (bottom + 1 < usize::from(self.height)).then_some(bottom as u16)
    }

    /// `right` as the last column of a rectangle or of margins, `None` for
    /// the screen's.
    pub(super) fn last_column(&self, right: usize) -> Option<u16> {
        (right + 1 < self.w()).then_some(right as u16)
    }

    /// The copy of the cells of `block` that lands its first at the row and
    /// column `to`.
    pub fn copy(&self, block: &Block, to: (usize, usize)) -> CopyRect {
        CopyRect {
            top: block.rows.start as u16,
            left: block.cols.start as u16,
            bottom: self.last_row(block.rows.end - 1),
            right: self.last_column(block.cols.end - 1),
            to_top: to.0 as u16,
            to_left: to.1 as u16,
        }
    }

    /// [Copy](Self::copy) the cells of `block` with `DECCRA`, which leaves
    /// the cursor and the pen as they are.
    ///
    /// No wide glyph may cross an edge of the source or the target.
    pub fn copy_rect(&mut self, o: &mut Out<'_>, block: &Block, to: (usize, usize)) {
        o.bytes.emit(self.copy(block, to));
        self.shown.carry(block, to);
    }

    /// The fill of `fill`'s cells.
    pub fn fill_of(&self, fill: &Fill) -> FillRect {
        let Block { rows, cols } = &fill.block;
        FillRect {
            glyph: fill.glyph.scalar_value().map_or(0, u32::from) as u16,
            top: rows.start as u16,
            left: cols.start as u16,
            bottom: self.last_row(rows.end - 1),
            right: self.last_column(cols.end - 1),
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
        let Fill { block, glyph, pen } = fill;
        let blank = *glyph == Glyph::SPACE;
        if pen.in_table() || blank && !pen.erasable(true) {
            return false;
        }
        block.rows.clone().all(|y| {
            block.cells(y, self.w()).all(|i| {
                let (glyph, shown) = (self.shown.glyphs[i], self.shown.pens[i]);
                let bare = glyph != Glyph::SPACE || self.shown.bare(i);
                glyph != Glyph::UNKNOWN && !shown.in_table() && shown.keeps_under(*pen, blank, bare)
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
        self.shown.fill(&fill.block, fill.glyph, fill.pen, pen);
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
        for y in region.rows.clone() {
            self.shown.restyle(y, region.cols(y, self.w()), change);
        }
    }
}
