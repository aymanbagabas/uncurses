use super::{Optimizations, RenderBuffer, Renderer};
use crate::cell::Cell;
use crate::color::Color;
use crate::style::Style;

fn opts_with(mut f: impl FnMut(&mut Optimizations)) -> Optimizations {
    let mut opts = Optimizations::none();
    f(&mut opts);
    opts
}

fn renderer(width: u16, height: u16, opts: Optimizations) -> Renderer {
    let mut renderer = Renderer::new();
    renderer.set_optimizations(opts);
    renderer.set_relative_cursor(false);
    renderer.last_width = width;
    renderer.last_height = height;
    renderer.cur.x = Some(0);
    renderer.cur.y = Some(0);
    renderer
}

fn buffer_with_text(width: u16, height: u16, y: u16, text: &str) -> RenderBuffer {
    let mut buf = RenderBuffer::new(width, height);
    for (x, ch) in text.chars().enumerate() {
        buf.set_cell((x as u16, y), &Cell::new(ch.to_string(), 1, Style::EMPTY));
    }
    buf.clear_touched();
    buf
}

fn set_text(buf: &mut RenderBuffer, y: u16, text: &str) {
    for (x, ch) in text.chars().enumerate() {
        buf.set_cell((x as u16, y), &Cell::new(ch.to_string(), 1, Style::EMPTY));
    }
}

fn transform_output(renderer: &mut Renderer, new_buf: &RenderBuffer) -> Vec<u8> {
    let mut out = Vec::new();
    renderer
        .transform_line(&mut out, new_buf, 0, 0, new_buf.width().saturating_sub(1))
        .unwrap();
    out
}

#[test]
fn emit_range_plain_when_no_optimizations() {
    let width = 12;
    let mut renderer = renderer(width, 1, Optimizations::none());
    renderer.cur_buf = Some(RenderBuffer::new(width, 1));

    let mut new_buf = RenderBuffer::new(width, 1);
    set_text(&mut new_buf, 0, "abcde");

    let out = transform_output(&mut renderer, &new_buf);
    assert_eq!(out, b"abcde");
}

#[test]
fn emit_range_ech_for_blank_run() {
    let width = 24;
    let mut renderer = renderer(width, 1, opts_with(|o| o.insert(Optimizations::ECH)));
    renderer.cur_buf = Some(buffer_with_text(width, 1, 0, "abcdeXXXXXXXXXXXXXXY"));

    let mut new_buf = RenderBuffer::new(width, 1);
    set_text(&mut new_buf, 0, "abcde              Z");

    let out = transform_output(&mut renderer, &new_buf);
    assert!(
        out.windows(b"\x1b[14X".len()).any(|w| w == b"\x1b[14X"),
        "expected ECH 14, got {out:?}"
    );
    assert!(
        !out.windows(b"              ".len())
            .any(|w| w == b"              ")
    );
}

#[test]
fn emit_range_plain_for_ten_blank_run_due_cursor_cost() {
    let width = 24;
    let mut renderer = renderer(width, 1, opts_with(|o| o.insert(Optimizations::ECH)));
    renderer.cur_buf = Some(buffer_with_text(width, 1, 0, "abcdeXXXXXXXXXXpqrstY"));

    let mut new_buf = RenderBuffer::new(width, 1);
    set_text(&mut new_buf, 0, "abcde          pqrstZ");

    let out = transform_output(&mut renderer, &new_buf);
    // The 10-blank middle run is shorter than `\x1b[10X` (ECH 10) so
    // it falls back to plain spaces. The 5-cell `pqrst` matching run
    // is longer than the in-place cursor-move cost, so it is jumped
    // over with a CUF rather than repainted.
    assert_eq!(out, b"\x1b[5C          \x1b[5CZ");
}

