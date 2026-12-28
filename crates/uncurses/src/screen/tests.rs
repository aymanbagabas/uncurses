//! Integration-style render-pipeline tests for [`Screen`] — mode toggles,
//! string painting, reset/restore, wide glyphs, and `insert_above`.
//!
//! These build a [`Screen`] over an in-memory `Vec` writer (or a borrowed
//! `&mut Vec`) via [`Screen::for_test`], so the full render path can be
//! exercised and the emitted bytes inspected without a terminal.
use super::*;

use crate::ansi::c0::{Cr, Lf};
use crate::ansi::cursor::{Cud, Cuf, Cup, Cuu, Decrc, Decsc, Ri};
use crate::ansi::emit::{assert_sent, holds, seq, to_vec};
use crate::ansi::hyperlink::CloseLink;
use crate::ansi::mode::{BeginSync, EndSync, Mode, ResetMode, SetMode};
use crate::ansi::screen::{Dl, Ed, El, Ich, Il};
use crate::ansi::sequence::Control;
use crate::color::{Color, Profile};
use crate::style::RESET;
use crate::text::{TextSurface, WidthMode, WrapMode};

#[test]
fn screen_is_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    // Concrete stdio handles are Send + Sync, so this fails to compile only if
    // an internal field regresses (e.g. the renderer color cache going back to
    // RefCell would drop Sync).
    assert_send_sync::<Screen<crate::terminal::Stdout>>();
}

#[test]
fn shrink_then_grow_preserves_a_retained_wide_glyph() {
    let glyph = "\u{1f469}\u{200d}\u{1f4bb}";
    for render_clipped in [false, true] {
        let mut screen = Screen::new(Vec::new(), (5, 1));
        screen.set_cell((0, 0), &Cell::new(glyph, 4));
        screen.render().unwrap();

        screen.resize((2, 1));
        if render_clipped {
            screen.render().unwrap();
        }
        screen.resize((5, 1));
        screen.writer_mut().clear();
        screen.render().unwrap();
        let output = std::str::from_utf8(screen.writer()).unwrap();
        assert!(output.contains(glyph), "render_clipped={render_clipped}");

        screen.writer_mut().clear();
        screen.cell_mut((2, 0)).unwrap();
        screen.render().unwrap();
        assert!(
            screen.writer().is_empty(),
            "render_clipped={render_clipped}"
        );

        screen.writer_mut().clear();
        screen.set_cell((2, 0), &Cell::new("X", 1));
        screen.render().unwrap();
        let output = std::str::from_utf8(screen.writer()).unwrap();
        assert!(output.contains('X'), "render_clipped={render_clipped}");
        assert_eq!(screen.diverge(), None, "render_clipped={render_clipped}");
    }
}

#[test]
fn shrink_then_grow_preserves_an_explicit_write_before_render() {
    let glyph = "\u{1f469}\u{200d}\u{1f4bb}";
    for (render_clipped, write_width, content) in [
        (false, 5, "X"),
        (true, 5, "X"),
        (false, 3, "X"),
        (false, 5, " "),
    ] {
        let mut screen = Screen::new(Vec::new(), (5, 1));
        screen.set_cell((0, 0), &Cell::new(glyph, 4));
        screen.render().unwrap();

        screen.resize((2, 1));
        if render_clipped {
            screen.render().unwrap();
        }
        screen.resize((write_width, 1));
        screen.writer_mut().clear();
        let write = Cell::new(content, 1);
        screen.set_cell((2, 0), &write);
        if write_width < 5 {
            screen.resize((5, 1));
        }
        screen.render().unwrap();

        assert_eq!(
            screen.cell((2, 0).into()).unwrap().content(),
            content,
            "render_clipped={render_clipped}"
        );
        let output = std::str::from_utf8(screen.writer()).unwrap();
        if content == "X" {
            assert!(output.contains('X'), "render_clipped={render_clipped}");
        }
        assert!(!output.contains(glyph), "render_clipped={render_clipped}");
        assert_eq!(screen.diverge(), None, "render_clipped={render_clipped}");
    }
}

#[test]
fn clipped_continuation_style_does_not_color_a_visible_blank() {
    let mut screen = Screen::new(Vec::new(), (5, 1));
    screen.set_color_profile(Profile::TrueColor);
    screen.set_cell((0, 0), &Cell::new("\u{1f469}\u{200d}\u{1f4bb}", 4));
    screen.render().unwrap();
    screen.resize((2, 1));
    screen.render().unwrap();
    assert!(screen.cell((1, 0).into()).unwrap().is_continuation());

    screen.writer_mut().clear();
    screen
        .cell_mut((1, 0))
        .unwrap()
        .set_style(Style::new().bg(Color::Blue));
    screen.render().unwrap();
    assert!(screen.writer().is_empty());
}

#[test]
fn continuation_style_changes_reach_the_renderer() {
    let mut screen = Screen::new(Vec::new(), (4, 1));
    screen.set_cell((0, 0), &Cell::new("界", 2));
    screen.render().unwrap();

    let style = Style::new().bg(Color::Blue);
    screen.cell_mut((1, 0)).unwrap().set_style(style);
    screen
        .cell_mut((1, 0))
        .unwrap()
        .set_link(Some(crate::style::test_link(
            "https://example.test/continuation",
            "id=continuation",
        )));
    screen.render().unwrap();
    assert_eq!(screen.diverge(), None);
    let continuation = screen.cell((1, 0).into()).unwrap();
    assert!(continuation.is_continuation());
    assert_eq!(continuation.style(), style);

    screen.writer_mut().clear();
    screen.cell_mut((1, 0)).unwrap().set_style(style);
    screen.render().unwrap();
    assert!(screen.writer().is_empty());
}

#[test]
fn primary_style_changes_preserve_continuation_styles() {
    for (content, width) in [("界", 2), ("abcd", 4)] {
        let mut screen = Screen::new(Vec::new(), (6, 1));
        screen.set_cell((0, 0), &Cell::new(content, width));
        screen.render().unwrap();

        screen
            .cell_mut((0, 0))
            .unwrap()
            .set_style(Style::new().fg(Color::Green));
        for x in 1..u16::from(width) {
            let mut cell = screen.cell_mut((x, 0)).unwrap();
            cell.set_style(Style::new().bg(Color::Indexed(x as u8)));
            cell.set_link(Some(crate::style::test_link(
                &format!("https://example.test/{x}"),
                "",
            )));
        }
        screen.render().unwrap();
        assert_eq!(screen.diverge(), None, "stored width {width}");

        screen.writer_mut().clear();
        screen.render().unwrap();
        assert!(screen.writer().is_empty());
    }
}

/// Test-only construction and a few shims mirroring the historical renderer
/// API the render tests were written against, so they read the same way while
/// driving the split [`Screen`].
impl<O: Write> Screen<O> {
    /// Build a screen over `writer`, sized to `size`, with the color profile
    /// and optimizations the environment implies — matching what
    /// [`Program`](crate::program::Program) would set up, so the emitted bytes
    /// are what a real session would see. Output accumulates in `writer` after
    /// [`flush`](Screen::flush); inspect it via [`writer`](Screen::writer) (or
    /// the borrowed buffer directly when `O` is `&mut Vec<u8>`).
    fn for_test(writer: O, size: (u16, u16)) -> Self {
        let env = crate::terminal::EnvList::xterm();
        let mut screen = Screen::new(writer, size);
        screen.set_color_profile(crate::color::Profile::detect_from(&env, true));
        screen.set_optimizations(Optimizations::from_env(&env));
        screen
    }

    fn width(&self) -> u16 {
        self.width
    }

    fn height(&self) -> u16 {
        self.height
    }

    fn with_eaw_wide(mut self, eaw_wide: bool) -> Self {
        self.set_ambiguous_wide(eaw_wide);
        self
    }

    fn with_color_profile(mut self, profile: crate::color::Profile) -> Self {
        self.set_color_profile(profile);
        self
    }

    fn with_optimizations(mut self, optimizations: Optimizations) -> Self {
        self.set_optimizations(optimizations);
        self
    }

    fn set_alt_screen(&mut self, alt_screen: bool) {
        self.set_fullscreen(alt_screen);
    }

    fn diverge(&self) -> Option<Position> {
        let (next, shown) = (&self.canvas.planes, &self.renderer.term.shown);
        let w = usize::from(self.canvas.width());
        (0..next.glyphs.len())
            .find(|&i| next.glyphs[i] != shown.glyphs[i] || next.pens[i] != shown.pens[i])
            .map(|i| Position::new((i % w) as u16, (i / w) as u16))
    }
}

/// What a terminal of `width` by `height` shows after `bytes`, a row of
/// text each with trailing blanks trimmed.
fn terminal_rows(bytes: &[u8], width: u16, height: u16) -> Vec<String> {
    let mut vt = vt100::Parser::new(height, width, 0);
    vt.process(bytes);
    (0..height)
        .map(|y| {
            vt.screen()
                .contents_between(y, 0, y, width)
                .trim_end()
                .to_owned()
        })
        .collect()
}

/// Inserting into a row, before a narrow cell, inside a wide one, or as a
/// cell that claims columns and draws none, shows the new row with or
/// without ICH, and leaves nothing for the next render.
#[test]
fn an_insert_shows_the_new_row_with_or_without_ich() {
    let empty = |width: u8| -> Vec<(u16, Cell)> {
        let mut cells = vec![(0, Cell::new("X", 1)), (1, Cell::new("", width))];
        for (i, ch) in "ABCDEFGHIJ".chars().enumerate() {
            cells.push((
                u16::from(width) + 1 + i as u16,
                Cell::new(ch.to_string(), 1),
            ));
        }
        cells
    };
    let text = |row: &str| -> Vec<(u16, Cell)> {
        let mut x = 0;
        crate::unicode::graphemes(row)
            .map(|g| {
                let cell = Cell::new(g, WidthMode::Wc.grapheme_width(g, false));
                let at = x;
                x += u16::from(cell.width());
                (at, cell)
            })
            .collect()
    };
    let mut cases = vec![(
        text("XABCDEFGHIJ"),
        text("X***ABCDEFGHIJ"),
        "X***ABCDEFGHIJ".to_owned(),
    )];
    for prefix in ["", "X", "XYZ"] {
        for inserted in ["\u{4e16}", "\u{4e16}\u{754c}"] {
            let row = format!("{prefix}{inserted}ABCDEFGHIJ");
            cases.push((text(&format!("{prefix}ABCDEFGHIJ")), text(&row), row));
        }
    }
    for width in [2, 3, 8] {
        let row = format!("X{}ABCDEFGHIJ", " ".repeat(usize::from(width)));
        cases.push((text("XABCDEFGHIJ"), empty(width), row));
    }
    for ich in [false, true] {
        for (before, after, row) in &cases {
            let mut screen = Screen::for_test(Vec::new(), (20, 1));
            let mut opts = Optimizations::all();
            opts.set(Optimizations::ICH, ich);
            screen.set_optimizations(opts);
            for (x, cell) in before {
                screen.set_cell((*x, 0), cell);
            }
            screen.render().unwrap();
            for (x, cell) in after {
                screen.set_cell((*x, 0), cell);
            }
            screen.render().unwrap();
            assert_eq!(
                terminal_rows(screen.writer(), 20, 1),
                [row.trim_end()],
                "ICH={ich}: {:?}",
                s(screen.writer())
            );
            screen.writer_mut().clear();
            screen.render().unwrap();
            assert!(screen.writer().is_empty(), "ICH={ich} {row}");
        }
    }
}

#[test]
fn str_width_follows_mode_and_eaw_and_counts_escapes_literally() {
    use crate::text::Painter;
    let mut screen = Screen::for_test(Vec::new(), (20, 1));
    // Plain CJK: two columns regardless of mode.
    assert_eq!(screen.str_width("abc"), 3);
    assert_eq!(screen.str_width("中"), 2);
    // The literal default does not interpret SGR: the escape bytes count as
    // their visible width.
    assert_eq!(screen.str_width("\x1b[31mhi\x1b[0m"), 9);
    // A Painter is escape-aware, so the same string measures just "hi".
    assert_eq!(Painter::new(&mut screen).str_width("\x1b[31mhi\x1b[0m"), 2);
    // Ambiguous code point flips with eaw_wide.
    assert_eq!(screen.str_width("…"), 1);
    let wide = Screen::for_test(Vec::new(), (20, 1)).with_eaw_wide(true);
    assert_eq!(wide.str_width("…"), 2);
    // VS16 only matters once grapheme-cluster mode is on.
    assert_eq!(screen.str_width("\u{2764}\u{fe0f}"), 1);
    screen.set_grapheme_clusters(true);
    assert_eq!(screen.str_width("\u{2764}\u{fe0f}"), 2);
}

#[test]
fn grapheme_width_and_cells_use_screen_policy() {
    let mut screen = Screen::for_test(Vec::new(), (20, 1));
    // Wc mode reads no presentation meaning in the VS16 tail; it is
    // zero-width, so the sum is the text-default heart alone at 1.
    assert_eq!(screen.grapheme_width("\u{2764}\u{fe0f}"), 1);
    screen.set_grapheme_clusters(true);
    // Grapheme mode honours VS16 → emoji presentation, two columns.
    assert_eq!(screen.grapheme_width("\u{2764}\u{fe0f}"), 2);

    let cells: Vec<_> = screen.grapheme_cells("Ae\u{0301}中").collect();
    assert_eq!(cells, vec![("A", 1), ("e\u{0301}", 1), ("中", 2)]);
}

#[test]
fn set_grapheme_clusters_toggles_width_mode() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (20, 1));
        assert_eq!(
            screen.width_mode(),
            WidthMode::Wc,
            "measured per code point by default"
        );
        assert!(!screen.eaw_wide());
        screen.set_grapheme_clusters(true);
        assert!(screen.grapheme_clusters());
        // Internal width-mode tracks DEC-2027 so that our segmentation
        // matches the terminal's.
        assert_eq!(screen.width_mode(), WidthMode::Grapheme);
        screen.set_grapheme_clusters(false);
        assert!(!screen.grapheme_clusters());
        assert_eq!(screen.width_mode(), WidthMode::Wc);

        let policy = crate::text::WidthPolicy::new(WidthMode::Grapheme, true);
        screen.set_width_policy(policy);
        assert_eq!(screen.width_policy(), policy);
        assert!(screen.grapheme_clusters());
        assert_eq!(screen.str_width("…"), 2);
        screen.flush().unwrap();
    }
    // DEC 2027 is a terminal mode; the screen only records how to measure.
    assert!(buf.is_empty(), "screen must not emit modes: {buf:02x?}");
}

#[test]
fn changing_the_width_mode_repaints_but_setting_it_again_does_not() {
    // Whatever is on screen was measured the other way, so the tracked
    // contents are no longer a valid diff base.
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (3, 1));
        fill(&mut screen, 0, 0, "X");
        screen.render().unwrap();
        screen.flush().unwrap();
        screen.set_grapheme_clusters(true);
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    assert!(s(&buf).matches('X').count() >= 2, "{:?}", s(&buf));

    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (3, 1));
        fill(&mut screen, 0, 0, "X");
        screen.render().unwrap();
        screen.flush().unwrap();
        screen.set_grapheme_clusters(false);
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    assert_eq!(s(&buf).matches('X').count(), 1, "{:?}", s(&buf));
}

#[test]
fn write_string_widths_follow_current_mode() {
    // 'e' + combining acute: Wc treats the mark as a width-0 follow-up
    // that attaches to the base cell; Grapheme collapses both into a
    // single grapheme cluster. In both cases the cell at (0, 0) holds
    // the composed string; only the cursor advance differs.
    let mut screen = Screen::for_test(Vec::new(), (10, 1));
    {
        screen.set_str((0, 0), "e\u{0301}", crate::style::Style::default());
    };
    assert_eq!(
        screen
            .cell(crate::layout::Position::new(0, 0))
            .unwrap()
            .content(),
        "e\u{0301}"
    );
    assert!(
        screen
            .cell(crate::layout::Position::new(1, 0))
            .unwrap()
            .is_blank()
    );

    screen.set_grapheme_clusters(true);
    screen.clear();
    {
        screen.set_str((0, 0), "e\u{0301}", crate::style::Style::default());
    };
    // Grapheme mode: combined into one cell.
    assert_eq!(
        screen
            .cell(crate::layout::Position::new(0, 0))
            .unwrap()
            .content(),
        "e\u{0301}"
    );
}

#[test]
fn a_burst_of_same_size_resizes_repaints_each_time() {
    // Pins the cost of the explicit path. A drag emits a report per pixel
    // while the cell grid changes only at cell boundaries, so most reports
    // carry an unchanged size. Forwarding each one to `resize` repaints
    // each one -- which is why the documented handler calls `autoresize`,
    // and why an application that forwards event-carried dimensions should
    // compare against `Screen::size()` first.
    let mut screen = Screen::for_test(Vec::new(), (80, 24));
    screen.set_str((0, 0), "hello", crate::style::Style::default());
    screen.render().unwrap();
    screen.writer_mut().clear();

    let mut rounds = Vec::new();
    for _ in 0..5 {
        screen.resize((80, 24));
        screen.render().unwrap();
        rounds.push(String::from_utf8_lossy(screen.writer()).into_owned());
        screen.writer_mut().clear();
    }
    assert!(
        rounds.iter().all(|out| out.contains("hello")),
        "each explicit resize re-establishes the area: {rounds:?}"
    );
}

#[test]
fn resize_repaints_even_at_the_same_size() {
    // An explicit resize means the caller wants the managed area
    // re-established. A resize report can follow a font or window change
    // that keeps the cell grid while moving where those cells land, and the
    // tracked contents are then wrong in a way no diff can detect.
    //
    // The same-size skip belongs to `Program::autoresize`, which runs on
    // every report including the ones that change nothing.
    let mut screen = Screen::for_test(Vec::new(), (80, 24));
    screen.set_str((0, 0), "hello", crate::style::Style::default());
    screen.render().unwrap();
    screen.writer_mut().clear();

    screen.resize((80, 24));
    screen.render().unwrap();
    let same = String::from_utf8_lossy(screen.writer()).into_owned();
    assert!(
        same.contains("hello"),
        "an explicit resize must redraw the tracked contents even at the same size: {same:?}"
    );

    screen.writer_mut().clear();
    screen.resize((80, 25));
    screen.render().unwrap();
    let changed = String::from_utf8_lossy(screen.writer()).into_owned();
    assert!(
        changed.contains("hello"),
        "a changed size must redraw the tracked contents: {changed:?}"
    );
}

