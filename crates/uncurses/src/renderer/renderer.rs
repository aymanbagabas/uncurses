//! What the renderer knows about the terminal, how far it trusts that, and
//! how it brings the terminal to a canvas.

use super::atlas::{Atlas, AtlasId};
use super::canvas::{Canvas, Plane};
use super::plan::Scrolls;
use super::term::{Addressing, Caps, Cursor, LinkState, Out, Tabs, Term};
use super::{Glyph, Optimizations, Pen, RowDamage};
use crate::ansi::mode::Mode;
use crate::color::Profile;
use crate::layout::{Position, Size};
use crate::text::WidthPolicy;

/// How much of the last presentation to keep between renders.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum History {
    /// Keep an image of what the terminal shows, and compare changed cells
    /// with it to plan edits and scrolls.
    #[default]
    Retained,
    /// Keep no image: repaint what was painted since the last render.
    Damage,
}

/// What follows a cluster the terminal may draw wider or narrower than its
/// width says, as a terminal that measures a code point at a time may.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Drift {
    /// The rest of the row follows it as the terminal lays it out, the way
    /// a shell's output would.
    #[default]
    Flow,
    /// Every cell keeps its column: drawing after the cluster starts with a
    /// move to it, for layouts whose columns must line up.
    Realign,
}

/// Where frames go on the terminal.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Placement {
    /// The whole screen, as on the alternate screen: addressed absolutely,
    /// cleared before the first frame.
    #[default]
    Fullscreen,
    /// The whole screen, shared with other writers: addressed absolutely,
    /// never cleared; only painted cells are drawn, and only cells the
    /// renderer drew are erased or moved.
    Shared,
    /// A band of rows from the cursor down, in the normal buffer: addressed
    /// relative to the cursor, so the scrollback above and the prompt after
    /// survive.
    Inline,
}

/// How far the renderer trusts its picture of the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Known {
    /// It shows the last frame; only what was painted since is due.
    Exact,
    /// Some cells may show something else: every row is compared, or
    /// repainted without an image.
    Doubtful,
    /// Nothing: the next frame clears first.
    Nothing,
}

/// What a frame was drawn against, which a later canvas may not match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Drawn {
    size: Size,
    atlas: AtlasId,
    policy: WidthPolicy,
}

impl Drawn {
    fn of(width: u16, height: u16, atlas: &Atlas) -> Self {
        Self {
            size: Size::new(width, height),
            atlas: atlas.id(),
            policy: atlas.policy(),
        }
    }
}

/// How a frame reaches the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presentation {
    /// As its bytes arrive.
    Immediate,
    /// At once, inside the synchronized-output markers the frame writes.
    Synchronized,
    /// At once, inside an update the caller brackets, which the frame
    /// leaves alone.
    External,
}

/// Settings that change how frames are written, none of which emit
/// anything by themselves.
#[derive(Clone, Copy, Debug)]
struct Options {
    history: History,
    drift: Drift,
    sync: bool,
    external_sync: bool,
    scroll: bool,
    reset: bool,
    cursor_visible: bool,
}

/// Buffers a render reuses, so a steady stream of frames allocates nothing.
#[derive(Debug, Clone, Default)]
pub(crate) struct Scratch {
    /// Reusable space for scheduling independent writes.
    pub(super) batch: super::plan::routes::Batch,
    /// Shown rows by hash, sorted.
    pub shown_rows: Vec<(u64, u16)>,
    /// Votes per scroll distance.
    pub votes: Vec<u32>,
    /// Shown and painted hashes, populated for changed rows only.
    pub hashes: Vec<(u64, u64)>,
    /// Whether this frame hashed its changed rows, listed in `shown_rows`.
    pub hashed: bool,
    /// The bytes repainting each row would take, once computed this frame.
    pub repaint: Vec<u32>,
    /// Which columns changed on some row, for finding panes.
    pub columns: Vec<bool>,
    /// Shown and painted hashes of one pane's cells on each changed row.
    pub pane_hashes: Vec<(u64, u64)>,
    /// The rows whose cells in a pane changed.
    pub pane_rows: Vec<usize>,
    /// Shown and painted hashes of each row, for finding rows to copy.
    pub copy_hashes: Vec<(u64, u64)>,
    /// What each row holds for restyling.
    pub restyled: Vec<super::plan::restyle::Looks>,
    /// The sideways slides that line up each changed row.
    pub slides: Vec<super::plan::slide::RowSlides>,
    /// What the slide being weighed saves on each row, if it may move.
    pub slide_gains: Vec<Option<isize>>,
    /// Each stretch of a frame's changes: its first column, end and row.
    pub starts: Vec<(u16, u16, u16)>,
    /// The columns the last frame weighed stops on, the stops it kept, and
    /// how often its changes started on those columns.
    pub weighed: Option<(
        super::term::moves::Stops,
        Option<super::term::moves::Stops>,
        u32,
    )>,
    /// Room for writing a frame's line drawing in DEC Special Graphics.
    pub shifts: super::graphics::Shifts,
    /// This frame moved rows that it then repairs, which only a frame
    /// presented at once hides.
    pub repaired: bool,
}

