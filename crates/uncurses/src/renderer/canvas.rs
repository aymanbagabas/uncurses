//! What the application wants shown: a glyph and a pen per cell, the rows
//! painted since the last render, and the atlas that gives handles meaning.

use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use super::atlas::Atlas;
use super::lanes::{printable_ascii_prefix, spaces};
use super::{Glyph, GlyphText, Pen};
use crate::layout::Size;
use crate::style::{Link, Style};
use crate::text::{WidthMode, WidthPolicy};

/// One plane per cell property, row-major.
#[derive(Debug, Clone, Default)]
pub(crate) struct Planes<G = Vec<Glyph>, P = Vec<Pen>> {
    pub glyphs: G,
    pub pens: P,
}

impl Planes {
    pub fn filled(cells: usize, glyph: Glyph, pen: Pen) -> Self {
        Self {
            glyphs: vec![glyph; cells],
            pens: vec![pen; cells],
        }
    }
}

pub(crate) type View<'a> = Planes<&'a [Glyph], &'a [Pen]>;

impl<G: Deref<Target = [Glyph]>, P: Deref<Target = [Pen]>> Planes<G, P> {
    pub fn view(&self) -> View<'_> {
        Planes {
            glyphs: &self.glyphs,
            pens: &self.pens,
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
    pub fn same(&self, other: &Planes, range: std::ops::Range<usize>) -> bool {
        self.glyph_words(range.clone()) == other.glyph_words(range.clone())
            && self.pen_words(range.clone()) == other.pen_words(range)
    }
}

/// Columns of a row written since the last render, as a half-open range.
/// An empty range is a clean row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowDamage {
    pub(crate) lo: u16,
    pub(crate) hi: u16,
}

pub(crate) type Span = RowDamage;

impl RowDamage {
    /// Initial value for an array of row records.
    pub const CLEAN: Self = Self {
        lo: u16::MAX,
        hi: 0,
    };

    /// Every column of a row `width` wide.
    pub(crate) const fn whole(width: u16) -> Self {
        Self { lo: 0, hi: width }
    }

    /// Whether any columns in the row have been touched.
    pub fn changed(self) -> bool {
        self.lo < self.hi
    }

    #[inline(always)]
    fn add(&mut self, lo: u16, hi: u16) {
        self.lo = self.lo.min(lo);
        self.hi = self.hi.max(hi);
    }
}

/// Contiguous mutable storage for a canvas plane or its row records.
/// Implemented automatically for vectors, boxed slices and mutable slices.
pub trait Plane<T>: DerefMut<Target = [T]> {}
impl<T, S: DerefMut<Target = [T]>> Plane<T> for S {}

/// What the application wants shown: a [`Glyph`] and a [`Pen`] per cell and
/// a damage record per row, in storage the application may own.
///
/// A canvas knows nothing about any terminal. A
/// [`Renderer`](crate::renderer::Renderer) borrows it for one render,
/// draws what changed, and hands it back to be painted again.
///
/// ```rust
/// use uncurses::color::Color;
/// use uncurses::renderer::{Canvas, Renderer};
/// use uncurses::style::Style;
///
/// let mut canvas = Canvas::new(20, 2);
/// let mut renderer = Renderer::new();
/// let green = canvas.pen(&Style::new().fg(Color::Green));
/// canvas.put_str(0, 0, "hello", green);
///
/// let mut out = Vec::new();
/// renderer.render(&mut canvas, &mut out);
/// assert!(out.ends_with(b"\x1b[32mhello"));
///
/// // Painting the same text again renders nothing.
/// out.clear();
/// canvas.put_str(0, 0, "hello", green);
/// renderer.render(&mut canvas, &mut out);
/// assert!(out.is_empty());
///
/// // The terminal keeps the green pen until the renderer hands it back.
/// renderer.reset_pen(&mut out);
/// assert_eq!(out, b"\x1b[m");
/// ```
pub struct Canvas<G = Vec<Glyph>, P = Vec<Pen>, D = Vec<RowDamage>> {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) planes: Planes<G, P>,
    pub(crate) damage: D,
    pub(crate) atlas: Atlas,
    /// What a cell holds until painted: a blank, or nothing at all on a
    /// canvas that only draws what it paints.
    vacant: Glyph,
}

