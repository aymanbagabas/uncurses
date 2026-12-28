//! Grapheme clusters that do not fit in a [`Glyph`].

use hashbrown::HashTable;
use rustc_hash::FxBuildHasher;
use std::hash::BuildHasher;

use super::Glyph;

/// Interned clusters of more than one scalar, such as a flag, a joined
/// emoji, or a letter with combining marks, each with the width it takes.
///
/// Each distinct cluster and width gets one index, so two cluster glyphs
/// are equal exactly when they draw the same. The pool holds indices
/// `base..base + len`; a compaction moves the survivors above every index
/// handed out before, so an old index names no cluster rather than another.
#[derive(Debug, Default, Clone)]
pub(crate) struct Clusters {
    base: u32,
    /// Every cluster's text, back to back. Growing it never moves an index.
    text: String,
    entries: Vec<Entry>,
    index: HashTable<u32>,
    /// How many entries a terminal may draw at another width.
    uncertain: usize,
    /// The slot the last lookup found. A cell takes the cluster of the cell
    /// before it often enough, as a row of one emoji does, that comparing
    /// it first saves the hash and the probe.
    recent: Option<u32>,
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
    /// The glyph for `cluster` taking `width` columns, interned by value,
    /// or `None` for a cluster with a control character. `eaw_wide` is how
    /// the terminal measures ambiguous code points.
    pub fn glyph(&mut self, cluster: &str, width: u8, eaw_wide: bool) -> Option<Glyph> {
        let width = width.min(Glyph::MAX_WIDTH);
        if let Some(slot) = self.recent
            && self.key(slot) == (cluster, width)
        {
            return Some(Glyph::cluster(self.base + slot, width));
        }
        let hash = FxBuildHasher.hash_one((cluster, width));
        let found = self
            .index
            .find(hash, |&slot| self.key(slot) == (cluster, width));
        let slot = match found {
            Some(&slot) => slot,
            // Only a cluster that passed is interned.
            None if cluster.chars().any(char::is_control) => return None,
            None => {
                let slot = u32::try_from(self.entries.len()).ok()?;
                if self.base.checked_add(slot)? > Glyph::MAX_CLUSTER {
                    return None;
                }
                let uncertain = width_is_uncertain(cluster, width, eaw_wide);
                self.push(cluster, width, uncertain, hash);
                slot
            }
        };
        self.recent = Some(slot);
        Some(Glyph::cluster(self.base + slot, width))
    }

    fn key(&self, slot: u32) -> (&str, u8) {
        let entry = self.entries[slot as usize];
        (&self.text[entry.start..entry.end], entry.width)
    }

    /// Intern `cluster`, whose key hashes to `hash`.
    fn push(&mut self, cluster: &str, width: u8, uncertain: bool, hash: u64) {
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
        self.index.insert_unique(hash, slot, |&slot| {
            let entry = entries[slot as usize];
            FxBuildHasher.hash_one((&text[entry.start..entry.end], entry.width))
        });
    }

    fn entry(&self, index: u32) -> Option<&Entry> {
        self.entries.get(index.checked_sub(self.base)? as usize)
    }

    /// Whether any cluster here is one a terminal may draw at another width.
    #[inline(always)]
    pub fn any_uncertain(&self) -> bool {
        self.uncertain > 0
    }

    /// Whether `glyph` is a cluster a terminal may draw at another width. A
    /// stale index may be anything, so it counts as uncertain, and a cell
    /// not known takes its one column.
    #[inline]
    pub fn uncertain(&self, glyph: Glyph) -> bool {
        glyph
            .cluster_index()
            .filter(|&index| index <= Glyph::MAX_CLUSTER)
            .is_some_and(|index| self.entry(index).is_none_or(|entry| entry.uncertain))
    }

    /// The text of cluster `index`, or a replacement character for an
    /// index from before a compaction.
    #[inline]
    pub fn get(&self, index: u32) -> &str {
        self.entry(index)
            .map_or("\u{fffd}", |entry| &self.text[entry.start..entry.end])
    }

    /// Whether the cluster at `index` is `text`, read as bytes.
    #[inline]
    pub fn holds(&self, index: u32, text: &str) -> bool {
        self.entry(index).is_some_and(|entry| {
            self.text
                .as_bytes()
                .get(entry.start..entry.end)
                .is_some_and(|held| same_bytes(held, text.as_bytes()))
        })
    }

    pub fn base(&self) -> u32 {
        self.base
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Move the survivors into a fresh generation and return each old
    /// slot's new index. Old handles name no cluster until the whole index
    /// space wraps.
    pub fn retain(&mut self, live: &[bool]) -> Vec<u32> {
        let old = std::mem::take(self);
        let next = old.base.saturating_add(old.len() as u32);
        let survivors = live.iter().filter(|&&keep| keep).count();
        if next.saturating_add(survivors as u32) <= Glyph::MAX_CLUSTER {
            self.base = next;
        }
        self.entries.reserve(survivors);
        self.index = HashTable::with_capacity(survivors);
        let mut remap = vec![u32::MAX; old.len()];
        for (slot, entry) in old
            .entries
            .iter()
            .enumerate()
            .filter(|&(slot, _)| live[slot])
        {
            remap[slot] = self.base + self.len() as u32;
            let text = &old.text[entry.start..entry.end];
            let hash = FxBuildHasher.hash_one((text, entry.width));
            self.push(text, entry.width, entry.uncertain, hash);
        }
        remap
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
    // A spacing mark adds no column to the sum, but a cluster-aware
    // terminal widens its base to two.
    chars.any(|c| {
        matches!(c, '\u{200D}' | '\u{FE0E}' | '\u{FE0F}' | '\u{20E3}' | '\u{1F3FB}'..='\u{1F3FF}' | '\u{1F1E6}'..='\u{1F1FF}')
            || crate::text::is_spacing_mark(c)
    }) || crate::text::WidthMode::Wc.grapheme_width(cluster, eaw_wide) != width
}

/// Whether `a` and `b` hold the same bytes, compared a word at a time with
/// the last word overlapping, which needs no call for the short texts
/// clusters are.
#[inline(always)]
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    let n = a.len();
    if n != b.len() {
        return false;
    }
    let word = |s: &[u8], at: usize| u64::from_le_bytes(s[at..at + 8].try_into().unwrap());
    let half = |s: &[u8], at: usize| u32::from_le_bytes(s[at..at + 4].try_into().unwrap());
    match n {
        0 => true,
        1..4 => a[0] == b[0] && a[n / 2] == b[n / 2] && a[n - 1] == b[n - 1],
        4..8 => half(a, 0) == half(b, 0) && half(a, n - 4) == half(b, n - 4),
        _ => {
            let mut at = 0;
            while at + 8 < n {
                if word(a, at) != word(b, at) {
                    return false;
                }
                at += 8;
            }
            word(a, n - 8) == word(b, n - 8)
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bytes_compare_alike_at_every_length() {
        for n in 0..40 {
            let a: Vec<u8> = (0..n as u8).map(|k| k.wrapping_mul(37)).collect();
            assert!(same_bytes(&a, &a.clone()));
            for k in 0..n {
                let mut b = a.clone();
                b[k] ^= 1;
                assert!(!same_bytes(&a, &b), "length {n}, byte {k}");
            }
            assert!(!same_bytes(&a, &a[..n.saturating_sub(1)]) || n == 0);
        }
    }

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
            ("\u{915}\u{93e}", 1, true),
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
        assert!(clusters.uncertain(narrow));
        assert!(!clusters.uncertain(wide));
        assert_eq!(clusters.get(wide.cluster_index().unwrap()), "abc");
    }
}
