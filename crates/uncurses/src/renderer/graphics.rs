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
use crate::ansi::params::ControlSequence;
use crate::ansi::sequence::{Control, spell};

/// Declare the glyphs of the set, each by the byte that draws it.
macro_rules! graphics {
    ($($glyph:literal = $byte:literal,)+) => {
        const SET: &[char] = &[$($glyph),+];

        /// The byte that draws `c` while the set is in.
        fn in_set(c: char) -> Option<u8> {
            match c {
                $($glyph => Some($byte),)+
                _ => None,
            }
        }
    };
}

// `h`, the newline symbol, is left out: kitty draws it as a shade.
graphics! {
    '─' = b'q', '│' = b'x', '┌' = b'l', '┐' = b'k', '└' = b'm', '┘' = b'j',
    '├' = b't', '┤' = b'u', '┬' = b'w', '┴' = b'v', '┼' = b'n',
    '⎺' = b'o', '⎻' = b'p', '⎼' = b'r', '⎽' = b's',
    '◆' = b'`', '▒' = b'a', '␉' = b'b', '␌' = b'c', '␍' = b'd', '␊' = b'e', '␋' = b'i',
    '°' = b'f', '±' = b'g', '≤' = b'y', '≥' = b'z', '≠' = b'|',
    'π' = b'{', '£' = b'}', '·' = b'~',
}

/// The bytes that the UTF-8 of a glyph of the set starts with.
const LEADS: [u8; 3] = [0xc2, 0xcf, 0xe2];

/// For each of [`LEADS`], the second bytes that follow it in the set: bit
/// `b & 63` for byte `b`.
const SECONDS: [u64; LEADS.len()] = {
    let mut seconds = [0; LEADS.len()];
    let mut i = 0;
    while i < SET.len() {
        let mut utf8 = [0; 4];
        SET[i].encode_utf8(&mut utf8);
        let mut lead = 0;
        while LEADS[lead] != utf8[0] {
            lead += 1;
        }
        seconds[lead] |= 1 << (utf8[1] & 63);
        i += 1;
    }
    seconds
};

/// Whether `body` may hold a glyph of the set. Text such as a joiner shares
/// the first byte of one, and only that.
fn may_draw(body: &[u8]) -> bool {
    let leads = |chunk: &[u8]| (chunk.iter()).fold(false, |any, b| any | LEADS.contains(b));
    let opens = |pair: &[u8]| {
        (LEADS.iter().zip(SECONDS))
            .any(|(&lead, seconds)| pair[0] == lead && seconds >> (pair[1] & 63) & 1 != 0)
    };
    body.chunks(32).any(leads) && body.windows(2).any(opens)
}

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
    Repeat(u32),
}

/// What the terminal draws with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Charset {
    /// G0, with anything in G1.
    Text,
    /// G0, with the set in G1.
    Named,
    /// The set, in G1.
    Graphics,
}

use Charset::{Graphics, Named, Text};

impl Charset {
    const ALL: [Self; 3] = [Text, Named, Graphics];

    /// The bytes it takes to go from one to another.
    fn change(self, to: Self) -> u32 {
        const DESIGNATE: u32 = <G1Graphics as Control>::BYTES.len() as u32;
        const SHIFT_OUT: u32 = <So as Control>::BYTES.len() as u32;
        const SHIFT_IN: u32 = <Si as Control>::BYTES.len() as u32;
        match (self, to) {
            (Text, Text) | (Named, Named) | (Graphics, Graphics) => 0,
            (Text, Graphics) => DESIGNATE + SHIFT_OUT,
            (Named, Graphics) => SHIFT_OUT,
            (Graphics, Named) => SHIFT_IN,
            // Only a restored cursor brings another G1 back.
            (Text, Named) | (Named | Graphics, Text) => NEVER,
        }
    }
}

/// More bytes than a frame has.
const NEVER: u32 = u32::MAX / 4;

/// A stretch of a frame's bytes.
#[derive(Debug, Clone, Copy)]
struct Stretch {
    end: u32,
    kind: Kind,
}

/// Reusable space for [`shift`].
#[derive(Debug, Clone, Default)]
pub(crate) struct Shifts {
    stretches: Vec<Stretch>,
    /// For each stretch, by the charset it goes out in, the one before it
    /// on the cheapest way there.
    ways: Vec<[Charset; 3]>,
    bytes: Vec<u8>,
}

