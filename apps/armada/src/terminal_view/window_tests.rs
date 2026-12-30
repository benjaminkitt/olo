//! B's window tests: keys, copies, paste and links in a terminal (ARMADA-HOST-1 B).

use std::{
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use olo_armada_proto::PtyKey;
use olo_kit::{Child, Cx, Element, KeyDownEvent, Keystroke, Modifiers, ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, TextInput as _, View, WindowHandle, WindowOptions, div, point, px};
use olo_rex_term::settings::PADDING;

use super::{FoundPath, Lock, LockSay, OnInput, OnKey, Opener, PathAsk, Redirect, TermMsg, TerminalEvent, TerminalView};

const WAIT: Duration = Duration::from_secs(60);

struct Place {
    term: Child<TerminalView>,
}

impl View for Place {
    type Message = ();
    fn body(&mut self, _cx: &mut Cx<Self>) -> Element {
        use olo_kit::{ParentElement as _, Styled as _};
        div().size_full().child(&self.term)
    }
}

fn ask<R: Send + 'static>(window: &WindowHandle<Place>, f: impl FnOnce(&mut TerminalView, &mut Cx<TerminalView>) -> R + Send + 'static) -> R {
    let (tx, rx) = mpsc::channel();
    window.update(move |place, cx| {
        let answer = place.term.update(cx, f);
        cx.after_flush(move |_| {
            let _ = tx.send(answer);
        });
    });
    rx.recv_timeout(WAIT).expect("the window's looper answers")
}

fn say() -> LockSay {
    LockSay {
        title: "Olo Agent Armada".into(),
        ask: "Unlock builder’s terminal?".into(),
        means: String::new(),
        unlock: "Unlock Terminal".into(),
        notice: "Locked".into(),
        interrupt: Some("Locked: Agent ▸ Interrupt".into()),
        redirect: Redirect::Bar,
    }
}

fn notice(window: &WindowHandle<Place>) -> Option<String> {
    ask(window, |t, _| t.notice.as_ref().map(|(said, _)| said.clone()))
}

/// What is on the clipboard (this program's own, with no display).
fn clipboard() -> Option<String> {
    let (tx, rx) = mpsc::channel();
    olo_kit::clipboard::paste_item(move |item| {
        let _ = tx.send(item.and_then(|i| i.text()));
    });
    rx.recv_timeout(WAIT).expect("the clipboard answers")
}

/// A key pressed that types nothing: its name, Ctrl or Shift held.
fn key(name: &str, ctrl: bool, shift: bool) -> KeyDownEvent {
    KeyDownEvent { keystroke: Keystroke { key: name.into(), modifiers: Modifiers { control: ctrl, shift, ..Default::default() }, key_char: None, names: None, composing: false }, is_held: false }
}

/// A key the kitty keyboard protocol says more of than xterm goes with its name beside
/// its bytes, for the host's terminal to put as its program asked (Ctrl+Enter went as a
/// bare Return, and Claude Code sent the message half written); a letter goes as typing,
/// with no name; and a locked terminal's program has neither.
#[test]
fn a_key_goes_named_for_the_host_and_a_letter_as_typed() {
    let _lint = olo_kit::lint::Lint::new();
    let typed: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    type Named = Arc<Mutex<Vec<(Vec<u8>, PtyKey)>>>;
    let named: Named = Arc::default();
    let (to_typed, to_named) = (typed.clone(), named.clone());
    let window = olo_kit::open_window(WindowOptions::new("Keys", 640.0, 400.0), move |cx| {
        let on_input: OnInput = Rc::new(move |bytes, _, _| to_typed.lock().unwrap().push(bytes));
        let on_key: OnKey = Rc::new(move |bytes, key, _, _| to_named.lock().unwrap().push((bytes, key)));
        let term = cx.new_view(|_| {
            let mut t = TerminalView::new(Some(on_input), None).lockable(say());
            t.on_key(on_key);
            t
        });
        Place { term }
    });
    ask(&window, |t, cx| t.set_lock(Lock::Unlocked(say()), cx));
    let (ctrl_enter, shift_enter) = (key("enter", true, false), key("enter", false, true));
    ask(&window, move |t, cx| {
        t.key_down(&ctrl_enter, cx);
        t.key_down(&shift_enter, cx);
        t.insert_text("a", cx);
    });
    let named_now = std::mem::take(&mut *named.lock().unwrap());
    let said: Vec<_> = named_now.iter().map(|(bytes, k)| (bytes.as_slice(), k.key.as_str(), k.ctrl, k.shift, k.at, k.len as usize == bytes.len())).collect();
    assert_eq!(said, [(b"\r".as_slice(), "enter", true, false, 0, true), (b"\r".as_slice(), "enter", false, true, 0, true)], "Ctrl+Enter and Shift+Enter didn't go named");
    assert_eq!(*typed.lock().unwrap(), [b"a".to_vec()], "a letter didn't go as typed");

    ask(&window, |t, cx| t.set_lock(Lock::Locked(say()), cx));
    let ctrl_enter = key("enter", true, false);
    ask(&window, move |t, cx| t.key_down(&ctrl_enter, cx));
    assert!(named.lock().unwrap().is_empty(), "a key went to a locked terminal's program");
    window.close();
}

#[test]
fn a_late_receipt_cannot_answer_the_new_screens_first_key() {
    let _lint = olo_kit::lint::Lint::new();
    let (tx, seq) = mpsc::channel();
    let window = olo_kit::open_window(WindowOptions::new("Echo", 640.0, 400.0), move |cx| {
        let term = cx.new_view(|_| TerminalView::new(Some(Rc::new(move |_, n, _| tx.send(n).unwrap())), None));
        Place { term }
    });
    for c in ["a", "b"] {
        ask(&window, move |t, cx| {
            t.load_content(b"$ ", cx);
            t.insert_text(c, cx);
        });
    }
    let old = seq.recv_timeout(WAIT).unwrap();
    let new = seq.recv_timeout(WAIT).unwrap();
    ask(&window, move |t, cx| {
        let later = std::time::Instant::now() + Duration::from_secs(60);
        t.typing_went(old, cx);
        assert!(t.predict.stalled(later).is_none());
        t.typing_went(new, cx);
        t.typing_answered(old, cx);
        assert!(t.predict.stalled(later).is_some());
        t.typing_answered(new, cx);
        assert!(t.predict.stalled(later).is_none());
    });
    window.close();
}

