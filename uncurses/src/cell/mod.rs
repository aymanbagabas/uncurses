//! Terminal cell values and grapheme segmentation.
//!
//! This module defines [`Cell`], the value stored by buffers and surfaces.
//! A cell combines grapheme content, visual style, and the number of
//! terminal columns the content occupies.
//!
//! ## Cell value type
//!
//! A [`Cell`] stores three pieces of state:
//!
//! - `content`: the grapheme cluster to display. Continuation cells have no
//!   content of their own.
//! - Presentation: visual colors, attributes, underline data, and a shared
//!   hyperlink. [`Cell::style`] returns visual fields as a copyable [`Style`].
//!   [`Cell::link`] borrows the separate hyperlink handle.
//! - `width`: the cell's column footprint, returned by [`Cell::width`].
//!
//! Width also encodes the cell's structural role. A width of `1` or more
//! marks a primary cell that owns that many columns. A width of `0` marks a
//! continuation placeholder, whose column is owned by the primary to its
//! left.
//!
//! ## Construction
//!
//! Construct a cell with [`Cell::new`], passing its content and width.
//! Use [`Cell::with_style`] and [`Cell::with_link`] to set its presentation.
//! Measure the width with
//! [`WidthMode::grapheme_width`](crate::text::WidthMode::grapheme_width)
//! rather than assuming it. Use [`Style::EMPTY`] for the default style.
//! Use [`Cell::set_style`] to change the style of an existing cell.
//!
//! [`Cell::CONTINUATION`] is the placeholder that stands in the columns
//! after a multi-column grapheme. Most callers never write one; writing a
//! multi-column cell through
//! [`Buffer::set`](crate::buffer::Buffer::set) or
//! [`SurfaceMut::set_cell`](crate::buffer::SurfaceMut::set_cell) creates the
//! placeholders automatically.
//!
//! ```rust,ignore
//! use uncurses::cell::Cell;
//!
//! let a = Cell::new("a", 1);
//! assert_eq!(a.width(), 1);
//!
//! let wide = Cell::new("中", 2);
//! assert_eq!(wide.width(), 2);
//! ```
//!
//! ## Multi-column cells
//!
//! A grapheme wider than one column occupies that many adjacent grid
//! columns. The leftmost column stores the primary and every column after it
//! stores a continuation placeholder:
//!
//! ```text
//! col:    0       1       2
//!       ┌───────┬───────┬───┐
//! row 0 │ 中    │ cont. │ A │
//!       └───────┴───────┴───┘
//!         width=2 width=0 width=1
//! ```
//!
//! Most graphemes are one or two columns wide. A cell may be wider: under
//! [`WidthMode::Wc`](crate::text::WidthMode::Wc) a joined emoji sequence
//! measures the sum of its code points, so a four-person family emoji is
//! eight columns and owns seven continuations.
//!
//! Continuations preserve the one-`Cell`-per-column layout for wide
//! graphemes. [`Cell::is_blank`] identifies a cell that claims one column
//! and draws a space, regardless of style. A continuation claims zero
//! columns, so it returns `false`.

use std::sync::Arc;

use compact_str::CompactString;

use crate::color::Color;
use crate::region::Placement;
use crate::style::{AttrFlags, Link, Style, UnderlineStyle};

/// Optional cell data that most cells do not carry.
///
/// Keeping it behind one shared pointer keeps [`Cell`] small, and lets a
/// cell without a hyperlink or a placement compare with one pointer check.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Extra {
    pub(crate) link: Option<Arc<Link>>,
    pub(crate) placement: Option<Placement>,
}

/// Return the extra data of a cell that holds only `link`.
///
/// A painter sets one link handle on each cell of a run. The cells share
/// the last allocation for that handle, so the run allocates once.
fn link_extra(link: Arc<Link>) -> Arc<Extra> {
    thread_local! {
        static LAST: std::cell::RefCell<Option<Arc<Extra>>> =
            const { std::cell::RefCell::new(None) };
    }
    LAST.with_borrow_mut(|last| {
        if let Some(extra) = last.as_ref().filter(|extra| {
            extra.placement.is_none()
                && extra
                    .link
                    .as_ref()
                    .is_some_and(|last| Arc::ptr_eq(last, &link))
        }) {
            return extra.clone();
        }
        let extra = Arc::new(Extra {
            link: Some(link),
            placement: None,
        });
        *last = Some(extra.clone());
        extra
    })
}

