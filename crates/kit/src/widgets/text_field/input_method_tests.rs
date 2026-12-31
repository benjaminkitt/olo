use std::{
    sync::{atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

use olo_interface::{Child, Cx, Element, TextInputEvent, View, WindowHandle};

use super::{TextField, TextFieldEvent, text_field};

/// A window with one field.
struct Form {
    field: Child<TextField>,
    changes: usize,
}

impl View for Form {
    type Message = ();

    fn body(&mut self, _: &mut Cx<Self>) -> Element {
        self.field.element()
    }
}

/// `f` on the window's looper, what it changed shown, and what it gave.
fn on<R: Send + 'static>(window: &WindowHandle<Form>, deadline: Instant, f: impl FnOnce(&mut Form, &mut Cx<Form>) -> R + Send + 'static) -> R {
    let (tx, rx) = mpsc::channel();
    window.update(move |form, cx| {
        let _ = tx.send(f(form, cx));
    });
    let (flushed, done) = mpsc::channel();
    window.with(move |cx| {
        // A pointer event can still need the previous layout.
        cx.flush_then(move |_| {
            let _ = flushed.send(());
        });
    });
    done.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("the window draws");
    rx.try_recv().expect("the window answers")
}

#[test]
fn repeated_words_beside_literal_ellipses_keep_their_click_positions() {
    let full = "Log…raw--rerun--raw…final.png";
    let (shown, gap) = super::PathGap::fit(full, |s| s.chars().count() <= 17);
    assert_eq!(shown, "Log…raw…final.png");
    assert_eq!(gap.original(shown.find("raw").unwrap()), full.find("raw").unwrap());
    assert_eq!(gap.original(shown.find("final").unwrap()), full.find("final").unwrap());
}

#[test]
fn a_middle_ellipsis_maps_back_to_the_original_suffix() {
    let original = "one…two/長い名前-4545.txt";
    let (shown, gap) = super::PathGap::fit(original, |s| s.chars().count() <= 15);
    assert_eq!(shown, "one…tw…4545.txt");
    for (full, short) in [(0, 0), ("one…tw".len(), "one…tw".len()), (original.len() - 7, shown.len() - 7), (original.len(), shown.len())] {
        assert_eq!(gap.original(short), full);
        assert_eq!(gap.visible(full, false), short);
        assert_eq!(gap.visible(full, true), short);
    }
}

#[test]
fn a_click_in_a_shortened_filename_edits_the_visible_suffix() {
    use olo_interface::{MouseButton, point};

    const FILE: &str = "  January February March April May June 版-471.png";
    let _lint = crate::lint::Lint::new();
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        let window = crate::open_window(crate::WindowOptions::new("Name", 168., 80.), |cx| Form { field: text_field(cx, |f| f.name("Name").with_text(FILE).path()), changes: 0 });
        crate::lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
        crate::lint::until_drawn(&window, "the scaled file name", move |_, cx| cx.scale_factor() == scale);
        let node = crate::lint::nodes(&window).into_iter().find(|n| n.role == "TextInput").unwrap();
        assert_eq!(node.value.as_deref(), Some(FILE));
        let deadline = Instant::now() + crate::lint::DRAWN_GUARD;
        let at = on(&window, deadline, |form, cx| {
            let field = form.field.read(cx);
            let b = field.drawn.get().unwrap();
            let line = field.line.borrow();
            let line = line.as_ref().unwrap();
            assert!(line.text.starts_with("  Jan") && line.text.contains('…') && line.text.ends_with("471.png"), "{}", line.text);
            point(b.origin.x + line.x_for_index(line.text.len() - 4), b.center().y)
        });
        for down in [true, false] {
            on(&window, deadline, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
        }
        on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Insert("a".into())));
        assert_eq!(on(&window, deadline, |form, cx| form.field.read(cx).text().to_owned()), FILE.replace("471.", "471a."));
        window.close();
    }
}

#[test]
fn dragging_right_from_a_shortened_suffix_selects_text_to_the_right() {
    use olo_interface::{MouseButton, point};

    const FILE: &str = "January February March April May June 版-471.png";
    let _lint = crate::lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Name", 168., 80.), |cx| Form { field: text_field(cx, |f| f.name("Name").with_text(FILE).path()), changes: 0 });
    let wait = crate::lint::DRAWN_GUARD;
    let deadline = Instant::now() + wait;
    crate::lint::until_drawn(&window, "the short name", |form, cx| form.field.read(cx).path_gap.get().is_some());
    let (start, end) = on(&window, deadline, |form, cx| {
        let field = form.field.read(cx);
        let b = field.drawn.get().unwrap();
        let line = field.line.borrow();
        let line = line.as_ref().unwrap();
        assert!(line.text.ends_with(".png"));
        let at = |index| point(b.origin.x + line.x_for_index(index), b.center().y);
        (at(line.text.len() - 4), at(line.text.len() - 1))
    });
    on(&window, deadline, move |_, cx| cx.headless_button(start, MouseButton::Left, true)).recv_timeout(wait).unwrap();
    crate::lint::until_drawn(&window, "the full name", |form, cx| form.field.read(cx).path_gap.get().is_none());
    on(&window, deadline, move |_, cx| cx.headless_move(end, Some(MouseButton::Left), Default::default())).recv_timeout(wait).unwrap();
    on(&window, deadline, move |_, cx| cx.headless_button(end, MouseButton::Left, false)).recv_timeout(wait).unwrap();
    let selected = on(&window, deadline, |form, cx| form.field.read(cx).selection());
    assert_eq!(selected.start, FILE.len() - 4, "drag selected {selected:?}");
    assert!(selected.end > selected.start);
    window.close();
}

#[test]
fn bidi_field_inserts_at_the_clicked_end_of_the_text() {
    use olo_interface::{MouseButton, point, px};

    const TEXT: &str = "אב גד";
    let _lint = crate::lint::Lint::new();
    for (right, expected) in [(false, "אב גד!"), (true, "!אב גד")] {
        let window = crate::open_window(crate::WindowOptions::new("Name", 241., 80.), |cx| Form { field: text_field(cx, |f| f.name("Name").with_text(TEXT)), changes: 0 });
        let line = crate::lint::drawn(&window, crate::review::drawn_text).into_iter().find(|t| t.label == TEXT).unwrap();
        let x = if right { line.rect.max.x - 0.5 } else { line.rect.min.x + 0.5 };
        let at = point(px(x), px(line.rect.center().y));
        let deadline = Instant::now() + crate::lint::DRAWN_GUARD;
        for down in [true, false] {
            on(&window, deadline, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
        }
        on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Insert("!".into())));
        assert_eq!(on(&window, deadline, |form, cx| form.field.read(cx).text().to_owned()), expected);
        window.close();
    }
}

