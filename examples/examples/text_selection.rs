//! Drag-to-select over mixed-width text, painted one cell at a time.
//!
//! Text is segmented once into cells with [`grapheme_cells`], and every frame
//! writes each cell with [`SurfaceMut::set_cell`], merging a highlight style
//! into the cells a selection covers. This is the shape a document renderer
//! takes when it owns a grid of cells and repaints it each frame.
//!
//! Two rules keep a wide cluster intact. A continuation belongs to the cell
//! that owns its column, which can be several columns to its left, and is
//! placed by that cell's own write, so the painter writes leads only. And a
//! selection is closed over whole clusters, because a terminal draws a glyph
//! or does not, and cannot draw half of one.
//!
//! The content mixes CJK, a joined family, a flag, and ASCII. Under the
//! default per-code-point measurement the family claims six columns, so a
//! drag crosses clusters of one, two, and six columns.
//!
//! Run with `cargo run --example text_selection`. Drag with the left button
//! to select; press `q`, `esc`, or `Ctrl-C` to quit.

use uncurses::buffer::{Bounded, SurfaceMut};
use uncurses::cell::Cell;
use uncurses::color::Color;
use uncurses::event::{Event, Key};
use uncurses::probe::{Probe as _, Record, Terminator};
use uncurses::program::{
    Capabilities, MouseTracking, Probe, Program, ProgramOptions, StdioProgram,
};
use uncurses::screen::Screen;
use uncurses::style::Style;
use uncurses::terminal::{Stdout, Terminal};
use uncurses::text::{TextSurface, grapheme_cells};

const LINES: &[&str] = &[
    "Text and selection",
    "",
    "Japanese with wide punctuation",
    "あのイーハトーヴォのすきとおった風、やまねの中のプリオシンのひとり。",
    "",
    "Grapheme clusters",
    "A family \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} and a flag \u{1f1ef}\u{1f1f5} are each one cluster.",
    "",
    "Plain ASCII",
    "The quick brown fox jumps over the lazy dog.",
    "",
    "drag to select, q quits",
];

/// One row of the document, segmented into cells exactly once.
///
/// `cells.len()` is the row's column count, because a cluster wider than one
/// column is stored as a lead cell plus continuations. That is what lets a
/// cell index be used interchangeably with a column.
struct Row {
    cells: Vec<Cell>,
}

impl Row {
    fn new(text: &str, screen: &Screen<Stdout>) -> Self {
        // Segmentation and width both come from the surface, so the cells
        // agree with what the renderer will draw.
        let mode = screen.width_mode();
        let eaw = screen.eaw_wide();
        let mut cells: Vec<Cell> = Vec::new();
        for (cluster, width) in grapheme_cells(text, mode, eaw) {
            match width {
                // A zero-width cluster shares a column with the cluster it
                // follows, so it joins that cell rather than claiming one of
                // its own. Giving it a column of its own would put the rest
                // of the row one column to the right of where it belongs.
                //
                // It joins the primary, which is the cell that owns the
                // column. A wide cluster leaves its continuations at the end
                // of the row, and a continuation holds no content to join.
                0 => match cells.iter().rposition(|c| !c.is_continuation()) {
                    Some(i) => {
                        let last = &mut cells[i];
                        let mut joined = last.content().to_string();
                        joined.push_str(cluster);
                        let w = last.width();
                        *last = Cell::new(joined, w);
                    }
                    // Opening the row, it has nothing to share a column
                    // with, so it takes one of its own. A terminal draws a
                    // mark with no base on its own too, and dropping it
                    // would lose text the row is meant to hold.
                    None => cells.push(Cell::new(cluster, 1)),
                },
                1 => cells.push(Cell::new(cluster, 1)),
                // The primary is credited with every column the cluster
                // measures, and the rest of the run holds its continuations.
                // Crediting it with two while pushing `w - 1` continuations
                // would leave the row claiming more columns than the cell
                // accounts for.
                w => {
                    cells.push(Cell::new(cluster, w));
                    for _ in 1..w {
                        cells.push(Cell::CONTINUATION);
                    }
                }
            }
        }
        Self { cells }
    }
}

/// A point in the document: which row, and which column within it.
type Point = (usize, usize);

#[derive(Default)]
struct Selection {
    anchor: Option<Point>,
    focus: Option<Point>,
    dragging: bool,
}

impl Selection {
    /// The selection in document order, whichever way the drag went.
    fn ordered(&self) -> Option<(Point, Point)> {
        let (a, b) = (self.anchor?, self.focus?);
        Some(if a <= b { (a, b) } else { (b, a) })
    }

