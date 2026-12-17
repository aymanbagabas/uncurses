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

use super::canvas::Planes;
use super::clusters::Clusters;
use super::moves::Moves;
use super::pen::{PenSgr, PenTable};
use super::{Glyph, Pen};
use crate::ansi::cursor::Cup;
use crate::ansi::emit::{Emit, Sink, Writer};
use crate::ansi::hyperlink::{HYPERLINK_RESET, Hyperlink};
use crate::ansi::screen::{Dch, Dl, Ech, Ed, El, Ich, Il, Rep, ScrollRegion, Sd, Su};
use crate::color::Profile;
use crate::renderer::Optimizations;
use crate::style::diff::convert_style;
use crate::style::sgr::SGR_LEN;
use crate::style::{Link, StyleDiff};

/// Where the terminal's cursor is, as far as the canvas knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cursor {
    /// Not known; only an absolute move is safe.
    Unknown,
    /// At a cell.
    At { x: u16, y: u16 },
    /// Past the last column of row `y`: the terminal holds the cursor on the
    /// last column and wraps before the next glyph.
    PendingWrap { y: u16 },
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
            moves: Moves::new(optimizations),
        }
    }

    #[inline(always)]
    pub fn has(&self, flag: Optimizations) -> bool {
        self.optimizations.contains(flag)
    }
}

/// The pen a write needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ink {
    /// The terminal's pen, which draws every cell written.
    Wire,
    /// This pen.
    Pen(Pen),
    /// A pen that draws blanks painted with this pen.
    Blank(Pen),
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
    pub cursor: Cursor,
    /// The terminal's pen as the profile draws it, when known.
    pub pen: Option<Pen>,
    /// The canvas may have left a hyperlink open.
    pub linked: bool,
    pub caps: Caps,
    /// Every cell is the canvas's to erase and scroll.
    pub owns: bool,
}

impl Term {
    pub fn new(width: u16, height: u16, caps: Caps, owns: bool) -> Self {
        let cells = usize::from(width) * usize::from(height);
        Self {
            width,
            height,
            shown: Planes::filled(cells, Glyph::UNKNOWN, Pen::DEFAULT),
            cursor: Cursor::Unknown,
            pen: None,
            linked: false,
            caps,
            owns,
        }
    }

    #[inline(always)]
    pub fn w(&self) -> usize {
        usize::from(self.width)
    }

    /// Whether the canvas may erase or move cells `range`: it owns the
    /// screen, or it knows every one of them.
    #[inline]
    pub fn known(&self, range: std::ops::Range<usize>) -> bool {
        self.owns || !self.shown.glyph_words(range).contains(&Glyph::UNKNOWN.0)
    }

    /// Whether every terminal erases to blanks that look like `blank`.
    #[inline(always)]
    pub fn erasable(&self, blank: Pen) -> bool {
        blank.erasable(self.caps.has(Optimizations::BCE))
    }

    /// Whether the terminal's pen draws `glyph` painted with `pen`.
    #[inline(always)]
    pub fn draws(&self, glyph: Glyph, pen: Pen) -> bool {
        self.pen.is_some_and(|wire| wire.draws(glyph, pen))
    }

    /// Forget what every cell shows.
    pub fn forget_shown(&mut self) {
        self.shown.glyphs.fill(Glyph::UNKNOWN);
    }

    // ---------------------------------------------------------------------
    // The pen.

    /// Make the terminal's pen what `ink` asks for.
    #[inline(always)]
    pub fn use_ink(&mut self, o: &mut Out<'_>, ink: Ink) {
        match ink {
            Ink::Wire => debug_assert!(self.pen.is_some()),
            Ink::Pen(pen) => self.set_pen(o, pen),
            Ink::Blank(blank) => self.use_blank(o, blank),
        }
    }

    /// Make the terminal's pen one that draws a blank painted with `blank`,
    /// changing what a blank does not show as little as it can.
    #[inline]
    pub fn use_blank(&mut self, o: &mut Out<'_>, blank: Pen) {
        match self.pen {
            Some(wire) if wire.draws(Glyph::SPACE, blank) => {}
            Some(wire) => self.set_pen(o, wire.toward_blank(blank)),
            None => self.set_pen(o, blank),
        }
    }

