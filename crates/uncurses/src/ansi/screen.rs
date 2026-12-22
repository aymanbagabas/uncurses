//! Screen, line, scroll-region, and tab-stop manipulation.
//!
//! ## Category
//!
//! This module emits CSI controls for erasing, inserting/deleting characters and
//! lines, scrolling, setting vertical and horizontal margins, and tab-stop
//! management.
//!
//! ## CSI conventions
//!
//! Counted operations use the terminal default parameter where possible: for
//! example `n <= 1` emits `ESC [ X` for ECH and `ESC [ L` for IL. Erase
//! operations use parameter `0` as the omitted default.
//!
//! ## Mode interaction
//!
//! Left/right margins are interpreted as DECSLRM when
//! [`Mode::LEFT_RIGHT_MARGIN`](crate::ansi::mode::Mode::LEFT_RIGHT_MARGIN) is
//! enabled. Top/bottom scroll margins are set by DECSTBM and affect absolute
//! cursor movement when origin mode is active.

use std::io::{self, Write};

use super::emit::{self, CSI_LEN, CSI2_LEN, CsiSelective, Emit, Sink, Writer, count_csi};

count_csi! {
    /// Erase character cells at the cursor with ECH, `ESC [ <n> X`.
    Ech = b'X';
    /// Repeat the preceding graphic character with REP, `ESC [ <n> b`.
    Rep = b'b';
    /// Insert blank characters at the cursor with ICH, `ESC [ <n> @`.
    Ich = b'@';
    /// Delete characters at the cursor with DCH, `ESC [ <n> P`.
    Dch = b'P';
    /// Insert blank columns at the cursor with DECIC, `ESC [ <n> ' }`, on
    /// every row of the scroll region.
    Decic = b'\'', b'}';
    /// Delete columns at the cursor with DECDC, `ESC [ <n> ' ~`, on every
    /// row of the scroll region.
    Decdc = b'\'', b'~';
    /// Insert blank lines at the cursor row with IL, `ESC [ <n> L`.
    Il = b'L';
    /// Delete lines at the cursor row with DL, `ESC [ <n> M`.
    Dl = b'M';
    /// Scroll the region up with SU, `ESC [ <n> S`.
    Su = b'S';
    /// Scroll the region down with SD, `ESC [ <n> T`.
    Sd = b'T';
}

/// Erase part of the cursor's line with EL, `ESC [ <p> K`.
///
/// ```rust
/// use uncurses::ansi::emit::to_vec;
/// use uncurses::ansi::screen::El;
///
/// assert_eq!(to_vec(&El::Right), b"\x1b[K");
/// assert_eq!(to_vec(&El::All), b"\x1b[2K");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum El {
    /// From the cursor to the end of the line; the default.
    #[default]
    Right = 0,
    /// From the start of the line to the cursor.
    Left = 1,
    /// The whole line.
    All = 2,
}

/// Erase part of the display with ED, `ESC [ <p> J`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Ed {
    /// From the cursor to the end of the screen; the default.
    #[default]
    Below = 0,
    /// From the start of the screen to the cursor.
    Above = 1,
    /// The whole screen.
    All = 2,
    /// The scrollback, on terminals that keep one.
    Scrollback = 3,
}

// SAFETY: `Writer::csi_selective` writes at most `CSI_LEN` bytes.
unsafe impl Emit for El {
    #[inline(always)]
    fn max_len(&self) -> usize {
        CSI_LEN
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.csi_selective(*self as u32, b'K');
    }
}

// SAFETY: `Writer::csi_selective` writes at most `CSI_LEN` bytes.
unsafe impl Emit for Ed {
    #[inline(always)]
    fn max_len(&self) -> usize {
        CSI_LEN
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.csi_selective(*self as u32, b'J');
    }
}

/// Set the top and bottom scroll margins with DECSTBM,
/// `ESC [ <top+1> ; <bottom+1> r`.
///
/// Rows are zero-based and inclusive; the screen's first and last are left
/// out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScrollRegion {
    /// Zero-based top row.
    pub top: u16,
    /// Zero-based bottom row, inclusive, or `None` for the last.
    pub bottom: Option<u16>,
}

