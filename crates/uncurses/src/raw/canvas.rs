//! The double-buffered planar grid and its painting operations.

use std::sync::Arc;

use super::clusters::Clusters;
use super::glyph::ScalarMemo;
use super::pen::PenTable;
use super::term::{Caps, Cursor, Out, Term};
use super::{Glyph, GlyphText, Pen};
use crate::color::Profile;
use crate::renderer::Optimizations;
use crate::style::{Link, Style};
use crate::text::WidthPolicy;

/// One plane per cell property, row-major.
#[derive(Debug, Clone, Default)]
pub(crate) struct Planes {
    pub glyphs: Vec<Glyph>,
    pub pens: Vec<Pen>,
}

impl Planes {
    pub fn filled(cells: usize, glyph: Glyph, pen: Pen) -> Self {
        Self {
            glyphs: vec![glyph; cells],
            pens: vec![pen; cells],
        }
    }

    /// The glyph words of cells `range`.
    #[inline(always)]
    pub fn glyph_words(&self, range: std::ops::Range<usize>) -> &[u32] {
        let glyphs = &self.glyphs[range];
        // SAFETY: `Glyph` is a `repr(transparent)` `u32`.
        unsafe { std::slice::from_raw_parts(glyphs.as_ptr().cast(), glyphs.len()) }
    }

    /// The pen words of cells `range`.
    #[inline(always)]
    pub fn pen_words(&self, range: std::ops::Range<usize>) -> &[u64] {
        let pens = &self.pens[range];
        // SAFETY: `Pen` is a `repr(transparent)` `u64`.
        unsafe { std::slice::from_raw_parts(pens.as_ptr().cast(), pens.len()) }
    }

    /// Whether cells `range` of the two frames are equal, compared as
    /// bytes.
    #[inline(always)]
    pub fn same(&self, other: &Self, range: std::ops::Range<usize>) -> bool {
        self.glyph_words(range.clone()) == other.glyph_words(range.clone())
            && self.pen_words(range.clone()) == other.pen_words(range)
    }
}

/// Buffers a render reuses, so a steady stream of frames allocates nothing.
#[derive(Debug, Clone, Default)]
pub(crate) struct Scratch {
    /// Which rows differ from what is shown.
    pub changed: Vec<bool>,
    /// Shown rows by hash, sorted.
    pub shown_rows: Vec<(u64, u16)>,
    /// Votes per scroll distance.
    pub votes: Vec<u32>,
    /// The hash of each row: shown, and painted for the changed rows.
    pub hashes: Vec<(u64, u64)>,
    /// Which rows' shown hashes still hold: a row keeps its hash from one
    /// frame to the next until something writes to it.
    pub hashed: Vec<bool>,
    /// The bytes repainting each row would take, once computed this frame.
    pub repaint: Vec<u32>,
}

impl Scratch {
    /// Forget the shown hashes of rows `rows`, which were written to.
    #[inline]
    pub fn forget_hashes(&mut self, rows: std::ops::Range<usize>) {
        let end = rows.end.min(self.hashed.len());
        self.hashed[rows.start.min(end)..end].fill(false);
    }
}

/// Columns of a row written since the last render, as a half-open range.
/// An empty range is a clean row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub lo: u16,
    pub hi: u16,
}

impl Span {
    pub const CLEAN: Self = Self {
        lo: u16::MAX,
        hi: 0,
    };

    #[inline(always)]
    fn add(&mut self, lo: u16, hi: u16) {
        self.lo = self.lo.min(lo);
        self.hi = self.hi.max(hi);
    }
}

