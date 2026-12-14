use super::{
    SymbolSet,
    catalog::{self, Glyph},
};
use crate::{FilterType, Fit, Protocol, Renderer};
use crate::{ImageOptions, image::Source};
use std::{collections::BTreeSet, io};
use uncurses::buffer::{Surface, SurfaceMut};
use uncurses::cell::Cell;
use uncurses::color::{Color, Profile};
use uncurses::layout::{Position, Size};
use uncurses::screen::Screen;
use uncurses::style::Style;
use uncurses::text::{TextSurface, WidthMode, WidthPolicy};

#[test]
fn symbol_queries_follow_the_screen_policy_without_output() {
    let mut screen = Screen::new(Vec::new(), (2, 1));
    let narrow_half: SymbolSet = "u2580-wide".parse().unwrap();
    for (mode, wide) in catalog::POLICIES {
        let policy = WidthPolicy::new(mode, wide);
        screen.set_grapheme_clusters(mode == WidthMode::Grapheme);
        screen.set_ambiguous_wide(wide);
        assert_eq!(narrow_half.contains('\u{2580}', policy), !wide);
        assert_eq!(narrow_half.is_empty(policy), wide);
        for symbols in [SymbolSet::NONE, SymbolSet::NARROW, SymbolSet::WIDE] {
            assert_eq!(
                symbols.is_empty(policy),
                symbols.is_empty_with_policy(mode, wide)
            );
            for glyph in catalog::glyphs(mode, wide) {
                assert_eq!(
                    symbols.contains(glyph.character, policy),
                    symbols.contains_with_policy(glyph.character, mode, wide),
                );
            }
        }
    }
    assert!(screen.writer().is_empty());
}

#[test]
fn screen_symbols_follow_ambiguous_width_policy() {
    let image = Source::from_rgb(8, 8, vec![255; 8 * 8 * 3]).unwrap();
    let mut screen = Screen::new(Vec::new(), (5, 1));
    for eaw_wide in [false, true, false] {
        screen.set_ambiguous_wide(eaw_wide);
        screen.clear();
        image
            .symbols((5, 1).into(), &options(), "u2580".parse().unwrap(), &screen)
            .unwrap()
            .draw(&mut screen, Position::ORIGIN);
        let cell = screen.cell(Position::ORIGIN).unwrap();
        assert_eq!(cell.content(), "\u{2580}");
        assert_eq!(u16::from(cell.width()), screen.str_width(cell.content()));
        screen.render().unwrap();
    }
}

#[test]
fn screen_symbols_follow_grapheme_measurement() {
    let image = glyph_image(glyph('\u{25b6}'));
    let mut screen = Screen::new(Vec::new(), (2, 1));
    screen.set_ambiguous_wide(true);
    for grapheme in [false, true, false] {
        screen.set_grapheme_clusters(grapheme);
        screen.clear();
        image
            .symbols((2, 1).into(), &options(), "u25b6".parse().unwrap(), &screen)
            .unwrap()
            .draw(&mut screen, Position::ORIGIN);
        let cell = screen.cell(Position::ORIGIN).unwrap();
        assert_eq!(cell.content(), "\u{25b6}");
        assert_eq!(cell.width(), if grapheme { 1 } else { 2 });
        assert_eq!(u16::from(cell.width()), screen.str_width(cell.content()));
        screen.render().unwrap();
    }
}

