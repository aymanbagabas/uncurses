//! DEC Special Graphics: the lines and corners of a box, and a few other
//! glyphs, in one byte each.
//!
//! In UTF-8 a border's glyphs take three bytes each. A terminal that draws
//! the DEC Special Graphics set takes them as one: `ESC ) 0` makes the set
//! G1, SO (`\x0e`) brings it in, and SI (`\x0f`) brings G0 back. So once a
//! frame is written, its text goes out again with the glyphs of the set as
//! single bytes wherever the shifts cost fewer bytes than they save.
//!
//! While G1 is in, `_`, the lowercase letters and `` `{|}~ `` draw glyphs
//! of the set, and kitty and tmux draw arrows and a block for `+,-.0`. The
//! rest of ASCII, every control and every escape sequence mean the same in
//! both sets, so a run of borders and the moves between them takes one
//! shift each way. Other text goes out with G0 in. So does what saves or
//! restores the shift with the cursor (DECSC and DECRC), what reads its
//! character in the current set (DECFRA), and what carries text of its own
//! (OSC and DCS strings). A restored cursor may bring back a G1 saved
//! before the frame named it, so G1 is named again after one.
//!
//! A glyph that a mark joins, such as a corner with a combining accent,
//! stays in UTF-8, so no shift splits a cluster. A glyph and the repeat
//! after it take the glyph's copies instead where those are shorter. G1
//! stays named from one frame to the next until something else may have
//! named another set there.

use crate::ansi::c0::{self, Si, So};
use crate::ansi::charset::G1Graphics;
use crate::ansi::emit::Sink;
use crate::ansi::sequence::Control;

/// How the shift treats a stretch of a frame's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The same in either set.
    Same,
    /// Goes out with G0 in.
    Plain,
    /// Goes out with G0 in, and may bring back a G1 saved before.
    Restore,
    /// A glyph of the set, with its byte there.
    Glyph(u8),
    /// A repeat (REP) of what came before it, this many times: the same in
    /// either set, or after a glyph of the set the glyph's copies.
    Repeat(u16),
}

/// The states between stretches: G0 in before G1 is named, G0 in after,
/// and G1 in.
const STATES: usize = 3;
const NAMED: u8 = 1;
const SHIFTED: u8 = 2;

/// The bytes of naming the set, of each shift, and of a glyph of the set.
const DESIGNATE: i64 = <G1Graphics as Control>::BYTES.len() as i64;
const SHIFT_OUT: i64 = <So as Control>::BYTES.len() as i64;
const SHIFT_IN: i64 = <Si as Control>::BYTES.len() as i64;
const GLYPH: i64 = 1;

/// The printable ASCII that every terminal draws as itself while G1 is in.
const SAME: [bool; 128] = {
    let mut same = [false; 128];
    let mut b = 0x20;
    while b < 0x5f {
        same[b] = !matches!(b as u8, b'+' | b',' | b'-' | b'.' | b'0');
        b += 1;
    }
    same
};

/// Reusable space for [`shift`].
#[derive(Debug, Clone, Default)]
pub(crate) struct Shifts {
    /// Each stretch's end and kind.
    stretches: Vec<(u32, Kind)>,
    /// For each stretch, the state before it that reaches each state after
    /// it the cheapest.
    steps: Vec<[u8; STATES]>,
    bytes: Vec<u8>,
}

