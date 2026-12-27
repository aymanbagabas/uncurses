//! Code-point and grapheme-cluster display width helpers.
//!
//! [`wcwidth`] follows `wcwidth()` of the Python wcwidth library: the width a
//! terminal without grapheme clustering advances for one code point.
//! [`char_width`] is the same, with controls reported as `0`.
//! [`grapheme_width`] measures a whole grapheme cluster, the way a terminal in
//! DEC mode 2027 counts it. Both read their Unicode properties from ICU4X.

use super::emoji_vs;
use icu_properties::props::{
    DefaultIgnorableCodePoint, EastAsianWidth, EmojiModifier, EmojiModifierBase, GeneralCategory,
    IndicSyllabicCategory, PrependedConcatenationMark, RegionalIndicator,
};
use icu_properties::{CodePointMapData, CodePointSetData};

const ZWJ: char = '\u{200d}';
const VS15: char = '\u{fe0e}';
const VS16: char = '\u{fe0f}';

/// Width of a single code point, as wcwidth's `wcwidth()` reports it.
///
/// This function is cluster-blind: the width a terminal without grapheme
/// clustering advances for one code point.
///
/// * `-1` for C0 controls other than NUL (U+0001 to U+001F), DEL, and C1
///   controls (U+007F to U+009F). A control has no width of its own. It acts
///   on the terminal: tab moves to the next tab stop, and line feed moves to
///   the next row. The caller decides what each control does, and how many
///   cells it takes, if any.
/// * `0` for NUL, default-ignorable code points, nonspacing, enclosing, and
///   spacing marks, format characters other than prepended concatenation
///   marks, the line and paragraph separators, and Hangul medial and final
///   jamo.
/// * `2` for East Asian Wide and Fullwidth code points, regional indicators,
///   and U+115F HANGUL CHOSEONG FILLER.
/// * `1` for other printable code points. U+00AD SOFT HYPHEN is East Asian
///   Ambiguous, so it follows `eaw_wide`.
///
/// `eaw_wide` selects the East-Asian Ambiguous policy: when `true`, ambiguous
/// code points, including many Greek, Cyrillic, and box-drawing characters, are
/// reported as two cells; when `false`, they are reported as one.
///
/// # Parameters
///
/// * `c` — Unicode scalar value to measure.
/// * `eaw_wide` — whether East-Asian Ambiguous code points count as wide.
///
/// # Returns
///
/// The display width in terminal cells, or `-1` for a control.
///
/// # Errors and panics
///
/// This function does not fail or intentionally panic.
pub fn wcwidth(c: char, eaw_wide: bool) -> i8 {
    match fixed_width(c, eaw_wide) {
        Some(w) => w,
        None => category_width(c, general_category(c), eaw_wide),
    }
}

/// The width of a code point that needs no Unicode property lookup.
fn fixed_width(c: char, eaw_wide: bool) -> Option<i8> {
    Some(match c as u32 {
        0x20..=0x7e => 1,
        0xad => 1 + i8::from(eaw_wide),
        0x115f => 2,
        0x01..=0x1f | 0x7f..=0x9f => -1,
        0 | 0x1160..=0x11ff | 0xd7b0..=0xd7ff | 0x2028 | 0x2029 => 0,
        _ => return None,
    })
}

/// The width of a code point that [`fixed_width`] does not cover.
fn category_width(c: char, gc: GeneralCategory, eaw_wide: bool) -> i8 {
    if matches!(
        gc,
        GeneralCategory::NonspacingMark
            | GeneralCategory::EnclosingMark
            | GeneralCategory::SpacingMark
    ) || has::<DefaultIgnorableCodePoint>(c)
        || (gc == GeneralCategory::Format && !has::<PrependedConcatenationMark>(c))
    {
        return 0;
    }
    if is_regional_indicator(c, gc) {
        return 2;
    }
    east_asian_width(c, eaw_wide) as i8
}

/// Display width, in terminal cells, of a single code point.
///
/// This is [`wcwidth`] with a control reported as `0`, not `-1`. Use
/// [`wcwidth`] to tell a control apart from a zero-width code point. The
/// caller must handle controls such as tab, carriage return, and line feed
/// itself.
///
/// # Parameters
///
/// * `c` — Unicode scalar value to measure.
/// * `eaw_wide` — whether East-Asian Ambiguous code points count as wide.
///
/// # Returns
///
/// The display width in terminal cells.
///
/// # Errors and panics
///
/// This function does not fail or intentionally panic.
pub fn char_width(c: char, eaw_wide: bool) -> u8 {
    wcwidth(c, eaw_wide).max(0) as u8
}

