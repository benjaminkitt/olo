use super::*;

fn button(name: &str, x: f32, element: &str) -> Control {
    let rect = Rect::from_min_max(pos2(x, 20.0), pos2(x + 80.0, 44.0));
    Control { rect, clip: Rect::from_min_max(pos2(0.0, 0.0), pos2(400.0, 300.0)), role: "Button".into(), name: name.into(), clickable: true, element: Some(element.into()) }
}

fn text(label: &str, x: f32, width: f32) -> Text {
    Text { rect: Rect::from_min_max(pos2(x, 20.0), pos2(x + width, 52.0)), baseline: 44.0, middle: 36.0, left: x, label: label.into(), size: 26.0 }
}

/// A line set in pieces (a name, then its status) starts its second
/// piece where the name ends: two such lines, one under the other,
/// don't “almost line up” by their names' lengths. The same pieces
/// each starting a line of their own, 4 points apart, are found.
#[test]
fn a_line_set_in_pieces_lines_up_by_where_it_starts() {
    let piece = |label: &str, x0: f32, x1: f32, top: f32| Text {
        rect: Rect::from_min_max(pos2(x0, top), pos2(x1, top + 32.0)),
        baseline: top + 24.0,
        middle: top + 16.0,
        left: x0,
        label: label.into(),
        size: 26.0,
    };
    let found = |texts: Vec<Text>| review(&Parts { texts, ..Parts::default() }, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "near-edge").count();
    let lines = vec![piece("Trip notes.md", 20.0, 120.0, 20.0), piece("· Not saved", 120.0, 200.0, 20.0), piece("Draft.md", 20.0, 124.0, 56.0), piece("· Not saved", 124.0, 204.0, 56.0)];
    assert_eq!(found(lines), 0, "a status after its name was taken for the start of a column");
    assert_eq!(found(vec![piece("· Not saved", 120.0, 200.0, 20.0), piece("· Not saved", 124.0, 204.0, 56.0)]), 1);
}

/// A dimmed control stands in its row: the stretch across it is no
/// gap. (Armada's head row: Back, a dimmed Forward against it, the
/// location field 6 points on, the page's pop-up 28 past the field.
/// With Forward left out, Back read as 30 from the field, uneven
/// beside the 28.) With nothing there, the same two gaps are found.
#[test]
fn a_dimmed_control_stands_in_its_row() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "uneven-gaps").count();
    let at = |name: &str, x0: f32, x1: f32, on: bool| {
        let mut c = button(name, x0, "[row]");
        c.rect = Rect::from_min_max(pos2(x0, 20.0), pos2(x1, 44.0));
        c.clickable = on;
        c
    };
    let row = |forward: Option<bool>| {
        let mut controls = vec![at("Back", 12.0, 36.0, true), at("Switch project", 66.0, 232.0, true), at("Show", 260.0, 374.0, true)];
        controls.extend(forward.map(|on| at("Forward", 36.0, 60.0, on)));
        Parts { controls, ..Parts::default() }
    };
    assert_eq!(found(&row(Some(true))), 0);
    assert_eq!(found(&row(Some(false))), 0, "the stretch across a dimmed button was taken for a gap");
    assert_eq!(found(&row(None)), 1);
}

#[test]
fn a_menu_flush_with_its_row_survives_fractional_rounding() {
    // At 1.5× these two controls both end at device pixel 439.
    let mut row = button("Trip", 0., "[trip]");
    row.role = "ListItem".into();
    row.rect = Rect::from_min_size(pos2(24.666668, 82.66667), 268., 24.);
    let mut menu = button("More", 0., "[trip, more]");
    menu.rect = Rect::from_min_size(pos2(212.66667, 82.66667), 80., 24.);
    assert_eq!(row.rect.max.x.next_up(), menu.rect.max.x);
    for (end, collides) in [(menu.rect.max.x, false), (menu.rect.max.x.next_up(), true), (row.rect.max.x + 0.5, true)] {
        menu.rect.max.x = end;
        for controls in [vec![row.clone(), menu.clone()], vec![menu.clone(), row.clone()]] {
            let parts = Parts { controls, ..Parts::default() };
            let found = review(&parts, 330., 207., 1.5);
            assert_eq!(found.iter().any(|f| f.kind == "overlap"), collides, "{end}: {found:?}");
        }
    }
}

#[test]
fn a_disabled_button_may_contain_an_icon_but_must_not_cover_its_neighbour() {
    let mut shot = button("Take Screenshot…", 250.0, "[shot]");
    shot.clickable = false;
    for (x, covered) in [(230.0, true), (260.0, false), (220.0, false)] {
        let rect = Rect::from_min_max(pos2(x, 20.0), pos2(x + 24.0, 44.0));
        let icon = Icon { rect, texture: Some([24, 24]), whole: true };
        let parts = Parts { controls: vec![shot.clone()], icons: vec![icon], ..Parts::default() };
        let found = review(&parts, 400.0, 300.0, 1.0);
        assert_eq!(found.iter().any(|f| f.kind == "overlap" && f.text.contains("Take Screenshot")), covered, "{found:?}");
    }
}

