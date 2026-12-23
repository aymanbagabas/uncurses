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
    /// Glyphs with clusters among them, each of which the terminal draws at
    /// the width the canvas measured.
    Glyphs,
    Cluster(u32),
    Styled,
    /// A glyph cut by the right edge, which shows as blanks.
    Clipped,
}

/// A cursor move can finish by printing unchanged cells with either
/// pen. The split is where the pen changes, in screen columns.
#[derive(Debug, Clone, Copy)]
pub(in crate::renderer) struct Approach {
    pub step: Step,
    pub start: u16,
    pub split: u16,
}

/// The shortest run of one repeated byte worth a `REP`: the byte and
/// `CSI 5 b` take five bytes, so six copies are the first saving.
pub(in crate::renderer) const MIN_REPEAT: usize = 6;

/// Choose REP inside a homogeneous write, independent of its position
/// in the route. ASCII and UTF-8 share the same scan and keep their own
/// bulk encoders. REP must immediately follow the scalar it repeats.
#[inline]
fn write_text<'a, E: Emit>(
    bytes: &mut Vec<u8>,
    prefix: impl Emit,
    glyphs: &'a [Glyph],
    repeatable: usize,
    literal: impl Fn(&'a [Glyph]) -> E,
    minimum: usize,
) {
    if repeatable < minimum {
        bytes.emit((prefix, literal(glyphs)));
        return;
    }
    let mut head = Some(prefix);
    let mut start = 0;
    let mut i = 0;
    while i + minimum <= repeatable {
        // Every candidate starting before the last cell of the
        // window includes its final pair. A mismatch skips all of them.
        let last = i + minimum - 1;
        if glyphs[last] != glyphs[last - 1] {
            i = last;
            continue;
        }
        let g = glyphs[i];
        if glyphs[i + 1] != g {
            i += 1;
            continue;
        }
        let n = 2 + glyphs[i + 2..repeatable]
            .iter()
            .take_while(|&&h| h == g)
            .count();
        let size = g.utf8().1;
        // A terminal that remembers one UTF-16 unit can only repeat BMP
        // scalars. A wide scalar is followed by a continuation.
        if g.width() == 1
            && size <= 3
            && let Some(rep) = Rep::new(n as u16 - 1)
            && rep.encoded_len() < (n - 1) * size
        {
            bytes.emit((head.take(), literal(&glyphs[start..=i]), rep));
            start = i + n;
        }
        i += n;
    }
    bytes.emit((head, literal(&glyphs[start..])));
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

/// Glyphs and their continuations, clusters among them, read from `clusters`.
pub(crate) struct Glyphs<'a> {
    pub glyphs: &'a [Glyph],
    pub clusters: &'a Clusters,
}

// SAFETY: a scalar's four bytes, or what a cluster's text writes.
unsafe impl Emit for Glyphs<'_> {
    #[inline]
    fn max_len(&self) -> usize {
        let each = |&g: &Glyph| match g.cluster_index() {
            Some(index) => ClusterText(self.clusters.get(index), g).max_len(),
            None => 4,
        };
        self.glyphs.iter().map(each).sum()
    }
    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        for &glyph in self.glyphs {
            match glyph.cluster_index() {
                Some(index) => ClusterText(self.clusters.get(index), glyph).emit(w),
                None => {
                    let (word, len) = glyph.utf8();
                    w.word(u64::from(word), len);
                }
            }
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

/// Narrow scalar glyphs, each after the change to the pen it needs, from
/// the terminal's pen in `wire`, which is left holding the last one.
struct Styled<'a> {
    glyphs: &'a [Glyph],
    pens: &'a [Pen],
    wire: &'a std::cell::Cell<Pen>,
}

// SAFETY: at most a pen change and a scalar per glyph.
unsafe impl Emit for Styled<'_> {
    #[inline(always)]
    fn max_len(&self) -> usize {
        self.glyphs.len() * (SGR_LEN + 4)
    }

    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        let mut wire = self.wire.get();
        for (&glyph, &pen) in self.glyphs.iter().zip(self.pens) {
            let to = wire.for_cell(glyph, pen);
            PenSgr::between(wire, to).emit(w);
            wire = to;
            Scalar(glyph).emit(w);
        }
        self.wire.set(wire);
    }
}