#[test]
fn an_idle_password_field_stops_after_the_last_whole_dot() {
    use crate::{FontWeight, lint, style};

    let _lint = lint::Lint::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    let window = crate::open_window(crate::WindowOptions::new("Field", 256., 48.), |cx| Form {
        field: text_field(cx, |f| f.name("Sample").password(true).secret(true).font(style::mono_font(FontWeight::NORMAL)).with_text("x".repeat(100))),
        changes: 0,
    });
    on(&window, deadline, |form, cx| form.field.update(cx, |f, cx| f.select_all_text(cx)));
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
        lint::until_drawn(&window, "the masked field's scale", move |_, cx| cx.scale_factor() == scale);
        let field = lint::nodes(&window).into_iter().find(|n| n.role == "PasswordInput").unwrap();
        assert!(field.value.is_none() && !field.focused);
        let (selection, dot, cuts) = lint::drawn(&window, |cx| {
            let width = style::text_width("•", style::PLAIN_SIZE, style::mono_font(FontWeight::NORMAL));
            let fills = crate::review::drawn_fills(cx);
            let ink = style::selection_behind(&crate::theme::palette(), false);
            let selection = fills.into_iter().find(|fill| fill.color == [ink.h, ink.s, ink.l, ink.a]).unwrap();
            (selection.rect, f32::from(width), cx.cut_texts())
        });
        let whole = (field.width / dot).floor() * dot;
        assert!((selection.width() - whole).abs() <= 1. / scale, "{scale}× selected {} pt, whole dots take {whole} pt", selection.width());
        assert!(cuts.is_empty());
    }
    on(&window, deadline, |form, cx| {
        form.field.focus(cx);
        form.field.update(cx, |f, cx| f.set_selection(100..100, cx));
    });
    on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Insert("末".into())));
    let edited = on(&window, deadline, |form, cx| form.field.read(cx).text().to_owned());
    assert_eq!(edited, format!("{}末", "x".repeat(100)));
    window.close();
}

fn set_active<V: View>(window: &WindowHandle<V>, active: bool) {
    crate::lint::drawn(window, move |cx| cx.headless_active(active));
    crate::lint::until_drawn(window, "the editor to change activation", move |_, cx| cx.is_window_active() == active);
}

#[test]
fn a_narrow_search_hint_fits_even_when_the_field_is_disabled() {
    use crate::{lint, review};

    let _lint = lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Calendar", 46., 28.), |cx| Form { field: text_field(cx, |f| f.name("Search").hint("Rechercher")), changes: 0 });
    for enabled in [false, true] {
        on(&window, Instant::now() + lint::DRAWN_GUARD, move |form, cx| form.field.update(cx, |f, cx| f.set_enabled(enabled, cx)));
        let drawn = lint::drawn(&window, review::drawn_parts);
        let hint = drawn.texts.iter().find(|t| t.label.starts_with("Re")).expect("the hint stays inside the field");
        assert!(hint.label.ends_with('…') && hint.rect.right() <= 46., "narrow hint with enabled={enabled}: {hint:?}");
    }
    window.close();
}

#[test]
fn the_caret_leaves_the_first_letter_of_an_empty_fields_hint_visible() {
    use crate::{lint, review, style};

    let _lint = lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Rename Tab", 180., 28.), |cx| Form { field: text_field(cx, |f| f.name("Name").hint("olo-rex")), changes: 0 });
    let ink = style::c(crate::theme::palette().navigation_base);
    set_active(&window, true);
    on(&window, Instant::now() + lint::DRAWN_GUARD, |form, cx| form.field.focus(cx));
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
        lint::until_drawn(&window, "the name field's scale", move |_, cx| cx.scale_factor() == scale);
        on(&window, Instant::now() + lint::DRAWN_GUARD, |form, cx| form.field.update(cx, |f, cx| f.set_selection(0..0, cx)));
        let painted = lint::drawn(&window, review::drawn_parts);
        let hint = painted.texts.iter().find(|t| t.label == "olo-rex").expect("the unnamed tab shows its program");
        let caret = painted.fills.iter().find(|f| f.color == [ink.h, ink.s, ink.l, ink.a]).expect("the name field has the keyboard");
        assert!((hint.left * scale).round() > (caret.rect.right() * scale).round(), "caret on the hint at {scale}×");
    }
    window.close();
}

