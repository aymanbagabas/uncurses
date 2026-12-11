//! Select Graphic Rendition (SGR) writer.
//!
//! ## Category
//!
//! SGR is the CSI `m` family used for rendition attributes such as reset,
//! intensity, underline, foreground color, and background color. Higher-level
//! style construction lives in [`Style`]; this module stores and writes the
//! raw parameter grammar.
//!
//! ## Parameter conventions
//!
//! The outer slice in [`write_sgr`] becomes semicolon-separated primary
//! parameters. Each inner slice becomes colon-separated subparameters, allowing
//! both classic SGR and colon-form color parameters.
//!
//! ## Mode interaction
//!
//! SGR attributes are not enabled by a separate mode. They change the terminal's
//! active rendition state until another SGR sequence resets or modifies it.

use std::io::{self, Write};

use super::seq::push_u16;

use super::params::Params;
use crate::style::{Style, read_style_groups};

/// Owned SGR parameters, with semicolon groups and colon subparameters.
///
/// A DECRPSS SGR reply carries this value in
/// [`SettingReport::Sgr`](crate::event::SettingReport::Sgr).
/// Call [`style`](Self::style) to interpret the parameters as a [`Style`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sgr {
    /// Semicolon-separated groups of colon-separated numeric values.
    ///
    /// Decoded omitted slots become zero. An empty list means SGR reset.
    /// [`write_sgr`] accepts borrowed slices of these groups.
    pub params: Vec<Vec<u16>>,
}

impl Sgr {
    /// Interpret these parameters from the default [`Style`].
    ///
    /// Parameters apply in order. Unknown attributes stay in [`params`](Self::params)
    /// and do not change the style. Empty groups are skipped, as in [`write_sgr`].
    pub fn style(&self) -> Style {
        let mut style = Style::default();
        read_style_groups(
            self.params
                .iter()
                .filter(|group| !group.is_empty())
                .map(|group| group.iter().copied().map(u32::from)),
            &mut style,
        );
        style
    }

