//! Moving the cells of a block within it: rows of the screen or of a pane,
//! and columns.

use super::*;
use crate::ansi::sequence::wire;

/// A shift as it goes out: the values it writes, which are what it is
/// priced by.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShiftPlan {
    /// About the bytes it takes, and for rows also the move from where it
    /// leaves the cursor to the first cell it opens, where drawing resumes.
    pub cost: usize,
    form: Form,
}

#[derive(Debug, Clone, Copy)]
enum Form {
    /// Inside bounds, from any cell of them, or from the one named.
    Within(Bounds, Option<Cup>, Op),
    /// One or two operations, each from the start of its own cells, where
    /// it leaves the cursor.
    At([Option<((u16, u16), Op)>; 2]),
    /// `DECCRA`: the cells that stay are copied to where they land, those
    /// the shift opens keep what they showed, and the cursor stays.
    Copy(CopyRect),
}

/// A sequence that moves cells by a count.
#[derive(Debug, Clone, Copy)]
enum Op {
    /// The rows of the region, wherever the cursor is.
    Su(u16),
    Sd(u16),
    /// The rows from the cursor's on.
    Dl(u16),
    Il(u16),
    /// The columns from the cursor's on, in every row of the region.
    Decdc(u16),
    Decic(u16),
    /// The rows of the region, when the cursor is on its last or its first,
    /// as a terminal scrolls its own output.
    Lf(u16),
    Ri(u16),
}

wire! {
    Op {
        Self::Su(n) => Su::new(n),
        Self::Sd(n) => Sd::new(n),
        Self::Dl(n) => Dl::new(n),
        Self::Il(n) => Il::new(n),
        Self::Decdc(n) => Decdc::new(n),
        Self::Decic(n) => Decic::new(n),
        Self::Lf(n) => Lf.times(n),
        Self::Ri(n) => Ri.times(n),
    }
}

impl Op {
    /// The operation that moves cells `by`: `near` moves them up or left,
    /// and `far` down or right.
    fn toward(by: isize, near: fn(u16) -> Self, far: fn(u16) -> Self) -> Self {
        let n = by.unsigned_abs() as u16;
        if by > 0 { near(n) } else { far(n) }
    }

    /// What a terminal supports that has it.
    fn needs(self) -> Optimizations {
        match self {
            Self::Su(_) | Self::Sd(_) => Optimizations::SU_SD,
            Self::Dl(_) | Self::Il(_) => Optimizations::IL_DL,
            Self::Decdc(_) | Self::Decic(_) => Optimizations::HSCROLL,
            Self::Lf(_) | Self::Ri(_) => Optimizations::empty(),
        }
    }
}

/// What confines a shift where the edges of the screen do not: left and
/// right margins, a region, or both, set before it and reset after.
#[derive(Debug, Clone, Copy, Default)]
struct Bounds {
    margins: Option<Margins>,
    region: Option<ScrollRegion>,
}

impl Bounds {
    fn open(self) -> impl Encoded {
        let margins = self
            .margins
            .map(|margins| (SetMode(Mode::LEFT_RIGHT_MARGIN), margins));
        (margins, self.region)
    }

    /// Resetting the margins' mode resets the margins.
    fn close(self) -> impl Encoded {
        (
            self.margins.map(|_| ResetMode(Mode::LEFT_RIGHT_MARGIN)),
            self.region.map(|_| ScrollRegion::SCREEN),
        )
    }

    fn any(self) -> bool {
        self.margins.is_some() || self.region.is_some()
    }

    /// Where a shift inside them leaves `cursor`.
    ///
    /// Setting a region homes the cursor, to the top of the region on some
    /// terminals and of the screen on most; the reset to the whole screen
    /// ends at the top either way. Margins home it too, though not on every
    /// terminal to one place. And one that waits to wrap, or is adrift, may
    /// not wait or drift the same way after cells move under it.
    fn leave(self, cursor: Option<Cursor>) -> Option<Cursor> {
        match self {
            Self {
                region: Some(_), ..
            } => Some(Cursor::HOME),
            Self {
                margins: Some(_), ..
            } => None,
            _ => cursor.filter(|cursor| cursor.cell().is_some()),
        }
    }
}

impl ShiftPlan {
    /// Whether the cells it opens are blank. After a copy they show what
    /// they did.
    pub fn blanks(&self) -> bool {
        !matches!(self.form, Form::Copy(_))
    }
}

impl Term {
    /// The cheapest way to make `shift`, if the terminal has one.
    ///
    /// Rows of the whole width scroll inside a region (`DECSTBM`, `SU` or
    /// `SD`), by lines deleted and inserted at the edges of the block, or,
    /// where the block is the screen, by line feeds on its last row or
    /// reverse indexes on its first. Rows of a pane are copied (`DECCRA`),
    /// or scroll inside margins (`DECSLRM`) too. Columns are deleted or
    /// inserted (`DECDC`, `DECIC`) inside what bounds they need.
    pub fn plan_shift(&self, shift: &Shift) -> Option<ShiftPlan> {
        let Block { rows, cols } = &shift.block;
        let forms = match shift.by {
            By::Rows(by) => {
                let pan = Op::toward(by, Op::Su, Op::Sd);
                if cols.len() == self.w() {
                    [
                        self.within(rows, cols, None, pan),
                        self.lines(rows, by),
                        self.feeds(rows, by),
                    ]
                } else {
                    [self.copied(shift), self.within(rows, cols, None, pan), None]
                }
            }
            By::Cols(by) => {
                // The cells from the cursor's column on move, so only the
                // right margin confines them.
                let from = (rows.start as u16, cols.start as u16);
                let op = Op::toward(by, Op::Decdc, Op::Decic);
                [
                    self.within(rows, &(0..cols.end), Some(from), op),
                    None,
                    None,
                ]
            }
        };
        let reached = match shift.by {
            By::Rows(_) => {
                let (row, col) = shift.moved().opened.corner();
                Some((col as u16, row as u16))
            }
            By::Cols(_) => None,
        };
        forms
            .into_iter()
            .flatten()
            .map(|form| {
                let (len, cursor) = self.form_cost(form);
                let reach = reached.map_or(0, |cell| self.reach(cursor, cell));
                ShiftPlan {
                    cost: len + reach,
                    form,
                }
            })
            .min_by_key(|plan| plan.cost)
    }