use crate::renderer::Optimizations;

use crate::style::{Style, UnderlineStyle};

fn s(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn fill(screen: &mut Screen<&mut Vec<u8>>, x: u16, y: u16, content: &str) {
    screen.set_cell((x, y), &Cell::new(content, 1));
}

fn draw_wrapped(screen: &mut Screen<&mut Vec<u8>>, src: &str) {
    let bounds = screen.bounds();
    screen.set_str_wrap(
        (bounds.x, bounds.y),
        src,
        WrapMode::Wrap,
        crate::style::Style::default(),
    );
}

fn blank_screen(screen: &mut Screen<&mut Vec<u8>>) {
    for y in 0..screen.height() {
        for x in 0..screen.width() {
            screen.set_cell((x, y), &Cell::BLANK);
        }
    }
}

// --- byte-exact: alt-screen + diagonal Xs ---

#[test]
fn fullscreen_diagonal_emits_exact_byte_stream() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (5, 3));
        screen.set_alt_screen(true);
        fill(&mut screen, 0, 0, "X");
        fill(&mut screen, 1, 1, "X");
        fill(&mut screen, 2, 2, "X");
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    // Reset the unknown background before ED2, then draw three Xs
    // separated by LF (the column is preserved); a frame this short needs
    // no cursor hidden around it. No 1049: switching buffers is the
    // terminal's business, not the renderer's.
    assert_sent!(&buf, RESET, Cup::new(0, 0), Ed::Below, "X\nX\nX");
}

// --- byte-exact: inline "Hello, World!" ---

#[test]
fn inline_hello_world_emits_exact_byte_stream() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (80, 24));
        screen.set_str(
            (0u16, 0u16),
            "Hello, World!",
            crate::style::Style::default(),
        );
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    // Inline mode in a 24-row surface: hide cursor, CR + ED-below to
    // wipe any prior content from the cursor downward, print, then
    // pad with trailing blank rows. Total `\n` after the initial CR
    // is 23.
    assert_sent!(&buf, "\r", Ed::Below, "Hello, World!\r", Lf.times(23));
}

/// A band reaches each new row by a line feed. An indented row prints its
/// leading blanks again when that is shorter than a move past them, and a
/// row whose pen leaves default blanks takes that pen before the feed
/// rather than a pen for the feed alone.
#[test]
fn inline_rows_are_reached_by_the_fewest_bytes() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (20, 3))
            .with_optimizations(Optimizations::xterm().union(Optimizations::CHA))
            .with_color_profile(Profile::TrueColor);
        let head = crate::style::Style::default().bold().underline();
        screen.set_str((0u16, 0u16), "name", head);
        screen.set_str((2u16, 1u16), "body", crate::style::Style::default());
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    assert_sent!(
        &buf,
        "\r",
        Ed::Below,
        Style::new().bold().underline(),
        "name",
        RESET,
        "\r\n  body\r\n"
    );
}

// --- color profile downsampling: each profile must emit its own SGR ---

#[test]
fn truecolor_profile_emits_38_2_rgb() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (1, 1)).with_color_profile(Profile::TrueColor);
        screen.set_cell(
            (0u16, 0u16),
            &Cell::new("X", 1).with_style(Style::default().fg(Color::rgb(255, 0, 0))),
        );
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(
        out.contains("\x1b[38;2;255;0;0m"),
        "missing TC SGR: {out:?}"
    );
    assert!(!out.contains("\x1b[38;5;"), "must not downsample: {out:?}");
}

#[test]
fn ansi256_profile_emits_38_5_index() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (1, 1)).with_color_profile(Profile::Ansi256);
        screen.set_cell(
            (0u16, 0u16),
            &Cell::new("X", 1).with_style(Style::default().fg(Color::rgb(255, 0, 0))),
        );
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(out.contains("\x1b[38;5;"), "missing 256-color SGR: {out:?}");
    assert!(!out.contains("\x1b[38;2;"), "must downsample TC: {out:?}");
}

#[test]
fn ansi_profile_emits_basic_sgr_3x_or_9x() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (1, 1)).with_color_profile(Profile::Ansi);
        screen.set_cell(
            (0u16, 0u16),
            &Cell::new("X", 1).with_style(Style::default().fg(Color::rgb(255, 0, 0))),
        );
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    // BrightRed renders as `\x1b[91m`; plain Red would be `\x1b[31m`.
    let has_basic = (30..=37)
        .chain(90..=97)
        .any(|n| out.contains(&format!("\x1b[{n}m")));
    assert!(has_basic, "missing 16-color SGR: {out:?}");
    assert!(!out.contains("\x1b[38;2;"));
    assert!(!out.contains("\x1b[38;5;"));
}

#[test]
fn ascii_profile_emits_no_color_sgr() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (1, 1)).with_color_profile(Profile::Ascii);
        screen.set_cell(
            (0u16, 0u16),
            &Cell::new("X", 1).with_style(Style::default().fg(Color::rgb(255, 0, 0))),
        );
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(out.contains('X'));
    assert!(!out.contains("\x1b[38;"));
    assert!(!out.contains("\x1b[48;"));
    for n in (30..=37).chain(40..=47).chain(90..=97).chain(100..=107) {
        assert!(!out.contains(&format!("\x1b[{n}m")), "leak {n}: {out:?}");
    }
}

// --- API mechanics ---

#[test]
fn move_to_emits_relative_cursor_sequence() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (80, 24));
        screen.move_cursor_to((5, 3)).unwrap();
        screen.flush().unwrap();
    }
    // Inline mode at first move: CR, then 3 newlines down, then CUF 5.
    assert_eq!(s(&buf), "\r\n\n\n\x1b[5C");
}

#[test]
fn tracked_cursor_is_none_until_known() {
    let mut screen = Screen::for_test(Vec::new(), (80, 24));
    assert_eq!(screen.tracked_cursor(), None);
    screen.move_cursor_to((3, 2)).unwrap();
    assert_eq!(screen.tracked_cursor(), Some(Position::new(3, 2)));
    screen.invalidate_tracked_cursor();
    assert_eq!(screen.tracked_cursor(), None);
}

#[test]
fn set_tracked_cursor_updates_belief_without_emitting() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (80, 24));
        screen.set_tracked_cursor((4, 1));
        assert_eq!(screen.tracked_cursor(), Some(Position::new(4, 1)));
        screen.flush().unwrap();
    }
    assert!(buf.is_empty(), "set_tracked_cursor must not emit: {buf:?}");
}

#[test]
fn move_cursor_by_treats_unknown_tracked_cursor_as_origin() {
    let mut screen = Screen::for_test(Vec::new(), (80, 24));
    assert_eq!(screen.tracked_cursor(), None);
    screen.move_cursor_by(3, 2).unwrap();
    assert_eq!(screen.tracked_cursor(), Some(Position::new(3, 2)));
}

#[test]
fn set_cursor_position_applied_at_end_of_render() {
    let mut screen = Screen::for_test(Vec::new(), (80, 24));
    screen.set_str((0, 0), "Hi", crate::style::Style::default());
    screen.set_cursor_position(Position::new(5, 3));
    screen.render().unwrap();
    // After the cell diff the renderer parks the cursor at the staged spot.
    assert_eq!(screen.tracked_cursor(), Some(Position::new(5, 3)));
}

#[test]
fn set_cursor_position_is_sticky_across_frames() {
    let mut screen = Screen::for_test(Vec::new(), (80, 24));
    screen.set_cursor_position(Position::new(2, 1));

    screen.set_str((0, 0), "a", crate::style::Style::default());
    screen.render().unwrap();
    assert_eq!(screen.tracked_cursor(), Some(Position::new(2, 1)));

    // A later frame whose diff moves the cursor elsewhere still ends parked
    // at the sticky position without re-staging it.
    screen.set_str((0, 0), "b", crate::style::Style::default());
    screen.render().unwrap();
    assert_eq!(screen.tracked_cursor(), Some(Position::new(2, 1)));
}

#[test]
fn cursor_only_frame_emits_move_without_cell_changes() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (80, 24));
        screen.render().unwrap();
        screen.writer_mut().clear();
        screen.set_cursor_position(Position::new(4, 2));
        screen.render().unwrap();
        assert_eq!(screen.tracked_cursor(), Some(Position::new(4, 2)));
    }
    assert!(
        !buf.is_empty(),
        "cursor-only frame must emit a move: {buf:?}"
    );
}

#[test]
fn set_cursor_position_clamps_out_of_bounds() {
    let mut screen = Screen::for_test(Vec::new(), (5, 3));
    screen.set_cursor_position(Position::new(99, 99));
    screen.render().unwrap();
    // Clamped to the bottom-right cell of the 5x3 surface.
    assert_eq!(screen.tracked_cursor(), Some(Position::new(4, 2)));
}

#[test]
fn clearing_desired_cursor_emits_nothing_on_cursor_only_frame() {
    let mut screen = Screen::for_test(Vec::new(), (80, 24));
    screen.set_cursor_position(Position::new(4, 2));
    screen.render().unwrap();
    let len_after_move = screen.writer().len();
    // With no staged position and no cell changes, render does nothing.
    screen.clear_cursor_position();
    screen.render().unwrap();
    assert_eq!(
        screen.writer().len(),
        len_after_move,
        "cleared cursor-only frame must be silent"
    );
}

/// Paint more than a short frame's worth of text, so the frame is wrapped.
fn paint_long_frame<W: Write>(screen: &mut Screen<W>) {
    for y in 0..4 {
        screen.set_str((0, y), &"frame ".repeat(10), crate::style::Style::default());
    }
}

#[test]
fn a_short_frame_goes_out_without_its_bracket() {
    // A typed character reaches the terminal in one short write that no
    // terminal shows half done, with or without synchronized output.
    for sync in [false, true] {
        let mut screen = Screen::for_test(Vec::new(), (80, 24));
        screen.set_synchronized_output(sync);
        paint_long_frame(&mut screen);
        screen.render().unwrap();
        screen.writer_mut().clear();
        screen.set_str((10, 5), "x", crate::style::Style::default());
        screen.render().unwrap();
        let out = s(screen.writer());
        assert!(
            out.ends_with('x') && !out.contains('?'),
            "sync {sync}: {out:?}"
        );
    }
}

#[test]
fn sync_frame_omits_cursor_hide_show() {
    // DEC 2026, or the shorter DCS form where the terminal takes it.
    for (dcs, begin, end) in [
        (
            false,
            SetMode(Mode::SYNCHRONIZED_OUTPUT).to_string(),
            ResetMode(Mode::SYNCHRONIZED_OUTPUT).to_string(),
        ),
        (true, BeginSync.to_string(), EndSync.to_string()),
    ] {
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut screen = Screen::for_test(&mut buf, (80, 24));
            // The caller is in control: enabling sync is trusted, not gated on
            // detected capabilities.
            screen.set_synchronized_output(true);
            if dcs {
                let optimizations = screen.optimizations() | Optimizations::SYNC_DCS;
                screen.set_optimizations(optimizations);
            }
            paint_long_frame(&mut screen);
            screen.render().unwrap();
            screen.flush().unwrap();
        }
        let out = s(&buf);
        // The frame is wrapped in synchronized-output begin/end ...
        assert!(out.contains(&begin), "missing BSU: {out:?}");
        assert!(out.contains(&end), "missing ESU: {out:?}");
        assert!(!dcs || !out.contains("2026"), "{out:?}");
        // ... and the per-frame DECTCEM toggle is dropped, so the cursor's
        // blink phase is never reset.
        assert!(
            !out.contains(&ResetMode(Mode::CURSOR_VISIBLE).to_string()),
            "unexpected cursor hide: {out:?}"
        );
        assert!(
            !out.contains(&SetMode(Mode::CURSOR_VISIBLE).to_string()),
            "unexpected cursor show: {out:?}"
        );
    }
}

#[test]
fn non_sync_frame_brackets_visible_cursor() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (80, 24));
        // Sync off: the visible cursor is bracketed so it doesn't dance.
        paint_long_frame(&mut screen);
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(!out.contains("\x1b[?2026h"), "unexpected BSU: {out:?}");
    assert!(out.contains("\x1b[?25l"), "missing cursor hide: {out:?}");
    assert!(out.contains("\x1b[?25h"), "missing cursor show: {out:?}");
}

#[test]
fn screen_write_passes_bytes_verbatim() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (10, 1));
        let n = screen.write(b"Hello, World!").unwrap();
        assert_eq!(n, 13);
        screen.flush().unwrap();
    }
    assert_eq!(s(&buf), "Hello, World!");
}

#[test]
fn invalidate_forces_redraw_of_existing_content() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (3, 1));
        fill(&mut screen, 0, 0, "X");
        screen.render().unwrap();
        screen.flush().unwrap();
        screen.invalidate();
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    assert!(s(&buf).matches('X').count() >= 2);
}

#[test]
fn equal_wide_cell_after_screen_shrink_is_normalized() {
    for (text, width) in [("中", 2), ("👩‍👩‍👧‍👦", 8)] {
        let cell = Cell::new(text, width);
        let mut screen = Screen::new(Vec::new(), (u16::from(width), 1));
        screen.set_cell((0, 0), &cell);
        screen.render().unwrap();
        screen.resize((u16::from(width) - 1, 1));
        screen.set_cell((0, 0), &cell);
        for x in 0..screen.width() {
            assert_eq!(
                screen.cell(Position::new(x, 0)).as_deref(),
                Some(&Cell::BLANK)
            );
        }
        screen.render().unwrap();
    }
}

// --- insert_above ---

// Replay these ASCII fixtures on a ten-column terminal with spare rows.
// This checks physical rows independently of the renderer's cell cache.
struct InlineDisplay {
    rows: Vec<Vec<u8>>,
    x: usize,
    y: usize,
}

impl InlineDisplay {
    fn new() -> Self {
        let mut rows = vec![vec![b' '; 10]; 24];
        rows[3][..5].copy_from_slice(b"shell");
        Self { rows, x: 0, y: 4 }
    }

    fn replay(&mut self, output: &[u8]) {
        let mut bytes = output.iter().copied();
        while let Some(byte) = bytes.next() {
            match byte {
                b'\r' => self.x = 0,
                b'\n' => self.y += 1,
                b'\x1b' => match bytes.next().unwrap() {
                    b'M' => self.y = self.y.saturating_sub(1),
                    b'[' => {
                        let mut params = String::new();
                        let command = loop {
                            let byte = bytes.next().unwrap();
                            if (0x40..=0x7e).contains(&byte) {
                                break byte;
                            }
                            params.push(char::from(byte));
                        };
                        if params.starts_with('?') {
                            assert_eq!(params, "?25");
                            assert!(matches!(command, b'h' | b'l'));
                            continue;
                        }
                        let n = if params.is_empty() {
                            1
                        } else {
                            params.parse::<usize>().unwrap()
                        };
                        match command {
                            b'A' => self.y = self.y.saturating_sub(n),
                            b'B' => self.y += n,
                            b'C' => self.x += n,
                            b'D' => self.x = self.x.saturating_sub(n),
                            b'J' => {
                                assert!(params.is_empty() || params == "0");
                                self.rows[self.y][self.x..].fill(b' ');
                                for row in &mut self.rows[self.y + 1..] {
                                    row.fill(b' ');
                                }
                            }
                            b'K' => {
                                assert!(params.is_empty() || params == "0");
                                self.rows[self.y][self.x..].fill(b' ');
                            }
                            b'L' => {
                                let width = self.rows[0].len();
                                for _ in 0..n {
                                    self.rows.insert(self.y, vec![b' '; width]);
                                    self.rows.pop();
                                }
                            }
                            _ => panic!("unexpected CSI {params}{command:?}"),
                        }
                    }
                    byte => panic!("unexpected escape {byte:?}"),
                },
                b' '..=b'~' => {
                    self.rows[self.y][self.x] = byte;
                    self.x += 1;
                }
                _ => panic!("unexpected byte {byte:?}"),
            }
        }
    }

    fn row(&self, y: usize) -> &str {
        std::str::from_utf8(&self.rows[y]).unwrap().trim_end()
    }
}

fn three_inline_rows() -> Screen<Vec<u8>> {
    let mut screen = Screen::new(Vec::new(), (10, 3));
    for (y, row) in ["aaaa", "bbbb", "cccc"].into_iter().enumerate() {
        screen.set_str((0, y as u16), row, Style::default());
    }
    screen.render().unwrap();
    screen.writer_mut().clear();
    screen
}

#[test]
fn insert_above_before_height_shrink_uses_rendered_geometry() {
    let mut screen = three_inline_rows();
    screen.resize_height(1);
    screen.insert_above("log").unwrap();
    assert_sent!(
        screen.writer(),
        Cr,
        Lf,
        Cuu::new(3),
        Il::ONE,
        "log",
        El::Right,
        "\r\n"
    );
    screen.writer_mut().clear();
    screen.render().unwrap();
    assert_sent!(screen.writer(), "\n", Ed::Below, Cuu::new(1));
}

