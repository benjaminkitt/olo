use super::*;
use crate::controls::Props as _;
use crate::controls::platform::rex_tools::tool_name;
use otalk_lang::{Inputs, compile};
use otalk_runtime::Runtime;
use serde_json::json;
use std::sync::Arc;

fn runtime(source: &str) -> Runtime {
    let program = compile(Inputs { app: source, ..Inputs::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let mut vm = Runtime::new(Arc::new(program)).unwrap();
    vm.open().unwrap();
    vm
}

fn catalog(language: &str, en: Value, translated: Value) -> Catalog {
    let files = BTreeMap::from([("catalogs/en.json".to_owned(), en.to_string().into_bytes()), (format!("catalogs/{language}.json"), translated.to_string().into_bytes())]);
    Catalog::read(&files, language)
}

#[test]
fn a_readout_translates_a_calculation_error_without_touching_the_expression() {
    test_language::in_language("fr", || {
        let mut vm = runtime(
            r#"app Ratios {
                state note = "Can’t divide by zero"
                view { Panel {
                    let error = expression_error("7/0", false)
                    Readout(previous: note, problem: error, localize_problem: true, id: "answer", value: error) {
                        Field(note, id: "input", name: "Expression", change: t => note = t)
                    }
                    Readout(problem: note, id: "message") {
                        Field(note, name: "Original", change: t => note = t)
                    }
                    Readout(problem: expression_error("cafe + 1", false), localize_problem: true, id: "unknown") {
                        Field(note, name: "Name", change: t => note = t)
                    }
                } }
            }"#,
        );
        let mut view = vm.render(480., 320.).unwrap();
        Catalog::default().translate(&mut view, vm.program());
        let readout = view.walk().find(|n| n.key == "answer").unwrap();
        let translated = olo_kit::words::tr("Can’t divide by zero");
        assert_ne!(translated, "Can’t divide by zero");
        assert_eq!(readout.string("problem"), translated);
        assert_eq!(readout.string("value"), readout.string("problem"));
        assert_eq!(readout.string("previous"), "Can’t divide by zero");
        assert_eq!(readout.children[0].text(), "Can’t divide by zero");
        assert_eq!(view.walk().find(|n| n.key == "message").unwrap().string("problem"), "Can’t divide by zero");
        assert_eq!(view.walk().find(|n| n.key == "unknown").unwrap().string("problem"), olo_kit::tr!("“{}” isn’t known", "cafe"));
    });
}

#[test]
fn german_report_captions_keep_the_native_field_sources() {
    let package = otalk_package::Package::open(std::path::Path::new("../../data/otalk/apps/rex")).unwrap();
    let program = package.effective(&[]).unwrap().compile(&[]).unwrap();
    let mut vm = Runtime::new(Arc::new(program)).unwrap();
    vm.open().unwrap();
    vm.advance(0).unwrap();
    let mut view = vm.render(346., 220.).unwrap();
    Catalog::read(&package.files, "de").translate(&mut view, vm.program());
    let pages = view.walk().filter(|n| n.kind == "ReportPage").collect::<Vec<_>>();
    assert_eq!(pages.iter().map(|n| n.props["title"].as_str().unwrap()).collect::<Vec<_>>(), ["Versionen", "API", "Arbeitsbereich", "Routen"]);
    assert_eq!(pages[1].children[0].props["label"], "Ausgewählte API");
    assert_eq!(pages[1].children[0].props["source"], "api");
    let fields = pages.iter().flat_map(|page| &page.children).map(|v| (v.props["source"].as_str().unwrap(), v.props["label"].as_str().unwrap())).collect::<BTreeMap<_, _>>();
    assert_eq!(fields["warnings"], "Tastaturdiagnosen");
    assert_eq!(fields["server_min"], "Niedrigste Server-API");
    assert_eq!(fields["managed"], "Verwaltetes Gerät");
    assert_eq!(fields["exit_empty"], "Bei leerem Server beenden");
    assert_eq!(fields["restart_count"], "Einstellungen mit Neustartbedarf");
    assert_eq!(fields["listed_sessions"], "Aufgelistete Sitzungen");
    assert_eq!(fields["sessions"], "Geladene Sitzungen");
    assert_eq!(fields["session_revision"], "Revision der aktiven Sitzung");
    assert_eq!(fields["resumed"], "Steuerverbindung fortgesetzt");
    assert_eq!(fields["stream_state"], "Ausgewählter Datenstrom");
    assert_eq!(fields["frame_rows"], "Zeilen im letzten Frame");
    assert_eq!(fields["frame_images"], "Bildpositionen im letzten Frame");
}

#[test]
fn a_window_refreshes_date_and_shift_captions_only_when_its_language_changes() {
    test_language::in_language("en", || {
        let mut vm = runtime(
            r#"app Roster {
                    view {
                        DatePicker(date(2028,2,29), id:"start", name:"Date", marks:[date(2028,2,29)], mark:"Booked")
                        ToggleMatrix(["Morning shift"],["Monday"],[[true]], id:"grid", name:"Schedule")
                    }
                }"#,
        );
        let mut loads = Vec::new();
        let mut load = |code: &str| -> Result<Catalog> {
            loads.push(code.to_owned());
            Ok(if code == "de" {
                catalog(
                    code,
                    json!({"start.mark":"Booked","grid.rows.0":"Morning shift","grid.columns.0":"Monday"}),
                    json!({"start.mark":"Gebucht","grid.rows.0":"Frühdienst","grid.columns.0":"Montag"}),
                )
            } else {
                Catalog::default()
            })
        };
        let mut captions = Catalog::for_window(&mut load).unwrap();
        for code in ["en", "de", "de", "en"] {
            words::set(code);
            let mut view = vm.render(840., 560.).unwrap();
            captions.refresh(&mut load);
            captions.translate(&mut view, vm.program());
            let (mark, cell) = if code == "de" { ("Gebucht", "Frühdienst, Montag") } else { ("Booked", "Morning shift, Monday") };
            assert_eq!(view.nodes[0].props["mark"], mark);
            assert_eq!(view.nodes[1].toggle_cell_name(0, 0).as_deref(), Some(cell));
            assert_eq!(view.nodes[1].toggle_cell_value(0, 0), Some(true));
        }
        assert_eq!(loads, ["en", "de", "en"]);
    });
}