/// The canvas's pens as the color profile draws them, laid out as the
/// canvas is, kept only once some pen needs converting: most negotiated
/// palettes never do.
#[derive(Debug, Clone, Default)]
pub(crate) struct Projection {
    /// Every cell's pen reduced, or none.
    pub pens: Vec<Pen>,
    /// The canvas changed size since, so every pen is reduced again before
    /// any is read.
    stale: bool,
}

impl Projection {
    /// Note that the canvas changed size.
    fn reshape(&mut self) {
        self.stale = !self.pens.is_empty();
        self.pens.clear();
    }

    /// Drop the top `count` rows of `width` cells, as a band releases them.
    fn release_rows(&mut self, count: u16, width: u16) {
        let cells = usize::from(count) * usize::from(width);
        self.pens.drain(..cells.min(self.pens.len()));
    }

    /// The pens of `next` as `profile` draws them, given that only the
    /// cells `damage` names changed since the last call: `next` itself
    /// while every pen draws as it is.
    pub(crate) fn of<'a>(
        &'a mut self,
        next: &'a [Pen],
        damage: impl Iterator<Item = std::ops::Range<usize>>,
        profile: Profile,
    ) -> &'a [Pen] {
        if profile == Profile::TrueColor {
            return next;
        }
        let mut cached = (Pen::DEFAULT, Pen::DEFAULT);
        let mut reduce = |pen: Pen| {
            if cached.0 != pen {
                cached = (pen, pen.reduced(profile));
            }
            cached.1
        };
        if std::mem::take(&mut self.stale) {
            self.pens.extend(next.iter().map(|&pen| reduce(pen)));
        } else {
            for cells in damage {
                for i in cells {
                    let pen = reduce(next[i]);
                    if pen != next[i] && self.pens.is_empty() {
                        // The first pen that converts: every cell holds
                        // its pen as drawn from here on.
                        self.pens.extend(next.iter().map(|&pen| reduce(pen)));
                    }
                    if let Some(p) = self.pens.get_mut(i) {
                        *p = pen;
                    }
                }
            }
        }
        if self.pens.is_empty() {
            next
        } else {
            &self.pens
        }
    }
}

/// Brings a terminal to what a [`Canvas`] shows, writing the fewest bytes
/// its model of the terminal allows.
///
/// The renderer keeps what it knows about the terminal: what each cell
/// shows (with [`History::Retained`]), where the cursor is, which pen it
/// draws with, and what it supports. A canvas is lent to it for one
/// [`render`](Self::render), and may be painted again as soon as that
/// returns.
///
/// Settings never write anything themselves; they take effect on the next
/// render.
pub struct Renderer {
    pub(crate) term: Term,
    known: Known,
    drawn: Option<Drawn>,
    last: Option<Size>,
    options: Options,
    /// Where each frame leaves the cursor, if anywhere.
    resting: Option<Position>,
    /// Where a walk past an uncertain cluster left the cursor, whose column
    /// only the terminal can name.
    walked: Option<Position>,
    /// A band's cursor, reach and last size, kept while the frame is
    /// fullscreen, until the width changes.
    parked: Option<(Cursor, u16, Option<Size>)>,
    /// Pens as the color profile draws them.
    pub(crate) projection: Projection,
    pub(crate) scratch: Scratch,
    level: fearless_simd::Level,
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

impl Renderer {
    /// A fullscreen renderer for a truecolor terminal with the
    /// [default optimizations](Optimizations::default), knowing nothing yet.
    pub fn new() -> Self {
        Self {
            term: Term::new(Caps::new(
                Optimizations::default() | Optimizations::ONLCR,
                Profile::TrueColor,
                true,
            )),
            known: Known::Nothing,
            drawn: None,
            last: None,
            options: Options {
                history: History::Retained,
                drift: Drift::Flow,
                sync: false,
                external_sync: false,
                scroll: true,
                reset: false,
                cursor_visible: false,
            },
            resting: None,
            walked: None,
            parked: None,
            projection: Projection::default(),
            scratch: Scratch::default(),
            level: fearless_simd::Level::new(),
        }
    }

    // --- Rendering -------------------------------------------------------