#[test]
fn catalogs_measure_classify_and_stretch_glyphs_for_each_policy() {
    for (mode, eaw_wide) in catalog::POLICIES {
        let glyphs = catalog::glyphs(mode, eaw_wide);
        assert_eq!(
            glyphs.iter().map(|g| g.character).collect::<Vec<_>>(),
            catalog::GLYPHS
                .iter()
                .map(|g| g.character)
                .collect::<Vec<_>>()
        );
        for g in glyphs {
            let text = g.character.to_string();
            assert_eq!(g.width, mode.grapheme_width(&text, eaw_wide), "{text:?}");
            assert_eq!(
                SymbolSet::NARROW.contains_with_policy(g.character, mode, eaw_wide),
                g.width == 1
            );
            assert_eq!(
                SymbolSet::WIDE.contains_with_policy(g.character, mode, eaw_wide),
                g.width == 2
            );
            let original = glyph(g.character);
            if g.width == original.width {
                assert_eq!(g.mask, original.mask, "{text:?}");
            } else {
                assert_eq!((original.width, g.width), (1, 2), "{text:?}");
                for y in 0..8 {
                    for x in 0..16 {
                        let actual = (g.mask[x / 8] >> (y * 8 + x % 8)) & 1;
                        let expected = (original.mask[0] >> (y * 8 + x / 2)) & 1;
                        assert_eq!(actual, expected, "{text:?} ({x}, {y})");
                    }
                }
            }
        }
    }
    let left = catalog::glyphs(WidthMode::Wc, true)
        .iter()
        .find(|g| g.character == '\u{258c}')
        .unwrap();
    assert_eq!(left.mask, [u64::MAX, 0]);
}

#[test]
fn composed_selectors_keep_width_policy_until_rendering() {
    let block_without_wide: SymbolSet = "block-wide".parse().unwrap();
    let upper_without_wide: SymbolSet = "u2580-wide".parse().unwrap();
    let mixed: SymbolSet = "narrow+[\u{2580}]-wide".parse().unwrap();
    assert_eq!(SymbolSet::ALL - SymbolSet::WIDE, SymbolSet::NARROW);
    assert_eq!(mixed, SymbolSet::NARROW);
    assert_ne!(
        SymbolSet::NARROW,
        SymbolSet::ALL - "u3040..u309f".parse().unwrap()
    );
    for (mode, eaw_wide) in catalog::POLICIES {
        assert_eq!(
            block_without_wide.contains_with_policy('\u{2580}', mode, eaw_wide),
            !eaw_wide
        );
        assert!(block_without_wide.contains_with_policy(' ', mode, eaw_wide));
        assert_eq!(
            upper_without_wide.is_empty_with_policy(mode, eaw_wide),
            eaw_wide
        );
        for glyph in catalog::glyphs(mode, eaw_wide) {
            assert_eq!(
                mixed.contains_with_policy(glyph.character, mode, eaw_wide),
                glyph.width == 1
            );
        }
    }
}

