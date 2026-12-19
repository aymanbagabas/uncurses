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
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    start: usize,
    end: usize,
    width: u8,
}

impl Clusters {
    /// The glyph for `cluster` taking `width` columns, interned by value.
    pub fn glyph(&mut self, cluster: &str, width: u8) -> Option<Glyph> {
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
                self.push(cluster, width);
                slot
            }
        };
        Some(Glyph::cluster(slot, width))
    }

    fn key(&self, slot: u32) -> (&str, u8) {
        let entry = self.entries[slot as usize];
        (&self.text[entry.start..entry.end], entry.width)
    }

    fn push(&mut self, cluster: &str, width: u8) {
        let start = self.text.len();
        self.text.push_str(cluster);
        let slot = self.entries.len() as u32;
        self.entries.push(Entry {
            start,
            end: self.text.len(),
            width,
        });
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

    /// The text of cluster `index`, or a replacement character for an
    /// index from before a compaction.
    #[inline]
    pub fn get(&self, index: u32) -> &str {
        self.entry(index)
            .map_or("\u{fffd}", |entry| &self.text[entry.start..entry.end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cluster_at_two_widths_is_two_glyphs() {
        let mut clusters = Clusters::default();
        let narrow = clusters.glyph("abc", 2).unwrap();
        let wide = clusters.glyph("abc", 3).unwrap();
        assert_ne!(narrow, wide);
        assert_eq!(clusters.glyph("abc", 3), Some(wide));
        assert_eq!(clusters.get(wide.cluster_index().unwrap()), "abc");
    }
}
