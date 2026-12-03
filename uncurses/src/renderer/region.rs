//! Region payloads inside the frame pipeline.
//!
//! A frame takes this path only when the new buffer may hold placement cells
//! or the terminal still shows a region. The text-only path reads one flag.
//!
//! Each region frame runs in this order:
//!
//! 1. [`Renderer::begin_regions`] finds the regions that the new frame can
//!    draw and marks the dirty ones. Damage spreads to every region that
//!    overlaps a dirty one or an old area that this frame clears. It calls
//!    [`Region::clear`] for each region that left, moved, or is dirty, and
//!    writes the cells of each area it cleared.
//! 2. The diff loop writes changed rows as usual. Erases and overwrite
//!    moves do not cross placement cells, runs of equal cells skip
//!    placement cells, and the distinct offsets of the covered cells keep
//!    line shifts from matching across a region. A row repaint that crosses
//!    a region marks the region damaged.
//! 3. [`Renderer::end_regions`] spreads the repaint damage, clears those
//!    regions, then writes each dirty payload at its top-left cell from the
//!    bottom region up. It then writes the cells in each area that other
//!    content covers.
//!
//! An error from a region drops that region's partial payload. The frame
//! goes on, and [`Renderer::render`] returns the first error after it. An
//! area whose clear failed stays tracked as a cut area, so the next region
//! frame clears it again, and its region waits for that clear to draw.
//!
//! A region is drawable when its top-left cell is in the new buffer and its
//! whole area fits on the screen. The cells of a region that is not drawable
//! are written as blanks.

use std::io;
use std::sync::Arc;

use crate::cell::Cell;
use crate::layout::{Position, Size};
use crate::region::{ClearContext, Cleared, DrawContext, Region};
use crate::renderer::Renderer;
use crate::renderer::buffer::RenderBuffer;

/// Region bookkeeping that the renderer keeps between frames.
#[derive(Default)]
pub(crate) struct RegionState {
    /// Regions whose payload the terminal shows.
    drawn: Vec<Area>,
    /// Drawable regions of the frame that is in progress.
    frame: Vec<Area>,
    /// The erase that this frame wrote before its payloads.
    pub(crate) cleared: Cleared,
    /// `true` between `begin_regions` and `end_regions`.
    pub(crate) drawing: bool,
    /// The first error that a region returned in this frame.
    pub(crate) error: Option<io::Error>,
    /// Areas whose clear failed in this frame. A later frame clears them.
    stale: Vec<Area>,
    /// A `clear` or `draw` failed in the last frame, so the next render
    /// writes a frame even without cell changes.
    pub(super) retry: bool,
}

#[derive(Clone)]
struct Area {
    region: Arc<dyn Region>,
    origin: Position,
    size: Size,
    dirty: bool,
    /// Damage from a row repaint, which arrives after the plan.
    late: bool,
    complete: bool,
    /// The rows above this area moved into scrollback, or its clear
    /// failed, so the terminal shows only part of the payload.
    cut: bool,
    /// The regions whose cells are in this area. They draw after it.
    above: Vec<u64>,
}

impl Area {
    fn id(&self) -> u64 {
        self.region.id()
    }

    fn rows(&self) -> std::ops::Range<u16> {
        self.origin.y..self.origin.y + self.size.height
    }

    fn columns(&self) -> std::ops::Range<u16> {
        self.origin.x..self.origin.x + self.size.width
    }

