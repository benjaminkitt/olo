use super::*;
use crate::lint::{DRAWN_GUARD, Lint, drawn};

struct LiveRows {
    list: ListModel,
    ranks: [u32; 3],
}

impl View for LiveRows {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.list.sort_rows(cx, self.ranks.len(), |row, _| SortKey::Rank(self.ranks[row]));
        let columns = [Column::new("Name", 120.0), Column::new("Rank", 80.0)];
        let list = ColumnListView::new(cx, "live-rows", &self.list, columns, self.ranks.len(), |v: &Self, cell, g| {
            let row = v.list.app_row(cell.row);
            if cell.column == 0 {
                let name = ["Kim", "Sam", "Zoe"][row];
                cell.link(g, name, name, name);
            } else {
                cell.text(g, v.ranks[row].to_string());
            }
        })
        .on_open(|row, cx| cx.window_state::<Vec<usize>>().push(*row))
        .on_link(|(row, _), cx| cx.window_state::<Vec<usize>>().push(*row));
        div().size_full().child(list)
    }
}

fn live_rows() -> crate::WindowHandle<LiveRows> {
    crate::open_window(crate::WindowOptions::new("Names", 320.0, 160.0), |_| {
        let list = ListModel::new(true);
        list.state_mut().sort = Some((1, true));
        list.select_row(0);
        LiveRows { list, ranks: [1, 2, 3] }
    })
}

#[test]
fn a_scrolled_list_checks_row_spacing_apart_from_its_header() {
    struct Shortcuts(ListModel);
    impl View for Shortcuts {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let columns = [Column::new("Command", 140.), Column::new("Key", 120.)];
            let list = ColumnListView::new(cx, "shortcuts", &self.0, columns, 30, |_: &Self, cell, g| {
                if cell.column == 0 {
                    cell.text(g, format!("Action {}", cell.row));
                } else {
                    if cell.row == 4 {
                        cell.bounds.origin.y += px(2.);
                    }
                    cell.text(g, format!("Key {}", cell.row));
                }
            })
            .row_height(26.);
            div().size_full().child(list)
        }
    }

    let _lint = Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Shortcuts", 320., 240.), |_| Shortcuts(ListModel::new(false)));
    drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Shortcuts, cx| v.0.scroll().set_offset(cx, point(px(0.), px(-20.)))).unwrap();
    });
    let findings = drawn(&window, |cx| crate::review::review_window(cx, false).0.findings);
    window.close();
    let gaps = findings.iter().filter(|f| f.kind == "uneven-rows").map(|f| f.text.as_str()).collect::<Vec<_>>();
    assert!(gaps.iter().any(|s| s.contains("Key 4")), "missed the displaced key in the list: {gaps:?}");
    assert!(gaps.iter().all(|s| s.contains("Key 4")), "the fixed header moved with the rows: {gaps:?}");
}

#[test]
fn a_sort_between_clicks_opens_only_a_row_that_stayed_put() {
    let _lint = Lint::new();
    let window = live_rows();
    let at = drawn(&window, |cx| cx.update_main_view(|v: &mut LiveRows, _| v.list.row_bounds(0).center()).unwrap());
    let click = |count| {
        for down in [true, false] {
            drawn(&window, move |cx| cx.headless_clicks(at, MouseButton::Left, down, Default::default(), count)).recv_timeout(DRAWN_GUARD).unwrap();
        }
    };
    // First Sam replaces Kim at the top. Then Kim and Zoe trade places
    // below Sam while both clicks still land on Sam.
    for (other, expected) in [(1, vec![]), (2, vec![0])] {
        click(1);
        window.update(move |v, cx| {
            v.ranks.swap(0, other);
            cx.invalidate();
        });
        assert_eq!(drawn(&window, |cx| cx.update_main_view(|v: &mut LiveRows, _| v.list.app_row(0)).unwrap()), 1);
        click(2);
        let opened = drawn(&window, |cx| std::mem::take(cx.window_state::<Vec<usize>>()));
        assert_eq!(opened, expected);
    }
    window.close();
}