impl Term {
    /// Every write, scheduled or immediate, commits exactly the
    /// same span and postcondition. A scheduled approach already includes
    /// the move and any safe overprint on either side of the pen change.
    #[inline]
    pub(in crate::renderer) fn paint(
        &mut self,
        o: &mut Out<'_>,
        next: &View<'_>,
        stroke: Stroke,
        approach: Option<Approach>,
    ) {
        self.draw::<true>(o, next, stroke, approach);
    }
    #[inline]
    pub(in crate::renderer) fn draw<const RECORD: bool>(
        &mut self,
        o: &mut Out<'_>,
        next: &View<'_>,
        stroke: Stroke,
        approach: Option<Approach>,
    ) {
        if self.restyles_as_vt420() {
            self.note_stroke(next, &stroke, approach.as_ref());
        }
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
        // A cluster the terminal may draw wider than measured goes out
        // without autowrap where it could reach the margin: a band cannot
        // find a row it wrapped onto, and a screen would scroll at its
        // foot. It cannot ride a pending wrap, which autowrap's end drops.
        let uncertain = match text {
            Text::Cluster(index) if self.flow && o.clusters.uncertain(index) => {
                Some(o.clusters.get(index).chars().count())
            }
            _ => None,
        };
        let guard = uncertain.is_some_and(|scalars| {
            self.caps.autowrap && (self.band() || usize::from(x) + 2 * scalars >= self.w())
        });
        let prefix = if let Some(Approach { step, start, split }) = approach {
            debug_assert!(self.pen.is_some_and(|p| !p.in_table()) && !pen.in_table());
            let before = row + usize::from(start)..row + usize::from(split);
            let after = before.end..cells.start;
            let change = PenSgr::between(self.pen.unwrap(), pen);
            self.pen = Some(pen);
            Some((
                step,
                Scalars(&next.glyphs[before]),
                change,
                Scalars(&next.glyphs[after]),
            ))
        } else {
            // Line feeds onto rows a band has yet to reach need a pen that
            // leaves default blanks; when the stroke's own pen does, it
            // goes first and serves both.
            if !self.holds(y) && pen.erases_to(Pen::DEFAULT) {
                self.set_pen(o, pen);
            }
            self.move_to(o, x, y, !guard);
            self.set_pen(o, pen);
            None
        };
        let pens = &next.pens[cells];
        if RECORD {
            self.copy_shown(usize::from(x), y, glyphs, pens);
        }
        self.advance(usize::from(end), y);
        // Several terminals wrap immediately on REP at the right margin.
        let repeatable = if self.caps.has(Optimizations::REP) {
            glyphs.len() - usize::from(end == self.width)
        } else {
            0
        };
        match text {
            Text::Ascii => write_text(o.bytes, prefix, glyphs, repeatable, Ascii, MIN_REPEAT),
            Text::Scalars => write_text(o.bytes, prefix, glyphs, repeatable, Scalars, 3),
            // A repeat would copy only a cluster's last code point.
            Text::Glyphs => o.bytes.emit((
                prefix,
                Glyphs {
                    glyphs,
                    clusters: o.clusters,
                },
            )),
            Text::Styled => {
                let wire = std::cell::Cell::new(pen);
                o.bytes.emit((
                    prefix,
                    Styled {
                        glyphs,
                        pens,
                        wire: &wire,
                    },
                ));
                self.pen = Some(wire.get());
            }
            Text::Clipped => {
                o.bytes.emit(prefix);
                o.bytes.extend(std::iter::repeat_n(b' ', glyphs.len()));
            }
            Text::Cluster(index) if uncertain.is_some() => {
                // The terminal decides how far it advances. Its columns are
                // erased first, so none drawn narrower keeps what it held.
                o.bytes.emit(prefix);
                let width = end - x;
                // Measured two columns or fewer, it is drawn no narrower.
                if width > 2 && self.caps.has(Optimizations::ECH) && pen.on_blank().erasable(false)
                {
                    o.bytes.emit(Ech::new(width));
                }
                if guard {
                    crate::ansi::mode::Mode::AUTO_WRAP.push_reset(o.bytes);
                }
                o.bytes.emit(ClusterText(o.clusters.get(index), glyphs[0]));
                if guard {
                    crate::ansi::mode::Mode::AUTO_WRAP.push_set(o.bytes);
                }
                // Drawn wider, it covered cells past its own.
                if RECORD && !self.shown.glyphs.is_empty() {
                    let past = (usize::from(x) + 2 * uncertain.unwrap_or(0)).min(self.w());
                    if past > usize::from(end) {
                        self.shown.glyphs[row + usize::from(end)..row + past].fill(Glyph::UNKNOWN);
                    }
                }
                self.cursor = if self.band() {
                    Cursor::Adrift { y }
                } else {
                    Cursor::Unknown
                };
            }
            Text::Cluster(index) => {
                o.bytes
                    .emit((prefix, ClusterText(o.clusters.get(index), glyphs[0])));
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
            // The cells' pens went out as the encoder chose.
            let end = row + self.w();
            self.bare[cells.start..end].fill(false);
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
