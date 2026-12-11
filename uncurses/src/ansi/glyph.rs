//! Glyph Protocol: application-defined vector glyphs over APC.
//!
//! ## Category
//!
//! This module writes the four Glyph Protocol requests: support detection
//! (`s`), coverage queries (`q`), registration (`r`), and clearing (`c`).
//! Replies arrive as [`Event::Glyph`](crate::event::Event::Glyph).
//!
//! ## APC format
//!
//! Every message is an APC string whose body starts with `25a1;`:
//!
//! ```text
//! ESC _ 25a1 ; <verb> [ ; key=value ]* [ ; <payload> ] ESC \
//! ```
//!
//! A registration carries its payload in the last field. Binary formats are
//! base64; `vg` is printable ASCII text.
//!
//! ## Support detection
//!
//! Send [`REQUEST_GLYPH_SUPPORT`] followed by Primary DA. A supporting
//! terminal answers `s` before the Primary DA reply. Send `q`, `r`, and `c`
//! only after a support reply. The `uncurses-glyph` crate provides a `Probe`
//! and a `Capabilities` record for a composed capability batch.
//!
//! ## Registration block
//!
//! Registrations target [`GLYPH_BLOCK`], `U+100000` through `U+1003FF`.
//! A registered codepoint is an ordinary character: print it in a cell
//! like any other text. A terminal can bind the glyph to text printed after
//! the registration, or apply it to text already on screen. To change what
//! is shown, register again and print the codepoint again.
//!
//! See the [protocol specification](https://github.com/raphamorim/rio/blob/main/specs/glyph-protocol.md).

use std::io::{self, Write};
use std::ops::RangeInclusive;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// The codepoints that accept registrations: `U+100000` through `U+1003FF`.
pub const GLYPH_BLOCK: RangeInclusive<char> = '\u{100000}'..='\u{1003FF}';

/// The largest payload a terminal accepts, in bytes: decoded for the binary
/// formats, as sent for `vg`.
pub const MAX_GLYPH_PAYLOAD: usize = 32 * 1024;

/// Request supported payload formats and capabilities:
/// `ESC _ 25a1;s ESC \`.
///
/// A supporting terminal replies with
/// [`GlyphReply::Support`](crate::event::GlyphReply::Support).
pub const REQUEST_GLYPH_SUPPORT: &[u8] = b"\x1b_25a1;s\x1b\\";

/// A glyph payload, in one of the protocol's formats.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GlyphPayload<'a> {
    /// `fmt=vg`: SVG path layers as text.
    ///
    /// `layers` is one to 128 `|`-separated layers, such as
    /// `fill=nonzero,fg:M2 2H22V22H2Z`. It must be printable ASCII.
    Vg {
        /// The viewBox: `x`, `y`, width, and height. The y axis points down.
        view_box: [f32; 4],
        /// The layer text, sent unchanged.
        layers: &'a str,
    },
    /// `fmt=glyf`: an OpenType simple-glyph record, without hinting.
    Glyf(&'a [u8]),
    /// `fmt=colrv0`: a `COLR` v0 and `CPAL` container.
    ColrV0(&'a [u8]),
    /// `fmt=colrv1`: a `COLR` v1 container.
    ColrV1(&'a [u8]),
}

impl GlyphPayload<'_> {
    /// The format name on the wire, as listed in a support reply.
    pub const fn format(&self) -> &'static str {
        match self {
            Self::Vg { .. } => "vg",
            Self::Glyf(_) => "glyf",
            Self::ColrV0(_) => "colrv0",
            Self::ColrV1(_) => "colrv1",
        }
    }
}

/// Which replies a registration or clear request asks for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum GlyphReplies {
    /// Reply to success and failure (`reply=1`, the protocol default).
    #[default]
    All,
    /// Reply to failure only (`reply=2`).
    Failures,
    /// Send no reply (`reply=0`).
    Silent,
}

impl GlyphReplies {
    fn param(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Failures => Some("2"),
            Self::Silent => Some("0"),
        }
    }
}