impl Canvas {
    /// A blank canvas of `width` columns and `height` rows.
    pub fn new(width: u16, height: u16) -> Self {
        let cells = usize::from(width) * usize::from(height);
        Self {
            width,
            height,
            planes: Planes::filled(cells, Glyph::SPACE, Pen::DEFAULT),
            damage: vec![RowDamage::CLEAN; usize::from(height)],
            atlas: Atlas::default(),
            vacant: Glyph::SPACE,
        }
    }

    /// Change the size, keeping what fits. Rows that remain keep their
    /// damage when the width stays; otherwise every row is damaged.
    ///
    /// A wide glyph cut by a narrower right edge stays, clipped, and shows
    /// as blanks until the row is wide enough for it again.
    pub fn resize(&mut self, width: u16, height: u16) {
        if (width, height) == (self.width, self.height) {
            return;
        }
        let (old, w) = (usize::from(self.width), usize::from(width));
        if width == self.width {
            let cells = w * usize::from(height);
            self.planes.glyphs.resize(cells, self.vacant);
            self.planes.pens.resize(cells, Pen::DEFAULT);
            self.damage
                .resize(usize::from(height), RowDamage::whole(width));
            self.height = height;
            return;
        }
        let mut planes = Planes::filled(w * usize::from(height), self.vacant, Pen::DEFAULT);
        let n = old.min(w);
        for y in 0..usize::from(height.min(self.height)) {
            let (from, to) = (y * old, y * w);
            planes.glyphs[to..to + n].copy_from_slice(&self.planes.glyphs[from..from + n]);
            planes.pens[to..to + n].copy_from_slice(&self.planes.pens[from..from + n]);
            // A glyph the new edge cuts keeps continuations up to it.
            if n > 0 {
                let mut owner = to + n - 1;
                while owner > to && planes.glyphs[owner].is_continuation() {
                    owner -= 1;
                }
                let end = (owner + usize::from(planes.glyphs[owner].width())).min(to + w);
                if end > to + n {
                    let pen = planes.pens[owner];
                    planes.glyphs[to + n..end].fill(Glyph::CONTINUATION);
                    planes.pens[to + n..end].fill(pen);
                }
            }
        }
        self.planes = planes;
        self.damage = vec![RowDamage::whole(width); usize::from(height)];
        (self.width, self.height) = (width, height);
    }

    /// Drop the top `count` rows, moving the rest up.
    pub(crate) fn drop_rows(&mut self, count: u16) {
        let count = count.min(self.height);
        let cells = usize::from(count) * usize::from(self.width);
        self.planes.glyphs.drain(..cells);
        self.planes.pens.drain(..cells);
        self.damage.drain(..usize::from(count));
        self.height -= count;
    }
}

impl<G: Plane<Glyph>, P: Plane<Pen>> Canvas<G, P> {
    /// A canvas over two row-major arrays of exactly `width * height`
    /// entries, painted as they are. Pass mutable slices to keep allocation
    /// and lifetime under the caller's control. As with
    /// [`row_mut`](Self::row_mut), clusters must be well formed.
    ///
    /// Borrowed planes cannot be resized.
    /// ```compile_fail
    /// use uncurses::renderer::{Canvas, Glyph, Pen};
    /// let mut g = [Glyph::SPACE; 4];
    /// let mut p = [Pen::DEFAULT; 4];
    /// let mut canvas = Canvas::from_planes(2, 2, &mut g[..], &mut p[..]).unwrap();
    /// canvas.resize(8, 8);
    /// ```
    pub fn from_planes(width: u16, height: u16, glyphs: G, pens: P) -> Option<Self> {
        Canvas::try_from_storage(
            width,
            height,
            glyphs,
            pens,
            vec![RowDamage::CLEAN; usize::from(height)],
        )
        .ok()
    }
}