#[test]
fn emit_range_rep_for_repeated_glyph() {
    let width = 12;
    let mut renderer = renderer(width, 1, opts_with(|o| o.insert(Optimizations::REP)));
    renderer.cur_buf = Some(RenderBuffer::new(width, 1));

    let mut new_buf = RenderBuffer::new(width, 1);
    set_text(&mut new_buf, 0, "AAAAAAAA");

    let out = transform_output(&mut renderer, &new_buf);
    assert!(
        out.windows(b"A\x1b[7b".len()).any(|w| w == b"A\x1b[7b"),
        "expected REP for eight As, got {out:?}"
    );
}

#[test]
fn emit_range_rep_skipped_for_non_ascii() {
    let width = 12;
    let mut renderer = renderer(width, 1, opts_with(|o| o.insert(Optimizations::REP)));
    renderer.cur_buf = Some(RenderBuffer::new(width, 1));

    let mut new_buf = RenderBuffer::new(width, 1);
    for x in 0..8u16 {
        new_buf.set_cell((x, 0), &Cell::new("é", 1, Style::EMPTY));
    }

    let out = transform_output(&mut renderer, &new_buf);
    assert_eq!(String::from_utf8_lossy(&out), "éééééééé");
}

#[test]
fn emit_range_plain_beats_ech_for_short_blank() {
    let width = 8;
    let mut renderer = renderer(width, 1, opts_with(|o| o.insert(Optimizations::ECH)));
    renderer.cur_buf = Some(buffer_with_text(width, 1, 0, "XXcdefgY"));

    let mut new_buf = RenderBuffer::new(width, 1);
    set_text(&mut new_buf, 0, "  cdefgZ");

    let out = transform_output(&mut renderer, &new_buf);
    assert!(out.starts_with(b"  "), "expected plain spaces, got {out:?}");
    assert!(!out.windows(b"\x1b[2X".len()).any(|w| w == b"\x1b[2X"));
}

#[test]
fn emit_range_plain_beats_rep_for_short_repeat() {
    let width = 8;
    let mut renderer = renderer(width, 1, opts_with(|o| o.insert(Optimizations::REP)));
    renderer.cur_buf = Some(RenderBuffer::new(width, 1));

    let mut new_buf = RenderBuffer::new(width, 1);
    set_text(&mut new_buf, 0, "AAZ");

    let out = transform_output(&mut renderer, &new_buf);
    assert_eq!(out, b"AAZ");
}

#[test]
fn transform_no_change_emits_nothing() {
    let width = 10;
    let mut renderer = renderer(width, 1, Optimizations::none());
    let cur = buffer_with_text(width, 1, 0, "unchanged");
    renderer.cur_buf = Some(cur.clone());

    let out = transform_output(&mut renderer, &cur);
    assert!(out.is_empty(), "expected no bytes, got {out:?}");
}

#[test]
fn transform_el_0_whole_line_clear() {
    let width = 20;
    let mut renderer = renderer(width, 1, opts_with(|o| o.insert(Optimizations::BCE)));
    renderer.cur_buf = Some(buffer_with_text(width, 1, 0, "XXXXXXXXXXXXXXXXXXXX"));

    let new_buf = RenderBuffer::new(width, 1);
    let out = transform_output(&mut renderer, &new_buf);
    assert_eq!(out, b"\x1b[K");
}

#[test]
fn transform_el_0_partial_clear_from_column() {
    let width = 50;
    let mut renderer = renderer(width, 1, opts_with(|o| o.insert(Optimizations::BCE)));
    let mut cur = RenderBuffer::new(width, 1);
    let mut new_buf = RenderBuffer::new(width, 1);
    for x in 0..30u16 {
        cur.set_cell((x, 0), &Cell::new("A", 1, Style::EMPTY));
        new_buf.set_cell((x, 0), &Cell::new("A", 1, Style::EMPTY));
    }
    for x in 30..width {
        cur.set_cell((x, 0), &Cell::new("X", 1, Style::EMPTY));
    }
    cur.clear_touched();
    renderer.cur_buf = Some(cur);

    let out = transform_output(&mut renderer, &new_buf);
    assert_eq!(out, b"\x1b[1;31H\x1b[K");
}