#[test]
fn direct_and_screen_symbols_agree_across_policies_profiles_and_odd_sizes() {
    let pixels = glyph_pixels(glyph('\u{2580}'));
    let image = Source::from_dynamic(&pixels).unwrap();
    for (mode, eaw_wide) in catalog::POLICIES {
        for profile in [
            Profile::TrueColor,
            Profile::Ansi256,
            Profile::Ansi,
            Profile::Ascii,
        ] {
            for symbols in [
                SymbolSet::DEFAULT,
                SymbolSet::UPPER_LOWER,
                SymbolSet::LEFT_RIGHT,
                SymbolSet::NARROW,
                SymbolSet::WIDE,
                SymbolSet::ALL - SymbolSet::WIDE,
            ] {
                for width in [1, 2, 3, 5] {
                    for dither in [false, true] {
                        let opts = ImageOptions {
                            dither,
                            symbols: symbols.clone(),
                            ..options()
                        };
                        let saved = opts.clone();
                        let size = Size::new(width, 2);
                        let mut screen = Screen::new(Vec::new(), (width + 2, 2));
                        screen.set_ambiguous_wide(eaw_wide);
                        screen.set_grapheme_clusters(mode == WidthMode::Grapheme);
                        screen.set_color_profile(profile);
                        screen.set_str((width + 1, 0), "!", Style::default());
                        Renderer::with_protocol(Protocol::Symbols)
                            .draw(&mut screen, &pixels, size, (1, 0), &opts)
                            .unwrap();
                        let direct = image
                            .symbols_with_policy(
                                size,
                                (8, 16).into(),
                                &opts,
                                profile,
                                symbols.clone(),
                                mode,
                                eaw_wide,
                            )
                            .unwrap();
                        for y in 0..size.height {
                            let mut x = 0;
                            while x < width {
                                let cell = direct.cell((x, y).into()).unwrap();
                                assert_eq!(Some(cell), screen.cell((x + 1, y).into()));
                                assert!(!cell.is_continuation());
                                assert!(x + u16::from(cell.width()) <= width);
                                if !cell.is_blank() {
                                    assert_eq!(
                                        cell.width(),
                                        mode.grapheme_width(cell.content(), eaw_wide)
                                    );
                                    assert!(symbols.contains_with_policy(
                                        cell.content().chars().next().unwrap(),
                                        mode,
                                        eaw_wide
                                    ));
                                }
                                if cell.width() == 2 {
                                    assert!(
                                        direct.cell((x + 1, y).into()).unwrap().is_continuation()
                                    );
                                    assert!(
                                        screen.cell((x + 2, y).into()).unwrap().is_continuation()
                                    );
                                }
                                x += u16::from(cell.width());
                            }
                            assert_eq!(x, width);
                        }
                        assert_eq!(screen.cell((width + 1, 0).into()).unwrap().content(), "!");
                        assert_eq!(opts, saved);
                        screen.render().unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn ambiguous_half_blocks_use_two_cells_and_keep_their_shape() {
    let expected = catalog::glyphs(WidthMode::Wc, true)
        .iter()
        .find(|g| g.character == '\u{2580}')
        .unwrap();
    let image = glyph_image(expected);
    let opts = ImageOptions {
        dither: false,
        ..options()
    };
    for (mode, eaw_wide) in catalog::POLICIES {
        for profile in [Profile::TrueColor, Profile::Ascii] {
            let cells = image
                .symbols_with_policy(
                    Size::new(2, 1),
                    (8, 16).into(),
                    &opts,
                    profile,
                    SymbolSet::UPPER_LOWER,
                    mode,
                    eaw_wide,
                )
                .unwrap();
            let first = cells.cell(Position::ORIGIN).unwrap();
            assert_eq!(first.content(), "\u{2580}");
            assert_eq!(first.width(), if eaw_wide { 2 } else { 1 });
            assert_eq!(
                cells.cell((1, 0).into()).unwrap().is_continuation(),
                eaw_wide
            );
            if profile == Profile::TrueColor {
                assert_eq!(first.style().fg, Some(Color::Rgb(255, 255, 255)));
                assert_eq!(first.style().bg, Some(Color::Rgb(0, 0, 0)));
            }
        }
    }
}

#[test]
fn a_policy_dependent_empty_selection_preserves_the_screen() {
    let image = glyph_image(glyph('\u{2580}'));
    let mut screen = Screen::new(Vec::new(), (3, 1));
    screen.set_ambiguous_wide(true);
    screen.set_str((0, 0), "old", Style::default());
    let err = image
        .symbols(
            (3, 1).into(),
            &options(),
            "u2580-wide".parse().unwrap(),
            &screen,
        )
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(screen.cell(Position::ORIGIN).unwrap().content(), "o");
    assert!(screen.writer().is_empty());
}

fn options() -> ImageOptions {
    ImageOptions {
        fit: Fit::Stretch,
        filter: FilterType::Nearest,
        ..Default::default()
    }
}

#[test]
fn undithered_dark_pixels_use_ansi256_colors() {
    let image = Source::from_rgb(1, 1, vec![5, 5, 5]).unwrap();
    let options = ImageOptions {
        dither: false,
        ..Default::default()
    };
    for symbols in [SymbolSet::UPPER_LOWER, SymbolSet::BRAILLE] {
        let cells = image
            .symbols_with_policy(
                Size::new(1, 1),
                (8, 16).into(),
                &options,
                Profile::Ansi256,
                symbols,
                WidthMode::Wc,
                false,
            )
            .unwrap();
        let style = cells.cell(Position::ORIGIN).unwrap().style();
        assert!(style.fg == Some(Color::Indexed(232)) || style.bg == Some(Color::Indexed(232)));
    }
}

#[test]
fn dither_palettes_hold_only_colors_that_the_profile_emits() {
    for profile in [Profile::Ansi, Profile::Ansi256] {
        for [r, g, b] in super::render::dither_palette(profile) {
            let color = profile.convert(Color::Rgb(r, g, b)).unwrap();
            assert_eq!(color.to_rgb(), (r, g, b), "{profile:?}");
        }
    }
}

#[test]
fn dithering_changes_monochrome_symbols_but_preserves_truecolor_and_options() {
    use uncurses::text::Encode;
    let encoded = |buffer: uncurses::buffer::Buffer| {
        let mut bytes = Vec::new();
        buffer.encode_with(&mut bytes, Profile::TrueColor).unwrap();
        bytes
    };
    let gradient = (0..8u8)
        .flat_map(|_| (0..16u8).flat_map(|x| [x * 16; 3]))
        .collect();
    let image = Source::from_rgb(16, 8, gradient).unwrap();
    for symbols in [SymbolSet::BRAILLE, SymbolSet::UPPER_LOWER] {
        let size = Size::new(8, 4);
        let mut options = options();
        options.dither = false;
        let plain = image
            .symbols_with_policy(
                size,
                (8, 16).into(),
                &options,
                Profile::Ascii,
                symbols.clone(),
                WidthMode::Wc,
                false,
            )
            .map(encoded)
            .unwrap();
        let color = image
            .symbols_with_policy(
                size,
                (8, 16).into(),
                &options,
                Profile::TrueColor,
                symbols.clone(),
                WidthMode::Wc,
                false,
            )
            .map(encoded)
            .unwrap();
        {
            options.dither = true;
            let before = options.clone();
            let cells = image
                .symbols_with_policy(
                    size,
                    (8, 16).into(),
                    &options,
                    Profile::Ascii,
                    symbols.clone(),
                    WidthMode::Wc,
                    false,
                )
                .map(encoded)
                .unwrap();
            assert_ne!(cells, plain);
            assert_eq!(
                cells,
                image
                    .symbols_with_policy(
                        size,
                        (8, 16).into(),
                        &options,
                        Profile::Ascii,
                        symbols.clone(),
                        WidthMode::Wc,
                        false
                    )
                    .map(encoded)
                    .unwrap()
            );
            assert_eq!(
                color,
                image
                    .symbols_with_policy(
                        size,
                        (8, 16).into(),
                        &options,
                        Profile::TrueColor,
                        symbols.clone(),
                        WidthMode::Wc,
                        false
                    )
                    .map(encoded)
                    .unwrap()
            );
            assert_eq!(options, before);
        }
    }
}

fn glyph_image(glyph: &Glyph) -> Source {
    Source::new(glyph_pixels(glyph)).unwrap()
}

fn glyph_pixels(glyph: &Glyph) -> image::DynamicImage {
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_fn(
        u32::from(glyph.width) * 8,
        8,
        |x, y| {
            let value = if glyph.mask[(x / 8) as usize] & (1 << (y * 8 + x % 8)) != 0 {
                255
            } else {
                0
            };
            image::Rgba([value, value, value, 255])
        },
    ))
}

fn glyph(character: char) -> &'static Glyph {
    catalog::GLYPHS
        .iter()
        .find(|g| g.character == character)
        .unwrap()
}

#[test]
fn every_manual_class_selects_real_glyphs() {
    for name in [
        "all",
        "space",
        "solid",
        "stipple",
        "block",
        "border",
        "diagonal",
        "dot",
        "quad",
        "half",
        "left_right",
        "upper_lower",
        "inverted",
        "braille",
        "technical",
        "geometric",
        "ascii",
        "legacy",
        "sextant",
        "wedge",
        "wide",
        "narrow",
        "octant",
        "alpha",
        "digit",
        "alnum",
        "latin",
        "default",
    ] {
        let selection: SymbolSet = name.parse().unwrap();
        assert!(
            !selection.is_empty_with_policy(WidthMode::Wc, false),
            "{name}"
        );
        let selected = catalog::GLYPHS
            .iter()
            .find(|g| {
                selection.contains_with_policy(g.character, WidthMode::Wc, false) && g.mask[0] != 0
            })
            .or_else(|| {
                catalog::GLYPHS
                    .iter()
                    .find(|g| selection.contains_with_policy(g.character, WidthMode::Wc, false))
            })
            .unwrap();
        for profile in [
            Profile::TrueColor,
            Profile::Ansi256,
            Profile::Ansi,
            Profile::Ascii,
            Profile::Disabled,
        ] {
            let image = glyph_image(selected);
            let cells = image
                .symbols_with_policy(
                    Size::new(u16::from(selected.width), 1),
                    (8, 16).into(),
                    &options(),
                    profile,
                    selection.clone(),
                    WidthMode::Wc,
                    false,
                )
                .unwrap();
            let cell = cells.cell(Position::ORIGIN).unwrap();
            assert!(
                selection.contains_with_policy(
                    cell.content().chars().next().unwrap(),
                    WidthMode::Wc,
                    false
                ),
                "{name}: {cell:?}"
            );
            if profile < Profile::Ansi {
                assert_eq!(cell.style(), Style::default());
            } else {
                assert_eq!(profile.convert(cell.style().fg.unwrap()), cell.style().fg);
                assert_eq!(profile.convert(cell.style().bg.unwrap()), cell.style().bg);
            }
        }
    }
    assert!(
        "none"
            .parse::<SymbolSet>()
            .unwrap()
            .is_empty_with_policy(WidthMode::Wc, false)
    );
}

#[test]
fn selectors_apply_ordered_glyph_set_operations() {
    for (name, selection, glyphs) in [
        (
            "upper_lower",
            SymbolSet::UPPER_LOWER,
            ['\u{2580}', '\u{2584}'],
        ),
        (
            "left_right",
            SymbolSet::LEFT_RIGHT,
            ['\u{258c}', '\u{2590}'],
        ),
    ] {
        assert_eq!(name.parse::<SymbolSet>().unwrap(), selection);
        assert!(
            glyphs
                .into_iter()
                .all(|glyph| selection.contains_with_policy(glyph, WidthMode::Wc, false))
        );
    }
    assert_eq!(
        "upper_lower+left_right".parse::<SymbolSet>().unwrap(),
        SymbolSet::HALF
    );
    assert_eq!(
        "half-left_right".parse::<SymbolSet>().unwrap(),
        SymbolSet::UPPER_LOWER - SymbolSet::LEFT_RIGHT
    );
    let borders = SymbolSet::BORDER - SymbolSet::DIAGONAL;
    assert!(!borders.contains_with_policy('\u{2571}', WidthMode::Wc, false));
    assert!(borders.contains_with_policy('\u{2500}', WidthMode::Wc, false));
    assert_eq!(borders, "border-diagonal".parse().unwrap());
    assert_eq!(borders | SymbolSet::DIAGONAL, SymbolSet::BORDER);
    assert_eq!(
        (SymbolSet::BLOCK | SymbolSet::BORDER) - SymbolSet::SOLID,
        "block+border-solid".parse().unwrap()
    );
    assert_eq!(SymbolSet::DEFAULT - SymbolSet::DOT, "-dot".parse().unwrap());
    assert_eq!(
        SymbolSet::ASCII | SymbolSet::BRAILLE,
        "ascii,braille".parse().unwrap()
    );
    assert_eq!(
        "u2580..u259f".parse::<SymbolSet>().unwrap(),
        SymbolSet::BLOCK - SymbolSet::SPACE
    );
    assert_eq!(
        "[ab]".parse::<SymbolSet>().unwrap(),
        "u61..u62".parse().unwrap()
    );
    let escaped: SymbolSet = r"[\]\\]".parse().unwrap();
    assert!(
        escaped.contains_with_policy(']', WidthMode::Wc, false)
            && escaped.contains_with_policy('\\', WidthMode::Wc, false)
    );
    assert_eq!(SymbolSet::QUADRANT, "quad".parse().unwrap());
    for bad in [
        "",
        "vhalf",
        "hhalf",
        "missing",
        "block+",
        "block,,dot",
        "[abc",
        "[a]x",
        "u110000",
        "ud800",
        "u10000",
        "[\n]",
        "u62..u61",
        "[]",
        "block-[]",
    ] {
        assert!(bad.parse::<SymbolSet>().is_err(), "{bad:?}");
    }
}

#[test]
fn mosaic_families_have_complete_distinct_patterns() {
    for (symbols, count) in [
        (SymbolSet::QUADRANT, 16),
        (SymbolSet::SEXTANT, 64),
        (SymbolSet::OCTANT, 256),
        (SymbolSet::BRAILLE, 256),
    ] {
        let masks: BTreeSet<_> = catalog::GLYPHS
            .iter()
            .filter(|g| symbols.contains_with_policy(g.character, WidthMode::Wc, false))
            .map(|g| g.mask[0])
            .collect();
        assert_eq!(masks.len(), count, "{symbols:?}");
    }
    assert_eq!(glyph('\u{1cd00}').mask[0], 0x0000_0000_0f0f_0000);
    assert_eq!(glyph('\u{1cde5}').mask[0], 0xffff_ffff_ffff_f0f0);
    assert_eq!(glyph('\u{1fb00}').mask[0], 0x0000_0000_000f_0f0f);
    assert_eq!(glyph('\u{2801}').mask[0], 0x0606);
    assert_eq!(glyph('\u{2880}').mask[0], 0x6060_0000_0000_0000);
    assert_eq!(glyph('\u{1fb3c}').mask[0], !glyph('\u{1fb52}').mask[0]);
}

#[test]
fn exact_shapes_survive_monochrome_matching() {
    for (symbols, character) in [
        (SymbolSet::QUADRANT, '\u{259a}'),
        (SymbolSet::SEXTANT, '\u{1fb19}'),
        (SymbolSet::OCTANT, '\u{1cd61}'),
        (SymbolSet::BRAILLE, '\u{2847}'),
        (SymbolSet::WEDGE, '\u{1fb41}'),
        (SymbolSet::ASCII, 'R'),
        (SymbolSet::WIDE, '\u{3042}'),
    ] {
        let expected = glyph(character);
        let cells = glyph_image(expected)
            .symbols_with_policy(
                Size::new(u16::from(expected.width), 1),
                (8, 16).into(),
                &options(),
                Profile::Ascii,
                symbols,
                WidthMode::Wc,
                false,
            )
            .unwrap();
        let actual = glyph(
            cells
                .cell(Position::ORIGIN)
                .unwrap()
                .content()
                .chars()
                .next()
                .unwrap(),
        );
        assert_eq!(actual.mask, expected.mask, "{character}");
    }
}

#[test]
fn mixed_wide_and_narrow_choices_preserve_grid_geometry() {
    let expected = glyph('\u{3042}');
    let image = glyph_image(expected);
    let cells = image
        .symbols_with_policy(
            Size::new(3, 1),
            (8, 16).into(),
            &options(),
            Profile::Ascii,
            SymbolSet::WIDE,
            WidthMode::Wc,
            false,
        )
        .unwrap();
    assert_eq!(cells.cell((0, 0).into()).unwrap().width(), 2);
    assert!(cells.cell((1, 0).into()).unwrap().is_continuation());
    assert!(cells.cell((2, 0).into()).unwrap().is_blank());
    let cells = image
        .symbols_with_policy(
            Size::new(2, 1),
            (8, 16).into(),
            &options(),
            Profile::Ascii,
            SymbolSet::WIDE | SymbolSet::SPACE,
            WidthMode::Wc,
            false,
        )
        .unwrap();
    let actual = glyph(
        cells
            .cell((0, 0).into())
            .unwrap()
            .content()
            .chars()
            .next()
            .unwrap(),
    );
    assert_eq!(actual.width, 2);
    assert_eq!(actual.mask, expected.mask);
    for g in catalog::GLYPHS.iter() {
        assert!(!g.character.is_control());
        assert_eq!(
            uncurses::text::char_width(g.character, false),
            g.width,
            "{:?}",
            g.character
        );
    }
    assert!(!SymbolSet::ALL.contains_with_policy('\u{03a2}', WidthMode::Wc, false));
}

#[test]
fn palette_matching_and_geometry_keep_caller_options() {
    let image = glyph_image(glyph('\u{259a}'));
    let mut opts = options();
    opts.background = [12, 34, 56];
    let saved = opts.clone();
    let cells = image
        .symbols_with_policy(
            Size::new(1, 1),
            (8, 16).into(),
            &opts,
            Profile::TrueColor,
            SymbolSet::DEFAULT,
            WidthMode::Wc,
            false,
        )
        .unwrap();
    let cell = cells.cell(Position::ORIGIN).unwrap();
    let emitted = glyph(cell.content().chars().next().unwrap());
    for i in 0..64 {
        let color = if emitted.mask[0] & (1 << i) != 0 {
            cell.style().fg
        } else {
            cell.style().bg
        };
        let expected = if glyph('\u{259a}').mask[0] & (1 << i) != 0 {
            Color::Rgb(255, 255, 255)
        } else {
            Color::Rgb(0, 0, 0)
        };
        assert_eq!(color, Some(expected));
    }
    assert_eq!(opts, saved);
}

#[test]
fn invalid_selection_leaves_the_screen_unchanged() {
    let image = Source::from_rgba(1, 1, vec![255; 4]).unwrap();
    let mut screen = Screen::new(Vec::new(), (4, 2));
    screen.set_cell((0, 0), &Cell::new("X", 1));
    assert_eq!(
        image
            .symbols((4, 2).into(), &options(), SymbolSet::NONE, &screen,)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(screen.writer().is_empty());
    assert_eq!(screen.cell(Position::ORIGIN).unwrap().content(), "X");
    for size in [Size::new(0, 1), Size::new(1, 0)] {
        assert!(
            image
                .symbols(size, &options(), SymbolSet::DEFAULT, &screen)
                .is_err()
        );
    }
}

#[test]
fn long_subtraction_selectors_are_bounded_and_nonrecursive() {
    let selector = format!("all{}", "-space".repeat(40_000));
    let selected: SymbolSet = selector.parse().unwrap();
    assert_eq!(selected, SymbolSet::ALL - SymbolSet::SPACE);
    for (mode, wide) in catalog::POLICIES {
        assert!(!selected.contains_with_policy(' ', mode, wide));
        assert!(selected.contains_with_policy('A', mode, wide));
    }
}

#[test]
fn shared_expression_operations_are_eager_under_every_policy() {
    let expected = SymbolSet::ALL - SymbolSet::WIDE;
    let mut selected = expected.clone();
    for _ in 0..256 {
        selected = selected.clone() | selected;
    }
    assert_eq!(selected, expected);
    for (mode, wide) in catalog::POLICIES {
        for glyph in catalog::glyphs(mode, wide) {
            assert_eq!(
                selected.contains_with_policy(glyph.character, mode, wide),
                glyph.width == 1,
            );
        }
    }
}

#[test]
fn symbol_sampling_uses_physical_geometry_at_both_resolutions() {
    let image = Source::from_rgb(1, 1, vec![255; 3]).unwrap();
    let options = ImageOptions {
        filter: FilterType::Nearest,
        ..Default::default()
    };
    let original = options.clone();
    for samples in [(4, 8), (32, 32)] {
        let sampled = image
            .sample((4, 4).into(), (10, 20).into(), &options, samples)
            .unwrap();
        let first_ink = (0..samples.1)
            .find(|&y| sampled.get_pixel(0, y).0 == [255; 3])
            .unwrap();
        assert_eq!(first_ink, samples.1 / 4);
    }
    assert_eq!(options, original);
}
