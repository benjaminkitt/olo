use super::*;

fn two_by_three(name: &str) -> String {
    let rows = olo_kit::words::count(2, "{n} row", "{n} rows");
    let columns = olo_kit::words::count(3, "{n} column", "{n} columns");
    format!("{name}, {rows}, {columns}")
}

pub(super) const PATTERN: &str = r#"app Beat {
    state notes = [[true,false,false],[false,false,true]]
    state edits = 0
    state plays = 0
    state locked = false
    state failed = false
    action changeNote(r: Int,c: Int,on: Bool) {
        notes[r][c]=on
        edits+=1
    }
    view {
        Panel(density:.compact) {
            ToggleMatrix(["Thud","Knock"],["Step 1","Step 2","Step 3"],notes,id:"pattern",name:"Pattern",
                row_keys:["one","two"],column_keys:["a","b","c"],short_rows:["T","K"],short_columns:["1","2","3"],
                current:1,empty:"No pattern.",
                locked:if locked { "Unlock to edit." } else { "" },
                problem:if failed { "Save failed." } else { "" },change:changeNote)
            Text("{edits}/{plays}",name:"Changes")
            ActionBar { Button("Play",kind:.main,press:()=>plays+=1) }
        }
        Commands("Pattern") {
            Button("Lock",id:"lock",press:()=>locked=true)
            Button("Fail",id:"fail",press:()=>failed=true)
        }
    }
}"#;

#[test]
fn the_keyboard_ring_touches_all_four_edges_of_the_matrix_cell() {
    let _lint = Lint::new();
    let hub = open_source(PATTERN);
    let w = &hub.windows[&1];
    type_key(w, "tab");
    type_key(w, "right");
    for scale in SCALES {
        let nodes = room(w, 480, 480, scale);
        let cell = named(&nodes, "Thud, Step 2");
        assert!(cell.focused);
        let ink = style::c(theme::palette().keyboard_navigation);
        let fills = lint::drawn(w, review::drawn_fills);
        let ring = fills.iter().filter(|f| f.color == [ink.h, ink.s, ink.l, ink.a]).map(|f| f.rect);
        let device = |n: f32| (n * scale).round() as i32;
        let (l, t, r, b) = (device(cell.x), device(cell.y), device(right(cell)), device(bottom(cell)));
        let d = style::line_pixels(scale) as i32;
        let edges = ring.map(|f| (device(f.left()), device(f.top()), device(f.right()), device(f.bottom()))).collect::<Vec<_>>();
        for edge in [(l - d, t - d, r + d, t), (l - d, b, r + d, b + d), (l - d, t, l, b), (r, t, r + d, b)] {
            assert!(edges.contains(&edge), "Missing {edge:?} at {scale}× in {edges:?}");
        }
    }
    w.close();
}

#[test]
fn hiding_a_matrix_parent_removes_the_cells_headings_and_status_from_the_agent_tree() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Roster {
            state concealed = false
            view {
                Column(hidden: concealed) {
                    ToggleMatrix(["Tess"], ["Friday"], [[true]], name: "Duty", locked: "Final", problem: "Shift conflict")
                }
                Button("Conceal", id: "conceal", press: () => concealed = true)
            }
        }"#,
    );
    let w = &hub.windows[&1];
    let names = ["Tess", "Friday", "Tess, Friday", "Final", "Shift conflict"];
    let before = room(w, 480, 480, 1.5);
    for name in names {
        named(&before, name);
    }
    press(w, "otalk:conceal");
    wait(w);
    let after = lint::nodes(w);
    named(&after, "Conceal");
    absent(&after, &names);
    assert!(!after.iter().any(|n| n.role == "Table"));
    w.close();
}