impl<G: Plane<Glyph>, P: Plane<Pen>, D: Plane<RowDamage>> Canvas<G, P, D> {
    /// A canvas over two planes and one damage record per row, allocating
    /// nothing. On a size mismatch all three come back unchanged. Every
    /// cell counts as painted, whatever the records say.
    ///
    /// For ASCII text with inline pens, [`History::Damage`](crate::renderer::History::Damage)
    /// and enough output capacity, rendering allocates nothing either.
    ///
    /// ```
    /// use uncurses::renderer::{Canvas, Glyph, History, Pen, Renderer, RowDamage};
    /// let mut g = [Glyph::SPACE; 80];
    /// let mut p = [Pen::DEFAULT; 80];
    /// let mut d = [RowDamage::CLEAN; 2];
    /// let mut out = Vec::with_capacity(128);
    /// let mut canvas = Canvas::try_from_storage(40, 2, &mut g[..], &mut p[..], &mut d[..]).unwrap();
    /// let mut renderer = Renderer::new();
    /// renderer.set_history(History::Damage);
    /// canvas.put_str(0, 0, "ready", Pen::DEFAULT);
    /// renderer.render(&mut canvas, &mut out);
    /// assert!(out.ends_with(b"ready"));
    /// ```
    pub fn try_from_storage(
        width: u16,
        height: u16,
        glyphs: G,
        pens: P,
        damage: D,
    ) -> Result<Self, (G, P, D)> {
        let cells = usize::from(width) * usize::from(height);
        if glyphs.len() != cells || pens.len() != cells || damage.len() != usize::from(height) {
            return Err((glyphs, pens, damage));
        }
        let mut canvas = Self {
            width,
            height,
            planes: Planes { glyphs, pens },
            damage,
            atlas: Atlas::default(),
            vacant: Glyph::SPACE,
        };
        canvas.damage_all();
        Ok(canvas)
    }

    /// Recover all three storage owners, including the damage records.
    pub fn into_storage(self) -> (G, P, D) {
        (self.planes.glyphs, self.planes.pens, self.damage)
    }

    /// Release the planes without copying them.
    pub fn into_planes(self) -> (G, P) {
        (self.planes.glyphs, self.planes.pens)
    }

    /// Exchange the planes for two others of the same size, all of whose
    /// cells count as painted. On a size mismatch nothing changes.
    ///
    /// A producer can paint the returned planes while these are rendered.
    /// Use inline glyphs and pens, or handles from this canvas; after a
    /// [compaction](Self::compact) handles in planes away from it are stale.
    ///
    /// ```
    /// use uncurses::renderer::{Canvas, Glyph, Pen, Renderer};
    /// let mut canvas = Canvas::new(4, 1);
    /// let mut next = (vec![Glyph::ascii(b'x').unwrap(); 4], vec![Pen::DEFAULT; 4]);
    /// assert!(canvas.swap_planes(&mut next.0, &mut next.1));
    /// assert_eq!(next.0, [Glyph::SPACE; 4]);
    /// Renderer::new().render(&mut canvas, &mut Vec::new());
    /// ```
    #[must_use]
    pub fn swap_planes(&mut self, glyphs: &mut G, pens: &mut P) -> bool {
        if glyphs.len() != self.planes.glyphs.len() || pens.len() != self.planes.pens.len() {
            return false;
        }
        std::mem::swap(&mut self.planes.glyphs, glyphs);
        std::mem::swap(&mut self.planes.pens, pens);
        self.damage_all();
        true
    }

    /// Mark `len` cells from `(x, y)` painted, so the next render draws
    /// them whether or not they changed.
    pub fn touch_columns(&mut self, x: u16, y: u16, len: u16) {
        if x < self.width && y < self.height {
            let end = x.saturating_add(len).min(self.width);
            self.touch(y, usize::from(x), usize::from(end));
        }
    }

    /// Mark every cell painted.
    pub fn damage_all(&mut self) {
        self.damage.fill(RowDamage::whole(self.width));
    }

    /// Whether any cell was painted since the last render, read without a
    /// branch per row, which vectorizes: an idle frame reads every row.
    pub(crate) fn damaged(&self) -> bool {
        self.damage
            .iter()
            .fold(false, |any, row| any | row.changed())
    }

    /// The width in columns.
    pub fn width(&self) -> u16 {
        self.width
    }