#[test]
fn transform_dch_for_deleted_cell() {
    let width = 12;
    let mut renderer = renderer(width, 1, opts_with(|o| o.insert(Optimizations::DCH)));
    renderer.cur_buf = Some(buffer_with_text(width, 1, 0, "AXBCDEFG"));

    let mut new_buf = RenderBuffer::new(width, 1);
    set_text(&mut new_buf, 0, "ABCDEFG");

    let out = transform_output(&mut renderer, &new_buf);
    assert!(
        out.windows(b"\x1b[P".len()).any(|w| w == b"\x1b[P"),
        "expected DCH 1, got {out:?}"
    );
}

#[test]
fn transform_step4c_walkback() {
    let width = 10;
    let mut renderer = renderer(width, 1, Optimizations::none());
    renderer.cur_buf = Some(buffer_with_text(width, 1, 0, "Xbcdef"));

    let mut new_buf = RenderBuffer::new(width, 1);
    set_text(&mut new_buf, 0, "Abcdef");

    // Only the first cell differs and the cursor already rests on it, so the
    // repaint is the one character. This used to walk back over the second
    // cell as well: a zero-distance move was priced at three bytes, so
    // overwriting one extra cell looked cheaper than a move that was free.
    let out = transform_output(&mut renderer, &new_buf);
    assert_eq!(out, b"A");
}

#[test]
fn transform_pen_change_emits_sgr() {
    let width = 10;
    let mut renderer = renderer(width, 1, Optimizations::none());
    renderer.cur_buf = Some(RenderBuffer::new(width, 1));

    let mut new_buf = RenderBuffer::new(width, 1);
    let red = Style::default().fg(Color::Red);
    new_buf.set_cell((0, 0), &Cell::new("R", 1, red));

    let out = transform_output(&mut renderer, &new_buf);
    assert_eq!(out, b"\x1b[31mR");
}

#[test]
fn transform_osc8_link_open_and_close() {
    let width = 10;
    let mut renderer = renderer(width, 1, Optimizations::none());
    renderer.cur_buf = Some(RenderBuffer::new(width, 1));

    let linked_style = Style::default().link("https://example.test", "");
    let mut linked_buf = RenderBuffer::new(width, 1);
    linked_buf.set_cell((0, 0), &Cell::new("L", 1, linked_style));
    let open = transform_output(&mut renderer, &linked_buf);
    assert!(
        open.windows(b"\x1b]8;;https://example.test\x1b\\L".len())
            .any(|w| w == b"\x1b]8;;https://example.test\x1b\\L"),
        "expected OSC 8 open, got {open:?}"
    );

    let mut plain_buf = RenderBuffer::new(width, 1);
    plain_buf.set_cell((0, 0), &Cell::new("P", 1, Style::EMPTY));
    let close = transform_output(&mut renderer, &plain_buf);
    assert!(
        close
            .windows(b"\x1b]8;;\x1b\\P".len())
            .any(|w| w == b"\x1b]8;;\x1b\\P"),
        "expected OSC 8 close, got {close:?}"
    );
}

#[test]
fn reset_pen_closes_osc8_and_emits_sgr_reset() {
    let mut renderer = renderer(10, 1, Optimizations::none());
    renderer
        .cur
        .set_style(Style::default().link("https://example.test", ""));

    let mut out = Vec::new();
    renderer.reset_pen(&mut out).unwrap();
    assert!(
        out.windows(b"\x1b]8;;\x1b\\".len())
            .any(|w| w == b"\x1b]8;;\x1b\\"),
        "expected OSC 8 close, got {:?}",
        std::str::from_utf8(&out)
    );
    assert!(
        renderer.cur.style().link.is_none(),
        "link tracking should be cleared after reset_pen"
    );
}

