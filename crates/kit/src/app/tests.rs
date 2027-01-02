use super::*;
use crate::widgets::SCROLL_BAR;

#[cfg(feature = "lint")]
#[test]
fn protected_questions_stay_out_of_both_word_logs() {
    use crate::lint::{self, drawn};
    use crate::widgets::alert::{open_app_alert, open_protected_alert};

    let home = crate::test_dir::new("protected-words");
    let seen = home.path().join("seen");
    let unseen = home.path().join("unseen");
    if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        child.env_clear().env("HOME", home.path()).env("TMPDIR", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("OLO_WORDS_SEEN", &seen).env("OLO_WORDS_UNSEEN", &unseen);
    })
    .is_some()
    {
        let seen = std::fs::read_to_string(seen).unwrap();
        let unseen = std::fs::read_to_string(unseen).unwrap();
        assert!(seen.contains("Public example") && unseen.contains("Public update"));
        assert!(!seen.contains("PrivateMarker") && !unseen.contains("PrivateMarker"));
        return;
    }

    let _lint = lint::Lint::new();
    let public = open_app_alert("Example", "info", "Public example", &["OK"], |_| {});
    drawn(&public, |_| ());
    public.update(|alert, cx| alert.set_message("Public update".into(), cx));
    drawn(&public, |_| ());
    public.close();

    let private = open_protected_alert("Passwords", "warning", "Use PrivateMarker?\n\nPrivateMarker details\n• PrivateMarker value", &["Allow", "Cancel"], |_| {});
    drawn(&private, |_| ());
    private.update(|alert, cx| alert.set_message("PrivateMarker update".into(), cx));
    assert!(drawn(&private, |cx| crate::agent::tree(cx).nodes.is_empty()));
    private.close();
}

/// Return in a terminal allowed another host to use Passwords: the
/// question took the keyboard while the person typed.
#[cfg(feature = "lint")]
#[test]
fn keys_meant_for_another_window_never_give_access() {
    use crate::{
        lint::{Lint, drawn},
        widgets::{Alert, open_access_alert},
    };
    const WAIT: Duration = Duration::from_secs(30);

    let _lint = Lint::new();
    let (answer, answers) = std::sync::mpsc::channel();
    let question = open_access_alert("Passwords", "warning", "Allow “op” to use your passwords?", &["Deny", "Allow"], 0, move |choice| {
        let _ = answer.send(choice);
    });
    let active = |window: &WindowHandle<Alert>, on| drawn(window, move |cx| cx.headless_active(on));
    let press = |window: &WindowHandle<Alert>, key: &'static str| drawn(window, move |cx| cx.headless_key(key)).recv_timeout(WAIT).unwrap();
    let ready = |window: &WindowHandle<Alert>| drawn(window, |cx| crate::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some("Allow") && n.enabled));
    let wait = |window: &WindowHandle<Alert>| {
        let until = Instant::now() + WAIT;
        while !ready(window) {
            assert!(Instant::now() < until, "the buttons never worked");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    active(&question, true);
    // The rest of a line, typed for a second and a half.
    for key in ["l", "s", "enter", "c", "d", "enter", "escape", "enter", "space", "enter"] {
        press(&question, key);
        assert!(!ready(&question), "{key} left the buttons working");
        std::thread::sleep(Duration::from_millis(150));
    }
    // A pause in the middle of a line, one before the last command is
    // repeated, and one before Tab completes a command.
    for [first, then] in [["x", "enter"], ["up", "enter"], ["tab", "enter"], ["tab", "space"]] {
        wait(&question);
        press(&question, first);
        press(&question, then);
        assert!(!ready(&question), "{first} and {then} left the buttons working");
    }
    // Clicks that were meant for what the question covers.
    let allow = drawn(&question, |cx| crate::agent::tree(cx).nodes.into_iter().find(|n| n.name.as_deref() == Some("Allow"))).unwrap();
    let at = olo_interface::point(crate::px(allow.x + allow.width / 2.0), crate::px(allow.y + allow.height / 2.0));
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(600));
        drawn(&question, move |cx| cx.headless_click(at)).recv_timeout(WAIT).unwrap();
    }
    // A click on the question above this one closed it.
    wait(&question);
    active(&question, false);
    active(&question, true);
    press(&question, "enter");
    assert!(answers.try_recv().is_err(), "a key meant for another window answered");
    // The person's own keys.
    wait(&question);
    press(&question, "tab");
    std::thread::sleep(Duration::from_millis(600));
    press(&question, "enter");
    assert_eq!(answers.recv_timeout(WAIT), Ok(Some(1)));
}