#[test]
fn a_leading_alert_icon_lines_up_with_the_title_above_the_actions() {
    let band = Rect::from_min_size(pos2(369.0, 32.0), 760.0, 93.5);
    let part = |role: &str, rect| Control { role: role.into(), rect, clip: band, name: String::new(), clickable: role == "Button", element: None };
    let controls = vec![
        part("Alert", band),
        part("Label", Rect::from_min_size(pos2(427.0, 42.0), 690.0, 16.5)),
        part("Label", Rect::from_min_size(pos2(427.0, 64.5), 690.0, 14.0)),
        part("Button", Rect::from_min_size(pos2(990.0, 86.5), 124.0, 24.0)),
    ];
    let icon = |top| Icon { rect: Rect::from_min_size(pos2(383.0, top), 32.0, 32.0), texture: Some([64, 64]), whole: true };
    let mut parts = Parts { controls, icons: vec![icon(42.0)], whole_covers: vec![band], ..Parts::default() };
    let off = |p: &Parts| review(p, 1254.0, 226.0, 2.0).iter().any(|f| f.kind == "off-centre");
    assert!(!off(&parts));
    parts.icons[0] = icon(44.0);
    assert!(off(&parts), "the icon is two points below the title");
    parts.icons[0] = icon(42.0);
    parts.controls[0].role = "Row".into();
    assert!(off(&parts), "an ordinary row still centers its icon");
    parts.controls[0].role = "Alert".into();
    parts.whole_covers.push(Rect::from_min_size(pos2(379.0, 38.0), 40.0, 48.0));
    assert!(off(&parts), "the icon has its own band inside the alert");
}

#[test]
fn findings_keep_the_words_as_drawn() {
    let name = "सहेजें";
    let save = button(name, 20.0, "[save]");
    assert_eq!(save.said(), "Button \"सहेजें\"");
    assert_eq!(button("", 20.0, "[other]").said(), "Button (no name)");

    let clip = Rect::from_min_max(save.rect.min, pos2(40.0, save.rect.max.y));
    let parts = Parts { cut_texts: vec![CutText { rect: save.rect, clip, label: name.into(), named: false }], ..Parts::default() };
    let findings = review(&parts, 400.0, 300.0, 2.0);
    assert!(findings.iter().any(|f| f.kind == "text-cut" && f.text.starts_with("\"सहेजें\" is cut off")), "{findings:?}");
}

/// Text right-aligned at the window's inset is no "window-edge" for
/// the hair of a point its shaped width adds (Armada's Status: "0
/// items" 36.0045 points wide set at a whole point, 11.9955 from the
/// edge, where its page's Refresh is 12); a quarter of a point nearer,
/// it is.
#[test]
fn a_hair_past_the_inset_is_no_window_edge() {
    let found = |p: &Parts| review(p, 734.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "window-edge").count();
    let p = Parts { texts: vec![text("0 items", 686.0, 36.004517)], ..Parts::default() };
    assert_eq!(found(&p), 0, "a hair");
    let p = Parts { texts: vec![text("0 items", 686.25, 36.004517)], ..Parts::default() };
    assert_eq!(found(&p), 1, "a quarter of a point");
}

/// A name with two points of its plate over and under its capitals
/// is found (the segmented control's small size, as it was); with
/// what a segmented control's plate, a small button and a push
/// button have, it isn't; nor on a page.
#[test]
fn words_squeezed_into_their_band_are_found() {
    // A name of `size` points centred on a face `tall` points tall.
    let on = |size: f32, tall: f32| {
        let band = Rect::from_min_max(pos2(20.0, 100.0), pos2(120.0, 100.0 + tall));
        let middle = band.center().y;
        let t = Text {
            rect: Rect::from_min_max(pos2(40.0, middle - size * 0.6), pos2(100.0, middle + size * 0.6)),
            baseline: middle + size * CAP_HEIGHT / 2.0,
            middle,
            left: 40.0,
            label: "Messages".into(),
            size,
        };
        Parts { texts: vec![t], whole_covers: vec![band], ..Parts::default() }
    };
    let found = |p: &Parts, ppp: f32| review(p, 400.0, 300.0, ppp).into_iter().filter(|f| f.kind == "cramped").map(|f| f.text).collect::<Vec<_>>();
    for ppp in [1.0, 1.5, 2.0] {
        let said = found(&on(11.0, 12.0), ppp);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with("“Messages” has 2.1 pt of its 12-pt band"), "{said:?}");
        assert!(found(&on(12.0, 16.0), ppp).is_empty(), "a segmented control's plate at {ppp}");
        assert!(found(&on(11.0, 16.0), ppp).is_empty(), "a small button at {ppp}");
        assert!(found(&on(12.0, 20.0), ppp).is_empty(), "a push button at {ppp}");
        assert!(found(&on(11.0, 14.0), ppp).is_empty(), "a count in its disc at {ppp}");
        // (A page isn't a band: too tall for its words to be on it as a face.)
        assert!(found(&on(12.0, 200.0), ppp).is_empty());
    }
    // Lower in its band by two points: nearer its foot than the least.
    let mut low = on(12.0, 16.0);
    low.texts[0].middle += 2.0;
    low.texts[0].baseline += 2.0;
    let said = found(&low, 2.0);
    assert!(said.len() == 1 && said[0].contains("under its capitals"), "{said:?}");
    // Two points from its band's left edge: squeezed from the side.
    let mut tight = on(12.0, 20.0);
    tight.whole_covers[0].min.x = 38.0;
    let said = found(&tight, 2.0);
    assert!(said.len() == 1 && said[0].contains("2.0 pt of its band before it"), "{said:?}");
    // (A ground as wide as its words is a mark on them, not a face.)
    tight.whole_covers[0].min.x = 40.0;
    tight.whole_covers[0].max.x = 100.0;
    assert!(found(&tight, 2.0).is_empty());
    // On a grid of its own it is judged all the same.
    let mut cells = on(11.0, 12.0);
    cells.grids = vec![Rect::from_min_max(pos2(0.0, 0.0), pos2(400.0, 300.0))];
    assert_eq!(found(&cells, 2.0).len(), 1);
}

