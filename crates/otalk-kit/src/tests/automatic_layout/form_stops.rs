use super::*;

fn focus_slider(w: &Native, name: &'static str) {
    lint::drawn(w, move |cx| {
        let nodes = cx.agent_nodes();
        let index = nodes.iter().position(|n| n.role == "Slider" && n.name.as_ref().is_some_and(|s| s.as_ref() == name)).unwrap();
        assert!(cx.focus_agent_node(index));
    });
    wait(w);
}

fn channel(nodes: &[UiNode], title: &str) {
    let slider = part(nodes, "Slider", title);
    assert!(slider.focused, "{title} lost focus");
    let level = named(nodes, &format!("{title} level"));
    near(level.height, m::LABEL_ROW, "full caption");
    near(level.y, named(nodes, "Channels").y, "the focused row starts at the top");
    encloses(named(nodes, "Channels"), slider);
}

#[test]
fn translated_actions_leave_room_for_the_whole_slider() {
    let _lint = Lint::new();
    let source = MIXER.replace("\"Mute\"", "\"Stumm\"").replace("\"Reset\"", "\"Zurücksetzen\"").replace("\"Restore\"", "\"Laden\"").replace("\"Save\"", "\"Sichern\"");
    let hub = open_source(&source);
    let w = &hub.windows[&1];
    for scale in SCALES {
        let wide = room(w, 840, 560, scale);
        let thumb = part(&wide, "Slider", "Voice").height;
        for (width, height) in [(330, 207), (360, 207), (365, 207), (408, 204)] {
            let nodes = room(w, width, height, scale);
            near(part(&nodes, "Slider", "Voice").height, thumb, "the whole slider is visible");
            let [mono, reset, restore, save] = ["Mono", "Zurücksetzen", "Laden", "Sichern"].map(|name| named(&nodes, name));
            for action in [reset, restore, save] {
                near(action.y, mono.y, "one row of actions");
            }
            assert!(reset.x - right(mono) >= m::STACK - 1.);
            near(restore.x - right(reset), m::TIGHT, "button gap");
            near(save.x - DEFAULT_RING - right(restore), m::TIGHT, "gap outside the ring");
            near(right(save) + DEFAULT_RING, right(named(&nodes, "Channels")), "ring at the trailing edge");
        }
    }
    w.close();
}

#[test]
fn flexible_action_groups_keep_their_outer_gaps_and_explicit_margins() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Alignment {
        view {
            Panel(density: .compact) {
                ActionBar(name: "Centered") {
                    Space()
                    Button("First")
                    Space()
                    Button("Last")
                    Space()
                }
                ActionBar(name: "Settings") {
                    Switch(false, label: "Mono")
                    Space()
                    Button("Reset")
                    Button("Restore")
                    Button("Save", kind: .main, margin_right: 12)
                }
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        let wide = room(w, 840, 207, scale);
        let [bar, first, last] = ["Centered", "First", "Last"].map(|name| named(&wide, name));
        let lead = first.x - bar.x;
        near(right(bar) - right(last), lead, "equal outside spaces");
        near(last.x - right(first), lead + m::TIGHT, "one extra gap between the buttons");
        let small = room(w, 356, 207, scale);
        let [bar, mono, restore, save] = ["Settings", "Mono", "Restore", "Save"].map(|name| named(&small, name));
        near(save.y, mono.y, "the last button stays on the same row");
        near(right(bar) - right(save), m::SPACING, "explicit right margin");
        near(save.x - right(restore), m::TIGHT + DEFAULT_RING, "default left margin");
    }
    w.close();
}

#[test]
fn the_focused_channel_keeps_its_reading_after_tab_and_reflow() {
    let _lint = Lint::new();
    let source = MIXER
        .replace("state current = Mix()", "state current = Mix()\n    state expanded = false")
        .replace(
            "Toolbar(subject: .music)",
            r#"if expanded {
                    Toolbar(id:"extra") {
                        Slider(1, name:"Guest", from:0, to:100)
                        Text("1%", digits:true)
                    }
                }
                Toolbar(subject: .music, id:"music-row")"#,
        )
        .replace(
            "Panel(density: .compact)",
            r#"Commands("View") { Button("Add guest", id:"guest", press:()=>expanded = !expanded) }
            Panel(density: .compact)"#,
        );
    let hub = open_source(&source);
    let w = &hub.windows[&1];
    for scale in SCALES {
        room(w, 330, 207, scale);
        focus_slider(w, "Voice");
        channel(&lint::nodes(w), "Voice");
        type_key(w, "tab");
        channel(&lint::nodes(w), "Music");
        for _ in 0..2 {
            press(w, "otalk:guest");
            wait(w);
            channel(&lint::nodes(w), "Music");
        }
        type_key(w, "tab");
        channel(&lint::nodes(w), "Effects");
        type_key(w, "shift-tab");
        channel(&lint::nodes(w), "Music");
        let wide = room(w, 840, 560, scale);
        assert!(!wide.iter().any(|n| n.role == "ScrollBar" && !n.offscreen));
        type_key(w, "right");
        assert_eq!(read(w, "Music level"), "31%");
        assert!(part(&wide, "Slider", "Music").focused);
        channel(&room(w, 408, 204, scale), "Music");
        type_key(w, "left");
        assert_eq!(read(w, "Music level"), "30%");
    }
    w.close();
}

