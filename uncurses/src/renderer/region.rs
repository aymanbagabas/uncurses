//! Region payloads inside the frame pipeline.
//!
//! A frame takes this path only when the new buffer may hold placement cells
//! or the terminal still shows a region. The text-only path reads one flag.
//!
//! Each region frame runs in this order:
//!
//! 1. [`RegionState::plan`] finds the regions that the new frame can draw
//!    and marks the dirty ones: a region that is new, moved, or has a cell
//!    that changes between the region and other content.
//! 2. [`Renderer::clear_regions`] spreads the damage to each region that
//!    overlaps a dirty region or an old area that the frame clears. It
//!    calls [`Region::clear`] for each region that left, moved, or is
//!    dirty, and writes the cells of those areas again. The clears go
//!    before the diff, because a terminal can move text that lands in a
//!    payload.
//! 3. The diff loop writes changed rows as usual. It jumps over each run of
//!    equal cells, erases and overwrite moves do not cross placement cells,
//!    and the distinct offsets of the covered cells keep line shifts from
//!    matching across a region. A row repaint that crosses a region marks
//!    the region dirty and writes around its cells.
//! 4. [`Renderer::end_regions`] clears the regions that the diff damages in
//!    the same way. Then it draws each dirty payload at its top-left cell
//!    from the bottom region up, and writes the cells that other content
//!    covers in those areas.
//!
//! An error from a region drops the bytes of that call. The frame goes on,
//! the region counts as drawn or cleared, and [`Renderer::render`] returns
//! the first error after the frame.
//!
//! A region is drawable when its top-left cell is in the new buffer and its
//! whole area fits on the screen. The cells of a region that is not drawable
//! are written as blanks.

use std::io;
use std::ops::Range;
use std::sync::Arc;

use crate::ansi;
use crate::cell::Cell;
use crate::layout::{Position, Size};
use crate::region::{ClearContext, DrawContext, Region};
use crate::renderer::Renderer;
use crate::renderer::buffer::RenderBuffer;
use crate::renderer::transform::emit::cluster_start;

/// Region bookkeeping that the renderer keeps between frames.
#[derive(Default)]
pub(crate) struct RegionState {
    /// Regions whose payload the terminal shows.
    drawn: Vec<Area>,
    /// Drawable regions of the frame that is in progress.
    frame: Vec<Area>,
    /// This frame erased the screen, which removes every payload, so the
    /// frame calls no `clear`.
    pub(crate) erased: bool,
    /// `true` between `plan` and `end_regions`.
    pub(crate) drawing: bool,
    /// The first error that a region returned in this frame.
    pub(crate) error: Option<io::Error>,
}

struct Area {
    region: Arc<dyn Region>,
    origin: Position,
    /// The region's size, or less after its top rows moved into
    /// scrollback. A smaller size never matches a new placement.
    size: Size,
    /// `true` when the region's top rows moved into scrollback, so its
    /// top-left cell is off the screen.
    split: bool,
    dirty: bool,
    complete: bool,
    /// The regions whose cells are in this area. They draw after it.
    above: Vec<u64>,
}

impl Area {
    fn id(&self) -> u64 {
        self.region.id()
    }

    fn rows(&self) -> Range<u16> {
        self.origin.y..self.origin.y + self.size.height
    }

    fn columns(&self) -> Range<u16> {
        self.origin.x..self.origin.x + self.size.width
    }

    fn same_place(&self, other: &Area) -> bool {
        self.id() == other.id() && self.origin == other.origin && self.size == other.size
    }

    fn overlaps(&self, other: &Area) -> bool {
        self.origin.x < other.columns().end
            && other.origin.x < self.columns().end
            && self.origin.y < other.rows().end
            && other.origin.y < self.rows().end
    }
}

impl RegionState {
    /// Return whether the frame needs the region path.
    #[inline]
    pub(crate) fn active(&self, new_buf: &RenderBuffer) -> bool {
        new_buf.may_have_placements() || !self.drawn.is_empty()
    }

    /// Forget the regions above the first `count` rows, which moved into
    /// scrollback, and move the others up. A region that the cut splits
    /// keeps its lower rows, so the next frame clears it.
    ///
    /// Returns the number of top rows that a split region still covers.
    #[cold]
    #[inline(never)]
    pub(crate) fn commit_rows(&mut self, count: u16) -> u16 {
        let mut cut = 0;
        self.drawn.retain_mut(|area| {
            if let Some(y) = area.origin.y.checked_sub(count) {
                area.origin.y = y;
                return true;
            }
            let Some(height) = area.rows().end.checked_sub(count).filter(|&h| h > 0) else {
                return false;
            };
            area.origin.y = 0;
            area.size.height = height;
            area.split = true;
            cut = cut.max(height);
            true
        });
        cut
    }

    /// Mark the drawable regions that reach column `from` or past it on
    /// row `y` as dirty.
    #[cold]
    pub(crate) fn damage_row(&mut self, y: u16, from: u16) {
        for area in &mut self.frame {
            if area.rows().contains(&y) && area.columns().end > from {
                area.dirty = true;
            }
        }
    }

