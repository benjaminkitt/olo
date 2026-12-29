use super::*;
use crate::ui::preferences::book::{Item, Section};
use olo_kit::{lint, words};

const SPACING: &str = "client.setting.terminal.advanced_fonts.character_spacing";
const SIZE: &str = "client.setting.terminal.typography.size";
const FILL: &str = "client.setting.interface.tab_behavior.fill";
const ICONS: &str = "client.setting.interface.tabs.count";

fn fixture() -> Book {
    let mut sizing = Section { id: "sizing".into(), title: "Sizing".into(), category: "Typography".into(), items: Vec::new() };
    let mut other = Section { id: "other".into(), title: "Other".into(), category: "General".into(), items: Vec::new() };
    for s in SETTINGS.iter().rev() {
        let editor = match s.kind {
            Kind::Switch(_) => Editor::Switch,
            Kind::Choice(..) => Editor::Choice,
            Kind::Number(..) => Editor::Slider,
            Kind::Text(_) if s.group == "Themes" => Editor::Palette,
            Kind::Text(_) => Editor::Text,
            Kind::Status(_) => Editor::Channels,
        };
        let section = if [SPACING, SIZE].contains(&s.id) { &mut sizing } else { &mut other };
        section.items.push(Item { id: s.id.into(), label: s.title.into(), editor, keywords: String::new(), detail: String::new() });
    }
    Book { title: "Fixture".into(), search: "all".into(), sections: vec![other, sizing] }
}

#[test]
fn opening_preferences_keeps_the_queued_revert_point_after_the_opener_returns() {
    use crate::ui::automation::Permit;
    use std::sync::mpsc;
    let Some(_desk) = crate::ui::client_tests::Desk::open_otalk("ui::preferences::panel::tests::opening_preferences_keeps_the_queued_revert_point_after_the_opener_returns") else {
        return;
    };
    install(Ok(fixture())).unwrap();
    let wait = Duration::from_secs(8);
    let (resume, paused) = mpsc::channel();
    let (started, ready) = mpsc::channel();
    enqueue(
        Box::new(move |model| {
            started.send(()).unwrap();
            paused.recv_timeout(wait).unwrap();
            model.apply(SIZE, &json!({"value":17}))?;
            Ok((Effect::None, Value::Null))
        }),
        Box::new(|result| {
            result.unwrap();
        }),
    )
    .unwrap();
    ready.recv_timeout(wait).unwrap();
    let (opener, request) = Permit::test(std::time::Instant::now() + wait);
    opener.invoke(|| open(Some(SIZE))).unwrap().unwrap();
    // The panel is open, but the edit queued before it is still saving.
    request.cancel();
    resume.send(()).unwrap();
    let (tx, rx) = mpsc::channel();
    enqueue(
        Box::new(|model| {
            assert_eq!(model.number(SIZE), 17.);
            assert!(!model.changed(SIZE), "Revert must start with the preceding write");
            model.apply(SIZE, &json!({"value":19}))?;
            assert!(model.changed(SIZE));
            model.revert(SIZE)?;
            Ok((Effect::None, model.read(SIZE).unwrap()))
        }),
        Box::new(move |result| tx.send(result).unwrap()),
    )
    .unwrap();
    assert_eq!(rx.recv_timeout(wait).unwrap().unwrap().as_f64(), Some(17.));
}

#[test]
fn reduce_motion_explains_the_override_at_both_panel_sizes() {
    let test = "ui::preferences::panel::tests::reduce_motion_explains_the_override_at_both_panel_sizes";
    if !crate::ui::client_tests::isolated(test, false) {
        return;
    }
    let _lint = lint::Lint::new();
    let layout = Arc::new(Layout::new(fixture()).unwrap());
    let spec = options(&layout);
    let index = layout.entries.iter().position(|e| e.setting.id == "client.setting.interface.animation.style").unwrap();
    for (width, height) in [spec.size, spec.min_size.unwrap()] {
        let layout = layout.clone();
        let window = olo_kit::open_window(WindowOptions::new("Preferences", width, height), move |cx| Panel::new(layout, Some(index), cx));
        let mut value = None;
        for reduced in [false, true, false] {
            olo_kit::set_reduce_motion(reduced);
            olo_kit::refresh_all_windows();
            let nodes = lint::drawn(&window, |cx| agent::tree(cx).nodes);
            let warning = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref() == Some(words::tr("Reduce motion is on in Appearance.")) && !n.offscreen);
            assert_eq!(warning.is_some(), reduced, "{width} × {height}: {nodes:?}");
            let row = nodes.iter().find(|n| n.role == "Row" && n.selected == Some(true) && !n.offscreen).unwrap();
            let editor = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(words::tr("Animation")) && !n.offscreen).unwrap();
            assert!(editor.enabled && row.height > 0. && row.y + row.height <= editor.y);
            assert_eq!(&editor.value, &*value.get_or_insert_with(|| editor.value.clone()));
            if let Some(warning) = warning {
                assert!(row.y + row.height <= warning.y && warning.y + warning.height <= editor.y);
            }
        }
        window.close();
    }
}

