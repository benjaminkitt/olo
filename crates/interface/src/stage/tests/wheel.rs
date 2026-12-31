//! Test real stage delivery without a display or an application window.

use super::*;
use crate::{ScrollDelta, ScrollHandle, ScrollKind, WindowSpec};

fn surface() -> (olo_app::Looper, Rc<Stage>) {
    let owner = olo_app::Looper::new("Wheel");
    let id = WindowId(1);
    let window = crate::platform::HeadlessWindow::new(WindowSpec::new("Rows", 200., 150.).params());
    let (stage, _) = Stage::new(id, Box::new(window), WindowLink { id, looper: owner.handle() });
    (owner, stage)
}

fn content(handle: &ScrollHandle) -> Commit {
    let mut next = commit(vec![]);
    let viewport = rect(0., 0., 200., 150.);
    let layer = Layer {
        id: handle.id(),
        parent: 0,
        viewport,
        view: size(px(160.), px(56.)),
        max: size(px(0.), px(168.)),
        axes: (false, true),
        at: (Point::default(), 0),
        set: false,
        raised: false,
        raised_child: 0,
        rows: handle.0.rows.borrow().clone(),
    };
    next.layers.push(Layer { id: 0, rows: None, ..layer.clone() });
    next.layers.push(layer);
    next.wheel.push(WheelRegion { layer: 0, rect: viewport, kind: WheelKind::Scroller(1) });
    next
}

fn send(stage: &Stage, delta: Point<Pixels>, kind: ScrollKind) {
    let event = ScrollWheelEvent { position: point(px(40.), px(40.)), delta: ScrollDelta::Pixels(delta), kind, ..Default::default() };
    stage.with_window(|window| window.headless_input(PlatformInput::ScrollWheel(event)));
}

fn wheel(stage: &Stage, points: f32) {
    send(stage, point(px(0.), px(-points)), ScrollKind::Wheel);
}

fn offset(stage: &Stage, handle: &ScrollHandle) -> f32 {
    -stage.showing.borrow().scrollers[&handle.id()].offset.y.0
}

#[test]
fn a_partial_redraw_reaches_every_row_of_a_scrolled_quad() {
    let handle = ScrollHandle::new();
    let mut before = content(&handle);
    let mut now = content(&handle);
    let mut scrollers = FxHashMap::default();
    for frame in [&mut before, &mut now] {
        frame.layers[1].max.height = px(9_000_000.);
        frame.layers[1].at.0.y = px(-9_000_000.);
    }
    scrollers.insert(handle.id(), Scroller { shown: now.layers[1].at.0, ..Default::default() });

    // A new mark on a distant row scrolls back into view at y = 0.375.
    let mut scene = Scene::recording();
    scene.insert_primitive(Quad {
        bounds: rect(0., 0.375, 4., 1.375),
        content_mask: ContentMask { bounds: rect(0., 0., 4., 4.) },
        background: crate::hsla(0., 0., 1., 1.).into(),
        ..Default::default()
    });
    let list = Arc::new(Recording { bounds: scene.extent(), scene });
    now.items.push(Item { list, by: point(ScaledPixels(0.), ScaledPixels(9_000_000.)), clip: Some(rect(0., 9_000_000., 4., 4.)), layer: 1 });
    let mut parts = Vec::new();
    damage(&before, &now, &scrollers, &mut parts);
    let painted = |parts: Option<&[Bounds<ScaledPixels>]>| {
        let mut scene = Scene::default();
        assemble(&now, &scrollers, &mut scene, parts);
        [0.5, 1.5, 2.5].map(|y| {
            let pixel = point(ScaledPixels(0.5), ScaledPixels(y));
            scene.quads.iter().any(|q| q.bounds.contains(&pixel) && q.content_mask.bounds.contains(&pixel))
        })
    };
    assert_eq!(painted(None), [true, true, false]);
    assert_eq!(painted(Some(&parts)), painted(None), "a row went stale with damage {parts:?}");
}

