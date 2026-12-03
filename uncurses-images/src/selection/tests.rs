use super::*;
use uncurses::event::Event;
use uncurses::terminal::EnvList;

fn all() -> ImageCapabilities {
    ImageCapabilities {
        kitty_placeholders: true,
        kitty: true,
        iterm2: true,
        sixel: true,
        cell_pixels: Some(Size::new(2, 4)),
    }
}

fn source() -> Image {
    Image::from_rgb(1, 1, vec![255, 0, 0]).unwrap()
}

fn screen() -> Screen<Vec<u8>> {
    let mut screen = Screen::new(Vec::new(), (20, 8));
    screen.set_color_profile(Profile::TrueColor);
    screen
}

fn draw(
    images: &mut Images,
    screen: &mut Screen<Vec<u8>>,
    source: &Image,
    x: u16,
) -> ImageProtocol {
    images
        .draw(
            screen,
            1,
            Rect::new(x, 1, 4, 2),
            source,
            &ImageOptions::default(),
        )
        .unwrap()
}

fn frame(images: &Images, screen: &mut Screen<Vec<u8>>) -> String {
    images.render(screen).unwrap();
    let out = String::from_utf8_lossy(screen.writer()).into_owned();
    screen.writer_mut().clear();
    out
}

#[test]
fn selection_uses_each_priority_and_only_usable_protocols() {
    let mut caps = all();
    let screen = Size::new(20, 8);
    let area = Rect::new(1, 1, 4, 2);
    for (expected, output) in [
        (ImageProtocol::KittyPlaceholders, "\u{10eeee}"),
        (ImageProtocol::Kitty, "a=p,"),
        (ImageProtocol::Iterm2, "\x1b]1337;File="),
        (ImageProtocol::Sixel, "\x1bP"),
        (ImageProtocol::Symbols, "2;255;0;0m"),
    ] {
        assert_eq!(caps.select(area, screen, Profile::TrueColor), expected);
        let mut images = Images::new(caps);
        let mut terminal = self::screen();
        assert_eq!(draw(&mut images, &mut terminal, &source(), 1), expected);
        assert!(
            frame(&images, &mut terminal).contains(output),
            "{expected:?}"
        );
        match expected {
            ImageProtocol::KittyPlaceholders => caps.kitty_placeholders = false,
            ImageProtocol::Kitty => caps.kitty = false,
            ImageProtocol::Iterm2 => caps.iterm2 = false,
            ImageProtocol::Sixel => caps.sixel = false,
            ImageProtocol::Symbols => {}
        }
    }
    for pixels in [None, Some(Size::new(0, 4)), Some(Size::new(2, 0))] {
        let caps = ImageCapabilities {
            cell_pixels: pixels,
            ..all()
        };
        assert_eq!(
            caps.select(area, screen, Profile::TrueColor),
            ImageProtocol::Symbols
        );
    }
    for profile in [
        Profile::Ansi256,
        Profile::Ansi,
        Profile::Ascii,
        Profile::Disabled,
    ] {
        assert_eq!(all().select(area, screen, profile), ImageProtocol::Kitty);
    }
    let large = Size::new(300, 300);
    assert_eq!(
        all().select(Rect::new(0, 0, 297, 297), large, Profile::TrueColor),
        ImageProtocol::KittyPlaceholders
    );
    for area in [Rect::new(0, 0, 298, 1), Rect::new(0, 0, 1, 298)] {
        assert_eq!(
            all().select(area, large, Profile::TrueColor),
            ImageProtocol::Kitty
        );
    }
    // iTerm2 and Sixel need a free row below the image.
    let raster = ImageCapabilities {
        kitty: false,
        kitty_placeholders: false,
        ..all()
    };
    assert_eq!(
        raster.select(Rect::new(0, 6, 4, 2), screen, Profile::TrueColor),
        ImageProtocol::Symbols
    );
    assert_eq!(
        raster.select(Rect::new(0, 5, 4, 2), screen, Profile::TrueColor),
        ImageProtocol::Iterm2
    );
}