#[test]
fn an_empty_field_shortens_its_hint_only_while_the_caret_needs_room() {
    use crate::{FontWeight, lint, review, style};
    use olo_interface::{MouseButton, point, px, size};

    const FULL: &str = "Find a font family or style";
    const SHORT: &str = "Find";
    let _lint = lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Fonts", 280., 28.), |cx| Form { field: text_field(cx, |f| f.name("Font search").hint(FULL).compact_hint(SHORT)), changes: 0 });
    set_active(&window, true);
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
        lint::until_drawn(&window, "the search field's scale", move |_, cx| cx.scale_factor() == scale);
        let at = lint::drawn(&window, move |cx| {
            // The full hint and caret fit side by side. One device pixel between them would put the hint over the edge.
            let full = style::text_width(FULL, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
            let width = px(((f32::from(full) * scale).ceil() + style::line_pixels(scale)) / scale);
            cx.resize_window(size(width, px(28.)));
            point(width * 0.5, px(14.))
        });
        lint::until_drawn(&window, "the resized search field", |_, cx| !cx.resize_pending());
        let check = |expected: &str| {
            let lines = lint::drawn(&window, review::drawn_text);
            assert_eq!(lines.iter().map(|t| t.label.as_str()).collect::<Vec<_>>(), [expected], "{scale}×");
        };
        check(FULL);
        let deadline = Instant::now() + lint::DRAWN_GUARD;
        for down in [true, false] {
            on(&window, deadline, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        }
        check(SHORT);
        on(&window, deadline, |_, cx| cx.blur());
        check(FULL);
    }
    window.close();
}

#[test]
fn the_caret_fits_after_the_last_right_aligned_digit() {
    use crate::{lint, style};

    let _lint = lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Expression", 168., 28.), |cx| Form {
        field: text_field(cx, |f| f.name("Expression").font_size(20.).align(super::Align::Right)),
        changes: 0,
    });
    let deadline = Instant::now() + lint::DRAWN_GUARD;
    set_active(&window, true);
    on(&window, deadline, |form, cx| form.field.focus(cx));
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
        lint::until_drawn(&window, "the expression's scale", move |_, cx| cx.scale_factor() == scale);
        for text in ["", "41", "41 ", "402891234567890+3129"] {
            on(&window, deadline, move |form, cx| form.field.update(cx, |f, cx| f.set_text(text.to_owned(), cx)));
            let ink = style::c(crate::theme::palette().navigation_base);
            let fills = lint::drawn(&window, crate::review::drawn_fills);
            let field = lint::nodes(&window).into_iter().find(|n| n.role == "TextInput").unwrap();
            let right = ((field.x + field.width) * scale).round();
            let caret = fills.iter().find(|f| f.color == [ink.h, ink.s, ink.l, ink.a]).unwrap_or_else(|| panic!("missing caret after {text:?} at {scale}×"));
            let columns = [caret.rect.left(), caret.rect.right()].map(|x| (x * scale).round());
            assert_eq!(columns, [right - style::line_pixels(scale), right], "caret after {text:?} at {scale}×");
        }
    }
    window.close();
}

#[test]
fn centered_digits_place_the_caret_under_the_pointer() {
    use olo_interface::{MouseButton, point, px};

    let _lint = crate::lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Count", 241., 80.), |cx| Form { field: text_field(cx, |f| f.name("Count").align(super::Align::Center).with_text("12")), changes: 0 });
    let field = || crate::lint::nodes(&window).into_iter().find(|n| n.role == "TextInput").unwrap();
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        crate::lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
        crate::lint::until_drawn(&window, "the scaled count", move |_, cx| cx.scale_factor() == scale);
        let line = crate::lint::drawn(&window, crate::review::drawn_text).into_iter().find(|t| t.label == "12").unwrap();
        let field = field();
        assert!((line.rect.center().x - (field.x + field.width * 0.5)).abs() * scale <= 0.51, "{scale}×");
    }
    let field = field();
    let at = point(px(field.x + field.width * 0.5), px(field.y + field.height * 0.5));
    let deadline = Instant::now() + crate::lint::DRAWN_GUARD;
    for down in [true, false] {
        on(&window, deadline, move |_, cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
    }
    on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Insert("3".into())));
    assert_eq!(on(&window, deadline, |form, cx| form.field.read(cx).text().to_owned()), "132");
    window.close();
}

#[test]
fn changing_a_fields_font_and_label_keeps_its_composition() {
    let wait = crate::lint::DRAWN_GUARD;
    let deadline = Instant::now() + wait;
    let _lint = crate::lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Field", 240., 80.), |cx| Form { field: text_field(cx, |f| f.name("First").with_text("A")), changes: 0 });
    on(&window, deadline, |form, cx| form.field.focus(cx));
    on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Mark("木".into())));
    on(&window, deadline, |form, cx| {
        form.field.update(cx, |field, cx| {
            assert!(field.is_composing());
            field.set_name("Second", cx);
            field.set_font(Some(crate::style::mono_font(olo_interface::FontWeight::NORMAL)), 16., cx);
            field.set_keeps_enter(true);
        });
    });
    on(&window, deadline, |form, cx| {
        let field = form.field.read(cx);
        assert!(field.is_composing() && field.keeps_enter);
        assert_eq!(field.text(), "A木");
        assert_eq!(field.name.as_ref(), "Second");
        assert_eq!(field.face(), crate::style::mono_font(olo_interface::FontWeight::NORMAL));
        assert_eq!(field.font_size, 16.);
        assert!(field.drawn.get().is_some());
    });
    on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Insert("木曜".into())));
    on(&window, deadline, |form, cx| {
        form.field.update(cx, |field, cx| {
            assert_eq!(field.text(), "A木曜");
            field.undo_step(cx);
            assert_eq!(field.text(), "A");
        });
    });
    window.close();
}

#[test]
fn a_byte_limit_rejects_the_whole_composition_and_preserves_the_selection_and_redo() {
    use super::ByteLimitExceeded;

    let _lint = crate::lint::Lint::new();
    let deadline = Instant::now() + crate::lint::DRAWN_GUARD;
    let (limit, notices) = mpsc::channel();
    let window = crate::open_window(crate::WindowOptions::new("Label", 240., 80.), move |cx| {
        let field = text_field(cx, |f| {
            let mut f = f.with_text("A1B");
            f.set_byte_limit(Some(5));
            f
        });
        cx.subscribe(&field, move |_: &mut Form, _: &ByteLimitExceeded, _| limit.send(()).unwrap());
        cx.subscribe(&field, |form: &mut Form, e: &TextFieldEvent, _| {
            if matches!(e, TextFieldEvent::Changed) {
                form.changes += 1;
            }
        });
        Form { field, changes: 0 }
    });
    on(&window, deadline, |form, cx| {
        form.field.focus(cx);
        form.field.update(cx, |f, cx| f.set_selection(1..2, cx));
    });
    let input = |event| on(&window, deadline, move |_, cx| cx.headless_text_input(event));
    input(TextInputEvent::Insert("田".into()));
    on(&window, deadline, |form, cx| form.field.update(cx, TextField::undo_step));
    input(TextInputEvent::Mark("田中".into()));
    input(TextInputEvent::Unmark);
    on(&window, deadline, |form, cx| {
        let field = form.field.read(cx);
        assert_eq!(field.text(), "A1B");
        assert_eq!(field.selection(), 1..2);
        assert!(!field.is_composing() && !field.can_undo() && field.can_redo());
        assert_eq!(form.changes, 2);
        form.field.update(cx, TextField::redo_step);
    });
    assert_eq!(notices.try_iter().count(), 1);
    assert_eq!(on(&window, deadline, |form, cx| form.field.read(cx).text().to_owned()), "A田B");
    window.close();
}