fn check_retained_glyph(width: i32, bearing: i32, clipped: bool, inset: i32) {
    use crate::{AtlasTextureId, AtlasTextureKind, AtlasTile, DevicePixels, FontId, GlyphId, GlyphRun, Painter, TileId};

    let handle = ScrollHandle::new();
    let tile = AtlasTile {
        texture_id: AtlasTextureId { index: 0, kind: AtlasTextureKind::Monochrome },
        tile_id: TileId(7),
        padding: 0,
        bounds: Bounds::new(Point::default(), size(DevicePixels(width), DevicePixels(8))),
    };
    let mut gfx = crate::scene::test_glyph_gfx(tile);
    gfx.scale_factor = 2.5;
    gfx.glyph_memo.get_mut(&(0, 7, 12f32.to_bits(), 0, 0)).unwrap().as_mut().unwrap().0.origin.x = DevicePixels(bearing);
    let mut row = |painted_at: f32, shade, corner: f32, extra: bool, scroll_to: f32| {
        let mut scene = Scene::recording();
        let (mut notes, mut state) = (crate::painter::Notes::default(), None);
        let mut painter = Painter::new(&mut gfx, &mut scene, &mut notes, &mut state, Bounds::default(), 1., vec![]);
        let origin = point(px(painted_at), px(0.));
        let mask = clipped.then_some(crate::ContentMask { bounds: Bounds::new(origin, size(px(2.), px(8.))) });
        painter.with_content_mask(mask, |p| {
            p.paint_glyph_run(&mut GlyphRun::default(), point(px(corner), px(0.)), 0, |emit| {
                if extra {
                    emit(point(px(painted_at - corner - 2_000_000.), px(0.)), FontId(0), GlyphId(7), px(12.), crate::hsla(0., 0., shade, 1.));
                }
                emit(point(px(painted_at - corner + inset as f32), px(0.)), FontId(0), GlyphId(7), px(12.), crate::hsla(0., 0., shade, 1.));
            });
        });
        scene.seal();
        let mut frame = content(&handle);
        frame.scale = 2.5;
        let at = px(scroll_to);
        frame.layers[1].axes = (true, false);
        frame.layers[1].max = size(at, px(0.));
        frame.layers[1].at.0 = point(-at, px(0.));
        // The line can move in its layer before the layer scrolls.
        let by = device(point(at - px(painted_at), px(0.)), frame.scale);
        let list = Arc::new(Recording { bounds: scene.extent(), scene });
        if list.shows(by, None) {
            frame.items.push(Item { list, by, clip: None, layer: 1 });
        }
        frame
    };
    // Two placements at 9 million device pixels, then direct scrolls to
    // 11 million and 17 million. Also keep a distant glyph on the line.
    for (x, corner, extra, at) in [
        (3_600_000., 3_600_000., false, 3_600_000.),
        (6_800_000., 6_800_000., false, 3_600_000.),
        (4_400_000., 4_400_000., false, 4_400_000.),
        (6_800_000., 6_800_000., false, 6_800_000.),
        (6_800_000., 6_800_000., true, 3_600_000.),
        (6_800_000., 0., true, 3_600_000.),
    ] {
        let old = row(x, 0., corner, extra, at);
        let now = row(x, 1., corner, extra, at);
        let mut scrollers = FxHashMap::default();
        scrollers.insert(handle.id(), Scroller { shown: now.layers[1].at.0, ..Default::default() });
        let mut parts = Vec::new();
        damage(&old, &now, &scrollers, &mut parts);
        let paint = |frame: &Commit, damage: Option<&[Bounds<ScaledPixels>]>, mut pixels: [Option<f32>; 10]| {
            let mut drawn = Scene::default();
            assemble(frame, &scrollers, &mut drawn, damage);
            drawn.finish();
            let glyphs = drawn.drawn_glyphs();
            for (col, color) in pixels.iter_mut().enumerate() {
                let p = point(ScaledPixels(col as f32 + 0.5), ScaledPixels(0.5));
                if damage.is_none_or(|parts| parts.iter().any(|clip| clip.contains(&p))) {
                    *color = glyphs.iter().find(|g| g.bounds.contains(&p) && g.content_mask.bounds.contains(&p)).map(|g| g.color.l);
                }
            }
            pixels
        };
        let previous = paint(&old, None, [None; 10]);
        let full = paint(&now, None, [None; 10]);
        let retained = paint(&now, Some(&parts), previous);
        // Two points at 2.5× cover the first five columns of the row.
        let first = bearing + inset * 5 / 2;
        let end = if clipped { (first + width).min(5) } else { first + width };
        let expected = |shade| -> [Option<f32>; 10] { std::array::from_fn(|i| (first..end).contains(&(i as i32)).then_some(shade)) };
        assert_eq!([previous, full, retained], [expected(0.), expected(1.), expected(1.)], "row at {x}, damage {parts:?}");
    }
}