#[test]
fn search_leaves_room_for_the_selected_row_and_its_editor() {
    let test = "ui::preferences::panel::tests::search_leaves_room_for_the_selected_row_and_its_editor";
    if !crate::ui::client_tests::isolated(test, false) {
        return;
    }
    let _lint = lint::Lint::new();
    let mut book = fixture();
    let item = book.sections.iter_mut().flat_map(|s| &mut s.items).find(|item| item.id == ICONS).unwrap();
    item.editor = Editor::try_from("tab_icons").unwrap();
    let layout = Arc::new(Layout::new(book).unwrap());
    let spec = options(&layout);
    assert_eq!(spec.keep_size.as_ref().map(|s| s.as_str()), Some("rex-client-preferences"));
    assert!(spec.floating && spec.keep_position);
    for (width, height) in [spec.size, spec.min_size.unwrap()] {
        let layout = layout.clone();
        let window = olo_kit::open_window(WindowOptions::new("Preferences", width, height), move |cx| Panel::new(layout, None, cx));
        let nodes = || lint::drawn(&window, |cx| agent::tree(cx).nodes);
        let key = |key: &'static str| lint::drawn(&window, move |cx| cx.headless_key(key)).recv_timeout(Duration::from_secs(5)).unwrap();
        for setting in SETTINGS {
            let id = setting.id;
            let (role, label) = match setting.kind {
                Kind::Choice(..) => ("ComboBox", setting.title),
                Kind::Status(_) => ("ComboBox", "Alert sound"),
                Kind::Text(_) => ("TextInput", setting.title),
                Kind::Switch(_) => ("CheckBox", setting.title),
                Kind::Number(..) => ("Slider", setting.title),
            };
            lint::drawn(&window, move |cx| {
                cx.update_main_view(|v: &mut Panel, cx| {
                    v.search.focus(cx);
                    v.search.update(cx, |f, cx| f.replace_all(id, cx));
                })
                .unwrap();
            });
            let controls = nodes();
            let find = |role: &str, label: &'static str| {
                controls
                    .iter()
                    .find(|n| n.role == role && n.name.as_deref() == Some(words::tr(label)) && !n.offscreen)
                    .unwrap_or_else(|| panic!("Missing {label} at {width} × {height} for {id}: {controls:?}"))
            };
            let search = find("TextInput", "Find a setting");
            let row = controls.iter().find(|n| n.role == "Row" && n.selected == Some(true) && !n.offscreen).unwrap();
            let editor = find(role, label);
            assert!(editor.enabled, "{id} has no enabled editor");
            if matches!(setting.kind, Kind::Number(..)) {
                let reading = editor.value.as_deref().unwrap();
                assert!(row.name.as_deref().unwrap().split("  ").any(|s| s == reading), "{id}: {row:?} shows another reading than {editor:?}");
                let display = controls.iter().find(|n| n.role == "Label" && !n.offscreen && n.name.as_deref() == Some(reading)).expect("a reading next to the slider");
                assert!(display.x >= editor.x + editor.width && display.y < editor.y + editor.height && display.y + display.height > editor.y);
                let ink = lint::drawn(&window, olo_kit::review::drawn_text);
                let readings = ink.iter().filter(|t| t.label == reading && t.middle >= editor.y && t.middle < editor.y + editor.height).count();
                assert_eq!(readings, 1, "{id} must paint its value once next to the track");
            }
            if id == "client.setting.remote_hosts.ssh.custom_path" {
                let provider = find("ComboBox", "Socket for");
                assert!(provider.width > 0. && provider.x + provider.width <= editor.x);
                assert!(editor.x + editor.width <= find("Button", "Apply").x);
            }
            if setting.group == "Themes" && matches!(setting.kind, Kind::Text(_)) {
                find("Button", "Import Theme…");
            }
            assert_eq!(search.height, m::CONTROL_HEIGHT);
            assert!(search.y + search.height <= row.y && row.y + row.height <= editor.y, "{id}: {controls:?}");
            assert!(editor.width > 0. && editor.height > 0., "{id} has a collapsed editor");
            let revert = find("Button", "Revert");
            assert!(revert.y >= editor.y + editor.height);
            if id == ICONS {
                let requested = otalk::current().number(id) as usize;
                let mut right = 0.;
                for (name, cap) in [("Top", 5), ("Left", 3)] {
                    let sample = find("Image", name);
                    assert_eq!(sample.value.as_deref(), Some(requested.min(cap).to_string().as_str()));
                    assert!(!sample.clickable && sample.width > 0. && sample.height >= 16.);
                    assert!(sample.y >= editor.y + editor.height && sample.y + sample.height <= revert.y);
                    assert!(sample.x >= right && sample.x + sample.width <= width);
                    right = sample.x + sample.width;
                }
            }
            find("ComboBox", "Section");
            let scope = find("ComboBox", "Scope");
            if matches!(setting.kind, Kind::Text(_)) {
                let apply = find("Button", "Apply");
                let gap = scope.y - (apply.y + apply.height);
                assert!(gap >= m::SECTION - 0.5, "{id} leaves only {gap} pt after Apply at {width} × {height}");
                assert!(scope.y + scope.height <= height, "{id} clips the scope picker");
            }
            if id == SIZE || id == SPACING {
                if id == SPACING {
                    assert_eq!(editor.height, m::CONTROL_HEIGHT);
                    assert_eq!(editor.value.as_deref(), Some("0"));
                }
                key("enter");
                key("tab");
                assert!(nodes().iter().any(|n| n.role == role && n.name.as_deref() == Some(words::tr(label)) && n.focused));
            }
        }
        window.close();
    }
}

