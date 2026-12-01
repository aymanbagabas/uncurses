//! Typed construction of Glyph Protocol `vg` payloads.
//!
//! [`Glyph::new`] encodes layers into owned text. It checks header values,
//! framing, clip scopes, layer counts, gradient stops, and payload size.
//! The terminal validates SVG path syntax and geometric limits.
//!
//! Keep the glyph alive while a [`crate::GlyphMap`] borrows its payload.
//!
//! ```
//! use uncurses_glyph::{GlyphMap, vg::*};
//!
//! let icon = Glyph::new(
//!     [0.0, 0.0, 24.0, 24.0],
//!     &[Layer::stroke("M5 12L10 17L19 6", 2.5, Paint::Solid(Solid::Foreground(1.0)))],
//! )?;
//! let mut glyphs = GlyphMap::new();
//! let check = glyphs.insert(icon.as_payload())?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::fmt;

use uncurses::ansi::glyph::{GlyphPayload, MAX_GLYPH_PAYLOAD};

/// An invalid `vg` header, structure, or framing value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(&'static str);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Error {}

/// An owned view box and encoded layer text.
#[derive(Debug, Clone, PartialEq)]
pub struct Glyph {
    view_box: [f32; 4],
    layers: String,
}

impl Glyph {
    /// Encode one to 128 layers.
    ///
    /// Paths use SVG 2 path data. The terminal checks their syntax, segment
    /// count, bounds, and total path length.
    ///
    /// Transformed stroke widths must fit the larger view box dimension.
    /// The terminal also checks the tighter limit for `cover` and `stretch`,
    /// which use the smaller dimension selected by registration options.
    pub fn new(view_box: [f32; 4], layers: &[Layer<'_>]) -> Result<Self, Error> {
        let [_, _, w, h] = view_box;
        if !view_box.iter().all(|n| n.is_finite() && n.abs() <= 1e6)
            || w <= 0.0
            || h <= 0.0
            || f64::from(w.max(h)) / f64::from(w.min(h)) > 4096.0
        {
            return Err(Error("invalid vg view box"));
        }
        if !(1..=128).contains(&layers.len()) {
            return Err(Error("vg requires one to 128 layers"));
        }
        let mut text = String::new();
        let mut clip_end = 0;
        for (i, layer) in layers.iter().enumerate() {
            if layer.path.trim().is_empty()
                || !layer
                    .path
                    .bytes()
                    .all(|b| (0x20..=0x7e).contains(&b) && !matches!(b, b';' | b'|' | b':'))
            {
                return Err(Error("invalid vg path framing"));
            }
            if i != 0 {
                text.push('|');
            }
            match layer.operation {
                Operation::Fill { rule, paint } => {
                    text.push_str(&format!("fill={},", rule.name()));
                    paint.encode(&mut text)?;
                }
                Operation::Stroke {
                    width,
                    cap,
                    join,
                    paint,
                } => {
                    if !width.is_finite() || width <= 0.0 {
                        return Err(Error("vg stroke width must be positive and finite"));
                    }
                    let scale = layer
                        .transform
                        .map(matrix_scale)
                        .transpose()?
                        .unwrap_or(1.0);
                    if f64::from(width) * scale > f64::from(w.max(h)) {
                        return Err(Error("vg stroke width exceeds the view box size"));
                    }
                    text.push_str(&format!("stroke={width}/{}/", cap.name()));
                    match join {
                        Join::Round => text.push_str("round"),
                        Join::Bevel => text.push_str("bevel"),
                        Join::Miter(limit) => {
                            if !limit.is_finite() || !(1.0..=1000.0).contains(&limit) {
                                return Err(Error("invalid vg miter limit"));
                            }
                            text.push_str(&format!("miter{limit}"));
                        }
                    }
                    text.push(',');
                    paint.encode(&mut text)?;
                }
                Operation::Clip {
                    layers: count,
                    rule,
                } => {
                    if i < clip_end || count == 0 || i + usize::from(count) >= layers.len() {
                        return Err(Error("vg clip must cover subsequent non-clip layers"));
                    }
                    clip_end = i + usize::from(count) + 1;
                    text.push_str(&format!("clip={count},{}", rule.name()));
                }
            }
            encode_matrix(&mut text, layer.transform, ",m ")?;
            text.push(':');
            text.push_str(layer.path);
            if text.len() > MAX_GLYPH_PAYLOAD {
                return Err(Error("vg payload exceeds 32 KiB"));
            }
        }
        Ok(Self {
            view_box,
            layers: text,
        })
    }

    /// Borrow the encoded data for core writers or a [`crate::GlyphMap`].
    pub fn as_payload(&self) -> GlyphPayload<'_> {
        GlyphPayload::Vg {
            view_box: self.view_box,
            layers: &self.layers,
        }
    }
}

