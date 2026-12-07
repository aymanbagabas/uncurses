//! Renderer state container: the [`Renderer`] struct, its cursor model,
//! and the constructor / [`Default`] impl. Behavior methods live in the
//! sibling submodules.

use crate::cell::Cell;
use crate::color::{Color, Profile};
use crate::layout::Position;
use crate::renderer::buffer::RenderBuffer;
use crate::renderer::caps::Optimizations;
use crate::renderer::color_cache::ColorCache;
use crate::renderer::{scroll, tabstops};
use crate::style::Style;
use crate::text::WidthMode;

/// The renderer's tracked cursor: the on-screen position, the active
/// pen (style — including any open hyperlink) used for subsequent
/// glyph output, the right-margin phantom flag, and the per-axis
/// "unknown" bits that say whether each coordinate of `pos` is a
/// trustworthy reflection of where the terminal cursor actually sits.
#[derive(Debug, Clone)]
pub(super) struct Cursor {
    /// Active visual style applied to subsequent glyph output.
    /// Kept in sync with the terminal's SGR
    /// state by [`Renderer::update_pen`]. Mutate via
    /// [`Cursor::set_style`] so the pen-cache invariant holds.
    style: Style,
    /// Owned handle for the terminal's independent OSC 8 state.
    pub(super) link: Option<std::sync::Arc<crate::style::Link>>,
    /// Tracked cursor column, or `None` when the column is unknown.
    ///
    /// `None` means the value is untrustworthy and the position must be
    /// reasserted before a relative move can start from it: a `\r`-snap in
    /// inline mode, or an absolute `CUP` in fullscreen.
    pub(super) x: Option<u16>,
    /// Tracked cursor row, or `None` when the row is unknown. See [`x`](Self::x).
    ///
    /// Both axes are `None`:
    ///   * Initially: the cursor is wherever the previous program left it.
    ///   * After a DECSTBM bracket: the terminal homes the cursor under
    ///     origin mode (DECOM set) and leaves it put without it; we cannot
    ///     tell which.
    ///   * After [`Renderer::invalidate_cursor`] (e.g. a shell handoff): our
    ///     model is voided so the next move re-anchors instead of trusting a
    ///     stale row.
    pub(super) y: Option<u16>,
    /// Whether the cursor is parked in the right-margin "phantom" cell.
    ///
    /// After printing a glyph at the last column most terminals leave
    /// the cursor visually at that column but logically "pending wrap"
    /// — the next printable character will move it to column 0 of the
    /// next row. Tracking this state lets us avoid issuing redundant
    /// moves and lets us emit content correctly when we are about to
    /// write more glyphs.
    pub(super) at_phantom: bool,
    /// Cached blank cell matching the active pen.
    /// Lazily rebuilt by [`Cursor::current_blank`] when
    /// [`Cursor::blank_dirty`] is set; callers that mutate
    /// `style` directly must call
    /// [`Cursor::mark_pen_changed`] to invalidate the cache.
    blank: Cell,
    /// Set whenever the pen mutates; cleared on the next
    /// [`Cursor::current_blank`] call after a rebuild.
    blank_dirty: bool,
    /// Cached cell template matching what a back-color-erase actually
    /// paints into freed cells: a plain space carrying the active
    /// pen's bg when BCE is on, or a default blank otherwise.
    bce_blank: Cell,
    /// Cache key for [`Cursor::bce_blank`]: `(bce_flag, bg)`. `None`
    /// forces a rebuild on first access.
    bce_blank_key: Option<(bool, Option<Color>)>,
}

impl Cursor {
    /// The tracked position with any unknown axis resolved to `0`.
    ///
    /// Only meaningful when the relevant axis is [`known`](Self::known); a
    /// `None` axis resolves to `0`, which the relative-move planner treats as
    /// "assume the top-left" when re-anchoring.
    #[inline]
    pub(super) fn pos(&self) -> Position {
        Position {
            x: self.x.unwrap_or(0),
            y: self.y.unwrap_or(0),
        }
    }

    /// Set both axes to a known position.
    #[inline]
    pub(super) fn set_pos(&mut self, pos: Position) {
        self.x = Some(pos.x);
        self.y = Some(pos.y);
    }

    /// Whether both axes of the tracked position are known.
    #[inline]
    pub(super) fn known(&self) -> bool {
        self.x.is_some() && self.y.is_some()
    }

    /// Active visual style applied to subsequent glyph output.
    #[inline]
    pub(super) fn style(&self) -> &Style {
        &self.style
    }

