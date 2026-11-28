//! Animated tour through several rendering features: a centered framed
//! viewport runs through six short scenes — random sprinkles, nested
//! coloured panels, line-by-line art, a styled banner with a hyperlink
//! and the five underline styles, a marquee, and bouncing balls. The
//! sequence loops; press `q`, `Q`, `Esc`, or `Ctrl-C` at a prompt to
//! exit. Any other key skips ahead.
//!
//! The banner scene shows: an OSC 8 hyperlink wrapped around a label,
//! a curly red underline on a misspelled-looking word, plus single,
//! double, dotted, and dashed underlines side-by-side.

use std::io::Write;
use std::time::{Duration, Instant};

use uncurses::buffer::{Bounded, SurfaceMut};
use uncurses::cell::Cell;
use uncurses::color::Color;
use uncurses::event::{Event, Key, KeyCode, KeyModifiers};
use uncurses::layout::Position;
use uncurses::program::Program;
use uncurses::screen::Screen;
use uncurses::style::{Style, UnderlineStyle};
use uncurses::terminal::{Stdin, Stdout};
use uncurses::text::TextSurface;

const BOX_W: u16 = 56;
const BOX_H: u16 = 16;

const FRAME: Duration = Duration::from_millis(33);
const LINK_URL: &str = "https://github.com/aymanbagabas/uncurses";

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, n: u32) -> u32 {
        (self.next_u64() as u32) % n.max(1)
    }
}

#[derive(Clone, Copy)]
struct Anchor {
    x: u16,
    y: u16,
}

fn anchor(screen: &Screen<Stdout>) -> Anchor {
    let w = screen.width();
    let h = screen.height();
    Anchor {
        x: w.saturating_sub(BOX_W) / 2,
        y: h.saturating_sub(BOX_H) / 2,
    }
}

fn paint_blank(screen: &mut Screen<Stdout>) {
    screen.clear();
}

fn draw_box(screen: &mut Screen<Stdout>, a: Anchor, style: &Style) {
    let (x0, y0) = (a.x, a.y);
    let (x1, y1) = (a.x + BOX_W - 1, a.y + BOX_H - 1);

    let mut top = String::with_capacity(BOX_W as usize);
    top.push('┌');
    for _ in 0..BOX_W - 2 {
        top.push('─');
    }
    top.push('┐');
    let mut bot = String::with_capacity(BOX_W as usize);
    bot.push('└');
    for _ in 0..BOX_W - 2 {
        bot.push('─');
    }
    bot.push('┘');

    screen.set_str((x0, y0), &top, style);
    screen.set_str((x0, y1), &bot, style);
    for y in y0 + 1..y1 {
        screen.set_str((x0, y), "│", style);
        screen.set_str((x1, y), "│", style);
    }
}

fn fill_inside(screen: &mut Screen<Stdout>, a: Anchor, style: &Style) {
    let cell = Cell::new(" ", 1).with_style(style);
    for y in a.y + 1..a.y + BOX_H - 1 {
        for x in a.x + 1..a.x + BOX_W - 1 {
            screen.set_cell(Position::new(x, y), &cell);
        }
    }
}

fn write(screen: &mut Screen<Stdout>, x: u16, y: u16, s: &str, style: &Style) {
    screen.set_str((x, y), s, style);
}

fn write_link(screen: &mut Screen<Stdout>, x: u16, y: u16, s: &str, style: &Style, url: &str) {
    let linked = format!("\x1b]8;;{url}\x1b\\{s}\x1b]8;;\x1b\\");
    uncurses::text::Painter::new(screen).set_str((x, y), &linked, style);
}

fn footer(program: &mut Program<Stdin, Stdout>, a: Anchor, hint: &str) {
    let dim = Style::default().fg(Color::BrightBlack);
    let label_w = hint.chars().count() as i32;
    let center = a.x as i32 + BOX_W as i32 / 2;
    let lx = (center - label_w / 2).max(0) as u16;
    write(program.screen_mut(), lx, a.y + BOX_H, hint, &dim);
}