#[test]
fn matrix_names_and_messages_follow_their_source_and_keys_stay_stable() {
    let mut vm = runtime(
        r#"app Rhythm {
            state name = "Tap"
            state locked = true
            view {
                ToggleMatrix(["Tap",name],["Step 1","Step 2"],[[false,true],[true,false]],
                    name:"Pattern",id:"beat",short_rows:["T","Tap"],short_columns:["A","B"],
                    row_keys:["Tap","Other"],column_keys:["A","B"],current:1,
                    locked:if locked { "Unlock to edit." } else { "" }, problem:"Try again.")
                ToggleMatrix([],["One"],[],name:"Plan",id:"plan",empty:"No tasks.")
            }
        }"#,
    );
    let mut words = catalog(
        "de",
        json!({"beat.rows.0":"Tap","beat.rows.1":"Tap","beat.columns.1":"Step 2","beat.name":"Pattern","beat.short_rows.0":"T","beat.short_columns.0":"A",
                   "beat.row_keys.0":"Tap","beat.column_keys.0":"A","beat.locked":"Unlock to edit.","beat.problem":"Try again.","plan.empty":"No tasks."}),
        json!({"beat.rows.0":"Klopf","beat.rows.1":"Klopf","beat.columns.1":"Schritt 2","beat.name":"Muster","beat.short_rows.0":"K","beat.short_columns.0":"E",
                   "beat.row_keys.0":"Klopf","beat.column_keys.0":"E","beat.locked":"Zum Bearbeiten entsperren.","beat.problem":"Erneut versuchen.","plan.empty":"Keine Aufgaben."}),
    );
    let mut view = vm.render(330., 207.).unwrap();
    words.translate(&mut view, vm.program());
    let n = &view.nodes[0];
    assert_eq!(n.label(), "Muster");
    assert_eq!(n.toggle_cell_name(0, 1).as_deref(), Some("Klopf, Schritt 2"));
    assert_eq!(n.toggle_cell_name(1, 1).as_deref(), Some("Tap, Schritt 2"));
    assert_eq!(n.toggle_cell_key(0, 0).as_deref(), Some("beat/cell/Tap/A"));
    assert!(n.toggle_column_selected(1));
    assert_eq!(n.toggle_cell_value(0, 1), Some(true));
    assert_eq!(n.props["short_rows"], json!(["K", "Tap"]));
    assert_eq!(n.props["short_columns"], json!(["E", "B"]));
    assert_eq!(n.props["locked"], "Zum Bearbeiten entsperren.");
    assert_eq!(n.props["problem"], "Erneut versuchen.");
    assert_eq!(view.nodes[1].props["empty"], "Keine Aufgaben.");
}

fn german_demo(id: &str) -> Result<(Runtime, Catalog)> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps");
    let package = otalk_package::Package::open(folder.join(id))?;
    let mut vm = Runtime::new(Arc::new(package.effective(&[])?.compile(&[])?))?;
    vm.open()?;
    Ok((vm, Catalog::read(&package.files, "de")))
}

#[test]
fn german_rex_keeps_the_same_role_in_the_color_picker_and_swatch_menu() -> Result<()> {
    let (mut vm, mut words) = german_demo("rex")?;
    vm.advance(0)?;
    let mut node = |vm: &mut Runtime, id: &str, small: bool| -> Result<otalk_runtime::Node> {
        let mut view = if small { vm.render(346., 220.)? } else { vm.render(760., 540.)? };
        words.translate(&mut view, vm.program());
        Ok(view.walk().find(|n| n.key == id).unwrap().clone())
    };
    let open = node(&mut vm, "theme-colors", false)?;
    vm.invoke(open.callbacks["press"], &[])?;
    let load = node(&mut vm, "load-theme", false)?;
    let reply = json!({"draft": {"colors": vec!["#212121"; 262]}});
    vm.invoke(load.callbacks["change"], &[reply.to_string().into()])?;
    let roles = node(&mut vm, "color-role", false)?;
    assert_eq!(roles.props["options"], json!(["Hintergrund", "Text", "Cursor", "Cursortext", "Auswahl", "Text der Auswahl"]));
    vm.invoke(roles.callbacks["change"], &[json!(5)])?;
    let pages = node(&mut vm, "colors-page", false)?;
    let index = pages.props["options"].as_array().unwrap().iter().position(|s| s == "Farbfelder").unwrap();
    vm.invoke(pages.callbacks["change"], &[json!(index)])?;
    assert_eq!(node(&mut vm, "swatch-title", false)?.text(), "Text der Auswahl");
    let menu = node(&mut vm, "swatch-actions", true)?;
    assert_eq!(menu.label(), "Text der Auswahl");
    let swap = menu.children.iter().find(|n| n.key == "swap-ink").unwrap();
    assert_eq!(swap.label(), "Tauschen");
    vm.invoke(swap.callbacks["press"], &[])?;
    let page = node(&mut vm, "swatch-page", true)?;
    vm.invoke(page.callbacks["change"], &[json!(32)])?;
    let menu = node(&mut vm, "swatch-actions", true)?;
    assert_eq!(menu.label(), "Text der Auswahl");
    let cancel = menu.children.iter().find(|n| n.key == "swap-ink").unwrap();
    assert_eq!(cancel.label(), "Abbrechen");
    vm.invoke(cancel.callbacks["press"], &[])?;
    assert_eq!(node(&mut vm, "swatch-actions", true)?.label(), "Index 248");
    let edit = node(&mut vm, "edit-index", true)?;
    vm.invoke(edit.callbacks["press"], &[])?;
    let indexed = node(&mut vm, "color-role", true)?;
    assert_eq!(indexed.props["options"][5], "Text der Auswahl");
    assert_eq!(indexed.props["options"][6], "Index 248");
    Ok(())
}