/// Write the glyphs of DEC Special Graphics in `out[from..]` as one byte
/// each, wherever the shifts that takes cost fewer bytes than it saves.
/// The bytes leave G0 in, as they found it. `named` says whether G1 holds
/// the set as the bytes begin, and is left saying whether it does after.
pub(crate) fn shift(out: &mut Vec<u8>, from: usize, space: &mut Shifts, named: &mut bool) {
    let body = &out[from..];
    // Every glyph of the set starts with one of these bytes, and then with
    // one of the pairs `opens`; text such as a joiner shares only the byte.
    let candidates = body.chunks(32).any(|chunk| {
        chunk
            .iter()
            .fold(false, |any, &b| any | matches!(b, 0xc2 | 0xcf | 0xe2))
    }) && body.windows(2).any(|pair| opens(pair[0], pair[1]));
    if !candidates && !*named {
        return;
    }
    space.stretches.clear();
    let glyphs = scan(body, &mut space.stretches);
    let start = if *named { NAMED } else { 0 };
    let cheapest = glyphs
        .then(|| cheapest(&space.stretches, &mut space.steps, start))
        .flatten();
    let Some(end) = cheapest else {
        // Unchanged, G1 still holds the set unless something restored
        // another.
        *named &= !space
            .stretches
            .iter()
            .any(|&(_, kind)| kind == Kind::Restore);
        return;
    };
    *named = end != 0;
    // Walk back the cheapest states, then write the bytes again.
    let mut state = end;
    for step in space.steps.iter_mut().rev() {
        let before = step[usize::from(state)];
        step[0] = state;
        state = before;
    }
    let bytes = &mut space.bytes;
    bytes.clear();
    let (mut state, mut start, mut last) = (start, 0, None);
    for (&(end, kind), step) in space.stretches.iter().zip(&space.steps) {
        let (next, end) = (step[0], end as usize);
        if next == SHIFTED && state != SHIFTED {
            if state == 0 {
                bytes.emit(G1Graphics);
            }
            bytes.emit(So);
        } else if state == SHIFTED && next != SHIFTED {
            bytes.emit(Si);
        }
        match (kind, last) {
            (Kind::Glyph(glyph), _) if next == SHIFTED => bytes.push(glyph),
            (Kind::Repeat(n), Some(glyph)) if next == SHIFTED && usize::from(n) < end - start => {
                bytes.extend(std::iter::repeat_n(glyph, usize::from(n)));
            }
            _ => bytes.extend_from_slice(&body[start..end]),
        }
        last = match kind {
            Kind::Glyph(glyph) if next == SHIFTED => Some(glyph),
            _ => None,
        };
        (state, start) = (next, end);
    }
    if state == SHIFTED {
        bytes.emit(Si);
    }
    out.truncate(from);
    out.extend_from_slice(&space.bytes);
}

/// The state the cheapest bytes from state `start` end in, with `steps`
/// holding how each state is reached, or `None` when shifting saves
/// nothing.
fn cheapest(stretches: &[(u32, Kind)], steps: &mut Vec<[u8; STATES]>, start: u8) -> Option<u8> {
    const NEVER: i64 = i64::MAX / 4;
    steps.clear();
    // The bytes saved so far, negative, in each state.
    let mut cost = [NEVER; STATES];
    cost[usize::from(start)] = 0;
    let (mut at, mut glyph) = (0, false);
    for &(end, kind) in stretches {
        let (was, len) = (cost, i64::from(end - at));
        at = end;
        let mut step = [0, NAMED, SHIFTED];
        let after_glyph = std::mem::replace(&mut glyph, matches!(kind, Kind::Glyph(_)));
        match kind {
            Kind::Same => {}
            // After a glyph sent in the set, its copies may be shorter.
            Kind::Repeat(n) if after_glyph => cost[2] -= (len - i64::from(n)).max(0),
            Kind::Repeat(_) => {}
            Kind::Plain => {
                if was[2] + SHIFT_IN < was[1] {
                    (cost[1], step[1]) = (was[2] + SHIFT_IN, SHIFTED);
                }
                cost[2] = NEVER;
            }
            Kind::Restore => {
                let named = was[1].min(was[2] + SHIFT_IN);
                if named < was[0] {
                    (cost[0], step[0]) = (
                        named,
                        if was[1] <= was[2] + SHIFT_IN {
                            NAMED
                        } else {
                            SHIFTED
                        },
                    );
                }
                (cost[1], cost[2]) = (NEVER, NEVER);
            }
            Kind::Glyph(_) => {
                let (from, before) = [
                    (was[0] + DESIGNATE + SHIFT_OUT, 0),
                    (was[1] + SHIFT_OUT, NAMED),
                    (was[2], SHIFTED),
                ]
                .into_iter()
                .min_by_key(|&(cost, _)| cost)
                .unwrap_or((NEVER, 0));
                (cost[2], step[2]) = (from + GLYPH - len, before);
            }
        }
        steps.push(step);
    }
    let end = [
        (cost[0], 0),
        (cost[1], NAMED),
        (cost[2] + SHIFT_IN, SHIFTED),
    ]
    .into_iter()
    .min_by_key(|&(cost, _)| cost)?;
    (end.0 < 0).then_some(end.1)
}