impl ScrollRegion {
    /// The number of bytes the sequence takes.
    #[inline(always)]
    pub const fn encoded_len(self) -> usize {
        let top = emit::param_len(self.top as u32 + 1);
        match self.bottom {
            Some(_) => 4 + top + last_len(self.bottom),
            None => 3 + top,
        }
    }
}

// SAFETY: `Writer::csi_pair` writes at most `CSI2_LEN` bytes.
unsafe impl Emit for ScrollRegion {
    #[inline(always)]
    fn max_len(&self) -> usize {
        CSI2_LEN
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        let top = u32::from(self.top) + 1;
        match self.bottom {
            Some(bottom) => w.csi_pair(top, u32::from(bottom) + 1, b'r'),
            None => w.csi(top, b'r'),
        }
    }
}

/// The length of a last row or column, which is left out for the screen's.
#[inline(always)]
const fn last_len(last: Option<u16>) -> usize {
    match last {
        Some(n) => emit::decimal_len(n as u32 + 1),
        None => 0,
    }
}

/// Set the left and right margins with DECSLRM, `ESC [ <l> ; <r> s`.
///
/// Columns are zero-based and inclusive; the screen's first and last are
/// left out, though never both, since a bare `ESC [ s` saves the cursor.
/// Only a terminal with
/// [`Mode::LEFT_RIGHT_MARGIN`](crate::ansi::mode::Mode::LEFT_RIGHT_MARGIN)
/// set reads it as margins; otherwise it saves the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Margins {
    /// Zero-based left column.
    pub left: u16,
    /// Zero-based right column, inclusive, or `None` for the last.
    pub right: Option<u16>,
}

impl Margins {
    /// The number of bytes the sequence takes.
    #[inline(always)]
    pub const fn encoded_len(self) -> usize {
        let left = self.left as u32 + 1;
        match self.right {
            Some(_) => 4 + emit::param_len(left) + last_len(self.right),
            None => 3 + emit::decimal_len(left),
        }
    }
}

// SAFETY: writes `CSI` and two numbers below 100 000 with a separator and
// a final byte.
unsafe impl Emit for Margins {
    #[inline(always)]
    fn max_len(&self) -> usize {
        CSI2_LEN
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.bytes(b"\x1b[");
        let left = u32::from(self.left) + 1;
        match self.right {
            Some(right) => {
                w.param_then(left, b';');
                w.decimal_then(u32::from(right) + 1, b's');
            }
            None => w.decimal_then(left, b's'),
        }
    }
}

/// Copy a rectangle of cells, glyphs and renditions alike, with DECCRA,
/// `ESC [ <t> ; <l> ; <b> ; <r> ; ; <t'> ; <l'> $ v`, as if through a
/// buffer, so the source and target may overlap. The page parameters are
/// left out, and so is every other parameter that is its default: the
/// screen's first row and column, and its last. VT420 and up: Primary DA
/// reports `28`.
///
/// All coordinates are zero-based and the corners inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CopyRect {
    /// Zero-based top row of the source.
    pub top: u16,
    /// Zero-based left column of the source.
    pub left: u16,
    /// Zero-based bottom row of the source, inclusive, or `None` for the
    /// screen's last.
    pub bottom: Option<u16>,
    /// Zero-based right column of the source, inclusive, or `None` for the
    /// screen's last.
    pub right: Option<u16>,
    /// Zero-based row the source's top lands on.
    pub to_top: u16,
    /// Zero-based column the source's left lands on.
    pub to_left: u16,
}

impl CopyRect {
    /// The parameters, the source page left to its default.
    const fn params(self) -> Params<7> {
        Params([
            first(self.top),
            first(self.left),
            last(self.bottom),
            last(self.right),
            None,
            first(self.to_top),
            first(self.to_left),
        ])
    }

    /// The number of bytes the sequence takes.
    #[inline(always)]
    pub const fn encoded_len(self) -> usize {
        4 + self.params().encoded_len()
    }
}

// SAFETY: writes `CSI`, seven numbers below 100 000 with their separators,
// and `$v`: at most 2 + 7 * 6 + 2 bytes.
unsafe impl Emit for CopyRect {
    #[inline(always)]
    fn max_len(&self) -> usize {
        2 + 7 * 6 + 2
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.bytes(b"\x1b[");
        self.params().emit(w);
        w.bytes(b"$v");
    }
}

