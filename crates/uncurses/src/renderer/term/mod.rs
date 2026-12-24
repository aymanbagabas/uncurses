//! The terminal as a canvas knows it, and the operations that change it.
//!
//! A [`Term`] holds what the terminal shows, cell by cell, where its cursor
//! is, and which pen it draws with. Every byte a render writes goes through
//! one of its operations, and each operation is positional: it moves the
//! cursor where it acts, sets a pen that gives its cells the wanted look,
//! writes its sequence, and leaves the model as the terminal is after it.
//! So an erase can never be written while the cursor waits to wrap, a
//! scroll never fills rows with a colored background, and what the model
//! says is shown is what the terminal shows.

use std::sync::Arc;

use super::canvas::{Planes, View};
use super::clusters::Clusters;
use super::pen::PenTable;
use super::{Glyph, Pen};
use crate::ansi::c0::{Cr, Lf};
use crate::ansi::cursor::{Cup, Ri};
use crate::ansi::emit::{Emit, Encoded, Sink, Writer};
use crate::ansi::hyperlink::{CloseLink, LinkTo};
use crate::ansi::mode::{Mode, ResetMode, SetMode};
use crate::ansi::screen::{
    CopyRect, Dch, Decdc, Decic, Dl, Ech, Ed, El, Ich, Il, Margins, Rep, ScrollRegion, Sd, Su,
};
use crate::color::Profile;
use crate::renderer::Optimizations;
use crate::style::diff::convert_style;
use crate::style::rendition::{Change, Rendition};
use crate::style::sgr::SGR_LEN;
use moves::{Moves, Step, Stops};

mod edits;
pub(crate) use edits::{Edit, EditOp, PaneForm, Region, Shape};
mod motion;
pub(crate) mod moves;
mod text;
mod wire;

pub(in crate::renderer) use text::{Approach, MIN_REPEAT, Stroke, Text};
pub(in crate::renderer) use text::{ClusterText, Scalars};

/// Where the terminal's cursor is, as far as the canvas knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cursor {
    /// Not known. A screen moves absolutely; a band takes the cursor's row
    /// for its top and starts over from there.
    Unknown,
    /// At a cell.
    At { x: u16, y: u16 },
    /// Past the last column of row `y`: the terminal holds the cursor on the
    /// last column and wraps before the next glyph.
    PendingWrap { y: u16 },
    /// On row `y`, in a column only the terminal knows, as after a cluster
    /// it may draw wider or narrower than measured. A carriage return
    /// settles it.
    Adrift { y: u16 },
}

/// Where the cursor stands, as a move sets out from it: a [`Cursor`] that
/// is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spot {
    At {
        x: u16,
        y: u16,
    },
    /// Past the last column of row `y`, waiting to wrap: a glyph goes on to
    /// the start of the next row, and any move returns the carriage first.
    Wrapping {
        y: u16,
    },
    /// On row `y`, in a column a carriage return settles.
    Adrift {
        y: u16,
    },
}

impl Spot {
    /// Where writing up to column `end` of row `y` leaves the cursor: there,
    /// or, at the margin, waiting to wrap, and without autowrap on the last
    /// column.
    #[inline(always)]
    pub fn after(end: u16, y: u16, width: u16, autowrap: bool) -> Self {
        if end < width {
            Self::At { x: end, y }
        } else if autowrap {
            Self::Wrapping { y }
        } else {
            Self::At { x: width - 1, y }
        }
    }

    /// Where a relative move sets out from, and whether it returns the
    /// carriage first.
    #[inline(always)]
    pub fn origin(self, width: u16) -> (bool, (u16, u16)) {
        match self {
            Self::At { x, y } => (false, (x, y)),
            Self::Wrapping { y } => (true, (width - 1, y)),
            Self::Adrift { y } => (true, (0, y)),
        }
    }
}

impl From<Spot> for Cursor {
    fn from(spot: Spot) -> Self {
        match spot {
            Spot::At { x, y } => Self::At { x, y },
            Spot::Wrapping { y } => Self::PendingWrap { y },
            Spot::Adrift { y } => Self::Adrift { y },
        }
    }
}