/// A planar cell grid that renders only what changed.
///
/// A canvas holds two frames of [`Glyph`] and [`Pen`] planes: the one being
/// painted and the one the terminal shows. Painting writes the first and
/// notes which columns of each row it touched. [`render`](Self::render)
/// walks only those columns, skipping equal stretches of both planes a chunk
/// at a time, and for each changed run emits a cursor move, the pen
/// transitions, and the glyph bytes in one pass, copying the run into the
/// shown frame as it goes.
///
/// ```rust
/// use uncurses::color::Color;
/// use uncurses::raw::Canvas;
/// use uncurses::style::Style;
///
/// let mut canvas = Canvas::new(20, 2);
/// let green = canvas.pen(&Style::new().fg(Color::Green));
/// canvas.put_str(0, 0, "hello", green);
///
/// let mut out = Vec::new();
/// canvas.render(&mut out);
/// assert!(out.ends_with(b"\x1b[32mhello"));
///
/// // Painting the same text again renders nothing.
/// out.clear();
/// canvas.put_str(0, 0, "hello", green);
/// canvas.render(&mut out);
/// assert!(out.is_empty());
///
/// // The terminal keeps the green pen until the canvas hands it back.
/// canvas.reset_pen(&mut out);
/// assert_eq!(out, b"\x1b[m");
/// ```
#[derive(Debug, Clone)]
pub struct Canvas {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) next: Planes,
    pub(crate) damage: Vec<Span>,
    pub(crate) pens: PenTable,
    pub(crate) clusters: Clusters,
    pub(crate) policy: WidthPolicy,
    /// Glyphs of scalars measured with the policy.
    scalars: ScalarMemo,
    /// The terminal as the canvas knows it.
    pub(crate) term: Term,
    /// The next render starts by erasing the screen.
    pub(crate) erase: bool,
    /// Some row was painted since the last render.
    pub(crate) painted: bool,
    /// Some column was painted since the canvas was made or reset.
    pub(crate) painted_ever: bool,
    /// Rows lent out by [`row_mut`](Self::row_mut), whose pens may not be
    /// looks yet.
    lent: Vec<bool>,
    /// The last pen [`look`](Self::look) reduced, and its look.
    last_look: (Pen, Pen),
    pub(crate) scratch: Scratch,
}

impl Canvas {
    /// A blank canvas of `width` columns and `height` rows that owns the
    /// screen.
    ///
    /// The first render erases the screen, so the shown frame starts out
    /// known to be blank. To draw over a screen the canvas shares, such as
    /// below a shell prompt, see [`set_owns_screen`](Self::set_owns_screen).
    pub fn new(width: u16, height: u16) -> Self {
        let cells = usize::from(width) * usize::from(height);
        let caps = Caps::new(
            Optimizations::default() | Optimizations::ONLCR,
            Profile::TrueColor,
            true,
        );
        Self {
            width,
            height,
            next: Planes::filled(cells, Glyph::SPACE, Pen::DEFAULT),
            damage: vec![Span::CLEAN; usize::from(height)],
            pens: PenTable::default(),
            clusters: Clusters::default(),
            policy: WidthPolicy::default(),
            scalars: ScalarMemo::default(),
            lent: vec![false; usize::from(height)],
            last_look: (Pen::DEFAULT, Pen::DEFAULT),
            term: Term::new(width, height, caps, true),
            erase: true,
            painted: false,
            painted_ever: false,
            scratch: Scratch::default(),
        }
    }

    /// The width in columns.
    pub fn width(&self) -> u16 {
        self.width
    }

    /// The height in rows.
    pub fn height(&self) -> u16 {
        self.height
    }

    /// Set how text is measured. Use the policy the terminal measures with.
    pub fn set_width_policy(&mut self, policy: WidthPolicy) {
        if policy != self.policy {
            self.policy = policy;
            self.scalars.clear();
        }
    }

    /// Set the color profile colors are reduced to.
    ///
    /// The frame keeps every pen as the profile draws it, its look, so
    /// columns whose colors differ only in what the profile cannot show
    /// compare equal and are not drawn again. A change reduces what is
    /// painted to the new profile and repaints it; colors the old profile
    /// dropped come back only when painted again.
    pub fn set_color_profile(&mut self, profile: Profile) {
        if profile != self.term.caps.profile {
            let caps = self.term.caps;
            self.term.caps = Caps::new(caps.optimizations, profile, caps.autowrap);
            self.last_look = (Pen::DEFAULT, Pen::DEFAULT);
            for pen in &mut self.next.pens {
                *pen = pen.reduced(profile);
            }
            // The terminal's pen was reduced by the old profile.
            self.term.pen = None;
            self.forget_shown();
        }
    }

    /// The look of `pen`: the pen as the color profile draws it. The last
    /// pen looked at is remembered, since paints tend to repeat a pen.
    #[inline(always)]
    fn look(&mut self, pen: Pen) -> Pen {
        if self.term.caps.profile == Profile::TrueColor {
            return pen;
        }
        if self.last_look.0 != pen {
            self.last_look = (pen, pen.reduced(self.term.caps.profile));
        }
        self.last_look.1
    }