#[test]
fn the_socket_editor_keeps_drafts_and_late_replies_with_their_provider() {
    let test = "ui::preferences::panel::tests::the_socket_editor_keeps_drafts_and_late_replies_with_their_provider";
    let Some(_desk) = crate::ui::client_tests::Desk::open_otalk(test) else { return };
    let root = crate::test_dir::with_limit("rex-names-", 87);
    let custom = root.path().join("custom.sock");
    let named = root.path().join("named.sock");
    drop(std::os::unix::net::UnixDatagram::bind(&named).unwrap());
    otalk::update(|model| model.apply(agents::SOCKET, &json!({"value":custom}))).unwrap();
    install(Ok(fixture())).unwrap();
    open(Some(agents::SOCKET)).unwrap();
    let window = PANEL.lock().unwrap().window.clone().unwrap();
    let path = named.to_str().unwrap().to_owned();
    lint::drawn(&window, move |cx| {
        cx.update_main_view(|v: &mut Panel, cx| {
            v.select_socket(1, cx);
            assert!(v.field.read(cx).text().is_empty());
            v.field.update(cx, |f, cx| f.replace_all(&path, cx));
            v.accept(cx);
            v.select_socket(2, cx);
            assert!(v.field.read(cx).text().is_empty());
            v.field.update(cx, |f, cx| f.replace_all("unfinished", cx));
            v.message(Event::Finished(agents::SOCKET, Some("1password"), Err("late".into())), cx);
            assert!(v.problem.is_none());
            assert_eq!(v.field.read(cx).text(), "unfinished");
        })
        .unwrap();
    });
    // Wait behind Apply in the same queue without changing any setting.
    let (send, done) = std::sync::mpsc::channel();
    enqueue(Box::new(|_| Ok((Effect::None, Value::Null))), Box::new(move |result| send.send(result).unwrap())).unwrap();
    done.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    let rows = bridge::snapshot().unwrap();
    let row = rows.iter().find(|row| row.id == agents::AGENT).unwrap();
    assert_eq!(row.choices, ["system", "1password", "custom"]);
    assert_eq!(otalk::current().text(agents::AGENT), "system");
    assert_eq!(otalk::current().provider_socket("bitwarden"), "");
    let text = lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Panel, cx| {
            let mut text = Vec::new();
            for index in [2, 1, 0] {
                v.select_socket(index, cx);
                text.push(v.field.read(cx).text().to_owned());
            }
            text
        })
        .unwrap()
    });
    assert_eq!(text, ["unfinished", named.to_str().unwrap(), custom.to_str().unwrap()]);
    window.close();
}

#[test]
fn defaults_and_revert_use_the_whole_group_even_with_one_search_result() {
    let layout = Layout::new(fixture()).unwrap();
    let selected = Index::new(&layout).matches(&layout, None, SPACING)[0];
    let font = "client.setting.terminal.typography.font";
    let mut model = SettingsModel::from_native(&Settings::default());
    model.apply(SIZE, &json!({"value":16})).unwrap();
    model.begin_edit();
    model.apply(FILL, &json!({"value":true})).unwrap();
    model.apply(font, &json!({"value":"Mono"})).unwrap();
    assert_eq!(Scope::Setting.enabled(&layout, selected, &model), (false, false));
    assert_eq!(Scope::Group.enabled(&layout, selected, &model), (true, false));
    assert_eq!(Scope::All.enabled(&layout, selected, &model), (true, true));
    let reset = |model: &mut SettingsModel, revert: bool, scope: Scope| {
        scope.edit(&layout, selected, revert)(model).unwrap();
    };
    reset(&mut model, false, Scope::Group);
    assert_eq!(Scope::Group.enabled(&layout, selected, &model), (false, true));
    assert_eq!(model.value(FILL), true);
    assert_eq!(model.value(font), "Mono");
    reset(&mut model, true, Scope::Group);
    assert_eq!(model.value(SIZE).as_f64(), Some(16.));
    assert_eq!(model.value(FILL), true);
    reset(&mut model, false, Scope::All);
    assert_eq!(Scope::All.enabled(&layout, selected, &model), (false, true));
    reset(&mut model, true, Scope::All);
    assert_eq!(model.value(SIZE).as_f64(), Some(16.));
    assert_eq!(model.value(FILL), false);
    assert_eq!(Scope::All.enabled(&layout, selected, &model), (true, false));
}

