use uncurses::ansi::text_sizing::{TextSizing, write_sized_text};
use uncurses::event::Event;
use uncurses::layout::Position;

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

/// Return the bytes that test the terminal for text sizing support.
///
/// The query saves the cursor with DECSC, returns to the start of the
/// cursor row, and requests three cursor position reports: before a
/// two-cell blank, after it, and after a two-by-two blank. Then it erases
/// the four cells and restores the cursor with DECRC. The query replaces
/// a cursor that the application saved earlier with DECSC.
///
/// Send it with the cursor on a blank row that has a blank row below it,
/// such as on a cleared alternate screen, in a window at least five
/// columns wide. The blanks take four columns, and the last report needs
/// the cursor clear of the right margin. The blank text replaces the
/// first four cells of these rows. On the last row, a terminal with
/// scale support scrolls the screen to fit the two-row blank.
///
/// Feed the replies to a [`Detector`]. It decides when the Primary Device
/// Attributes (DA1) reply arrives, so send DA1 after the query. Pass the
/// query as the `extra` bytes of
/// [`Probe::query_capabilities`](uncurses::program::Probe::query_capabilities),
/// which sends DA1 last. Or write the query, then
/// [`REQUEST_PRIMARY_DA`](uncurses::ansi::ctrl::REQUEST_PRIMARY_DA).
///
/// A report on the first row can arrive as a key press for F3 first. See
/// [`Event::CursorPosition`]. Drop key presses until the detector decides.
pub fn query() -> Vec<u8> {
    let mut out = b"\x1b7\r\x1b[6n".to_vec();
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
        write_sized_text(&mut out, " ", sizing).expect("valid sizing");
        out.extend_from_slice(b"\x1b[6n");
    }
    out.extend_from_slice(b"\r\x1b[4X\x1b8");
    out
}

/// Interpret the replies to [`query`].
///
/// Pass each event to [`record`](Self::record) in the order it arrives.
/// The detector keeps the last three cursor position reports. At the next
/// Primary Device Attributes reply, it compares their columns and decides.
/// An earlier cursor report in the same batch, such as the core width
/// probe of [`Probe`](uncurses::program::Probe), comes before these three
/// and does not change the result.
///
/// Send no other cursor position request until the detector decides.
#[derive(Clone, Debug, Default)]
pub struct Detector {
    reports: Vec<Position>,
    support: Option<Support>,
}

impl Detector {
    /// Create a detector that waits for the replies to [`query`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `event`. Return the support level when `event` is the Primary
    /// Device Attributes reply that completes the detection.
    ///
    /// Return `None` for every other event, and for all events after the
    /// detection is complete. The event is only read, so the application
    /// loop still handles it as usual.
    pub fn record(&mut self, event: &Event) -> Option<Support> {
        if self.support.is_some() {
            return None;
        }
        match event {
            Event::CursorPosition { position, .. } => {
                if self.reports.len() == 3 {
                    self.reports.remove(0);
                }
                self.reports.push(*position);
                None
            }
            Event::PrimaryDeviceAttributes(_) => {
                let support = self.decide();
                self.support = Some(support);
                Some(support)
            }
            _ => None,
        }
    }

    /// Return the support level, or `None` before the detection completes.
    ///
    /// A terminal that sends no reply never completes the detection. Bound
    /// the wait, and treat `None` after the deadline as
    /// [`Support::Unsupported`].
    pub fn support(&self) -> Option<Support> {
        self.support
    }

    fn decide(&self) -> Support {
        let [before, wide, scaled] = self.reports[..] else {
            return Support::Unsupported;
        };
        // Each blank moves the cursor two columns on a supporting terminal.
        // A scroll for the two-row blank changes the row, so compare
        // columns only for that report.
        if wide.y != before.y || wide.x != before.x.saturating_add(2) {
            Support::Unsupported
        } else if scaled.x == wide.x.saturating_add(2) {
            Support::Full
        } else {
            Support::WidthOnly
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(x: u16) -> Event {
        Event::CursorPosition {
            position: Position::new(x, 4),
            page: 0,
        }
    }

    #[test]
    fn query_requests_three_reports_and_restores_the_cursor() {
        assert_eq!(
            query(),
            b"\x1b7\r\x1b[6n\
              \x1b]66;s=1:w=2:n=0:d=0:v=0:h=0; \x1b\\\x1b[6n\
              \x1b]66;s=2:w=1:n=0:d=0:v=0:h=0; \x1b\\\x1b[6n\
              \r\x1b[4X\x1b8"
        );
    }

    #[test]
    fn decides_from_the_last_three_reports_at_da1() {
        let da1 = Event::PrimaryDeviceAttributes(vec![Some(62)]);
        for (columns, expected) in [
            (&[0, 2, 4][..], Support::Full),
            (&[0, 2, 3], Support::WidthOnly),
            (&[0, 0, 0], Support::Unsupported),
            (&[0], Support::Unsupported),
            // The core width probe's report comes first in a capability
            // batch, and its column can equal a supporting reply.
            (&[2, 0, 2, 4], Support::Full),
            (&[2, 0, 0, 0], Support::Unsupported),
        ] {
            let mut detector = Detector::new();
            for &x in columns {
                assert_eq!(detector.record(&report(x)), None);
            }
            assert_eq!(detector.support(), None);
            assert_eq!(detector.record(&da1), Some(expected), "{columns:?}");
            assert_eq!(detector.support(), Some(expected));
            // Later replies do not change the result.
            assert_eq!(detector.record(&da1), None);
            assert_eq!(detector.support(), Some(expected));
        }
    }

    #[test]
    fn accepts_a_scroll_for_the_scaled_blank() {
        let mut detector = Detector::new();
        detector.record(&report(0));
        detector.record(&report(2));
        detector.record(&Event::CursorPosition {
            position: Position::new(4, 3),
            page: 0,
        });
        let da1 = Event::PrimaryDeviceAttributes(Vec::new());
        assert_eq!(detector.record(&da1), Some(Support::Full));
    }
}
