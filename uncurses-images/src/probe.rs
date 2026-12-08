use std::io::{self, Write};

use uncurses::ansi::ctrl::REQUEST_PRIMARY_DA;
use uncurses::ansi::winop::{
    REQUEST_CELL_PIXEL_SIZE, REQUEST_WINDOW_PIXEL_SIZE, op, write_window_op,
};
use uncurses::event::Event;
use uncurses::layout::Size;
use uncurses::terminal::{Env, Winsize, is_apple_terminal};

use crate::protocols::kitty::Passthrough;

/// The Kitty graphics query. Its image id identifies the reply.
const KITTY_QUERY: &[u8] = b"\x1b_Ga=q,i=31,e=T,U=1\x1b\\";
const KITTY_QUERY_ID: &str = "31";
const DEFAULT_CELL_PIXELS: (u16, u16) = (8, 16);

/// Selected image queries.
///
/// [`new`](Self::new) captures the environment and window size, and selects
/// [`kitty_graphics`](Self::kitty_graphics) and
/// [`cell_pixels`](Self::cell_pixels).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// Send a Kitty graphics query, except in Apple Terminal.
    ///
    /// In tmux and GNU Screen, the query passes through to the outer
    /// terminal. Enable `allow-passthrough` in tmux.
    pub kitty_graphics: bool,
    /// Request the cell size, and the window size in pixels and in cells.
    pub cell_pixels: bool,
    apple_terminal: bool,
    passthrough: Passthrough,
    size: Winsize,
}

impl Probe {
    /// Select both queries and capture terminal facts from `env`.
    ///
    /// `size` is the current window size, such as
    /// `program.get_window_size()?`. The returned [`Capabilities`] start from
    /// it, so a window size in pixels gives the cell size before any reply.
    /// The probe owns the values that it reads and does not retain `env`.
    /// Set a field to `false` to omit its query.
    ///
    /// `TMUX` or a `tmux` `TERM` prefix selects tmux. Otherwise, `STY` or a
    /// `screen` `TERM` prefix selects GNU Screen.
    pub fn new(env: &dyn Env, size: Winsize) -> Self {
        let set = |name| env.get(name).is_some_and(|value| !value.is_empty());
        let term = env.get("TERM").unwrap_or_default();
        let passthrough = if set("TMUX") || term.starts_with("tmux") {
            Passthrough::Tmux
        } else if set("STY") || term.starts_with("screen") {
            Passthrough::Screen
        } else {
            Passthrough::None
        };
        Self {
            kitty_graphics: true,
            cell_pixels: true,
            apple_terminal: is_apple_terminal(env),
            passthrough,
            size,
        }
    }

    /// Write the selected queries and return capabilities with the initial cell size estimate.
    ///
    /// The order is the Kitty graphics query,
    /// then the cell size, window pixel size, and window cell size requests.
    /// Apple Terminal gets no Kitty query because it mishandles APC strings.
    /// If `terminator` is `true`, append one Primary DA request.
    /// This method does not flush the writer or change the probe.
    ///
    /// To compose domains, send their queries with `terminator` set to
    /// `false`, then append one Primary DA request and flush. Pass events to
    /// each record. The application detects
    /// [`Event::PrimaryDeviceAttributes`] and sets its own deadline for
    /// terminals that do not reply.
    pub fn query_capabilities<W: Write>(
        &self,
        writer: &mut W,
        terminator: bool,
    ) -> io::Result<Capabilities> {
        if self.kitty_graphics && !self.apple_terminal {
            writer.write_all(&self.passthrough.wrap(KITTY_QUERY)?)?;
        }
        if self.cell_pixels {
            writer.write_all(REQUEST_CELL_PIXEL_SIZE)?;
            writer.write_all(REQUEST_WINDOW_PIXEL_SIZE)?;
            write_window_op(writer, op::REQUEST_TEXT_AREA_SIZE, &[])?;
        }
        if terminator {
            writer.write_all(REQUEST_PRIMARY_DA)?;
        }
        let mut caps = Capabilities {
            passthrough: self.passthrough,
            ..Capabilities::default()
        };
        caps.record(&Event::Resize(self.size));
        Ok(caps)
    }
}

/// Image support and cell size from terminal replies.
///
/// The application owns query completion. A default record uses an 8-by-16
/// cell-size estimate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    kitty_graphics: bool,
    kitty_placeholders: bool,
    cell_pixels: Option<Size>,
    window_pixels: Option<Size>,
    window_cells: Option<Size>,
    winsize: Option<Winsize>,
    passthrough: Passthrough,
}