#[test]
fn a_recovered_sighting_keeps_the_warning_and_back_button_while_tabbing_past_errors() {
    let _lint = Lint::new();
    let hub = open_source(&[example_file("fieldbook/app.otalk"), example_file("fieldbook/survey.otalk")].join("\n"));
    let old = &hub.windows[&1];
    let mut saved: serde_json::Value = serde_json::from_str(&on(old, |w, cx| w.save_state(cx)).unwrap()).unwrap();
    old.close();
    // The log changed after this window saved its original and draft.
    saved["state"]["selected"] = json!(1);
    saved["state"]["editing"] = json!(true);
    saved["state"]["original"] = json!({"species":"Mallard","count":6,"note":"At the bend"});
    saved["state"]["draft"] = json!({"species":"B".repeat(97),"count":6,"note":"N".repeat(161)});
    saved["state"]["countInvalid"] = json!(true);
    saved["inputs"] = json!({"count-0":{"draft":"1000","selection":{"start":0,"end":0},"offset":null,"focused":false}});
    let mut next = Hub::new(hub.options.clone(), Proxy::new(|_| {}));
    next.open(Some(serde_json::from_value(saved).unwrap()));
    let w = &next.windows[&1];
    wait(w);
    for scale in SCALES {
        room(w, 330, 207, scale);
        for label in ["Species", "Count", "Note"] {
            if label != "Species" {
                type_key(w, "tab");
            }
            let nodes = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
            let field = part(&nodes, "TextInput", label);
            assert!(field.focused, "{field:?}");
            near(field.height, m::CONTROL_HEIGHT, "the focused field");
            let back = part(&nodes, "Button", "Back");
            near(back.height, m::CONTROL_HEIGHT, "Back");
            assert!(back.enabled && back.clickable);
            let warning = nodes.iter().find(|n| n.role == "Error" && n.name.as_deref().is_some_and(|s| s.starts_with("This sighting changed"))).unwrap();
            assert!(!warning.offscreen && warning.height >= m::LABEL_ROW - 1., "{warning:?}");
            inside(warning, 330, 207);
            separate(warning, field);
            separate(warning, back);
        }
        click_button(w, "Back");
        click_button(w, "Resume");
    }
    w.close();
}

#[test]
fn a_short_status_has_room_to_scroll_past_the_last_slider() {
    let _lint = Lint::new();
    let hub = open_source(&MIXER);
    let w = &hub.windows[&1];
    let nodes = room(w, 330, 207, 1.);
    let area = named(&nodes, "Channels");
    let down = olo_kit::point(px(right(area) - SCROLL_BAR / 2.), px(bottom(area) - SCROLL_BAR / 2.));
    // Reach the end with either the native line step or whole-row arrows.
    for _ in 0..12 {
        click_at(w, down, olo_kit::MouseButton::Left, true);
        click_at(w, down, olo_kit::MouseButton::Left, false);
    }
    wait(w);
    let final_view = lint::nodes(w);
    let status = named(&final_view, "Simulated mix");
    let list = named(&final_view, "Channels");
    assert!(status.y - list.y < m::SPACING);
    assert!(final_view.iter().all(|n| n.role != "Slider" || n.offscreen));
    w.close();
}

#[test]
fn a_cut_row_is_outside_the_hit_area_until_focus_reveals_it() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Studio {
        state clicks=0
        state level=70
        view { Panel(density:.compact) {
            ItemList(id:"lines",name:"Channels",height:51) {
                Form {
                    Toolbar { Slider(level, name:"Voice",from:0,to:100,change:n=>level=n.round()); Text("70%",digits:true) }
                    FieldRow { Button("Normalize",press:()=>clicks+=1) }
                    Toolbar { Slider(level,name:"Effects",from:0,to:100,change:n=>level=n.round()); Text("70%",digits:true) }
                }
            }
            Text("{clicks}",name:"Edits")
        } }
    }"#,
    );
    let w = &hub.windows[&1];
    let nodes = room(w, 330, 207, 1.);
    let next = nodes.iter().find(|n| n.name.as_deref() == Some("Normalize")).unwrap();
    assert!(next.offscreen);
    let y = bottom(named(&nodes, "Channels")) - 2.;
    assert!(y > next.y && y < bottom(next));
    let at = olo_kit::point(px(next.x + next.width / 2.), px(y));
    click_at(w, at, olo_kit::MouseButton::Left, true);
    click_at(w, at, olo_kit::MouseButton::Left, false);
    wait(w);
    assert_eq!(read(w, "Edits"), "0");
    focus_slider(w, "Voice");
    type_key(w, "tab");
    let on_screen = lint::nodes(w);
    assert!(named(&on_screen, "Normalize").focused);
    click_button(w, "Normalize");
    assert_eq!(read(w, "Edits"), "1");
    w.close();
}