/// Drive a scene until the user presses a key or `dur` elapses (when
/// `dur` is `Some`). With `dur = None` the scene runs until a keypress.
/// Returns `Ok(true)` to keep going, `Ok(false)` when the user asked
/// to quit. Any non-quit key advances early.
fn run_scene(
    program: &mut Program<Stdin, Stdout>,
    dur: Option<Duration>,
    mut tick: impl FnMut(&mut Program<Stdin, Stdout>, Duration) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    // Drop anything queued by the previous scene. The reads still observe on
    // their way through, so capability tracking stays current.
    while program.try_read_event()?.is_some() {}
    let start = Instant::now();
    let end = dur.map(|d| start + d);
    let mut next_frame = start + FRAME;
    tick(program, Duration::ZERO)?;
    program.screen_mut().render()?;
    program.screen_mut().flush()?;

    loop {
        let now = Instant::now();
        if let Some(end) = end
            && now >= end
        {
            return Ok(true);
        }
        let frame_remaining = next_frame.saturating_duration_since(now);
        let timeout = match end {
            Some(end) => frame_remaining.min(end - now),
            None => frame_remaining,
        };
        if program.poll_event(Some(timeout))? {
            while let Some(ev) = program.try_read_event()? {
                match ev {
                    Event::KeyPress(Key {
                        code: KeyCode::Char('q' | 'Q') | KeyCode::Escape,
                        modifiers,
                        ..
                    }) if modifiers.is_empty() => return Ok(false),
                    Event::KeyPress(Key {
                        code: KeyCode::Char('c'),
                        modifiers,
                        ..
                    }) if modifiers.contains(KeyModifiers::CTRL) => return Ok(false),
                    Event::KeyPress(_) => return Ok(true),
                    Event::Resize(_) => {
                        program.autoresize()?;
                    }
                    _ => {}
                }
            }
        }
        let now = Instant::now();
        if now >= next_frame {
            next_frame += FRAME;
            if next_frame < now {
                next_frame = now + FRAME;
            }
            tick(program, now - start)?;
            program.screen_mut().render()?;
            program.screen_mut().flush()?;
        }
    }
}

fn scene_sprinkles(program: &mut Program<Stdin, Stdout>) -> std::io::Result<bool> {
    let mut rng = Rng::new(0x9E37_79B9_7F4A_7C15);
    let mut frame_no = 0u32;

    run_scene(program, Some(Duration::from_secs(3)), move |program, _| {
        let a = anchor(program.screen_mut());
        if frame_no == 0 {
            paint_blank(program.screen_mut());
            draw_box(
                program.screen_mut(),
                a,
                &Style::default().fg(Color::BrightWhite),
            );
            footer(program, a, "scene 1 / 6 — sprinkles");
        }
        let inner_w = (BOX_W - 2) as u32;
        let inner_h = (BOX_H - 2) as u32;
        let glyph = if frame_no < 30 { "·" } else { "✦" };
        let fg = if frame_no < 30 {
            Color::BrightCyan
        } else {
            Color::BrightYellow
        };
        let style = Style::default().fg(fg);
        let cell = Cell::new(glyph, 1).with_style(style);
        for _ in 0..40 {
            let dx = rng.range(inner_w) as u16;
            let dy = rng.range(inner_h) as u16;
            let x = a.x + 1 + dx;
            let y = a.y + 1 + dy;
            program.screen_mut().set_cell(Position::new(x, y), &cell);
        }
        frame_no += 1;
        Ok(())
    })
}

