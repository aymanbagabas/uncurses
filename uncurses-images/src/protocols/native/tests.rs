use super::*;
use uncurses::buffer::SurfaceMut;
use uncurses::layout::Position;
use uncurses::screen::Screen;

fn source() -> Image {
    Image::from_rgb(2, 1, vec![255, 0, 0, 0, 0, 255]).unwrap()
}

fn frame(screen: &mut Screen<Vec<u8>>) -> String {
    screen.writer_mut().clear();
    screen.render().unwrap();
    String::from_utf8_lossy(screen.writer()).into_owned()
}

fn place(screen: &mut Screen<Vec<u8>>, at: (u16, u16), region: impl Region + 'static) {
    screen.clear();
    screen.place(Position::new(at.0, at.1), Arc::new(region));
}

#[test]
fn kitty_uploads_once_and_clear_keeps_the_pixels_until_remove() {
    let image = source()
        .kitty(
            7,
            Size::new(3, 2),
            Size::new(2, 4),
            &ImageOptions::default(),
        )
        .unwrap();
    let placement = "\x1b_Ga=p,i=7,p=1,c=3,r=2,C=1,z=";
    let delete_placement = "\x1b_Ga=d,d=i,i=7,p=1,q=2\x1b\\";
    let mut screen = Screen::new(Vec::new(), (10, 4));

    place(&mut screen, (1, 1), image.clone());
    let out = frame(&mut screen);
    assert_eq!(out.matches("a=t,").count(), 1, "{out:?}");
    let anchor = "\x1b_Ga=p,U=1,i=7,p=4294967295,c=1,r=1,C=1,q=2\x1b\\";
    assert!(out.find("a=t,").unwrap() < out.find(anchor).unwrap());
    assert!(out.find(anchor).unwrap() < out.find(placement).unwrap());
    assert!(image.uploaded());

    // The same place draws nothing. A move clears the placement only.
    place(&mut screen, (1, 1), image.clone());
    assert_eq!(frame(&mut screen), "");
    place(&mut screen, (4, 1), image.clone());
    let out = frame(&mut screen);
    assert!(!out.contains("a=t,"), "{out:?}");
    assert!(out.find(delete_placement).unwrap() < out.find(placement).unwrap());

    // After a removal or an invalidation, the next draw uploads again.
    image.remove(&mut screen).unwrap();
    assert!(!image.uploaded());
    assert_eq!(frame(&mut screen), "\x1b_Ga=d,d=I,i=7,q=2\x1b\\");
    place(&mut screen, (1, 1), image.clone());
    assert_eq!(frame(&mut screen).matches("a=t,").count(), 1);
    image.invalidate();
    place(&mut screen, (2, 1), image.clone());
    assert_eq!(frame(&mut screen).matches("a=t,").count(), 1);
}

#[test]
fn kitty_stacks_a_later_region_above_a_lower_image_id() {
    let image = |id| {
        source()
            .kitty(
                id,
                Size::new(2, 1),
                Size::new(2, 4),
                &ImageOptions::default(),
            )
            .unwrap()
    };
    let mut screen = Screen::new(Vec::new(), (6, 2));
    screen.place(Position::new(0, 0), Arc::new(image(2)));
    screen.place(Position::new(1, 0), Arc::new(image(1)));
    let out = frame(&mut screen);
    let z = |id: u32| -> i64 {
        let start = out.find(&format!("a=p,i={id},p=1,")).unwrap();
        let tail = &out[start..];
        let z = &tail[tail.find(",z=").unwrap() + 3..];
        z[..z.find(',').unwrap()].parse().unwrap()
    };
    assert!(z(1) > z(2), "{out:?}");
    assert!(z(1) < -1_073_741_824, "{out:?}");
}

