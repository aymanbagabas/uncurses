//! Short paths through independent operations. The last operation is
//! fixed. The start has no index and the cost need not be symmetric.

/// Compare the original order with one grouped by each of the caller's
/// keys, then improve the cheapest by exchanging neighbors. Small batches
/// can also afford to explore other permutations.
pub(super) fn choose<K: Ord>(
    order: &mut Vec<usize>,
    spare: &mut Vec<usize>,
    n: usize,
    keys: [&dyn Fn(usize) -> K; 2],
    cost: impl Fn(Option<usize>, usize) -> usize,
) {
    debug_assert!(n >= 3);
    let last = n - 1;
    order.clear();
    order.extend(0..n);
    if n <= SMALL {
        order[..last].sort_unstable_by_key(|&i| keys[0](i));
        search(order, cost);
        return;
    }
    let price = |path: &[usize]| {
        let mut from = None;
        let mut total = 0;
        for &i in path {
            total += cost(from, i);
            from = Some(i);
        }
        total
    };
    let mut best = price(order);
    for key in keys {
        spare.clear();
        spare.extend(0..n);
        spare[..last].sort_unstable_by_key(|&i| key(i));
        let seed = price(spare);
        if seed < best {
            best = seed;
            std::mem::swap(order, spare);
        }
    }
    // A pair can trade places without affecting any edge beyond its
    // neighbors. This admits alternating directions through a table
    // even when neither reading order nor column order captures them.
    // Two of the three current prices carry into the next window,
    // including when the previous pair traded places.
    let mut incoming = cost(None, order[0]);
    let mut middle = cost(Some(order[0]), order[1]);
    for i in 0..n - 2 {
        let prev = i.checked_sub(1).map(|j| order[j]);
        let (a, b, next) = (order[i], order[i + 1], order[i + 2]);
        let outgoing = cost(Some(b), next);
        let current = incoming + middle + outgoing;
        let back = cost(Some(b), a);
        if back < current {
            let end = cost(Some(a), next);
            if back + end < current && back + end + cost(prev, b) < current {
                order.swap(i, i + 1);
                (incoming, middle) = (back, end);
                continue;
            }
        }
        (incoming, middle) = (middle, outgoing);
    }
}

/// The last index denotes the initial state on departure and the
/// final operation on arrival. No route uses the diagonal.
fn search(order: &mut [usize], cost: impl Fn(Option<usize>, usize) -> usize) {
    let n = order.len();
    let mut edges = [[u16::MAX; SMALL]; SMALL];
    for (i, row) in edges[..n].iter_mut().enumerate() {
        for (j, slot) in row[..n].iter_mut().enumerate() {
            if i != j {
                // An edge contains at most one move and one inline
                // SGR. Even a complete path fits comfortably in u16.
                let bytes = cost((i != n - 1).then_some(i), j);
                debug_assert!(bytes < u16::MAX as usize / SMALL);
                *slot = bytes as u16;
            }
        }
    }
    // Each path uses every row and column once. Subtracting minima
    // preserves ordering and gives nonnegative lower bounds on prefixes.
    for row in &mut edges[..n] {
        let min = *row[..n].iter().min().unwrap();
        for cost in &mut row[..n] {
            *cost -= min;
        }
    }
    for j in 0..n {
        let min = edges[..n].iter().map(|row| row[j]).min().unwrap();
        for row in &mut edges[..n] {
            row[j] -= min;
        }
    }
    let price = |path: &[usize]| {
        let mut prev = n - 1;
        path.iter()
            .map(|&i| {
                let cost = edges[prev][i];
                prev = i;
                cost
            })
            .sum::<u16>()
    };

    let grouped = price(order);
    let original: [_; SMALL] = std::array::from_fn(|i| i);
    let row = price(&original[..n]);
    if row <= grouped {
        order.copy_from_slice(&original[..n]);
    }
    let best = row.min(grouped);
    if best == 0 {
        return;
    }
    let mut search = Search {
        edges,
        path: [0; SMALL],
        order,
        best,
        budget: 96,
    };
    // Prove easy cases without a table. A short search budget limits
    // speculative work, never the quality of the result.
    let last = n - 1;
    search.visit(last, (1 << last) - 1, 0, 0);
    if search.budget == 0 && search.best > 0 {
        finish(&search.edges, search.order, search.best);
    }
}

/// Complete difficult small searches with subset DP. Each lane is a
/// possible next destination. For each choice of the last vertex of a
/// subset, relax all outgoing edges at once. No predecessor table is
/// needed: a minimizing predecessor can be recovered from the prices.
const EXACT: usize = 10;

#[inline(never)]
fn finish(edges: &[[u16; SMALL]; SMALL], order: &mut [usize], bound: u16) {
    use fearless_simd::{Level, dispatch};
    TABLE.with_borrow_mut(|table| {
        dispatch!(Level::baseline(), s => finish_lanes(s, edges, order, bound, table));
    });
}

/// Lanes per row of the table: the vertices, padded to a vector.
const LANES: usize = 16;

/// Larger than any path that matters, with room to add an edge.
const INF: u16 = 0x7FFF;

