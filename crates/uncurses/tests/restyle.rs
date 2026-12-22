//! Changing looks in place: a selection, a dimmed screen and a new
//! background go out as `DECCARA`, the text stays unwritten, and the
//! terminal shows every cell as a fresh drawing of the frame would.

#[path = "support/emu.rs"]
mod emu;

use emu::{Attrs, Cell, Emu};
use uncurses::color::{Color, Profile};
use uncurses::renderer::{Canvas, Optimizations, Pen, Placement, Renderer};
use uncurses::style::{Link, Style};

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
        Self {
            renderer,
            term: Emu::new(usize::from(W), usize::from(H), false),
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
    assert_eq!(dim, r"\x1b[;;;;2$r");
}

#[test]
fn a_selection_changes_in_place() {
    // From the middle of one row to the middle of another, as text goes.
    let within = |x: u16, y: u16| (3, 9) <= (y, x) && (y, x) < (8, 21);
    let on = |x, y, style: Style| {
        if within(x, y) {
            style.bg(Color::Rgb(62, 68, 81))
        } else {
            style
        }
    };
    let [there, back] = change(restyling(), Profile::TrueColor, on);
    assert_eq!(there, r"\x1b[4;10;9;21;48;2;62;68;81$r");
    // The rest of those rows has no background to lose.
    assert_eq!(back, r"\x1b[4;;9;;49$r");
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
    assert!(
        there.starts_with(r"\x1b[2*x") && there.ends_with(r"\x1b[*x"),
        "{there}"
    );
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
    for round in 0..60 {
        let profile = [Profile::TrueColor, Profile::Ansi256, Profile::Ansi][round % 3];
        let mut optimizations = restyling();
        if round % 2 == 0 {
            optimizations |= Optimizations::RECT | Optimizations::SLRM | Optimizations::HSCROLL;
        }
        let mut shown = Shown::new(optimizations, profile);
        shown.renderer.set_external_sync(round % 4 < 2);
        let mut canvas = Canvas::new(W, H);
        let mut pens: Vec<Pen> = (0..12)
            .map(|_| {
                let color = |n| match n {
                    0 => Some(Color::Rgb(200, 30, 90)),
                    1 => Some(Color::Indexed(4)),
                    _ => None,
                };
                let mut style = Style::new().fg(color(below(4))).bg(color(below(4)));
                let marks = [
                    Style::bold,
                    Style::faint,
                    Style::italic,
                    Style::underline,
                    Style::blink,
                    Style::reverse,
                    Style::strikethrough,
                ];
                for mark in marks {
                    if below(5) == 0 {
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