#[test]
fn a_held_press_never_selects_or_opens_the_replacement_row() {
    let _lint = Lint::new();
    let window = live_rows();
    // Hold the button on Kim while the ranks change. With no
    // change in rank, cancel the press explicitly.
    let press = |clicks, link, swap: Option<(usize, usize)>| {
        let at = drawn(&window, move |cx| {
            cx.update_main_view(|v: &mut LiveRows, _| {
                let row = v.list.shown_row(0).unwrap();
                let mut at = v.list.row_bounds(row).center();
                if link {
                    at.x = v.list.first_link(row).unwrap().1.x + px(2.0);
                }
                at
            })
            .unwrap()
        });
        if clicks > 1 {
            for down in [true, false] {
                drawn(&window, move |cx| cx.headless_clicks(at, MouseButton::Left, down, Default::default(), 1)).recv_timeout(DRAWN_GUARD).unwrap();
            }
        }
        let button = |down| drawn(&window, move |cx| cx.headless_clicks(at, MouseButton::Left, down, Default::default(), clicks)).recv_timeout(DRAWN_GUARD).unwrap();
        button(true);
        window.update(move |v, cx| {
            if let Some((a, b)) = swap {
                v.ranks.swap(a, b);
            } else {
                v.list.cancel_row_press();
            }
            cx.invalidate();
        });
        button(false);
        drawn(&window, |cx| {
            let selected = cx.update_main_view(|v: &mut LiveRows, _| v.list.selected_row()).unwrap();
            (selected, std::mem::take(cx.window_state::<Vec<usize>>()))
        })
    };
    for (clicks, link) in [(1, false), (2, false), (1, true)] {
        assert_eq!(press(clicks, link, Some((0, 1))), (Some(0), vec![]));
    }
    // Kim stays in the middle while Sam and Zoe trade places.
    assert_eq!(press(2, false, Some((1, 2))), (Some(0), vec![1]));
    assert_eq!(press(1, true, Some((1, 2))), (Some(0), vec![1]));
    assert_eq!(press(1, true, None), (Some(0), vec![]));
    window.close();
}

#[test]
fn shrinking_a_list_leaves_no_removed_row_to_open_or_select_again() {
    struct Results {
        list: ListModel,
        rows: usize,
    }
    impl View for Results {
        type Message = ();
        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let list = ColumnListView::new(cx, "results", &self.list, [Column::new("Name", 180.0)], self.rows, |_: &Self, cell, g| {
                cell.text(g, ["Kim", "Sam", "Zoe"][cell.row]);
            })
            .on_open(|row, cx| cx.window_state::<Vec<usize>>().push(*row));
            div().size_full().child(list)
        }
    }
    let _lint = Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Results", 320.0, 160.0), |_| Results { list: ListModel::new(true), rows: 3 });
    let choose_last = || {
        window.update(|v, cx| {
            v.rows = 3;
            v.list.state_mut().select(2);
            v.list.focus(cx);
            cx.invalidate();
        })
    };
    let filter = || {
        window.update(|v, cx| {
            v.rows = 1;
            v.list.state_mut().selected.clear();
            cx.invalidate();
        })
    };
    let enter = || drawn(&window, |cx| cx.headless_key("enter")).recv_timeout(DRAWN_GUARD).unwrap();
    choose_last();
    enter();
    filter();
    enter();
    let opened = drawn(&window, |cx| cx.window_state::<Vec<usize>>().clone());

    choose_last();
    let at = drawn(&window, |cx| cx.update_main_view(|v: &mut Results, _| v.list.row_bounds(0).center()).unwrap());
    let shift = crate::Modifiers { shift: true, ..Default::default() };
    drawn(&window, move |cx| cx.headless_button_with(at, MouseButton::Left, true, shift)).recv_timeout(DRAWN_GUARD).unwrap();
    filter();
    let moved = point(at.x + px(15.0), at.y);
    drawn(&window, move |cx| cx.headless_move(moved, Some(MouseButton::Left), shift)).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, move |cx| cx.headless_button(moved, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();
    let selected = drawn(&window, |cx| cx.update_main_view(|v: &mut Results, _| v.list.selected_rows()).unwrap());
    window.close();
    assert_eq!((opened, selected), (vec![2], vec![]));
}