#[test]
fn german_rex_uses_page_captions_without_renaming_commands_or_themes() -> Result<()> {
    let (mut vm, mut words) = german_demo("rex")?;
    vm.advance(0)?;
    let mut view = vm.render(1080., 700.)?;
    words.translate(&mut view, vm.program());
    let page = view.walk().find(|n| n.key == "active-sessions").unwrap();
    assert_eq!(page.props["title"], "Sitzungen auf diesem Host");
    assert_eq!(page.props["groups"], json!(["sessions"]));
    assert_eq!(page.props["hint"], "Sitzung suchen …");
    assert!(view.walk().any(|n| n.kind == "CommandItem" && n.props.get("command") == Some(&json!("session.switch"))));
    let colors = view.walk().find(|n| n.key == "theme-colors").unwrap();
    assert_eq!(colors.label(), "Themenfarben");
    vm.invoke(colors.callbacks["press"], &[])?;
    let mut active = vm.render(1080., 700.)?;
    words.translate(&mut active, vm.program());
    let load = active.walk().find(|n| n.key == "load-theme").unwrap();
    assert_eq!(load.props["operation"], "load");
    assert_eq!(load.props["name"], "Thema laden");
    assert_eq!(active.walk().find(|n| n.key == "close-colors").unwrap().label(), "Fertig");
    Ok(())
}

#[test]
fn command_menus_translate_fixed_captions_and_keep_user_titles() {
    let mut vm = runtime(
        r#"fn role(first: Bool) -> Text {
                if first { return "Background" }
                "Selection"
            }
            app Captions {
                state first = true
                state user = "Background"
                view {
                    CommandMenu(role(first), id: "role") {
                        Button("Next", id: "next", press: () => first = !first)
                    }
                    CommandMenu(if first { "Background" } else { user }, id: "user") {
                        Button("Next", id: "other", press: () => first = !first)
                    }
                    CommandMenu("Page", id: "page") {
                        Button("Next", id: "last", press: () => first = !first)
                    }
                }
            }"#,
    );
    let mut words = catalog(
        "de",
        json!({"role.label.case.0":"Background", "role.label.case.1":"Selection", "user.label.case.0":"Background", "page.label":"Page"}),
        json!({"role.label.case.0":"Hintergrund", "role.label.case.1":"Auswahl", "user.label.case.0":"Hintergrund", "page.label":"Seite"}),
    );
    for caption in ["Hintergrund", "Auswahl"] {
        let mut view = vm.render(520., 380.).unwrap();
        words.translate(&mut view, vm.program());
        let menu = &view.nodes[0];
        assert_eq!(menu.label(), caption);
        assert_eq!(menu.key, "role");
        assert_eq!(view.nodes[1].label(), "Background");
        assert_eq!(view.nodes[2].label(), "Seite");
        let next = &menu.children[0];
        assert_eq!(next.key, "next");
        vm.invoke(next.callbacks["press"], &[]).unwrap();
    }
}

#[test]
fn only_fixed_outcomes_can_use_a_catalog_case() {
    let mut vm = runtime(
        r#"record DocumentCaption { title: Text }
            fn mixed(title: Text) -> Text {
                if title.is_empty { return "Empty" }
                title
            }
            app Captions {
                state row = DocumentCaption(title: "Save")
                state visible = true
                view {
                    Text(row.title, id: "file")
                    Text(mixed(row.title), id: "mixed")
                    Text(if visible { "Save" } else { row.title }, id: "part")
                    Choices([row].map(r => r.title), 0, id: "items", change: i => visible = i == 0)
                    Button(if visible { "Save" } else { "Show" }, id: "flip", press: () => visible = !visible)
                }
            }"#,
    );
    let mut words = catalog(
        "de",
        json!({"file.content.case.0":"Save", "mixed.content.case.0":"Save", "part.content.case.0":"Save",
                   "items.options.case.0":"Save", "flip.label.case.0":"Save", "flip.label.case.1":"Older"}),
        json!({"file.content.case.0":"Sichern", "mixed.content.case.0":"Sichern", "part.content.case.0":"Sichern",
                   "items.options.case.0":"Sichern", "flip.label.case.0":"Sichern", "flip.label.case.1":"Älter"}),
    );
    let mut view = vm.render(520., 380.).unwrap();
    words.translate(&mut view, vm.program());
    for n in &view.nodes[..3] {
        assert_eq!(n.text(), "Save");
    }
    assert_eq!(view.nodes[3].props["options"], json!(["Save"]));
    assert_eq!(view.nodes[4].label(), "Sichern");
    vm.invoke(view.nodes[4].callbacks["press"], &[]).unwrap();
    let mut next = vm.render(520., 380.).unwrap();
    words.translate(&mut next, vm.program());
    assert_eq!(next.nodes[4].label(), "Show");
}

#[test]
fn german_rex_migration_offers_the_matching_recovery_on_the_same_workspace() -> Result<()> {
    let (mut vm, mut words) = german_demo("rex")?;
    vm.advance(0)?;
    let mut view = vm.render(346., 220.)?;
    for (status, review, reload) in [
        ("waiting", false, Some(true)),
        ("checking", false, Some(false)),
        ("problems", true, Some(true)),
        ("checking", false, Some(false)),
        ("loaded", false, Some(true)),
        ("unavailable", true, None),
        ("idle", false, None),
    ] {
        let workspace = view.walk().find(|n| n.key == "workspace").unwrap();
        vm.invoke(workspace.callbacks["change"], &[json!(format!("migration:{status}"))])?;
        view = vm.render(346., 220.)?;
        words.translate(&mut view, vm.program());
        assert_eq!(view.walk().filter(|n| n.kind == "TerminalLayout").count(), 1);
        let retry = view.walk().find(|n| n.key == "migration-reload");
        assert_eq!(retry.map(|n| !n.flag("disabled")), reload, "{status}");
        let shortcuts = view.walk().find(|n| n.key == "migration-shortcuts");
        assert_eq!(shortcuts.is_some(), review, "{status}");
        if let Some(button) = shortcuts {
            assert_eq!(tool_name(button), Some("shortcuts"));
            assert_eq!(button.string("name"), "Tastenkürzel …");
            assert!(button.callbacks.is_empty() && button.string("data").is_empty());
        }
        if status != "idle" {
            let first = match status {
                "problems" | "unavailable" => "migration-shortcuts",
                "checking" => "migration-dismiss",
                "loaded" => "migration-return",
                _ => "migration-reload",
            };
            let tool = view.walk().find(|n| n.key.starts_with("migration-") && tool_name(n).is_some()).unwrap();
            assert_eq!(tool.key, first, "{status}");
            assert_eq!(tool_name(tool), Some(if first == "migration-shortcuts" { "shortcuts" } else { first }));
            assert!(!tool.flag("disabled"));
        }
        if status == "problems" {
            assert_eq!(view.walk().find(|n| n.key == "migration-brief").unwrap().text(), "„Tastenkürzel“ ▸ „Mehr“ ▸ „Nächstes Problem“");
            let mut wide = vm.render(840., 560.)?;
            words.translate(&mut wide, vm.program());
            assert!(wide.walk().find(|n| n.key == "migration-status").unwrap().text().contains("„Nächstes Problem“"));
            let tools: Vec<_> = wide.walk().filter(|n| n.key.starts_with("migration-")).filter_map(tool_name).collect();
            assert_eq!(tools, ["migration-return", "shortcuts", "migration-dismiss", "migration-reload"]);
            // The next callback must come from the most recent render.
            view = wide;
        }
    }
    Ok(())
}