/// The parameters of a rectangle sequence, `None` where the terminal takes
/// its default. They go out as far as the last one given: one left off the
/// end is the default as well.
struct Params<const N: usize>([Option<u32>; N]);

impl<const N: usize> Params<N> {
    /// The bytes the parameters and their separators take.
    const fn encoded_len(&self) -> usize {
        let (mut len, mut given, mut i) = (0, 0, 0);
        while i < N {
            if let Some(n) = self.0[i] {
                len += emit::decimal_len(n);
                given = i + 1;
            }
            i += 1;
        }
        len + given.saturating_sub(1)
    }

    fn emit(&self, w: &mut Writer<'_>) {
        let given = self
            .0
            .iter()
            .rposition(Option::is_some)
            .map_or(0, |i| i + 1);
        for (i, param) in self.0[..given].iter().enumerate() {
            if i > 0 {
                w.byte(b';');
            }
            if let Some(n) = *param {
                w.decimal(n);
            }
        }
    }
}

/// A zero-based first row or column, left out at the first.
const fn first(at: u16) -> Option<u32> {
    match at {
        0 => None,
        at => Some(at as u32 + 1),
    }
}

/// A zero-based last row or column, left out at the screen's.
const fn last(at: Option<u16>) -> Option<u32> {
    match at {
        Some(at) => Some(at as u32 + 1),
        None => None,
    }
}

/// Fill a rectangle with one character, drawn with the active rendition,
/// with DECFRA, `ESC [ <c> ; <t> ; <l> ; <b> ; <r> $ x`. A corner on the
/// screen's edge is left out. VT420 and up: Primary DA reports `28`.
///
/// All coordinates are zero-based and the corners inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FillRect {
    /// The character, as its code point.
    pub glyph: u16,
    /// Zero-based top row.
    pub top: u16,
    /// Zero-based left column.
    pub left: u16,
    /// Zero-based bottom row, inclusive, or `None` for the screen's last.
    pub bottom: Option<u16>,
    /// Zero-based right column, inclusive, or `None` for the screen's last.
    pub right: Option<u16>,
}

impl FillRect {
    /// The parameters: the character, then the rectangle.
    const fn params(self) -> Params<5> {
        Params([
            Some(self.glyph as u32),
            first(self.top),
            first(self.left),
            last(self.bottom),
            last(self.right),
        ])
    }

    /// The number of bytes the sequence takes.
    #[inline(always)]
    pub const fn encoded_len(self) -> usize {
        4 + self.params().encoded_len()
    }
}

// SAFETY: writes `CSI`, five numbers below 100 000 with their separators,
// and `$x`: at most 2 + 5 * 6 + 2 bytes.
unsafe impl Emit for FillRect {
    #[inline(always)]
    fn max_len(&self) -> usize {
        2 + 5 * 6 + 2
    }
    #[inline(always)]
    fn emit(&self, w: &mut Writer<'_>) {
        w.bytes(b"\x1b[");
        self.params().emit(w);
        w.bytes(b"$x");
    }
}

emit::display_via_emit!(El, Ed, ScrollRegion, Margins, CopyRect, FillRect);

/// Erase `n` character cells at the cursor with ECH.
///
/// `n <= 1` emits `ESC [ X`; larger counts emit `ESC [ <n> X`. Erased cells are replaced with blank cells using the active rendition.
pub fn write_ech<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &Ech::new(n).unwrap_or(Ech::ONE))
}

/// Push the ECH bytes of [`write_ech`] onto the end of `buf`.
#[inline]
pub fn push_ech(buf: &mut Vec<u8>, n: u16) {
    buf.emit(Ech::new(n).unwrap_or(Ech::ONE));
}

/// Repeat the preceding printable character with REP.
///
/// `n <= 1` emits `ESC [ b`; larger counts emit `ESC [ <n> b`. Use only when the terminal supports REP and the preceding character is repeatable.
pub fn write_rep<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &Rep::new(n).unwrap_or(Rep::ONE))
}

/// Push the REP bytes of [`write_rep`] onto the end of `buf`.
#[inline]
pub fn push_rep(buf: &mut Vec<u8>, n: u16) {
    buf.emit(Rep::new(n).unwrap_or(Rep::ONE));
}