/// A path, its operation, and its optional affine matrix.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layer<'a> {
    /// SVG 2 path data.
    pub path: &'a str,
    /// The fill, stroke, or clip operation.
    pub operation: Operation<'a>,
    /// SVG matrix `(a b c d e f)`, from path coordinates to the view box.
    pub transform: Option<[f32; 6]>,
}

impl<'a> Layer<'a> {
    /// Fill a path with the nonzero rule.
    pub fn fill(path: &'a str, paint: Paint<'a>) -> Self {
        Self {
            path,
            operation: Operation::Fill {
                rule: Rule::NonZero,
                paint,
            },
            transform: None,
        }
    }

    /// Stroke a path with round caps and round joins.
    pub fn stroke(path: &'a str, width: f32, paint: Paint<'a>) -> Self {
        Self {
            path,
            operation: Operation::Stroke {
                width,
                cap: Cap::Round,
                join: Join::Round,
                paint,
            },
            transform: None,
        }
    }

    /// Clip the next `layers` layers with the nonzero rule.
    pub fn clip(path: &'a str, layers: u8) -> Self {
        Self {
            path,
            operation: Operation::Clip {
                layers,
                rule: Rule::NonZero,
            },
            transform: None,
        }
    }
}

/// A layer operation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Operation<'a> {
    /// Fill the path.
    Fill {
        /// The fill rule.
        rule: Rule,
        /// The fill paint.
        paint: Paint<'a>,
    },
    /// Stroke the path.
    Stroke {
        /// Positive width in path coordinates.
        width: f32,
        /// The cap at each open end.
        cap: Cap,
        /// The join between segments.
        join: Join,
        /// The stroke paint.
        paint: Paint<'a>,
    },
    /// Clip the next layers.
    Clip {
        /// Number of subsequent non-clip layers, from 1 to 127.
        layers: u8,
        /// The clip rule.
        rule: Rule,
    },
}

/// A fill or clip rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Use the nonzero winding rule.
    NonZero,
    /// Use the even-odd rule.
    EvenOdd,
}

impl Rule {
    fn name(self) -> &'static str {
        match self {
            Self::NonZero => "nonzero",
            Self::EvenOdd => "evenodd",
        }
    }
}

/// A stroke cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cap {
    /// End at the path endpoint.
    Butt,
    /// Add a semicircle.
    Round,
    /// Extend by half the stroke width.
    Square,
}

impl Cap {
    fn name(self) -> &'static str {
        match self {
            Self::Butt => "butt",
            Self::Round => "round",
            Self::Square => "square",
        }
    }
}

/// A stroke join.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Join {
    /// Use a round join.
    Round,
    /// Use a bevel join.
    Bevel,
    /// Use a miter join with a limit from 1 to 1000.
    Miter(f32),
}

/// A solid color.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Solid {
    /// The cell foreground, with alpha from 0 to 1.
    Foreground(f32),
    /// An sRGB color with unpremultiplied alpha.
    Rgba([u8; 4]),
}

impl Solid {
    fn encode(self, text: &mut String) -> Result<(), Error> {
        match self {
            Self::Foreground(alpha) => {
                unit(alpha)?;
                if alpha == 1.0 {
                    text.push_str("fg");
                } else {
                    text.push_str(&format!("fg@{alpha}"));
                }
            }
            Self::Rgba([r, g, b, a]) => {
                text.push_str(&format!("#{r:02x}{g:02x}{b:02x}{a:02x}"));
            }
        }
        Ok(())
    }
}

/// A gradient stop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stop {
    /// Offset from 0 to 1, in ascending order.
    pub offset: f32,
    /// A solid color.
    pub color: Solid,
}

/// A gradient spread method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spread {
    /// Extend the endpoint colors.
    Pad,
    /// Reflect each repetition.
    Reflect,
    /// Repeat the gradient.
    Repeat,
}

/// A fill or stroke paint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Paint<'a> {
    /// A solid color.
    Solid(Solid),
    /// A linear gradient from `(x1, y1)` to `(x2, y2)`.
    Linear {
        /// The two endpoints.
        points: [f32; 4],
        /// Gradient spread method.
        spread: Spread,
        /// Matrix from gradient coordinates to path coordinates.
        transform: Option<[f32; 6]>,
        /// Two to 16 stops.
        stops: &'a [Stop],
    },
    /// A radial gradient between two circles.
    Radial {
        /// Focal circle `(fx, fy, fr)`, then outer circle `(cx, cy, r)`.
        circles: [f32; 6],
        /// Gradient spread method.
        spread: Spread,
        /// Matrix from gradient coordinates to path coordinates.
        transform: Option<[f32; 6]>,
        /// Two to 16 stops.
        stops: &'a [Stop],
    },
}

