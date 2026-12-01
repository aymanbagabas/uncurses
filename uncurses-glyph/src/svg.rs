//! Convert a supported SVG subset to an owned [`vg::Glyph`].
//!
//! Enable the `svg` feature. [`from_str`] accepts basic shapes, paths,
//! presentation attributes, transforms, linear and radial gradients, and
//! single-path clips. The initial SVG `color` follows the terminal foreground.
//! Explicit colors remain fixed sRGB colors.
//!
//! The converter reports unsupported elements and attributes before `usvg`
//! can discard them. It supports opacity on a single paint layer and reports
//! multi-layer group opacity, nested clips, and compound clips as unsupported.
//! Use presentation attributes for styles.
//! `usvg` applies SVG error recovery to supported attribute values.
//! Image resolvers are disabled, and references stay within the document.
//! Visible content outside the SVG viewport receives a rectangular clip.
//! Existing clips remain independent when their visible bounds fit the viewport.
//! A required nested clip, or more than 128 layers, reports an error.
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

use std::collections::BTreeSet;
use std::fmt;

use usvg::tiny_skia_path::{PathSegment, PathStroker, Rect};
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
    let (source, foreground) = foreground_source(source, &document)?;
    let document = usvg::roxmltree::Document::parse(&source).map_err(Error::Xml)?;
    let options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_xmltree(&document, &options).map_err(Error::Svg)?;
    let width = tree.size().width();
    let height = tree.size().height();
    let viewport = Rect::from_xywh(0.0, 0.0, width, height)
        .ok_or_else(|| unsupported("invalid viewport bounds"))?;
    let mut prepared = Vec::new();
    collect(tree.root(), None, viewport, &mut prepared)?;
    if prepared.is_empty() {
        // A moveto preserves a valid SVG that paints no visible content.
        return Glyph::new(
            [0.0, 0.0, width, height],
            &[Layer::fill("M0 0", Paint::Solid(Solid::Foreground(0.0)))],
        )
        .map_err(Error::Vg);
    }
    for layer in &mut prepared {
        layer.stops = match layer.kind {
            Kind::Fill(fill) => stops(
                fill.paint(),
                fill.opacity().get() * layer.opacity,
                foreground,
            )?,
            Kind::Stroke(stroke) => stops(
                stroke.paint(),
                stroke.opacity().get() * layer.opacity,
                foreground,
            )?,
            Kind::Clip(..) => Vec::new(),
        };
    }
    let paths: Vec<_> = prepared.iter().map(|layer| path_data(layer.path)).collect();
    let viewport_path = format!("M0 0H{width}V{height}H0Z");
    let mut layers = Vec::new();
    let mut start = 0;
    while start < prepared.len() {
        let (end, clip) = match prepared[start].kind {
            Kind::Clip(count, _) => (
                start + usize::from(count) + 1,
                Some(prepared[start].bounds()?),
            ),
            _ => (
                (start..prepared.len())
                    .find(|&i| matches!(prepared[i].kind, Kind::Clip(..)))
                    .unwrap_or(prepared.len()),
                None,
            ),
        };
        let mut crosses_viewport = false;
        for layer in &prepared[start + usize::from(clip.is_some())..end] {
            let bounds = layer.bounds()?;
            let bounds = match clip {
                Some(clip) => clip.intersect(&bounds),
                None => Some(bounds),
            };
            crosses_viewport |= bounds.is_some_and(|bounds| !contains(viewport, bounds));
        }
        if crosses_viewport {
            if clip.is_some() {
                return Err(unsupported(
                    "viewport clipping requires an additional clip layer",
                ));
            }
            let count = u8::try_from(end - start).map_err(|_| unsupported("clip layer count"))?;
            layers.push(Layer::clip(&viewport_path, count));
        }
        for i in start..end {
            layers.push(prepared[i].as_layer(&paths[i], foreground)?);
        }
        start = end;
    }
    Glyph::new([0.0, 0.0, width, height], &layers).map_err(Error::Vg)
}

fn contains(outer: Rect, inner: Rect) -> bool {
    inner.left() >= outer.left()
        && inner.top() >= outer.top()
        && inner.right() <= outer.right()
        && inner.bottom() <= outer.bottom()
}

