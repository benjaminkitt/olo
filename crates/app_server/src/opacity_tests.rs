//! An app's windows as see-through as Preferences ▸ Windows ▸ App Rules
//! says: on the screen and in a workspace's picture, but not filling a
//! display, nor in a picture of one window alone.
use super::touch_input_tests::Window;
use crate::{
    render::{output_elements, window_picture, workspace_picture},
    shell::WindowElement,
    test_panels::{Rig, WIDTH, isolated},
};
use olo_protocol::{Request, Settings};
use smithay::{
    backend::renderer::{Color32F, element::Element, pixman::PixmanRenderer},
    utils::{Physical, Point},
    wayland::shell::xdg::XdgShellHandler,
};

/// Windows 0 and 1, each on a display of its own, the last one active.
fn two(rig: &mut Rig) -> ([Window; 2], [WindowElement; 2]) {
    let apps = [Window::framed(rig, 0), Window::framed(rig, 1)];
    let windows = [0, 1].map(|n| rig.state.all_windows().into_iter().find(|w| w.app_id() == format!("olo.test.touch-{n}")).unwrap());
    rig.request_ok(Request::Activate { id: windows[1].id() });
    (apps, windows)
}

/// `app`'s opacity changed as Preferences does.
fn set(rig: &mut Rig, app: &str, opacity: Option<(u8, u8)>) {
    let mut settings: Settings = rig.state.settings.clone();
    settings.tiling.set_app_opacity(app, opacity);
    rig.state.set_settings(settings);
}

/// The opacity of what is in front at `at`.
fn at<E: Element>(elements: &[E], at: Point<i32, Physical>) -> f32 {
    elements.iter().find(|e| e.geometry(1.0.into()).contains(at)).expect("nothing is drawn there").alpha()
}

/// The opacity `w` is drawn with on its display: what its app draws, and
/// its tab, which must have the same.
fn drawn(rig: &Rig, w: &WindowElement) -> f32 {
    let space = &rig.state.space;
    let output = rig.state.display_of(w).unwrap();
    let corner = space.element_location(w).unwrap() - space.output_geometry(&output).unwrap().loc;
    let mut renderer = PixmanRenderer::new().unwrap();
    let (elements, _) = output_elements(&output, space, [], &mut renderer, None, Color32F::BLACK, false);
    let [content, tab] = [(150, 120), (12, 8)].map(|(x, y)| at(&elements, (corner.x + x, corner.y + y).into()));
    assert!(w.decorated());
    assert_eq!(content, tab, "the window and its tab differ");
    content
}

#[test]
fn an_apps_windows_are_as_opaque_as_chosen() {
    isolated("input_handler::opacity_tests::an_apps_windows_are_as_opaque_as_chosen", || {
        let mut rig = Rig::start();
        let (_apps, [amber, blue]) = two(&mut rig);
        assert_eq!((drawn(&rig, &amber), drawn(&rig, &blue)), (1.0, 1.0));

        // One app's, at once; not another's.
        set(&mut rig, "olo.test.touch-0", Some((90, 60)));
        assert_eq!((drawn(&rig, &amber), drawn(&rig, &blue)), (0.6, 1.0));
        set(&mut rig, "olo.test.touch-1", Some((80, 50)));
        assert_eq!((drawn(&rig, &amber), drawn(&rig, &blue)), (0.6, 0.8));
        rig.request_ok(Request::Activate { id: amber.id() });
        assert_eq!((drawn(&rig, &amber), drawn(&rig, &blue)), (0.9, 0.5));

        // Never less than can be seen, whatever the settings say.
        set(&mut rig, "olo.test.touch-0", Some((0, 0)));
        assert_eq!(drawn(&rig, &amber), 0.2);
        set(&mut rig, "olo.test.touch-0", None);
        assert_eq!((drawn(&rig, &amber), drawn(&rig, &blue)), (1.0, 0.5));
    });
}

#[test]
fn a_window_that_says_its_app_later_goes_by_its_rule() {
    isolated("input_handler::opacity_tests::a_window_that_says_its_app_later_goes_by_its_rule", || {
        let mut rig = Rig::start();
        let (mut apps, [amber, _]) = two(&mut rig);
        set(&mut rig, "org.example.Editor", Some((100, 70)));
        assert_eq!(drawn(&rig, &amber), 1.0);
        apps[0].app_id(&mut rig, "org.example.Editor");
        assert_eq!(drawn(&rig, &amber), 0.7);
    });
}

