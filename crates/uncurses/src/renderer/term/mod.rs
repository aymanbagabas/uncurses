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

use std::ops::Range;
use std::sync::Arc;

use super::atlas::Atlas;
use super::canvas::View;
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

mod approach;
mod block;
mod edits;
mod image;
mod motion;
pub(crate) mod moves;
mod rects;
mod shifts;
mod text;
mod ways;
mod wire;

pub(in crate::renderer) use approach::{Approach, Target, Targets};
pub(crate) use block::{Block, By, Moved, Shift, moved};
pub(crate) use edits::{Edit, EditOp};
use image::Image;
pub(crate) use rects::{Fill, Region, Shape};
pub(crate) use shifts::ShiftPlan;
pub(in crate::renderer) use text::{ClusterText, MIN_REPEAT, Scalars, Stroke, Text};
pub(in crate::renderer) use ways::{Known, LANES, Lanes, NEVER, Places, Table, Ways};

/// Where the terminal's cursor is, when the canvas knows. A screen reaches
/// a cell from an unknown one absolutely; a band takes its row for the
/// band's top and starts over from there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cursor {
    At {
        x: u16,
        y: u16,
    },
    /// On the last column of row `y`, waiting to wrap: a glyph goes on to
    /// the start of the next row, and any move returns the carriage first.
    Wrapping {
        y: u16,
    },
    /// On row `y`, in a column only the terminal knows, as after a cluster
    /// it may draw wider or narrower than measured. A carriage return
    /// settles it.
    Adrift {
        y: u16,
    },
}

impl Cursor {
    pub const HOME: Self = Self::At { x: 0, y: 0 };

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

    /// The cell it is at, when it neither waits to wrap nor drifts.
    #[inline(always)]
    pub fn cell(self) -> Option<(u16, u16)> {
        match self {
            Self::At { x, y } => Some((x, y)),
            _ => None,
        }
    }

    #[inline(always)]
    pub fn row(self) -> u16 {
        let (Self::At { y, .. } | Self::Wrapping { y } | Self::Adrift { y }) = self;
        y
    }

    /// The cursor once `rows` rows above it are counted no more, unless it
    /// was on one of them.
    fn below(mut self, rows: u16) -> Option<Self> {
        let (Self::At { y, .. } | Self::Wrapping { y } | Self::Adrift { y }) = &mut self;
        *y = y.checked_sub(rows)?;
        Some(self)
    }
}

impl From<(u16, u16)> for Cursor {
    /// The cursor at column `x` of row `y`.
    #[inline(always)]
    fn from((x, y): (u16, u16)) -> Self {
        Self::At { x, y }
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

impl<'a> Out<'a> {
    pub fn new(bytes: &'a mut Vec<u8>, atlas: &'a Atlas) -> Self {
        Self {
            bytes,
            pens: &atlas.pens,
            clusters: &atlas.clusters,
        }
    }

    /// The same, for a shorter while.
    pub fn lend(&mut self) -> Out<'_> {
        Out {
            bytes: self.bytes,
            ..*self
        }
    }
}

/// The terminal as the canvas knows it.
#[derive(Debug, Clone)]
pub(crate) struct Term {
    pub width: u16,
    pub height: u16,
    /// What each cell shows.
    pub shown: Image,
    pub cursor: Option<Cursor>,
    /// The terminal's pen as the profile draws it, when known.
    pub pen: Option<Pen>,
    /// The hyperlink the terminal holds open.
    pub link: LinkState,
    /// G1 holds DEC Special Graphics, named by an earlier frame.
    pub graphics: bool,
    /// The tab stops it holds, unless it changed size since the renderer set
    /// its own: it may have kept or reset them, and no tab moves until they
    /// are set again.
    pub tabs: Option<Stops>,
    pub caps: Caps,
    pub addressing: Addressing,
    /// Clusters are measured a code point at a time, so the terminal may
    /// draw some of them wider or narrower than their width says.
    pub flow: bool,
    /// What its moves take, at its size.
    pub(in crate::renderer) ways: Ways,
}

impl Term {
    pub fn new(caps: Caps) -> Self {
        let mut term = Self {
            width: 0,
            height: 0,
            shown: Image::default(),
            cursor: None,
            pen: None,
            link: LinkState::Closed,
            graphics: false,
            tabs: Some(Stops::DEFAULT),
            caps,
            addressing: Addressing::Screen,
            flow: false,
            ways: Ways::new(caps.moves, 0, 0),
        };
        term.shown.track_blanks(term.restyles_as_vt420());
        term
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
        if image {
            let gained = if self.band() {
                Glyph::SPACE
            } else {
                Glyph::UNKNOWN
            };
            self.shown.resize(width.into(), height.into(), gained);
        } else {
            self.shown.resize(0, 0, Glyph::UNKNOWN);
        }
        let resized = (width, height) != (self.width, self.height);
        let held = self.band() || height == self.height;
        self.cursor = self.cursor.and_then(|cursor| match cursor {
            _ if !held && cursor.row() >= height => None,
            Cursor::At { x, y } if width != self.width && x >= width => self.lost_column(y),
            Cursor::Wrapping { y } if resized => self.lost_column(y),
            cursor => Some(cursor),
        });
        (self.width, self.height) = (width, height);
        self.set_moves(self.caps.moves);
        if self.tabs != Some(Stops::DEFAULT) {
            self.know_tabs(None);
        }
    }

