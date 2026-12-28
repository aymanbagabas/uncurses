//! How far rows moved, by the votes of those that changed.
//!
//! Each row that changed votes for every distance at which another shows,
//! before the frame, what it is to show. A repeat, such as a border or a
//! blank, votes for several, but the true distance collects the votes of
//! every row that moved. Votes come from hashes, so whoever acts on one
//! compares the cells first.

use std::cmp::Reverse;
use std::ops::Range;

/// The most rows one hash votes through, nearest first, which keeps a frame
/// of identical rows from costing a vote per pair, and gives the votes of
/// repeating content to its short distances.
const MAX_VOTES_PER_ROW: usize = 8;

/// The fewest votes that make a distance: one row matches by chance.
const MIN_VOTES: u32 = 2;

/// The rows that changed, whole or within a pane, by the hashes of what
/// they show and are to show.
#[derive(Debug, Clone, Default)]
pub(crate) struct Votes {
    /// By row, the two hashes, for those that changed.
    rows: Vec<Option<(u64, u64)>>,
    /// The hash of what each shows, and the row, sorted.
    shown: Vec<(u64, u16)>,
    /// `counts[height - 1 + d]` counts distance `d`.
    counts: Vec<u32>,
}

impl Votes {
    /// Start over on a frame of `height` rows.
    pub fn open(&mut self, height: usize) {
        self.rows.clear();
        self.rows.resize(height, None);
        self.shown.clear();
    }

    /// Row `y` changed. A row that stays is weak evidence of motion, so it
    /// neither votes nor is voted through.
    pub fn note(&mut self, y: usize, shown: u64, painted: u64) {
        self.rows[y] = Some((shown, painted));
        self.shown.push((shown, y as u16));
    }

    /// Whether row `y` changed.
    pub fn changed(&self, y: usize) -> bool {
        self.rows[y].is_some()
    }

    /// Whether changed row `y` is to show what changed row `from` did, going
    /// by their hashes.
    pub fn lands(&self, y: usize, from: usize) -> bool {
        matches!((self.rows[y], self.rows[from]), (Some((_, to)), Some((was, _))) if to == was)
    }

    /// The distances most rows moved, positive when content moved up: up to
    /// three that share the most votes, shortest first.
    pub fn distances(&mut self) -> impl Iterator<Item = isize> + use<> {
        let h = self.rows.len();
        self.shown.sort_unstable();
        self.counts.clear();
        self.counts.resize((2 * h).saturating_sub(1), 0);
        for (y, row) in self.rows.iter().enumerate() {
            let Some((_, painted)) = *row else { continue };
            for &(_, from) in &self.shown[nearest(&self.shown, painted, y)] {
                self.counts[h - 1 + usize::from(from) - y] += u32::from(usize::from(from) != y);
            }
        }
        let most = self.counts.iter().copied().max().unwrap_or(0);
        let mut best = [None; 3];
        if most >= MIN_VOTES {
            let distances = self.counts.iter().enumerate();
            for (at, _) in distances.filter(|&(_, &count)| count == most) {
                let mut distance = Some(at as isize - (h as isize - 1));
                // An insertion sort, which drops the longest.
                for slot in &mut best {
                    let length = |d: Option<isize>| d.map(|d| Reverse(d.unsigned_abs()));
                    if length(distance) > length(*slot) {
                        std::mem::swap(slot, &mut distance);
                    }
                }
            }
        }
        best.into_iter().flatten()
    }
}

/// Where in `shown` the rows nearest `y` stand that show `hash`.
fn nearest(shown: &[(u64, u16)], hash: u64, y: usize) -> Range<usize> {
    let first = shown.partition_point(|&(other, _)| other < hash);
    if shown.get(first).is_none_or(|&(other, _)| other != hash) {
        return 0..0;
    }
    // Rows of one hash are sorted by row: start where `y` would be.
    let last = first + shown[first..].partition_point(|&(other, _)| other == hash);
    let at = first + shown[first..last].partition_point(|&(_, row)| usize::from(row) < y);
    let below = at.saturating_sub(MAX_VOTES_PER_ROW / 2).max(first);
    below..(at + MAX_VOTES_PER_ROW / 2).min(last)
}

/// The stretch of `gains` with the highest sum, and that sum, when it is
/// more than nothing. No stretch reaches across a `None`.
pub(super) fn best_stretch(
    gains: impl Iterator<Item = Option<isize>>,
) -> Option<(Range<usize>, isize)> {
    let (mut best, mut start, mut sum) = (None, 0, 0);
    for (at, gain) in gains.enumerate() {
        if sum <= 0 {
            (start, sum) = (at, 0);
        }
        sum = gain.map_or(0, |gain| sum + gain);
        if sum > best.as_ref().map_or(0, |&(_, most)| most) {
            best = Some((start..at + 1, sum));
        }
    }
    best
}

/// How many of the first `gains` have the highest sum, and that sum: none
/// of them, when it is never more than nothing.
pub(super) fn best_start(gains: impl Iterator<Item = isize>) -> (usize, usize) {
    let (mut best, mut sum) = ((0, 0), 0);
    for (at, gain) in gains.enumerate() {
        sum += gain;
        if sum > best.1 {
            best = (at + 1, sum);
        }
    }
    (best.0, best.1 as usize)
}