#[test]
fn insert_above_keeps_pending_height_and_cells_until_render() {
    for width in [0, 10] {
        for height in [0, 1, 2, 4, 5] {
            for rested_row in [None, Some(0), Some(1), Some(2)] {
                let mut screen = Screen::new(Vec::new(), (width, 3));
                let mut display = InlineDisplay::new();
                for (y, row) in ["aaaa", "bbbb", "cccc"].into_iter().enumerate() {
                    screen.set_str((0, y as u16), row, Style::default());
                }
                if let Some(y) = rested_row {
                    screen.set_cursor_position((3, y));
                }
                screen.render().unwrap();
                display.replay(screen.writer());
                screen.writer_mut().clear();

                screen.resize_height(height);
                if height > 0 {
                    screen.set_str((4, 0), "X", Style::default());
                }
                if height > 3 {
                    screen.set_str((0, height - 1), "dddd", Style::default());
                }
                let desired = Position::new(2, height.saturating_sub(1));
                screen.set_cursor_position(desired);
                screen.write_all(b"\x1b[?25l").unwrap();
                screen.insert_above("log").unwrap();
                assert!(screen.writer().starts_with(b"\x1b[?25l\r"));
                assert!(!s(screen.writer()).contains('X'));
                assert!(!s(screen.writer()).contains("dddd"));
                assert_eq!(
                    screen.last_size().map(|s| (s.width, s.height)),
                    Some((width, 3))
                );
                assert_eq!(screen.renderer().cursor_position(), Some(desired));
                assert_eq!(screen.tracked_cursor(), Some(Position::ORIGIN));
                display.replay(screen.writer());
                assert_eq!(display.row(3), "shell");
                assert_eq!(display.row(4), "log");
                for (y, row) in ["aaaa", "bbbb", "cccc"].into_iter().enumerate() {
                    assert_eq!(display.row(5 + y), if width == 0 { "" } else { row });
                }
                assert_eq!((display.x, display.y), (0, 5));
                screen.writer_mut().clear();

                // A second insertion must still use the displayed three rows.
                screen.insert_above("next").unwrap();
                let room = (Cr, Cud::new(2), Lf, Cuu::new(3), Il::ONE);
                assert_sent!(screen.writer(), room, "next", El::Right, "\r\n");
                display.replay(screen.writer());
                assert_eq!(display.row(4), "log");
                assert_eq!(display.row(5), "next");
                screen.writer_mut().clear();

                screen.render().unwrap();
                display.replay(screen.writer());
                for y in 0..height as usize {
                    let expected = if width == 0 {
                        ""
                    } else {
                        match y {
                            0 => "aaaaX",
                            1 => "bbbb",
                            2 => "cccc",
                            y if y == height as usize - 1 => "dddd",
                            _ => "",
                        }
                    };
                    assert_eq!(display.row(6 + y), expected);
                }
                for y in 6 + height as usize..display.rows.len() {
                    assert_eq!(display.row(y), "");
                }
                assert_eq!(
                    (display.x, display.y),
                    (
                        if width == 0 { 0 } else { 2 },
                        6 + height.saturating_sub(1) as usize
                    )
                );
                assert_eq!(screen.diverge(), None);
                screen.writer_mut().clear();
                screen.render().unwrap();
                assert!(screen.writer().is_empty());

                if height > 0 && width > 0 {
                    screen.set_str((0, 0), "Z", Style::default());
                    screen.render().unwrap();
                    display.replay(screen.writer());
                    assert_eq!(display.row(6), "ZaaaX");
                    assert_eq!(display.row(5), "next");
                }
            }
        }
    }
}

#[test]
fn insert_above_before_growth_from_rendered_zero_height_keeps_the_anchor() {
    for width in [0, 10] {
        let mut screen = Screen::new(Vec::new(), (width, 1));
        let mut display = InlineDisplay::new();
        screen.render().unwrap();
        display.replay(screen.writer());
        screen.writer_mut().clear();
        screen.resize_height(0);
        screen.render().unwrap();
        display.replay(screen.writer());
        screen.writer_mut().clear();
        assert_eq!(
            screen.last_size().map(|s| (s.width, s.height)),
            Some((width, 0))
        );

        screen.resize_height(2);
        screen.set_str((0, 0), "new", Style::default());
        screen.insert_above("log").unwrap();
        assert_sent!(screen.writer(), Cr, Lf, Il::ONE, "log", El::Right, "\r\n");
        display.replay(screen.writer());
        assert_eq!(display.row(5), "log");
        assert_eq!((display.x, display.y), (0, 6));
        screen.writer_mut().clear();

        screen.render().unwrap();
        display.replay(screen.writer());
        assert_eq!(display.row(6), if width == 0 { "" } else { "new" });
        assert_eq!(display.row(5), "log");
        assert_eq!((display.x, display.y), (0, 7));
        screen.writer_mut().clear();
        screen.render().unwrap();
        assert!(screen.writer().is_empty());
    }
}

#[test]
fn commit_rows_releases_displayed_rows_without_output() {
    let mut screen = three_inline_rows();
    screen.commit_rows(2).unwrap();
    assert!(screen.writer().is_empty());
    assert_eq!(screen.size(), Size::new(10, 1));
    assert_eq!(screen.tracked_cursor(), Some(Position::ORIGIN));
    assert_eq!(screen.cell(Position::ORIGIN).unwrap().content(), "c");
    screen.set_str((4, 0), "C", Style::default());
    screen.render().unwrap();
    assert_sent!(screen.writer(), Cuf::new(4), "C");
    assert_eq!(screen.diverge(), None);
}

#[test]
fn commit_rows_renders_pending_edits_first() {
    let mut screen = three_inline_rows();
    screen.set_str((4, 2), "!", Style::default());
    screen.commit_rows(1).unwrap();
    assert_sent!(screen.writer(), Cuf::new(4), "!");
    assert_eq!(screen.cell((4, 1).into()).unwrap().content(), "!");
}

#[test]
fn commit_rows_rebases_cursors_and_repaint_starts_at_the_new_origin() {
    let mut screen = three_inline_rows();
    screen.set_cursor_position((3, 2));
    screen.render().unwrap();
    screen.writer_mut().clear();
    screen.commit_rows(2).unwrap();
    assert_eq!(
        screen.renderer().cursor_position(),
        Some(Position::new(3, 0))
    );
    screen.render().unwrap();
    assert!(screen.writer().is_empty());
    screen.clear_cursor_position();
    screen.invalidate();
    screen.render().unwrap();
    assert_sent!(screen.writer(), "\r", RESET, CloseLink, Ed::Below, "cccc");
}

#[test]
fn commit_rows_moves_off_released_rows() {
    let mut screen = three_inline_rows();
    screen.set_cursor_position(Position::ORIGIN);
    screen.render().unwrap();
    screen.writer_mut().clear();
    screen.commit_rows(1).unwrap();
    assert_eq!(screen.writer(), b"\n");
    assert_eq!(screen.tracked_cursor(), Some(Position::ORIGIN));
}

#[test]
fn commit_all_rows_starts_a_fresh_line_and_can_grow_again() {
    let mut screen = three_inline_rows();
    screen.commit_rows(u16::MAX).unwrap();
    // The cursor rests on the first column of the last row already.
    assert_eq!(screen.writer(), b"\n");
    assert_eq!(screen.size(), Size::new(10, 0));
    assert_eq!(screen.tracked_cursor(), Some(Position::ORIGIN));
    screen.writer_mut().clear();
    screen.resize_height(1);
    screen.set_str((0, 0), "NEW", Style::default());
    screen.render().unwrap();
    assert_eq!(s(screen.writer()), "NEW\r");
}

#[test]
fn commit_rows_no_op_preserves_pending_output_and_edits() {
    for (fullscreen, count) in [(false, 0), (true, 0), (true, 1), (true, 10)] {
        let mut screen = three_inline_rows();
        screen.set_fullscreen(fullscreen);
        screen.set_str((0, 0), "X", Style::default());
        screen.write_all(b"raw").unwrap();
        screen.commit_rows(count).unwrap();
        assert!(screen.writer().is_empty());
        assert_eq!(screen.queue, b"raw");
        assert!(screen.canvas.damaged());
        assert_eq!(screen.size().height, 3);
    }
}

#[test]
fn insert_above_after_cursor_move_into_pending_growth_keeps_displayed_rows() {
    let mut screen = Screen::new(Vec::new(), (10, 3));
    let mut display = InlineDisplay::new();
    for (y, row) in ["aaaa", "bbbb", "cccc"].into_iter().enumerate() {
        screen.set_str((0, y as u16), row, Style::default());
    }
    screen.render().unwrap();
    display.replay(screen.writer());
    screen.writer_mut().clear();

    screen.resize_height(5);
    screen.set_str((4, 0), "X", Style::default());
    screen.move_cursor_to((0, 4)).unwrap();
    display.replay(screen.writer());
    assert_eq!((display.x, display.y), (0, 8));
    screen.writer_mut().clear();

    screen.insert_above("log").unwrap();
    let room = (Cr, Cuu::new(2), Lf, Cuu::new(3), Il::ONE);
    assert_sent!(screen.writer(), room, "log", El::Right, "\r\n");
    display.replay(screen.writer());
    assert_eq!(display.row(4), "log");
    assert_eq!(display.row(5), "aaaa");
    assert_eq!(display.row(6), "bbbb");
    assert_eq!(display.row(7), "cccc");
    assert_eq!((display.x, display.y), (0, 5));
    screen.writer_mut().clear();

    screen.render().unwrap();
    display.replay(screen.writer());
    assert_eq!(display.row(5), "aaaaX");
    assert_eq!(display.row(6), "bbbb");
    assert_eq!(display.row(7), "cccc");
    assert_eq!((display.x, display.y), (0, 9));
}

#[test]
fn resize_height_from_initial_zero_geometry_claims_blank_rows() {
    for render_empty in [false, true] {
        for (height, expected) in [(1, b"\r".as_slice()), (3, b"\r\n\n".as_slice())] {
            let mut screen = Screen::new(Vec::new(), (0, 0));
            let mut display = InlineDisplay::new();
            if render_empty {
                screen.render().unwrap();
                assert!(screen.writer().is_empty());
            }
            screen.resize_height(height);
            screen.render().unwrap();
            assert_eq!(screen.writer(), expected);
            display.replay(screen.writer());
            assert_eq!((display.x, display.y), (0, 4 + usize::from(height - 1)));
            assert_eq!(screen.size(), Size::new(0, height));
            assert_eq!(
                screen.last_size().map(|s| (s.width, s.height)),
                Some((0, height))
            );
            assert_eq!(screen.diverge(), None);

            screen.writer_mut().clear();
            screen.resize_height(height);
            screen.render().unwrap();
            assert!(screen.writer().is_empty());

            screen.resize_height(height + 2);
            screen.render().unwrap();
            assert_eq!(screen.writer(), b"\n\n");
            display.replay(screen.writer());
            assert_eq!((display.x, display.y), (0, 4 + usize::from(height + 1)));
        }
    }
}

#[test]
fn resize_height_canceled_before_initial_frame_is_a_no_op() {
    let mut screen = Screen::new(Vec::new(), (0, 0));
    screen.resize_height(3);
    screen.resize_height(0);
    screen.render().unwrap();
    assert!(screen.writer().is_empty());
    assert_eq!(screen.size(), Size::new(0, 0));
    assert_eq!(screen.last_size().map(|s| (s.width, s.height)), None);

    screen.resize_height(3);
    screen.render().unwrap();
    assert_eq!(screen.writer(), b"\r\n\n");
}

#[test]
fn resize_height_from_empty_fullscreen_keeps_absolute_geometry() {
    for width in [0, 10] {
        let mut screen = Screen::new(Vec::new(), (width, 0));
        screen.set_fullscreen(true);
        screen.render().unwrap();
        screen.writer_mut().clear();

        screen.resize_height(3);
        screen.render().unwrap();
        // The first frame with cells clears what the terminal held there.
        let clear = (RESET, Cup::new(0, 0), Ed::Below);
        let cleared = to_vec(&(width > 0).then_some(clear));
        assert_eq!(*screen.writer(), cleared);
        assert_eq!(
            screen.last_size().map(|s| (s.width, s.height)),
            Some((width, 3))
        );
        assert_eq!(screen.diverge(), None);
        assert!(screen.fullscreen());

        screen.writer_mut().clear();
        screen.render().unwrap();
        assert!(screen.writer().is_empty());
    }
}

#[test]
fn commit_rows_handles_zero_width_and_repeated_commits() {
    for count in [1, 2] {
        let mut screen = Screen::new(Vec::new(), (0, 0));
        screen.resize_height(2);
        screen.commit_rows(count).unwrap();
        assert_eq!(screen.size(), Size::new(0, 2 - count));
        assert_eq!(
            screen.last_size().map(|s| (s.width, s.height)),
            Some((0, 2 - count))
        );
        assert_eq!(screen.tracked_cursor(), Some(Position::ORIGIN));
    }
    let mut screen = three_inline_rows();
    screen.commit_rows(1).unwrap();
    screen.commit_rows(1).unwrap();
    assert!(screen.writer().is_empty());
    assert_eq!(screen.cell(Position::ORIGIN).unwrap().content(), "c");
    screen.resize_height(2);
    screen.set_str((0, 1), "dddd", Style::default());
    screen.render().unwrap();
    assert_eq!(s(screen.writer()), "\ndddd\r");
}

#[derive(Default)]
struct FlushWriter {
    bytes: Vec<u8>,
    writes: std::collections::VecDeque<io::Result<usize>>,
    flushes: usize,
    flush_error: Option<io::ErrorKind>,
}

impl Write for FlushWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.writes.pop_front().unwrap_or(Ok(bytes.len()))?;
        assert!(count <= bytes.len());
        self.bytes.extend_from_slice(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        match self.flush_error.take() {
            Some(kind) => Err(io::Error::new(kind, "flush failed")),
            None => Ok(()),
        }
    }
}

#[test]
fn flush_partial_writes_retain_only_unsent_bytes() {
    for failure in [Err(io::Error::other("write failed")), Ok(0)] {
        let expected_kind = match &failure {
            Err(error) => error.kind(),
            Ok(_) => io::ErrorKind::WriteZero,
        };
        let writer = FlushWriter {
            writes: [Ok(1), Ok(2), failure].into(),
            ..Default::default()
        };
        let mut screen = Screen::new(writer, (0, 0));
        screen.write_all(b"abcdef").unwrap();
        assert_eq!(screen.flush().unwrap_err().kind(), expected_kind);
        assert_eq!(screen.writer().bytes, b"abc");
        assert_eq!(screen.queue, b"def");
        assert_eq!(screen.writer().flushes, 0);

        screen.writer_mut().writes = [Ok(1), Ok(1), Ok(1), Ok(2)].into();
        screen.write_all(b"gh").unwrap();
        screen.flush().unwrap();
        assert_eq!(screen.writer().bytes, b"abcdefgh");
        assert!(screen.queue.is_empty());
        assert_eq!(screen.writer().flushes, 1);
    }
}

#[test]
fn flush_retries_interrupted_writes() {
    let interrupted = || Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
    let writer = FlushWriter {
        writes: [interrupted(), Ok(1), interrupted(), Ok(2)].into(),
        ..Default::default()
    };
    let mut screen = Screen::new(writer, (0, 0));
    screen.write_all(b"abc").unwrap();
    screen.flush().unwrap();
    assert_eq!(screen.writer().bytes, b"abc");
    assert!(screen.queue.is_empty());
    assert!(screen.writer().writes.is_empty());
    assert_eq!(screen.writer().flushes, 1);
}

#[test]
fn flush_writer_errors_do_not_replay_accepted_bytes() {
    for kind in [io::ErrorKind::Other, io::ErrorKind::Interrupted] {
        let writer = FlushWriter {
            writes: [Ok(1), Ok(2)].into(),
            flush_error: Some(kind),
            ..Default::default()
        };
        let mut screen = Screen::new(writer, (0, 0));
        screen.write_all(b"abc").unwrap();
        assert_eq!(screen.flush().unwrap_err().kind(), kind);
        assert_eq!(screen.writer().bytes, b"abc");
        assert!(screen.queue.is_empty());
        assert_eq!(screen.writer().flushes, 1);

        screen.flush().unwrap();
        assert_eq!(screen.writer().bytes, b"abc");
        assert_eq!(screen.writer().flushes, 2);
    }
}

#[derive(Default)]
struct CommitWriter {
    bytes: Vec<u8>,
    fail_write: bool,
    partial: usize,
    flushes: usize,
    fail_flush_at: usize,
}