#[test]
fn german_rex_setup_and_host_guidance_follow_the_current_page() -> Result<()> {
    let (mut vm, mut words) = german_demo("rex")?;
    vm.advance(0)?;
    let render = |vm: &mut Runtime, words: &mut Catalog| -> Result<View> {
        let mut view = vm.render(760., 540.)?;
        words.translate(&mut view, vm.program());
        Ok(view)
    };
    for (event, heading, button) in [("setup:welcome", "Willkommen bei Olo Rex Client", "Weiter"), ("setup:finish", "Ihr Arbeitsbereich ist bereit", "Fertig")] {
        let view = render(&mut vm, &mut words)?;
        let workspace = view.walk().find(|n| n.kind == "TerminalLayout").unwrap();
        vm.invoke(workspace.callbacks["change"], &[json!(event)])?;
        let view = render(&mut vm, &mut words)?;
        assert_eq!(view.walk().find(|n| n.key == "step").unwrap().text(), heading);
        assert_eq!(view.walk().find(|n| n.key == "advance").unwrap().label(), button);
    }
    for event in ["hosts:local ready server anonymous", "hosts:open"] {
        let view = render(&mut vm, &mut words)?;
        let workspace = view.walk().find(|n| n.kind == "TerminalLayout").unwrap();
        vm.invoke(workspace.callbacks["change"], &[json!(event)])?;
    }
    let view = render(&mut vm, &mut words)?;
    let menu = view.walk().find(|n| n.key == "host-page").unwrap();
    assert_eq!(menu.props["options"], json!(["Verbindung", "Sitzungen", "Server", "Wiederherstellung", "Berechtigungen"]));
    assert_eq!(view.walk().find(|n| n.key == "host-status").unwrap().text(), "Verbunden");
    vm.invoke(menu.callbacks["change"], &[json!(2)])?;
    let page = render(&mut vm, &mut words)?;
    let advice = page.walk().find(|n| n.key == "host-guidance").unwrap().text();
    assert!(advice.contains("ohne Anmeldung"), "{advice}");
    assert!(page.walk().any(|n| n.key == "host-access"));
    assert_eq!(vm.state()["hostPage"], "server");
    let layout = page.walk().find(|n| n.kind == "TerminalLayout").unwrap();
    vm.invoke(layout.callbacks["change"], &[json!("hosts:permissions")])?;
    let access = render(&mut vm, &mut words)?;
    assert_eq!(vm.state()["hostPage"], "permissions");
    assert_eq!(access.walk().find(|n| n.key == "access-host").unwrap().text(), "Ausgewählter Host");
    let sharing = access.walk().find(|n| n.key == "access-sharing").unwrap().text();
    assert!(sharing.contains("„Bildschirm teilen“") && sharing.contains("„Teilen“ oder „Abbrechen“"), "{sharing}");
    let sheets = access.walk().filter_map(tool_name).collect::<Vec<_>>();
    assert_eq!(sheets, ["host-remote-access", "host-grants", "host-access", "host-sound", "host-notifications"]);
    test_language::in_language("de", || {
        let labels = access.walk().filter_map(crate::controls::platform::rex_tools::sheet).map(|sheet| olo_kit::words::tr(sheet.title())).collect::<Vec<_>>();
        assert_eq!(labels, ["Fernzugriff …", "Host-Berechtigungen …", "Gerätezugriff …", "Toneinstellungen …", "Benachrichtigungen …"]);
    });
    Ok(())
}

#[test]
fn mixer_translates_the_preset_choices_and_keeps_their_order() -> Result<()> {
    let (mut vm, mut words) = german_demo("mixer")?;
    let mut view = vm.render(840., 560.)?;
    words.translate(&mut view, vm.program());
    let preset = view.walk().find(|n| n.key == "preset").unwrap();
    assert_eq!(preset.props["options"], json!(["Sprache", "Musik", "Film"]));
    assert_eq!(preset.kind, "Choices");
    let voice = view.walk().find(|n| n.key == "voice").unwrap();
    assert_eq!(voice.kind, "Slider");
    assert_eq!(voice.label(), "Stimme");
    assert_eq!(view.walk().find(|n| n.key == "voice-level").unwrap().label(), "Stimmpegel");
    vm.invoke(preset.callbacks["change"], &[json!(1)])?;
    let mut view = vm.render(840., 560.)?;
    words.translate(&mut view, vm.program());
    assert_eq!(view.walk().find(|n| n.key == "preset").unwrap().props["chosen"], 1);
    assert_eq!(view.walk().find(|n| n.key == "music-level").unwrap().text(), "90%");
    Ok(())
}