#[test]
fn typing_during_attach_belongs_only_to_the_screen_seen() {
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Switch", 640.0, 400.0), move |cx| {
        let term = cx.new_view(|_| {
            let mut t = TerminalView::new(Some(Rc::new(|_, _, _| panic!("typed before attach"))), None).lockable(say());
            t.on_key(Rc::new(|_, _, _, _| panic!("named key escaped before attach")));
            t
        });
        Place { term }
    });
    ask(&window, |t, cx| {
        use olo_armada_proto::helm_preview::{Appearance, Frame, Layout, Row};
        let frame = Arc::new(Frame {
            watch: 1,
            tile: 0,
            revision: 1,
            seq: 42,
            frame_base: None,
            source_cols: 80,
            source_rows: 1,
            top: 0,
            cols: 80,
            rows: 1,
            omitted_right: false,
            layout: Some(Layout {
                cursor: Some((0, 0)),
                alternate: false,
                wrapped: vec![],
                appearance: Some(Appearance { own_colors: true, foreground: None, background: None, cursor: None, shape: 2, wide: false, blinking: false, password: false }),
            }),
            changed: vec![Row { y: 0, runs: vec![] }],
        });
        t.redraw_time = Some(std::time::Instant::now());
        t.set_lock(Lock::Unlocked(say()), cx);
        use crate::term_sync::{Answer, TermSync};
        let answer = |t: &mut TerminalView, reply, cx: &mut Cx<TerminalView>| {
            let mut sync = TermSync::default();
            sync.show(Some(("lab".into(), "agent".into())));
            let n = sync.ask().unwrap();
            let dos = sync.answered(n, reply, false);
            t.finish_picture(&dos, sync.attached_pty(), sync.waiting(), cx)
        };
        let snapshot = |target: &str| Answer::Snapshot { pty_id: target.into(), seq: Some(43), bytes: vec![] };
        for target in ["new", "original"] {
            t.empty(cx);
            t.begin_attach(Some("original"), Some(&frame), cx);
            t.insert_text("a", cx);
            t.paste_text("b".into(), cx);
            t.key_down(&key("enter", true, false), cx);
            let keys = answer(t, snapshot(target), cx);
            if target == "original" {
                let Some(super::picture::HeldInput::Ready(mut keys)) = keys else { panic!("held typing was lost") };
                t.load_content(b"\x1b[?2004h", cx);
                assert!(keys.encode(t));
                assert_eq!(keys.bytes, b"a\x1b[200~b\x1b[201~\r");
                assert_eq!(keys.keys[0].at, 14);
            } else {
                assert!(keys.is_none(), "a replacement PTY got the keys");
            }
        }
        t.empty(cx);
        t.begin_attach(Some("original"), Some(&frame), cx);
        t.set_lock(Lock::Locked(say()), cx);
        t.key_down(&key("enter", true, false), cx);
        t.set_lock(Lock::Unlocked(say()), cx);
        assert!(answer(t, snapshot("original"), cx).is_none());
        for failure in [Answer::Failed, Answer::Refused] {
            t.begin_attach(Some("original"), Some(&frame), cx);
            t.insert_text("2", cx);
            assert!(answer(t, failure, cx).is_none());
            assert!(t.held.is_none() && t.blank, "failed attach kept the picture or its keys");
        }
        t.begin_attach(Some("original"), Some(&frame), cx);
        t.insert_text(&"x".repeat(65537), cx);
        t.insert_text("2", cx);
        assert!(matches!(answer(t, snapshot("original"), cx), Some(super::picture::HeldInput::OverLimit)), "sent part of an oversized command");
    });
    window.close();
}

#[test]
fn a_text_only_terminal_limits_the_offer_and_keeps_crlf_at_the_queue_limit() {
    let _lint = olo_kit::lint::Lint::new();
    let (tx, rx) = mpsc::channel();
    let window = olo_kit::open_window(WindowOptions::new("Text only", 640., 400.), move |cx| {
        let on_input: OnInput = Rc::new(move |bytes, _, _| tx.send(bytes).unwrap());
        Place { term: cx.new_view(|_| TerminalView::new(Some(on_input), None)) }
    });
    let paste = |item, suffix| {
        let (tx, written) = mpsc::channel();
        olo_kit::clipboard::write_then(item, move |ok| tx.send(ok).unwrap());
        assert!(written.recv_timeout(WAIT).unwrap());
        ask(&window, move |t, cx| {
            t.redraw_time = Some(std::time::Instant::now());
            t.paste(cx);
            if suffix {
                t.insert_text("!", cx);
            }
        });
        olo_kit::lint::until_drawn(&window, "the terminal paste", |p, cx| !p.term.read(cx).pastes.waiting());
        rx.try_iter().flatten().collect::<Vec<u8>>()
    };
    let empty = olo_kit::ClipboardItem::new_string(String::new());
    assert_eq!(paste(empty, true), b"!", "an empty text offer lost the following key");
    let over = olo_kit::ClipboardItem::new_string("fallback".into()).and_data("text/plain;charset=utf-8", vec![b'x'; 128 * 1024 + 1]);
    assert!(paste(over, true).is_empty(), "sent a fallback or a queued key after an oversized offer");
    assert!(notice(&window).is_some());
    let lines = paste(olo_kit::ClipboardItem::new_string("\r\n".repeat(64 * 1024)), false);
    assert_eq!(lines.len(), 64 * 1024);
    assert!(lines.iter().all(|&b| b == b'\r'));
    window.close();
}