impl Write for CommitWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.fail_write {
            if self.partial > 0 {
                let count = self.partial.min(bytes.len());
                self.bytes.extend_from_slice(&bytes[..count]);
                self.partial = 0;
                return Ok(count);
            }
            return Err(io::Error::other("commit output failed"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        if self.flushes == self.fail_flush_at {
            return Err(io::Error::other("commit flush failed"));
        }
        Ok(())
    }
}

#[test]
fn commit_rows_partial_write_retry_does_not_replay_line_feeds() {
    let mut screen = Screen::new(CommitWriter::default(), (10, 3));
    for (y, row) in ["AAAA", "BBBB", "CCCC"].into_iter().enumerate() {
        screen.set_str((0, y as u16), row, Style::default());
    }
    screen.set_cursor_position(Position::ORIGIN);
    screen.render().unwrap();
    screen.writer_mut().bytes.clear();
    screen.writer_mut().fail_write = true;
    screen.writer_mut().partial = 1;

    assert!(screen.commit_rows(2).is_err());
    assert_eq!(screen.writer().bytes, b"\n");
    assert_eq!(screen.queue, b"\n");
    assert_eq!(screen.size(), Size::new(10, 1));
    assert_eq!(screen.tracked_cursor(), Some(Position::ORIGIN));
    assert_eq!(screen.cell(Position::ORIGIN).unwrap().content(), "C");

    screen.writer_mut().fail_write = false;
    screen.flush().unwrap();
    screen.set_str((4, 0), "!", Style::default());
    screen.render().unwrap();
    assert_sent!(&screen.writer().bytes, "\n\n", Cuf::new(4), "!\r");
    assert_eq!(screen.tracked_cursor(), Some(Position::ORIGIN));
    assert_eq!(screen.diverge(), None);
}

#[test]
fn commit_rows_output_failures_preserve_the_logical_release() {
    for failure in ["render", "write", "partial", "flush"] {
        let mut screen = Screen::new(CommitWriter::default(), (10, 3));
        for (y, row) in ["AAAA", "BBBB", "CCCC"].into_iter().enumerate() {
            screen.set_str((0, y as u16), row, Style::default());
        }
        // Away from the last row, so the release writes more than a byte.
        screen.set_cursor_position((2, 0));
        screen.render().unwrap();
        screen.clear_cursor_position();
        screen.writer_mut().bytes.clear();
        if failure == "render" {
            screen.set_str((0, 0), "X", Style::default());
        }
        if failure == "flush" {
            screen.writer_mut().fail_flush_at = screen.writer().flushes + 2;
        } else {
            screen.writer_mut().fail_write = true;
            screen.writer_mut().partial = usize::from(failure == "partial");
        }
        assert!(screen.commit_rows(3).is_err(), "{failure}");
        let retained = if failure == "render" { 3 } else { 0 };
        assert_eq!(screen.size().height, retained, "{failure}");
        assert_eq!(screen.height(), retained, "{failure}");
        screen.writer_mut().fail_write = false;
        screen.writer_mut().fail_flush_at = 0;
        screen.flush().unwrap();
        if failure == "render" {
            screen.commit_rows(3).unwrap();
        }
        screen.writer_mut().bytes.clear();
        screen.resize_height(1);
        screen.set_str((0, 0), "NEW", Style::default());
        screen.render().unwrap();
        let output = s(&screen.writer().bytes);
        assert!(output.contains("NEW"), "{failure}: {output:?}");
        assert!(!output.contains("\x1bM"), "{failure}: {output:?}");
        assert!(!output.contains("A"), "{failure}: {output:?}");
    }
}

#[test]
fn commit_rows_final_flush_failure_keeps_retained_rows_editable() {
    for count in [1, 3] {
        let mut screen = Screen::new(CommitWriter::default(), (10, 3));
        for (y, row) in ["AAAA", "BBBB", "CCCC"].into_iter().enumerate() {
            screen.set_str((0, y as u16), row, Style::default());
        }
        screen.set_cursor_position((1, 0));
        screen.render().unwrap();
        screen.writer_mut().fail_flush_at = screen.writer().flushes + 2;
        assert!(screen.commit_rows(count).is_err());
        assert_eq!(screen.size().height, 3 - count);
        screen.resize_height(4 - count);
        if count == 1 {
            screen.set_str((0, 0), "EDIT", Style::default());
        }
        screen.set_str((0, 3 - count), "NEW", Style::default());
        screen.render().unwrap();
        assert_eq!(screen.cell((0, 3 - count).into()).unwrap().content(), "N");
        if count == 1 {
            assert_eq!(screen.cell(Position::ORIGIN).unwrap().content(), "E");
            assert_eq!(screen.cell((0, 1).into()).unwrap().content(), "C");
        }
        assert_eq!(screen.diverge(), None);
    }
}

#[test]
fn resize_height_preserves_retained_rows() {
    for (height, new_text, expected) in [
        (4, Some("dddd"), seq!["\ndddd\r"]),
        (5, None, seq!["\n\n"]),
        (3, None, seq![""]),
        (2, None, seq![Ed::Below, Cuu::new(1)]),
        (0, None, seq![Cuu::new(2), Ed::Below]),
    ] {
        let mut screen = three_inline_rows();
        screen.resize_height(height);
        if let Some(text) = new_text {
            screen.set_str((0, height - 1), text, Style::default());
        }
        screen.render().unwrap();
        assert_eq!(screen.writer(), &expected, "height={height}");
        assert_eq!(screen.diverge(), None);
        screen.writer_mut().clear();
        screen.render().unwrap();
        assert!(screen.writer().is_empty(), "height={height}");
    }
}

#[test]
fn resize_height_keeps_pending_edits_and_invalidation() {
    let mut screen = three_inline_rows();
    screen.set_str((4, 0), "X", Style::default());
    screen.resize_height(4);
    screen.render().unwrap();
    let output = s(screen.writer());
    assert!(output.contains('X'));
    for retained in ["aaaa", "bbbb", "cccc"] {
        assert!(!output.contains(retained), "{output:?}");
    }
    screen.writer_mut().clear();
    screen.invalidate();
    screen.resize_height(5);
    screen.render().unwrap();
    assert!(s(screen.writer()).contains("aaaaX"));
}

#[test]
fn resize_height_shrink_keeps_the_next_diff_and_zero_can_grow() {
    let mut screen = three_inline_rows();
    screen.resize_height(2);
    screen.render().unwrap();
    screen.writer_mut().clear();
    screen.set_str((4, 1), "B", Style::default());
    screen.render().unwrap();
    assert_sent!(screen.writer(), Cuf::new(4), "B");
    screen.resize_height(0);
    screen.render().unwrap();
    screen.writer_mut().clear();
    screen.resize_height(1);
    screen.set_str((0, 0), "z", Style::default());
    screen.render().unwrap();
    assert_eq!(s(screen.writer()), "z\r");
}

#[test]
fn ambiguous_width_changes_invalidate_only_when_the_policy_changes() {
    let mut screen = Screen::new(Vec::new(), (10, 2));
    screen.render().unwrap();
    screen.writer_mut().clear();
    screen.set_ambiguous_wide(false);
    screen.render().unwrap();
    assert!(screen.writer().is_empty());
    screen.set_ambiguous_wide(true);
    assert!(screen.eaw_wide());
    assert_eq!(screen.str_width("…"), 2);
    screen.render().unwrap();
    assert!(!screen.writer().is_empty());
    screen.writer_mut().clear();
    screen.set_ambiguous_wide(true);
    screen.render().unwrap();
    assert!(screen.writer().is_empty());
}

/// What inserts `content` above a band two rows tall with the cursor at its
/// origin, as `rows` rows, the last of them erased after it or not.
fn inserted(rows: u16, content: &str, erase: bool) -> Vec<u8> {
    let room = (
        Cr,
        Cud::ONE,
        Lf.times(rows),
        Cuu::new(rows + 1),
        Il::new(rows),
    );
    seq![room, content, erase.then_some(El::Right), "\r\n"]
}

#[test]
fn insert_above_counts_wrapped_rows_and_protects_the_right_edge() {
    let styled = "\x1b[1;38;2;255;121;198mstyled\x1b[m ".repeat(10);
    let utf8_styled = "\u{9b}1;38;2;255;121;198mstyled\u{9b}m ".repeat(10);
    for (width, content, rows, erase, wide, grapheme) in [
        (80, styled.as_str(), 1, true, false, false),
        (10, "xxxxxxxxxx", 1, false, false, false),
        (10, "yyyyyyyyyyy", 2, true, false, false),
        (10, "yyyyyyyyyyyyyyyyyyyy", 2, false, false, false),
        (5, "界界界界界", 3, true, false, false),
        (3, "界界界", 3, true, false, true),
        (5, "aaaa界aaa", 2, false, false, false),
        (5, "\x1b[1m界界界界界\x1b[m", 3, true, false, true),
        (5, "aaaa界aaa\u{301}", 2, false, false, true),
        (3, "……………", 2, true, false, false),
        (3, "……………", 5, true, true, false),
        (3, "aa…a", 2, false, true, true),
        (3, "👨‍👩‍👧‍👦", 4, true, false, false),
        (3, "👨‍👩‍👧‍👦", 1, true, false, true),
        (10, "a\t123456789", 2, true, false, false),
        (10, "\t12", 1, false, false, false),
        (10, "12345678\t12", 2, true, false, false),
        (10, "123456789\t12", 2, true, false, false),
        (10, "1234567890\t12", 2, true, false, false),
        (10, "1234567890\t", 1, false, false, false),
        (10, "123456789\t", 1, true, false, false),
        (10, "\t\t\t12", 2, true, false, false),
        (20, "\t\t1234", 1, false, false, false),
        (8, "\t12", 2, true, false, false),
        (1, "\t12", 2, false, false, false),
        (10, "\x1b[1m界\t界\x1b[m", 1, false, false, true),
        (10, "界界界界\t界", 2, true, false, false),
        (10, "aaaaaaa…\t12", 2, true, true, true),
        (10, "\u{301}\t12", 1, false, false, true),
        (10, "1234567890\t\u{301}", 1, false, false, true),
        (0, "abc", 1, true, false, false),
        (0, "\t", 1, true, false, false),
        (0, "a\t123456789", 1, true, false, false),
    ] {
        let mut screen = Screen::new(Vec::new(), (width, 2)).with_eaw_wide(wide);
        screen.set_grapheme_clusters(grapheme);
        screen.insert_above(content).unwrap();
        assert_eq!(
            screen.writer().escape_ascii().to_string(),
            inserted(rows, content, erase).escape_ascii().to_string(),
            "width={width}, wide={wide}, grapheme={grapheme}, content={content:?}"
        );
    }
    let mut screen = Screen::new(Vec::new(), (80, 2));
    screen.insert_above(&utf8_styled).unwrap();
    assert_eq!(*screen.writer(), inserted(1, &styled, true));
}

#[test]
fn insert_above_normalizes_utf8_csi_at_the_right_edge() {
    let mut screen = Screen::new(Vec::new(), (10, 2));
    screen.insert_above("\u{9b}1mxxxxxxxxxx\u{9b}m").unwrap();
    assert_eq!(
        *screen.writer(),
        inserted(1, "\x1b[1mxxxxxxxxxx\x1b[m", false)
    );
}

#[test]
fn insert_above_normalizes_string_framing_and_preserves_payloads() {
    let payload = "0;qÜ✅\u{9b}\u{85}\u{9d}";
    for (encoded, seven_bit) in [
        ("\u{9d}", "\x1b]"),
        ("\u{90}", "\x1bP"),
        ("\u{98}", "\x1bX"),
        ("\u{9e}", "\x1b^"),
        ("\u{9f}", "\x1b_"),
    ] {
        for head in [encoded, seven_bit] {
            for end in ["\u{9c}", "\x1b\\"] {
                let input = format!("{head}{payload}{end}xxxxxxxxxx");
                let mut screen = Screen::new(Vec::new(), (10, 2));
                screen.insert_above(&input).unwrap();
                let sent = format!("{seven_bit}{payload}\x1b\\xxxxxxxxxx");
                assert_eq!(
                    *screen.writer(),
                    inserted(1, &sent, false),
                    "input={input:?}"
                );
            }
        }
    }
    let mut screen = Screen::new(Vec::new(), (10, 2));
    screen.insert_above("\u{9d}0;Ü✅\x07xxxxxxxxxx").unwrap();
    let sent = "\x1b]0;Ü✅\x07xxxxxxxxxx";
    assert_eq!(*screen.writer(), inserted(1, sent, false));
}

#[test]
fn insert_above_preserves_utf8_and_incomplete_sequences() {
    for (input, emitted, rows, erase) in [
        ("1234567Ü✅", "1234567Ü✅", 1, false),
        ("12345678Ü✅", "12345678Ü✅", 2, true),
        ("\u{9b}1;", "\x1b[1;", 1, true),
        ("\u{9b}1;\u{9c}", "\x1b[1;\u{9c}", 1, true),
        ("\u{9d}0;Ü✅\u{85}", "\x1b]0;Ü✅\u{85}", 1, true),
        ("\x1b]0;Ü✅\u{85}", "\x1b]0;Ü✅\u{85}", 1, true),
        ("\u{90}qÜ✅\x07", "\x1bPqÜ✅\x07", 1, true),
        ("\u{9d}0;Ü✅\x1b[1mX", "\x1b]0;Ü✅\x1b[1mX", 1, true),
        ("\x1b[1mÜ✅\x1b[m", "\x1b[1mÜ✅\x1b[m", 1, true),
        ("\x1bÜ\u{9c}", "\x1bÜ\x1b\\", 1, true),
        ("\x1b\u{9c}", "\x1b\u{9c}", 1, true),
        ("\x1b", "\x1b", 1, true),
        (
            "\u{80}\u{84}\u{85}\u{8d}\u{9c}",
            "\x1b@\x1bD\x1bE\x1bM\x1b\\",
            1,
            true,
        ),
    ] {
        let mut screen = Screen::new(Vec::new(), (10, 2));
        screen.insert_above(input).unwrap();
        assert_eq!(
            *screen.writer(),
            inserted(rows, emitted, erase),
            "input={input:?}"
        );
    }
}

#[test]
fn insert_above_normalizes_each_standalone_encoded_control() {
    for control in 0x80..=0x9f {
        let input = char::from(control).to_string();
        let mut screen = Screen::new(Vec::new(), (10, 2));
        screen.insert_above(&input).unwrap();
        let sent = format!("\x1b{}", char::from(control - 0x40));
        assert_eq!(
            *screen.writer(),
            inserted(1, &sent, true),
            "control={control:02x}"
        );
    }
}

#[test]
fn insert_above_tabs_follow_session_stops_with_cursor_tabs_disabled_or_enabled() {
    for tabs in [false, true] {
        let mut screen = Screen::new(Vec::new(), (10, 2));
        let options = screen.optimizations().with_tabs(tabs);
        screen.set_optimizations(options);
        screen.insert_above("a\t123456789").unwrap();
        assert_eq!(*screen.writer(), inserted(2, "a\t123456789", true));
    }
}

#[test]
fn insert_above_preserves_empty_lines() {
    let mut screen = Screen::new(Vec::new(), (10, 2));
    screen.insert_above("a\n").unwrap();
    let lines = to_vec(&("a", El::Right, "\r\n"));
    assert_eq!(*screen.writer(), inserted(2, &s(&lines), true));
}

#[test]
fn multiple_insert_above_emit_one_il_per_call() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (20, 10));
        screen.insert_above("First line").unwrap();
        screen.insert_above("Second line").unwrap();
        screen.insert_above("Third line\nFourth lin").unwrap();
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    let il_total = out.matches("\x1b[L").count()
        + out.matches("\x1b[1L").count()
        + out.matches("\x1b[2L").count();
    assert!(il_total >= 3, "IL count too low ({il_total}) in {out:?}");
    assert!(
        out.contains("\x1b[2L"),
        "expected one multi-line IL in {out:?}"
    );
    for needle in ["First line", "Second line", "Third line", "Fourth lin"] {
        assert!(out.contains(needle), "missing {needle:?}");
    }
}

// --- optimization on/off pairs — each asserts the **discriminating** byte ---

#[test]
fn tab_optimization_on_emits_tab_character() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let opts = Optimizations::default().union(Optimizations::TABS);
        let mut screen = Screen::for_test(&mut buf, (20, 1)).with_optimizations(opts);
        fill(&mut screen, 8, 0, "X");
        fill(&mut screen, 16, 0, "X");
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(
        out.contains('\t'),
        "expected literal tab for advance: {out:?}"
    );
    assert!(!out.contains("\x1b[8C"), "tab should preempt CUF: {out:?}");
}

#[test]
fn tab_optimization_off_emits_cuf_instead_of_tab() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let opts = Optimizations::default().difference(Optimizations::TABS);
        let mut screen = Screen::for_test(&mut buf, (20, 1)).with_optimizations(opts);
        fill(&mut screen, 8, 0, "X");
        fill(&mut screen, 16, 0, "X");
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(
        out.contains("\x1b[8C"),
        "expected CUF 8 instead of tab: {out:?}"
    );
    assert!(!out.contains('\t'), "tab leaked while disabled: {out:?}");
}

#[test]
fn tab_advance_does_not_overshoot_past_last_stop() {
    // Width 24: real tab stops are at 0, 8, 16. A move to column 21 sits
    // past the last interior stop. The renderer must not emit a tab that
    // relies on landing past that stop (the surface right edge), because on
    // a wider display a tab from column 16 goes to 24, not 21. Replaying
    // the bytes with standard 8-column tab stops must still land "B" at
    // column 21.
    let mut buf: Vec<u8> = Vec::new();
    {
        let opts = Optimizations::default().union(Optimizations::TABS);
        let mut screen = Screen::for_test(&mut buf, (24, 1)).with_optimizations(opts);
        fill(&mut screen, 0, 0, "A");
        fill(&mut screen, 21, 0, "B");
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert_eq!(
        column_of(&out, 'B'),
        Some(21),
        "B should land at column 21 under real 8-col tab stops: {out:?}"
    );
}

/// Replay `out` against a terminal with standard 8-column tab stops and
/// return the column where `target` is printed. Handles CR, tab, and the
/// CUF/CUB/CHA cursor moves the renderer emits.
#[cfg(test)]
fn column_of(out: &str, target: char) -> Option<u16> {
    let bytes = out.as_bytes();
    let mut col: u16 = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            0x1b if i + 1 < bytes.len() && bytes[i + 1] == b'[' => {
                let mut j = i + 2;
                let mut num: u16 = 0;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    num = num * 10 + u16::from(bytes[j] - b'0');
                    j += 1;
                }
                if j < bytes.len() {
                    match bytes[j] {
                        b'C' => col += num.max(1),
                        b'D' => col = col.saturating_sub(num.max(1)),
                        b'G' => col = num.saturating_sub(1),
                        _ => {}
                    }
                }
                i = j + 1;
            }
            b'\r' => {
                col = 0;
                i += 1;
            }
            b'\t' => {
                col = (col / 8 + 1) * 8;
                i += 1;
            }
            b'\n' => i += 1,
            c if c < 0x80 => {
                if c as char == target {
                    return Some(col);
                }
                col += 1;
                i += 1;
            }
            _ => {
                // Skip a UTF-8 continuation run, count one display column.
                col += 1;
                i += 1;
                while i < bytes.len() && bytes[i] & 0xC0 == 0x80 {
                    i += 1;
                }
            }
        }
    }
    None
}

#[test]
fn backspace_optimization_on_emits_bs_for_leftward_move() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let opts = Optimizations::default().union(Optimizations::BS);
        let mut screen = Screen::for_test(&mut buf, (20, 5)).with_optimizations(opts);
        fill(&mut screen, 5, 0, "A");
        fill(&mut screen, 3, 1, "B");
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(out.contains('\x08'), "expected literal BS: {out:?}");
    assert!(
        !out.contains("\x1b[3D"),
        "CUB leaked while BS enabled: {out:?}"
    );
}

