//! Blocks of cells, and what moving the cells within one does to it.

use std::ops::Range;

/// The cells of some rows and columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Block {
    pub rows: Range<usize>,
    pub cols: Range<usize>,
}

impl Block {
    /// The cells of row `y` in `cols`.
    pub fn row(y: usize, cols: Range<usize>) -> Self {
        Self {
            rows: y..y + 1,
            cols,
        }
    }

    /// The row and column of its first cell.
    pub fn corner(&self) -> (usize, usize) {
        (self.rows.start, self.cols.start)
    }

    /// The columns of row `y` it holds, as cells of a frame `width` wide.
    #[inline(always)]
    pub fn cells(&self, y: usize, width: usize) -> Range<usize> {
        y * width + self.cols.start..y * width + self.cols.end
    }
}

/// How far the cells of a block move: up or left for a positive distance,
/// down or right for a negative one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum By {
    Rows(isize),
    Cols(isize),
}

/// The cells of `block` moved within it. What leaves the block is lost, and
/// blanks open at the other side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shift {
    pub block: Block,
    pub by: By,
}

/// What a move does to a stretch or a block of cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Moved<T> {
    /// What stays inside, where it was.
    pub from: T,
    /// Where that lands.
    pub to: T,
    /// What the move opens.
    pub opened: T,
}

/// What moving the cells of `range` `by` does to it: toward its start for a
/// positive distance, no longer than the range.
#[inline(always)]
pub(crate) fn moved(range: &Range<usize>, by: isize) -> Moved<Range<usize>> {
    let Range { start, end } = *range;
    let n = by.unsigned_abs();
    let (near, far) = (start..end - n, start + n..end);
    if by > 0 {
        Moved {
            opened: near.end..end,
            from: far,
            to: near,
        }
    } else {
        Moved {
            opened: start..far.start,
            from: near,
            to: far,
        }
    }
}

impl Shift {
    /// The move that lands cells on `rows` and `cols` from `distance` rows
    /// away, below for a positive distance: its block spans the rows they
    /// leave and the rows they reach.
    pub fn onto(rows: Range<usize>, cols: Range<usize>, distance: isize) -> Self {
        let n = distance.unsigned_abs();
        let rows = if distance > 0 {
            rows.start..rows.end + n
        } else {
            rows.start - n..rows.end
        };
        Self {
            block: Block { rows, cols },
            by: By::Rows(distance),
        }
    }

    pub fn moved(&self) -> Moved<Block> {
        let Block { rows, cols } = &self.block;
        match self.by {
            By::Rows(by) => moved(rows, by).map(|rows| Block {
                rows,
                cols: cols.clone(),
            }),
            By::Cols(by) => moved(cols, by).map(|cols| Block {
                rows: rows.clone(),
                cols,
            }),
        }
    }
}

impl<T> Moved<T> {
    fn map<U>(self, each: impl Fn(T) -> U) -> Moved<U> {
        Moved {
            from: each(self.from),
            to: each(self.to),
            opened: each(self.opened),
        }
    }
}
