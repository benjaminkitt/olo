use super::*;

#[test]
fn a_restored_empty_preview_waits_for_new_screenshot() {
    for ask in [false, true] {
        let mut session = CaptureSession::empty();
        session.valid_delay = true;
        assert_eq!(session.initial(Err("Missing folder"), Default::default(), ask), ask);
        assert!(!session.busy && !session.approved);
        let actions = session.allowed();
        assert!(actions.allows("capture-new"));
        assert!(!actions.copy && !actions.save);
    }
    let mut session = CaptureSession::empty();
    assert!(!session.initial(Err("Missing folder"), Default::default(), true));
    session.valid_delay = true;
    session.pending_form = true;
    assert!(!session.initial(Err("Missing folder"), Default::default(), true));
}

#[test]
fn approving_previews_closes_the_other_question_without_taking_its_picture() {
    use olo_kit::lint::{Lint, drawn, until_drawn};
    let _lint = Lint::new();
    let dir = crate::test_dir::new("capture-overlap");
    let access = RememberedAccess::open(dir.path(), "test", "capture", "example");
    let open = || {
        let current = access.clone();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 360., 210.), move |_| {
            let mut session = CaptureSession::empty();
            session.remembered = current;
            session.app = "Test".into();
            session.settings.delay = 60;
            session.valid_delay = true;
            session
        });
        let (question, serial) = drawn(&window, |cx| {
            cx.update_main_view(|s: &mut CaptureSession, cx| {
                s.request(cx);
                (s.question.as_ref().unwrap().clone(), s.serial)
            })
            .unwrap()
        });
        (window, question, serial)
    };
    let (waiting, _, stale) = open();
    let (chosen, prompt, _) = open();
    drawn(&prompt, |cx| {
        let nodes = cx.agent_nodes();
        let always = nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == olo_kit::tr!("Always Allow"))).unwrap();
        cx.click_at(always.bounds.center());
    });
    until_drawn(&chosen, "the chosen window's countdown", |s, _| matches!(s.pending, Some(Pending::Countdown(_))));
    assert!(access.allows(PREVIEW));
    drawn(&waiting, move |cx| {
        cx.update_main_view(|s: &mut CaptureSession, cx| {
            s.access_changed(cx);
            s.message(CaptureMessage(Event::Answer(stale, true)), cx);
            assert!(s.question.is_none() && s.allowed().capture && s.picture.is_none());
            s.request(cx);
            assert!(matches!(s.pending, Some(Pending::Countdown(_))));
            s.answer(s.serial, false, cx);
        })
        .unwrap();
    });
    chosen.close();
    waiting.close();
}

#[test]
fn a_countdown_keeps_cancel_and_blocks_capture_across_a_language_change() {
    use olo_kit::lint::{Lint, drawn, until_drawn};
    struct Preview(CaptureParts);
    impl View for Preview {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            div().flex().flex_col().size_full().child(self.0.preview()).child(self.0.caption())
        }
    }

    crate::test_language::in_language("de", || {
        let _lint = Lint::new();
        let preview = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 360., 210.), |cx| {
            let session = cx.new_view(|_| CaptureSession::empty());
            let parts = CaptureParts::attach(cx, session);
            parts.set_caption_separate(true, cx);
            Preview(parts)
        });
        let alert = drawn(&preview, |cx| {
            cx.update_main_view(|w: &mut Preview, cx| {
                w.0.session.update(cx, |s, cx| {
                    s.delay(Settings { delay: 60, ..Default::default() }, cx);
                    s.question.as_ref().unwrap().clone()
                })
            })
            .unwrap()
        });
        let original = drawn(&alert, |cx| cx.window_title().to_string());
        assert_ne!(original, capture_prompt::COUNTDOWN);
        let me = std::process::id() as i32;
        let mut window: olo_protocol::WindowInfo = serde_json::from_value(serde_json::json!({
            "id": 6, "surface": 19, "app_id": "test", "title": original, "pid": me,
            "workspace": 0, "minimized": false, "focused": true
        }))
        .unwrap();

        // The display can still report the old title while the alert handles its next tick.
        olo_kit::words::set("fr");
        assert!(capture_prompt::visible(&window));
        window.minimized = true;
        assert!(!capture_prompt::visible(&window));
        window.minimized = false;
        window.pid = Some(me ^ 1);
        assert!(!capture_prompt::visible(&window));
        capture_prompt::update(&alert, 1);
        drawn(&alert, |cx| {
            assert_eq!(cx.window_title().as_str(), olo_kit::words::tr(capture_prompt::COUNTDOWN));
            let nodes = cx.agent_nodes();
            let button = |name: &str| nodes.iter().find(|node| node.role == "Button" && node.name.as_ref().is_some_and(|text| text.as_ref() == name)).unwrap().bounds;
            assert_ne!(button(olo_kit::tr!("Take Now")), button(olo_kit::tr!("Cancel")));
            cx.click_at(button(olo_kit::tr!("Cancel")).center());
        });
        until_drawn(&preview, "the canceled countdown", |w, cx| !w.0.session.read(cx).busy);
        let caption = || drawn(&preview, |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "Label" && !n.offscreen).unwrap().name.unwrap());
        assert_eq!(caption(), "Annulée");
        // No further capture event should be needed to translate the label.
        olo_kit::words::set("de");
        olo_kit::refresh_all_windows();
        assert_eq!(caption(), "Abgebrochen");
        preview.close();
    });
}