/// A registration request for one codepoint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlyphRegistration<'a> {
    /// The target codepoint. Terminals accept codepoints in [`GLYPH_BLOCK`].
    pub codepoint: char,
    /// The glyph payload and its format.
    pub payload: GlyphPayload<'a>,
    /// Which replies to request.
    pub replies: GlyphReplies,
    /// Placement keys, such as `("width", "2")`, `("fit", "cover")`, or
    /// `("align", "center,baseline")`, written in order.
    ///
    /// Keys are lowercase ASCII letters. Values are printable ASCII without
    /// `;`. The writer sets `cp`, `fmt`, `vb`, and `reply` itself.
    pub options: &'a [(&'a str, &'a str)],
}

impl<'a> GlyphRegistration<'a> {
    /// Create a registration that requests every reply and sets no
    /// placement keys.
    pub const fn new(codepoint: char, payload: GlyphPayload<'a>) -> Self {
        Self {
            codepoint,
            payload,
            replies: GlyphReplies::All,
            options: &[],
        }
    }
}

/// Write a registration request.
///
/// Binary payloads are base64-encoded. The writer checks the framing before
/// any output: `vg` text and option values must be printable ASCII without
/// `;`, option keys must be lowercase ASCII letters other than the keys the
/// writer sets, and the payload must fit [`MAX_GLYPH_PAYLOAD`]. The terminal
/// checks the codepoint and the payload content, and replies with a reason.
pub fn write_glyph_register<W: Write>(
    w: &mut W,
    registration: &GlyphRegistration<'_>,
) -> io::Result<()> {
    let payload = match registration.payload {
        GlyphPayload::Vg { layers, .. } => {
            check_text(layers, "vg layers")?;
            layers.as_bytes()
        }
        GlyphPayload::Glyf(bytes) | GlyphPayload::ColrV0(bytes) | GlyphPayload::ColrV1(bytes) => {
            bytes
        }
    };
    if payload.len() > MAX_GLYPH_PAYLOAD {
        return Err(invalid("glyph payload exceeds 32 KiB"));
    }
    if let GlyphPayload::Vg { view_box, .. } = registration.payload
        && !view_box.iter().all(|v| v.is_finite())
    {
        return Err(invalid("glyph view box must be finite"));
    }
    for &(key, value) in registration.options {
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_lowercase())
            || matches!(key, "cp" | "fmt" | "vb" | "reply")
        {
            return Err(invalid("invalid glyph option key"));
        }
        check_text(value, "glyph option value")?;
    }

    let mut sequence = format!(
        "\x1b_25a1;r;cp={:x};fmt={}",
        u32::from(registration.codepoint),
        registration.payload.format()
    );
    if let GlyphPayload::Vg {
        view_box: [x, y, width, height],
        ..
    } = registration.payload
    {
        sequence.push_str(&format!(";vb={x},{y},{width},{height}"));
    }
    if let Some(reply) = registration.replies.param() {
        sequence.push_str(";reply=");
        sequence.push_str(reply);
    }
    for &(key, value) in registration.options {
        sequence.push_str(&format!(";{key}={value}"));
    }
    sequence.push(';');
    match registration.payload {
        GlyphPayload::Vg { layers, .. } => sequence.push_str(layers),
        _ => STANDARD.encode_string(payload, &mut sequence),
    }
    sequence.push_str("\x1b\\");
    w.write_all(sequence.as_bytes())
}

/// Write a coverage query for one codepoint: `ESC _ 25a1;q;cp=<hex> ESC \`.
///
/// Any Unicode scalar value is valid, inside or outside [`GLYPH_BLOCK`].
pub fn write_glyph_query<W: Write>(w: &mut W, codepoint: char) -> io::Result<()> {
    write!(w, "\x1b_25a1;q;cp={:x}\x1b\\", u32::from(codepoint))
}

