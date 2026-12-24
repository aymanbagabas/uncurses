//! What moves take, looked up. A frame prices far more moves than it makes,
//! between the same few rows and columns over and over, and one frame uses
//! those of the last. So each is priced once.

use fearless_simd::{Simd, mask8x64, prelude::*, u8x64};

use super::super::lanes::{below, load, ones};
use super::moves::{Moves, Then, Way};
use super::*;

/// How many ways are priced at once.
pub(in crate::renderer) const LANES: usize = 64;

/// The bytes of as many ways.
pub(in crate::renderer) type Lanes = [u8; LANES];

/// More than any way takes.
pub(in crate::renderer) const NEVER: u8 = u8::MAX;

/// The bytes of the changes from one of a few things to another, such as the
/// moves between columns: each one more than it takes, or zero until someone
/// asks. None takes more than 254.
#[derive(Debug, Clone, Default)]
pub(in crate::renderer) struct Table {
    lines: usize,
    /// So many blocks for each line.
    blocks: usize,
    bytes: Vec<Lanes>,
}

impl Table {
    /// No more lines than this are kept: a change further on is priced anew.
    const MOST: usize = 512;

    pub fn new(lines: usize) -> Self {
        let lines = lines.min(Self::MOST);
        let blocks = lines.div_ceil(LANES);
        Self {
            lines,
            blocks,
            bytes: vec![[0; LANES]; lines * blocks],
        }
    }

    #[inline(always)]
    pub fn get(&mut self, from: u16, to: u16, price: impl FnOnce() -> usize) -> u8 {
        let (from, to) = (usize::from(from), usize::from(to));
        let row = self.bytes.get(from * self.blocks + to / LANES);
        match row.map(|row| row[to % LANES]) {
            Some(known) if known > 0 && to < self.lines => known - 1,
            _ => self.ask(from, to, price()),
        }
    }

    /// The changes from `from` to each place of `to`, and [`NEVER`] in the
    /// lanes past them.
    #[inline(always)]
    pub fn each<S: Simd>(
        &mut self,
        s: S,
        from: u16,
        to: &Places,
        price: impl Fn(u16) -> usize,
    ) -> u8x64<S> {
        let mut known = u8x64::splat(s, 0);
        let row = usize::from(from) * self.blocks;
        let row = self.bytes.get(row..row + self.blocks).unwrap_or(&[]);
        let (block, lane) = (load(s, &to.block), load(s, &to.lane));
        for at in ones(to.blocks) {
            if let Some(row) = row.get(at) {
                let here = block.simd_eq(at as u8);
                let here = here.select(lane, u8x64::splat(s, NEVER));
                known |= load(s, row).swizzle_dyn_precise(here);
            }
        }
        // One less than none is more than any.
        let mut lanes = known - 1;
        for v in ones(known.simd_eq(0).to_bitmask() & below(to.count)) {
            let to = to.all[v];
            lanes.as_mut_slice()[v] = self.get(from, to, || price(to));
        }
        lanes
    }

    #[cold]
    fn ask(&mut self, from: usize, to: usize, price: usize) -> u8 {
        let price = price.min(254) as u8;
        if from.max(to) < self.lines {
            self.bytes[from * self.blocks + to / LANES][to % LANES] = price + 1;
        }
        price
    }
}

/// Up to 64 lines of a [`Table`] to look up side by side.
#[derive(Debug, Clone)]
pub(in crate::renderer) struct Places {
    count: usize,
    all: [u16; LANES],
    /// The block each is in, or [`NEVER`], and its lane there.
    block: Lanes,
    lane: Lanes,
    /// The blocks that some are in.
    blocks: u64,
}

impl Default for Places {
    fn default() -> Self {
        Self {
            count: 0,
            all: [0; LANES],
            block: [NEVER; LANES],
            lane: [0; LANES],
            blocks: 0,
        }
    }
}

impl Places {
    /// Take the places of `all` instead.
    #[inline(always)]
    pub fn set(&mut self, all: impl IntoIterator<Item = u16>) {
        (self.count, self.blocks) = (0, 0);
        self.block = [NEVER; LANES];
        for (v, place) in all.into_iter().take(LANES).enumerate() {
            let block = usize::from(place) / LANES;
            self.all[v] = place;
            self.block[v] = block as u8;
            self.lane[v] = (usize::from(place) % LANES) as u8;
            self.blocks |= 1u64.checked_shl(block as u32).unwrap_or(0);
            self.count += 1;
        }
    }

