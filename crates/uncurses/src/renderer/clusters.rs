//! Grapheme clusters that do not fit in a [`Glyph`].

use hashbrown::HashTable;
use rustc_hash::FxBuildHasher;
use std::hash::BuildHasher;

use super::Glyph;

/// Interned clusters of more than one scalar, such as a flag, a joined
/// emoji, or a letter with combining marks, each with the width it takes.
///
/// Each distinct cluster and width gets one index, so two cluster glyphs
/// are equal exactly when they draw the same.
#[derive(Debug, Default, Clone)]
pub(crate) struct Clusters {
    /// Every cluster's text, back to back. Growing it never moves an index.
    text: String,
    entries: Vec<Entry>,
    index: HashTable<u32>,
    /// How many entries a terminal may draw at another width.
    uncertain: usize,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    start: usize,
    end: usize,
    width: u8,
    /// A terminal that measures a code point at a time may draw it at
    /// another width.
    uncertain: bool,
}

impl Clusters {
    /// The glyph for `cluster` taking `width` columns, interned by value.
    /// `eaw_wide` is how the terminal measures ambiguous code points.
    pub fn glyph(&mut self, cluster: &str, width: u8, eaw_wide: bool) -> Option<Glyph> {
        let width = width.min(Glyph::MAX_WIDTH);
        let hash = FxBuildHasher.hash_one((cluster, width));
        let found = self
            .index
            .find(hash, |&slot| self.key(slot) == (cluster, width));
        let slot = match found {
            Some(&slot) => slot,
            None => {
                let slot = u32::try_from(self.entries.len()).ok()?;
                if slot > Glyph::MAX_CLUSTER {
                    return None;
                }
                self.push(cluster, width, width_is_uncertain(cluster, width, eaw_wide));
                slot
            }
        };
        Some(Glyph::cluster(slot, width))
    }

    fn key(&self, slot: u32) -> (&str, u8) {
        let entry = self.entries[slot as usize];
        (&self.text[entry.start..entry.end], entry.width)
    }

    fn push(&mut self, cluster: &str, width: u8, uncertain: bool) {
        let start = self.text.len();
        self.text.push_str(cluster);
        let slot = self.entries.len() as u32;
        self.entries.push(Entry {
            start,
            end: self.text.len(),
            width,
            uncertain,
        });
        self.uncertain += usize::from(uncertain);
        let (text, entries) = (&self.text, &self.entries);
        self.index
            .insert_unique(FxBuildHasher.hash_one((cluster, width)), slot, |&slot| {
                let entry = entries[slot as usize];
                FxBuildHasher.hash_one((&text[entry.start..entry.end], entry.width))
            });
    }

    fn entry(&self, index: u32) -> Option<&Entry> {
        self.entries.get(index as usize)
    }

    /// Whether any cluster here is one a terminal may draw at another width.
    #[inline(always)]
    pub fn any_uncertain(&self) -> bool {
        self.uncertain > 0
    }

    /// Whether a terminal may draw cluster `index` at another width. An
    /// index from elsewhere may be anything, so it counts as uncertain.
    #[inline]
    pub fn uncertain(&self, index: u32) -> bool {
        self.entry(index).is_none_or(|entry| entry.uncertain)
    }

    /// The text of cluster `index`, or a replacement character for an
    /// index from before a compaction.
    #[inline]
    pub fn get(&self, index: u32) -> &str {
        self.entry(index)
            .map_or("\u{fffd}", |entry| &self.text[entry.start..entry.end])
    }
}

/// Whether a terminal that measures a code point at a time may draw
/// `cluster` at a width other than `width`: its code points add up to
/// another width, or it holds a mark that picks how the whole is drawn,
/// such as a joiner, a presentation selector, a keycap, a skin tone, or a
/// regional indicator of a flag, which terminals honor in different ways.
fn width_is_uncertain(cluster: &str, width: u8, eaw_wide: bool) -> bool {
    let mut chars = cluster.chars();
    chars.next();
    chars.any(|c| {
        matches!(c, '\u{200D}' | '\u{FE0E}' | '\u{FE0F}' | '\u{20E3}' | '\u{1F3FB}'..='\u{1F3FF}' | '\u{1F1E6}'..='\u{1F1FF}')
    }) || crate::text::WidthMode::Wc.grapheme_width(cluster, eaw_wide) != width
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A per-code-point terminal advances a cluster by the sum of its
    /// code points, and draws emoji sequences its own way.
    #[test]
    fn uncertainty_follows_what_a_code_point_terminal_draws() {
        for (cluster, width, uncertain) in [
            ("e\u{301}", 1, false),
            ("abc", 3, false),
            ("ab", 1, true),
            ("\u{e9}\u{e9}", 1, true),
            ("\u{2764}\u{fe0f}", 1, true),
            ("\u{2764}\u{fe0e}", 1, true),
            ("1\u{20e3}", 1, true),
            ("\u{1f44b}\u{1f3fd}", 2, true),
            ("\u{1f1fa}\u{1f1f8}", 2, true),
            ("\u{1F468}\u{200D}\u{1F469}", 4, true),
        ] {
            assert_eq!(
                width_is_uncertain(cluster, width, false),
                uncertain,
                "{cluster:?} at {width}"
            );
        }
    }

    #[test]
    fn a_cluster_at_two_widths_is_two_glyphs() {
        let mut clusters = Clusters::default();
        let narrow = clusters.glyph("abc", 2, false).unwrap();
        let wide = clusters.glyph("abc", 3, false).unwrap();
        assert_ne!(narrow, wide);
        assert_eq!(clusters.glyph("abc", 3, false), Some(wide));
        assert!(clusters.uncertain(narrow.cluster_index().unwrap()));
        assert!(!clusters.uncertain(wide.cluster_index().unwrap()));
        assert_eq!(clusters.get(wide.cluster_index().unwrap()), "abc");
    }
}