#[test]
fn removing_the_top_channel_can_move_the_list_without_moving_the_remaining_controls() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Setup {
        state separate=false
        state gain=50
        view meter(title:Text) {
            Toolbar(id:title) {
                Slider(gain,name:title,from:0,to:100,change:v=>gain=v.round())
                Text("50%",name:"{title} level",digits:true)
            }
        }
        view {
            Panel(density:.compact) {
                if separate { FieldRow { meter("Voice") } }
                ItemList(id:"mix",name:"Channels",height:51) {
                    Form(id:"knobs") {
                        if !separate { meter("Voice") }
                        meter("Music")
                        meter("Effects")
                    }
                    ListItem { Text("Simulated mix",style:.caption) }
                }
            }
            Commands("View") { Button("Separate",id:"separate",press:()=>separate = !separate) }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    let before = room(w, 330, 207, 1.);
    let top = named(&before, "Channels").y;
    let music = before.iter().find(|n| n.name.as_deref() == Some("Music level")).unwrap().y;
    focus_slider(w, "Music");
    channel(&lint::nodes(w), "Music");
    press(w, "otalk:separate");
    wait(w);
    let moved = lint::nodes(w);
    near(named(&moved, "Channels").y - top, music - top, "the list moved one row");
    channel(&moved, "Music");
    w.close();
}

#[test]
fn adjacent_checkboxes_keep_their_words_and_the_gap_between_them() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Roster {
        view { Panel(density: .compact) {
            ActionBar {
                Text("2", name: "Selection")
                Check(false, "Closed")
                Check(true, "Locked")
            }
        } }
    }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for width in 330..=334 {
            let nodes = room(w, width, 207, scale);
            let ink = lint::drawn(w, review::drawn_text);
            let right_edge = |s: &str| ink.iter().find(|t| t.label == s).unwrap().rect.right();
            let closed = named(&nodes, "Closed");
            let locked = named(&nodes, "Locked");
            for item in [closed, locked] {
                let end = right_edge(item.name.as_deref().unwrap());
                assert!(end <= right(item) + 0.01, "Label ends at {end} outside {item:?} at {width}pt and {scale}×");
            }
            let gap = locked.x - right_edge("Closed");
            assert!(gap + 0.5 / scale + 0.01 >= m::TIGHT, "{gap}pt between labels at {width}pt and {scale}×");
            near(closed.y, locked.y, "aligned checkboxes");
        }
    }
    w.close();
}

#[test]
fn the_trailing_checkbox_keeps_its_painted_text_inside_the_toolbar() {
    let _lint = Lint::new();
    for kind in ["Check", "Switch"] {
        let source = MIXER.replace("Switch(current.muted", &format!("{kind}(current.muted")).replace("\"Mute\"", "\"Stumm\"");
        let hub = open_source(&source);
        let w = &hub.windows[&1];
        for scale in SCALES {
            let thumb = part(&room(w, 840, 560, scale), "Slider", "Voice").height;
            for (width, height) in [(330, 207), (339, 207), (340, 207), (345, 207), (408, 204)] {
                let nodes = room(w, width, height, scale);
                let check = named(&nodes, "Stumm");
                let text = lint::drawn(w, review::drawn_text);
                let word = text.iter().find(|t| t.label == "Stumm").unwrap();
                assert!(word.rect.right() <= right(check) + 0.01, "{kind} at {width}×{height}, {scale}×, word ends at {}, checkbox at {}", word.rect.right(), right(check));
                let edge = right(named(&nodes, "Channels"));
                near(right(check), edge, "checkbox aligned with channel area");
                near(part(&nodes, "Slider", "Voice").height, thumb, "full thumb under an English footer");
            }
        }
        w.close();
    }
}