    /// Append the bytes that bring the terminal to `canvas`, and take in its
    /// damage. On return the renderer describes the terminal as it will be
    /// once those bytes are written, in order.
    pub fn render<G, P, D>(&mut self, canvas: &mut Canvas<G, P, D>, out: &mut Vec<u8>)
    where
        G: Plane<Glyph>,
        P: Plane<Pen>,
        D: Plane<RowDamage>,
    {
        let was = self.adopt(canvas);
        // Since the last frame went out: a cursor move may have taken the
        // new size first.
        let resized = was.is_some_and(|was| was.size != canvas.size())
            || self.last.is_some_and(|last| last != canvas.size());
        let resting = self.resting.map(|pos| clamp(pos, canvas.size()));
        let moving = resting.is_some_and(|pos| self.cursor_due(pos));
        if self.known == Known::Exact && !canvas.damaged() && !moving && !resized {
            return;
        }
        let returns = !resized && resting.is_some_and(|pos| self.can_return_to(pos));
        let dcs = self.term.caps.has(Optimizations::SYNC_DCS);
        // Inside an update the caller brackets, a frame brackets nothing:
        // its own end would end the caller's.
        let presentation = self.presentation();
        let sync = presentation == Presentation::Synchronized;
        let hide = self.options.cursor_visible && presentation == Presentation::Immediate;
        let frame = Bracket::open(out, sync, dcs, hide);
        self.scratch.repaired = false;
        let body = out.len();
        let mut o = Out {
            bytes: out,
            pens: &canvas.atlas.pens,
            clusters: &canvas.atlas.clusters,
        };
        // A band that gave up rows blanks them and whatever lies below.
        if self.term.band()
            && self.known != Known::Nothing
            && was.is_some_and(|was| was.size.height > canvas.height())
        {
            self.term.erase_below(&mut o, canvas.height(), Pen::DEFAULT);
        }
        let cleared = self.settle(&mut o, canvas.width(), canvas.height());
        if self.known != Known::Exact {
            canvas.damage_all();
        }
        // A frame with no cells settles nothing: the first with cells
        // clears what the terminal held there.
        if canvas.width() > 0 && canvas.height() > 0 || self.term.addressing == Addressing::Shared {
            self.known = Known::Exact;
        }
        match self.options.history {
            History::Retained => self.encode_retained(canvas, out, cleared),
            History::Damage => self.encode_damage(canvas, out, cleared),
        }
        let mut o = Out {
            bytes: out,
            pens: &canvas.atlas.pens,
            clusters: &canvas.atlas.clusters,
        };
        // A band holds every row it manages, and rests on its last after
        // changing size.
        if self.term.band()
            && canvas.height() > 0
            && (resized || self.last.is_none() || !self.term.holds(canvas.height() - 1))
        {
            self.term.move_to(&mut o, 0, canvas.height() - 1, false);
        }
        let painted = out.len();
        let returns = returns && self.term.link == LinkState::Closed;
        if let Some(pos) = resting {
            self.rest_at(&canvas.atlas, out, pos.x, pos.y, Approach::Retrace);
        }
        if self.options.reset && out.len() != body {
            let mut o = Out {
                bytes: out,
                pens: &canvas.atlas.pens,
                clusters: &canvas.atlas.clusters,
            };
            self.term.set_pen(&mut o, Pen::DEFAULT);
        }
        // The frame left the cursor and pen as it found them, so saving them
        // first and restoring them last may be shorter than the way back.
        if returns
            && out.len() - painted > SAVE.len() + RESTORE.len()
            && resting.is_some_and(|pos| self.can_return_to(pos))
        {
            out.truncate(painted);
            out.extend_from_slice(RESTORE);
            out.splice(body..body, SAVE.iter().copied());
        }
        if self.term.caps.has(Optimizations::GRAPHICS) {
            super::graphics::shift(out, body, &mut self.scratch.shifts, &mut self.term.graphics);
        }
        if frame.close(out, body, resized, self.scratch.repaired) {
            self.last = Some(canvas.size());
        }
    }

    /// Take `canvas` as the next frame, and return what the last one was
    /// drawn against. A wider or narrower canvas, or text measured another
    /// way, leaves nothing to trust; another atlas leaves the shown handles
    /// meaningless.
    fn adopt<G, P, D>(&mut self, canvas: &Canvas<G, P, D>) -> Option<Drawn> {
        let now = Drawn::of(canvas.width, canvas.height, &canvas.atlas);
        let was = self.drawn.replace(now);
        if was == Some(now) {
            return was;
        }
        let retained = self.options.history == History::Retained;
        if was.is_none_or(|was| was.size != now.size) {
            self.projection.reshape();
        }
        if was.is_some_and(|was| was.size.width != now.size.width) {
            // The terminal may have wrapped the band's rows again.
            self.parked = None;
        }
        match was {
            Some(was) if was.size.width == now.size.width => {
                self.term.reshape(now.size.width, now.size.height, retained)
            }
            _ => {
                self.term.reshape(now.size.width, now.size.height, retained);
                self.known = Known::Nothing;
            }
        }
        self.term.flow = now.policy.mode == crate::text::WidthMode::Wc;
        if let Some(was) = was {
            if was.policy != now.policy {
                self.known = Known::Nothing;
            }
            if was.atlas != now.atlas {
                self.doubt();
                if self.term.pen.is_some_and(Pen::in_table) {
                    self.term.pen = None;
                }
            }
        }
        was
    }

