use super::*;

#[test]
fn localized_tab_and_scroll_buttons_keep_their_targets() {
    use crate::{
        lint::{DRAWN_GUARD, Lint, drawn},
        widgets::ScrollView,
    };
    use olo_interface::{Cx, ParentElement as _, ScrollHandle, View, div};
    struct Page(std::sync::mpsc::Sender<StripAction>, ScrollHandle);
    impl View for Page {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let send = self.0.clone();
            let tab = StripTab { label: "Save".into(), group: Some(0), children_count: 2, ..Default::default() };
            let strip = TabStrip::new("tabs", vec![tab], 0).side().groups(vec![StripGroup { name: "File".into(), color: black() }]).on_action(move |action, _| send.send(*action).unwrap());
            div().size_full().flex().child(div().w(px(240.)).child(strip)).child(div().flex_1().min_w_0().child(ScrollView::new(&self.1).horizontal(true).child(div().w(px(800.)).h(px(600.)))))
        }
    }
    crate::test_language::in_language("de", || {
        let _lint = Lint::new();
        for (lang, new, close, down, right, bar, group, tree, edge) in [
            ("de", "Neuer Tab", "Save schließen", "Nach unten scrollen", "Nach rechts scrollen", "Bildlaufleiste", "Gruppe File", "Untergeordnete Tabs von Save (2)", "Tabbreite"),
            (
                "es",
                "Nueva pestaña",
                "Cerrar Save",
                "Desplazarse hacia abajo",
                "Desplazarse a la derecha",
                "Barra de desplazamiento",
                "Grupo File",
                "Pestañas secundarias de Save (2)",
                "Ancho de las pestañas",
            ),
        ] {
            crate::words::set(lang);
            let (tx, rx) = std::sync::mpsc::channel();
            let window = crate::open_window(crate::WindowOptions::new("Tabs", 600., 300.), move |_| Page(tx, ScrollHandle::new()));
            let controls = || drawn(&window, |cx| crate::agent::tree(cx).nodes);
            let nodes = controls();
            let hit = |name: &str| nodes.iter().find(|n| n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("missing {name} in {lang}"));
            let click = |name: &str| {
                let n = hit(name);
                let at = point(px(n.x + n.width / 2.), px(n.y + n.height / 2.));
                drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(DRAWN_GUARD).unwrap();
            };
            click(new);
            assert_eq!(rx.recv_timeout(DRAWN_GUARD).unwrap(), StripAction::New);
            click(close);
            assert_eq!(rx.recv_timeout(DRAWN_GUARD).unwrap(), StripAction::Close(0));
            assert!(hit(group).clickable && hit(tree).clickable);
            assert_eq!(hit(edge).role, "Splitter");
            let tab = nodes.iter().find(|n| n.role == "Tab").unwrap().name.as_deref().unwrap();
            assert!(tab.starts_with("Save, ") && tab.contains("File") && !tab.contains("child tabs"), "{tab}");
            click(down);
            click(right);
            let bars: Vec<_> = controls().into_iter().filter(|n| n.role == "ScrollBar").collect();
            assert_eq!(bars.len(), 2);
            assert!(bars.iter().all(|n| n.name.as_deref() == Some(bar) && n.value.as_deref().unwrap().parse::<f32>().unwrap() > 0.0));
            window.close();
        }
    });
}

#[test]
fn a_narrow_strip_keeps_the_active_name_and_close_inside_its_tab() {
    use olo_interface::{Cx, View};

    struct Row;
    impl View for Row {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let tabs = (1..=14).map(|i| StripTab { label: format!("Run {i:02}").into(), ..Default::default() }).collect();
            TabStrip::new("busy", tabs, 13).with_overflow().into_element()
        }
    }

    let _lint = crate::lint::Lint::new();
    let w = crate::open_window(crate::WindowOptions::new("Busy", 406., STRIP_HEIGHT), |_| Row);
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        crate::lint::drawn(&w, move |cx| cx.set_headless_scale(scale));
        crate::lint::until_drawn(&w, "busy strip scale", move |_, cx| cx.scale_factor() == scale);
        let nodes = crate::lint::nodes(&w);
        let active = nodes.iter().find(|n| n.role == "Tab" && n.selected == Some(true)).unwrap();
        let label = crate::tr!("Close {}", "Run 14");
        let close = nodes.iter().find(|n| n.name.as_deref() == Some(label.as_str())).unwrap();
        assert!(close.x >= active.x && close.x + close.width <= active.x + active.width, "{scale}× {active:?} {close:?}");
        let text = crate::lint::drawn(&w, crate::review::drawn_text);
        assert!(text.iter().any(|t| t.label == "Run 14"), "{scale}× active tab has no title");
        let more = nodes.iter().find(|n| n.name.as_deref() == Some(crate::words::tr("All Tabs")) && n.clickable).unwrap();
        let plus = nodes.iter().find(|n| n.name.as_deref() == Some(crate::words::tr("New Tab")) && n.clickable).unwrap();
        assert!(more.x >= plus.x + plus.width && more.x + more.width <= 406., "{scale}× {plus:?} {more:?}");
        assert_eq!((more.width, more.height), (plus.width, plus.height));
    }
    w.close();
}

