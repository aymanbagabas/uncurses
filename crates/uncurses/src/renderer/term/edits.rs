//! Edits that change cells without writing glyphs: clearing the screen.

use super::*;

impl Term {
    /// Erase the whole screen to default blanks.
    pub fn erase_all(&mut self, o: &mut Out<'_>) {
        self.use_erase(o, Pen::DEFAULT);
        o.bytes.emit((Cup::HOME, Ed::All));
        self.cursor = Cursor::At { x: 0, y: 0 };
        let cells = self.shown.glyphs.len();
        self.blank_shown(0, cells, Pen::DEFAULT);
    }
}