#[test]
fn matrix_marks_and_edits_have_distinct_keyboard_and_pointer_targets() {
    let _lint = Lint::new();
    let hub = open_source(PATTERN);
    let w = &hub.windows[&1];
    for scale in SCALES {
        let nodes = room(w, 330, 207, scale);
        assert_eq!(named(&nodes, &two_by_three("Pattern")).role, "Table");
        assert_eq!(named(&nodes, "Step 2").selected, Some(true));
        assert_eq!(named(&nodes, "Knock, Step 2").checked, Some(false));
        assert_eq!(nodes.iter().filter(|n| n.role == "CheckBox" && !n.offscreen).count(), 6);
    }
    type_key(w, "tab");
    type_key(w, "down");
    type_key(w, "space");
    assert_eq!(read(w, "Changes"), "1/0");
    let nodes = lint::nodes(w);
    assert_eq!(named(&nodes, "Knock, Step 1").checked, Some(true));
    assert!(named(&nodes, "Knock, Step 1").focused);
    assert_eq!(named(&nodes, "Step 2").selected, Some(true));
    type_key(w, "enter");
    assert_eq!(read(w, "Changes"), "1/1");
    let start = center(w, "Thud, Step 1");
    let end = center(w, "Knock, Step 2");
    click_at(w, start, olo_kit::MouseButton::Left, true);
    click_at(w, end, olo_kit::MouseButton::Left, false);
    wait(w);
    assert_eq!(read(w, "Changes"), "1/1");
    press(w, "otalk:fail");
    wait(w);
    assert_eq!(named(&lint::nodes(w), "Save failed.").role, "Error");
    click_button(w, "Knock, Step 2");
    assert_eq!(read(w, "Changes"), "2/1");
    press(w, "otalk:lock");
    wait(w);
    type_key(w, "space");
    assert_eq!(read(w, "Changes"), "2/1");
    let nodes = room(w, 840, 560, 1.);
    named(&nodes, "Unlock to edit.");
    let locked = named(&nodes, "Knock, Step 2");
    assert!(!locked.clickable && !locked.enabled);
    assert_eq!(locked.checked, Some(true));
    w.close();
}

#[test]
fn an_empty_matrix_shows_one_message_and_a_problem_takes_priority() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Plan {
        view {
            Panel {
                ToggleMatrix([],["Monday"],[],name:"Tasks",empty:"Add a task.")
                ToggleMatrix(["Prep"],[],[[]],name:"Plan",empty:"Choose a day.",problem:"Unable to load days.")
            }
        }
    }"#,
    );
    let w = &hub.windows[&1];
    let nodes = room(w, 330, 207, 1.5);
    named(&nodes, "Add a task.");
    assert_eq!(named(&nodes, "Unable to load days.").role, "Error");
    absent(&nodes, &["Choose a day.", "Monday", "Prep"]);
    w.close();
}

#[test]
fn a_matrix_with_an_explicit_size_keeps_its_share_of_a_stack() {
    let _lint = Lint::new();
    for (parent, size) in [("Panel", "height: 80"), ("Row", "width: 160"), ("Row", "height: 80")] {
        let source = r#"app Plan {
            view { PARENT {
                ToggleMatrix(["One", "Two"], ["Day"], [[false], [true]], SIZE, name: "First")
                ToggleMatrix(["Three", "Four"], ["Day"], [[false], [true]], name: "Second")
            } }
        }"#
        .replace("PARENT", parent)
        .replace("SIZE", size);
        let hub = open_source(&source);
        let w = &hub.windows[&1];
        let nodes = room(w, 840, 560, 1.);
        let tables = nodes.iter().filter(|n| n.role == "Table" && !n.offscreen).collect::<Vec<_>>();
        assert_eq!(tables.len(), 2);
        if size == "height: 80" {
            near(tables[0].height, 80., "first matrix height");
            assert!(tables[0].width > 200.);
        } else {
            near(tables[0].width, 160., "first matrix width");
        }
        w.close();
    }
}

#[test]
fn a_repeat_from_the_window_cannot_toggle_a_newly_focused_cell_or_steal_the_release() {
    let _lint = Lint::new();
    let hub = open_source(&PATTERN.replace(
        "view {",
        r#"state releases = 0
    on key_up(k) { if k.name == "Space" { releases += 1 } }
    view {"#,
    ));
    let w = &hub.windows[&1];
    let down = |is_held| {
        on(w, move |_, cx| cx.headless_key_event(KeyDownEvent { keystroke: olo_kit::Keystroke::parse("space").unwrap(), is_held })).recv_timeout(lint::DRAWN_GUARD).unwrap();
        wait(w);
    };
    down(false);
    type_key(w, "tab");
    assert!(named(&lint::nodes(w), "Thud, Step 1").focused);
    down(true);
    on(w, |_, cx| cx.headless_key_event(olo_kit::KeyUpEvent { keystroke: olo_kit::Keystroke::parse("space").unwrap() })).recv_timeout(lint::DRAWN_GUARD).unwrap();
    wait(w);
    assert_eq!(read(w, "Changes"), "0/0");
    assert_eq!(on(w, |w, _| w.picture.as_ref().unwrap().state["releases"].clone()), 1);
    w.close();
}

#[test]
fn holding_space_cannot_type_into_a_field_that_the_matrix_reveals() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Sheet {
        state editing = false
        state note = "Note text"
        view { Panel {
            ToggleMatrix(["Ana"], ["Mon"], [[editing]], change:(r,c,on)=>editing=on)
            Field(note,name:"Note",focus:editing,change:s=>note=s)
        } }
    }"#,
    );
    let w = &hub.windows[&1];
    type_key(w, "tab");
    for is_held in [false, true] {
        let keystroke = olo_kit::Keystroke { key: "space".into(), key_char: Some(" ".into()), ..Default::default() };
        on(w, move |_, cx| cx.headless_key_event(KeyDownEvent { keystroke, is_held })).recv_timeout(lint::DRAWN_GUARD).unwrap();
        wait(w);
        assert!(named(&lint::nodes(w), "Note").focused);
        assert_eq!(read(w, "Note"), "Note text");
    }
    w.close();
}

