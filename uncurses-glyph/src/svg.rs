//! Convert a supported SVG subset to an owned [`vg::Glyph`].
//!
//! Enable the `svg` feature. [`from_str`] accepts basic shapes, paths,
//! presentation attributes, transforms, linear and radial gradients, and
//! single-path clips. SVG colors resolve to fixed sRGB colors.
//!
//! The converter reports unsupported elements and attributes before `usvg`
//! can discard them. It reports group opacity, nested clips, and compound
//! clips as unsupported. Use presentation attributes for styles.
//! `usvg` applies SVG error recovery to supported attribute values.
//! Image resolvers are disabled, and references stay within the document.
//! Content outside the SVG viewport receives a rectangular clip. Combining
//! that clip with an existing clip, or 128 paint layers, reports an error.
//! The terminal checks the resulting path geometry against protocol limits.
//!
//! ```
//! let icon = uncurses_glyph::svg::from_str(
//!     r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
//!         <path d="M5 12L10 17L19 6" fill="none" stroke="black"/>
//!     </svg>"#,
//! )?;
//! let mut glyphs = uncurses_glyph::GlyphMap::new();
//! let check = glyphs.insert(icon.as_payload())?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::fmt;

use usvg::tiny_skia_path::PathSegment;
use usvg::{Node, Transform};

use crate::vg::{self, Cap, Glyph, Join, Layer, Operation, Paint, Rule, Solid, Spread, Stop};

/// An SVG parse error, unsupported feature, or invalid `vg` result.
#[derive(Debug)]
pub enum Error {
    /// Invalid XML.
    Xml(usvg::roxmltree::Error),
    /// Invalid SVG document.
    Svg(usvg::Error),
    /// Invalid SVG path data.
    Path(svgtypes::Error),
    /// Content that this converter cannot represent.
    Unsupported(String),
    /// A protocol header, structure, or size limit.
    Vg(vg::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Xml(e) => write!(f, "invalid SVG XML: {e}"),
            Self::Svg(e) => write!(f, "invalid SVG: {e}"),
            Self::Path(e) => write!(f, "invalid SVG path: {e}"),
            Self::Unsupported(e) => write!(f, "unsupported SVG content: {e}"),
            Self::Vg(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Xml(e) => Some(e),
            Self::Svg(e) => Some(e),
            Self::Path(e) => Some(e),
            Self::Vg(e) => Some(e),
            Self::Unsupported(_) => None,
        }
    }
}

/// Convert an SVG document to `vg`, with external resources disabled.
///
/// The returned glyph owns its data. Borrow its payload for core writers
/// or a [`crate::GlyphMap`]. The default placement preserves the SVG
/// viewport's aspect ratio inside the character's cells.
pub fn from_str(source: &str) -> Result<Glyph, Error> {
    let document = usvg::roxmltree::Document::parse(source).map_err(Error::Xml)?;
    check_source(&document)?;
    let options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_xmltree(&document, &options).map_err(Error::Svg)?;
    let mut prepared = Vec::new();
    collect(tree.root(), false, &mut prepared)?;
    if prepared.is_empty() {
        // A moveto preserves a valid SVG that paints no visible content.
        return Glyph::new(
            [0.0, 0.0, tree.size().width(), tree.size().height()],
            &[Layer::fill("M0 0", Paint::Solid(Solid::Foreground(0.0)))],
        )
        .map_err(Error::Vg);
    }
    let paths: Vec<_> = prepared.iter().map(|layer| path_data(layer.path)).collect();
    let layers: Result<Vec<_>, _> = prepared
        .iter()
        .zip(&paths)
        .map(|(layer, path)| layer.as_layer(path))
        .collect();
    let mut layers = layers?;
    let width = tree.size().width();
    let height = tree.size().height();
    let viewport = format!("M0 0H{width}V{height}H0Z");
    let crosses_viewport = prepared.iter().any(|layer| {
        !matches!(layer.kind, Kind::Clip(..))
            && !layer
                .path
                .stroke_bounding_box()
                .transform(layer.transform)
                .is_some_and(|bounds| {
                    bounds.x() >= 0.0
                        && bounds.y() >= 0.0
                        && bounds.right() <= width
                        && bounds.bottom() <= height
                })
    });
    if crosses_viewport {
        if layers.len() == 128
            || layers
                .iter()
                .any(|layer| matches!(layer.operation, Operation::Clip { .. }))
        {
            return Err(unsupported(
                "viewport clipping requires an additional clip layer",
            ));
        }
        let count = u8::try_from(layers.len()).map_err(|_| unsupported("clip layer count"))?;
        layers.insert(0, Layer::clip(&viewport, count));
    }
    Glyph::new([0.0, 0.0, width, height], &layers).map_err(Error::Vg)
}