thread_local! {
    /// The table of [`finish`], kept between searches: it writes every row
    /// it reads, so it never needs clearing.
    static TABLE: std::cell::RefCell<Vec<[u16; LANES]>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[inline(always)]
fn finish_lanes<S: fearless_simd::Simd>(
    s: S,
    edges: &[[u16; SMALL]; SMALL],
    order: &mut [usize],
    bound: u16,
    dp: &mut Vec<[u16; LANES]>,
) {
    use fearless_simd::{SimdBase, u16x16};
    let bound = bound.min(INF);
    let last = order.len() - 1;
    let full = (1u32 << last) - 1;
    let mut rows = [[INF; LANES]; SMALL];
    for (row, edges) in rows.iter_mut().zip(edges) {
        for (lane, &edge) in row.iter_mut().zip(edges) {
            *lane = edge.min(INF);
        }
    }
    if dp.len() <= full as usize {
        dp.resize(full as usize + 1, [INF; LANES]);
    }
    dp[0] = rows[last];
    for mask in 1..=full {
        let mut row = s.splat_u16x16(INF);
        for i in indices(mask) {
            let cost = dp[(mask ^ (1 << i)) as usize][i];
            if cost >= bound {
                continue;
            }
            // Both terms stay below `INF`, so the sum cannot wrap.
            let through = s.add_u16x16(u16x16::from_slice(s, &rows[i]), s.splat_u16x16(cost));
            row = s.min_u16x16(row, through);
        }
        row.store_slice(&mut dp[mask as usize]);
    }
    if dp[full as usize][last] >= bound {
        return;
    }
    let mut target = last;
    let mut mask = full;
    for slot in order[..last].iter_mut().rev() {
        let best = dp[mask as usize][target];
        let i = indices(mask)
            .find(|&i| dp[(mask ^ (1 << i)) as usize][i].saturating_add(rows[i][target]) == best)
            .unwrap();
        *slot = i;
        mask ^= 1 << i;
        target = i;
    }
}

/// Maximum vertices including the fixed destination. Above this size
/// we price only the seed orders and local exchanges.
const SMALL: usize = EXACT + 1;

struct Search<'a> {
    edges: [[u16; SMALL]; SMALL],
    path: [usize; SMALL],
    order: &'a mut [usize],
    best: u16,
    budget: usize,
}

/// Indices set in a mask, from lowest to highest.
#[inline]
fn indices(mut mask: u32) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let i = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(i)
    })
}

impl Search<'_> {
    fn visit(&mut self, from: usize, remaining: u32, depth: usize, cost: u16) {
        if self.budget == 0 || cost >= self.best {
            return;
        }
        self.budget -= 1;
        if remaining == 0 {
            let total = cost + self.edges[from][depth];
            if total < self.best {
                self.best = total;
                self.order[..depth].copy_from_slice(&self.path[..depth]);
                self.order[depth] = depth;
            }
            return;
        }
        // Bound the rest of the route by allowing the remaining
        // departures to choose their destinations independently.
        let destinations = remaining | (1 << (self.order.len() - 1));
        let mut bound = cost;
        for i in indices(remaining) {
            let mut cheapest = u16::MAX;
            for j in indices(destinations) {
                cheapest = cheapest.min(self.edges[i][j]);
                if cheapest == 0 {
                    break;
                }
            }
            bound += cheapest;
            if bound >= self.best {
                return;
            }
        }
        let mut left = remaining;
        while left != 0 && self.budget > 0 {
            let j = indices(left).min_by_key(|&j| self.edges[from][j]).unwrap();
            let edge = self.edges[from][j];
            if bound + edge >= self.best {
                break;
            }
            left &= !(1 << j);
            self.path[depth] = j;
            self.visit(j, remaining ^ (1 << j), depth + 1, cost + edge);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asymmetric_routes_keep_the_last_write_and_beat_both_seeds() {
        let (mut order, mut spare) = (Vec::new(), Vec::new());
        let mut state = 123u32;
        for n in [3, 6, 8, 10, SMALL, SMALL + 1, 80] {
            for _ in 0..32 {
                let prices: Vec<_> = (0..n * n)
                    .map(|_| {
                        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                        (state >> 27) as usize
                    })
                    .collect();
                let edge = |a: Option<usize>, b: usize| prices[a.unwrap_or(n - 1) * n + b];
                let price = |path: &[usize]| {
                    edge(None, path[0])
                        + path
                            .windows(2)
                            .map(|p| edge(Some(p[0]), p[1]))
                            .sum::<usize>()
                };
                let key = |i| (i % 3, i);
                let other = |i| (i % 5, n - i);
                choose(&mut order, &mut spare, n, [&key, &other], edge);
                assert_eq!(order.last(), Some(&(n - 1)));
                let mut seed: Vec<_> = (0..n).collect();
                let result = price(&order);
                assert!(result <= price(&seed));
                order.sort_unstable();
                assert_eq!(order, seed);
                seed[..n - 1].sort_by_key(|&i| key(i));
                assert!(result <= price(&seed));
                if n > SMALL {
                    seed[..n - 1].sort_by_key(|&i| other(i));
                    assert!(result <= price(&seed));
                }
                if n <= 8 {
                    assert_eq!(result, exhaustive(&mut seed, 0, &price));
                }
            }
        }
    }

    fn exhaustive(path: &mut [usize], i: usize, price: &impl Fn(&[usize]) -> usize) -> usize {
        if i == path.len() - 1 {
            return price(path);
        }
        let mut best = usize::MAX;
        for j in i..path.len() - 1 {
            path.swap(i, j);
            best = best.min(exhaustive(path, i + 1, price));
            path.swap(i, j);
        }
        best
    }
}