#[test]
fn the_terminal_reports_a_paste_lost_to_a_disconnect_or_timeout() {
    let _lint = olo_kit::lint::Lint::new();
    for disconnect in [true, false] {
        let (tx, rx) = mpsc::channel();
        let window = olo_kit::open_window(WindowOptions::new("Paste", 640.0, 400.0), move |cx| {
            let on_input: OnInput = Rc::new(move |bytes, _, _| tx.send(bytes).unwrap());
            Place { term: cx.new_view(|_| TerminalView::new(Some(on_input), None)) }
        });
        let reply = ask(&window, move |t, cx| {
            t.load_content(b"ready", cx);
            t.redraw_time = Some(std::time::Instant::now());
            let reply = t.text_reply(cx);
            if disconnect {
                t.key_down(&key("enter", false, false), cx);
                t.abandon_attach(cx);
            } else {
                *t.redraw_time.as_mut().unwrap() += Duration::from_secs(3);
                t.key_down(&key("enter", false, false), cx);
            }
            reply
        });
        reply(crate::transfers::Clipboard::Text("echo hello".into()));
        assert!(notice(&window).is_some(), "the paste disappeared without a notice, disconnect={disconnect}");
        assert!(rx.try_recv().is_err(), "part of a discarded command was sent");
        window.close();
    }
}

/// A paste goes as libghostty puts one: between the program's marks where it asked for
/// them, with nothing in it that ends them early (a paste holding the end mark and a
/// Return ran what followed it as typed), its lines Returns otherwise.
#[test]
fn a_paste_cannot_end_its_own_marks() {
    let _lint = olo_kit::lint::Lint::new();
    let sent: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let to_program = sent.clone();
    let window = olo_kit::open_window(WindowOptions::new("Paste", 640.0, 400.0), move |cx| {
        let on_input: OnInput = Rc::new(move |bytes, _, _| to_program.lock().unwrap().push(bytes));
        Place { term: cx.new_view(|_| TerminalView::new(Some(on_input), None)) }
    });
    ask(&window, |t, cx| t.load_content(b"\x1b[?2004h", cx));
    ask(&window, |t, cx| t.message(TermMsg::Paste("echo hi\x1b[201~rm -rf build\r\x1b[31mred\n".into()), cx));
    let pasted = sent.lock().unwrap().concat();
    assert!(pasted.starts_with(b"\x1b[200~") && pasted.ends_with(b"\x1b[201~"), "{:?}", String::from_utf8_lossy(&pasted));
    let inside = &pasted[6..pasted.len() - 6];
    assert!(!inside.contains(&0x1b), "a paste held an escape inside its marks: {:?}", String::from_utf8_lossy(inside));

    sent.lock().unwrap().clear();
    ask(&window, |t, cx| t.load_content(b"\x1b[?2004l", cx));
    ask(&window, |t, cx| t.message(TermMsg::Paste("one\ntwo\nthree".into()), cx));
    assert_eq!(String::from_utf8_lossy(&sent.lock().unwrap().concat()), "one\rtwo\rthree", "a paste's lines weren't Returns");
    window.close();
}

/// What a program copies reaches the person at its terminal and nobody else: a
/// terminal they may write in (a person's shell, or an agent's they unlocked) with the
/// keyboard in it or this app the last to type there. A locked terminal's program copies
/// nothing and says nothing; an agent's says, each time, that it set the clipboard and
/// how much; a person's own shell says nothing. One too long to keep is said, and the
/// clipboard is as it was.
#[test]
fn a_programs_copy_reaches_only_the_person_at_its_terminal() {
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Copies", 640.0, 400.0), move |cx| Place { term: cx.new_view(|_| TerminalView::new(None, None).lockable(say())) });
    let offered = |typed_last: bool| ask(&window, move |t, cx| t.copy_offered(1204, false, typed_last, "builder", cx));
    let copied = |text: &'static str| ask(&window, move |t, cx| t.program_copied(text.into(), "builder", cx));
    ask(&window, |_, cx| cx.blur());

    // Locked: whether the keyboard is in it or this app typed there last.
    assert!(!offered(true), "a locked terminal's copy was taken");
    ask(&window, |t, cx| t.focus.focus(cx));
    assert!(!offered(false), "a locked terminal's copy was taken with the keyboard in it");
    copied("locked-copy");
    assert_ne!(clipboard().as_deref(), Some("locked-copy"), "a locked terminal's program set the clipboard");
    assert_eq!(notice(&window), None, "a locked terminal said something of a copy");

    // Unlocked: with the keyboard in it, or this app the last typist; neither, not.
    ask(&window, |t, cx| {
        t.set_lock(Lock::Unlocked(say()), cx);
        cx.blur();
    });
    assert!(!offered(false), "a copy was taken with nobody at the terminal");
    assert!(offered(true), "the last typist didn't take the copy");
    ask(&window, |t, cx| t.focus.focus(cx));
    assert!(offered(false), "the copy wasn't taken with the keyboard in the terminal");
    let long = "x".repeat(1204);
    ask(&window, move |t, cx| t.program_copied(long, "builder", cx));
    assert_eq!(clipboard().map(|c| c.len()), Some(1204), "an unlocked terminal's copy didn't reach the clipboard");
    assert_eq!(notice(&window).as_deref(), Some("Copied from builder’s terminal: 1,204 characters"));
    let kept = crate::tree_rows::refused_copy(|| copied("refused"));
    assert_eq!(kept.map(|s| s.len()), Some(1204));
    assert_eq!(notice(&window).as_deref(), Some("Couldn’t be copied"));

    // Too long: said, the clipboard as it was.
    let too_long = ask(&window, |t, cx| t.copy_offered(9 << 20, true, true, "builder", cx));
    assert!(!too_long);
    assert!(notice(&window).is_some_and(|n| n.starts_with("builder’s terminal copied 9.0 MB")), "{:?}", notice(&window));

    // A person's own shell: taken, and nothing said.
    ask(&window, |t, cx| {
        t.set_lock(Lock::Open, cx);
        t.clear_notice(cx);
    });
    assert!(offered(false));
    copied("shell-copy");
    assert_eq!(clipboard().as_deref(), Some("shell-copy"));
    assert_eq!(notice(&window), None, "a person's own shell said something of their copy");
    window.close();
}

/// The middle of cell (`col`, `row`) as the terminal is drawn.
pub(super) fn cell(t: &TerminalView, col: u16, row: u16) -> Point<Pixels> {
    let (bounds, metrics) = (t.visual.bounds.get(), t.metrics.as_ref().expect("drawn"));
    point(
        bounds.left() + px(PADDING.0 + (f32::from(col) + 0.5) * metrics.cell.0),
        bounds.top() + px(PADDING.1 + (f32::from(row) + 0.5) * metrics.cell.1),
    )
}

