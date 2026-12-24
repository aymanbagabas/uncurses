//! VT420 editing: a pane beside a sidebar scrolls by copying its cells, or
//! inside left and right margins, a block of rows slides sideways, rows that
//! repeat are copied, and the terminal shows every frame.

#[path = "support/emu.rs"]
mod emu;

use emu::count;
use uncurses::ansi::cursor::Cup;
use uncurses::ansi::emit::to_vec;
use uncurses::ansi::mode::{Mode, ResetMode, SetMode};
use uncurses::ansi::screen::{Decdc, Decic, Margins, ScrollRegion};
use uncurses::renderer::{Canvas, Optimizations, Placement, Renderer};
use uncurses::style::Style;

const W: u16 = 40;
const H: u16 = 12;
const SIDEBAR: u16 = 10;
const MARGINS: Mode = Mode::LEFT_RIGHT_MARGIN;

/// The region of rows `top` to `bottom`.
fn rows(top: u16, bottom: u16) -> ScrollRegion {
    ScrollRegion {
        top,
        bottom: Some(bottom),
    }
}

/// Row `y` of a frame whose pane is scrolled `offset` lines: a sidebar
/// entry that stays, a border, and a line of the pane.
fn row(y: u16, offset: usize) -> String {
    let line: String = "abcdefghijklmnopqrstuvwxyz0123456789"
        .chars()
        .cycle()
        .skip((usize::from(y) + offset) * 7 % 36)
        .take(usize::from(W - SIDEBAR - 1))
        .collect();
    format!("{:<10}│{line}", format!("file-{y:02}"))
}

/// The bytes of the last of `frames`, each checked on the terminal it
/// leaves, row by row.
fn last_frame(optimizations: Optimizations, frames: &[Vec<String>]) -> Vec<u8> {
    last_frame_with(optimizations, false, frames)
}

/// [`last_frame`], with synchronized output when `sync`.
fn last_frame_with(optimizations: Optimizations, sync: bool, frames: &[Vec<String>]) -> Vec<u8> {
    let mut canvas = Canvas::new(W, H);
    let mut renderer = Renderer::new();
    renderer.set_placement(Placement::Fullscreen);
    renderer.set_optimizations(optimizations);
    renderer.set_synchronized_output(sync);
    let mut term = emu::Emu::new(usize::from(W), usize::from(H), false);
    let pen = canvas.pen(&Style::new());
    let mut out = Vec::new();
    for rows in frames {
        for (y, row) in (0..).zip(rows) {
            canvas.put_str(0, y, row, pen);
        }
        out.clear();
        renderer.render(&mut canvas, &mut out);
        term.feed(&out);
        for (y, row) in rows.iter().enumerate() {
            assert_eq!(
                term.row_text(y),
                row.trim_end(),
                "row {y}: {:?}",
                out.escape_ascii().to_string()
            );
        }
    }
    assert!(term.unknown.is_empty(), "{:?}", term.unknown);
    out
}

/// The bytes that scroll the pane by a line.
fn scroll_pane(optimizations: Optimizations) -> Vec<u8> {
    let frame = |offset| (0..H).map(|y| row(y, offset)).collect();
    last_frame(optimizations, &[frame(0), frame(1)])
}

/// The bytes that turn a screen of dots into `rows`, with rectangle copies
/// and without.
fn draw_over_dots(rows: Vec<String>) -> (Vec<u8>, Vec<u8>) {
    let frames = [vec![".".repeat(usize::from(W)); usize::from(H)], rows];
    let with = |more| last_frame(Optimizations::modern() | more, &frames);
    (with(Optimizations::RECT), with(Optimizations::empty()))
}

#[test]
fn a_pane_scrolls_by_copying_its_cells() {
    let out = scroll_pane(Optimizations::modern() | Optimizations::RECT);
    let out = out.escape_ascii().to_string();
    assert!(out.contains("$v"), "{out}");
    assert!(!out.contains("file-"), "the sidebar stays: {out}");
}

#[test]
fn a_pane_scrolls_inside_left_and_right_margins() {
    let out = scroll_pane(Optimizations::modern() | Optimizations::SLRM);
    let text = out.escape_ascii().to_string();
    assert!(
        count(&out, SetMode(MARGINS)) > 0 && count(&out, ResetMode(MARGINS)) > 0,
        "{text}"
    );
    assert!(!text.contains("file-"), "the sidebar stays: {text}");
}

/// One state in four differs, so as many rows match the one above them as
/// the one below, and only comparing cells tells which way they went.
#[test]
fn a_pane_scrolls_whichever_way_its_rows_went() {
    let frame = |offset: u16| -> Vec<String> {
        let state = |y| ["sleeping", "running ", "running ", "running "][usize::from(y % 4)];
        (0..H)
            .map(|y| format!("file-{y:02} │ {}", state(y + offset)))
            .collect()
    };
    for frames in [[frame(1), frame(2)], [frame(2), frame(1)]] {
        let out = last_frame(Optimizations::modern() | Optimizations::RECT, &frames);
        let out = out.escape_ascii().to_string();
        assert!(out.contains("$v"), "{out}");
    }
}