    pub(crate) fn from_params(params: Params<'_>) -> Option<Self> {
        let params = params
            .iter()
            .map(|group| {
                group
                    .raw()
                    .split(|&byte| byte == b':')
                    .map(|slot| {
                        if slot.is_empty() {
                            Some(0)
                        } else {
                            std::str::from_utf8(slot).ok()?.parse::<u16>().ok()
                        }
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self { params })
    }
}

/// Write an SGR sequence using semicolon-separated groups and colon-separated subparameters.
///
/// The emitted format is `ESC [ <params> m`. The outer slice separates primary parameters with `;`; each non-empty inner slice is joined with `:`. An empty outer slice emits `ESC [ m` (SGR reset), and empty inner slices are skipped.
///
/// # Examples
///
/// ```rust,ignore
/// // ESC [ 1 ; 31 ; 4 m — bold, red, underline
/// write_sgr(w, &[&[1], &[31], &[4]])?;
///
/// // ESC [ 38 : 2 : 0 : 10 : 20 : 30 m — colon-form truecolor foreground
/// write_sgr(w, &[&[38, 2, 0, 10, 20, 30]])?;
///
/// // ESC [ 0 ; 38 : 2 : 10 : 20 : 30 ; 1 m — mixed groups
/// write_sgr(w, &[&[0], &[38, 2, 10, 20, 30], &[1]])?;
/// ```
pub fn write_sgr<W: Write>(w: &mut W, params: &[&[u16]]) -> io::Result<()> {
    w.write_all(b"\x1b[")?;
    let mut first = true;
    for group in params {
        if group.is_empty() {
            continue;
        }
        if !first {
            w.write_all(b";")?;
        }
        first = false;
        for (i, p) in group.iter().enumerate() {
            if i > 0 {
                w.write_all(b":")?;
            }
            write!(w, "{p}")?;
        }
    }
    w.write_all(b"m")
}

/// Push an SGR sequence onto the end of `buf`.
///
/// The outer slice separates primary parameters with `;`. Each non-empty
/// inner slice is joined with `:`. An empty outer slice emits `ESC [ m`.
///
/// ```rust
/// use uncurses::ansi::sgr::push_sgr;
///
/// let mut frame = Vec::new();
/// push_sgr(&mut frame, &[&[1], &[31]]);
/// assert_eq!(frame, b"\x1b[1;31m");
/// ```
pub fn push_sgr(buf: &mut Vec<u8>, params: &[&[u16]]) {
    buf.extend_from_slice(b"\x1b[");
    let mut first = true;
    for group in params {
        if group.is_empty() {
            continue;
        }
        if !first {
            buf.push(b';');
        }
        first = false;
        for (i, p) in group.iter().enumerate() {
            if i > 0 {
                buf.push(b':');
            }
            push_u16(buf, *p);
        }
    }
    buf.push(b'm');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Color;
    use crate::style::UnderlineStyle;

    #[test]
    fn sgr_style_uses_parameter_order_and_color_groups() {
        let sgr = Sgr {
            params: vec![
                vec![1],
                vec![31],
                vec![0],
                vec![],
                vec![3],
                vec![4, 3],
                vec![38, 2, 0, 10, 20, 30],
                vec![48],
                vec![5],
                vec![200],
                vec![58, 5, 201],
                vec![65535],
            ],
        };
        assert_eq!(
            sgr.style(),
            Style::new()
                .italic()
                .underline_style(UnderlineStyle::Curly)
                .fg(Color::Rgb(10, 20, 30))
                .bg(Color::Indexed(200))
                .underline_color(Color::Indexed(201)),
        );
        let groups: Vec<&[u16]> = sgr.params.iter().map(Vec::as_slice).collect();
        let mut bytes = Vec::new();
        write_sgr(&mut bytes, &groups).unwrap();
        assert_eq!(
            bytes,
            b"\x1b[1;31;0;3;4:3;38:2:0:10:20:30;48;5;200;58:5:201;65535m",
        );
        let mut parsed = Style::default();
        crate::style::read_style(Params::from_raw(&bytes[2..bytes.len() - 1]), &mut parsed);
        assert_eq!(parsed, sgr.style());
    }

    #[test]
    fn test_empty_is_reset() {
        let mut buf = Vec::new();
        write_sgr(&mut buf, &[]).unwrap();
        assert_eq!(buf, b"\x1b[m");
    }

    #[test]
    fn test_semicolon_only() {
        let mut buf = Vec::new();
        write_sgr(&mut buf, &[&[1], &[31], &[4]]).unwrap();
        assert_eq!(buf, b"\x1b[1;31;4m");
    }

    #[test]
    fn test_colon_subparams() {
        let mut buf = Vec::new();
        write_sgr(&mut buf, &[&[38, 2, 0, 10, 20, 30]]).unwrap();
        assert_eq!(buf, b"\x1b[38:2:0:10:20:30m");
    }

    #[test]
    fn test_mixed() {
        let mut buf = Vec::new();
        write_sgr(&mut buf, &[&[0], &[38, 2, 10, 20, 30], &[1]]).unwrap();
        assert_eq!(buf, b"\x1b[0;38:2:10:20:30;1m");
    }

    #[test]
    fn test_skip_empty_groups() {
        let mut buf = Vec::new();
        write_sgr(&mut buf, &[&[1], &[], &[4]]).unwrap();
        assert_eq!(buf, b"\x1b[1;4m");
    }

    #[test]
    fn push_sgr_matches_writer() {
        for params in [
            &[][..],
            &[&[1][..], &[], &[4, 3][..]],
            &[&[38, 2, 0, 10, 20, 30][..], &[48, 5, 200][..]],
        ] {
            let mut written = Vec::new();
            write_sgr(&mut written, params).unwrap();
            let mut pushed = Vec::new();
            push_sgr(&mut pushed, params);
            assert_eq!(pushed, written);
        }
    }
}