#[test]
fn revocation_cancels_a_countdown_and_keeps_the_already_approved_picture() {
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::new("capture-access");
    let access = RememberedAccess::open(dir.path(), "test", "capture", "example");
    access.remember(PREVIEW, PREVIEW_LABEL).unwrap();
    let current = access.clone();
    let w = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 360., 210.), move |_| {
        let mut session = CaptureSession::empty();
        session.remembered = current;
        session.app = "Test".into();
        session
    });
    let (epoch, serial) = olo_kit::lint::drawn(&w, |cx| {
        cx.update_main_view(|s: &mut CaptureSession, cx| {
            let source = Arc::new(Picture { image: image::RgbaImage::new(8, 4), png: vec![] });
            s.message(CaptureMessage(Event::Taken(s.epoch, Ok(source))), cx);
            s.settings.delay = 60;
            s.request(cx);
            assert!(matches!(s.pending, Some(Pending::Countdown(_))));
            (s.epoch, s.serial)
        })
        .unwrap()
    });
    access.revoke(PREVIEW).unwrap();
    olo_kit::lint::drawn(&w, move |cx| {
        cx.update_main_view(|s: &mut CaptureSession, cx| {
            s.access_changed(cx);
            s.message(CaptureMessage(Event::Tick(serial, 42)), cx);
            let late = Arc::new(Picture { image: image::RgbaImage::new(12, 8), png: vec![] });
            s.message(CaptureMessage(Event::Taken(epoch, Ok(late))), cx);
            assert!(!s.busy && s.pending.is_none());
            assert_eq!(s.picture.as_ref().unwrap().image.dimensions(), (8, 4));
            s.request(cx);
            assert!(matches!(s.pending, Some(Pending::First(_))));
            s.answer(s.serial, false, cx);
        })
        .unwrap()
    });
    w.close();
}

#[test]
fn a_record_command_belongs_to_the_native_menu_only() {
    let blank = Allowed { idle: true, capture: true, ..Allowed::default() };
    assert!(blank.allows("capture-new"));
    assert!(!blank.allows("capture-save"));
    assert!(!blank.allows("capture-copy"));
    let loaded = Allowed { copy: true, save: true, ..blank };
    assert!(loaded.allows("capture-copy") && loaded.allows("capture-save"));
    for cmd in ["screen", "window", "region", "pause", "stop", "encoder-cpu", "camera", "--record", "capture-record"] {
        assert!(!loaded.allows(cmd));
    }
    for cmd in ["capture-new", "capture-copy", "capture-save", "record"] {
        assert!(!Allowed::default().allows(cmd));
    }
}

#[test]
fn recording_choices_follow_the_available_encoders() {
    let mut options = RecordOptions::default();
    assert!(options.toggle("gif"));
    let menu = options.record_menu(None);
    for cmd in ["sound-microphone", "sound-computer", "encoder-vaapi", "encoder-nvidia", "codec-hevc", "codec-av1"] {
        assert!(!menu.find_action(cmd).unwrap().enabled, "{cmd}");
    }
    for cmd in ["window", "screen", "region", "library", "encoder-cpu", "codec-h264", "countdown-10"] {
        assert!(menu.find_action(cmd).unwrap().enabled, "{cmd}");
    }
    assert!(options.toggle("countdown-10"));
    assert_eq!(options.recordings.countdown, 10);
    assert!(options.toggle("show-clicks"));
    assert!(options.recordings.show_clicks);
    assert!(!options.toggle("unknown"));
}

