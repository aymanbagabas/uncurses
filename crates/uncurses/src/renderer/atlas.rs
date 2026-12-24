//! What glyph and pen handles mean.
//!
//! A [`Glyph`] or [`Pen`] that does not hold its whole value names an entry
//! here: a cluster of several scalars, or a style with an underline color or
//! a link. The atlas also measures text, since a glyph's width is part of
//! it. Handles are meaningful only against the atlas that made them, so an
//! atlas has an [`id`](Atlas::id) of its own.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use super::clusters::Clusters;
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
}

impl Default for Atlas {
    fn default() -> Self {
        let id = AtlasId::fresh();
        Self {
            id,
            policy: WidthPolicy::default(),
            pens: PenTable::named(id.0),
            clusters: Clusters::default(),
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
        self.policy = policy;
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
        let width = self
            .policy
            .mode
            .grapheme_width(cluster, self.policy.eaw_wide);
        self.glyph_of_width(cluster, width)
    }

    /// The glyph for one grapheme cluster that takes `width` columns, or
    /// `None` for no columns, no text, or a control character.
    pub fn glyph_of_width(&mut self, cluster: &str, width: u8) -> Option<Glyph> {
        if width == 0 || cluster.chars().any(char::is_control) {
            return None;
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
}