#[test]
fn quiz_translates_the_running_count_and_preserves_both_sides_of_the_card() -> Result<()> {
    let (mut vm, mut words) = german_demo("quiz")?;
    for (progress, command) in [("0 von 6 gewusst", "reveal"), ("0 von 6 gewusst", "remembered"), ("1 von 6 gewusst", "restart")] {
        let mut view = vm.render(840., 560.)?;
        words.translate(&mut view, vm.program());
        let item = |id: &str| view.walk().find(|n| n.key == id).unwrap();
        assert_eq!(item("progress").text(), progress);
        if command == "remembered" {
            assert_eq!(item("prompt").text(), "Good morning");
            assert_eq!(item("answer").text(), "Buenos días");
        }
        vm.invoke(item(command).callbacks["press"], &[])?;
    }
    let mut reset = vm.render(840., 560.)?;
    words.translate(&mut reset, vm.program());
    assert_eq!(reset.walk().find(|n| n.key == "progress").unwrap().text(), "0 von 6 gewusst");
    Ok(())
}

#[test]
fn quiz_translates_the_number_of_cards_remembered() -> Result<()> {
    use otalk_package::{Layer, Package};

    let base = Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps/quiz"))?;
    let original = str::from_utf8(&base.files["app.otalk"])?;
    let deck = original.split_once("// @id phrases\n").unwrap().1.split_once("\n// @end").unwrap().0;
    let extra = deck.replacen('[', "[\n        Card(prompt: \"All six remembered\", answer: \"Hasta luego\"),", 1);
    let layer = Layer::parse(
        &[
            r#"// @layer {"app":"quiz","id":"extra","name":"Extra card","origin":"local","version":1,"host":[1,1],"base":[1,3]}
// @replace phrases
"#,
            &extra,
            "\n",
        ]
        .concat(),
    )?;
    for (layers, count, english, german) in [(&[][..], 6, "All six remembered", "Alle sechs gewusst"), (std::slice::from_ref(&layer), 7, "All seven remembered", "Alle sieben gewusst")] {
        let effective = base.effective(layers)?;
        let mut vm = Runtime::new(Arc::new(effective.compile(&[])?))?;
        vm.open()?;
        let mut words = Catalog::read(&base.files, "de");
        words.layers = effective.origins().map(|(span, _)| span).collect();
        words.composed = Some(effective.source);
        for card in 0..count {
            for command in ["reveal", "remembered"] {
                let mut view = vm.render(840., 560.)?;
                words.translate(&mut view, vm.program());
                if card == 0 && !layers.is_empty() {
                    assert_eq!(view.walk().find(|n| n.key == "prompt").unwrap().text(), "All six remembered");
                }
                vm.invoke(view.walk().find(|n| n.key == command).unwrap().callbacks["press"], &[])?;
            }
        }
        let mut view = vm.render(840., 560.)?;
        assert_eq!(view.walk().find(|n| n.key == "complete").unwrap().text(), english);
        words.translate(&mut view, vm.program());
        assert_eq!(view.walk().find(|n| n.key == "complete").unwrap().text(), german);
    }
    Ok(())
}

#[test]
fn number_words_require_an_int_and_the_original_template() {
    let mut vm = runtime(
        r#"app Scores {
                state card = Card(words: "six")
                state score = 6
                view {
                    for n in [-1, 0, 7, 12, 13] { Text("Score {n.words}", id: "points-{n}") }
                    Text("Score {card.words}", id: "card")
                    Text("New score {score.words}", id: "changed")
                    Text("Score {score.words}", id: "invalid")
                }
            }
            record Card { words: Text }"#,
    );
    let mut words = catalog(
        "de",
        json!({"points.content":"Score {words}", "card.content":"Score {words}", "changed.content":"Score {words}", "invalid.content":"Score {words}"}),
        json!({"points.content":"Stand {words}", "card.content":"Stand {words}", "changed.content":"Stand {words}", "invalid.content":"{words} {words}"}),
    );
    let mut view = vm.render(500., 500.).unwrap();
    words.translate(&mut view, vm.program());
    let rows: Vec<_> = view.walk().map(Node::text).collect();
    assert_eq!(rows, ["Stand -1", "Stand null", "Stand sieben", "Stand zwölf", "Stand 13", "Score six", "New score six", "Score six"]);

    for (language, translation, expected) in [("zz", "Total {words}", "Total 7"), ("en", "Score {words}", "Score seven")] {
        let mut words = catalog(language, json!({"points.content":"Score {words}"}), json!({"points.content":translation}));
        let mut view = vm.render(500., 500.).unwrap();
        words.translate(&mut view, vm.program());
        assert_eq!(view.walk().find(|n| n.key == "points-7").unwrap().text(), expected);
    }
}

#[test]
fn translated_labels_name_only_the_inputs_that_inherited_them() {
    let mut vm = runtime(
        r#"app Route {
            view {
                Labeled("Destination", id: "to") { Field("", id: "city") }
                Labeled("Destination", id: "also") { Field("", name: "Destination", id: "other-city") }
                Labeled("Notes", id: "details") { Editor("", id: "memo") }
            }
        }"#,
    );
    let mut words = catalog("de", json!({"to.label":"Destination","also.label":"Destination","details.label":"Notes"}), json!({"to.label":"Ziel","also.label":"Ziel","details.label":"Notizen"}));
    let mut view = vm.render(640., 480.).unwrap();
    words.translate(&mut view, vm.program());
    assert_eq!(view.nodes[0].label(), "");
    assert_eq!(view.nodes[0].children[0].label(), "Ziel");
    assert_eq!(view.nodes[1].children[0].label(), "Destination");
    assert_eq!(view.nodes[2].children[0].label(), "Notizen");
}

#[test]
fn a_date_mark_translates_only_its_declared_caption() {
    let mut vm = runtime(
        r#"app Visits {
            state note = "Saved outing"
            view {
                Labeled("Date", id: "when") {
                    DatePicker(none, id: "visit", marks: [date(2028, 2, 29)], mark: "Saved outing")
                }
                DatePicker(date(2028, 2, 29), name: "Archive", id: "record", mark: note)
            }
        }"#,
    );
    let mut words = catalog(
        "de",
        json!({"when.label":"Date","visit.mark":"Saved outing","record.mark":"Saved outing"}),
        json!({"when.label":"Datum","visit.mark":"Gespeicherte Exkursion","record.mark":"Gespeicherte Exkursion"}),
    );
    let mut view = vm.render(840., 560.).unwrap();
    words.translate(&mut view, vm.program());
    let date = &view.nodes[0].children[0];
    assert_eq!(date.label(), "Datum");
    assert_eq!(date.props["mark"], "Gespeicherte Exkursion");
    assert_eq!(date.props["marks"], json!(["2028-02-29"]));
    assert_eq!(view.nodes[1].props["mark"], "Saved outing");
    assert_eq!(view.nodes[1].text(), "2028-02-29");
}

