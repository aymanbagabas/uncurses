use std::io::{self, Write};

use uncurses::ansi::ctrl::REQUEST_PRIMARY_DA;
use uncurses::ansi::passthrough::write_tmux_passthrough;
use uncurses::ansi::winop::REQUEST_CELL_PIXEL_SIZE;
use uncurses::event::Event;
use uncurses::layout::Size;
use uncurses::terminal::{Env, is_apple_terminal};

/// The Kitty graphics query. Its image id identifies the reply.
const KITTY_QUERY: &[u8] = b"\x1b_Ga=q,i=31,s=1,v=1,t=d,f=24;AAAA\x1b\\";
const KITTY_QUERY_ID: &str = "31";

/// Selected image queries.
///
/// [`new`](Self::new) captures the environment and selects
/// [`kitty_graphics`](Self::kitty_graphics) and
/// [`cell_pixels`](Self::cell_pixels). The record also reads the terminal
/// name and the Primary DA reply that the core probe requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// Send a Kitty graphics query, except in Apple Terminal.
    ///
    /// In tmux, the query passes through to the outer terminal. Enable
    /// `allow-passthrough` in tmux.
    pub kitty_graphics: bool,
    /// Request the cell size in pixels.
    pub cell_pixels: bool,
    apple_terminal: bool,
    tmux: bool,
    screen: bool,
    term_program: Option<String>,
    term: Option<String>,
}

impl Probe {
    /// Select both queries and capture the terminal facts from `env`.
    ///
    /// The probe owns the values that it reads and does not retain `env`.
    /// Set a field to `false` to omit its query.
    pub fn new(env: &dyn Env) -> Self {
        Self {
            kitty_graphics: true,
            cell_pixels: true,
            apple_terminal: is_apple_terminal(env),
            tmux: env.get("TMUX").is_some_and(|value| !value.is_empty()),
            screen: env.get("STY").is_some_and(|value| !value.is_empty()),
            term_program: env.get("TERM_PROGRAM"),
            term: env.get("TERM"),
        }
    }

    /// Write the selected queries and return an empty capability record.
    ///
    /// The order is the Kitty graphics query, then the cell size request.
    /// Apple Terminal gets no Kitty query because it mishandles APC
    /// strings. If `terminator` is `true`, append one Primary DA request.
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
            if self.tmux {
                write_tmux_passthrough(writer, KITTY_QUERY)?;
            } else {
                writer.write_all(KITTY_QUERY)?;
            }
        }
        if self.cell_pixels {
            writer.write_all(REQUEST_CELL_PIXEL_SIZE)?;
        }
        if terminator {
            writer.write_all(REQUEST_PRIMARY_DA)?;
        }
        Ok(Capabilities {
            tmux: self.tmux,
            screen: self.screen,
            term_program: self.term_program.clone(),
            term: self.term.clone(),
            ..Capabilities::default()
        })
    }
}

/// Image support from terminal replies.
///
/// No reply means that support is unknown. The application owns query
/// completion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    kitty_graphics: bool,
    cell_pixels: Option<Size>,
    pub(crate) terminal_name: Option<String>,
    pub(crate) primary_da: Option<Vec<Option<u32>>>,
    pub(crate) tmux: bool,
    pub(crate) screen: bool,
    pub(crate) term_program: Option<String>,
    pub(crate) term: Option<String>,
}

impl Capabilities {
    /// Record a reply, including updates after the query deadline.
    ///
    /// An `OK` reply to the Kitty graphics query confirms Kitty graphics. A
    /// nonzero cell size report replaces the cell size, so a request after
    /// a resize updates it. The terminal name and Primary DA replies
    /// replace earlier ones. Other events leave this record unchanged.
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
            Event::CellPixelSize(size) if size.width > 0 && size.height > 0 => {
                self.cell_pixels = Some(*size);
            }
            Event::TerminalName(name) => self.terminal_name = Some(name.clone()),
            Event::PrimaryDeviceAttributes(attributes) => {
                self.primary_da = Some(attributes.clone());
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

    /// The latest cell size in pixels, or `None` before a report.
    pub fn cell_pixels(&self) -> Option<Size> {
        self.cell_pixels
    }

    /// Whether the probe ran inside tmux.
    ///
    /// Pass this to [`PlaceholderImages::set_tmux_passthrough`](crate::PlaceholderImages::set_tmux_passthrough).
    pub fn tmux(&self) -> bool {
        self.tmux
    }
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
        let probe = Probe::new(&EnvList::from_pairs(env.iter().copied()));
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
        let cell = REQUEST_CELL_PIXEL_SIZE.to_vec();
        assert_eq!(written(&[], false), [&kitty[..], &cell].concat());
        assert_eq!(
            written(&[], true),
            [&kitty[..], &cell, REQUEST_PRIMARY_DA].concat()
        );
        assert_eq!(written(&[("TERM_PROGRAM", "Apple_Terminal")], false), cell);
        assert_eq!(
            written(&[("TMUX", "session")], false),
            [
                &b"\x1bPtmux;\x1b\x1b_Ga=q,i=31,s=1,v=1,t=d,f=24;AAAA\x1b\x1b\\\x1b\\"[..],
                &cell
            ]
            .concat()
        );
    }

    #[test]
    fn disabled_queries_write_only_an_optional_terminator() {
        let mut probe = Probe::new(&EnvList::new());
        probe.kitty_graphics = false;
        probe.cell_pixels = false;
        let mut writer = Writer::default();
        probe.query_capabilities(&mut writer, false).unwrap();
        assert!(writer.bytes.is_empty());
        probe.query_capabilities(&mut writer, true).unwrap();
        assert_eq!(writer.bytes, REQUEST_PRIMARY_DA);
    }

    #[test]
    fn record_accepts_the_query_reply_and_cell_sizes() {
        let probe = Probe::new(&EnvList::from_pairs([("TMUX", "session")]));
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
        assert_eq!(caps.cell_pixels(), None);

        caps.record(&reply("31", b"OK"));
        caps.record(&Event::CellPixelSize(Size::new(8, 16)));
        caps.record(&Event::CellPixelSize(Size::new(10, 20)));
        assert!(caps.kitty_graphics());
        assert_eq!(caps.cell_pixels(), Some(Size::new(10, 20)));
    }
}