#[test]
fn a_retained_glyph_keeps_its_bearing_after_a_long_scroll() {
    check_retained_glyph(8, 1, false, 0);
}

#[test]
fn a_retained_glyph_keeps_a_single_column_after_a_long_scroll() {
    check_retained_glyph(1, 0, false, 0);
}

#[test]
fn a_retained_glyph_keeps_its_bearing_under_a_partial_clip() {
    check_retained_glyph(8, 1, true, 0);
}

#[test]
fn a_retained_glyph_keeps_its_inset_after_a_long_scroll() {
    check_retained_glyph(2, 0, false, 2);
}

#[test]
fn a_parent_clip_does_not_hide_a_scrolled_hairline() {
    let handle = ScrollHandle::new();
    let mut frame = content(&handle);
    frame.scale = 2.5;
    let layer = &mut frame.layers[1];
    layer.axes = (true, false);
    layer.max = size(px(6_800_000.), px(0.));
    layer.at.0 = point(px(-6_800_000.), px(0.));
    let shift = layer.at.0;
    let mut scrollers = FxHashMap::default();
    scrollers.insert(handle.id(), Scroller { shown: shift, ..Default::default() });

    let x = 17_000_000.;
    let mut scene = Scene::recording();
    scene.insert_primitive(Quad { bounds: rect(x, 0., 1., 8.), content_mask: ContentMask { bounds: rect(x, 0., 8., 8.) }, background: crate::hsla(0., 0., 1., 1.).into(), ..Default::default() });
    let list = Arc::new(Recording { bounds: scene.extent(), scene });
    for (offset, expected) in [(0., true), (2., false)] {
        let clip = Some(rect(x + offset, 0., 8., 8.));
        frame.items.clear();
        if list.shows(Point::default(), clip) {
            frame.items.push(Item { list: list.clone(), by: Point::default(), clip, layer: 1 });
        }
        let mut drawn = Scene::default();
        assemble(&frame, &scrollers, &mut drawn, Some(&[rect(0., 0., 1., 1.)]));
        let pixel = point(ScaledPixels(0.5), ScaledPixels(0.5));
        assert_eq!(drawn.quads.iter().any(|q| q.bounds.contains(&pixel) && q.content_mask.bounds.contains(&pixel)), expected);
    }
}

#[test]
fn a_scrolled_row_keeps_the_last_pixel_inside_nested_overflow_clips() {
    use crate::{Cx, Element, InteractiveElement as _, ParentElement as _, Styled as _, View, div, rgb};
    const ROW: f32 = 6_800_000.;
    struct Rows(ScrollHandle);

    impl View for Rows {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let strip = |height: f32| div().w_full().h(px(height)).flex_shrink_0();
            let mark = |color| strip(8.).bg(rgb(color));
            // The first clip takes its height from layout. The second
            // starts eight points high and loses six to its border. Its
            // height before clipping is exact even at 17 million pixels.
            let short = div().w(px(24.)).h(px(2.)).overflow_hidden().child(mark(0xff0000));
            let inset = div().w(px(24.)).h(px(8.)).border_b_6().border_color(rgb(0)).overflow_hidden().child(mark(0x0000ff));
            // This eight-pixel box loses two pixels to its bottom border.
            let border = div().w(px(24.)).h(px(3.)).border_b_1().border_color(rgb(0)).overflow_hidden().child(mark(0x00ff00));
            let wide = strip(8.).flex().flex_row().overflow_hidden().child(short).child(inset).child(border);
            div().size_full().flex().flex_col().overflow_y_scroll().track_scroll(&self.0).child(strip(ROW)).child(wide).child(strip(150.))
        }
    }

    crate::clock_tests::program();
    let window = crate::open_window(WindowSpec::new("Clips", 96., 96.), |cx| {
        let rows = ScrollHandle::new();
        rows.set_offset_once_laid_out(cx, point(px(0.), px(-ROW)));
        Rows(rows)
    });
    window.with(|cx| cx.set_headless_scale(2.5));
    let until = Instant::now() + Duration::from_secs(20);
    let pixels = loop {
        let (tx, rx) = std::sync::mpsc::channel();
        window.with(move |cx| {
            cx.flush_then(move |cx| {
                let scale = cx.scale_factor();
                let page = frame(&cx.core.items, &cx.core.layers, scale);
                let row = [(1.5, 0xff0000), (61.5, 0x0000ff), (121.5, 0x00ff00)].map(|(x, color)| {
                    let ink = crate::Hsla::from(rgb(color));
                    [3.5, 4.5, 5.5, 6.5].map(|y| {
                        let p = point(ScaledPixels(x), ScaledPixels(y));
                        page.quads.iter().any(|q| q.background.solid == ink && q.bounds.contains(&p) && q.content_mask.bounds.contains(&p))
                    })
                });
                let _ = tx.send((scale, row));
            });
        });
        let (scale, row) = rx.recv_timeout(until.saturating_duration_since(Instant::now())).expect("the scrolled window drew");
        if scale == 2.5 {
            break row;
        }
        assert!(Instant::now() < until, "the window did not take 2.5×");
    };
    window.close();
    let five = [true, true, false, false];
    let six = [true, true, true, false];
    assert_eq!(pixels, [five, five, six], "the last pixel of each nested clip at 2.5×");
}