    /// The cursor once the column it is on on row `y` is no longer known:
    /// a band keeps the row, which a carriage return settles.
    pub(super) fn lost_column(&self, y: u16) -> Option<Cursor> {
        self.band().then_some(Cursor::Adrift { y })
    }

    /// Change how cells are addressed.
    pub fn set_addressing(&mut self, addressing: Addressing) {
        self.addressing = addressing;
        self.count_moves();
    }

    /// Change the sequences the terminal supports.
    pub fn set_optimizations(&mut self, optimizations: Optimizations) {
        if optimizations == self.caps.optimizations {
            return;
        }
        self.caps.optimizations = optimizations;
        self.count_moves();
    }

    /// Price moves by what the terminal supports and how its cells are
    /// addressed, and keep what its blanks hold where that matters.
    fn count_moves(&mut self) {
        self.set_moves(Moves::new(self.caps.optimizations, self.band()).with_stops(self.tabs));
        self.shown.track_blanks(self.restyles_as_vt420());
    }

    /// The terminal holds tab stops at `stops`, or nobody knows where.
    pub fn know_tabs(&mut self, stops: Option<Stops>) {
        self.tabs = stops;
        self.set_moves(self.caps.moves.with_stops(stops));
    }

    fn set_moves(&mut self, moves: Moves) {
        self.caps.moves = moves;
        self.ways = Ways::new(moves, self.width, self.height);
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

    /// Whether the terminal changes only bold, underline, blink and reverse
    /// video in place, so what its blanks hold matters.
    #[inline(always)]
    fn restyles_as_vt420(&self) -> bool {
        self.caps.has(Optimizations::RECT) && !self.caps.has(Optimizations::RESTYLE)
    }

    #[inline(always)]
    pub fn w(&self) -> usize {
        usize::from(self.width)
    }

    /// Whether the canvas may erase or move cells `range`: it owns the
    /// screen, or it knows every one of them.
    #[inline]
    pub fn known(&self, range: Range<usize>) -> bool {
        self.addressing != Addressing::Shared
            || !self.shown.glyph_words(range).contains(&Glyph::UNKNOWN.0)
    }

    /// Whether every terminal erases to blanks that look like `blank`.
    #[inline(always)]
    pub fn erasable(&self, blank: Pen) -> bool {
        blank.erasable(self.caps.has(Optimizations::BCE))
    }

    /// Note that `stroke` is about to be drawn: a blank keeps the fields of
    /// the pen that writes it. An approach prints the cells before the
    /// stroke with the terminal's pen up to its split and the stroke's
    /// after, and text with a pen per cell may write a blank with any of
    /// them.
    fn note_stroke(&mut self, next: &View<'_>, stroke: &Stroke, approach: Option<&Approach>) {
        let row = usize::from(stroke.y) * self.w();
        let at = |x: u16| row + usize::from(x);
        let mut mark = |cells: Range<usize>, bare: bool| {
            self.shown
                .note_text(cells.clone(), &next.glyphs[cells], bare);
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
        self.shown.release(count.into());
        self.cursor = self.cursor.and_then(|cursor| cursor.below(count));
    }
}
