//! Changing looks in place: a selection, a dimmed screen and a new
//! background go out as `DECCARA`, the text stays unwritten, a border's side
//! or a dialog's ground is filled with one `DECFRA`, and the terminal shows
//! every cell as a fresh drawing of the frame would.

#[path = "support/emu.rs"]
mod emu;

use std::fmt::Display;

use emu::{Attrs, Cell, Emu};
use uncurses::color::{Color, Profile};
use uncurses::renderer::{Canvas, Glyph, Optimizations, Pen, Placement, Renderer};
use uncurses::style::{Link, Style, StyleDiff};

const W: u16 = 40;
const H: u16 = 12;

/// A renderer beside the terminal it writes to.
struct Shown {
    renderer: Renderer,
    term: Emu,
    out: Vec<u8>,
}

impl Shown {
    fn new(optimizations: Optimizations, profile: Profile) -> Self {
        let mut renderer = Renderer::new();
        renderer.set_placement(Placement::Fullscreen);
        renderer.set_optimizations(optimizations);
        renderer.set_color_profile(profile);
        let mut term = Emu::new(usize::from(W), usize::from(H), false);
        term.vt420 = !optimizations.contains(Optimizations::RESTYLE);
        Self {
            renderer,
            term,
            out: Vec::new(),
        }
    }

    /// Render `canvas`, check the terminal against a drawing of it from
    /// scratch that changes no look in place, and return the bytes.
    fn render(&mut self, canvas: &mut Canvas) -> String {
        let mut fresh = Self::new(Optimizations::modern(), self.renderer.color_profile());
        fresh.draw(canvas);
        // The fresh drawing settled what was painted.
        canvas.damage_all();
        self.draw(canvas);
        let out = self.out.escape_ascii().to_string();
        for (i, (cell, want)) in self.term.cells.iter().zip(&fresh.term.cells).enumerate() {
            let (x, y) = (i % usize::from(W), i / usize::from(W));
            assert_eq!(visible(cell), visible(want), "cell {x},{y}: {out}");
        }
        out
    }

    fn draw(&mut self, canvas: &mut Canvas) {
        self.out.clear();
        self.renderer.render(canvas, &mut self.out);
        self.term.feed(&self.out);
        assert!(self.term.unknown.is_empty(), "{:?}", self.term.unknown);
    }
}

/// What a cell looks like: a blank shows its background and the marks over
/// it, and its other colors only in reverse video.
fn visible(cell: &Cell) -> (&str, u8, Attrs) {
    let mut attrs = cell.attrs;
    if cell.text == " " {
        attrs.italic = false;
        if !attrs.reverse {
            attrs = Attrs {
                bg: attrs.bg,
                underline: attrs.underline,
                strike: attrs.strike,
                ..Attrs::default()
            };
        }
    }
    (&cell.text, cell.width, attrs)
}

fn restyling() -> Optimizations {
    Optimizations::modern() | Optimizations::RESTYLE
}

/// A terminal that edits rectangles and restyles them as a VT420 does.
fn vt420() -> Optimizations {
    Optimizations::modern() | Optimizations::RECT
}

/// Paint words in a few colors, each cell's style as `look` gives it.
fn paint(canvas: &mut Canvas, look: impl Fn(u16, u16, Style) -> Style) {
    let words = [
        ("fn ", Style::new().fg(Color::Rgb(198, 120, 221))),
        ("render ", Style::new().fg(Color::Rgb(97, 175, 239))),
        ("漢字 ", Style::new()),
        ("= ", Style::new().fg(Color::Indexed(8))),
        ("widths ", Style::new().italic()),
    ];
    for y in 0..H {
        let mut x = 0;
        for (word, style) in words.iter().cycle().skip(usize::from(y)) {
            if x + word.len() as u16 > W {
                break;
            }
            for ch in word.chars() {
                let pen = canvas.pen(&look(x, y, *style));
                x = canvas.put_str(x, y, ch.encode_utf8(&mut [0; 4]), pen);
            }
        }
        for x in x..W {
            let pen = canvas.pen(&look(x, y, Style::new()));
            canvas.put_str(x, y, " ", pen);
        }
    }
}

/// The background of a selected row.
const SELECTED: Color = Color::Rgb(62, 68, 81);

/// The way back from `style`, which names what it takes away: the bold that
/// both sides have is what keeps it from being a reset.
fn off(style: Style) -> StyleDiff {
    StyleDiff {
        from: style.bold(),
        to: Style::new().bold(),
    }
}