/// Write a coverage query for one grapheme cluster:
/// `ESC _ 25a1;q;grapheme=<hex>,<hex>,... ESC \`.
///
/// Send this only when the support reply lists the `grapheme` capability.
/// The terminal answers for exactly these scalar values. The writer returns
/// [`io::ErrorKind::InvalidInput`] for counts outside 1 to 32, before any output.
pub fn write_glyph_query_grapheme<W: Write>(w: &mut W, cluster: &str) -> io::Result<()> {
    if !(1..=32).contains(&cluster.chars().count()) {
        return Err(invalid("glyph query requires one to 32 scalar values"));
    }
    let mut sequence = String::from("\x1b_25a1;q;grapheme=");
    for (i, ch) in cluster.chars().enumerate() {
        if i > 0 {
            sequence.push(',');
        }
        sequence.push_str(&format!("{:x}", u32::from(ch)));
    }
    sequence.push_str("\x1b\\");
    w.write_all(sequence.as_bytes())
}

/// Write a clear request: `ESC _ 25a1;c[;cp=<hex>][;reply=<n>] ESC \`.
///
/// `None` clears every registration in the session.
pub fn write_glyph_clear<W: Write>(
    w: &mut W,
    codepoint: Option<char>,
    replies: GlyphReplies,
) -> io::Result<()> {
    w.write_all(b"\x1b_25a1;c")?;
    if let Some(codepoint) = codepoint {
        write!(w, ";cp={:x}", u32::from(codepoint))?;
    }
    if let Some(reply) = replies.param() {
        write!(w, ";reply={reply}")?;
    }
    w.write_all(b"\x1b\\")
}

fn check_text(text: &str, what: &str) -> io::Result<()> {
    if text
        .bytes()
        .all(|b| (0x20..=0x7e).contains(&b) && b != b';')
    {
        Ok(())
    } else {
        Err(invalid(&format!(
            "{what} must be printable ASCII without ';'"
        )))
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_owned())
}

/// Append the bytes written by [`write_glyph_register`] to `buf`.
///
/// Returns `InvalidInput` before appending when the registration is invalid.
#[inline]
pub fn push_glyph_register(
    buf: &mut Vec<u8>,
    registration: &GlyphRegistration<'_>,
) -> io::Result<()> {
    write_glyph_register(buf, registration)
}

/// Append the bytes written by [`write_glyph_query`] to `buf`.
#[inline]
pub fn push_glyph_query(buf: &mut Vec<u8>, codepoint: char) {
    write_glyph_query(buf, codepoint).expect("writing to a Vec cannot fail");
}

/// Append the bytes written by [`write_glyph_query_grapheme`] to `buf`.
///
/// Returns `InvalidInput` before appending when `cluster` has an invalid length.
#[inline]
pub fn push_glyph_query_grapheme(buf: &mut Vec<u8>, cluster: &str) -> io::Result<()> {
    write_glyph_query_grapheme(buf, cluster)
}