fn unsupported(detail: impl Into<String>) -> Error {
    Error::Unsupported(detail.into())
}

fn check_source(document: &usvg::roxmltree::Document<'_>) -> Result<(), Error> {
    for node in document.descendants() {
        if node.is_pi() {
            return Err(unsupported("XML processing instruction"));
        }
        if !node.is_element() {
            continue;
        }
        let tag = node.tag_name();
        if tag.namespace() != Some("http://www.w3.org/2000/svg") {
            return Err(unsupported("element namespace"));
        }
        if !matches!(
            tag.name(),
            "svg"
                | "g"
                | "defs"
                | "path"
                | "rect"
                | "circle"
                | "ellipse"
                | "line"
                | "polyline"
                | "polygon"
                | "linearGradient"
                | "radialGradient"
                | "stop"
                | "clipPath"
                | "title"
                | "desc"
        ) || (tag.name() == "svg" && node != document.root_element())
        {
            return Err(unsupported(format!("element <{}>", tag.name())));
        }
        for attribute in node.attributes() {
            let name = attribute.name();
            if attribute
                .namespace()
                .is_some_and(|ns| ns != "http://www.w3.org/1999/xlink")
                || !matches!(
                    name,
                    "id" | "version"
                        | "width"
                        | "height"
                        | "viewBox"
                        | "preserveAspectRatio"
                        | "transform"
                        | "x"
                        | "y"
                        | "x1"
                        | "y1"
                        | "x2"
                        | "y2"
                        | "cx"
                        | "cy"
                        | "r"
                        | "rx"
                        | "ry"
                        | "fx"
                        | "fy"
                        | "fr"
                        | "d"
                        | "points"
                        | "fill"
                        | "fill-opacity"
                        | "fill-rule"
                        | "stroke"
                        | "stroke-opacity"
                        | "stroke-width"
                        | "stroke-linecap"
                        | "stroke-linejoin"
                        | "stroke-miterlimit"
                        | "paint-order"
                        | "clip-path"
                        | "clip-rule"
                        | "clipPathUnits"
                        | "opacity"
                        | "visibility"
                        | "display"
                        | "color"
                        | "gradientUnits"
                        | "gradientTransform"
                        | "spreadMethod"
                        | "offset"
                        | "stop-color"
                        | "stop-opacity"
                        | "href"
                )
            {
                return Err(unsupported(format!("attribute {name}")));
            }
            let value = attribute.value().trim();
            if name == "href" && !value.starts_with('#') {
                return Err(unsupported("external reference"));
            }
            if matches!(name, "fill" | "stroke")
                && value.starts_with("url(")
                && svgtypes::Paint::from_str(value).is_err()
            {
                return Err(unsupported("external or invalid paint reference"));
            }
            if name == "clip-path"
                && !matches!(value, "none" | "inherit")
                && svgtypes::FuncIRI::from_str(value).is_err()
            {
                return Err(unsupported("external or invalid clip reference"));
            }
            if name == "d" {
                for segment in svgtypes::PathParser::from(value) {
                    segment.map_err(Error::Path)?;
                }
            }
        }
    }
    Ok(())
}

enum Kind<'a> {
    Fill(&'a usvg::Fill),
    Stroke(&'a usvg::Stroke),
    Clip(u8, Rule),
}

struct Prepared<'a> {
    path: &'a usvg::Path,
    transform: Transform,
    kind: Kind<'a>,
    stops: Vec<Stop>,
}