#[test]
fn overflow_preserves_indices_and_only_affects_flat_rows_that_opt_in() {
    let make = |active| TabStrip::new("tabs", (1..=14).map(|i| StripTab { label: format!("Run {i:02}").into(), ..Default::default() }).collect(), active);
    let grouped = StripGroup { name: "Build".into(), color: black() };
    assert_eq!(make(13).page(406., 2.), (0..14, true));
    assert_eq!(make(13).with_overflow().groups(vec![grouped]).page(406., 2.), (0..14, true));
    assert_eq!(make(13).with_overflow().side().page(406., 2.), (0..14, true));
    let strip = make(13).with_overflow();
    assert_eq!(strip.page(406., 2.), (12..14, true));
    assert_eq!(strip.page(200., 2.), (13..14, false));
    assert_eq!(strip.page(100., 2.), (13..13, false));
    assert_eq!(strip.page(2200., 2.), (0..14, true));
    let menu = strip.all_tabs(true);
    for (i, tab) in strip.tabs.iter().enumerate() {
        let item = menu.find_action(&i.to_string()).unwrap();
        assert_eq!(item.label, tab.label);
        assert_eq!(item.checked, i == 13);
    }
    assert!(menu.find_action("new").is_some());
    let mut frame = make(6).no_new_tab().with_overflow();
    for width in 1..2200 {
        let (range, plus) = frame.page(width as f32, 3.);
        assert!(!plus);
        assert!(range.is_empty() || range.contains(&6));
    }
    frame.tabs[0].label = "An unusually long title from the first terminal...".into();
    frame.tabs[4].label = frame.tabs[0].label.clone();
    assert_eq!(frame.all_tabs(false).find_action("4").unwrap().label, frame.tabs[0].label);
}

#[test]
fn a_crowded_strip_targets_the_original_tab_when_clicking_or_dragging() {
    use crate::lint::{DRAWN_GUARD, Lint, drawn};
    use olo_interface::{Cx, View};

    struct Row(std::sync::mpsc::Sender<StripAction>);
    impl View for Row {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let send = self.0.clone();
            let tabs = (1..=14).map(|i| StripTab { label: format!("Run {i:02}").into(), ..Default::default() }).collect();
            TabStrip::new("busy", tabs, 13).with_overflow().on_action(move |action, _| send.send(*action).unwrap()).into_element()
        }
    }

    let _lint = Lint::new();
    let (send, receive) = std::sync::mpsc::channel();
    let w = crate::open_window(crate::WindowOptions::new("Busy", 406., STRIP_HEIGHT), move |_| Row(send));
    let nodes = drawn(&w, |cx| crate::agent::tree(cx).nodes);
    let at = |name: &str, part: f32| {
        let hit = nodes.iter().find(|n| n.name.as_deref() == Some(name)).unwrap();
        point(px(hit.x + hit.width * part), px(hit.y + hit.height / 2.))
    };
    assert_eq!(nodes.iter().filter(|n| n.role == "Tab").count(), 2);
    let button = |at, which, down| drawn(&w, move |cx| cx.headless_button(at, which, down)).recv_timeout(DRAWN_GUARD).unwrap();
    let close = crate::tr!("Close {}", "Run 14");
    for (name, which, expected) in
        [("Run 13", MouseButton::Left, StripAction::Select(12)), (close.as_str(), MouseButton::Left, StripAction::Close(13)), ("Run 13", MouseButton::Middle, StripAction::Close(12))]
    {
        button(at(name, 0.5), which, true);
        button(at(name, 0.5), which, false);
        drawn(&w, |_| ());
        assert_eq!(receive.try_recv().unwrap(), expected);
    }
    let end = at("Run 13", 0.25);
    button(at("Run 14", 0.5), MouseButton::Left, true);
    drawn(&w, move |cx| cx.headless_move(end, Some(MouseButton::Left), Default::default())).recv_timeout(DRAWN_GUARD).unwrap();
    button(end, MouseButton::Left, false);
    drawn(&w, |_| ());
    assert_eq!(receive.try_recv().unwrap(), StripAction::Move { from: 13, to: 12, group: None });
    assert!(receive.try_recv().is_err());
    w.close();
}

