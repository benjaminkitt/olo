//! A window isn't drawn while one of its views is in use. A view is out
//! of its place while its handler runs (`update_view`). A flush asked for
//! then passed over the view's body, drew its canvases as nothing,
//! marked both as done and answered true, so the window kept what it
//! showed before (or nothing, before its first frame) until something
//! else changed. A kit menu flushed from its own view before its first
//! frame kept an empty window for a test's whole hang guard
//! (2026-12-17). On a real window of the headless program.

use std::{sync::mpsc, time::Duration};

use crate::{Cx, Element, ParentElement as _, Styled as _, View, WindowSpec, canvas, div};

const HANG_GUARD: Duration = Duration::from_secs(20);

#[test]
fn a_focus_listener_can_keep_the_keyboard_or_redirect_it_to_another_field() {
    use crate::{FocusHandle, InteractiveElement as _, TextInputEvent, TextPurpose, control_canvas, px};

    struct Form {
        fields: [FocusHandle; 3],
        redirect: (&'static str, bool, usize),
        events: mpsc::Sender<(&'static str, &'static str)>,
    }

    impl View for Form {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let mut form = div().size_full().flex().flex_col();
            for (i, name) in ["A", "B", "C"].into_iter().enumerate() {
                let [changes, keys, input] = std::array::from_fn(|_| self.events.clone());
                let (origin, gaining, destination) = self.redirect;
                let redirect = self.fields[destination].clone();
                let field = control_canvas(move |g, bounds, state| {
                    g.agent(crate::agent::Node { role: "TextInput", focused: state.focused, ..crate::agent::Node::label(name, bounds) });
                })
                .w_full()
                .h(px(24.))
                .track_focus(&self.fields[i])
                .on_focus_changed(move |focused, cx| {
                    changes.send((name, if *focused { "focus" } else { "blur" })).unwrap();
                    if *focused {
                        cx.set_ime_surrounding(name, 1, 1);
                    }
                    if name == origin && *focused == gaining {
                        redirect.focus(cx);
                        cx.headless_text_input(TextInputEvent::Insert("x".into()));
                    }
                })
                .on_key_down(move |_, _| keys.send((name, "key")).unwrap())
                .on_text_input(move |_, _| input.send((name, "text")).unwrap());
                form = form.child(field);
            }
            form
        }
    }

    crate::clock_tests::program();
    // A can keep focus or pass it to C. B can also redirect to C on entry.
    let observed = [("A", false, 0), ("A", false, 2), ("B", true, 2)].map(|redirect| {
        let (events, heard) = mpsc::channel();
        let fields = [FocusHandle::new(), FocusHandle::new(), FocusHandle::new()];
        let target = fields[1].clone();
        let window = crate::open_window(WindowSpec::new("Form", 160., 96.), move |cx| {
            fields[0].focus(cx);
            Form { fields, redirect, events }
        });
        let (sent, queued) = mpsc::channel();
        window.with(move |cx| {
            cx.flush_then(move |cx| {
                target.focus(cx);
                sent.send(cx.headless_key("down")).unwrap();
            });
        });
        queued.recv_timeout(HANG_GUARD).unwrap().recv_timeout(HANG_GUARD).unwrap();
        let (sent, drawn) = mpsc::channel();
        window.with(move |cx| {
            cx.flush_then(move |cx| {
                let focused = cx.agent_nodes().into_iter().filter(|n| n.focused).filter_map(|n| n.name.map(|name| name.to_string())).collect::<Vec<_>>();
                sent.send((focused, cx.input_method_told())).unwrap();
            });
        });
        let (focused, ime) = drawn.recv_timeout(HANG_GUARD).unwrap();
        window.close();
        (focused, ime, heard.try_iter().collect::<Vec<_>>())
    });
    let expected =
        |name: &'static str| (vec![name.to_owned()], (Some(TextPurpose::Normal), Some(name.to_owned())), vec![("A", "focus"), ("A", "blur"), (name, "focus"), (name, "text"), (name, "key")]);
    let mut via_b = expected("C");
    via_b.2.splice(2..2, [("B", "focus"), ("B", "blur")]);
    assert_eq!(observed, [expected("A"), expected("C"), via_b]);
}