/// A single terminal-grid cell.
///
/// `Cell` is the value stored in buffers and surfaces. It contains the
/// grapheme content for a column, the style applied to that content, and the
/// number of columns the content occupies.
///
/// Use [`Cell::new`] for construction and [`Cell::BLANK`] for an empty
/// styled-as-default space. Continuations are normally produced by the
/// surface write path rather than by application code.
#[derive(Debug)]
pub struct Cell {
    /// The grapheme cluster content. Empty string for a continuation
    /// placeholder.
    pub(crate) content: CompactString,
    pub(crate) fg: Option<Color>,
    pub(crate) bg: Option<Color>,
    pub(crate) underline_color: Option<Color>,
    pub(crate) attrs: AttrFlags,
    pub(crate) underline: UnderlineStyle,
    /// The hyperlink and the region placement, when the cell has either.
    pub(crate) extra: Option<Arc<Extra>>,
    /// Column footprint. `0` marks a continuation placeholder; `1` or more
    /// marks a primary owning that many columns.
    pub(crate) width: u8,
}

impl PartialEq for Cell {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width && self.content == other.content && self.same_style(other)
    }
}

impl Clone for Cell {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            content: self.content.clone(),
            fg: self.fg,
            bg: self.bg,
            underline_color: self.underline_color,
            attrs: self.attrs,
            underline: self.underline,
            extra: self.extra.clone(),
            width: self.width,
        }
    }

    #[inline]
    fn clone_from(&mut self, source: &Self) {
        self.content.clone_from(&source.content);
        self.copy_style_from(source);
        self.width = source.width;
    }
}

impl Eq for Cell {}

impl Default for Cell {
    fn default() -> Self {
        Self::BLANK
    }
}

impl Cell {
    /// A blank one-column cell with default style.
    ///
    /// The blank cell stores a single space (`" "`), uses [`Style::EMPTY`],
    /// and has width `1`.
    ///
    /// # Returns
    ///
    /// This is a constant value, so use it directly wherever a default blank
    /// cell is needed.
    ///
    /// # Panics
    ///
    /// Never panics.
    ///
    /// # Usage notes
    ///
    /// Clearing and newly allocated buffers use `BLANK`. Clone it when an
    /// owned value is required.
    pub const BLANK: Cell = Cell {
        content: CompactString::const_new(" "),
        fg: None,
        bg: None,
        underline_color: None,
        attrs: AttrFlags::empty(),
        underline: UnderlineStyle::None,
        extra: None,
        width: 1,
    };

    /// A continuation placeholder with default style.
    ///
    /// The placeholder stores no content, uses [`Style::EMPTY`], and has
    /// width `0`. [`Cell::is_continuation`] reports `true` for it.
    ///
    /// # Returns
    ///
    /// This is a constant value, so use it directly wherever a continuation
    /// is needed.
    ///
    /// # Panics
    ///
    /// Never panics.
    ///
    /// # Usage notes
    ///
    /// A wide cell is followed by [`width`](Cell::width) `- 1` of these, one
    /// for every column the cell owns beyond its first. The surface write
    /// path lays them down; application code needs them only when it builds
    /// a row by hand.
    ///
    /// Under background color erase a continuation carries the style of the
    /// cell that owns it, so clone the constant and give it that style
    /// rather than leaving it default.
    pub const CONTINUATION: Cell = Cell {
        content: CompactString::const_new(""),
        fg: None,
        bg: None,
        underline_color: None,
        attrs: AttrFlags::empty(),
        underline: UnderlineStyle::None,
        extra: None,
        width: 0,
    };