#[test]
fn a_whole_icon_is_measured_against_its_full_row_in_a_short_list() {
    let view = Rect::from_min_size(pos2(20., 20.), 180., 80.);
    let row = |top| Control { rect: Rect::from_min_size(pos2(20., top), 180., 42.), clip: view, role: "Row".into(), name: "Item".into(), clickable: true, element: None };
    let icon = |top| Icon { rect: Rect::from_min_size(pos2(28., top), 32., 32.), texture: None, whole: true };
    let mut p = Parts { controls: vec![row(20.), row(62.)], icons: vec![icon(25.), icon(67.)], whole_covers: vec![Rect::from_min_size(view.min, 194., 80.)], scrolls: vec![view], ..Parts::default() };
    let found = |p: &Parts| review(p, 400., 300., 1.).into_iter().filter(|f| f.kind == "off-centre").map(|f| (f.y, f.height)).collect::<Vec<_>>();
    assert!(found(&p).is_empty());
    // The bottom four points are clipped. Centering in the visible
    // part puts the second icon two points too high.
    p.icons[1] = icon(65.);
    assert_eq!(found(&p), [(62., 42.)]);
    p.icons[1] = icon(67.);
    p.whole_covers.push(Rect::from_min_size(pos2(25., 62.), 38., 38.));
    assert_eq!(found(&p), [(62., 38.)], "the button face inside the row still counts");
}

/// Two characters on one key, one over the other, are centred on it
/// together: neither is found by itself. The two set low are, and so
/// is one alone where the lower of two stands.
#[test]
fn two_lines_in_one_band_are_centred_together() {
    let key = Rect::from_min_max(pos2(20.0, 20.0), pos2(49.0, 47.0));
    let on = |label: &str, size: f32, middle: f32| Text {
        rect: Rect::from_min_max(pos2(31.0, middle - size * 0.7), pos2(38.0, middle + size * 0.7)),
        baseline: middle + size * CAP_HEIGHT / 2.0,
        middle,
        left: 31.0,
        label: label.into(),
        size,
    };
    let found = |texts: Vec<Text>| review(&Parts { texts, whole_covers: vec![key], ..Parts::default() }, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "off-centre").count();
    assert_eq!(found(vec![on("1", 13.0, 38.0), on("!", 9.0, 26.5)]), 0);
    assert!(found(vec![on("1", 13.0, 40.5), on("!", 9.0, 29.0)]) > 0);
    assert_eq!(found(vec![on("1", 13.0, 38.0)]), 1);
}

/// A title laid out past its room, over the buttons beside it, is
/// found; one that fits, and a button's own label, aren't.
#[test]
fn text_over_a_control_is_found() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "text-over-control").map(|f| f.text).collect::<Vec<_>>();
    let mut p = Parts { controls: vec![button("Restore…", 250.0, "[restore]")], texts: vec![text("Getting ready: counting what to back up", 20.0, 300.0)], ..Parts::default() };
    let said = found(&p);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("Button \"Restore…\""), "{said:?}");
    p.texts[0].rect.max.x = 240.0;
    assert!(found(&p).is_empty());
    // (Its own label: starts in it, and runs past it, as a long one
    // cut by nothing would: that's `text-cut`'s, not this.)
    p.texts = vec![text("Restore…", 258.0, 64.0)];
    assert!(found(&p).is_empty());
}

/// Two boxes almost lined up down a column are found; a point an app
/// marks for agents (a chart's slice) and a box aren't.
#[test]
fn a_point_lines_up_with_nothing() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "control-edges").count();
    let at = |name: &str, x: f32, y: f32, side: f32| {
        let mut c = button(name, x, &format!("[{name}]"));
        c.rect = Rect::from_min_max(pos2(x, y), pos2(x + side, y + side));
        c
    };
    let p = Parts { controls: vec![at("Downloads", 163.5, 100.0, 24.0), at("Home 2.7 MB", 161.8, 130.0, 60.0)], ..Parts::default() };
    assert_eq!(found(&p), 1, "two boxes");
    let p = Parts { controls: vec![at("Downloads", 163.5, 100.0, 8.0), at("Home 2.7 MB", 161.8, 115.0, 60.0)], ..Parts::default() };
    assert_eq!(found(&p), 0, "a point and a box");
}

