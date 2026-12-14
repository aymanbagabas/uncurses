//! A pen combines visual style and an optional hyperlink for painted text.

use std::sync::Arc;

use crate::style::{Link, Style};

/// Visual style and optional OSC 8 hyperlink for a text paint operation.
///
/// Use [`Pen::new`] to start empty, then add a style or a shared link with
/// [`Pen::with_style`] and [`Pen::with_link`]. Any value that converts
/// into [`Style`] also converts to `Pen`. [`Link`] and `Arc<Link>` values
/// convert directly.
///
/// ```rust
/// use std::sync::Arc;
/// use uncurses::buffer::{Surface, TextBuffer};
/// use uncurses::style::{Link, Style};
/// use uncurses::text::{Pen, TextSurface};
///
/// let mut buffer = TextBuffer::new(8, 1);
/// let link = Arc::new(Link {
///     url: "https://example.test".into(),
///     params: String::new(),
/// });
/// buffer.set_str(
///     (0, 0),
///     "docs",
///     Pen::new()
///         .with_style(Style::new().underline())
///         .with_link(link),
/// );
/// assert_eq!(
///     buffer.cell((0, 0).into()).unwrap().link().unwrap().url,
///     "https://example.test"
/// );
/// ```
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Pen {
    /// Visual SGR state for painted cells.
    pub style: Style,
    /// Shared OSC 8 link for painted cells.
    pub link: Option<Arc<Link>>,
}

impl Pen {
    /// Create an empty pen.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the visual style and return this pen.
    pub fn with_style(mut self, style: impl Into<Style>) -> Self {
        self.style = style.into();
        self
    }

    /// Attach a shared OSC 8 link and return this pen.
    pub fn with_link(mut self, link: impl Into<Arc<Link>>) -> Self {
        self.link = Some(link.into());
        self
    }
}

impl<T: Into<Style>> From<T> for Pen {
    fn from(style: T) -> Self {
        Self::new().with_style(style)
    }
}

impl From<Link> for Pen {
    fn from(link: Link) -> Self {
        Self::new().with_link(link)
    }
}

impl From<Arc<Link>> for Pen {
    fn from(link: Arc<Link>) -> Self {
        Self::new().with_link(link)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CustomStyle(Style);

    impl From<CustomStyle> for Style {
        fn from(style: CustomStyle) -> Self {
            style.0
        }
    }

    #[test]
    fn custom_style_conversions_remain_valid_pens() {
        let style = Style::new().bold();
        let pen = Pen::from(CustomStyle(style));

        assert_eq!(pen.style, style);
        assert!(pen.link.is_none());
    }
}
