//! APC (Application Program Command) decoder.
//!
//! ## Purpose
//!
//! APC sequences carry application-defined string payloads. The decoder parses
//! the framing, recognizes Kitty graphics and Glyph Protocol replies, and
//! preserves unrecognized payloads as [`Event::Unknown`].
//!
//! ## Wire format
//!
//! APC starts with `ESC _` or the 8-bit C1 byte `0x9F`, then a payload, then ST
//! (`ESC \` or `0x9C`). BEL is not a terminator for APC.
//!
//! The decoder reads recognized APC headers with the same parameter parser as
//! CSI and DCS. Kitty graphics uses final `G`. Glyph Protocol uses parameter
//! `25`, final `a`, and the payload prefix `1;`.
//!
//! ## Gotchas
//!
//! Recognized graphics replies are not base64-decoded here; the options are
//! split into key/value strings and the payload bytes are delivered unchanged.
//!
//! A query reply preserves its answer even when its echoed target is malformed.
//! Other replies with invalid hex, unknown verbs, or missing or malformed
//! statuses stay [`Event::Unknown`], so the caller still sees their bytes.
use super::Decoder;
use super::result::ParseResult;
use super::util::{ControlSequence, parse_kitty_options, parse_string};
use crate::event::{Event, GlyphQueryTarget, GlyphReply, GlyphSupport, SequenceKind};

impl Decoder {
    pub(super) fn parse_apc(&self, buf: &[u8]) -> ParseResult {
        parse_string(
            buf,
            SequenceKind::Apc,
            |body| header(body).is_some(),
            recognize,
        )
    }
}

#[derive(Clone, Copy)]
enum ApcProtocol {
    KittyGraphics,
    Glyph,
}

fn header(body: &[u8]) -> Option<(ApcProtocol, &[u8])> {
    let (seq, data) = ControlSequence::parse(body)?;
    if seq.private().is_some() || seq.intermediate().is_some() {
        return None;
    }
    match (seq.final_byte(), seq.params().raw()) {
        (b'G', b"") => Some((ApcProtocol::KittyGraphics, data)),
        (b'a', b"25") => Some((ApcProtocol::Glyph, data.strip_prefix(b"1;")?)),
        _ => None,
    }
}

/// Builtin APC recogniser: the Kitty graphics protocol and Glyph Protocol.
fn recognize(payload: &[u8]) -> Option<Event> {
    let (protocol, rest) = header(payload)?;
    if matches!(protocol, ApcProtocol::Glyph) {
        return recognize_glyph(rest).map(Event::Glyph);
    }
    let (opts_bytes, gpayload) = match rest.iter().position(|&b| b == b';') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, &[][..]),
    };
    Some(Event::KittyGraphics {
        options: parse_kitty_options(opts_bytes),
        payload: gpayload.to_vec(),
    })
}

/// Glyph Protocol reply: `<verb> [; key=value]*`, after the `25a1;` prefix.
fn recognize_glyph(body: &[u8]) -> Option<GlyphReply> {
    let body = std::str::from_utf8(body).ok()?;
    let mut fields = body.split(';');
    let verb = fields.next()?;
    let mut codepoint = None;
    let mut grapheme = None;
    let mut malformed_target = false;
    let mut status = None;
    let mut reason = None;
    let mut formats = None;
    let mut capabilities = None;
    for field in fields {
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        match key {
            "cp" => {
                codepoint = scalar(value);
                malformed_target |= codepoint.is_none();
            }
            "grapheme" => {
                grapheme = value.split(',').map(scalar).collect::<Option<_>>();
                malformed_target |= grapheme.is_none();
            }
            "status" => status = Some(value),
            "reason" => reason = Some(value.to_owned()),
            "fmt" => formats = Some(names(value)),
            "cap" => capabilities = Some(names(value)),
            // Future revisions may add keys; they do not change the reply.
            _ => {}
        }
        if malformed_target && verb != "q" {
            return None;
        }
    }
    Some(match verb {
        "s" => GlyphReply::Support(GlyphSupport {
            formats: formats.unwrap_or_default(),
            capabilities: capabilities.unwrap_or_default(),
        }),
        // An answer carries a status, or a reason when it has no answer.
        "q" if status.is_none() && reason.is_none() => return None,
        "q" => GlyphReply::Query {
            target: match (malformed_target, codepoint, grapheme) {
                (false, Some(cp), None) => Some(GlyphQueryTarget::Codepoint(cp)),
                (false, None, Some(cluster)) => Some(GlyphQueryTarget::Grapheme(cluster)),
                _ => None,
            },
            coverage: status.map(names),
            reason,
        },
        "r" => GlyphReply::Register {
            codepoint: codepoint?,
            status: status_code(status?)?,
            reason,
        },
        "c" => GlyphReply::Clear {
            codepoint,
            status: status_code(status?)?,
            reason,
        },
        _ => return None,
    })
}

fn status_code(value: &str) -> Option<u8> {
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn scalar(hex: &str) -> Option<char> {
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    char::from_u32(u32::from_str_radix(hex, 16).ok()?)
}

/// A comma-separated name list. Clients treat it as a set.
fn names(value: &str) -> Vec<String> {
    value
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}
