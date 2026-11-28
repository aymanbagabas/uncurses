//! Overwrite-style horizontal move candidate: when the destination row
//! is known, walking the cursor forward by re-emitting the row's own
//! cell bytes can be shorter than CUF/HPA.
//! Both passes compare complete cell presentation.

use crate::cell::Cell;
use crate::style::Style;

/// Whether `content` draws exactly `want` columns however the terminal
/// measures it.
///
/// [`overwrite_cost_with_link`] and the emit pass both travel by drawing, and neither
/// knows the width policy the row was painted under. Refusing a cell whose
/// width moves with the policy costs a cursor sequence; accepting one lands
/// the cursor somewhere the planner did not record.
fn crossable_under_every_policy(content: &str, want: usize) -> bool {
    use crate::text::WidthMode;
    // Printable ASCII is one column under every policy, and it is what the
    // planner meets on nearly every candidate, so answer it without four
    // table lookups.
    if want == 1 && content.len() == 1 {
        let b = content.as_bytes()[0];
        if b.is_ascii_graphic() || b == b' ' {
            return true;
        }
    }
    for mode in [WidthMode::Grapheme, WidthMode::Wc] {
        for eaw_wide in [false, true] {
            if usize::from(mode.grapheme_width(content, eaw_wide)) != want {
                return false;
            }
        }
    }
    true
}

/// Byte cost of re-emitting the cells in `line[from..to]` as a
/// forward-move candidate.
///
/// The cost is the summed byte length of the cells' content, which is what
/// the move writes, so it compares directly against the byte cost of a
/// cursor sequence.
///
/// Returns [`None`] when the range is not eligible. This move travels by
/// drawing, so what it draws has to span exactly the columns it claims to
/// cross, and the pen has to survive the trip:
///
/// - the range opens on a continuation, which begins inside a glyph whose
///   bytes have already gone out, so the walk would arrive a column short
/// - the last cluster in the range reaches past `to`, so drawing it would
///   carry the cursor a column too far
/// - an occupied cell has a style or link the active pen does not match,
///   which would need an interleaved pen change
/// - an occupied cell holds anything other than exactly one code point,
///   which keeps the byte cost equal to the columns crossed and keeps the
///   candidate off sequences whose rendered width a terminal may disagree
///   about
///
/// The renderer decides eligibility the same way when it emits the move,
/// and the two have to agree or the planner picks a move it cannot
/// produce.
pub(in crate::renderer) fn overwrite_cost_with_link(
    line: &[crate::cell::Cell],
    style: &crate::style::Style,
    link: Option<&std::sync::Arc<crate::style::Link>>,
    from: u16,
    to: u16,
) -> Option<usize> {
    let from = from as usize;
    let to = to as usize;
    if to > line.len() {
        return None;
    }
    // This candidate travels by drawing, so it is only usable when what it
    // draws spans exactly the columns it claims to cross. Opening inside a
    // glyph leaves nothing to draw for that column, and a last cluster
    // reaching past `to` draws a column too many; either way the cursor
    // stops somewhere other than the planner records. The same rule decides
    // eligibility in the emit pass, and the two have to agree.
    if line
        .get(from)
        .is_some_and(crate::cell::Cell::is_continuation)
    {
        return None;
    }
    let mut i = from;
    let mut cost = 0usize;
    while i < to {
        let cell = &line[i];
        if !cell.is_continuation() {
            if !cell.matches_style(style, link) {
                return None;
            }
            let content = cell.content();
            // A cell with nothing to write still owns its column, so drawing
            // it advances the cursor by nothing while the planner records a
            // column crossed. A cluster of several code points has the
            // opposite problem: it costs what it takes to write, which is
            // its bytes, and a joined emoji is closer to thirty of those
            // than to the two columns it occupies. Taking one code point at
            // a time keeps the price and the distance equal, and keeps the
            // move off sequences whose rendered width a terminal may not
            // agree about. Asking for a second code point answers both
            // without walking the rest of a long one.
            // The cell has to draw the columns the row credits it with, or
            // the walk arrives somewhere the planner did not record. A cell
            // can claim a width its content does not have: a combining mark
            // or a control character draws nothing, a narrow cell can hold a
            // wide glyph, and a wide one can hold a narrow glyph. Measuring
            // the content answers that directly, where counting code points
            // only guessed at it.
            // The policy the row was measured under is not known here, so a
            // cell is crossable only when its content draws the same number
            // of columns under every policy a terminal may be using. A cell
            // whose width is policy-dependent -- an East Asian Ambiguous
            // glyph, or a regional indicator that `Wc` and `Grapheme`
            // disagree about -- is refused rather than guessed at, because
            // guessing wrong here accepts the move instead of declining it.
            if !crossable_under_every_policy(content, usize::from(cell.width().max(1))) {
                return None;
            }
            // Beyond that, one code point at a time, which keeps the move
            // off sequences whose rendered width a terminal may not agree
            // about however the table measures them.
            let mut code_points = content.chars();
            if code_points.next().is_none() || code_points.next().is_some() {
                return None;
            }
            cost += content.len();
            let w = cell.width().max(1) as usize;
            i += w;
            continue;
        }
        // Reaching a continuation here means nothing stepped over it, so no
        // cell owns it and nothing will draw its column, while the walk
        // would still count the column as crossed.
        return None;
    }
    if i != to {
        return None;
    }
    Some(cost)
}