    /// Find the drawable regions of `new_buf` and mark the dirty ones.
    /// `cur_buf` holds the cells that the terminal shows.
    #[cold]
    #[inline(never)]
    pub(crate) fn plan(&mut self, new_buf: &mut RenderBuffer, cur_buf: Option<&RenderBuffer>) {
        let width = new_buf.width();
        let height = new_buf.height();
        self.frame.clear();
        self.drawing = true;

        let mut any = false;
        for y in 0..height {
            for (x, cell) in new_buf.line(y).unwrap().iter().enumerate() {
                let Some(placement) = cell.placement() else {
                    continue;
                };
                any = true;
                let region = placement.region();
                if placement.offset() != Position::ORIGIN
                    || self.frame.iter().any(|area| area.id() == region.id())
                {
                    continue;
                }
                let origin = Position::new(x as u16, y);
                let size = region.size();
                let fits = size.width > 0
                    && size.height > 0
                    && u32::from(origin.x) + u32::from(size.width) <= u32::from(width)
                    && u32::from(origin.y) + u32::from(size.height) <= u32::from(height);
                if fits {
                    self.frame.push(Area {
                        region: region.clone(),
                        origin,
                        size,
                        split: false,
                        dirty: false,
                        complete: false,
                        above: Vec::new(),
                    });
                }
            }
        }
        if !any {
            new_buf.set_may_have_placements(false);
        }

        for index in 0..self.frame.len() {
            let area = &self.frame[index];
            let id = area.id();
            let mut above = Vec::new();
            let mut complete = true;
            let mut dirty = !self.drawn.iter().any(|drawn| drawn.same_place(area));
            for y in area.rows() {
                let new_line = new_buf.line(y).unwrap();
                let cur_line = cur_buf.and_then(|buf| buf.line(y));
                for x in area.columns() {
                    let cell = &new_line[usize::from(x)];
                    let owner = self.covers(cell, Position::new(x, y));
                    complete &= owner == Some(id);
                    if let Some(other) = owner.filter(|&other| other != id)
                        && !above.contains(&other)
                    {
                        above.push(other);
                    }
                    // Text over the payload changes no pixel of it. A cell
                    // that the region takes or gives up changes its payload.
                    let old = cur_line.and_then(|line| line.get(usize::from(x)));
                    let owns = |cell: &Cell| {
                        cell.placement()
                            .is_some_and(|placement| placement.region().id() == id)
                    };
                    dirty |= old != Some(cell) && (owns(cell) || old.is_none_or(owns));
                }
            }
            let area = &mut self.frame[index];
            area.complete = complete;
            area.dirty = dirty;
            area.above = above;
        }
    }

    /// Return whether `old` gets a clear in this frame.
    fn clears(&self, old: &Area) -> bool {
        !self
            .frame
            .iter()
            .any(|area| !area.dirty && area.same_place(old))
    }

    /// Mark every region that overlaps a dirty region, or an old area that
    /// this frame clears, as dirty. A payload or a clear can cover the
    /// cells of each region it overlaps.
    fn spread(&mut self) {
        while let Some(index) = (0..self.frame.len()).find(|&index| {
            let area = &self.frame[index];
            !area.dirty
                && (self
                    .frame
                    .iter()
                    .any(|other| other.dirty && other.overlaps(area))
                    || self
                        .drawn
                        .iter()
                        .any(|old| old.overlaps(area) && self.clears(old)))
        }) {
            self.frame[index].dirty = true;
        }
    }

    /// Return the order in which the dirty regions draw. A region draws
    /// before each region whose cells are in its area. Regions that cover
    /// each other in turn keep the scan order.
    fn draw_order(&self) -> Vec<usize> {
        let mut left: Vec<usize> = (0..self.frame.len())
            .filter(|&index| self.frame[index].dirty)
            .collect();
        let mut order = Vec::with_capacity(left.len());
        while !left.is_empty() {
            let pick = left
                .iter()
                .position(|&index| {
                    let id = self.frame[index].id();
                    !left
                        .iter()
                        .any(|&below| self.frame[below].above.contains(&id))
                })
                .unwrap_or(0);
            order.push(left.remove(pick));
        }
        order
    }

    /// Return the ID of the drawable region that `cell` at `pos` is part of.
    pub(crate) fn covers(&self, cell: &Cell, pos: Position) -> Option<u64> {
        let placement = cell.placement()?;
        let id = placement.region().id();
        let offset = placement.offset();
        self.frame
            .iter()
            .any(|area| {
                area.id() == id
                    && offset.x < area.size.width
                    && offset.y < area.size.height
                    && area.origin.x.checked_add(offset.x) == Some(pos.x)
                    && area.origin.y.checked_add(offset.y) == Some(pos.y)
            })
            .then_some(id)
    }
}

impl Renderer {
    /// Repaint the frame and its regions on the next render when the
    /// screen shows a region. Call this after a write outside the renderer
    /// moves the frame text. A terminal can keep a payload in place or move
    /// it with the text.
    pub(crate) fn displace_regions(&mut self) {
        if !self.regions.drawn.is_empty() {
            self.request_clear();
        }
    }

    /// Clear the old payloads that this frame replaces, and forget them.
    ///
    /// The frame calls this before the diff, because a terminal can move
    /// text that lands in a payload, such as text in the lower rows of sized
    /// text. It calls this again after the diff for the regions that the
    /// diff damages.
    #[cold]
    #[inline(never)]
    pub(super) fn clear_regions(
        &mut self,
        out: &mut Vec<u8>,
        new_buf: &RenderBuffer,
    ) -> io::Result<()> {
        self.regions.spread();
        // A screen erase removed the payloads already.
        if self.regions.erased {
            return Ok(());
        }
        let (width, height) = (new_buf.width(), new_buf.height());
        let mut kept = Vec::new();
        for old in std::mem::take(&mut self.regions.drawn) {
            if !self.regions.clears(&old) {
                kept.push(old);
                continue;
            }
            self.clear_region(out, new_buf, &old)?;
            // A clear can erase the text in its area.
            let columns = usize::from(old.origin.x)..usize::from(old.columns().end.min(width));
            for y in old.rows().take_while(|&y| y < height) {
                self.put_uncovered(out, new_buf, y, columns.clone(), None)?;
            }
        }
        self.regions.drawn = kept;
        Ok(())
    }