    /// Clear the terminal when nothing about it is known, as the placement
    /// clears, and return whether it was cleared. A shared screen is never
    /// cleared, and a frame with no cells needs no clearing.
    fn settle(&mut self, o: &mut Out<'_>, width: u16, height: u16) -> bool {
        if self.known != Known::Nothing {
            return false;
        }
        if self.term.addressing == Addressing::Shared || width == 0 || height == 0 {
            self.term.forget_shown();
            return false;
        }
        self.term.erase_all(o);
        true
    }

    fn doubt(&mut self) {
        self.known = self.known.max(Known::Doubtful);
        self.term.forget_shown();
    }

    // --- The cursor ------------------------------------------------------

    /// Leave the cursor at `(x, y)` of `canvas` now, finishing by writing
    /// cells the terminal shows again where that is cheaper, such as to show
    /// an input caret.
    pub fn place_cursor<G, P, D>(
        &mut self,
        canvas: &Canvas<G, P, D>,
        out: &mut Vec<u8>,
        x: u16,
        y: u16,
    ) {
        if x < canvas.width && y < canvas.height {
            self.adopt(canvas);
            let approach = self.approach(canvas, Approach::Retrace);
            self.rest_at(&canvas.atlas, out, x, y, approach);
        }
    }

    /// Move the cursor between frames to `target` on a canvas of `size`: a
    /// column past the edge wraps to the rows below, and the row is clamped
    /// to the last. The application may have written to the terminal since
    /// the last frame, so no cell is written again unless a cluster the
    /// terminal may draw at another width stands in the way.
    pub(crate) fn move_cursor<G, P, D>(
        &mut self,
        canvas: &Canvas<G, P, D>,
        out: &mut Vec<u8>,
        size: Size,
        target: Position,
    ) {
        if size.width > 0 && size.height > 0 {
            let y = target
                .y
                .saturating_add(target.x / size.width)
                .min(size.height - 1);
            self.adopt(canvas);
            let approach = self.approach(canvas, Approach::Walk);
            self.rest_at(&canvas.atlas, out, target.x % size.width, y, approach);
        }
    }

    /// How far a cursor move may lean on the image of what the terminal
    /// shows: no further than `wanted`, and not at all unless the image is
    /// of `canvas` as it is and nothing since has cast doubt on it.
    fn approach<G, P, D>(&self, canvas: &Canvas<G, P, D>, wanted: Approach) -> Approach {
        let current = self.known == Known::Exact
            && self.drawn == Some(Drawn::of(canvas.width, canvas.height, &canvas.atlas));
        if current { wanted } else { Approach::Move }
    }

    /// Leave the cursor at `(x, y)` as `approach` allows.
    fn rest_at(&mut self, atlas: &Atlas, out: &mut Vec<u8>, x: u16, y: u16, approach: Approach) {
        let mut o = Out {
            bytes: out,
            pens: &atlas.pens,
            clusters: &atlas.clusters,
        };
        self.walked = None;
        // Realigned, every cell keeps its column, so none is walked to.
        let walk = match approach {
            Approach::Move => None,
            Approach::Walk | Approach::Retrace if self.flows() => {
                self.term.uncertain_before(&atlas.clusters, x, y)
            }
            Approach::Walk | Approach::Retrace => None,
        };
        if let Some(from) = walk {
            self.term.walk(&mut o, from, x, y);
            self.walked = Some(Position::new(x, y));
        } else if approach == Approach::Retrace {
            self.term.place(&mut o, x, y);
        } else {
            self.term.move_to(&mut o, x, y, false);
        }
    }

    /// Whether the cursor is at `pos` with the default pen, which every
    /// terminal granted [`Optimizations::SC_RC`] saves and restores whole.
    /// Only a screen of the renderer's own has a saved cursor to use: beside
    /// a band or on a shared screen it belongs to whoever else writes there.
    fn can_return_to(&self, pos: Position) -> bool {
        self.term.caps.has(Optimizations::SC_RC)
            && self.term.addressing == Addressing::Screen
            && self.term.cursor == (Cursor::At { x: pos.x, y: pos.y })
            && self.term.pen == Some(Pen::DEFAULT)
            && self.term.link == LinkState::Closed
    }

    /// Whether the cursor is somewhere other than `pos`, as far as known.
    fn cursor_due(&self, pos: Position) -> bool {
        self.tracked_cursor() != Some(pos)
            && !(self.walked == Some(pos) && self.term.cursor == Cursor::Adrift { y: pos.y })
    }

    /// Leave the cursor at `pos` after every frame, until
    /// [cleared](Self::clear_cursor_position). This stages intent: nothing
    /// moves until the next render, which then costs nothing when the cursor
    /// is already there. A position outside the canvas is clamped to it.
    /// Visibility is separate; see [`set_cursor_visible`](Self::set_cursor_visible).
    pub fn set_cursor_position(&mut self, pos: impl Into<Position>) {
        self.resting = Some(pos.into());
    }