    /// Adopt `style` as the active pen style, invalidating any cached
    /// pen-derived blanks so they are rebuilt on next access.
    pub(super) fn set_style(&mut self, style: Style) {
        self.style = style;
        self.mark_pen_changed();
    }

    /// Invalidate the cached pen-derived blanks so the next
    /// [`Cursor::current_blank`] / [`Cursor::bce_blank`] call rebuilds.
    /// Called automatically by [`Cursor::set_style`].
    pub(super) fn mark_pen_changed(&mut self) {
        self.blank_dirty = true;
        // bce_blank also depends on style.bg; clearing its key forces
        // a re-derivation on the next access.
        self.bce_blank_key = None;
    }

    /// Return the cached blank cell for the active pen, rebuilding it
    /// lazily on first access after a pen change.
    pub(super) fn current_blank(&mut self) -> &Cell {
        if self.blank_dirty {
            self.blank.set_style(self.style);
            if self.blank.link != self.link {
                self.blank.link.clone_from(&self.link);
            }
            self.blank_dirty = false;
        }
        &self.blank
    }

    /// Return the cached BCE fill cell: a plain space carrying the
    /// active pen's bg when `bce` is on, or a default blank otherwise.
    /// `bce` is supplied by the caller since it lives on Renderer
    /// state, not Cursor.
    pub(super) fn bce_blank(&mut self, bce: bool) -> &Cell {
        let want_bg = if bce { self.style.bg } else { None };
        if self.bce_blank_key != Some((bce, want_bg)) {
            self.bce_blank = match want_bg {
                Some(bg) => {
                    let mut blank = Cell::BLANK;
                    blank.set_style(Style {
                        bg: Some(bg),
                        ..Style::default()
                    });
                    blank
                }
                None => Cell::BLANK,
            };
            self.bce_blank_key = Some((bce, want_bg));
        }
        &self.bce_blank
    }
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            style: Style::default(),
            link: None,
            // Until proven otherwise the cursor is wherever the previous
            // program left it; both axes are untrusted (unknown).
            x: None,
            y: None,
            at_phantom: false,
            blank: Cell::BLANK,
            blank_dirty: false,
            bce_blank: Cell::BLANK,
            bce_blank_key: Some((false, None)),
        }
    }
}