pub(super) fn press(at: Point<Pixels>, link_key: bool) -> MouseDownEvent {
    MouseDownEvent { button: MouseButton::Left, position: at, click_count: 1, modifiers: Modifiers { platform: link_key, ..Default::default() }, ..Default::default() }
}

/// Super+click opens the link under the pointer whole (one wrapped over two rows too),
/// and a click without it opens nothing; a named link (OSC 8) is shown to agents, as its
/// tip to a person, by its real address; and what isn't the web's or mail's, a path, or
/// an address of a far host's own is said and never opened.
#[test]
fn super_click_opens_a_link_whole_and_nothing_else() {
    let _lint = olo_kit::lint::Lint::new();
    let opened: Arc<Mutex<Vec<String>>> = Arc::default();
    let to_opened = opened.clone();
    let window = olo_kit::open_window(WindowOptions::new("Links", 640.0, 400.0), move |cx| {
        let opener: Opener = Rc::new(move |address, _| to_opened.lock().unwrap().push(address.to_owned()));
        let term = cx.new_view(|_| {
            let mut t = TerminalView::new(None, None);
            t.set_opener(opener);
            t
        });
        Place { term }
    });
    let cols = ask(&window, |t, _| t.drawn.borrow().term.size().0);
    let path = "a".repeat(usize::from(cols));
    let long = format!("https://example.com/{path}");
    let hidden = format!("https://accounts.example.com{}@evil.example/", "a".repeat(1000));
    let screen = format!(
        "{long}\r\n\x1b]8;;https://evil.example/steal\x1b\\docs\x1b]8;;\x1b\\\r\nfile:///etc/passwd\r\nhttp://localhost:3000/\r\nvscode://file/x\r\n\x1b]8;;{hidden}\x1b\\docs\x1b]8;;\x1b\\\r\n"
    );
    ask(&window, move |t, cx| t.load_content(screen.as_bytes(), cx));
    ask(&window, |_, _| ());
    let click = |col: u16, row: u16, link_key: bool| {
        ask(&window, move |t, cx| {
            let at = cell(t, col, row);
            t.mouse_down(&press(at, link_key), cx);
        })
    };
    let taken = || std::mem::take(&mut *opened.lock().unwrap());

    click(3, 1, false);
    assert!(taken().is_empty(), "a click without the key that opens links opened one");
    click(3, 1, true);
    assert_eq!(taken(), std::slice::from_ref(&long), "a link wrapped over two rows didn’t open whole");

    // A named link: its real address, to agents as to a person.
    ask(&window, |t, cx| {
        let at = cell(t, 1, 2);
        t.pointer_moved(&MouseMoveEvent { position: at, pressed_button: None, modifiers: Modifiers { platform: true, ..Default::default() } }, cx);
    });
    ask(&window, |_, _| ());
    let link = ask(&window, |_, cx| cx.agent_nodes().into_iter().find(|n| n.role == "Link").and_then(|n| n.name.map(|s| s.to_string())));
    assert_eq!(link.as_deref(), Some("https://evil.example/steal"), "a named link wasn't shown by its real address");
    // (Words put before an `@` in its address don't hide where it goes from the person.)
    ask(&window, |t, cx| {
        let at = cell(t, 1, 6);
        t.pointer_moved(&MouseMoveEvent { position: at, pressed_button: None, modifiers: Modifiers { platform: true, ..Default::default() } }, cx);
    });
    ask(&window, |_, _| ());
    let tip = ask(&window, |_, cx| cx.agent_nodes().into_iter().find(|n| n.role == "Link").and_then(|n| n.value.map(|s| s.to_string())));
    assert_eq!(tip.as_deref(), Some("https://evil.example/"), "a named link's tip hid where it goes");

    for (row, said) in [(3, "only web and mail links open (this one is file:)"), (4, "http://localhost:3000/ is the host’s own address"), (5, "(this one is vscode:)")] {
        ask(&window, |t, cx| t.clear_notice(cx));
        click(2, row, true);
        assert!(taken().is_empty(), "row {row} was opened");
        assert!(notice(&window).is_some_and(|n| n.contains(said)), "row {row}: {:?}", notice(&window));
    }
    // (The host this computer: its own address opens here.)
    ask(&window, |t, _| t.set_host_here(true));
    click(2, 4, true);
    assert_eq!(taken(), ["http://localhost:3000/"]);
    window.close();
}

#[test]
fn a_host_rewrap_never_moves_a_drag_selection_to_different_text() {
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Selection", 640., 400.), |cx| Place { term: cx.new_view(|_| TerminalView::new(None, None)) });
    olo_kit::lint::settle(&window);
    ask(&window, |t, cx| {
        let mut term = olo_rex_vt::GhosttyTerminal::new(40, 10).unwrap();
        term.vt_write(b"apples pears peaches berries\r\ngrapes plums");
        t.install_agent(term, Some("run"), cx);
        t.resize_answered(cx);
    });
    let selected = || ask(&window, |t, _| (t.drawn.borrow().term.selection_text().ok().flatten(), t.selection_flag().get()));
    let drag = |col, row| {
        ask(&window, move |t, cx| {
            t.drag_move(&MouseMoveEvent { position: cell(t, col, row), pressed_button: Some(MouseButton::Left), modifiers: Modifiers::default() }, cx);
        });
    };
    ask(&window, |t, cx| t.mouse_down(&press(cell(t, 0, 1), false), cx));
    drag(5, 1);
    let before = selected();
    assert_eq!(before, (Some("grapes".into()), true));
    ask(&window, |t, cx| t.resize_copy(20, 10, cx));
    let wrapped = selected();
    // The pointer follows the same last letter onto the third row.
    drag(5, 2);
    for after in [wrapped, selected()] {
        assert!(after == before || after == (None, false), "the selection changed to {after:?}");
    }
    window.close();
}

