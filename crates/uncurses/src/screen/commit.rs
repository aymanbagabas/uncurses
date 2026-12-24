use std::io::{self, Write};

use super::Screen;
use crate::ansi::c0::{Cr, Lf};
use crate::ansi::emit::Sink;
use crate::layout::Position;

impl<W: Write> Screen<W> {
    /// Render and release the top `count` inline rows into the scrollback
    /// without erasing them.
    ///
    /// The rows that remain keep what they show and move up in the canvas.
    /// Releasing every row starts an empty band on the next line. Counts
    /// are clamped to the height; a fullscreen screen or a zero count leaves
    /// staged cells and output alone.
    ///
    /// A render error leaves the rows managed. The rows are released before
    /// the final flush, even if it fails; [`Write::flush`] retries it.
    pub fn commit_rows(&mut self, count: u16) -> io::Result<()> {
        let count = count.min(self.canvas.height());
        if self.fullscreen() || count == 0 {
            return Ok(());
        }
        self.render()?;
        let height = self.canvas.height();
        if count == height {
            // The line feed scrolls at the foot with the pen's background,
            // and the move leaves the cursor on the first column.
            self.stage_move_cursor_to(Position::new(0, height - 1));
            self.renderer.reset_pen(&mut self.queue);
            let at_start = self.renderer.tracked_cursor() == Some(Position::new(0, height - 1));
            self.queue.emit(((!at_start).then_some(Cr), Lf));
            self.renderer.set_tracked_cursor(Position::new(0, height));
        } else if self
            .renderer
            .tracked_cursor()
            .is_none_or(|pos| pos.y < count)
        {
            self.stage_move_cursor_to(Position::new(0, count));
        }
        self.canvas.drop_rows(count);
        self.renderer.release_rows(count);
        self.flush()
    }
}