/// Split `body` into stretches, and say whether any holds a glyph of the
/// set.
fn scan(body: &[u8], stretches: &mut Vec<(u32, Kind)>) -> bool {
    let mut glyphs = false;
    let mut at = 0;
    while at < body.len() {
        let rest = &body[at..];
        let (len, kind) = match rest[0] {
            0x1b => escape(rest),
            c0::SO | c0::SI => (1, Kind::Restore),
            // Printable ASCII, as far as it stays of one kind.
            b @ 0x20..=0x7e => {
                let same = SAME[usize::from(b)];
                let len = rest
                    .iter()
                    .take_while(|&&b| (0x20..=0x7e).contains(&b) && SAME[usize::from(b)] == same)
                    .count();
                (len, if same { Kind::Same } else { Kind::Plain })
            }
            0x00..=0x7f => (1, Kind::Same),
            _ => {
                let (len, kind) = scalar(rest);
                if kind == Kind::Plain
                    && let Some((_, last @ Kind::Glyph(_))) = stretches.last_mut()
                    && joins(&rest[..len])
                {
                    // A mark joins the glyph before it into one cluster.
                    *last = Kind::Plain;
                }
                (len, kind)
            }
        };
        at += len;
        glyphs |= matches!(kind, Kind::Glyph(_));
        match stretches.last_mut() {
            Some((end, last)) if *last == kind && matches!(kind, Kind::Same | Kind::Plain) => {
                *end = at as u32;
            }
            _ => stretches.push((at as u32, kind)),
        }
    }
    glyphs
}

/// The length and kind of the escape sequence `bytes` starts with.
fn escape(bytes: &[u8]) -> (usize, Kind) {
    let Some(&second) = bytes.get(1) else {
        return (1, Kind::Plain);
    };
    match second {
        b'[' => {
            let params = 2 + bytes[2..]
                .iter()
                .take_while(|b| (0x30..=0x3f).contains(*b))
                .count();
            let at = params
                + bytes[params..]
                    .iter()
                    .take_while(|b| (0x20..=0x2f).contains(*b))
                    .count();
            let Some(&last) = bytes.get(at) else {
                return (bytes.len(), Kind::Plain);
            };
            let kind = match (&bytes[params..at], last) {
                // Saves or restores the cursor.
                ([], b's' | b'u') => Kind::Restore,
                // DECFRA reads its character in the current set.
                (b"$", b'x') => Kind::Plain,
                ([], b'b') => Kind::Repeat(
                    std::str::from_utf8(&bytes[2..params])
                        .ok()
                        .and_then(|n| {
                            if n.is_empty() {
                                Some(1)
                            } else {
                                n.parse().ok()
                            }
                        })
                        .unwrap_or(u16::MAX),
                ),
                _ => Kind::Same,
            };
            (at + 1, kind)
        }
        b']' | b'P' | b'X' | b'^' | b'_' => {
            let mut at = 2;
            while at < bytes.len() {
                match bytes[at] {
                    0x07 => return (at + 1, Kind::Plain),
                    0x1b if bytes.get(at + 1) == Some(&b'\\') => return (at + 2, Kind::Plain),
                    _ => at += 1,
                }
            }
            (at, Kind::Plain)
        }
        b'7' => (2, Kind::Plain),
        b'8' | b'c' => (2, Kind::Restore),
        0x20..=0x2f => {
            let at = 1 + bytes[1..]
                .iter()
                .take_while(|b| (0x20..=0x2f).contains(*b))
                .count();
            ((at + 1).min(bytes.len()), Kind::Restore)
        }
        _ => (2, Kind::Same),
    }
}