#[cfg(feature = "lint")]
#[test]
fn a_separate_dialog_follows_the_parent_it_was_opened_over() {
    use crate::{
        file_panel::{self, FilePanel, PanelResult},
        lint::{Lint, drawn, on},
        widgets::alert::open_protected_alert_over,
    };
    use std::sync::mpsc::{self, channel};

    const WAIT: Duration = Duration::from_secs(30);
    struct Panel;
    impl View for Panel {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            div().size_full().into_element()
        }
    }

    let _lint = Lint::new();
    let folder = tempfile::tempdir().unwrap();
    let document = || open_window(WindowOptions::new("Document", 420., 300.), |_| Panel);
    let first = document();
    let other = document();
    let parent = drawn(&first, |cx| cx.window_id());
    drawn(&other, |_| ());
    let review = open_window_over(parent, WindowOptions::new("Review", 320., 200.).dialog(), |_| Panel);
    let (choose, choices) = channel();
    let question = open_protected_alert_over(parent, "Allow One Edit?", "warning", "Edit A1?", &["Allow Once", "Cancel"], move |choice| {
        let _ = choose.send(choice);
    });
    let (answer, answers) = channel();
    let panel = file_panel::show_over(parent, "Open", FilePanel::open(folder.path()), move |a| {
        let _ = answer.send(a.result);
    });
    drawn(&review, |_| ());
    drawn(&question, |_| ());
    drawn(&panel, |_| ());
    let close = |w: &WindowHandle<Panel>| on(w, |cx| cx.close_window_seen()).unwrap().recv_timeout(WAIT).unwrap();
    close(&other);
    assert!(drawn(&question, |cx| crate::agent::tree(cx).nodes.is_empty()));
    drawn(&panel, |_| ());
    close(&first);
    assert!(matches!(choices.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected) | Ok(None)));
    assert!(matches!(answers.recv_timeout(WAIT), Ok(PanelResult::Cancelled)));
    // A worker can finish preparing the panel after its parent closes.
    // It still needs an answer, without putting a stray panel on screen.
    let (late, result) = channel();
    let unopened = file_panel::show_over(parent, "Open", FilePanel::open(folder.path()), move |a| {
        let _ = late.send(a.result);
    });
    assert!(on(&unopened, |_| ()).is_none());
    assert!(matches!(result.recv_timeout(WAIT), Ok(PanelResult::Cancelled)));
    drawn(&review, |_| ());
    close(&review);
}

#[cfg(feature = "lint")]
#[test]
fn a_fitted_row_counts_its_padding_once_with_a_spacer() {
    use crate::metrics as m;
    struct Row(std::sync::mpsc::Sender<Pixels>);
    impl View for Row {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let width = self.0.clone();
            let control = || div().size(px(m::CONTROL_HEIGHT)).flex_shrink_0();
            let row = div().flex().flex_shrink_0().p(px(m::WINDOW_INSET)).child(control()).child(div().flex_1()).child(control()).on_bounds_changed(move |b, _| {
                let _ = width.send(b.size.width);
            });
            div().size_full().flex().child(row)
        }
    }
    let _lint = crate::lint::Lint::new();
    let (width, widths) = std::sync::mpsc::channel();
    let window = open_window(WindowOptions::new("Form", 300.0, 120.0), move |_| Row(width));
    let width = widths.recv_timeout(crate::lint::DRAWN_GUARD).expect("the form didn't draw its row");
    window.close();
    assert_eq!(width, px(2.0 * (m::WINDOW_INSET + m::CONTROL_HEIGHT)));
}