    /// Make the terminal's pen one with which an erase leaves blanks that
    /// look like `blank`, which must be [erasable](Self::erasable).
    #[inline]
    fn use_erase(&mut self, o: &mut Out<'_>, blank: Pen) {
        match self.pen {
            Some(wire) if wire.erases_to(blank) => {}
            Some(wire) => self.set_pen(o, wire.toward_erase(blank)),
            None => self.set_pen(o, blank),
        }
    }

    /// Make the terminal's pen `to`.
    #[inline]
    fn set_pen(&mut self, o: &mut Out<'_>, to: Pen) {
        if self.pen == Some(to) {
            return;
        }
        match self.pen {
            Some(from) if !from.in_table() && !to.in_table() => {
                o.bytes.emit(PenSgr {
                    from: Some(from),
                    to,
                });
            }
            None if !to.in_table() => {
                let close = self.linked.then_some(HYPERLINK_RESET);
                o.bytes.emit((PenSgr { from: None, to }, close));
                self.linked = false;
            }
            from => self.restyle(o, from, to),
        }
        self.pen = Some(to);
    }

    /// Change to or from a pen kept in a table, through its style and link.
    #[cold]
    fn restyle(&mut self, o: &mut Out<'_>, from: Option<Pen>, to: Pen) {
        let profile = self.caps.profile;
        let links = profile != Profile::Disabled;
        let (to_style, to_link) = o.pens.resolve(to);
        let to_style = convert_style(to_style, profile);
        let to_link = to_link.filter(|_| links);
        match from {
            Some(from) => {
                let (from_style, from_link) = o.pens.resolve(from);
                let from_link = from_link.filter(|_| links);
                o.bytes.emit(StyleDiff {
                    from: convert_style(from_style, profile),
                    to: to_style,
                });
                if from_link != to_link {
                    o.bytes.emit(LinkChange(to_link));
                }
            }
            None => {
                o.bytes.emit((
                    PenSgr {
                        from: None,
                        to: Pen::DEFAULT,
                    },
                    to_style,
                ));
                if self.linked || to_link.is_some() {
                    o.bytes.emit(LinkChange(to_link));
                }
            }
        }
        self.linked = to_link.is_some();
    }

    /// Reset the terminal's pen, closing a link the canvas left open.
    pub fn reset_pen(&mut self, o: &mut Out<'_>) {
        if self.pen != Some(Pen::DEFAULT) {
            if self.pen.is_some() {
                // A known pen goes back through the usual change.
                self.set_pen(o, Pen::DEFAULT);
            } else {
                let close = self.linked.then_some(HYPERLINK_RESET);
                o.bytes.emit((
                    PenSgr {
                        from: None,
                        to: Pen::DEFAULT,
                    },
                    close,
                ));
                self.linked = false;
                self.pen = Some(Pen::DEFAULT);
            }
        }
    }

    // ---------------------------------------------------------------------
    // The cursor.

    /// Move the cursor to `(x, y)` with the cheapest sequence. With
    /// `glyph_next`, a glyph follows right away, which lets a pending wrap
    /// carry the cursor to the next row for free.
    #[inline]
    pub fn move_to(&mut self, o: &mut Out<'_>, x: u16, y: u16, glyph_next: bool) {
        let from = match self.cursor {
            Cursor::At { x: cx, y: cy } if (cx, cy) == (x, y) => return,
            Cursor::At { x: cx, y: cy } => Some((false, (cx, cy))),
            Cursor::PendingWrap { y: cy }
                if self.caps.autowrap && glyph_next && (x, y) == (0, cy + 1) =>
            {
                // The glyph wraps there itself.
                self.cursor = Cursor::At { x, y };
                return;
            }
            Cursor::PendingWrap { y: cy } => Some((true, (self.width - 1, cy))),
            Cursor::Unknown => None,
        };
        match from {
            Some((cr, from)) => o
                .bytes
                .emit(self.caps.moves.step(cr, from, (x, y), self.width).1),
            None => o.bytes.emit(Cup::new(y, x)),
        }
        self.cursor = Cursor::At { x, y };
    }