#[test]
fn importing_a_theme_reveals_the_matching_palette_and_preserves_the_other() {
    let mut model = SettingsModel::from_native(&Settings::default());
    let dark = "client.setting.themes.dark.palette";
    let light = "client.setting.themes.light.palette";
    let dir = tempfile::tempdir().unwrap();
    for (name, color, id) in [("Day", "#ffffff", light), ("Night", "#111111", dark)] {
        let file = dir.path().join(name);
        std::fs::write(&file, format!("background = {color}\nforeground = #555555")).unwrap();
        let (effect, changed) = theme_edit(model.review_import(&file).unwrap())(&mut model).unwrap();
        assert_eq!(effect, Effect::Palette);
        assert_eq!(changed, id);
    }
    assert_eq!(model.value(light), "Day");
    assert_eq!(model.value(dark), "Night");
    let (_, revealed) = theme_edit(model.review_import(&dir.path().join("Day")).unwrap())(&mut model).unwrap();
    assert_eq!(revealed, light, "Selecting the same file from Dark colors still reveals Light colors");
}

#[test]
fn a_late_import_keeps_the_active_edit_and_clears_only_its_own_error() {
    let test = "ui::preferences::panel::tests::a_late_import_keeps_the_active_edit_and_clears_only_its_own_error";
    if !crate::ui::client_tests::isolated(test, false) {
        return;
    }
    let _lint = lint::Lint::new();
    let layout = Arc::new(Layout::new(fixture()).unwrap());
    let light = "client.setting.themes.light.palette";
    let dark = "client.setting.themes.dark.palette";
    let row = layout.position(light).unwrap();
    let window = olo_kit::open_window(options(&layout), move |cx| Panel::new(layout, Some(row), cx));
    lint::drawn(&window, move |cx| {
        cx.update_main_view(|v: &mut Panel, cx| {
            v.importing = Some(light);
            v.message(Event::Imported(Err("Invalid file".into())), cx);
            assert!(v.import_problem.is_some());
            v.problem = Some("Incomplete color".into());
            v.importing = Some(light);
            v.message(Event::Imported(Ok(json!(light))), cx);
            assert!(v.import_problem.is_none());
            assert_eq!(v.problem.as_deref(), Some("Incomplete color"));
            v.problem = None;

            let draft = "1=#032";
            v.importing = Some(light);
            v.field.update(cx, |field, cx| field.set_text(draft, cx));
            v.draft = Some(draft.into());
            v.message(Event::Imported(Ok(json!(dark))), cx);
            assert_eq!(v.selected, Some(row));
            assert_eq!(v.draft.as_deref(), Some(draft));
            assert_eq!(v.field.read(cx).text(), draft);

            v.importing = Some(light);
            v.message(Event::Select(dark), cx);
            v.message(Event::Imported(Err("Invalid file".into())), cx);
            assert!(v.importing.is_none() && v.import_problem.is_none());
            assert_eq!(v.selected, v.layout.position(dark));
            v.importing = Some(dark);
            v.message(Event::Imported(Ok(json!(light))), cx);
            assert_eq!(v.selected, Some(row));
        })
        .unwrap()
    });
    window.close();
}

#[test]
fn old_books_can_omit_the_new_time_limit_but_must_keep_the_confirmation_choice() {
    let mut legacy = fixture();
    for section in &mut legacy.sections {
        section.items.retain(|row| row.id != crate::settings::otalk::UNDO_LIMIT);
    }
    legacy.validate().unwrap();
    for section in &mut legacy.sections {
        section.items.retain(|row| row.id != "client.setting.interface.undo_close.confirm");
    }
    assert!(legacy.validate().is_err());
}

#[test]
fn searching_by_public_id_selects_the_corresponding_setting_first() {
    let layout = Layout::new(fixture()).unwrap();
    assert_eq!(layout.entries.iter().filter(|row| row.setting.id != crate::settings::otalk::UNDO_LIMIT).count(), 88);
    assert!(layout.position(crate::settings::otalk::UNDO_LIMIT).is_some());
    let mut search = Index::new(&layout);
    for item in SETTINGS {
        let found = search.matches(&layout, None, item.id);
        assert_eq!(found.len(), 1, "{}", item.id);
        assert_eq!(layout.item(found[0]).id, item.id);
    }
}