#[test]
fn every_preview_size_is_in_device_pixels() {
    let room = (157., 90.);
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        let (width, height) = fitted(room, scale, (1920, 1080)).unwrap();
        let border = 4. * style::line_pixels(scale);
        assert!(width as f32 + border <= room.0 * scale);
        assert!(height as f32 + border <= room.1 * scale);
        assert!((width as f32 * 9. / 16. - height as f32).abs() <= 1.);
        assert_eq!(fitted(room, scale, (10, 5)), Some((10, 5)));
    }
    assert_eq!(fitted((0., 0.), 1., (100, 100)), None);
}

#[test]
fn the_empty_preview_leaves_space_around_the_drawing() {
    let large = 48. + 2. * m::TIGHT;
    let small = 32. + 2. * m::TIGHT;
    for (edge, expected) in [(large, Some(48.)), (large - 0.5, Some(32.)), (small, Some(32.)), (small - 0.5, None), (1., None), (0., None)] {
        assert_eq!(drawing_size(edge, 220.), expected);
        assert_eq!(drawing_size(220., edge), expected);
    }
    for p in [palette::Palette::light(), palette::Palette::dark()] {
        let well = empty_well(&p);
        assert!(palette::luminance(well) < palette::luminance(p.panel_background));
    }
}

#[test]
fn a_short_preview_centres_the_thumbnail_and_dimensions_side_by_side() {
    let _lint = olo_kit::lint::Lint::new();
    let w = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 298., 34.), |_| CaptureSession::empty());
    olo_kit::lint::until_drawn(&w, "the empty preview", |s, _| s.room.1 > 0.);
    let empty = olo_kit::lint::nodes(&w);
    let note = empty.iter().find(|n| n.role == "Label" && !n.offscreen).unwrap();
    assert!((note.y + note.height / 2. - 17.).abs() < 1.5, "The empty caption should fill the short well");
    olo_kit::lint::drawn(&w, |cx| {
        cx.update_main_view(|s: &mut CaptureSession, cx| {
            let picture = Picture { image: image::RgbaImage::new(320, 200), png: vec![] };
            s.message(CaptureMessage(Event::Taken(s.epoch, Ok(Arc::new(picture)))), cx);
        })
        .unwrap();
    });
    olo_kit::lint::until_drawn(&w, "the fitted thumbnail", |s, _| s.preview.is_some());
    let (size, scale) = olo_kit::lint::drawn(&w, |cx| cx.update_main_view(|s: &mut CaptureSession, cx| (s.preview.as_ref().unwrap().0.1, cx.scale_factor())).unwrap());
    let nodes = olo_kit::lint::nodes(&w);
    let label = nodes.iter().find(|n| n.role == "Label" && !n.offscreen).unwrap();
    assert_eq!(size, fitted((298., 34.), scale, (320, 200)).unwrap());
    assert_eq!(label.name.as_deref(), Some("320 × 200 px"));
    let width = (size.0 as f32 + 4. * style::line_pixels(scale)) / scale;
    assert!((label.x + label.width / 2. - (298. + width + m::TIGHT) / 2.).abs() < 1.5);
    assert!((label.y + label.height / 2. - 17.).abs() < 1.5);
    w.close();
}

#[test]
fn the_preview_reports_its_own_resize_and_keeps_the_last_thumbnail() {
    let _lint = olo_kit::lint::Lint::new();
    let w = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 360., 210.), |_| CaptureSession::empty());
    let image = || {
        let nodes = olo_kit::lint::drawn(&w, |cx| olo_kit::agent::tree(cx).nodes);
        let mut images = nodes.into_iter().filter(|n| n.role == "Image" && !n.offscreen);
        let image = images.next().unwrap();
        assert!(images.next().is_none());
        image
    };
    let empty = image();
    assert!(!empty.busy);
    let wanted = olo_kit::lint::drawn(&w, |cx| {
        cx.update_main_view(|s: &mut CaptureSession, cx| {
            let source = Arc::new(Picture { image: image::RgbaImage::new(640, 400), png: vec![] });
            let old = preview_of(&source.image, 480, 300).unwrap();
            let shown = (1, (480, 300));
            let size = preview_fit(s.room, cx.scale_factor(), source.image.dimensions(), "640 × 400 px").unwrap().size;
            let wanted = (1, size);
            s.picture = Some(source);
            s.taken = 1;
            s.preview = Some((shown, old.clone()));
            // Hold the worker reply until the intermediate frame is visible.
            assert_eq!(s.previews.want(wanted, Some(shown)), Some(wanted));
            let (key, retained) = s.image(size, cx).unwrap();
            assert!(Arc::ptr_eq(&old, &retained));
            assert_eq!(s.preview_look(Some(key)), PreviewLook::Resizing { shown, wanted });
            s.set_preview_name("Letztes Bildschirmfoto", cx);
            wanted
        })
        .unwrap()
    });
    let resizing = image();
    assert_eq!(resizing.name.as_deref(), Some("Letztes Bildschirmfoto"));
    assert_eq!((resizing.width, resizing.height), (empty.width, empty.height));
    assert!(resizing.busy);
    olo_kit::lint::drawn(&w, move |cx| {
        cx.update_main_view(|s: &mut CaptureSession, cx| {
            let (_, (width, height)) = wanted;
            let ready = preview_of(&s.picture.as_ref().unwrap().image, width, height).unwrap();
            s.message(CaptureMessage(Event::Preview(wanted, Some(ready))), cx);
            s.set_preview_name(" ", cx);
            assert_eq!(s.preview_look(s.preview.as_ref().map(|p| p.0)), PreviewLook::Image(wanted));
        })
        .unwrap();
    });
    let ready = image();
    assert!(!ready.busy);
    assert_eq!(ready.name, empty.name);
    w.close();
}

