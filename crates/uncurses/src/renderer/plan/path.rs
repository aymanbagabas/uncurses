//! Ordering writes: a short path through all of them, by trading places.
//!
//! What it takes to go from one write to another depends on the direction,
//! so it helps nothing to turn a stretch of the path around. The one change
//! that keeps every stretch as it runs is to have two neighboring ones trade
//! places, which joins three pairs of writes anew. [`Tour::shorten`] makes
//! the best of those changes at one write after another until none is left
//! to make.
//!
//! Everything is a byte in 64 lanes, so that all the ways on from a write
//! are weighed at once.

use fearless_simd::{Simd, prelude::*};

use super::super::lanes::{below, load, ones};
use super::super::term::{LANES, Lanes, NEVER};

/// What it takes to go from any stop to any other. Stop 0 is both where the
/// path starts and where it leads.
#[derive(Debug, Clone)]
#[repr(align(64))]
pub(super) struct Legs {
    cost: [Lanes; LANES],
    /// The same by where they lead, once [turned](Self::turn).
    back: [Lanes; LANES],
    /// The stops each one must come behind.
    behind: [u64; LANES],
}

impl Default for Legs {
    fn default() -> Self {
        Self {
            cost: [[NEVER; LANES]; LANES],
            back: [[NEVER; LANES]; LANES],
            behind: [0; LANES],
        }
    }
}

impl Legs {
    /// Take the legs from `from`, `to` each stop, which come behind no
    /// others yet.
    #[inline(always)]
    pub fn set(&mut self, from: usize, to: &Lanes) {
        self.cost[from] = *to;
        self.cost[from][from] = NEVER;
        self.behind[from] = 0;
    }

    /// Take one more leg.
    pub fn set_one(&mut self, from: usize, to: usize, cost: u8) {
        self.cost[from][to] = cost;
    }

    /// Line up the legs to each of the first `stops` stops, now that all
    /// are taken.
    #[inline(always)]
    fn turn<S: Simd>(&mut self, s: S, stops: usize) {
        /// Past so many, dealing out whole lanes is faster.
        const FEW: usize = 20;
        if stops <= FEW {
            for (u, from) in self.cost.iter().enumerate().take(stops) {
                for (to, &leg) in self.back.iter_mut().zip(from).take(stops) {
                    to[u] = leg;
                }
            }
            return;
        }
        let mut spare = [[NEVER; LANES]; LANES];
        shuffle(s, &self.cost, &mut spare);
        shuffle(s, &spare, &mut self.back);
        for _ in 0..2 {
            shuffle(s, &self.back, &mut spare);
            shuffle(s, &spare, &mut self.back);
        }
    }

    /// Have stop `v` come behind stop `first`.
    pub fn keep_behind(&mut self, first: usize, v: usize) {
        self.behind[v] |= 1 << first;
        self.cost[v][first] = NEVER;
    }
}

/// Deal the first and second half of `from` out in turns. Six rounds have
/// every row a column.
#[inline(always)]
fn shuffle<S: Simd>(s: S, from: &[Lanes; LANES], to: &mut [Lanes; LANES]) {
    let (first, second) = from.split_at(LANES / 2);
    let (to, _) = to.as_chunks_mut();
    for ((first, second), [low, high]) in first.iter().zip(second).zip(to) {
        let dealt = load(s, first).interleave(load(s, second));
        dealt.0.store_array(low);
        dealt.1.store_array(high);
    }
}

/// The order of the stops, from stop 0 round to it again.
#[derive(Debug)]
pub(super) struct Tour {
    stops: usize,
    order: Lanes,
    /// Where each stop is in it, the stop before, and the leg from that.
    place: Lanes,
    before: Lanes,
    into: Lanes,
}

/// The two stretches that trade places, `at[0]..at[1]` and `at[1]..at[2]`.
struct Trade {
    gain: i16,
    at: [usize; 3],
}

impl Tour {
    /// The first `stops` stops, as they are numbered.
    pub fn new(stops: usize) -> Self {
        debug_assert!((1..=LANES).contains(&stops));
        let order = std::array::from_fn(|i| i as u8);
        Self {
            stops,
            order,
            place: order,
            before: [0; LANES],
            into: [0; LANES],
        }
    }