#[test]
fn resizing_a_scrolled_matrix_keeps_the_last_row_visible_at_the_end() {
    let _lint = Lint::new();
    let hub = long_grid(33);
    let w = &hub.windows[&1];
    room(w, 480, 320, 1.);
    let at = center(w, "Shift 1, Mon");
    on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(3000.)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
    for height in [130, 136, 130] {
        press(w, if height == 130 { "otalk:short" } else { "otalk:tall" });
        wait(w);
        let nodes = lint::nodes(w);
        let table = nodes.iter().find(|n| n.role == "Table").unwrap();
        near(table.height, height as f32, "grid height");
        let last = named(&nodes, "Shift 33, Mon");
        assert!(!last.focused);
        assert!(bottom(last) <= bottom(table) && bottom(last) + m::SPACING >= bottom(table));
    }
    w.close();
}

fn long_grid(count: usize) -> Hub {
    let labels = (1..=count).map(|n| format!("Shift {n}")).collect::<Vec<_>>();
    open_source(&format!(
        r#"app Schedule {{
        state size=130
        view {{
            Column {{
                ToggleMatrix({labels:?}, ["Mon","Tue","Wed"], filled({count},with:filled(3,with:false)), width:298, height:size,
                    name:"Weekly", change:(r,c,on)=>{{}})
            }}
            Commands("Layout") {{
                Button("Short",id:"short",press:()=>size=130)
                Button("Medium",id:"medium",press:()=>size=132)
                Button("Tall",id:"tall",press:()=>size=136)
            }}
        }}
    }}"#
    ))
}

#[test]
fn scaling_a_scrolled_matrix_keeps_the_first_full_row_on_its_edge() {
    let _lint = Lint::new();
    let hub = long_grid(32);
    let w = &hub.windows[&1];
    press(w, "otalk:medium");
    wait(w);
    let nodes = room(w, 480, 320, 1.5);
    let pitch = named(&nodes, "Shift 2").y - named(&nodes, "Shift 1").y;
    let at = center(w, "Shift 1, Mon");
    on(w, move |_, cx| cx.headless_wheel(at, olo_kit::point(px(0.), px(20. * pitch)))).recv_timeout(lint::DRAWN_GUARD).unwrap();
    for scale in [1.5, 1., 1.25, 1.75, 2., 1.5] {
        let nodes = room(w, 480, 320, scale);
        let first = named(&nodes, "Shift 21, Mon");
        let second = named(&nodes, "Shift 22, Mon");
        absent(&nodes, &["Shift 20"]);
        assert!(!first.focused);
        near(first.height, second.height, "the first row should fill its cell");
    }
    w.close();
}

#[test]
fn the_matrix_keeps_its_explanation_beside_the_last_row() {
    let _lint = Lint::new();
    let hub = open_source(PATTERN);
    let w = &hub.windows[&1];
    for (command, message) in [("otalk:fail", "Save failed."), ("otalk:lock", "Unlock to edit.")] {
        press(w, command);
        wait(w);
        for scale in SCALES {
            for (width, height) in [(840, 560), (360, 560), (330, 207), (840, 560)] {
                let nodes = room(w, width, height, scale);
                let grid = named(&nodes, &two_by_three("Pattern"));
                let note = named(&nodes, message);
                let gap = note.y - bottom(grid);
                assert!((m::TIGHT - 1.0..=m::SPACING).contains(&gap), "{gap} from the table to {message}");
                if height > 300 {
                    let last = named(&nodes, "Knock, Step 1");
                    assert!(bottom(grid) - bottom(last) <= m::TIGHT, "{grid:?} {last:?}");
                }
            }
        }
    }
    w.close();
}