    /// Set whether the canvas owns the whole screen. On by default.
    ///
    /// A canvas that owns the screen erases it before its first frame and
    /// after [`invalidate`](Self::invalidate), and may erase and scroll any
    /// row. One that does not starts from a screen it does not know, draws
    /// only what is painted, and erases or scrolls only rows it has drawn in
    /// full, so content around it, such as a shell's history, survives.
    pub fn set_owns_screen(&mut self, owns: bool) {
        self.term.owns = owns;
        self.erase &= owns;
        if !owns && !self.painted_ever {
            // Nothing is painted yet, so nothing is the canvas's to draw.
            self.next.glyphs.fill(Glyph::UNKNOWN);
        }
    }

    /// Set the sequences the terminal supports beyond cursor addressing.
    ///
    /// The canvas uses [`BCE`](Optimizations::BCE) to erase colored blanks,
    /// [`ECH`](Optimizations::ECH) to erase blanks inside a row,
    /// [`REP`](Optimizations::REP) to repeat a glyph,
    /// [`ICH`](Optimizations::ICH) and [`DCH`](Optimizations::DCH) to shift
    /// the rest of a row, [`CHA`](Optimizations::CHA),
    /// [`VPA`](Optimizations::VPA), and [`BS`](Optimizations::BS) to move,
    /// and [`CSR`](Optimizations::CSR) with [`SU_SD`](Optimizations::SU_SD),
    /// or [`IL_DL`](Optimizations::IL_DL), to scroll. The default is
    /// [`Optimizations::default`] with [`ONLCR`](Optimizations::ONLCR), which
    /// keeps line feeds for moves to the first column; in raw mode, where a
    /// line feed keeps the column, leave `ONLCR` out so short moves down use
    /// it.
    pub fn set_optimizations(&mut self, optimizations: Optimizations) {
        let caps = self.term.caps;
        self.term.caps = Caps::new(optimizations, caps.profile, caps.autowrap);
    }

    /// Set whether the terminal wraps at the right margin (DECAWM), which
    /// is on unless the application turned it off.
    ///
    /// With autowrap, a glyph written after the last column of a row lands
    /// at the start of the next with no cursor move in between.
    pub fn set_autowrap(&mut self, autowrap: bool) {
        if autowrap != self.term.caps.autowrap
            && matches!(self.term.cursor, Cursor::PendingWrap { .. })
        {
            // Without autowrap the cursor stops on the last column; with it,
            // it waits to wrap. Which one it is now is not known.
            self.term.cursor = Cursor::Unknown;
        }
        self.term.caps.autowrap = autowrap;
    }

    /// Change the size. The next render repaints everything.
    pub fn resize(&mut self, width: u16, height: u16) {
        if (width, height) == (self.width, self.height) {
            return;
        }
        self.take_lent_rows();
        let mut resized = Self::new(width, height);
        resized.policy = self.policy;
        resized.scalars = std::mem::take(&mut self.scalars);
        resized.term.caps = self.term.caps;
        resized.set_owns_screen(self.term.owns);
        resized.painted_ever = self.painted_ever;
        // The tables keep their entries, so pens and glyphs stay valid.
        resized.pens = std::mem::take(&mut self.pens);
        resized.clusters = std::mem::take(&mut self.clusters);
        let (copy_w, copy_h) = (width.min(self.width), height.min(self.height));
        for y in 0..copy_h {
            let from = usize::from(y) * usize::from(self.width);
            let to = usize::from(y) * usize::from(width);
            let n = usize::from(copy_w);
            resized.next.glyphs[to..to + n].copy_from_slice(&self.next.glyphs[from..from + n]);
            resized.next.pens[to..to + n].copy_from_slice(&self.next.pens[from..from + n]);
            // A wide glyph cut by the new edge is blanked whole.
            if n > 0 && n < usize::from(self.width) && self.next.glyphs[from + n].is_continuation()
            {
                let mut owner = to + n - 1;
                while owner > to && resized.next.glyphs[owner].is_continuation() {
                    owner -= 1;
                }
                resized.blank(owner, to + n);
            }
        }
        resized.damage.fill(Span { lo: 0, hi: width });
        resized.painted = true;
        // The terminal keeps its pen, and a link the canvas left open,
        // whatever its size.
        resized.term.pen = self.term.pen;
        resized.term.linked = self.term.linked;
        *self = resized;
    }