    /// The stops after stop 0, in order.
    pub fn path(&self) -> &[u8] {
        &self.order[1..self.stops]
    }

    /// Join the stop at `i`, or the first one after the last, to the one
    /// before it.
    #[inline(always)]
    fn join(&mut self, legs: &Legs, i: usize) {
        let (u, v) = (self.order[i - 1], self.order[i % self.stops]);
        self.before[usize::from(v)] = u;
        self.into[usize::from(v)] = legs.cost[usize::from(u)][usize::from(v)];
    }

    /// Shorten the tour until no trade that starts at a leg changed since it
    /// was looked at gains anything.
    #[inline(always)]
    pub fn shorten<S: Simd>(&mut self, s: S, legs: &mut Legs) {
        legs.turn(s, self.stops);
        for i in 1..=self.stops {
            self.join(legs, i);
        }
        // The places whose leg on may be cut to gain, looked at in turns.
        let (mut open, mut i) = (below(self.stops), 0);
        while open != 0 {
            i = (i + open.rotate_right(i as u32).trailing_zeros() as usize) % LANES;
            open &= !(1 << i);
            let Some(Trade { at, .. }) = self.best_trade(s, legs, i) else {
                continue;
            };
            self.order[at[0]..at[2]].rotate_left(at[1] - at[0]);
            for k in at[0]..at[2] {
                self.place[usize::from(self.order[k])] = k as u8;
            }
            open |= 1 << i;
            for joint in [at[0], at[0] + at[2] - at[1], at[2]] {
                self.join(legs, joint);
                open |= 1 << (joint - 1);
            }
        }
    }

    /// The trade that gains the most among those that cut the leg on from
    /// the stop at `i`, called `t` and `a` here for `t → a`.
    ///
    /// Of three cuts `t → a`, `u → v`, and `w → d`, in the order they come,
    /// it makes `t → v`, `w → a`, and `u → d`. The leg to `v` alone must
    /// gain: around the tour, some cut of any good trade has that.
    #[inline(always)]
    fn best_trade<S: Simd>(&self, s: S, legs: &Legs, i: usize) -> Option<Trade> {
        let Self {
            stops,
            order,
            place,
            before,
            into,
        } = self;
        let cost = &legs.cost;
        let first = (i + 1) % stops;
        let (t, a) = (usize::from(order[i]), usize::from(order[first]));
        let (on, cut) = (&cost[t], into[a]);
        let near = load(s, on).simd_lt(cut).to_bitmask() & !(1 << a);
        if near == 0 {
            return None;
        }
        // The leg to `a` from before each stop, and how far on from `a` the
        // stop is.
        let back = load(s, &legs.back[a]).swizzle_dyn(load(s, before));
        let (first, wrap) = (first as u8, *stops as u8);
        let place_on = load(s, place) - first;
        let ahead = load(s, place)
            .simd_lt(first)
            .select(place_on + wrap, place_on);
        let out = load(s, into);
        let mut best = Trade {
            gain: 0,
            at: [0; 3],
        };
        for v in ones(near) {
            let from = &cost[usize::from(before[v])];
            let gained = i16::from(cut) - i16::from(on[v]) + i16::from(into[v]);
            // What `d` must gain on top, or may lose, to beat the best.
            let (spare, short) = match gained - best.gain {
                spare @ 0.. => (spare.min(255) as u8, 0),
                short => (0, -short as u8),
            };
            let gain = out.saturating_add(spare);
            let loss = load(s, from).saturating_add(back).saturating_add(short);
            let better = gain.simd_gt(loss) & ahead.simd_gt(ahead[v]);
            for d in ones(better.to_bitmask()) {
                let gain = gained + i16::from(into[d]) - i16::from(from[d]) - i16::from(back[d]);
                if gain <= best.gain {
                    continue;
                }
                // The place before stop 0 is the end of the path.
                let end = |at: u8| if at == 0 { *stops } else { at.into() };
                let mut at = [first, place[v], place[d]].map(end);
                at.sort_unstable();
                if self.may_trade(legs, at) {
                    best = Trade { gain, at };
                }
            }
        }
        (best.gain > 0).then_some(best)
    }

