//! Styling showcase: SGR attributes, colors, and OSC 8 hyperlinks.
//!
//! Writes styled lines straight to stdout with no raw mode or alternate
//! screen. Each line follows the opener/closer pattern: `{style}` renders a
//! [`Style`] to the SGR opener, and the alternate form
//! `{style:#}` renders the matching closer. Both drop into an ordinary
//! [`writeln!`] like any other value: `writeln!(out, "{style}text{style:#}")`.
//! [`Link`] uses the same pattern for hyperlinks: `{link}text{link:#}`.
//!
//! Run with `cargo run --example styles`. Truecolor and fancy underlines
//! need a capable terminal; terminals that ignore a sequence simply render
//! the text unstyled.

use std::io::{self, Write};
use std::sync::Arc;

use uncurses::buffer::{SurfaceMut, TextBuffer};
use uncurses::cell::Cell;
use uncurses::color::Color;
use uncurses::style::{Link, Style, UnderlineStyle};
use uncurses::text::{Encode, Pen, TextSurface};

fn main() -> io::Result<()> {
    let mut out = io::stdout().lock();

    section(&mut out, "Attributes")?;
    show(&mut out, "bold", Style::new().bold())?;
    show(&mut out, "italic", Style::new().italic())?;
    show(&mut out, "underline", Style::new().underline())?;
    show(&mut out, "strikethrough", Style::new().strikethrough())?;
    show(&mut out, "reverse", Style::new().reverse())?;

    section(&mut out, "Underline styles")?;
    for (name, kind) in [
        ("single", UnderlineStyle::Single),
        ("double", UnderlineStyle::Double),
        ("curly", UnderlineStyle::Curly),
        ("dotted", UnderlineStyle::Dotted),
        ("dashed", UnderlineStyle::Dashed),
    ] {
        let style = Style::new()
            .underline()
            .underline_style(kind)
            .underline_color(Color::BrightRed);
        show(&mut out, name, style)?;
    }

    section(&mut out, "Colors")?;
    show(
        &mut out,
        "basic green (16-color)",
        Style::new().fg(Color::Green),
    )?;
    show(
        &mut out,
        "indexed 208 (256-color)",
        Style::new().fg(Color::Indexed(208)),
    )?;
    show(
        &mut out,
        "rgb(255,105,180) (truecolor)",
        Style::new().fg(Color::Rgb(255, 105, 180)),
    )?;
    show(
        &mut out,
        " foreground on background ",
        Style::new().fg(Color::White).bg(Color::Blue).bold(),
    )?;

    section(&mut out, "Hyperlink (OSC 8)")?;
    let url = "https://github.com/aymanbagabas/uncurses";
    let target = Arc::new(Link {
        url: url.into(),
        params: String::new(),
    });
    writeln!(out, "  {target}Formatted hyperlink{target:#}")?;
    let mut cell = Cell::new("A", 1)
        .with_style(Style::new().underline().fg(Color::BrightBlue))
        .with_link(target.clone());
    assert!(Arc::ptr_eq(cell.link().unwrap(), &target));
    let mut row = TextBuffer::new(28, 2);
    row.set_cell((0, 0).into(), &cell);
    cell = cell.with_style(Style::new().bold().fg(Color::Green));
    assert!(Arc::ptr_eq(cell.link().unwrap(), &target));
    row.set_cell((1, 0).into(), &cell);
    let linked_first = Cell::new("B", 1)
        .with_link(Link {
            url: url.into(),
            params: String::new(),
        })
        .with_style(cell.style());
    assert_eq!(linked_first.link(), Some(&target));
    row.set_cell((2, 0).into(), &linked_first);
    cell.set_link(None);
    assert!(cell.link().is_none());
    row.set_cell((3, 0).into(), &cell);
    row.set_str(
        (0, 1),
        "Painted by TextSurface",
        Pen::new()
            .with_style(Style::new().underline().fg(Color::BrightBlue))
            .with_link(target),
    );
    write!(out, "  Linked cells and TextSurface paint: ")?;
    row.encode(&mut out)?;
    writeln!(out)?;

    out.flush()
}

/// Write `label` wrapped in `style`'s opener and closer.
///
/// `{style}` renders the opener through `Display`; the alternate form
/// `{style:#}` renders the matching closer.
fn show(out: &mut impl Write, label: &str, style: Style) -> io::Result<()> {
    writeln!(out, "  {style}{label}{style:#}")
}

fn section(out: &mut impl Write, title: &str) -> io::Result<()> {
    let heading = Style::new().bold().fg(Color::BrightCyan);
    writeln!(out, "\n{heading}{title}{heading:#}")
}