#[test]
fn a_discarded_ime_commit_removes_the_mark_and_keeps_click_offsets_valid() {
    use olo_interface::{MouseButton, point, px};

    let wait = crate::lint::DRAWN_GUARD;
    let deadline = Instant::now() + wait;
    let _lint = crate::lint::Lint::new();
    let (cancelled, cancellations) = mpsc::channel();
    let window = crate::open_window(crate::WindowOptions::new("Field", 240.0, 80.0), move |cx| {
        let field = text_field(cx, |f| f.with_text("123").max_len(3));
        cx.subscribe(&field, move |_: &mut Form, _: &super::CompositionCancelled, _| cancelled.send(()).unwrap());
        cx.subscribe(&field, |form: &mut Form, event: &TextFieldEvent, _| {
            if matches!(event, TextFieldEvent::Changed) {
                form.changes += 1;
            }
        });
        Form { field, changes: 0 }
    });
    on(&window, deadline, |form, cx| form.field.focus(cx));
    let painted = |form: &mut Form, cx: &mut Cx<Form>| {
        let field = form.field.read(cx);
        field.line.borrow().as_ref().unwrap().text.to_string()
    };
    let mark = |_: &mut Form, cx: &mut Cx<Form>| cx.headless_text_input(TextInputEvent::Mark("x".into()));
    on(&window, deadline, mark);
    assert_eq!(on(&window, deadline, painted), "123x");
    on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Insert("x".into())));
    let after_commit = on(&window, deadline, painted);
    on(&window, deadline, mark);
    let at = on(&window, deadline, |form, cx| {
        let field = form.field.read(cx);
        let drawn = field.drawn.get().unwrap();
        point(drawn.origin.x + field.line.borrow().as_ref().unwrap().width + px(4.0), drawn.center().y)
    });
    let (queued, ready) = mpsc::channel();
    window.update(move |_, cx| {
        cx.headless_text_input(TextInputEvent::Unmark);
        for down in [true, false] {
            cx.headless_button(at, MouseButton::Left, down).recv_timeout(wait).unwrap();
        }
        queued.send(()).unwrap();
    });
    ready.recv_timeout(wait).unwrap();
    let (selection, changes) = crate::lint::drawn(&window, |cx| cx.update_main_view(|form: &mut Form, cx| (form.field.read(cx).selection(), form.changes)).unwrap());
    assert_eq!((after_commit.as_str(), selection, changes), ("123", 3..3, 0));
    assert_eq!(cancellations.try_iter().count(), 2, "Both Insert and Unmark were rejected by the length limit");
    on(&window, deadline, |_, cx| cx.headless_key("backspace")).recv_timeout(wait).unwrap();
    on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Insert("4".into())));
    assert_eq!(on(&window, deadline, painted), "124");
    window.close();
}

/// A paste comes some time after it was asked for. One asked for before a
/// password's field was cleared went into it all the same: at the lock
/// screen it is another person's by then, or shows what is typed.
#[test]
fn a_paste_asked_for_before_a_secret_was_cleared_goes_nowhere() {
    let wait = crate::lint::DRAWN_GUARD;
    let deadline = Instant::now() + wait;
    let _lint = crate::lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Field", 240.0, 80.0), |cx| Form { field: text_field(cx, |f| f.password(true)), changes: 0 });
    crate::clipboard::write(olo_interface::ClipboardItem::new_string("open sesame".to_owned()));
    on(&window, deadline, |form, cx| {
        form.field.update(cx, |field, cx| {
            field.paste_from_clipboard(cx);
            field.clear_secret(cx);
            field.paste_from_clipboard(cx);
        })
    });
    // (The clipboard is read in the order it is asked.)
    let (read, reads) = mpsc::channel();
    crate::clipboard::paste_item(move |_| read.send(()).unwrap());
    reads.recv_timeout(wait).expect("the clipboard is read");
    assert_eq!(on(&window, deadline, |form, cx| form.field.read(cx).text().to_owned()), "open sesame");
    window.close();
}

/// An input method's replacement round the caret (app_server putting
/// a held letter's accent in its place) counts bytes, as text-input-v3
/// does, and a field of letters of two bytes takes whole letters out
/// on both sides of its caret: never half of one, which would panic.
#[test]
fn an_input_method_replaces_whole_letters_round_the_caret() {
    const INITIAL: &str = "Ærøe";
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let deadline = Instant::now() + HANG_GUARD;
    let _lint = crate::lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Field", 240.0, 80.0), |cx| {
        let field = text_field(cx, |f| f.with_text(INITIAL));
        cx.subscribe(&field, |form: &mut Form, event: &TextFieldEvent, _| {
            if matches!(event, TextFieldEvent::Changed) {
                form.changes += 1;
            }
        });
        Form { field, changes: 0 }
    });
    on(&window, deadline, |form, cx| form.field.focus(cx));
    let replaced = |caret: usize, before: usize, after: usize, text: &str| {
        let text = text.to_owned();
        on(&window, deadline, move |form, cx| {
            form.field.update(cx, |f, cx| f.set_selection(caret..caret, cx));
            cx.headless_text_input(TextInputEvent::ReplaceSurrounding { before, after, text });
        });
        on(&window, deadline, |form, cx| form.field.read(cx).text().to_owned())
    };
    // Replace the final e after two multibyte letters and an ASCII r.
    assert_eq!(replaced(INITIAL.len(), 1, 0, "é"), "Ærøé");
    // After Æ: Æ's two bytes before the caret and r's one after it.
    assert_eq!(replaced(2, 2, 1, "A"), "Aøé");
    // After ø: a byte before it and one after it, each inside a
    // letter, take ø and é whole.
    assert_eq!(replaced(3, 1, 1, "o"), "Ao");
    // An empty edit adds neither a notification nor an undo step.
    assert_eq!(replaced(2, 0, 0, ""), "Ao");
    assert_eq!(on(&window, deadline, |form, _| form.changes), 3);
    // Insertions form one word. The earlier replacement keeps its own Undo step.
    on(&window, deadline, |_, cx| {
        for letter in ["r", "t", "a"] {
            cx.headless_text_input(TextInputEvent::ReplaceSurrounding { before: 0, after: 0, text: letter.into() });
        }
    });
    let text = || on(&window, deadline, |form, cx| form.field.read(cx).text().to_owned());
    assert_eq!(text(), "Aorta");
    on(&window, deadline, |form, cx| form.field.update(cx, TextField::undo_step));
    assert_eq!(text(), "Ao");
    on(&window, deadline, |form, cx| form.field.update(cx, TextField::undo_step));
    assert_eq!(text(), "Aøé");
    window.close();
}