    /// `op` inside the bounds of `rows` and `cols`, with the cursor at the
    /// row and column `from` where it matters.
    fn within(
        &self,
        rows: &Range<usize>,
        cols: &Range<usize>,
        from: Option<(u16, u16)>,
        op: Op,
    ) -> Option<Form> {
        let (left, right) = (cols.start as u16, self.last_column(cols.end - 1));
        let (top, bottom) = (rows.start as u16, self.last_row(rows.end - 1));
        let bounds = Bounds {
            margins: (left > 0 || right.is_some()).then_some(Margins { left, right }),
            region: (top > 0 || bottom.is_some()).then_some(ScrollRegion { top, bottom }),
        };
        let mut needs = op.needs();
        needs.set(Optimizations::SLRM, bounds.margins.is_some());
        needs.set(Optimizations::CSR, bounds.region.is_some());
        // A region is at least two rows, and a band has none.
        let takes =
            self.caps.has(needs) && !self.band() && (bounds.region.is_none() || rows.len() > 1);
        takes.then(|| match from {
            // Unconfined, the columns of any row do, so the cursor's.
            Some((_, x)) if !bounds.any() => {
                let y = self.cursor.map_or(0, Cursor::row);
                Form::At([Some(((x, y), op)), None])
            }
            from => Form::Within(bounds, from.map(|(y, x)| Cup::new(y, x)), op),
        })
    }

    /// Lines deleted where rows leave the block and inserted where rows
    /// enter it. Below the block, the insert undoes what the delete moved,
    /// so a block that ends at the screen's foot needs one of them.
    ///
    /// A band always takes both, and nothing else: its rows have no
    /// addresses, and what lies below it is not its own.
    fn lines(&self, rows: &Range<usize>, by: isize) -> Option<Form> {
        let last = rows.end - by.unsigned_abs();
        let below = (rows.end < usize::from(self.height) || self.band()).then_some(last);
        let (delete, insert) = if by > 0 {
            (Some(rows.start), below)
        } else {
            (below, Some(rows.start))
        };
        let n = by.unsigned_abs() as u16;
        let takes = self.caps.has(Op::Dl(n).needs()) && self.holds(rows.end as u16 - 1);
        takes.then(|| {
            Form::At([
                delete.map(|row| ((0, row as u16), Op::Dl(n))),
                insert.map(|row| ((0, row as u16), Op::Il(n))),
            ])
        })
    }

    /// Line feeds on the screen's last row, or reverse indexes on its
    /// first: any terminal scrolls for them, since the canvas keeps the
    /// margins at the screen's edges.
    fn feeds(&self, rows: &Range<usize>, by: isize) -> Option<Form> {
        let edge = if by > 0 { self.height - 1 } else { 0 };
        (*rows == (0..self.height.into()) && !self.band())
            .then(|| Form::At([Some(((0, edge), Op::toward(by, Op::Lf, Op::Ri))), None]))
    }

    fn copied(&self, shift: &Shift) -> Option<Form> {
        let moved = shift.moved();
        (self.caps.has(Optimizations::RECT) && !self.band())
            .then(|| Form::Copy(self.copy(&moved.from, moved.to.corner())))
    }

    /// The bytes `form` takes from where the cursor is, and where it leaves
    /// the cursor.
    fn form_cost(&self, form: Form) -> (usize, Option<Cursor>) {
        match form {
            Form::Copy(copy) => (copy.encoded_len(), self.cursor),
            Form::Within(bounds, from, op) => {
                let len = (from, op).encoded_len();
                let around = bounds.open().encoded_len() + bounds.close().encoded_len();
                (around + len, bounds.leave(self.cursor))
            }
            Form::At(ops) => {
                let (mut len, mut cursor) = (0, self.cursor);
                for (cell, op) in ops.into_iter().flatten() {
                    len += self.reach(cursor, cell) + op.encoded_len();
                    cursor = Some(cell.into());
                }
                (len, cursor)
            }
        }
    }

    /// Make `shift` as `plan` has it. What leaves the block is lost; the
    /// cells it opens are default blanks, or show what they did after a
    /// [copy](ShiftPlan::blanks).
    ///
    /// No wide glyph may cross an edge of the block or of what lands in it.
    pub fn shift(&mut self, o: &mut Out<'_>, shift: &Shift, plan: ShiftPlan) {
        if plan.blanks() {
            // Opened cells take the background, or none.
            self.use_erase(o, Pen::DEFAULT);
        }
        match plan.form {
            Form::Copy(copy) => o.bytes.emit(copy),
            Form::Within(bounds, from, op) => {
                o.bytes.emit((bounds.open(), from, op, bounds.close()));
                self.cursor = bounds.leave(self.cursor);
            }
            Form::At(ops) => {
                for ((x, y), op) in ops.into_iter().flatten() {
                    self.move_to(o, x, y, false);
                    o.bytes.emit(op);
                }
            }
        }
        let Moved { from, to, opened } = shift.moved();
        self.shown.carry(&from, to.corner());
        if plan.blanks() {
            self.shown.blank(&opened, Pen::DEFAULT);
            self.shown.note_erased(&opened, self.pen);
        }
    }
}
