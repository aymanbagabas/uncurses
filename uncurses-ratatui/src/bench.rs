//! Fixed-PTY performance probe for backend frame, cursor, size, and conversion
//! paths. Run the ignored `backend_performance_probe` test under an 80x24 PTY:
//!
//! ```sh
//! RUSTFLAGS="--cfg uncurses_bench" cargo test -p uncurses-ratatui --release --lib --locked -- --ignored --nocapture backend_performance_probe
//! ```

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use ratatui::backend::Backend;
use ratatui::buffer::Cell as RtCell;
use ratatui::layout::Position;
use uncurses::program::Program;
use uncurses::terminal::{EnvList, Terminal};

use crate::UncursesBackend;

static TTY: OnceLock<File> = OnceLock::new();
static WRITTEN: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
struct OutputSink(&'static File);

impl Write for OutputSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        WRITTEN.fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsFd for OutputSink {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

type TestBackend = UncursesBackend<&'static File, OutputSink>;

fn create_backend() -> TestBackend {
    let tty = TTY.get_or_init(|| File::open("/dev/tty").expect("open benchmark PTY"));
    let terminal = Terminal::new(tty, OutputSink(tty), EnvList::new());
    UncursesBackend::new(Program::new(terminal).expect("initialize benchmark backend"))
}

fn cells(backend: &TestBackend, symbol: &str) -> Vec<RtCell> {
    let size = backend.program().screen().size();
    let mut cells = vec![RtCell::default(); usize::from(size.width) * usize::from(size.height)];
    for cell in &mut cells {
        cell.set_symbol(symbol);
    }
    cells
}

fn draw_frame(backend: &mut TestBackend, cells: &[RtCell]) {
    std::hint::black_box(backend.size().unwrap());
    let width = backend.program().screen().size().width;
    let content = cells.iter().enumerate().map(|(i, cell)| {
        (
            (i % usize::from(width)) as u16,
            (i / usize::from(width)) as u16,
            cell,
        )
    });
    backend.draw(content).unwrap();
    Backend::flush(backend).unwrap();
}

fn measure(name: &str, iterations: u32, mut operation: impl FnMut()) {
    const SAMPLES: usize = 101;
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let start = Instant::now();
        for _ in 0..iterations {
            operation();
        }
        samples.push(start.elapsed() / iterations);
    }
    samples.sort_unstable();
    println!("{name}: p50={:?}, p90={:?}", samples[50], samples[90]);
}

#[test]
#[ignore = "requires a fixed pseudo-terminal"]
fn backend_performance_probe() {
    let mut backend = create_backend();
    let first = cells(&backend, "a");
    let second = cells(&backend, "b");
    draw_frame(&mut backend, &first);
    let mut draw_first = false;
    measure("full_frame_changes", 10, || {
        draw_frame(&mut backend, if draw_first { &first } else { &second });
        draw_first = !draw_first;
    });

    let mut backend = create_backend();
    let first = RtCell::default();
    let mut second = RtCell::default();
    second.set_symbol("x");
    let size = backend.program().screen().size();
    let pos = Position::new(size.width / 2, size.height / 2);
    let initial = cells(&backend, " ");
    draw_frame(&mut backend, &initial);
    let mut draw_first = false;
    measure("one_cell_changes", 100, || {
        std::hint::black_box(backend.size().unwrap());
        let cell = if draw_first { &first } else { &second };
        backend.draw(std::iter::once((pos.x, pos.y, cell))).unwrap();
        Backend::flush(&mut backend).unwrap();
        draw_first = !draw_first;
    });

    let mut backend = create_backend();
    measure("empty_frame", 100, || {
        std::hint::black_box(backend.size().unwrap());
        backend.draw(std::iter::empty()).unwrap();
        Backend::flush(&mut backend).unwrap();
    });

    let mut backend = create_backend();
    backend.show_cursor().unwrap();
    measure("repeated_cursor_visibility", 100, || {
        backend.show_cursor().unwrap();
    });

    let ascii = RtCell::default();
    measure("ascii_cell_conversion", 10_000, || {
        std::hint::black_box(crate::convert::cell_from_ratatui(&ascii));
    });

    let mut single_unicode = RtCell::default();
    single_unicode.set_symbol("界");
    measure("single_unicode_cell_conversion", 10_000, || {
        std::hint::black_box(crate::convert::cell_from_ratatui(&single_unicode));
    });

    let mut unicode = RtCell::default();
    unicode.set_symbol("👨‍👩‍👧‍👦");
    measure("unicode_cell_conversion", 10_000, || {
        std::hint::black_box(crate::convert::cell_from_ratatui(&unicode));
    });
}

#[test]
#[ignore = "requires a fixed pseudo-terminal"]
fn repeated_cursor_visibility_emits_only_state_changes() {
    let mut backend = create_backend();
    WRITTEN.store(0, Ordering::Relaxed);

    backend.hide_cursor().unwrap();
    let hidden = WRITTEN.load(Ordering::Relaxed);
    assert!(hidden > 0);
    backend.hide_cursor().unwrap();
    assert_eq!(WRITTEN.load(Ordering::Relaxed), hidden);

    backend.show_cursor().unwrap();
    let shown = WRITTEN.load(Ordering::Relaxed);
    assert!(shown > hidden);
    backend.show_cursor().unwrap();
    assert_eq!(WRITTEN.load(Ordering::Relaxed), shown);
}