/// A field that keeps no control characters (`no_controls`, as for a
/// header kept beside a file) turns a tab put in into a space and
/// drops the rest before its length is counted: what is pasted can't
/// make the value longer than its limit allows, or break it over
/// lines. What an input method composed and left is held to the same,
/// where it was kept raw. In a field of one line, with control
/// characters kept or not, Paste drops line breaks at either end.
/// Each break between words or put in by an input method becomes one
/// space, even when it consists of CR and LF.
#[test]
fn a_field_without_control_characters_keeps_what_is_put_in_on_one_line() {
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let deadline = Instant::now() + HANG_GUARD;
    let _lint = crate::lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Field", 240.0, 80.0), |cx| {
        let field = text_field(cx, |f| f.max_len(6).no_controls());
        Form { field, changes: 0 }
    });
    on(&window, deadline, |form, cx| form.field.focus(cx));
    on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Insert("a\tb\r\nc\u{7}d\u{1b}efgh".into())));
    assert_eq!(on(&window, deadline, |form, cx| form.field.read(cx).text().to_owned()), "a b cd");
    on(&window, deadline, |form, cx| form.field.update(cx, |f, cx| f.set_text(String::new(), cx)));
    on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Mark("x\ty\nzwvu".into())));
    on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Unmark));
    assert_eq!(on(&window, deadline, |form, cx| form.field.read(cx).text().to_owned()), "x y zw");
    window.close();
    for clean in [false, true] {
        let window = crate::open_window(crate::WindowOptions::new("Field", 240.0, 80.0), move |cx| {
            let field = text_field(cx, |f| if clean { f.no_controls() } else { f });
            Form { field, changes: 0 }
        });
        on(&window, deadline, |form, cx| form.field.focus(cx));
        for line_end in ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}"] {
            for pasted in [true, false] {
                let text = format!("{line_end} North{line_end}West {line_end}");
                on(&window, deadline, |form, cx| form.field.update(cx, |f, cx| f.set_text(String::new(), cx)));
                on(&window, deadline, move |form, cx| match pasted {
                    true => form.field.update(cx, |f, cx| f.insert(&text, cx)),
                    false => cx.headless_text_input(TextInputEvent::Insert(text)),
                });
                let got = on(&window, deadline, |form, cx| form.field.read(cx).text().to_owned());
                let expected = if pasted { " North West " } else { "  North West  " };
                assert_eq!(got, expected, "{line_end:?}, pasted: {pasted}, without control characters: {clean}");
            }
        }
        window.close();
    }
}