#[test]
fn the_preset_icon_gives_way_before_the_last_switch_wraps() {
    let _lint = Lint::new();
    for (scale, narrow) in [(1.25, 334), (2., 333)] {
        // A one-pixel margin leaves too little room for the icon
        // at a window width that the test can request in whole points.
        let source = MIXER.replace("\"Mute\"", "\"Stumm\"").replacen("Toolbar()", &format!("Toolbar(margin_right: {})", 1. / scale), 1);
        let hub = open_source(&source);
        let w = &hub.windows[&1];
        let thumb = part(&room(w, 840, 560, scale), "Slider", "Voice").height;
        for width in [narrow + 1, narrow, narrow + 1] {
            let nodes = room(w, width, 207, scale);
            let first = part(&nodes, "Segment", "Speech");
            let left = first.x - named(&nodes, "Channels").x;
            near(named(&nodes, "Stumm").y, first.y, "the switch stays beside the presets");
            near(part(&nodes, "Slider", "Voice").height, thumb, "the slider stays visible");
            if width == narrow {
                near(left, 0., "no icon");
            } else {
                assert!(left > m::SPACING, "the icon returns at {width}pt and {scale}×");
            }
        }
        w.close();
    }
}

#[test]
fn a_toolbar_keeps_its_share_of_a_field_row_before_pixel_rounding() {
    let _lint = Lint::new();
    let source = r#"app Presets {
        state chosen = 0
        state muted = false
        view {
            Panel(density: .compact) {
                FieldRow() {
                    Toolbar(name: "Presets") {
                        Choices(["Speech", "Music", "Film"], chosen, subjects: [.voice, .music, .film], name: "Mode", change: i => chosen = i)
                        Space()
                        Switch(muted, label: "Stumm", change: b => muted = b)
                    }
                    Text("Settings")
                }
            }
        }
    }"#;
    // The icon fits only in the wider window. At 1.5× a one-pixel
    // margin on the 830pt split leaves exactly 464 pixels for the toolbar.
    for (scale, narrow, row) in [
        (1., 655, "FieldRow()"),
        (1., 656, "FieldRow(margin_right: 0.5)"),
        (1.5, 656, "FieldRow()"),
        (2., 656, "FieldRow(margin_right: 0.5)"),
        (1., 828, "Split(balance: .trailing)"),
        (1.5, 829, "Split(balance: .trailing)"),
        (1.5, 829, "Split(balance: .trailing, margin_right: 1.0 / 1.5)"),
        (2., 828, "Split(balance: .trailing)"),
    ] {
        let hub = open_source(&source.replace("FieldRow()", row));
        let w = &hub.windows[&1];
        // At 1× the first column has the same bounds at 657 and 658pt.
        for width in [narrow + 1, narrow, narrow + 1, narrow + 2, narrow + 3] {
            let nodes = room(w, width, 207, scale);
            let first = part(&nodes, "Segment", "Speech");
            let bar = part(&nodes, "Group", "Presets");
            let last = named(&nodes, "Stumm");
            near(first.y, last.y, "one toolbar row");
            let ink = lint::drawn(w, review::drawn_text);
            let baseline = |name: &str| ink.iter().find(|t| t.label == name).unwrap().baseline;
            assert!((baseline("Settings") - baseline("Stumm")).abs() < 0.5 / scale, "{width}pt at {scale}×");
            near(right(last), right(bar), "the switch keeps the trailing edge");
            assert_eq!(first.x > bar.x + m::SPACING, width > narrow, "icon at {width}pt and {scale}×");
        }
        w.close();
    }
}

#[test]
fn a_toolbar_keeps_its_natural_height_beside_other_content() {
    let _lint = Lint::new();
    let source = r#"app Heights {
        state mode = 0
        view {
            Panel(density: .compact) {
                Split(balance: .trailing, name: "Columns") {
                    Toolbar(name: "Tools") {
                        Choices(["Speech", "Music", "Film"], mode, subjects: [.voice, .music, .film], name: "Mode", change: n => mode = n)
                        Space()
                        Switch(false, label: "Stumm")
                    }
                    Text("Settings", name: "Output")
                }
            }
        }
    }"#;
    let bar = "Toolbar(name: \"Tools\")";
    let label = "Text(\"Settings\", name: \"Output\")";
    for (variant, code) in [
        ("plain", source.to_owned()),
        ("wrapped", source.replace("Space()", "Button(\"Another choice\", width: 182)")),
        ("sized", source.replace(bar, "Toolbar(name: \"Tools\", height: 72)")),
        ("titled", source.replace(label, "Section(title: \"Preferences\") { Text(\"Settings\", name: \"Output\") }")),
    ] {
        let hub = open_source(&code);
        let w = &hub.windows[&1];
        for scale in SCALES {
            let nodes = room(w, 840, 207, scale);
            let [columns, tools, output, mute] = ["Columns", "Tools", "Output", "Stumm"].map(|name| named(&nodes, name));
            near(tools.y, columns.y, "the toolbar starts at the top of the split");
            assert!(columns.height > tools.height);
            match variant {
                "wrapped" => {
                    assert!(tools.height >= 2. * m::CONTROL_HEIGHT);
                    near(output.y, tools.y, "the other column stays at the top");
                }
                "sized" => {
                    near(tools.height, 72., "explicit toolbar height");
                    near(mute.y + mute.height / 2., tools.y + tools.height / 2., "centred inside the specified height");
                    near(output.y, tools.y, "the other column keeps its top edge");
                }
                "titled" => {
                    near(named(&nodes, "Preferences").y, tools.y, "section title at the top");
                    assert!(output.y > mute.y);
                }
                _ => near(tools.height, 28., "the toolbar fits its icon"),
            }
        }
        w.close();
    }
}