#[test]
fn a_notch_stops_on_a_row_and_the_same_handle_can_opt_out() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    handle.wheel_row_pitch(28);
    stage.commit(content(&handle));
    wheel(&stage, 48.);
    assert_eq!(offset(&stage, &handle), 56.);
    handle.wheel_row_pitch(0);
    stage.commit(content(&handle));
    wheel(&stage, 48.);
    assert_eq!(offset(&stage, &handle), 104.);
}

#[test]
fn measured_rows_use_the_next_start_even_when_it_is_outside_the_clip() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    handle.wheel_row_starts(Arc::from([0, 44, 88, 132, 168]));
    let mut next = content(&handle);
    next.layers[1].view.height = px(38.);
    stage.commit(next);
    for (by, want) in [(48., 44.), (48., 88.), (48., 132.), (48., 168.), (-48., 132.)] {
        wheel(&stage, by);
        assert_eq!(offset(&stage, &handle), want);
    }
}

#[test]
fn a_partial_turn_and_a_turn_against_an_end_schedule_nothing() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    handle.wheel_row_pitch(28);
    stage.commit(content(&handle));
    let wakes = Rc::new(Cell::new(0));
    let count = wakes.clone();
    *stage.waker.borrow_mut() = Some(Rc::new(move |_| count.set(count.get() + 1)));
    wheel(&stage, -48.);
    for _ in 0..119 {
        wheel(&stage, 0.4);
    }
    assert_eq!(wakes.get(), 0);
    wheel(&stage, 0.4);
    assert_eq!(wakes.get(), 1);
    assert_eq!(offset(&stage, &handle), 56.);
    assert_eq!(stage.sent.get(), 0);
}

#[test]
fn a_new_layout_or_a_drag_drops_an_old_fraction() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    handle.wheel_row_pitch(28);
    stage.commit(content(&handle));
    wheel(&stage, 24.);
    handle.wheel_row_starts(Arc::from([0, 42, 84, 126, 168]));
    stage.commit(content(&handle));
    wheel(&stage, 24.);
    assert_eq!(offset(&stage, &handle), 0.);
    let mut next = content(&handle);
    next.layers[1].set = true;
    next.layers[1].at = (point(px(0.), px(-23.)), 1);
    stage.commit(next);
    wheel(&stage, 24.);
    assert_eq!(offset(&stage, &handle), 23.);
    wheel(&stage, 24.);
    assert_eq!(offset(&stage, &handle), 42.);
}

#[test]
fn repopulating_another_pane_keeps_the_grid_half_turn() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    handle.wheel_row_pitch(28);
    stage.commit(content(&handle));
    report_turn(&stage, 60);
    let mut next = content(&handle);
    let other = ScrollHandle::new();
    next.layers.insert(1, Layer { id: other.id(), rows: None, viewport: rect(0., 0., 20., 150.), ..next.layers[1].clone() });
    next.wheel[0].kind = WheelKind::Scroller(2);
    stage.commit(next);
    report_turn(&stage, 60);
    assert_eq!(offset(&stage, &handle), 56.);
    assert_eq!(offset(&stage, &other), 0.);
}