/// Write the glyphs of DEC Special Graphics in `out[from..]` as one byte
/// each, wherever the shifts that takes cost fewer bytes than it saves.
/// The bytes leave G0 in, as they found it. `named` says whether G1 holds
/// the set as the bytes begin, and is left saying whether it does after.
pub(crate) fn shift(out: &mut Vec<u8>, from: usize, space: &mut Shifts, named: &mut bool) {
    let body = &out[from..];
    let draws = may_draw(body);
    if !draws && !*named {
        return;
    }
    scan(body, &mut space.stretches);
    let start = if *named { Named } else { Text };
    let Some(end) = draws.then(|| space.route(start)).flatten() else {
        // Unchanged, G1 still holds the set unless something restored
        // another.
        *named &= !(space.stretches.iter()).any(|s| s.kind == Kind::Restore);
        return;
    };
    *named = end != Text;
    space.write(body, start, end);
    out.truncate(from);
    out.extend_from_slice(&space.bytes);
}

impl Shifts {
    /// Find the charset to send each stretch in for the fewest bytes, and
    /// return the last, or `None` where the bytes as they are take no more.
    /// `ways` comes to hold the way there.
    fn route(&mut self, start: Charset) -> Option<Charset> {
        self.ways.clear();
        let mut costs = Charset::ALL.map(|set| if set == start { 0 } else { NEVER });
        let (mut at, mut after_glyph) = (0, false);
        for &Stretch { end, kind } in &self.stretches {
            let len = end - at;
            let glyph = matches!(kind, Kind::Glyph(_));
            // What it takes in the set. In G0 it takes the bytes it has.
            let drawn = match kind {
                Kind::Same => len,
                Kind::Plain | Kind::Restore => NEVER,
                Kind::Glyph(_) => 1,
                Kind::Repeat(n) if after_glyph => len.min(n),
                Kind::Repeat(_) => len,
            };
            let was = costs;
            self.ways.push(Charset::ALL.map(|to| {
                let cost = |from: Charset| {
                    let change = match kind {
                        // No shift comes between a glyph and its repeat, and
                        // none has to before what is the same in both.
                        Kind::Same | Kind::Repeat(_) if from != to => NEVER,
                        // Whatever was in G1, another may be now.
                        Kind::Restore if to == Text => from.change(Named).min(from.change(Text)),
                        Kind::Restore => NEVER,
                        _ => from.change(to),
                    };
                    was[from as usize] + change
                };
                let (cost, from) = cheapest(cost);
                let sent = if to == Graphics { drawn } else { len };
                costs[to as usize] = (cost + sent).min(NEVER);
                from
            }));
            (at, after_glyph) = (end, glyph);
        }
        let (cost, end) = cheapest(|set| {
            let back = if set == Graphics { Named } else { set };
            costs[set as usize] + set.change(back)
        });
        (cost < at).then_some(end)
    }

    /// Write `body` in the charsets that [`route`](Self::route) found from
    /// `start` to `end`.
    fn write(&mut self, body: &[u8], start: Charset, end: Charset) {
        // Turn each stretch's ways into the one taken, from the last back.
        let mut set = end;
        for ways in self.ways.iter_mut().rev() {
            let before = ways[set as usize];
            ways[0] = set;
            set = before;
        }
        let bytes = &mut self.bytes;
        bytes.clear();
        let (mut set, mut start, mut last) = (start, 0, None);
        for (&Stretch { end, kind }, &[next, ..]) in self.stretches.iter().zip(&self.ways) {
            let end = end as usize;
            match (set, next) {
                (Text, Graphics) => bytes.emit((G1Graphics, So)),
                (Named, Graphics) => bytes.emit(So),
                (Graphics, Text | Named) => bytes.emit(Si),
                _ => {}
            }
            let drawn = next == Graphics;
            match (kind, last) {
                (Kind::Glyph(glyph), _) if drawn => bytes.push(glyph),
                (Kind::Repeat(n), Some(glyph)) if drawn && (n as usize) < end - start => {
                    bytes.extend(std::iter::repeat_n(glyph, n as usize));
                }
                _ => bytes.extend_from_slice(&body[start..end]),
            }
            last = match kind {
                Kind::Glyph(glyph) if drawn => Some(glyph),
                _ => None,
            };
            (set, start) = (next, end);
        }
        if set == Graphics {
            bytes.emit(Si);
        }
    }
}

