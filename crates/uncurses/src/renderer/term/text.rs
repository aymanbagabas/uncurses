//! Writing glyphs: strokes of text, and the encoders that write each in one
//! reserved store.

use super::*;

/// A horizontal write with a definite entry pen and extent. The payload is
/// borrowed from the painted frame only when the write is executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::renderer) struct Stroke {
    pub x: u16,
    pub y: u16,
    pub end: u16,
    pub pen: Pen,
    pub text: Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::renderer) enum Text {
    Ascii,
    Scalars,
    Cluster(u32),
    /// A glyph cut by the right edge, which shows as blanks.
    Clipped,
}

/// Single-byte glyphs, written as their low bytes.
pub(crate) struct Ascii<'a>(pub &'a [Glyph]);

// SAFETY: one byte per glyph.
unsafe impl Emit for Ascii<'_> {
    #[inline(always)]
    fn max_len(&self) -> usize {
        self.0.len()
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.map_bytes(self.0, |g| g.0 as u8);
    }
}

/// A scalar glyph's UTF-8 bytes, written with one store.
pub(crate) struct Scalar(pub Glyph);

// SAFETY: a scalar is at most four bytes.
unsafe impl Emit for Scalar {
    #[inline(always)]
    fn max_len(&self) -> usize {
        4
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        let (word, len) = self.0.utf8();
        w.word(u64::from(word), len);
    }
}

/// Scalar glyphs and their continuations, which write nothing.
pub(crate) struct Scalars<'a>(pub &'a [Glyph]);

// SAFETY: at most four bytes per glyph.
unsafe impl Emit for Scalars<'_> {
    #[inline(always)]
    fn max_len(&self) -> usize {
        self.0.len() * 4
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        for &glyph in self.0 {
            let (word, len) = glyph.utf8();
            w.word(u64::from(word), len);
        }
    }
}

/// The text of a cluster glyph, or blanks across its columns for one with
/// no text: a cell that claims columns still has to move the cursor past
/// them.
pub(crate) struct ClusterText<'a>(pub &'a str, pub Glyph);

// SAFETY: the text, or one byte per column.
unsafe impl Emit for ClusterText<'_> {
    #[inline]
    fn max_len(&self) -> usize {
        self.0.len().max(usize::from(self.1.width()))
    }
    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        if self.0.is_empty() {
            for _ in 0..self.1.width() {
                w.byte(b' ');
            }
        } else {
            w.bytes(self.0.as_bytes());
        }
    }
}

impl Term {
    /// Write a stroke and record what it shows.
    #[inline]
    pub(in crate::renderer) fn paint(&mut self, o: &mut Out<'_>, next: &View<'_>, stroke: Stroke) {
        self.draw::<true>(o, next, stroke);
    }
    #[inline]
    pub(in crate::renderer) fn draw<const RECORD: bool>(
        &mut self,
        o: &mut Out<'_>,
        next: &View<'_>,
        stroke: Stroke,
    ) {
        let Stroke {
            x,
            y,
            end,
            pen,
            text,
        } = stroke;
        let row = usize::from(y) * self.w();
        let cells = row + usize::from(x)..row + usize::from(end);
        let glyphs = &next.glyphs[cells.clone()];
        self.move_to(o, x, y, true);
        self.set_pen(o, pen);
        let pens = &next.pens[cells];
        if RECORD {
            self.copy_shown(usize::from(x), y, glyphs, pens);
        }
        self.advance(usize::from(end), y);
        match text {
            Text::Ascii => o.bytes.emit(Ascii(glyphs)),
            Text::Scalars => o.bytes.emit(Scalars(glyphs)),
            Text::Clipped => o.bytes.extend(std::iter::repeat_n(b' ', glyphs.len())),
            Text::Cluster(index) => {
                o.bytes.emit(ClusterText(o.clusters.get(index), glyphs[0]));
                if self.flow && o.clusters.uncertain(index) {
                    // The terminal decides how far it advances.
                    self.cursor = Cursor::Unknown;
                }
            }
        }
    }
    /// Write cells `from..end` of row `y` from column `from`, the last one
    /// the terminal and the canvas agree on, and let the terminal lay them
    /// out: the row holds a cluster the terminal may draw wider or narrower
    /// than measured, so no column past it has a name. With `blank`, the
    /// row is first erased to its end in that look, which every cell after
    /// `end` has.
    ///
    /// Autowrap is off meanwhile, so a cluster drawn wider cannot carry the
    /// row onto the next, and a carriage return settles the cursor after.
    pub(in crate::renderer) fn flow(
        &mut self,
        o: &mut Out<'_>,
        next: &View<'_>,
        y: u16,
        cells: std::ops::Range<usize>,
        blank: Option<Pen>,
    ) {
        self.move_to(o, cells.start as u16, y, false);
        if let Some(blank) = blank {
            self.use_erase(o, blank);
            o.bytes.emit(El::Right);
        }
        let row = usize::from(y) * self.w();
        let cells = row + cells.start..row + cells.end;
        self.retrace(o, next, cells.clone());
        o.bytes.push(b'\r');
        self.cursor = Cursor::At { x: 0, y };
        if !self.shown.glyphs.is_empty() {
            self.copy_shown(
                cells.start - row,
                y,
                &next.glyphs[cells.clone()],
                &next.pens[cells.clone()],
            );
            if let Some(blank) = blank {
                self.blank_shown(cells.end, row + self.w(), blank);
            }
        }
    }
    /// Write `cells` one glyph after another from where the cursor is,
    /// without autowrap, each with its own pen.
    pub(super) fn retrace(
        &mut self,
        o: &mut Out<'_>,
        cells: &View<'_>,
        range: std::ops::Range<usize>,
    ) {
        if range.is_empty() {
            return;
        }
        let wrap = self.caps.autowrap;
        if wrap {
            crate::ansi::mode::Mode::AUTO_WRAP.push_reset(o.bytes);
        }
        for i in range.clone() {
            let glyph = cells.glyphs[i];
            if glyph.is_continuation() {
                continue;
            }
            if glyph == Glyph::UNKNOWN {
                // Not the canvas's to draw: step over it.
                o.bytes.emit(crate::ansi::cursor::Cuf::new(1));
                continue;
            }
            let room = range.end - i;
            if usize::from(glyph.width()) > room {
                self.set_pen(o, cells.pens[i].on_blank().reduced(self.caps.profile));
                o.bytes.extend(std::iter::repeat_n(b' ', room));
                continue;
            }
            self.set_pen(o, cells.pens[i].reduced(self.caps.profile));
            match glyph.cluster_index() {
                Some(index) => o.bytes.emit(ClusterText(o.clusters.get(index), glyph)),
                None => o.bytes.emit(Scalar(glyph)),
            }
        }
        if wrap {
            crate::ansi::mode::Mode::AUTO_WRAP.push_set(o.bytes);
        }
    }
}
