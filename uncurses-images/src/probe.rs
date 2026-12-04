use std::io::{self, Write};

use uncurses::ansi::ctrl::{REQUEST_PRIMARY_DA, REQUEST_XTVERSION};
use uncurses::ansi::passthrough::write_tmux_passthrough;
use uncurses::ansi::winop::{
    REQUEST_CELL_PIXEL_SIZE, REQUEST_WINDOW_PIXEL_SIZE, op, write_window_op,
};
use uncurses::color::Profile;
use uncurses::event::Event;
use uncurses::layout::Size;
use uncurses::terminal::{Env, Winsize, is_apple_terminal};

use crate::options::DEFAULT_CELL_PIXELS;

/// The Kitty graphics query. Its image id identifies the reply.
const KITTY_QUERY: &[u8] = b"\x1b_Ga=q,i=31,s=1,v=1,t=d,f=24;AAAA\x1b\\";
const KITTY_QUERY_ID: &str = "31";
const KITTY_PLACEHOLDER_QUERY: &[u8] = b"\x1b_Ga=q,i=32,e=T,U=1;AAAA\x1b\\";
const KITTY_PLACEHOLDER_QUERY_ID: &str = "32";

/// Selected image queries.
///
/// [`new`](Self::new) captures the environment and the window size, and selects
/// [`kitty_graphics`](Self::kitty_graphics) and
/// [`cell_pixels`](Self::cell_pixels).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// Send a Kitty graphics query, except in Apple Terminal and GNU Screen.
    ///
    /// In tmux, the query passes through to the outer terminal. Enable
    /// `allow-passthrough` in tmux. GNU Screen uses symbol output.
    pub kitty_graphics: bool,
    /// Send a Kitty feature query for Unicode placeholder support.
    pub kitty_placeholders: bool,
    /// Request the cell size, and the window size in pixels and in cells.
    pub cell_pixels: bool,
    apple_terminal: bool,
    tmux: bool,
    screen: bool,
    legacy_placeholders: bool,
    size: Winsize,
}

impl Probe {
    /// Select both queries and capture the terminal facts from `env`.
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
        let tmux = set("TMUX") || term.starts_with("tmux");
        let screen = !tmux && (set("STY") || term.starts_with("screen"));
        let term_program = env.get("TERM_PROGRAM").unwrap_or_default();
        let legacy_placeholders = !screen
            && (matches!(term.as_str(), "xterm-ghostty" | "xterm-rio" | "rio")
                || ["Ghostty", "Rio"]
                    .iter()
                    .any(|name| term_program.eq_ignore_ascii_case(name)));
        Self {
            kitty_graphics: true,
            kitty_placeholders: true,
            cell_pixels: true,
            apple_terminal: is_apple_terminal(env),
            tmux,
            screen,
            legacy_placeholders,
            size,
        }
    }

    /// Write the selected queries and return capabilities with the initial cell size estimate.
    ///
    /// The order is the Kitty graphics queries and terminal version request,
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
        if self.kitty_graphics && !self.apple_terminal && !self.screen {
            if self.tmux {
                write_tmux_passthrough(writer, KITTY_QUERY)?;
                if self.kitty_placeholders {
                    write_tmux_passthrough(writer, KITTY_PLACEHOLDER_QUERY)?;
                }
                write_tmux_passthrough(writer, REQUEST_XTVERSION)?;
            } else {
                writer.write_all(KITTY_QUERY)?;
                if self.kitty_placeholders {
                    writer.write_all(KITTY_PLACEHOLDER_QUERY)?;
                }
                writer.write_all(REQUEST_XTVERSION)?;
            }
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
            tmux: self.tmux,
            legacy_placeholders: self.legacy_placeholders,
            allow_kitty_version: !self.screen && !self.apple_terminal,
            ..Capabilities::default()
        };
        caps.record(&Event::Resize(self.size));
        Ok(caps)
    }
}

/// An image output selected from terminal capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Protocol {
    /// Kitty Unicode placeholder cells.
    KittyPlaceholders,
    /// Text symbol cells.
    Symbols,
}

/// Image support from terminal replies.
///
/// No reply means that support is unknown. The application owns query
/// completion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    kitty_graphics: bool,
    kitty_placeholders: Option<bool>,
    legacy_placeholders: bool,
    allow_kitty_version: bool,
    cell_pixels: Option<Size>,
    window_pixels: Option<Size>,
    window_cells: Option<Size>,
    winsize: Option<Winsize>,
    tmux: bool,
}