    /// Leave the cursor wherever each frame's changes end.
    pub fn clear_cursor_position(&mut self) {
        self.resting = None;
    }

    /// The resting position frames leave the cursor at, if any.
    pub fn cursor_position(&self) -> Option<Position> {
        self.resting
    }

    /// Where the renderer believes the cursor is, or `None` where only the
    /// terminal can say: before the first frame, after
    /// [`invalidate_tracked_cursor`](Self::invalidate_tracked_cursor), and
    /// past a cluster the terminal may draw at another width. A column one
    /// past the last means the terminal waits to wrap.
    pub fn tracked_cursor(&self) -> Option<Position> {
        match self.term.cursor {
            Cursor::Unknown | Cursor::Adrift { .. } => None,
            Cursor::At { x, y } => Some(Position::new(x, y)),
            Cursor::PendingWrap { y } => Some(Position::new(self.term.width, y)),
        }
    }

    /// Whether the terminal holds tab stops this renderer set, or may: the
    /// host puts back one every eight columns before the terminal changes
    /// hands, and then calls [`forget_tab_stops`](Self::forget_tab_stops).
    /// Only with [`Optimizations::TAB_STOPS`].
    pub fn sets_tab_stops(&self) -> bool {
        self.term.tabs != Tabs::Default
    }

    /// Note that the terminal's tab stops are one every eight columns
    /// again, put back by other means. Writes nothing.
    pub fn forget_tab_stops(&mut self) {
        self.term.tabs = Tabs::Default;
        self.term.count_stops();
    }

    /// Note that something else moved the cursor. A screen's next move is
    /// absolute. A band takes the cursor's row as its first and draws
    /// itself there again from scratch, since its rows are no longer found
    /// from where it was.
    pub fn invalidate_tracked_cursor(&mut self) {
        self.term.cursor = Cursor::Unknown;
        if self.term.band() {
            self.term.set_addressing(Addressing::Band { reached: 1 });
            self.known = Known::Nothing;
        }
    }

    /// Note that something else returned the carriage or moved the cursor
    /// along its row, which stays known.
    pub(crate) fn lose_cursor_column(&mut self) {
        self.term.cursor = match self.term.cursor {
            Cursor::At { y, .. } | Cursor::PendingWrap { y } | Cursor::Adrift { y } => {
                Cursor::Adrift { y }
            }
            Cursor::Unknown => Cursor::Unknown,
        };
    }

    /// Note that the cursor is at `pos`, placed there by other means. Writes
    /// nothing.
    pub fn set_tracked_cursor(&mut self, pos: impl Into<Position>) {
        let pos = pos.into();
        self.term.cursor = Cursor::At { x: pos.x, y: pos.y };
    }

    // --- The pen ---------------------------------------------------------

    /// Write the bytes that reset the terminal's pen and close a link a
    /// frame left open, so what is written next is unstyled. A render leaves
    /// the terminal drawing with the pen of the last cell it changed; call
    /// this before writing anything else, and before handing the terminal
    /// back.
    pub fn reset_pen(&mut self, out: &mut Vec<u8>) {
        self.term.reset_pen(out);
    }

    /// Note that something else changed the terminal's pen, so the next
    /// frame sets it from a reset, and closes any link it opened.
    pub fn forget_pen(&mut self) {
        self.lose_pen();
    }

    /// Forget the pen and any link something else may have opened.
    fn lose_pen(&mut self) {
        self.term.pen = None;
        self.term.link = LinkState::Unknown;
    }

    /// Forget the pen, the link, and the set G1 holds, any of which
    /// something else that wrote may have changed.
    fn lose_state(&mut self) {
        self.lose_pen();
        self.term.graphics = false;
    }

    /// Note that the terminal's pen is the default and no link is open, as
    /// after the application wrote its own reset. Writes nothing.
    pub fn assume_default_pen(&mut self) {
        self.term.pen = Some(Pen::DEFAULT);
        self.term.link = LinkState::Closed;
    }

    // --- What the terminal shows -----------------------------------------