impl Capabilities {
    /// Record a reply, including updates after the query deadline.
    ///
    /// A reply to the Kitty feature query confirms Kitty graphics support.
    /// `U=1` confirms Unicode placeholders. A nonzero cell size report replaces
    /// the cell size. [`Event::Resize`] clears the prior cell-size report and
    /// updates the window-size estimate until a new report arrives. Window
    /// size replies also update the window size in pixels and in cells.
    /// Other events leave this record unchanged.
    pub fn record(&mut self, event: &Event) {
        match event {
            Event::KittyGraphics { options, .. }
                if options
                    .iter()
                    .any(|(key, value)| key == "i" && value == KITTY_QUERY_ID) =>
            {
                self.kitty_graphics = true;
                self.kitty_placeholders = options
                    .iter()
                    .any(|(key, value)| key == "U" && value == "1");
            }
            Event::CellPixelSize(size) => self.cell_pixels = nonzero(*size).or(self.cell_pixels),
            Event::WindowPixelSize(size) => self.window_pixels = nonzero(*size),
            Event::WindowCellSize(size) => self.window_cells = nonzero(*size),
            Event::Resize(size) => {
                self.cell_pixels = None;
                self.winsize = Some(*size);
                self.window_pixels = nonzero(Size::new(size.xpixel, size.ypixel));
                self.window_cells = nonzero(Size::new(size.col, size.row));
            }
            _ => {}
        }
    }

    /// Whether a reply confirmed the Kitty graphics protocol.
    ///
    /// `false` means that support is unconfirmed.
    pub fn kitty_graphics(&self) -> bool {
        self.kitty_graphics
    }

    /// Whether a feature query confirmed Kitty Unicode placeholders.
    pub fn kitty_placeholders(&self) -> bool {
        self.kitty_placeholders
    }

    /// The cell size in pixels.
    ///
    /// A cell size report takes priority. Otherwise, window dimensions give
    /// the size, with the latest `Winsize` estimate as a fallback.
    /// When no size is known, this returns 8 by 16 pixels.
    pub fn cell_pixels(&self) -> Size {
        self.cell_pixels
            .or_else(|| {
                let (pixels, cells) = (self.window_pixels?, self.window_cells?);
                Winsize {
                    col: cells.width,
                    row: cells.height,
                    xpixel: pixels.width,
                    ypixel: pixels.height,
                }
                .estimated_cell_pixel_size()
            })
            .or_else(|| self.winsize?.estimated_cell_pixel_size())
            .unwrap_or(DEFAULT_CELL_PIXELS.into())
    }

    /// The multiplexer that Kitty commands pass through.
    pub(crate) fn passthrough(&self) -> Passthrough {
        self.passthrough
    }
}