#[test]
fn a_wrapped_icon_and_a_tall_icon_have_different_baselines() {
    let _lint = Lint::new();
    for (size, width, wrapped) in [(16, 300, true), (48, 200, false)] {
        let hub = open_source(&format!(
            r#"app Marks {{
            view {{
                Panel(density: .compact) {{
                    FieldRow {{
                        Toolbar(name: "Tools") {{
                            Icon("audio", size: {size})
                            Switch(false, label: "Stumm", width: {width})
                        }}
                        Text("Settings", name: "Output")
                    }}
                }}
            }}
        }}"#
        ));
        let w = &hub.windows[&1];
        for scale in SCALES {
            let nodes = room(w, 656, 207, scale);
            let top = named(&nodes, "Tools").y;
            let label = named(&nodes, "Output");
            if wrapped {
                near(label.y, top, "alignment beside a wrapped icon");
                assert!(named(&nodes, "Stumm").y > top + m::LABEL_ROW);
            } else {
                let ink = lint::drawn(w, review::drawn_text);
                let baseline = |name: &str| ink.iter().find(|t| t.label == name).unwrap().baseline;
                assert!((baseline("Settings") - baseline("Stumm")).abs() < 0.5 / scale);
            }
        }
        w.close();
    }
}

#[test]
fn resizing_the_other_column_keeps_the_preset_control() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Mode {
        state chosen = 0
        view {
            Panel(density: .compact) {
                FieldRow {
                    Toolbar(name: "Tools", margin_right: 8) {
                        Choices(["Speech", "Music", "Film"], chosen, name: "Preset", change: n => chosen = n)
                        Space()
                        Switch(false, label: "Stumm")
                    }
                    Text("Settings")
                }
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    let presentation = |width| {
        let nodes = room(w, width, 207, 1.);
        let bar = named(&nodes, "Tools");
        let segments = nodes.iter().filter(|n| !n.offscreen && n.role == "Segment").count();
        let menu = nodes.iter().any(|n| !n.offscreen && n.role == "ComboBox" && n.name.as_deref() == Some("Preset"));
        assert!(matches!((segments, menu), (3, false) | (0, true)));
        (bar.x, bar.y, bar.width, bar.height, segments)
    };
    // The extra pixel belongs to Settings. Keep the first column's
    // controls in the same form while its bounds stay the same.
    let first = presentation(585);
    assert_eq!(presentation(586), first);
    assert_eq!(presentation(585), first);
    w.close();
}

#[test]
fn a_toolbar_can_join_a_row_without_changing_its_own_bounds() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Tracks {
        view { Panel(pad:12) {
            FieldRow {
                Toolbar(name:"Controls") { Icon("audio",size:48); Switch(false,label:"Mute") }
                Text("Settings")
                Text("State")
            }
        } }
    }"#,
    );
    let w = &hub.windows[&1];
    let before = room(w, 330, 207, 1.);
    let after = room(w, 954, 207, 1.);
    let bounds = |nodes: &[UiNode]| {
        let n = named(nodes, "Controls");
        (n.x, n.y, n.width, n.height)
    };
    assert_eq!(bounds(&before), bounds(&after));
    let lines = lint::drawn(w, review::drawn_lines);
    near(baseline(&lines, "Mute"), baseline(&lines, "Settings"), "the toolbar and the other columns");
    w.close();
}