#[test]
fn fingers_glide_and_sideways_turns_stay_free() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    handle.wheel_row_pitch(28);
    let mut next = content(&handle);
    next.layers[1].axes = (true, true);
    next.layers[1].max.width = px(101.);
    stage.commit(next);
    wheel(&stage, 24.);
    send(&stage, point(px(0.), px(-11.)), ScrollKind::Fingers);
    send(&stage, point(px(0.), px(-4.)), ScrollKind::Glide);
    send(&stage, point(px(-17.), px(0.)), ScrollKind::Wheel);
    wheel(&stage, 24.);
    assert_eq!(offset(&stage, &handle), 15.);
    assert_eq!(stage.showing.borrow().scrollers[&handle.id()].offset.x, px(-17.));
    send(&stage, point(px(0.), px(50.)), ScrollKind::Fingers);
    assert!(stage.showing.borrow().scrollers[&handle.id()].elastic.stretched());
}

#[test]
fn a_nested_scroller_or_wheel_listener_gets_the_turn_once() {
    let (_owner, stage) = surface();
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    outer.wheel_row_pitch(28);
    let mut next = content(&outer);
    let rect = next.layers[1].viewport;
    next.layers.push(Layer { id: inner.id(), rows: None, parent: 1, ..next.layers[1].clone() });
    next.wheel.push(WheelRegion { layer: 1, rect, kind: WheelKind::Scroller(2) });
    stage.commit(next);
    wheel(&stage, 48.);
    assert_eq!(offset(&stage, &inner), 48.);
    assert_eq!(offset(&stage, &outer), 0.);
    let mut next = content(&outer);
    next.wheel.push(WheelRegion { layer: 1, rect, kind: WheelKind::Taker });
    stage.commit(next);
    wheel(&stage, 48.);
    assert_eq!(offset(&stage, &outer), 0.);
    assert_eq!(stage.sent.get(), 1);

    // A remote display needs the entire notch even when no local view
    // will redraw. Probing a previous animation must not send it again.
    outer.wheel_row_pitch(0);
    let mut next = content(&outer);
    next.wheel.push(WheelRegion { layer: 1, rect, kind: WheelKind::Direct });
    stage.commit(next);
    let turn = ScrollWheelEvent { position: point(px(40.), px(40.)), delta: ScrollDelta::Pixels(point(px(0.), px(-48.))), ..Default::default() };
    assert!(stage.scroll(&turn, WheelPass::Turn) == Wheel::Here);
    assert!(stage.scroll(&turn, WheelPass::Probe) == Wheel::Here);
    assert_eq!(stage.sent.get(), 2);
    assert_eq!(offset(&stage, &outer), 0.);
}

#[test]
fn batched_turns_keep_their_full_distance_at_fractional_scales() {
    for (scale, pitch) in [(1_f32, 28), (1.25, 35), (1.5, 43), (1.75, 50), (2., 57)] {
        let (_owner, stage) = surface();
        let handle = ScrollHandle::new();
        handle.wheel_row_pitch(pitch);
        let mut next = content(&handle);
        next.scale = scale;
        next.layers[1].view.height = px(2. * pitch as f32 / scale);
        next.layers[1].max.height = px(30. * pitch as f32 / scale);
        stage.commit(next);
        wheel(&stage, 20. * pitch as f32 / scale);
        assert_eq!((offset(&stage, &handle) * scale).round() as i32, 20 * pitch);
        wheel(&stage, 3000.);
        assert_eq!((offset(&stage, &handle) * scale).round() as i32, 30 * pitch);
    }
}

#[test]
fn stale_or_disabled_stops_return_to_ordinary_scrolling() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    for (i, starts) in [vec![0, 44, 88, 132], vec![0, 44, 44, 168], vec![]].into_iter().enumerate() {
        handle.wheel_row_starts(starts.into());
        stage.commit(content(&handle));
        wheel(&stage, 48.);
        assert_eq!(offset(&stage, &handle), 48. * (i + 1) as f32);
    }
}

#[test]
fn checking_an_old_ease_neither_spends_nor_discards_the_new_fraction() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    handle.wheel_row_pitch(28);
    stage.commit(content(&handle));
    wheel(&stage, 24.);
    let event = ScrollWheelEvent { position: point(px(41.), px(40.)), delta: ScrollDelta::Pixels(point(px(0.), px(-9.))), ..Default::default() };
    assert!(stage.scroll(&event, WheelPass::Probe) == Wheel::Here);
    assert_eq!(offset(&stage, &handle), 0.);
    wheel(&stage, 24.);
    assert_eq!(offset(&stage, &handle), 56.);
}