    /// Create a cell with `content` and `width` terminal columns.
    ///
    /// The cell starts with the default visual style and no hyperlink.
    /// Use [`Self::with_style`] and [`Self::with_link`] to set its presentation.
    ///
    /// # Parameters
    ///
    /// - `content`: grapheme content to store in the cell.
    /// - `width`: number of terminal columns the content occupies. Width `0`
    ///   makes a continuation placeholder whatever the content, so use
    ///   [`Cell::CONTINUATION`] when that is what you mean.
    ///
    /// # Returns
    ///
    /// A cell with the given content and width.
    ///
    /// # Panics
    ///
    /// Never panics.
    ///
    /// # Usage notes
    ///
    /// This constructor does not validate that `width` matches the display
    /// width of `content`; the caller chooses the measurement policy. Use
    /// [`WidthMode::grapheme_width`](crate::text::WidthMode::grapheme_width)
    /// to measure, so the stored width matches what the terminal advances.
    ///
    /// When a cell wider than one column is written through the
    /// buffer/surface write path, the `width - 1` slots to its right are
    /// filled with continuation placeholders automatically. If there is no
    /// room for them at the row's right edge,
    /// [`Buffer::set`](crate::buffer::Buffer::set) stores a blank instead of
    /// part of a grapheme.
    #[inline]
    pub fn new(content: impl Into<CompactString>, width: u8) -> Self {
        Cell {
            content: content.into(),
            width,
            ..Self::BLANK
        }
    }

    /// Set the visual style and return the cell.
    ///
    /// The cell keeps its hyperlink, content, and width.
    #[inline]
    pub fn with_style(mut self, style: impl Into<Style>) -> Self {
        self.set_style(style);
        self
    }

    /// Attach an owned or shared hyperlink and return the cell.
    ///
    /// An empty URL clears the link. The cell keeps its visual style,
    /// content, and width.
    #[inline]
    pub fn with_link(mut self, link: impl Into<Arc<Link>>) -> Self {
        self.set_link(Some(link.into()));
        self
    }

    /// Test whether this cell occupies more than one column.
    ///
    /// # Returns
    ///
    /// `true` when [`Cell::width`] is `2` or more.
    ///
    /// # Panics
    ///
    /// Never panics.
    ///
    /// # Usage notes
    ///
    /// Width alone decides the answer, because width alone decides how many
    /// columns the cell takes. A cell that stores no content still owns the
    /// columns its width names, and the blank drawn in its place covers all
    /// of them.
    ///
    /// In a well-formed surface, such a cell is followed immediately by
    /// `width - 1` continuation placeholders.
    #[inline]
    pub fn is_wide(&self) -> bool {
        self.width > 1
    }

    /// Test whether this is a continuation placeholder.
    ///
    /// # Returns
    ///
    /// `true` when [`Cell::width`] is `0`.
    ///
    /// # Panics
    ///
    /// Never panics.
    ///
    /// # Usage notes
    ///
    /// Width alone decides, as it does for [`Cell::is_wide`]: a cell that
    /// claims no column has none to draw in, so whatever it stores is never
    /// reached. Width `0`, `1`, and `2` or more partition every cell into a
    /// continuation, a narrow cell, and a wide one.
    #[inline]
    pub fn is_continuation(&self) -> bool {
        self.width == 0
    }

    /// Test whether this cell is a single blank column.
    ///
    /// # Returns
    ///
    /// `true` when the cell claims one column and draws a space in it, which
    /// is the shape of [`Cell::BLANK`].
    ///
    /// # Panics
    ///
    /// Never panics.
    ///
    /// # Usage notes
    ///
    /// Style is not considered. A styled space is still blank, because this
    /// method answers what the cell occupies rather than how it is painted.
    ///
    /// Width is considered, so the answer stays about one column. A
    /// continuation claims none, and a cell claiming several stands for a
    /// span rather than a single blank; each is something other than a blank
    /// column, and each reports `false`.
    ///
    /// A cell that claims its one column while storing nothing draws a space
    /// there, the same as [`Cell::BLANK`], and answers the same way. The
    /// question is what reaches the column, so two cells that put the same
    /// thing in it give one answer.
    pub fn is_blank(&self) -> bool {
        self.width == 1 && (self.content == " " || self.content.is_empty())
    }