#[test]
fn a_view_handle_never_redirects_to_the_parent_or_a_replacement() {
    struct Part(u32, Option<crate::Child<Part>>);
    impl View for Part {
        type Message = u32;

        fn message(&mut self, value: u32, _: &mut Cx<Self>) {
            self.0 += value;
        }

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            div().children(self.1.iter().map(|c| c.element()))
        }
    }

    crate::clock_tests::program();
    let (tx, rx) = mpsc::channel();
    let host = crate::open_window(WindowSpec::new("host", 90., 90.), move |cx| {
        Part(
            10,
            Some(cx.new_view(|cx| {
                tx.send(cx.view_handle()).unwrap();
                Part(1, None)
            })),
        )
    });
    let part = rx.recv_timeout(HANG_GUARD).unwrap();
    let sender = part.clone().messenger();
    sender.send(2);
    part.update(|p, _| p.0 += 4);
    let (tx, rx) = mpsc::channel();
    let first = tx.clone();
    host.update(move |p, cx| {
        first.send((p.0, p.1.take().unwrap().read(cx).0)).unwrap();
        p.1 = Some(cx.new_view(|_| Part(20, None)));
        cx.invalidate();
    });
    assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), (10, 7));
    sender.send(8);
    part.update(|p, _| p.0 += 16);
    part.retyped::<Part>().update(move |p, cx| tx.send((p.0, p.1.as_ref().unwrap().read(cx).0)).unwrap());
    assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), (10, 20));
    host.close();
}

/// A number, drawn by a canvas that names it for agents.
struct Counter(u64);

impl View for Counter {
    type Message = ();

    fn body(&mut self, _cx: &mut Cx<Self>) -> Element {
        let count = self.0;
        div().size_full().child(canvas(move |g, bounds| g.agent(crate::agent::Node::label(count.to_string(), bounds))).paint_key(count).size_full())
    }
}

#[test]
fn a_field_shown_by_a_click_takes_the_very_next_key() {
    use crate::{Child, InteractiveElement as _, MouseButton, point, px};
    struct Field(mpsc::Sender<String>);
    impl View for Field {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let (press, release) = (self.0.clone(), self.0.clone());
            div().size_full().focusable().on_key_down(move |e, _| press.send(format!("+{}", e.keystroke.key)).unwrap()).on_key_up(move |e, _| release.send(format!("-{}", e.keystroke.key)).unwrap())
        }
    }
    struct Name(Option<Child<Field>>, mpsc::Sender<String>);
    impl View for Name {
        type Message = ();
        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            if let Some(field) = &self.0 {
                return div().size_full().child(field.element());
            }
            div().size_full().on_click(cx.listener(|name: &mut Self, _, cx| {
                let field = cx.new_view(|_| Field(name.1.clone()));
                field.focus(cx);
                name.0 = Some(field);
                cx.invalidate();
            }))
        }
    }

    crate::clock_tests::program();
    let (send, events) = mpsc::channel();
    let window = crate::open_window(WindowSpec::new("Rename", 160., 40.), move |_| Name(None, send));
    let (sent, queued) = mpsc::channel();
    window.with(move |cx| {
        cx.flush_then(move |cx| {
            let at = point(px(20.), px(20.));
            for down in [true, false] {
                cx.headless_button(at, MouseButton::Left, down).recv_timeout(HANG_GUARD).unwrap();
            }
            cx.headless_key("a").recv_timeout(HANG_GUARD).unwrap();
            sent.send(()).unwrap();
        });
    });
    queued.recv_timeout(HANG_GUARD).unwrap();
    let (sent, drained) = mpsc::channel();
    window.with(move |cx| cx.flush_then(move |_| sent.send(()).unwrap()));
    drained.recv_timeout(HANG_GUARD).unwrap();
    window.close();
    assert_eq!(events.try_iter().collect::<Vec<_>>(), ["+a", "-a"]);
}