#[test]
fn reports_environment_and_multiplexers_control_detection() {
    let mut reports = Capabilities::default();
    reports.record(&Event::TerminalName("XTerm(380)".into()));
    reports.record(&Event::KittyGraphics {
        options: Vec::new(),
        payload: Vec::new(),
    });
    reports.record(&Event::PrimaryDeviceAttributes(vec![Some(64), Some(4)]));
    let pixels = Some(Size::new(8, 16));
    let env = EnvList::from_pairs([("TERM_PROGRAM", "WezTerm")]);
    assert_eq!(
        ImageCapabilities::from_reports(&env, &reports, pixels),
        ImageCapabilities {
            kitty_placeholders: false,
            kitty: true,
            iterm2: false,
            sixel: true,
            cell_pixels: pixels,
        }
    );

    // tmux answers the name query itself. Only the Kitty graphics reply
    // comes from the outer terminal.
    reports.record(&Event::TerminalName("tmux 3.4".into()));
    let tmux = EnvList::from_pairs([("TERM_PROGRAM", "tmux"), ("TMUX", "session")]);
    let pixels_only = ImageCapabilities {
        kitty_placeholders: false,
        kitty: false,
        iterm2: false,
        sixel: false,
        cell_pixels: pixels,
    };
    assert_eq!(
        ImageCapabilities::from_reports(&tmux, &reports, pixels),
        ImageCapabilities {
            kitty_placeholders: true,
            ..pixels_only
        }
    );
    let mut silent = Capabilities::default();
    silent.record(&Event::TerminalName("tmux 3.4".into()));
    let ghostty = EnvList::from_pairs([("TERM_PROGRAM", "ghostty"), ("TMUX", "session")]);
    assert_eq!(
        ImageCapabilities::from_reports(&ghostty, &silent, pixels),
        pixels_only
    );
    let screen = EnvList::from_pairs([("TERM_PROGRAM", "ghostty"), ("STY", "session")]);
    assert_eq!(
        ImageCapabilities::from_reports(&screen, &reports, pixels),
        pixels_only
    );
    let empty = EnvList::from_pairs([("TMUX", "")]);
    assert!(ImageCapabilities::from_reports(&empty, &reports, pixels).kitty);
}

#[test]
fn query_passes_through_tmux_and_skips_apple_terminal() {
    let direct = query(&EnvList::from_pairs([("TERM", "xterm")]));
    assert_eq!(direct, b"\x1b_Ga=q,i=31,s=1,v=1,t=d,f=24;AAAA\x1b\\");
    let tmux = query(&EnvList::from_pairs([("TMUX", "session")]));
    assert_eq!(
        tmux,
        b"\x1bPtmux;\x1b\x1b_Ga=q,i=31,s=1,v=1,t=d,f=24;AAAA\x1b\x1b\\\x1b\\"
    );
    let apple = query(&EnvList::from_pairs([("TERM_PROGRAM", "Apple_Terminal")]));
    assert!(apple.is_empty());
}

#[test]
fn iterm2_detection_accepts_only_supported_identities() {
    for name in [
        "iTerm2 3.5.0",
        "iTerm2(3.5.0)",
        "Rio",
        "rio 0.2.32",
        "WezTerm 20240203-110809-5046fc22",
        "WezTerm(20240203-110809-5046fc22)",
        "mintty 3.7.8",
        "Konsole(25.08.2)",
    ] {
        assert!(
            iterm2(terminal_identity(name, Some("unrelated"), None)),
            "{name}"
        );
    }
    for program in ["iTerm.app", "iTerm2", "rio", "WezTerm", "mintty", "konsole"] {
        assert!(
            iterm2(terminal_identity("", Some(program), None)),
            "{program}"
        );
    }
    for name in [
        "",
        "vscode",
        "xterm.js",
        "Alacritty",
        "xterm",
        "tmux 3.4",
        "screen",
        "RioSomething",
        "WezTerminal",
        "KonsoleLike",
        "iTerm22",
    ] {
        assert!(!iterm2(terminal_identity(name, None, None)), "{name}");
        assert!(!iterm2(terminal_identity("", Some(name), None)), "{name}");
        if !name.is_empty() {
            // A reported identity overrides the inherited environment.
            assert!(
                !iterm2(terminal_identity(name, Some("WezTerm"), None)),
                "{name}"
            );
        }
    }
}