#[test]
fn backspace_optimization_off_emits_cub() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let opts = Optimizations::default().difference(Optimizations::BS);
        let mut screen = Screen::for_test(&mut buf, (20, 5)).with_optimizations(opts);
        fill(&mut screen, 5, 0, "A");
        fill(&mut screen, 3, 1, "B");
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(out.contains("\x1b[3D"), "expected CUB 3: {out:?}");
    assert!(!out.contains('\x08'), "BS leaked while disabled: {out:?}");
}

#[test]
fn onlcr_on_uses_bare_lf_between_rows() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let opts = Optimizations::default().union(Optimizations::ONLCR);
        let mut screen = Screen::for_test(&mut buf, (10, 3)).with_optimizations(opts);
        for y in 0..3u16 {
            fill(&mut screen, 0, y, "X");
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(
        out.contains("X\nX\nX"),
        "expected bare-LF row separators: {out:?}"
    );
}

#[test]
fn onlcr_off_emits_crlf_between_rows() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let opts = Optimizations::default().difference(Optimizations::ONLCR);
        let mut screen = Screen::for_test(&mut buf, (10, 3)).with_optimizations(opts);
        for y in 0..3u16 {
            fill(&mut screen, 0, y, "X");
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(
        out.contains("X\r\nX\r\nX"),
        "expected CRLF row separators: {out:?}"
    );
}

#[test]
fn rep_on_collapses_run_to_rep_sequence() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let opts = Optimizations::default().union(Optimizations::REP);
        let mut screen = Screen::for_test(&mut buf, (20, 1)).with_optimizations(opts);
        for x in 0..15u16 {
            fill(&mut screen, x, 0, "A");
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(out.contains("A\x1b[14b"), "expected REP 14: {out:?}");
}

#[test]
fn rep_off_repeats_glyph_literally() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let opts = Optimizations::default().difference(Optimizations::REP);
        let mut screen = Screen::for_test(&mut buf, (20, 1)).with_optimizations(opts);
        for x in 0..15u16 {
            fill(&mut screen, x, 0, "A");
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(out.contains("AAAAAAAAAAAAAAA"));
    assert!(
        !out.contains("\x1b[15b"),
        "REP leaked while disabled: {out:?}"
    );
    assert!(
        !out.contains("\x1b[14b"),
        "REP leaked while disabled: {out:?}"
    );
}

// --- content correctness ---

#[test]
fn wide_characters_round_trip_to_output() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (10, 1));
        let wide = ["🌟", "中", "文", "字"];
        for (i, ch) in wide.iter().enumerate() {
            screen.set_cell((i as u16 * 2, 0u16), &Cell::new(*ch, 2));
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    for ch in ["🌟", "中", "文", "字"] {
        assert!(out.contains(ch), "missing {ch}");
    }
}

#[test]
fn zero_width_combining_mark_reaches_output() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (5, 1));
        screen.set_cell((0u16, 0u16), &Cell::new("a\u{0301}", 1));
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    assert!(s(&buf).contains("a\u{0301}"));
}

#[test]
fn styled_text_emits_specific_sgr_payloads() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (4, 1)).with_color_profile(Profile::TrueColor);
        screen.set_cell(
            (0u16, 0u16),
            &Cell::new("X", 1).with_style(Style::default().bold()),
        );
        screen.set_cell(
            (1u16, 0u16),
            &Cell::new("X", 1).with_style(Style::default().fg(Color::rgb(255, 0, 0))),
        );
        screen.set_cell(
            (2u16, 0u16),
            &Cell::new("X", 1).with_style(Style::default().bg(Color::rgb(0, 255, 0))),
        );
        screen.set_cell(
            (3u16, 0u16),
            &Cell::new("X", 1).with_style(Style::default().bold().fg(Color::rgb(0, 0, 255))),
        );
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(out.contains("\x1b[1m"), "missing bold SGR: {out:?}");
    assert!(out.contains("38;2;255;0;0"), "missing TC red fg: {out:?}");
    assert!(out.contains("48;2;0;255;0"), "missing TC green bg: {out:?}");
    assert!(out.contains("38;2;0;0;255"), "missing TC blue fg: {out:?}");
}

#[test]
fn hyperlink_only_cell_changes_reach_the_renderer() {
    for text in ["x", " "] {
        let mut screen = Screen::new(Vec::new(), (2, 1));
        screen.set_color_profile(Profile::TrueColor);
        screen.set_cell((0, 0), &Cell::new(text, 1));
        screen.render().unwrap();
        screen.writer_mut().clear();

        screen
            .cell_mut((0, 0))
            .unwrap()
            .set_link(Some(crate::style::test_link("https://x", "")));
        screen.render().unwrap();
        let expected = format!("\x1b]8;;https://x\x1b\\{text}\x1b]8;;\x1b\\");
        assert!(s(screen.writer()).contains(&expected));
        assert_eq!(screen.diverge(), None);
        screen.writer_mut().clear();

        screen
            .cell_mut((0, 0))
            .unwrap()
            .set_link(Some(crate::style::test_link("https://x", "")));
        screen.render().unwrap();
        assert!(screen.writer().is_empty());

        screen.cell_mut((0, 0)).unwrap().set_link(None);
        screen.render().unwrap();
        assert!(!screen.writer().is_empty());
        assert!(!s(screen.writer()).contains("\x1b]8;"));
        assert_eq!(screen.diverge(), None);
    }
}

#[test]
fn hyperlinks_emit_osc8_with_url() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (10, 1));
        let link = crate::style::test_link("https://example.com", "");
        for (i, ch) in "link".chars().enumerate() {
            let mut cell = Cell::new(ch.to_string(), 1);
            cell.set_link(Some(link.clone()));
            screen.set_cell((i as u16, 0u16), &cell);
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(
        out.contains("\x1b]8;;https://example.com"),
        "missing OSC 8 open: {out:?}"
    );
    assert!(out.contains("\x1b]8;;\x1b\\") || out.contains("\x1b]8;;\x07"));
    assert!(out.contains("link"));
}

#[test]
fn hyperlinks_suppressed_under_disabled_profile() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (10, 1)).with_color_profile(Profile::Disabled);
        let link = crate::style::test_link("https://example.com", "");
        for (i, ch) in "link".chars().enumerate() {
            let mut cell = Cell::new(ch.to_string(), 1);
            cell.set_link(Some(link.clone()));
            screen.set_cell((i as u16, 0u16), &cell);
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(
        !out.contains("\x1b]8;"),
        "OSC 8 leaked under Disabled profile: {out:?}"
    );
    assert!(out.contains("link"), "glyphs still rendered: {out:?}");
}

#[test]
fn switch_buffer_resizes_and_repaints() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (5, 3));
        fill(&mut screen, 0, 0, "X");
        screen.render().unwrap();
        screen.flush().unwrap();
        screen.writer_mut().clear();

        screen.resize((10, 6));
        fill(&mut screen, 0, 1, "Y");
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    assert!(s(&buf).contains('X'));
    assert!(s(&buf).contains('Y'));
    assert!(s(&buf).contains("\x1b[J"));
}

#[test]
fn scroll_optimization_default_keeps_bottom_row_glyph() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (10, 5));
        screen.set_alt_screen(true);
        for y in 0..5u16 {
            for x in 0..10u16 {
                screen.set_cell(
                    (x, y),
                    &Cell::new(char::from(b'A' + y as u8).to_string(), 1),
                );
            }
        }
        screen.render().unwrap();
        screen.flush().unwrap();
        for y in 0..4u16 {
            for x in 0..10u16 {
                screen.set_cell(
                    (x, y),
                    &Cell::new(char::from(b'A' + 1 + y as u8).to_string(), 1),
                );
            }
        }
        for x in 0..10u16 {
            screen.set_cell((x, 4u16), &Cell::new("F", 1));
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    assert!(s(&buf).contains('F'));
}

#[test]
fn large_buffer_renders_bottom_right_glyph() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (1000, 1000));
        screen.set_cell((999u16, 999u16), &Cell::new("X", 1));
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    assert!(s(&buf).contains('X'));
}

// --- style variants — each underline / attribute SGR is emitted ---

#[test]
fn underline_styles_emit_extended_sgr_params() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (10, 1));
        let styles = [
            UnderlineStyle::Single,
            UnderlineStyle::Double,
            UnderlineStyle::Curly,
            UnderlineStyle::Dotted,
            UnderlineStyle::Dashed,
        ];
        for (i, u) in styles.iter().enumerate() {
            let st = Style::default().underline_style(*u);
            screen.set_cell((i as u16, 0u16), &Cell::new("U", 1).with_style(st));
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(out.contains("\x1b[4m"));
    assert!(out.contains("\x1b[4:2m"));
    assert!(out.contains("\x1b[4:3m"));
    assert!(out.contains("\x1b[4:4m"));
    assert!(out.contains("\x1b[4:5m"));
}

#[test]
fn text_attribute_variants_emit_matching_sgr_params() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (5, 1));
        let styles = [
            Style::default().italic(),
            Style::default().faint(),
            Style::default().reverse(),
            Style::default().strikethrough(),
            Style::default().bold(),
        ];
        for (i, st) in styles.iter().enumerate() {
            screen.set_cell((i as u16, 0u16), &Cell::new("A", 1).with_style(*st));
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(
        out.contains("\x1b[3m") || out.contains(";3m"),
        "italic: {out:?}"
    );
    assert!(
        out.contains("\x1b[2m") || out.contains(";2m"),
        "faint: {out:?}"
    );
    assert!(
        out.contains("\x1b[7m") || out.contains(";7m"),
        "reverse: {out:?}"
    );
    assert!(
        out.contains("\x1b[9m") || out.contains(";9m"),
        "strikethrough: {out:?}"
    );
    assert!(
        out.contains("\x1b[1m") || out.contains(";1m"),
        "bold: {out:?}"
    );
}

#[test]
fn color_downsampling_emits_profile_specific_sgr() {
    let cases = [
        (Profile::TrueColor, "\x1b[38;2;"),
        (Profile::Ansi256, "\x1b[38;5;"),
    ];
    for (profile, needle) in cases {
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut screen = Screen::for_test(&mut buf, (3, 1)).with_color_profile(profile);
            let cell = Cell::new("C", 1).with_style(Style::default().fg(Color::rgb(123, 234, 45)));
            screen.set_cell((0u16, 0u16), &cell);
            screen.render().unwrap();
            screen.flush().unwrap();
        }
        let out = s(&buf);
        assert!(
            out.contains(needle),
            "profile {profile:?} missing {needle:?}: {out:?}"
        );
    }
}

// --- phantom cursor on the right margin ---
//
// `set_alt_screen(true)` flips relative_cursor=false internally so
// this covers the fullscreen + absolute-cursor configuration
// without runtime mutation.

#[test]
fn pending_wrap_at_bottom_right_never_scrolls_the_viewport() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (5, 3));
        screen.set_alt_screen(true);
        for y in 0..3u16 {
            screen.set_cell((4u16, y), &Cell::new("X", 1));
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let mut vt = vt100::Parser::new(3, 5, 0);
    vt.process(&buf);
    // A glyph after a pending wrap goes on to the next row, which the
    // emulator joins to this one in `contents`.
    let rows: Vec<_> = vt.screen().rows(0, 5).collect();
    assert_eq!(rows, ["    X", "    X", "    X"]);
    assert!(
        ![
            SetMode(Mode::AUTO_WRAP).to_string(),
            ResetMode(Mode::AUTO_WRAP).to_string()
        ]
        .iter()
        .any(|mode| s(&buf).contains(mode)),
        "leave the caller's wrap mode alone"
    );
}

// --- line clearing / repeated content ---

#[test]
fn line_clearing_uses_el_when_row_shrinks() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (10, 3));
        for x in 0..10u16 {
            fill(&mut screen, x, 0, "X");
        }
        screen.render().unwrap();
        screen.flush().unwrap();
        for x in 0..10u16 {
            let c = if x == 0 {
                Cell::new("X", 1)
            } else {
                Cell::BLANK
            };
            screen.set_cell((x, 0u16), &c);
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(out.contains("\x1b[K"), "missing EL: {out:?}");
}

#[test]
fn ech_on_mid_row_blanks_emit_erase_character() {
    let mut buf: Vec<u8> = Vec::new();
    let prime_len;
    {
        let opts = Optimizations::default()
            .union(Optimizations::ECH)
            .difference(Optimizations::TABS | Optimizations::CHT);
        let mut screen = Screen::for_test(&mut buf, (20, 1)).with_optimizations(opts);
        for x in 0..20u16 {
            fill(&mut screen, x, 0, "X");
        }
        screen.render().unwrap();
        screen.flush().unwrap();
        prime_len = screen.writer().len();
        fill(&mut screen, 0, 0, "A");
        for x in 1..19u16 {
            fill(&mut screen, x, 0, " ");
        }
        fill(&mut screen, 19, 0, "B");
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf[prime_len..]);
    let has_ech = (1..=20).any(|n| out.contains(&format!("\x1b[{n}X")));
    assert!(has_ech, "missing ECH: {out:?}");
    assert!(out.contains('A') && out.contains('B'));
}

#[test]
fn ech_off_mid_row_blanks_emit_literal_spaces() {
    let mut buf: Vec<u8> = Vec::new();
    let prime_len;
    {
        let opts = Optimizations::default().difference(
            Optimizations::ECH | Optimizations::REP | Optimizations::TABS | Optimizations::CHT,
        );
        let mut screen = Screen::for_test(&mut buf, (20, 1)).with_optimizations(opts);
        for x in 0..20u16 {
            fill(&mut screen, x, 0, "X");
        }
        screen.render().unwrap();
        screen.flush().unwrap();
        prime_len = screen.writer().len();
        fill(&mut screen, 0, 0, "A");
        for x in 1..19u16 {
            fill(&mut screen, x, 0, " ");
        }
        fill(&mut screen, 19, 0, "B");
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf[prime_len..]);
    assert!(
        out.contains("                  "),
        "expected 18-space run between A and B: {out:?}"
    );
    for n in 1..=20 {
        assert!(
            !out.contains(&format!("\x1b[{n}X")),
            "ECH leaked with cap disabled: {out:?}"
        );
    }
}

// --- alt-screen ---

#[test]
fn fullscreen_toggle_repaints_and_leaves_modes_to_the_caller() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (3, 3));
        screen.move_cursor_to((1, 1)).unwrap();
        screen.set_alt_screen(true);
        screen.render().unwrap();
        screen.set_alt_screen(false);
        screen.flush().unwrap();
    }
    let out = s(&buf);
    // Going fullscreen discards the tracked contents, so the frame is a full
    // repaint from the home position...
    assert!(
        out.contains(&s(&seq![Cup::new(0, 0), Ed::Below])),
        "missing HOME+ED: {out:?}"
    );
    // ...but the buffer switch itself is a terminal mode the caller owns.
    assert!(
        !out.contains("\x1b[?1049"),
        "screen must not emit 1049: {out:?}"
    );
}

#[test]
fn leaving_fullscreen_repaints_too() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (3, 1));
        screen.set_alt_screen(true);
        fill(&mut screen, 0, 0, "A");
        screen.render().unwrap();
        // Back to the normal buffer, drawing the same content. The tracked
        // contents describe the buffer just left, not the one now showing, so
        // a diff against them would emit nothing and leave the band blank.
        screen.set_alt_screen(false);
        fill(&mut screen, 0, 0, "A");
        screen.render().unwrap();
    }
    let out = s(&buf);
    assert_eq!(out.matches('A').count(), 2, "second frame skipped: {out:?}");
}

#[test]
fn renderer_redraws_when_style_changes() {
    for text in ["AAAAAAAAA", "AAéAAAéAA"] {
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut screen = Screen::new(&mut buf, (9, 1)).with_color_profile(Profile::TrueColor);
            screen.set_str((0, 0), text, Style::EMPTY);
            screen.render().unwrap();
            screen.writer_mut().clear();

            screen.set_cell(
                (3u16, 0u16),
                &Cell::new("A", 1).with_style(Style::default().bold()),
            );
            let mut linked = Cell::new("A", 1);
            linked.set_link(Some(crate::style::test_link("https://example.test", "")));
            screen.set_cell((5u16, 0u16), &linked);
            screen.render().unwrap();
            assert_eq!(screen.diverge(), None, "{text:?}");
        }
        let out = s(&buf);
        assert!(out.matches('A').count() >= 2, "{text:?}");
        assert!(out.contains("\x1b[1m"), "missing bold SGR: {out:?}");
        assert!(
            out.contains("\x1b]8;;https://example.test"),
            "missing hyperlink: {out:?}"
        );
    }
}

#[test]
fn basic_color_fg_emits_sgr_31() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (1, 1)).with_color_profile(Profile::Ansi);
        let cell = Cell::new("X", 1).with_style(Style::default().fg(Color::Red));
        screen.set_cell((0u16, 0u16), &cell);
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(
        out.contains("\x1b[31m"),
        "missing 16-color red SGR: {out:?}"
    );
}

// --- multi-frame output cases ---

#[test]
fn scroll_to_bottom_in_inline_mode_renders_both_frames() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (10, 5));

        screen.set_str((0u16, 0u16), "ABC", crate::style::Style::default());
        screen.render().unwrap();
        screen.flush().unwrap();

        screen.set_str((0u16, 0u16), "XXX", crate::style::Style::default());
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(out.contains("ABC"));
    assert!(out.contains("XXX"));
}