#[test]
fn placements_share_one_upload_and_have_distinct_region_ids() {
    let first = source()
        .kitty(
            9,
            Size::new(2, 1),
            Size::new(2, 4),
            &ImageOptions::default(),
        )
        .unwrap();
    let second = first.with_placement(5).unwrap();
    assert_eq!((second.image_id(), second.placement_id()), (9, 5));
    assert_ne!(Region::id(&first), Region::id(&second));
    assert!(first.with_placement(0).is_err());
    assert!(first.with_placement(u32::MAX).is_err());

    let mut screen = Screen::new(Vec::new(), (10, 4));
    screen.place(Position::new(0, 0), Arc::new(first.clone()));
    screen.place(Position::new(0, 2), Arc::new(second.clone()));
    let out = frame(&mut screen);
    assert_eq!(out.matches("a=t,").count(), 1, "{out:?}");
    assert!(out.contains("a=p,i=9,p=1,"));
    assert!(out.contains("a=p,i=9,p=5,"));

    let sixel = source()
        .sixel(
            9,
            Size::new(2, 1),
            Size::new(2, 6),
            &ImageOptions::default(),
        )
        .unwrap();
    let copy = sixel.with_placement(5).unwrap();
    assert_ne!(Region::id(&sixel), Region::id(&copy));
    assert_eq!(sixel.bytes().as_ptr(), copy.bytes().as_ptr());
}

#[test]
fn raster_images_restore_the_cursor_and_erase_their_cells() {
    let options = ImageOptions::default();
    let pixels = Size::new(2, 6);
    let sixel = source()
        .sixel(3, Size::new(3, 2), pixels, &options)
        .unwrap();
    let iterm2 = source()
        .iterm2(3, Size::new(3, 2), pixels, &options)
        .unwrap();
    assert!(sixel.bytes().starts_with(b"\x1bP"));
    assert!(
        iterm2
            .bytes()
            .starts_with(b"\x1b]1337;File=inline=1;width=3;height=2;")
    );
    for (image, bytes) in [
        (Arc::new(sixel.clone()) as Arc<dyn Region>, sixel.bytes()),
        (Arc::new(iterm2.clone()), iterm2.bytes()),
    ] {
        let mut screen = Screen::new(Vec::new(), (10, 3));
        screen.place(Position::new(2, 0), image.clone());
        let mut draw = b"\x1b7".to_vec();
        draw.extend_from_slice(bytes);
        draw.extend_from_slice(b"\x1b8\x1b[C");
        let draw = String::from_utf8(draw).unwrap();
        assert!(frame(&mut screen).contains(&draw));

        // A move erases the old cells at the old origin, then draws.
        screen.clear();
        screen.place(Position::new(5, 0), image.clone());
        let out = frame(&mut screen);
        let clear = out.find("\x1b7\x1b[3X\x1b[B\x1b[3X\x1b8").expect(&out);
        assert!(clear < out.find(&draw).unwrap(), "{out:?}");

        // Away from the origin, the clear writes nothing.
        screen.clear();
        screen.place(Position::new(0, 1), image.clone());
        frame(&mut screen);
        screen.resize_height(1);
        let out = frame(&mut screen);
        assert!(!out.contains("\x1b7"), "{out:?}");
    }
}

#[test]
fn kitty_clear_deletes_by_id_away_from_the_origin() {
    let image = source()
        .kitty(
            4,
            Size::new(1, 1),
            Size::new(2, 4),
            &ImageOptions::default(),
        )
        .unwrap();
    let mut screen = Screen::new(Vec::new(), (6, 3));
    screen.place(Position::new(0, 2), Arc::new(image));
    frame(&mut screen);
    screen.resize_height(2);
    screen.clear();
    assert!(frame(&mut screen).contains("\x1b_Ga=d,d=i,i=4,p=1,q=2\x1b\\"));
}

#[test]
fn preparation_validates_ids_and_size_and_keeps_options() {
    let options = ImageOptions {
        max_colors: 2,
        ..ImageOptions::default()
    };
    let before = options.clone();
    let pixels = Size::new(2, 4);
    assert!(
        source()
            .kitty(0, Size::new(1, 1), pixels, &options)
            .is_err()
    );
    assert!(
        source()
            .sixel(0, Size::new(1, 1), pixels, &options)
            .is_err()
    );
    assert!(
        source()
            .iterm2(1, Size::new(0, 1), pixels, &options)
            .is_err()
    );
    let sixel = source()
        .sixel(1, Size::new(2, 1), pixels, &options)
        .unwrap();
    assert_eq!(options, before);
    // The palette follows the color limit of the options.
    let text = String::from_utf8_lossy(sixel.bytes());
    assert!(text.contains("#1;2;") && !text.contains("#2;2;"), "{text}");
}