/// Display width, in terminal cells, of one extended grapheme cluster.
///
/// This measures the cluster the way a terminal in DEC mode 2027 counts it.
/// Each code point gets its [`char_width`], and then these sequence rules
/// apply inside the cluster:
///
/// * The second regional indicator of a pair adds no width.
/// * An emoji modifier after an emoji modifier base adds no width.
/// * VS16 makes a narrow base `2` wide, and VS15 makes a wide base `1` wide,
///   when emoji-variation-sequences.txt lists the base.
/// * A zero-width joiner adds no width, and neither does the code point it
///   joins, except after a virama.
/// * A consonant after a virama, or a spacing mark after a base, makes the
///   cluster `2` wide.
/// * A spacing mark that starts the cluster has no base to join, so it is
///   the base itself and takes `1` cell. UAX #29 keeps some spacing marks,
///   such as Myanmar U+102C, out of the cluster before them.
/// * Other code points with width add their width.
///
/// # Parameters
///
/// * `g` — one extended grapheme cluster. An empty string has width `0`.
/// * `eaw_wide` — East-Asian Ambiguous policy; see [`char_width`].
///
/// # Returns
///
/// The cluster width in terminal cells. It is usually `0`, `1`, or `2`. A
/// cluster such as U+0600 U+4E2D is wider, and the result saturates at
/// [`u8::MAX`].
///
/// # Errors and panics
///
/// This function does not fail or intentionally panic.
pub fn grapheme_width(g: &str, eaw_wide: bool) -> u8 {
    if let [b] = g.as_bytes() {
        return u8::from((0x20..0x7f).contains(b));
    }
    let mut chars = g.chars();
    match (chars.next(), chars.next()) {
        (None, _) => return 0,
        (Some(c), _) if c.is_control() => return 0,
        (Some(c), None) => return cluster_char_width(c, eaw_wide, true).0,
        _ => {}
    }
    let mut total: isize = 0;
    // The width of the open run, and the last code point that took width
    // while a variation selector can still apply to it.
    let mut run: isize = 0;
    let mut last: Option<(char, u8)> = None;
    let mut last_cp = None;
    let mut after_virama = false;
    let mut ri_open = false;
    let mut lead = true;
    let mut chars = g.chars();
    while let Some(c) = chars.next() {
        let ri_before = core::mem::take(&mut ri_open);
        let is_lead = core::mem::take(&mut lead);
        match c {
            ZWJ => {
                if !after_virama && let Some(joined) = chars.next() {
                    last = last.map(|(b, _)| (b, 0));
                    // A modifier after the joined code point applies to it.
                    last_cp = Some(joined);
                }
                continue;
            }
            VS16 => {
                if let Some((b, _)) = last
                    && has_variation_sequence(b)
                    && east_asian_width(b, false) == 1
                {
                    run = 2;
                }
                last = None;
                continue;
            }
            VS15 => {
                if let Some((b, 2)) = last
                    && has_variation_sequence(b)
                    && east_asian_width(b, false) == 2
                {
                    total -= 1;
                }
                last = None;
                continue;
            }
            _ => {}
        }
        let (w, gc) = cluster_char_width(c, eaw_wide, is_lead);
        if let Some(gc) = gc
            && w == 2
        {
            if is_regional_indicator(c, gc) {
                ri_open = !ri_before;
                if ri_before {
                    last_cp = Some(c);
                    continue;
                }
            } else if gc == GeneralCategory::ModifierSymbol
                && has::<EmojiModifier>(c)
                && last_cp.is_some_and(has::<EmojiModifierBase>)
            {
                continue;
            }
        }
        if w > 0 {
            if after_virama {
                run = 2;
            } else {
                total += run;
                run = isize::from(w);
            }
            last = Some((c, w));
            last_cp = Some(c);
            after_virama = false;
        } else if matches!(
            gc,
            Some(GeneralCategory::NonspacingMark | GeneralCategory::SpacingMark)
        ) && is_virama(c)
        {
            after_virama = true;
        } else if last.is_some() && gc == Some(GeneralCategory::SpacingMark) {
            run = 2;
            last = None;
            after_virama = false;
        } else {
            after_virama = false;
        }
    }
    (total + run).clamp(0, u8::MAX.into()) as u8
}