/// Append the bytes written by [`write_glyph_clear`] to `buf`.
#[inline]
pub fn push_glyph_clear(buf: &mut Vec<u8>, codepoint: Option<char>, replies: GlyphReplies) {
    write_glyph_clear(buf, codepoint, replies).expect("writing to a Vec cannot fail");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_validated_writers_match_and_preserve_invalid_output() {
        let registration = GlyphRegistration::new('\u{100000}', GlyphPayload::Glyf(b"glyph"));
        let mut pushed = b"prefix".to_vec();
        let mut written = pushed.clone();
        push_glyph_register(&mut pushed, &registration).unwrap();
        write_glyph_register(&mut written, &registration).unwrap();
        assert_eq!(pushed, written);

        pushed.clear();
        written.clear();
        push_glyph_query_grapheme(&mut pushed, "a\u{301}").unwrap();
        write_glyph_query_grapheme(&mut written, "a\u{301}").unwrap();
        assert_eq!(pushed, written);

        pushed = b"prefix".to_vec();
        assert!(push_glyph_query_grapheme(&mut pushed, "").is_err());
        assert_eq!(pushed, b"prefix");

        let invalid = GlyphRegistration {
            payload: GlyphPayload::Vg {
                view_box: [f32::NAN, 0.0, 1.0, 1.0],
                layers: "M0 0",
            },
            ..GlyphRegistration::new(
                '\u{100000}',
                GlyphPayload::Vg {
                    view_box: [0.0, 0.0, 1.0, 1.0],
                    layers: "M0 0",
                },
            )
        };
        pushed = b"prefix".to_vec();
        assert!(push_glyph_register(&mut pushed, &invalid).is_err());
        assert_eq!(pushed, b"prefix");
    }

    fn written(f: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> String {
        let mut buf = Vec::new();
        f(&mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn register_writes_keys_then_payload_last() {
        let vg = GlyphRegistration {
            replies: GlyphReplies::Failures,
            options: &[("fit", "cover"), ("align", "start,end")],
            ..GlyphRegistration::new(
                '\u{100000}',
                GlyphPayload::Vg {
                    view_box: [0.0, 0.0, 24.0, 1.5],
                    layers: "fill=nonzero,fg:M0 0H24V1.5Z",
                },
            )
        };
        assert_eq!(
            written(|w| write_glyph_register(w, &vg)),
            "\x1b_25a1;r;cp=100000;fmt=vg;vb=0,0,24,1.5;reply=2;fit=cover;align=start,end;\
             fill=nonzero,fg:M0 0H24V1.5Z\x1b\\"
        );

        let glyf = GlyphRegistration::new('\u{1003ff}', GlyphPayload::Glyf(&[0xff, 0x00]));
        assert_eq!(
            written(|w| write_glyph_register(w, &glyf)),
            "\x1b_25a1;r;cp=1003ff;fmt=glyf;/wA=\x1b\\"
        );
    }

    #[test]
    fn register_rejects_input_that_breaks_framing() {
        let vg = |layers| GlyphPayload::Vg {
            view_box: [0.0, 0.0, 1.0, 1.0],
            layers,
        };
        let big = vec![0; MAX_GLYPH_PAYLOAD + 1];
        let cases = [
            GlyphRegistration::new('\u{100000}', vg("fill=nonzero,fg:M0 0;")),
            GlyphRegistration::new('\u{100000}', vg("fill=nonzero,fg:M0 0\x1b\\")),
            GlyphRegistration::new('\u{100000}', GlyphPayload::ColrV1(&big)),
            GlyphRegistration::new(
                '\u{100000}',
                GlyphPayload::Vg {
                    view_box: [0.0, 0.0, f32::NAN, 1.0],
                    layers: "",
                },
            ),
            GlyphRegistration {
                options: &[("reply", "1")],
                ..GlyphRegistration::new('\u{100000}', GlyphPayload::Glyf(&[]))
            },
            GlyphRegistration {
                options: &[("width", "2;x")],
                ..GlyphRegistration::new('\u{100000}', GlyphPayload::Glyf(&[]))
            },
        ];
        for case in cases {
            let mut buf = Vec::new();
            let err = write_glyph_register(&mut buf, &case).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{case:?}");
            assert!(buf.is_empty());
        }
    }

    #[test]
    fn query_and_clear_requests() {
        assert_eq!(
            written(|w| write_glyph_query(w, '\u{e0a0}')),
            "\x1b_25a1;q;cp=e0a0\x1b\\"
        );
        assert_eq!(
            written(|w| write_glyph_query_grapheme(w, "👨\u{200d}👩")),
            "\x1b_25a1;q;grapheme=1f468,200d,1f469\x1b\\"
        );
        assert_eq!(
            written(|w| write_glyph_clear(w, None, GlyphReplies::All)),
            "\x1b_25a1;c\x1b\\"
        );
        assert_eq!(
            written(|w| write_glyph_clear(w, Some('\u{100001}'), GlyphReplies::Silent)),
            "\x1b_25a1;c;cp=100001;reply=0\x1b\\"
        );
    }

    #[test]
    fn grapheme_query_checks_scalar_count_before_output() {
        let cluster = "\u{1f600}".repeat(32);
        assert_eq!(
            written(|w| write_glyph_query_grapheme(w, &cluster)),
            format!("\x1b_25a1;q;grapheme={}1f600\x1b\\", "1f600,".repeat(31))
        );
        for cluster in ["".to_owned(), "a".repeat(33)] {
            let mut out = Vec::new();
            let error = write_glyph_query_grapheme(&mut out, &cluster).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(out.is_empty());
        }
    }
}