#[test]
fn a_popup_takes_queued_presses_and_releases_in_order_until_escape() {
    use crate::{Corner, InteractiveElement as _, WindowKind};

    struct Keys(mpsc::Sender<String>);
    impl View for Keys {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let (press, release) = (self.0.clone(), self.0.clone());
            div()
                .on_key_down(move |e, cx| {
                    press.send(format!("+{}", e.keystroke.key)).unwrap();
                    if e.keystroke.key == "escape" {
                        cx.close_window();
                    }
                })
                .on_key_up(move |e, _| release.send(format!("-{}", e.keystroke.key)).unwrap())
        }
    }

    crate::clock_tests::program();
    let (send, events) = mpsc::channel();
    let (done, queued) = mpsc::channel();
    let owner = crate::open_window(WindowSpec::new("owner", 100., 100.), |_| Counter(0));
    owner.with(move |cx| {
        let kind = WindowKind::Popup { parent: cx.window_id(), anchor: Default::default(), corner: Corner::TopLeft, offset: Default::default() };
        let popup = cx.open_window_here(WindowSpec { kind, ..WindowSpec::new("keys", 80., 80.) }, |_| Keys(send)).unwrap();
        popup
            .with(cx, |cx| {
                for key in ["a", "b", "escape", "c"] {
                    cx.headless_key(key).recv_timeout(HANG_GUARD).unwrap();
                }
                // This release keeps even a busy looper from drawing
                // between the keys. The popup must ignore c after Escape.
                cx.headless_button(Default::default(), crate::MouseButton::Left, false).recv_timeout(HANG_GUARD).unwrap();
            })
            .unwrap();
        popup.handle(cx).with(|cx| {
            let _ = cx.flush_now();
        });
        done.send(()).unwrap();
    });
    queued.recv_timeout(HANG_GUARD).unwrap();
    let (done, drained) = mpsc::channel();
    owner.with(move |_| done.send(()).unwrap());
    drained.recv_timeout(HANG_GUARD).unwrap();
    owner.close();
    assert_eq!(events.try_iter().collect::<Vec<_>>(), ["+a", "-a", "+b", "-b", "+escape"]);
}

#[test]
fn a_flush_asked_for_from_a_view_s_own_handler_waits_for_the_view() {
    crate::clock_tests::program();
    let window = crate::open_window(WindowSpec::new("flush", 100.0, 100.0), |_| Counter(1));
    // The view changes what it shows and asks for the flush itself.
    let (tx, inside) = mpsc::channel();
    window.update(move |counter, cx| {
        counter.0 = 2;
        cx.invalidate();
        let _ = tx.send(cx.flush_now());
    });
    let inside = inside.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the view's handler");
    // Once the view is back the window draws what it said.
    let (tx, drawn) = mpsc::channel();
    window.with(move |cx| {
        cx.flush_then(move |cx| {
            let _ = tx.send(cx.agent_nodes().into_iter().filter_map(|node| node.name).map(|name| name.to_string()).collect::<Vec<_>>());
        })
    });
    let drawn = drawn.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the window to draw");
    assert_eq!((inside, drawn), (false, vec!["2".to_owned()]), "whether it said it drew with its view out, and what it shows once the view is back");
    window.close();
}