    /// Those that are `place`.
    #[inline(always)]
    pub fn at<S: Simd>(&self, s: S, place: u16) -> mask8x64<S> {
        let (block, lane) = (usize::from(place) / LANES, usize::from(place) % LANES);
        load(s, &self.block).simd_eq(block as u8) & load(s, &self.lane).simd_eq(lane as u8)
    }
}

/// Lanes worked out before, by what they are from.
#[derive(Debug, Clone, Default)]
pub(in crate::renderer) struct Known {
    /// One more than where the lanes from each place are, or zero.
    at: Vec<u8>,
    from: Vec<u16>,
    lanes: Vec<Lanes>,
}

impl Known {
    pub fn clear(&mut self) {
        for from in self.from.drain(..) {
            self.at[usize::from(from)] = 0;
        }
        self.lanes.clear();
    }

    /// The lanes from `from`, which `find` works out the first time.
    #[inline(always)]
    pub fn get<S: Simd>(&mut self, s: S, from: u16, find: impl FnOnce() -> u8x64<S>) -> u8x64<S> {
        let place = usize::from(from);
        if let Some(&at @ 1..) = self.at.get(place) {
            return load(s, &self.lanes[usize::from(at) - 1]);
        }
        let found = find();
        if self.at.len() <= place {
            self.at.resize(place + 1, 0);
        }
        self.from.push(from);
        self.lanes.push(found.to_array());
        self.at[place] = self.from.len() as u8;
        found
    }
}

/// The moves of a terminal of one size.
///
/// Each goes one [`Way`] or another, and every part of any is looked up.
#[derive(Debug, Clone)]
pub(in crate::renderer) struct Ways {
    moves: Moves,
    width: u16,
    /// Between columns, and from past the last one, where a cursor waits to
    /// wrap: only a move that names its column leaves there.
    across: Table,
    down: Table,
    /// Between rows in the first column, where a line feed keeps it even if
    /// the host returns the carriage.
    down_left: Table,
    /// The bytes to name each row, and on top of that each column.
    named_rows: Vec<u8>,
    named_columns: Vec<u8>,
}

impl Ways {
    /// The ways of `moves` on a terminal `width` by `height`.
    pub fn new(moves: Moves, width: u16, height: u16) -> Self {
        let extra = |named: Cup| (named.encoded_len() - Cup::HOME.encoded_len()) as u8;
        let row = |y| match moves.relative() {
            true => NEVER,
            false => Cup::new(y, 0).encoded_len() as u8,
        };
        Self {
            moves,
            width,
            across: Table::new(usize::from(width) + 1),
            down: Table::new(height.into()),
            down_left: Table::new(height.into()),
            named_rows: (0..height).map(row).collect(),
            named_columns: (0..width).map(|x| extra(Cup::new(0, x))).collect(),
        }
    }

    /// The table to look up moves from where `from` is on its row, the line
    /// for there, and what one takes. Only the terminal knows where a
    /// drifting cursor is.
    #[inline(always)]
    fn columns(&mut self, from: Cursor) -> Option<(&mut Table, u16, impl Fn(u16) -> usize)> {
        let (moves, width) = (self.moves, self.width);
        let x = match from {
            Cursor::At { x, .. } => x,
            Cursor::Wrapping { .. } => width,
            Cursor::Adrift { .. } => return None,
        };
        let price = move |to| {
            if x < width {
                return moves.horizontal(x, to, width).0;
            }
            let named = moves.column(to);
            named.map_or(usize::MAX, |column| column.encoded_len())
        };
        Some((&mut self.across, x, price))
    }

    /// From where `from` is on its row to column `to`.
    #[inline(always)]
    pub fn across(&mut self, from: Cursor, to: u16) -> u8 {
        self.columns(from)
            .map_or(NEVER, |(table, x, price)| table.get(x, to, || price(to)))
    }

    /// From there to each of `to`.
    #[inline(always)]
    pub fn across_each<S: Simd>(&mut self, s: S, from: Cursor, to: &Places) -> u8x64<S> {
        match self.columns(from) {
            Some((table, x, price)) => table.each(s, x, to, price),
            None => u8x64::splat(s, NEVER),
        }
    }