impl Prepared<'_> {
    fn as_layer<'a>(&'a self, path: &'a str) -> Result<Layer<'a>, Error> {
        let operation = match self.kind {
            Kind::Clip(layers, rule) => Operation::Clip { layers, rule },
            Kind::Fill(fill) => Operation::Fill {
                rule: rule(fill.rule()),
                paint: paint(fill.paint(), fill.opacity().get(), &self.stops)?,
            },
            Kind::Stroke(stroke) => {
                if stroke.dasharray().is_some() {
                    return Err(unsupported("stroke dashes"));
                }
                Operation::Stroke {
                    width: stroke.width().get(),
                    cap: match stroke.linecap() {
                        usvg::LineCap::Butt => Cap::Butt,
                        usvg::LineCap::Round => Cap::Round,
                        usvg::LineCap::Square => Cap::Square,
                    },
                    join: match stroke.linejoin() {
                        usvg::LineJoin::Round => Join::Round,
                        usvg::LineJoin::Bevel => Join::Bevel,
                        usvg::LineJoin::Miter => Join::Miter(stroke.miterlimit().get()),
                        usvg::LineJoin::MiterClip => return Err(unsupported("miter-clip join")),
                    },
                    paint: paint(stroke.paint(), stroke.opacity().get(), &self.stops)?,
                }
            }
        };
        Ok(Layer {
            path,
            operation,
            transform: matrix(self.transform),
        })
    }
}

fn collect<'a>(
    group: &'a usvg::Group,
    clipped: bool,
    output: &mut Vec<Prepared<'a>>,
) -> Result<(), Error> {
    if group.opacity().get() != 1.0 {
        return Err(unsupported("group opacity"));
    }
    if group.blend_mode() != usvg::BlendMode::Normal
        || group.mask().is_some()
        || !group.filters().is_empty()
    {
        return Err(unsupported("group compositing"));
    }
    let clip_index = if let Some(clip) = group.clip_path() {
        if clipped || clip.clip_path().is_some() {
            return Err(unsupported("nested clips"));
        }
        let path = single_clip_path(clip.root())?;
        let fill = path.fill().ok_or_else(|| unsupported("empty clip fill"))?;
        let index = output.len();
        output.push(Prepared {
            path,
            transform: group
                .abs_transform()
                .pre_concat(clip.transform())
                .pre_concat(path.abs_transform()),
            kind: Kind::Clip(0, rule(fill.rule())),
            stops: Vec::new(),
        });
        Some(index)
    } else {
        None
    };
    for node in group.children() {
        match node {
            Node::Group(child) => collect(child, clipped || clip_index.is_some(), output)?,
            Node::Path(path) if path.is_visible() => {
                let mut operations = Vec::new();
                if let Some(fill) = path.fill() {
                    operations.push(Kind::Fill(fill));
                }
                if let Some(stroke) = path.stroke() {
                    operations.push(Kind::Stroke(stroke));
                }
                if path.paint_order() == usvg::PaintOrder::StrokeAndFill {
                    operations.reverse();
                }
                for kind in operations {
                    let stops = match kind {
                        Kind::Fill(fill) => stops(fill.paint(), fill.opacity().get())?,
                        Kind::Stroke(stroke) => stops(stroke.paint(), stroke.opacity().get())?,
                        Kind::Clip(..) => unreachable!(),
                    };
                    output.push(Prepared {
                        path,
                        transform: path.abs_transform(),
                        kind,
                        stops,
                    });
                    if output.len() > 128 {
                        return Err(unsupported("more than 128 vg layers"));
                    }
                }
            }
            Node::Path(_) => {}
            Node::Image(_) | Node::Text(_) => return Err(unsupported("image or text")),
        }
    }
    if let Some(index) = clip_index {
        let count = output.len() - index - 1;
        if count == 0 {
            output.pop();
        } else if let Kind::Clip(ref mut layers, _) = output[index].kind {
            *layers = u8::try_from(count).map_err(|_| unsupported("clip layer count"))?;
        }
    }
    Ok(())
}

fn rule(rule: usvg::FillRule) -> Rule {
    match rule {
        usvg::FillRule::NonZero => Rule::NonZero,
        usvg::FillRule::EvenOdd => Rule::EvenOdd,
    }
}

fn single_clip_path(group: &usvg::Group) -> Result<&usvg::Path, Error> {
    if group.clip_path().is_some() {
        return Err(unsupported("nested clips"));
    }
    match group.children() {
        [Node::Path(path)] => Ok(path),
        [Node::Group(child)] => single_clip_path(child),
        _ => Err(unsupported("compound clip")),
    }
}