    /// Forget what the terminal shows, as after it was written to by someone
    /// else. The next render repaints everything, erasing the screen first
    /// when the canvas owns it.
    pub fn invalidate(&mut self) {
        self.erase = self.term.owns;
        self.forget_cursor();
        self.forget_pen();
        self.forget_shown();
    }

    /// Forget both frames: what was painted and what the terminal shows, as
    /// after the terminal moved content under the canvas.
    ///
    /// A canvas that owns the screen starts over from a blank frame and
    /// erases the screen on the next render. One that does not draws nothing
    /// until painted again, and leaves what the terminal shows alone.
    pub fn reset(&mut self) {
        let glyph = if self.term.owns {
            Glyph::SPACE
        } else {
            Glyph::UNKNOWN
        };
        self.next.glyphs.fill(glyph);
        self.next.pens.fill(Pen::DEFAULT);
        self.painted_ever = false;
        self.invalidate();
    }

    /// Treat every column as unknown, so the next render draws all of them.
    fn forget_shown(&mut self) {
        self.scratch.hashed.clear();
        self.term.forget_shown();
        self.damage.fill(Span {
            lo: 0,
            hi: self.width,
        });
        self.painted = true;
    }

    /// Note that something other than this canvas moved the cursor, so the
    /// next move is absolute.
    pub fn forget_cursor(&mut self) {
        self.term.cursor = Cursor::Unknown;
    }

    /// Note that something other than this canvas changed the terminal's
    /// pen, so the next render sets it from a reset.
    pub fn forget_pen(&mut self) {
        self.term.pen = None;
    }

    /// Note that the terminal's screen was erased with the default pen, as
    /// by `CSI 2 J`, so everything shown is blank. Painted columns that are
    /// not blank are drawn again by the next render.
    ///
    /// Whoever erased the screen may also have moved the cursor and changed
    /// the pen, so the canvas forgets both.
    pub fn assume_blank(&mut self) {
        self.scratch.hashed.clear();
        // Columns never painted are blank on the screen now.
        for glyph in &mut self.next.glyphs {
            if *glyph == Glyph::UNKNOWN {
                *glyph = Glyph::SPACE;
            }
        }
        self.erase = false;
        self.forget_cursor();
        self.forget_pen();
        self.term.shown.glyphs.fill(Glyph::SPACE);
        self.term.shown.pens.fill(Pen::DEFAULT);
        self.damage.fill(Span {
            lo: 0,
            hi: self.width,
        });
        self.painted = true;
    }

    /// Write the bytes that reset the terminal's pen, and close a link the
    /// canvas left open, so what is written next is unstyled.
    ///
    /// A render leaves the terminal drawing with the pen of the last cell it
    /// changed, and the next render goes on from there. Call this before
    /// writing anything else to the terminal, and before handing it back.
    pub fn reset_pen(&mut self, out: &mut Vec<u8>) {
        let mut o = Out {
            bytes: out,
            pens: &self.pens,
            clusters: &self.clusters,
        };
        self.term.reset_pen(&mut o);
    }

    /// How many styled pens and clusters the canvas's tables hold, which
    /// [`compact`](Self::compact) brings back down to what the frames use.
    pub fn interned(&self) -> usize {
        self.pens.len() + self.clusters.len()
    }

    /// The pen that draws `style`.
    ///
    /// Styles with an underline color are kept in the canvas's pen table;
    /// the rest fit in the pen itself, as [`Pen::inline`] makes them.
    #[inline]
    pub fn pen(&mut self, style: &Style) -> Pen {
        match Pen::inline(style) {
            Some(pen) => pen,
            None => self.pens.pen(style, None),
        }
    }

    /// The pen that draws `style` and links to `link`.
    ///
    /// A link with an empty URL, or with a control character in its URL or
    /// parameters, is left out: the control would end the OSC 8 sequence
    /// and reach the terminal as one of its own.
    pub fn linked_pen(&mut self, style: &Style, link: &Arc<Link>) -> Pen {
        self.pens.pen(style, Some(link))
    }

    /// The style and link a pen of this canvas draws.
    pub fn pen_style(&self, pen: Pen) -> (Style, Option<&Arc<Link>>) {
        self.pens.resolve(pen)
    }