    /// The bytes that draw this cell.
    ///
    /// A cell storing no content still owns the columns its width names, so
    /// it draws as a blank in every one of them. Writing the content alone
    /// would close a gap the grid is holding open, and put everything after
    /// it on the row a column short for each one skipped.
    ///
    /// Call this only on a cell that is not a continuation; a continuation
    /// draws nothing at all, and its caller returns before reaching here.
    pub(crate) fn draw_bytes(&self) -> &[u8] {
        /// Enough spaces to stand in for any width a cell can claim.
        const BLANKS: [u8; u8::MAX as usize] = [b' '; u8::MAX as usize];

        if self.content.is_empty() {
            &BLANKS[..self.width as usize]
        } else {
            self.content.as_bytes()
        }
    }

    /// Return the cell's grapheme-cluster content.
    ///
    /// # Returns
    ///
    /// The stored content as `&str`. Continuation cells return an empty
    /// string.
    ///
    /// # Panics
    ///
    /// Never panics.
    ///
    /// # Usage notes
    ///
    /// This returns the stored content exactly; it does not derive or append
    /// the neighboring continuations for multi-column cells.
    #[inline]
    pub fn content(&self) -> &str {
        self.content.as_str()
    }

    /// Column footprint of this cell on the grid.
    ///
    /// # Returns
    ///
    /// The number of terminal columns owned by this cell: `0` for a
    /// continuation placeholder, otherwise the width passed to
    /// [`Cell::new`].
    ///
    /// # Panics
    ///
    /// Never panics.
    ///
    /// # Usage notes
    ///
    /// Row walkers generally advance by `cell.width().max(1)` after handling
    /// continuations, so they make progress even when encountering a
    /// continuation placeholder.
    #[inline]
    pub fn width(&self) -> u8 {
        self.width
    }

    /// Return the visual style as an owned value.
    ///
    /// The returned value contains the visual fields. Use [`Self::link`] for the hyperlink.
    /// Changes to the returned style take effect after [`Self::set_style`].
    #[inline]
    pub fn style(&self) -> Style {
        Style {
            fg: self.fg,
            bg: self.bg,
            underline_color: self.underline_color,
            attrs: self.attrs,
            underline: self.underline,
        }
    }

    /// Replace the visual style without changing content or width.
    ///
    /// The cell keeps its hyperlink.
    #[inline]
    pub fn set_style(&mut self, style: impl Into<Style>) {
        let style = style.into();
        self.fg = style.fg;
        self.bg = style.bg;
        self.underline_color = style.underline_color;
        self.attrs = style.attrs;
        self.underline = style.underline;
    }

    /// Borrow the shared OSC 8 hyperlink handle.
    pub fn link(&self) -> Option<&Arc<Link>> {
        self.extra.as_ref().and_then(|extra| extra.link.as_ref())
    }

    /// Set the OSC 8 hyperlink by moving its shared handle.
    ///
    /// `None` or a link with an empty URL clears the current hyperlink.
    /// The cell keeps its visual style, content, and width.
    #[inline]
    pub fn set_link(&mut self, link: Option<Arc<Link>>) {
        let link = link.filter(|link| !link.url.is_empty());
        if self.link().map(Arc::as_ptr) == link.as_ref().map(Arc::as_ptr) {
            return;
        }
        if self.has_placement() {
            self.update_extra(|extra| extra.link = link);
        } else {
            self.extra = link.map(link_extra);
        }
    }

    /// Borrow the region placement that covers this cell.
    ///
    /// Use [`SurfaceMut::place`](crate::buffer::SurfaceMut::place) to cover
    /// cells with a region.
    pub fn placement(&self) -> Option<&Placement> {
        self.extra
            .as_ref()
            .and_then(|extra| extra.placement.as_ref())
    }

    #[inline]
    pub(crate) fn has_placement(&self) -> bool {
        self.extra
            .as_ref()
            .is_some_and(|extra| extra.placement.is_some())
    }

    pub(crate) fn set_placement(&mut self, placement: Option<Placement>) {
        self.update_extra(|extra| extra.placement = placement);
    }

    fn update_extra(&mut self, update: impl FnOnce(&mut Extra)) {
        let mut extra = self
            .extra
            .take()
            .map(Arc::unwrap_or_clone)
            .unwrap_or_default();
        update(&mut extra);
        self.extra = (extra != Extra::default()).then(|| Arc::new(extra));
    }