fn matrix(t: Transform) -> Option<[f32; 6]> {
    (!t.is_identity()).then_some([t.sx, t.ky, t.kx, t.sy, t.tx, t.ty])
}

fn color(color: usvg::Color, opacity: f32) -> Solid {
    Solid::Rgba([
        color.red,
        color.green,
        color.blue,
        (opacity * 255.0).round() as u8,
    ])
}

fn stops(paint: &usvg::Paint, opacity: f32) -> Result<Vec<Stop>, Error> {
    let gradient: &usvg::BaseGradient = match paint {
        usvg::Paint::Color(_) => return Ok(Vec::new()),
        usvg::Paint::LinearGradient(g) => g,
        usvg::Paint::RadialGradient(g) => g,
        usvg::Paint::Pattern(_) => return Err(unsupported("pattern")),
    };
    Ok(gradient
        .stops()
        .iter()
        .map(|stop| Stop {
            offset: stop.offset().get(),
            color: color(stop.color(), stop.opacity().get() * opacity),
        })
        .collect())
}

fn paint<'a>(paint: &usvg::Paint, opacity: f32, stops: &'a [Stop]) -> Result<Paint<'a>, Error> {
    let gradient: &usvg::BaseGradient = match paint {
        usvg::Paint::Color(c) => return Ok(Paint::Solid(color(*c, opacity))),
        usvg::Paint::LinearGradient(g) => g,
        usvg::Paint::RadialGradient(g) => g,
        usvg::Paint::Pattern(_) => return Err(unsupported("pattern")),
    };
    let spread = match gradient.spread_method() {
        usvg::SpreadMethod::Pad => Spread::Pad,
        usvg::SpreadMethod::Reflect => Spread::Reflect,
        usvg::SpreadMethod::Repeat => Spread::Repeat,
    };
    let transform = matrix(gradient.transform());
    Ok(match paint {
        usvg::Paint::LinearGradient(g) => Paint::Linear {
            points: [g.x1(), g.y1(), g.x2(), g.y2()],
            spread,
            transform,
            stops,
        },
        usvg::Paint::RadialGradient(g) => Paint::Radial {
            circles: [g.fx(), g.fy(), g.fr().get(), g.cx(), g.cy(), g.r().get()],
            spread,
            transform,
            stops,
        },
        _ => unreachable!(),
    })
}