#[test]
fn developer_mode_filters_the_open_book_but_exact_ids_still_reach_an_experiment() {
    let test = "ui::preferences::panel::tests::developer_mode_filters_the_open_book_but_exact_ids_still_reach_an_experiment";
    let Some(desk) = crate::ui::client_tests::Desk::open_otalk(test) else { return };
    const MODE: &str = "client.setting.developer.mode.enabled";
    const ANCHOR: &str = "client.setting.developer.experimental.terminal_anchor";
    const SEARCH: &str = "client.setting.developer.experimental.new_quick_switcher";
    let toggle = |id: &'static str| {
        let run = lint::drawn(&desk.window, move |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.run_command(id, None, cx)).unwrap());
        desk.hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), run.finish()).await.unwrap().unwrap_or_else(|e| panic!("{}", e.message)) })
    };
    install(Ok(fixture())).unwrap();
    open(None).unwrap();
    let window = PANEL.lock().unwrap().window.clone().unwrap();
    let search = |query: &'static str| {
        lint::drawn(&window, move |cx| {
            cx.update_main_view(|v: &mut Panel, cx| {
                v.search.focus(cx);
                v.search.update(cx, |f, cx| f.replace_all(query, cx));
            })
            .unwrap();
        });
    };
    let results = || lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Panel, _| v.rows.iter().map(|&i| v.layout.entries[i].setting.id).collect::<Vec<_>>()).unwrap());
    assert!(results().contains(&MODE) && !results().contains(&ANCHOR) && !results().contains(&SEARCH));
    search("Combined search");
    assert_eq!(results(), [MODE]);
    assert!(lint::drawn(&window, |cx| agent::tree(cx).nodes).iter().any(|n| n.name.as_deref() == Some(words::tr("Turn on Developer mode to see experimental settings."))));
    assert_eq!(toggle(MODE), true);
    assert_eq!(results(), [SEARCH]);
    search("");
    assert!(results().contains(&ANCHOR) && results().contains(&SEARCH));
    search("Combined search");
    assert_eq!(toggle(MODE), false);
    assert_eq!(results(), [MODE]);
    assert_eq!(toggle(SEARCH), true);
    search(SEARCH);
    assert_eq!(results(), [SEARCH]);
    search(ANCHOR);
    assert_eq!(results(), [ANCHOR]);
    search("Combined search");
    assert_eq!(results(), [MODE]);
    assert_eq!(toggle(MODE), true);
    assert_eq!(results(), [SEARCH]);
    assert_eq!(otalk::current().value(SEARCH), true);
    window.close();
}

#[test]
fn the_book_rejects_unbound_rows_and_incompatible_editors() {
    let original = fixture();
    original.validate().unwrap();
    assert!(Editor::try_from("shell").is_err());
    for editor in ["text", "slider", "switch", "channels", "choice", "palette", "tab_icons"] {
        assert!(Editor::try_from(editor).is_ok());
    }
    let mut bad_metadata = original.clone();
    bad_metadata.sections[0].items[0].keywords = "a".repeat(513);
    assert!(bad_metadata.validate().is_err());
    bad_metadata.sections[0].items[0].keywords.clear();
    bad_metadata.sections[0].items[0].detail = "two\nlines".into();
    assert!(bad_metadata.validate().is_err());
    let mut missing = original.clone();
    missing.sections[0].items.pop();
    assert!(missing.validate().is_err());
    let mut duplicate = original.clone();
    duplicate.sections[0].items[0].id = SPACING.into();
    assert!(duplicate.validate().is_err());
    let mut bad = original.clone();
    bad.sections[1].items[0].editor = Editor::try_from("tab_icons").unwrap();
    assert!(bad.validate().is_err());
    bad.sections[1].items[0].editor = Editor::Palette;
    assert!(bad.validate().is_err());
    bad.sections[1].items[0].editor = Editor::Switch;
    assert!(bad.validate().is_err());
    let mut duplicate_section = original.clone();
    duplicate_section.sections[0].id = "sizing".into();
    assert!(duplicate_section.validate().is_err());
    let mut scope = original;
    scope.search = "missing".into();
    assert!(scope.validate().is_err());
}

