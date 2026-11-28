use super::{Bencher, HEIGHT, WIDTH, black_box};
use crate::{
    buffer::{Buffer, Surface, SurfaceMut},
    cell::Cell,
    color::Profile,
    screen::Screen,
    style::Style,
    text::TextSurface,
};

fn frame(shift: u16, wide: bool) -> Buffer {
    let mut buffer = Buffer::new(WIDTH, HEIGHT);
    for y in 0..HEIGHT {
        let mut x = 0;
        while x < WIDTH {
            let cell = if wide {
                Cell::new(
                    if shift == 0 { "\u{754c}" } else { "\u{8a9e}" },
                    2,
                    Style::EMPTY,
                )
            } else {
                let value = b'a' + ((x + (y + shift) % HEIGHT) % 26) as u8;
                Cell::new(char::from(value).to_string(), 1, Style::EMPTY)
            };
            buffer.set_cell((x, y).into(), &cell);
            x += u16::from(cell.width());
        }
    }
    buffer
}

fn long_grapheme_frame(shift: u16) -> Buffer {
    let mut buffer = Buffer::new(WIDTH, HEIGHT);
    let content = if shift == 0 {
        "\u{1f469}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}"
    } else {
        "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}"
    };
    let cell = Cell::new(content, 2, Style::EMPTY);
    for y in 0..HEIGHT {
        for x in (0..WIDTH).step_by(2) {
            buffer.set_cell((x, y).into(), &cell);
        }
    }
    buffer
}

fn exercise(b: &mut Bencher, workload: u8, graphemes: bool) {
    let mut screen = Screen::new(Vec::new(), (WIDTH, HEIGHT));
    screen.set_fullscreen(true);
    screen.set_synchronized_output(workload == 4);
    screen.set_grapheme_clusters(graphemes);
    screen.set_color_profile(Profile::TrueColor);
    let first = if workload >= 6 {
        long_grapheme_frame(0)
    } else {
        frame(0, workload == 5)
    };
    let second = if workload >= 6 {
        long_grapheme_frame(1)
    } else {
        frame(1, workload == 5)
    };
    first.draw(&mut screen, (0, 0).into());
    screen.render().unwrap();
    let mut tick = false;
    b.iter(|| {
        screen.writer_mut().clear();
        tick = !tick;
        match workload {
            0 => {}
            1 => {
                screen.set_str((40, 12), if tick { "x" } else { "y" }, Style::EMPTY);
            }
            2 => {
                screen.clear();
                first.draw(&mut screen, (0, 0).into());
            }
            3..=5 | 7 => {
                let frame = if tick { &second } else { &first };
                frame.draw(&mut screen, (0, 0).into());
            }
            6 => first.draw(&mut screen, (0, 0).into()),
            8 => {
                let frame = if tick { &second } else { &first };
                screen.set_cell((40, 12), frame.cell((40, 12).into()).unwrap());
            }
            _ => unreachable!(),
        }
        screen.render().unwrap();
        black_box(screen.writer());
    });
}

#[bench]
fn screen_idle(b: &mut Bencher) {
    exercise(b, 0, true);
}

#[bench]
fn screen_sparse_text(b: &mut Bencher) {
    exercise(b, 1, true);
}

#[bench]
fn screen_equal_rebuild(b: &mut Bencher) {
    exercise(b, 2, true);
}

#[bench]
fn screen_all_cells_changed(b: &mut Bencher) {
    exercise(b, 3, true);
}

#[bench]
fn screen_scroll(b: &mut Bencher) {
    exercise(b, 4, true);
}

#[bench]
fn screen_wide_cells_changed(b: &mut Bencher) {
    exercise(b, 5, true);
}

#[bench]
fn screen_sparse_text_wc(b: &mut Bencher) {
    exercise(b, 1, false);
}

#[bench]
fn screen_all_cells_changed_wc(b: &mut Bencher) {
    exercise(b, 3, false);
}

#[bench]
fn screen_long_graphemes_unchanged(b: &mut Bencher) {
    exercise(b, 6, true);
}

#[bench]
fn screen_long_graphemes_changed(b: &mut Bencher) {
    exercise(b, 7, true);
}

#[bench]
fn screen_long_graphemes_sparse(b: &mut Bencher) {
    exercise(b, 8, true);
}

fn exercise_clear(b: &mut Bencher, sparse: bool) {
    let mut screen = Screen::new(Vec::new(), (WIDTH, HEIGHT));
    screen.set_fullscreen(true);
    screen.render().unwrap();
    b.iter(|| {
        if sparse {
            screen.set_str((40, 12), "x", Style::EMPTY);
        }
        screen.clear();
        screen.render().unwrap();
        black_box(screen.writer());
    });
}

#[bench]
fn screen_clear_unchanged(b: &mut Bencher) {
    exercise_clear(b, false);
}

#[bench]
fn screen_clear_sparse(b: &mut Bencher) {
    exercise_clear(b, true);
}