    #[inline]
    pub(crate) fn copy_style_from(&mut self, source: &Self) {
        self.fg = source.fg;
        self.bg = source.bg;
        self.underline_color = source.underline_color;
        self.attrs = source.attrs;
        self.underline = source.underline;
        self.extra.clone_from(&source.extra);
    }

    #[inline]
    pub(crate) fn same_style(&self, other: &Self) -> bool {
        self.fg == other.fg
            && self.bg == other.bg
            && self.underline_color == other.underline_color
            && self.attrs == other.attrs
            && self.underline == other.underline
            && self.extra == other.extra
    }

    #[inline]
    pub(crate) fn matches_style(&self, style: &Style, link: Option<&Arc<Link>>) -> bool {
        self.fg == style.fg
            && self.bg == style.bg
            && self.underline_color == style.underline_color
            && self.attrs == style.attrs
            && self.underline == style.underline
            && match &self.extra {
                None => link.is_none(),
                Some(extra) => extra.placement.is_none() && extra.link.as_ref() == link,
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_blank_cell() {
        let c = Cell::BLANK;
        assert_eq!(c.width(), 1);
        assert!(c.is_blank());
        assert!(c.style().is_empty());
    }

    #[test]
    fn test_narrow_cell() {
        let c = Cell::new("A", 1);
        assert_eq!(c.content(), "A");
        assert!(!c.is_wide());
        assert_eq!(c.width(), 1);
        assert_eq!(c.style(), Style::EMPTY);
        assert!(c.link().is_none());
    }

    #[test]
    fn test_wide_cell() {
        let c = Cell::new("中", 2);
        assert_eq!(c.content(), "中");
        assert!(c.is_wide());
        assert_eq!(c.width(), 2);
    }

    #[test]
    fn test_continuation_cell() {
        let c = Cell::CONTINUATION;
        assert!(c.is_continuation());
        assert_eq!(c.width(), 0);
        assert!(!c.is_blank());
    }

    /// `is_blank` answers for one blank column, so width decides as much as
    /// content does.
    ///
    /// Reading it as "holds nothing to draw" put a continuation and a blank
    /// in the same class, though one claims no column and the other claims
    /// exactly one. A caller scanning a row for the columns it can drop then
    /// had to re-check the width every time to tell them apart.
    #[test]
    fn only_a_cell_drawing_one_blank_column_is_blank() {
        assert!(Cell::new(" ", 1).is_blank());
        // Storing nothing in one column still draws a space there, which is
        // what `draw_bytes` puts on the screen.
        let empty = Cell::new("", 1);
        assert_eq!(empty.draw_bytes(), b" ");
        assert!(empty.is_blank());
        // Style rides along; it says how the column is painted, not what it
        // holds.
        assert!(
            {
                let mut styled_cell = Cell::BLANK;
                styled_cell.set_style(Style::default().bold());
                styled_cell
            }
            .is_blank()
        );

        // A span of blank columns is not one blank column.
        assert!(!Cell::new(" ", 2).is_blank());
        assert!(!Cell::new("", 2).is_blank());
        assert!(!Cell::new("x", 1).is_blank());
    }

    #[test]
    fn the_continuation_constant_matches_one_built_by_hand() {
        // Rows built before the constant existed pass `Cell::new("", 0)`,
        // and `PartialEq` weighs content, width, and style. A constant that
        // differed in any of the three would compare unequal and make the
        // renderer redraw a column that did not change.
        assert_eq!(Cell::CONTINUATION, Cell::new("", 0));
    }

    #[test]
    fn a_cell_may_own_more_than_two_columns() {
        // Under `WidthMode::Wc` a joined emoji sequence measures the sum of
        // its code points, so the grid must be able to credit one cell with
        // more columns than a CJK ideograph takes.
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}";
        let c = Cell::new(family, 8);
        assert_eq!(c.width(), 8);
        assert!(c.is_wide());
        assert!(!c.is_continuation());
    }

    #[test]
    fn width_alone_decides_the_structural_role() {
        // Width `0`, `1`, and `2` or more partition every cell into a
        // continuation, a narrow cell, and a wide one. Content never enters
        // into it: a cell that claims no column has none to draw in, and one
        // that stores nothing still owns every column it claims.
        assert!(Cell::new("a", 0).is_continuation());
        assert!(Cell::new("", 2).is_wide());
        assert!(Cell::new("\u{1f469}", 2).is_wide());
    }

    #[test]
    fn a_cell_claiming_no_column_is_a_continuation_whatever_it_stores() {
        // `grapheme_width` measures a lone combining mark as zero, and
        // `Cell::new`'s own advice is to measure with it, so a cell holding
        // content at width zero is one step from the documented path. It
        // claims no column, so the grid treats it as the placeholder it
        // structurally is and the surface declines to plant it loose.
        use crate::buffer::{Buffer, Surface, SurfaceMut};
        use crate::text::Encode;

        let mut buf = Buffer::new(3, 1);
        buf.set_cell((0, 0).into(), &Cell::new("A", 1));
        buf.set_cell((1, 0).into(), &Cell::new("\u{301}", 0));
        buf.set_cell((2, 0).into(), &Cell::new("B", 1));

        assert!(Cell::new("\u{301}", 0).is_continuation());
        assert_eq!(
            buf.cell((1, 0).into()).unwrap().content(),
            " ",
            "a loose continuation is declined, leaving the blank"
        );
        assert_eq!(buf.display().to_string(), "A B");
    }

    #[test]
    fn test_cell_with_style() {
        let style = Style::new()
            .bold()
            .fg(Color::Green)
            .bg(Color::Blue)
            .underline_color(Color::Red)
            .underline_style(UnderlineStyle::Curly);
        let shared = crate::style::test_link("https://example.test", "id=builders");
        let styled_first = Cell::new("中", 2)
            .with_style(style)
            .with_link(shared.clone());
        let linked_first = Cell::new("中", 2)
            .with_link(shared.clone())
            .with_style(style);
        assert_eq!(styled_first, linked_first);
        assert_eq!(styled_first.style(), style);
        assert_eq!((styled_first.content(), styled_first.width()), ("中", 2));
        assert!(Arc::ptr_eq(styled_first.link().unwrap(), &shared));
        assert!(Arc::ptr_eq(linked_first.link().unwrap(), &shared));
        let owned_link = Cell::new("中", 2)
            .with_style(style)
            .with_link(shared.as_ref().clone());
        assert_eq!(owned_link, styled_first);
    }

    #[test]
    fn style_roundtrip_preserves_all_fields() {
        for underline in [
            UnderlineStyle::None,
            UnderlineStyle::Single,
            UnderlineStyle::Double,
            UnderlineStyle::Curly,
            UnderlineStyle::Dotted,
            UnderlineStyle::Dashed,
        ] {
            let style = Style::new()
                .fg(Color::Rgb(12, 34, 56))
                .bg(Color::Indexed(200))
                .underline_color(Color::BrightCyan)
                .underline_style(underline)
                .attrs(AttrFlags::from_bits_retain(u16::MAX));
            let mut cell = Cell::new("中", 2).with_style(style);
            assert!(cell.link().is_none());
            cell.set_link(Some(Arc::new(Link {
                url: "https://example.test/flat".into(),
                params: "id=roundtrip".into(),
            })));
            assert_eq!(cell.style(), style);
            assert_eq!(cell.fg, style.fg);
            assert_eq!(cell.bg, style.bg);
            assert_eq!(cell.underline_color, style.underline_color);
            assert_eq!(cell.underline, underline);
            assert_eq!(cell.attrs.bits(), u16::MAX);

            let mut changed = cell.style();
            changed.bg = None;
            let mut copy = cell.clone();
            copy.set_style(changed);
            assert_ne!(cell.style(), copy.style());
            assert_eq!(cell.style(), style);
            copy.set_style(Style::EMPTY);
            assert_eq!(copy.style(), Style::EMPTY);
            assert!(Arc::ptr_eq(copy.link().unwrap(), cell.link().unwrap()));
            copy.set_link(None);
            assert!(copy.link().is_none());
            assert_eq!((copy.content(), copy.width()), ("中", 2));
        }

        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<Cell>(), 48);
    }