/// Stateful terminal renderer that turns cell-buffer diffs into bytes.
///
/// `Renderer` owns the tracked on-screen buffer, the staging buffer used
/// by the buffer sync path, cursor/pen state, terminal capability flags,
/// color-profile conversion cache, scroll-detection scratch storage, and
/// tab-stop tables. It writes only to caller-provided byte buffers; the
/// caller decides when those bytes are flushed to an I/O sink.
/// Placement records supply geometry and opaque bytes to the same frame
/// pipeline. The caller confirms successful output before those records
/// become the displayed state.
///
/// # Usage notes
///
/// Most callers should use [`crate::screen::Screen`]. Direct use is
/// appropriate when another abstraction owns the output buffering but
/// wants the same diff, cursor, style, and scroll planning.
pub struct Renderer {
    /// The current (on-screen) buffer state.
    pub(super) cur_buf: Option<RenderBuffer>,
    /// Staging buffer: equals the caller's front buffer after
    /// [`Renderer::sync_front`], but only the cells that genuinely
    /// differ from `cur_buf` carry `touched` flags. The diff pipeline
    /// (prepare / diff / finalize) consumes this, so rows the caller
    /// touched without actually changing are never re-emitted.
    pub(super) back_buf: RenderBuffer,
    /// Line content hashes for the current buffer.
    pub(super) old_hashes: Vec<u64>,
    /// Line content hashes for the new buffer.
    pub(super) new_hashes: Vec<u64>,
    /// Scroll mapping: oldnum[new_row] = old_row that matches, or -1.
    pub(super) oldnum: scroll::ScrollMap,
    /// Current cursor: on-screen position, active pen, plus the
    /// phantom and per-axis "unknown" tracking flags. Also owns the
    /// cached pen-derived blanks (see [`Cursor::current_blank`] /
    /// [`Cursor::bce_blank`]).
    pub(super) cur: Cursor,
    /// Snapshot of [`Renderer::cur`] taken by [`Renderer::save_cursor`].
    /// The terminal saves its own cursor across DECSET/DECRST 1049
    /// (alt-screen mode), so we mirror that here to keep our tracked
    /// position, pen, and phantom/unknown flags in sync with what the
    /// terminal will restore.
    pub(super) saved: Cursor,
    /// Terminal optimizations.
    pub(super) opts: Optimizations,
    /// Color profile for downsampling cell styles. Wrapped in a
    /// private cache so the per-frame palette lookups for Ansi /
    /// Ansi256 are memoized.
    pub(super) color_profile: ColorCache,
    /// Whether we're in fullscreen mode (alt screen).
    pub(super) fullscreen: bool,
    /// Whether to use relative cursor positioning.
    pub(super) relative_cursor: bool,
    /// Whether scroll optimization is enabled.
    pub(super) scroll_optimize: bool,
    /// Whether the caller presents each frame atomically, wrapping it in
    /// synchronized-output brackets. [`Screen`](crate::screen::Screen) emits
    /// those markers and sets this to match; the renderer only reads it.
    ///
    /// A physical scroll is always full width, so any scroll the renderer
    /// emits may move cells that should have stayed put and then repaint
    /// them. That correction rides in the same frame: presented atomically
    /// it is invisible, otherwise it is on screen for a moment and reads as
    /// flicker. Scroll detection therefore runs only when this is set.
    pub(super) sync_output: bool,
    /// Force clear on next render.
    pub(super) force_clear: bool,
    /// Width at last render (for resize detection).
    pub(super) last_width: u16,
    /// Height at last render.
    pub(super) last_height: u16,
    /// Configurable horizontal tab stops for the current line width.
    /// Used by the cursor planner when [`Optimizations::TABS`] is on so
    /// the planner can land exactly on a stop via `\t` characters.
    pub(super) tabs: tabstops::TabStops,
    /// Linear-probe scratch table for scroll-detection matching.
    /// Hoisted out of [`Renderer::update_hashmap`] so the storage is
    /// reused across frames; cleared and resized to `(H + 1) * 2`
    /// entries at the start of each call.
    pub(super) hashtab: Vec<scroll::HashEntry>,
    /// The policy the buffered cells were measured with. Tells the
    /// transform which rows carry a cluster the terminal may measure
    /// differently, and so have to be repainted rather than diffed. See
    /// [`Renderer::width_is_uncertain`].
    pub(super) width_mode: WidthMode,
    /// Allocated when a placement first needs tracking.
    pub(crate) placements: Option<Box<super::placements::State>>,
    pub(super) protected_rows: Vec<bool>,
    pub(super) invalid_rows: Vec<bool>,
    pub(super) pen_unknown: bool,
}

impl Renderer {
    /// Create a renderer with default state and no current buffer.
    ///
    /// # Returns
    ///
    /// A renderer using the default optimization set, true-color output,
    /// inline-relative cursor mode, scroll optimization enabled, no
    /// tracked terminal contents, and unknown cursor coordinates.
    ///
    /// # Panics
    ///
    /// Never panics.
    pub fn new() -> Self {
        Self {
            cur_buf: None,
            back_buf: RenderBuffer::new(0, 0),
            old_hashes: Vec::new(),
            new_hashes: Vec::new(),
            oldnum: scroll::ScrollMap::new(),
            cur: Cursor::default(),
            saved: Cursor::default(),
            opts: Optimizations::default(),
            color_profile: ColorCache::new(Profile::TrueColor),
            fullscreen: false,
            relative_cursor: true,
            scroll_optimize: true,
            sync_output: false,
            force_clear: false,
            last_width: 0,
            last_height: 0,
            tabs: tabstops::TabStops::default_for(0),
            hashtab: Vec::new(),
            width_mode: WidthMode::default(),
            placements: None,
            protected_rows: Vec::new(),
            invalid_rows: Vec::new(),
            pen_unknown: false,
        }
    }
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

impl Renderer {
    /// Replace the terminal capability set used by future plans.
    ///
    /// # Parameters
    ///
    /// - `opts`: capability flags to use for cursor movement, clears,
    ///   repeats, insert/delete operations, scrolls, and ONLCR handling.
    pub(crate) fn set_optimizations(&mut self, opts: Optimizations) {
        self.opts = opts;
    }

    /// Return the current capability set.
    ///
    /// # Returns
    ///
    /// The active [`Optimizations`] value.
    pub(crate) fn optimizations(&self) -> Optimizations {
        self.opts
    }

    /// Replace the color profile used for future style emission.
    ///
    /// Clears cached color conversions and requests a full erase and
    /// redraw on the next render when `profile` differs from the
    /// current value.
    pub(crate) fn set_color_profile(&mut self, profile: Profile) {
        if self.color_profile.profile() != profile {
            self.request_clear();
        }
        self.color_profile.set_profile(profile);
    }