#[test]
fn a_full_screen_window_and_a_picture_of_one_are_opaque() {
    isolated("input_handler::opacity_tests::a_full_screen_window_and_a_picture_of_one_are_opaque", || {
        let mut rig = Rig::start();
        let (mut apps, [amber, blue]) = two(&mut rig);
        for n in [0, 1] {
            set(&mut rig, &format!("olo.test.touch-{n}"), Some((40, 40)));
        }
        let output = rig.panels[0].clone();
        let mut renderer = PixmanRenderer::new().unwrap();
        for w in [&amber, &blue] {
            assert_eq!(drawn(&rig, w), 0.4);
            let (alone, size, _) = window_picture(&mut renderer, &rig.state.space, &[], &output, w.id()).unwrap();
            assert!(!alone.is_empty() && size.w > 0);
            assert!(alone.iter().all(|e| e.alpha() == 1.0), "a picture of one window is see-through");
        }
        // (A picture of the workspace is what the workspace looks like.)
        let there = [(amber.clone(), rig.state.space.element_location(&amber).unwrap())];
        let (whole, _) = workspace_picture(&mut renderer, &output, &rig.state.space, &there);
        assert_eq!(at(&whole, (150, 120).into()), 0.4);

        rig.state.fullscreen_request(blue.0.toplevel().unwrap().clone(), None);
        apps[1].follow_sizes(&mut rig);
        assert!(blue.meta().fullscreen.get());
        assert_eq!(blue.opacity(), 1.0);
        // (With another in front of it, on the same display.)
        rig.state.space.map_element(amber.clone(), (WIDTH, 0), false);
        rig.request_ok(Request::Activate { id: amber.id() });
        rig.state.space.refresh();
        let (elements, _) = output_elements(&rig.panels[1], &rig.state.space, [], &mut renderer, None, Color32F::BLACK, false);
        let there: Vec<f32> = elements.iter().filter(|e| e.geometry(1.0.into()).contains(Point::from((150, 120)))).map(|e| e.alpha()).collect();
        assert_eq!(there, [0.4, 1.0], "see-through in front, and full screen behind it");
        rig.state.unfullscreen_request(blue.0.toplevel().unwrap().clone());
        assert_eq!(blue.opacity(), 0.4);
    });
}

#[test]
fn a_drag_never_fades_past_the_apps_window_opacity() {
    isolated("input_handler::opacity_tests::a_drag_never_fades_past_the_apps_window_opacity", || {
        let mut rig = Rig::start();
        let (mut apps, [amber, blue]) = two(&mut rig);
        let id = "olo.test.touch-0";
        apps[1].app_id(&mut rig, id);
        set(&mut rig, id, Some((96, 87)));
        assert_eq!((drawn(&rig, &amber), drawn(&rig, &blue)), (0.87, 0.96));
        rig.request_ok(Request::Activate { id: amber.id() });
        assert_eq!((drawn(&rig, &amber), drawn(&rig, &blue)), (0.96, 0.87));
        amber.meta().ghost.set(true);
        for (percent, expected) in [(100, 0.45), (60, 0.45), (20, 0.20)] {
            set(&mut rig, id, Some((percent, percent)));
            assert_eq!(drawn(&rig, &amber), expected, "{percent}% over a sibling");
        }
        amber.meta().ghost.set(false);
        assert_eq!(drawn(&rig, &amber), 0.2);
    });
}

#[test]
fn window_opacity_damages_the_content_once_without_a_client_commit() {
    use smithay::backend::renderer::damage::OutputDamageTracker;
    isolated("input_handler::opacity_tests::window_opacity_damages_the_content_once_without_a_client_commit", || {
        let mut rig = Rig::start();
        let (_apps, [amber, _]) = two(&mut rig);
        let mut renderer = PixmanRenderer::new().unwrap();
        let output = &rig.panels[0].clone();
        let mut tracker = OutputDamageTracker::from_output(output);
        let at = Point::from((150, 120));
        let mut damaged = |rig: &Rig| {
            let (elements, _) = output_elements(output, &rig.state.space, [], &mut renderer, None, Color32F::BLACK, false);
            tracker.damage_output(1, &elements).unwrap().0.is_some_and(|rects| rects.iter().any(|r| r.contains(at)))
        };
        assert!(damaged(&rig));
        assert!(!damaged(&rig));
        for rule in [Some((96, 87)), Some((96, 60)), None] {
            set(&mut rig, &amber.app_id(), rule);
            assert!(damaged(&rig));
            assert!(!damaged(&rig));
        }
    });
}