    /// The height in rows.
    pub fn height(&self) -> u16 {
        self.height
    }

    /// The width and height.
    pub fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }

    /// How text is measured.
    pub fn width_policy(&self) -> WidthPolicy {
        self.atlas.policy()
    }

    /// Measure text with `policy`, the one the terminal measures with.
    ///
    /// Cells keep the width they were measured with, so repaint text whose
    /// measurement changes. A renderer clears and repaints after a change.
    pub fn set_width_policy(&mut self, policy: WidthPolicy) {
        self.atlas.set_policy(policy);
    }

    /// Measure text per extended grapheme cluster rather than per code
    /// point, as a terminal in Unicode core mode (DECSET 2027) does.
    /// [`Program::enable_grapheme_clusters`](crate::program::Program::enable_grapheme_clusters)
    /// sets the mode and this together; the two must agree.
    pub fn set_grapheme_clusters(&mut self, enabled: bool) {
        let mode = if enabled {
            WidthMode::Grapheme
        } else {
            WidthMode::Wc
        };
        self.set_width_policy(WidthPolicy::new(mode, self.width_policy().eaw_wide));
    }

    /// Whether text is measured per extended grapheme cluster.
    pub fn grapheme_clusters(&self) -> bool {
        self.width_policy().mode == WidthMode::Grapheme
    }

    /// Measure East Asian Ambiguous characters as two columns.
    pub fn set_ambiguous_wide(&mut self, wide: bool) {
        self.set_width_policy(WidthPolicy::new(self.width_policy().mode, wide));
    }

    /// How many styled pens and clusters are interned, which
    /// [`compact`](Self::compact) brings back down to what the canvas uses.
    pub fn interned(&self) -> usize {
        self.atlas.interned()
    }

    /// Drop the interned pens and clusters the canvas no longer uses.
    ///
    /// Interning keeps everything it hands out, so in a long session that
    /// draws many links, underline colors, or clusters, call this now and
    /// then. Handles made before it that the canvas does not hold are stale
    /// afterward: a stale pen draws the default look, and a stale cluster a
    /// replacement character. A renderer compares every cell after a
    /// compaction it was not part of; [`Renderer::compact`](crate::renderer::Renderer::compact)
    /// keeps what it knows.
    pub fn compact(&mut self) {
        self.atlas
            .compact(&mut [(&mut self.planes.glyphs, &mut self.planes.pens)]);
    }

    /// The pen that draws `style`. Styles with an underline color are
    /// interned; the rest fit in the pen, as [`Pen::inline`] makes them.
    #[inline]
    pub fn pen(&mut self, style: &Style) -> Pen {
        self.atlas.pen(style)
    }

    /// The pen that draws `style` and links to `link`.
    ///
    /// A link with an empty URL, or with a control character in its URL or
    /// parameters, is left out: the control would end the OSC 8 sequence
    /// and reach the terminal as one of its own.
    pub fn linked_pen(&mut self, style: &Style, link: &Arc<Link>) -> Pen {
        self.atlas.linked_pen(style, link)
    }

    /// The style and link a pen draws.
    pub fn pen_style(&self, pen: Pen) -> (Style, Option<&Arc<Link>>) {
        self.atlas.resolve(pen)
    }

    /// The glyph for one grapheme cluster, measured with the width policy,
    /// or `None` for one that takes no columns or holds a control.
    pub fn glyph(&mut self, cluster: &str) -> Option<Glyph> {
        self.atlas.glyph(cluster)
    }

    /// The glyph for one grapheme cluster that takes `width` columns, as
    /// measured elsewhere, such as by a layout engine that placed it. A width
    /// above [`Glyph::MAX_WIDTH`] is held as that width.
    ///
    /// Returns `None` for a width of zero, an empty cluster, and a cluster
    /// that holds a control character, which a terminal would act on rather
    /// than draw.
    pub fn glyph_of_width(&mut self, cluster: &str, width: u8) -> Option<Glyph> {
        self.atlas.glyph_of_width(cluster, width)
    }

    /// Paint `text` over `width` columns from `(x, y)` with `pen`, though it
    /// draws fewer, such as a letter a layout gave two columns: the text at
    /// the width it draws, then blanks to the width it claims, so what
    /// follows lands where the layout put it. Returns whether it was
    /// painted; text with a control, or none that draws, is not.
    pub fn put_forced(&mut self, x: u16, y: u16, text: &str, width: u8, pen: Pen) -> bool {
        if let Some(glyph) = self.atlas.glyph_of_width(text, width) {
            self.put(x, y, glyph, pen);
            return true;
        }
        let policy = self.atlas.policy();
        let drawn = policy.mode.grapheme_width(text, policy.eaw_wide);
        let Some(glyph) = (0 < drawn && drawn < width)
            .then(|| self.atlas.glyph_of_width(text, drawn))
            .flatten()
        else {
            return false;
        };
        self.put(x, y, glyph, pen);
        self.fill(
            x.saturating_add(u16::from(drawn)),
            y,
            u16::from(width - drawn),
            Glyph::SPACE,
            pen,
        );
        true
    }

    /// The text a glyph draws: empty for a continuation.
    pub fn text(&self, glyph: Glyph) -> GlyphText<'_> {
        self.atlas.text(glyph)
    }

    /// The glyph and pen at a cell, as painted. Returns `None` outside the
    /// canvas and for a cell left [unpainted](Self::unpaint).
    pub fn get(&self, x: u16, y: u16) -> Option<(Glyph, Pen)> {
        let i = self.index(x, y)?;
        (self.planes.glyphs[i] != Glyph::UNKNOWN)
            .then(|| (self.planes.glyphs[i], self.planes.pens[i]))
    }

    #[inline(always)]
    pub(crate) fn index(&self, x: u16, y: u16) -> Option<usize> {
        (x < self.width && y < self.height)
            .then(|| usize::from(y) * usize::from(self.width) + usize::from(x))
    }

    /// Leave every cell unpainted, now and when the canvas grows: a renderer
    /// draws nothing there and leaves whatever the terminal shows, as on a
    /// screen shared with other writers.
    pub fn unpaint(&mut self) {
        self.vacant = Glyph::UNKNOWN;
        self.planes.glyphs.fill(Glyph::UNKNOWN);
        self.planes.pens.fill(Pen::DEFAULT);
    }

    /// Paint unpainted cells blank, now and when the canvas grows, as after
    /// the screen they show was erased with the default pen.
    pub fn claim_unpainted(&mut self) {
        self.vacant = Glyph::SPACE;
        for y in 0..self.height {
            let row = usize::from(y) * usize::from(self.width);
            let cells = &mut self.planes.glyphs[row..row + usize::from(self.width)];
            if cells.contains(&Glyph::UNKNOWN) {
                cells
                    .iter_mut()
                    .filter(|g| **g == Glyph::UNKNOWN)
                    .for_each(|g| *g = Glyph::SPACE);
                self.damage[usize::from(y)] = RowDamage::whole(self.width);
            }
        }
    }

    /// Paint every column blank with the default pen.
    pub fn clear(&mut self) {
        self.planes.glyphs.fill(Glyph::SPACE);
        self.planes.pens.fill(Pen::DEFAULT);
        self.damage_all();
    }

    /// Paint columns `x..x + len` of row `y` with `glyph` and `pen`,
    /// clipped to the row. A wide glyph repeats as long as it fits whole.
    /// Returns the number of trailing columns cleared beyond the write.
    pub fn fill(&mut self, x: u16, y: u16, len: u16, glyph: Glyph, pen: Pen) -> u16 {
        if y >= self.height || x >= self.width || len == 0 || glyph.is_continuation() {
            return 0;
        }
        let row = usize::from(y) * usize::from(self.width);
        let start = row + usize::from(x);
        let end = row + usize::from(self.width).min(usize::from(x) + usize::from(len));
        let w = usize::from(glyph.width());
        self.unhook_left(row, start);
        let blank = pen.on_blank();
        let pen = if glyph == Glyph::SPACE { blank } else { pen };
        let mut i = start;
        while i + w <= end {
            self.planes.glyphs[i] = glyph;
            self.planes.glyphs[i + 1..i + w].fill(Glyph::CONTINUATION);
            self.planes.pens[i..i + w].fill(pen);
            i += w;
        }
        self.planes.glyphs[i..end].fill(Glyph::SPACE);
        self.planes.pens[i..end].fill(blank);
        self.touch(y, start - row, end - row);
        self.unhook_right(row, end)
    }

    /// Paint one glyph at column `x` of row `y`.
    ///
    /// A wide glyph that would cross the right edge paints blanks instead.
    /// Painting over part of a wide glyph blanks the rest of it. A blank
    /// keeps only what its pen shows on a blank, as [`Pen::on_blank`] says.
    /// Returns the number of orphaned columns cleared on the right.
    /// A caller whose layout assigns them a different background can
    /// use that count without rescanning the old row.
    #[inline]
    pub fn put(&mut self, x: u16, y: u16, glyph: Glyph, pen: Pen) -> u16 {
        match self.index(x, y) {
            Some(i) => self.put_at(i, x, y, glyph, pen),
            None => self.put_outside(x, y, glyph, pen),
        }
    }

    /// [`put`](Self::put) at cell `i`, which is column `x` of row `y`.
    #[inline]
    pub(crate) fn put_at(&mut self, i: usize, x: u16, y: u16, glyph: Glyph, pen: Pen) -> u16 {
        if glyph.is_continuation() {
            return 0;
        }
        // A glyph over one as wide that starts in the same column: nothing
        // to unhook, and its continuations are in place.
        let w = usize::from(glyph.width());
        let held = self.planes.glyphs[i];
        if held != Glyph::UNKNOWN
            && usize::from(held.width()) == w
            && usize::from(x) + w <= usize::from(self.width)
        {
            let pen = if glyph == Glyph::SPACE {
                pen.on_blank()
            } else {
                pen
            };
            let pens = &mut self.planes.pens[i..i + w];
            if held == glyph && pens.iter().all(|&p| p == pen) {
                return 0;
            }
            self.planes.glyphs[i] = glyph;
            pens.fill(pen);
            self.touch(y, usize::from(x), usize::from(x) + w);
            return 0;
        }
        self.put_outside(x, y, glyph, pen)
    }

    /// [`put`](Self::put) where the fast path does not apply.
    #[inline(never)]
    fn put_outside(&mut self, x: u16, y: u16, glyph: Glyph, pen: Pen) -> u16 {
        if glyph.is_continuation() {
            return 0;
        }
        let w = glyph.width();
        self.fill(
            x,
            y,
            u16::from(w).min(self.width.saturating_sub(x)),
            glyph,
            pen,
        )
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
        // A style boundary often leaves a run of one cell. Route a
        // single scalar through the glyph painter, including its clipping
        // and overwrite rules, without setting up either text scan.
        let bytes = text.as_bytes();
        if bytes.len() <= 4
            && let Some(c) = text.chars().next()
            && c.len_utf8() == bytes.len()
        {
            let glyph = if c.is_ascii() {
                Glyph::ascii(c as u8)
            } else {
                self.atlas.scalar(c)
            };
            let Some(glyph) = glyph else {
                return x;
            };
            self.put(x, y, glyph, pen);
            return x.saturating_add(u16::from(glyph.width())).min(self.width);
        }
        if printable_ascii_prefix(bytes) < bytes.len() {
            return self.put_clusters(x, y, text, pen);
        }
        self.put_ascii(x, y, bytes, pen)
    }

    /// The caller has already validated printable ASCII and the origin.
    #[inline]
    pub(super) fn put_ascii(&mut self, x: u16, y: u16, bytes: &[u8], pen: Pen) -> u16 {
        if bytes.is_empty() {
            return x;
        }
        // Printable ASCII to the end: a byte per column, nothing to measure.
        let row = usize::from(y) * usize::from(self.width);
        let start = row + usize::from(x);
        let n = bytes.len().min(usize::from(self.width - x));
        let blank = pen.on_blank();
        // The last chance to see which cells keep their value is before the
        // store, and a renderer keeping no image of its own has no other.
        // Never narrow damage left by earlier writes.
        let touched = self.damage[usize::from(y)];
        let covered = touched.lo <= x && usize::from(touched.hi) >= usize::from(x) + n;
        let (lo, hi) = if !covered {
            let same_block = |i: usize| {
                let range = start + i..start + i + 16;
                super::lanes::ascii_equal(
                    &bytes[i..i + 16],
                    self.planes.glyph_words(range.clone()),
                    self.planes.pen_words(range),
                    pen.0,
                )
            };
            let (mut lo, mut hi) = (0, n);
            if blank == pen {
                while lo + 16 <= hi && same_block(lo) {
                    lo += 16;
                }
                while lo + 16 <= hi && same_block(hi - 16) {
                    hi -= 16;
                }
            }
            let differs = |&i: &usize| {
                let b = bytes[i];
                self.planes.glyphs[start + i].0 != u32::from(b)
                    || self.planes.pens[start + i] != if b == b' ' { blank } else { pen }
            };
            let Some(first) = (lo..hi).find(differs) else {
                return x + n as u16;
            };
            let last = (first + 1..hi).rfind(differs).unwrap_or(first);
            (first, last + 1)
        } else {
            (0, n)
        };
        let owner = self.planes.glyphs[start + lo].is_continuation();
        paint_ascii(
            &bytes[lo..hi],
            &mut self.planes.glyphs[start + lo..start + hi],
            &mut self.planes.pens[start + lo..start + hi],
            pen,
            blank,
        );
        self.painted_over(y, owner, start + lo, start + hi);
        x + n as u16
    }

    /// [`put_str`](Self::put_str) of text that is not all printable ASCII,
    /// a cluster at a time, at a column inside the canvas.
    #[inline(never)]
    fn put_clusters(&mut self, x: u16, y: u16, text: &str, pen: Pen) -> u16 {
        let row = usize::from(y) * usize::from(self.width);
        let end = row + usize::from(self.width);
        let start = row + usize::from(x);
        let owner = self.planes.glyphs[start].is_continuation();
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
                    &mut self.planes.glyphs[col..col + run],
                    &mut self.planes.pens[col..col + run],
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
                    self.atlas.scalar(c)
                }
                None => {
                    let cluster = crate::unicode::graphemes(rest).next().unwrap_or(rest);
                    i += cluster.len();
                    self.atlas.glyph(cluster)
                }
            };
            let Some(glyph) = glyph else {
                continue;
            };
            let w = usize::from(glyph.width());
            if col + w > end {
                self.planes.glyphs[col..end].fill(Glyph::SPACE);
                self.planes.pens[col..end].fill(blank);
                col = end;
                break;
            }
            self.planes.glyphs[col] = glyph;
            self.planes.glyphs[col + 1..col + w].fill(Glyph::CONTINUATION);
            self.planes.pens[col..col + w].fill(pen);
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
    /// written again when it did not change. Palette conversion leaves the
    /// original pens intact.
    pub fn row_mut(&mut self, y: u16) -> Option<(&mut [Glyph], &mut [Pen])> {
        if y >= self.height {
            return None;
        }
        self.rows_mut().nth(usize::from(y))
    }

    /// Lend disjoint rows, including their damage records. Only yielded
    /// rows are marked. Split at a row boundary to paint on scoped worker
    /// threads. Prepare interned glyphs and pens before borrowing.
    ///
    /// Encoding requires all row borrows to have ended.
    /// ```compile_fail
    /// use uncurses::renderer::{Canvas, Glyph, Renderer};
    /// let mut canvas = Canvas::new(10, 1);
    /// let (glyphs, _) = canvas.rows_mut().next().unwrap();
    /// Renderer::new().render(&mut canvas, &mut Vec::new());
    /// glyphs.fill(Glyph::SPACE);
    /// ```
    pub fn rows_mut(&mut self) -> RowsMut<'_> {
        RowsMut {
            width: self.width,
            glyphs: &mut self.planes.glyphs,
            pens: &mut self.planes.pens,
            damage: &mut self.damage,
        }
    }

    #[inline(always)]
    pub(crate) fn touch(&mut self, y: u16, lo: usize, hi: usize) {
        if lo < hi {
            self.damage[usize::from(y)].add(lo as u16, hi as u16);
        }
    }

    /// Before painting from cell `at`, blank a wide glyph left of it whose
    /// continuation `at` is.
    fn unhook_left(&mut self, row: usize, at: usize) {
        if at < self.planes.glyphs.len() && self.planes.glyphs[at].is_continuation() {
            self.blank_owner(row, at);
        }
    }

    /// Blank the wide glyph whose continuation cell `at` held, up to `at`.
    fn blank_owner(&mut self, row: usize, at: usize) {
        let mut owner = at;
        while owner > row && self.planes.glyphs[owner - 1].is_continuation() {
            owner -= 1;
        }
        let owner = owner.saturating_sub(1).max(row);
        self.blank(owner, at);
        self.touch_cells(row, owner, at);
    }

    /// After painting up to cell `at`, blank the continuations at `at` whose
    /// owner was painted over.
    #[inline(always)]
    fn unhook_right(&mut self, row: usize, at: usize) -> u16 {
        let end = row + usize::from(self.width);
        if at < end && self.planes.glyphs[at].is_continuation() {
            self.blank_continuations(row, at, end)
        } else {
            0
        }
    }

    #[cold]
    fn blank_continuations(&mut self, row: usize, at: usize, end: usize) -> u16 {
        let mut i = at;
        while i < end && self.planes.glyphs[i].is_continuation() {
            i += 1;
        }
        self.blank(at, i);
        self.touch_cells(row, at, i);
        (i - at) as u16
    }

    /// Blank cells `from..to`, each keeping the look its pen gives a blank.
    fn blank(&mut self, from: usize, to: usize) {
        self.planes.glyphs[from..to].fill(Glyph::SPACE);
        for pen in &mut self.planes.pens[from..to] {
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
/// pens a fill, both vector code. Otherwise every 16 bytes are a fill with
/// the spaces then patched from a mask, as text is mostly not spaces, and
/// the bytes after the last 16 a select each.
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
    let (chunks, rest) = bytes.as_chunks::<16>();
    let (head, tail) = pens.split_at_mut(16 * chunks.len());
    for (chunk, pens) in chunks.iter().zip(head.as_chunks_mut::<16>().0) {
        pens.fill(pen);
        for i in spaces(chunk) {
            pens[i] = blank;
        }
    }
    for (p, &b) in tail.iter_mut().zip(rest) {
        *p = if b == b' ' { blank } else { pen };
    }
}

/// An exclusive range of whole rows. Each split partitions all three
/// slices at the same boundary, so workers never share a damage word.
pub struct RowsMut<'a> {
    width: u16,
    glyphs: &'a mut [Glyph],
    pens: &'a mut [Pen],
    damage: &'a mut [Span],
}