#[test]
fn a_composite_translates_generated_captions_but_leaves_records_alone() {
    let mut vm = runtime(
        r#"app Captions {
            state record = "Close"
            view {
                Confirmation("Close now?", "Close", id: "ask", detail: "You have edits.", cancel_label: "Keep",
                    cancel: () => record = "Kept", accept: () => record = "Closed")
                Metric("Close", record, id: "metric")
                Choices(["Close", record], 0, id: "mode", change: i => record = "{i}")
                DataTable(["Close", record], [[record, record]], id: "table", empty: "No records")
                Breakdown([record], [4], id: "stock", unit: "crates", empty: "No shipments", name: "Stock")
            }
        }"#,
    );
    let mut words = catalog(
        "de",
        json!({"ask.question":"Close now?", "ask.action":"Close", "ask.detail":"You have edits.", "ask.cancel_label":"Keep",
                   "mode.options.0":"Close", "mode.options.1":"Close", "metric.label":"Close", "table.headings.0":"Close", "table.headings.1":"Close", "table.empty":"No records",
                   "stock.unit":"crates", "stock.empty":"No shipments"}),
        json!({"ask.question":"Jetzt schließen?", "ask.action":"Schließen", "ask.detail":"Sie haben Änderungen.", "ask.cancel_label":"Behalten",
                   "mode.options.0":"Schließen", "mode.options.1":"Schließen", "metric.label":"Schließen", "table.headings.0":"Schließen", "table.headings.1":"Schließen", "table.empty":"Keine Einträge",
                   "stock.unit":"Kisten", "stock.empty":"Keine Lieferungen"}),
    );
    let mut view = vm.render(640., 480.).unwrap();
    words.translate(&mut view, vm.program());
    let part = |key| view.walk().find(|n| n.key == key).unwrap();
    assert_eq!(part("ask/question").text(), "Jetzt schließen?");
    assert_eq!(part("ask/accept").label(), "Schließen");
    assert_eq!(part("ask/cancel").label(), "Behalten");
    assert_eq!(part("ask/detail").text(), "Sie haben Änderungen.");
    assert_eq!(part("metric/reading").label(), "Schließen");
    assert_eq!(part("metric/reading").text(), "Close");
    assert_eq!(part("mode").props["options"], json!(["Schließen", "Close"]));
    assert_eq!(part("table/heading:0").children[0].text(), "Schließen");
    assert_eq!(part("table/heading:1").children[0].text(), "Close");
    assert_eq!(part("table/cell:0:0").children[0].text(), "Close");
    assert_eq!(part("table").props["empty"], "Keine Einträge");
    assert_eq!(part("table").props["widest"][0], 9);
    assert_eq!(part("stock").props["unit"], "Kisten");
    assert_eq!(part("stock").props["empty"], "Keine Lieferungen");
    assert_eq!(part("stock").props["labels"], json!(["Close"]));
    assert_eq!(part("stock").text(), "4 Kisten");
    assert_eq!(part("stock").children[0].text(), "4 Kisten");
    vm.invoke(part("ask/cancel").callbacks["press"], &[]).unwrap();
    assert_eq!(vm.state()["record"], "Kept");
}

#[test]
fn generated_captions_use_the_desktop_language_without_an_app_catalog() {
    test_language::in_language("de", || {
        let mut vm = runtime(
            r#"app Stock {
                    view {
                        Stepper(1, name: "Pins", to: 10)
                        Breakdown([], [], unit: "", name: "Quantity")
                        Breakdown([], [], unit: "", name: "Notes", empty: "No notes today", value: "0 of 6")
                    }
                }"#,
        );
        let mut view = vm.render(640., 480.).unwrap();
        Catalog::default().translate(&mut view, vm.program());
        assert_eq!(view.nodes[0].label(), "Pins");
        assert_eq!(view.nodes[0].children[0].label(), "Pins verringern");
        assert_eq!(view.nodes[0].children[1].label(), "Pins erhöhen");
        assert_eq!(view.nodes[1].text(), "Keine Objekte");
        assert_eq!(view.nodes[1].props["empty"], "Keine Objekte");
        assert_eq!(view.nodes[2].text(), "0 of 6");
        assert_eq!(view.nodes[2].props["empty"], "No notes today");
    });
}

#[test]
fn a_translated_stepper_uses_the_same_name_on_the_field_and_its_buttons() {
    test_language::in_language("de", || {
        let mut vm = runtime(
            r#"app Birds {
                state count = 1
                view { Labeled("Count", id: "caption") { Stepper(count, to: 99, change: n => count = n) } }
            }"#,
        );
        let mut words = catalog("de", json!({"caption.label":"Count"}), json!({"caption.label":"Anzahl"}));
        let mut view = vm.render(640., 480.).unwrap();
        words.translate(&mut view, vm.program());
        let field = &view.nodes[0].children[0];
        assert_eq!(field.label(), "Anzahl");
        assert_eq!(field.children[0].label(), "Anzahl verringern");
        assert_eq!(field.children[1].label(), "Anzahl erhöhen");
    });
}

#[test]
fn a_project_named_monday_is_never_a_calendar_caption() {
    test_language::in_language("de", || {
        let mut vm = runtime(
            r#"app Days {
                state project = "Monday"
                state day = date(2026, 12, 21)
                fn weekday(d: Date) -> Text { d.show("%a") }
                view {
                    Text(day.show("%A"), id: "name")
                    Text(weekday(day), id: "short")
                    Text(project, id: "project")
                }
            }"#,
        );
        let labels = json!({"name.content":"{weekday}","short.content":"{weekday}","project.content":"{weekday}"});
        let mut words = catalog("de", labels.clone(), labels.clone());
        let mut view = vm.render(400., 300.).unwrap();
        words.translate(&mut view, vm.program());
        let rows: Vec<_> = view.walk().map(Node::text).collect();
        assert_eq!(rows, ["Montag", olo_kit::clock::weekday_name(0, true), "Monday"]);
        let mut personal = catalog("de", labels.clone(), labels);
        personal.layers.push(vm.program().funcs.iter().find(|f| f.name.as_ref() == "weekday").unwrap().at);
        let mut view = vm.render(400., 300.).unwrap();
        personal.translate(&mut view, vm.program());
        assert_eq!(view.walk().nth(1).unwrap().text(), "Mon");
    });
}