impl Cursor {
    /// Where the cursor stands, when known.
    #[inline(always)]
    pub fn spot(self) -> Option<Spot> {
        match self {
            Self::Unknown => None,
            Self::At { x, y } => Some(Spot::At { x, y }),
            Self::PendingWrap { y } => Some(Spot::Wrapping { y }),
            Self::Adrift { y } => Some(Spot::Adrift { y }),
        }
    }
}

/// Whether the terminal holds an OSC 8 hyperlink open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkState {
    Closed,
    Open,
    /// Something else wrote with the pen, and may have opened one: the next
    /// unlinked pen closes it.
    Unknown,
}

/// The tab stops the terminal holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tabs {
    /// One every eight columns, as the host leaves them.
    Default,
    /// The renderer's own.
    Set(Stops),
    /// The renderer's own until the terminal changed size, which may have
    /// kept or reset them: no tab moves until they are set again.
    Unknown,
}

/// How cells are addressed, and which the renderer may erase or move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Addressing {
    /// The whole screen, addressed absolutely, every cell the renderer's.
    Screen,
    /// The whole screen, addressed absolutely, shared with other writers:
    /// nothing is cleared, and only cells known to the renderer are erased
    /// or moved.
    Shared,
    /// Rows from the one the cursor was on when the band was first drawn,
    /// addressed relative to the cursor, so the scrollback above survives.
    /// The terminal holds `reached` of them; a line feed from the last
    /// reaches the next, scrolling the screen when the band is at its foot.
    Band { reached: u16 },
}

/// The terminal settings a render depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Caps {
    pub optimizations: Optimizations,
    pub profile: Profile,
    pub autowrap: bool,
    pub moves: Moves,
}

impl Caps {
    pub fn new(optimizations: Optimizations, profile: Profile, autowrap: bool) -> Self {
        Self {
            optimizations,
            profile,
            autowrap,
            moves: Moves::new(optimizations, false),
        }
    }

    #[inline(always)]
    pub fn has(&self, flag: Optimizations) -> bool {
        self.optimizations.contains(flag)
    }
}

/// What a render writes into, and the tables its pens and glyphs name.
pub(crate) struct Out<'a> {
    pub bytes: &'a mut Vec<u8>,
    pub pens: &'a PenTable,
    pub clusters: &'a Clusters,
}

/// The terminal as the canvas knows it.
#[derive(Debug, Clone)]
pub(crate) struct Term {
    pub width: u16,
    pub height: u16,
    /// What each cell shows: a glyph and a pen with the look the terminal
    /// gives it, or [`Glyph::UNKNOWN`] where that is not known.
    pub shown: Planes,
    /// A hash of each row `shown` holds, as the scroll planner takes them,
    /// or zero where not known: what a frame painted, kept for the next
    /// frame to compare with. A write forgets its row's; a scroll moves
    /// them with their rows.
    pub row_hashes: Vec<u64>,
    /// Whether a blank in each cell is known to hold nothing it does not
    /// show, such as the foreground it was drawn with, which reverse video
    /// would bring out. Kept where the terminal restyles as a VT420, and
    /// moved with the cells; elsewhere no blank is.
    bare: Vec<bool>,
    pub cursor: Cursor,
    /// The terminal's pen as the profile draws it, when known.
    pub pen: Option<Pen>,
    /// The hyperlink the terminal holds open.
    pub link: LinkState,
    /// G1 holds DEC Special Graphics, named by an earlier frame.
    pub graphics: bool,
    pub tabs: Tabs,
    pub caps: Caps,
    pub addressing: Addressing,
    /// Clusters are measured a code point at a time, so the terminal may
    /// draw some of them wider or narrower than their width says.
    pub flow: bool,
}