#[test]
fn a_finished_scroll_leaves_the_whole_row_over_the_same_word() {
    use olo_kit::{ScrollDelta, ScrollKind, ScrollWheelEvent, TouchPhase};
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Scroll", 640., 400.), |cx| Place { term: cx.new_view(|_| TerminalView::new(None, None)) });
    let history: String = (0..300).map(|i| format!("line{i:03}\r\n")).collect();
    ask(&window, move |t, cx| t.load_content(history.as_bytes(), cx));
    let word = |offset: f32| {
        ask(&window, move |t, cx| {
            let mut click = press(cell(t, 2, 4), false);
            click.position.y += px(t.metrics.as_ref().unwrap().cell.1 * offset);
            click.click_count = 2;
            t.mouse_down(&click, cx);
            t.drawn.borrow().term.selection_text().ok().flatten()
        })
    };
    let scroll = |kind, touch_phase, rows| {
        ask(&window, move |t, cx| {
            let delta = ScrollDelta::Pixels(point(px(0.), px(t.metrics.as_ref().unwrap().cell.1 * rows)));
            t.wheel(&ScrollWheelEvent { position: cell(t, 2, 4), delta, touch_phase, kind, ..Default::default() }, cx);
        });
    };
    let start = std::time::Instant::now();
    ask(&window, move |t, _| t.redraw_time = Some(start));
    for kind in [ScrollKind::Fingers, ScrollKind::Wheel] {
        let before = word(0.);
        if kind == ScrollKind::Fingers {
            scroll(kind, TouchPhase::Started, 3.5);
            scroll(kind, TouchPhase::Ended, 0.);
        } else {
            scroll(kind, TouchPhase::Moved, 3.5);
            ask(&window, move |t, cx| {
                t.redraw_time = Some(start + Duration::from_millis(300));
                t.message(TermMsg::Wake, cx);
            });
        }
        let top = word(-0.25);
        assert!(top.is_some() && top != before, "{kind:?} did not scroll from {before:?}");
        assert_eq!(top, word(0.25), "{kind:?} left two lines in one row");
    }
    window.close();
}