fn faded_page(renderer: &mut PixmanRenderer, w: &WindowElement, scale: f64) -> Vec<u8> {
    use smithay::{
        backend::{
            allocator::Fourcc,
            renderer::{Bind, ExportMem, Offscreen, damage::OutputDamageTracker},
        },
        utils::{Rectangle, Transform},
    };
    let size = (480, 400);
    let mut image = renderer.create_buffer(Fourcc::Abgr8888, size.into()).unwrap();
    let mut fb = renderer.bind(&mut image).unwrap();
    let parts: Vec<crate::shell::WindowRenderElement<_>> = w.render_parts(renderer, (0, 0).into(), scale.into(), w.opacity(), false);
    assert!(parts.len() >= 2);
    let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
    tracker.render_output(renderer, &mut fb, 0, &parts, [1.0; 4]).unwrap();
    let copy = renderer.copy_framebuffer(&fb, Rectangle::from_size(size.into()), Fourcc::Abgr8888).unwrap();
    renderer.map_texture(&copy).unwrap().to_vec()
}

#[test]
fn window_opacity_is_uniform_across_an_opaque_page_and_its_edges() {
    isolated("input_handler::opacity_tests::window_opacity_is_uniform_across_an_opaque_page_and_its_edges", || {
        let mut rig = Rig::start();
        let mut app = Window::on_panel(&mut rig, 0, false);
        let page = app.add_page(&mut rig);
        let w = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        set(&mut rig, &w.app_id(), Some((60, 60)));
        let mut renderer = PixmanRenderer::new().unwrap();
        let mut failures = Vec::new();
        for (kind, regions) in [
            ("XRGB", &[][..]),
            ("ARGB", &[(0, 0, 121, 107)][..]),
            ("adjacent", &[(0, 0, 60, 107), (60, 0, 61, 107)][..]),
            ("overlap", &[(0, 0, 80, 107), (79, 0, 42, 107)][..]),
            ("past all edges", &[(-5, -10, 131, 127)][..]),
        ] {
            if !regions.is_empty() {
                app.argb_page(&mut rig, &page, regions, true, None);
            }
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                let bytes = faded_page(&mut renderer, &w, scale);
                if let Some((i, pixel)) = bytes.as_chunks::<4>().0.iter().enumerate().find(|(_, p)| p[0].abs_diff(102) > 1 || p[3] != 255) {
                    failures.push((kind, scale, i % 480, i / 480, *pixel));
                }
            }
        }
        assert!(failures.is_empty(), "expected 60% black throughout (page, scale, x, y, wrong pixel): {failures:?}");
    });
}

#[test]
fn window_opacity_keeps_an_uncovered_edge_visible() {
    isolated("input_handler::opacity_tests::window_opacity_keeps_an_uncovered_edge_visible", || {
        let mut rig = Rig::start();
        let mut app = Window::on_panel(&mut rig, 0, false);
        let page = app.add_page(&mut rig);
        let w = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        set(&mut rig, &w.app_id(), Some((60, 60)));
        let mut renderer = PixmanRenderer::new().unwrap();
        // Each hint leaves the last column uncovered. The black parent
        // should show through the clear pixel, faded over white.
        for regions in
            [&[(0, 0, 120, 107)][..], &[(0, 0, 60, 107), (60, 0, 60, 107)][..], &[(0, 0, 80, 107), (79, 0, 41, 107)][..], &[(-1, 0, 121, 107)][..], &[(0, 0, 120, 107), (-200, -200, 121, 107)][..]]
        {
            let x = 120;
            app.argb_page(&mut rig, &page, regions, true, Some((x, 50)));
            let bytes = faded_page(&mut renderer, &w, 1.0);
            let i = (((53 + 50) * 480 + 61 + x) * 4) as usize;
            assert!(bytes[i].abs_diff(102) <= 1, "at {x},50 with {regions:?}: {:?}", &bytes[i..i + 4]);
        }
    });
}