#[test]
fn a_scrolled_outer_pane_keeps_the_inner_channel_stops_on_resize() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Studio {
        state level = 80
        view { Panel(density:.compact) {
            Column(scroll:true, height:120, fill_width:1, id:"outer") {
                Text("Heading", height:72, shrink:0)
                ItemList(height:51, shrink:0, fill_width:1, name:"Channels", id:"channels") {
                    Form {
                        Toolbar { Slider(level, name:"Voice", from:0, to:100, change:v=>level=v.round()); Text("80%", name:"Voice level", digits:true) }
                        Toolbar { Slider(30, name:"Music", from:0, to:100, change:v=>level=v.round()); Text("30%", name:"Music level", digits:true) }
                        Toolbar { Slider(10, name:"Effects", from:0, to:100, change:v=>level=v.round()); Text("10%", name:"Effects level", digits:true) }
                    }
                }
                Text("Other settings", height:120, shrink:0)
            }
        } }
    }"#,
    );
    let w = &hub.windows[&1];
    let nodes = room(w, 330, 254, 1.);
    let heading = part(&nodes, "Label", "Heading");
    let at = olo_kit::point(px(heading.x + heading.width / 2.), px(heading.y + heading.height / 2.));
    on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(48.)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
    assert_eq!(on(w, |w, _| w.controls.offsets()["outer"].1), -48.);
    room(w, 408, 254, 1.);
    focus_slider(w, "Voice");
    type_key(w, "tab");
    channel(&lint::nodes(w), "Music");
    w.close();
}

#[test]
fn a_form_at_the_bottom_stays_there_when_a_second_row_fits() {
    let _lint = Lint::new();
    let app = MIXER.replace("ItemList(id: \"channels\"", "ItemList(height: if window.narrow { 51 } else { 105 }, id: \"channels\"");
    let hub = open_source(&app);
    let w = &hub.windows[&1];
    let nodes = room(w, 330, 470, 1.);
    let area = named(&nodes, "Channels");
    let at = olo_kit::point(px(area.x + 4.), px(area.y + area.height / 2.));
    for _ in 0..3 {
        on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(48.)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
    }
    let last = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
    assert_eq!(part(&last, "ScrollBar", olo_kit::words::tr("Scroll Bar")).value.as_deref(), Some("1.00"));
    let wide = room(w, 840, 470, 1.);
    assert_eq!(part(&wide, "ScrollBar", olo_kit::words::tr("Scroll Bar")).value.as_deref(), Some("1.00"));
    near(named(&wide, "Channels").y, named(&wide, "Effects level").y, "channel at the new end");
    w.close();
}

#[test]
fn restoring_a_short_form_keeps_its_last_row_in_view() {
    let _lint = Lint::new();
    let app = MIXER.replace("ItemList(id: \"channels\"", "ItemList(height: 51, id: \"channels\"");
    let program = Arc::new(compile(Inputs { app: &app, ..Default::default() }).unwrap());
    let desk = Desktop::new("olo.otalk-layout", "Mixer", move || Ok(otalk_runtime::Runtime::new(program.clone())?)).size(330., 470.);
    let mut hub = Hub::new(Arc::new(desk.options), Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    let nodes = room(w, 330, 470, 1.);
    let area = named(&nodes, "Channels");
    let at = olo_kit::point(px(area.x + 4.), px(area.y + area.height / 2.));
    for _ in 0..3 {
        on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(48.)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
    }
    let last = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
    assert_eq!(part(&last, "ScrollBar", olo_kit::words::tr("Scroll Bar")).value.as_deref(), Some("1.00"));
    let saved = on(w, |w, cx| w.save_state(cx)).unwrap();
    let offset = on(w, |w, _| w.controls.offsets()["channels"].1);
    w.close();

    let mut restored = Hub::new(hub.options.clone(), Proxy::new(|_| {}));
    restored.open(Some(serde_json::from_str(&saved).unwrap()));
    let w = &restored.windows[&1];
    wait(w);
    let nodes = room(w, 330, 470, 1.);
    near(on(w, |w, _| w.controls.offsets()["channels"].1), offset, "restored last row");
    assert_eq!(part(&nodes, "ScrollBar", olo_kit::words::tr("Scroll Bar")).value.as_deref(), Some("1.00"));
    w.close();
}

#[test]
fn tab_reveals_labeled_fields_above_tall_messages_in_item_lists() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Mail {
            state draft = ""
            view { Panel {
                ItemList(id:"addresses", name:"Addresses", height:40) {
                    Form(labels:.beside) {
                        Labeled("From:") { Field(draft, name:"From", focus:true, change:s=>draft=s) }
                        Labeled("To:") {
                            Field(draft, name:"To", change:s=>draft=s)
                            Problem("Enter an address.", height:64)
                        }
                        Labeled("Cc:") {
                            Row { Field(draft, name:"Cc", change:s=>draft=s) }
                            Help("Separate addresses with commas.", height:64)
                        }
                    }
                }
                ItemList(id:"letter", name:"Letter", height:40) {
                    Labeled("Subject:") { Field(draft, name:"Subject", change:s=>draft=s) }
                    Labeled("Reply:") {
                        Field(draft, name:"Reply", change:s=>draft=s)
                        Problem("Enter a return address.", height:64)
                    }
                }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    let first = room(w, 480, 320, 1.5);
    assert!(part(&first, "TextInput", "From").focused);
    let visit = |key, list, name| {
        type_key(w, key);
        let nodes = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
        let field = part(&nodes, "TextInput", name);
        assert!(field.focused, "{field:?}");
        near(field.height, m::CONTROL_HEIGHT, name);
        encloses(named(&nodes, list), field);
    };
    visit("tab", "Addresses", "To");
    visit("tab", "Addresses", "Cc");
    let before = on(w, |w, _| w.controls.offsets());
    assert!(before["addresses"].1 < 0.);
    assert_eq!(before["letter"].1, 0.);
    visit("tab", "Letter", "Subject");
    visit("tab", "Letter", "Reply");
    let after = on(w, |w, _| w.controls.offsets());
    assert!(after["letter"].1 < 0.);
    assert_eq!(after["addresses"], before["addresses"]);
    visit("shift-tab", "Letter", "Subject");
    visit("shift-tab", "Addresses", "Cc");
    visit("shift-tab", "Addresses", "To");
    w.close();
}

#[test]
fn a_tall_row_keeps_the_field_under_the_pointer_visible() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Survey {
        state note = "Three"
        view { Panel {
            ItemList(width:200, height:51, name:"Notes", id:"notes") {
                Form {
                    FieldRow { Field("One",name:"A"); Field("Two",name:"B"); Field(note,name:"C",change:t=>note=t) }
                }
            }
        } }
    }"#,
    );
    let w = &hub.windows[&1];
    let nodes = room(w, 330, 207, 1.);
    let list = named(&nodes, "Notes");
    let at = olo_kit::point(px(list.x + list.width * 0.5), px(list.y + list.height * 0.5));
    on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(200.)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
    let before = on(w, |w, _| w.controls.offsets()["notes"].1);
    assert!(before < 0.);
    let nodes = lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes);
    let field = part(&nodes, "TextInput", "C");
    let at = olo_kit::point(px(field.x + field.width / 2.), px(field.y + field.height / 2.));
    for down in [true, false] {
        click_at(w, at, olo_kit::MouseButton::Left, down);
    }
    wait(w);
    let nodes = lint::nodes(w);
    assert!(part(&nodes, "TextInput", "C").focused);
    near(on(w, |w, _| w.controls.offsets()["notes"].1), before, "clicking the visible field keeps it in place");
    w.close();
}