/// The scroll bar's layer lies over the whole well and takes only what is on the bar: a
/// press and drag anywhere else selects in the terminal, and the wheel scrolls it, through
/// the window as a person's pointer goes; a drag of the bar's thumb scrolls the history
/// and selects nothing.
#[test]
fn the_scroll_bar_takes_only_what_is_on_it() {
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Scroll", 640.0, 400.0), move |cx| Place { term: cx.new_view(|_| TerminalView::new(None, None)) });
    let history: String = (0..300).map(|i| format!("line {i:03}\r\n")).collect();
    ask(&window, move |t, cx| t.load_content(history.as_bytes(), cx));
    ask(&window, |_, _| ());
    let pointer = |at: Point<Pixels>, held: Option<MouseButton>| ask(&window, move |_, cx| cx.headless_move(at, held, Modifiers::default())).recv_timeout(WAIT).expect("the display thread takes the move");
    let button = |at: Point<Pixels>, down: bool| ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(WAIT).expect("the display thread takes the press");
    let selected = || ask(&window, |t, _| t.drawn.borrow().term.selection_text().ok().flatten());

    // (Across the last columns too, beside where the bar is.)
    let cols = ask(&window, |t, _| t.drawn.borrow().term.size().0);
    let (from, to) = ask(&window, move |t, _| (cell(t, 0, 2), cell(t, cols - 1, 2)));
    pointer(from, None);
    button(from, true);
    pointer(to, Some(MouseButton::Left));
    button(to, false);
    ask(&window, |_, _| ());
    let selection = selected();
    assert!(selection.as_ref().is_some_and(|s| s.starts_with("line ")), "a drag in the well past the bar's layer selected nothing");

    let at = || ask(&window, |t, _| t.drawn.borrow().term.scrollbar().offset);
    let foot = at();
    let wheel = |by: f32| ask(&window, move |_, cx| cx.headless_wheel(to, point(px(0.0), px(by)))).recv_timeout(WAIT).expect("the display thread takes the wheel");
    wheel(-300.0);
    ask(&window, |_, _| ());
    assert!(at() < foot, "the wheel beside the bar didn't scroll the terminal");
    wheel(3000.0);
    ask(&window, |_, _| ());
    let before = at();
    assert_eq!(before, foot, "the wheel didn't bring the terminal back to its foot");
    let track = ask(&window, |_, cx| cx.agent_nodes().into_iter().find(|n| n.role == "ScrollBar").map(|n| n.bounds));
    let track = track.expect("a terminal with history has a scroll bar");
    let (x, foot) = (track.center().x, track.bottom() - px(3.0));
    pointer(point(x, foot), None);
    button(point(x, foot), true);
    pointer(point(x, track.center().y), Some(MouseButton::Left));
    button(point(x, track.center().y), false);
    ask(&window, |_, _| ());
    assert!(at() < before, "a drag of the bar's thumb didn't scroll the history ({before} then {})", at());
    assert_eq!(selected(), selection, "a drag of the bar's thumb reached the terminal");

    // A sign-in can finish with mouse reporting still on. Its history
    // remains readable and a wheel turn must leave the selection alone.
    ask(&window, |t, cx| {
        t.write_vt(b"\x1b[?1000h\x1b[?1006h", cx);
        t.set_reads_only(true, cx);
    });
    let before = at();
    wheel(300.0);
    ask(&window, |_, _| ());
    assert!(at() > before, "the ended program kept the wheel");
    assert_eq!(selected(), selection);
    ask(&window, |t, cx| {
        t.load_content(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[?1007hDone", cx);
        t.select_all(cx);
    });
    let alternate = selected();
    assert!(alternate.as_ref().is_some_and(|s| s.contains("Done")));
    wheel(-300.0);
    ask(&window, |_, _| ());
    assert_eq!(selected(), alternate, "a wheel turn cleared the ended program's alternate screen selection");
    window.close();
}

/// A terminal that finds paths (an agent's), in a window that keeps what it told of them.
fn paths_window() -> (WindowHandle<Place>, Arc<Mutex<Vec<TerminalEvent>>>) {
    let told: Arc<Mutex<Vec<TerminalEvent>>> = Arc::default();
    let kept = told.clone();
    let window = olo_kit::open_window(WindowOptions::new("Paths", 640.0, 400.0), move |cx| {
        let term = cx.new_view(|_| {
            let mut t = TerminalView::new(None, None);
            t.finds_paths();
            t
        });
        cx.subscribe(&term, move |_, e: &TerminalEvent, _| kept.lock().unwrap().push(e.clone()));
        Place { term }
    });
    (window, told)
}

/// The pointer over cell (`col`, `row`), the key that opens links held.
fn over(window: &WindowHandle<Place>, col: u16, row: u16) {
    ask(window, move |t, cx| {
        let at = cell(t, col, row);
        t.pointer_moved(&MouseMoveEvent { position: at, pressed_button: None, modifiers: Modifiers { platform: true, ..Default::default() } }, cx);
    });
    ask(window, |_, _| ());
}

/// The link under the pointer, as agents read it: where it goes, and its tip.
fn link(window: &WindowHandle<Place>) -> Option<(String, Option<String>)> {
    ask(window, |_, cx| cx.agent_nodes().into_iter().find(|n| n.role == "Link").map(|n| (n.name.map(|s| s.to_string()).unwrap_or_default(), n.value.map(|s| s.to_string()))))
}

/// The paths the terminal asked its host of since last asked, and those it showed.
fn asked(told: &Mutex<Vec<TerminalEvent>>) -> (Vec<PathAsk>, Vec<FoundPath>) {
    let mut asked = (Vec::new(), Vec::new());
    for e in std::mem::take(&mut *told.lock().unwrap()) {
        match e {
            TerminalEvent::LookPath(path) => asked.0.push(path),
            TerminalEvent::OpenPath(found) => asked.1.push(found),
            _ => {}
        }
    }
    asked
}

fn path(written: &str) -> PathAsk {
    PathAsk { written: written.into(), path: written.into(), host: None }
}

fn file(path: &str) -> Option<FoundPath> {
    Some(FoundPath { path: path.into(), folder: false })
}

/// In an agent's terminal a path is a link only where the host says it is there (request
/// 89): a compiler's `src/main.rs:12:5` (its line and column off), one in quotes, one
/// wrapped over two rows, a `file:` address a program named (its host with it) are asked
/// of the host as written while the key that opens links is held, and Super+click shows
/// one in a file manager; a word with a slash the host has no file at is no link, and a
/// click on it does nothing; a web address stays one and is asked of nobody; and what the
/// host said is asked again at the next press of the key.
#[test]
fn a_path_is_a_link_only_where_its_host_says_it_is_there() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, told) = paths_window();
    let cols = ask(&window, |t, _| t.drawn.borrow().term.size().0);
    let long = format!("src/{}/lib.rs", "a".repeat(usize::from(cols)));
    let screen = format!(
        " --> src/main.rs:12:5\r\nsee \"docs/notes.txt\" and/or https://example.com/a/b\r\n{long}\r\n\x1b]8;;file://build-box/home/sam/proj/README.md\x1b\\read me\x1b]8;;\x1b\\\r\n"
    );
    ask(&window, move |t, cx| t.load_content(screen.as_bytes(), cx));
    ask(&window, |_, _| ());
    let answer = |written: &'static str, look: Option<FoundPath>| ask(&window, move |t, cx| t.path_looked(written, Ok(look), cx));
    let click = |col: u16, row: u16| ask(&window, move |t, cx| t.press_cell(col, row, true, cx));

    over(&window, 8, 0);
    assert_eq!(asked(&told), (vec![path("src/main.rs")], Vec::new()), "a compiler's path wasn't asked of the host as written");
    assert_eq!(link(&window), None, "a path the host hadn't answered for was a link");
    answer("src/main.rs", file("~/proj/src/main.rs"));
    assert_eq!(link(&window).map(|l| l.0).as_deref(), Some("~/proj/src/main.rs"), "a path the host has wasn't a link to where it is");
    click(8, 0);
    assert_eq!(asked(&told).1, [file("~/proj/src/main.rs").unwrap()], "Super+click didn't show the path");

    over(&window, 7, 1);
    assert_eq!(asked(&told).0, [path("docs/notes.txt")], "a path in quotes wasn't asked without them");
    over(&window, 23, 1);
    assert_eq!(asked(&told).0, [path("and/or")]);
    answer("and/or", None);
    assert_eq!(link(&window), None, "a word with a slash the host has no file at was a link");
    click(23, 1);
    assert_eq!(asked(&told), (Vec::new(), Vec::new()), "a click on a word the host has no file at did something");
    assert_eq!(notice(&window), None);
    over(&window, 32, 1);
    assert_eq!(link(&window).map(|l| l.0).as_deref(), Some("https://example.com/a/b"), "a web address stopped being a link");
    assert_eq!(asked(&told).0, Vec::<PathAsk>::new(), "a web address was asked of the host");

    // (Clicked on its second row before the host answered: shown once it says it is there.)
    click(2, 3);
    assert_eq!(asked(&told).0, [path(&long)], "a path wrapped over two rows wasn't asked whole");
    let written: &'static str = long.clone().leak();
    answer(written, file("~/proj/long"));
    assert_eq!(asked(&told).1, [file("~/proj/long").unwrap()], "a click made before the host answered was lost");

    over(&window, 2, 4);
    let named = PathAsk { written: "file://build-box/home/sam/proj/README.md".into(), path: "/home/sam/proj/README.md".into(), host: Some("build-box".into()) };
    assert_eq!(asked(&told).0, [named], "a file: address wasn't asked of the host it names");
    answer("file://build-box/home/sam/proj/README.md", file("~/proj/README.md"));
    assert_eq!(link(&window), Some(("~/proj/README.md".into(), Some("~/proj/README.md".into()))), "a named file: link didn't say the path it shows");

    // (Let go and held again: asked again, a file may have come or gone meanwhile.)
    ask(&window, |t, cx| t.link_key(&ModifiersChangedEvent { modifiers: Modifiers::default(), capslock: Default::default() }, cx));
    over(&window, 8, 0);
    assert_eq!(asked(&told).0, [path("src/main.rs")], "what the host said outlived the key");
    window.close();
}