#[test]
fn releasing_a_held_window_shows_the_repaint_recorded_during_the_hold() {
    struct Swatch(u32);
    impl View for Swatch {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            div().size_full().bg(crate::rgb(self.0))
        }
    }
    fn shows(cx: &mut crate::WindowCx, color: u32) -> bool {
        let fill = crate::Hsla::from(crate::rgb(color));
        cx.core.items.iter().any(|item| item.list.scene.quads.iter().any(|q| q.background.solid == fill))
    }
    crate::clock_tests::program();
    let window = crate::open_window(WindowSpec::new("swatch", 100., 80.), |_| Swatch(0xff0000));
    let (tx, rx) = mpsc::channel();
    window.with(move |cx| cx.flush_then(move |cx| tx.send(shows(cx, 0xff0000)).unwrap()));
    assert!(rx.recv_timeout(HANG_GUARD).unwrap());
    window.update(|color, cx| {
        cx.hold_commit(HANG_GUARD);
        color.0 = 0x00ff00;
        cx.invalidate();
    });
    let (tx, rx) = mpsc::channel();
    window.with(move |cx| {
        cx.flush_then(move |cx| {
            let held = shows(cx, 0xff0000);
            cx.release_commit();
            cx.flush_then(move |cx| tx.send((held, shows(cx, 0x00ff00))).unwrap());
        });
    });
    assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), (true, true));
    window.close();
}

#[test]
fn a_draw_waiting_on_a_release_keeps_the_painted_row_for_the_next_queued_press() {
    let (drawn, row) = draw_after_release(true);
    assert_eq!(row, Some("B.txt"), "the queued press went to the replacement row");
    assert!(!drawn, "the press should run before the replacement is drawn");
}

#[test]
fn wheel_input_does_not_keep_postponing_a_deferred_draw() {
    let (drawn, _) = draw_after_release(false);
    assert!(drawn);
}

fn draw_after_release(press: bool) -> (bool, Option<&'static str>) {
    use crate::{InteractiveElement as _, MouseButton, point, px};

    struct Row(&'static str, mpsc::Sender<&'static str>, bool, mpsc::Sender<bool>);
    impl View for Row {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let (name, hit) = (self.0, self.1.clone());
            let (press, report) = (self.2, self.3.clone());
            div()
                .size_full()
                .child(name)
                .on_mouse_down(MouseButton::Left, move |_, _| {
                    let _ = hit.send(name);
                })
                .on_window_mouse_up(move |release, cx| {
                    // Run after dispatch, before the looper can draw at idle.
                    let (id, at) = (cx.window_id(), release.position);
                    let report = report.clone();
                    cx.looper().defer(move |looper| {
                        crate::with_window_on(looper, id, |cx| {
                            cx.update_main_view(|row: &mut Row, cx| {
                                row.0 = "A.txt";
                                cx.invalidate();
                            })
                            .unwrap();
                            if press {
                                cx.headless_clicks(at, MouseButton::Left, true, Default::default(), 2).recv_timeout(HANG_GUARD).unwrap();
                            }
                            // A later scroll must not hide a pending press.
                            cx.headless_wheel(at, point(px(0.), px(40.))).recv_timeout(HANG_GUARD).unwrap();
                            // A busy looper tries to draw between queued events.
                            let _ = report.send(cx.flush_now());
                        });
                    });
                })
        }
    }

    crate::clock_tests::program();
    let (hit, pressed) = mpsc::channel();
    let (report, retried) = mpsc::channel();
    let window = crate::open_window(WindowSpec::new("rows", 100.0, 40.0), move |_| Row("B.txt", hit, press, report));
    let (tx, flushed) = mpsc::channel();
    window.with(move |cx| {
        cx.flush_then(move |cx| {
            cx.headless_button(point(px(12.), px(12.)), MouseButton::Left, false).recv_timeout(HANG_GUARD).unwrap();
            let _ = tx.send(cx.flush_now());
        })
    });
    assert!(!flushed.recv_timeout(HANG_GUARD).unwrap(), "the first draw should wait for the release");
    let drawn = retried.recv_timeout(HANG_GUARD).unwrap();
    let row = press.then(|| pressed.recv_timeout(HANG_GUARD).unwrap());
    window.close();
    (drawn, row)
}