    /// [Compact](Canvas::compact) the canvas's interned pens and clusters,
    /// renumbering what the renderer knows along with it, so nothing needs
    /// drawing again.
    pub fn compact<G, P, D>(&mut self, canvas: &mut Canvas<G, P, D>)
    where
        G: Plane<Glyph>,
        P: Plane<Pen>,
    {
        let current = self.drawn == Some(Drawn::of(canvas.width, canvas.height, &canvas.atlas));
        if !current {
            // What the renderer knows names another table's entries.
            canvas
                .atlas
                .compact(&mut [(&mut canvas.planes.glyphs, &mut canvas.planes.pens)]);
            return;
        }
        let mut wire = [self.term.pen.unwrap_or_default()];
        canvas.atlas.compact(&mut [
            (&mut canvas.planes.glyphs, &mut canvas.planes.pens),
            (&mut self.term.shown.glyphs, &mut self.term.shown.pens),
            (&mut [], &mut self.projection.pens),
            (&mut [], &mut wire),
        ]);
        if self.term.pen.is_some() {
            self.term.pen = Some(wire[0]);
        }
        // Row hashes are of the old numbers.
        self.term.row_hashes.fill(0);
        self.drawn = Some(Drawn::of(canvas.width, canvas.height, &canvas.atlas));
    }

    /// Forget what the terminal shows, as after something else wrote to it.
    /// The next frame clears it, unless it is shared, and draws everything.
    /// A screen forgets the cursor too; a band keeps it, since the cursor is
    /// how it finds its first row.
    pub fn invalidate(&mut self) {
        self.known = Known::Nothing;
        if !self.term.band() {
            self.term.cursor = Cursor::Unknown;
        }
        self.lose_state();
    }

    /// Forget what the terminal shows, as [`invalidate`](Self::invalidate)
    /// does, after a change that writes nothing, such as a new size: the
    /// link and the set G1 holds, which only a writer changes, stay known.
    pub(crate) fn repaint(&mut self) {
        let (link, graphics) = (self.term.link, self.term.graphics);
        self.invalidate();
        (self.term.link, self.term.graphics) = (link, graphics);
    }

    /// Forget what `len` cells from `(x, y)` show, as after something else
    /// drew there, and the pen it may have changed. The next frame draws
    /// them again; without an image, every row. A screen forgets the cursor
    /// too. A band keeps it, since the cursor is how it finds its rows: a
    /// writer that moved it also calls
    /// [`invalidate_tracked_cursor`](Self::invalidate_tracked_cursor).
    pub fn forget_cells(&mut self, x: u16, y: u16, len: u16) {
        if self.term.forget_cells(x, y, len) {
            self.known = self.known.max(Known::Doubtful);
        } else {
            self.doubt();
        }
        if !self.term.band() {
            self.term.cursor = Cursor::Unknown;
        }
        self.lose_state();
    }

    /// Note that the screen was erased with the default pen, as by
    /// `CSI 2 J`, so every cell is blank. Whoever erased it may also have
    /// moved the cursor and changed the pen.
    pub fn assume_blank(&mut self) {
        self.term.assume_blank();
        self.known = Known::Doubtful;
        self.term.cursor = Cursor::Unknown;
        self.lose_state();
    }

    // --- Settings --------------------------------------------------------

    /// Choose where frames go. A change forgets what the terminal shows.
    /// The terminal keeps the normal buffer's cursor across a switch to the
    /// alternate screen, so a band left for fullscreen picks up where it
    /// was when it comes back.
    pub fn set_placement(&mut self, placement: Placement) {
        if self.placement() == placement {
            return;
        }
        if let Addressing::Band { reached } = self.term.addressing {
            self.parked = Some((self.term.cursor, reached, self.last.take()));
        }
        let (addressing, cursor) = match placement {
            Placement::Fullscreen => (Addressing::Screen, Cursor::Unknown),
            Placement::Shared => (Addressing::Shared, Cursor::Unknown),
            Placement::Inline => {
                let (cursor, reached, last) =
                    self.parked.take().unwrap_or((Cursor::Unknown, 1, None));
                self.last = last;
                (Addressing::Band { reached }, cursor)
            }
        };
        self.term.set_addressing(addressing);
        let link = self.term.link;
        self.invalidate();
        self.term.link = link;
        self.term.cursor = cursor;
        self.walked = None;
    }

    /// Where frames go.
    pub fn placement(&self) -> Placement {
        match self.term.addressing {
            Addressing::Screen => Placement::Fullscreen,
            Addressing::Shared => Placement::Shared,
            Addressing::Band { .. } => Placement::Inline,
        }
    }

    /// Choose how much of the last frame to keep. A change forgets what the
    /// terminal shows.
    pub fn set_history(&mut self, history: History) {
        if self.options.history != history {
            self.options.history = history;
            self.scratch = Scratch::default();
            self.projection = Projection::default();
            self.drawn = None;
            self.repaint();
        }
    }

    /// How much of the last frame is kept.
    pub fn history(&self) -> History {
        self.options.history
    }

    /// Choose what follows a cluster the terminal may draw at another width.
    /// A change draws every row again, laid out the new way.
    pub fn set_drift(&mut self, drift: Drift) {
        if self.options.drift != drift {
            self.options.drift = drift;
            self.doubt();
        }
    }

    /// What follows a cluster the terminal may draw at another width.
    pub fn drift(&self) -> Drift {
        self.options.drift
    }