impl Term {
    pub fn new(caps: Caps) -> Self {
        Self {
            width: 0,
            height: 0,
            shown: Planes::default(),
            row_hashes: Vec::new(),
            bare: Vec::new(),
            cursor: Cursor::Unknown,
            pen: None,
            link: LinkState::Closed,
            graphics: false,
            tabs: Tabs::Default,
            caps,
            addressing: Addressing::Screen,
            flow: false,
        }
    }

    /// Take a new size, keeping the rows that remain when only the height
    /// changed. With `image`, keep an image of what each cell shows.
    ///
    /// The rows a band gains were erased below it; a screen's are not known.
    /// A cursor the new size may have moved is known no longer: past a
    /// narrower width, below a screen that lost rows, which the terminal
    /// clamps, or waiting to wrap, which a terminal may forget as it
    /// resizes. A band keeps the row its cursor is on, since the band is
    /// found from it.
    pub fn reshape(&mut self, width: u16, height: u16, image: bool) {
        let cells = usize::from(width) * usize::from(height);
        let kept = self.shown.glyphs.len() == self.w() * usize::from(self.height);
        if !image {
            self.shown = Planes::default();
        } else if width != self.width || !kept {
            self.shown = Planes::filled(cells, Glyph::UNKNOWN, Pen::DEFAULT);
        } else {
            let gained = if self.band() {
                Glyph::SPACE
            } else {
                Glyph::UNKNOWN
            };
            self.shown.glyphs.resize(cells, gained);
            self.shown.pens.resize(cells, Pen::DEFAULT);
        }
        let moved = |x: u16, y: u16| {
            width != self.width && x >= width
                || !self.band() && height != self.height && y >= height
        };
        self.cursor = match self.cursor {
            Cursor::At { x, y } if moved(x, y) => self.lost_column(y),
            Cursor::PendingWrap { y } if (width, height) != (self.width, self.height) => {
                if moved(0, y) {
                    Cursor::Unknown
                } else {
                    self.lost_column(y)
                }
            }
            Cursor::Adrift { y } if moved(0, y) => Cursor::Unknown,
            cursor => cursor,
        };
        (self.width, self.height) = (width, height);
        if self.tabs != Tabs::Default {
            self.tabs = Tabs::Unknown;
            self.count_stops();
        }
        self.row_hashes.clear();
        self.bare.clear();
        if image {
            self.row_hashes.resize(usize::from(height), 0);
            self.bare.resize(cells, false);
        }
    }

    /// The cursor once the column it is on on row `y` is no longer known:
    /// a band keeps the row, which a carriage return settles.
    fn lost_column(&self, y: u16) -> Cursor {
        if self.band() {
            Cursor::Adrift { y }
        } else {
            Cursor::Unknown
        }
    }

    /// Change how cells are addressed.
    pub fn set_addressing(&mut self, addressing: Addressing) {
        self.addressing = addressing;
        self.bare.fill(false);
        self.caps.moves = Moves::new(self.caps.optimizations, self.band());
        self.count_stops();
    }

    /// Change the sequences the terminal supports.
    pub fn set_optimizations(&mut self, optimizations: Optimizations) {
        if optimizations == self.caps.optimizations {
            return;
        }
        self.caps = Caps::new(optimizations, self.caps.profile, self.caps.autowrap);
        self.caps.moves = Moves::new(optimizations, self.band());
        self.count_stops();
        self.bare.fill(false);
    }

    /// Price tab moves by the stops the terminal holds.
    pub fn count_stops(&mut self) {
        let (stops, known) = match self.tabs {
            Tabs::Default => (None, true),
            Tabs::Set(stops) => (Some(stops), true),
            Tabs::Unknown => (None, false),
        };
        self.caps.moves = self
            .caps
            .moves
            .with_stops(stops, known, self.caps.optimizations);
    }

    #[inline(always)]
    pub fn band(&self) -> bool {
        matches!(self.addressing, Addressing::Band { .. })
    }

    /// Whether the terminal holds row `y`, which a band reaches only by
    /// line feeds.
    #[inline(always)]
    pub fn holds(&self, y: u16) -> bool {
        match self.addressing {
            Addressing::Band { reached } => y < reached,
            Addressing::Screen | Addressing::Shared => true,
        }
    }