fn foreground_source(
    source: &str,
    document: &usvg::roxmltree::Document<'_>,
) -> Result<(String, usvg::Color), Error> {
    // Reserve every literal and fallback color before choosing an internal marker.
    // usvg resolves inheritance; only the injected initial color maps back to fg.
    let mut colors = BTreeSet::from([0]);
    for node in document.descendants().filter(|node| node.is_element()) {
        for attribute in node.attributes() {
            let color = match svgtypes::Paint::from_str(attribute.value()) {
                Ok(svgtypes::Paint::Color(color))
                | Ok(svgtypes::Paint::FuncIRI(_, Some(svgtypes::PaintFallback::Color(color)))) => {
                    color
                }
                _ => continue,
            };
            colors.insert(u32::from_be_bytes([0, color.red, color.green, color.blue]));
        }
    }
    let marker = (1..=0xffffff)
        .find(|value| !colors.contains(value))
        .ok_or_else(|| unsupported("no unused foreground marker color"))?;
    let [_, red, green, blue] = marker.to_be_bytes();
    let foreground = usvg::Color::new_rgb(red, green, blue);
    let value = format!("#{marker:06x}");
    let root = document.root_element();
    let mut source = source.to_owned();
    if let Some(attribute) = root.attribute_node("color") {
        if attribute.value().parse::<svgtypes::Color>().is_err() {
            source.replace_range(attribute.range_value(), &value);
        }
    } else {
        let start = root.range().start;
        let end = source[start..]
            .find(|ch: char| ch.is_ascii_whitespace() || ch == '/' || ch == '>')
            .ok_or_else(|| unsupported("invalid root element"))?;
        source.insert_str(start + end, &format!(" color=\"{value}\""));
    }
    Ok((source, foreground))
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
            if (attribute.namespace().is_none()
                && (name == "class" || name.starts_with("aria-") || name.starts_with("data-")))
                || (attribute.namespace() == Some("http://www.w3.org/XML/1998/namespace")
                    && name == "space")
            {
                continue;
            }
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
    opacity: f32,
    stops: Vec<Stop>,
}

impl Prepared<'_> {
    fn as_layer<'a>(&'a self, path: &'a str, foreground: usvg::Color) -> Result<Layer<'a>, Error> {
        let operation = match self.kind {
            Kind::Clip(layers, rule) => Operation::Clip { layers, rule },
            Kind::Fill(fill) => Operation::Fill {
                rule: rule(fill.rule()),
                paint: paint(
                    fill.paint(),
                    fill.opacity().get() * self.opacity,
                    &self.stops,
                    foreground,
                )?,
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
                    paint: paint(
                        stroke.paint(),
                        stroke.opacity().get() * self.opacity,
                        &self.stops,
                        foreground,
                    )?,
                }
            }
        };
        Ok(Layer {
            path,
            operation,
            transform: matrix(self.transform),
        })
    }

    fn bounds(&self) -> Result<Rect, Error> {
        let path = match self.kind {
            Kind::Stroke(stroke) => self
                .path
                .data()
                .stroke(
                    &stroke.to_tiny_skia(),
                    PathStroker::compute_resolution_scale(&self.transform),
                )
                .ok_or_else(|| unsupported("stroke outline bounds"))?,
            _ => self.path.data().clone(),
        };
        path.transform(self.transform)
            .and_then(|path| path.compute_tight_bounds())
            .ok_or_else(|| unsupported("transformed path bounds"))
    }
}