#[test]
fn tab_icons_track_the_painted_title_at_each_vertical_offset() {
    use olo_interface::{Cx, ParentElement as _, View, div};
    struct Strips;
    impl View for Strips {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let icon = |name: String| -> PaintFn { Rc::new(move |g, b| g.agent(agent::Node::label(name.clone(), b))) };
            let mut rows = div().flex().flex_col();
            for i in 0..4 {
                let tab = |name: &str| StripTab { label: format!("{name} {i}").into(), icon: Some(icon(format!("{name} mark {i}"))), ..Default::default() };
                let strip = TabStrip::new(format!("strip-{i}"), vec![tab("Project"), tab("Shell")], 1).extra_icons(0, vec![icon(format!("Second mark {i}"))], 0);
                rows = rows.child(div().w_full().h(px(STRIP_HEIGHT)).child(strip)).child(div().h(px(1.)));
            }
            rows
        }
    }
    let _lint = crate::lint::Lint::new();
    let w = crate::open_window(crate::WindowOptions::new("Strips", 640., 210.), |_| Strips);
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        crate::lint::drawn(&w, move |cx| cx.set_headless_scale(scale));
        crate::lint::until_drawn(&w, "tab strip scale", move |_, cx| cx.scale_factor() == scale);
        let text = crate::lint::drawn(&w, crate::review::drawn_text);
        let nodes = crate::lint::nodes(&w);
        for i in 0..4 {
            for (label, mark) in [("Project", "Project"), ("Project", "Second"), ("Shell", "Shell")] {
                let title = text.iter().find(|t| t.label == format!("{label} {i}")).unwrap();
                let name = format!("{mark} mark {i}");
                let icon = nodes.iter().find(|n| n.name.as_deref() == Some(name.as_str())).unwrap();
                let distance = (icon.y + icon.height / 2. - title.middle).abs() * scale;
                assert!(distance <= 0.501, "{scale}× {name} is {distance} pixels off center");
            }
        }
    }
    w.close();
}

#[test]
fn a_side_strip_reviews_its_rows_separately_from_the_sidebar() {
    use olo_interface::{Cx, ParentElement as _, View, div};
    use olo_kit_base::layout_review::{Parts, Pos2, Rect, review};

    struct Side;
    impl View for Side {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let strip = TabStrip::new("tabs", vec![StripTab { label: "Studio".into(), ..Default::default() }], 0).side();
            div().flex().size_full().child(div().w(px(80.)).flex_shrink_0()).child(div().flex_1().child(strip))
        }
    }

    let _lint = crate::lint::Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Tabs", 320., 160.), |_| Side);
    let parts = crate::lint::drawn(&window, crate::review::drawn_parts);
    let nodes = crate::lint::nodes(&window);
    window.close();
    let title = crate::words::tr("New Tab");
    let label = parts.texts.iter().find(|t| t.label == title).unwrap();
    let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(title)).unwrap();
    assert!(button.x < label.rect.left() && (button.x + button.width - label.rect.right()).abs() <= 1.);
    // Place the same count two points low beside New Tab, first in
    // the sidebar and then in the strip's own icon column.
    let near = |left| {
        let mut count = label.clone();
        count.label = "6".into();
        count.left = left;
        count.baseline += 2.;
        count.middle += 2.;
        count.rect = Rect::from_min_size(Pos2 { x: left, y: label.rect.top() + 2. }, 8., label.rect.height());
        let sample = Parts { texts: vec![count, label.clone()], grids: parts.grids.clone(), ..Default::default() };
        review(&sample, 320., 160., 1.).iter().any(|f| f.kind == "near-level")
    };
    assert!(!near(52.));
    assert!(near(label.left - 20.));
}

#[test]
fn filling_tabs_shares_free_space_without_moving_the_close_or_new_tab_offscreen() {
    let fit = |room, fill| tab_widths(&[100., 140., 180.], room, 80., fill, f32::INFINITY);
    assert_eq!(fit(545., false), [100., 140., 180.]);
    assert_eq!(fit(545., true), [142., 182., 220.]);
    assert_eq!(fit(219., true), fit(219., false));
    assert_eq!(tab_widths(&[100., 140.], 320., 80., true, 160.), [160., 160.]);
    assert!(tab_widths(&[], 320., 80., true, 160.).is_empty());
}