    /// The selected column range on `row`, as a half-open range closed over
    /// whole clusters.
    ///
    /// A pointer lands on a column, and a column can be the second half of a
    /// wide cluster. A terminal draws a glyph or does not, so a range that
    /// began or ended inside one would ask for two styles in a single glyph.
    /// The start moves back to the column its cluster owns, and the end moves
    /// past the columns that cluster occupies.
    fn range_on(&self, row: usize, cells: &[Cell]) -> Option<(usize, usize)> {
        let columns = cells.len();
        let ((ar, ac), (br, bc)) = self.ordered()?;
        if row < ar || row > br {
            return None;
        }
        let mut start = if row == ar { ac } else { 0 };
        let mut end = if row == br { bc.min(columns) } else { columns };
        while start > 0 && cells.get(start).is_some_and(Cell::is_continuation) {
            start -= 1;
        }
        while end < columns && cells[end].is_continuation() {
            end += 1;
        }
        (start < end).then_some((start, end))
    }
}

fn main() -> std::io::Result<()> {
    let mut program = Program::with_options(
        Terminal::stdio(),
        ProgramOptions {
            mouse: Some(MouseTracking::MOTION),
            ..ProgramOptions::default()
        },
    )?;
    program.init()?;
    let mut probe = Probe::new(program.env());
    probe.modes = vec![
        uncurses::ansi::mode::Mode::SYNCHRONIZED_OUTPUT,
        uncurses::ansi::mode::Mode::UNICODE_CORE,
        uncurses::ansi::mode::Mode::IN_BAND_RESIZE,
    ];
    let caps = probe.query_capabilities(program.screen_mut(), Terminator::PrimaryDa)?;
    std::io::Write::flush(program.screen_mut())?;
    program.enter_alt_screen()?;
    program.hide_cursor()?;

    let result = run(&mut program, caps);
    program.finish()?;
    result
}

fn rows(screen: &Screen<Stdout>) -> Vec<Row> {
    LINES.iter().map(|line| Row::new(line, screen)).collect()
}

fn run(program: &mut StdioProgram, mut caps: Capabilities) -> std::io::Result<()> {
    let quit: [Key; 3] = ["q", "esc", "ctrl+c"].map(|s| s.parse().unwrap());
    let mut rows = rows(program.screen());
    let mut selection = Selection::default();

    render(program.screen_mut(), &rows, &selection)?;

    loop {
        let event = program.read_event()?;
        caps.record(&event);
        if matches!(event, Event::PrimaryDeviceAttributes(_)) {
            // The terminal has answered. Adopting grapheme clusters or a
            // measured ambiguous width changes how text segments, so the
            // rows are rebuilt from the updated screen.
            program.apply_defaults(&caps)?;
            rows = self::rows(program.screen());
            selection = Selection::default();
            render(program.screen_mut(), &rows, &selection)?;
            continue;
        }
        match event {
            Event::KeyPress(ref k) if quit.contains(k) => break,
            Event::MouseClick(m) => {
                let point = locate(&rows, m.x, m.y);
                selection.anchor = Some(point);
                selection.focus = Some(point);
                selection.dragging = true;
            }
            Event::MouseMove(m) if selection.dragging => {
                selection.focus = Some(locate(&rows, m.x, m.y));
            }
            Event::MouseRelease(m) => {
                selection.focus = Some(locate(&rows, m.x, m.y));
                selection.dragging = false;
            }
            Event::Resize(_) => {
                program.autoresize()?;
                rows = self::rows(program.screen());
            }
            _ => continue,
        }
        render(program.screen_mut(), &rows, &selection)?;
    }
    Ok(())
}

/// Turn a screen position into a document point, clamped to the content.
fn locate(rows: &[Row], x: u16, y: u16) -> Point {
    let row = (y as usize).min(rows.len().saturating_sub(1));
    let column = (x as usize).min(rows[row].cells.len());
    (row, column)
}

fn render(screen: &mut Screen<Stdout>, rows: &[Row], selection: &Selection) -> std::io::Result<()> {
    screen.clear();
    let highlight = Style::default().fg(Color::Black).bg(Color::White);

    for (y, row) in rows.iter().enumerate() {
        if y >= screen.height() as usize {
            break;
        }
        let selected = selection.range_on(y, &row.cells);
        for (x, cell) in row.cells.iter().enumerate() {
            if x >= screen.width() as usize {
                break;
            }
            // A continuation is placed by the cell that owns it, so the
            // painter writes leads and lets each one claim its own columns.
            if cell.is_continuation() {
                continue;
            }
            let position = (x as u16, y as u16);
            if selected.is_some_and(|(a, b)| x >= a && x < b) {
                let mut selected_cell = cell.clone();
                selected_cell.set_style(highlight);
                screen.set_cell(position, &selected_cell);
            } else {
                screen.set_cell(position, cell);
            }
        }
    }
    screen.render()
}
