//! Rendering without an image of the terminal: what was painted since the
//! last render is the update.

use super::super::canvas::{Span, View};
use super::super::renderer::Renderer;
use super::super::term::{Addressing, Edit, EditOp, Out, Stroke, Text};
use super::super::{Glyph, Pen};
use super::MIN_ERASE;
use super::diff::{Cell, Cells};

impl Renderer {
    /// Repaint the cells of `next` that `damage` names, painted since the
    /// last render, with no image of what the terminal shows.
    /// With `erased`, the terminal was just cleared to blanks.
    pub(crate) fn encode_damage(
        &mut self,
        next: View<'_>,
        damage: &mut [Span],
        o: &mut Out<'_>,
        erased: bool,
    ) {
        let flow = self.flows() && o.clusters.any_uncertain();
        let w = self.term.w();
        let profile = self.term.caps.profile;
        let shared = self.term.addressing == Addressing::Shared;
        // With no image of the screen, a row may still hold a cluster the
        // terminal drew at another width, so touched rows are laid out
        // whole by the terminal once any such cluster exists: rows the
        // canvas paints whole, as the erase that starts them takes every
        // cell.
        for (y, damage) in damage.iter_mut().enumerate() {
            let span = std::mem::replace(damage, Span::CLEAN);
            if !span.changed() {
                continue;
            }
            let row = y * w;
            if flow && !(shared && next.glyphs[row..row + w].contains(&Glyph::UNKNOWN)) {
                let last = next.glyphs[row..row + w]
                    .iter()
                    .zip(&next.pens[row..row + w])
                    .rposition(|(&g, &p)| g != Glyph::SPACE || p != Pen::DEFAULT)
                    .map_or(0, |i| i + 1);
                self.term
                    .flow(o, &next, y as u16, 0..last, Some(Pen::DEFAULT));
                continue;
            }
            let mut x = usize::from(span.lo);
            let mut hi = usize::from(span.hi);
            // A whole suffix of known blanks can be erased even with no
            // history. Never extend the erase outside this update.
            let mut tail = None;
            if !erased && hi == w && hi - x >= MIN_ERASE && next.glyphs[row + w - 1] == Glyph::SPACE
            {
                let raw = next.pens[row + w - 1];
                let blank = raw.reduced(profile);
                if self.term.erasable(blank) {
                    let count = Cells::of(&next, row + x..row + w).trailing(Cell::blank(raw));
                    if count >= MIN_ERASE {
                        hi -= count;
                        tail = Some(blank);
                    }
                }
            }
            while x > 0 && next.glyphs[row + x].is_continuation() {
                x -= 1;
            }
            while x < hi {
                let i = row + x;
                let glyph = next.glyphs[i];
                let raw = next.pens[i];
                if glyph == Glyph::UNKNOWN
                    || glyph.is_continuation()
                    || (erased && glyph == Glyph::SPACE && raw == Pen::DEFAULT)
                {
                    x += 1;
                    continue;
                }
                let mut end = x + usize::from(glyph.width());
                let text = if end > w {
                    end = w;
                    Text::Clipped
                } else if let Some(index) = glyph.cluster_index() {
                    Text::Cluster(index)
                } else {
                    let mut ascii = glyph.is_ascii();
                    while end < hi {
                        let g = next.glyphs[row + end];
                        if g == Glyph::UNKNOWN
                            || g.cluster_index().is_some()
                            || g.is_continuation()
                            || next.pens[row + end] != raw
                            || (erased && g == Glyph::SPACE && raw == Pen::DEFAULT)
                            || end + usize::from(g.width()) > w
                        {
                            break;
                        }
                        ascii &= g.is_ascii();
                        end += usize::from(g.width());
                    }
                    if ascii { Text::Ascii } else { Text::Scalars }
                };
                let pen = if text == Text::Clipped {
                    raw.on_blank()
                } else {
                    raw
                };
                let stroke = Stroke {
                    x: x as u16,
                    y: y as u16,
                    end: end as u16,
                    pen: pen.reduced(profile),
                    text,
                };
                self.term.paint(o, &next, stroke, None);
                x = end;
            }
            if let Some(blank) = tail {
                let (x, y) = (hi as u16, y as u16);
                let op = EditOp::EraseRest { from: x, blank };
                self.term.edit(o, Edit { x, y, op });
            }
        }
    }
}