    fn same_place(&self, other: &Area) -> bool {
        !other.cut
            && self.id() == other.id()
            && self.origin == other.origin
            && self.size == other.size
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
    /// stays as a cut area, so the next frame clears it.
    #[cold]
    #[inline(never)]
    pub(crate) fn commit_rows(&mut self, count: u16) {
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
            area.cut = true;
            true
        });
    }

    /// Mark the drawable regions that reach column `from` or past it on
    /// row `y` as damaged. `end_regions` clears and redraws them.
    #[cold]
    pub(crate) fn damage_row(&mut self, y: u16, from: u16) {
        for area in &mut self.frame {
            if !area.dirty && area.rows().contains(&y) && area.columns().end > from {
                area.late = true;
            }
        }
    }

    /// Return whether `old` gets a clear in this frame.
    fn clears(&self, old: &Area) -> bool {
        !self
            .frame
            .iter()
            .any(|area| !area.dirty && area.same_place(old))
    }

    /// Mark every region that overlaps a region with damage, or an old
    /// area that `begin_regions` clears, until nothing changes. A payload
    /// or a clear can cover the cells of each region it overlaps.
    fn spread(&mut self, late: bool) {
        let damaged = |area: &Area| if late { area.late } else { area.dirty };
        let mut spread = true;
        while spread {
            spread = false;
            for index in 0..self.frame.len() {
                let area = &self.frame[index];
                if area.dirty || area.late {
                    continue;
                }
                let hit = self
                    .frame
                    .iter()
                    .any(|other| damaged(other) && other.overlaps(area))
                    || (!late
                        && self
                            .drawn
                            .iter()
                            .any(|old| old.overlaps(area) && self.clears(old)));
                if hit {
                    let area = &mut self.frame[index];
                    if late {
                        area.late = true;
                    } else {
                        area.dirty = true;
                    }
                    spread = true;
                }
            }
        }
    }

    /// Return the order in which the regions draw. A region draws before
    /// each region whose cells are in its area. Regions that cover each
    /// other in turn keep the scan order.
    fn draw_order(&self) -> Vec<usize> {
        let mut left: Vec<usize> = (0..self.frame.len()).collect();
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

    fn record(&mut self, result: io::Result<()>) -> bool {
        match result {
            Ok(()) => true,
            Err(error) => {
                self.error.get_or_insert(error);
                false
            }
        }
    }

    /// Return whether `cell` at `pos` is part of a drawable region.
    pub(crate) fn covers(&self, cell: &Cell, pos: Position) -> bool {
        let Some(placement) = cell.placement() else {
            return false;
        };
        let id = placement.region().id();
        let offset = placement.offset();
        self.frame.iter().any(|area| {
            area.id() == id
                && offset.x < area.size.width
                && offset.y < area.size.height
                && area.origin.x.checked_add(offset.x) == Some(pos.x)
                && area.origin.y.checked_add(offset.y) == Some(pos.y)
        })
    }
}

impl Renderer {
    /// Return whether a region `clear` or `draw` failed in the last frame.
    pub(crate) fn regions_need_retry(&self) -> bool {
        self.regions.retry
    }

    fn region_cursor_position(&self) -> Option<Position> {
        if self.cur.at_phantom {
            return None;
        }
        Some(Position::new(self.cur.x?, self.cur.y?))
    }

    fn record_region_cursor(&mut self, position: Option<Position>) {
        match position {
            Some(position) => {
                self.cur.set_pos(position);
                self.cur.at_phantom = false;
            }
            None => {
                self.cur.at_phantom = false;
                self.invalidate_cursor();
            }
        }
    }

    /// Plan the region work of this frame and remove the regions that left.
    #[cold]
    #[inline(never)]
    pub(super) fn begin_regions(
        &mut self,
        out: &mut Vec<u8>,
        new_buf: &mut RenderBuffer,
    ) -> io::Result<()> {
        let width = new_buf.width();
        let height = new_buf.height();
        let mut state = std::mem::take(&mut self.regions);
        state.frame.clear();
        state.drawing = true;

        let mut any = false;
        for y in 0..height {
            for (x, cell) in new_buf.line(y).unwrap().iter().enumerate() {
                let Some(placement) = cell.placement() else {
                    continue;
                };
                any = true;
                let region = placement.region();
                if placement.offset() != Position::ORIGIN
                    || state.frame.iter().any(|area| area.id() == region.id())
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
                    state.frame.push(Area {
                        region: region.clone(),
                        origin,
                        size,
                        dirty: false,
                        late: false,
                        complete: false,
                        cut: false,
                        above: Vec::new(),
                    });
                }
            }
        }
        if !any {
            new_buf.set_may_have_placements(false);
        }

        let cur_buf = self.cur_buf.as_ref();
        for index in 0..state.frame.len() {
            let area = &state.frame[index];
            let id = area.id();
            let mut above = Vec::new();
            let mut complete = true;
            let mut changed = !state.drawn.iter().any(|drawn| drawn.same_place(area));
            for y in area.rows() {
                let new_line = new_buf.line(y).unwrap();
                let cur_line = cur_buf.and_then(|buf| buf.line(y));
                for x in area.columns() {
                    let cell = &new_line[usize::from(x)];
                    let pos = Position::new(x, y);
                    let owner = state
                        .covers(cell, pos)
                        .then(|| cell.placement().unwrap().region().id());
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
                    changed |= old != Some(cell) && (owns(cell) || old.is_none_or(owns));
                }
            }
            let area = &mut state.frame[index];
            area.complete = complete;
            area.dirty = changed;
            area.above = above;
        }