/// Two centred one over the other are lined up, though their edges are
/// a few points apart (Armada's flagship over a ship, ships 30 points
/// long); two as far apart on the left and not centred are still found,
/// in the words they were.
#[test]
fn controls_centred_one_over_the_other_are_lined_up() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "control-edges").map(|f| f.text).collect::<Vec<_>>();
    let ship = |name: &str, left: f32, y: f32, long: f32| {
        let mut c = button(name, left, &format!("[{name}]"));
        c.rect = Rect::from_min_max(pos2(left, y), pos2(left + long, y + 22.0));
        c
    };
    let centred = Parts { controls: vec![ship("lead", 152.3, 100.0, 35.4), ship("b-docs: arbeitet", 155.0, 150.0, 30.0)], ..Parts::default() };
    assert_eq!(found(&centred), Vec::<String>::new());
    let apart = Parts { controls: vec![ship("lead", 152.3, 100.0, 30.0), ship("b-docs: arbeitet", 155.0, 150.0, 30.0)], ..Parts::default() };
    assert_eq!(found(&apart), vec!["Button \"lead\" (x 152.3) and Button \"b-docs: arbeitet\" under it (x 155.0) almost line up on the left: line them up".to_owned()]);
}

/// A link that ends where the row over it does starts where its words
/// make it (Armada's “Show in Activity”, 4 points off a lock in the
/// middle of an agent's row); one that ends elsewhere, or a button
/// there, is still found.
#[test]
fn a_link_set_from_the_right_starts_where_its_words_do() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "control-edges").count();
    let at = |name: &str, from: f32, to: f32, y: f32| {
        let mut c = button(name, from, &format!("[{name}]"));
        c.rect = Rect::from_min_max(pos2(from, y), pos2(to, y + 20.0));
        c
    };
    let row = |link: Control, inset: f32| {
        let mut words = text(&link.name, link.rect.min.x + inset, link.rect.width() - 2.0 * inset);
        words.rect = Rect::from_min_max(pos2(words.left, link.rect.min.y + 2.0), pos2(link.rect.max.x - inset, link.rect.max.y - 2.0));
        Parts { controls: vec![at("Unlock", 220.0, 240.0, 20.0), at("Agent", 246.0, 306.0, 20.0), link], texts: vec![words], ..Parts::default() }
    };
    assert_eq!(found(&row(at("Show in Activity", 224.0, 306.0, 50.0), 0.0)), 0, "a link set from the right");
    assert_eq!(found(&row(at("Show in Activity", 224.0, 290.0, 50.0), 0.0)), 1, "a link that ends where nothing does");
    assert_eq!(found(&row(at("Show", 224.0, 306.0, 50.0), 12.0)), 1, "a button");
}

/// Two fields whose labels line up but whose fields start a column
/// apart are found; lined up, or with labels apart, they aren't.
#[test]
fn fields_out_of_their_column_are_found() {
    let found = |p: &Parts| review(p, 600.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "label-column").count();
    let field = |x: f32, y: f32| Control { rect: Rect::from_min_max(pos2(x, y), pos2(x + 200.0, y + 24.0)), role: "TextInput".into(), ..button("", 0.0, &format!("[f{x}{y}]")) };
    let label = |words: &str, left: f32, right: f32, y: f32| Text {
        rect: Rect::from_min_max(pos2(left, y + 4.0), pos2(right, y + 20.0)),
        baseline: y + 16.0,
        middle: y + 12.0,
        left,
        label: words.into(),
        size: 13.0,
    };
    let p = Parts {
        controls: vec![field(140.0, 20.0), field(168.0, 52.0)],
        texts: vec![label("Serveurs DNS :", 20.0, 120.0, 20.0), label("Domaines de recherche :", 20.0, 160.0, 52.0)],
        ..Parts::default()
    };
    assert_eq!(found(&p), 1);
    let p = Parts { controls: vec![field(168.0, 20.0), field(168.0, 52.0)], texts: p.texts.clone(), ..Parts::default() };
    assert_eq!(found(&p), 0, "one column");
    let p = Parts {
        controls: vec![field(140.0, 20.0), field(168.0, 52.0)],
        texts: vec![label("Serveurs DNS :", 20.0, 120.0, 20.0), label("Domaines de recherche :", 40.0, 160.0, 52.0)],
        ..Parts::default()
    };
    assert_eq!(found(&p), 0, "labels apart: another column of labels");
    // Filter menus wrapped in two rows: each first menu's words are
    // inside it, not the label of the menu beside it.
    let menu = |x: f32, y: f32, w: f32| Control { rect: Rect::from_min_max(pos2(x, y), pos2(x + w, y + 24.0)), role: "ComboBox".into(), ..button("", 0.0, &format!("[m{x}{y}]")) };
    let p = Parts {
        controls: vec![menu(16.0, 20.0, 110.0), menu(138.0, 20.0, 140.0), menu(16.0, 52.0, 184.0), menu(212.0, 52.0, 150.0)],
        texts: vec![label("Kind: All Kinds", 22.0, 104.0, 20.0), label("Repository: All Repositories", 22.0, 180.0, 52.0)],
        ..Parts::default()
    };
    assert_eq!(found(&p), 0, "menus wrapped in rows");
}