    /// Whether a blank in cell `i` holds no more than it shows.
    #[inline(always)]
    pub fn bare(&self, i: usize) -> bool {
        self.bare.get(i).is_some_and(|&bare| bare)
    }

    /// Whether the terminal changes only bold, underline, blink and reverse
    /// video in place, so what its blanks hold matters.
    #[inline(always)]
    pub fn restyles_as_vt420(&self) -> bool {
        self.caps.has(Optimizations::RECT) && !self.caps.has(Optimizations::RESTYLE)
    }

    /// Note that every cell shows a default blank.
    pub(crate) fn assume_blank(&mut self) {
        self.shown.glyphs.fill(Glyph::SPACE);
        self.shown.pens.fill(Pen::DEFAULT);
        self.row_hashes.fill(0);
        // The default pen erased it.
        let bare = self.restyles_as_vt420();
        self.bare.fill(bare);
    }

    /// Forget what `len` cells from `(x, y)` show, widened to whole glyphs.
    /// Returns `false` without an image to forget them in.
    pub(crate) fn forget_cells(&mut self, x: u16, y: u16, len: u16) -> bool {
        if self.shown.glyphs.is_empty() {
            return false;
        }
        if x < self.width && y < self.height && len > 0 {
            let row = usize::from(y) * self.w();
            let end = row + self.w();
            let mut lo = row + usize::from(x);
            let mut hi = (lo + usize::from(len)).min(end);
            while lo > row && self.shown.glyphs[lo].is_continuation() {
                lo -= 1;
            }
            while hi < end && self.shown.glyphs[hi].is_continuation() {
                hi += 1;
            }
            self.shown.glyphs[lo..hi].fill(Glyph::UNKNOWN);
            self.row_hashes[usize::from(y)] = 0;
        }
        true
    }

    #[inline(always)]
    pub fn w(&self) -> usize {
        usize::from(self.width)
    }

    /// Whether the canvas may erase or move cells `range`: it owns the
    /// screen, or it knows every one of them.
    #[inline]
    pub fn known(&self, range: std::ops::Range<usize>) -> bool {
        self.addressing != Addressing::Shared
            || !self.shown.glyph_words(range).contains(&Glyph::UNKNOWN.0)
    }

    /// Whether every terminal erases to blanks that look like `blank`.
    #[inline(always)]
    pub fn erasable(&self, blank: Pen) -> bool {
        blank.erasable(self.caps.has(Optimizations::BCE))
    }

    /// Forget what every cell shows.
    pub fn forget_shown(&mut self) {
        self.shown.glyphs.fill(Glyph::UNKNOWN);
        self.row_hashes.fill(0);
    }

    #[inline(always)]
    fn copy_shown(&mut self, x: usize, y: u16, glyphs: &[Glyph], pens: &[Pen]) {
        if let Some(hash) = self.row_hashes.get_mut(usize::from(y)) {
            *hash = 0;
        }
        let i = usize::from(y) * self.w() + x;
        if glyphs.len() == 1 {
            // A lone cell is two moves, not two copy calls.
            self.shown.glyphs[i] = glyphs[0];
            self.shown.pens[i] = pens[0];
            return;
        }
        self.shown.glyphs[i..i + glyphs.len()].copy_from_slice(glyphs);
        self.shown.pens[i..i + pens.len()].copy_from_slice(pens);
    }

    /// Blank cells `from..to` of the shown frame with the look `blank`.
    #[inline(always)]
    fn blank_shown(&mut self, from: usize, to: usize, blank: Pen) {
        self.clear_shown(from, to, blank);
        if from < to && !self.bare.is_empty() && self.restyles_as_vt420() {
            self.note_blanks(from, to);
        }
    }

