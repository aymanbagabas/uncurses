use std::io::{self, Write};

use uncurses::ansi::cursor::write_cuf;
use uncurses::ansi::screen::write_ech;
use uncurses::ansi::text_sizing::{TextSizing, write_sized_text};
use uncurses::layout::Size;
use uncurses::region::{ClearContext, DrawContext, Region};

/// One block of Kitty sized text that the renderer draws as a region.
///
/// The block occupies `scale * width` columns and `scale` rows, as
/// [`TextSizing::size`] reports. The terminal fits all of the text into
/// that block, so give it text that is legible at that width.
///
/// The renderer finds a region between frames by its id and size. Give each
/// block of different text or sizing its own id. Reuse an id only for the
/// same text and sizing.
///
/// The block draws only when every cell of its area carries it. When other
/// text covers part of the area, the area shows that text and blank cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizedText {
    id: u64,
    text: String,
    sizing: TextSizing,
    size: Size,
    payload: Vec<u8>,
}

impl SizedText {
    /// Create a block of `text` with `sizing` and the region id `id`.
    ///
    /// `sizing` needs an explicit width from 1 through 7. `text` must be
    /// escape-code-safe UTF-8 of at most 4096 bytes, with no control
    /// characters. Empty text draws a blank block.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] when `sizing` or `text` is
    /// invalid.
    pub fn new(id: u64, text: impl Into<String>, sizing: TextSizing) -> io::Result<Self> {
        let text = text.into();
        let size = sizing.size()?;
        let mut payload = Vec::new();
        write_sized_text(&mut payload, &text, sizing)?;
        Ok(Self {
            id,
            text,
            sizing,
            size,
            payload,
        })
    }

    /// Return the text of the block.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Return the sizing of the block.
    pub fn sizing(&self) -> TextSizing {
        self.sizing
    }
}

impl Region for SizedText {
    fn id(&self) -> u64 {
        self.id
    }

    fn size(&self) -> Size {
        self.size
    }

    /// Write the block when [`DrawContext::complete`] is `true`.
    ///
    /// Sized text cannot share its cells with other text, so an incomplete
    /// area gets no text. In both cases, the cursor moves one column to the
    /// right of the origin and stops at the right margin.
    fn draw(&self, mut out: &mut dyn Write, ctx: &DrawContext) -> io::Result<()> {
        if !ctx.complete {
            return write_cuf(&mut out, 1);
        }
        out.write_all(&self.payload)?;
        // The terminal advances the cursor past the block on the origin row.
        // A carriage return also cancels a pending wrap at the right margin.
        out.write_all(b"\r")?;
        write_cuf(&mut out, ctx.origin.x.saturating_add(1))
    }

    /// Erase the block when the cursor is at its top-left cell.
    ///
    /// An erase of any cell of a sized block removes the whole block. Away
    /// from the origin, the cursor is at an unrelated cell, so this writes
    /// nothing.
    fn clear(&self, mut out: &mut dyn Write, ctx: &ClearContext) -> io::Result<()> {
        if ctx.at_origin {
            write_ech(&mut out, 1)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use uncurses::buffer::SurfaceMut;
    use uncurses::layout::Position;
    use uncurses::screen::Screen;
    use uncurses::style::Style;
    use uncurses::text::TextSurface;

    use super::*;

    const OSC: &str = "\x1b]66;s=2:w=2:n=0:d=0:v=0:h=0;Hi\x1b\\";

    fn block(id: u64) -> SizedText {
        let sizing = TextSizing {
            scale: 2,
            width: 2,
            ..TextSizing::default()
        };
        SizedText::new(id, "Hi", sizing).unwrap()
    }

    #[test]
    fn rejects_invalid_input() {
        for (text, sizing) in [
            (
                "Hi",
                TextSizing {
                    width: 0,
                    ..TextSizing::default()
                },
            ),
            (
                "Hi",
                TextSizing {
                    scale: 8,
                    ..TextSizing::default()
                },
            ),
            ("a\nb", TextSizing::default()),
        ] {
            let error = SizedText::new(1, text, sizing).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{text:?}");
        }
    }

    /// Mark each `clear` call so a test can find its exact bytes.
    #[derive(Debug)]
    struct Marked(SizedText);

    impl Region for Marked {
        fn id(&self) -> u64 {
            self.0.id()
        }

        fn size(&self) -> Size {
            self.0.size()
        }

        fn draw(&self, out: &mut dyn Write, ctx: &DrawContext) -> io::Result<()> {
            self.0.draw(out, ctx)
        }

        fn clear(&self, out: &mut dyn Write, ctx: &ClearContext) -> io::Result<()> {
            out.write_all(b"<clear>")?;
            self.0.clear(out, ctx)?;
            out.write_all(b"</clear>")
        }
    }

    fn output(screen: &mut Screen<Vec<u8>>) -> String {
        screen.render().unwrap();
        let out = String::from_utf8_lossy(screen.writer()).into_owned();
        screen.writer_mut().clear();
        out
    }

    #[test]
    fn draws_text_only_in_a_complete_area() {
        for complete in [true, false] {
            let mut screen = Screen::new(Vec::new(), (10, 3));
            screen.place(Position::new(3, 1), Arc::new(block(1)));
            if !complete {
                screen.set_str((4, 2), "x", Style::new());
            }
            let out = output(&mut screen);
            let expected = if complete {
                format!("{OSC}\r\x1b[4C")
            } else {
                "\x1b[C".to_owned()
            };
            assert!(out.contains(&expected), "complete {complete}: {out:?}");
            assert_eq!(out.contains("\x1b]66;"), complete, "{out:?}");
        }
    }

    #[test]
    fn draws_at_the_right_margin_without_wrap() {
        let text = Arc::new(SizedText::new(1, "x", TextSizing::default()).unwrap());
        let mut screen = Screen::new(Vec::new(), (10, 1));
        screen.place(Position::new(9, 0), text);
        let out = output(&mut screen);
        // CUF stops at the last column, so a count past it leaves the
        // cursor there without a pending wrap.
        assert!(
            out.contains("\x1b]66;s=1:w=1:n=0:d=0:v=0:h=0;x\x1b\\\r\x1b[10C"),
            "{out:?}"
        );
    }

    #[test]
    fn erases_the_old_block_before_a_move() {
        let text = Arc::new(Marked(block(1)));
        let mut screen = Screen::new(Vec::new(), (10, 3));
        screen.place(Position::new(0, 0), text.clone());
        output(&mut screen);

        screen.clear();
        screen.place(Position::new(5, 1), text);
        let out = output(&mut screen);
        let erase = out.find("<clear>\x1b[X</clear>").expect(&out);
        let draw = out.find(&format!("{OSC}\r\x1b[6C")).expect(&out);
        assert!(erase < draw, "{out:?}");
    }

    #[test]
    fn writes_no_erase_away_from_its_origin() {
        let mut screen = Screen::new(Vec::new(), (8, 3));
        screen.place(Position::new(0, 1), Arc::new(Marked(block(1))));
        output(&mut screen);

        // The shrink removes the row of the block's top-left cell.
        screen.resize_height(1);
        let out = output(&mut screen);
        assert!(out.contains("<clear></clear>"), "{out:?}");
    }
}