/// Something close under a form's Save is found; a scroll bar's
/// arrow there (the form scrolled to its end, the bar beside it)
/// isn't.
#[test]
fn a_scroll_arrow_does_not_follow_a_commit_row() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "after-commit").count();
    let under = |name: &str| {
        let mut c = button(name, 110.0, "[under]");
        c.rect = Rect::from_min_max(pos2(110.0, 46.0), pos2(190.0, 70.0));
        c
    };
    let p = Parts { controls: vec![button("Save", 20.0, "[save]"), under("More…")], ..Parts::default() };
    assert_eq!(found(&p), 1);
    let p = Parts { controls: vec![button("Save", 20.0, "[save]"), under("Scroll Down")], ..Parts::default() };
    assert_eq!(found(&p), 0);
    // Two boxes side by side (Preferences ▸ Integrations): what's in
    // the other column, just under the Save's row, doesn't follow it;
    // what's under it in its own box's column does.
    let (left, right) = (Rect::from_min_max(pos2(0.0, 0.0), pos2(195.0, 120.0)), Rect::from_min_max(pos2(205.0, 0.0), pos2(400.0, 52.0)));
    let save = button("Save", 300.0, "[save]");
    let beside = |x: f32| {
        let mut c = button("Remove", x, "[remove]");
        c.rect = Rect::from_min_max(pos2(x, 48.0), pos2(x + 80.0, 72.0));
        c
    };
    let p = Parts { controls: vec![save.clone(), beside(100.0)], containers: vec![left, right], ..Parts::default() };
    assert_eq!(found(&p), 0);
    let p = Parts { controls: vec![save, beside(220.0)], containers: vec![left, right], ..Parts::default() };
    assert_eq!(found(&p), 1);
    // A footer straight in a tab view's pane, no box round it, a list
    // beside the pane (Armada's Activity and its agent tree): a row of
    // the list just under the Save's doesn't follow it; what is under
    // it in the pane, and a status line under the whole window, do.
    let (tree, pane) = (Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 120.0)), Rect::from_min_max(pos2(110.0, 0.0), pos2(400.0, 52.0)));
    let save = button("Save", 120.0, "[save]");
    let at = |x0: f32, x1: f32| {
        let mut c = button("Remove", x0, "[remove]");
        c.rect = Rect::from_min_max(pos2(x0, 48.0), pos2(x1, 72.0));
        c
    };
    let in_pane = |controls: Vec<Control>| Parts { controls, containers: vec![tree, pane], panes: vec![pane], ..Parts::default() };
    assert_eq!(found(&in_pane(vec![save.clone(), at(10.0, 90.0)])), 0);
    assert_eq!(found(&in_pane(vec![save.clone(), at(220.0, 300.0)])), 1);
    assert_eq!(found(&in_pane(vec![save.clone(), at(0.0, 400.0)])), 1);
    // The same footer with no pane or box round it, beside a side
    // pane (Armada's pages, its agents in the sidebar): the side
    // pane's row doesn't follow it; what is under it on its own side
    // of the divider does, and a status line under both.
    let divider = Rect::from_min_max(pos2(100.0, 0.0), pos2(106.0, 120.0));
    let beside = |controls: Vec<Control>| Parts { controls, side_dividers: vec![divider], ..Parts::default() };
    assert_eq!(found(&beside(vec![save.clone(), at(10.0, 90.0)])), 0);
    assert_eq!(found(&beside(vec![save.clone(), at(220.0, 300.0)])), 1);
    assert_eq!(found(&beside(vec![save, at(0.0, 400.0)])), 1);
}

/// A list's check box at the foot of the list, a point over the
/// list's own scroll arrow, isn't crowded (it scrolls past it); the
/// same box not clipped by a scroller is.
#[test]
fn what_scrolls_passes_its_scroll_bar() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "crowded").count();
    let mut check = button("systemd", 20.0, "[row]");
    check.role = "CheckBox".into();
    check.rect = Rect::from_min_max(pos2(20.0, 187.0), pos2(32.0, 199.0));
    let mut arrow = button("Scroll Left", 20.0, "[left]");
    arrow.rect = Rect::from_min_max(pos2(18.0, 200.0), pos2(32.0, 214.0));
    let mut clipped = check.clone();
    clipped.clip = Rect::from_min_max(pos2(16.0, 40.0), pos2(380.0, 199.5));
    let mut p = Parts { controls: vec![clipped, arrow.clone()], ..Parts::default() };
    assert_eq!(found(&p), 0, "a row scrolled to the bar");
    crate::test_language::in_language("de", || {
        p.controls[1].name = "Nach links scrollen".into();
        assert_eq!(found(&p), 0, "the same scroll arrow in German");
    });
    let p = Parts { controls: vec![check, arrow], ..Parts::default() };
    assert_eq!(found(&p), 1, "laid out against it");
}

