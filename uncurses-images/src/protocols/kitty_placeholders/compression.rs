use uncurses::{ansi::graphics::KITTY_PLACEHOLDER_DIACRITICS, cell::Cell};

#[inline]
pub(super) fn is_placeholder(cell: &Cell) -> bool {
    cell.width() == 1 && cell.content().starts_with('\u{10eeee}')
}

pub(super) fn coordinates(cell: &Cell) -> Option<(char, usize, char)> {
    if !is_placeholder(cell) {
        return None;
    }
    let mut chars = cell.content().chars().skip(1);
    let row = chars.next()?;
    let column = KITTY_PLACEHOLDER_DIACRITICS
        .binary_search(&chars.next()?)
        .ok()?;
    let high = chars.next().unwrap_or(KITTY_PLACEHOLDER_DIACRITICS[0]);
    (chars.next().is_none()
        && KITTY_PLACEHOLDER_DIACRITICS.binary_search(&row).is_ok()
        && KITTY_PLACEHOLDER_DIACRITICS[..256]
            .binary_search(&high)
            .is_ok())
    .then_some((row, column, high))
}

pub(crate) fn compressed(previous: &Cell, current: &Cell) -> Option<Cell> {
    let (cy, cx, ch) = coordinates(current)?;
    let (py, px, ph) = coordinates(previous)?;
    (cy == py
        && cx == px + 1
        && ch == ph
        && current.style().fg == previous.style().fg
        && current.style().underline_color == previous.style().underline_color)
        .then(|| {
            let mut cell = Cell::new("\u{10eeee}", 1).with_style(current.style());
            cell.set_link(current.link().cloned());
            cell
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use uncurses::color::Color;
    use uncurses::style::{Link, Style};

    fn placeholder(y: usize, x: usize, high: Option<usize>) -> Cell {
        let table = KITTY_PLACEHOLDER_DIACRITICS;
        let mut text = format!("\u{10eeee}{}{}", table[y], table[x]);
        if let Some(high) = high {
            text.push(table[high]);
        }
        Cell::new(&text, 1)
    }

    #[test]
    fn only_matching_consecutive_coordinates_share_an_anchor() {
        let first = placeholder(2, 4, Some(3));
        let next = placeholder(2, 5, Some(3));
        assert_eq!(compressed(&first, &next).unwrap().content(), "\u{10eeee}");
        let link = Arc::new(Link {
            url: "https://example.test".into(),
            params: String::new(),
        });
        let mut linked = next.clone();
        linked.set_link(Some(link.clone()));
        assert_eq!(compressed(&first, &linked).unwrap().link(), Some(&link));
        let mut colored = first.clone();
        colored.set_style(Style::new().fg(Color::Red));
        let mut underlined = first.clone();
        underlined.set_style(Style::new().underline_color(Color::Red));
        for previous in [
            Cell::BLANK,
            Cell::new("\u{10eeee}", 1),
            placeholder(1, 4, Some(3)),
            placeholder(2, 3, Some(3)),
            placeholder(2, 4, Some(2)),
            colored,
            underlined,
        ] {
            assert_eq!(compressed(&previous, &next), None);
        }
        assert!(compressed(&placeholder(2, 4, None), &placeholder(2, 5, Some(0))).is_some());
    }
}