/// Insert `n` blank character cells at the cursor with ICH.
///
/// `n <= 1` emits `ESC [ @`; larger counts emit `ESC [ <n> @`. Existing cells shift right within the line.
pub fn write_ich<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &Ich::new(n).unwrap_or(Ich::ONE))
}

/// Push the ICH bytes of [`write_ich`] onto the end of `buf`.
#[inline]
pub fn push_ich(buf: &mut Vec<u8>, n: u16) {
    buf.emit(Ich::new(n).unwrap_or(Ich::ONE));
}

/// Delete `n` character cells at the cursor with DCH.
///
/// `n <= 1` emits `ESC [ P`; larger counts emit `ESC [ <n> P`. Cells to the right shift left and blanks are inserted at the right edge.
pub fn write_dch<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &Dch::new(n).unwrap_or(Dch::ONE))
}

/// Push the DCH bytes of [`write_dch`] onto the end of `buf`.
#[inline]
pub fn push_dch(buf: &mut Vec<u8>, n: u16) {
    buf.emit(Dch::new(n).unwrap_or(Dch::ONE));
}

/// Insert `n` columns at the cursor's with DECIC.
///
/// `n <= 1` emits `ESC [ ' }`; larger counts emit `ESC [ <n> ' }`. On every row of the scroll region, cells from the cursor's column to the right margin shift right and blanks fill the gap. The cursor must be inside the region, and stays where it is.
pub fn write_decic<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &Decic::new(n).unwrap_or(Decic::ONE))
}

/// Push the DECIC bytes of [`write_decic`] onto the end of `buf`.
#[inline]
pub fn push_decic(buf: &mut Vec<u8>, n: u16) {
    buf.emit(Decic::new(n).unwrap_or(Decic::ONE));
}

/// Delete `n` columns at the cursor's with DECDC.
///
/// `n <= 1` emits `ESC [ ' ~`; larger counts emit `ESC [ <n> ' ~`. On every row of the scroll region, cells to the right shift left and blanks are inserted at the right margin. The cursor must be inside the region, and stays where it is.
pub fn write_decdc<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &Decdc::new(n).unwrap_or(Decdc::ONE))
}

/// Push the DECDC bytes of [`write_decdc`] onto the end of `buf`.
#[inline]
pub fn push_decdc(buf: &mut Vec<u8>, n: u16) {
    buf.emit(Decdc::new(n).unwrap_or(Decdc::ONE));
}

/// Erase in line with EL, `ESC [ <n> K`.
///
/// `n == 0` emits `ESC [ K` (cursor through end of line), `1` erases start through cursor, and `2` erases the entire line. Other values are emitted as provided.
pub fn write_el<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &CsiSelective(n, b'K'))
}

/// Push the EL bytes of [`write_el`] onto the end of `buf`.
#[inline]
pub fn push_el(buf: &mut Vec<u8>, n: u16) {
    buf.emit(CsiSelective(n, b'K'));
}

/// Erase in display with ED, `ESC [ <n> J`.
///
/// `n == 0` emits `ESC [ J` (cursor through end of screen), `1` erases start through cursor, `2` erases the visible screen, and `3` requests scrollback/display clearing where supported.
pub fn write_ed<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &CsiSelective(n, b'J'))
}

/// Push the ED bytes of [`write_ed`] onto the end of `buf`.
#[inline]
pub fn push_ed(buf: &mut Vec<u8>, n: u16) {
    buf.emit(CsiSelective(n, b'J'));
}