/// DECCARA with the cells of `area`, given as the terminal numbers them, in
/// `style`: a style alone, or one on its way from another.
fn deccara(area: &str, style: impl Display) -> String {
    let sgr = style.to_string();
    let parameters = sgr.trim_start_matches("\x1b[").trim_end_matches('m');
    format!(r"\x1b[{area};{parameters}$r")
}

/// [`deccara`] taken as a rectangle, and the stream after it.
fn deccara_box(area: &str, style: impl Display) -> String {
    format!(r"\x1b[2*x{}\x1b[*x", deccara(area, style))
}

/// The bytes that take the words from one look to another and back.
fn change(
    optimizations: Optimizations,
    profile: Profile,
    look: impl Fn(u16, u16, Style) -> Style,
) -> [String; 2] {
    let mut canvas = Canvas::new(W, H);
    let mut shown = Shown::new(optimizations, profile);
    paint(&mut canvas, |_, _, style| style);
    shown.render(&mut canvas);
    paint(&mut canvas, look);
    let there = shown.render(&mut canvas);
    paint(&mut canvas, |_, _, style| style);
    [there, shown.render(&mut canvas)]
}

#[test]
fn a_screen_dims_in_one_sequence() {
    let [dim, _] = change(restyling(), Profile::TrueColor, |_, _, style| style.faint());
    assert_eq!(dim, deccara(";;;", Style::new().faint()));
}

#[test]
fn a_selection_changes_in_place() {
    // From the middle of one row to the middle of another, as text goes.
    let within = |x: u16, y: u16| (3, 9) <= (y, x) && (y, x) < (8, 21);
    let on = |x, y, style: Style| {
        if within(x, y) {
            style.bg(SELECTED)
        } else {
            style
        }
    };
    let [there, back] = change(restyling(), Profile::TrueColor, on);
    assert_eq!(there, deccara("4;10;9;21", Style::new().bg(SELECTED)));
    // The rest of those rows has no background to lose.
    assert_eq!(back, deccara("4;;9;", off(Style::new().bg(SELECTED))));
}

#[test]
fn a_box_changes_as_a_rectangle() {
    let on = |x: u16, y: u16, style: Style| {
        if (4..30).contains(&x) && (2..9).contains(&y) {
            style.underline()
        } else {
            style
        }
    };
    let [there, _] = change(restyling(), Profile::TrueColor, on);
    // The text takes its line in place; a blank whose foreground the
    // terminal may hold otherwise, which its line would show, is drawn.
    assert!(
        there.starts_with(&deccara_box("3;5;9;30", Style::new().underline())),
        "{there}"
    );
}

#[test]
fn a_vt420_changes_attributes_in_place() {
    let on = |x: u16, y: u16, style: Style| {
        if (4..30).contains(&x) && (2..9).contains(&y) {
            style.underline()
        } else {
            style
        }
    };
    let [there, back] = change(vt420(), Profile::TrueColor, on);
    // Blanks whose foreground the terminal may hold otherwise are drawn
    // with their line; taking it away again shows nothing.
    assert!(
        there.starts_with(&deccara_box("3;5;9;30", Style::new().underline())),
        "{there}"
    );
    assert_eq!(back, deccara_box("3;;9;", off(Style::new().underline())));
    // It takes no color, and terminals differ on what clears faint.
    for look in [
        |_, _, style: Style| style.bg(Color::Indexed(4)),
        |_, _, style: Style| style.faint(),
    ] {
        let [there, back] = change(vt420(), Profile::TrueColor, look);
        assert!(!there.contains("$r") && !back.contains("$r"));
    }
}

#[test]
fn a_blank_that_hides_a_color_is_drawn_into_reverse_video() {
    // Words go into reverse video, and their spaces without their color.
    let reversed = |first: Style, second: Style| {
        let mut canvas = Canvas::new(W, H);
        let mut shown = Shown::new(vt420(), Profile::TrueColor);
        shown.render(&mut canvas);
        for reverse in [false, true] {
            for (x, ch) in (0..).zip("one two three four five six seven".chars()) {
                let mut style = if x < 1 { first } else { second };
                if reverse && ch == ' ' {
                    style = Style::new();
                }
                let pen = canvas.pen(&if reverse { style.reverse() } else { style });
                canvas.put_str(x, 0, ch.encode_utf8(&mut [0; 4]), pen);
            }
            shown.render(&mut canvas);
        }
        shown.out.escape_ascii().to_string()
    };
    let (plain, red) = (Style::new(), Style::new().fg(Color::Indexed(1)));
    let out = reversed(plain, plain);
    assert!(out.contains(";7$r"), "{out}");
    // Where the spaces are not drawn, they would come out red.
    for (first, second) in [(red, red), (plain, red)] {
        assert_ne!(reversed(first, second), out);
    }
}