    /// The glyph for one grapheme cluster, measured with the width policy.
    ///
    /// Returns `None` for a cluster that takes no columns, such as a lone
    /// combining mark, and for one that holds a control character.
    pub fn glyph(&mut self, cluster: &str) -> Option<Glyph> {
        let mut chars = cluster.chars();
        if let (Some(c), None) = (chars.next(), chars.next())
            && !c.is_ascii()
        {
            return self.scalar_glyph(c);
        }
        let width = self
            .policy
            .mode
            .grapheme_width(cluster, self.policy.eaw_wide);
        self.glyph_of_width(cluster, width)
    }

    /// The glyph for a scalar beyond ASCII that is a cluster of its own,
    /// measured with the width policy, from the memo when it is there.
    #[inline]
    fn scalar_glyph(&mut self, c: char) -> Option<Glyph> {
        if let Some(glyph) = self.scalars.get(c) {
            return Some(glyph);
        }
        let mut utf8 = [0; 4];
        let text = c.encode_utf8(&mut utf8);
        let width = self.policy.mode.grapheme_width(text, self.policy.eaw_wide);
        let glyph = self.glyph_of_width(text, width)?;
        self.scalars.put(c, glyph);
        Some(glyph)
    }

    /// The glyph for one grapheme cluster that takes `width` columns, as
    /// measured elsewhere, such as by a layout engine that placed it. A width
    /// above [`Glyph::MAX_WIDTH`] is held as that width.
    ///
    /// Returns `None` for a width of zero, an empty cluster, and a cluster
    /// that holds a control character, which a terminal would act on rather
    /// than draw.
    pub fn glyph_of_width(&mut self, cluster: &str, width: u8) -> Option<Glyph> {
        if width == 0 || cluster.chars().any(char::is_control) {
            return None;
        }
        let mut chars = cluster.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if width <= 2 => Glyph::scalar(c, width),
            (Some(_), _) => self.clusters.glyph(cluster, width),
            (None, _) => None,
        }
    }

    /// The text a glyph draws: empty for a continuation.
    pub fn text(&self, glyph: Glyph) -> GlyphText<'_> {
        match glyph.cluster_index().filter(|_| glyph != Glyph::UNKNOWN) {
            Some(index) => GlyphText::Cluster(self.clusters.get(index)),
            None => {
                let (word, len) = glyph.utf8();
                GlyphText::Scalar {
                    bytes: word.to_le_bytes(),
                    len: len as u8,
                }
            }
        }
    }

    /// The glyph and pen at a column of the frame being painted, the pen as
    /// the color profile draws it: `None` outside the canvas, and for a
    /// column never painted on a canvas that does not own the screen.
    pub fn get(&self, x: u16, y: u16) -> Option<(Glyph, Pen)> {
        let i = self.index(x, y)?;
        (self.next.glyphs[i] != Glyph::UNKNOWN).then(|| (self.next.glyphs[i], self.next.pens[i]))
    }

    #[inline(always)]
    fn index(&self, x: u16, y: u16) -> Option<usize> {
        (x < self.width && y < self.height)
            .then(|| usize::from(y) * usize::from(self.width) + usize::from(x))
    }

    /// Paint every column blank with the default pen.
    pub fn clear(&mut self) {
        self.next.glyphs.fill(Glyph::SPACE);
        self.next.pens.fill(Pen::DEFAULT);
        self.damage.fill(Span {
            lo: 0,
            hi: self.width,
        });
        self.painted = true;
        self.painted_ever = true;
    }

    /// Paint columns `x..x + len` of row `y` with `glyph` and `pen`,
    /// clipped to the row. A wide glyph repeats as long as it fits whole.
    pub fn fill(&mut self, x: u16, y: u16, len: u16, glyph: Glyph, pen: Pen) {
        if y >= self.height || x >= self.width || len == 0 || glyph.is_continuation() {
            return;
        }
        let row = usize::from(y) * usize::from(self.width);
        let start = row + usize::from(x);
        let end = row + usize::from(self.width).min(usize::from(x) + usize::from(len));
        let w = usize::from(glyph.width());
        self.unhook_left(row, start);
        let pen = self.look(pen);
        let blank = pen.on_blank();
        let pen = if glyph == Glyph::SPACE { blank } else { pen };
        let mut i = start;
        while i + w <= end {
            self.next.glyphs[i] = glyph;
            self.next.glyphs[i + 1..i + w].fill(Glyph::CONTINUATION);
            self.next.pens[i..i + w].fill(pen);
            i += w;
        }
        self.next.glyphs[i..end].fill(Glyph::SPACE);
        self.next.pens[i..end].fill(blank);
        self.unhook_right(row, end);
        self.touch(y, start - row, end - row);
    }

    /// Paint one glyph at column `x` of row `y`.
    ///
    /// A wide glyph that would cross the right edge paints blanks instead.
    /// Painting over part of a wide glyph blanks the rest of it. A blank
    /// keeps only what its pen shows on a blank, as [`Pen::on_blank`] says.
    pub fn put(&mut self, x: u16, y: u16, glyph: Glyph, pen: Pen) {
        if glyph.is_continuation() {
            return;
        }
        // One column over one column: nothing wide to unhook.
        if let Some(i) = self.index(x, y)
            && glyph.width() == 1
            && self.next.glyphs[i].width() == 1
        {
            let pen = self.look(pen);
            self.next.glyphs[i] = glyph;
            self.next.pens[i] = if glyph == Glyph::SPACE {
                pen.on_blank()
            } else {
                pen
            };
            self.touch(y, usize::from(x), usize::from(x) + 1);
            return;
        }
        let w = glyph.width();
        self.fill(
            x,
            y,
            u16::from(w).min(self.width.saturating_sub(x)),
            glyph,
            pen,
        );
    }

    /// Paint `text` from column `x` of row `y` and return the column after
    /// it, clipped to the row.
    ///
    /// Text is split into grapheme clusters and measured with the width
    /// policy. Runs of printable ASCII skip both, a byte per column.
    /// Controls and other clusters that take no columns are dropped. A
    /// cluster that does not fit before the right edge paints blanks to the
    /// edge. Spaces keep only what the pen shows on a blank.
    #[inline]
    pub fn put_str(&mut self, x: u16, y: u16, text: &str, pen: Pen) -> u16 {
        if y >= self.height || x >= self.width {
            return x;
        }
        let bytes = text.as_bytes();
        if printable_ascii_prefix(bytes) < bytes.len() {
            return self.put_clusters(x, y, text, pen);
        }
        // Printable ASCII to the end: a byte per column, nothing to measure.
        let row = usize::from(y) * usize::from(self.width);
        let start = row + usize::from(x);
        let n = bytes.len().min(usize::from(self.width - x));
        // Painting over the tail of a wide glyph blanks its head, but only
        // once something is painted.
        let owner = self.next.glyphs[start].is_continuation();
        let pen = self.look(pen);
        paint_ascii(
            &bytes[..n],
            &mut self.next.glyphs[start..start + n],
            &mut self.next.pens[start..start + n],
            pen,
            pen.on_blank(),
        );
        self.painted_over(y, owner, start, start + n);
        x + n as u16
    }

    /// [`put_str`](Self::put_str) of text that is not all printable ASCII,
    /// a cluster at a time, at a column inside the canvas.
    #[inline(never)]
    fn put_clusters(&mut self, x: u16, y: u16, text: &str, pen: Pen) -> u16 {
        let row = usize::from(y) * usize::from(self.width);
        let end = row + usize::from(self.width);
        let start = row + usize::from(x);
        let owner = self.next.glyphs[start].is_continuation();
        let pen = self.look(pen);
        let blank = pen.on_blank();

        let bytes = text.as_bytes();
        let (mut i, mut col) = (0, start);
        while i < bytes.len() && col < end {
            // A printable ASCII byte is a cluster of its own unless the next
            // byte extends it (a combining mark, a joiner, a selector), so a
            // run ends one byte early when non-ASCII follows it.
            let mut run = printable_ascii_prefix(&bytes[i..]).min(end - col);
            if run < bytes.len() - i && run > 0 && bytes[i + run] >= 0x80 {
                run -= 1;
            }
            if run > 0 {
                paint_ascii(
                    &bytes[i..i + run],
                    &mut self.next.glyphs[col..col + run],
                    &mut self.next.pens[col..col + run],
                    pen,
                    blank,
                );
                i += run;
                col += run;
                continue;
            }
            let rest = &text[i..];
            let glyph = match single_scalar(rest) {
                Some(c) => {
                    i += c.len_utf8();
                    self.scalar_glyph(c)
                }
                None => {
                    let cluster = crate::unicode::graphemes(rest).next().unwrap_or(rest);
                    i += cluster.len();
                    let width = self
                        .policy
                        .mode
                        .grapheme_width(cluster, self.policy.eaw_wide);
                    self.glyph_of_width(cluster, width)
                }
            };
            let Some(glyph) = glyph else {
                continue;
            };
            let w = usize::from(glyph.width());
            if col + w > end {
                self.next.glyphs[col..end].fill(Glyph::SPACE);
                self.next.pens[col..end].fill(blank);
                col = end;
                break;
            }
            self.next.glyphs[col] = glyph;
            self.next.glyphs[col + 1..col + w].fill(Glyph::CONTINUATION);
            self.next.pens[col..col + w].fill(pen);
            col += w;
        }
        self.painted_over(y, owner, start, col);
        (col - row) as u16
    }

    /// After painting cells `start..col` of row `y`, blank what is left of
    /// wide glyphs they cut, `owner` when `start` continued one, and note
    /// the cells changed.
    #[inline(always)]
    fn painted_over(&mut self, y: u16, owner: bool, start: usize, col: usize) {
        if col > start {
            let row = usize::from(y) * usize::from(self.width);
            if owner {
                self.blank_owner(row, start);
            }
            self.unhook_right(row, col);
            self.touch(y, start - row, col - row);
        }
    }

    /// Borrow row `y`'s planes to paint them directly, and mark the row
    /// changed.
    ///
    /// The caller keeps the planes well formed: each glyph of width `w`
    /// is followed by `w - 1` continuations with any pen, and no other
    /// continuation appears. A malformed row renders without panicking but
    /// may not match what the terminal shows. A blank painted with a pen
    /// other than its [look](Pen::on_blank) renders correctly, but may be
    /// written again when it did not change. The row's pens are reduced to
    /// the color profile when the canvas next renders.
    pub fn row_mut(&mut self, y: u16) -> Option<(&mut [Glyph], &mut [Pen])> {
        if y >= self.height {
            return None;
        }
        let row = usize::from(y) * usize::from(self.width);
        let end = row + usize::from(self.width);
        self.touch(y, 0, usize::from(self.width));
        // The next render takes the row's pens as looks.
        self.lent[usize::from(y)] = true;
        Some((
            &mut self.next.glyphs[row..end],
            &mut self.next.pens[row..end],
        ))
    }

    /// Reduce the pens of rows lent out by `row_mut` to their looks.
    pub(crate) fn take_lent_rows(&mut self) {
        let (w, profile) = (usize::from(self.width), self.term.caps.profile);
        for (y, lent) in self.lent.iter_mut().enumerate() {
            if std::mem::take(lent) && profile != Profile::TrueColor {
                for pen in &mut self.next.pens[y * w..(y + 1) * w] {
                    *pen = pen.reduced(profile);
                }
            }
        }
    }

    #[inline(always)]
    fn touch(&mut self, y: u16, lo: usize, hi: usize) {
        if lo < hi {
            self.damage[usize::from(y)].add(lo as u16, hi as u16);
            self.painted = true;
            self.painted_ever = true;
        }
    }

    /// Before painting from cell `at`, blank a wide glyph left of it whose
    /// continuation `at` is.
    fn unhook_left(&mut self, row: usize, at: usize) {
        if at < self.next.glyphs.len() && self.next.glyphs[at].is_continuation() {
            self.blank_owner(row, at);
        }
    }

    /// Blank the wide glyph whose continuation cell `at` held, up to `at`.
    fn blank_owner(&mut self, row: usize, at: usize) {
        let mut owner = at;
        while owner > row && self.next.glyphs[owner - 1].is_continuation() {
            owner -= 1;
        }
        let owner = owner.saturating_sub(1).max(row);
        self.blank(owner, at);
        self.touch_cells(row, owner, at);
    }

    /// After painting up to cell `at`, blank the continuations at `at` whose
    /// owner was painted over.
    #[inline(always)]
    fn unhook_right(&mut self, row: usize, at: usize) {
        let end = row + usize::from(self.width);
        if at < end && self.next.glyphs[at].is_continuation() {
            self.blank_continuations(row, at, end);
        }
    }

    #[cold]
    fn blank_continuations(&mut self, row: usize, at: usize, end: usize) {
        let mut i = at;
        while i < end && self.next.glyphs[i].is_continuation() {
            i += 1;
        }
        self.blank(at, i);
        self.touch_cells(row, at, i);
    }

    /// Blank cells `from..to`, each keeping the look its pen gives a blank.
    fn blank(&mut self, from: usize, to: usize) {
        self.next.glyphs[from..to].fill(Glyph::SPACE);
        for pen in &mut self.next.pens[from..to] {
            *pen = pen.on_blank();
        }
    }

    fn touch_cells(&mut self, row: usize, from: usize, to: usize) {
        if from < to && self.width > 0 {
            let y = (row / usize::from(self.width)) as u16;
            self.touch(y, from - row, to - row);
        }
    }
}