    /// The cursor after drawing up to column `end` of row `y`.
    #[inline(always)]
    fn advance(&mut self, end: usize, y: u16) {
        self.cursor = if end == self.w() {
            Cursor::PendingWrap { y }
        } else {
            Cursor::At { x: end as u16, y }
        };
    }

    // ---------------------------------------------------------------------
    // Drawing.

    /// Write the one-byte glyphs `glyphs`, painted with `pens`, from column
    /// `x` of row `y` with `ink`, which draws every one of them.
    ///
    /// A stretch of one repeated byte goes out as the byte and a `REP`
    /// when the terminal has it and that is shorter.
    pub fn print_ascii(
        &mut self,
        o: &mut Out<'_>,
        x: usize,
        y: u16,
        glyphs: &[Glyph],
        pens: &[Pen],
        ink: Ink,
    ) {
        self.move_to(o, x as u16, y, true);
        self.use_ink(o, ink);
        // A repeat never writes the last column: one terminal wraps at
        // once there instead of waiting for the next glyph.
        let repeatable = (self.w() - 1).saturating_sub(x).min(glyphs.len());
        if self.caps.has(Optimizations::REP) && repeatable >= MIN_REPEAT {
            print_repeating(o.bytes, glyphs, repeatable);
        } else {
            o.bytes.emit(Ascii(glyphs));
        }
        self.copy_shown(x, y, glyphs, pens);
        self.advance(x + glyphs.len(), y);
    }

    /// Write the narrow scalar glyphs `glyphs`, painted with `pens`, from
    /// column `x` of row `y`, each with the pen it needs: the terminal's
    /// when that draws it, its own otherwise, or for a blank the nearest
    /// with its look. Every pen change and glyph goes out in one write, and
    /// the model takes the stretch at once, so a row whose pen changes at
    /// every cell costs a pen change and a glyph per cell and nothing more.
    ///
    /// The terminal's pen and every pen of `pens` must fit in a word.
    pub fn print_styled(
        &mut self,
        o: &mut Out<'_>,
        x: usize,
        y: u16,
        glyphs: &[Glyph],
        pens: &[Pen],
    ) {
        debug_assert!(self.pen.is_some_and(|pen| !pen.in_table()));
        self.move_to(o, x as u16, y, true);
        let wire = std::cell::Cell::new(self.pen.unwrap_or_default());
        o.bytes.emit(Styled {
            glyphs,
            pens,
            wire: &wire,
        });
        self.pen = Some(wire.get());
        self.copy_shown(x, y, glyphs, pens);
        self.advance(x + glyphs.len(), y);
    }

    /// Write the scalar glyphs `glyphs`, with their continuations, from
    /// column `x` of row `y` with `ink`, which draws every one of them.
    pub fn print_scalars(
        &mut self,
        o: &mut Out<'_>,
        x: usize,
        y: u16,
        glyphs: &[Glyph],
        pens: &[Pen],
        ink: Ink,
    ) {
        self.move_to(o, x as u16, y, true);
        self.use_ink(o, ink);
        o.bytes.emit(Scalars(glyphs));
        self.copy_shown(x, y, glyphs, pens);
        self.advance(x + glyphs.len(), y);
    }

    /// Write one glyph, the first of `glyphs`, at column `x` of row `y` with
    /// `ink`; the rest of `glyphs` are its continuations. Returns the column
    /// after it.
    pub fn print(
        &mut self,
        o: &mut Out<'_>,
        x: usize,
        y: u16,
        glyphs: &[Glyph],
        pens: &[Pen],
        ink: Ink,
    ) -> usize {
        let glyph = glyphs[0];
        self.move_to(o, x as u16, y, true);
        self.use_ink(o, ink);
        let end = x + glyphs.len();
        self.copy_shown(x, y, glyphs, pens);
        match glyph.cluster_index() {
            None => o.bytes.emit(Scalar(glyph)),
            Some(index) => {
                o.bytes.emit(o.clusters.get(index));
                if o.clusters.uncertain(index) {
                    // The terminal may advance by another width.
                    self.cursor = Cursor::Unknown;
                    return end;
                }
            }
        }
        self.advance(end, y);
        end
    }