#[cfg(feature = "lint")]
#[test]
fn a_fitted_column_counts_its_padding_once_with_a_spacer() {
    use crate::metrics as m;
    struct Form(bool);
    impl View for Form {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let row = || div().h(px(m::CONTROL_HEIGHT)).flex_shrink_0();
            let mut column = div().size_full().p(px(m::WINDOW_INSET)).flex().flex_col().child(row());
            if self.0 {
                column = column.child(div().flex_1());
            }
            column.child(row())
        }
    }
    let _lint = crate::lint::Lint::new();
    let content = 2.0 * (m::WINDOW_INSET + m::CONTROL_HEIGHT);
    for spacer in [false, true] {
        for design in [content - 8.0, content, content + 8.0] {
            let options = WindowOptions { fixed: true, ..WindowOptions::new("Form", 300.0, design).fits_content() };
            let window = open_window(options, move |_| Form(spacer));
            crate::lint::settle(&window);
            let height = crate::lint::drawn(&window, |cx| cx.viewport_size().height);
            window.close();
            assert_eq!(height, px(design.max(content)), "spacer {spacer}, design {design}");
        }
    }
}

#[cfg(feature = "lint")]
#[test]
fn quit_in_a_dialog_asks_the_app_before_closing() {
    use crate::lint::{DRAWN_GUARD, drawn};
    use olo_interface::{IntoElement as _, ParentElement as _};

    let home = crate::test_dir::new("dialog-quit-");
    let test = "app::tests::quit_in_a_dialog_asks_the_app_before_closing";
    if crate::lint::own_program_with(test, |child| {
        child.env_clear().env("HOME", home.path()).env("XDG_RUNTIME_DIR", home.path()).env("TMPDIR", home.path());
    })
    .is_some()
    {
        return;
    }

    struct Editor {
        menu: bool,
    }
    impl View for Editor {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let mut view = div();
            if self.menu {
                view = view.child(crate::MenuBar::fixed(cx, vec![crate::Menu::new("File").item("Quit", "quit")]));
            }
            view.into_element()
        }
    }

    let asked = Arc::new(AtomicBool::new(false));
    let answer = asked.clone();
    let ended = crate::lint::program_that_ends(move |app| {
        crate::on_quit_requested(app, move |_| {
            answer.store(true, Ordering::Release);
            crate::quit();
        });
    });
    let document = open_window(WindowOptions::new("Draft", 320., 200.), |_| Editor { menu: true });
    drawn(&document, |_| ());
    let dialog = open_window(WindowOptions::new("Save", 240., 100.).dialog(), |_| Editor { menu: false });
    drawn(&dialog, |cx| cx.headless_key("ctrl-q")).recv_timeout(DRAWN_GUARD).unwrap();
    ended.recv_timeout(DRAWN_GUARD).expect("the dialog never passed Quit to the app");
    assert!(asked.load(Ordering::Acquire), "Quit bypassed the app's handler");
}

#[test]
fn only_an_independent_floating_panel_can_keep_its_position() {
    let panel = || WindowOptions::new("Settings", 400., 300.).floating();
    assert_eq!(panel().keep_frame("fonts").position_tag().as_deref(), Some("position:fonts"));
    assert_eq!(panel().keep_size("fonts").position_tag(), None);
    assert_eq!(WindowOptions::new("Document", 400., 300.).keep_frame("main").position_tag(), None);
    assert_eq!(panel().dialog().keep_frame("fonts").position_tag(), None);
    assert_eq!(panel().child().keep_frame("fonts").position_tag(), None);
    assert_eq!(panel().keep_frame("a under-pointer").position_tag(), None);
    assert_eq!(panel().keep_frame("k".repeat(129)).position_tag(), None);
}