        state.spread(false);

        let drawn = std::mem::take(&mut state.drawn);
        let mut stale = Vec::new();
        for old in &drawn {
            if !state.clears(old) {
                continue;
            }
            // A screen erase removed the payload already.
            if state.cleared == Cleared::None
                && !self.clear_region(out, new_buf, &mut state, old)?
            {
                stale.push(old.clone());
            }
            for y in old.rows().take_while(|&y| y < height) {
                let columns = old.origin.x.min(width)..old.columns().end.min(width);
                self.put_region_cells(out, new_buf, &state, y, columns)?;
            }
        }
        // A region whose old payload stays on the screen draws after a
        // later frame clears it.
        state
            .frame
            .retain(|area| !stale.iter().any(|old| old.id() == area.id()));
        state.drawn = drawn;
        state.stale = stale;
        self.regions = state;
        Ok(())
    }

    /// Call `clear` for `area`, with the cursor at its origin when the
    /// origin is on the screen. Return `false` when it fails, and keep the
    /// area so that a later frame clears it.
    fn clear_region(
        &mut self,
        out: &mut Vec<u8>,
        new_buf: &RenderBuffer,
        state: &mut RegionState,
        area: &Area,
    ) -> io::Result<bool> {
        self.reset_pen(out)?;
        let origin = area.origin;
        let at_origin = origin.x < new_buf.width() && origin.y < new_buf.height();
        if at_origin {
            self.move_to(out, new_buf, origin.y, origin.x)?;
        }
        let mark = out.len();
        let result = area.region.clear(
            out,
            &ClearContext {
                at_origin,
                cursor: self.region_cursor_position(),
            },
        );
        let cleared = match result {
            Ok(position) => {
                self.record_region_cursor(position);
                state.record(Ok(()))
            }
            Err(error) => {
                out.truncate(mark);
                state.record(Err(error))
            }
        };
        Ok(cleared)
    }

    /// Draw the dirty regions, then write the cells over them.
    #[cold]
    #[inline(never)]
    pub(super) fn end_regions(
        &mut self,
        out: &mut Vec<u8>,
        new_buf: &RenderBuffer,
    ) -> io::Result<()> {
        let mut state = std::mem::take(&mut self.regions);
        // Damage from a row repaint arrives after the plan. Those regions
        // and the ones they overlap get a clear here, before any draw.
        state.spread(true);
        let mut failed = Vec::new();
        for index in 0..state.frame.len() {
            let area = state.frame[index].clone();
            if !area.late {
                continue;
            }
            state.frame[index].dirty = true;
            if state.cleared == Cleared::None
                && !self.clear_region(out, new_buf, &mut state, &area)?
            {
                state.stale.push(area.clone());
                failed.push(index);
            }
            for y in area.rows() {
                self.put_region_cells(out, new_buf, &state, y, area.columns())?;
            }
        }
        for index in state.draw_order() {
            let area = state.frame[index].clone();
            if !area.dirty || failed.contains(&index) {
                continue;
            }
            self.reset_pen(out)?;
            self.move_to(out, new_buf, area.origin.y, area.origin.x)?;
            let ctx = DrawContext {
                origin: area.origin,
                cleared: state.cleared,
                complete: area.complete,
            };
            let mark = out.len();
            let result = area.region.draw(out, &ctx);
            match result {
                Ok(position) => {
                    self.record_region_cursor(position);
                    state.record(Ok(()));
                }
                Err(error) => {
                    out.truncate(mark);
                    state.record(Err(error));
                    failed.push(index);
                }
            }
        }
        // A region whose draw failed shows blanks and draws again on the
        // next render.
        failed.sort_unstable();
        let failed: Vec<Area> = failed
            .into_iter()
            .rev()
            .map(|index| state.frame.remove(index))
            .collect();
        for area in &failed {
            for y in area.rows() {
                self.put_region_cells(out, new_buf, &state, y, area.columns())?;
            }
        }
        for area in state.frame.iter().filter(|area| area.dirty) {
            for y in area.rows() {
                if !area.complete {
                    self.put_region_cells(out, new_buf, &state, y, area.columns())?;
                }
                let columns = usize::from(area.origin.x)..usize::from(area.columns().end);
                if let (Some(cur), Some(new_line)) = (self.cur_buf.as_mut(), new_buf.line(y))
                    && let Some(cur_line) = cur.line_mut(y)
                    && columns.end <= cur_line.len()
                {
                    cur_line[columns.clone()].clone_from_slice(&new_line[columns]);
                }
            }
        }
        for area in &mut state.frame {
            area.dirty = false;
            area.late = false;
        }
        state.retry = !failed.is_empty() || !state.stale.is_empty();
        let mut stale = std::mem::take(&mut state.stale);
        for area in &mut stale {
            area.cut = true;
        }
        state.drawn = std::mem::take(&mut state.frame);
        state.drawn.append(&mut stale);
        state.cleared = Cleared::None;
        state.drawing = false;
        self.regions = state;
        Ok(())
    }

    /// Write each cell of `columns` on row `y` that no drawable region covers.
    fn put_region_cells(
        &mut self,
        out: &mut Vec<u8>,
        new_buf: &RenderBuffer,
        state: &RegionState,
        y: u16,
        columns: std::ops::Range<u16>,
    ) -> io::Result<()> {
        let Some(line) = new_buf.line(y) else {
            return Ok(());
        };
        let (width, height) = (self.last_width, self.last_height);
        let mut x =
            crate::renderer::transform::emit::cluster_start(line, usize::from(columns.start));
        let end = usize::from(columns.end).min(line.len());
        while x < end {
            let cell = &line[x];
            if cell.is_continuation() {
                x += 1;
                continue;
            }
            let span = x..(x + usize::from(cell.width().max(1))).min(line.len());
            let pos = Position::new(x as u16, y);
            if !state.covers(cell, pos) {
                self.move_to(out, new_buf, y, pos.x)?;
                self.emit_cell(out, cell, width, height)?;
                if self.width_is_uncertain(cell) {
                    self.cur.x = None;
                }
                if let Some(old) = self.cur_buf.as_mut().and_then(|buf| buf.line_mut(y))
                    && span.end <= old.len()
                {
                    old[span.clone()].clone_from_slice(&line[span.clone()]);
                }
            }
            x = span.end;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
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
        fail_clear: AtomicBool,
        cursor_report: Mutex<CursorReport>,
    }

    #[derive(Clone, Copy, Debug)]
    enum CursorReport {
        Origin,
        Position(Position),
        Unknown,
    }

    impl Probe {
        fn new(id: u64, width: u16, height: u16) -> Arc<Self> {
            Arc::new(Self {
                id,
                size: Size::new(width, height),
                draws: Mutex::default(),
                clears: Mutex::default(),
                fail_clear: AtomicBool::new(false),
                cursor_report: Mutex::new(CursorReport::Origin),
            })
        }

        fn report_cursor(&self, report: CursorReport) {
            *self.cursor_report.lock().unwrap() = report;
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

        fn draw(&self, out: &mut dyn Write, ctx: &DrawContext) -> io::Result<Option<Position>> {
            self.draws.lock().unwrap().push(*ctx);
            write!(out, "<draw {}>", self.id)?;
            Ok(match *self.cursor_report.lock().unwrap() {
                CursorReport::Origin => Some(ctx.origin),
                CursorReport::Position(position) => Some(position),
                CursorReport::Unknown => None,
            })
        }

        fn clear(&self, out: &mut dyn Write, ctx: &ClearContext) -> io::Result<Option<Position>> {
            self.clears.lock().unwrap().push(*ctx);
            if self.fail_clear.load(Ordering::Relaxed) {
                return Err(io::Error::other("clear failed"));
            }
            write!(out, "<clear {}>", self.id)?;
            Ok(match *self.cursor_report.lock().unwrap() {
                CursorReport::Origin => ctx.cursor,
                CursorReport::Position(position) => Some(position),
                CursorReport::Unknown => None,
            })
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
    fn tracks_the_cursor_position_reported_by_draw() {
        for (report, expected) in [
            (
                CursorReport::Position(Position::new(6, 2)),
                Some(Position::new(6, 2)),
            ),
            (CursorReport::Unknown, None),
        ] {
            let mut screen = new_screen(8, 3);
            let probe = Probe::new(1, 1, 1);
            probe.report_cursor(report);
            screen.place(Position::new(0, 0), probe);

            frame(&mut screen);
            assert_eq!(screen.tracked_cursor(), expected);
        }
    }

    #[test]
    fn tracks_the_cursor_position_reported_by_clear() {
        let mut screen = new_screen(8, 3);
        let probe = Probe::new(1, 1, 1);
        screen.place(Position::new(0, 0), probe.clone());
        frame(&mut screen);

        probe.report_cursor(CursorReport::Position(Position::new(6, 2)));
        screen.clear();
        let out = frame(&mut screen);
        assert!(out.contains("\x1b[H"), "{out:?}");
        assert!(!out.contains("\x1b7") && !out.contains("\x1b8"), "{out:?}");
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
    fn keeps_a_region_whose_clear_failed_until_a_clear_succeeds() {
        let mut screen = new_screen(8, 3);
        let probe = Probe::new(1, 2, 1);
        screen.place(Position::new(0, 0), probe.clone());
        frame(&mut screen);
        probe.draws();

        probe.fail_clear.store(true, Ordering::Relaxed);
        screen.clear();
        screen.place(Position::new(4, 2), probe.clone());
        screen.writer_mut().clear();
        assert_eq!(screen.render().unwrap_err().to_string(), "clear failed");
        // The old payload is still on the screen, so the region does not
        // draw at its new place.
        assert!(probe.draws().is_empty());

        // The next render retries without a cell change.
        probe.fail_clear.store(false, Ordering::Relaxed);
        let out = frame(&mut screen);
        let clear = out.find("<clear 1>").expect(&out);
        let draw = out.find("<draw 1>").expect(&out);
        assert!(clear < draw, "{out:?}");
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
        assert_eq!(
            probe.clears.lock().unwrap()[0].cursor,
            Some(Position::new(0, 2))
        );

        // The shrink removes the row of the region's last top-left cell.
        screen.resize_height(2);
        frame(&mut screen);
        assert!(!probe.clears.lock().unwrap()[1].at_origin);
    }

    #[test]
    fn reports_no_erase_after_an_erase_without_regions() {
        let mut screen = new_screen(8, 3);
        screen.invalidate();
        frame(&mut screen);

        let probe = Probe::new(1, 2, 1);
        screen.place(Position::new(0, 0), probe.clone());
        frame(&mut screen);
        assert_eq!(probe.draws()[0].cleared, Cleared::None);
    }

    #[derive(Debug)]
    struct Failing;

    impl Region for Failing {
        fn id(&self) -> u64 {
            9
        }

        fn size(&self) -> Size {
            Size::new(2, 1)
        }

        fn draw(&self, out: &mut dyn Write, _ctx: &DrawContext) -> io::Result<Option<Position>> {
            out.write_all(b"partial")?;
            Err(io::Error::other("draw failed"))
        }

        fn clear(&self, _out: &mut dyn Write, ctx: &ClearContext) -> io::Result<Option<Position>> {
            Ok(ctx.cursor)
        }
    }

    #[test]
    fn returns_a_draw_error_after_the_frame() {
        let mut screen = new_screen(8, 2);
        screen.place(Position::new(1, 0), Arc::new(Failing));
        screen.set_cell((0, 1), &Cell::new("A", 1));
        screen.writer_mut().clear();
        let error = screen.render().unwrap_err();
        assert_eq!(error.to_string(), "draw failed");
        let out = String::from_utf8(screen.writer().clone()).unwrap();
        assert!(!out.contains("partial"), "{out:?}");
        assert!(!out.contains("\x1b7") && !out.contains("\x1b8"), "{out:?}");
        assert!(out.contains('A'), "{out:?}");

        // The next render tries again without a cell change.
        screen.writer_mut().clear();
        assert!(screen.render().is_err());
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
    fn reports_a_screen_erase_and_skips_scrolling() {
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
            if with_region {
                assert_eq!(probe.draws()[0].cleared, Cleared::Screen);
            }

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
                screen.invalidate();
                frame(&mut screen);
                assert_eq!(probe.draws()[0].cleared, Cleared::Screen);
            }
        }
    }

    #[test]
    fn commit_rows_drops_regions_above_the_cut() {
        let area = |id, y, height| Area {
            region: Probe::new(id, 1, height),
            origin: Position::new(0, y),
            size: Size::new(1, height),
            dirty: false,
            late: false,
            complete: true,
            cut: false,
            above: Vec::new(),
        };
        let mut state = RegionState {
            drawn: vec![area(1, 0, 1), area(2, 2, 1), area(3, 0, 3)],
            ..RegionState::default()
        };
        state.commit_rows(1);
        let ids: Vec<_> = state.drawn.iter().map(Area::id).collect();
        assert_eq!(ids, [2, 3]);
        assert_eq!(state.drawn[0].origin.y, 1);
        // The split region stays, so the next frame clears it.
        let cut = &state.drawn[1];
        assert!(cut.cut && cut.origin.y == 0 && cut.size.height == 2);
        let redrawn = area(3, 0, 2);
        assert!(!redrawn.same_place(cut));
    }
}