    /// Clear the regions that the diff damages, draw the dirty regions,
    /// then write the cells over them.
    #[cold]
    #[inline(never)]
    pub(super) fn end_regions(
        &mut self,
        out: &mut Vec<u8>,
        new_buf: &RenderBuffer,
    ) -> io::Result<()> {
        let width = new_buf.width();
        self.clear_regions(out, new_buf)?;

        for index in self.regions.draw_order() {
            let area = &self.regions.frame[index];
            let region = area.region.clone();
            let ctx = DrawContext {
                origin: area.origin,
                complete: area.complete,
            };
            self.reset_pen(out)?;
            self.move_to(out, new_buf, ctx.origin.y, ctx.origin.x)?;
            let mark = out.len();
            match region.draw(out, &ctx) {
                Ok(()) => {
                    self.cur.x = Some(ctx.origin.x.saturating_add(1).min(width - 1));
                    self.cur.at_phantom = false;
                }
                Err(error) => {
                    out.truncate(mark);
                    self.regions.error.get_or_insert(error);
                }
            }
        }

        for index in 0..self.regions.frame.len() {
            let area = &self.regions.frame[index];
            if area.dirty && !area.complete {
                let (rows, columns) = (area.rows(), area.columns());
                let columns = usize::from(columns.start)..usize::from(columns.end);
                for y in rows {
                    self.put_uncovered(out, new_buf, y, columns.clone(), None)?;
                }
            }
        }

        let state = &mut self.regions;
        state.drawn = std::mem::take(&mut state.frame);
        state.erased = false;
        state.drawing = false;
        Ok(())
    }

    /// Call `clear` for `area`, with the cursor at its origin when the
    /// origin is on the screen.
    fn clear_region(
        &mut self,
        out: &mut Vec<u8>,
        new_buf: &RenderBuffer,
        area: &Area,
    ) -> io::Result<()> {
        self.reset_pen(out)?;
        let origin = area.origin;
        let at_origin = !area.split && origin.x < new_buf.width() && origin.y < new_buf.height();
        if at_origin {
            // Before the diff, the cells of `new_buf` are not on the screen.
            self.move_to_by_sequence(out, origin.y, origin.x)?;
        } else if self.cur.at_phantom || self.cur.x.is_none() {
            // The contract promises a cursor without pending wrap.
            self.reanchor_to_row_start(out);
        }
        let mark = out.len();
        if let Err(error) = area.region.clear(out, &ClearContext { at_origin }) {
            out.truncate(mark);
            self.regions.error.get_or_insert(error);
        }
        Ok(())
    }