    /// Note in the image that cells `from..to` show blanks like `blank`.
    fn clear_shown(&mut self, from: usize, to: usize, blank: Pen) {
        // Without an image there is nothing to blank.
        if self.shown.glyphs.is_empty() {
            return;
        }
        self.shown.glyphs[from..to].fill(Glyph::SPACE);
        self.shown.pens[from..to].fill(blank);
        if from < to && !self.row_hashes.is_empty() {
            let w = self.w();
            self.row_hashes[from / w..=(to - 1) / w].fill(0);
        }
    }

    /// Note that cells `from..to` were erased with the terminal's pen.
    fn note_blanks(&mut self, from: usize, to: usize) {
        let bare = self.pen.is_some_and(|pen| !pen.hides());
        self.bare[from..to].fill(bare);
    }

    /// Note that `stroke` is about to be drawn: a blank keeps the fields of
    /// the pen that writes it. An approach prints the cells before the
    /// stroke with the terminal's pen up to its split and the stroke's
    /// after, and text with a pen per cell may write a blank with any of
    /// them.
    fn note_stroke(&mut self, next: &View<'_>, stroke: &Stroke, approach: Option<&Approach>) {
        if self.bare.is_empty() {
            return;
        }
        let row = usize::from(stroke.y) * self.w();
        let at = |x: u16| row + usize::from(x);
        let mut mark = |cells: std::ops::Range<usize>, bare: bool| {
            mark_blanks(&mut self.bare[cells.clone()], &next.glyphs[cells], bare);
        };
        if let Some(approach) = approach {
            let old = self.pen.is_some_and(|pen| !pen.hides());
            mark(at(approach.start)..at(approach.split), old);
            mark(at(approach.split)..at(stroke.x), !stroke.pen.hides());
        }
        let cells = at(stroke.x)..at(stroke.end);
        let bare = !stroke.pen.hides()
            && (stroke.text != Text::Styled || !next.pens[cells.clone()].iter().any(|p| p.hides()));
        mark(cells, bare);
    }

    /// Note that cells `cells` were printed again as they show, with `pen`.
    pub(in crate::renderer) fn note_printed(&mut self, cells: std::ops::Range<usize>, pen: Pen) {
        if self.restyles_as_vt420() && !self.bare.is_empty() {
            let bare = &mut self.bare[cells.clone()];
            mark_blanks(bare, &self.shown.glyphs[cells], !pen.hides());
        }
    }

    /// Move cells `from` of the image to start at cell `to`, with what their
    /// blanks hold.
    fn move_shown(&mut self, from: std::ops::Range<usize>, to: usize) {
        self.shown.glyphs.copy_within(from.clone(), to);
        self.shown.pens.copy_within(from.clone(), to);
        if !self.bare.is_empty() {
            self.bare.copy_within(from, to);
        }
    }

    /// Hand the band's top `count` rows to the scrollback, so the band
    /// starts below them, as it was.
    pub fn release_rows(&mut self, count: u16) {
        let Addressing::Band { reached } = self.addressing else {
            return;
        };
        let count = count.min(self.height);
        self.addressing = Addressing::Band {
            reached: reached.saturating_sub(count).max(1),
        };
        self.height -= count;
        let cells = usize::from(count) * self.w();
        if !self.shown.glyphs.is_empty() {
            self.shown.glyphs.drain(..cells);
            self.shown.pens.drain(..cells);
            self.row_hashes.drain(..usize::from(count));
            self.bare.drain(..cells);
        }
        self.cursor = match self.cursor {
            Cursor::At { x, y } if y >= count => Cursor::At { x, y: y - count },
            Cursor::PendingWrap { y } if y >= count => Cursor::PendingWrap { y: y - count },
            Cursor::Adrift { y } if y >= count => Cursor::Adrift { y: y - count },
            _ => Cursor::Unknown,
        };
    }
}

/// Note whether each blank among `glyphs` holds no more than it shows.
fn mark_blanks(held: &mut [bool], glyphs: &[Glyph], bare: bool) {
    for (held, &glyph) in held.iter_mut().zip(glyphs) {
        if glyph == Glyph::SPACE {
            *held = bare;
        }
    }
}