/// Erase from cursor through end of line: exact bytes `ESC [ K` (`EL 0`).
pub const ERASE_LINE_RIGHT: &[u8] = b"\x1b[K";
/// Erase from start of line through cursor: exact bytes `ESC [ 1 K` (`EL 1`).
pub const ERASE_LINE_LEFT: &[u8] = b"\x1b[1K";
/// Erase the entire current line: exact bytes `ESC [ 2 K` (`EL 2`).
pub const ERASE_ENTIRE_LINE: &[u8] = b"\x1b[2K";
/// Erase from cursor through end of screen: exact bytes `ESC [ J` (`ED 0`).
pub const ERASE_SCREEN_BELOW: &[u8] = b"\x1b[J";
/// Erase from start of screen through cursor: exact bytes `ESC [ 1 J` (`ED 1`).
pub const ERASE_SCREEN_ABOVE: &[u8] = b"\x1b[1J";
/// Erase the visible screen: exact bytes `ESC [ 2 J` (`ED 2`).
pub const ERASE_ENTIRE_SCREEN: &[u8] = b"\x1b[2J";
/// Erase the display including scrollback where supported: exact bytes `ESC [ 3 J` (`ED 3`).
pub const ERASE_ENTIRE_DISPLAY: &[u8] = b"\x1b[3J";

/// Write [`ERASE_LINE_RIGHT`], `ESC [ K`, erasing from cursor through end of line.
pub fn write_erase_to_eol<W: Write>(w: &mut W) -> io::Result<()> {
    w.write_all(ERASE_LINE_RIGHT)
}

/// Push the bytes of [`write_erase_to_eol`] onto the end of `buf`.
#[inline]
pub fn push_erase_to_eol(buf: &mut Vec<u8>) {
    buf.extend_from_slice(ERASE_LINE_RIGHT);
}

/// Write [`ERASE_ENTIRE_LINE`], `ESC [ 2 K`, erasing the entire current line.
pub fn write_erase_line<W: Write>(w: &mut W) -> io::Result<()> {
    w.write_all(ERASE_ENTIRE_LINE)
}

/// Push the bytes of [`write_erase_line`] onto the end of `buf`.
#[inline]
pub fn push_erase_line(buf: &mut Vec<u8>) {
    buf.extend_from_slice(ERASE_ENTIRE_LINE);
}

/// Write [`ERASE_SCREEN_BELOW`], `ESC [ J`, erasing from cursor through end of screen.
pub fn write_erase_below<W: Write>(w: &mut W) -> io::Result<()> {
    w.write_all(ERASE_SCREEN_BELOW)
}

/// Push the bytes of [`write_erase_below`] onto the end of `buf`.
#[inline]
pub fn push_erase_below(buf: &mut Vec<u8>) {
    buf.extend_from_slice(ERASE_SCREEN_BELOW);
}

/// Write [`ERASE_ENTIRE_SCREEN`], `ESC [ 2 J`, erasing the visible screen.
pub fn write_erase_screen<W: Write>(w: &mut W) -> io::Result<()> {
    w.write_all(ERASE_ENTIRE_SCREEN)
}

/// Push the bytes of [`write_erase_screen`] onto the end of `buf`.
#[inline]
pub fn push_erase_screen(buf: &mut Vec<u8>) {
    buf.extend_from_slice(ERASE_ENTIRE_SCREEN);
}

/// Insert `n` blank lines with IL.
///
/// `n <= 1` emits `ESC [ L`; larger counts emit `ESC [ <n> L`. Lines below shift downward within the scrolling region.
pub fn write_insert_lines<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &Il::new(n).unwrap_or(Il::ONE))
}

/// Push the IL bytes of [`write_insert_lines`] onto the end of `buf`.
#[inline]
pub fn push_insert_lines(buf: &mut Vec<u8>, n: u16) {
    buf.emit(Il::new(n).unwrap_or(Il::ONE));
}

/// Delete `n` lines with DL.
///
/// `n <= 1` emits `ESC [ M`; larger counts emit `ESC [ <n> M`. Lines below shift upward within the scrolling region.
pub fn write_delete_lines<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &Dl::new(n).unwrap_or(Dl::ONE))
}

/// Push the DL bytes of [`write_delete_lines`] onto the end of `buf`.
#[inline]
pub fn push_delete_lines(buf: &mut Vec<u8>, n: u16) {
    buf.emit(Dl::new(n).unwrap_or(Dl::ONE));
}

/// Scroll up by `n` lines with SU.
///
/// `n <= 1` emits `ESC [ S`; larger counts emit `ESC [ <n> S`.
pub fn write_scroll_up<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &Su::new(n).unwrap_or(Su::ONE))
}

/// Push the SU bytes of [`write_scroll_up`] onto the end of `buf`.
#[inline]
pub fn push_scroll_up(buf: &mut Vec<u8>, n: u16) {
    buf.emit(Su::new(n).unwrap_or(Su::ONE));
}