/// The charset `cost` makes the least of, the first of several, and that
/// cost.
fn cheapest(cost: impl Fn(Charset) -> u32) -> (u32, Charset) {
    let [text, named, graphics] = Charset::ALL.map(|set| (cost(set), set));
    let least = |a: (u32, Charset), b: (u32, Charset)| if b.0 < a.0 { b } else { a };
    least(least(text, named), graphics)
}

/// Split `body` into stretches.
fn scan(body: &[u8], stretches: &mut Vec<Stretch>) {
    stretches.clear();
    let mut at = 0;
    while let Some(&first) = body.get(at) {
        let rest = &body[at..];
        let (len, kind) = match first {
            c0::ESC => escape(rest),
            c0::SO | c0::SI => (1, Kind::Restore),
            // Printable ASCII, as far as it stays of one kind.
            0x20..=0x7e => {
                let same = alike(first);
                let stays = |b: &&u8| matches!(b, 0x20..=0x7e) && alike(**b) == same;
                let len = rest.iter().take_while(stays).count();
                (len, if same { Kind::Same } else { Kind::Plain })
            }
            0x00..=0x7f => (1, Kind::Same),
            _ => scalar(rest, stretches.last_mut()),
        };
        at += len;
        let end = at as u32;
        match stretches.last_mut() {
            Some(last) if last.kind == kind && matches!(kind, Kind::Same | Kind::Plain) => {
                last.end = end;
            }
            _ => stretches.push(Stretch { end, kind }),
        }
    }
}

/// Whether every terminal draws printable ASCII `b` as itself in the set.
fn alike(b: u8) -> bool {
    b < b'_' && !matches!(b, b'+' | b',' | b'-' | b'.' | b'0')
}

/// The length and kind of the escape sequence `bytes` starts with.
fn escape(bytes: &[u8]) -> (usize, Kind) {
    match bytes.get(1) {
        Some(b'[') => {
            let Some((csi, rest)) = ControlSequence::parse(&bytes[2..]) else {
                return (bytes.len(), Kind::Plain);
            };
            let kind = match (csi.intermediate(), csi.final_byte()) {
                // Saves or restores the cursor.
                (None, b's' | b'u') => Kind::Restore,
                // DECFRA reads its character in the current set.
                (Some(b'$'), b'x') => Kind::Plain,
                (None, b'b') => Kind::Repeat(csi.params().get_or(0, 1)),
                _ => Kind::Same,
            };
            (bytes.len() - rest.len(), kind)
        }
        // A string, up to its terminator.
        Some(b']' | b'P' | b'X' | b'^' | b'_') => {
            let ends = |at: &usize| bytes[*at] == c0::BEL || bytes[..=*at].ends_with(spell!(ST));
            let last = (2..bytes.len()).find(ends);
            (last.map_or(bytes.len(), |last| last + 1), Kind::Plain)
        }
        Some(b'7') => (2, Kind::Plain),
        Some(b'8' | b'c') => (2, Kind::Restore),
        // Names a set.
        Some(0x20..=0x2f) => {
            let intermediate = |b: &&u8| matches!(b, 0x20..=0x2f);
            let len = 2 + bytes[1..].iter().take_while(intermediate).count();
            (len.min(bytes.len()), Kind::Restore)
        }
        Some(_) => (2, Kind::Same),
        None => (1, Kind::Plain),
    }
}

/// The length and kind of the scalar `bytes` starts with. A mark joins the
/// glyph in `last`, before it, into one cluster, which is no longer of the
/// set.
fn scalar(bytes: &[u8], last: Option<&mut Stretch>) -> (usize, Kind) {
    let len = match bytes[0] {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    };
    let len = len.min(bytes.len());
    let c = (std::str::from_utf8(&bytes[..len]).ok()).and_then(|text| text.chars().next());
    if let Some(byte) = c.and_then(in_set) {
        return (len, Kind::Glyph(byte));
    }
    if let Some(last) = last
        && matches!(last.kind, Kind::Glyph(_))
        && c.is_some_and(|c| crate::text::char_width(c, false) == 0)
    {
        last.kind = Kind::Plain;
    }
    (len, Kind::Plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::cursor::{Cuf, Decrc};
    use crate::ansi::emit::{assert_sent, seq};
    use crate::ansi::hyperlink::Hyperlink;
    use crate::ansi::screen::{FillRect, Rep};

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