#[test]
fn only_a_terminal_that_restyles_is_sent_the_sequence() {
    let faint = |_, _, style: Style| style.faint();
    let [redrawn, _] = change(Optimizations::modern(), Profile::TrueColor, faint);
    assert!(!redrawn.contains("$r"), "{redrawn}");
    let [plain, _] = change(restyling(), Profile::Disabled, faint);
    assert_eq!(plain, "");
}

#[test]
fn a_band_below_other_output_is_drawn() {
    let mut canvas = Canvas::new(W, 4);
    let mut renderer = Renderer::new();
    renderer.set_placement(Placement::Inline);
    renderer.set_optimizations(restyling());
    let mut term = Emu::new(usize::from(W), usize::from(H), false);
    term.feed(b"prompt\r\n");
    let mut out = Vec::new();
    for style in [Style::new(), Style::new().reverse()] {
        let pen = canvas.pen(&style);
        for y in 0..4 {
            canvas.put_str(0, y, "a line of text", pen);
        }
        out.clear();
        renderer.render(&mut canvas, &mut out);
        term.feed(&out);
    }
    assert!(!out.windows(2).any(|w| w == b"$r"));
    assert!(!term.cell(0, 0).attrs.reverse);
    assert!((1..5).all(|y| term.cell(0, y).attrs.reverse));
}

#[test]
fn frames_that_change_at_random_show_as_painted() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut below = move |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    let (mut sequences, mut slides) = (0, 0);
    for round in 0..120 {
        let profile = [Profile::TrueColor, Profile::Ansi256, Profile::Ansi][round % 3];
        let editing = Optimizations::RECT | Optimizations::SLRM | Optimizations::HSCROLL;
        // Named terminals' shorter ways, and the host's tab stops.
        let named = Optimizations::FILL
            | Optimizations::GRAPHICS
            | Optimizations::TABS
            | Optimizations::TAB_STOPS;
        let optimizations = match round % 4 {
            0 => restyling(),
            1 => restyling() | editing,
            2 => vt420(),
            _ => vt420() | editing,
        } | if round % 3 == 1 {
            named
        } else {
            Optimizations::empty()
        };
        let plain = round % 4 > 1 && round % 8 > 3;
        let mut shown = Shown::new(optimizations, profile);
        shown.renderer.set_external_sync(round % 16 < 8);
        let mut canvas = Canvas::new(W, H);
        let mut pens: Vec<Pen> = (0..12)
            .map(|_| {
                let color = |n| match n {
                    0 => Some(Color::Rgb(200, 30, 90)),
                    1 => Some(Color::Indexed(4)),
                    _ => None,
                };
                // A VT420 restyles only where few colors and marks meet.
                let colors = if plain { 12 } else { 4 };
                let mut style = Style::new()
                    .fg(color(below(colors)))
                    .bg(color(below(colors)));
                let marks = [
                    Style::bold,
                    Style::faint,
                    Style::italic,
                    Style::underline,
                    Style::blink,
                    Style::reverse,
                    Style::strikethrough,
                ];
                for (k, mark) in marks.into_iter().enumerate() {
                    if below(5) == 0 && (!plain || matches!(k, 0 | 3 | 4 | 5)) {
                        style = mark(style);
                    }
                }
                canvas.pen(&style)
            })
            .collect();
        let link = Link {
            url: "https://example.com".into(),
            params: String::new(),
        };
        pens.push(canvas.linked_pen(&Style::new(), &link.into()));
        for _ in 0..60 {
            for _ in 0..=below(3) {
                let pen = pens[below(pens.len())];
                let (x, y) = (below(usize::from(W)), below(usize::from(H)));
                let (w, h) = (1 + below(usize::from(W) - x), 1 + below(usize::from(H) - y));
                if below(4) == 0 {
                    // What is right of a column, moved sideways.
                    let by = below(9) as i32 - 4;
                    for row in y..y + h {
                        let cells: Vec<_> = (x..usize::from(W))
                            .map(|x| (x as i32 + by, canvas.get(x as u16, row as u16).unwrap()))
                            .collect();
                        for (to, (glyph, pen)) in cells {
                            if to >= x as i32 && !glyph.is_continuation() {
                                canvas.put(to as u16, row as u16, glyph, pen);
                            }
                        }
                    }
                    continue;
                }
                if below(8) == 0 {
                    // Rows that go blank, or show what others do, all of
                    // each or only its right part.
                    let from = below(usize::from(H) + 1 - h);
                    let (blank, x) = (below(3) == 0, x * below(2));
                    let cell = |x: usize, row: usize| canvas.get(x as u16, row as u16).unwrap();
                    let rows: Vec<Vec<_>> = (from..from + h)
                        .map(|row| (x..usize::from(W)).map(|x| cell(x, row)).collect())
                        .collect();
                    for (row, cells) in (y..).zip(rows) {
                        for (x, (glyph, pen)) in (x..).zip(cells) {
                            if blank {
                                canvas.put(x as u16, row as u16, Glyph::SPACE, Pen::DEFAULT);
                            } else if !glyph.is_continuation() {
                                canvas.put(x as u16, row as u16, glyph, pen);
                            }
                        }
                    }
                    continue;
                }
                if below(4) == 0 {
                    let text = ["word ", "漢字 a", "     ", "─────"][below(4)];
                    canvas.put_str(x as u16, y as u16, &text.repeat(1 + below(4)), pen);
                    continue;
                }
                // Another pen under what is there, in a box or as text.
                let text = below(2) == 0;
                for row in y..y + h {
                    let from = if text && row > y { 0 } else { x };
                    let to = if text && row + 1 < y + h {
                        usize::from(W)
                    } else {
                        x + w
                    };
                    for x in from..to {
                        let (glyph, _) = canvas.get(x as u16, row as u16).unwrap();
                        if !glyph.is_continuation() {
                            canvas.put(x as u16, row as u16, glyph, pen);
                        }
                    }
                }
            }
            let out = shown.render(&mut canvas);
            sequences += out.matches("$r").count();
            slides += out.matches("\\'~").count() + out.matches("\\'}").count();
        }
    }
    assert!(sequences > 1000 && slides > 50, "{sequences} {slides}");
}