#[test]
fn clear_bottom_uses_ed_when_bce() {
    let width = 10;
    let height = 6;
    let mut renderer = renderer(width, height, opts_with(|o| o.insert(Optimizations::BCE)));
    let mut cur = RenderBuffer::new(width, height);
    for y in 1..height {
        cur.set_cell((0, y), &Cell::new("X", 1, Style::EMPTY));
    }
    cur.clear_touched();
    renderer.cur_buf = Some(cur);

    let mut new_buf = RenderBuffer::new(width, height);
    new_buf.set_cell((0, 0), &Cell::new("A", 1, Style::EMPTY));
    let mut out = Vec::new();
    let top = renderer.clear_bottom(&mut out, &new_buf).unwrap();

    assert_eq!(top, 1);
    assert_eq!(out, b"\n\x1b[J");
}

#[test]
fn clear_bottom_without_bce_still_uses_ed_for_default_blank() {
    let width = 10;
    let height = 6;
    let mut renderer = renderer(width, height, Optimizations::none());
    let mut cur = RenderBuffer::new(width, height);
    for y in 1..height {
        cur.set_cell((0, y), &Cell::new("X", 1, Style::EMPTY));
    }
    cur.clear_touched();
    renderer.cur_buf = Some(cur);

    let mut new_buf = RenderBuffer::new(width, height);
    new_buf.set_cell((0, 0), &Cell::new("A", 1, Style::EMPTY));
    let mut out = Vec::new();
    let top = renderer.clear_bottom(&mut out, &new_buf).unwrap();

    assert_eq!(top, 1);
    assert_eq!(out, b"\n\x1b[J");
}

#[test]
fn clear_bottom_with_styled_blank() {
    let width = 8;
    let height = 4;
    let bg = Style::default().bg(Color::Blue);
    let mut blank = Cell::BLANK;
    blank.set_style(bg);
    let mut renderer = renderer(width, height, opts_with(|o| o.insert(Optimizations::BCE)));
    renderer.cur.set_style(blank.style());

    let mut cur = RenderBuffer::new(width, height);
    for y in 2..height {
        cur.set_cell((0, y), &Cell::new("X", 1, Style::EMPTY));
    }
    cur.clear_touched();
    renderer.cur_buf = Some(cur);

    let mut new_buf = RenderBuffer::new(width, height);
    set_text(&mut new_buf, 0, "top");
    for y in 1..height {
        for x in 0..width {
            new_buf.set_cell((x, y), &blank.clone());
        }
    }

    let mut out = Vec::new();
    let top = renderer.clear_bottom(&mut out, &new_buf).unwrap();
    assert_eq!(top, 1);
    assert_eq!(out, b"\n\x1b[J");
}

#[test]
fn clear_bottom_skips_ed_without_bce_for_styled_blank() {
    // Without BCE, ED would paint with the terminal's default
    // background, dropping the styled bg the buffer records. The
    // renderer must skip the ED fast path and let the per-row
    // transform emit styled spaces explicitly.
    let width = 8;
    let height = 4;
    let bg = Style::default().bg(Color::Blue);
    let mut blank = Cell::BLANK;
    blank.set_style(bg);
    let mut renderer = renderer(width, height, Optimizations::none());
    renderer.cur.set_style(blank.style());

    let mut cur = RenderBuffer::new(width, height);
    for y in 2..height {
        cur.set_cell((0, y), &Cell::new("X", 1, Style::EMPTY));
    }
    cur.clear_touched();
    renderer.cur_buf = Some(cur);

    let mut new_buf = RenderBuffer::new(width, height);
    set_text(&mut new_buf, 0, "top");
    for y in 1..height {
        for x in 0..width {
            new_buf.set_cell((x, y), &blank.clone());
        }
    }

    let mut out = Vec::new();
    let top = renderer.clear_bottom(&mut out, &new_buf).unwrap();
    assert_eq!(top, height as usize, "no rows trimmed without BCE");
    assert!(
        out.is_empty(),
        "no bytes should be emitted, got {:?}",
        std::str::from_utf8(&out)
    );
}