impl Paint<'_> {
    fn encode(self, text: &mut String) -> Result<(), Error> {
        let (coordinates, spread, transform, stops): (&[f32], _, _, _) = match &self {
            Self::Solid(solid) => return solid.encode(text),
            Self::Linear {
                points,
                spread,
                transform,
                stops,
            } => {
                text.push_str("lin(");
                (points, spread, transform, stops)
            }
            Self::Radial {
                circles,
                spread,
                transform,
                stops,
            } => {
                if circles[2] < 0.0 || circles[5] < 0.0 {
                    return Err(Error("vg gradient radii must be nonnegative"));
                }
                text.push_str("rad(");
                (circles, spread, transform, stops)
            }
        };
        if !coordinates.iter().all(|n| n.is_finite()) || !(2..=16).contains(&stops.len()) {
            return Err(Error("invalid vg gradient coordinates or stop count"));
        }
        for (i, coordinate) in coordinates.iter().enumerate() {
            if i != 0 {
                text.push(' ');
            }
            text.push_str(&coordinate.to_string());
        }
        text.push_str(match spread {
            Spread::Pad => " pad",
            Spread::Reflect => " reflect",
            Spread::Repeat => " repeat",
        });
        encode_matrix(text, *transform, " m ")?;
        let mut previous = 0.0;
        for stop in *stops {
            unit(stop.offset)?;
            if stop.offset < previous {
                return Err(Error("vg gradient offsets must not decrease"));
            }
            previous = stop.offset;
            text.push_str(&format!(" / {} ", stop.offset));
            stop.color.encode(text)?;
        }
        text.push(')');
        Ok(())
    }
}

fn unit(n: f32) -> Result<(), Error> {
    if !n.is_finite() || !(0.0..=1.0).contains(&n) {
        return Err(Error("vg alpha and stop offsets must be from 0 to 1"));
    }
    Ok(())
}

fn encode_matrix(text: &mut String, matrix: Option<[f32; 6]>, prefix: &str) -> Result<(), Error> {
    let Some(matrix) = matrix else {
        return Ok(());
    };
    matrix_scale(matrix)?;
    text.push_str(prefix);
    for (i, n) in matrix.iter().enumerate() {
        if i != 0 {
            text.push(' ');
        }
        text.push_str(&n.to_string());
    }
    Ok(())
}