/// Collect the UTF-8 bytes of cells in `line[from_x..to_x]` whose
/// style matches the active pen into `out`. Returns `true` when the
/// run is compatible with the pen and the bytes have been written;
/// returns `false` (and leaves `out` unchanged) when a width>0 cell
/// would require a pen change, when the requested column range
/// extends past the row, or when either end of the range falls inside
/// a cluster.
///
/// This candidate moves the cursor by drawing, so the columns it draws
/// have to add up to the distance it claims to travel. A range starting
/// on a continuation begins inside a glyph whose bytes have already gone
/// out, so it draws one column fewer than it owes; a range whose last
/// cell reaches past `to_x` draws one more. Either leaves the terminal's
/// cursor somewhere other than where the planner recorded it, and every
/// later move inherits the error.
pub(in crate::renderer) fn collect_overwrite_bytes(
    out: &mut Vec<u8>,
    line: &[Cell],
    style: &Style,
    link: Option<&std::sync::Arc<crate::style::Link>>,
    from_x: u16,
    to_x: u16,
) -> bool {
    let from = from_x as usize;
    let to = to_x as usize;
    debug_assert!(
        to <= line.len(),
        "collect_overwrite_bytes: range {from}..{to} extends past line of length {}",
        line.len()
    );
    if to > line.len() {
        // Release builds: refuse the candidate rather than silently
        // returning a zero-byte "free" overwrite the planner will
        // happily choose over a real move.
        return false;
    }
    // A continuation here means the range opens inside a glyph the
    // terminal has already drawn, so no bytes are owed for the column and
    // the walk would arrive short.
    if line.get(from).is_some_and(Cell::is_continuation) {
        return false;
    }
    let mut i = from;
    while i < to {
        let cell = &line[i];
        if !cell.is_continuation() {
            if !cell.matches_style(style, link) {
                return false;
            }
            // Matches the cost pass, which prices this move in bytes and so
            // offers it only for a cluster of one code point. The two decide
            // eligibility together or the planner picks a move it cannot
            // emit.
            // Matches the cost pass: the cell has to draw the columns the
            // row credits it with, and it has to hold one code point.
            let content = cell.content();
            if !crossable_under_every_policy(content, usize::from(cell.width().max(1))) {
                return false;
            }
            let mut code_points = content.chars();
            if code_points.next().is_none() || code_points.next().is_some() {
                return false;
            }
            i += cell.width().max(1) as usize;
            continue;
        }
        // No cell stepped over this continuation, so none owns it and
        // nothing draws its column. Matches the cost pass.
        return false;
    }
    // Landing past `to` means the last cluster reaches beyond the range, so
    // drawing it would carry the cursor further than the move promised.
    if i != to {
        return false;
    }
    out.clear();
    let mut i = from;
    while i < to {
        let cell = &line[i];
        if !cell.is_continuation() {
            out.extend_from_slice(cell.content().as_bytes());
            i += cell.width().max(1) as usize;
            continue;
        }
        i += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cell whose rendered width moves with the terminal's width policy
    /// cannot be crossed by drawing, because the planner records
    /// `cell.width()` columns either way.
    #[test]
    fn an_overwrite_declines_a_cell_whose_width_depends_on_the_policy() {
        use crate::cell::Cell;
        use crate::style::Style;
        use crate::text::WidthMode;

        let dot = "\u{00b7}";
        assert_eq!(WidthMode::Grapheme.grapheme_width(dot, false), 1);
        assert_eq!(WidthMode::Grapheme.grapheme_width(dot, true), 2);

        let flag = "\u{1f1ef}";
        assert_eq!(WidthMode::Grapheme.grapheme_width(flag, false), 2);
        assert_eq!(WidthMode::Wc.grapheme_width(flag, false), 1);

        let style = Style::default();
        assert_eq!(
            overwrite_cost_with_link(
                &[
                    Cell::new(dot, 1, Style::EMPTY),
                    Cell::new("a", 1, Style::EMPTY)
                ],
                &style,
                None,
                0,
                2
            ),
            None,
            "ambiguous width draws two columns in a CJK locale"
        );
        assert_eq!(
            overwrite_cost_with_link(
                &[Cell::new(flag, 2, Style::EMPTY), Cell::CONTINUATION],
                &style,
                None,
                0,
                2
            ),
            None,
            "a lone regional indicator draws one column under wcwidth"
        );
        // A cell every policy agrees on is still crossable.
        assert!(
            overwrite_cost_with_link(
                &[
                    Cell::new("a", 1, Style::EMPTY),
                    Cell::new("b", 1, Style::EMPTY)
                ],
                &style,
                None,
                0,
                2
            )
            .is_some(),
            "plain ASCII must remain crossable"
        );
    }

    /// OOB ranges must refuse the candidate in release builds (and
    /// hit a debug_assert in debug). Returning `true` with zero
    /// bytes would mis-report the candidate as a free move and beat
    /// every legitimate CUF/HPA alternative.
    #[test]
    #[cfg_attr(debug_assertions, should_panic)]
    fn out_of_bounds_range_refuses_candidate() {
        let line = vec![Cell::new("a", 1, Style::EMPTY); 4];
        let style = Style::default();
        let mut out = Vec::new();
        let accepted = collect_overwrite_bytes(&mut out, &line, &style, None, 0, 8);
        assert!(!accepted, "OOB range must return false in release");
        assert!(out.is_empty());
    }

    #[test]
    fn in_bounds_pen_match_writes_bytes() {
        let line = vec![Cell::new("x", 1, Style::EMPTY); 3];
        let style = Style::default();
        let mut out = Vec::new();
        assert!(collect_overwrite_bytes(&mut out, &line, &style, None, 0, 3));
        assert_eq!(out, b"xxx");
    }
}

#[cfg(test)]
mod cluster_bounds_tests {
    use super::*;

    /// A row of two-column clusters, so column `2n` owns one and `2n + 1`
    /// is its continuation.
    fn wide_line() -> Vec<Cell> {
        let mut line = Vec::new();
        for _ in 0..5 {
            line.push(Cell::new("\u{4e16}", 2, Style::EMPTY));
            line.push(Cell::CONTINUATION);
        }
        line
    }

    /// The candidate moves the cursor by drawing, so it is only usable when
    /// what it draws spans exactly the columns it claims to cross.
    #[test]
    fn a_move_opening_inside_a_glyph_is_refused() {
        let line = wide_line();
        let mut out = Vec::new();
        // Column 1 is the second half of the cluster at 0. Its bytes went
        // out with that cluster, so there is nothing left to draw for it and
        // the walk would arrive a column short.
        assert!(!collect_overwrite_bytes(
            &mut out,
            &line,
            &Style::default(),
            None,
            1,
            6
        ));
    }

    /// The mirror: a range whose last cluster reaches past the end.
    #[test]
    fn a_move_ending_inside_a_glyph_is_refused() {
        let line = wide_line();
        let mut out = Vec::new();
        // The cluster at column 4 occupies 4 and 5, so stopping at 5 would
        // draw a glyph that carries the cursor one column past the target.
        assert!(!collect_overwrite_bytes(
            &mut out,
            &line,
            &Style::default(),
            None,
            0,
            5
        ));
    }

    /// A range covering whole clusters draws exactly the columns it crosses.
    #[test]
    fn a_move_over_whole_clusters_draws_what_it_crosses() {
        let line = wide_line();
        let mut out = Vec::new();
        assert!(collect_overwrite_bytes(
            &mut out,
            &line,
            &Style::default(),
            None,
            0,
            6
        ));
        // Three clusters of two columns each, and nothing for the
        // continuations, which the clusters already account for.
        assert_eq!(String::from_utf8_lossy(&out), "\u{4e16}\u{4e16}\u{4e16}");
    }
}

#[cfg(test)]
mod passes_agree {
    use super::*;

    /// Cells covering the shapes the planner meets: narrow, wide with its
    /// continuation, and clusters of several code points.
    fn cells() -> Vec<Cell> {
        vec![
            Cell::new("a", 1, Style::EMPTY),
            Cell::new("\u{4e16}", 2, Style::EMPTY),
            Cell::CONTINUATION,
            Cell::new("b", 1, Style::EMPTY),
            Cell::new("\u{1f1ef}\u{1f1f5}", 2, Style::EMPTY),
            Cell::CONTINUATION,
            Cell::new("e\u{301}", 1, Style::EMPTY),
            Cell::new("\u{1f468}\u{200d}\u{1f469}", 2, Style::EMPTY),
            Cell::CONTINUATION,
            Cell::new("c", 1, Style::EMPTY),
            // Cells whose content draws a different number of columns than
            // the row credits them with. Each would let the walk arrive
            // somewhere the planner did not record.
            Cell::new("", 1, Style::EMPTY),
            Cell::new("\u{301}", 1, Style::EMPTY),
            Cell::new("\u{8}", 1, Style::EMPTY),
            Cell::new("\u{4e16}", 1, Style::EMPTY),
            Cell::new("a", 2, Style::EMPTY),
        ]
    }

    /// The planner prices this move in one pass and emits it in another. A
    /// range one accepts and the other refuses makes it choose a move it
    /// cannot produce, which the assertion in `axis` reports at runtime.
    #[test]
    fn the_cost_pass_and_the_emit_pass_accept_the_same_ranges() {
        let line = cells();
        let style = Style::default();
        for from in 0..=line.len() {
            for to in from..=line.len() {
                let priced =
                    overwrite_cost_with_link(&line, &style, None, from as u16, to as u16).is_some();
                let mut out = Vec::new();
                let emitted =
                    collect_overwrite_bytes(&mut out, &line, &style, None, from as u16, to as u16);
                assert_eq!(
                    priced, emitted,
                    "range {from}..{to}: the cost pass says {priced} and the emit pass says {emitted}"
                );
            }
        }
    }

    /// What the move draws has to span exactly the columns it crosses, or
    /// the cursor stops somewhere the planner did not record.
    #[test]
    fn an_accepted_range_draws_the_columns_it_crosses() {
        let line = cells();
        let style = Style::default();
        for from in 0..=line.len() {
            for to in from..=line.len() {
                let mut out = Vec::new();
                if !collect_overwrite_bytes(&mut out, &line, &style, None, from as u16, to as u16) {
                    continue;
                }
                let drawn: usize = String::from_utf8_lossy(&out)
                    .chars()
                    .map(|c| {
                        usize::from(
                            crate::text::WidthMode::Grapheme
                                .grapheme_width(c.encode_utf8(&mut [0u8; 4]), false),
                        )
                    })
                    .sum();
                assert_eq!(drawn, to - from, "range {from}..{to} drew {drawn} columns");
            }
        }
    }
}

#[cfg(test)]
mod still_useful {
    use super::*;

    /// The rules refuse ranges that cut a glyph, not ranges that contain
    /// one. A wide cell is stepped over together with the continuation it
    /// owns, so a range covering whole clusters is still priced and still
    /// emitted.
    #[test]
    fn a_range_over_whole_wide_clusters_is_still_offered() {
        let line = vec![
            Cell::new("\u{4e16}", 2, Style::EMPTY),
            Cell::CONTINUATION,
            Cell::new("\u{754c}", 2, Style::EMPTY),
            Cell::CONTINUATION,
            Cell::new("a", 1, Style::EMPTY),
        ];
        let style = Style::default();

        // Both clusters plus the narrow cell.
        assert_eq!(overwrite_cost_with_link(&line, &style, None, 0, 5), Some(7));
        let mut out = Vec::new();
        assert!(collect_overwrite_bytes(&mut out, &line, &style, None, 0, 5));
        assert_eq!(String::from_utf8_lossy(&out), "\u{4e16}\u{754c}a");

        // And a single cluster on its own.
        assert_eq!(overwrite_cost_with_link(&line, &style, None, 0, 2), Some(3));
    }
}

#[cfg(test)]
mod width_honesty {
    use super::*;

    /// A cell has to draw the columns the row credits it with.
    ///
    /// Nothing stops a cell from claiming a width its content does not have,
    /// and this move travels by drawing, so such a cell carries the cursor
    /// somewhere other than where the planner recorded it. A combining mark
    /// and a control character draw nothing, a narrow cell can hold a wide
    /// glyph, and a wide one can hold a narrow glyph.
    #[test]
    fn a_cell_that_draws_a_width_it_does_not_claim_is_refused() {
        let style = Style::default();
        for cell in [
            Cell::new("\u{301}", 1, Style::EMPTY),
            Cell::new("\u{8}", 1, Style::EMPTY),
            Cell::new("\u{4e16}", 1, Style::EMPTY),
            Cell::new("a", 2, Style::EMPTY),
            Cell::new("", 1, Style::EMPTY),
        ] {
            let line = vec![cell.clone(), Cell::new("z", 1, Style::EMPTY)];
            let mut out = Vec::new();
            assert_eq!(
                overwrite_cost_with_link(&line, &style, None, 0, 1),
                None,
                "priced a move over {:?}",
                cell.content()
            );
            assert!(
                !collect_overwrite_bytes(&mut out, &line, &style, None, 0, 1),
                "emitted a move over {:?}",
                cell.content()
            );
        }
    }
}

#[cfg(test)]
mod unowned_continuation {
    use super::*;

    /// A continuation nothing owns is a column nothing draws.
    ///
    /// The walk steps over a continuation together with the cell that owns
    /// it, so reaching one on its own means no cell will draw that column
    /// while the move still counts it as crossed. `Buffer::resize` and the
    /// shifting operations can both leave such a row behind.
    #[test]
    fn a_range_holding_an_unowned_continuation_is_refused() {
        let style = Style::default();
        let line = vec![Cell::new("a", 1, Style::EMPTY), Cell::CONTINUATION];
        assert_eq!(overwrite_cost_with_link(&line, &style, None, 0, 2), None);
        let mut out = Vec::new();
        assert!(!collect_overwrite_bytes(
            &mut out, &line, &style, None, 0, 2
        ));

        // The same columns with an owner are still offered, and draw both.
        let owned = vec![Cell::new("\u{4e16}", 2, Style::EMPTY), Cell::CONTINUATION];
        assert_eq!(
            overwrite_cost_with_link(&owned, &style, None, 0, 2),
            Some(3)
        );
        let mut out = Vec::new();
        assert!(collect_overwrite_bytes(
            &mut out, &owned, &style, None, 0, 2
        ));
        assert_eq!(String::from_utf8_lossy(&out), "\u{4e16}");
    }
}