#[test]
fn tab_icons_reserve_the_title_and_count_every_omission() {
    assert_eq!(fit_icons(20. + 3. * ICON_STEP, 3, 0, 18.), (3, 0));
    assert_eq!(fit_icons(38. + 2. * ICON_STEP, 3, 1, 18.), (2, 2));
    assert_eq!(fit_icons(38. + ICON_STEP, 3, 0, 18.), (1, 2));
    assert_eq!(fit_icons(20., 3, 4, 18.), (0, 7));
    assert_eq!(fit_icons(0., 0, 5, 18.), (0, 5));
}

#[test]
fn tabs_take_what_their_titles_need_and_the_widest_give_way() {
    // Room for all: each as it needs.
    assert_eq!(fit_widths(&[200.0, 140.0, 140.0], 600.0, 140.0), vec![200.0, 140.0, 140.0]);
    // Up to the grid, so a title isn't a fraction too wide for its tab.
    assert_eq!(fit_widths(&[238.06, 158.18], 600.0, 140.0), vec![240.0, 160.0]);
    // Not: the widest cut back, the others as they were.
    assert_eq!(fit_widths(&[300.0, 140.0, 140.0], 500.0, 140.0), vec![220.0, 140.0, 140.0]);
    assert_eq!(fit_widths(&[300.0, 260.0, 140.0], 600.0, 140.0), vec![230.0, 230.0, 140.0]);
    // They fit, but not each rounded up to the grid: the widest down.
    assert_eq!(fit_widths(&[226.388, 201.164, 189.008, 199.796], 818.0, 120.0), vec![226.0, 202.0, 190.0, 200.0]);
    // One under the cap keeps what its name needs, up to the grid.
    assert_eq!(fit_widths(&[37.3, 120.0, 120.0], 250.0, 40.0), vec![38.0, 106.0, 106.0]);
    // Not even at the narrowest: all alike.
    assert_eq!(fit_widths(&[300.0, 140.0, 140.0], 300.0, 140.0), vec![100.0, 100.0, 100.0]);
}

#[test]
fn a_tab_dropped_among_a_groups_joins_it() {
    let g = [None, Some(0), Some(0), None];
    // Tab 3 put between tabs 1 and 2: in group 0.
    assert_eq!(dropped_into(&g, 3, 2, true), Some(0));
    // Tab 1 dragged past the group's end, over the tab after: out.
    assert_eq!(dropped_into(&g, 1, 3, false), None);
}

/// The chosen tab of a group, tinted: in every terminal's colours and
/// every group colour, light and dark, it stands off the terminal's
/// ground and its title reads; a tab in no group, or the option off,
/// keeps the terminal's colours.
#[test]
fn a_tinted_chosen_tab_stands_out_and_reads() {
    let theme = theme::palette().theme.clone();
    for mode in [olo_theme::ThemeMode::Light, olo_theme::ThemeMode::Dark] {
        let groups: Vec<StripGroup> = olo_theme::looks::palette(&theme, mode).group_colors().iter().map(|g| StripGroup { name: g.name.into(), color: style::c(g.fill) }).collect();
        for term in olo_theme::looks::terminals(&theme, mode) {
            let (ground, text) = (style::c(term.background), style::c(term.foreground));
            for g in 0..groups.len() {
                let tabs = vec![StripTab { group: Some(g), ..Default::default() }, StripTab::default()];
                let strip = TabStrip::new("t", tabs, 0).groups(groups.clone()).content(ground, text);
                let plain = strip.chosen_folder(Folder::of(strip.content), 0);
                assert_eq!((plain.front, plain.front_ink), (ground, text), "off: the terminal's colours");
                let strip = strip.tint_chosen(true);
                let c = strip.chosen_folder(Folder::of(strip.content), 0);
                assert!(contrast(c.front, ground) >= TINT_OFF, "{} {}: the tab is hardly off the ground ({:.2})", term.id, groups[g].name, contrast(c.front, ground));
                assert!(contrast(c.front_ink, c.front) >= 4.5, "{} {}: its title doesn't read ({:.2})", term.id, groups[g].name, contrast(c.front_ink, c.front));
                assert_eq!(strip.chosen_folder(Folder::of(strip.content), 1).front, ground, "no group: the terminal's colours");
            }
        }
    }
}

// Apply the default 3,600 K gains used in app_server's night::white_point.
fn at_night(ink: Hsla, fill: Hsla) -> f32 {
    let seen = |color| {
        let [r, g, b, a] = opaque(color);
        [r, (g as f32 * 0.769).round() as u8, (b as f32 * 0.585).round() as u8, a]
    };
    olo_theme::contrast(seen(ink), seen(fill))
}