#[test]
fn term_infers_protocols_with_exact_matches_and_lowest_precedence() {
    for (term, native, placeholders, inline) in [
        ("xterm-kitty", true, false, false),
        ("xterm-ghostty", true, true, false),
        ("xterm-rio", true, true, true),
        ("rio", true, true, true),
        ("wezterm", false, false, true),
    ] {
        let identity = terminal_identity("", Some(""), Some(term));
        assert_eq!(kitty(identity), native, "{term}");
        assert_eq!(kitty_placeholders(identity), placeholders, "{term}");
        assert_eq!(iterm2(identity), inline, "{term}");
        assert_eq!(terminal_identity("", Some("vscode"), Some(term)), "vscode");
        assert_eq!(
            terminal_identity("Ghostty 1.2.0", Some("iTerm.app"), Some(term)),
            "Ghostty"
        );
    }
    for term in [
        "",
        "xterm-256color",
        "tmux-256color",
        "xterm-kitty-extra",
        "rio+base",
    ] {
        let identity = terminal_identity("", None, Some(term));
        assert!(
            !kitty(identity) && !kitty_placeholders(identity) && !iterm2(identity),
            "{term}"
        );
    }
}

#[test]
fn sixel_and_placeholder_versions_use_exact_reports() {
    for attributes in [vec![], vec![None], vec![Some(4)], vec![Some(4), Some(6)]] {
        assert!(!sixel(Some(&attributes)));
    }
    assert!(!sixel(None));
    for class in [None, Some(1), Some(62), Some(u32::MAX)] {
        assert!(sixel(Some(&[class, None, Some(6), Some(4)])), "{class:?}");
    }
    for name in [
        "kitty(0.28.0)",
        "kitty(1.0.0)",
        "Rio(0.5.27)",
        "ghostty 1.2.0",
    ] {
        assert!(kitty_placeholders(name), "{name}");
    }
    for name in [
        "kitty",
        "kitty(0.27.0)",
        "kitty(unknown)",
        "RioSomething",
        "tmux 3.4",
    ] {
        assert!(!kitty_placeholders(name), "{name}");
    }
}

#[test]
fn native_kitty_reuses_its_upload_and_redraws_changed_content() {
    let mut images = Images::new(ImageCapabilities {
        kitty_placeholders: false,
        ..all()
    });
    let mut screen = screen();
    let source = source();
    draw(&mut images, &mut screen, &source, 1);
    let out = frame(&images, &mut screen);
    assert_eq!(out.matches("a=t,").count(), 1);
    assert!(out.contains("a=p,i=1,p=3,"), "{out:?}");

    // A move keeps the upload. The same frame again writes nothing.
    screen.clear();
    draw(&mut images, &mut screen, &source, 5);
    let out = frame(&images, &mut screen);
    assert!(
        !out.contains("a=t,") && out.contains("a=d,d=i,i=1,p=3,"),
        "{out:?}"
    );
    screen.clear();
    draw(&mut images, &mut screen, &source, 5);
    assert_eq!(frame(&images, &mut screen), "");

    // New pixels at the same place upload again under a new placement.
    let other = Image::from_rgb(1, 1, vec![0, 255, 0]).unwrap();
    screen.clear();
    draw(&mut images, &mut screen, &other, 5);
    let out = frame(&images, &mut screen);
    assert!(
        out.contains("a=t,") && out.contains("a=p,i=1,p=4,"),
        "{out:?}"
    );

    // After a resume, the next draw uploads again.
    images.upload_all(&mut screen).unwrap();
    screen.invalidate();
    screen.clear();
    draw(&mut images, &mut screen, &other, 5);
    assert_eq!(frame(&images, &mut screen).matches("a=t,").count(), 1);

    screen.clear();
    assert!(images.remove(&mut screen, 1).unwrap());
    let out = frame(&images, &mut screen);
    assert!(out.contains("a=d,d=I,i=1,"), "{out:?}");
    assert!(!images.remove(&mut screen, 1).unwrap());
}