    /// Return the active color profile.
    ///
    /// # Returns
    ///
    /// The [`Profile`] currently used to convert cell styles before SGR
    /// and OSC 8 emission.
    pub(crate) fn color_profile(&self) -> Profile {
        self.color_profile.profile()
    }

    /// Set whether the renderer targets a fullscreen viewport.
    ///
    /// Fullscreen mode allows absolute screen assumptions and protects
    /// the lower-right cell from autowrap scrolling. Inline mode keeps
    /// output relative to the application surface.
    pub(crate) fn set_fullscreen(&mut self, fullscreen: bool) {
        self.fullscreen = fullscreen;
    }

    /// Set whether cursor moves should be planned relative to the
    /// current tracked position.
    ///
    /// Inline surfaces use relative movement so they do not address
    /// rows outside the managed surface. Fullscreen surfaces can disable
    /// this and allow absolute CUP/CHA/HPA/VPA candidates.
    pub(crate) fn set_relative_cursor(&mut self, relative: bool) {
        self.relative_cursor = relative;
    }

    #[allow(dead_code)] // toggle reserved for future runtime override
    /// Enable or disable hash-based scroll optimization.
    ///
    /// When disabled, touched rows fall through to direct row diffs even
    /// if line hashes indicate a scroll could be cheaper.
    pub(crate) fn set_scroll_optimize(&mut self, enabled: bool) {
        self.scroll_optimize = enabled;
    }

    /// Tell the renderer whether frames are wrapped in synchronized-output
    /// brackets. See [`Renderer::sync_output`].
    pub(crate) fn set_sync_output(&mut self, enabled: bool) {
        self.sync_output = enabled;
    }

    /// Tell the renderer which policy measured the cells it is given.
    ///
    /// The transform needs this to know which rows carry a cluster whose
    /// column count the terminal may not agree with. Changing the policy
    /// changes what is already on screen, so the caller owns the repaint;
    /// [`crate::screen::Screen::set_grapheme_clusters`] does that.
    pub(crate) fn set_width_mode(&mut self, mode: WidthMode) {
        self.width_mode = mode;
    }

    /// Whether the terminal may disagree with `cell` about how many
    /// columns it takes.
    ///
    /// [`WidthMode::Wc`] measures a cluster by summing its code points,
    /// which is what a terminal that advances once per code point does. A
    /// terminal that instead renders the cluster as one glyph advances
    /// over that glyph alone, and the sum can land on either side of it: a
    /// four-person family emoji takes two columns where this says eight,
    /// while a heart followed by an emoji variation selector takes two
    /// where this says one.
    ///
    /// A cluster of one code point measures the same either way, so a CJK
    /// ideograph is never uncertain. Past that, a cluster is taken as
    /// uncertain unless its shape says the sum must be right:
    ///
    /// * A code point after the first that claims columns of its own is
    ///   what the sum adds up and a glyph collapses, which is the family
    ///   emoji, a regional-indicator flag, and every other joined pair.
    /// * A variation selector claims no columns and still changes the
    ///   presentation the terminal picks, and with it the width.
    /// * An enclosing keycap claims no columns and draws a box around the
    ///   digit, hash, or asterisk in front of it, which a terminal gives
    ///   two columns to. The selector that normally precedes it is
    ///   optional, so the keycap has to be named on its own.
    ///
    /// What is left is a base with combining marks, joiners, or tags
    /// trailing it, none of which a terminal gives a column to, so the sum
    /// is the base's own width and both agree on it. An accented Latin
    /// letter is therefore certain, and does not cost its row a repaint.
    ///
    /// [`WidthMode::Grapheme`] measures the whole cluster, which is what a
    /// terminal in DEC mode 2027 does. Selecting it asserts that the
    /// terminal counts clusters the same way, so nothing here is
    /// uncertain. Keeping that true is the caller's job:
    /// [`crate::program::Program::enable_grapheme_clusters`] sets the mode
    /// and the measurement together, while
    /// [`crate::screen::Screen::set_grapheme_clusters`] sets only the
    /// measurement and leaves the terminal to whoever owns it.
    #[inline]
    pub(super) fn width_is_uncertain(&self, cell: &Cell) -> bool {
        let content = cell.content();
        if self.width_mode != WidthMode::Wc || content.len() <= 1 {
            return false;
        }
        // In valid UTF-8, a multibyte scalar's leading byte gives its
        // byte count. A single scalar cannot have an uncertain tail.
        if content.as_bytes()[0].leading_ones() as usize == content.len() {
            return false;
        }
        // East-Asian Ambiguous code points measure one column or two, never
        // zero, so the policy cannot change the answer to this question.
        content.chars().skip(1).any(|c| {
            // VS15 and VS16, which pick text or emoji presentation, and
            // U+20E3, which encloses its base in a keycap with or without
            // a selector in front of it.
            matches!(c, '\u{fe0e}' | '\u{fe0f}' | '\u{20e3}')
                || crate::text::char_width(c, false) != 0
        })
    }

