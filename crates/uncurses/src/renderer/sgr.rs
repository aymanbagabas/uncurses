//! Independent SGR and OSC 8 pen transitions.

use crate::cell::Cell;
use crate::renderer::CellEncoder;
use crate::style::Style;
use crate::style::diff::{push_link_diff, push_style_diff};

impl CellEncoder {
    /// Apply the cell's presentation. `None` resets both pen states.
    pub(crate) fn update_pen(&mut self, out: &mut Vec<u8>, cell: Option<&Cell>) {
        // Compare raw state before color conversion or shared-handle copies.
        if cell.map_or_else(
            || self.cur.style().is_empty() && self.cur.link.is_none(),
            |cell| cell.matches_style(self.cur.style(), self.cur.link.as_ref()),
        ) {
            return;
        }

        self.update_pen_after_mismatch(out, cell);
    }

    /// Apply pen changes after the caller detects a mismatch.
    pub(crate) fn update_pen_after_mismatch(&mut self, out: &mut Vec<u8>, cell: Option<&Cell>) {
        let target_style = cell.map_or_else(Style::default, Cell::style);
        let target_link = cell.and_then(Cell::link);
        let to = self.color_profile.convert_style(&target_style);
        let from = self.color_profile.convert_style(self.cur.style());

        push_style_diff(out, &from, &to);
        if self.color_profile.profile() != crate::color::Profile::Disabled {
            push_link_diff(out, self.cur.link.as_ref(), target_link);
        }

        if self.cur.link.as_ref() != target_link {
            self.cur.link = target_link.cloned();
        }
        self.cur.set_style(target_style);
    }

    /// Reset visual state and close any active hyperlink.
    pub(crate) fn reset_pen(&mut self, out: &mut Vec<u8>) {
        self.update_pen(out, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{Color, Profile};
    use crate::style::test_link;
    use std::sync::Arc;

    #[test]
    fn link_transitions_are_independent_from_visual_style() {
        let mut renderer = CellEncoder::new();
        renderer.set_color_profile(Profile::TrueColor);
        let mut cell = Cell::new("x", 1);
        let mut out = Vec::new();
        renderer.update_pen(&mut out, Some(&cell));
        assert!(out.is_empty());

        let original = test_link("https://x", "id=same");
        cell.set_link(Some(original.clone()));
        renderer.update_pen(&mut out, Some(&cell));
        assert_eq!(out, b"\x1b]8;id=same;https://x\x1b\\");
        out.clear();

        let equal = test_link("https://x", "id=same");
        cell.set_link(Some(equal.clone()));
        renderer.update_pen(&mut out, Some(&cell));
        assert!(out.is_empty());
        cell.set_style(Style::new().fg(Color::Red));
        renderer.update_pen(&mut out, Some(&cell));
        assert_eq!(out, b"\x1b[31m");
        assert!(Arc::ptr_eq(renderer.cur.link.as_ref().unwrap(), &original));
        assert_eq!(Arc::strong_count(&equal), 2);
        out.clear();

        cell.set_link(None);
        renderer.update_pen(&mut out, Some(&cell));
        assert_eq!(out, b"\x1b]8;;\x1b\\");
        out.clear();
        renderer.reset_pen(&mut out);
        assert_eq!(out, b"\x1b[m");
    }

    #[test]
    fn disabled_profile_suppresses_link_deltas_and_closure() {
        let mut renderer = CellEncoder::new();
        renderer.set_color_profile(Profile::Disabled);
        let mut cell = Cell::new("x", 1).with_style(Style::new().bold());
        cell.set_link(Some(test_link("https://x", "")));
        let mut out = Vec::new();
        renderer.update_pen(&mut out, Some(&cell));
        renderer.reset_pen(&mut out);
        assert!(out.is_empty());
        assert!(renderer.cur.link.is_none());
    }
}
