//! The terminal's pen, and the hyperlink it may hold open.

use super::*;

/// The pen to erase with from `wire`: the same pen when an erase with it
/// leaves blanks like `blank`, or the nearest one that does.
#[inline]
pub(super) fn erase_pen(wire: Option<Pen>, blank: Pen) -> Pen {
    match wire {
        Some(wire) if wire.erases_to(blank) => wire,
        Some(wire) => wire.toward_erase(blank),
        None => blank,
    }
}

impl Term {
    /// Make the terminal's pen one with which an erase leaves blanks that
    /// look like `blank`, which must be [erasable](Self::erasable).
    #[inline]
    pub(super) fn use_erase(&mut self, o: &mut Out<'_>, blank: Pen) {
        self.set_pen(o, self.erasing(blank));
    }

    /// The pen [`use_erase`](Self::use_erase) leaves: the terminal's own
    /// when an erase with it leaves blanks like `blank`, or the nearest
    /// one that does.
    #[inline]
    pub(super) fn erasing(&self, blank: Pen) -> Pen {
        erase_pen(self.pen, blank)
    }

    /// Make the terminal's pen `to`.
    #[inline]
    pub(in crate::renderer) fn set_pen(&mut self, o: &mut Out<'_>, to: Pen) {
        if self.pen == Some(to) {
            return;
        }
        match self.pen {
            Some(from) if !from.in_table() && !to.in_table() => o.bytes.emit(from.to(to)),
            None if !to.in_table() => {
                o.bytes.emit(Change::reset_to(to.rendition()));
                self.close_link(o.bytes);
            }
            from => self.change_look(o, from, to),
        }
        self.pen = Some(to);
    }

    /// Change to or from a pen kept in a table, through its style and link.
    #[cold]
    fn change_look(&mut self, o: &mut Out<'_>, from: Option<Pen>, to: Pen) {
        let profile = self.caps.profile;
        let look = |pen: Pen| {
            let (style, link) = o.pens.resolve(pen);
            let link = link.filter(|_| profile != Profile::Disabled);
            let rendition = Rendition::of(&convert_style(style, profile)).terse();
            (rendition, link.map(Arc::as_ref))
        };
        let (to, link) = look(to);
        let (change, relinks) = match from.map(look) {
            Some((from, had)) => (Change::between(from, to), had != link),
            None => (
                Change::reset_to(to),
                self.link != LinkState::Closed || link.is_some(),
            ),
        };
        o.bytes.emit((change, relinks.then_some(LinkTo(link))));
        self.link = match link {
            Some(_) => LinkState::Open,
            None => LinkState::Closed,
        };
    }

    /// Close the link the terminal may hold open.
    #[inline]
    fn close_link(&mut self, bytes: &mut Vec<u8>) {
        if self.link != LinkState::Closed {
            bytes.emit(CloseLink);
            self.link = LinkState::Closed;
        }
    }

    /// Reset the terminal's pen, closing a link a frame left open. A reset
    /// is the shortest way back to the default from any pen.
    pub fn reset_pen(&mut self, bytes: &mut Vec<u8>) {
        if self.pen != Some(Pen::DEFAULT) || self.link != LinkState::Closed {
            bytes.emit(Change::reset_to(Rendition::DEFAULT));
            self.close_link(bytes);
            self.pen = Some(Pen::DEFAULT);
        }
    }
}