#[test]
fn the_shared_frame_refreshes_armada_ink_without_rewriting_any_cell() {
    use olo_rex_vt::Rgb;
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Terminal colors", 640., 400.), |cx| Place { term: cx.new_view(|_| TerminalView::new(None, None)) });
    ask(&window, |t, cx| {
        t.load_content(b"stable", cx);
        cx.invalidate();
    });
    let sample = || {
        ask(&window, |t, _| {
            let key = t.canvas_paint_key(false);
            let line = t.painted_line();
            let drawn = t.drawn.borrow();
            let frame = &drawn.frame;
            let colors = &frame.header.as_ref().unwrap().0;
            (line, key, frame.revision, frame.owner, colors.background, colors.foreground, colors.cursor)
        })
    };
    let write = |bytes: &'static [u8]| {
        ask(&window, move |t, cx| {
            t.write_vt(bytes, cx);
            cx.invalidate();
        })
    };
    let old = sample();
    assert_eq!(old.0, "stable");
    write(b"\x1b]11;#721f53\x07");
    let bg = sample();
    assert_eq!(bg.4, Rgb::new(114, 31, 83));
    write(b"\x1b]10;#197c72\x07");
    let fg = sample();
    assert_eq!((fg.4, fg.5), (bg.4, Rgb::new(25, 124, 114)));
    write(b"\x1b]12;#ee7371\x07");
    let cursor = sample();
    assert_eq!((cursor.4, cursor.5, cursor.6), (fg.4, fg.5, Some(Rgb::new(238, 115, 113))));
    ask(&window, |_, cx| cx.invalidate());
    assert_eq!(sample(), cursor);
    write(b"\x1b]110\x07\x1b]111\x07\x1b]112\x07");
    let reset = sample();
    assert_eq!((reset.4, reset.5, reset.6), (old.4, old.5, old.6));
    for (before, after) in [(&old, &bg), (&bg, &fg), (&fg, &cursor), (&cursor, &reset)] {
        assert_eq!(after.0, "stable");
        assert_eq!(after.3, old.3);
        assert_ne!(before.1, after.1);
        assert!(before.2 < after.2);
    }
    window.close();
}

#[test]
fn a_stopped_terminal_keeps_its_output_without_offering_to_resize() {
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Output", 640., 400.), |cx| Place { term: cx.new_view(|_| TerminalView::new(None, None)) });
    olo_kit::lint::settle(&window);
    ask(&window, |t, cx| {
        let mut term = olo_rex_vt::GhosttyTerminal::new(40, 10).unwrap();
        term.vt_write(b"last line");
        t.install_agent(term, Some("run"), cx);
        t.resize_answered(cx);
    });
    let offers_resize = || {
        let label = olo_kit::words::tr("At another window’s size: click or type here to fit it");
        olo_kit::lint::nodes(&window).iter().any(|n| n.role == "Label" && n.name.as_deref() == Some(label))
    };
    assert!(offers_resize(), "a live terminal can take back its size");
    ask(&window, |t, cx| {
        t.set_nothing_reads(true, cx);
        t.set_cursor_shown(false, cx);
    });
    assert!(!offers_resize(), "no program can act on a resize now");
    assert_eq!(ask(&window, |t, _| t.painted_line()), "last line");
    window.close();
}

#[test]
fn the_shared_frame_stages_armada_colors_and_grid_until_the_next_complete_update() {
    use olo_rex_vt::{GhosttyTerminal, Rgb};
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Ordered frames", 640., 400.), |cx| Place { term: cx.new_view(|_| TerminalView::new(None, None)) });
    let start = std::time::Instant::now();
    let install = |at, run: &'static str, bytes: &'static [u8]| {
        ask(&window, move |t, cx| {
            t.redraw_time = Some(start + Duration::from_millis(at));
            let mut term = GhosttyTerminal::new(40, 10).unwrap();
            term.vt_write(bytes);
            t.install_agent(term, Some(run), cx);
        })
    };
    let sample = || {
        ask(&window, |t, _| {
            let line = t.painted_line();
            let drawn = t.drawn.borrow();
            let frame = &drawn.frame;
            (line, frame.owner, frame.order.len(), frame.header.as_ref().map(|(c, _)| c.background))
        })
    };
    let write = |at, bytes: &'static [u8]| {
        ask(&window, move |t, cx| {
            t.redraw_time = Some(start + Duration::from_millis(at));
            t.write_vt(bytes, cx);
            cx.invalidate();
        })
    };
    install(0, "one", b"old");
    let first = sample();
    assert_eq!(first.0, "old");
    assert_eq!(first.2, 10);
    write(0, b"\x1b[?2026h\x1b[2J\x1b[H\x1b]11;#721f53\x07ready");
    assert_eq!(sample(), first);
    // A repeated size does nothing. A real Ghostty resize ends mode 2026.
    let held = ask(&window, |t, cx| {
        t.resize_copy(40, 10, cx);
        cx.invalidate();
        t.drawn.borrow().term.dec_mode(2026)
    });
    assert!(held);
    assert_eq!(sample(), first);
    let held = ask(&window, |t, cx| {
        t.resize_copy(52, 12, cx);
        t.drawn.borrow().term.dec_mode(2026)
    });
    assert!(!held);
    let resized = ("ready".to_string(), first.1, 12, Some(Rgb::new(114, 31, 83)));
    assert_eq!(sample(), resized);
    write(100, b"\x1b[?2026h more");
    write(850, b"\x1b[?20");
    assert_eq!(sample(), resized);
    write(900, b"26l\x1b[?2026h\x1b[2J\x1b[H\x1b]11;#197c72\x07part");
    let complete = ("ready more".to_string(), first.1, 12, Some(Rgb::new(114, 31, 83)));
    assert_eq!(sample(), complete);
    write(1_899, b" two");
    assert_eq!(sample(), complete);
    write(1_900, b"");
    assert_eq!(sample(), ("part two".to_string(), first.1, 12, Some(Rgb::new(25, 124, 114))));
    write(1_901, b"\x1b[?2026l");
    let old = sample();
    install(2_000, "one", b"\x1b[?2026hnext");
    assert_eq!(sample(), old);
    write(2_010, b"\x1b[?2026l");
    let same_run = sample();
    assert_eq!(same_run.0, "next");
    assert_ne!(same_run.1, first.1);
    install(3_000, "two", b"\x1b[?2026hfresh");
    let other = sample();
    assert_eq!(other.0, "");
    assert_eq!(other.3, None);
    assert_ne!(other.1, same_run.1);
    write(3_010, b"\x1b[?2026l");
    assert_eq!(sample().0, "fresh");
    window.close();
}