#[test]
fn a_group_around_a_grid_passes_on_its_request_for_space() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Plan {
            view { Panel {
                Column {
                    Text("Week", name: "Heading")
                    Row { Column { ToggleMatrix(["Crew"], ["Monday"], [[true]], name: "Duty") } }
                }
                ActionBar { Button("Save", press: () => {}) }
            } }
        }"#,
    );
    let w = &hub.windows[&1];
    for scale in SCALES {
        for (width, height) in [(330, 207), (840, 560)] {
            let nodes = room(w, width, height, scale);
            inspect(&nodes, &["Heading", "Crew, Monday", "Save"], width, height);
            let cell = named(&nodes, "Crew, Monday");
            assert!(cell.height >= 19. && cell.width >= 19.);
            separate(named(&nodes, "Heading"), cell);
            separate(cell, named(&nodes, "Save"));
        }
    }
    w.close();
}

#[test]
fn tab_skips_disabled_matrices_and_visits_locked_and_read_only_ones() {
    let _lint = Lint::new();
    let hub = open_source(
        r#"app Plan {
        state saves = 0
        view { Column {
            ToggleMatrix(["Disabled"], ["Day"], [[true]], id:"first", name:"Off",
                disabled:true,change:(r,c,on)=>saves=99)
            Column(disabled:true) {
                ToggleMatrix(["Nested"], ["Day"], [[true]], id:"second", name:"Off inside",
                    change:(r,c,on)=>saves=98)
            }
            ToggleMatrix(["Locked"], ["Day"], [[false]], name:"Lock", locked:"Final",
                change:(r,c,on)=>saves=97)
            ToggleMatrix(["Archive"], ["Day"], [[false]], name:"Read only")
            Button("Save",press:()=>saves+=1)
            Text("{saves}",name:"Saves",id:"saves")
        } }
    }"#,
    );
    let w = &hub.windows[&1];
    let nodes = room(w, 840, 560, 1.);
    for name in ["Disabled, Day", "Nested, Day"] {
        let cell = named(&nodes, name);
        assert!(!cell.enabled && !cell.clickable);
    }
    for name in ["Locked, Day", "Archive, Day"] {
        type_key(w, "tab");
        assert!(named(&lint::nodes(w), name).focused);
        type_key(w, "space");
        assert_eq!(read(w, "Saves"), "0");
    }
    type_key(w, "tab");
    type_key(w, "space");
    assert_eq!(read(w, "Saves"), "1");
    w.close();
}

// The staff records and their assignments move independently of the
// displayed rows and columns. The status shows both pairs of indices.
const ROSTER: &str = r#"app Roster {
    state staff = [
        Member(id: "a", name: "Ana", assigned: [false, false, false]),
        Member(id: "b", name: "Ben", assigned: [true, false, false]),
        Member(id: "c", name: "Cam", assigned: [false, true, false])
    ]
    state days = ["Monday", "Tuesday", "Wednesday"]
    state rows = [2, 0]
    state cols = [2, 0, 1]
    state locked = false
    state paused = false
    state last = "none"

    action assign(r: Int, c: Int, on: Bool) {
        let person = rows[r]
        let day = cols[c]
        staff[person].assigned[day] = on
        last = "{r},{c}/{person},{day}/{on}"
    }

    action reorder() {
        staff = staff.reversed().map(p => Member(id: p.id, name: p.name, assigned: [p.assigned[2], p.assigned[0], p.assigned[1]]))
        days = [days[2], days[0], days[1]]
        rows = [2, 1, 0]
        cols = [2, 0, 1]
    }

    view {
        Panel {
            ToggleMatrix(rows.map(i => staff[i].name), cols.map(i => days[i]),
                rows.map(r => cols.map(c => staff[r].assigned[c])),
                id: "grid", name: "Roster",
                row_keys: rows.map(i => staff[i].id), column_keys: cols.map(i => days[i]),
                current: cols.position(i => days[i] == "Tuesday") ?? -1,
                locked: if locked { "Published" } else { "" }, disabled: paused, change: assign)
            Text(last, name: "Last assignment", id: "last")
            Button("Save", press: () => last = "saved")
        }
        Commands("Roster") {
            Button("Reorder", id: "sort", press: reorder)
            Button("Filter", id: "trim", press: () => { rows = [1, 2]; cols = [0, 2] })
            Button("Remove", id: "remove", press: () => { rows = [1]; cols = [2] })
            Button("Lock", id: "lock", press: () => locked = !locked)
            Button("Pause", id: "pause", press: () => paused = !paused)
        }
    }
}
record Member { id: Text, name: Text, assigned: List<Bool> }"#;