    /// Whether [`down`](Self::down) from the first column may take less than
    /// from another.
    #[inline(always)]
    pub fn favors_left(&self) -> bool {
        self.moves.onlcr()
    }

    /// The table to look up moves from row `from` in, in the first column if
    /// `left`, and what one takes.
    #[inline(always)]
    fn rows(&mut self, from: u16, left: bool) -> (&mut Table, impl Fn(u16) -> usize) {
        let (moves, left) = (self.moves, left && self.favors_left());
        let table = if left {
            &mut self.down_left
        } else {
            &mut self.down
        };
        (table, move |to| moves.vertical(from, to, left).0)
    }

    /// From row `from` to row `to`, in the first column if `left`.
    #[inline(always)]
    pub fn down(&mut self, from: u16, to: u16, left: bool) -> u8 {
        let (table, price) = self.rows(from, left);
        table.get(from, to, || price(to))
    }

    /// From there to each of `to`.
    #[inline(always)]
    pub fn down_each<S: Simd>(&mut self, s: S, from: u16, to: &Places, left: bool) -> u8x64<S> {
        let (table, price) = self.rows(from, left);
        table.each(s, from, to, price)
    }

    /// To row `y` by its number, in the first column.
    #[inline(always)]
    pub fn named_row(&self, y: u16) -> u8 {
        self.named_rows
            .get(usize::from(y))
            .map_or(NEVER, |&row| row)
    }

    /// Column `x` by its number on top of the row's.
    #[inline(always)]
    pub fn named_column(&self, x: u16) -> u8 {
        let column = self.named_columns.get(usize::from(x));
        column.map_or(NEVER, |&column| column)
    }

    /// The cheapest way to `(x, y)` from `from`, with `then` written there,
    /// and what it takes: the same as [`Moves::step`].
    #[inline]
    pub fn cheapest(&mut self, from: Cursor, to: (u16, u16), then: Then) -> (u8, Way) {
        let row = self.row(from, to.1, then);
        self.along(&row, to.0)
    }

    /// What the ways from `from` take to row `y`, with `then` written there.
    #[inline(always)]
    pub fn row(&mut self, from: Cursor, y: u16, then: Then) -> ToRow {
        let row = from.row();
        let left = matches!(from, Cursor::At { x: 0, .. });
        ToRow {
            from,
            wraps: Way::Wrap.leads(from, (0, y), then),
            // To the start of a row below, the carriage returns first.
            starts: Way::Kept.leads(from, (0, y), then),
            kept: self.down(row, y, left),
            returned: 1 + self.down(row, y, true),
            named: self.named_row(y),
        }
    }

    /// The cheapest way there and on to column `x`.
    #[inline(always)]
    pub fn along(&mut self, row: &ToRow, x: u16) -> (u8, Way) {
        if row.wraps && x == 0 {
            return (0, Way::Wrap);
        }
        let mut best = (NEVER, Way::Kept);
        if row.starts || x > 0 {
            best.0 = row.kept.saturating_add(self.across(row.from, x));
        }
        // From the first column, and by the column's number.
        if best.0 > row.returned.min(row.named) {
            let across = self.across(Cursor::HOME, x);
            for (cost, way) in [
                (row.returned.saturating_add(across), Way::Returned),
                (row.named.saturating_add(across), Way::NamedRow),
                (row.named.saturating_add(self.named_column(x)), Way::Named),
            ] {
                if cost < best.0 {
                    best = (cost, way);
                }
            }
        }
        best
    }
}

/// What the ways from a cursor to a row take, before they go along it.
#[derive(Debug, Clone, Copy)]
pub(in crate::renderer) struct ToRow {
    from: Cursor,
    /// Whether the wrap it waits for leads to the first column, and whether
    /// the kept column may.
    wraps: bool,
    starts: bool,
    kept: u8,
    returned: u8,
    named: u8,
}

impl ToRow {
    /// No way there takes less, wherever on the row it leads.
    #[inline(always)]
    pub fn least(&self) -> u8 {
        if self.wraps {
            return 0;
        }
        self.kept.min(self.returned).min(self.named)
    }
}