    /// Write the cells of `columns` on row `y` that no drawable region
    /// covers. Each run starts from an absolute move, so text right of a
    /// region keeps the column that the payload leaves free. A run ends
    /// after each cluster of uncertain width.
    ///
    /// With `shown`, the row that the terminal shows, a covered cell is
    /// also written, as a blank, unless `shown` holds the same cell. This
    /// erases old text under a new payload and keeps a payload that stays.
    pub(in crate::renderer) fn put_uncovered(
        &mut self,
        out: &mut Vec<u8>,
        new_buf: &RenderBuffer,
        y: u16,
        columns: Range<usize>,
        shown: Option<&[Cell]>,
    ) -> io::Result<()> {
        let Some(line) = new_buf.line(y) else {
            return Ok(());
        };
        let end = columns.end.min(line.len());
        if columns.start >= end {
            return Ok(());
        }
        let covered = |state: &RegionState, x: usize| {
            state.covers(&line[x], Position::new(x as u16, y)).is_some()
                && shown.is_none_or(|shown| shown.get(x) == Some(&line[x]))
        };
        let mut x = cluster_start(line, columns.start);
        while x < end {
            if covered(&self.regions, x) {
                x += 1;
                continue;
            }
            // A cluster that the terminal can draw wider ends the run, so
            // the next cell starts from its own move and stays in the row.
            let mut last = x;
            while last + 1 < end
                && !covered(&self.regions, last + 1)
                && (line[last + 1].is_continuation()
                    || !self.width_is_uncertain(&line[cluster_start(line, last)]))
            {
                last += 1;
            }
            self.move_to_by_sequence(out, y, x as u16)?;
            // A wider cluster at the right margin wraps onto the next row
            // unless auto-wrap is off.
            let wraps =
                last + 1 == line.len() && self.width_is_uncertain(&line[cluster_start(line, last)]);
            if wraps {
                ansi::mode::Mode::AUTO_WRAP.reset(out)?;
            }
            self.emit_range(out, new_buf, line, x, last, true)?;
            if wraps {
                ansi::mode::Mode::AUTO_WRAP.set(out)?;
            }
            // The diff compares with these cells.
            if let Some(cur) = self.cur_buf.as_mut().and_then(|buf| buf.line_mut(y)) {
                cur[x..=last].clone_from_slice(&line[x..=last]);
            }
            self.cur.x = None;
            x = last + 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::buffer::{Buffer, Surface, SurfaceMut};
    use crate::screen::Screen;
    use crate::text::TextSurface;

    #[derive(Debug)]
    struct Probe {
        id: u64,
        size: Size,
        draws: Mutex<Vec<DrawContext>>,
        clears: Mutex<Vec<ClearContext>>,
    }

    impl Probe {
        fn new(id: u64, width: u16, height: u16) -> Arc<Self> {
            Arc::new(Self {
                id,
                size: Size::new(width, height),
                draws: Mutex::default(),
                clears: Mutex::default(),
            })
        }

        fn draws(&self) -> Vec<DrawContext> {
            std::mem::take(&mut self.draws.lock().unwrap())
        }
    }

    impl Region for Probe {
        fn id(&self) -> u64 {
            self.id
        }

        fn size(&self) -> Size {
            self.size
        }

        fn draw(&self, out: &mut dyn Write, ctx: &DrawContext) -> io::Result<()> {
            self.draws.lock().unwrap().push(*ctx);
            write!(out, "<draw {}>\x1b[C", self.id)
        }

        fn clear(&self, out: &mut dyn Write, ctx: &ClearContext) -> io::Result<()> {
            self.clears.lock().unwrap().push(*ctx);
            write!(out, "<clear {}>", self.id)
        }
    }

    fn new_screen(width: u16, height: u16) -> Screen<Vec<u8>> {
        let mut screen = Screen::new(Vec::new(), (width, height));
        screen.set_fullscreen(true);
        screen
    }

    fn frame(screen: &mut Screen<Vec<u8>>) -> String {
        screen.writer_mut().clear();
        screen.render().unwrap();
        String::from_utf8(screen.writer().clone()).unwrap()
    }

    #[test]
    fn draws_placement_cells_used_as_bulk_fills() {
        let probe = Probe::new(1, 1, 1);
        let mut source = Buffer::new(1, 1);
        source.place(Position::ORIGIN, probe.clone());
        let fill = source.cell(Position::ORIGIN).unwrap().clone();

        let mut results = Vec::new();
        for operation in 0..4 {
            let mut screen = new_screen(3, 2);
            let expected = match operation {
                0 => {
                    screen.insert_lines(0, 1, 1, &fill);
                    Position::new(0, 0)
                }
                1 => {
                    screen.delete_lines(0, 1, 2, &fill);
                    Position::new(0, 1)
                }
                2 => {
                    screen.insert_cells(Position::new(1, 0), 1, 3, &fill);
                    Position::new(1, 0)
                }
                3 => {
                    screen.delete_cells(Position::new(0, 0), 1, 3, &fill);
                    Position::new(2, 0)
                }
                _ => unreachable!(),
            };
            let placed = screen.cell(expected).unwrap().placement().is_some();
            let out = frame(&mut screen);
            let draws = out.matches("<draw 1>").count();
            let calls = probe.draws().len();

            screen.clear();
            let out = frame(&mut screen);
            results.push((placed, draws, calls, out.matches("<clear 1>").count()));
        }
        assert_eq!(results, vec![(true, 1, 1, 1); 4]);
    }

    #[test]
    fn records_a_placement_from_a_bulk_fill() {
        let mut source = Buffer::new(1, 1);
        source.place(Position::ORIGIN, Probe::new(1, 1, 1));
        let fill = source.cell(Position::ORIGIN).unwrap().clone();
        let mut buffer = RenderBuffer::new(2, 1);
        SurfaceMut::fill_rect(&mut buffer, crate::layout::Rect::new(0, 0, 1, 1), &fill);
        assert!(buffer.may_have_placements());
    }

    #[test]
    fn draws_once_and_keeps_text_beside_it() {
        let mut screen = new_screen(8, 3);
        let probe = Probe::new(1, 3, 2);
        screen.place(Position::new(2, 1), probe.clone());
        let out = frame(&mut screen);
        assert_eq!(out.matches("<draw 1>").count(), 1, "{out:?}");
        assert!(out.contains("<draw 1>"), "{out:?}");
        assert!(!out.contains("\x1b7") && !out.contains("\x1b8"), "{out:?}");
        assert!(probe.draws()[0].complete);

        screen.set_cell((0, 1), &Cell::new("A", 1));
        screen.set_cell((6, 2), &Cell::new("B", 1));
        let out = frame(&mut screen);
        assert!(!out.contains("<draw"), "{out:?}");
        assert!(out.contains('A') && out.contains('B'), "{out:?}");
        // Covered cells stay untouched: no erase or repeat crosses them.
        assert!(!out.contains("\x1b[K") && !out.contains('X'), "{out:?}");
    }

    #[test]
    fn tracks_the_cursor_after_draw_at_the_origin_and_right_margin() {
        for (origin, expected) in [
            (Position::new(2, 1), Position::new(3, 1)),
            (Position::new(7, 1), Position::new(7, 1)),
        ] {
            let mut screen = new_screen(8, 3);
            screen.place(origin, Probe::new(1, 1, 1));

            frame(&mut screen);
            assert_eq!(screen.tracked_cursor(), Some(expected));
        }
    }

    #[test]
    fn erases_stop_at_a_region() {
        let mut screen = new_screen(20, 2);
        let probe = Probe::new(1, 4, 1);
        for (x, ch) in "abcdefgh".chars().enumerate() {
            screen.set_cell((x as u16, 0), &Cell::new(ch.to_string(), 1));
        }
        screen.place(Position::new(8, 0), probe.clone());
        frame(&mut screen);

        for x in 0..8 {
            screen.set_cell((x, 0), &Cell::BLANK);
        }
        let out = frame(&mut screen);
        assert!(!out.contains("<draw"), "{out:?}");
        assert!(
            !out.contains("\x1b[K") && !out.contains("\x1b[0K"),
            "{out:?}"
        );
    }

    #[test]
    fn moves_after_an_uncertain_cluster_over_a_region() {
        let mut screen = new_screen(10, 3);
        screen.place(Position::new(6, 0), Probe::new(1, 4, 2));
        for (x, text) in [(6, "a"), (7, "\u{2764}\u{fe0f}"), (8, "b"), (9, "c")] {
            screen.set_cell((x, 1), &Cell::new(text, 1));
        }
        let out = frame(&mut screen);
        let heart = out.find('\u{fe0f}').expect(&out);
        let b = heart + out[heart..].find('b').expect(&out);
        assert!(out[heart..b].contains("\x1b["), "{out:?}");
    }

    #[test]
    fn keeps_a_payload_when_the_row_around_it_clears() {
        let mut screen = new_screen(20, 2);
        screen.set_cell((0, 0), &Cell::new("A", 1));
        screen.place(Position::new(5, 0), Probe::new(1, 1, 1));
        screen.set_cell((15, 0), &Cell::new("B", 1));
        frame(&mut screen);

        screen.set_cell((0, 0), &Cell::BLANK);
        screen.set_cell((15, 0), &Cell::BLANK);
        let out = frame(&mut screen);
        // The blank at column 4 moves the cursor, and CUF steps over the
        // payload at column 5.
        assert_eq!(out, "\x1b[?25l\x1b[5G\x1b[1K \x1b[C\x1b[K\x1b[?25h");
    }

    #[test]
    fn clips_an_uncertain_cluster_at_the_margin_over_a_region() {
        let mut screen = new_screen(10, 2);
        screen.place(Position::new(7, 0), Probe::new(1, 3, 1));
        screen.set_cell((9, 0), &Cell::new("\u{2764}\u{fe0f}", 1));
        let out = frame(&mut screen);
        // The redraw after the payload writes the cluster again, and a
        // terminal that draws it two columns wide wraps unless auto-wrap is
        // off.
        let redraw = &out[out.find("<draw").expect(&out)..];
        let heart = redraw.find('\u{2764}').expect(&out);
        let off = redraw[..heart].rfind("\x1b[?7l").expect(&out);
        assert!(!redraw[off..heart].contains("\x1b[?7h"), "{out:?}");
        assert!(redraw[heart..].contains("\x1b[?7h"), "{out:?}");
    }

    #[test]
    fn clears_a_payload_before_text_lands_in_it() {
        let mut screen = new_screen(10, 3);
        screen.place(Position::new(0, 0), Probe::new(1, 4, 2));
        frame(&mut screen);

        // Kitty moves text that lands in the lower row of sized text past
        // the block, so the clear goes first.
        screen.set_cell((1, 1), &Cell::new("X", 1));
        let out = frame(&mut screen);
        let clear = out.find("<clear 1>").expect(&out);
        assert!(!out[..clear].contains('X'), "{out:?}");
    }

    #[test]
    fn moves_to_a_clear_without_printing_new_text() {
        let mut screen = new_screen(20, 2);
        screen.set_str((0, 0), "abcdefghij", crate::style::Style::default());
        screen.place(Position::new(12, 0), Probe::new(1, 1, 1));
        screen.set_cursor_position((9, 0));
        frame(&mut screen);

        screen.set_str((0, 0), "bcdefghij ", crate::style::Style::default());
        screen.set_cell((12, 0), &Cell::BLANK);
        let out = frame(&mut screen);
        // A move that prints the cells on its way writes text that the
        // diff has not compared yet.
        let clear = out.find("<clear 1>").expect(&out);
        assert!(!out[..clear].contains(' '), "{out:?}");
    }

    #[test]
    fn writes_a_split_area_without_printing_new_text() {
        let mut screen = Screen::new(Vec::new(), (8, 3));
        screen.place(Position::new(4, 0), Probe::new(4, 2, 2));
        screen.set_cursor_position((1, 1));
        frame(&mut screen);

        // The commit splits the region, so the clear is not at its origin.
        screen.commit_rows(1).unwrap();
        screen.set_str((0, 0), "abcdefgh", crate::style::Style::default());
        screen.set_cursor_position((1, 0));
        let out = frame(&mut screen);
        let clear = out.find("<clear 4>").expect(&out);
        assert!(out[clear..].starts_with("<clear 4>\x1b[3Cef"), "{out:?}");
    }

    #[test]
    fn blanks_old_text_under_a_new_region_past_an_uncertain_cluster() {
        let mut screen = new_screen(8, 2);
        screen.set_str((0, 0), "abcdefgh", crate::style::Style::default());
        screen.set_cell((0, 0), &Cell::new("\u{2764}\u{fe0f}", 1));
        frame(&mut screen);

        // The row ends in a placement cell, so the repaint cannot erase it.
        screen.set_str((1, 0), "X", crate::style::Style::default());
        screen.place(Position::new(4, 0), Probe::new(1, 4, 1));
        screen.set_cell((6, 0), &Cell::new("Z", 1));
        let out = frame(&mut screen);
        assert!(out.contains("Xcd  Z "), "{out:?}");
    }

    #[test]
    fn keeps_a_payload_out_of_a_repaint_past_an_uncertain_cluster() {
        let mut screen = new_screen(8, 2);
        screen.set_str((0, 0), "abcdefgh", crate::style::Style::default());
        screen.set_cell((0, 0), &Cell::new("\u{2764}\u{fe0f}", 1));
        screen.place(Position::new(4, 0), Probe::new(1, 2, 1));
        frame(&mut screen);

        // The repaint skips the payload, so no text lands in it before its
        // clear.
        screen.set_str((1, 0), "X", crate::style::Style::default());
        screen.set_str((6, 0), "GH", crate::style::Style::default());
        let out = frame(&mut screen);
        assert!(out.contains("Xcd\x1b[1;7HGH"), "{out:?}");
    }

    #[test]
    fn moves_to_a_clear_past_an_uncertain_cluster() {
        let mut screen = new_screen(12, 2);
        screen.set_cell((0, 0), &Cell::new("\u{2764}\u{fe0f}", 1));
        screen.place(Position::new(1, 0), Probe::new(1, 3, 1));
        frame(&mut screen);

        screen.set_str((1, 0), "abc", crate::style::Style::default());
        let out = frame(&mut screen);
        // A walk over the cluster ends where the terminal draws it, which
        // can be past the payload's column.
        let clear = out.find("<clear 1>").expect(&out);
        assert!(!out[..clear].contains('\u{2764}'), "{out:?}");
    }

    #[test]
    fn writes_text_over_the_payload_after_it() {
        let mut screen = new_screen(8, 3);
        let probe = Probe::new(1, 3, 2);
        screen.place(Position::new(2, 1), probe.clone());
        screen.set_cell((3, 2), &Cell::new("X", 1));
        let out = frame(&mut screen);
        let draw = out.find("<draw 1>").expect(&out);
        let text = out.rfind('X').expect(&out);
        assert!(draw < text, "{out:?}");
        assert!(!probe.draws()[0].complete);
    }

    #[test]
    fn redraws_when_an_area_cell_changes() {
        let mut screen = new_screen(8, 3);
        let probe = Probe::new(1, 3, 2);
        screen.place(Position::new(2, 1), probe.clone());
        frame(&mut screen);
        probe.draws();

        screen.set_cell((3, 1), &Cell::new("X", 1));
        let out = frame(&mut screen);
        let clear = out.find("<clear 1>").expect(&out);
        let draw = out.find("<draw 1>").expect(&out);
        assert!(
            clear < draw && draw < out.rfind('X').expect(&out),
            "{out:?}"
        );

        // Text over text changes no cell of the payload.
        screen.set_cell((3, 1), &Cell::new("Y", 1));
        let out = frame(&mut screen);
        assert!(out.contains('Y') && !out.contains("<clear"), "{out:?}");
        assert!(!out.contains("<draw"), "{out:?}");

        // The removed overlay brings back the complete payload.
        screen.place(Position::new(2, 1), probe.clone());
        probe.draws();
        let out = frame(&mut screen);
        assert!(out.contains("<draw 1>"), "{out:?}");
        assert!(probe.draws()[0].complete);
    }

    #[test]
    fn clears_a_removed_region_and_blanks_its_area() {
        let mut screen = new_screen(8, 3);
        let probe = Probe::new(7, 2, 1);
        screen.set_cell((0, 0), &Cell::new("A", 1));
        screen.place(Position::new(3, 0), probe.clone());
        frame(&mut screen);

        screen.clear();
        screen.set_cell((0, 0), &Cell::new("A", 1));
        let out = frame(&mut screen);
        assert!(out.contains("<clear 7>"), "{out:?}");
        assert!(!out.contains("<draw"), "{out:?}");
        let clear = out.find("<clear 7>").unwrap();
        assert!(out[clear..].contains("  "), "{out:?}");

        let out = frame(&mut screen);
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn clears_a_moved_region_before_its_draw() {
        let mut screen = new_screen(8, 3);
        let probe = Probe::new(3, 2, 1);
        screen.place(Position::new(0, 0), probe.clone());
        frame(&mut screen);

        screen.clear();
        screen.place(Position::new(4, 2), probe.clone());
        let out = frame(&mut screen);
        assert_eq!(out.matches("<clear 3>").count(), 1, "{out:?}");
        assert_eq!(out.matches("<draw 3>").count(), 1, "{out:?}");
        assert!(out.find("<clear 3>") < out.find("<draw 3>"), "{out:?}");
    }

    #[test]
    fn jumps_over_equal_region_cells_between_changes() {
        let mut screen = new_screen(20, 1);
        screen.set_cell((0, 0), &Cell::new("a", 1));
        screen.place(Position::new(2, 0), Probe::new(1, 2, 1));
        screen.set_cell((4, 0), &Cell::new("b", 1));
        frame(&mut screen);

        screen.set_cell((0, 0), &Cell::new("x", 1));
        screen.set_cell((4, 0), &Cell::new("y", 1));
        let out = frame(&mut screen);
        assert!(!out.contains("<draw"), "{out:?}");
        assert!(out.contains('x') && out.contains('y'), "{out:?}");
        assert!(!out.contains("x   y"), "{out:?}");
    }

    #[test]
    fn draws_a_chain_of_overlapping_regions_from_the_bottom() {
        let mut screen = new_screen(10, 5);
        // Each region covers part of the one before it, and the scan meets
        // the top one first. Text covers part of the top one too.
        let probes = [
            Probe::new(1, 4, 3),
            Probe::new(2, 4, 3),
            Probe::new(3, 4, 3),
        ];
        for (index, probe) in probes.iter().enumerate() {
            let index = index as u16;
            screen.place(Position::new(index * 2, 2 - index), probe.clone());
        }
        screen.set_cell((7, 0), &Cell::new("X", 1));
        let out = frame(&mut screen);
        let order: Vec<_> = (1..=3)
            .map(|id| out.find(&format!("<draw {id}>")).expect(&out))
            .collect();
        assert!(order.is_sorted(), "{out:?}");
    }

    #[test]
    fn redraws_a_region_that_a_clear_below_it_crosses() {
        let mut screen = new_screen(10, 4);
        let below = Probe::new(1, 4, 2);
        let above = Probe::new(2, 4, 2);
        screen.place(Position::new(0, 0), below.clone());
        screen.place(Position::new(2, 1), above.clone());
        frame(&mut screen);

        screen.clear();
        screen.place(Position::new(2, 1), above.clone());
        let out = frame(&mut screen);
        let clear = out.find("<clear 1>").expect(&out);
        let draw = out.find("<draw 2>").expect(&out);
        assert!(clear < draw, "{out:?}");
    }

    const FAMILY: &str = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F466}\u{200D}\u{1F466}";

    #[test]
    fn clears_and_spreads_damage_from_a_row_repaint() {
        let mut screen = new_screen(20, 3);
        screen.set_grapheme_clusters(false);
        screen.set_str((0, 0), FAMILY, crate::style::Style::default());
        screen.place(Position::new(8, 0), Probe::new(1, 4, 2));
        screen.place(Position::new(10, 1), Probe::new(2, 4, 2));
        frame(&mut screen);

        // A change after the cluster repaints row 0, which crosses region
        // 1 only. Region 2 lies on region 1, so it draws again after it.
        screen.set_cell((15, 0), &Cell::new("Z", 1));
        let out = frame(&mut screen);
        let at = |marker: &str| out.find(marker).expect(&out);
        assert!(at("<clear 1>") < at("<draw 1>"), "{out:?}");
        assert!(at("<clear 2>") < at("<draw 2>"), "{out:?}");
        assert!(at("<draw 1>") < at("<draw 2>"), "{out:?}");
        // The repaint moves past region 1 instead of writing over it, so
        // `Z` keeps its column when the terminal draws the cluster narrow.
        assert!(out.contains(&format!("{FAMILY}\x1b[")), "{out:?}");
    }

    #[test]
    fn redraws_a_region_that_grows_under_the_same_id() {
        let mut screen = new_screen(8, 3);
        screen.place(Position::new(0, 0), Probe::new(1, 2, 1));
        frame(&mut screen);

        let grown = Probe::new(1, 3, 1);
        screen.place(Position::new(0, 0), grown.clone());
        let out = frame(&mut screen);
        assert!(out.contains("<clear 1>"), "{out:?}");
        assert_eq!(grown.draws().len(), 1, "{out:?}");
    }

    #[test]
    fn blanks_the_cells_that_a_shrinking_region_leaves() {
        let mut screen = new_screen(8, 3);
        screen.place(Position::new(0, 0), Probe::new(1, 3, 1));
        frame(&mut screen);

        // The cell at column 2 keeps the old placement after the shrink.
        screen.place(Position::new(0, 0), Probe::new(1, 2, 1));
        let out = frame(&mut screen);
        let clear = out.find("<clear 1>").expect(&out);
        assert!(out[clear..].contains("\x1b[3G "), "{out:?}");
    }

    #[test]
    fn moves_the_resting_cursor_without_writing_over_a_region() {
        let mut screen = new_screen(20, 3);
        screen.set_grapheme_clusters(false);
        screen.set_str((0, 0), FAMILY, crate::style::Style::default());
        screen.place(Position::new(8, 0), Probe::new(1, 4, 1));
        screen.set_cursor_position(Position::new(14, 0));
        let out = frame(&mut screen);
        let draw = out.find("<draw 1>").expect(&out);
        assert!(!out[draw..].contains(FAMILY), "{out:?}");
    }

    #[test]
    fn tells_clear_whether_the_cursor_is_at_the_region() {
        let mut screen = new_screen(8, 3);
        let probe = Probe::new(1, 1, 1);
        screen.place(Position::new(0, 2), probe.clone());
        frame(&mut screen);

        screen.clear();
        screen.place(Position::new(1, 2), probe.clone());
        frame(&mut screen);
        assert!(probe.clears.lock().unwrap()[0].at_origin);

        // The shrink removes the row of the region's last top-left cell.
        screen.resize_height(2);
        frame(&mut screen);
        assert!(!probe.clears.lock().unwrap()[1].at_origin);
    }

    #[test]
    fn normalizes_cursor_before_an_offscreen_clear() {
        for unknown in [false, true] {
            let mut screen = new_screen(8, 3);
            let probe = Probe::new(1, 1, 1);
            screen.place(Position::new(0, 2), probe.clone());
            frame(&mut screen);

            if unknown {
                screen.invalidate_tracked_cursor();
            } else {
                screen.set_cell((7, 0), &Cell::new("X", 1));
                frame(&mut screen);
            }
            screen.resize_height(2);
            let out = frame(&mut screen);

            let clear = probe.clears.lock().unwrap();
            assert_eq!(clear.len(), 1);
            assert!(!clear[0].at_origin);
            assert!(out.contains("\r<clear 1>"), "{out:?}");
        }
    }

    #[derive(Debug, Default)]
    struct Failing {
        draw_fails: AtomicBool,
        clear_fails: AtomicBool,
        draws: AtomicU32,
        clears: AtomicU32,
    }

    impl Failing {
        fn new(draw_fails: bool, clear_fails: bool) -> Arc<Self> {
            let failing = Self::default();
            failing.fail(draw_fails, clear_fails);
            Arc::new(failing)
        }

        fn fail(&self, draw: bool, clear: bool) {
            self.draw_fails.store(draw, Ordering::Relaxed);
            self.clear_fails.store(clear, Ordering::Relaxed);
        }
    }

    impl Region for Failing {
        fn id(&self) -> u64 {
            9
        }

        fn size(&self) -> Size {
            Size::new(2, 1)
        }

        fn draw(&self, out: &mut dyn Write, _ctx: &DrawContext) -> io::Result<()> {
            self.draws.fetch_add(1, Ordering::Relaxed);
            if self.draw_fails.load(Ordering::Relaxed) {
                out.write_all(b"partial")?;
                return Err(io::Error::other("draw failed"));
            }
            out.write_all(b"<draw 9>")
        }

        fn clear(&self, out: &mut dyn Write, _ctx: &ClearContext) -> io::Result<()> {
            self.clears.fetch_add(1, Ordering::Relaxed);
            if self.clear_fails.load(Ordering::Relaxed) {
                out.write_all(b"partial")?;
                return Err(io::Error::other("clear failed"));
            }
            Ok(())
        }
    }

    fn render_err(screen: &mut Screen<Vec<u8>>) -> (String, String) {
        screen.writer_mut().clear();
        let error = screen.render().unwrap_err().to_string();
        (error, String::from_utf8(screen.writer().clone()).unwrap())
    }

    #[test]
    fn returns_a_draw_error_after_the_frame() {
        let mut screen = new_screen(8, 2);
        let failing = Failing::new(true, false);
        screen.place(Position::new(1, 0), failing.clone());
        screen.set_cell((0, 1), &Cell::new("A", 1));
        let (error, out) = render_err(&mut screen);
        assert_eq!(error, "draw failed");
        assert!(!out.contains("partial"), "{out:?}");
        assert!(out.contains('A'), "{out:?}");

        // The failed region counts as drawn.
        screen.set_cell((5, 1), &Cell::new("Z", 1));
        let out = frame(&mut screen);
        assert!(out.contains('Z') && !out.contains("partial"), "{out:?}");
        assert_eq!(failing.draws.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn returns_a_clear_error_and_draws_at_the_new_place() {
        let mut screen = new_screen(8, 3);
        let failing = Failing::new(false, true);
        screen.place(Position::new(0, 0), failing.clone());
        frame(&mut screen);

        screen.clear();
        screen.place(Position::new(4, 2), failing.clone());
        let (error, out) = render_err(&mut screen);
        assert_eq!(error, "clear failed");
        assert!(!out.contains("partial"), "{out:?}");
        assert!(out.contains("<draw 9>"), "{out:?}");

        // The old place counts as cleared.
        screen.set_cell((0, 1), &Cell::new("Z", 1));
        assert!(frame(&mut screen).contains('Z'));
        assert_eq!(failing.clears.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn returns_the_first_error_of_the_frame() {
        let mut screen = new_screen(8, 3);
        let failing = Failing::new(false, false);
        screen.place(Position::new(0, 0), failing.clone());
        frame(&mut screen);

        failing.fail(true, true);
        screen.clear();
        screen.place(Position::new(4, 2), failing.clone());
        let (error, out) = render_err(&mut screen);
        assert_eq!(error, "clear failed");
        assert!(!out.contains("partial"), "{out:?}");
    }

    #[test]
    fn writes_blanks_for_a_region_that_does_not_fit() {
        let mut screen = new_screen(8, 3);
        let probe = Probe::new(1, 4, 2);
        screen.set_cell((6, 2), &Cell::new("X", 1));
        screen.set_cell((7, 2), &Cell::new("Y", 1));
        frame(&mut screen);

        screen.place(Position::new(6, 2), probe.clone());
        let out = frame(&mut screen);
        assert!(!out.contains("<draw"), "{out:?}");
        assert_eq!(out.matches(' ').count(), 2, "{out:?}");
        assert!(probe.draws().is_empty());

        // A region whose top-left cell is off the surface is not drawn.
        let mut other = new_screen(8, 3);
        let mut view = crate::buffer::View::new(&mut other, crate::layout::Rect::new(0, 1, 8, 2));
        view.place(Position::new(0, 0), probe.clone());
        let out = frame(&mut other);
        assert!(!out.contains("<draw 1>"), "{out:?}");
    }

    #[test]
    fn skips_scrolling_and_clears_while_a_region_is_on_the_screen() {
        let lines = |screen: &mut Screen<Vec<u8>>, first: usize| {
            screen.clear();
            for y in 0..10u16 {
                let text = format!("line {} of the list", first + usize::from(y));
                for (x, ch) in text.chars().enumerate() {
                    screen.set_cell((x as u16, y), &Cell::new(ch.to_string(), 1));
                }
            }
        };
        for with_region in [false, true] {
            let mut screen = new_screen(30, 12);
            screen.set_scroll_optimize(true);
            screen.set_synchronized_output(true);
            let probe = Probe::new(1, 2, 1);
            lines(&mut screen, 0);
            if with_region {
                screen.place(Position::new(25, 11), probe.clone());
            }
            frame(&mut screen);
            probe.draws();

            lines(&mut screen, 1);
            if with_region {
                screen.place(Position::new(25, 11), probe.clone());
            }
            let out = frame(&mut screen);
            // A scroll writes only the new bottom line.
            let scrolled = out.matches("line ").count() == 1;
            assert_eq!(scrolled, !with_region, "{out:?}");
            assert!(probe.draws().is_empty());

            if with_region {
                // The screen erase removes the payload in place of `clear`.
                screen.invalidate();
                let out = frame(&mut screen);
                assert!(
                    out.contains("<draw 1>") && !out.contains("<clear"),
                    "{out:?}"
                );
            }
        }
    }

    #[test]
    fn clears_a_region_that_a_commit_splits() {
        let mut screen = Screen::new(Vec::new(), (4, 3));
        let probe = Probe::new(4, 2, 2);
        screen.place(Position::ORIGIN, probe.clone());
        frame(&mut screen);

        screen.writer_mut().clear();
        screen.commit_rows(1).unwrap();
        let out = frame(&mut screen);
        assert!(out.contains("<clear 4>"), "{out:?}");
        assert!(!out.contains("<draw"), "{out:?}");
        let clears = probe.clears.lock().unwrap();
        assert!(!clears[0].at_origin, "{clears:?}");
    }

    #[test]
    fn commit_rows_drops_regions_above_the_cut() {
        let area = |id, y, height| Area {
            region: Probe::new(id, 1, height),
            origin: Position::new(0, y),
            size: Size::new(1, height),
            split: false,
            dirty: false,
            complete: true,
            above: Vec::new(),
        };
        let mut state = RegionState {
            drawn: vec![area(1, 0, 1), area(2, 2, 1), area(3, 0, 3)],
            ..RegionState::default()
        };
        assert_eq!(state.commit_rows(1), 2);
        let ids: Vec<_> = state.drawn.iter().map(Area::id).collect();
        assert_eq!(ids, [2, 3]);
        assert_eq!(state.drawn[0].origin.y, 1);
        // The split region keeps its lower rows, and the next frame
        // clears it.
        let cut = &state.drawn[1];
        assert!(cut.origin.y == 0 && cut.size.height == 2);
        let redrawn = area(3, 0, 3);
        assert!(!redrawn.same_place(cut));
    }
}
