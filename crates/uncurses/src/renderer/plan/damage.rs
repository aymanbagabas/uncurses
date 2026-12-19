//! Rendering without an image of the terminal: what was painted since the
//! last render is the update.

use super::super::canvas::{Canvas, Span};
use super::super::renderer::Renderer;
use super::super::term::{Out, Stroke, Text};
use super::super::{Glyph, Pen, Plane, RowDamage};

impl Renderer {
    /// Repaint what was painted in `canvas` since the last render, with no
    /// image of what the terminal shows: the damage itself is the update.
    /// With `erased`, the terminal was just cleared to blanks.
    pub(crate) fn encode_damage<G, P, D>(
        &mut self,
        canvas: &mut Canvas<G, P, D>,
        bytes: &mut Vec<u8>,
        erased: bool,
    ) where
        G: Plane<Glyph>,
        P: Plane<Pen>,
        D: Plane<RowDamage>,
    {
        let mut out = Out {
            bytes,
            pens: &canvas.atlas.pens,
            clusters: &canvas.atlas.clusters,
        };
        let flow = self.flows() && canvas.atlas.clusters.any_uncertain();
        let next = canvas.planes.view();
        let w = usize::from(canvas.width);
        let profile = self.term.caps.profile;
        // With no image of the screen, a row may still hold a cluster the
        // terminal drew at another width, so touched rows are laid out
        // whole by the terminal once any such cluster exists.
        for (y, damage) in canvas.damage.iter_mut().enumerate() {
            let span = std::mem::replace(damage, Span::CLEAN);
            if !span.changed() {
                continue;
            }
            let row = y * w;
            if flow {
                self.term.flow(&mut out, &next, y as u16, 0..w);
                continue;
            }
            let mut x = usize::from(span.lo);
            let hi = usize::from(span.hi);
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
                self.term.draw::<false>(&mut out, &next, stroke);
                x = end;
            }
        }
    }
}