/// A box around the screen with its lines in `color`, blank inside.
fn boxed(canvas: &mut Canvas, color: Color) {
    let (line, blank) = (
        canvas.pen(&Style::new().fg(color)),
        canvas.pen(&Style::new()),
    );
    for y in 0..H {
        for x in 0..W {
            let glyph = match (x == 0 || x == W - 1, y == 0 || y == H - 1) {
                (true, true) => "+",
                (true, false) => "│",
                (false, true) => "─",
                (false, false) => " ",
            };
            canvas.put_str(x, y, glyph, if glyph == " " { blank } else { line });
        }
    }
}

#[test]
fn a_border_that_takes_another_color_is_filled() {
    // Only a terminal that fills with any character takes `│`.
    for (more, sides) in [(Optimizations::FILL, 2), (Optimizations::empty(), 0)] {
        let mut canvas = Canvas::new(W, H);
        let mut shown = Shown::new(vt420() | more, Profile::TrueColor);
        boxed(&mut canvas, Color::Indexed(4));
        shown.render(&mut canvas);
        boxed(&mut canvas, Color::Indexed(8));
        let out = shown.render(&mut canvas);
        assert_eq!(out.matches("9474;").count(), sides, "{out}");
    }
}

#[test]
fn a_dialog_fills_its_ground_and_writes_its_text_over_it() {
    let mut canvas = Canvas::new(W, H);
    let mut shown = Shown::new(vt420(), Profile::TrueColor);
    for y in 0..H {
        let pen = canvas.pen(&Style::new().fg(Color::Indexed(y as u8 % 8)));
        canvas.put_str(0, y, &"lorem ipsum dolor ".repeat(3)[..usize::from(W)], pen);
    }
    shown.render(&mut canvas);
    let ground = Style::new().bg(Color::Indexed(4));
    for y in 3..9 {
        let pen = canvas.pen(&ground);
        canvas.put_str(10, y, &" ".repeat(20), pen);
    }
    let pen = canvas.pen(&ground.fg(Color::Indexed(15)));
    canvas.put_str(12, 5, "Save changes?", pen);
    let out = shown.render(&mut canvas);
    assert_eq!(out.matches("$x").count(), 1, "{out}");
    // xterm keeps a cell's colors where the pen has the default, so a bar
    // in the default colors over the ground is drawn instead.
    for y in 3..9 {
        let pen = canvas.pen(&Style::new());
        canvas.put_str(20, y, "|", pen);
    }
    let out = shown.render(&mut canvas);
    assert!(!out.contains("$x"), "{out}");
}