/// Numbered lines scrolled `offset` columns sideways between a title and a
/// status line, with a scroll bar at the edge when `bar` and wide glyphs in
/// them when `wide`.
fn sideways(offset: usize, bar: bool, wide: bool) -> Vec<String> {
    let room = usize::from(W) - 3 - usize::from(bar);
    let line = |y: usize| {
        let (mut text, mut width) = (format!("{y:>2} "), 0);
        for x in offset.. {
            let letter = x * (y + 3) % 23;
            let glyph = match letter {
                0 | 7 if wide => '\u{4f60}',
                5 => ' ',
                _ => char::from(b'a' + letter as u8),
            };
            let n = if glyph == '\u{4f60}' { 2 } else { 1 };
            if width + n > room {
                break;
            }
            text.push(glyph);
            width += n;
        }
        text + &" ".repeat(room - width) + if bar { "|" } else { "" }
    };
    let mut rows: Vec<String> = (0..usize::from(H)).map(line).collect();
    rows[0] = format!("{:<40}", "title");
    rows[11] = format!("{:<40}", "status");
    rows
}

#[test]
fn a_block_of_rows_slides_sideways() {
    let with = |more, frames: &[_]| last_frame(Optimizations::modern() | more, frames);
    for (from, to, slide) in [
        (0, 8, to_vec(&Decdc::new(8))),
        (8, 0, to_vec(&Decic::new(8))),
        (3, 4, to_vec(&Decdc::new(1))),
    ] {
        let frames = [from, to].map(|offset| sideways(offset, false, false));
        let slid = with(Optimizations::HSCROLL, &frames);
        let text = slid.escape_ascii().to_string();
        assert_eq!(count(&slid, &slide[..]), 1, "{text}");
        assert_eq!(count(&slid, rows(1, H - 2)), 1, "the title stays: {text}");
        assert!(slid.len() < with(Optimizations::empty(), &frames).len());
    }
    // Margins keep the scroll bar where it is.
    let frames = [0, 8].map(|offset| sideways(offset, true, false));
    let slid = with(Optimizations::HSCROLL | Optimizations::SLRM, &frames);
    let text = slid.escape_ascii().to_string();
    let left_of_bar = Margins {
        left: 0,
        right: Some(W - 2),
    };
    assert_eq!(count(&slid, left_of_bar), 1, "{text}");
    assert_eq!(count(&slid, "|"), 0, "{text}");
    // Rows that all move need no region.
    let frames = [letters(0), letters(5)].map(|row| vec![row; usize::from(H)]);
    let slid = with(Optimizations::HSCROLL, &frames);
    let text = slid.escape_ascii().to_string();
    assert_eq!(count(&slid, Decdc::new(5)), 1, "{text}");
    assert_eq!(count(&slid, ScrollRegion::SCREEN), 0, "{text}");
}

#[test]
fn a_slide_splits_no_wide_glyph() {
    let slides = Optimizations::HSCROLL | Optimizations::SLRM;
    for bar in [false, true] {
        let frames = [0, 1, 4, 3, 9, 2, 0].map(|offset| sideways(offset, bar, true));
        for n in 2..=frames.len() {
            last_frame(Optimizations::modern() | slides, &frames[..n]);
        }
    }
}

#[test]
fn without_vt420_editing_the_pane_is_redrawn() {
    let plain = scroll_pane(Optimizations::modern());
    let text = plain.escape_ascii().to_string();
    assert!(!text.contains("$v") && !text.contains("?69h"), "{text}");
    let copied = scroll_pane(Optimizations::modern() | Optimizations::RECT);
    assert!(
        copied.len() * 4 < plain.len(),
        "{} against {}",
        copied.len(),
        plain.len()
    );
}

#[test]
fn without_margins_a_synchronized_frame_scrolls_whole_rows() {
    let frame = |offset| (0..H).map(|y| row(y, offset)).collect::<Vec<_>>();
    let scrolled = last_frame_with(Optimizations::modern(), true, &[frame(0), frame(1)]);
    let plain = scroll_pane(Optimizations::modern());
    // The sidebar moved with its rows, and is drawn again.
    let text = scrolled.escape_ascii().to_string();
    assert!(text.contains("file-"), "{text}");
    // The screen scrolls by a line feed on its last row.
    let begin = to_vec(&(SetMode(Mode::SYNCHRONIZED_OUTPUT), "\r\n"));
    assert!(scrolled.starts_with(&begin), "{text}");
    assert!(
        scrolled.len() * 3 < plain.len() * 2,
        "{} against {}",
        scrolled.len(),
        plain.len()
    );
}