    /// Choose the color profile pens are reduced to. Reduction happens on
    /// the way out, so the painted colors survive a late capability reply.
    pub fn set_color_profile(&mut self, profile: Profile) {
        if profile != self.term.caps.profile {
            self.term.caps.profile = profile;
            self.projection = Projection::default();
            // The terminal's pen was reduced by the old profile, unless it
            // is the default, which every profile draws alike.
            if self.term.pen != Some(Pen::DEFAULT) {
                self.term.pen = None;
            }
            self.doubt();
        }
    }

    /// The color profile pens are reduced to.
    pub fn color_profile(&self) -> Profile {
        self.term.caps.profile
    }

    /// Choose the sequences the terminal supports beyond cursor addressing.
    ///
    /// [`BCE`](Optimizations::BCE) erases colored blanks,
    /// [`ECH`](Optimizations::ECH) blanks inside a row,
    /// [`REP`](Optimizations::REP) repeats a glyph, [`ICH`](Optimizations::ICH)
    /// and [`DCH`](Optimizations::DCH) shift the rest of a row,
    /// [`CHA`](Optimizations::CHA), [`VPA`](Optimizations::VPA),
    /// [`BS`](Optimizations::BS) and [`TABS`](Optimizations::TABS) move, and
    /// [`CSR`](Optimizations::CSR) with [`SU_SD`](Optimizations::SU_SD), or
    /// [`IL_DL`](Optimizations::IL_DL), scroll. With
    /// [`ONLCR`](Optimizations::ONLCR) a line feed also returns the carriage,
    /// as in cooked mode.
    pub fn set_optimizations(&mut self, optimizations: Optimizations) {
        self.term.set_optimizations(optimizations);
    }

    /// The sequences the terminal supports.
    pub fn optimizations(&self) -> Optimizations {
        self.term.caps.optimizations
    }

    /// Choose capabilities for an output from its environment and whether
    /// it is a terminal, without asking it anything. SSH and multiplexers
    /// get conservative edits.
    pub fn configure_terminal(&mut self, env: &dyn crate::terminal::Env, is_tty: bool) {
        self.set_optimizations(Optimizations::from_env(env));
        self.set_color_profile(Profile::detect_from(env, is_tty));
    }

    /// Note whether the terminal wraps at the right margin (DECAWM), which
    /// it does unless the application turned it off.
    pub fn set_autowrap(&mut self, autowrap: bool) {
        if autowrap != self.term.caps.autowrap
            && matches!(self.term.cursor, Cursor::PendingWrap { .. })
        {
            // Without autowrap the cursor stops on the last column; with it,
            // it waits to wrap. Which one it is now is not known, only the
            // row.
            if let Cursor::PendingWrap { y } = self.term.cursor {
                self.term.cursor = Cursor::Adrift { y };
            }
        }
        self.term.caps.autowrap = autowrap;
    }

    /// Wrap each frame in synchronized-output markers (DEC 2026), so a
    /// terminal that supports them presents it at once. A synchronized frame
    /// needs no hiding of a visible cursor, and may scroll rows that it then
    /// repairs; see [`set_scroll_optimize`](Self::set_scroll_optimize).
    pub fn set_synchronized_output(&mut self, enabled: bool) {
        self.options.sync = enabled;
    }

    /// Whether frames are wrapped in synchronized-output markers.
    pub fn synchronized_output(&self) -> bool {
        self.options.sync
    }

    /// Note that the caller presents output atomically itself, as a backend
    /// enclosing several frames in one DEC 2026 update does. Writes nothing.
    pub fn set_external_sync(&mut self, enabled: bool) {
        self.options.external_sync = enabled;
    }

    /// Let fullscreen frames scroll rows that moved instead of repainting
    /// them. On by default. A scroll moves every column of its rows, so one
    /// that moves some of them wrongly, to repaint them in the same frame,
    /// is used only when frames are presented at once, by
    /// [synchronized output](Self::set_synchronized_output) or
    /// [externally](Self::set_external_sync); otherwise the terminal would
    /// show them out of place meanwhile.
    pub fn set_scroll_optimize(&mut self, enabled: bool) {
        self.options.scroll = enabled;
    }

    /// Return the terminal to the default pen after each frame that wrote
    /// something.
    pub fn set_reset_style(&mut self, enabled: bool) {
        self.options.reset = enabled;
    }

    /// Note whether the terminal cursor is visible. A visible cursor is
    /// hidden around each unsynchronized frame so it does not dance across
    /// the cells; set this only when it is true, or the frame turns the
    /// cursor on. Writes nothing.
    pub fn set_cursor_visible(&mut self, visible: bool) {
        self.options.cursor_visible = visible;
    }

    /// Whether the terminal cursor is noted as visible.
    pub fn cursor_visible(&self) -> bool {
        self.options.cursor_visible
    }

    /// The size of the last frame that wrote something.
    pub fn last_size(&self) -> Option<Size> {
        self.last
    }

