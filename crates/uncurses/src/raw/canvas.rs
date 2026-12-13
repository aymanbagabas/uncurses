//! The double-buffered planar grid and its painting operations.

use std::sync::Arc;

use super::clusters::Clusters;
use super::pen::PenTable;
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
    fn filled(cells: usize, glyph: Glyph, pen: Pen) -> Self {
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
    /// The bytes repainting each row would take, once computed this frame.
    pub repaint: Vec<u32>,
    /// A blank row's glyph and pen words, for comparing whole rows.
    pub blank: (Vec<u32>, Vec<u64>),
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

/// What the renderer knows about the terminal's cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cursor {
    /// The position is unknown; only an absolute move is safe.
    Unknown,
    /// At a cell.
    At { x: u16, y: u16 },
    /// Past the last column of row `y`: the terminal holds the cursor on the
    /// last column and wraps before the next glyph.
    PendingWrap { y: u16 },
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
/// assert!(out.ends_with(b"\x1b[32mhello\x1b[m"));
///
/// // Painting the same text again renders nothing.
/// out.clear();
/// canvas.put_str(0, 0, "hello", green);
/// canvas.render(&mut out);
/// assert!(out.is_empty());
/// ```
#[derive(Debug, Clone)]
pub struct Canvas {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) next: Planes,
    pub(crate) shown: Planes,
    pub(crate) damage: Vec<Span>,
    pub(crate) pens: PenTable,
    pub(crate) clusters: Clusters,
    pub(crate) policy: WidthPolicy,
    pub(crate) profile: Profile,
    pub(crate) optimizations: Optimizations,
    pub(crate) autowrap: bool,
    pub(crate) cursor: Cursor,
    /// The pen the terminal draws with.
    pub(crate) wire: Pen,
    /// Someone else wrote to the terminal, so its pen may not be `wire`.
    pub(crate) wire_unknown: bool,
    /// The next render starts by erasing the screen.
    pub(crate) erase: bool,
    /// The canvas owns the whole screen and may erase and scroll any of it.
    pub(crate) owns_screen: bool,
    /// Some row was painted since the last render.
    pub(crate) painted: bool,
    /// Some column was painted since the canvas was made or reset.
    pub(crate) painted_ever: bool,
    /// The terminal's pen carries over from one render to the next.
    pub(crate) keep_pen: bool,
    /// Inline pens as the color profile reduces them, by hash.
    pub(crate) reduced: Vec<(Pen, Pen)>,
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
        Self {
            width,
            height,
            next: Planes::filled(cells, Glyph::SPACE, Pen::DEFAULT),
            shown: Planes::filled(cells, Glyph::UNKNOWN, Pen::DEFAULT),
            damage: vec![Span::CLEAN; usize::from(height)],
            pens: PenTable::default(),
            clusters: Clusters::default(),
            policy: WidthPolicy::default(),
            profile: Profile::TrueColor,
            optimizations: Optimizations::default() | Optimizations::ONLCR,
            autowrap: true,
            cursor: Cursor::Unknown,
            wire: Pen::DEFAULT,
            wire_unknown: false,
            erase: true,
            owns_screen: true,
            painted: false,
            painted_ever: false,
            keep_pen: false,
            reduced: Vec::new(),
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
        self.policy = policy;
    }

    /// Set the color profile colors are reduced to on output. A change
    /// repaints what the old profile drew.
    pub fn set_color_profile(&mut self, profile: Profile) {
        if profile != self.profile {
            self.profile = profile;
            self.reduced.clear();
            self.forget_shown();
        }
    }

    /// Set whether the terminal's pen carries over from one render to the
    /// next. Off by default: a render ends by resetting the pen, so output
    /// written afterward is unstyled.
    ///
    /// Turn it on when only the canvas writes to the terminal: the pen of
    /// the last cell drawn carries over, which saves the reset and the pen
    /// change after it on every frame.
    pub fn set_keep_pen(&mut self, keep: bool) {
        self.keep_pen = keep;
    }

    /// Set whether the canvas owns the whole screen. On by default.
    ///
    /// A canvas that owns the screen erases it before its first frame and
    /// after [`invalidate`](Self::invalidate), and may erase and scroll any
    /// row. One that does not starts from a screen it does not know, draws
    /// only what is painted, and erases or scrolls only rows it has drawn in
    /// full, so content around it, such as a shell's history, survives.
    pub fn set_owns_screen(&mut self, owns: bool) {
        self.owns_screen = owns;
        self.erase &= owns;
        if !owns && !self.painted_ever {
            // Nothing is painted yet, so nothing is the canvas's to draw.
            self.next.glyphs.fill(Glyph::UNKNOWN);
        }
    }

    /// Set the sequences the terminal supports beyond cursor addressing.
    ///
    /// The canvas uses [`BCE`](Optimizations::BCE) to erase a colored tail
    /// of a row, [`ECH`](Optimizations::ECH) to erase blanks inside one,
    /// [`CHA`](Optimizations::CHA) to move within one,
    /// [`CSR`](Optimizations::CSR) and [`SU_SD`](Optimizations::SU_SD) to
    /// scroll, and [`BS`](Optimizations::BS) to step back. The default is
    /// [`Optimizations::default`] with [`ONLCR`](Optimizations::ONLCR), which
    /// keeps line feeds for moves to the first column; in raw mode, where a
    /// line feed keeps the column, leave `ONLCR` out so short moves down use
    /// it.
    pub fn set_optimizations(&mut self, optimizations: Optimizations) {
        self.optimizations = optimizations;
    }

    /// Set whether the terminal wraps at the right margin (DECAWM), which
    /// is on unless the application turned it off.
    ///
    /// With autowrap, a glyph written after the last column of a row lands
    /// at the start of the next with no cursor move in between.
    pub fn set_autowrap(&mut self, autowrap: bool) {
        self.autowrap = autowrap;
    }

    /// Change the size. The next render repaints everything.
    pub fn resize(&mut self, width: u16, height: u16) {
        if (width, height) == (self.width, self.height) {
            return;
        }
        let mut resized = Self::new(width, height);
        resized.policy = self.policy;
        resized.profile = self.profile;
        resized.optimizations = self.optimizations;
        resized.autowrap = self.autowrap;
        resized.keep_pen = self.keep_pen;
        resized.set_owns_screen(self.owns_screen);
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
                resized.next.glyphs[owner..to + n].fill(Glyph::SPACE);
            }
        }
        resized.damage.fill(Span { lo: 0, hi: width });
        *self = resized;
    }

    /// Forget what the terminal shows, as after it was written to by someone
    /// else. The next render repaints everything, erasing the screen first
    /// when the canvas owns it.
    pub fn invalidate(&mut self) {
        self.erase = self.owns_screen;
        self.cursor = Cursor::Unknown;
        self.wire_unknown = true;
        self.forget_shown();
    }

    /// Forget both frames: what was painted and what the terminal shows, as
    /// after the terminal moved content under the canvas.
    ///
    /// A canvas that owns the screen starts over from a blank frame and
    /// erases the screen on the next render. One that does not draws nothing
    /// until painted again, and leaves what the terminal shows alone.
    pub fn reset(&mut self) {
        let glyph = if self.owns_screen {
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
        self.shown.glyphs.fill(Glyph::UNKNOWN);
        self.damage.fill(Span {
            lo: 0,
            hi: self.width,
        });
        self.painted = true;
    }

    /// Note that the terminal's screen was erased with the default pen, as
    /// by `CSI 2 J`, so everything shown is blank. Painted columns that are
    /// not blank are drawn again by the next render.
    pub fn assume_blank(&mut self) {
        // Columns never painted are blank on the screen now.
        for glyph in &mut self.next.glyphs {
            if *glyph == Glyph::UNKNOWN {
                *glyph = Glyph::SPACE;
            }
        }
        self.erase = false;
        self.cursor = Cursor::Unknown;
        self.wire_unknown = true;
        self.shown.glyphs.fill(Glyph::SPACE);
        self.shown.pens.fill(Pen::DEFAULT);
        self.damage.fill(Span {
            lo: 0,
            hi: self.width,
        });
        self.painted = true;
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
    pub fn pen(&mut self, style: &Style) -> Pen {
        self.pens.pen(style, None)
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
        let width = self
            .policy
            .mode
            .grapheme_width(cluster, self.policy.eaw_wide);
        self.glyph_of_width(cluster, width)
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

    /// The glyph and pen at a column of the frame being painted: `None`
    /// outside the canvas, and for a column never painted on a canvas that
    /// does not own the screen.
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
        let mut i = start;
        while i + w <= end {
            self.next.glyphs[i] = glyph;
            self.next.glyphs[i + 1..i + w].fill(Glyph::CONTINUATION);
            self.next.pens[i..i + w].fill(pen);
            i += w;
        }
        self.next.glyphs[i..end].fill(Glyph::SPACE);
        self.next.pens[i..end].fill(pen);
        self.unhook_right(row, end);
        self.touch(y, start - row, end - row);
    }

    /// Paint one glyph at column `x` of row `y`.
    ///
    /// A wide glyph that would cross the right edge paints blanks instead.
    /// Painting over part of a wide glyph blanks the rest of it.
    pub fn put(&mut self, x: u16, y: u16, glyph: Glyph, pen: Pen) {
        if glyph.is_continuation() {
            return;
        }
        // One column over one column: nothing wide to unhook.
        if let Some(i) = self.index(x, y)
            && glyph.width() == 1
            && self.next.glyphs[i].width() == 1
        {
            self.next.glyphs[i] = glyph;
            self.next.pens[i] = pen;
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
    /// edge.
    pub fn put_str(&mut self, x: u16, y: u16, text: &str, pen: Pen) -> u16 {
        if y >= self.height || x >= self.width {
            return x;
        }
        let row = usize::from(y) * usize::from(self.width);
        let end = row + usize::from(self.width);
        let start = row + usize::from(x);
        // Painting over the tail of a wide glyph blanks its head, but only
        // once something is painted.
        let owner = self.next.glyphs[start].is_continuation();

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
                widen_into(&bytes[i..i + run], &mut self.next.glyphs[col..col + run]);
                self.next.pens[col..col + run].fill(pen);
                i += run;
                col += run;
                continue;
            }
            let rest = &text[i..];
            let cluster = match single_scalar(rest) {
                Some(len) => &rest[..len],
                None => crate::unicode::graphemes(rest).next().unwrap_or(rest),
            };
            i += cluster.len();
            let width = self
                .policy
                .mode
                .grapheme_width(cluster, self.policy.eaw_wide);
            let Some(glyph) = self.glyph_of_width(cluster, width) else {
                continue;
            };
            let w = usize::from(glyph.width());
            if col + w > end {
                self.next.glyphs[col..end].fill(Glyph::SPACE);
                self.next.pens[col..end].fill(pen);
                col = end;
                break;
            }
            self.next.glyphs[col] = glyph;
            self.next.glyphs[col + 1..col + w].fill(Glyph::CONTINUATION);
            self.next.pens[col..col + w].fill(pen);
            col += w;
        }
        if col > start {
            if owner {
                self.blank_owner(row, start);
            }
            self.unhook_right(row, col);
            self.touch(y, start - row, col - row);
        }
        (col - row) as u16
    }

    /// Borrow row `y`'s planes to paint them directly, and mark the row
    /// changed.
    ///
    /// The caller keeps the planes well formed: each glyph of width `w`
    /// is followed by `w - 1` continuations with any pen, and no other
    /// continuation appears. A malformed row renders without panicking but
    /// may not match what the terminal shows.
    pub fn row_mut(&mut self, y: u16) -> Option<(&mut [Glyph], &mut [Pen])> {
        if y >= self.height {
            return None;
        }
        let row = usize::from(y) * usize::from(self.width);
        let end = row + usize::from(self.width);
        self.touch(y, 0, usize::from(self.width));
        Some((
            &mut self.next.glyphs[row..end],
            &mut self.next.pens[row..end],
        ))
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
        self.next.glyphs[owner..at].fill(Glyph::SPACE);
        self.touch_cells(row, owner, at);
    }

    /// After painting up to cell `at`, blank the continuations at `at` whose
    /// owner was painted over.
    fn unhook_right(&mut self, row: usize, at: usize) {
        let end = row + usize::from(self.width);
        let mut i = at;
        while i < end && self.next.glyphs[i].is_continuation() {
            self.next.glyphs[i] = Glyph::SPACE;
            i += 1;
        }
        self.touch_cells(row, at, i);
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
#[inline]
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

/// The length of the first scalar of `text` when it is a cluster on its
/// own, which skips grapheme segmentation for most text.
///
/// A scalar stands alone when neither it nor the next one can join a
/// cluster: both lie in blocks whose every character breaks clusters on
/// both sides (Latin, Greek, Cyrillic, punctuation, symbols, box drawing,
/// braille, kana, CJK, and Hangul syllables), or the next one is ASCII,
/// which never extends what precedes it. Anything else is segmented.
#[inline]
fn single_scalar(text: &str) -> Option<usize> {
    let mut chars = text.chars();
    let first = chars.next()?;
    let alone = breaks_both_sides(first)
        && chars
            .next()
            .is_none_or(|c| c.is_ascii() || breaks_both_sides(c));
    alone.then(|| first.len_utf8())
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

/// Store printable ASCII bytes as glyphs, one zero-extended byte each.
#[inline]
fn widen_into(bytes: &[u8], glyphs: &mut [Glyph]) {
    for (glyph, &b) in glyphs.iter_mut().zip(bytes) {
        *glyph = Glyph(u32::from(b));
    }
}
