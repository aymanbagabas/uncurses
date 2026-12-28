//! Rich-cell access is a short-lived projection. Iterating and painting
//! planes never allocates a parallel grid of Cell objects.
use super::{Canvas, Glyph, Pen, Plane, RowDamage};
use crate::buffer::{Bounded, Surface, SurfaceMut};
use crate::cell::Cell;
use crate::layout::{Position, Rect};
use crate::text::{TextSurface, WidthMode};
use std::ops::{Deref, DerefMut};

/// A single resolved cell. For borrowed runs use [`Canvas::get`] and
/// [`Canvas::text`] directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellView(Cell);

impl Deref for CellView {
    type Target = Cell;
    fn deref(&self) -> &Cell {
        &self.0
    }
}

/// Exclusive access to one logical cell. Drop writes changes back to
/// the original planes before the frame can be encoded or borrowed again.
pub struct Edit<'a, G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> {
    frame: &'a mut Canvas<G, P, D>,
    pos: Position,
    cell: Cell,
}

impl<G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> Deref for Edit<'_, G, P, D> {
    type Target = Cell;
    fn deref(&self) -> &Cell {
        &self.cell
    }
}
impl<G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> DerefMut for Edit<'_, G, P, D> {
    fn deref_mut(&mut self) -> &mut Cell {
        &mut self.cell
    }
}
impl<G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> Drop for Edit<'_, G, P, D> {
    fn drop(&mut self) {
        let Self { frame, pos, cell } = self;
        let Some(i) = frame.index(pos.x, pos.y) else {
            return;
        };
        let glyph = frame.planes.glyphs[i];
        // An unpainted cell reads as a blank: left a blank, it stays
        // unpainted.
        if glyph == Glyph::UNKNOWN {
            if *cell != Cell::BLANK {
                frame.set_cell(*pos, cell);
            }
            return;
        }
        if cell.width() != glyph.width() || cell.content() != &*frame.text(glyph) {
            frame.set_cell(*pos, cell);
            return;
        }
        // Styling a continuation must neither repaint the owner with that
        // style nor erase any of its other continuations.
        let pen = frame.cell_pen(cell);
        if frame.planes.pens[i] != pen {
            frame.planes.pens[i] = pen;
            frame.touch(pos.y, usize::from(pos.x), usize::from(pos.x) + 1);
        }
    }
}

impl<G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> Canvas<G, P, D> {
    fn cell_pen(&mut self, cell: &Cell) -> Pen {
        match cell.link() {
            Some(link) => self.atlas.linked_pen(&cell.style(), link),
            None => self.atlas.pen(&cell.style()),
        }
    }

    pub(crate) fn resolve_column(&self, i: usize) -> Cell {
        let glyph = self.planes.glyphs[i];
        let pen = self.planes.pens[i];
        if glyph == Glyph::UNKNOWN || glyph == Glyph::SPACE && pen == Pen::DEFAULT {
            return Cell::BLANK;
        }
        let mut cell = Cell::new(&*self.text(glyph), glyph.width());
        let (style, link) = self.pen_style(pen);
        cell.set_style(style);
        cell.set_link(link.cloned());
        cell
    }
}

impl<G, P, D> Bounded for Canvas<G, P, D> {
    fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }
}

impl<G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> Surface for Canvas<G, P, D> {
    type Read<'a>
        = CellView
    where
        Self: 'a;
    fn cell(&self, pos: Position) -> Option<CellView> {
        self.index(pos.x, pos.y)
            .map(|i| CellView(self.resolve_column(i)))
    }
}