fn path_data(path: &usvg::Path) -> String {
    if !path.is_visible() {
        return "M0 0".to_owned();
    }
    let mut text = String::new();
    for segment in path.data().segments() {
        text.push_str(&match segment {
            PathSegment::MoveTo(p) => format!("M{} {}", p.x, p.y),
            PathSegment::LineTo(p) => format!("L{} {}", p.x, p.y),
            PathSegment::QuadTo(a, p) => format!("Q{} {} {} {}", a.x, a.y, p.x, p.y),
            PathSegment::CubicTo(a, b, p) => {
                format!("C{} {} {} {} {} {}", a.x, a.y, b.x, b.y, p.x, p.y)
            }
            PathSegment::Close => "Z".to_owned(),
        });
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use uncurses::ansi::glyph::{GlyphPayload, GlyphRegistration, write_glyph_register};

    fn svg(body: &str) -> String {
        format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24">{body}</svg>"#)
    }

    fn layers(glyph: &Glyph) -> &str {
        let GlyphPayload::Vg { layers, .. } = glyph.as_payload() else {
            unreachable!()
        };
        layers
    }

    #[test]
    fn preserve_nonuniform_strokes_and_paint_order() {
        let glyph = from_str(&svg(
            r##"<path d="M1 1L4 1L4 4Z" transform="matrix(2 0 0 3 1 2)"
            fill="#ff0000" fill-opacity="0.5" stroke="#0000ff" stroke-width="2"
            paint-order="stroke fill" stroke-linecap="square" stroke-linejoin="miter"/>"##,
        ))
        .unwrap();
        assert_eq!(
            layers(&glyph),
            concat!(
                "clip=2,nonzero:M0 0H24V24H0Z|",
                "stroke=2/square/miter4,#0000ffff,m 2 0 0 3 1 2:M1 1L4 1L4 4Z|",
                "fill=nonzero,#ff000080,m 2 0 0 3 1 2:M1 1L4 1L4 4Z"
            )
        );
        let mut bytes = Vec::new();
        write_glyph_register(
            &mut bytes,
            &GlyphRegistration::new('\u{100000}', glyph.as_payload()),
        )
        .unwrap();
        assert!(bytes.starts_with(b"\x1b_25a1;r;cp=100000;fmt=vg;vb=0,0,24,24;clip=2,"));
    }

    #[test]
    fn convert_gradient_clip_and_viewport() {
        let glyph = from_str(include_str!("../tests/fixtures/icon.svg")).unwrap();
        let text = layers(&glyph);
        assert!(
            text.starts_with("clip=2,nonzero:M2 2L22 2L22 22L2 22Z|"),
            "{text}"
        );
        assert!(
            text.contains("lin(0 0 0 1 pad m 20 0 0 20 2 2 / 0 #ffc371ff / 1 #ff5f6dff)"),
            "{text}"
        );
        assert!(
            text.ends_with("stroke=2/round/round,#ffffffff:M5 12L10 17L19 6"),
            "{text}"
        );
        let glyph = from_str(r##"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="24" viewBox="0 0 24 24"><path d="M0 0H24V24Z"/></svg>"##).unwrap();
        assert_eq!(
            layers(&glyph),
            "fill=nonzero,#000000ff,m 1 0 0 1 12 0:M0 0L24 0L24 24Z"
        );
        assert!(matches!(
            glyph.as_payload(),
            GlyphPayload::Vg {
                view_box: [0.0, 0.0, 48.0, 24.0],
                ..
            }
        ));
        let sliced = r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"
            viewBox="0 0 24 48" preserveAspectRatio="xMidYMid slice">
            <rect width="24" height="48"/></svg>"#;
        let glyph = from_str(sliced).unwrap();
        assert_eq!(
            layers(&glyph),
            concat!(
                "clip=1,nonzero:M0 0H24V24H0Z|",
                "fill=nonzero,#000000ff,m 1 0 0 1 0 -12:M0 0L24 0L24 48L0 48Z"
            )
        );
        let clipped = r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"
            viewBox="0 0 24 48" preserveAspectRatio="xMidYMid slice">
            <defs><clipPath id="c"><rect width="24" height="48"/></clipPath></defs>
            <g clip-path="url(#c)"><rect width="24" height="48"/></g></svg>"#;
        assert!(
            matches!(from_str(clipped), Err(Error::Unsupported(detail)) if detail == "viewport clipping requires an additional clip layer")
        );
    }

    #[test]
    fn reject_content_before_svg_parser_discards_it() {
        for (body, expected) in [
            (r#"<text x="0" y="12">X</text>"#, "element <text>"),
            (
                r#"<image href="file:///not-an-asset" width="24" height="24"/>"#,
                "element <image>",
            ),
            (
                r#"<style>path { fill: red }</style><path d="M0 0H24V24Z"/>"#,
                "element <style>",
            ),
            (
                r#"<path style="fill:red" d="M0 0H24V24Z"/>"#,
                "attribute style",
            ),
            (
                r#"<path stroke-dasharray="1 2" d="M0 0H24V24Z"/>"#,
                "attribute stroke-dasharray",
            ),
            (
                r#"<path filter="url(#blur)" d="M0 0H24V24Z"/>"#,
                "attribute filter",
            ),
            (
                r#"<linearGradient href="other.svg#gradient"/>"#,
                "external reference",
            ),
            (
                r#"<path fill="url(other.svg#paint)" d="M0 0H24V24Z"/>"#,
                "external or invalid paint reference",
            ),
            (
                r#"<path clip-path="url(other.svg#clip)" d="M0 0H24V24Z"/>"#,
                "external or invalid clip reference",
            ),
            (
                r#"<g opacity="0.5"><rect width="20" height="20"/><rect width="10" height="10"/></g>"#,
                "group opacity",
            ),
        ] {
            assert!(
                matches!(from_str(&svg(body)), Err(Error::Unsupported(detail)) if detail == expected),
                "{body}"
            );
        }
        assert!(matches!(
            from_str(&svg(r#"<path d="M0 0H24V24garbage"/>"#)),
            Err(Error::Path(_))
        ));
        assert!(matches!(from_str("<svg>"), Err(Error::Xml(_))));
    }

    #[test]
    fn reject_nested_clips_and_layer_overflow() {
        let defs = r#"<defs>
            <clipPath id="a"><rect width="20" height="20"/></clipPath>
            <clipPath id="b"><circle cx="10" cy="10" r="8"/></clipPath>
            </defs>"#;
        let body = format!(
            r#"{defs}<g clip-path="url(#a)"><g clip-path="url(#b)"><rect width="24" height="24"/></g></g>"#
        );
        assert!(
            matches!(from_str(&svg(&body)), Err(Error::Unsupported(detail)) if detail == "nested clips")
        );
        let body = r#"<defs><clipPath id="a"><rect width="20" height="20"/><circle cx="10" cy="10" r="8"/></clipPath></defs>
            <g clip-path="url(#a)"><rect width="24" height="24"/></g>"#;
        assert!(
            matches!(from_str(&svg(body)), Err(Error::Unsupported(detail)) if detail == "compound clip")
        );
        let body = r#"<rect width="24" height="24"/>"#.repeat(129);
        assert!(
            matches!(from_str(&svg(&body)), Err(Error::Unsupported(detail)) if detail == "more than 128 vg layers")
        );
        let visible = r#"<rect width="24" height="24"/>"#.repeat(128);
        let body = format!(
            r#"{defs}{visible}<g clip-path="url(#a)">
            <rect width="24" height="24" visibility="hidden"/></g>"#
        );
        let glyph = from_str(&svg(&body)).unwrap();
        assert_eq!(layers(&glyph).split('|').count(), 128);
        assert!(!layers(&glyph).contains("clip="));
        let glyph = from_str(&svg("")).unwrap();
        assert_eq!(layers(&glyph), "fill=nonzero,fg@0:M0 0");
    }

    #[test]
    fn preserve_radial_gradient_and_clip_matrices() {
        let glyph = from_str(&svg(r##"<defs>
            <radialGradient id="p" gradientUnits="userSpaceOnUse" cx="12" cy="12" r="10"
                fx="10" fy="10" spreadMethod="reflect" gradientTransform="translate(1 2)">
                <stop offset="0" stop-color="#ff0000" stop-opacity="0.5"/>
                <stop offset="1" stop-color="#0000ff"/>
            </radialGradient>
            <clipPath id="c" transform="translate(1 2)"><path transform="scale(2 3)"
                clip-rule="evenodd" d="M0 0H4V4Z"/></clipPath>
            </defs>
            <g transform="translate(3 4)" clip-path="url(#c)">
                <rect width="10" height="10" fill="url(#p)" fill-opacity="0.5"/>
            </g>"##))
        .unwrap();
        assert_eq!(
            layers(&glyph),
            concat!(
                "clip=1,evenodd,m 2 0 0 3 4 6:M0 0L4 0L4 4Z|",
                "fill=nonzero,rad(10 10 0 12 12 10 reflect m 1 0 0 1 1 2 / 0 #ff000040 / 1 #0000ff80),m 1 0 0 1 3 4:M0 0L10 0L10 10L0 10Z"
            )
        );
        let hidden = from_str(&svg(r#"<defs><clipPath id="c">
            <rect width="20" height="20" visibility="hidden"/></clipPath></defs>
            <g clip-path="url(#c)"><rect width="24" height="24"/></g>"#))
        .unwrap();
        assert_eq!(
            layers(&hidden),
            "clip=1,nonzero:M0 0|fill=nonzero,#000000ff:M0 0L24 0L24 24L0 24Z"
        );
    }

    #[test]
    fn reject_protocol_stop_and_payload_limits() {
        let stops: String = (0..17)
            .map(|i| format!(r#"<stop offset="{}" stop-color="red"/>"#, i as f32 / 16.0))
            .collect();
        let body = format!(
            r#"<defs><linearGradient id="p">{stops}</linearGradient></defs>
            <rect width="24" height="24" fill="url(#p)"/>"#
        );
        assert!(matches!(from_str(&svg(&body)), Err(Error::Vg(_))));
        let body = format!(r#"<path d="M0 0{}"/>"#, "L1.234567 2.345678".repeat(3000));
        assert!(
            matches!(from_str(&svg(&body)), Err(Error::Vg(error)) if error.to_string() == "vg payload exceeds 32 KiB")
        );
    }
}
