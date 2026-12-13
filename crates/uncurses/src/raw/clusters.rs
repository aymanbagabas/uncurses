//! Grapheme clusters that do not fit in a [`Glyph`].

use rustc_hash::FxHashMap;

use super::Glyph;

/// Interned clusters of more than one scalar, such as a flag, a joined
/// emoji, or a letter with combining marks.
///
/// Each distinct cluster gets one index, so two glyphs that refer to
/// clusters are equal exactly when the clusters are. The pool holds indices
/// `base..base + len`; a compaction moves the survivors above every index
/// handed out before, so an old index names no cluster rather than another.
#[derive(Debug, Default, Clone)]
pub(crate) struct Clusters {
    base: u32,
    text: Vec<Box<str>>,
    uncertain: Vec<bool>,
    index: FxHashMap<Box<str>, u32>,
}

impl Clusters {
    /// The glyph for `cluster` drawn `width` columns wide, or `None` when
    /// the pool is full.
    pub fn glyph(&mut self, cluster: &str, width: u8) -> Option<Glyph> {
        let width = width.min(Glyph::MAX_WIDTH);
        if let Some(&index) = self.index.get(cluster) {
            return Some(Glyph::cluster(index, width));
        }
        let index = u32::try_from(self.text.len())
            .ok()
            .and_then(|len| self.base.checked_add(len))
            .filter(|&index| index <= Glyph::MAX_CLUSTER)?;
        self.text.push(cluster.into());
        self.uncertain.push(width_is_uncertain(cluster));
        self.index.insert(cluster.into(), index);
        Some(Glyph::cluster(index, width))
    }

    /// Whether terminals disagree on the cluster's width, so the cursor
    /// position after it is not known. An index past the pool is uncertain.
    #[inline]
    pub fn uncertain(&self, index: u32) -> bool {
        self.slot(index).is_none_or(|slot| self.uncertain[slot])
    }

    /// The text of a cluster glyph; a replacement character for an index the
    /// pool does not hold, such as one kept from before a compaction.
    #[inline]
    pub fn get(&self, index: u32) -> &str {
        self.slot(index).map_or("\u{fffd}", |slot| &self.text[slot])
    }

    /// Where the pool keeps `index`, if it holds it.
    #[inline]
    pub fn slot(&self, index: u32) -> Option<usize> {
        let slot = index.checked_sub(self.base)? as usize;
        (slot < self.text.len()).then_some(slot)
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    /// Keep only the clusters whose slot `live` reports, and return the
    /// map from slot to new index. The survivors take indices above all the
    /// pool handed out before, starting over at zero only once the index
    /// space runs out.
    pub fn retain(&mut self, live: &[bool]) -> Vec<u32> {
        let survivors = live.iter().filter(|&&l| l).count() as u32;
        let next = self.base.saturating_add(self.text.len() as u32);
        self.base = if next.saturating_add(survivors) <= Glyph::MAX_CLUSTER {
            next
        } else {
            0
        };
        let mut remap = vec![u32::MAX; self.text.len()];
        let mut kept = Vec::new();
        let uncertain = std::mem::take(&mut self.uncertain);
        self.index.clear();
        for (old, text) in std::mem::take(&mut self.text).into_iter().enumerate() {
            if live[old] {
                let index = self.base + kept.len() as u32;
                remap[old] = index;
                self.index.insert(text.clone(), index);
                self.uncertain.push(uncertain[old]);
                kept.push(text);
            }
        }
        self.text = kept;
        remap
    }
}

/// Whether terminals measure `cluster` differently: emoji joined by ZWJ,
/// emoji presentation selected by VS16, skin-tone modifiers, and flags.
fn width_is_uncertain(cluster: &str) -> bool {
    cluster.chars().skip(1).any(|c| {
        matches!(c, '\u{200D}' | '\u{FE0F}' | '\u{1F3FB}'..='\u{1F3FF}' | '\u{1F1E6}'..='\u{1F1FF}')
    })
}