impl<G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> SurfaceMut for Canvas<G, P, D> {
    type Edit<'a>
        = Edit<'a, G, P, D>
    where
        Self: 'a;
    fn cell_mut(&mut self, pos: Position) -> Option<Self::Edit<'_>> {
        let cell = self.cell(pos)?.0;
        Some(Edit {
            frame: self,
            pos,
            cell,
        })
    }
    fn clear(&mut self) {
        self.clear();
    }
    #[inline]
    fn set_cell(&mut self, pos: Position, cell: &Cell) {
        let width = cell.width();
        let Some(i) = self.index(pos.x, pos.y).filter(|_| width > 0) else {
            return;
        };
        let text = cell.content();
        let glyph = match Glyph::encoding(text, width) {
            Some(Some(glyph)) => glyph,
            // One scalar given a width it does not draw at.
            Some(None) => {
                let pen = self.cell_pen(cell);
                self.put_forced(pos.x, pos.y, text, width, pen);
                return;
            }
            None => {
                let held = self.planes.glyphs[i];
                // A cell takes the cluster it holds when a frame is drawn
                // again: comparing the text finds it without a lookup.
                match held.cluster_index() {
                    Some(index)
                        if held.width() == width
                            && !text.is_empty()
                            && self.atlas.clusters.holds(index, text) =>
                    {
                        held
                    }
                    // A cell with no text still claims its columns.
                    _ => match match text {
                        "" => self.atlas.blank_of_width(width),
                        text => self.atlas.glyph_of_width(text, width),
                    } {
                        Some(glyph) => glyph,
                        None => {
                            let pen = self.cell_pen(cell);
                            self.put_forced(pos.x, pos.y, text, width, pen);
                            return;
                        }
                    },
                }
            }
        };
        let pen = self.cell_pen(cell);
        // Most cells of a frame drawn again are what they were.
        let pens = &self.planes.pens;
        if self.planes.glyphs[i] == glyph
            && glyph != Glyph::SPACE
            && usize::from(pos.x) + usize::from(width) <= usize::from(self.width)
            && pens[i..i + usize::from(width)].iter().all(|&p| p == pen)
        {
            return;
        }
        self.put_at(i, pos.x, pos.y, glyph, pen);
    }
}

impl<G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> TextSurface for Canvas<G, P, D> {
    fn width_mode(&self) -> WidthMode {
        self.width_policy().mode
    }
    fn eaw_wide(&self) -> bool {
        self.width_policy().eaw_wide
    }
    /// Printable ASCII measures a column a byte, without segmenting it.
    fn str_width(&self, s: &str) -> u16 {
        let policy = self.width_policy();
        crate::text::literal_width(s, policy.mode, policy.eaw_wide)
    }
    fn set_str(
        &mut self,
        pos: impl Into<Position>,
        s: &str,
        pen: impl Into<crate::text::Pen>,
    ) -> Position {
        let pos = pos.into();
        let pen = pen.into();
        if self.contains(pos)
            && !s.is_empty()
            && super::lanes::printable_ascii_prefix(s.as_bytes()) == s.len()
        {
            let token = match &pen.link {
                Some(link) => self.atlas.linked_pen(&pen.style, link),
                None => self.atlas.pen(&pen.style),
            };
            return Position::new(self.put_ascii(pos.x, pos.y, s.as_bytes(), token), pos.y);
        }
        let mode = self.width_policy();
        let clip = self.bounds();
        crate::text::paint_literal(
            self,
            pos,
            clip,
            s,
            crate::text::WrapMode::Truncate,
            mode.mode,
            mode.eaw_wide,
            &pen,
        )
    }
}

impl<G, P, D> Bounded for &mut Canvas<G, P, D> {
    fn bounds(&self) -> Rect {
        (**self).bounds()
    }
}
impl<G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> Surface for &mut Canvas<G, P, D> {
    type Read<'a>
        = CellView
    where
        Self: 'a;
    fn cell(&self, pos: Position) -> Option<CellView> {
        (**self).cell(pos)
    }
}
impl<G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> SurfaceMut for &mut Canvas<G, P, D> {
    type Edit<'a>
        = Edit<'a, G, P, D>
    where
        Self: 'a;
    fn cell_mut(&mut self, pos: Position) -> Option<Self::Edit<'_>> {
        (**self).cell_mut(pos)
    }
    fn set_cell(&mut self, pos: Position, cell: &Cell) {
        (**self).set_cell(pos, cell);
    }
    fn clear(&mut self) {
        (**self).clear();
    }
}
impl<G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> TextSurface for &mut Canvas<G, P, D> {
    fn width_mode(&self) -> WidthMode {
        (**self).width_mode()
    }
    fn eaw_wide(&self) -> bool {
        (**self).eaw_wide()
    }
    fn set_str(
        &mut self,
        pos: impl Into<Position>,
        s: &str,
        pen: impl Into<crate::text::Pen>,
    ) -> Position {
        (**self).set_str(pos, s, pen)
    }
}