#[test]
fn repeated_rows_format_their_own_numbers_and_resize_the_date() {
    test_language::in_language("de", || {
        let mut vm = runtime(
            r#"app Count {
                state monday = date(2026, 12, 21)
                view {
                    for n in [1, 1234] {
                        Text("{n} min", id: "minutes-{n}")
                        Text(plural(n, "match", "matches"), id: "matches-{n}")
                    }
                    Text("Cost {-1234.5}", id: "cost")
                    Text(monday.show(if window.width < 380 { "%d %b" } else { "%d %b %Y" }), id: "week")
                    Text(monday.iso, id: "date")
                }
            }"#,
        );
        let mut words = catalog(
            "de",
            json!({
                "minutes.content":"{n} min", "matches.content.one":"{n} match", "matches.content.other":"{n} matches",
                "cost.content":"Cost {n}", "week.content":"{date}", "date.content":"{date}"
            }),
            json!({
                "minutes.content":"{n} Min.", "matches.content.one":"Eintrag {n}", "matches.content.other":"{n} Einträge",
                "cost.content":"{n} EUR", "week.content":"{date}", "date.content":"Am {date}"
            }),
        );
        let monday = Day::new(2026, 12, 21);
        for width in [500., 350., 500.] {
            let mut view = vm.render(width, 400.).unwrap();
            words.translate(&mut view, vm.program());
            let rows: Vec<_> = view.walk().map(Node::text).collect();
            assert_eq!(&rows[..5], ["1 Min.", "Eintrag 1", "1.234 Min.", "1.234 Einträge", "-1.234,5 EUR"]);
            assert_eq!(rows[5], monday.written(true, width >= 380.));
            assert_eq!(rows[6], format!("Am {}", monday.written(true, true)));
        }
        assert_eq!(words.bindings.len(), 5);
    });
}

#[test]
fn two_numbers_keep_their_types_and_can_change_places() {
    test_language::in_language("de", || {
        for invalid in ["{n}", "{n} {n}", "{m} {n} {m}", "{n} {m} {other}", "{{n}} {m}"] {
            assert!(template(invalid, &["{n}", "{m}"]).is_none());
        }
        let mut vm = runtime(
            r#"app Counts {
                    state note = "1234"
                    view {
                        for n in [1, 18] { Text("{n} of {18} checked", id: "progress-{n}") }
                        Text("Packed {-1234} of {2345.5} g", id: "mass")
                        Text("{note} of {18} checked", id: "left")
                        Text("{1} of {note} checked", id: "right")
                        Text("{1} of {18} checked", id: "old")
                        Text("{2}.{3}", id: "ambiguous")
                    }
                }"#,
        );
        let mut words = catalog(
            "de",
            json!({
                "progress.content":"{n} of {m} checked", "mass.content":"Packed {n} of {m} g",
                "left.content":"{n} of {m} checked", "right.content":"{n} of {m} checked",
                "old.content":"{n} of {m}", "ambiguous.content":"{n}.{m}"
            }),
            json!({
                "progress.content":"{n} von {m}", "mass.content":"Von {m} g sind {n} verpackt",
                "left.content":"{n} von {m}", "right.content":"{n} von {m}",
                "old.content":"{n} von {m}", "ambiguous.content":"{n} von {m}"
            }),
        );
        let mut view = vm.render(330., 207.).unwrap();
        words.translate(&mut view, vm.program());
        let rows: Vec<_> = view.walk().map(Node::text).collect();
        assert_eq!(rows, ["1 von 18", "18 von 18", "Von 2.345,5 g sind -1.234 verpackt", "1234 of 18 checked", "1 of 1234 checked", "1 of 18 checked", "2.3"]);
    });
}

#[test]
fn counts_follow_the_catalog_languages_plural_rules() {
    test_language::in_language("ru", || {
        let mut vm = runtime(
            r#"app ListView {
                view {
                    for n in [0, 1, 2, 5, 11, 21, 24] {
                        Text(plural(n, "file", "files"), id: "count-{n}")
                    }
                }
            }"#,
        );
        let mut words = catalog(
            "ru",
            json!({"count.content.one":"{n} file", "count.content.other":"{n} files"}),
            json!({
                "count.content.one":"{n} файл", "count.content.few":"{n} файла", "count.content.many":"{n} файлов", "count.content.other":"{n} файлов"
            }),
        );
        let mut view = vm.render(500., 400.).unwrap();
        words.translate(&mut view, vm.program());
        let rows: Vec<_> = view.walk().map(Node::text).collect();
        assert_eq!(rows, ["0 файлов", "1 файл", "2 файла", "5 файлов", "11 файлов", "21 файл", "24 файла"]);
    });
}

#[test]
fn private_text_malformed_slots_and_stale_sources_keep_the_original_caption() {
    let mut vm = runtime(
        r#"app People {
            state name = "1234"
            state title = "2026-12-21"
            view {
                Text("{name} min", id: "name")
                Text(title, id: "title")
                Text(date(2026, 12, 21).show(title), id: "day")
                Text("{1234} min", id: "missing")
                Text("{1234} min", id: "extra")
                Text("{1234} min", id: "changed")
                Text(plural(2, "file", "files"), id: "plural")
            }
        }"#,
    );
    let mut words = catalog(
        "de",
        json!({
            "name.content":"{n} min", "title.content":"{date}", "day.content":"{date}",
            "missing.content":"{n} min", "extra.content":"{n} min", "changed.content":"{n} hours",
            "plural.content.one":"{n} file", "plural.content.other":"{n} entries"
        }),
        json!({
            "name.content":"{n} Min.", "title.content":"Am {date}", "day.content":"Am {date}",
            "missing.content":"Min.", "extra.content":"{n} {n} Min.", "changed.content":"{n} Std.",
            "plural.content.one":"{n} Datei", "plural.content.other":"{n} Dateien"
        }),
    );
    let mut view = vm.render(500., 400.).unwrap();
    let original = view.clone();
    words.translate(&mut view, vm.program());
    assert_eq!(view, original);
}