impl RowsMut<'_> {
    /// Divide the remaining rows before `at`. Panics if `at > self.len()`.
    pub fn split_at(self, at: usize) -> (Self, Self) {
        let (left, right) = self.damage.split_at_mut(at);
        let cut = at * usize::from(self.width);
        let (lg, rg) = self.glyphs.split_at_mut(cut);
        let (lp, rp) = self.pens.split_at_mut(cut);
        let width = self.width;
        (
            Self {
                width,
                glyphs: lg,
                pens: lp,
                damage: left,
            },
            Self {
                width,
                glyphs: rg,
                pens: rp,
                damage: right,
            },
        )
    }
}

impl<'a> Iterator for RowsMut<'a> {
    type Item = (&'a mut [Glyph], &'a mut [Pen]);

    fn next(&mut self) -> Option<Self::Item> {
        self.nth(0)
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        let width = self.width;
        let rows = std::mem::replace(
            self,
            Self {
                width,
                glyphs: &mut [],
                pens: &mut [],
                damage: &mut [],
            },
        );
        if n >= rows.len() {
            return None;
        }
        let (_, rest) = rows.split_at(n);
        let (row, rest) = rest.split_at(1);
        *self = rest;
        row.damage[0] = Span { lo: 0, hi: width };
        Some((row.glyphs, row.pens))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.damage.len(), Some(self.damage.len()))
    }
}

impl ExactSizeIterator for RowsMut<'_> {}
impl std::iter::FusedIterator for RowsMut<'_> {}