/// A secret the person has shown (`secret`, with `password` off) is
/// still one to the input method and on the clipboard: none of it is
/// offered round the caret, and what is copied or cut is marked for
/// clipboard managers and taken off after the time chosen in
/// Preferences ▸ Security; where nothing can be started to take it off,
/// it isn't put there, and Cut leaves it in the field. An ordinary
/// field's text is offered and copied as before, and one hidden while
/// it has the keyboard takes back what it offered at once. (Faults: a
/// shown password went whole to the input method, as words, and stayed
/// there after Hide; copied, it stayed on the clipboard and in every
/// manager's history, and for good where no thread could be started.)
#[test]
fn a_shown_secret_stays_out_of_the_input_method_and_leaves_the_clipboard() {
    use std::io::{BufRead as _, BufReader, Write as _};

    use olo_interface::{ClipboardItem, TextPurpose, clipboard};
    use olo_protocol::{Reply, Request, Settings};

    const SECRET: &str = "made-up-7";
    const CUT: &str = "made-up-8";
    let dir = crate::test_dir::new("secret-field-");
    let ended = crate::lint::own_program_with("widgets::text_field::input_method_tests::a_shown_secret_stays_out_of_the_input_method_and_leaves_the_clipboard", |c| {
        c.env("OLO_SOCKET", dir.path().join("display"));
    });
    if ended.is_some() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(75);
    let _lint = crate::lint::Lint::new();
    let open = |secret: bool| {
        let window = crate::open_window(crate::WindowOptions::new("Field", 240.0, 80.0), move |cx| Form { field: text_field(cx, |f| f.secret(secret).password(secret)), changes: 0 });
        on(&window, deadline, |form, cx| form.field.focus(cx));
        on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Insert(SECRET.into())));
        window
    };
    let press = |window: &WindowHandle<Form>, key: &'static str| {
        on(window, deadline, move |_, cx| cx.headless_key(key)).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
        // (The key is on the looper's queue: this comes after it.)
        on(window, deadline, |_, _| ());
    };
    let told = |window: &WindowHandle<Form>| on(window, deadline, |_, cx| cx.input_method_told());
    let copied = || {
        let (tx, rx) = mpsc::channel();
        clipboard::paste_item(move |item| tx.send(item).unwrap());
        rx.recv_timeout(crate::lint::DRAWN_GUARD).unwrap()
    };

    let marked = |text: &str| Some(ClipboardItem::new_string(text.into()).and_data("x-kde-passwordManagerHint", &b"secret"[..]));
    let text_of = |window: &WindowHandle<Form>| on(window, deadline, |form, cx| form.field.read(cx).text().to_owned());
    let mut wrong = Vec::new();
    let mut check = |what: &str, right: bool| {
        if !right {
            wrong.push(what.to_owned());
        }
    };

    let plain = open(false);
    press(&plain, "ctrl-a");
    press(&plain, "ctrl-c");
    check("an ordinary field's text isn't offered to the input method", told(&plain) == (Some(TextPurpose::Normal), Some(SECRET.to_owned())));
    check("an ordinary field's text isn't copied as it was", copied() == Some(ClipboardItem::new_string(SECRET.into())));
    // (Asked in the same turn as it is hidden, before anything is drawn.)
    let hidden = on(&plain, deadline, |form, cx| {
        form.field.update(cx, |f, cx| f.set_password(true, cx));
        cx.input_method_told().1
    });
    check("the input method keeps what was shown", hidden.is_none());
    plain.close();

    let private = crate::open_window(crate::WindowOptions::new("Vault", 240., 80.), |cx| {
        let field = text_field(cx, |f| f.name("Name").private_input());
        cx.subscribe(&field, |v: &mut Form, event: &TextFieldEvent, _| {
            if matches!(event, TextFieldEvent::Typed(_)) {
                v.changes += 1;
            }
        });
        Form { field, changes: 0 }
    });
    on(&private, deadline, |form, cx| form.field.focus(cx));
    on(&private, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Insert(SECRET.into())));
    on(&private, deadline, |_, cx| cx.headless_text_input(TextInputEvent::ReplaceSurrounding { before: SECRET.len(), after: 0, text: CUT.into() }));
    for key in ["ctrl-a", "ctrl-c", "ctrl-x", "ctrl-z"] {
        press(&private, key);
    }
    check("a private name appeared on the clipboard", copied() == Some(ClipboardItem::new_string(SECRET.into())));
    check("a private name was cut or undone", text_of(&private) == CUT);
    check("typed private text escaped the field", on(&private, deadline, |v, cx| v.changes == 0 && !v.field.read(cx).can_undo()));
    check("a private name reached the input method", told(&private) == (Some(TextPurpose::Password), None));
    const MULTILINE: &str = "\nentry\r\nsecond line  \n";
    on(&private, deadline, |form, cx| {
        form.field.update(cx, |f, cx| {
            f.clear_secret(cx);
            f.set_password(true, cx);
            f.insert(MULTILINE, cx);
        });
    });
    check("a masked private paste lost line endings", text_of(&private) == MULTILINE);
    private.close();

    let field = open(true);
    let secret = (Some(TextPurpose::Password), None);
    check("a hidden secret is offered to the input method", told(&field) == secret);
    on(&field, deadline, |form, cx| form.field.update(cx, |f, cx| f.set_password(false, cx)));
    press(&field, "ctrl-a");
    check("a shown secret is offered to the input method", told(&field) == secret);
    // With no thread to be had, what was copied before stays.
    crate::copy::NO_THREADS.store(true, Ordering::Relaxed);
    for key in ["ctrl-c", "ctrl-x"] {
        press(&field, key);
        check(&format!("{key} puts a secret on the clipboard that nothing will take off"), copied() == Some(ClipboardItem::new_string(SECRET.into())));
    }
    check("a secret that couldn't be cut is gone from the field", text_of(&field) == SECRET);
    crate::copy::NO_THREADS.store(false, Ordering::Relaxed);
    // ⌘X twice before the display has answered: the text selected goes
    // once, and what comes to stand there after it stays.
    on(&field, deadline, |form, cx| {
        form.field.update(cx, |f, cx| {
            f.set_text("abab", cx);
            f.set_selection(0..2, cx);
            f.cut(cx);
            f.cut(cx);
        });
    });
    check("a cut secret isn't on the clipboard", copied() == marked("ab"));
    check("a second ⌘X takes text that wasn't selected", text_of(&field) == "ab");
    // Nobody answers for the settings yet: it would stay the default 90
    // seconds, so it is there to look at.
    on(&field, deadline, |form, cx| form.field.update(cx, |f, cx| f.set_text(SECRET, cx)));
    press(&field, "ctrl-a");
    press(&field, "ctrl-c");
    check("a copied secret isn't marked as one", copied() == marked(SECRET));
    // A second is the time chosen now, said once the secret cut has
    // been seen on the clipboard.
    let (seen, wait) = mpsc::channel::<()>();
    let listener = std::os::unix::net::UnixListener::bind(olo_protocol::socket_path().unwrap()).unwrap();
    std::thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
                let _ = wait.recv();
                let mut settings = Settings::default();
                settings.security.passwords.clear_seconds = 1;
                let reply = if matches!(serde_json::from_str(&line), Ok(Request::GetSettings)) { Reply::Settings { settings } } else { Reply::Ok };
                let _ = writeln!(reader.get_mut(), "{}", serde_json::to_string(&reply).unwrap());
                line.clear();
            }
        }
    });
    on(&field, deadline, |form, cx| form.field.update(cx, |f, cx| f.set_text(CUT, cx)));
    press(&field, "ctrl-a");
    press(&field, "ctrl-x");
    // (Asked first: the field hears that the clipboard has it before the
    // clipboard answers this.)
    check("a cut secret isn't on the clipboard, marked as one", copied() == marked(CUT));
    check("the text cut is still in the field", text_of(&field).is_empty());
    assert!(wrong.is_empty(), "{wrong:#?}");
    drop(seen);
    while copied().is_some() {
        assert!(Instant::now() < deadline, "the secret is still on the clipboard");
        std::thread::sleep(Duration::from_millis(20));
    }
    field.close();
}

#[test]
fn typing_over_a_selection_undoes_the_whole_word() {
    let _lint = crate::lint::Lint::new();
    let deadline = Instant::now() + crate::lint::DRAWN_GUARD;
    let window = crate::open_window(crate::WindowOptions::new("Find", 240.0, 80.0), |cx| Form { field: text_field(cx, |f| f.with_text("blue")), changes: 0 });
    on(&window, deadline, |form, cx| {
        form.field.focus(cx);
        form.field.update(cx, |f, cx| f.select_all_text(cx));
    });
    let type_word = |word: &'static str| {
        on(&window, deadline, move |_, cx| {
            for c in word.chars() {
                cx.headless_text_input(TextInputEvent::Insert(c.to_string()));
            }
        });
    };
    let step = |key: &'static str| {
        on(&window, deadline, move |_, cx| cx.headless_key(key)).recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        on(&window, deadline, |form, cx| {
            let f = form.field.read(cx);
            (f.text().to_owned(), f.selection())
        })
    };

    type_word("violet");
    assert_eq!(step("ctrl-z"), ("blue".into(), 0..4));
    assert_eq!(step("ctrl-shift-z"), ("violet".into(), 6..6));
    step("ctrl-z");

    // Paste and an app's own edit each take one step, even for one letter.
    for paste in [true, false] {
        on(&window, deadline, move |form, cx| form.field.update(cx, |f, cx| if paste { f.insert("v", cx) } else { f.replace_all("v", cx) }));
        type_word("iolet");
        assert_eq!(step("ctrl-z"), ("v".into(), 1..1));
        assert_eq!(step("ctrl-z"), ("blue".into(), 0..4));
    }

    // A replacement starts a new step even where the previous typing ended.
    on(&window, deadline, |form, cx| form.field.update(cx, |f, cx| f.set_selection(0..0, cx)));
    type_word("x");
    on(&window, deadline, |form, cx| form.field.update(cx, |f, cx| f.set_selection(1..5, cx)));
    type_word("紫苑");
    assert_eq!(step("ctrl-z"), ("xblue".into(), 1..5));
    assert_eq!(step("ctrl-z"), ("blue".into(), 0..0));
    window.close();
}