fn now(w: f32, h: f32) -> Size<Pixels> {
    size(px(w), px(h))
}

/// A window that follows what it shows: as big as it needs where the
/// screen has room; past the room down, as tall as the room and
/// widened by its bar; past it across (a fixed panel wider than the
/// screen), as wide as the room and scrolled across too.
#[test]
fn a_fitted_window_stays_in_the_screens_room() {
    // The smallest screen, beside Deskbar: Display (950 × 551) fits,
    // as it is.
    let room = (1094.0, 736.0);
    assert_eq!(fitted((950.0, 400.0), 950.0, true, now(950.0, 400.0), 551.0, room), ((950.0, 551.0), (false, false)));
    // Too tall: the room's height, the bar beside it.
    assert_eq!(fitted((950.0, 400.0), 950.0, true, now(950.0, 551.0), 900.0, room), ((950.0 + SCROLL_BAR, 736.0), (true, false)));
    // 1440 × 900 at 2× (720 × 450): too wide and too tall, both ways.
    let small = (656.0, 386.0);
    assert_eq!(fitted((950.0, 400.0), 950.0, true, now(950.0, 551.0), 551.0, small), ((656.0, 386.0), (true, true)));
    // Too wide only, but the bar across takes it past the room down.
    assert_eq!(fitted((700.0, 300.0), 700.0, true, now(700.0, 380.0), 380.0, small), ((656.0, 386.0), (true, true)));
    // Too wide, room down for the bar across: as tall as it needs and the bar.
    assert_eq!(fitted((700.0, 300.0), 700.0, true, now(700.0, 300.0), 300.0, small), ((656.0, 300.0 + SCROLL_BAR), (false, true)));
    // Its bar down would take it past the room across.
    assert_eq!(fitted((1088.0, 400.0), 1088.0, true, now(1088.0, 400.0), 900.0, room), ((1094.0, 736.0), (true, true)));
    // One the person sizes: their width, never scrolled across.
    assert_eq!(fitted((950.0, 400.0), 950.0, false, now(900.0, 500.0), 551.0, small), ((900.0, 386.0), (true, false)));
}

/// A fixed window that can be laid out narrower (its columns stacked:
/// `narrowest`) is as wide as the room has for it, scrolled only
/// down; narrower than that room, it is laid out at its narrowest and
/// scrolled across; as wide as its own where there's room.
#[test]
fn a_window_that_can_narrow_scrolls_only_down() {
    let small = (534.0, 386.0);
    // Display (940, its columns stacked at 480): 534 across, its bar
    // down its side, laid out at 520.
    assert_eq!(fitted((940.0, 520.0), 480.0, true, now(940.0, 520.0), 900.0, small), ((534.0, 386.0), (true, false)));
    assert_eq!(fitted((940.0, 300.0), 480.0, true, now(940.0, 300.0), 300.0, small), ((534.0, 300.0), (false, false)));
    // A room narrower than it can be: at its narrowest, across.
    assert_eq!(fitted((940.0, 300.0), 480.0, true, now(940.0, 300.0), 300.0, (400.0, 386.0)), ((400.0, 300.0 + SCROLL_BAR), (false, true)));
    // Room for it: its own width.
    assert_eq!(fitted((940.0, 520.0), 480.0, true, now(940.0, 520.0), 551.0, (1094.0, 736.0)), ((940.0, 551.0), (false, false)));
    // Held at a width it can be laid out at: down only.
    assert_eq!(scrolls_at((940.0, 520.0), 480.0, true, now(534.0, 386.0), 900.0), (true, false));
}