    #[test]
    fn style_copies_and_long_text_clones_share_the_hyperlink() {
        use crate::buffer::{Buffer, Surface};

        let text = format!("中{}", "\u{301}".repeat(40));
        let style = Style::new()
            .fg(Color::Green)
            .bg(Color::Blue)
            .underline_color(Color::Red)
            .attrs(AttrFlags::from_bits_retain(u16::MAX))
            .underline_style(UnderlineStyle::Curly);
        let shared = &Arc::new(Link {
            url: "https://example.test/shared".into(),
            params: "id=long".into(),
        });
        let mut source = Cell::new(text.as_str(), 2).with_style(style);
        source.set_link(Some(shared.clone()));
        let mut continuation = Cell::CONTINUATION;
        continuation.copy_style_from(&source);
        assert_eq!(continuation.style(), source.style());
        assert!(continuation.is_continuation());
        assert_eq!(continuation.content(), "");
        assert!(std::ptr::eq(
            continuation.link().map(|l| &**l).unwrap(),
            shared.as_ref()
        ));
        continuation.copy_style_from(&Cell::BLANK);
        assert_eq!(continuation.style(), Style::EMPTY);
        assert_eq!((continuation.content(), continuation.width()), ("", 0));

        let mut copy = Cell::new("old", 1).with_style(Style::new().bold());
        copy.clone_from(&source);
        let mut buffer = Buffer::new(4, 1);
        buffer.set((0, 0), &source);
        source.set_style(Style::EMPTY);
        drop(source);
        assert_eq!(copy.content(), text);
        assert_eq!(copy.width(), 2);
        let extracted = copy.style();
        assert_eq!(extracted, style);
        assert!(Arc::ptr_eq(copy.link().unwrap(), shared));
        assert!(std::ptr::eq(
            copy.link().map(|l| &**l).unwrap(),
            shared.as_ref()
        ));
        for x in 0..2 {
            let cell = buffer.cell((x, 0).into()).unwrap();
            assert_eq!(cell.style(), copy.style());
            assert!(std::ptr::eq(
                cell.link().map(|l| &**l).unwrap(),
                shared.as_ref()
            ));
            assert_eq!(cell.is_continuation(), x == 1);
        }
        assert_eq!(buffer.cell((0, 0).into()).unwrap().content(), text);
    }

