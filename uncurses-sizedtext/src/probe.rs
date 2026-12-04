use std::io::{self, Write};

use uncurses::ansi::ctrl::REQUEST_PRIMARY_DA;
use uncurses::ansi::status::REQUEST_CURSOR_POSITION;
use uncurses::ansi::text_sizing::{TextSizing, write_sized_text};
use uncurses::event::Event;
use uncurses::layout::Position;
use uncurses::terminal::Env;

/// The level of text sizing support that a terminal reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Support {
    /// The terminal draws no sized text.
    Unsupported,
    /// The terminal honors explicit widths but not scales.
    WidthOnly,
    /// The terminal honors explicit widths and scales.
    Full,
}

/// Selected text sizing query.
///
/// The query measures support as the
/// [text sizing protocol](https://sw.kovidgoyal.net/kitty/text-sizing-protocol/)
/// recommends. It returns to the start of the cursor row and requests three
/// cursor position reports: before a two-cell blank, after it, and after a
/// two-by-two blank. Then it erases the four cells. The cursor finishes at
/// column zero.
///
/// Select it with the cursor on a blank row that has a blank row below it,
/// such as on a cleared alternate screen, in a window at least five columns
/// wide. The blanks take four columns, and the last report needs the cursor
/// clear of the right margin. On the last row, a terminal with scale support
/// scrolls the screen to fit the two-row blank. The caller invalidates its
/// screen and the tracked cursor before it renders again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// Send the text sizing query.
    pub support: bool,
}

impl Probe {
    /// Select the query.
    ///
    /// The probe reads nothing from `env`. The parameter matches the other
    /// probes, so applications compose them the same way.
    pub fn new(_env: &dyn Env) -> Self {
        Self { support: true }
    }

    /// Write the selected query and return an empty capability record.
    ///
    /// If `terminator` is `true`, append one Primary DA request. This method
    /// does not flush the writer or change the probe.
    ///
    /// To compose domains, send their queries with `terminator` set to
    /// `false`, then append one Primary DA request and flush. Write this
    /// probe after other probes that request cursor reports, and pass only
    /// its three reports to [`Capabilities::record`]. A report on the first
    /// row can arrive as a key press for F3 first. See
    /// [`Event::CursorPosition`].
    pub fn query_capabilities<W: Write>(
        &self,
        writer: &mut W,
        terminator: bool,
    ) -> io::Result<Capabilities> {
        if self.support {
            writer.write_all(b"\r")?;
            writer.write_all(REQUEST_CURSOR_POSITION)?;
            for sizing in [
                TextSizing {
                    width: 2,
                    ..TextSizing::default()
                },
                TextSizing {
                    scale: 2,
                    ..TextSizing::default()
                },
            ] {
                write_sized_text(writer, " ", sizing)?;
                writer.write_all(REQUEST_CURSOR_POSITION)?;
            }
            writer.write_all(b"\r\x1b[4X")?;
        }
        if terminator {
            writer.write_all(REQUEST_PRIMARY_DA)?;
        }
        Ok(Capabilities {
            pending: self.support,
            reports: Vec::new(),
        })
    }
}

/// Text sizing support from cursor position reports.
///
/// The record keeps the first three cursor reports after the query and
/// decides from their columns. Other events leave it unchanged. The
/// application owns query completion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    pending: bool,
    reports: Vec<Position>,
}

impl Capabilities {
    /// Record a reply to the query.
    pub fn record(&mut self, event: &Event) {
        if let Event::CursorPosition { position, .. } = event
            && self.pending
        {
            self.reports.push(*position);
            self.pending = self.reports.len() < 3;
        }
    }

    /// Return the support level, or `None` before all three reports.
    ///
    /// A terminal that sends no reports never decides. Bound the wait with
    /// Primary DA or a deadline, and treat `None` as
    /// [`Support::Unsupported`].
    pub fn support(&self) -> Option<Support> {
        let [before, wide, scaled] = self.reports[..] else {
            return None;
        };
        // Each blank moves the cursor two columns on a supporting terminal.
        // A scroll for the two-row blank changes the row, so compare
        // columns only for that report.
        Some(
            if wide.y != before.y || wide.x != before.x.saturating_add(2) {
                Support::Unsupported
            } else if scaled.x == wide.x.saturating_add(2) {
                Support::Full
            } else {
                Support::WidthOnly
            },
        )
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

    fn report(x: u16, y: u16) -> Event {
        Event::CursorPosition {
            position: Position::new(x, y),
            page: 0,
        }
    }

    #[test]
    fn query_writes_three_reports_and_an_optional_terminator() {
        let mut probe = Probe::new(&EnvList::new());
        let original = probe.clone();
        let mut writer = Writer::default();
        probe.query_capabilities(&mut writer, true).unwrap();
        assert_eq!(
            writer.bytes,
            b"\r\x1b[6n\
              \x1b]66;s=1:w=2:n=0:d=0:v=0:h=0; \x1b\\\x1b[6n\
              \x1b]66;s=2:w=1:n=0:d=0:v=0:h=0; \x1b\\\x1b[6n\
              \r\x1b[4X\x1b[c"
        );
        assert_eq!(writer.flushes, 0);
        assert_eq!(probe, original);

        probe.support = false;
        let mut writer = Writer::default();
        let mut caps = probe.query_capabilities(&mut writer, false).unwrap();
        assert!(writer.bytes.is_empty());
        caps.record(&report(0, 4));
        assert_eq!(caps.support(), None);
    }

    #[test]
    fn decides_from_the_first_three_reports() {
        for (reports, expected) in [
            (&[(0, 4), (2, 4), (4, 4)][..], Some(Support::Full)),
            (&[(0, 4), (2, 4), (3, 4)], Some(Support::WidthOnly)),
            (&[(0, 4), (0, 4), (0, 4)], Some(Support::Unsupported)),
            (&[(0, 4), (2, 5), (4, 5)], Some(Support::Unsupported)),
            // A scroll for the scaled blank moves its report up one row.
            (&[(0, 23), (2, 23), (4, 22)], Some(Support::Full)),
            // A later report does not change the decision.
            (&[(0, 4), (2, 4), (4, 4), (9, 9)], Some(Support::Full)),
            (&[(0, 4), (2, 4)], None),
        ] {
            let probe = Probe::new(&EnvList::new());
            let mut caps = probe
                .query_capabilities(&mut Writer::default(), false)
                .unwrap();
            for &(x, y) in reports {
                caps.record(&report(x, y));
            }
            caps.record(&Event::PrimaryDeviceAttributes(vec![Some(62)]));
            assert_eq!(caps.support(), expected, "{reports:?}");
        }
    }
}