    /// Current cursor position as last tracked by the renderer.
    ///
    /// # Returns
    ///
    /// Buffer-relative zero-based position. The coordinates may be stale
    /// if [`Renderer::cursor_known`] is false.
    pub(crate) fn cursor_position(&self) -> Position {
        self.cur.pos()
    }

    /// Return whether the tracked cursor position is known on both axes.
    ///
    /// Returns `false` initially, after [`Renderer::invalidate_cursor`],
    /// and around operations such as scroll-region changes that may home
    /// the physical cursor under terminal modes the renderer cannot
    /// observe.
    pub(crate) fn cursor_known(&self) -> bool {
        self.cur.known()
    }

    /// Whether the cursor sits on row `y` at a column only the terminal can
    /// name: the row is tracked and the column is not.
    ///
    /// This is the shape [`Renderer::move_to_resting`] leaves behind after
    /// walking the cursor past a cluster of uncertain width. A caller that
    /// remembers which column it asked for can pair that with this check to
    /// tell "the terminal placed the cursor where I wanted" apart from "the
    /// column is unknown because the cursor could be anywhere". Ordinary
    /// moves write a column back. Callers must discard their remembered
    /// target before another walk, which can leave this answer true.
    pub(crate) fn cursor_placed_on_row(&self, y: u16) -> bool {
        self.cur.x.is_none() && self.cur.y == Some(y)
    }

    /// First position where the tracked terminal contents disagree with
    /// `front`, or `None` when they match (or nothing has been rendered).
    ///
    /// The end-of-frame cursor move plans over the caller's front buffer, so
    /// it re-emits cells only when this invariant holds. Test-only.
    #[cfg(test)]
    pub(crate) fn first_divergence(&self, front: &RenderBuffer) -> Option<Position> {
        use crate::buffer::Surface;
        let cur = self.cur_buf.as_ref()?;
        for y in 0..front.height().max(cur.height()) {
            for x in 0..front.width().max(cur.width()) {
                let pos = Position { x, y };
                if front.cell(pos) != cur.cell(pos) {
                    return Some(pos);
                }
            }
        }
        None
    }

    /// Surface dimensions captured at the most recent render. Returns
    /// `None` before the first render. Differs from the
    /// [`Screen`](crate::screen::Screen)'s live size when the terminal has
    /// resized but no frame has been rendered yet — useful when
    /// teardown needs to address the *rendered* surface rather than
    /// rows that were never drawn.
    pub(crate) fn last_size(&self) -> Option<(u16, u16)> {
        self.cur_buf
            .as_ref()
            .map(|_| (self.last_width, self.last_height))
    }

    /// Override the renderer's idea of where the cursor currently is.
    ///
    /// The caller is responsible for having actually moved the terminal
    /// cursor to `pos`; this only updates bookkeeping and marks both
    /// axes known.
    pub(crate) fn set_cursor_position(&mut self, pos: Position) {
        // The caller is asserting the terminal cursor is now at `pos`
        // authoritatively. Both axes become known so the next move_to can
        // compute a relative path from here instead of falling through to a
        // redundant absolute CUP.
        self.cur.set_pos(pos);
        self.cur.at_phantom = false;
    }

    /// Snapshot the current cursor (position + pen + phantom and
    /// per-axis "unknown" flags). Mirrors the terminal's own save
    /// behavior triggered by DECSET 1049 so that after a later
    /// [`Renderer::restore_cursor`] our tracked state matches what
    /// the terminal will have restored.
    pub(crate) fn save_cursor(&mut self) {
        self.saved = self.cur.clone();
    }

    /// Restore the cursor snapshotted by [`Renderer::save_cursor`].
    pub(crate) fn restore_cursor(&mut self) {
        self.cur = self.saved.clone();
    }
}