#[test]
fn alt_screen_insert_line_in_middle_renders_both_frames() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen =
            Screen::for_test(&mut buf, (10, 5)).with_optimizations(Optimizations::none());
        screen.set_alt_screen(true);
        screen.invalidate();

        draw_wrapped(&mut screen, "ABC\nDEF\nGHI\n");
        screen.render().unwrap();
        screen.flush().unwrap();
        let out = s(screen.writer());
        for needle in ["ABC", "DEF", "GHI"] {
            assert!(out.contains(needle), "missing {needle:?}");
        }
        assert_eq!(screen.tracked_cursor(), Some(Position::new(3, 2)));
        screen.writer_mut().clear();

        blank_screen(&mut screen);
        draw_wrapped(&mut screen, "ABC\n\nDEF\nGHI");
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    // From row 3, RI + CR + EL blanks row 2. LF moves DEF to row 3,
    // then CR + LF moves GHI to row 4.
    assert_sent!(buf, Ri, "\r", El::Right, "\nDEF\r\nGHI");
}

#[test]
fn inline_erase_until_end_of_line_clears_trailing_cells() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (10, 5));

        screen.set_str((0u16, 1u16), "ABCEFGHIJK", crate::style::Style::default());
        screen.render().unwrap();
        screen.flush().unwrap();

        for x in 0..10u16 {
            let cell = match x {
                0 => Cell::new("A", 1),
                1 => Cell::new("B", 1),
                2 => Cell::new("C", 1),
                3 => Cell::new("E", 1),
                _ => Cell::BLANK,
            };
            screen.set_cell((x, 1u16), &cell);
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(out.contains("ABCEFGHIJK"));
    let cleared = out.contains("\x1b[K")
        || out.contains("\x1b[0K")
        || out.contains("\x1b[6X")
        || out.contains("      ");
    assert!(
        cleared,
        "no clearing sequence in cumulative output: {out:?}"
    );
}

#[test]
fn redraw_identical_frame_after_clear_emits_zero_bytes() {
    let mut buf: Vec<u8> = Vec::new();
    let bytes_after_frame_one;
    {
        let mut screen = Screen::for_test(&mut buf, (20, 4));
        screen.set_str((0, 0), "Hello", crate::style::Style::default());
        screen.set_str((0, 1), "World", crate::style::Style::default());
        screen.set_str((0, 2), "!!!!", crate::style::Style::default());
        let mut wide = Cell::new("語", 2).with_style(Style::new().bg(Color::Blue));
        wide.set_link(Some(crate::style::test_link("https://example.test", "")));
        screen.set_cell((8, 2), &wide);
        screen.render().unwrap();
        screen.flush().unwrap();
        bytes_after_frame_one = screen.writer().len();

        // Frame 2: clear + identical redraw. Must produce no bytes.
        screen.clear();
        screen.set_str((0, 0), "Hello", crate::style::Style::default());
        screen.set_str((0, 1), "World", crate::style::Style::default());
        screen.set_str((0, 2), "!!!!", crate::style::Style::default());
        screen.set_cell((8, 2), &wide);
        screen.render().unwrap();
        screen.flush().unwrap();

        let after = screen.writer().len();
        assert_eq!(
            after,
            bytes_after_frame_one,
            "expected zero bytes for identical redraw, got {} new bytes: {:?}",
            after - bytes_after_frame_one,
            String::from_utf8_lossy(&screen.writer()[bytes_after_frame_one..])
        );
    }
}

/// The fullscreen flag is a render property, not a mode: it retargets the
/// renderer without touching the terminal. Emitting DECSET 1049 belongs to
/// `Program`.
#[test]
fn test_alt_screen() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (80, 24));
        screen.set_alt_screen(true);
        assert!(screen.fullscreen());
        screen.set_alt_screen(false);
        assert!(!screen.fullscreen());
        screen.flush().unwrap();
    }
    // Switching buffers is the terminal's business: the screen only flips how
    // it addresses cells, so no 1049 comes out of it.
    assert!(buf.is_empty(), "screen must not emit modes: {buf:02x?}");
}

#[test]
fn test_screen_clears_stale_chars_after_navigating() {
    // Simulate the file_explorer scenario: a row that had a long
    // line in frame N becomes blank in frame N+1. The bytes emitted
    // for frame N+1 must clear every column that frame N had
    // written. This is the "stale glyph" reproduction.
    let mut frames: Vec<u8> = Vec::new();
    let frame2_start;
    {
        let mut screen = Screen::for_test(&mut frames, (40, 5));
        screen.clear();
        {
            screen.set_str(
                (0, 2),
                "icu_segmenter = \"compiled_data\"",
                crate::style::Style::default(),
            );
        };
        screen.render().unwrap();
        screen.flush().unwrap();
        // Mark where frame 2 starts so it can be inspected alone while the
        // renderer's diff state carries over.
        frame2_start = screen.writer().len();
        screen.clear();
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let frame2 = &frames[frame2_start..];
    let s = String::from_utf8_lossy(frame2);

    // The rendered frame must include some form of clearing for
    // row 2 — either ECH/EL/spaces. If none of these are present,
    // the row will keep showing the old characters.
    let has_clear = s.contains("\x1b[K")
        || s.contains("\x1b[0K")
        || s.bytes().filter(|b| *b == b'X').count() > 0
        || s.contains("                              ");
    assert!(
        has_clear,
        "frame 2 did not clear stale chars on row 2: {:02x?}",
        frame2
    );
}

#[test]
fn truecolor_termcap_upgrade_repaints_unchanged_cells() {
    let mut screen = Screen::for_test(Vec::new(), (1, 1)).with_color_profile(Profile::Ansi256);
    screen.set_cell(
        (0u16, 0u16),
        &Cell::new("X", 1).with_style(Style::default().fg(Color::rgb(255, 0, 0))),
    );
    screen.render().unwrap();

    let first_len = screen.writer().len();
    let first = s(screen.writer());
    assert!(
        first.contains("\x1b[38;5;"),
        "first frame should be downsampled: {first:?}"
    );

    // A truecolor discovery reaches the renderer as a profile change; the
    // point of the test is that raising it repaints cells that did not change.
    screen.set_color_profile(Profile::TrueColor);
    screen.render().unwrap();

    let second = s(&screen.writer()[first_len..]);
    assert!(
        second.contains("\x1b[38;2;255;0;0m"),
        "unchanged cell must be repainted after truecolor upgrade: {second:?}"
    );
}

#[test]
fn move_cursor_by_offsets_the_tracked_cursor() {
    let mut screen = Screen::for_test(Vec::new(), (80, 24));
    screen.move_cursor_to((10, 5)).unwrap();
    screen.move_cursor_by(-3, 2).unwrap();
    assert_eq!(screen.tracked_cursor(), Some(Position::new(7, 7)));
    // Saturates at the origin rather than wrapping.
    screen.move_cursor_by(-100, -100).unwrap();
    assert_eq!(screen.tracked_cursor(), Some(Position::ORIGIN));
}

// --- BCE: pen reset before a scrolling newline ---

/// Inline downward moves are emitted as literal `\n`, which scrolls the
/// host when the destination row does not exist yet. Under back-color
/// erase that scroll paints the exposed row with the active pen's
/// background, and no later diff repairs it — so every newline the
/// renderer emits has to leave the pen at the default first.
#[test]
fn inline_render_resets_pen_before_every_newline() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (10, 3));
        // `for_test` derives capabilities and colour from `$TERM`, and BCE
        // is exactly what decides whether the reset is needed. Pin both so
        // the assertion means the same thing on every platform.
        screen.set_optimizations(Optimizations::modern().with_bce(true));
        screen.set_color_profile(crate::color::Profile::Ansi);
        let bg = Style::default().bg(Color::Blue);
        for y in 0..3u16 {
            screen.set_str((0, y), "abcdefghij", bg);
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(
        out.contains("\u{1b}[44m"),
        "expected a painted background: {out:?}"
    );
    for (i, _) in out.match_indices('\n') {
        assert!(
            out[..i].trim_end_matches('\r').ends_with("\u{1b}[m"),
            "newline at byte {i} is not preceded by a pen reset: {out:?}"
        );
    }
}

/// The reset is only worth its bytes when the pen carries a background:
/// back-color erase paints nothing else, so an unstyled frame must not
/// pay for it. Pinned to the same capabilities as the test above, so
/// this proves the background is what gates the reset — not a missing
/// BCE flag.
#[test]
fn inline_render_without_background_emits_no_pen_resets() {
    let mut buf: Vec<u8> = Vec::new();
    {
        let mut screen = Screen::for_test(&mut buf, (10, 3));
        screen.set_optimizations(Optimizations::modern().with_bce(true));
        screen.set_color_profile(crate::color::Profile::Ansi);
        for y in 0..3u16 {
            screen.set_str((0, y), "abcdefghij", Style::default());
        }
        screen.render().unwrap();
        screen.flush().unwrap();
    }
    let out = s(&buf);
    assert!(
        !out.contains("\u{1b}[m"),
        "an unstyled frame should need no pen reset: {out:?}"
    );
}

/// Render two frames of a two-pane layout and return the bytes the second
/// one emits.
///
/// The layout is a static "file tree" in the left `SIDEBAR` columns of the
/// top `TREE_ROWS` rows, with a scrolling content pane beside it. Frame two
/// scrolls the pane by `SHIFT`; the tree is painted identically both times.
///
/// Two details make this reproduce the case `set_scroll_optimize` exists
/// for, and both are load-bearing:
///
/// * the tree is shorter than the screen, so the rows below it match
///   exactly after the shift and seed a hunk — `grow_hunks` cannot start
///   from nothing, and a full-height tree detects no scroll at all;
/// * the content differs a lot from row to row, the way real source or log
///   lines do, so repainting a row in place costs far more cells than
///   repainting the narrow tree after a scroll. With near-identical rows
///   the cost analysis correctly declines to grow.
fn two_pane_second_frame(scroll_optimize: bool, sync_output: bool) -> String {
    const W: u16 = 40;
    const H: u16 = 12;
    const SIDEBAR: u16 = 10;
    const TREE_ROWS: u16 = 4;
    const SHIFT: usize = 3;

    fn paint(screen: &mut Screen<Vec<u8>>, offset: usize) {
        for y in 0..H {
            if y < TREE_ROWS {
                for (i, ch) in format!("tree-{y:02}").chars().enumerate() {
                    screen.set_cell((i as u16, y), &Cell::new(ch.to_string(), 1));
                }
            }
            let n = y as usize + offset;
            let body: String = "abcdefghijklmnopqrstuvwxyz0123456789"
                .chars()
                .cycle()
                .skip(n * 7 % 36)
                .take((W - SIDEBAR) as usize)
                .collect();
            for (i, ch) in body.chars().enumerate() {
                screen.set_cell((SIDEBAR + i as u16, y), &Cell::new(ch.to_string(), 1));
            }
        }
    }

    // Pin the scroll capabilities rather than inheriting them from the
    // environment: which sequence implements the scroll is irrelevant here,
    // but whether one is emitted at all is the whole assertion.
    let opts = Optimizations::default()
        .union(Optimizations::SU_SD | Optimizations::CSR | Optimizations::IL_DL);
    let mut screen = Screen::for_test(Vec::new(), (W, H)).with_optimizations(opts);
    screen.set_alt_screen(true);
    screen.set_scroll_optimize(scroll_optimize);
    screen.set_synchronized_output(sync_output);

    paint(&mut screen, 0);
    screen.render().unwrap();
    screen.flush().unwrap();
    let mut vt = vt100::Parser::new(H, W, 0);
    vt.process(screen.writer());
    screen.writer_mut().clear();

    paint(&mut screen, SHIFT);
    screen.render().unwrap();
    screen.flush().unwrap();
    vt.process(screen.writer());
    assert_emulated(&screen, &vt);
    s(screen.writer())
}

#[test]
fn scroll_detection_keeps_the_tree_outside_the_scroll_region() {
    // Without synchronized output only rows that land whole scroll: delete
    // three rows starting below the tree, and repair the four right panes
    // with horizontal edits, leaving every tree cell untouched.
    let out = two_pane_second_frame(true, false);
    assert!(
        out.contains(&s(&seq![Cup::new(4, 0), Dl::new(3)])),
        "{out:?}"
    );
    assert_eq!(
        out.matches(&Ich::new(15).unwrap().to_string()).count(),
        4,
        "{out:?}"
    );
    assert!(!out.contains("tree-"), "{out:?}");
    // A frame presented at once may carry the tree along with the panes
    // and redraw its few cells, which costs less than shifting each pane.
    let synced = two_pane_second_frame(true, true);
    assert!(synced.contains("tree-"), "{synced:?}");
    assert!(synced.len() < out.len(), "{synced:?} against {out:?}");
}

/// Check that an emulator fed what `screen` wrote shows its cells.
fn assert_emulated(screen: &Screen<Vec<u8>>, vt: &vt100::Parser) {
    let size = screen.size();
    for y in 0..size.height {
        for x in 0..size.width {
            let actual = vt.screen().cell(y, x).unwrap().contents();
            let expected = screen.cell((x, y).into()).unwrap();
            assert_eq!(
                if actual.is_empty() { " " } else { &actual },
                expected.content(),
                "at ({x}, {y})"
            );
        }
    }
}

/// Render two frames of a 40 by 12 view and return the bytes the second
/// writes, after checking an emulator shows it. Each row holds `fixed` at
/// its start, then text that differs a lot from row to row, the way source
/// or log lines do; frame two scrolls the text by `shift` rows.
fn pane_scroll_frame(fixed: &str, scroll: bool, sync_output: bool, shift: i32) -> String {
    const W: u16 = 40;
    const H: u16 = 12;

    let paint = |screen: &mut Screen<Vec<u8>>, offset: i32| {
        for y in 0..H {
            screen.set_str((0, y), fixed, Style::default());
            let n = (y as i32 + offset).rem_euclid(36) as usize;
            let body: String = "abcdefghijklmnopqrstuvwxyz0123456789"
                .chars()
                .cycle()
                .skip(n * 7 % 36)
                .take(usize::from(W) - fixed.len())
                .collect();
            screen.set_str((fixed.len() as u16, y), &body, Style::default());
        }
    };

    let opts = Optimizations::default()
        .union(Optimizations::SU_SD | Optimizations::CSR | Optimizations::IL_DL);
    let mut screen = Screen::for_test(Vec::new(), (W, H)).with_optimizations(opts);
    screen.set_alt_screen(true);
    screen.set_scroll_optimize(scroll);
    screen.set_synchronized_output(sync_output);

    paint(&mut screen, 0);
    screen.render().unwrap();
    screen.flush().unwrap();
    let mut vt = vt100::Parser::new(H, W, 0);
    vt.process(screen.writer());
    screen.writer_mut().clear();

    paint(&mut screen, shift);
    screen.render().unwrap();
    screen.flush().unwrap();
    vt.process(screen.writer());
    assert_emulated(&screen, &vt);
    s(screen.writer())
}

/// Whether `out` contains a physical scroll emitted as an escape sequence.
///
/// Matching a fixed shift (`\x1b[3S`) would read every other magnitude as
/// "no scroll", so a regression at a different shift would pass silently.
/// Scans for `ESC M` and for a CSI whose final byte is one of `S`/`T`/`M`/`L`,
/// with or without a count: the writers omit the parameter at one row, so
/// requiring a digit would miss every single-row scroll.
///
/// One form is invisible here. The whole screen scrolls up by line feeds on
/// its last row, byte-identical to the cursor stepping down, so no scan can
/// tell them apart. Give a test a region shorter than the view when it
/// needs this helper to see the scroll.
fn scrolled(out: &str) -> bool {
    if out.contains("\x1bM") {
        return true;
    }
    let b = out.as_bytes();
    for (i, w) in b.windows(2).enumerate() {
        if w != b"\x1b[" {
            continue;
        }
        let mut j = i + 2;
        while j < b.len() && (b[j].is_ascii_digit() || b[j] == b';') {
            j += 1;
        }
        if j < b.len() && matches!(b[j], b'S' | b'T' | b'M' | b'L') {
            return true;
        }
    }
    false
}

#[test]
fn scrolled_sees_scrolls_with_and_without_a_count() {
    // The writers omit the parameter at one row, so the helper has to match
    // both spellings or every single-row scroll reads as "no scroll".
    assert!(scrolled("\x1b[3S"), "counted scroll up");
    assert!(scrolled("\x1b[S"), "scroll up, count omitted");
    assert!(scrolled("\x1b[T"), "scroll down, count omitted");
    assert!(scrolled("\x1b[M"), "delete line, count omitted");
    assert!(scrolled("\x1b[L"), "insert line, count omitted");
    assert!(scrolled("\x1bM"), "reverse index");
    assert!(!scrolled("\x1b[2J\x1b[H"), "clear and home are not scrolls");
    assert!(!scrolled("\x1b[5;1Hhello"), "positioning is not a scroll");
    // Documented blind spot: indistinguishable from a cursor step down.
    assert!(!scrolled("hello\n"), "a bare line feed is not matched");
}

#[test]
fn a_plain_scroll_scrolls_with_or_without_sync_output() {
    // Every row of a full-width view lands where it belongs, so a scroll
    // moves nothing that should stay and needs nothing hidden: either way,
    // and in either direction, the frame writes about the three rows the
    // scroll opens. Without scrolling, each row shifts sideways instead.
    let opened = 3 * 40 + 32;
    let shifted = pane_scroll_frame("", false, false, 3);
    assert_eq!(
        shifted.matches(&Ich::new(15).unwrap().to_string()).count(),
        12,
        "{shifted:?}"
    );
    assert!(shifted.len() > opened, "{shifted:?}");
    for shift in [3, -3] {
        for sync in [false, true] {
            let out = pane_scroll_frame("", true, sync, shift);
            assert!(
                out.len() < opened,
                "shift {shift}, sync {sync}: {} bytes: {out:?}",
                out.len()
            );
        }
    }
}

#[test]
fn a_scroll_that_would_blank_kept_cells_waits_for_sync_output() {
    // A label on every row lands whole too, but a scroll blanks the rows it
    // opens before they are drawn, and the label with them: on screen it
    // would vanish and come back. Only a frame presented at once hides
    // that, so without one the text shifts and the label is never written.
    let unsynced = pane_scroll_frame("[ok]", true, false, 3);
    assert!(!unsynced.contains("[ok]"), "{unsynced:?}");
    let synced = pane_scroll_frame("[ok]", true, true, 3);
    assert!(synced.contains("[ok]"), "{synced:?}");
    assert!(synced.len() < unsynced.len(), "{synced:?}");
}

