//! Compare sparse updates with the shortest route through six or ten marks.
//!
//! Run with `cargo run -p examples --release --example render_routes`.
//! The canvas shares the screen. Only the marks may be painted. The reference
//! visits each exactly once and restores the cursor and pen of row order.
//! The last mark may be visited early if a separate return is cheaper.
//! It prices arbitrary combinations of cursor controls by Dijkstra's algorithm,
//! then solves the visit order by subset dynamic programming. No terminal is needed.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use uncurses::color::Color;
use uncurses::renderer::Optimizations;
use uncurses::renderer::{Canvas, Pen, Placement, Renderer};
use uncurses::style::Style;

const W: usize = 40;
const H: usize = 10;

// Distances from one cell with raw output and default tab stops. Construct
// edges independently of the renderer, including moves via column zero.
fn distances(start: usize) -> Vec<usize> {
    let mut d = vec![usize::MAX; W * H];
    d[start] = 0;
    let mut queue = BinaryHeap::from([Reverse((0, start))]);
    while let Some(Reverse((cost, i))) = queue.pop() {
        if cost != d[i] {
            continue;
        }
        let (x, y) = (i % W, i / W);
        let mut edge = |col, row, bytes| {
            let j = row * W + col;
            if cost + bytes < d[j] {
                d[j] = cost + bytes;
                queue.push(Reverse((d[j], j)));
            }
        };
        edge(0, y, 1); // CR
        edge(x.saturating_sub(1), y, 1); // BS
        edge(((x / 8 + 1) * 8).min(W - 1), y, 1); // HT
        if y + 1 < H {
            edge(x, y + 1, 1);
        } // LF
        if y > 0 {
            edge(x, y - 1, 2);
        } // RI
        let csi = |n: usize| if n == 1 { 3 } else { 4 + usize::from(n >= 10) };
        for col in 0..W {
            edge(col, y, csi(col + 1).min(csi(x.abs_diff(col))));
        }
        for row in 0..H {
            edge(x, row, csi(row + 1).min(csi(y.abs_diff(row))));
            if i == start {
                // CUP ignores the source, so only the first step needs it.
                edge(0, row, csi(row + 1));
                for col in 1..W {
                    edge(col, row, format!("\x1b[{};{}H", row + 1, col + 1).len());
                }
            }
        }
    }
    d
}

// (row-major cell index, color). Both RGB spellings have the same length.
type Mark = (usize, usize);
fn shortest<const N: usize>(d: &[Vec<usize>], marks: &[Mark; N]) -> (usize, usize) {
    const RGB: usize = b"\x1b[38;2;100;200;100m".len();
    let change = |a, b| if a == b { 0 } else { RGB };
    // Start at home with the default pen. State is the set of marks
    // already painted and the last one painted.
    let full = (1 << N) - 1;
    let mut dist = vec![[usize::MAX; N]; full + 1];
    for (j, &(cell, _)) in marks.iter().enumerate() {
        dist[1 << j][j] = d[0][cell] + RGB + 1;
    }
    for mask in 1..full {
        for (i, &(from, pen)) in marks.iter().enumerate() {
            let cost = dist[mask][i];
            if cost == usize::MAX {
                continue;
            }
            for (j, &(cell, color)) in marks.iter().enumerate() {
                if mask & (1 << j) == 0 {
                    let bytes = cost + d[from + 1][cell] + change(pen, color) + 1;
                    let v = &mut dist[mask | (1 << j)][j];
                    *v = (*v).min(bytes);
                }
            }
        }
    }
    let (end, color) = marks[N - 1];
    let best = marks
        .iter()
        .enumerate()
        .map(|(i, &(cell, pen))| dist[full][i] + d[cell + 1][end + 1] + change(pen, color))
        .min()
        .unwrap();
    (dist[full][N - 1], best)
}

fn main() {
    let d: Vec<_> = (0..W * H).map(distances).collect();
    measure::<6>(&d);
    measure::<10>(&d);
}

fn measure<const N: usize>(d: &[Vec<usize>]) {
    let mut state = 1234u32;
    let mut pick = |max| {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        (state >> 8) as usize % max
    };
    let pens = [Color::Rgb(100, 200, 100), Color::Rgb(200, 100, 100)]
        .map(|c| Pen::inline(&Style::new().fg(c)).unwrap());
    for (name, aligned, colored) in [
        ("aligned", true, false),
        ("aligned RGB", true, true),
        ("scattered", false, false),
        ("scattered RGB", false, true),
    ] {
        let (mut total, mut fixed, mut optimum, mut exact, mut beaten) = (0, 0, 0, 0, 0);
        for _ in 0..256 {
            let cols = [1 + pick(14), 21 + pick(16)];
            let marks: [Mark; N] = std::array::from_fn(|i| {
                let side = i % 2;
                let x = if aligned {
                    cols[side]
                } else {
                    1 + 20 * side + pick(17)
                };
                let y = 2 + i / 2;
                let color = if !colored {
                    0
                } else if aligned {
                    side
                } else {
                    pick(2)
                };
                (y * W + x, color)
            });
            let mut c = Canvas::new(W as u16, H as u16);
            c.unpaint();
            let mut r = Renderer::new();
            r.set_placement(Placement::Shared);
            r.set_optimizations(
                Optimizations::CHA | Optimizations::VPA | Optimizations::BS | Optimizations::TABS,
            );
            let mut out = Vec::new();
            r.reset_pen(&mut out);
            r.place_cursor(&c, &mut out, 0, 0);
            out.clear();
            for (cell, color) in marks {
                c.put_str((cell % W) as u16, (cell / W) as u16, "x", pens[color]);
            }
            r.render(&mut c, &mut out);
            let (pinned, best) = shortest(d, &marks);
            fixed += pinned;
            beaten += usize::from(out.len() < pinned);
            assert!(out.len() >= best);
            total += out.len();
            optimum += best;
            exact += usize::from(best == out.len());
        }
        println!(
            "{N:2} {name:16} {total:5} bytes, fixed {fixed:5}, optimum {optimum:5}, {exact:3}/256 exact, {beaten:3} beat fixed"
        );
    }
}