/// A control in what a scroll view shows, a few points off one over
/// the view, isn't "almost lined up" with it: one is under the other
/// only where the scroll left them (Armada's Agent Pins in a vertical
/// third, a box's triangle under the pop-up of the window's pages).
/// Both outside the view, they are.
#[test]
fn what_scrolls_lines_up_with_nothing_outside_it() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "control-edges").count();
    let mut pages = button("Section", 42.0, "[section]");
    pages.role = "ComboBox".into();
    pages.rect = Rect::from_min_max(pos2(42.0, 20.0), pos2(158.0, 44.0));
    let mut triangle = button("Decisions", 38.0, "[decisions]");
    triangle.role = "DisclosureTriangle".into();
    triangle.rect = Rect::from_min_max(pos2(38.0, 80.0), pos2(118.0, 96.0));
    let list = Rect::from_min_max(pos2(19.0, 62.0), pos2(380.0, 280.0));
    let p = Parts { controls: vec![pages.clone(), triangle.clone()], scrolls: vec![list], ..Parts::default() };
    assert_eq!(found(&p), 0, "in a scroll view");
    let p = Parts { controls: vec![pages, triangle], ..Parts::default() };
    assert_eq!(found(&p), 1, "both outside one");
}

#[test]
fn a_scroll_arrow_below_the_preview_belongs_to_the_window() {
    let pane = Rect::from_min_size(pos2(60., 58.), 260., 472.);
    let mut arrow = button("Scroll Right", 306., "[forward]");
    arrow.rect = Rect::from_min_size(pos2(306., 530.), 14., 14.);
    arrow.clip = Rect::from_min_size(Pos2::ZERO, 320., 560.);
    let mut p = Parts { controls: vec![arrow], containers: vec![pane], ..Parts::default() };
    let overflow = |p: &Parts| review(p, 320., 560., 1.).into_iter().any(|f| f.kind == "overflow");
    assert!(!overflow(&p));
    assert_eq!(overflow_depth(&p, 1.), 0.);

    p.containers[0].max.y += 1.;
    assert!(overflow(&p), "the button starts inside the preview and runs out");
    p.containers[0] = pane;
    p.holders.push((0, 2, 3));
    p.control_lineages.push((0, vec![4, 2]));
    assert_eq!(overflow_depth(&p, 1.), 14., "a child of the pane starts below its last row");
}

/// A mark in a list's row half scrolled out of its bottom isn't an
/// overflow: its clip is its cell, painted in the band round what
/// shows. A button under the list, clipped by the pane round both,
/// running out of the pane still is.
#[test]
fn a_cell_half_scrolled_out_is_no_overflow() {
    let found = |p: &Parts| review(p, 800.0, 600.0, 1.5).into_iter().filter(|f| f.kind == "overflow").count();
    let list = Rect::from_min_max(pos2(284.0, 60.0), pos2(1029.0, 586.0));
    let view = Rect::from_min_max(pos2(285.0, 80.0), pos2(1028.0, 585.0));
    let mut mark = button("Sam (sam)", 20.0, "[mark]");
    mark.role = "Image".into();
    mark.clickable = false;
    mark.rect = Rect::from_min_max(pos2(794.0, 571.3), pos2(810.0, 587.3));
    mark.clip = Rect::from_min_max(pos2(786.0, 569.3), pos2(900.0, 589.3));
    let p = Parts { controls: vec![mark.clone()], containers: vec![list], scrolls: vec![view], ..Parts::default() };
    assert_eq!(found(&p), 0, "a row half scrolled out");
    let p = Parts { controls: vec![mark], containers: vec![list], ..Parts::default() };
    assert_eq!(found(&p), 1, "no scroll view: cut off");
    // (As wide as the view: what tells it from a cell is its height.)
    let pane = Rect::from_min_max(pos2(285.0, 56.0), pos2(1028.0, 590.0));
    let mut under = button("Save", 20.0, "[save]");
    under.rect = Rect::from_min_max(pos2(290.0, 575.0), pos2(370.0, 597.0));
    under.clip = pane;
    let p = Parts { controls: vec![under], containers: vec![pane], scrolls: vec![view], ..Parts::default() };
    assert_eq!(found(&p), 1, "a button under the list, out of the pane");
}

/// A mark in the row under the last one a list shows, made in the
/// band, isn't an overflow either: its cell cut by the viewport comes
/// to nothing at the viewport's bottom. (Activity in a horizontal
/// half, as the window's tree gave it.)
#[test]
fn a_cell_wholly_scrolled_out_is_no_overflow() {
    let found = |p: &Parts| review(p, 1254.0, 357.0, 2.0).into_iter().filter(|f| f.kind == "overflow").count();
    let column = Rect::from_min_max(pos2(284.0, 60.0), pos2(1226.0, 307.0));
    let view = Rect::from_min_max(pos2(286.0, 130.0), pos2(1210.0, 271.0));
    let mut mark = button("Kim (kim)", 20.0, "[mark]");
    mark.role = "Image".into();
    mark.clickable = false;
    mark.rect = Rect::from_min_max(pos2(992.0, 292.0), pos2(1008.0, 308.0));
    mark.clip = Rect::from_min_max(pos2(986.0, 290.0), pos2(1122.0, 271.0));
    let p = Parts { controls: vec![mark.clone()], containers: vec![column], scrolls: vec![view], ..Parts::default() };
    assert_eq!(found(&p), 0, "a row scrolled wholly out under the list");
    let p = Parts { controls: vec![mark], containers: vec![column], ..Parts::default() };
    assert_eq!(found(&p), 1, "no scroll view: cut off");
}