/// Render frames of a scrolling pane beside a scrollbar thumb, one more
/// for each entry of `sync_output`, scrolled three rows further each time
/// with synchronized output as the entry says, and return the bytes each
/// one after the first writes.
///
/// Column 0 holds a space on every row, and the thumb is a background color
/// parked at a fixed row. Every row's *content* is identical, so row hashes
/// cannot tell the thumb apart from plain track -- only full cell equality
/// can.
fn thumb_frames(sync_output: &[bool]) -> Vec<String> {
    const W: u16 = 40;
    const H: u16 = 12;
    const THUMB_ROW: u16 = 2;

    fn paint(screen: &mut Screen<Vec<u8>>, offset: usize) {
        for y in 0..H {
            let track = if y == THUMB_ROW {
                Cell::new("\u{2588}", 1).with_style(Style::default().bg(Color::Red))
            } else {
                Cell::new(" ", 1)
            };
            screen.set_cell((0, y), &track);
            let n = y as usize + offset;
            let body: String = "abcdefghijklmnopqrstuvwxyz0123456789"
                .chars()
                .cycle()
                .skip(n * 7 % 36)
                .take((W - 1) as usize)
                .collect();
            screen.set_str((1, y), &body, Style::default());
        }
    }

    let opts = Optimizations::default()
        .union(Optimizations::SU_SD | Optimizations::CSR | Optimizations::IL_DL);
    // Pin the profile: `for_test` detects it from the live environment, so
    // under NO_COLOR the thumb would repaint with no colour bytes at all
    // and a colour-based assertion would pass vacuously.
    let mut screen = Screen::for_test(Vec::new(), (W, H))
        .with_optimizations(opts)
        .with_color_profile(crate::color::Profile::TrueColor);
    screen.set_alt_screen(true);
    screen.set_scroll_optimize(true);

    paint(&mut screen, 0);
    screen.render().unwrap();
    screen.flush().unwrap();
    let mut vt = vt100::Parser::new(H, W, 0);
    vt.process(screen.writer());
    let mut outs = Vec::new();
    for (k, &sync) in sync_output.iter().enumerate() {
        screen.writer_mut().clear();
        screen.set_synchronized_output(sync);
        paint(&mut screen, 3 * (k + 1));
        screen.render().unwrap();
        screen.flush().unwrap();
        vt.process(screen.writer());
        assert_emulated(&screen, &vt);
        outs.push(s(screen.writer()));
    }
    outs
}

#[test]
fn styled_thumb_is_left_alone_without_sync_output() {
    // A fixed column whose meaning is carried entirely by style. Without
    // synchronized output only rows that land whole scroll, which leaves
    // the thumb's row out of the scroll: the rows below it still scroll.
    let [out] = &thumb_frames(&[false])[..] else {
        unreachable!()
    };
    // The thumb glyph appears nowhere in the pane, so its absence means the
    // fixed column was never touched, in any colour profile.
    assert!(
        !out.contains('\u{2588}'),
        "an unmoved thumb must not be repainted: {out:?}"
    );
    assert!(
        out.contains(&Dl::new(3).unwrap().to_string()),
        "the rows below scroll: {out:?}"
    );
}

#[test]
fn styled_thumb_scrolls_and_is_repainted_under_sync_output() {
    // With an atomic frame the cheaper plan is taken: the thumb moves with
    // the scroll and the repaint that puts it back is hidden. The thumb is
    // written only because the scroll moved it.
    let [out] = &thumb_frames(&[true])[..] else {
        unreachable!()
    };
    assert!(
        out.contains('\u{2588}'),
        "the scroll moved the thumb, so it must be painted back: {out:?}"
    );
}

#[test]
fn turning_sync_output_off_between_frames_stops_repaired_scrolls() {
    // The renderer's copy of the setting must track it rather than latch on
    // at the first frame that enabled it.
    let [synced, unsynced] = &thumb_frames(&[true, false])[..] else {
        unreachable!()
    };
    assert!(synced.contains('\u{2588}'), "{synced:?}");
    assert!(!unsynced.contains('\u{2588}'), "{unsynced:?}");
}

#[test]
fn inline_frames_scroll_by_lines_and_keep_the_rows_around() {
    // Inline, the rows above the band are the user's scrollback. Lines
    // deleted and inserted inside the band move the band's rows alone, and
    // the insert puts back what the delete moved below it; a scroll of a
    // region or the whole screen would move the rows above.
    const W: u16 = 40;
    const H: u16 = 12;
    let paint = |screen: &mut Screen<Vec<u8>>, offset: usize| {
        for y in 0..H {
            let n = y as usize + offset;
            let body: String = "abcdefghijklmnopqrstuvwxyz0123456789"
                .chars()
                .cycle()
                .skip(n * 7 % 36)
                .take(W as usize)
                .collect();
            for (i, ch) in body.chars().enumerate() {
                screen.set_cell((i as u16, y), &Cell::new(ch.to_string(), 1));
            }
        }
    };
    let opts = Optimizations::default()
        .union(Optimizations::SU_SD | Optimizations::CSR | Optimizations::IL_DL);
    let mut screen = Screen::for_test(Vec::new(), (W, H)).with_optimizations(opts);
    screen.set_alt_screen(false);
    screen.set_scroll_optimize(true);
    screen.set_synchronized_output(true);

    // Three rows of the shell above the band, and one more row below it
    // that something else writes on.
    let mut vt = vt100::Parser::new(H + 4, W, 0);
    vt.process(b"shell 1\r\nshell 2\r\nshell 3\r\n");
    paint(&mut screen, 0);
    screen.render().unwrap();
    screen.flush().unwrap();
    vt.process(screen.writer());
    vt.process(&seq![Decsc, Cup::new(15, 0), "below", Decrc]);
    screen.writer_mut().clear();

    paint(&mut screen, 3);
    screen.render().unwrap();
    screen.flush().unwrap();
    let out = s(screen.writer());
    let finals = csi_finals(&out);
    assert!(finals.contains(&'M') && finals.contains(&'L'), "{out:?}");
    assert!(
        !finals.iter().any(|f| "STr".contains(*f)) && !out.contains(&Ri.to_string()),
        "{out:?}"
    );
    vt.process(out.as_bytes());
    for (y, shell) in ["shell 1", "shell 2", "shell 3"].into_iter().enumerate() {
        assert_eq!(
            vt.screen().contents_between(y as u16, 0, y as u16, W),
            shell
        );
    }
    assert_eq!(vt.screen().contents_between(H + 3, 0, H + 3, W), "below");
    for y in 0..H {
        let want: String = (0..W)
            .map(|x| screen.cell((x, y).into()).unwrap().content().to_owned())
            .collect();
        assert_eq!(
            vt.screen().contents_between(y + 3, 0, y + 3, W),
            want,
            "row {y}: {out:?}"
        );
    }
}

/// The final bytes of the CSI sequences in `out`.
fn csi_finals(out: &str) -> Vec<char> {
    out.split("\x1b[")
        .skip(1)
        .filter_map(|seq| seq.chars().find(|c| ('@'..='~').contains(c)))
        .collect()
}

#[test]
fn scroll_optimize_off_leaves_a_fixed_column_untouched() {
    // The same frame with detection off: no scroll goes out, so the tree
    // never moves and never needs repainting. It is unchanged between the
    // two frames, so its cells must not appear in the output at all.
    let out = two_pane_second_frame(false, true);

    assert!(
        !out.contains("\x1b[3S") && !out.contains("\x1b[3M") && !out.contains("\x1b[3L"),
        "scroll detection is off, so no scroll should be emitted: {out:?}"
    );
    assert!(
        !out.contains("tree-"),
        "an untouched fixed column must not be repainted: {out:?}"
    );
}

/// An ordinary imperative move happens between frames, where the desired grid
/// is not what the terminal shows. The move planner may pay for a short
/// forward hop by re-emitting the cells it passes over, so planning it over
/// that grid paints cells the terminal does not have — and it never records
/// them in the tracked buffer, so the next diff sees no work and the
/// divergence is permanent.
///
/// Three ways the desired grid diverges, each reached by a forward hop short
/// enough for the overwrite candidate to beat CUF.
#[test]
fn move_cursor_to_never_draws_staged_cells() {
    // (name, how the grid is made to diverge, where to move)
    #[allow(clippy::type_complexity)]
    let cases: [(&str, fn(&mut Screen<Vec<u8>>), (u16, u16)); 3] = [
        // An edit staged since the last render is not on the terminal yet.
        (
            "edit staged but not rendered",
            |s| {
                s.set_str((0, 0), "XY", crate::style::Style::default());
            },
            (3, 0),
        ),
        // A column at or past the width wraps into a later row, so the row
        // the planner lands on is not the one the caller named. A per-row
        // guard in front of the planner would not see this one.
        (
            "column past the width wraps into a dirty row",
            |s| {
                s.set_str((0, 1), "XY", crate::style::Style::default());
            },
            (22, 0),
        ),
        // Entering the alternate screen blanks the terminal while the desired
        // grid still holds the inline frame. The mode is emitted by Program,
        // so the renderer never sees the terminal change.
        (
            "fullscreen switch pending",
            |s| s.set_fullscreen(true),
            (3, 0),
        ),
    ];

    for (name, diverge, to) in cases {
        let mut screen = Screen::for_test(Vec::new(), (20, 5));
        screen.set_str((0, 0), "ab", crate::style::Style::default());
        screen.set_str((0, 1), "cd", crate::style::Style::default());
        screen.render().unwrap();
        screen.move_cursor_to((1, 0)).unwrap();
        let mut vt = vt100::Parser::new(5, 20, 0);
        vt.process(screen.writer());
        let before = vt.screen().contents();

        diverge(&mut screen);
        let n = screen.writer().len();
        screen.move_cursor_to(to).unwrap();
        vt.process(&screen.writer()[n..]);
        // A move may retrace what the terminal shows, never what is staged.
        let trimmed = |text: String| {
            text.lines()
                .map(str::trim_end)
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(trimmed(vt.screen().contents()), trimmed(before), "{name}");
        // The band starts on the terminal's first row.
        let (x, y) = (to.0 % 20, to.1 + to.0 / 20);
        assert_eq!(
            vt.screen().cursor_position(),
            (y, x),
            "{name}: {:?}",
            String::from_utf8_lossy(&screen.writer()[n..])
        );
    }
}

/// Everything a byte run would put on screen, with escape sequences and the
/// cursor-moving control characters removed. A cursor move is allowed to emit
/// those; anything left over is cell content it had no business writing.
///
/// Checking for the content bytes directly does not work: `A`, `B`, `C` and
/// `D` are CUU/CUD/CUF/CUB final bytes, and `b` and `d` are REP and VPA.
fn printable_payload(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            0x1b => {
                i += 1;
                if i < bytes.len() && bytes[i] == b'[' {
                    i += 1;
                    // Parameter and intermediate bytes, then one final byte.
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                }
                i += 1;
            }
            b'\r' | b'\n' | 0x08 | b'\t' => i += 1,
            b => {
                out.push(b as char);
                i += 1;
            }
        }
    }
    out
}

/// Painting the rightmost column parks the terminal cursor there with its
/// wrap pending, which the renderer tracks as the column one past the last. A
/// move to that column is a request to wrap, so it has to reach the planner:
/// the planner is what resyncs the pending wrap and normalizes the target
/// back inside the surface. Answering it from the tracked position instead
/// leaves the wrap pending and reports a column that does not exist.
#[test]
fn move_cursor_to_resyncs_a_pending_wrap() {
    const W: u16 = 10;
    const H: u16 = 5;
    let mut screen = Screen::for_test(Vec::new(), (W, H));
    screen.render().unwrap();
    screen.set_str((0, H - 1), "0123456789", crate::style::Style::default());
    screen.render().unwrap();

    let pending = screen.tracked_cursor();
    assert_eq!(
        pending,
        Some(Position { x: W, y: H - 1 }),
        "expected the pending wrap one past the last column"
    );

    let n = screen.writer().len();
    screen.move_cursor_to(pending.unwrap()).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&screen.writer()[n..]),
        "\r",
        "a move to the pending wrap must resync it"
    );
    assert_eq!(screen.tracked_cursor(), Some(Position { x: 0, y: H - 1 }));
}

/// A resize is not on the terminal until the next frame, so the renderer's
/// own size is still the one it last rendered. An imperative move has to be
/// measured against the caller's size instead: measuring against the stale
/// one wraps a column that now fits and clamps to a row that no longer
/// exists, landing somewhere the caller never named. Nothing repairs that —
/// the move is immediate, so whatever the application writes next lands at
/// the wrong physical position.
#[test]
fn move_cursor_to_measures_against_the_current_size() {
    // (new size, target, where the cursor must end up)
    for (size, to, want) in [
        // A grown surface reaches the new corner instead of wrapping the
        // column against the old, narrower width.
        ((100u16, 30u16), (90u16, 29u16), (90u16, 29u16)),
        // Shrinking still clamps, just to the size the caller now has.
        ((40, 10), (20, 40), (20, 9)),
    ] {
        let mut screen = Screen::for_test(Vec::new(), (80, 24));
        screen.set_str((0, 0), "hi", crate::style::Style::default());
        screen.render().unwrap();
        screen.move_cursor_to((0, 0)).unwrap();
        screen.resize(size);
        screen.move_cursor_to(to).unwrap();
        assert_eq!(
            screen.tracked_cursor(),
            Some(Position {
                x: want.0,
                y: want.1
            }),
            "resized to {size:?}, moved to {to:?}"
        );
    }
}

/// The end-of-frame cursor move is the one move that may still plan over the
/// front buffer, because it runs after the cell diff has reconciled the
/// terminal to it. That is a precondition, not a guarantee: if a frame ever
/// stopped leaving the tracked contents equal to the front buffer, the move
/// would start re-emitting cells the terminal does not show, exactly as an
/// imperative move between frames would.
#[test]
fn a_rendered_frame_leaves_the_front_buffer_matching_the_terminal() {
    use crate::style::Style;
    let st = Style::default();

    // Fullscreen with every row full to the right margin, which reaches the
    // bottom-right cell the renderer protects from scrolling.
    let mut screen = Screen::for_test(Vec::new(), (10, 3));
    screen.set_fullscreen(true);
    for y in 0..3 {
        screen.set_str((0, y), "0123456789", st);
    }
    screen.set_cursor_position((0, 0));
    screen.render().unwrap();
    assert_eq!(
        screen.diverge(),
        None,
        "fullscreen, rows full to the margin"
    );

    // Wide cells, whose continuation columns the diff has to keep in step.
    let mut screen = Screen::for_test(Vec::new(), (12, 2));
    screen.set_str((0, 0), "漢字テスト", st);
    screen.set_cursor_position((2, 0));
    screen.render().unwrap();
    assert_eq!(screen.diverge(), None, "wide cells");

    // The scroll-optimize path, which rewrites tracked rows in place rather
    // than emitting them cell by cell.
    let mut screen = Screen::for_test(Vec::new(), (12, 6)).with_optimizations(
        Optimizations::default()
            .union(Optimizations::SU_SD | Optimizations::CSR | Optimizations::IL_DL),
    );
    screen.set_fullscreen(true);
    screen.set_synchronized_output(true);
    for y in 0..6 {
        screen.set_str((0, y), &format!("line{y}"), st);
    }
    screen.render().unwrap();
    screen.writer_mut().clear();
    for y in 0..6 {
        screen.set_str((0, y), &format!("line{}", y + 2), st);
    }
    screen.set_cursor_position((3, 3));
    screen.render().unwrap();
    assert!(scrolled(&s(screen.writer())), "the frame must scroll");
    assert_eq!(screen.diverge(), None, "after a scroll");

    // A resize, whose repaint rebuilds both buffers.
    screen.resize((15, 4));
    screen.set_str((0, 3), "grown", st);
    screen.render().unwrap();
    assert_eq!(screen.diverge(), None, "after a resize");
}

#[test]
fn wc_mode_gives_a_flag_the_four_columns_wcwidth_counts() {
    // wcwidth gives each regional indicator two columns, so the pair owns
    // four cells and the text after it starts past all of them.
    let mut screen = Screen::for_test(Vec::new(), (20, 1));
    screen.set_str(
        (0, 0),
        "\u{1f1fa}\u{1f1f8}X",
        crate::style::Style::default(),
    );
    let cell = |x| screen.cell(crate::layout::Position::new(x, 0)).unwrap();
    assert_eq!(cell(0).width(), 4);
    assert!(
        (1..4).all(|x| cell(x).is_continuation()),
        "flag must claim continuation cells"
    );
    assert_eq!(cell(4).content(), "X");
}

#[test]
fn wc_mode_gives_a_joined_emoji_every_column_the_terminal_advances() {
    // A terminal without grapheme segmentation draws each emoji in a ZWJ
    // sequence separately, advancing two columns per emoji and none for the
    // joiners. The grid has to credit the cluster with all eight columns or
    // everything after it sits in the wrong place.
    let mut screen = Screen::for_test(Vec::new(), (20, 1));
    let fam = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}";
    let text = format!("{fam}X");
    screen.set_str((0, 0), &text, crate::style::Style::default());
    let cell = |x| screen.cell(crate::layout::Position::new(x, 0)).unwrap();
    assert_eq!(cell(0).width(), 8);
    assert_eq!(cell(0).content(), fam);
    for x in 1..8 {
        assert!(
            cell(x).is_continuation(),
            "column {x} must be a continuation"
        );
    }
    assert_eq!(cell(8).content(), "X");
}