/// Scroll down by `n` lines with SD.
///
/// `n <= 1` emits `ESC [ T`; larger counts emit `ESC [ <n> T`.
pub fn write_scroll_down<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    emit::write_to(w, &Sd::new(n).unwrap_or(Sd::ONE))
}

/// Push the SD bytes of [`write_scroll_down`] onto the end of `buf`.
#[inline]
pub fn push_scroll_down(buf: &mut Vec<u8>, n: u16) {
    buf.emit(Sd::new(n).unwrap_or(Sd::ONE));
}

/// Set top and bottom margins with DECSTBM, `ESC [ <top+1> ; <bottom+1> r`.
///
/// `top` and `bottom` are zero-based API row indices; the terminal parameters are one-based.
pub fn write_scroll_region<W: Write>(w: &mut W, top: u16, bottom: u16) -> io::Result<()> {
    let bottom = Some(bottom);
    emit::write_to(w, &ScrollRegion { top, bottom })
}

/// Push the DECSTBM bytes of [`write_scroll_region`] onto the end of `buf`.
#[inline]
pub fn push_scroll_region(buf: &mut Vec<u8>, top: u16, bottom: u16) {
    let bottom = Some(bottom);
    buf.emit(ScrollRegion { top, bottom });
}

/// Reset top/bottom margins to the full screen with exact bytes `ESC [ r`.
pub fn write_reset_scroll_region<W: Write>(w: &mut W) -> io::Result<()> {
    w.write_all(b"\x1b[r")
}

/// Push the bytes of [`write_reset_scroll_region`] onto the end of `buf`.
#[inline]
pub fn push_reset_scroll_region(buf: &mut Vec<u8>) {
    buf.extend_from_slice(b"\x1b[r");
}

/// Set left and right margins with DECSLRM, `ESC [ <left> ; <right> s`.
///
/// Arguments are emitted as one-based terminal parameters where `0` means omitted/default. When both are `0`, this emits `ESC [ s`, the same byte sequence as the alternate save-cursor form outside DECSLRM context.
pub fn write_set_left_right_margins<W: Write>(w: &mut W, left: u16, right: u16) -> io::Result<()> {
    match (left, right) {
        (0, 0) => w.write_all(b"\x1b[s"),
        (l, 0) => write!(w, "\x1b[{l}s"),
        (0, r) => write!(w, "\x1b[;{r}s"),
        (l, r) => write!(w, "\x1b[{l};{r}s"),
    }
}

/// Set tab stops every eight columns: exact bytes `ESC [ ? 5 W` (DECST8C).
pub const SET_TAB_EVERY_8_COLUMNS: &[u8] = b"\x1b[?5W";

/// Set a horizontal tab stop at the current column: exact bytes `ESC H` (HTS 7-bit form).
pub const HORIZONTAL_TAB_SET: &[u8] = b"\x1bH";

/// Write [`HORIZONTAL_TAB_SET`], `ESC H`, to set a tab stop at the current cursor column.
pub fn write_hts<W: Write>(w: &mut W) -> io::Result<()> {
    w.write_all(HORIZONTAL_TAB_SET)
}

/// Clear tab stops with TBC, `ESC [ <n> g`.
///
/// `n == 0` emits `ESC [ g` and clears the current-column tab stop. `n == 3` clears all tab stops; other values are emitted as provided.
pub fn write_tbc<W: Write>(w: &mut W, n: u16) -> io::Result<()> {
    match n {
        0 => w.write_all(b"\x1b[g"),
        _ => write!(w, "\x1b[{n}g"),
    }
}