/// Rows that slide apart, each beside a row that stays, slide row by row
/// or not at all: a region of one row is one xterm refuses.
#[test]
fn rows_that_slide_apart_take_no_region_of_one_row() {
    let frame = |shift: usize| {
        (0..H)
            .map(|y| match y {
                0 | 2 => letters(shift),
                _ => format!("{:<40}", format!("still {y} {}", "x".repeat(20))),
            })
            .collect::<Vec<_>>()
    };
    let caps = Optimizations::modern().difference(Optimizations::DCH) | Optimizations::HSCROLL;
    let out = last_frame(caps, &[frame(0), frame(1)]);
    let text = out.escape_ascii().to_string();
    for y in 0..H {
        assert_eq!(count(&out, rows(y, y)), 0, "{text}");
    }
}

/// Text that never repeats within `W` columns, from letter `start` on.
fn letters(start: usize) -> String {
    (0..usize::from(W))
        .map(|x| char::from(b'0' + ((x + start) % 60) as u8))
        .collect()
}

#[test]
fn repeated_rows_are_drawn_once_and_doubled() {
    let (copied, plain) = draw_over_dots(vec![letters(0); usize::from(H)]);
    // Twelve rows from one: 1, 2, 4 and the last 4.
    assert_eq!(count(&copied, "$v"), 4);
    assert_eq!(count(&copied, "0123456789"), 1);
    assert!(copied.len() * 4 < plain.len());
}

#[test]
fn a_slanted_pattern_copies_from_the_row_above() {
    let rows = (0..usize::from(H)).map(letters).collect();
    let (copied, plain) = draw_over_dots(rows);
    assert_eq!(count(&copied, "$v"), usize::from(H) - 1);
    assert!(copied.len() < plain.len());
}

#[test]
fn a_row_is_copied_as_this_frame_leaves_it() {
    // Two bytes a letter, so that copying a row pays.
    let accented = |start: u32| -> String {
        (start..start + u32::from(W))
            .map(|letter| char::from_u32(0xc0 + letter).unwrap())
            .collect()
    };
    let mut before = vec![".".repeat(usize::from(W)); usize::from(H)];
    before[5] = accented(0);
    // Leaves the cursor clear of the margin, where strokes queue.
    let mut between = before.clone();
    between[0].replace_range(..1, "#");
    let mut after = between.clone();
    // Row 6 slants on from row 5 as it was, before this frame changes it.
    after[5] = before[5].replace(['\u{d4}', '\u{d5}'], "#");
    after[6] = accented(1);
    last_frame(
        Optimizations::modern() | Optimizations::RECT,
        &[before, between, after],
    );
}

#[test]
fn cells_left_to_other_writers_are_not_copied() {
    let mut canvas = Canvas::new(W, H);
    canvas.unpaint();
    let mut renderer = Renderer::new();
    renderer.set_placement(Placement::Shared);
    renderer.set_optimizations(Optimizations::modern() | Optimizations::RECT);
    let mut term = emu::Emu::new(usize::from(W), usize::from(H), false);
    for y in 0..H {
        let other = format!("other {:02}", y + 1);
        term.feed(&to_vec(&(Cup::new(y, 30), other.as_str())));
    }
    let pen = canvas.pen(&Style::new());
    for y in 0..H {
        canvas.put_str(0, y, &letters(0)[..30], pen);
    }
    let mut out = Vec::new();
    renderer.render(&mut canvas, &mut out);
    term.feed(&out);
    for y in 0..H {
        assert_eq!(
            term.row_text(usize::from(y)).trim_end(),
            format!("{}other {:02}", &letters(0)[..30], y + 1)
        );
    }
}

#[test]
fn a_row_that_repeats_draws_one_period() {
    let period = "e\u{301}\u{323}o\u{308}\u{304}";
    let mut rows = vec![".".repeat(usize::from(W)); usize::from(H)];
    rows[5] = period.repeat(usize::from(W) / 2);
    rows[7] = letters(0);
    let (copied, plain) = draw_over_dots(rows);
    assert_eq!(count(&copied, period), 1);
    assert_eq!(count(&plain, period), usize::from(W) / 2);
    assert!(copied.len() < plain.len());
}

#[test]
fn a_band_below_other_output_stays_in_its_rows() {
    let mut canvas = Canvas::new(W, 4);
    let mut renderer = Renderer::new();
    renderer.set_placement(Placement::Inline);
    renderer.set_optimizations(Optimizations::modern() | Optimizations::RECT | Optimizations::SLRM);
    let mut term = emu::Emu::new(usize::from(W), usize::from(H), false);
    term.feed(b"prompt\r\nmore\r\n");
    let pen = canvas.pen(&Style::new());
    for start in [0, 7] {
        for y in 0..4 {
            canvas.put_str(0, y, &letters(start), pen);
        }
        let mut out = Vec::new();
        renderer.render(&mut canvas, &mut out);
        term.feed(&out);
        assert_eq!(
            (term.row_text(0), term.row_text(1)),
            ("prompt".into(), "more".into())
        );
        for y in 2..6 {
            assert_eq!(term.row_text(y), letters(start), "row {y}");
        }
    }
}