/// A line in what a scroll view shows, ending a device pixel over the
/// view's frame, is no seam: where it ends is where the scroll left it
/// (Armada's Agent Pins in a quarter at 2×, a decision's box over the
/// list's frame). The view's own background a device pixel short of
/// its frame is.
#[test]
fn a_line_the_scroll_left_by_its_frame_is_no_seam() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "seam").count();
    let fill = |x0: f32, y0: f32, x1: f32, y1: f32| Fill { rect: Rect::from_min_max(pos2(x0, y0), pos2(x1, y1)), cut: [false; 4], color: [0.0; 4] };
    let frame = fill(98.0, 200.0, 302.0, 201.0);
    let view = Rect::from_min_max(pos2(100.0, 100.0), pos2(300.0, 200.0));
    let p = Parts { fills: vec![fill(120.0, 198.5, 280.0, 199.5), frame], scrolls: vec![view], ..Parts::default() };
    assert_eq!(found(&p), 0, "a line the scroll left over the frame");
    let short = Rect::from_min_max(pos2(100.0, 100.0), pos2(300.0, 199.5));
    let p = Parts { fills: vec![fill(100.0, 100.0, 300.0, 199.5), frame], scrolls: vec![short], ..Parts::default() };
    assert_eq!(found(&p), 1, "the view's background short of its frame");
}

/// Text a few points under a button is crowded; with a rule drawn
/// across the gap between them (a status bar's edge) it isn't, but
/// with the button's own bottom edge alone it still is.
#[test]
fn a_rule_between_sets_them_apart() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "crowded").count();
    // The button 20..44; the text's capitals from 49.
    let mut words = text("1.0 TB free", 20.0, 80.0);
    words.rect = Rect::from_min_max(pos2(20.0, 45.0), pos2(100.0, 60.0));
    (words.baseline, words.middle, words.size) = (58.0, 53.0, 11.0);
    let line = |y0: f32, y1: f32| Fill { rect: Rect::from_min_max(pos2(0.0, y0), pos2(400.0, y1)), cut: [false; 4], color: [0.0; 4] };
    let mut p = Parts { controls: vec![button("Scroll Down", 20.0, "[down]")], texts: vec![words], ..Parts::default() };
    assert_eq!(found(&p), 1, "crowded, nothing between");
    p.fills = vec![line(43.5, 44.0)];
    assert_eq!(found(&p), 1, "the button's own edge is no rule between");
    p.fills = vec![line(44.0, 44.5), line(44.5, 45.0)];
    assert_eq!(found(&p), 0, "an etched edge between them");
}

/// A note of two lines a `TIGHT` under the control it is about isn't
/// crowded where its box, snapped outward, reads a device pixel
/// nearer (1.5×); nearer than that it is, at every scale. (Fault: the
/// kit's own spacing for a note under its control failing the lint
/// where the note falls between device pixels: Agent Armada's attach
/// block in a pin's row, 2026-12-09.)
#[test]
fn a_note_a_tight_under_its_control_is_not_crowded() {
    let found = |p: &Parts, ppp: f32| review(p, 400.0, 300.0, ppp).into_iter().filter(|f| f.kind == "crowded").count();
    // The button 20..44; the note's two lines from `top`.
    let note = |top: f32| Control {
        rect: Rect::from_min_max(pos2(20.0, top), pos2(200.0, top + 31.0)),
        clip: Rect::from_min_max(pos2(0.0, 0.0), pos2(400.0, 300.0)),
        role: "Label".into(),
        name: "For b-x, sent with this pin’s next press".into(),
        clickable: false,
        element: None,
    };
    let parts = |top: f32| Parts { controls: vec![button("Attach…", 20.0, "[attach]"), note(top)], ..Parts::default() };
    assert_eq!(found(&parts(44.0 + 6.0 - 1.0 / 1.5), 1.5), 0, "a TIGHT under it, read a device pixel less at 1.5×");
    assert_eq!(found(&parts(44.0 + 4.0), 1.5), 1, "4 points under it");
    assert_eq!(found(&parts(44.0 + 4.0), 1.0), 1, "4 points under it at 1×");
}