/// Reset tab stops to one every eight columns without DECST8C.
///
/// Clears every existing stop with TBC and re-establishes one at each
/// eighth column through `width` using HTS. The cursor is parked at
/// column zero with CR before and after, and nothing is printed, so the
/// visible row is left untouched. This is the portable fallback for
/// terminals that do not implement [`SET_TAB_EVERY_8_COLUMNS`].
///
/// `width` is the managed width in cells; a `width` of eight or fewer
/// only clears stops, since the first default stop already lies at or
/// past the right edge.
pub fn write_reset_tab_stops_every_8<W: Write>(w: &mut W, width: u16) -> io::Result<()> {
    // Snap to a known reference column before clearing stops.
    w.write_all(b"\r")?;
    write_tbc(w, 3)?;
    let mut moved = false;
    for _ in (8..width).step_by(8) {
        super::cursor::write_cuf(w, 8)?;
        write_hts(w)?;
        moved = true;
    }
    // Return to column zero so the inline cursor is left where it started.
    if moved {
        w.write_all(b"\r")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rectangles_and_margins_leave_out_what_is_the_default() {
        let rows = CopyRect {
            top: 0,
            left: 0,
            bottom: Some(3),
            right: None,
            to_top: 8,
            to_left: 0,
        };
        let part = CopyRect {
            top: 4,
            left: 10,
            bottom: None,
            right: Some(39),
            to_top: 0,
            to_left: 20,
        };
        // Nothing goes past the last parameter that is not the default.
        let up = CopyRect {
            top: 2,
            left: 0,
            bottom: None,
            right: None,
            to_top: 0,
            to_left: 0,
        };
        for (copy, bytes) in [
            (rows, "\x1b[;;4;;;9$v"),
            (part, "\x1b[5;11;;40;;;21$v"),
            (up, "\x1b[3$v"),
        ] {
            assert_eq!(copy.to_string(), bytes);
            assert_eq!(copy.encoded_len(), bytes.len());
        }
        let fill = |top, left, bottom, right| FillRect {
            glyph: 65,
            top,
            left,
            bottom,
            right,
        };
        for (fill, bytes) in [
            (fill(0, 0, None, None), "\x1b[65$x"),
            (fill(0, 4, None, None), "\x1b[65;;5$x"),
            (fill(2, 0, Some(5), Some(7)), "\x1b[65;3;;6;8$x"),
        ] {
            assert_eq!(fill.to_string(), bytes);
            assert_eq!(fill.encoded_len(), bytes.len());
        }
        for (left, right, bytes) in [
            (0, Some(9), "\x1b[;10s"),
            (0, None, "\x1b[1s"),
            (10, None, "\x1b[11s"),
            (10, Some(39), "\x1b[11;40s"),
        ] {
            let margins = Margins { left, right };
            assert_eq!(margins.to_string(), bytes);
            assert_eq!(margins.encoded_len(), bytes.len());
        }
        for (top, bottom, bytes) in [
            (0, Some(9), "\x1b[;10r"),
            (4, None, "\x1b[5r"),
            (4, Some(9), "\x1b[5;10r"),
            (0, None, "\x1b[r"),
        ] {
            assert_eq!(ScrollRegion { top, bottom }.to_string(), bytes);
        }
    }

    #[test]
    fn test_erase_to_eol() {
        let mut buf = Vec::new();
        write_erase_to_eol(&mut buf).unwrap();
        assert_eq!(buf, b"\x1b[K");
    }

    #[test]
    fn test_scroll_region() {
        let mut buf = Vec::new();
        write_scroll_region(&mut buf, 5, 20).unwrap();
        assert_eq!(buf, b"\x1b[6;21r");
    }

    #[test]
    fn test_el_variants() {
        let mut buf = Vec::new();
        write_el(&mut buf, 0).unwrap();
        write_el(&mut buf, 1).unwrap();
        write_el(&mut buf, 2).unwrap();
        assert_eq!(buf, b"\x1b[K\x1b[1K\x1b[2K");
    }

    #[test]
    fn test_ed_variants() {
        let mut buf = Vec::new();
        write_ed(&mut buf, 0).unwrap();
        write_ed(&mut buf, 1).unwrap();
        write_ed(&mut buf, 2).unwrap();
        write_ed(&mut buf, 3).unwrap();
        assert_eq!(buf, b"\x1b[J\x1b[1J\x1b[2J\x1b[3J");
    }

    #[test]
    fn test_reset_tab_stops_every_8_clears_then_sets() {
        let mut buf = Vec::new();
        write_reset_tab_stops_every_8(&mut buf, 20).unwrap();
        // CR, TBC clear-all, then CUF 8 + HTS for columns 8 and 16, then CR.
        assert_eq!(buf, b"\r\x1b[3g\x1b[8C\x1bH\x1b[8C\x1bH\r");
    }

    #[test]
    fn test_reset_tab_stops_every_8_narrow_only_clears() {
        // Width 8 or less has no interior stop, so nothing moves the cursor
        // and only the clear is emitted (no trailing CR).
        let mut buf = Vec::new();
        write_reset_tab_stops_every_8(&mut buf, 8).unwrap();
        assert_eq!(buf, b"\r\x1b[3g");
    }

    #[test]
    fn test_decslrm() {
        let mut buf = Vec::new();
        write_set_left_right_margins(&mut buf, 5, 70).unwrap();
        assert_eq!(buf, b"\x1b[5;70s");
    }

    #[test]
    fn test_tab_stops() {
        let mut buf = Vec::new();
        write_hts(&mut buf).unwrap();
        write_tbc(&mut buf, 0).unwrap();
        write_tbc(&mut buf, 3).unwrap();
        assert_eq!(buf, b"\x1bH\x1b[g\x1b[3g");
    }

    #[test]
    fn columns_are_inserted_and_deleted() {
        for (n, insert, delete) in [(1, "\x1b['}", "\x1b['~"), (12, "\x1b[12'}", "\x1b[12'~")] {
            let (decic, decdc) = (Decic::new(n).unwrap(), Decdc::new(n).unwrap());
            assert_eq!(
                (decic.to_string(), decdc.to_string()),
                (insert.into(), delete.into())
            );
            assert_eq!(
                (decic.encoded_len(), decdc.encoded_len()),
                (insert.len(), delete.len())
            );
        }
    }

    #[test]
    fn push_matches_write() {
        type Write1 = fn(&mut Vec<u8>, u16) -> io::Result<()>;
        type Push1 = fn(&mut Vec<u8>, u16);
        let one: [(&str, Write1, Push1); 12] = [
            ("ech", write_ech, push_ech),
            ("el", write_el, push_el),
            ("ed", write_ed, push_ed),
            ("ich", write_ich, push_ich),
            ("dch", write_dch, push_dch),
            ("decic", write_decic, push_decic),
            ("decdc", write_decdc, push_decdc),
            ("rep", write_rep, push_rep),
            ("insert_lines", write_insert_lines, push_insert_lines),
            ("delete_lines", write_delete_lines, push_delete_lines),
            ("scroll_up", write_scroll_up, push_scroll_up),
            ("scroll_down", write_scroll_down, push_scroll_down),
        ];
        let values = [0, 1, 2, 9, 10, 99, 999, u16::MAX - 1];
        for (name, write, push) in one {
            for n in values {
                let (mut want, mut got) = (Vec::new(), Vec::new());
                write(&mut want, n).unwrap();
                push(&mut got, n);
                assert_eq!(got, want, "{name}({n})");
            }
        }
        type Write2 = fn(&mut Vec<u8>, u16, u16) -> io::Result<()>;
        type Push2 = fn(&mut Vec<u8>, u16, u16);
        let two: [(&str, Write2, Push2); 1] =
            [("scroll_region", write_scroll_region, push_scroll_region)];
        for (name, write, push) in two {
            for a in values {
                for b in values {
                    let (mut want, mut got) = (Vec::new(), Vec::new());
                    write(&mut want, a, b).unwrap();
                    push(&mut got, a, b);
                    assert_eq!(got, want, "{name}({a}, {b})");
                }
            }
        }
        type Write0 = fn(&mut Vec<u8>) -> io::Result<()>;
        type Push0 = fn(&mut Vec<u8>);
        let zero: [(&str, Write0, Push0); 5] = [
            ("erase_to_eol", write_erase_to_eol, push_erase_to_eol),
            ("erase_line", write_erase_line, push_erase_line),
            ("erase_below", write_erase_below, push_erase_below),
            ("erase_screen", write_erase_screen, push_erase_screen),
            (
                "reset_scroll_region",
                write_reset_scroll_region,
                push_reset_scroll_region,
            ),
        ];
        for (name, write, push) in zero {
            let (mut want, mut got) = (Vec::new(), Vec::new());
            write(&mut want).unwrap();
            push(&mut got);
            assert_eq!(got, want, "{name}");
        }
    }
}