fn nonzero(size: Size) -> Option<Size> {
    (size.width > 0 && size.height > 0).then_some(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uncurses::terminal::EnvList;

    #[derive(Default)]
    struct Writer {
        bytes: Vec<u8>,
        flushes: usize,
    }

    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    fn written(env: &[(&str, &str)], terminator: bool) -> Vec<u8> {
        let probe = Probe::new(
            &EnvList::from_pairs(env.iter().copied()),
            Winsize::default(),
        );
        let original = probe.clone();
        let mut writer = Writer::default();
        probe.query_capabilities(&mut writer, terminator).unwrap();
        assert_eq!(writer.flushes, 0);
        assert_eq!(probe, original);
        writer.bytes
    }

    #[test]
    fn queries_follow_the_environment() {
        let kitty = KITTY_QUERY.to_vec();
        let cell = b"\x1b[16t\x1b[14t\x1b[18t".to_vec();
        assert_eq!(written(&[], false), [&kitty[..], &cell].concat());
        assert_eq!(
            written(&[], true),
            [&kitty[..], &cell, REQUEST_PRIMARY_DA].concat()
        );
        assert_eq!(written(&[("TERM_PROGRAM", "Apple_Terminal")], false), cell);
        let screen = [
            &b"\x1bP\x1b_Ga=q,i=31,e=T,U=1\x1b\x1b\\\x1bP\\\x1b\\"[..],
            &cell,
        ]
        .concat();
        assert_eq!(written(&[("STY", "1.pts")], false), screen);
        assert_eq!(written(&[("TERM", "screen-256color")], false), screen);
        let tmux = [
            &b"\x1bPtmux;\x1b\x1b_Ga=q,i=31,e=T,U=1\x1b\x1b\\\x1b\\"[..],
            &cell,
        ]
        .concat();
        assert_eq!(written(&[("TMUX", "session")], false), tmux);
        assert_eq!(written(&[("TERM", "tmux-256color")], false), tmux);
        assert_eq!(
            written(&[("TMUX", "session"), ("TERM", "screen-256color")], false),
            tmux
        );
    }

    #[test]
    fn disabled_queries_write_only_an_optional_terminator() {
        let mut probe = Probe::new(&EnvList::new(), Winsize::default());
        probe.kitty_graphics = false;
        probe.cell_pixels = false;
        let mut writer = Writer::default();
        probe.query_capabilities(&mut writer, false).unwrap();
        assert!(writer.bytes.is_empty());
        probe.query_capabilities(&mut writer, true).unwrap();
        assert_eq!(writer.bytes, REQUEST_PRIMARY_DA);

        probe.kitty_graphics = true;
        writer.bytes.clear();
        probe.query_capabilities(&mut writer, false).unwrap();
        assert_eq!(writer.bytes, KITTY_QUERY);
    }

    #[test]
    fn record_accepts_the_query_reply_and_cell_sizes() {
        let size = Winsize {
            col: 80,
            row: 24,
            xpixel: 640,
            ypixel: 480,
        };
        let probe = Probe::new(&EnvList::from_pairs([("TMUX", "session")]), size);
        let mut caps = probe
            .query_capabilities(&mut Writer::default(), false)
            .unwrap();
        assert_eq!(caps.passthrough(), Passthrough::Tmux);
        let reply =
            |id: &str, payload: &[u8], feature: Option<(&str, &str)>| Event::KittyGraphics {
                options: std::iter::once(("i".into(), id.into()))
                    .chain(feature.map(|(key, value)| (key.into(), value.into())))
                    .collect(),
                payload: payload.to_vec(),
            };
        caps.record(&reply("7", b"OK", None));
        caps.record(&reply("31", b"EINVAL:unsupported format", None));
        caps.record(&Event::CellPixelSize(Size::new(0, 16)));
        assert!(caps.kitty_graphics());
        assert!(!caps.kitty_placeholders());
        assert_eq!(caps.cell_pixels(), Size::new(8, 20));

        caps.record(&Event::WindowPixelSize(Size::new(800, 480)));
        assert_eq!(caps.cell_pixels(), Size::new(10, 20));
        caps.record(&Event::WindowCellSize(Size::new(0, 0)));
        assert_eq!(caps.cell_pixels(), Size::new(8, 20));
        caps.record(&Event::Resize(Winsize {
            col: 100,
            row: 30,
            xpixel: 1200,
            ypixel: 720,
        }));
        assert_eq!(caps.cell_pixels(), Size::new(12, 24));
        caps.record(&Event::WindowPixelSize(Size::new(0, 0)));
        assert_eq!(caps.cell_pixels(), Size::new(12, 24));

        caps.record(&reply("31", b"OK", Some(("U", "1"))));
        assert!(caps.kitty_graphics());
        assert!(caps.kitty_placeholders());
        caps.record(&Event::CellPixelSize(Size::new(8, 16)));
        caps.record(&Event::CellPixelSize(Size::new(10, 20)));
        assert!(caps.kitty_graphics());
        assert_eq!(caps.cell_pixels(), Size::new(10, 20));
    }

    #[test]
    fn cell_size_falls_back_to_the_window_size() {
        let mut caps = Capabilities::default();
        caps.record(&Event::WindowPixelSize(Size::new(800, 480)));
        assert_eq!(caps.cell_pixels(), Size::new(8, 16));
        caps.record(&Event::WindowCellSize(Size::new(100, 24)));
        assert_eq!(caps.cell_pixels(), Size::new(8, 20));

        let resize = |col, row, xpixel, ypixel| {
            Event::Resize(Winsize {
                col,
                row,
                xpixel,
                ypixel,
            })
        };
        caps.record(&resize(50, 12, 500, 300));
        assert_eq!(caps.cell_pixels(), Size::new(10, 25));
        caps.record(&resize(40, 10, 0, 0));
        assert_eq!(caps.cell_pixels(), Size::new(8, 16));

        caps.record(&Event::CellPixelSize(Size::new(9, 18)));
        caps.record(&resize(50, 12, 500, 300));
        assert_eq!(caps.cell_pixels(), Size::new(10, 25));
    }

    #[test]
    fn resize_drops_a_stale_cell_size_until_the_new_reply_arrives() {
        let mut caps = Capabilities::default();
        caps.record(&Event::CellPixelSize((8, 16).into()));
        caps.record(&Event::Resize(Winsize {
            col: 80,
            row: 24,
            xpixel: 800,
            ypixel: 480,
        }));
        assert_eq!(caps.cell_pixels(), (10, 20).into());
        caps.record(&Event::CellPixelSize((9, 18).into()));
        assert_eq!(caps.cell_pixels(), (9, 18).into());
    }
}