const PREVIEW_OPTIONS: &str = r#"app Export {
    state room = 202
    state invalid = false
    state active = false
    state pointer = true
    state delay = "0"
    state filename = "Harbour"
    state format = 0
    state place = 0
    view {
        Panel(density:.compact) {
            Split(height:room) {
                Preview("", name:"Preview")
                Form(id:"options", name:"Options", labels:.beside, density:.compact) {
                    Check(active, label:"Window", change:b=>active=b)
                    Check(false, label:"Frame", disabled:true)
                    Check(pointer, label:"Pointer", change:b=>pointer=b)
                    Labeled("Delay:") { Field(delay, name:"Delay", change:s=>delay=s); Text("seconds") }
                    Line()
                    Labeled("Name:") {
                        Field(filename, name:"Name", change:s=>filename=s)
                        if invalid { Problem("Choose a shorter name.", height:49) }
                    }
                    Labeled("Format:") { Choices(["PNG","JPEG"], format, name:"Format", presentation:.menu, change:i=>format=i) }
                    Labeled("Save in:") { Choices(["Home","Pictures"], place, name:"Destination", presentation:.menu, change:i=>place=i) }
                }
            }
        }
        Commands("Size") {
            Button("Show problem", id:"problem", press:()=>{ room=224; invalid=true })
            Button("Small", id:"small", press:()=>room=33)
            Button("Large", id:"large", press:()=>room=320)
        }
    }
}"#;

fn scroll_preview(w: &Native, distance: f32) -> Vec<UiNode> {
    let nodes = lint::nodes(w);
    let area = named(&nodes, "Options");
    let at = olo_kit::point(px(area.x + 4.), px(area.y + area.height / 2.));
    on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(distance)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
    lint::drawn(w, |cx| olo_kit::agent::tree(cx).nodes)
}

fn preview_controls(nodes: &[UiNode]) {
    let area = named(nodes, "Options");
    for node in nodes.iter().filter(|n| !n.offscreen && matches!(n.role.as_str(), "CheckBox" | "TextInput" | "ComboBox")) {
        near(node.height, m::CONTROL_HEIGHT, node.name.as_deref().unwrap_or("control"));
        encloses(area, node);
    }
}