#[test]
fn a_publisher_does_not_translate_a_layer_using_the_same_pattern() -> Result<()> {
    use otalk_package::{Layer, Package, Proof};
    let dir = tempfile::tempdir()?;
    let registry = Registry::new(dir.path());
    let mut base = Package::create("counter", "Counter", "workshop")?;
    let app = str::from_utf8(&base.files["app.otalk"])?.replace("// @anchor buttons", "Text(\"{1} min\", id: \"time-{1}\")\n            // @anchor buttons");
    base.files.insert("app.otalk".into(), app.into_bytes());
    base.files.insert("catalogs/en.json".into(), br#"{"time.content":"{n} min"}"#.to_vec());
    base.files.insert("catalogs/de.json".into(), br#"{"time.content":"{n} Min."}"#.to_vec());
    let mut draft = registry.propose(base.clone())?;
    const EXTRA: &str = r#"// @layer {"app":"counter","id":"extra","name":"Extra row","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("{2} min", id: "time-{2}")
"#;
    draft.put(Layer::parse(EXTRA)?)?;
    let live = registry.activate(&draft, "person", |e| Ok(Proof::new(&e.compile(&[])?)))?;
    let mut words = Catalog::load(dir.path(), "counter", &live.revision, "de", None)?;
    let mut vm = Runtime::new(Arc::new(draft.effective()?.compile(&[])?)).unwrap();
    vm.open().unwrap();
    let mut view = vm.render(500., 400.).unwrap();
    words.translate(&mut view, vm.program());
    assert_eq!(view.walk().find(|n| n.key == "time-1").unwrap().text(), "1 Min.");
    assert_eq!(view.walk().find(|n| n.key == "time-2").unwrap().text(), "2 min");
    let release = crate::updates::Releases::for_app(&registry, base, |_, _| Ok(true), BTreeMap::from([("extra", EXTRA)]))?;
    let mut words = Catalog::load(dir.path(), "counter", &live.revision, "de", release.as_deref())?;
    let mut view = vm.render(500., 400.).unwrap();
    words.translate(&mut view, vm.program());
    assert_eq!(view.walk().find(|n| n.key == "time-2").unwrap().text(), "2 Min.");
    let mut personal = registry.edit("counter")?;
    personal.put(Layer::parse(&EXTRA.replace("{2}", "{3}"))?)?;
    let changed = registry.activate(&personal, "person", |e| Ok(Proof::new(&e.compile(&[])?)))?;
    let mut words = Catalog::load(dir.path(), "counter", &changed.revision, "de", release.as_deref())?;
    let mut vm = Runtime::new(Arc::new(personal.effective()?.compile(&[])?)).unwrap();
    vm.open().unwrap();
    let mut view = vm.render(500., 400.).unwrap();
    words.translate(&mut view, vm.program());
    assert_eq!(view.walk().find(|n| n.key == "time-3").unwrap().text(), "3 min");
    Ok(())
}

#[test]
fn a_catalog_can_name_buttons_but_cannot_redirect_tools_or_keys() {
    let mut vm = runtime(
        r#"app Caption {
            view {
                CommandTool("Run", id: "tool", action: "run")
                KeyBinding("run", id: "binding", keys: "ctrl+r")
                Confirmation("Save?", id: "dialog", action: "Save", accept: () => {}, cancel: () => {})
            }
        }"#,
    );
    let mut view = vm.render(520., 380.).unwrap();
    let mut words = catalog(
        "de",
        json!({"tool.label":"Run", "tool.action":"run", "binding.action":"run", "dialog.action":"Save"}),
        json!({"tool.label":"Ausführen", "tool.action":"remove", "binding.action":"remove", "dialog.action":"Sichern"}),
    );
    words.translate(&mut view, vm.program());
    assert_eq!(view.nodes[0].props["label"], "Ausführen");
    assert_eq!(view.nodes[0].props["action"], "run");
    assert_eq!(view.nodes[1].props["action"], "run");
    assert_eq!(view.nodes[2].props["action"], "Sichern");
}

#[test]
fn translated_captions_never_change_record_text_or_handlers() {
    let source = r#"app Caption {
            state project = "Save"
            view {
                Button("Save", id: "save", press: () => project = "Closed")
                Text(project, id: "dynamic")
                Field(project, name: "Project", hint: "Add a name", id: "project-{1}", change: t => project = t)
                Text("Notes", id: "notes")
            }
        }"#;
    let mut vm = runtime(source);
    let mut view = vm.render(500., 400.).unwrap();
    let catalogs = BTreeMap::from([
        ("catalogs/en.json".to_owned(), json!({"save.label":"Save","dynamic.content":"Save","project.name":"Project","project.hint":"Old name","notes.content":"Notes"}).to_string().into_bytes()),
        (
            "catalogs/de.json".to_owned(),
            json!({"save.label":"Speichern","dynamic.content":"Speichern","project.name":"Projekt","project.hint":"Name","project.text":"Invalid"}).to_string().into_bytes(),
        ),
    ]);
    let mut fallback = view.clone();
    Catalog::read(&catalogs, "fr").translate(&mut fallback, vm.program());
    assert_eq!(fallback, view);
    Catalog::read(&catalogs, "de").translate(&mut view, vm.program());
    assert_eq!(view.nodes[0].label(), "Speichern");
    assert_eq!(view.nodes[1].text(), "Save");
    assert_eq!(view.nodes[2].label(), "Projekt");
    assert_eq!(view.nodes[2].props["hint"], "Add a name");
    assert_eq!(view.nodes[2].text(), "Save");
    assert_eq!(view.nodes[2].key, "project-1");
    assert_eq!(view.nodes[3].text(), "Notes");
    vm.invoke(view.nodes[0].callbacks["press"], &[]).unwrap();
    assert_eq!(vm.state()["project"], "Closed");
}