    #[test]
    fn style_comparisons_use_link_values_and_empty_urls_clear() {
        let mut a = Cell::new("A", 1);
        let mut b = Cell::new("中", 2);
        for cell in [&mut a, &mut b] {
            cell.set_link(Some(Arc::new(Link {
                url: "https://example.test".into(),
                params: "id=same".into(),
            })));
        }
        assert!(!std::ptr::eq(
            a.link().map(|l| &**l).unwrap(),
            b.link().map(|l| &**l).unwrap()
        ));
        assert_eq!(a.style(), b.style());
        assert!(a.same_style(&b));
        assert!(a.matches_style(&b.style(), b.link()));
        let mut same = b.clone();
        same.content.clone_from(&a.content);
        same.width = a.width;
        assert_eq!(a, same);
        assert_ne!(a, b);

        let empty = Arc::new(Link {
            url: String::new(),
            params: "id=empty".into(),
        });
        let builder_cleared = a.clone().with_link(empty.as_ref().clone());
        let mut cell = a.clone();
        cell.set_link(Some(empty));
        assert_eq!(cell, builder_cleared);
        assert!(cell.link().is_none());
        assert!(cell.same_style(&Cell::BLANK));
        assert!(cell.matches_style(&Style::EMPTY, None));
        assert_ne!(a, cell);

        for style in [
            Style::new().fg(Color::Green),
            Style::new().bg(Color::Blue),
            Style::new().underline_color(Color::Red),
            Style::new().bold(),
            Style::new().attrs(AttrFlags::from_bits_retain(1 << 15)),
            Style::new().underline_style(UnderlineStyle::Curly),
        ] {
            let changed = Cell::new(" ", 1).with_style(style);
            assert!(!Cell::BLANK.same_style(&changed), "{style:?}");
            assert!(!Cell::BLANK.matches_style(&style, None), "{style:?}");
        }
    }
}
