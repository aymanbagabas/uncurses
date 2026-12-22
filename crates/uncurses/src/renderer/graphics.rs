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
}

/// The states between stretches: G0 in before G1 is named, G0 in after,
/// and G1 in.
const STATES: usize = 3;
const NAMED: u8 = 1;
const SHIFTED: u8 = 2;

/// Designates DEC Special Graphics as G1.
const DESIGNATE: &[u8] = b"\x1b)0";
const SO: u8 = 0x0e;
const SI: u8 = 0x0f;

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
/// The bytes leave G0 in, as they found it.
pub(crate) fn shift(out: &mut Vec<u8>, from: usize, space: &mut Shifts) {
    let body = &out[from..];
    // Every glyph of the set starts with one of these bytes.
    if !body.chunks(32).any(|chunk| {
        chunk
            .iter()
            .fold(false, |any, &b| any | matches!(b, 0xc2 | 0xcf | 0xe2))
    }) {
        return;
    }
    space.stretches.clear();
    if !scan(body, &mut space.stretches) {
        return;
    }
    let Some(end) = cheapest(&space.stretches, &mut space.steps) else {
        return;
    };
    // Walk back the cheapest states, then write the bytes again.
    let mut state = end;
    for step in space.steps.iter_mut().rev() {
        let before = step[usize::from(state)];
        step[0] = state;
        state = before;
    }
    let bytes = &mut space.bytes;
    bytes.clear();
    let (mut state, mut start) = (0, 0);
    for (&(end, kind), step) in space.stretches.iter().zip(&space.steps) {
        let (next, end) = (step[0], end as usize);
        if next == SHIFTED && state != SHIFTED {
            if state == 0 {
                bytes.extend_from_slice(DESIGNATE);
            }
            bytes.push(SO);
        } else if state == SHIFTED && next != SHIFTED {
            bytes.push(SI);
        }
        match kind {
            Kind::Glyph(glyph) if next == SHIFTED => bytes.push(glyph),
            _ => bytes.extend_from_slice(&body[start..end]),
        }
        (state, start) = (next, end);
    }
    if state == SHIFTED {
        bytes.push(SI);
    }
    out.truncate(from);
    out.extend_from_slice(&space.bytes);
}

/// The state the cheapest bytes end in, with `steps` holding how each
/// state is reached, or `None` when shifting saves nothing.
fn cheapest(stretches: &[(u32, Kind)], steps: &mut Vec<[u8; STATES]>) -> Option<u8> {
    const NEVER: i32 = i32::MAX / 2;
    steps.clear();
    // The bytes saved so far, negative, in each state.
    let mut cost = [0, NEVER, NEVER];
    let mut start = 0;
    for &(end, kind) in stretches {
        let (was, len) = (cost, (end - start) as i32);
        start = end;
        let mut step = [0, NAMED, SHIFTED];
        match kind {
            Kind::Same => {}
            Kind::Plain => {
                if was[2] + 1 < was[1] {
                    (cost[1], step[1]) = (was[2] + 1, SHIFTED);
                }
                cost[2] = NEVER;
            }
            Kind::Restore => {
                let named = was[1].min(was[2] + 1);
                if named < was[0] {
                    (cost[0], step[0]) =
                        (named, if was[1] <= was[2] + 1 { NAMED } else { SHIFTED });
                }
                (cost[1], cost[2]) = (NEVER, NEVER);
            }
            Kind::Glyph(_) => {
                let (from, before) = [
                    (was[0] + DESIGNATE.len() as i32 + 1, 0),
                    (was[1] + 1, NAMED),
                    (was[2], SHIFTED),
                ]
                .into_iter()
                .min_by_key(|&(cost, _)| cost)
                .unwrap_or((NEVER, 0));
                (cost[2], step[2]) = (from + 1 - len, before);
            }
        }
        steps.push(step);
    }
    let end = [(cost[0], 0), (cost[1], NAMED), (cost[2] + 1, SHIFTED)]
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
            SO | SI => (1, Kind::Restore),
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
            _ => scalar(rest),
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

/// The length of the scalar `bytes` starts with, and its byte in the set,
/// if it has one there.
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
            0xa4 => b'h',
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

    fn shifted(text: &[u8]) -> Vec<u8> {
        let mut out = b"head".to_vec();
        out.extend_from_slice(text);
        shift(&mut out, 4, &mut Shifts::default());
        assert_eq!(&out[..4], b"head");
        out.split_off(4)
    }

    #[test]
    fn a_border_and_the_moves_inside_it_go_out_in_one_shift() {
        assert_eq!(
            shifted("┌──┐\r\n│\x1b[2C│\r\n└──┘ ok".as_bytes()),
            b"\x1b)0\x0elqqk\r\nx\x1b[2Cx\r\nmqqj \x0fok",
        );
    }

    #[test]
    fn text_between_glyphs_brings_g0_back_only_where_it_must() {
        // Capitals draw as themselves either way; lowercase does not.
        assert_eq!(shifted("││ OK ││".as_bytes()), b"\x1b)0\x0exx OK xx\x0f");
        assert_eq!(
            shifted("──── ok ────".as_bytes()),
            b"\x1b)0\x0eqqqq \x0fok \x0eqqqq\x0f",
        );
    }

    #[test]
    fn a_lone_glyph_stays_in_utf8() {
        assert_eq!(shifted("a│b".as_bytes()), "a│b".as_bytes());
    }

    #[test]
    fn a_restored_cursor_names_g1_again() {
        assert_eq!(
            shifted("────\x1b8────".as_bytes()),
            b"\x1b)0\x0eqqqq\x0f\x1b8\x1b)0\x0eqqqq\x0f",
        );
    }

    #[test]
    fn strings_and_fills_go_out_with_g0_in() {
        assert_eq!(
            shifted("───\x1b]8;;http://x\x1b\\───".as_bytes()),
            b"\x1b)0\x0eqqq\x0f\x1b]8;;http://x\x1b\\\x0eqqq\x0f",
        );
        assert_eq!(
            shifted("───\x1b[120;1;1;2;2$x───".as_bytes()),
            b"\x1b)0\x0eqqq\x0f\x1b[120;1;1;2;2$x\x0eqqq\x0f",
        );
    }

    #[test]
    fn a_repeat_follows_its_glyph_in_the_same_set() {
        assert_eq!(
            shifted("││\x1b[9b││".as_bytes()),
            b"\x1b)0\x0exx\x1b[9bxx\x0f"
        );
    }
}