#[test]
fn protocol_changes_delete_old_kitty_pixels_before_the_frame() {
    let mut images = Images::new(all());
    let mut screen = screen();
    let source = source();
    assert_eq!(
        draw(&mut images, &mut screen, &source, 1),
        ImageProtocol::KittyPlaceholders
    );
    frame(&images, &mut screen);

    // A palette profile disables placeholders. The native upload follows
    // the delete of the placeholder pixels.
    screen.set_color_profile(Profile::Ansi256);
    screen.clear();
    assert_eq!(
        draw(&mut images, &mut screen, &source, 1),
        ImageProtocol::Kitty
    );
    let out = frame(&images, &mut screen);
    let delete = out.find("a=d,d=I,i=1,").expect(&out);
    assert!(delete < out.find("a=t,").unwrap(), "{out:?}");

    images.capabilities.kitty = false;
    screen.clear();
    assert_eq!(
        draw(&mut images, &mut screen, &source, 1),
        ImageProtocol::Iterm2
    );
    let out = frame(&images, &mut screen);
    let delete = out.find("a=d,d=I,i=1,").expect(&out);
    assert!(delete < out.find("\x1b]1337;File=").unwrap(), "{out:?}");
}

#[test]
fn placeholders_upload_once_and_pass_through_tmux() {
    let mut images = Images::new(all());
    images.set_tmux_passthrough(true);
    let mut screen = screen();
    let source = source();
    draw(&mut images, &mut screen, &source, 1);
    let out = frame(&images, &mut screen);
    assert!(out.contains("\x1bPtmux;\x1b\x1b_Ga=t,"), "{out:?}");
    assert!(out.contains('\u{10eeee}'));
    screen.clear();
    draw(&mut images, &mut screen, &source, 6);
    assert!(!frame(&images, &mut screen).contains("\x1bPtmux;"));
    screen.clear();
    images.remove(&mut screen, 1).unwrap();
    assert!(frame(&images, &mut screen).contains("\x1bPtmux;\x1b\x1b_Ga=d,d=I,i=1,"));
}

#[test]
fn symbols_sample_with_the_reported_cell_size_and_keep_options() {
    let mut images = Images::new(ImageCapabilities {
        cell_pixels: Some(Size::new(3, 5)),
        ..ImageCapabilities::default()
    });
    let source = Image::from_rgb(2, 1, vec![255, 0, 0, 0, 0, 255]).unwrap();
    let mut screen = screen();
    let options = ImageOptions::default();
    let saved = options.clone();
    let area = Rect::new(0, 0, 4, 2);
    assert_eq!(
        images
            .draw(&mut screen, 1, area, &source, &options)
            .unwrap(),
        ImageProtocol::Symbols
    );
    let mut sampling = options.clone();
    sampling.cell_pixels = (3, 5);
    let expected = source
        .symbols(Size::new(4, 2), &sampling, SymbolSet::default(), &screen)
        .unwrap();
    for y in 0..2 {
        for x in 0..4 {
            assert_eq!(screen.cell((x, y).into()), expected.cell((x, y).into()));
        }
    }
    assert_eq!(options, saved);
    for (id, area) in [
        (0, area),
        (1, Rect::new(17, 0, 4, 1)),
        (1, Rect::new(0, 0, 0, 1)),
    ] {
        assert!(
            images
                .draw(&mut screen, id, area, &source, &options)
                .is_err()
        );
    }
}