impl Capabilities {
    /// Record a reply, including updates after the query deadline.
    ///
    /// An `OK` reply to the Kitty graphics query confirms Kitty graphics. A
    /// nonzero cell size report replaces the cell size. Window size replies
    /// and [`Event::Resize`] update the window size in pixels and in cells.
    /// Other events leave this record unchanged.
    pub fn record(&mut self, event: &Event) {
        match event {
            Event::KittyGraphics { options, payload }
                if payload == b"OK"
                    && options
                        .iter()
                        .any(|(key, value)| key == "i" && value == KITTY_QUERY_ID) =>
            {
                self.kitty_graphics = true;
            }
            Event::KittyGraphics { options, payload }
                if options
                    .iter()
                    .any(|(key, value)| key == "i" && value == KITTY_PLACEHOLDER_QUERY_ID)
                    && options
                        .iter()
                        .any(|(key, value)| key == "e" && value == "T") =>
            {
                self.kitty_placeholders = Some(
                    payload == b"OK"
                        && options
                            .iter()
                            .any(|(key, value)| key == "U" && value == "1"),
                );
            }
            Event::TerminalName(name) if self.allow_kitty_version => {
                if let Some(supported) = Self::kitty_placeholder_version(name) {
                    self.legacy_placeholders = supported;
                }
            }
            Event::CellPixelSize(size) => self.cell_pixels = nonzero(*size).or(self.cell_pixels),
            Event::WindowPixelSize(size) => self.window_pixels = nonzero(*size),
            Event::WindowCellSize(size) => self.window_cells = nonzero(*size),
            Event::Resize(size) => {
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

    /// Select an image output for the screen's color profile.
    ///
    /// Kitty placeholders need confirmed graphics and placeholder support,
    /// plus true color. Symbols are selected otherwise.
    /// Known terminal identities and Kitty versions support placeholders
    /// without a feature reply.
    pub fn protocol(&self, profile: Profile) -> Protocol {
        if self.kitty_graphics
            && self.kitty_placeholders.unwrap_or(self.legacy_placeholders)
            && profile == Profile::TrueColor
        {
            Protocol::KittyPlaceholders
        } else {
            Protocol::Symbols
        }
    }

    fn kitty_placeholder_version(name: &str) -> Option<bool> {
        let version = name.strip_prefix("kitty(")?.strip_suffix(')')?;
        let mut parts = version.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = parts.next()?.parse::<u32>().ok()?;
        Some((major, minor) >= (0, 28))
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

    /// Whether the probe ran inside tmux.
    pub fn tmux(&self) -> bool {
        self.tmux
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
        assert_eq!(
            written(&[], false),
            [
                &kitty[..],
                KITTY_PLACEHOLDER_QUERY,
                REQUEST_XTVERSION,
                &cell
            ]
            .concat()
        );
        assert_eq!(
            written(&[], true),
            [
                &kitty[..],
                KITTY_PLACEHOLDER_QUERY,
                REQUEST_XTVERSION,
                &cell,
                REQUEST_PRIMARY_DA
            ]
            .concat()
        );
        for env in [
            [("TERM_PROGRAM", "Apple_Terminal")],
            [("STY", "1.pts")],
            [("TERM", "screen-256color")],
        ] {
            assert_eq!(written(&env, false), cell, "{env:?}");
        }
        let tmux = [
            &b"\x1bPtmux;\x1b\x1b_Ga=q,i=31,s=1,v=1,t=d,f=24;AAAA\x1b\x1b\\\x1b\\"[..],
            &b"\x1bPtmux;\x1b\x1b_Ga=q,i=32,e=T,U=1;AAAA\x1b\x1b\\\x1b\\"[..],
            &b"\x1bPtmux;\x1b\x1b[>q\x1b\\"[..],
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
        probe.kitty_placeholders = false;
        writer.bytes.clear();
        probe.query_capabilities(&mut writer, false).unwrap();
        assert_eq!(writer.bytes, [KITTY_QUERY, REQUEST_XTVERSION].concat());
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
        assert!(caps.tmux());
        let reply = |id: &str, payload: &[u8]| Event::KittyGraphics {
            options: vec![("i".into(), id.into())],
            payload: payload.to_vec(),
        };
        caps.record(&reply("7", b"OK"));
        caps.record(&reply("31", b"EINVAL:unsupported format"));
        caps.record(&Event::CellPixelSize(Size::new(0, 16)));
        assert!(!caps.kitty_graphics());
        assert_eq!(caps.protocol(Profile::TrueColor), Protocol::Symbols);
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

        caps.record(&reply("31", b"OK"));
        assert_eq!(caps.protocol(Profile::TrueColor), Protocol::Symbols);
        caps.record(&Event::KittyGraphics {
            options: vec![
                ("i".into(), KITTY_PLACEHOLDER_QUERY_ID.into()),
                ("e".into(), "T".into()),
                ("U".into(), "1".into()),
            ],
            payload: b"OK".to_vec(),
        });
        caps.record(&Event::CellPixelSize(Size::new(8, 16)));
        caps.record(&Event::CellPixelSize(Size::new(10, 20)));
        assert!(caps.kitty_graphics());
        assert_eq!(
            caps.protocol(Profile::TrueColor),
            Protocol::KittyPlaceholders
        );
        assert_eq!(caps.cell_pixels(), Size::new(10, 20));
    }

    #[test]
    fn protocol_uses_a_confirmed_kitty_reply_and_true_color() {
        let mut caps = Capabilities::default();
        assert_eq!(caps.protocol(Profile::TrueColor), Protocol::Symbols);
        assert_eq!(caps.cell_pixels(), Size::new(8, 16));

        caps.record(&Event::KittyGraphics {
            options: vec![("i".into(), KITTY_QUERY_ID.into())],
            payload: b"OK".to_vec(),
        });
        assert_eq!(caps.protocol(Profile::TrueColor), Protocol::Symbols);
        caps.record(&Event::KittyGraphics {
            options: vec![
                ("i".into(), KITTY_PLACEHOLDER_QUERY_ID.into()),
                ("e".into(), "T".into()),
            ],
            payload: b"OK".to_vec(),
        });
        assert_eq!(caps.protocol(Profile::TrueColor), Protocol::Symbols);
        caps.record(&Event::KittyGraphics {
            options: vec![
                ("i".into(), KITTY_PLACEHOLDER_QUERY_ID.into()),
                ("e".into(), "T".into()),
                ("U".into(), "1".into()),
            ],
            payload: b"OK".to_vec(),
        });
        assert_eq!(
            caps.protocol(Profile::TrueColor),
            Protocol::KittyPlaceholders
        );
        for profile in [
            Profile::Disabled,
            Profile::Ascii,
            Profile::Ansi,
            Profile::Ansi256,
        ] {
            assert_eq!(caps.protocol(profile), Protocol::Symbols);
        }
    }

    #[test]
    fn kitty_version_controls_legacy_placeholder_support() {
        let env = EnvList::from_pairs([("TERM", "xterm-kitty")]);
        let probe = Probe::new(&env, Winsize::default());
        let mut caps = probe.query_capabilities(&mut Vec::new(), false).unwrap();
        caps.record(&Event::KittyGraphics {
            options: vec![("i".into(), KITTY_QUERY_ID.into())],
            payload: b"OK".to_vec(),
        });
        assert_eq!(caps.protocol(Profile::TrueColor), Protocol::Symbols);
        caps.record(&Event::TerminalName("kitty(0.27.1)".into()));
        assert_eq!(caps.protocol(Profile::TrueColor), Protocol::Symbols);
        caps.record(&Event::TerminalName("kitty(0.28.0)".into()));
        assert_eq!(
            caps.protocol(Profile::TrueColor),
            Protocol::KittyPlaceholders
        );
        caps.record(&Event::KittyGraphics {
            options: vec![("i".into(), KITTY_PLACEHOLDER_QUERY_ID.into())],
            payload: b"OK".to_vec(),
        });
        assert_eq!(
            caps.protocol(Profile::TrueColor),
            Protocol::KittyPlaceholders
        );
        caps.record(&Event::KittyGraphics {
            options: vec![
                ("i".into(), KITTY_PLACEHOLDER_QUERY_ID.into()),
                ("e".into(), "T".into()),
            ],
            payload: b"OK".to_vec(),
        });
        assert_eq!(caps.protocol(Profile::TrueColor), Protocol::Symbols);
        caps.record(&Event::TerminalName("kitty(0.49.2)".into()));
        assert_eq!(caps.protocol(Profile::TrueColor), Protocol::Symbols);

        for (key, value) in [("TERM", "xterm-ghostty"), ("TERM_PROGRAM", "Rio")] {
            let env = EnvList::from_pairs([(key, value)]);
            let probe = Probe::new(&env, Winsize::default());
            let mut caps = probe.query_capabilities(&mut Vec::new(), false).unwrap();
            caps.record(&Event::KittyGraphics {
                options: vec![("i".into(), KITTY_QUERY_ID.into())],
                payload: b"OK".to_vec(),
            });
            assert_eq!(
                caps.protocol(Profile::TrueColor),
                Protocol::KittyPlaceholders
            );
        }

        let env = EnvList::from_pairs([("TERM", "screen-256color"), ("TERM_PROGRAM", "kitty")]);
        let probe = Probe::new(&env, Winsize::default());
        let mut caps = probe.query_capabilities(&mut Vec::new(), false).unwrap();
        caps.record(&Event::KittyGraphics {
            options: vec![("i".into(), KITTY_QUERY_ID.into())],
            payload: b"OK".to_vec(),
        });
        assert_eq!(caps.protocol(Profile::TrueColor), Protocol::Symbols);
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
        assert_eq!(caps.cell_pixels(), Size::new(9, 18));
    }
}