#[test]
fn a_capture_replaces_the_drawing_before_the_preview_is_ready() {
    let _lint = olo_kit::lint::Lint::new();
    let w = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 360., 210.), |_| CaptureSession::empty());
    olo_kit::lint::drawn(&w, |cx| {
        cx.update_main_view(|s: &mut CaptureSession, cx| {
            assert_eq!(s.caption(), olo_kit::words::tr("No screenshot yet"));
            assert_eq!(s.preview_look(None), PreviewLook::Empty);
            s.begin("Taking a screenshot…");
            s.pending = Some(Pending::First(Settings::default()));
            s.answer(s.serial, false, cx);
            assert_eq!(s.caption(), olo_kit::words::tr("Canceled"));
            assert!(!s.failed && !s.approved);
            assert_eq!(s.preview_look(None), PreviewLook::Empty);

            let source = Arc::new(Picture { image: image::RgbaImage::new(8, 4), png: vec![] });
            s.message(CaptureMessage(Event::Taken(s.epoch, Ok(source.clone()))), cx);
            s.room = (160., 90.);
            let key = (s.taken, (8, 4));
            assert_eq!(s.previews.want(key, None), Some(key));
            assert!(s.image(key.1, cx).is_none());
            assert_eq!(s.preview_look(None), PreviewLook::Pending);
            assert_eq!(s.caption(), "8 × 4 px");

            let image = preview_of(&source.image, 8, 4).unwrap();
            s.message(CaptureMessage(Event::Preview(key, Some(image.clone()))), cx);
            let (ready, shown) = s.image(key.1, cx).unwrap();
            assert_eq!(s.preview_look(Some(ready)), PreviewLook::Image(key));
            assert!(Arc::ptr_eq(&image, &shown));
            s.fail("Couldn’t take the screenshot.");
            assert!(s.failed);
            s.begin("Taking a screenshot…");
            assert!(!s.failed);
            s.pending = Some(Pending::Countdown(Settings::default()));
            s.answer(s.serial, false, cx);
            assert_eq!(s.caption(), olo_kit::words::tr("Canceled"));
            assert!(!s.failed);
            assert!(Arc::ptr_eq(&s.image(key.1, cx).unwrap().1, &image));
            assert!(Arc::ptr_eq(s.picture.as_ref().unwrap(), &source));

            // The previous worker can finish before the new picture has
            // asked for its first thumbnail.
            let late = (s.taken, (4, 2));
            assert_eq!(s.previews.want(late, Some(key)), Some(late));
            s.message(CaptureMessage(Event::Taken(s.epoch, Ok(source.clone()))), cx);
            s.message(CaptureMessage(Event::Preview(late, preview_of(&source.image, 4, 2))), cx);
            assert!(s.preview.is_none() && !s.previews.making);
            assert_eq!(s.preview_look(None), PreviewLook::Pending);
        })
        .unwrap();
    });
    w.close();
}

#[test]
fn a_pending_form_holds_the_capture_buttons_and_menu() {
    let _lint = olo_kit::lint::Lint::new();
    let w = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 360., 210.), |_| CaptureSession::empty());
    olo_kit::lint::drawn(&w, |cx| {
        cx.update_main_view(|s: &mut CaptureSession, cx| {
            s.busy = false;
            s.configure(false, false, false, 0, "First", 0, cx);
            assert!(s.allowed().capture);
            s.pending_form(true, cx);
            assert!(!s.allowed().idle && !s.allowed().capture);
            assert!(!s.otalk_menus()[0].find_action("capture-new").unwrap().enabled);
            s.configure(true, true, false, 5, "Next", 1, cx);
            assert!(!s.allowed().capture);
            s.pending_form(false, cx);
            assert!(s.allowed().capture);
            assert_eq!(s.settings.delay, 5);
            assert_eq!(s.name, "Next");
        })
        .unwrap();
    });
    w.close();
}