#[test]
fn the_workspace_book_controls_scope_names_and_the_live_selection() {
    let test = "ui::preferences::panel::tests::the_workspace_book_controls_scope_names_and_the_live_selection";
    if !crate::ui::client_tests::isolated(test, false) {
        return;
    }
    let _lint = lint::Lint::new();
    let profile = crate::test_dir::new("rex-preferences-book-");
    let _app = crate::HostedRex::prepare(profile.path()).unwrap();
    assert!(open(None).is_err());
    let mut book = fixture();
    book.search = "sizing".into();
    book.sections[1].items[0].label = "Letter spacing".into();
    install(Ok(book.clone())).unwrap();
    open(None).unwrap();
    let window = PANEL.lock().unwrap().window.clone().unwrap();
    let nodes = || lint::drawn(&window, |cx| agent::tree(cx).nodes);
    let first = nodes();
    assert_eq!(first.iter().filter(|n| n.role == "Row").count(), 2);
    assert!(first.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Letter spacing")));
    lint::drawn(&window, |cx| {
        cx.update_main_view(|v: &mut Panel, cx| {
            v.field.focus(cx);
            v.field.update(cx, |f, cx| f.replace_all("1.25", cx));
        })
        .unwrap();
    });
    book.sections[1].items[0].label = "Cell spacing".into();
    book.sections[1].items.reverse();
    book.sections.reverse();
    install(Ok(book.clone())).unwrap();
    let after = nodes();
    assert!(after.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Cell spacing") && n.value.as_deref() == Some("1.25") && n.focused));
    assert_eq!(otalk::current().value(SPACING), "0");
    open(Some(FILL)).unwrap();
    assert!(nodes().iter().any(|n| n.role == "CheckBox" && n.name.as_deref() == Some(words::tr("Fill the tab strip"))));
    book.sections.clear();
    assert!(install(Ok(book)).is_err());
    assert!(open(None).is_err());
}

#[test]
fn search_ranks_labels_before_context_and_uses_the_current_book() {
    let mut book = fixture();
    let other = &mut book.sections[0];
    other.items[0].keywords = "garnet".into();
    other.items[1].detail = "A garnet with a polished surface.".into();
    other.items[2].label = "Garnet color".into();
    other.items[3].label = "Garnet".into();
    other.items[4].label = "Deep garnet".into();
    let sizing = &mut book.sections[1];
    sizing.category = "Jewelry".into();
    sizing.items[0].keywords = "garnet".into();
    let layout = Layout::new(book).unwrap();
    let mut search = Index::new(&layout);
    let target = layout.position(SPACING).unwrap();
    assert_eq!(search.matches(&layout, None, " GARNET "), [3, 2, 4, 0, 1, target]);
    assert_eq!(search.matches(&layout, Some(0), "garnet"), [3, 2, 4, 0, 1]);
    assert_eq!(search.matches(&layout, Some(1), "garnet"), [target]);
    assert_eq!(search.matches(&layout, None, "jewelry-garnet"), [target]);
    assert_eq!(search.matches(&layout, None, "polished garnet"), [1]);
    assert_eq!(search.matches(&layout, None, "garnet"), [3, 2, 4, 0, 1, target]);
    assert!(search.matches(&layout, Some(0), &SIZE.to_ascii_uppercase()).is_empty());
    assert_eq!(search.matches(&layout, None, &SIZE.to_ascii_uppercase()), [layout.position(SIZE).unwrap()]);
}

#[test]
fn a_direct_reveal_scrolls_to_the_last_setting_and_back_restores_the_search() {
    let test = "ui::preferences::panel::tests::a_direct_reveal_scrolls_to_the_last_setting_and_back_restores_the_search";
    if !crate::ui::client_tests::isolated(test, false) {
        return;
    }
    let _lint = lint::Lint::new();
    let profile = crate::test_dir::new("rex-preferences-history-");
    let _app = crate::HostedRex::prepare(profile.path()).unwrap();
    let mut book = fixture();
    book.sections[0].items.iter_mut().find(|item| item.id == FILL).unwrap().keywords = "tiled".into();
    book.sections[1].category = "Needlework".into();
    install(Ok(book.clone())).unwrap();
    open(None).unwrap();
    let window = PANEL.lock().unwrap().window.clone().unwrap();
    let key = |key: &'static str| {
        lint::drawn(&window, move |cx| cx.headless_key(key)).recv_timeout(Duration::from_secs(5)).unwrap();
        lint::drawn(&window, |_| ());
    };
    let click = |name: &'static str| {
        let at = lint::drawn(&window, move |cx| cx.agent_nodes().into_iter().find(|n| n.enabled && n.name.as_ref().is_some_and(|s| s.as_ref() == words::tr(name))).unwrap().bounds.center());
        for down in [true, false] {
            lint::drawn(&window, move |cx| cx.headless_button(at, olo_kit::MouseButton::Left, down)).recv_timeout(Duration::from_secs(5)).unwrap();
        }
    };
    let selected = |id: &'static str, query: &'static str, list_focus: bool| {
        lint::drawn(&window, move |cx| {
            cx.update_main_view(|v: &mut Panel, cx| {
                assert_eq!(v.layout.item(v.selected.unwrap()).id, id);
                assert_eq!(v.search.read(cx).text(), query);
                assert_eq!(v.list.is_focused(cx), list_focus);
                let row = v.list.row_bounds(v.list.selected_row().unwrap());
                let view = v.list.rows_bounds();
                assert!(row.top() >= view.top() && row.bottom() <= view.bottom(), "{row:?} outside {view:?}");
            })
            .unwrap();
        });
    };
    let search = |q: &'static str| {
        lint::drawn(&window, move |cx| {
            cx.update_main_view(|v: &mut Panel, cx| {
                v.search.focus(cx);
                v.search.update(cx, |f, cx| f.replace_all(q, cx));
            })
            .unwrap();
        });
    };
    search("tiled");
    selected(FILL, "tiled", false);
    open(Some(SIZE)).unwrap();
    selected(SIZE, "", true);
    key("alt-left");
    selected(FILL, "tiled", false);
    click("Forward");
    selected(SIZE, "", true);
    click("Back");
    selected(FILL, "tiled", false);
    for is_held in [false, true] {
        lint::drawn(&window, move |cx| cx.headless_key_event(olo_kit::KeyDownEvent { keystroke: olo_kit::Keystroke::parse("enter").unwrap(), is_held })).recv_timeout(Duration::from_secs(5)).unwrap();
    }
    lint::drawn(&window, |cx| cx.headless_key_event(olo_kit::KeyUpEvent { keystroke: olo_kit::Keystroke::parse("enter").unwrap() })).recv_timeout(Duration::from_secs(5)).unwrap();
    selected(FILL, "tiled", true);
    key("enter");
    selected(FILL, "", true);
    assert!(lint::drawn(&window, |cx| agent::tree(cx).nodes).iter().any(|n| n.name.as_deref() == Some(words::tr("Forward")) && !n.enabled));
    assert_eq!(otalk::current().value(FILL), false);
    book.sections[0].items.reverse();
    book.sections.reverse();
    install(Ok(book)).unwrap();
    click("Back");
    selected(FILL, "tiled", false);
    search("needlework");
    selected(SPACING, "needlework", false);
    key("down");
    selected(SIZE, "needlework", false);
    key("escape");
    selected(SIZE, "", false);
    window.close();
}

