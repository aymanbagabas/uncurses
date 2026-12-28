//! Content printed above the managed area: each line in 7-bit controls, and
//! the rows the terminal wraps it over.

use crate::ansi::c0::{self, Cr, Lf};
use crate::ansi::c1;
use crate::ansi::cursor::{Cud, Cuu};
use crate::ansi::emit::Sink;
use crate::ansi::screen::{El, Il};
use crate::ansi::sequence::{Control, spell};
use crate::ansi::text::{Token, TokenKind, tokenize};
use crate::renderer::term::moves::TAB_STOP;
use crate::text::{WidthMode, WidthPolicy};

/// How a terminal lays out the lines of the content.
#[derive(Debug, Clone, Copy)]
pub(super) struct Layout {
    /// The columns of a row, zero where they are not known.
    pub width: u16,
    pub policy: WidthPolicy,
    /// Whether tabs go out as the spaces to a stop every eight columns, for
    /// a terminal that holds other stops.
    pub expand_tabs: bool,
}

/// Where a line has come to, printed from the first column of a row.
#[derive(Debug, Clone, Copy)]
struct Flow {
    /// The columns of a row.
    width: usize,
    /// The rows it takes so far.
    rows: u16,
    /// The columns taken on the last of them: all of them while a wrap is
    /// pending.
    column: usize,
}

impl Flow {
    /// Print `cells` columns that wrap together.
    fn print(&mut self, cells: usize) {
        if cells == 0 {
            return;
        }
        if self.column > 0 && cells > self.width.saturating_sub(self.column) {
            self.rows = self.rows.saturating_add(1);
            self.column = 0;
        }
        self.column += cells;
        // Wider than a row, they take up as many as they need.
        let wraps = (self.column - 1) / self.width;
        self.rows = self.rows.saturating_add(wraps as u16);
        self.column -= wraps * self.width;
    }

    /// Move to the next tab stop, and return the columns passed. A tab
    /// leaves a pending wrap pending.
    fn tab(&mut self) -> usize {
        let from = self.column;
        if from < self.width {
            let stop = (from + 1).next_multiple_of(TAB_STOP.into());
            self.column = stop.min(self.width - 1);
        }
        self.column - from
    }
}

/// Queue in `out` what prints `content` above a band `height` rows tall,
/// from the cursor on row `y` of it, and leaves the cursor on its origin.
pub(super) fn insert(out: &mut Vec<u8>, content: &str, layout: Layout, y: u16, height: u16) {
    let mut lines = Vec::with_capacity(content.len());
    let mut rows = 0u16;
    for line in content.split('\n') {
        let end = layout.print(&mut lines, line);
        rows = rows.saturating_add(end.rows);
        // A full last row keeps its last column, which an erase would take
        // while the wrap is pending.
        lines.emit(((end.column != end.width).then_some(El::Right), Cr, Lf));
    }
    // An immediate cursor move can enter rows of a pending growth.
    let bottom = height.saturating_sub(1);
    let to_bottom = (
        Cud::new(bottom.saturating_sub(y)),
        Cuu::new(y.saturating_sub(bottom)),
    );
    let up = rows.saturating_add(height).saturating_sub(1);
    out.emit((Cr, to_bottom, Lf.times(rows), Cuu::new(up), Il::new(rows)));
    out.append(&mut lines);
}

impl Layout {
    /// Append `line` in 7-bit controls, and return where it ends.
    fn print(self, out: &mut Vec<u8>, line: &str) -> Flow {
        let WidthPolicy { mode, eaw_wide } = self.policy;
        let mut flow = Flow {
            // No line reaches the end of a row of unknown width.
            width: match self.width {
                0 => usize::MAX,
                width => width.into(),
            },
            rows: 1,
            column: 0,
        };
        for token in tokenize(line.as_bytes(), mode, eaw_wide) {
            match token.kind {
                TokenKind::Text if mode == WidthMode::Grapheme => flow.print(token.width.into()),
                // Such a terminal can wrap within a joined cluster.
                TokenKind::Text => {
                    for c in std::str::from_utf8(token.bytes).unwrap_or_default().chars() {
                        flow.print(crate::text::char_width(c, eaw_wide).into());
                    }
                }
                TokenKind::Control if token.control == c0::HT => {
                    let passed = flow.tab();
                    if self.expand_tabs {
                        out.resize(out.len() + passed, b' ');
                        continue;
                    }
                }
                _ => {}
            }
            seven_bit(out, token);
        }
        flow
    }
}

/// Append `token` with its C1 controls, in UTF-8, as the escape sequences
/// they stand for. What a string carries stays as it is.
fn seven_bit(out: &mut Vec<u8>, token: Token<'_>) {
    /// The first byte of a C1 control in UTF-8, whose second is the control.
    const LEAD: u8 = 0xc2;
    let escape = |control: u8| [c0::ESC, control - 0x40];
    match (token.kind, token.bytes) {
        (TokenKind::Control, [LEAD, control]) => out.emit(escape(*control)),
        (TokenKind::Escape, [LEAD, control @ 0x80..=0x9f, body @ ..]) => {
            out.emit(escape(*control));
            terminated(out, body, *control);
        }
        (TokenKind::Escape, [c0::ESC, second @ 0x40..=0x5f, body @ ..]) => {
            out.emit([c0::ESC, *second]);
            terminated(out, body, second + 0x40);
        }
        (_, bytes) => out.extend_from_slice(bytes),
    }
}

/// Append the rest of a sequence that `introducer` opened, a string's
/// terminator as `ESC \`.
fn terminated(out: &mut Vec<u8>, body: &[u8], introducer: u8) {
    let string = matches!(introducer, c1::DCS | c1::SOS | c1::OSC | c1::PM | c1::APC);
    match body.strip_suffix(&[0xc2, c1::ST]) {
        Some(payload) if string => out.emit((payload, spell!(ST))),
        _ => out.extend_from_slice(body),
    }
}