/// A frame whose first difference is a continuation still reaches the wire.
///
/// The column scan can stop on the second half of a cluster. Emission places
/// the cursor at that column, and a continuation writes no bytes and moves no
/// cursor, so the run was dropped and the terminal kept the frame before it.
/// Closing the run back to the cell that owns the column re-emits the whole
/// cluster instead.
#[test]
fn a_difference_on_a_continuation_re_emits_its_cluster() {
    let mut renderer = Renderer::new();
    renderer.set_optimizations(Optimizations::none());
    let mut buf = RenderBuffer::new(24, 1);
    for x in (0..24).step_by(2) {
        buf.set_cell((x, 0), &Cell::new("\u{4e16}", 2, Style::EMPTY));
    }
    let mut out = Vec::new();
    renderer.render(&mut out, &mut buf).unwrap();

    // Disturb a continuation and leave its lead alone. Reaching the row
    // directly is the only way there, because `set` leaves a continuation to
    // the cluster that owns it.
    if let Some(line) = buf.line_mut(0) {
        line[13] = {
            let mut styled_cell = Cell::CONTINUATION;
            styled_cell.set_style(Style::default().bg(Color::Red));
            styled_cell
        };
    }
    buf.touch_line(0, 13, 13);

    let mut out = Vec::new();
    renderer.render(&mut out, &mut buf).unwrap();
    let text = String::from_utf8_lossy(&out);
    assert!(
        text.contains('\u{4e16}'),
        "the cluster owning column 13 never reached the terminal: {text:?}"
    );
}

/// An insert begins past the cluster that owns the column it starts from.
///
/// The walk that finds where two rows diverge steps one column at a time and
/// stops at column zero, so it can come to rest on the second half of a
/// glyph. Inserting there starts inside that glyph and destroys it.
#[test]
fn an_insert_starts_past_the_cluster_that_owns_its_column() {
    let mut renderer = Renderer::new();
    renderer.set_optimizations(Optimizations::none());
    let mut buf = RenderBuffer::new(8, 1);
    buf.set_cell((0, 0), &Cell::new("\u{4e16}", 2, Style::EMPTY));
    buf.set_cell((2, 0), &Cell::new("a", 1, Style::EMPTY));
    let mut out = Vec::new();
    renderer.render(&mut out, &mut buf).unwrap();

    // A second cluster appears, pushing the narrow cell right. The walk back
    // from the divergence at column 2 runs to column 0, which is a lead.
    buf.set_cell((2, 0), &Cell::new("\u{4e16}", 2, Style::EMPTY));
    buf.set_cell((4, 0), &Cell::new("a", 1, Style::EMPTY));
    let mut out = Vec::new();
    renderer.render(&mut out, &mut buf).unwrap();

    // The row the terminal ends up with has to hold both clusters, so two
    // glyphs have to go out. One means the insert landed inside the first.
    let text = String::from_utf8_lossy(&out);
    assert_eq!(
        text.matches('\u{4e16}').count(),
        2,
        "expected both clusters on the wire: {text:?}"
    );
}

/// A row whose first column continues nothing still renders.
///
/// Shifting a row left can carry a wide cell off the edge and leave the
/// continuation it owned at column zero. The library documents such a row as
/// something a resize can produce, so the emitter meets one rather than
/// declaring it impossible.
#[test]
fn a_row_opening_on_an_unowned_continuation_renders() {
    let mut renderer = Renderer::new();
    renderer.set_optimizations(Optimizations::none());
    let mut buf = RenderBuffer::new(10, 1);
    for x in (0..10).step_by(2) {
        buf.set_cell((x, 0), &Cell::new("\u{4e16}", 2, Style::EMPTY));
    }
    let mut out = Vec::new();
    renderer.render(&mut out, &mut buf).unwrap();

    // The lead falls off the row and its continuation lands at column zero.
    buf.delete_cells((0u16, 0u16), 1, 10, &Cell::BLANK);
    let mut out = Vec::new();
    renderer.render(&mut out, &mut buf).unwrap();
    assert!(
        String::from_utf8_lossy(&out).contains('\u{4e16}'),
        "the row after the shift never reached the terminal"
    );
}