/// The width of `c` inside a grapheme cluster, and its category when the
/// width needed a lookup.
///
/// `lead` is whether `c` starts the cluster. A spacing mark there takes one
/// cell, because it has no base to join.
fn cluster_char_width(c: char, eaw_wide: bool, lead: bool) -> (u8, Option<GeneralCategory>) {
    // Code points with a fixed width have no category that the rules in
    // `grapheme_width` test, so they skip the lookup.
    match fixed_width(c, eaw_wide) {
        Some(w) => (w.max(0) as u8, None),
        None => {
            let gc = general_category(c);
            let w = if lead && gc == GeneralCategory::SpacingMark {
                1
            } else {
                category_width(c, gc, eaw_wide).max(0) as u8
            };
            (w, Some(gc))
        }
    }
}

/// Whether `c` is listed in emoji-variation-sequences.txt.
// ICU4X has no data for this file yet:
// https://github.com/unicode-org/icu4x/issues/9026
fn has_variation_sequence(c: char) -> bool {
    let c = c as u32;
    emoji_vs::BASES
        .binary_search_by(|&(lo, hi)| {
            if hi < c {
                core::cmp::Ordering::Less
            } else if lo > c {
                core::cmp::Ordering::Greater
            } else {
                core::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn is_virama(c: char) -> bool {
    matches!(
        CodePointMapData::<IndicSyllabicCategory>::new().get(c),
        IndicSyllabicCategory::Virama | IndicSyllabicCategory::InvisibleStacker
    )
}

pub(crate) fn is_spacing_mark(c: char) -> bool {
    general_category(c) == GeneralCategory::SpacingMark
}

fn general_category(c: char) -> GeneralCategory {
    CodePointMapData::<GeneralCategory>::new().get(c)
}

/// Regional indicators are So, so other categories skip the lookup.
fn is_regional_indicator(c: char, gc: GeneralCategory) -> bool {
    gc == GeneralCategory::OtherSymbol && has::<RegionalIndicator>(c)
}

fn east_asian_width(c: char, eaw_wide: bool) -> u8 {
    match CodePointMapData::<EastAsianWidth>::new().get(c) {
        EastAsianWidth::Wide | EastAsianWidth::Fullwidth => 2,
        EastAsianWidth::Ambiguous if eaw_wide => 2,
        _ => 1,
    }
}

fn has<P: icu_properties::props::BinaryProperty>(c: char) -> bool {
    CodePointSetData::new::<P>().contains(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(cps: &[u32]) -> String {
        cps.iter().map(|&cp| char::from_u32(cp).unwrap()).collect()
    }

    #[test]
    fn char_width_follows_wcwidth() {
        // (code point, narrow ambiguous, wide ambiguous)
        let cases: &[(u32, u8, u8)] = &[
            (0x41, 1, 1),
            (0x09, 0, 0),
            (0x7f, 0, 0),
            (0x4e2d, 2, 2),
            (0x2026, 1, 2),
            (0x0301, 0, 0),
            (0x093e, 0, 0),  // spacing mark
            (0x20e3, 0, 0),  // enclosing mark
            (0x200b, 0, 0),  // format
            (0x0600, 1, 1),  // prepended concatenation mark
            (0x00ad, 1, 2),  // soft hyphen
            (0x115f, 2, 2),  // Hangul choseong filler
            (0x1161, 0, 0),  // Hangul jungseong
            (0xd7b0, 0, 0),  // Hangul jamo extended-B
            (0x2028, 0, 0),  // line separator
            (0x1f1fa, 2, 2), // regional indicator
            (0x1f3fb, 2, 2), // lone skin-tone modifier
            (0x1fa8b, 2, 2), // Unicode 18 emoji
            (0x1f7db, 1, 1), // Unicode 18 narrow symbol
            (0xfe0f, 0, 0),
            (0x200d, 0, 0),
        ];
        for &(cp, narrow, wide) in cases {
            let c = char::from_u32(cp).unwrap();
            assert_eq!(char_width(c, false), narrow, "U+{cp:04X}");
            assert_eq!(char_width(c, true), wide, "U+{cp:04X} ambiguous wide");
        }
    }

    #[test]
    fn grapheme_width_measures_whole_clusters() {
        // (code points, narrow ambiguous, wide ambiguous)
        let cases: &[(&[u32], u8, u8)] = &[
            (&[0x41], 1, 1),
            (&[0x4e2d], 2, 2),
            (&[0x65, 0x301], 1, 1),
            (&[0x915, 0x94d, 0x937], 2, 2),
            (&[0x915, 0x94d, 0x200d, 0x937], 2, 2),
            (&[0x1100, 0x1161, 0x11a8], 2, 2),
            (&[0x115f], 2, 2),
            (&[0x1161], 0, 0),
            (&[0x3164], 0, 0),
            (&[0x600, 0x31], 2, 2),
            (&[0x16d63, 0x16d68], 2, 2),
            (&[0x915, 0x93e], 2, 2),
            (&[0x915, 0x93c, 0x93e], 2, 2),
            (&[0xe01, 0xe33], 2, 2),
            (&[0x200b], 0, 0),
            (&[0xad], 1, 2),
            (&[0x2028], 0, 0),
            (&[0x2026], 1, 2),
            (&[0xae], 1, 2),
            (&[0xae, 0xfe0e], 1, 2),
            (&[0xae, 0xfe0f], 2, 2),
            (&[0x3030], 2, 2),
            (&[0x2764], 1, 1),
            (&[0x2764, 0xfe0f], 2, 2),
            (&[0x2764, 0xfe0e], 1, 1),
            (&[0x270b], 2, 2),
            (&[0x270b, 0xfe0e], 1, 1),
            (&[0x231a, 0xfe0e], 1, 1),
            // Not in emoji-variation-sequences.txt, so VS15 has no effect.
            (&[0x1f600, 0xfe0e], 2, 2),
            (&[0x23, 0xfe0f, 0x20e3], 2, 2),
            (&[0x31, 0xfe0f], 2, 2),
            (&[0x30, 0x20e3], 1, 1),
            (&[0x61, 0xfe0f], 1, 1),
            (&[0x61, 0xfe0e], 1, 1),
            (&[0x13446, 0xfe00], 1, 1),
            (&[0x1f1fa, 0x1f1f8], 2, 2),
            (&[0x1f1fa], 2, 2),
            (&[0x1f3fd], 2, 2),
            (&[0x1f44b, 0x1f3fd], 2, 2),
            (&[0x261d, 0x1f3fb], 1, 1),
            (&[0x2764, 0x200d, 0x1f525], 1, 1),
            (&[0x2764, 0xfe0e, 0x200d, 0x1f525], 1, 1),
            (&[0x2764, 0x200d, 0x261d, 0x1f3fb], 1, 1),
            (&[0x1f525, 0x200d, 0x2764, 0xfe0e], 2, 2),
            (&[0x1f468, 0x200d, 0x1f680], 2, 2),
            (&[0x1f468, 0x200d, 0x1f468], 2, 2),
            (&[0x1f3f4, 0x200d, 0x2620, 0xfe0f], 2, 2),
            (&[0x644, 0x200d], 1, 1),
            // A prepended mark joins the next character into one cluster, and
            // their widths add up.
            (&[0x600, 0x4e2d], 3, 3),
        ];
        for &(cps, narrow, wide) in cases {
            let g = s(cps);
            assert_eq!(grapheme_width(&g, false), narrow, "{cps:04X?}");
            assert_eq!(grapheme_width(&g, true), wide, "{cps:04X?} ambiguous wide");
        }
        let long = format!("{}a", "\u{600}".repeat(usize::from(u16::MAX)));
        assert_eq!(
            crate::text::grapheme_cells(&long, crate::text::WidthMode::Grapheme, false).count(),
            1
        );
        assert_eq!(grapheme_width(&long, false), u8::MAX);
        // Each VS15 narrows its base, while the virama keeps the run open.
        let narrowed = "\u{270b}\u{fe0e}\u{94d}\u{200d}".repeat(usize::from(u16::MAX));
        assert_eq!(crate::unicode::graphemes(&narrowed).count(), 1);
        assert_eq!(grapheme_width(&narrowed, false), 0);
        // The sum stays exact until the final clamp, so later narrowing
        // still cancels earlier width.
        let mixed = format!(
            "{}{}",
            "\u{600}".repeat(33_000),
            "\u{270b}\u{fe0e}\u{94d}\u{200d}".repeat(32_770)
        );
        assert_eq!(crate::unicode::graphemes(&mixed).count(), 1);
        assert_eq!(grapheme_width(&mixed, false), 232);
    }

    #[test]
    fn controls_empty_and_mark_based_clusters_are_zero() {
        for g in ["", "\t", "\r\n", "\x1b", "\u{301}", "\u{20e3}"] {
            assert_eq!(grapheme_width(g, false), 0, "{g:?}");
        }
    }

    #[test]
    fn a_cluster_led_by_a_spacing_mark_takes_a_cell() {
        // (code points, width)
        let cases: &[(&[u32], u8)] = &[
            (&[0x102c], 1),
            (&[0x93e], 1),
            // Myanmar tall AA with asat, as in "ဒေါ်".
            (&[0x102b, 0x103a], 1),
            // A spacing mark after a base still makes the cluster two wide.
            (&[0x915, 0x93e], 2),
        ];
        for &(cps, want) in cases {
            assert_eq!(grapheme_width(&s(cps), false), want, "{cps:04X?}");
        }
        // UAX #29 keeps U+102B, U+102C, and U+1038 out of the cluster before
        // them, so six of these 19 clusters start with a spacing mark.
        let text = "မြန်မာဘာသာ ကျေးဇူးတင်ပါတယ်";
        let cells: Vec<_> =
            crate::text::grapheme_cells(text, crate::text::WidthMode::Grapheme, false).collect();
        assert_eq!(cells.len(), 19);
        let total: u32 = cells.iter().map(|&(_, w)| u32::from(w)).sum();
        assert_eq!(total, 21);
    }

    #[test]
    fn wcwidth_reports_controls_as_minus_one() {
        for c in ['\t', '\n', '\r', '\x1b', '\x7f', '\u{80}', '\u{9f}'] {
            assert_eq!(wcwidth(c, false), -1, "{c:?}");
            assert_eq!(char_width(c, false), 0, "{c:?}");
        }
        assert_eq!(wcwidth('\0', false), 0);
        assert_eq!(wcwidth('a', false), 1);
        assert_eq!(wcwidth('\u{4e2d}', false), 2);
        assert_eq!(wcwidth('\u{ad}', true), 2);
    }

    #[test]
    fn regional_indicators_and_emoji_modifiers_are_two_wide() {
        // `wcwidth` and `grapheme_width` skip lookups based on these facts.
        let sets = [
            CodePointSetData::new::<RegionalIndicator>(),
            CodePointSetData::new::<EmojiModifier>(),
        ];
        for set in sets {
            for c in set.iter_ranges().flatten().filter_map(char::from_u32) {
                assert_eq!(char_width(c, false), 2, "{:04X}", c as u32);
            }
        }
        for c in CodePointSetData::new::<RegionalIndicator>()
            .iter_ranges()
            .flatten()
            .filter_map(char::from_u32)
        {
            assert_eq!(
                CodePointMapData::<GeneralCategory>::new().get(c),
                GeneralCategory::OtherSymbol
            );
        }
    }

    #[test]
    fn skipped_lookups_cannot_match() {
        use GeneralCategory as Gc;
        for c in (0..=0x10ffff).filter_map(char::from_u32) {
            let gc = general_category(c);
            let fixed = fixed_width(c, false).is_some();
            if has::<RegionalIndicator>(c) {
                assert!(gc == Gc::OtherSymbol && !fixed, "U+{:04X}", c as u32);
            }
            if has::<EmojiModifier>(c) {
                assert!(gc == Gc::ModifierSymbol && !fixed, "U+{:04X}", c as u32);
            }
            if is_virama(c) {
                assert!(
                    matches!(gc, Gc::NonspacingMark | Gc::SpacingMark) && !fixed,
                    "U+{:04X}",
                    c as u32
                );
            }
            if gc == Gc::SpacingMark {
                assert!(!fixed, "U+{:04X}", c as u32);
            }
        }
    }

    #[test]
    fn variation_sequence_data_matches_icu_unicode_version() {
        assert_eq!(
            emoji_vs::UNICODE_VERSION,
            icu_properties_data::unicode_tag!()
        );
    }
}
