//! What glyph and pen handles mean.
//!
//! A [`Glyph`] or [`Pen`] that does not hold its whole value names an entry
//! here: a cluster of several scalars, or a style with an underline color or
//! a link. The atlas also measures text, since a glyph's width is part of
//! it. Handles are meaningful only against the atlas that made them, so an
//! atlas has an [`id`](Atlas::id) that changes whenever an old handle could
//! come to mean something else.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use super::clusters::Clusters;
use super::glyph::ScalarMemo;
use super::pen::PenTable;
use super::{Glyph, GlyphText, Pen};
use crate::style::{Link, Style};
use crate::text::WidthPolicy;

/// Names an atlas generation, 31 bits so that table pens can carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AtlasId(u32);

impl AtlasId {
    /// An id not handed out before in this process, short of wrapping 2^31.
    fn fresh() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed) & 0x7fff_ffff)
    }
}

/// Interned clusters and styles, and the width policy text is measured with.
#[derive(Debug, Clone)]
pub(crate) struct Atlas {
    id: AtlasId,
    policy: WidthPolicy,
    pub(crate) pens: PenTable,
    pub(crate) clusters: Clusters,
    scalars: ScalarMemo,
}

impl Default for Atlas {
    fn default() -> Self {
        let id = AtlasId::fresh();
        Self {
            id,
            policy: WidthPolicy::default(),
            pens: PenTable::named(id.0),
            clusters: Clusters::default(),
            scalars: ScalarMemo::default(),
        }
    }
}

impl Atlas {
    pub fn id(&self) -> AtlasId {
        self.id
    }

    pub fn policy(&self) -> WidthPolicy {
        self.policy
    }

    pub fn set_policy(&mut self, policy: WidthPolicy) {
        if policy != self.policy {
            self.policy = policy;
            self.scalars.clear();
        }
    }

    /// How many styled pens and clusters are interned.
    pub fn interned(&self) -> usize {
        self.pens.len() + self.clusters.len()
    }

    /// The pen that draws `style`: the style itself when it fits in a pen,
    /// an entry otherwise.
    #[inline]
    pub fn pen(&mut self, style: &Style) -> Pen {
        Pen::inline(style).unwrap_or_else(|| self.pens.pen(style, None))
    }

    /// The pen that draws `style` and links to `link`.
    pub fn linked_pen(&mut self, style: &Style, link: &Arc<Link>) -> Pen {
        self.pens.pen(style, Some(link))
    }

    /// The style and link `pen` draws; a pen from elsewhere draws the
    /// default look.
    pub fn resolve(&self, pen: Pen) -> (Style, Option<&Arc<Link>>) {
        self.pens.resolve(pen)
    }

    /// The glyph for one grapheme cluster, measured with the policy.
    pub fn glyph(&mut self, cluster: &str) -> Option<Glyph> {
        let mut chars = cluster.chars();
        if let (Some(c), None) = (chars.next(), chars.next())
            && !c.is_ascii()
        {
            return self.scalar(c);
        }
        let width = self
            .policy
            .mode
            .grapheme_width(cluster, self.policy.eaw_wide);
        self.glyph_of_width(cluster, width)
    }

    /// The glyph for a scalar beyond ASCII that is a cluster of its own,
    /// from the memo when it is there.
    #[inline]
    pub fn scalar(&mut self, c: char) -> Option<Glyph> {
        if let Some(glyph) = self.scalars.get(c) {
            return Some(glyph);
        }
        let mut utf8 = [0; 4];
        let text = c.encode_utf8(&mut utf8);
        let width = self.policy.mode.grapheme_width(text, self.policy.eaw_wide);
        let glyph = self.glyph_of_width(text, width)?;
        self.scalars.put(c, glyph);
        Some(glyph)
    }

    /// The glyph for one grapheme cluster that takes `width` columns, or
    /// `None` for no columns, no text, or a control character.
    pub fn glyph_of_width(&mut self, cluster: &str, width: u8) -> Option<Glyph> {
        if width == 0 {
            return None;
        }
        match cluster.as_bytes() {
            &[byte] if width == 1 => return Glyph::ascii(byte),
            // A scalar takes four bytes at most: a longer cluster holds several.
            bytes if bytes.len() > 4 => {
                return self.clusters.glyph(cluster, width, self.policy.eaw_wide);
            }
            _ => {}
        }
        let mut chars = cluster.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if width <= 2 => Glyph::scalar(c, width),
            (Some(_), _) => self.clusters.glyph(cluster, width, self.policy.eaw_wide),
            (None, _) => None,
        }
    }

    /// The glyph for a cell that claims `width` columns and draws no text.
    pub fn blank_of_width(&mut self, width: u8) -> Option<Glyph> {
        self.clusters.glyph("", width, self.policy.eaw_wide)
    }

    /// The text a glyph draws: empty for a continuation.
    pub fn text(&self, glyph: Glyph) -> GlyphText<'_> {
        match glyph.cluster_index().filter(|_| glyph != Glyph::UNKNOWN) {
            Some(index) => GlyphText::Cluster(self.clusters.get(index)),
            None => {
                let (word, len) = glyph.utf8();
                GlyphText::Scalar {
                    bytes: word.to_le_bytes(),
                    len: len as u8,
                }
            }
        }
    }

    /// Keep only the entries the `planes` use, renumbering them in place.
    /// The atlas takes a new id, so every other handle it made names
    /// nothing now.
    pub fn compact(&mut self, planes: &mut [(&mut [Glyph], &mut [Pen])]) {
        self.id = AtlasId::fresh();
        let name = self.pens.name();
        let mut live = vec![false; self.pens.len()];
        for (_, pens) in planes.iter() {
            for index in pens.iter().filter_map(|&pen| self.pens.index_of(pen)) {
                live[index as usize] = true;
            }
        }
        let remap = self.pens.retain(&live, self.id.0);
        for pen in planes.iter_mut().flat_map(|(_, pens)| pens.iter_mut()) {
            if let Some(index) = pen.table_index().filter(|_| pen.table() == name)
                && let Some(&new) = remap.get(index as usize)
            {
                *pen = self.pens.pen_at(new);
            }
        }

        let base = self.clusters.base();
        let slot = |glyph: Glyph| {
            glyph
                .cluster_index()
                .filter(|_| glyph != Glyph::UNKNOWN)
                .and_then(|i| i.checked_sub(base))
                .map(|i| i as usize)
        };
        let mut live = vec![false; self.clusters.len()];
        for &glyph in planes.iter().flat_map(|(glyphs, _)| glyphs.iter()) {
            if let Some(bit) = slot(glyph).and_then(|i| live.get_mut(i)) {
                *bit = true;
            }
        }
        let remap = self.clusters.retain(&live);
        for glyph in planes.iter_mut().flat_map(|(glyphs, _)| glyphs.iter_mut()) {
            if let Some(&new) = slot(*glyph).and_then(|i| remap.get(i)) {
                *glyph = Glyph::cluster(new, glyph.width());
            }
        }
    }
}