/// Undo cancels a composition and leaves earlier edits in place.
/// Redo waits until it ends. What the input method commits is an undo
/// step of its own, ended with an Unmark or put in without one,
/// whatever was typed just before or after it. In a single-line
/// field what it commits stays on one line. Before, Undo during a
/// composition left the range it marked pointing into the text it
/// brought back, for the next Mark to replace; a letter committed
/// joined the letters typed beside it; and a committed line break
/// went into a field of one line.
#[test]
fn undo_cancels_a_composition_and_takes_what_it_commits_back_alone() {
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let deadline = Instant::now() + HANG_GUARD;
    let _lint = crate::lint::Lint::new();
    let field = || {
        let window = crate::open_window(crate::WindowOptions::new("Field", 240.0, 80.0), |cx| Form { field: text_field(cx, |f| f), changes: 0 });
        on(&window, deadline, |form, cx| form.field.focus(cx));
        window
    };
    let input = |window: &WindowHandle<Form>, event: TextInputEvent| on(window, deadline, move |_, cx| cx.headless_text_input(event));
    let undo = |window: &WindowHandle<Form>| on(window, deadline, |form, cx| form.field.update(cx, |f, cx| f.undo_step(cx)));
    let state = |window: &WindowHandle<Form>| {
        on(window, deadline, |form, cx| {
            let f = form.field.read(cx);
            (f.text().to_owned(), f.marked.clone(), f.can_undo(), f.can_redo())
        })
    };
    let window = field();
    input(&window, TextInputEvent::Insert("x".into()));
    input(&window, TextInputEvent::Mark("に".into()));
    on(&window, deadline, |form, cx| form.field.update(cx, |f, cx| f.redo_step(cx)));
    assert_eq!(state(&window), ("xに".to_owned(), Some(1..4), true, false), "Undo must be available while composing");
    undo(&window);
    assert_eq!(state(&window), ("x".to_owned(), None, true, false), "Undo left the composition or removed the preceding letter");
    input(&window, TextInputEvent::Mark("にほ".into()));
    input(&window, TextInputEvent::Unmark);
    assert_eq!(state(&window), ("xにほ".to_owned(), None, true, false));
    undo(&window);
    assert_eq!(state(&window).0, "x");
    undo(&window);
    assert_eq!(state(&window).0, "");
    window.close();
    for unmarked in [true, false] {
        let window = field();
        input(&window, TextInputEvent::Insert("x".into()));
        input(&window, TextInputEvent::Mark("日".into()));
        input(&window, if unmarked { TextInputEvent::Unmark } else { TextInputEvent::Insert("日".into()) });
        input(&window, TextInputEvent::Insert("!".into()));
        let mut steps = vec![state(&window).0];
        for _ in 0..3 {
            undo(&window);
            steps.push(state(&window).0);
        }
        assert_eq!(steps, ["x日!", "x日", "x", ""], "unmarked: {unmarked}");
        input(&window, TextInputEvent::Insert("a\nb".into()));
        input(&window, TextInputEvent::ReplaceSurrounding { before: 0, after: 0, text: "\r\nc".into() });
        assert_eq!(state(&window).0, "a b c", "unmarked: {unmarked}");
        window.close();
    }
}

/// What an input method composes over a selection goes in as one
/// step, ended with an Unmark or put in without one: Undo brings back
/// the words the selection held, selected, not a text with them gone,
/// and a letter typed after it is a step of its own. A composition
/// taken away leaves the field as it was, its selection kept.
#[test]
fn what_an_input_method_composes_over_a_selection_undoes_in_one_step() {
    const HANG_GUARD: Duration = Duration::from_secs(75);
    let deadline = Instant::now() + HANG_GUARD;
    let _lint = crate::lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Field", 240.0, 80.0), |cx| {
        let field = text_field(cx, |f| f.with_text("one two"));
        Form { field, changes: 0 }
    });
    let shown = |window: &WindowHandle<Form>| {
        on(window, deadline, |form, cx| {
            let f = form.field.read(cx);
            (f.text().to_owned(), f.selection())
        })
    };
    let input = |window: &WindowHandle<Form>, event: TextInputEvent| on(window, deadline, move |_, cx| cx.headless_text_input(event));
    let undo = |window: &WindowHandle<Form>| on(window, deadline, |form, cx| form.field.update(cx, |f, cx| f.undo_step(cx)));
    let two_selected = |window: &WindowHandle<Form>| {
        on(window, deadline, |form, cx| {
            form.field.focus(cx);
            form.field.update(cx, |f, cx| {
                f.set_text("one two", cx);
                f.set_selection(4..7, cx);
            });
        });
    };
    for cut in [true, false] {
        two_selected(&window);
        input(&window, TextInputEvent::Mark("に".into()));
        on(&window, deadline, move |form, cx| {
            form.field.update(cx, |f, cx| if cut { f.cut(cx) } else { f.insert("three", cx) });
        });
        let expected = if cut { "one " } else { "one three" };
        assert_eq!(shown(&window).0, expected, "cut {cut}");
        undo(&window);
        assert_eq!(shown(&window), ("one two".to_owned(), 4..7), "cut {cut}");
    }
    two_selected(&window);
    input(&window, TextInputEvent::Mark("日本".into()));
    on(&window, deadline, |form, cx| {
        form.field.update(cx, |f, cx| {
            f.select_all_text(cx);
            f.insert("three", cx);
        });
    });
    assert_eq!(shown(&window), ("three".to_owned(), 5..5));
    undo(&window);
    assert_eq!(shown(&window), ("one two".to_owned(), 0..7));
    for unmarked in [true, false] {
        two_selected(&window);
        input(&window, TextInputEvent::Mark("に".into()));
        input(&window, TextInputEvent::Mark("日本".into()));
        input(&window, if unmarked { TextInputEvent::Unmark } else { TextInputEvent::Insert("日本".into()) });
        assert_eq!(shown(&window), ("one 日本".to_owned(), 10..10), "unmarked: {unmarked}");
        input(&window, TextInputEvent::Insert("!".into()));
        assert_eq!(shown(&window).0, "one 日本!", "unmarked: {unmarked}");
        undo(&window);
        assert_eq!(shown(&window).0, "one 日本", "unmarked: {unmarked}");
        undo(&window);
        assert_eq!(shown(&window), ("one two".to_owned(), 4..7), "unmarked: {unmarked}");
    }
    for password in [false, true] {
        on(&window, deadline, move |form, cx| form.field.update(cx, |f, cx| f.set_password(password, cx)));
        for taken_away in [TextInputEvent::Mark(String::new()), TextInputEvent::DeleteMarked] {
            two_selected(&window);
            input(&window, TextInputEvent::Mark("に".into()));
            input(&window, TextInputEvent::Mark("日本".into()));
            input(&window, taken_away);
            assert_eq!(shown(&window), ("one two".to_owned(), 4..7), "password field: {password}");
        }
    }
    window.close();
}