/// Quick Look fits the picture to a new display at the same time as
/// its Frame sees less room for the window.
#[cfg(feature = "lint")]
#[test]
fn a_display_change_keeps_the_width_the_view_just_requested() {
    use crate::lint;
    let mut scratch = None;
    if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
        let home = scratch.insert(crate::test_dir::new("frame-fit-")).path();
        child.env_clear().env("HOME", home).env("XDG_RUNTIME_DIR", home).current_dir(home);
    })
    .is_some()
    {
        return;
    }
    struct Picture;
    impl View for Picture {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            div().size_full().into_element()
        }
    }
    let _lint = lint::Lint::new();
    lint::set_room_for_tests(Some(638.));
    let window = open_window(WindowOptions::new("Quick Look", 792., 638.).dialog(), |_| Picture);
    lint::settle(&window);
    assert_eq!(lint::drawn(&window, |cx| cx.viewport_size()), now(792., 638.));
    lint::drawn(&window, |cx| {
        // The display notice is waiting before the resize reply.
        lint::set_room_for_tests(Some(518.));
        cx.send_root::<Frame>(FrameMessage::Displays);
        cx.resize_window(now(632., 518.));
    });
    lint::settle(&window);
    assert_eq!(lint::drawn(&window, |cx| cx.viewport_size()), now(632., 518.));

    // At 1.25× the 630 pt window has a 788 px buffer. Fit its height
    // here and move it to a 1.5× display. A 946 px buffer would blur.
    lint::drawn(&window, |cx| {
        cx.set_headless_scale(1.25);
        cx.resize_window(now(788. / 1.25, 600.));
    });
    lint::until_drawn(&window, "the capped height at 1.25×", |_, cx| cx.scale_factor() == 1.25 && cx.viewport_size().height == px(518.));
    lint::settle(&window);
    lint::drawn(&window, |cx| cx.set_headless_scale(1.5));
    lint::until_drawn(&window, "the 1.5× display", |_, cx| cx.scale_factor() == 1.5);
    let drawn = lint::drawn(&window, |cx| (f32::from(cx.viewport_size().width) * cx.scale_factor()).round());
    window.close();
    assert_eq!(drawn, 945.);
}

/// A fitted view chooses its layout using the room inside the Frame.
/// Its bar used to make the view choose columns it had no room for,
/// and the two layouts kept asking the window for different sizes.
#[cfg(feature = "lint")]
#[test]
fn ui_lint_a_fitted_view_keeps_its_width_beside_its_scroll_bar() {
    use std::sync::mpsc::{Sender, channel};

    const FIT_HANG_GUARD: Duration = Duration::from_secs(60);
    struct Files {
        tall: bool,
        sized: Sender<(Size<Pixels>, Pixels)>,
    }

    impl View for Files {
        type Message = ();

        fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
            self.tall = command == "show-files";
            cx.invalidate();
            true
        }

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let width = cx.viewport_size().width;
            let outer = olo_interface::WindowCx::viewport_size(cx);
            let _ = self.sized.send((outer, width));
            let height = if self.tall && width < px(730.0) { 760.0 } else { 617.0 };
            div().h(px(height)).flex_shrink_0().into_element()
        }
    }

    let _lint = crate::lint::Lint::new();
    let (sized, sizes) = channel();
    let options = WindowOptions { fixed: true, ..WindowOptions::new("DiskBackup", 720.0, 300.0).fits_content() };
    let window = open_window(options, move |_| Files { tall: false, sized });
    let saw = |outer, width| {
        let end = Instant::now() + FIT_HANG_GUARD;
        loop {
            let (seen, inside) = sizes.recv_timeout(end.saturating_duration_since(Instant::now())).expect("fitted window hang guard expired waiting for its size");
            if seen == outer {
                assert!(inside < px(730.0), "the view laid out on the scrollbar's width at {seen:?}");
                if inside == width {
                    break;
                }
            }
        }
    };

    let plain = now(720.0, 617.0);
    saw(plain, px(720.0));
    window.with(|cx| {
        cx.command("show-files");
    });
    saw(now(720.0 + SCROLL_BAR, 736.0), px(720.0));
    let scroll = crate::lint::on(&window, |cx| {
        assert!(cx.flush_now());
        crate::lint::frame_scroll(cx.window_id()).unwrap().1.height
    });
    assert!(scroll.is_some_and(|range| range > px(0.0)), "the bottom of the Files page is reachable");
    window.with(|cx| {
        cx.command("show-schedule");
    });
    saw(plain, px(720.0));
    window.close();
}