fn matrix_scale(matrix: [f32; 6]) -> Result<f64, Error> {
    if !matrix.iter().all(|n| n.is_finite()) {
        return Err(Error("vg matrices must be finite"));
    }
    let [a, b, c, d, _, _] = matrix.map(f64::from);
    let sum = a * a + b * b + c * c + d * d;
    let delta = (a * a + b * b - c * c - d * d).hypot(2.0 * (a * c + b * d));
    let largest = ((sum + delta) / 2.0).sqrt();
    let smallest = (a * d - b * c).abs() / largest;
    if largest > 4096.0 || !smallest.is_finite() || smallest < 1.0 / 4096.0 {
        return Err(Error("vg matrix scale is outside 1/4096 to 4096"));
    }
    Ok(largest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uncurses::ansi::glyph::{GlyphRegistration, write_glyph_register};

    const BOX: [f32; 4] = [0.0, 0.0, 24.0, 24.0];
    const FG: Paint<'static> = Paint::Solid(Solid::Foreground(1.0));

    #[test]
    fn encode_layers_and_write_through_core() {
        let stops = [
            Stop {
                offset: 0.0,
                color: Solid::Foreground(0.5),
            },
            Stop {
                offset: 1.0,
                color: Solid::Rgba([255, 0, 0, 255]),
            },
        ];
        let mut fill = Layer::fill(
            "M0 0H24V24Z",
            Paint::Linear {
                points: [0.0, 0.0, 24.0, 24.0],
                spread: Spread::Reflect,
                transform: Some([1.0, 0.0, 0.0, 1.0, 2.0, 3.0]),
                stops: &stops,
            },
        );
        fill.transform = Some([2.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        let mut stroke = Layer::stroke("M1 1L2 2", 2.0, FG);
        stroke.operation = Operation::Stroke {
            width: 2.0,
            cap: Cap::Butt,
            join: Join::Miter(4.0),
            paint: FG,
        };
        let glyph = Glyph::new(BOX, &[Layer::clip("M0 0H24V24Z", 2), fill, stroke]).unwrap();
        let mut output = Vec::new();
        write_glyph_register(
            &mut output,
            &GlyphRegistration::new('\u{100000}', glyph.as_payload()),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            concat!(
                "\x1b_25a1;r;cp=100000;fmt=vg;vb=0,0,24,24;",
                "clip=2,nonzero:M0 0H24V24Z|",
                "fill=nonzero,lin(0 0 24 24 reflect m 1 0 0 1 2 3 / 0 fg@0.5 / 1 #ff0000ff),m 2 0 0 1 0 0:M0 0H24V24Z|",
                "stroke=2/butt/miter4,fg:M1 1L2 2\x1b\\"
            )
        );
    }

    #[test]
    fn reject_invalid_structure_and_framing() {
        let fill = Layer::fill("M0 0", FG);
        for layers in [
            vec![],
            vec![fill; 129],
            vec![Layer::clip("M0 0", 1)],
            vec![Layer::clip("M0 0", 0), fill],
            vec![Layer::clip("M0 0", 2), Layer::clip("M0 0", 1), fill],
        ] {
            assert!(Glyph::new(BOX, &layers).is_err());
        }
        for path in [
            "",
            "   ",
            "M0 0;evil",
            "M0 0|fill=nonzero,fg:M0 0",
            "M0 0:",
            "M0\n0",
        ] {
            assert!(Glyph::new(BOX, &[Layer::fill(path, FG)]).is_err());
        }
        let at_limit = format!(
            "M0 0{}",
            " ".repeat(MAX_GLYPH_PAYLOAD - "fill=nonzero,fg:M0 0".len())
        );
        assert!(Glyph::new(BOX, &[Layer::fill(&at_limit, FG)]).is_ok());
        assert!(Glyph::new(BOX, &[Layer::fill(&(at_limit + " "), FG)]).is_err());
    }

    #[test]
    fn reject_invalid_headers_and_accept_radial_paint() {
        let fill = Layer::fill("M0 0", FG);
        for view_box in [
            [0.0, 0.0, 0.0, 1.0],
            [f32::NAN, 0.0, 1.0, 1.0],
            [0.0, 0.0, 1.0, 4097.0],
        ] {
            assert!(Glyph::new(view_box, &[fill]).is_err());
        }
        for matrix in [
            [0.0; 6],
            [4097.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0001, 0.0, 0.0],
            [1.0, 0.0, 0.0, 1.0, f32::INFINITY, 0.0],
        ] {
            assert!(
                Glyph::new(
                    BOX,
                    &[Layer {
                        transform: Some(matrix),
                        ..fill
                    }]
                )
                .is_err()
            );
        }
        assert!(
            Glyph::new(
                BOX,
                &[Layer {
                    transform: Some([4096.0, 0.0, 0.0, 1.0 / 4096.0, 0.0, 0.0]),
                    ..fill
                }]
            )
            .is_ok()
        );
        for width in [0.0, -1.0, f32::NAN, 30.0] {
            assert!(Glyph::new(BOX, &[Layer::stroke("M0 0", width, FG)]).is_err());
        }
        for (transform, width, valid) in [
            ([1.0, 0.0, 1.0, 1.0, 0.0, 0.0], 16.0, false),
            ([2.0, 0.0, 0.0, 1.0, 0.0, 0.0], 12.0, true),
            ([0.5, 0.0, 0.0, 0.5, 0.0, 0.0], 30.0, true),
        ] {
            let layer = Layer {
                transform: Some(transform),
                ..Layer::stroke("M0 0L1 1", width, FG)
            };
            assert_eq!(Glyph::new(BOX, &[layer]).is_ok(), valid);
        }
        let stops = [
            Stop {
                offset: 0.0,
                color: Solid::Foreground(1.0),
            },
            Stop {
                offset: 1.0,
                color: Solid::Foreground(0.0),
            },
        ];
        fn radial(stops: &[Stop], radius: f32) -> Paint<'_> {
            Paint::Radial {
                circles: [0.0, 0.0, 0.0, 12.0, 12.0, radius],
                spread: Spread::Repeat,
                transform: None,
                stops,
            }
        }
        let glyph = Glyph::new(BOX, &[Layer::fill("M0 0", radial(&stops, 12.0))]).unwrap();
        assert_eq!(
            glyph.layers,
            "fill=nonzero,rad(0 0 0 12 12 12 repeat / 0 fg / 1 fg@0):M0 0"
        );
        for invalid in [
            vec![stops[0]],
            stops.into_iter().rev().collect(),
            vec![stops[0]; 17],
            vec![
                Stop {
                    offset: f32::NAN,
                    ..stops[0]
                },
                stops[1],
            ],
            vec![
                Stop {
                    color: Solid::Foreground(2.0),
                    ..stops[0]
                },
                stops[1],
            ],
        ] {
            assert!(Glyph::new(BOX, &[Layer::fill("M0 0", radial(&invalid, 12.0))]).is_err());
        }
        assert!(Glyph::new(BOX, &[Layer::fill("M0 0", radial(&stops, -1.0))]).is_err());
    }
}