#[test]
fn a_custom_tab_has_readable_ink_with_or_without_a_tint() {
    let grey = |v| style::c([v, v, v, 255]);
    let tabs = vec![StripTab { group: Some(0), ..Default::default() }];
    let strip = TabStrip::new("t", tabs, 0).groups(vec![StripGroup { name: "Garden".into(), color: grey(171) }]).content(grey(96), grey(226)).tint_chosen(true);
    let tab = strip.chosen_folder(Folder::of(strip.content), 0);
    assert!(contrast(tab.front_ink, tab.front) >= 4.5);

    let blue = style::c([35, 69, 103, 255]);
    let dark = style::c([19, 26, 38, 255]);
    let light = style::c([229, 230, 235, 255]);
    // This custom color clears 4.5 on the blue by a small margin.
    let custom = style::c([172, 175, 179, 255]);
    for (fill, ink) in [(blue, dark), (white(), light), (blue, blue), (white(), dark), (blue, custom)] {
        let strip = TabStrip::new("tabs", vec![StripTab::default()], 0).content(fill, ink);
        let tab = strip.chosen_folder(Folder::of(strip.content), 0);
        assert_eq!(tab.front, fill);
        assert!(contrast(tab.front_ink, tab.front) >= 4.5, "{ink:?} on {fill:?}");
        if contrast(ink, fill) >= 4.5 {
            assert_eq!(tab.front_ink, ink);
        } else {
            assert!(at_night(tab.front_ink, fill) >= 4.5, "{ink:?} on {fill:?} under Night Light");
        }
    }
}

#[test]
fn close_stays_visible_on_a_terminal_background() {
    use crate::lint::{DRAWN_GUARD, Lint, drawn};
    use olo_interface::{Cx, View};

    struct Tabs {
        side: bool,
        fill: Hsla,
        ink: Hsla,
    }

    impl View for Tabs {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            let tab = StripTab { label: "Proofs".into(), ..Default::default() };
            let strip = TabStrip::new("tabs", vec![tab], 0).content(self.fill, self.ink);
            let strip = if self.side { strip.side() } else { strip };
            strip.into_element()
        }
    }

    let _lint = Lint::new();
    let dark = style::c([19, 26, 38, 255]);
    let blue = style::c([35, 69, 103, 255]);
    let gray = style::c([112, 112, 112, 255]);
    for (side, fill, ink) in [(false, blue, dark), (true, blue, blue), (false, white(), gray), (true, style::c(theme::palette().failure), dark)] {
        let window = crate::open_window(crate::WindowOptions::new("Tabs", 300., 120.), move |_| Tabs { side, fill, ink });
        // At 1× each row of the Close mark is drawn in whole pixels.
        drawn(&window, |cx| cx.set_headless_scale(1.));
        crate::lint::until_drawn(&window, "tab scale", |_, cx| cx.scale_factor() == 1.);
        let label = crate::tr!("Close {}", "Proofs");
        let nodes = crate::lint::nodes(&window);
        let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(label.as_str())).unwrap();
        let (x, y) = (button.x + button.width / 2., button.y + button.height / 2.);
        let mark = || {
            let fills = drawn(&window, crate::review::drawn_fills);
            let stroke = fills.iter().rev().find(|f| {
                let c = f.rect.center();
                f.rect.height() == 1. && f.rect.width() <= CROSS && (c.x - x).abs() < 1. && (c.y - y).abs() < 1.
            });
            let [h, s, l, a] = stroke.expect("no Close mark").color;
            Hsla { h, s, l, a }
        };
        let rest = mark();
        drawn(&window, move |cx| cx.headless_move(point(px(x), px(y)), None, Default::default())).recv_timeout(DRAWN_GUARD).unwrap();
        let hover = mark();
        window.close();
        assert!(contrast(rest, fill) >= 3.0, "Close {rest:?} on {fill:?}");
        assert!(contrast(hover, fill) >= 3.0, "Close under the pointer {hover:?} on {fill:?}");
        assert_ne!(rest, hover);
        if fill == blue {
            assert!(at_night(hover, fill) >= 3.0, "Close under the pointer {hover:?} on {fill:?} under Night Light");
        }
        if fill == blue || fill == white() {
            assert!(at_night(rest, fill) >= 3.0, "Close {rest:?} on {fill:?} under Night Light");
        }
    }
}

#[test]
fn a_group_goes_between_groups() {
    let g = [Some(0), Some(0), Some(1), Some(1), None];
    assert_eq!(group_place(&g, 1, 1), 0);
    assert_eq!(group_place(&g, 0, 2), 2);
}