/// The room across is beside Deskbar: on 1440 × 900 at 2× (720
/// points), 534, as app_server's `usable_area` leaves a window's
/// content there (Deskbar's 172, its gap of 4, the frame's 5 each
/// side); on the smallest screen, 1,094, Display's 940 fitting whole.
#[test]
fn the_room_across_is_beside_deskbar() {
    assert_eq!(room_across(720.0), 534.0);
    assert_eq!(room_across(1280.0), 1094.0);
    assert!(room_across(1280.0) >= 950.0);
    // Never under 320.
    assert_eq!(room_across(200.0), 320.0);
}

/// On a display whose room app_server has said, a window has all of
/// it but its frame: beside Deskbar the same room as the estimate
/// (the smallest screen's 1,104 less 10, 1,094), and with Deskbar
/// folded away its whole width (1,280 less 10), a 1,200-point panel
/// fitting whole there; never under 320.
#[test]
fn the_room_is_the_displays_once_it_is_known() {
    assert_eq!(room_in(1104.0), room_across(1280.0));
    assert_eq!(room_in(1280.0), 1270.0);
    let ((w, _), (down, across)) = fitted((1200.0, 160.0), 1200.0, true, now(1094.0, 160.0), 150.0, (room_in(1280.0), 736.0));
    assert_eq!((w, down, across), (1200.0, false, false));
    let ((w, _), (_, across)) = fitted((1200.0, 160.0), 1200.0, true, now(1094.0, 160.0), 150.0, (room_in(1104.0), 736.0));
    assert_eq!((w, across), (1094.0, true));
    assert_eq!(room_in(200.0), 320.0);
    // Down, its display's room less the tab's and edges' (a panel's
    // zone of 120 over an 800-point display: 680, so 616).
    assert_eq!(room_down_in(680.0), 616.0);
    assert_eq!(room_down_in(800.0), 736.0);
    assert_eq!(room_down_in(100.0), 240.0);
}

/// Held at a size (a tile, a zoom, given less than asked): scrolled
/// as it is there, across too where a fixed window is narrower than
/// its own width, the bar across taking from the height.
#[test]
fn a_held_window_scrolls_as_it_is() {
    // Put beside Deskbar on a 720-point screen: across, and down for
    // the bar along its foot.
    assert_eq!(scrolls_at((940.0, 520.0), 940.0, true, now(534.0, 386.0), 380.0), (true, true));
    // Room down for the bar: across only.
    assert_eq!(scrolls_at((940.0, 300.0), 940.0, true, now(534.0, 386.0), 300.0), (false, true));
    // As wide as it is: down only, as before.
    assert_eq!(scrolls_at((520.0, 300.0), 520.0, true, now(534.0, 300.0), 386.0), (true, false));
    // Its bar down takes it past the width held.
    assert_eq!(scrolls_at((530.0, 300.0), 530.0, true, now(534.0, 300.0), 386.0), (true, true));
    // One the person sizes is never scrolled across.
    assert_eq!(scrolls_at((940.0, 520.0), 940.0, false, now(534.0, 386.0), 380.0), (false, false));
    // Nothing to scroll.
    assert_eq!(scrolls_at((520.0, 300.0), 520.0, true, now(534.0, 386.0), 300.0), (false, false));
}