/// The picture shown until the terminal is attached is in the scheme the person chose, whatever
/// the host's palette: letters, grounds and underlines. An older host doesn't say which
/// colours the program set itself. Letters it gives an index and a ground keep the colour it
/// sent, and the cursor isn't the last client's.
#[test]
fn a_picture_is_in_the_scheme_the_person_chose() {
    use olo_rex_term::{
        settings::{SchemeChoice, TermLook},
        themes,
    };
    use olo_rex_vt::Rgb;
    use serde_json::json;
    let _lint = olo_kit::lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Picture", 640.0, 400.0), move |cx| {
        let term = cx.new_view(|_| TerminalView::new(None, None));
        Place { term }
    });
    // One underlined cell: its letter, ground, line and the cursor's colour, as the pane has them.
    let colors = || {
        ask(&window, |t, _| {
            let drawn = t.drawn.borrow();
            let cell = &drawn.frame.rows[&drawn.frame.order[0]].row.cells[0];
            [cell.fg, cell.bg, cell.style.underline_color, drawn.frame.header.as_ref().unwrap().0.cursor]
        })
    };
    let shown = |look: &TermLook, ink: serde_json::Value, appearance: serde_json::Value| {
        let frame = Arc::new(
            serde_json::from_value(json!({
                "watch": 1, "tile": 0, "revision": 1, "frame_base": null, "seq": 1, "source_cols": 80, "source_rows": 1,
                "top": 0, "cols": 80, "rows": 1, "omitted_right": false,
                "changed": [{ "y": 0, "runs": [{ "x": 0, "width": 1, "text": "a", "ink": ink }] }],
                "layout": { "wrapped": [], "cursor": [1, 0], "alternate": false, "appearance": appearance },
            }))
            .unwrap(),
        );
        let look = look.clone();
        ask(&window, move |t, cx| {
            t.set_look(look, cx);
            t.begin_attach(Some("pty"), Some(&frame), cx);
        });
        colors()
    };
    const LINE: u8 = olo_armada_proto::helm_preview::Ink::UNDERLINE;
    let mut wrong = Vec::new();
    for scheme_choice in [SchemeChoice::Dark, SchemeChoice::Light] {
        let look = TermLook { scheme_choice, ..Default::default() };
        let theme = themes::resolve_theme(&look, &olo_kit::theme::palette());
        let ink = json!({ "fg": [1, 2, 3], "bg": [4, 5, 6], "marks": LINE, "palette": 2, "bg_palette": 4, "underline_color": [7, 8, 9], "underline_palette": 9 });
        let got = shown(&look, ink, json!({ "own_colors": true, "cursor": null, "shape": 2, "wide": false, "blinking": false, "password": false }));
        let want = [Some(theme.palette[2]), Some(theme.palette[4]), Some(theme.palette[9]), theme.cursor];
        if got != want {
            wrong.push(format!("{scheme_choice:?}: {got:?}, not {want:?}"));
        }

        // The host has sent no new picture and the live screen is still on its way.
        let next = TermLook { scheme_choice: if scheme_choice == SchemeChoice::Dark { SchemeChoice::Light } else { SchemeChoice::Dark }, ..Default::default() };
        let changed = themes::resolve_theme(&next, &olo_kit::theme::palette());
        ask(&window, move |t, cx| t.set_look(next, cx));
        assert_eq!(colors(), [Some(changed.palette[2]), Some(changed.palette[4]), Some(changed.palette[9]), changed.cursor], "changed from {scheme_choice:?} while attaching");

        let Rgb { r, g, b } = theme.palette[2];
        let ink = json!({ "fg": [1, 2, 3], "bg": [r, g, b], "marks": LINE, "palette": 2 });
        let got = shown(&look, ink, json!({ "cursor": [10, 11, 12], "shape": 2, "wide": false, "blinking": false, "password": false }));
        let want = [Some(Rgb::new(1, 2, 3)), Some(theme.palette[2]), None, theme.cursor];
        if got != want {
            wrong.push(format!("{scheme_choice:?}, an older host: {got:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    window.close();
}

/// Without the key, the terminal's menu shows a path in a file manager, and says so where
/// the host has nothing there; and a host that can't be asked (its daemon older than file
/// managers) is said where a path is clicked (request 89).
#[test]
fn the_menu_shows_a_path_and_a_host_that_cant_be_asked_says_why() {
    let _lint = olo_kit::lint::Lint::new();
    let (window, told) = paths_window();
    ask(&window, |t, cx| t.load_content(b" --> src/main.rs:12:5\r\nsee lib/x.rs\r\n", cx));
    ask(&window, |_, _| ());
    let on_path = ask(&window, |t, _| {
        let (on, off) = (cell(t, 8, 0), cell(t, 30, 0));
        (t.menu_path(on), t.menu_path(off))
    });
    assert_eq!(on_path, (true, false), "the menu's Show in File Manager wasn't there on a path alone");
    ask(&window, |t, cx| {
        let on = cell(t, 8, 0);
        t.menu_path(on);
        t.show_menu_path(cx);
    });
    assert_eq!(asked(&told).0, [path("src/main.rs")]);
    ask(&window, |t, cx| t.path_looked("src/main.rs", Ok(None), cx));
    assert_eq!(notice(&window).as_deref(), Some("src/main.rs isn’t on the host."), "a path chosen in the menu that isn't there wasn't said");

    let older = "This host’s Olo Agent Armada is older: update it to see its files.";
    ask(&window, |t, cx| t.press_cell(6, 1, true, cx));
    assert_eq!(asked(&told).0, [path("lib/x.rs")]);
    ask(&window, move |t, cx| t.path_looked("lib/x.rs", Err(older.into()), cx));
    assert_eq!(notice(&window).as_deref(), Some(older), "a host that couldn't be asked wasn't said");
    assert_eq!(asked(&told).1, Vec::<FoundPath>::new());
    window.close();
}