    /// Whether no stop of the second stretch must come behind one of the
    /// first.
    #[inline]
    fn may_trade(&self, legs: &Legs, [start, middle, end]: [usize; 3]) -> bool {
        let stops = |of: &[u8], each: &dyn Fn(usize) -> u64| {
            of.iter().fold(0, |all, &v| all | each(usize::from(v)))
        };
        let behind = stops(&self.order[middle..end], &|v| legs.behind[v]);
        behind == 0 || behind & stops(&self.order[start..middle], &|v| 1 << v) == 0
    }
}

#[cfg(test)]
mod tests {
    use fearless_simd::{Level, dispatch};

    use super::*;

    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % sides as u64) as usize
        }
    }

    fn length(legs: &Legs, path: &[usize]) -> usize {
        let pairs = std::iter::once(&0).chain(path).zip(path.iter().chain(&[0]));
        pairs.map(|(&u, &v)| usize::from(legs.cost[u][v])).sum()
    }

    /// The least any path takes: by the stops passed and the last of them.
    fn least(legs: &Legs, stops: usize) -> usize {
        let n = stops - 1;
        let mut best = vec![[usize::MAX; 8]; 1 << n];
        for passed in 1..1usize << n {
            for v in (0..n).filter(|v| passed >> v & 1 == 1) {
                let rest = passed & !(1 << v);
                if legs.behind[v + 1] >> 1 & !(rest as u64) != 0 {
                    continue;
                }
                let leg = |u: usize| usize::from(legs.cost[u][v + 1]);
                let from = (0..n).filter(|u| rest >> u & 1 == 1);
                let through = from.map(|u| best[rest][u].saturating_add(leg(u + 1)));
                best[passed][v] = if rest == 0 {
                    leg(0)
                } else {
                    through.min().unwrap()
                };
            }
        }
        let home = (0..n).map(|v| best[(1 << n) - 1][v].saturating_add(legs.cost[v + 1][0].into()));
        home.min().unwrap()
    }

    /// Through a few stops it finds the shortest path but for a few parts in
    /// a hundred, and through many it still keeps what comes behind there.
    #[test]
    fn a_tour_is_sound_and_close_to_the_shortest() {
        let level = Level::new();
        let mut dice = Dice(0x2545_f491_4f6c_dd1d);
        let (mut found, mut shortest) = (0, 0);
        for round in 0..1500 {
            let few = round % 3 > 0;
            let stops = 2 + dice.roll(if few { 7 } else { LANES - 1 });
            // Stops on a line, and some change of theirs that takes more.
            let at: Vec<_> = (0..stops).map(|_| (dice.roll(20), dice.roll(4))).collect();
            let mut legs = Legs::default();
            for u in 0..stops {
                let to = std::array::from_fn(|v| {
                    let ((x, p), Some(&(to, q))) = (at[u], at.get(v)) else {
                        return NEVER;
                    };
                    let moved = if to < x { 3 } else { to - x };
                    (moved.min(6) + if p == q { 0 } else { 4 + q }) as u8
                });
                legs.set(u, &to);
            }
            for v in 2..stops {
                if dice.roll(6) == 0 {
                    legs.keep_behind(1 + dice.roll(v - 1), v);
                }
            }
            let mut tour = Tour::new(stops);
            dispatch!(level, s => tour.shorten(s, &mut legs));
            let path: Vec<_> = tour.path().iter().map(|&v| usize::from(v)).collect();
            let mut passed = 0;
            for &v in &path {
                assert_eq!(legs.behind[v] & !passed, 0, "{v} in {path:?}");
                passed |= 1 << v;
            }
            assert_eq!(passed, below(stops) & !1);
            let came: Vec<_> = (1..stops).collect();
            assert!(length(&legs, &path) <= length(&legs, &came));
            if few {
                found += length(&legs, &path);
                shortest += least(&legs, stops);
            }
        }
        assert!(found * 100 <= shortest * 103, "{found} over {shortest}");
    }
}