#[test]
fn a_preview_form_keeps_the_last_menu_whole_and_usable() {
    let _lint = Lint::new();
    for scale in SCALES {
        let hub = open_source(PREVIEW_OPTIONS);
        let w = &hub.windows[&1];
        let first = room(w, 720, 420, scale);
        near(named(&first, "Options").height, 202., "form height");
        preview_controls(&first);
        assert!(first.iter().any(|n| n.name.as_deref() == Some("Destination") && n.offscreen));
        let bottom = scroll_preview(w, 480.);
        preview_controls(&bottom);
        near(part(&bottom, "ComboBox", "Destination").height, m::CONTROL_HEIGHT, "last menu");
        click_button(w, "Destination");
        assert!(lint::drawn(w, |cx| {
            let popup = menu::shown(cx).expect("Destination menu");
            let choice = popup.entries("").entries.into_iter().find(|e| e.label == "Pictures").unwrap();
            menu::choose_shown(cx, &choice.command)
        }));
        wait(w);
        assert_eq!(read(w, "Destination"), "Pictures");
        w.close();
    }
}

#[test]
fn the_end_of_a_preview_form_survives_a_taller_message_and_a_short_tile() {
    let _lint = Lint::new();
    for scale in SCALES {
        let hub = open_source(PREVIEW_OPTIONS);
        let w = &hub.windows[&1];
        room(w, 720, 420, scale);
        press(w, "otalk:problem");
        wait(w);
        let bottom = scroll_preview(w, 480.);
        preview_controls(&bottom);
        let form = named(&bottom, "Options");
        near(form.height, 224., "form with a warning");
        near(named(&bottom, "Pointer").y, form.y, "first whole check");
        assert!(bottom.iter().any(|n| n.name.as_deref() == Some("Frame") && n.offscreen));
        press(w, "otalk:small");
        wait(w);
        let short = lint::nodes(w);
        near(named(&short, "Options").height, 33., "short form");
        preview_controls(&short);
        near(part(&short, "ComboBox", "Destination").height, m::CONTROL_HEIGHT, "last menu after resize");
        let top = scroll_preview(w, -480.);
        preview_controls(&top);
        near(named(&top, "Window").height, m::CONTROL_HEIGHT, "first checkbox");
        press(w, "otalk:large");
        wait(w);
        let whole = lint::nodes(w);
        assert!(!whole.iter().any(|n| n.role == "ScrollBar" && !n.offscreen));
        preview_controls(&whole);
        w.close();
    }
}

#[test]
fn tab_through_a_preview_form_reveals_checks_fields_and_menus() {
    let _lint = Lint::new();
    let hub = open_source(PREVIEW_OPTIONS);
    let w = &hub.windows[&1];
    room(w, 720, 420, 1.5);
    press(w, "otalk:problem");
    wait(w);
    press(w, "otalk:small");
    wait(w);
    for (key, label) in [("tab", "Window"), ("tab", "Pointer"), ("tab", "Delay"), ("tab", "Name"), ("tab", "Format"), ("tab", "Destination"), ("shift-tab", "Format"), ("shift-tab", "Name")] {
        type_key(w, key);
        let nodes = lint::nodes(w);
        let input = named(&nodes, label);
        assert!(input.focused, "{label} at {input:?}");
        near(input.height, m::CONTROL_HEIGHT, "focused control");
        preview_controls(&nodes);
    }
    w.close();
}

#[test]
fn a_preview_form_anchors_the_menu_after_a_wrapped_message_by_row() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Archive {
            state room = 33
            state format = 0
            state note = ""
            view {
                Panel {
                    Split(height:room) {
                        Preview("", name:"Preview")
                        Form(id:"options", name:"Options", labels:.beside) {
                            Labeled("Name:") {
                                Field(note, name:"Name", change:s=>note=s)
                                Problem("Choose another name.", height:49)
                            }
                            Labeled("Format:") { Choices(["PNG","JPEG"], format, name:"Format", presentation:.menu, change:i=>format=i) }
                            Labeled("Location:") { Field(note, name:"Location", change:s=>note=s) }
                            Labeled("Project:") { Field(note, name:"Project", change:s=>note=s) }
                            Labeled("Title:") { Field(note, name:"Title", change:s=>note=s) }
                        }
                    }
                }
                Commands("Size") { Button("Wider", id:"wider", press:()=>room=64) }
            }
        }"#,
    );
    let w = &hub.windows[&1];
    room(w, 720, 420, 1.);
    let mut seen = false;
    for _ in 0..6 {
        let step = scroll_preview(w, 48.);
        if step.iter().any(|n| !n.offscreen && n.role == "ComboBox") {
            near(named(&step, "Format").y, named(&step, "Options").y, "menu after the warning");
            seen = true;
            break;
        }
    }
    assert!(seen);
    press(w, "otalk:wider");
    wait(w);
    let taller = lint::nodes(w);
    near(named(&taller, "Format").y, named(&taller, "Options").y, "same menu after the warning needs fewer pages");
    preview_controls(&taller);
    w.close();
}