fn collect<'a>(
    group: &'a usvg::Group,
    clip_bounds: Option<Rect>,
    viewport: Rect,
    output: &mut Vec<Prepared<'a>>,
) -> Result<(), Error> {
    if group.opacity().get() == 0.0 {
        return Ok(());
    }
    if group.blend_mode() != usvg::BlendMode::Normal
        || group.mask().is_some()
        || !group.filters().is_empty()
    {
        return Err(unsupported("group compositing"));
    }
    let start = output.len();
    let (clip_index, clip_bounds) = if let Some(clip) = group.clip_path() {
        if clip_bounds.is_some() || clip.clip_path().is_some() {
            return Err(unsupported("nested clips"));
        }
        let path = single_clip_path(clip.root())?;
        if !path.is_visible() {
            return Ok(());
        }
        let fill = path.fill().ok_or_else(|| unsupported("empty clip fill"))?;
        let index = output.len();
        let layer = Prepared {
            path,
            transform: group
                .abs_transform()
                .pre_concat(clip.transform())
                .pre_concat(path.abs_transform()),
            kind: Kind::Clip(0, rule(fill.rule())),
            opacity: 1.0,
            stops: Vec::new(),
        };
        let bounds = layer.bounds()?;
        if bounds.intersect(&viewport).is_none() {
            return Ok(());
        }
        output.push(layer);
        (Some(index), Some(bounds))
    } else {
        (None, clip_bounds)
    };
    for node in group.children() {
        match node {
            Node::Group(child) => collect(child, clip_bounds, viewport, output)?,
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
                    let visible = match kind {
                        Kind::Fill(fill) => visible_paint(fill.paint(), fill.opacity().get()),
                        Kind::Stroke(stroke) => {
                            visible_paint(stroke.paint(), stroke.opacity().get())
                        }
                        Kind::Clip(..) => unreachable!(),
                    };
                    if !visible {
                        continue;
                    }
                    let layer = Prepared {
                        path,
                        transform: path.abs_transform(),
                        kind,
                        opacity: 1.0,
                        stops: Vec::new(),
                    };
                    let bounds = layer.bounds()?;
                    if bounds.intersect(&viewport).is_none()
                        || clip_bounds.is_some_and(|clip| clip.intersect(&bounds).is_none())
                    {
                        continue;
                    }
                    output.push(layer);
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
    if group.opacity().get() != 1.0 {
        if output[start..]
            .iter()
            .filter(|layer| !matches!(layer.kind, Kind::Clip(..)))
            .count()
            > 1
        {
            return Err(unsupported("group opacity"));
        }
        for layer in &mut output[start..] {
            layer.opacity *= group.opacity().get();
        }
    }
    Ok(())
}

fn visible_paint(paint: &usvg::Paint, opacity: f32) -> bool {
    opacity > 0.0
        && match paint {
            usvg::Paint::LinearGradient(gradient) => gradient
                .stops()
                .iter()
                .any(|stop| stop.opacity().get() > 0.0),
            usvg::Paint::RadialGradient(gradient) => gradient
                .stops()
                .iter()
                .any(|stop| stop.opacity().get() > 0.0),
            _ => true,
        }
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

fn color(color: usvg::Color, opacity: f32, foreground: usvg::Color) -> Solid {
    if color == foreground {
        return Solid::Foreground(opacity);
    }
    Solid::Rgba([
        color.red,
        color.green,
        color.blue,
        (opacity * 255.0).round() as u8,
    ])
}

fn stops(paint: &usvg::Paint, opacity: f32, foreground: usvg::Color) -> Result<Vec<Stop>, Error> {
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
            color: color(stop.color(), stop.opacity().get() * opacity, foreground),
        })
        .collect())
}

