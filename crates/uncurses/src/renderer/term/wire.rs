//! The terminal's pen, and the hyperlink it may hold open.

use super::*;

/// An OSC 8 change to `link`, or the close of the current link.
struct LinkChange<'a>(Option<&'a Arc<Link>>);

// SAFETY: delegates to `Hyperlink` or writes the fixed close.
unsafe impl Emit for LinkChange<'_> {
    #[inline]
    fn max_len(&self) -> usize {
        match self.0 {
            Some(link) => link_of(link).max_len(),
            None => HYPERLINK_RESET.len(),
        }
    }
    #[inline]
    fn emit(&self, w: &mut Writer<'_>) {
        match self.0 {
            Some(link) => link_of(link).emit(w),
            None => w.bytes(HYPERLINK_RESET),
        }
    }
}

fn link_of(link: &Link) -> Hyperlink<'_> {
    Hyperlink {
        url: &link.url,
        params: &link.params,
    }
}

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
            Some(from) if !from.in_table() && !to.in_table() => {
                o.bytes.emit(PenSgr {
                    from: Some(from),
                    to,
                });
            }
            None if !to.in_table() => {
                let close = (self.link != LinkState::Closed).then_some(HYPERLINK_RESET);
                o.bytes.emit((PenSgr { from: None, to }, close));
                self.link = LinkState::Closed;
            }
            from => self.restyle(o, from, to),
        }
        self.pen = Some(to);
    }
    /// Change to or from a pen kept in a table, through its style and link.
    #[cold]
    fn restyle(&mut self, o: &mut Out<'_>, from: Option<Pen>, to: Pen) {
        let profile = self.caps.profile;
        let links = profile != Profile::Disabled;
        let (to_style, to_link) = o.pens.resolve(to);
        let to_style = convert_style(to_style, profile);
        let to_link = to_link.filter(|_| links);
        match from {
            Some(from) => {
                let (from_style, from_link) = o.pens.resolve(from);
                let from_link = from_link.filter(|_| links);
                o.bytes.emit(StyleDiff {
                    from: convert_style(from_style, profile),
                    to: to_style,
                });
                if from_link != to_link {
                    o.bytes.emit(LinkChange(to_link));
                }
            }
            None => {
                o.bytes.emit(crate::style::sgr::ResetTo(&to_style));
                if self.link != LinkState::Closed || to_link.is_some() {
                    o.bytes.emit(LinkChange(to_link));
                }
            }
        }
        self.link = if to_link.is_some() {
            LinkState::Open
        } else {
            LinkState::Closed
        };
    }
    /// Reset the terminal's pen, closing a link a frame left open. A reset
    /// is the shortest way back to the default from any pen.
    pub fn reset_pen(&mut self, bytes: &mut Vec<u8>) {
        if self.pen != Some(Pen::DEFAULT) || self.link != LinkState::Closed {
            let close = (self.link != LinkState::Closed).then_some(HYPERLINK_RESET);
            bytes.emit((
                PenSgr {
                    from: None,
                    to: Pen::DEFAULT,
                },
                close,
            ));
            self.link = LinkState::Closed;
            self.pen = Some(Pen::DEFAULT);
        }
    }
}
