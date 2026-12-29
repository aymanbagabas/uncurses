use std::io::{self, Write};

use uncurses::ansi::ctrl::REQUEST_PRIMARY_DA;
use uncurses::ansi::glyph::REQUEST_GLYPH_SUPPORT;
use uncurses::event::{Event, GlyphReply, GlyphSupport};
use uncurses::terminal::{Env, is_apple_terminal};

/// Selected Glyph Protocol queries.
///
/// [`new`](Self::new) captures the environment and selects
/// [`support`](Self::support).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// Request Glyph Protocol support, except in Apple Terminal.
    pub support: bool,
    apple_terminal: bool,
}

impl Probe {
    /// Select support discovery and capture Apple Terminal detection from `env`.
    ///
    /// The probe owns the detection result and does not retain `env`.
    /// Set [`support`](Self::support) to `false` to omit the query.
    pub fn new(env: &dyn Env) -> Self {
        Self {
            support: true,
            apple_terminal: is_apple_terminal(env),
        }
    }

    /// Write selected queries and return an empty capability record.
    ///
    /// Apple Terminal receives no Glyph APC because it mishandles APC strings.
    /// This method does not flush the writer or change the probe.
    ///
    /// To compose domains, send their queries with this method, then end the
    /// batch with [`Probe::query_capabilities_terminated`] on the last probe
    /// and flush. Pass events to each
    /// record. The application detects [`Event::PrimaryDeviceAttributes`] and
    /// sets its own deadline for terminals that do not reply.
    pub fn query_capabilities<W: Write>(&self, writer: &mut W) -> io::Result<Capabilities> {
        if self.support && !self.apple_terminal {
            writer.write_all(REQUEST_GLYPH_SUPPORT)?;
        }
        Ok(Capabilities::default())
    }

    /// Write selected queries and end the batch with a Primary DA request.
    ///
    /// This is [`Probe::query_capabilities`] followed by one Primary DA
    /// request. Call it on the last probe in a batch, or on the only probe.
    pub fn query_capabilities_terminated<W: Write>(
        &self,
        writer: &mut W,
    ) -> io::Result<Capabilities> {
        let caps = self.query_capabilities(writer)?;
        writer.write_all(REQUEST_PRIMARY_DA)?;
        Ok(caps)
    }
}

/// Glyph Protocol support from terminal replies.
///
/// No support reply means support is unknown, not that registration is rejected.
/// The application owns query completion and accepted registration state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    support: Option<GlyphSupport>,
}

impl Capabilities {
    /// Record a support reply, including updates after the query deadline.
    ///
    /// Registration, coverage, clear, and unrelated replies leave this record
    /// unchanged. This method does not track query completion.
    pub fn record(&mut self, event: &Event) {
        if let Event::Glyph(GlyphReply::Support(support)) = event {
            self.support = Some(support.clone());
        }
    }

    /// The latest support reply, or `None` if no reply has arrived.
    pub fn support(&self) -> Option<&GlyphSupport> {
        self.support.as_ref()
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

    #[test]
    fn disabled_selection_writes_only_an_optional_terminator() {
        let mut probe = Probe::new(&EnvList::new());
        probe.support = false;
        let mut writer = Writer::default();
        let caps = probe.query_capabilities(&mut writer).unwrap();
        assert!(writer.bytes.is_empty());
        assert!(caps.support().is_none());
        probe.query_capabilities_terminated(&mut writer).unwrap();
        assert_eq!(writer.bytes, b"\x1b[c");
        assert_eq!(writer.flushes, 0);
    }

    #[test]
    fn selected_query_composes_without_flush_or_config_changes() {
        let probe = Probe::new(&EnvList::new());
        let original = probe.clone();
        let mut writer = Writer::default();
        probe.query_capabilities(&mut writer).unwrap();
        assert_eq!(writer.bytes, b"\x1b_25a1;s\x1b\\");
        writer.bytes.clear();
        let caps = probe.query_capabilities_terminated(&mut writer).unwrap();
        assert_eq!(writer.bytes, b"\x1b_25a1;s\x1b\\\x1b[c");
        assert_eq!(writer.flushes, 0);
        assert!(caps.support().is_none());
        assert_eq!(probe, original);
    }

    #[test]
    fn apple_terminal_exclusion_uses_an_owned_environment_snapshot() {
        let mut env = EnvList::from_pairs([("TERM_PROGRAM", "Apple_Terminal")]);
        let apple = Probe::new(&env);
        env.set("TERM_PROGRAM", "other");
        let other = Probe::new(&env);
        drop(env);

        let mut writer = Writer::default();
        apple.query_capabilities(&mut writer).unwrap();
        assert!(writer.bytes.is_empty());
        apple.query_capabilities_terminated(&mut writer).unwrap();
        assert_eq!(writer.bytes, b"\x1b[c");
        writer.bytes.clear();
        other.query_capabilities(&mut writer).unwrap();
        assert_eq!(writer.bytes, b"\x1b_25a1;s\x1b\\");
        assert_eq!(writer.flushes, 0);
        assert!(apple.support);
    }

    #[test]
    fn record_accepts_support_updates_and_ignores_other_replies() {
        let mut caps = Capabilities::default();
        let unrelated = [
            Event::PrimaryDeviceAttributes(vec![Some(1)]),
            Event::Glyph(GlyphReply::Register {
                codepoint: '\u{100000}',
                status: 0,
                reason: None,
            }),
            Event::Glyph(GlyphReply::Query {
                target: None,
                coverage: None,
                reason: Some("unknown".into()),
            }),
            Event::Glyph(GlyphReply::Clear {
                codepoint: None,
                status: 0,
                reason: None,
            }),
            Event::ProgramStatus(uncurses::event::ProgramStatusCapabilities {
                states: vec!["idle".into()],
                kinds: vec![],
            }),
        ];
        for event in &unrelated {
            caps.record(event);
        }
        assert!(caps.support().is_none());

        let support = GlyphSupport {
            formats: vec!["vg".into(), "future".into()],
            capabilities: vec!["grapheme".into()],
        };
        caps.record(&Event::Glyph(GlyphReply::Support(support.clone())));
        for event in &unrelated {
            caps.record(event);
        }
        assert_eq!(caps.support(), Some(&support));

        let update = GlyphSupport::default();
        caps.record(&Event::Glyph(GlyphReply::Support(update.clone())));
        assert_eq!(caps.support(), Some(&update));
    }
}