/// The length of the longest prefix of printable ASCII bytes.
///
/// Sixteen bytes at a time fold into one flag without branching, so the
/// common case of a whole run of text compiles to vector compares.
#[inline(always)]
fn printable_ascii_prefix(bytes: &[u8]) -> usize {
    let mut n = 0;
    for chunk in bytes.as_chunks::<16>().0 {
        let printable = chunk
            .iter()
            .fold(true, |all, &b| all & (b.wrapping_sub(0x20) < 0x5F));
        if !printable {
            break;
        }
        n += 16;
    }
    n + bytes[n..]
        .iter()
        .take_while(|&&b| b.wrapping_sub(0x20) < 0x5F)
        .count()
}

/// The first scalar of `text` when it is a cluster on its
/// own, which skips grapheme segmentation for most text.
///
/// A scalar stands alone when neither it nor the next one can join a
/// cluster: both lie in blocks whose every character breaks clusters on
/// both sides (Latin, Greek, Cyrillic, punctuation, symbols, box drawing,
/// braille, kana, CJK, and Hangul syllables), or the next one is ASCII,
/// which never extends what precedes it. Anything else is segmented.
#[inline]
fn single_scalar(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let first = chars.next()?;
    let alone = breaks_both_sides(first)
        && chars
            .next()
            .is_none_or(|c| c.is_ascii() || breaks_both_sides(c));
    alone.then_some(first)
}