#[test]
fn play_uses_the_selected_activity_sound_and_volume_without_a_banner() {
    use crate::attention::record::Sent;
    let test = "ui::preferences::panel::tests::play_uses_the_selected_activity_sound_and_volume_without_a_banner";
    let Some(desk) = crate::ui::client_tests::Desk::open_otalk(test) else { return };
    let sound = "client.setting.notifications.activity.status_done";
    let volume = "client.setting.notifications.activity.sound_volume";
    let edit = |id: &'static str, args: Value| {
        let run = lint::drawn(&desk.window, move |cx| cx.update_main_view(|v: &mut RexWindow, cx| v.run_command(id, Some(args), cx)).unwrap());
        desk.hub.rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), run.finish()).await.unwrap().unwrap_or_else(|e| panic!("{}", e.message)) })
    };
    edit("client.setting.notifications.activity.sounds", json!({"value":false}));
    edit(volume, json!({"value":0.25}));
    install(Ok(fixture())).unwrap();
    open(Some(sound)).unwrap();
    let window = PANEL.lock().unwrap().window.clone().unwrap();
    let play = || {
        let at = lint::drawn(&window, |cx| {
            cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.enabled && n.name.as_ref().is_some_and(|s| s.as_ref() == words::tr("Play"))).unwrap().bounds.center()
        });
        for down in [true, false] {
            lint::drawn(&window, move |cx| cx.headless_button(at, olo_kit::MouseButton::Left, down)).recv_timeout(Duration::from_secs(5)).unwrap();
        }
        lint::drawn(&window, |_| ());
        crate::ui::app().attention.take_sent()
    };
    for (value, cue) in [
        ("loading", "device-added"),
        ("success", "complete"),
        ("ready", "service-login"),
        ("warning", "dialog-warning"),
        ("error", "dialog-error"),
        ("attention", "message-new-instant"),
        ("tap", "bell"),
    ] {
        assert_eq!(edit(sound, json!({"sound_name":value}))["sound_name"], value);
        assert_eq!(play(), [Sent::Cue(cue.into(), 0.25)]);
    }
    edit(volume, json!({"increase":1}));
    assert_eq!(play(), [Sent::Cue("bell".into(), 0.30)]);
    edit(volume, json!({"decrease":2}));
    assert_eq!(play(), [Sent::Cue("bell".into(), 0.20)]);
    edit(volume, json!({"reset":true}));
    assert_eq!(play(), [Sent::Cue("bell".into(), 0.65)]);
    window.close();
}