fn scene_panels(program: &mut Program<Stdin, Stdout>) -> std::io::Result<bool> {
    let mut rng = Rng::new(0x243F_6A88_85A3_08D3);
    let mut last_tick = u64::MAX;

    type PanelAttr = fn(Style) -> Style;
    type Panel = (u16, u16, u16, u16, Color, Color, &'static str, PanelAttr);
    let id_attr: PanelAttr = |s| s.italic();
    let bd_attr: PanelAttr = |s| s.bold();
    let mx_attr: PanelAttr = |s| s.bold().italic();
    let mut panels: Vec<Panel> = vec![
        (
            4,
            2,
            32,
            7,
            Color::Blue,
            Color::BrightWhite,
            "back panel — italic",
            id_attr,
        ),
        (
            10,
            4,
            32,
            7,
            Color::Magenta,
            Color::BrightWhite,
            "middle — bold",
            bd_attr,
        ),
        (
            16,
            6,
            32,
            7,
            Color::Green,
            Color::Black,
            "front — bold + italic",
            mx_attr,
        ),
    ];

    run_scene(
        program,
        Some(Duration::from_secs(6)),
        move |program, elapsed| {
            let tick = elapsed.as_millis() as u64 / 600;
            if tick == last_tick {
                return Ok(());
            }
            if last_tick != u64::MAX {
                let idx = rng.range(panels.len() as u32) as usize;
                let mut p = panels.remove(idx);
                let max_dx = BOX_W.saturating_sub(p.2 + 2);
                let max_dy = BOX_H.saturating_sub(p.3 + 1);
                p.0 = 2 + rng.range((max_dx - 1) as u32) as u16;
                p.1 = 1 + rng.range((max_dy - 1) as u32) as u16;
                panels.push(p);
            }
            last_tick = tick;

            let a = anchor(program.screen_mut());
            paint_blank(program.screen_mut());
            draw_box(
                program.screen_mut(),
                a,
                &Style::default().fg(Color::BrightWhite),
            );
            for &(dx, dy, w, h, bg, fg, label, attr) in &panels {
                let x = a.x + dx;
                let y = a.y + dy;
                let style = Style::default().bg(bg).fg(fg);
                let cell = Cell::new(" ", 1).with_style(style);
                for yy in y..y + h {
                    for xx in x..x + w {
                        program.screen_mut().set_cell(Position::new(xx, yy), &cell);
                    }
                }
                write(program.screen_mut(), x + 2, y + 1, label, &attr(style));
            }
            footer(program, a, "scene 2 / 6 — nested panels");
            Ok(())
        },
    )
}

const ART: &[&str] = &[
    "             /\\             ",
    "            /  \\            ",
    "           /    \\           ",
    "          /      \\          ",
    "         /  /\\    \\         ",
    "        /  /  \\    \\        ",
    "       /  /    \\    \\       ",
    "      /  /  /\\  \\    \\      ",
    "     /  /  /  \\  \\    \\     ",
    "    /  /  /    \\  \\    \\    ",
    "   /  /  /  /\\  \\  \\    \\   ",
    "  /__/__/__/__\\__\\__\\____\\  ",
    "  ~~~~~~~~~~~~~~~~~~~~~~~~  ",
];

fn scene_art(program: &mut Program<Stdin, Stdout>) -> std::io::Result<bool> {
    let draw_ms: u64 = 2200;
    let flash_ms: u64 = 2200;
    let total_ms = draw_ms + flash_ms;
    let mut last_row = usize::MAX;
    let mut last_phase: Option<bool> = None;
    run_scene(
        program,
        Some(Duration::from_millis(total_ms)),
        move |program, elapsed| {
            let a = anchor(program.screen_mut());
            let label_x = a.x + (BOX_W - ART[0].chars().count() as u16) / 2;
            let label_y = a.y + ((BOX_H - 1).saturating_sub(ART.len() as u16)) / 2 + 1;
            let ms = elapsed.as_millis() as u64;
            if ms < draw_ms {
                let step = (ms * ART.len() as u64 / draw_ms) as usize;
                let row = step.min(ART.len());
                if row == last_row {
                    return Ok(());
                }
                if last_row == usize::MAX {
                    paint_blank(program.screen_mut());
                    fill_inside(program.screen_mut(), a, &Style::default().bg(Color::Black));
                    draw_box(program.screen_mut(), a, &Style::default().fg(Color::Red));
                    footer(program, a, "scene 3 / 6 — line-by-line art");
                }
                last_row = row;
                let style = Style::default().fg(Color::BrightWhite).bg(Color::Black);
                for (i, line) in ART.iter().take(row).enumerate() {
                    write(
                        program.screen_mut(),
                        label_x,
                        label_y + i as u16,
                        line,
                        &style,
                    );
                }
            } else {
                let phase = ((ms - draw_ms) / 250).is_multiple_of(2);
                if last_phase == Some(phase) {
                    return Ok(());
                }
                last_phase = Some(phase);
                let mut style = Style::default().fg(Color::BrightWhite).bg(Color::Black);
                if phase {
                    style = style.faint();
                }
                for (i, line) in ART.iter().enumerate() {
                    write(
                        program.screen_mut(),
                        label_x,
                        label_y + i as u16,
                        line,
                        &style,
                    );
                }
            }
            Ok(())
        },
    )
}

fn scene_banner(program: &mut Program<Stdin, Stdout>) -> std::io::Result<bool> {
    let mut drawn = false;
    run_scene(
        program,
        Some(Duration::from_millis(6000)),
        move |program, _| {
            if drawn {
                return Ok(());
            }
            drawn = true;
            let a = anchor(program.screen_mut());
            paint_blank(program.screen_mut());
            draw_box(
                program.screen_mut(),
                a,
                &Style::default().fg(Color::BrightCyan),
            );

            let title = Style::default().fg(Color::BrightWhite).bold();
            write(
                program.screen_mut(),
                a.x + 4,
                a.y + 1,
                "Style sampler",
                &title,
            );

            // Underline styles row.
            let row = a.y + 3;
            let col = a.x + 4;

            let single = Style::default()
                .fg(Color::BrightWhite)
                .underline_style(UnderlineStyle::Single);
            write(program.screen_mut(), col, row, "single", &single);

            let double = Style::default()
                .fg(Color::BrightWhite)
                .underline_style(UnderlineStyle::Double)
                .underline_color(Color::Cyan);
            write(program.screen_mut(), col + 10, row, "double", &double);

            let curly = Style::default()
                .fg(Color::BrightWhite)
                .underline_style(UnderlineStyle::Curly)
                .underline_color(Color::BrightRed);
            write(program.screen_mut(), col + 20, row, "curly", &curly);

            let dotted = Style::default()
                .fg(Color::BrightWhite)
                .underline_style(UnderlineStyle::Dotted)
                .underline_color(Color::BrightYellow);
            write(program.screen_mut(), col + 30, row, "dotted", &dotted);

            let dashed = Style::default()
                .fg(Color::BrightWhite)
                .underline_style(UnderlineStyle::Dashed)
                .underline_color(Color::BrightGreen);
            write(program.screen_mut(), col + 40, row, "dashed", &dashed);

            // Text attributes row.
            let attr_row = a.y + 5;
            let white = || Style::default().fg(Color::BrightWhite);
            write(program.screen_mut(), col, attr_row, "bold", &white().bold());
            write(
                program.screen_mut(),
                col + 6,
                attr_row,
                "italic",
                &white().italic(),
            );
            write(
                program.screen_mut(),
                col + 14,
                attr_row,
                "faint",
                &white().faint(),
            );
            write(
                program.screen_mut(),
                col + 21,
                attr_row,
                " reverse ",
                &white().reverse(),
            );
            write(
                program.screen_mut(),
                col + 32,
                attr_row,
                "strike",
                &white().strikethrough(),
            );
            write(
                program.screen_mut(),
                col + 40,
                attr_row,
                "blink",
                &white().blink(),
            );

            // Spell-check look (curly red underline on a typo).
            let plain = white();
            write(
                program.screen_mut(),
                col,
                a.y + 7,
                "spell-check look:",
                &plain,
            );
            let typo = white()
                .underline_style(UnderlineStyle::Curly)
                .underline_color(Color::BrightRed);
            write(program.screen_mut(), col + 19, a.y + 7, "teh", &typo);
            write(
                program.screen_mut(),
                col + 23,
                a.y + 7,
                "quick brown fox",
                &plain,
            );

            // Mixed-style demo line: bold + italic + colored fg.
            let mixed = Style::default().fg(Color::BrightMagenta).bold().italic();
            write(
                program.screen_mut(),
                col,
                a.y + 9,
                "bold + italic + magenta",
                &mixed,
            );

            // Hyperlink line.
            let link_label = Style::default()
                .fg(Color::BrightBlue)
                .underline_style(UnderlineStyle::Single)
                .bold();
            write(
                program.screen_mut(),
                col,
                a.y + 11,
                "open the project page →",
                &plain,
            );
            write_link(
                program.screen_mut(),
                col + 24,
                a.y + 11,
                "click here",
                &link_label,
                LINK_URL,
            );

            footer(program, a, "scene 4 / 6 — underlines + hyperlink");
            Ok(())
        },
    )
}

const MARQUEE: &[(&str, UnderlineStyle, Color)] = &[
    (
        "welcome to the tour",
        UnderlineStyle::Single,
        Color::BrightCyan,
    ),
    (
        "six small scenes",
        UnderlineStyle::Double,
        Color::BrightMagenta,
    ),
    (
        "hyperlinks travel with the cell",
        UnderlineStyle::Curly,
        Color::BrightYellow,
    ),
    (
        "each underline has its own color",
        UnderlineStyle::Dotted,
        Color::BrightGreen,
    ),
    (
        "press any key to advance",
        UnderlineStyle::Dashed,
        Color::BrightRed,
    ),
];

fn scene_marquee(program: &mut Program<Stdin, Stdout>) -> std::io::Result<bool> {
    let mut drawn_box = false;
    let mut last_offset = i32::MIN;
    let joined: String = {
        let mut s = String::new();
        for (i, (msg, _, _)) in MARQUEE.iter().enumerate() {
            if i > 0 {
                s.push_str(" • ");
            }
            s.push_str(msg);
        }
        s.push_str(" • ");
        s
    };

    let mut spans: Vec<(usize, usize, UnderlineStyle, Color)> = Vec::new();
    {
        let mut cursor = 0usize;
        for (i, (msg, us, c)) in MARQUEE.iter().enumerate() {
            if i > 0 {
                cursor += " • ".chars().count();
            }
            let len = msg.chars().count();
            spans.push((cursor, cursor + len, *us, *c));
            cursor += len;
        }
    }

    let total = joined.chars().count();
    let inner_w = (BOX_W - 4) as usize;

    run_scene(program, None, move |program, elapsed| {
        let a = anchor(program.screen_mut());
        if !drawn_box {
            drawn_box = true;
            paint_blank(program.screen_mut());
            draw_box(
                program.screen_mut(),
                a,
                &Style::default().fg(Color::BrightWhite),
            );
            footer(
                program,
                a,
                "scene 5 / 6 — marquee — any key to continue, Q to quit",
            );
        }
        let speed_chars_per_sec = 12.0f32;
        let offset = (elapsed.as_secs_f32() * speed_chars_per_sec) as i32;
        if offset == last_offset {
            return Ok(());
        }
        last_offset = offset;

        let row = a.y + BOX_H / 2;
        let blank = Style::default();
        let spaces: String = " ".repeat(inner_w);
        write(program.screen_mut(), a.x + 2, row, &spaces, &blank);

        let chars: Vec<char> = joined.chars().collect();
        for col in 0..inner_w {
            let idx_signed = offset + col as i32;
            let idx = idx_signed.rem_euclid(total as i32) as usize;
            let ch = chars[idx];
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            let mut style = Style::default().fg(Color::BrightWhite);
            for (lo, hi, us, c) in &spans {
                if idx >= *lo && idx < *hi {
                    style = style.underline_style(*us).underline_color(*c);
                    break;
                }
            }
            write(program.screen_mut(), a.x + 2 + col as u16, row, s, &style);
        }
        Ok(())
    })
}

struct Ball {
    x: f32,
    y: f32,
    dx: f32,
    dy: f32,
    glyph: &'static str,
    color: Color,
}

fn scene_balls(program: &mut Program<Stdin, Stdout>) -> std::io::Result<bool> {
    let mut balls = vec![
        Ball {
            x: 4.0,
            y: 2.0,
            dx: 0.7,
            dy: 0.4,
            glyph: "O",
            color: Color::BrightRed,
        },
        Ball {
            x: 18.0,
            y: 6.0,
            dx: -0.5,
            dy: 0.6,
            glyph: "*",
            color: Color::BrightYellow,
        },
        Ball {
            x: 32.0,
            y: 4.0,
            dx: 0.6,
            dy: -0.5,
            glyph: "@",
            color: Color::BrightCyan,
        },
    ];
    let mut box_drawn = false;

    run_scene(program, None, move |program, _elapsed| {
        let a = anchor(program.screen_mut());
        // Interior playfield: cols 1..BOX_W-1 (BOX_W-2 wide) and rows
        // 1..BOX_H-1 (BOX_H-2 tall) — full interior, no reserved
        // footer row so balls can hit the bottom border.
        let inner_w = (BOX_W - 2) as f32;
        let inner_h = (BOX_H - 2) as f32;
        if !box_drawn {
            box_drawn = true;
            paint_blank(program.screen_mut());
            draw_box(
                program.screen_mut(),
                a,
                &Style::default().fg(Color::BrightWhite),
            );
            // Hint sits below the box; full interior is free for bouncing.
            footer(
                program,
                a,
                "scene 6 / 6 — bouncing balls — any key to continue, Q to quit",
            );
        }
        let blank = Cell::new(" ", 1);
        for y in a.y + 1..a.y + BOX_H - 1 {
            for x in a.x + 1..a.x + BOX_W - 1 {
                program.screen_mut().set_cell(Position::new(x, y), &blank);
            }
        }
        for ball in balls.iter_mut() {
            ball.x += ball.dx;
            ball.y += ball.dy;
            if ball.x < 0.0 {
                ball.x = 0.0;
                ball.dx = -ball.dx;
            }
            if ball.x > inner_w - 1.0 {
                ball.x = inner_w - 1.0;
                ball.dx = -ball.dx;
            }
            if ball.y < 0.0 {
                ball.y = 0.0;
                ball.dy = -ball.dy;
            }
            if ball.y > inner_h - 1.0 {
                ball.y = inner_h - 1.0;
                ball.dy = -ball.dy;
            }
        }
        for ball in &balls {
            let cx = a.x + 1 + ball.x as u16;
            let cy = a.y + 1 + ball.y as u16;
            let style = Style::default().fg(ball.color).bold();
            let cell = Cell::new(ball.glyph, 1).with_style(style);
            program.screen_mut().set_cell(Position::new(cx, cy), &cell);
        }
        Ok(())
    })
}

/// Scene-runner app. `start` enters raw mode + the alternate screen,
/// and `run` cycles through the scenes until one returns `false` (quit).
/// Each scene owns its own rendering.
struct App {
    program: Program<Stdin, Stdout>,
}

impl App {
    fn start() -> std::io::Result<Self> {
        let mut program = Program::stdio()?;
        program.init()?;
        program.enter_alt_screen()?;
        program.hide_cursor()?;
        Ok(Self { program })
    }

    fn run(&mut self) -> std::io::Result<()> {
        type Scene = fn(&mut Program<Stdin, Stdout>) -> std::io::Result<bool>;
        let scenes: [Scene; 6] = [
            scene_sprinkles,
            scene_panels,
            scene_art,
            scene_banner,
            scene_marquee,
            scene_balls,
        ];

        'outer: loop {
            for scene in scenes {
                if !scene(&mut self.program)? {
                    break 'outer;
                }
            }
        }
        Ok(())
    }

    fn stop(self) -> std::io::Result<()> {
        self.program.finish()
    }
}

fn main() -> std::io::Result<()> {
    let mut app = App::start()?;
    let result = app.run();
    app.stop()?;
    result
}