/// Whether `c` is in a block where every character has the grapheme
/// cluster break property Other, so no rule joins it to a neighbor except
/// through a following extender, joiner, or selector.
#[inline]
fn breaks_both_sides(c: char) -> bool {
    matches!(c as u32,
        0x00A0..=0x00AC | 0x00AE..=0x02FF // Latin-1 (less the soft hyphen) to spacing modifiers
        | 0x0370..=0x0482 | 0x048A..=0x052F // Greek and Cyrillic, less combining marks
        | 0x2010..=0x2027 | 0x2030..=0x205E | 0x2070..=0x20CF // punctuation, super- and subscripts, currency
        | 0x2100..=0x2BFF // letterlike to miscellaneous symbols, with box drawing and braille
        | 0x3000..=0x3029 | 0x3030..=0x3098 | 0x309B..=0x31FF // CJK punctuation, kana, bopomofo
        | 0x3400..=0x4DBF | 0x4E00..=0x9FFF // CJK ideographs
        | 0xAC00..=0xD7A3 // Hangul syllables
        | 0xFF01..=0xFF9D // fullwidth and halfwidth forms, less the sound marks
    )
}

/// Store printable ASCII bytes as glyphs, one zero-extended byte each, and
/// their pens: `blank` for a space and `pen` for the rest.
///
/// The glyphs are a widening copy and, when a blank looks like the pen, the
/// pens a fill, both vector code. Otherwise every 64 bytes are a fill with
/// the spaces then patched from a mask, as text is mostly not spaces, and
/// the bytes after the last 64 a select each.
#[inline]
fn paint_ascii(bytes: &[u8], glyphs: &mut [Glyph], pens: &mut [Pen], pen: Pen, blank: Pen) {
    for (glyph, &b) in glyphs.iter_mut().zip(bytes) {
        *glyph = Glyph(u32::from(b));
    }
    let pens = &mut pens[..bytes.len()];
    if blank == pen {
        pens.fill(pen);
        return;
    }
    let (chunks, rest) = bytes.as_chunks::<64>();
    let (head, tail) = pens.split_at_mut(64 * chunks.len());
    for (chunk, pens) in chunks.iter().zip(head.as_chunks_mut::<64>().0) {
        pens.fill(pen);
        let mut spaces = 0u64;
        for (j, &b) in chunk.iter().enumerate() {
            spaces |= u64::from(b == b' ') << j;
        }
        while spaces != 0 {
            pens[spaces.trailing_zeros() as usize] = blank;
            spaces &= spaces - 1;
        }
    }
    for (p, &b) in tail.iter_mut().zip(rest) {
        *p = if b == b' ' { blank } else { pen };
    }
}