#[test]
fn a_second_copy_of_a_surface_repaints_when_it_catches_up() {
    use smithay::{
        backend::{
            allocator::Fourcc,
            renderer::{
                Bind, ExportMem, Offscreen,
                damage::OutputDamageTracker,
                element::{
                    Kind,
                    solid::{SolidColorBuffer, SolidColorRenderElement},
                },
            },
        },
        utils::{Rectangle, Transform},
    };
    let size = (80, 40);
    let mut renderer = PixmanRenderer::new().unwrap();
    let mut image = renderer.create_buffer(Fourcc::Abgr8888, size.into()).unwrap();
    let mut fb = renderer.bind(&mut image).unwrap();
    let mut tracker = OutputDamageTracker::new(size, 1.0, Transform::Normal);
    // The first copy already has the new picture. Its neighbor still
    // shows the previous one until the next frame.
    let mut buffer = SolidColorBuffer::new((40, 40), [1.0; 4]);
    let at = |x, buffer: &SolidColorBuffer| SolidColorRenderElement::from_buffer(buffer, (x, 0), 1.0, 1.0, Kind::Unspecified);
    let old = at(40, &buffer);
    buffer.set_color([0.0, 0.0, 0.0, 1.0]);
    let mut repeated = Vec::new();
    for (age, right, expected) in [(0, old, 255), (1, at(40, &buffer), 0)] {
        let parts = [at(0, &buffer), right];
        tracker.render_output(&mut renderer, &mut fb, age, &parts, [1.0; 4]).unwrap();
        let copy = renderer.copy_framebuffer(&fb, Rectangle::from_size(size.into()), Fourcc::Abgr8888).unwrap();
        let bytes = renderer.map_texture(&copy).unwrap();
        assert_eq!((bytes[0], bytes[60 * 4]), (0, expected), "frame {age}, unchanged frames repainted: {repeated:?}");
        if tracker.render_output(&mut renderer, &mut fb, 1, &parts, [1.0; 4]).unwrap().damage.is_some() {
            repeated.push(age);
        }
    }
    assert!(repeated.is_empty(), "unchanged frames repainted: {repeated:?}");
}

#[test]
fn window_opacity_follows_the_fitted_and_cropped_page() {
    use smithay::{
        backend::{
            allocator::Fourcc,
            renderer::{Bind, ExportMem, Offscreen, damage::OutputDamageTracker, element::utils::CropRenderElement},
        },
        utils::{Rectangle, Transform},
    };
    isolated("input_handler::opacity_tests::window_opacity_follows_the_fitted_and_cropped_page", || {
        let mut rig = Rig::start();
        let mut app = Window::on_panel(&mut rig, 0, false);
        app.add_page(&mut rig);
        let w = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        set(&mut rig, &w.app_id(), Some((60, 60)));
        let mut renderer = PixmanRenderer::new().unwrap();
        let mut failures = Vec::new();
        for (factor, offset, size) in [(2.0, (0, 0), (480, 400)), (0.5, (0, 0), (320, 240)), (1.0, (-87, -65), (480, 400)), (1.25, (-33, -27), (480, 400))] {
            let area = Rectangle::from_size(size.into());
            let mut image = renderer.create_buffer(Fourcc::Abgr8888, size.into()).unwrap();
            let mut fb = renderer.bind(&mut image).unwrap();
            let parts: Vec<crate::shell::WindowRenderElement<_>> = w.render_parts(&mut renderer, (0, 0).into(), 1.0.into(), w.opacity(), false);
            let fitted: Vec<_> = parts.into_iter().filter_map(|e| CropRenderElement::from_element(crate::render::place(e, factor, offset.into()), 1.0, area)).collect();
            assert!(fitted.len() >= 2);
            OutputDamageTracker::new(size, 1.0, Transform::Normal).render_output(&mut renderer, &mut fb, 0, &fitted, [1.0; 4]).unwrap();
            let copy = renderer.copy_framebuffer(&fb, Rectangle::from_size(size.into()), Fourcc::Abgr8888).unwrap();
            let pixels = renderer.map_texture(&copy).unwrap().as_chunks::<4>().0;
            let wrong = pixels.iter().filter(|p| p[0].abs_diff(102) > 1 || p[3] != 255).count();
            if wrong != 0 {
                let at = |x: usize, y: usize| pixels[y * size.0 as usize + x][0];
                failures.push((factor, offset, wrong, at(80, 80), at(200, 180)));
            }
        }
        assert!(failures.is_empty(), "expected 102 throughout (factor, offset, wrong pixels, samples at 80/80 and 200/180): {failures:?}");
    });
}