fn paint<'a>(
    paint: &usvg::Paint,
    opacity: f32,
    stops: &'a [Stop],
    foreground: usvg::Color,
) -> Result<Paint<'a>, Error> {
    let gradient: &usvg::BaseGradient = match paint {
        usvg::Paint::Color(c) => return Ok(Paint::Solid(color(*c, opacity, foreground))),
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
    fn current_color_preserves_inheritance_literals_and_gradient_stops() {
        let glyph = from_str(&svg(r##"
            <path d="M1 1L2 2" fill="none" stroke="currentColor"/>
            <rect x="3" y="3" width="2" height="2" fill="#000001"/>
            <g color="red"><rect x="6" y="6" width="2" height="2" fill="currentColor"/></g>
            <rect x="12" y="12" width="2" height="2" fill="url(#missing) #000002"/>
            <defs><linearGradient id="p">
                <stop offset="0" stop-color="currentColor"/>
                <stop offset="1" stop-color="#000000"/>
            </linearGradient></defs>
            <rect x="9" y="9" width="2" height="2" fill="url(#p)"/>
        "##))
        .unwrap();
        let text = layers(&glyph);
        assert!(text.contains("stroke=1/butt/miter4,fg:"), "{text}");
        assert!(text.contains("fill=nonzero,#000001ff:"), "{text}");
        assert!(text.contains("fill=nonzero,#ff0000ff:"), "{text}");
        assert!(text.contains("fill=nonzero,#000002ff:"), "{text}");
        assert!(text.contains("/ 0 fg / 1 #000000ff)"), "{text}");
        let explicit = from_str(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" color="blue">
            <rect width="4" height="4" fill="currentColor"/></svg>"#,
        )
        .unwrap();
        assert!(layers(&explicit).starts_with("fill=nonzero,#0000ffff:"));
        let inherited = from_str(
            r#"<s:svg xmlns:s="http://www.w3.org/2000/svg" width="24" height="24" color='inherit'>
            <s:rect width="4" height="4" fill="currentColor"/></s:svg>"#,
        )
        .unwrap();
        assert!(layers(&inherited).starts_with("fill=nonzero,fg:"));
    }

    #[test]
    fn viewport_clips_use_transformed_geometry_and_existing_clips() {
        let defs = r#"<defs><clipPath id="c"><rect width="24" height="24"/></clipPath></defs>"#;
        let clipped = format!(
            r#"{defs}<g clip-path="url(#c)">
            <circle cx="12" cy="26" r="16"/></g>"#
        );
        let glyph = from_str(&svg(&clipped)).unwrap();
        assert_eq!(layers(&glyph).matches("clip=").count(), 1);
        let rotated = format!(
            r#"{defs}<g clip-path="url(#c)">
            <path d="M12 2L22 12L12 22L2 12Z" transform="rotate(45 12 12)"/></g>"#
        );
        let glyph = from_str(&svg(&rotated)).unwrap();
        assert_eq!(layers(&glyph).matches("clip=").count(), 1);
        let mixed = format!(
            r#"<rect x="-2" y="2" width="4" height="4"/>
            {defs}<g clip-path="url(#c)"><rect width="4" height="4"/></g>"#
        );
        let glyph = from_str(&svg(&mixed)).unwrap();
        assert_eq!(layers(&glyph).matches("clip=1,").count(), 2);
    }

    #[test]
    fn invisible_paints_do_not_consume_layers_or_clip_coverage() {
        let hidden = r#"<rect width="24" height="24" fill-opacity="0"/>"#.repeat(129);
        let glyph = from_str(&svg(&format!(
            r#"{hidden}
            <rect x="-500" y="-500" width="2" height="2"/>
            <rect width="4" height="4" fill="red"/>"#
        )))
        .unwrap();
        assert_eq!(layers(&glyph), "fill=nonzero,#ff0000ff:M0 0L4 0L4 4L0 4Z");
        let glyph = from_str(&svg(
            r#"<path d="M-1 5L-1 10" fill="none" stroke="red" stroke-width="4"/>"#,
        ))
        .unwrap();
        assert!(layers(&glyph).starts_with("clip=1,nonzero:M0 0H24V24H0Z|stroke=4/"));
    }

    #[test]
    fn single_paint_opacity_folds_into_alpha() {
        let glyph = from_str(&svg(
            r#"<rect width="4" height="4" fill="red" opacity="0.5"/>"#,
        ))
        .unwrap();
        assert_eq!(layers(&glyph), "fill=nonzero,#ff000080:M0 0L4 0L4 4L0 4Z");
        let glyph = from_str(&svg(r#"<g opacity="0"><rect width="24" height="24"/>
            <rect width="12" height="12"/></g>"#))
        .unwrap();
        assert_eq!(layers(&glyph), "fill=nonzero,fg@0:M0 0");
    }

    #[test]
    fn metadata_does_not_change_paint() {
        let bare = from_str(&svg(r#"<rect width="4" height="4"/>"#)).unwrap();
        let annotated = from_str(&svg(r#"<rect width="4" height="4" class="lucide"
            aria-hidden="true" data-icon="check" xml:space="preserve"/>"#))
        .unwrap();
        assert_eq!(annotated, bare);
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
            text.ends_with("stroke=2/round/round,fg@0.75:M5 12L10 17L19 6"),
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
                r#"<path vector-effect="non-scaling-stroke" d="M0 0H24V24Z"/>"#,
                "attribute vector-effect",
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
        assert!(matches!(
            from_str(
                r#"<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
                <svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"/>"#
            ),
            Err(Error::Xml(_))
        ));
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
        for body in [
            r#"<defs><clipPath id="c">
            <rect x="-4" y="-4" width="32" height="32" visibility="hidden"/></clipPath></defs>
            <g clip-path="url(#c)"><rect x="-4" y="-4" width="32" height="32"/></g>"#,
            r#"<defs><clipPath id="c">
            <rect width="20" height="20" visibility="hidden"/></clipPath></defs>
            <g clip-path="url(#c)"><rect width="24" height="24"/></g>"#,
        ] {
            let hidden = from_str(&svg(body)).unwrap();
            assert_eq!(layers(&hidden), "fill=nonzero,fg@0:M0 0");
        }
    }

    #[test]
    fn reject_protocol_stop_and_payload_limits() {
        for (attributes, expected) in [
            (
                "stroke-width=\"100\"",
                "vg stroke width exceeds the view box size",
            ),
            ("stroke-miterlimit=\"2000\"", "invalid vg miter limit"),
        ] {
            let body = format!(r#"<path d="M1 1L4 1L4 4" fill="none" stroke="red" {attributes}/>"#);
            assert!(matches!(
                from_str(&svg(&body)),
                Err(Error::Vg(error)) if error.to_string() == expected
            ));
        }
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