/// Pieces of one line of text aren't crowded with each other, one
/// set a device pixel off the line too (a key's symbol); text on
/// another line that near is.
#[test]
fn pieces_of_a_line_a_pixel_off_are_one_line() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 1.5).into_iter().filter(|f| f.kind == "crowded").count();
    let piece = |label: &str, x: f32, width: f32, baseline: f32| {
        let mut t = text(label, x, width);
        t.rect = Rect::from_min_max(pos2(x, baseline - 9.0), pos2(x + width, baseline + 3.0));
        (t.baseline, t.middle, t.size) = (baseline, baseline - 4.0, 12.0);
        t
    };
    // ⇧ a device pixel (0.67 pt at 1.5×) under the comma's line, 4.7 pt from it.
    let p = Parts { texts: vec![piece("⇧", 100.0, 9.0, 44.0 + 1.0 / 1.5), piece(",", 113.7, 3.0, 44.0)], ..Parts::default() };
    assert_eq!(found(&p), 0, "one line");
    let p = Parts { texts: vec![piece("⇧", 100.0, 9.0, 47.0), piece(",", 113.7, 3.0, 44.0)], ..Parts::default() };
    assert_eq!(found(&p), 1, "another line, as near");
}

/// At 1.25× the seek bar's two inner bevels are five device pixels
/// apart. Subtracting their point coordinates gives 3.9999847.
#[test]
fn a_four_point_gap_between_bevels_is_enough_at_fractional_scale() {
    let scale = 1.25;
    for vertical in [false, true] {
        let line = |pixel: f32| {
            let start = pixel / scale;
            let end = start + 1. / scale;
            let at = |x, y| if vertical { pos2(y, x) } else { pos2(x, y) };
            Fill { rect: Rect::from_min_max(at(94.4, start), at(310.4, end)), cut: [false; 4], color: [0.; 4] }
        };
        let crowded = |apart: f32| {
            let p = Parts { fills: vec![line(197.), line(198. + apart)], ..Parts::default() };
            review(&p, 400., 400., scale).iter().any(|f| f.kind == "crowded-lines")
        };
        assert!(!crowded(5.), "five pixels are exactly four points");
        assert!(crowded(4.), "a whole pixel too close");
        assert!(crowded(4.75), "an unsnapped line is still too close");
    }
}

/// Two long lines a few points apart are found; a thin level bar's
/// own (its edge, the gloss along its fill) aren't.
#[test]
fn a_level_bar_is_not_crowded_lines() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "crowded-lines").count();
    let line = |y: f32| Fill { rect: Rect::from_min_max(pos2(20.0, y), pos2(368.0, y + 1.0)), cut: [false; 4], color: [0.0; 4] };
    let mut p = Parts { fills: vec![line(115.0), line(119.0)], ..Parts::default() };
    assert_eq!(found(&p), 1);
    let mut bar = button("Strong", 20.0, "[bar]");
    bar.role = "ProgressBar".into();
    bar.rect = Rect::from_min_max(pos2(20.0, 94.0), pos2(368.0, 121.0));
    p.controls = vec![bar];
    assert_eq!(found(&p), 0);
}

/// Words over others are found; the same words a point off (the
/// desktop's labels' shadow) aren't.
#[test]
fn a_shadow_is_not_text_over_text() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "text-over-text").count();
    let mut shadowed = text("System", 21.0, 60.0);
    shadowed.rect.min.y += 1.0;
    shadowed.rect.max.y += 1.0;
    let p = Parts { texts: vec![shadowed, text("System", 20.0, 60.0)], ..Parts::default() };
    assert_eq!(found(&p), 0);
    let p = Parts { texts: vec![text("Home", 24.0, 60.0), text("System", 20.0, 60.0)], ..Parts::default() };
    assert_eq!(found(&p), 1);
}

/// Two buttons with one element id (a Remove in each of two boxes,
/// neither with an id of its own) are found; with ids of their own,
/// not.
#[test]
fn controls_with_one_id_are_found() {
    let mut p = Parts { controls: vec![button("Remove", 20.0, "[Remove]"), button("Remove", 200.0, "[Remove]")], ..Parts::default() };
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "same-id").count();
    assert_eq!(found(&p), 1);
    p.controls[1].element = Some("[face-remove]".into());
    assert_eq!(found(&p), 0);
}

/// A control is judged by the one directly over it: two a couple of
/// points apart with a control between them (Activity Monitor in a
/// vertical third: its search field between the pop-up of its pages
/// and its filters, set in two points to put their words over its
/// list's) aren't "almost lined up"; with nothing between, they are.
#[test]
fn a_control_between_two_parts_their_column() {
    let found = |p: &Parts| review(p, 400.0, 300.0, 2.0).into_iter().filter(|f| f.kind == "control-edges").count();
    let menu = |name: &str, x: f32, y: f32| {
        let mut c = button(name, x, &format!("[{name}]"));
        c.role = "ComboBox".into();
        c.rect = Rect::from_min_max(pos2(x, y), pos2(x + 96.0, y + 24.0));
        c
    };
    let mut search = button("Search", 40.0, "[search]");
    search.role = "TextInput".into();
    search.rect = Rect::from_min_max(pos2(40.0, 56.0), pos2(330.0, 72.0));
    let p = Parts { controls: vec![menu("Section", 16.0, 20.0), search, menu("User", 18.0, 84.0)], ..Parts::default() };
    assert_eq!(found(&p), 0, "the search field between");
    let p = Parts { controls: vec![menu("Section", 16.0, 20.0), menu("User", 18.0, 84.0)], ..Parts::default() };
    assert_eq!(found(&p), 1, "nothing between");
}