#[test]
fn window_opacity_repaints_when_the_page_changes_coverage() {
    use smithay::{
        backend::{
            allocator::Fourcc,
            renderer::{Bind, ExportMem, Offscreen, damage::OutputDamageTracker},
        },
        utils::{Rectangle, Transform},
    };
    isolated("input_handler::opacity_tests::window_opacity_repaints_when_the_page_changes_coverage", || {
        let mut rig = Rig::start();
        let mut app = Window::on_panel(&mut rig, 0, false);
        let page = app.add_page(&mut rig);
        let w = rig.state.all_windows().into_iter().find(|w| w.app_id() == "olo.test.touch-0").unwrap();
        set(&mut rig, &w.app_id(), Some((60, 60)));
        let size = (240, 200);
        let mut renderer = PixmanRenderer::new().unwrap();
        let mut image = renderer.create_buffer(Fourcc::Abgr8888, size.into()).unwrap();
        let mut fb = renderer.bind(&mut image).unwrap();
        let tracker = || OutputDamageTracker::new(size, 1.0, Transform::Normal);
        let mut aged = tracker();
        let mut failures = Vec::new();
        // Change the hint in each direction, first with one damaged corner,
        // then without a new buffer. Only drop the hint on an all-black page.
        for (opaque, attach) in [(false, true), (true, true), (false, true), (true, true), (false, false), (true, false)] {
            app.update_page(&mut rig, &page, opaque, attach);
            let parts: Vec<crate::shell::WindowRenderElement<_>> = w.render_parts(&mut renderer, (0, 0).into(), 1.0.into(), w.opacity(), false);
            let mut draw = |tracker: &mut OutputDamageTracker, age| {
                tracker.render_output(&mut renderer, &mut fb, age, &parts, [1.0; 4]).unwrap();
                let copy = renderer.copy_framebuffer(&fb, Rectangle::from_size(size.into()), Fourcc::Abgr8888).unwrap();
                renderer.map_texture(&copy).unwrap().to_vec()
            };
            let partial = draw(&mut aged, 1);
            let fresh = draw(&mut tracker(), 0);
            let expected = if opaque { 102 } else { 41 };
            let interior = (80 * 240 + 80) * 4;
            if partial != fresh || fresh[interior].abs_diff(expected) > 1 {
                failures.push((opaque, attach, partial[interior], fresh[interior], expected));
            }
            assert!(aged.render_output(&mut renderer, &mut fb, 1, &parts, [1.0; 4]).unwrap().damage.is_none(), "unchanged page repainted");
        }
        assert!(failures.is_empty(), "(opaque, new buffer, partial, fresh, expected): {failures:?}");
    });
}

#[test]
fn window_opacity_matches_the_first_rule_for_a_web_app_and_leaves_menus_opaque() {
    isolated("input_handler::opacity_tests::window_opacity_matches_the_first_rule_for_a_web_app_and_leaves_menus_opaque", || {
        let mut rig = Rig::start();
        let (mut apps, [amber, _]) = two(&mut rig);
        let (chrome, id) = olo_xdg::apps::WEB_APPS[0];
        apps[0].app_id(&mut rig, chrome);
        let mut settings = rig.state.settings.clone();
        settings.tiling.set_app_opacity(id, Some((90, 60)));
        settings.tiling.app_opacity.as_mut().unwrap().push(olo_protocol::AppOpacity { app_id: id.into(), focused: 50, unfocused: 30 });
        rig.state.set_settings(settings);
        assert_eq!(drawn(&rig, &amber), 0.6);
        rig.request_ok(Request::Activate { id: amber.id() });
        assert_eq!(drawn(&rig, &amber), 0.9);
        let menu = apps[0].open_menu(&mut rig);
        let mut renderer = PixmanRenderer::new().unwrap();
        let popup = amber.menu_elements(&mut renderer, (0, 0).into(), 1.0.into(), 1.0);
        assert!(!popup.is_empty() && popup.iter().all(|e| e.alpha() == 1.0));
        apps[0].close_menu(&mut rig, menu);
        set(&mut rig, id, Some((100, 100)));
        assert_eq!(drawn(&rig, &amber), 1.0);
    });
}
