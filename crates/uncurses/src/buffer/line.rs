//! Owned-row helpers and the [`Line`] type alias used by callers that
//! need an allocated row (rather than a slice into a [`Buffer`]).

use crate::cell::Cell;

/// A single line of cells, used by helpers that allocate owned rows
/// (e.g. [`fill_line`]). Buffer accessors return slices (`&[Cell]`) so
/// callers don't pay an extra dereference through a per-row `Vec`.
pub type Line = Vec<Cell>;

/// Fill an existing row slot in place with `fill`. Wide fills
/// (`fill.width() > 1`) lay down primary + continuation pairs whose
/// continuation carries the fill's style; any trailing slot too narrow to
/// fit another pair is a plain blank.
pub(crate) fn fill_line_into(slot: &mut [Cell], fill: &Cell) {
    let width = slot.len();
    if fill.width() <= 1 {
        slot.fill(fill.clone());
        return;
    }
    let step = fill.width() as usize;
    // A continuation is the rest of the cell that owns it, so it answers
    // for that cell's colours too. Leaving it default paints a hole in the
    // second column of every pair when the fill carries a background.
    let mut cont = Cell::CONTINUATION;
    cont.copy_style_from(fill);
    let mut x = 0;
    while x + step <= width {
        slot[x] = fill.clone();
        for i in 1..step {
            slot[x + i] = cont.clone();
        }
        x += step;
    }
    while x < width {
        slot[x] = Cell::BLANK;
        x += 1;
    }
}

/// Create a new line of the given `width` filled with `fill`. Wide
/// fills (`fill.width() > 1`) lay down primary + continuation pairs; any
/// trailing slot too narrow to fit another pair is a plain blank.
pub fn fill_line(width: u16, fill: &Cell) -> Line {
    let mut line = blank_cells(width as usize);
    fill_line_into(&mut line, fill);
    line
}

/// Create a new blank line of the given width.
pub fn blank_line(width: u16) -> Line {
    blank_cells(width as usize)
}

/// Allocate `len` copies of [`Cell::BLANK`].
///
/// `vec![Cell::BLANK; len]` clones the value once per cell and checks it for
/// heap content and a link each time. Building each cell from the constant
/// lets the compiler store the same 48 bytes in a plain loop.
pub(crate) fn blank_cells(len: usize) -> Vec<Cell> {
    std::iter::repeat_with(|| Cell::BLANK).take(len).collect()
}