#[test]
fn a_selection_band_keeps_the_same_rows_when_they_move() {
    let _lint = Lint::new();
    let window = live_rows();
    let at = drawn(&window, |cx| cx.update_main_view(|v: &mut LiveRows, _| v.list.row_bounds(1).center()).unwrap());
    let moved = point(at.x + px(15.0), at.y);
    let shift = crate::Modifiers { shift: true, ..Default::default() };
    drawn(&window, move |cx| cx.headless_button_with(at, MouseButton::Left, true, shift)).recv_timeout(DRAWN_GUARD).unwrap();
    window.update(|v, cx| {
        v.ranks.swap(0, 2);
        cx.invalidate();
    });
    drawn(&window, move |cx| cx.headless_move(moved, Some(MouseButton::Left), shift)).recv_timeout(DRAWN_GUARD).unwrap();
    drawn(&window, move |cx| cx.headless_button(moved, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();
    let selected = drawn(&window, |cx| cx.update_main_view(|v: &mut LiveRows, _| v.list.selected_rows()).unwrap());
    window.close();
    assert_eq!(selected, [1, 0]);
}

#[test]
fn moving_the_pressed_row_erases_an_already_drawn_band_before_release() {
    use olo_kit_base::layout_review::Parts;
    let _lint = Lint::new();
    let original = theme::palette();
    for (_, palette) in crate::lint::looks() {
        theme::set_palette(palette);
        let window = live_rows();
        for &scale in crate::lint::SCALES {
            drawn(&window, move |cx| cx.set_headless_scale(scale));
            crate::lint::until_drawn(&window, "the list at the new scale", move |_, cx| cx.scale_factor() == scale);
            let at = drawn(&window, |cx| cx.update_main_view(|v: &mut LiveRows, _| v.list.row_bounds(0).center()).unwrap());
            let to = point(at.x + px(40.0), at.y + px(24.0));
            drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(DRAWN_GUARD).unwrap();
            // Record only what repaints. A full refresh would erase a stale band.
            drawn(&window, move |cx| {
                cx.set_paint_ext(Some(Box::new(Parts::default())));
                cx.headless_move(to, Some(MouseButton::Left), Default::default())
            })
            .recv_timeout(DRAWN_GUARD)
            .unwrap();
            let before = drawn(&window, |cx| cx.set_paint_ext(Some(Box::new(Parts::default()))).unwrap().downcast::<Parts>().unwrap());
            let band = before.fills.iter().find(|f| (f.rect.width() - 40.0).abs() < 0.1 && (f.rect.height() - 24.0).abs() < 0.1).expect("painted selection band");
            window.update(|v, cx| {
                v.ranks.swap(0, 2);
                cx.invalidate();
            });
            let after = drawn(&window, |cx| cx.set_paint_ext(None).unwrap().downcast::<Parts>().unwrap());
            assert!(after.scrolls.iter().any(|r| r.contains(band.rect.center())), "the overlay still shows the old band");
            assert!(!after.fills.iter().any(|f| f.rect == band.rect));
            drawn(&window, move |cx| cx.headless_button(to, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();
        }
        window.close();
    }
    theme::set_palette(original);
}

#[test]
fn an_empty_list_exposes_its_message_until_rows_arrive() {
    struct Results {
        list: ListModel,
        rows: usize,
    }
    impl View for Results {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let rows = ColumnListView::new(cx, "matches", &self.list, [Column::new("Name", 160.0)], self.rows, |_: &Self, cell, g| cell.text(g, "Map.txt")).empty_text("No matching files or folders.");
            div().size_full().child(rows)
        }
    }

    let _lint = Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Files", 320.0, 160.0), |_| Results { list: ListModel::new(false), rows: 0 });
    let nodes = || drawn(&window, |cx| crate::agent::tree(cx).nodes);
    let initial = nodes();
    let label = initial.iter().find(|n| n.role == "Label" && n.name.as_deref() == Some(crate::words::tr("No matching files or folders."))).unwrap();
    assert!(label.width > 0.0 && label.height > 0.0 && !label.clickable);
    assert!(!initial.iter().any(|n| n.role == "Row"));
    window.update(|view, cx| {
        view.rows = 1;
        cx.invalidate();
    });
    let loaded = nodes();
    assert!(loaded.iter().any(|n| n.role == "Row" && n.name.as_deref() == Some("Map.txt")));
    assert!(!loaded.iter().any(|n| n.name == label.name));
    window.close();
}

#[test]
fn sorting_a_numeric_column_keeps_its_title_over_the_numbers() {
    struct Files(ListModel);

    impl View for Files {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let columns = [Column::new("Name", 100.), Column::new("Size", 96.).right(), Column::new("Remaining", 24.).right(), Column::new("Kind", 90.)];
            let list = ColumnListView::new(cx, "numeric-headings", &self.0, columns, 1, |_: &Self, cell, g| {
                cell.text(g, ["Notes", "218", "4", "Text"][cell.column]);
            })
            .on_sort(|_, _| {});
            div().size_full().child(list)
        }
    }

    let _lint = Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Files", 371., 128.), |_| Files(ListModel::new(false)));
    let headers = || drawn(&window, |cx| crate::agent::tree(cx).nodes.into_iter().filter(|n| n.role == "ColumnHeader").collect::<Vec<_>>());
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        drawn(&window, move |cx| cx.set_headless_scale(scale));
        crate::lint::until_drawn(&window, "the scaled list", move |_, cx| cx.scale_factor() == scale);
        for (column, direction) in [(0, "ascending"), (1, "ascending"), (1, "descending"), (2, "ascending")] {
            let header = &headers()[column];
            let at = point(px(header.x + header.width / 2.), px(header.y + header.height / 2.));
            drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(DRAWN_GUARD).unwrap();
            let fields = headers();
            assert_eq!(fields[column].value.as_deref(), Some(direction));
            let (lines, cuts) = drawn(&window, |cx| (crate::review::drawn_text(cx), cx.cut_texts()));
            let bounds = |label: &str| lines.iter().find(|line| line.label == label).unwrap_or_else(|| panic!("missing {label} in {lines:?}")).rect;
            let name = bounds(fields[0].name.as_deref().unwrap());
            let size = bounds(fields[1].name.as_deref().unwrap());
            assert_eq!(name.left(), bounds("Notes").left());
            assert!((size.right() - bounds("218").right()).abs() * scale <= 1., "misaligned Size at {scale}× sorting column {column} {direction}: {lines:?}");
            if column == 2 {
                // At the divider's minimum width the arrow fits alone.
                let tiny = &fields[2];
                assert!(cuts.iter().any(|(_, title)| Some(title.as_ref()) == tiny.name.as_deref()));
                assert!(!lines.iter().any(|line| line.middle < tiny.y + tiny.height && line.rect.left() < tiny.x + tiny.width && line.rect.right() > tiny.x));
            }
        }
    }
    window.close();
}

#[test]
fn a_column_divider_keeps_dragging_when_the_rows_change() {
    let _lint = Lint::new();
    let window = live_rows();
    let heading = || drawn(&window, |cx| crate::agent::tree(cx).nodes.into_iter().find(|n| n.role == "ColumnHeader").unwrap());
    let name = heading();
    let at = point(px(name.x + name.width), px(name.y + name.height / 2.0));
    let drag = |from, to| {
        drawn(&window, move |cx| cx.headless_button(from, MouseButton::Left, true)).recv_timeout(DRAWN_GUARD).unwrap();
        window.update(|v, cx| {
            v.list.cancel_row_press();
            v.ranks.swap(0, 1);
            cx.invalidate();
        });
        drawn(&window, move |cx| cx.headless_move(to, Some(MouseButton::Left), Default::default())).recv_timeout(DRAWN_GUARD).unwrap();
        drawn(&window, move |cx| cx.headless_button(to, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();
    };
    drag(at, point(at.x + px(30.0), at.y));
    assert_eq!(heading().width, name.width + 30.0);
    drag(point(px(name.x + 20.0), at.y), point(px(name.x + 280.0), at.y));
    assert_eq!(heading().name.as_deref(), Some(crate::words::tr("Rank")));
    window.close();
}

#[test]
fn scrolling_and_resizing_keep_a_title_above_its_values() {
    struct Sites {
        list: ListModel,
        width: f32,
    }
    impl View for Sites {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let columns = [Column::new("Species", 160.), Column::new("Site", 110.), Column::new("Date of the last winter survey by the river", 160.)];
            let list = ColumnListView::new(cx, "survey-sites", &self.list, columns, 1, |_: &Self, cell, g| {
                cell.text(g, ["Heron", "Willow Marsh", "March 12"][cell.column]);
            })
            .on_sort(|_, _| {});
            div().size_full().child(div().w(px(self.width)).h_full().child(list))
        }
    }

    let _lint = Lint::new();
    let window = crate::open_window(crate::WindowOptions::new("Survey", 390., 160.), |_| Sites { list: ListModel::new(false), width: 360. });
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        drawn(&window, move |cx| cx.set_headless_scale(scale));
        // Sorting must preserve the same scroll offset and snapped inset.
        for (width, sort) in [(286., None), (286., Some((1, true))), (360., None), (360., Some((1, false)))] {
            window.update(move |v, cx| {
                v.width = width;
                v.list.state_mut().sort = sort;
                cx.invalidate();
            });
            crate::lint::settle(&window);
            window.update(|v, cx| v.list.scroll().set_offset(cx, point(px(-23.08), px(0.))));
            crate::lint::settle(&window);
            let text = drawn(&window, crate::review::drawn_text);
            let left = |label: &str| text.iter().find(|t| t.label == label).unwrap().left;
            assert!((left(crate::words::tr("Site")) - left("Willow Marsh")).abs() < 0.01, "scale {scale}, width {width}, sort {sort:?}, {text:?}");
        }
    }
    window.close();
}

#[test]
fn a_table_keeps_its_layout_across_languages_and_untitled_columns() {
    const TEST: &str = "widgets::list::live_tests::a_table_keeps_its_layout_across_languages_and_untitled_columns";
    // Run the table twice so the English app can only get the arrangement from disk.
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let run = |language: &str| {
        crate::lint::own_program_with(TEST, |child| {
            child.env_remove("WAYLAND_DISPLAY").env_remove("WAYLAND_SOCKET").env("OLO_HEADLESS", "1").env("OLO_LANGUAGE", language);
            child.env("HOME", &root).env("XDG_STATE_HOME", &root).env("XDG_CONFIG_HOME", &root);
        })
    };
    if run("de").is_some() {
        run("en").unwrap();
        return;
    }

    struct Activity {
        list: ListModel,
        markers: bool,
        wide: bool,
    }

    impl View for Activity {
        type Message = ();

        fn body(&mut self, cx: &mut Cx<Self>) -> Element {
            let mut columns = Vec::new();
            if self.markers {
                columns.extend([Column::new("", 14.).no_sort(), Column::new("", 24.).no_sort()]);
            }
            columns.push(Column::new("What", 90.));
            if self.wide {
                columns.push(Column::new("Who", 96.));
            }
            columns.push(Column::new("When", 86.));
            let list = ColumnListView::new(cx, "activity-items", &self.list, columns, 1, |this: &Self, cell, g| {
                let i = if this.markers { cell.column } else { cell.column + 2 };
                cell.text(g, ["", "", "Build", if this.wide { "Sam" } else { "Today" }, "Today"][i]);
            });
            div().size_full().child(list)
        }
    }

    // An older release saved the German headings, with one width shared by the two blank ones.
    olo_kit_base::keys::set_app_id("olo.columns-test");
    let state = std::path::PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap());
    assert!(state.is_absolute());
    assert_eq!(olo_xdg::state_dir(), state.join("olo"));
    let first_run = std::env::var("OLO_LANGUAGE").unwrap() == "de";
    if first_run {
        let path = state.join("olo/tables/olo.columns-test.json");
        olo_kit_base::store::write(&path, br#"{"activity-items":{"order":["","","Wer","Was","Wann"],"widths":{"":32,"Wer":118}}}"#).unwrap();
    }
    crate::kept::start(true);
    let _lint = Lint::new();
    crate::words::set("en");
    let window = crate::open_window(crate::WindowOptions::new("Activity", 460., 128.), move |_| Activity { list: ListModel::new(false), markers: !first_run, wide: true });
    let headers = |window: &crate::WindowHandle<Activity>| drawn(window, |cx| crate::agent::tree(cx).nodes.into_iter().filter(|n| n.role == "ColumnHeader").collect::<Vec<_>>());
    let layout = |window: &crate::WindowHandle<Activity>| {
        let h = headers(window);
        (h[0].width, h[1].width, h[2].name.as_deref().unwrap().to_owned(), h[2].width)
    };
    if !first_run {
        assert_eq!(layout(&window), (32., 52., "Who".to_owned(), 118.));
        window.close();
        return;
    }

    let drag = |at, to| {
        drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, true)).recv_timeout(DRAWN_GUARD).unwrap();
        drawn(&window, move |cx| cx.headless_move(to, Some(MouseButton::Left), Default::default())).recv_timeout(DRAWN_GUARD).unwrap();
        drawn(&window, move |cx| cx.headless_button(to, MouseButton::Left, false)).recv_timeout(DRAWN_GUARD).unwrap();
    };

    // Move Who while both blank columns are hidden and the German titles
    // have no match. Neither blank column should disappear from the layout.
    let h = &headers(&window)[1];
    let y = px(h.y + h.height / 2.);
    drag(point(px(h.x + 16.), y), point(px(h.x - 72.), y));
    assert_eq!(headers(&window)[0].name.as_deref(), Some("Who"));
    crate::words::set("de");
    window.update(|v, cx| {
        v.markers = true;
        v.wide = false;
        cx.invalidate();
    });
    crate::lint::settle(&window);

    // Widen the icon column while Who is hidden. The unread dot stays put.
    assert_eq!(layout(&window), (32., 32., "Was".to_owned(), 90.));
    let h = &headers(&window)[1];
    let at = point(px(h.x + h.width), px(h.y + h.height / 2.));
    drag(at, point(at.x + px(20.), at.y));
    window.update(|v, cx| {
        v.wide = true;
        cx.invalidate();
    });
    crate::lint::settle(&window);
    assert_eq!(layout(&window), (32., 52., "Wer".to_owned(), 118.));
    window.close();
    crate::kept::write();
    olo_kit_base::store::flush();
}