    /// Write `glyphs`, one narrow scalar repeated, from column `x` of row
    /// `y` with `ink`: the glyph and a `REP` for the rest. The run must end
    /// before the last column.
    pub fn repeat(
        &mut self,
        o: &mut Out<'_>,
        x: usize,
        y: u16,
        glyphs: &[Glyph],
        pens: &[Pen],
        ink: Ink,
    ) {
        debug_assert!(glyphs.len() >= 2 && glyphs[0].width() == 1);
        debug_assert!(glyphs[0].cluster_index().is_none());
        debug_assert!(x + glyphs.len() < self.w());
        self.move_to(o, x as u16, y, true);
        self.use_ink(o, ink);
        o.bytes
            .emit((Scalar(glyphs[0]), Rep::new(glyphs.len() as u16 - 1)));
        self.copy_shown(x, y, glyphs, pens);
        self.advance(x + glyphs.len(), y);
    }

    #[inline(always)]
    fn copy_shown(&mut self, x: usize, y: u16, glyphs: &[Glyph], pens: &[Pen]) {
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
        self.shown.glyphs[from..to].fill(Glyph::SPACE);
        self.shown.pens[from..to].fill(blank);
    }

    /// Erase from column `x` to the end of row `y`, leaving blanks that look
    /// like `blank`, which must be [erasable](Self::erasable).
    pub fn erase_right(&mut self, o: &mut Out<'_>, x: usize, y: u16, blank: Pen) {
        self.move_to(o, x as u16, y, false);
        self.use_erase(o, blank);
        o.bytes.emit(El::Right);
        let row = usize::from(y) * self.w();
        self.blank_shown(row + x, row + self.w(), blank);
    }

    /// Erase `n` cells from column `x` of row `y` in place, leaving blanks
    /// that look like `blank`, which must be [erasable](Self::erasable).
    pub fn erase_chars(&mut self, o: &mut Out<'_>, x: usize, y: u16, n: usize, blank: Pen) {
        self.move_to(o, x as u16, y, false);
        self.use_erase(o, blank);
        o.bytes.emit(Ech::new(n as u16));
        let i = usize::from(y) * self.w() + x;
        self.blank_shown(i, i + n, blank);
    }

    /// Erase from the start of row `y` to the end of the screen, leaving
    /// blanks that look like `blank`, which must be
    /// [erasable](Self::erasable).
    pub fn erase_below(&mut self, o: &mut Out<'_>, y: u16, blank: Pen) {
        self.move_to(o, 0, y, false);
        self.use_erase(o, blank);
        o.bytes.emit(Ed::Below);
        let from = usize::from(y) * self.w();
        let to = self.shown.glyphs.len();
        self.blank_shown(from, to, blank);
    }

    /// Erase the whole screen to default blanks.
    pub fn erase_all(&mut self, o: &mut Out<'_>) {
        self.use_erase(o, Pen::DEFAULT);
        o.bytes.emit((Cup::HOME, Ed::All));
        self.cursor = Cursor::At { x: 0, y: 0 };
        let cells = self.shown.glyphs.len();
        self.blank_shown(0, cells, Pen::DEFAULT);
    }

    /// Insert `n` default blanks at column `x` of row `y`, moving the rest
    /// of the row right; the cells pushed past the edge are lost.
    ///
    /// Column `x` and column `width - n` must each start a glyph, so no wide
    /// glyph is split.
    pub fn insert_chars(&mut self, o: &mut Out<'_>, x: usize, y: u16, n: usize) {
        self.move_to(o, x as u16, y, false);
        // Terminals give inserted cells the background, or none.
        self.use_erase(o, Pen::DEFAULT);
        o.bytes.emit(Ich::new(n as u16));
        let row = usize::from(y) * self.w();
        let (start, end) = (row + x, row + self.w());
        self.shown.glyphs.copy_within(start..end - n, start + n);
        self.shown.pens.copy_within(start..end - n, start + n);
        self.blank_shown(start, start + n, Pen::DEFAULT);
    }