/// Whether the scalar `bytes` holds takes no column of its own, as a mark
/// that joins the glyph before it does.
fn joins(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| text.chars().next())
        .is_some_and(|c| crate::text::char_width(c, false) == 0)
}

/// Whether a scalar whose UTF-8 starts with `lead` and `next` may be a glyph
/// of the set: the first two bytes of each one [`scalar`] maps.
#[inline]
fn opens(lead: u8, next: u8) -> bool {
    matches!(
        (lead, next),
        (0xc2, 0xa3 | 0xb0 | 0xb1 | 0xb7)
            | (0xcf, 0x80)
            | (0xe2, 0x89 | 0x8e | 0x90 | 0x94 | 0x96 | 0x97)
    )
}

/// The length of the scalar `bytes` starts with, and its byte in the set,
/// if it has one there. `h` is left out: kitty draws it as a shade.
fn scalar(bytes: &[u8]) -> (usize, Kind) {
    let len = match bytes[0] {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
    .min(bytes.len());
    let glyph = match bytes[..len] {
        [0xc2, 0xb0] => b'f',
        [0xc2, 0xb1] => b'g',
        [0xc2, 0xa3] => b'}',
        [0xc2, 0xb7] => b'~',
        [0xcf, 0x80] => b'{',
        [0xe2, 0x94, low] => match low {
            0x80 => b'q',
            0x82 => b'x',
            0x8c => b'l',
            0x90 => b'k',
            0x94 => b'm',
            0x98 => b'j',
            0x9c => b't',
            0xa4 => b'u',
            0xac => b'w',
            0xb4 => b'v',
            0xbc => b'n',
            _ => return (len, Kind::Plain),
        },
        [0xe2, 0x96, 0x92] => b'a',
        [0xe2, 0x97, 0x86] => b'`',
        [0xe2, 0x90, low] => match low {
            0x89 => b'b',
            0x8c => b'c',
            0x8d => b'd',
            0x8a => b'e',
            0x8b => b'i',
            _ => return (len, Kind::Plain),
        },
        [0xe2, 0x8e, low @ 0xba..=0xbd] => b"oprs"[usize::from(low - 0xba)],
        [0xe2, 0x89, 0xa4] => b'y',
        [0xe2, 0x89, 0xa5] => b'z',
        [0xe2, 0x89, 0xa0] => b'|',
        _ => return (len, Kind::Plain),
    };
    (len, Kind::Glyph(glyph))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::cursor::{Cuf, Decrc};
    use crate::ansi::emit::{assert_sent, seq};
    use crate::ansi::hyperlink::Hyperlink;
    use crate::ansi::screen::{FillRect, Rep};

    /// Every scalar the set maps opens with a pair `opens` takes.
    #[test]
    fn every_glyph_of_the_set_opens_with_a_pair_the_scan_takes() {
        for lead in [0xc2, 0xcf, 0xe2] {
            for next in 0x80..=0xbf {
                for last in 0x80..=0xbf {
                    let bytes = [lead, next, last];
                    if let (_, Kind::Glyph(_)) = scalar(&bytes) {
                        assert!(opens(lead, next), "{bytes:x?}");
                    }
                }
            }
        }
    }

    fn shifted(text: &[u8]) -> Vec<u8> {
        shifted_from(text, &mut false)
    }

    fn shifted_from(text: &[u8], named: &mut bool) -> Vec<u8> {
        let mut out = b"head".to_vec();
        out.extend_from_slice(text);
        shift(&mut out, 4, &mut Shifts::default(), named);
        assert_eq!(&out[..4], b"head");
        out.split_off(4)
    }

    #[test]
    fn a_border_and_the_moves_inside_it_go_out_in_one_shift() {
        assert_eq!(
            shifted(&seq!["┌──┐\r\n│", Cuf::new(2), "│\r\n└──┘ ok"]),
            seq![
                G1Graphics,
                So,
                "lqqk\r\nx",
                Cuf::new(2),
                "x\r\nmqqj ",
                Si,
                "ok"
            ],
        );
    }

    #[test]
    fn text_between_glyphs_brings_g0_back_only_where_it_must() {
        // Capitals draw as themselves either way; lowercase does not.
        assert_sent!(
            shifted("││ OK ││".as_bytes()),
            G1Graphics,
            So,
            "xx OK xx",
            Si
        );
        assert_eq!(
            shifted("──── ok ────".as_bytes()),
            seq![G1Graphics, So, "qqqq ", Si, "ok ", So, "qqqq", Si],
        );
    }

    #[test]
    fn a_lone_glyph_stays_in_utf8() {
        assert_eq!(shifted("a│b".as_bytes()), "a│b".as_bytes());
    }

    #[test]
    fn a_restored_cursor_names_g1_again() {
        assert_eq!(
            shifted(&seq!["────", Decrc, "────"]),
            seq![
                G1Graphics, So, "qqqq", Si, Decrc, G1Graphics, So, "qqqq", Si
            ],
        );
    }

    #[test]
    fn strings_and_fills_go_out_with_g0_in() {
        let link = Hyperlink {
            url: "http://x",
            params: "",
        };
        let fill = FillRect {
            glyph: b'x'.into(),
            top: 0,
            left: 0,
            bottom: Some(1),
            right: Some(1),
        };
        assert_eq!(
            shifted(&seq!["───", link, "───"]),
            seq![G1Graphics, So, "qqq", Si, link, So, "qqq", Si],
        );
        assert_eq!(
            shifted(&seq!["───", fill, "───"]),
            seq![G1Graphics, So, "qqq", Si, fill, So, "qqq", Si],
        );
    }

    #[test]
    fn a_repeat_follows_its_glyph_in_the_same_set() {
        assert_eq!(
            shifted(&seq!["││", Rep::new(9), "││"]),
            seq![G1Graphics, So, "xx", Rep::new(9), "xx", Si]
        );
        // A short repeat of a glyph sent as one byte is its copies.
        assert_sent!(
            shifted(&seq!["┌─", Rep::new(2), "┐"]),
            G1Graphics,
            So,
            "lqqqk",
            Si
        );
    }

    #[test]
    fn a_glyph_a_mark_joins_stays_in_utf8() {
        assert_eq!(
            shifted("┌───┐\u{301}".as_bytes()),
            seq![G1Graphics, So, "lqqq", Si, "┐\u{301}"]
        );
        // kitty draws `h` as a shade, so the newline symbol stays.
        assert_eq!(
            shifted("──␤──".as_bytes()),
            seq![G1Graphics, So, "qq", Si, "␤", So, "qq", Si]
        );
    }

    #[test]
    fn g1_stays_named_from_one_frame_to_the_next() {
        let mut named = false;
        assert_eq!(
            shifted_from("───".as_bytes(), &mut named),
            seq![G1Graphics, So, "qqq", Si]
        );
        assert!(named);
        assert_sent!(shifted_from("───".as_bytes(), &mut named), So, "qqq", Si);
        // A frame without glyphs leaves it named, unless it restores a
        // cursor saved with another set.
        assert_eq!(shifted_from(b"ok", &mut named), b"ok");
        assert!(named);
        assert_sent!(shifted_from(&seq![Decrc], &mut named), Decrc);
        assert!(!named);
    }
}