    /// A band's rows from the top that the terminal holds, past which a
    /// line feed scrolls.
    pub(crate) fn release_rows(&mut self, count: u16) {
        let width = self.term.width;
        self.term.release_rows(count);
        self.projection.release_rows(count, width);
        if let Some(drawn) = &mut self.drawn {
            drawn.size.height = drawn.size.height.saturating_sub(count);
        }
        if let Some(last) = &mut self.last {
            last.height = last.height.saturating_sub(count);
        }
        if let Some(pos) = &mut self.resting {
            pos.y = pos.y.saturating_sub(count);
        }
        self.walked = None;
    }

    /// How frames reach the screen: an update the caller brackets wins over
    /// the frame's own markers.
    fn presentation(&self) -> Presentation {
        if self.options.external_sync {
            Presentation::External
        } else if self.options.sync {
            Presentation::Synchronized
        } else {
            Presentation::Immediate
        }
    }

    /// The scrolls a frame may use: any that a frame presented at once
    /// hides, otherwise only those that land every row they move.
    pub(crate) fn scrolls(&self) -> Scrolls {
        if !self.options.scroll || self.term.band() {
            Scrolls::None
        } else if self.presentation() == Presentation::Immediate {
            Scrolls::Exact
        } else {
            Scrolls::Repaired
        }
    }

    pub(crate) fn flows(&self) -> bool {
        self.term.flow && self.options.drift == Drift::Flow
    }

    pub(crate) fn level(&self) -> fearless_simd::Level {
        self.level
    }
}

/// How a cursor move may use the image of what the terminal shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Approach {
    /// Control sequences only.
    Move,
    /// Write a cluster the terminal may draw at another width again, to get
    /// past it; otherwise control sequences.
    Walk,
    /// Also finish a move by writing shown cells again where that is
    /// cheaper, which only a frame just drawn can be sure of.
    Retrace,
}

fn clamp(pos: Position, size: Size) -> Position {
    Position {
        x: pos.x.min(size.width.saturating_sub(1)),
        y: pos.y.min(size.height.saturating_sub(1)),
    }
}

/// The longest frame body sent without its bracket, well inside one write
/// that a pipe keeps whole (`PIPE_BUF` is at least 512 bytes) and one TCP
/// segment.
const ATOMIC: usize = 128;

/// Save the cursor and the pen (DECSC).
const SAVE: &[u8] = b"\x1b7";

/// Restore the cursor and the pen saved last (DECRC).
const RESTORE: &[u8] = b"\x1b8";

/// The modes one frame is wrapped in, closed again before the frame ends:
/// synchronized output, or for an unsynchronized frame a visible cursor
/// hidden meanwhile.
struct Bracket {
    start: usize,
    sync: bool,
    /// The markers are the DCS form's.
    dcs: bool,
    hide: bool,
}

/// Begins a synchronized update in the DCS form.
const BEGIN_UPDATE: &[u8] = b"\x1bP=1s\x1b\\";
/// Ends a synchronized update in the DCS form.
const END_UPDATE: &[u8] = b"\x1bP=2s\x1b\\";

impl Bracket {
    fn open(out: &mut Vec<u8>, sync: bool, dcs: bool, hide: bool) -> Self {
        let frame = Self {
            start: out.len(),
            sync,
            dcs,
            hide,
        };
        match (sync, dcs) {
            (true, true) => out.extend_from_slice(BEGIN_UPDATE),
            (true, false) => Mode::SYNCHRONIZED_OUTPUT.push_set(out),
            _ => {}
        }
        if frame.hide {
            Mode::CURSOR_VISIBLE.push_reset(out);
        }
        frame
    }

    /// Close the frame whose body starts at `body`, or take it back when
    /// it wrote nothing that matters. Returns whether it stands: it wrote
    /// something, or it took a new size, though it wrote nothing.
    ///
    /// A body of at most [`ATOMIC`] bytes, such as a typed character or a
    /// ticking clock, goes out without the bracket: it is written at once,
    /// and a terminal reads what arrives in one piece before it draws, so
    /// none shows it half done or the cursor on its way. A frame that
    /// `repaired` rows it moved keeps its synchronized-output markers
    /// however short, since they are what makes the moves unseen.
    fn close(self, out: &mut Vec<u8>, body: usize, resized: bool, repaired: bool) -> bool {
        if out.len() == body {
            out.truncate(self.start);
            return resized;
        }
        if out.len() - body <= ATOMIC && !(repaired && self.sync) {
            out.drain(self.start..body);
            return true;
        }
        if self.hide {
            Mode::CURSOR_VISIBLE.push_set(out);
        }
        match (self.sync, self.dcs) {
            (true, true) => out.extend_from_slice(END_UPDATE),
            (true, false) => Mode::SYNCHRONIZED_OUTPUT.push_reset(out),
            _ => {}
        }
        true
    }
}