    /// Delete `n` cells at column `x` of row `y`, moving the rest of the row
    /// left; default blanks come in at the edge.
    ///
    /// Columns `x` and `x + n` must each start a glyph.
    pub fn delete_chars(&mut self, o: &mut Out<'_>, x: usize, y: u16, n: usize) {
        self.move_to(o, x as u16, y, false);
        self.use_erase(o, Pen::DEFAULT);
        o.bytes.emit(Dch::new(n as u16));
        let row = usize::from(y) * self.w();
        let (start, end) = (row + x, row + self.w());
        self.shown.glyphs.copy_within(start + n..end, start);
        self.shown.pens.copy_within(start + n..end, start);
        self.blank_shown(end - n, end, Pen::DEFAULT);
    }

    /// About the bytes [`scroll`](Self::scroll) writes to move rows
    /// `top..=bottom` by `distance`.
    pub fn scroll_cost(&self, top: usize, bottom: usize, distance: isize) -> usize {
        self.scroll_plan(top, bottom, distance).0
    }

    /// The cost of the cheaper form of a scroll, and that form.
    fn scroll_plan(&self, top: usize, bottom: usize, distance: isize) -> (usize, ScrollForm) {
        let n = distance.unsigned_abs() as u16;
        let region = ScrollRegion {
            top: top as u16,
            bottom: bottom as u16,
        };
        // The region, the scroll, and the reset to the whole screen, which
        // leaves the cursor at the top, likely far from the next change: a
        // few bytes more to move from there than after a line edit.
        let by_region = region.encoded_len() + Su::new(n).map_or(0, Su::encoded_len) + 3 + 3;
        if !self.caps.has(Optimizations::IL_DL) {
            return (by_region, ScrollForm::Region);
        }
        // Lines deleted where rows leave the block and inserted where rows
        // enter it; below the block, the insert undoes what the delete
        // moved, so a block that ends at the bottom needs one edit.
        let (n, full) = (usize::from(n), bottom + 1 == usize::from(self.height));
        let below = (!full).then(|| bottom + 1 - n);
        let (delete, insert) = if distance > 0 {
            (Some(top), below)
        } else {
            (below, Some(top))
        };
        let edits = [
            delete.map(|row| LineEdit { row, insert: false }),
            insert.map(|row| LineEdit { row, insert: true }),
        ];
        let by_lines = edits
            .iter()
            .flatten()
            .map(|edit| {
                Cup::new(edit.row as u16, 0).encoded_len()
                    + Il::new(n as u16).map_or(0, Il::encoded_len)
            })
            .sum::<usize>();
        if by_lines < by_region || !self.caps.has(Optimizations::CSR | Optimizations::SU_SD) {
            (by_lines, ScrollForm::Lines(edits))
        } else {
            (by_region, ScrollForm::Region)
        }
    }