fn report_turn(stage: &Stage, units: i32) {
    let dy = units as f32 / 120. * crate::platform::WHEEL_NOTCH;
    let event = ScrollWheelEvent { position: point(px(40.), px(40.)), delta: ScrollDelta::Pixels(point(px(0.), px(-dy))), ..Default::default() };
    assert!(stage.scroll(&event, WheelPass::Turn) == Wheel::Here);
}

#[test]
fn legacy_wayland_detents_round_separately_but_headless_distances_stay_in_points() {
    let run = |pass, turns: &[f32]| {
        let (_owner, stage) = surface();
        let handle = ScrollHandle::new();
        handle.wheel_row_pitch(28);
        stage.commit(content(&handle));
        for &turn in turns {
            let delta = ScrollDelta::Pixels(point(px(0.), px(-turn * crate::platform::WHEEL_NOTCH)));
            let event = ScrollWheelEvent { position: point(px(40.), px(40.)), delta, ..Default::default() };
            assert!(stage.scroll(&event, pass) == Wheel::Here);
        }
        offset(&stage, &handle)
    };
    let legacy = WheelPass::wayland(false);
    assert_eq!(run(legacy, &[2.]), run(legacy, &[1., 1.]));
    assert_eq!(run(legacy, &[2., -1.]), 56.);
    assert_eq!(run(WheelPass::Points, &[2.]), 84.);
}

#[test]
fn a_value120_report_can_end_between_two_channels() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    handle.wheel_row_starts(Arc::from([0, 44, 88, 132, 168]));
    let mut next = content(&handle);
    next.layers[1].view.height = px(51.);
    stage.commit(next);
    for (units, to) in [(180, 44.), (60, 88.), (-180, 44.), (-60, 0.)] {
        report_turn(&stage, units);
        assert_eq!(offset(&stage, &handle), to);
    }
}

#[test]
fn the_first_notch_after_a_glide_reaches_the_adjacent_channel() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    handle.wheel_row_starts(Arc::from([0, 44, 88, 132, 168]));
    let mut next = content(&handle);
    next.layers[1].view.height = px(51.);
    stage.commit(next);
    // Stop two points short of Music, approaching it from each side.
    for (by, at, units) in [(42., 42., 120), (2., 46., -120)] {
        send(&stage, point(px(0.), px(-by)), ScrollKind::Glide);
        assert_eq!(offset(&stage, &handle), at);
        report_turn(&stage, units);
        assert_eq!(offset(&stage, &handle), 44.);
    }
}

#[test]
fn a_value120_batch_rounds_each_notch_to_whole_rows() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    handle.wheel_row_pitch(28);
    stage.commit(content(&handle));
    report_turn(&stage, 240);
    assert_eq!(offset(&stage, &handle), 112.);
    report_turn(&stage, i32::MAX);
    assert_eq!(offset(&stage, &handle), 168.);
    report_turn(&stage, i32::MIN);
    assert_eq!(offset(&stage, &handle), 0.);
}

#[test]
fn a_half_turn_then_one_and_a_half_keep_measured_rows_aligned() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    handle.wheel_row_starts(Arc::from([0, 28, 56, 84, 112, 139, 168]));
    stage.commit(content(&handle));
    report_turn(&stage, 60);
    report_turn(&stage, 180);
    assert_eq!(offset(&stage, &handle), 112.);
    report_turn(&stage, i32::MAX);
    assert_eq!(offset(&stage, &handle), 168.);
    report_turn(&stage, i32::MIN);
    assert_eq!(offset(&stage, &handle), 0.);
}

/// What is raised in a scroller moves with it on the display thread, so
/// the wheel draws the window again past the scroller's own edge.
#[test]
fn what_is_raised_past_a_scrollers_edge_is_drawn_again_as_it_scrolls() {
    let (_owner, stage) = surface();
    let handle = ScrollHandle::new();
    let mut next = content(&handle);
    let window = rect(0., 0., 200., 300.);
    next.layers.push(Layer { id: 0, rows: None, parent: 1, viewport: window, raised: true, ..next.layers[1].clone() });
    stage.commit(next);
    {
        let mut drawn = stage.showing.borrow_mut();
        drawn.dirty = false;
        drawn.damage.clear();
    }
    wheel(&stage, 48.);
    let drawn = stage.showing.borrow().damage.iter().copied().reduce(|a, b| a.union(&b));
    assert_eq!(drawn, Some(window));
}