#[test]
fn tall_panels_wrap_translated_hints_but_keep_the_editor_and_its_selection() {
    let test = "ui::preferences::panel::tests::tall_panels_wrap_translated_hints_but_keep_the_editor_and_its_selection";
    if !crate::ui::client_tests::isolated_in(test, false, Some("de")) {
        return;
    }
    let _lint = lint::Lint::new();
    const P3: &str = "client.setting.terminal.colors.display_p3";
    const DETAIL: &str = "Read theme and program RGB as Display P3. Convert to sRGB if needed.";
    let german = words::tr(DETAIL);
    assert_ne!(german, DETAIL);
    let mut book = fixture();
    for item in book.sections.iter_mut().flat_map(|s| &mut s.items) {
        match item.id.as_str() {
            P3 => item.detail = DETAIL.into(),
            FILL => item.detail = "Alle Tabs anzeigen.".into(),
            SIZE => {
                item.label = "Schriftgröße für alle neuen und bereits geöffneten Terminals in diesem Fenster".into();
                item.detail = [german; 3].join(" ");
            }
            _ => {}
        }
    }
    let layout = Arc::new(Layout::new(book).unwrap());
    for (id, width, height, lines, clipped) in [(P3, 416., 464., 2, false), (SIZE, 416., 464., 2, true), (FILL, 416., 464., 1, false), (P3, 416., 320., 1, true), (P3, 330., 207., 0, false)] {
        let layout = layout.clone();
        let index = layout.position(id).unwrap();
        let detail = of_text(&layout.item(index).detail).to_string();
        let name = of_text(&layout.item(index).label).to_string();
        let window = olo_kit::open_window(WindowOptions::new("Preferences", width, height), move |cx| Panel::new(layout, Some(index), cx));
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
            lint::until_drawn(&window, "the requested scale", move |_, cx| cx.scale_factor() == scale);
            let nodes = lint::drawn(&window, |cx| agent::tree(cx).nodes);
            let visible = || nodes.iter().filter(|n| !n.offscreen);
            let row = visible().find(|n| n.role == "Row" && n.selected == Some(true)).unwrap();
            let editor = visible().find(|n| matches!(n.role.as_str(), "Slider" | "CheckBox") && n.name.as_deref() == Some(name.as_str())).unwrap_or_else(|| {
                let actual: Vec<_> = visible().filter(|n| n.role != "Row").map(|n| (&n.role, &n.name)).collect();
                panic!("Missing {name:?} for {id} at {width} × {height}, scale {scale}. Found {actual:?}")
            });
            let button = visible().find(|n| n.role == "Button" && n.name.as_deref() == Some(words::tr("Revert"))).unwrap();
            assert!(row.y + row.height <= editor.y && editor.enabled && editor.height > 0.);
            assert!(editor.y + editor.height <= button.y && button.y + button.height <= height + 1.);
            let hint = visible().find(|n| n.role == "Label" && n.name.as_deref() == Some(detail.as_str()));
            if lines == 0 {
                assert!(hint.is_none());
                continue;
            }
            let hint = hint.unwrap();
            assert!(row.y + row.height <= hint.y && hint.y + hint.height <= editor.y);
            let paint = lint::drawn(&window, olo_kit::review::drawn_text);
            let count = paint.iter().filter(|t| t.middle >= hint.y && t.middle < hint.y + hint.height).count();
            assert_eq!(count, lines, "{id} at {width} × {height}, scale {scale}");
            let full = detail.clone();
            let cut = lint::drawn(&window, move |cx| cx.cut_texts().iter().any(|(_, text)| text.as_str() == full));
            assert_eq!(cut, clipped, "{id} at {width} × {height}, scale {scale}");
        }
        window.close();
    }
}

#[test]
fn german_setting_values_leave_text_paths_and_action_arguments_alone() {
    let test = "ui::preferences::panel::tests::german_setting_values_leave_text_paths_and_action_arguments_alone";
    if !crate::ui::client_tests::isolated(test, false) {
        return;
    }
    words::set("de");
    let find = |id: &str| SETTINGS.iter().find(|s| s.id == id).unwrap();
    let visibility = find("client.setting.interface.toolbar.auto_hide_toolbar");
    assert_eq!(summary(visibility, &json!("on_hover")), "Beim Zeigen mit der Maus");
    assert_eq!(visibility.choices()[1], "on_hover");
    assert_eq!(choice_label("dark"), "Dunkel");
    assert_eq!(summary(find(ICONS), &json!(12.0)), "12");
    assert_eq!(summary(find(SIZE), &json!(12.375)), "12,375");
    assert_eq!(summary(find("client.setting.notifications.activity.sound_volume"), &json!(0.65_f32)), "0,65");
    assert_eq!(summary(find("client.setting.terminal.cursor.interval"), &json!(1500.0)), "1.500");
    let channels = find("client.setting.notifications.activity.status_blocked");
    assert_eq!(summary(channels, &json!({"tabs": true, "sound": true, "notifications": false})), "Tabs, Ton");
    let path = find("client.setting.terminal.new_sessions.default_folder");
    assert_eq!(summary(path, &json!("Save")), "Save");
    assert_eq!(summary(path, &json!("project_notes")), "project_notes");
}