    /// Move rows `top..=bottom` up by `distance` rows, or down for a
    /// negative one; the rows it opens are default blanks.
    ///
    /// The cheaper of two forms goes out: a scroll inside a scroll region
    /// (`DECSTBM`, `SU` or `SD`, and the region reset), or, with `IL_DL`,
    /// lines deleted and inserted at the block's edges.
    pub fn scroll(&mut self, o: &mut Out<'_>, top: usize, bottom: usize, distance: isize) {
        let n = distance.unsigned_abs();
        // Opened rows take the background, or none.
        self.use_erase(o, Pen::DEFAULT);
        match self.scroll_plan(top, bottom, distance).1 {
            ScrollForm::Lines(edits) => {
                for LineEdit { row, insert } in edits.into_iter().flatten() {
                    self.move_to(o, 0, row as u16, false);
                    if insert {
                        o.bytes.emit(Il::new(n as u16));
                    } else {
                        o.bytes.emit(Dl::new(n as u16));
                    }
                    // Some terminals return the carriage; it is there already.
                    self.cursor = Cursor::At {
                        x: 0,
                        y: row as u16,
                    };
                }
            }
            ScrollForm::Region => {
                let region = ScrollRegion {
                    top: top as u16,
                    bottom: bottom as u16,
                };
                if distance > 0 {
                    o.bytes.emit((region, Su::new(n as u16), *b"\x1b[r"));
                } else {
                    o.bytes.emit((region, Sd::new(n as u16), *b"\x1b[r"));
                }
                // Setting a region homes the cursor: to the top of the
                // region on some terminals, the top of the screen on most.
                // The reset to the whole screen ends at the top either way.
                self.cursor = Cursor::At { x: 0, y: 0 };
            }
        }

        let w = self.w();
        let (moved, exposed) = if distance > 0 {
            ((top + n) * w..(bottom + 1) * w, bottom + 1 - n..bottom + 1)
        } else {
            (top * w..(bottom + 1 - n) * w, top..top + n)
        };
        let dest = if distance > 0 { top * w } else { (top + n) * w };
        self.shown.glyphs.copy_within(moved.clone(), dest);
        self.shown.pens.copy_within(moved, dest);
        self.blank_shown(exposed.start * w, exposed.end * w, Pen::DEFAULT);
    }
}

/// How a scroll goes out.
#[derive(Debug, Clone, Copy)]
enum ScrollForm {
    /// `DECSTBM`, `SU` or `SD`, and the region reset.
    Region,
    /// Lines deleted, then lines inserted.
    Lines([Option<LineEdit>; 2]),
}

/// Lines deleted or inserted at the start of a row.
#[derive(Debug, Clone, Copy)]
struct LineEdit {
    row: usize,
    insert: bool,
}

/// The shortest run of one repeated byte worth a `REP`: the byte and
/// `CSI 5 b` take five bytes, so six copies are the first saving.
pub(super) const MIN_REPEAT: usize = 6;

/// Write one-byte glyphs, each stretch of one repeated byte among the
/// first `repeatable` long enough as the byte and a `REP`, which follows it
/// directly: several terminals forget the byte after any other sequence.
#[inline]
fn print_repeating(bytes: &mut Vec<u8>, glyphs: &[Glyph], repeatable: usize) {
    let mut literal = 0;
    let mut i = 0;
    while i < repeatable {
        let g = glyphs[i];
        let n = 1 + glyphs[i + 1..repeatable]
            .iter()
            .take_while(|&&h| h == g)
            .count();
        let rep = Rep::new(n as u16 - 1).map_or(0, Rep::encoded_len);
        if n >= MIN_REPEAT && 1 + rep < n {
            bytes.emit((Ascii(&glyphs[literal..=i]), Rep::new(n as u16 - 1)));
            literal = i + n;
        }
        i += n;
    }
    bytes.emit(Ascii(&glyphs[literal..]));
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
            if !wire.draws(glyph, pen) {
                let to = if glyph == Glyph::SPACE {
                    wire.toward_blank(pen)
                } else {
                    pen
                };
                PenSgr {
                    from: Some(wire),
                    to,
                }
                .emit(w);
                wire = to;
            }
            Scalar(glyph).emit(w);
        }
        self.wire.set(wire);
    }
}

/// An OSC 8 change to `link`, or the close of the current link.
struct LinkChange<'a>(Option<&'a Arc<Link>>);

// SAFETY: delegates to `Hyperlink` or writes the fixed close.
unsafe impl Emit for LinkChange<'_> {
    #[inline]
    fn max_len(&self) -> usize {
        match self.0 {
            Some(link) => link_of(link).max_len(),
            None => HYPERLINK_RESET.len(),
        }
    }
    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        match self.0 {
            Some(link) => link_of(link).emit(w),
            None => w.bytes(HYPERLINK_RESET),
        }
    }
}

fn link_of(link: &Link) -> Hyperlink<'_> {
    Hyperlink {
        url: &link.url,
        params: &link.params,
    }
}