#[test]
fn multiline_highlighting_follows_input_and_excludes_composition() {
    use std::{
        rc::Rc,
        sync::{Arc, Mutex},
    };
    let _lint = crate::lint::Lint::new();
    let seen = Arc::new(Mutex::new(String::new()));
    let observed = seen.clone();
    let window = crate::open_window(crate::WindowOptions::new("Query", 220., 100.), move |cx| {
        let field = text_field(cx, |f| f.multiline(false).with_text("SELECT '東京'\n"));
        field.update(cx, |f, cx| {
            f.set_colors(
                Some(Rc::new(move |text, p| {
                    *observed.lock().unwrap() = text.to_owned();
                    vec![(0..6, crate::style::c(p.navigation_base))]
                })),
                cx,
            )
        });
        field.focus(cx);
        Form { field, changes: 0 }
    });
    let deadline = Instant::now() + crate::lint::DRAWN_GUARD;
    crate::lint::settle(&window);
    assert_eq!(*seen.lock().unwrap(), "SELECT '東京'\n");
    on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Mark("仮".into())));
    assert_eq!(*seen.lock().unwrap(), "SELECT '東京'\n");
    on(&window, deadline, |_, cx| cx.headless_text_input(TextInputEvent::Insert("FROM towns".into())));
    assert_eq!(*seen.lock().unwrap(), "SELECT '東京'\nFROM towns");
    window.close();
}

struct Editor {
    field: Child<TextField>,
    open: bool,
}

impl View for Editor {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        use olo_interface::IntoElement as _;
        if self.open { crate::widgets::TextControl::new(cx, &self.field).into_element() } else { olo_interface::div().into_element() }
    }
}

#[test]
fn a_background_window_hides_the_fields_ring_and_caret_without_moving_the_insertion_point() {
    use crate::{lint, review, style};

    let _lint = lint::Lint::new();
    for multiline in [false, true] {
        let window = crate::open_window(crate::WindowOptions::new("Editor", 180., 56.), move |cx| {
            let field = text_field(cx, |f| {
                let f = f.name("Name").with_text("abc");
                if multiline { f.multiline(false) } else { f }
            });
            Editor { field, open: true }
        });
        window.update(|editor, cx| {
            editor.field.focus(cx);
            editor.field.update(cx, |field, cx| field.set_selection(1..1, cx));
        });
        for active in [true, false, true] {
            set_active(&window, active);
            let (focus, selection, ring, caret) = lint::drawn(&window, |cx| {
                let (focus, selection) = cx.update_main_view(|editor: &mut Editor, cx| (editor.field.is_focused(cx), editor.field.read(cx).selection())).unwrap();
                let p = crate::theme::palette();
                let fills = review::drawn_fills(cx);
                let color = |c| {
                    let c = style::c(c);
                    [c.h, c.s, c.l, c.a]
                };
                let ring = fills.iter().any(|f| f.color == color(p.keyboard_navigation) && f.rect.width() > 90.);
                let caret = fills.iter().any(|f| f.color == color(p.navigation_base) && f.rect.height() > 5. && f.rect.left() > 4. && f.rect.right() < 90.);
                (focus, selection, ring, caret)
            });
            assert!(focus);
            assert_eq!(selection, 1..1);
            assert_eq!((ring, caret), (active, active), "active {active}, multiline {multiline}");
        }
        window.close();
    }
}

#[test]
fn closing_a_form_gives_up_text_focus_before_the_next_keystroke() {
    use crate::lint;
    let _lint = lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Editor", 180., 56.), |cx| Editor { field: text_field(cx, |f| f.name("Name").with_text("abc")), open: true });
    let status = || {
        lint::drawn(&window, |cx| {
            cx.update_main_view(|editor: &mut Editor, cx| {
                let field = editor.field.read(cx);
                (editor.field.is_focused(cx), field.is_focused(), field.text().to_owned())
            })
            .unwrap()
        })
    };
    window.update(|editor, cx| editor.field.focus(cx));
    lint::drawn(&window, |cx| cx.headless_key("x->x")).recv_timeout(lint::DRAWN_GUARD).unwrap();
    assert_eq!(status(), (true, true, "abcx".to_owned()));
    window.update(|editor, cx| {
        editor.open = false;
        cx.invalidate();
    });
    let closed = status();
    lint::drawn(&window, |cx| cx.headless_key("y->y")).recv_timeout(lint::DRAWN_GUARD).unwrap();
    window.update(|editor, cx| {
        editor.open = true;
        cx.invalidate();
    });
    let returned = status();
    window.close();
    assert_eq!(returned, (false, false, "abcx".to_owned()));
    assert_eq!(closed, (false, false, "abcx".to_owned()));
}