#[test]
fn a_format_change_reports_only_the_new_name_issue() {
    let mut shot = CaptureSession::empty();
    let typed = format!("Private{}", "x".repeat(244));
    assert_eq!(typed.len(), 251);
    assert!(shot.configure_name(&typed, 0));
    assert_eq!(shot.name_issue, None);
    assert!(shot.configure_name(&typed, 4));
    assert_eq!(shot.name_issue, Some(work::NameIssue::Long));
    assert!(!shot.configure_name(&typed, 3));
    assert!(!shot.configure_name(&format!("{typed}x"), 3));
    let report: serde_json::Value = serde_json::from_str(&shot.report().0).unwrap();
    assert_eq!(report["nameIssue"], "long");
    assert!(!report.to_string().contains("Private"));
    assert!(shot.configure_name(&typed, 0));
    assert_eq!(shot.name, typed);
    assert_eq!(shot.name_issue, None);
    let report: serde_json::Value = serde_json::from_str(&shot.report().0).unwrap();
    assert!(report["nameIssue"].is_null());
    assert!(!report.to_string().contains("Private"));
    assert!(!shot.configure_name(&typed, -1));
    assert!(!shot.valid_format);
    assert!(shot.configure_name("A\tB", 0));
    assert_eq!(shot.name_issue, Some(work::NameIssue::Control));
    assert!(shot.configure_name("  ", 0));
    assert_eq!(shot.name_issue, Some(work::NameIssue::Empty));
}

#[test]
fn rearranged_capture_controls_share_the_preview_and_the_pending_form_guard() {
    use olo_kit::lint::{Lint, drawn, nodes, until_drawn};

    struct Host {
        parts: CaptureParts,
        separate: bool,
    }

    impl View for Host {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let column = div().flex().flex_col().size_full().gap(px(m::SPACING)).p(px(m::WINDOW_INSET)).child(div().flex_1().min_h_0().child(self.parts.preview()));
            if self.separate {
                column.child(self.parts.caption()).child(div().flex().gap(px(m::SPACING)).child(self.parts.take_button()).child(self.parts.copy_button(true, cx)).child(self.parts.save_button()))
            } else {
                column.child(self.parts.actions(cx))
            }
        }
    }

    let _lint = Lint::new();
    let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 610., 290.), |cx| {
        let session = cx.new_view(|_| CaptureSession::empty());
        let parts = CaptureParts::attach(cx, session);
        parts.set_caption_separate(true, cx);
        parts.session.update(cx, |s, cx| {
            s.configure(false, true, false, 0, "test", 0, cx);
            let source = Arc::new(Picture { image: image::RgbaImage::new(64, 32), png: vec![] });
            s.message(CaptureMessage(Event::Taken(s.epoch, Ok(source))), cx);
        });
        Host { parts, separate: true }
    });
    until_drawn(&window, "the compact copy button", |_, cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some("Copy") && n.enabled));
    let shown = nodes(&window);
    let button = |label: &str| shown.iter().find(|n| n.name.as_deref() == Some(label));
    assert!(button("New Screenshot").unwrap().x < button("Copy").unwrap().x);
    assert!(button("Record…").is_none());
    assert!(!button("Save").unwrap().enabled);
    assert_eq!(shown.iter().filter(|n| n.name.as_deref() == Some("64 × 32 px")).count(), 1);

    drawn(&window, |cx| {
        cx.update_main_view(|w: &mut Host, cx| {
            w.parts.session.update(cx, |s, cx| s.pending_form(true, cx));
            w.parts.set_caption_separate(false, cx);
            w.separate = false;
            cx.invalidate();
        })
        .unwrap();
    });
    until_drawn(&window, "the grouped recording button", |_, cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some("Record…") && !n.enabled));
    let shown = nodes(&window);
    for name in ["New Screenshot", "Copy to Clipboard", "Record…", "Save"] {
        assert!(!shown.iter().find(|n| n.name.as_deref() == Some(name)).unwrap().enabled);
    }
    assert_eq!(shown.iter().filter(|n| n.name.as_deref() == Some("64 × 32 px")).count(), 1);
    window.close();
}
