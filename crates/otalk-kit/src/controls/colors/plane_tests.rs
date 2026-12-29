use super::*;

fn square(side: f32) -> Bounds<Pixels> {
    Bounds::new(point(px(3.25), px(7.5)), size(px(side), px(side)))
}

#[test]
fn the_angle_turns_clockwise_and_the_radius_controls_saturation() {
    let red = style::c([255, 0, 0, 127]);
    let disc = Disc::new(square(85.), 1.).unwrap();
    let center = disc.bounds.center();
    let off = |x, y| point(center.x + px(x), center.y + px(y));
    let at = |x, y| bytes(disc.pick(off(x, y), red, true).unwrap(), 127);
    assert_eq!(at(0., 0.), [128, 128, 128, 127]);
    assert_eq!(at(18., 0.), [191, 64, 64, 127]);
    assert_eq!(at(36., 0.), [255, 0, 0, 127]);
    assert_eq!(at(-140., 0.), [0, 255, 255, 127]);
    assert!(disc.pick(off(36., 36.), red, false).is_none());
    assert!((turn(0., 1.) - 0.25).abs() < 1e-6);
    assert!((turn(0., -1.) - 0.75).abs() < 1e-6);
    for rgb in [[18, 132, 181, 17], [77, 210, 110, 230], [247, 34, 142, 0]] {
        let original = style::c(rgb);
        let recovered = disc.pick(disc.marker(original), original, false).unwrap();
        assert_eq!(bytes(recovered, rgb[3]), rgb);
    }
}

#[test]
fn keyboard_steps_keep_opacity_and_can_leave_a_black_or_white_start() {
    let red = style::c([255, 0, 0, 32]);
    let left = stepped(red, "left", true).unwrap();
    assert!((left.h * 360. - 350.).abs() < 0.001);
    let right = stepped(left, "right", true).unwrap();
    assert_eq!(bytes(right, 32), [255, 0, 0, 32]);
    let gray = stepped(red, "home", false).unwrap();
    assert_eq!(bytes(gray, 32), [128, 128, 128, 32]);
    let pale = stepped(gray, "up", true).unwrap();
    assert!((pale.s - 0.1).abs() < 1e-6);
    assert!(stepped(pale, "tab", false).is_none());
    for neutral in [0, 255] {
        let gray = style::c([neutral, neutral, neutral, 32]);
        assert_eq!(bytes(stepped(gray, "end", false).unwrap(), 32), [255, 0, 0, 32]);
    }
    let dark = style::c([128, 0, 0, 96]);
    assert_eq!(bytes(stepped(dark, "home", false).unwrap(), 96), [64, 64, 64, 96]);
}

#[test]
fn wheels_share_native_resolution_pixels_and_bound_the_cache() {
    let disc = Disc::new(square(49.), 1.).unwrap();
    let image = disc.image();
    assert!(Arc::ptr_eq(&image, &disc.image()));
    let data = image.as_bytes(0).unwrap();
    let sample = |x: usize, y: usize| {
        let offset = 4 * (37 * y + x);
        &data[offset..offset + 4]
    };
    assert_eq!(sample(0, 0), [0; 4]);
    assert_eq!(sample(18, 18), [128, 128, 128, 255]);
    assert_eq!(sample(36, 18), [0, 0, 255, 255]); // RenderImage takes BGRA.
    assert_eq!(sample(0, 18), [255, 255, 0, 255]);
    assert!(Disc::new(square(8.), 2.).is_none());
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        let wheel = Disc::new(square(48.), scale).unwrap();
        let image = wheel.image();
        let pixels = |p: Pixels| f32::from(p) * scale;
        for edge in [wheel.bounds.left(), wheel.bounds.top(), wheel.bounds.right(), wheel.bounds.bottom()] {
            assert!((pixels(edge).round() - pixels(edge)).abs() < 0.001);
        }
        assert_eq!(pixels(wheel.bounds.size.width).round(), image.size(0).width.0 as f32);
        assert_eq!(pixels(wheel.bounds.size.height).round(), image.size(0).height.0 as f32);
    }
    assert_eq!(Disc::new(square(1_000_000.), 2.).unwrap().pixels, 384);
    assert!(!Arc::ptr_eq(&image, &disc.image()));
}