#[test]
fn wc_mode_renders_a_joined_emoji_and_addresses_the_column_after_it() {
    // The grid credits the cluster with eight columns. The renderer has to
    // agree, so it draws the cluster once and puts the cell that follows at
    // the ninth column, which it can only do if it tracks the same eight
    // columns the grid handed it.
    let mut screen = Screen::for_test(Vec::new(), (20, 1));
    let fam = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}";
    screen.set_str((0, 0), &format!("{fam}X"), crate::style::Style::default());
    screen.render().unwrap();
    let first = String::from_utf8_lossy(screen.writer()).into_owned();
    assert_eq!(
        first.matches(fam).count(),
        1,
        "the cluster must be drawn exactly once: {first:?}"
    );
    assert!(
        first.contains('X'),
        "the cell after it must be drawn: {first:?}"
    );

    screen.writer_mut().clear();
    screen.set_str((8, 0), "Y", crate::style::Style::default());
    screen.render().unwrap();
    let second = String::from_utf8_lossy(screen.writer()).into_owned();
    assert!(
        second.contains('Y'),
        "the changed cell must be redrawn: {second:?}"
    );
    // The change sits past a cluster the terminal may ligate, so the column
    // the diff names for it is not one the terminal agrees on. The row is
    // laid out again from the cluster, the last column where the two still
    // meet.
    assert!(
        second.contains(fam),
        "the row must be repainted from the cluster: {second:?}"
    );
}

#[test]
fn a_cluster_wider_than_the_row_is_not_written() {
    // Eight columns do not fit in five. Writing part of the cluster would
    // leave the row claiming columns the terminal never advanced past.
    let mut screen = Screen::for_test(Vec::new(), (5, 1));
    let fam = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}";
    screen.set_str((0, 0), fam, crate::style::Style::default());
    for x in 0..5u16 {
        let c = screen.cell(crate::layout::Position::new(x, 0)).unwrap();
        assert!(
            c.is_blank(),
            "column {x} should stay blank, got {:?}",
            c.content()
        );
    }
}

/// A cell claiming no column contributes nothing on either path out of the
/// grid.
///
/// Encoding a surface and rendering one are two ways of turning the same
/// grid into bytes, and they have to make the same thing of every cell. A
/// cell holding content at width zero used to split them: the encoder wrote
/// its bytes, the renderer passed the zero width to `put_glyph_bytes` and
/// emitted nothing at all.
#[test]
fn a_cell_claiming_no_column_renders_the_same_as_it_encodes() {
    use crate::buffer::{Buffer, SurfaceMut};
    use crate::text::Encode;

    // A mark that is zero-width in its own right, and a letter that is not.
    // The second is the sharper case: its content would draw a column if
    // anything read the content to decide, so the two paths can only agree
    // by reading the width.
    for content in ["\u{301}", "a"] {
        let mut buf = Buffer::new(3, 1);
        buf.set_cell((0, 0).into(), &Cell::new("A", 1));
        buf.set_cell((1, 0).into(), &Cell::new(content, 0));
        buf.set_cell((2, 0).into(), &Cell::new("B", 1));

        let mut screen = Screen::for_test(Vec::new(), (3, 1));
        screen.set_cell((0, 0), &Cell::new("A", 1));
        screen.set_cell((1, 0), &Cell::new(content, 0));
        screen.set_cell((2, 0), &Cell::new("B", 1));
        screen.render().unwrap();

        let encoded = buf.display().to_string();
        let rendered = s(screen.writer());
        assert_eq!(encoded, "A B", "content {content:?}");
        assert!(
            rendered.contains(&encoded),
            "the rendered row must carry what the encoder wrote: {rendered:?}"
        );
        assert!(
            !rendered.contains(content),
            "neither path draws a cell that claims no column: {rendered:?}"
        );
    }
}

/// A run of identical primaries draws each one across all the columns it
/// claims, the same as a lone primary does.
///
/// The run path re-emits one cell's bytes `count` times. It used to build
/// those bytes itself, standing in a single space at width one for any
/// cell holding no content, which is only right when the cell claims one
/// column. Two cells claiming three each then painted two columns instead
/// of six, and everything after them moved four columns left.
#[test]
fn a_run_of_empty_primaries_draws_every_column_each_one_claims() {
    fn render(cells: &[(u16, Cell)]) -> String {
        let mut screen = Screen::for_test(Vec::new(), (12, 1));
        screen.set_optimizations(Optimizations::all());
        for (x, cell) in cells {
            screen.set_cell((*x, 0), cell);
        }
        screen.render().unwrap();
        s(screen.writer())
    }

    let lone = render(&[
        (0, Cell::new("", 3)),
        (1, Cell::CONTINUATION),
        (2, Cell::CONTINUATION),
        (3, Cell::new("X", 1)),
    ]);
    assert!(
        lone.contains("   X"),
        "one cell claiming three columns draws three blanks: {lone:?}"
    );

    let run = render(&[
        (0, Cell::new("", 3)),
        (1, Cell::CONTINUATION),
        (2, Cell::CONTINUATION),
        (3, Cell::new("", 3)),
        (4, Cell::CONTINUATION),
        (5, Cell::CONTINUATION),
        (6, Cell::new("X", 1)),
    ]);
    assert!(
        run.contains("      X"),
        "two of them draw six, so X keeps its column: {run:?}"
    );
}

const FAMILY: &str = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";

fn rendered_family_rows(fullscreen: bool) -> Screen<Vec<u8>> {
    let mut screen = Screen::for_test(Vec::new(), (40, 2));
    screen.set_fullscreen(fullscreen);
    screen.set_optimizations(Optimizations::all());
    screen.set_grapheme_clusters(false);
    for (y, text) in [(0, "ABCDEFGHIJ"), (1, "abcdefghij")] {
        screen.set_str((0, y), FAMILY, Style::EMPTY);
        screen.set_str((8, y), text, Style::EMPTY);
    }
    screen.render().unwrap();
    screen.writer_mut().clear();
    screen
}

/// A move past a cluster the terminal may draw at another width walks: it
/// writes the cluster again with autowrap off and crosses every other cell
/// with a move, so the cursor lands where the terminal's own layout puts
/// that column, which only the terminal can then name. Staged edits and the
/// styles of crossed cells never reach the terminal, and a target inside
/// the cluster stops on it.
#[test]
fn walking_past_an_uncertain_cluster_writes_only_the_cluster() {
    for fullscreen in [false, true] {
        for (target, at) in [
            ((9, 0), (0, 9)),
            ((30, 0), (0, 30)),
            ((49, 0), (1, 9)),
            ((9, 99), (1, 9)),
            ((3, 0), (0, 0)),
        ] {
            let mut screen = Screen::for_test(Vec::new(), (40, 2));
            screen.set_fullscreen(fullscreen);
            screen.set_optimizations(Optimizations::all());
            screen.set_grapheme_clusters(false);
            for (y, text) in [(0, "ABCDEFGHIJ"), (1, "abcdefghij")] {
                screen.set_str((0, y), FAMILY, Style::EMPTY);
                screen.set_str((8, y), text, Style::EMPTY);
            }
            screen.render().unwrap();
            let mut vt = vt100::Parser::new(2, 40, 0);
            vt.process(screen.writer());
            screen.writer_mut().clear();
            screen.set_str((10, 0), "RED", Style::EMPTY.fg(Color::Red));
            screen.set_str((0, 1), "NEW", Style::EMPTY);
            screen.move_cursor_to(target).unwrap();
            let out = s(screen.writer());
            vt.process(screen.writer());
            let case = format!("fullscreen={fullscreen}, target={target:?}: {out:?}");
            let (row, col) = at;
            let cluster = if col > 0 { FAMILY } else { "" };
            assert_eq!(
                printable_payload(screen.writer()),
                printable_payload(cluster.as_bytes()),
                "{case}"
            );
            assert_eq!(vt.screen().cursor_position(), (row, col), "{case}");
            assert_eq!(screen.tracked_cursor(), None, "{case}");
            assert!(
                !out.contains('\t') && !out.contains(&Style::new().fg(Color::Red).to_string()),
                "{case}"
            );
        }
    }
}

/// The resting cursor walks the same way at the end of a frame, whatever an
/// imperative move did in between, and a frame with nothing to change after
/// it writes nothing.
#[test]
fn the_resting_cursor_walks_past_an_uncertain_cluster() {
    for start in [0, 3] {
        let mut screen = Screen::for_test(Vec::new(), (40, 2));
        screen.set_optimizations(Optimizations::all());
        screen.set_grapheme_clusters(false);
        screen.set_str((start, 0), FAMILY, Style::default());
        screen.set_str((start + 8, 0), "AB", Style::default());
        screen.set_cursor_position(Position::new(30, 0));
        screen.render().unwrap();
        let mut vt = vt100::Parser::new(2, 40, 0);
        vt.process(screen.writer());
        assert_eq!(vt.screen().cursor_position(), (0, 30));
        assert_eq!(screen.tracked_cursor(), None);

        screen.writer_mut().clear();
        screen.render().unwrap();
        assert!(screen.writer().is_empty(), "the resting target was reached");

        screen.move_cursor_to((1, 1)).unwrap();
        screen.render().unwrap();
        vt.process(screen.writer());
        assert_eq!(
            vt.screen().cursor_position(),
            (0, 30),
            "{:?}",
            s(screen.writer())
        );
    }
}

#[test]
fn imperative_cursor_does_not_walk_a_staged_or_invalidated_row() {
    let mut screen = Screen::for_test(Vec::new(), (40, 2));
    screen.set_str((0, 0), "old", Style::EMPTY);
    screen.render().unwrap();
    screen.set_str((0, 0), FAMILY, Style::EMPTY);
    screen.writer_mut().clear();
    screen.move_cursor_to((9, 0)).unwrap();
    assert!(printable_payload(screen.writer()).is_empty());
    assert_eq!(screen.tracked_cursor(), Some(Position::new(9, 0)));

    for invalidate in [
        |s: &mut Screen<Vec<u8>>| s.resize((20, 1)),
        |s: &mut Screen<Vec<u8>>| s.resize((40, 2)),
        |s: &mut Screen<Vec<u8>>| s.set_fullscreen(true),
        |s: &mut Screen<Vec<u8>>| s.set_grapheme_clusters(true),
    ] {
        let mut screen = rendered_family_rows(false);
        invalidate(&mut screen);
        screen.move_cursor_to((9, 0)).unwrap();
        assert!(
            printable_payload(screen.writer()).is_empty(),
            "the move re-emitted invalidated contents: {:?}",
            s(screen.writer())
        );
        assert_eq!(screen.tracked_cursor(), Some(Position::new(9, 0)));
    }
}

/// A resting position left of the cluster is reached the ordinary way.
/// Those columns are measured the way the terminal draws them, so there
/// is nothing to walk around.
#[test]
fn resting_cursor_left_of_a_ligatable_cluster_keeps_the_ordinary_move() {
    let mut screen = Screen::for_test(Vec::new(), (40, 3));
    screen.set_optimizations(Optimizations::all());
    screen.set_grapheme_clusters(false);
    screen.set_str((0, 0), "ab", Style::default());
    screen.set_str((2, 0), FAMILY, Style::default());
    screen.set_cursor_position(Position::new(1, 0));
    screen.render().unwrap();

    assert_eq!(screen.tracked_cursor(), Some(Position::new(1, 0)));
}

/// The walk past a ligatable cluster leaves the column unknown and the row
/// known. The frame after it has to earn the column back before it moves
/// relative to it.
///
/// Dropping only the column is what the walk can honestly say: the
/// terminal placed the cursor on a row the renderer chose. But a relative
/// plan reads the unknown column as zero, and a bare `\n` keeps whatever
/// column the cursor is really on, so the next row's first cell would land
/// wherever the cluster pushed it.
#[test]
fn a_frame_after_the_walk_earns_the_column_back_before_moving() {
    let mut screen = Screen::for_test(Vec::new(), (40, 3));
    screen.set_optimizations(Optimizations::all());
    screen.set_grapheme_clusters(false);
    screen.set_str((0, 0), FAMILY, Style::default());
    screen.set_str((8, 0), "ABCDEFGHIJ", Style::default());
    screen.set_cursor_position(Position::new(17, 0));
    screen.render().unwrap();
    assert_eq!(
        screen.tracked_cursor(),
        None,
        "the walk left the column open"
    );
    screen.writer_mut().clear();

    // A cell on the row below. Reaching it steps down one row, and the
    // step has to start from a column this can name.
    screen.clear_cursor_position();
    screen.set_str((0, 1), "Z", Style::default());
    screen.render().unwrap();

    let out = s(screen.writer());
    assert!(
        out.contains("\r\nZ"),
        "the step down must re-anchor the column first: {out:?}"
    );
}

/// The walk past a ligatable cluster writes cells, and a cell carries
/// style and links of its own. The frame epilogue has already returned
/// the pen to default by then, so whatever the walk ends on would ride
/// out with the frame and paint everything written after it.
#[test]
fn the_walk_to_the_resting_cursor_closes_the_style_it_opened() {
    let mut screen = Screen::for_test(Vec::new(), (40, 2)).with_color_profile(Profile::Ansi);
    screen.set_optimizations(Optimizations::all());
    screen.set_grapheme_clusters(false);
    screen.set_str((0, 0), FAMILY, Style::default());
    screen.set_str((8, 0), "RED", Style::default().fg(Color::Red));
    // Past the red run, so reaching it walks across the whole of it.
    screen.set_cursor_position(Position::new(11, 0));
    screen.render().unwrap();

    let out = s(screen.writer());
    let opened = out
        .rfind("\u{1b}[31m")
        .expect("the walk painted the red run");
    assert!(
        out[opened..].contains("\u{1b}[m"),
        "the frame must close the red it opened: {out:?}"
    );
}

/// A frame that walks the cursor past an uncertain cluster leaves the column
/// for the terminal to name. A later render with nothing to change must still
/// recognize the cursor as resting and write nothing at all.
#[test]
fn a_render_after_the_walk_with_nothing_to_change_writes_nothing() {
    let mut screen = Screen::for_test(Vec::new(), (40, 2));
    screen.set_optimizations(Optimizations::all());
    screen.set_grapheme_clusters(false);
    screen.set_str((0, 0), FAMILY, Style::default());
    screen.set_str((8, 0), "AB", Style::default());
    screen.set_cursor_position(Position::new(10, 0));
    screen.render().unwrap();
    assert!(
        s(screen.writer()).contains(FAMILY),
        "the first frame should walk past the cluster"
    );

    screen.writer_mut().clear();
    screen.render().unwrap();
    assert_eq!(
        s(screen.writer()),
        "",
        "an idle render should write nothing"
    );

    // The rest is only good for the position that was asked for: moving the
    // target still has to emit.
    screen.set_cursor_position(Position::new(12, 0));
    screen.render().unwrap();
    assert!(
        !s(screen.writer()).is_empty(),
        "a new resting target should still emit a move"
    );
}

#[test]
fn released_rows_leave_the_rest_editable_and_the_cursor_known() {
    let mut screen = Screen::new(Vec::new(), (12, 2));
    screen.set_str((0, 0), "first", Style::default());
    screen.set_str((0, 1), "second", Style::default());
    screen.commit_rows(1).unwrap();
    assert_eq!(screen.size(), Size::new(12, 1));
    assert_eq!(screen.cell(Position::ORIGIN).unwrap().content(), "s");
    screen.move_cursor_to((0, 0)).unwrap();
    screen.insert_above("above").unwrap();
    assert_eq!(screen.tracked_cursor(), Some(Position::ORIGIN));
}
#[test]
fn low_memory_inline_output_keeps_scrollback_and_clears_stale_tails() {
    let mut s = Screen::new(Vec::new(), (14, 3));
    s.set_history(History::Damage);
    let mut vt = vt100::Parser::new(8, 14, 0);
    vt.process(b"history\r\n");
    s.put_str(0, 0, "abcde", Pen::DEFAULT);
    s.put_str(0, 1, "middle", Pen::DEFAULT);
    s.put_str(0, 2, "bottom", Pen::DEFAULT);
    s.render().unwrap();
    vt.process(s.writer());
    assert!(!holds(s.writer(), &seq![Cup::new(0, 0), Ed::Below]));
    s.writer_mut().clear();
    s.put_str(0, 0, "x    ", Pen::DEFAULT);
    s.set_cursor_position((2, 1));
    s.render().unwrap();
    vt.process(s.writer());
    let trimmed = |vt: &vt100::Parser| {
        vt.screen()
            .contents()
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(trimmed(&vt), "history\nx\nmiddle\nbottom");
    assert_eq!(vt.screen().cursor_position(), (2, 2));
    s.writer_mut().clear();
    s.render().unwrap();
    assert!(s.writer().is_empty());
    s.commit_rows(1).unwrap();
    assert_eq!(s.size(), Size::new(14, 2));
    s.put_str(0, 1, "BOTTOM", Pen::DEFAULT);
    s.render().unwrap();
    vt.process(s.writer());
    assert_eq!(trimmed(&vt), "history\nx\nmiddle\nBOTTOM");
}

#[test]
fn borrowed_planes_support_edit_guards_and_immediate_moves() {
    let mut g = [Glyph::SPACE; 12];
    let mut p = [Pen::DEFAULT; 12];
    let mut d = [RowDamage::CLEAN; 1];
    let canvas = Canvas::try_from_storage(12, 1, &mut g[..], &mut p[..], &mut d[..]).unwrap();
    let mut renderer = Renderer::new();
    renderer.set_history(History::Damage);
    let mut s = Screen::from_parts(Vec::new(), canvas, renderer, Vec::new());
    s.set_str((0, 0), "hello", Style::new());
    s.cell_mut((0, 0))
        .unwrap()
        .set_style(Style::new().fg(Color::Red));
    s.render().unwrap();
    s.move_cursor_to((3, 0)).unwrap();
    s.move_cursor_by(-2, 0).unwrap();
    assert_eq!(s.tracked_cursor(), Some(Position::new(1, 0)));
    let mut vt = vt100::Parser::new(1, 12, 0);
    vt.process(s.writer());
    assert_eq!(vt.screen().contents(), "hello");
    assert_eq!(vt.screen().cursor_position(), (0, 1));
    assert_eq!(
        vt.screen().cell(0, 0).unwrap().fgcolor(),
        vt100::Color::Idx(1)
    );
}