#[test]
fn a_checked_cell_and_its_cursor_follow_the_person_and_day_after_a_sort() {
    let _lint = Lint::new();
    let hub = open_source(ROSTER);
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    let command = |name: &'static str| {
        press(w, name);
        wait(w);
    };
    let expect = |name: &str, checked, last: &str| {
        let nodes = lint::nodes(w);
        let cell = named(&nodes, name);
        assert!(cell.focused, "{cell:?}");
        assert_eq!(cell.checked, Some(checked));
        assert_eq!(named(&nodes, "Tuesday").selected, Some(true));
        assert_eq!(read(w, "Last assignment"), last);
    };
    click_button(w, "Ana, Wednesday");
    expect("Ana, Wednesday", true, "1,0/0,2/yes");
    command("otalk:sort");
    expect("Ana, Wednesday", true, "1,0/0,2/yes");
    type_key(w, "space");
    expect("Ana, Wednesday", false, "0,1/2,0/no");

    type_key(w, "tab");
    command("otalk:trim");
    command("otalk:lock");
    type_key(w, "shift-tab");
    type_key(w, "space");
    expect("Ana, Wednesday", false, "0,1/2,0/no");
    command("otalk:lock");
    type_key(w, "space");
    expect("Ana, Wednesday", true, "1,0/2,0/yes");

    command("otalk:remove");
    expect("Ben, Tuesday", false, "1,0/2,0/yes");
    type_key(w, "space");
    expect("Ben, Tuesday", true, "0,0/1,2/yes");
    w.close();
}

#[test]
fn disabling_the_focused_grid_releases_the_keyboard_and_keeps_the_cursor() {
    let _lint = Lint::new();
    let hub = open_source(ROSTER);
    let w = &hub.windows[&1];
    room(w, 840, 560, 1.);
    type_key(w, "tab");
    type_key(w, "down");
    assert!(named(&lint::nodes(w), "Ana, Wednesday").focused);

    press(w, "otalk:pause");
    wait(w);
    let nodes = lint::nodes(w);
    assert!(!named(&nodes, &two_by_three("Roster")).focused);
    assert!(!named(&nodes, "Ana, Wednesday").focused);
    type_key(w, "space");
    assert_eq!(read(w, "Last assignment"), "none");

    press(w, "otalk:pause");
    wait(w);
    type_key(w, "tab");
    assert!(named(&lint::nodes(w), "Ana, Wednesday").focused);
    type_key(w, "space");
    assert_eq!(read(w, "Last assignment"), "1,0/0,2/yes");
    w.close();
}

#[test]
fn a_toolbar_and_a_wide_matrix_open_close_to_the_last_row_and_still_tile() {
    let _lint = Lint::new();
    let source = r#"app Duty {
        state choice = 0
        view {
            Panel(density:.compact) {
                Toolbar(density:.compact) {
                    if choice == 0 { Button("Edit") } else { Button("Done") }
                    Choices(["Day","Night"],choice,name:"Shift",presentation:.menu,change:i=>choice=i)
                    actions()
                }
                shifts()
            }
        }
    }
    view actions() { CommandMenu("Options") { Button("Clear") } }
    view shifts() {
        let short = ["1","2","3","4","5","6","7","8"]
        ToggleMatrix(["Deck","Cabin","Radio","Dock"],["Day 1","Day 2","Day 3","Day 4","Day 5","Day 6","Day 7","Day 8"],
            filled(4, with:filled(8, with:false)),name:"Schedule",short_columns:short)
    }"#;
    let program = Arc::new(compile(Inputs { app: source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
    let (width, height) = crate::opening_size(&program);
    let desk = Desktop::new("olo.otalk-layout", "Layout", move || Ok(otalk_runtime::Runtime::new(program.clone())?)).size(width, height);
    let mut hub = Hub::new(Arc::new(desk.options), Proxy::new(|_| {}));
    hub.open(None);
    let w = &hub.windows[&1];
    wait(w);
    for scale in SCALES {
        for (x, y) in [(width as u32, height as u32), (330, 207)] {
            let nodes = room(w, x, y, scale);
            assert_eq!(nodes.iter().filter(|n| n.role == "CheckBox" && !n.offscreen).count(), 32);
            let last = named(&nodes, "Dock, Day 8");
            inside(last, x, y);
            if x == width as u32 {
                let below = height - bottom(last);
                assert!((m::SPACING..=m::WINDOW_INSET + m::SPACING).contains(&below), "{below} points below the last row at {scale}×");
            }
        }
    }
    w.close();
}
