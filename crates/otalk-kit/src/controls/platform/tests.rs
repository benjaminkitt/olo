use super::*;
fn node(kind: &str, children: Vec<Node>) -> Node {
    Node { kind: kind.into(), children, ..Default::default() }
}
fn view(nodes: Vec<Node>) -> View {
    View { nodes, ..Default::default() }
}

#[test]
fn only_a_visible_editor_defers_the_terminal_keyboard() {
    let mut button = node("Button", vec![]);
    button.callbacks.insert("press".into(), 1);
    let commands = node("Commands", vec![button.clone()]);
    let preferences = node("Preferences", vec![button.clone()]);
    let mut layout = node("TerminalLayout", vec![preferences]);
    layout.callbacks.insert("change".into(), 2);
    let body = |children: Vec<Node>| view(vec![commands.clone(), node("Column", children)]);
    assert!(!terminal_editor(&body(vec![layout.clone()])));
    let mut readonly = node("Field", vec![]);
    assert!(terminal_editor(&body(vec![readonly.clone(), layout.clone()])));
    readonly.props.insert("hidden".into(), Value::Bool(true));
    assert!(!terminal_editor(&body(vec![readonly, layout.clone()])));
    let mut panel = node("Panel", vec![button]);
    assert!(terminal_editor(&body(vec![panel.clone(), layout.clone()])));
    panel.props.insert("away".into(), Value::Bool(true));
    assert!(!terminal_editor(&body(vec![panel.clone(), layout.clone()])));
    let tools = node("Panel", vec![node("TerminalTool", vec![])]);
    assert!(terminal_editor(&body(vec![panel, tools.clone(), layout.clone()])));
    layout.children.push(node("PaneContent", vec![tools]));
    assert!(terminal_editor(&body(vec![layout])));
}

#[test]
fn a_terminal_menu_choice_stays_with_the_same_toolbar_on_activation() {
    let binding = Arc::new(());
    let mut reload = node("TerminalTool", vec![]);
    reload.key = "reload".into();
    reload.props.insert("sheet".into(), "migration-reload".into());
    let mut row = node("Toolbar", vec![reload.clone()]);
    row.key = "review".into();
    row.props.insert("label".into(), "Review".into());
    let choice = ToolChoice {
        parent: row.key.clone(),
        caption: row.menu_caption().to_owned(),
        origin: (row.start, row.end),
        key: reload.key.clone(),
        target: Arc::new(TerminalTarget::new(&reload, &binding).unwrap()),
        revision: None,
    };
    let ready = |row: &Node| choice.tool(row).is_some_and(|n| choice.target.matches(n, &binding));
    assert!(ready(&row));
    let mut moved = row.clone();
    moved.end += 1;
    assert!(!ready(&moved));
    for flag in ["hidden", "secret"] {
        let mut blocked = row.clone();
        blocked.props.insert(flag.into(), true.into());
        assert!(!ready(&blocked));
    }
    let mut replaced = row.clone();
    replaced.children[0].props.insert("sheet".into(), "migration-return".into());
    assert!(!ready(&replaced));
    replaced = row.clone();
    replaced.children[0].key = "other".into();
    assert!(!ready(&replaced));
    row.children = vec![node("Toolbar", vec![reload])];
    assert!(!ready(&row));
}

#[test]
fn terminal_tools_recheck_the_pending_action_when_the_user_chooses_it() {
    let binding = Arc::new(());
    let mut tool = node("TerminalTool", vec![]);
    tool.props.insert("sheet".into(), "quick-apply".into());
    tool.props.insert("data".into(), "before".into());
    tool.props.insert("name".into(), "Dismiss".into());
    assert_eq!(terminal_title(&tool), "Apply");
    let target = TerminalTarget::new(&tool, &binding).unwrap();
    assert!(target.matches(&tool, &binding));
    assert!(!target.matches(&tool, &Arc::new(())));
    let mut moved = tool.clone();
    moved.start += 1;
    assert!(!target.matches(&moved, &binding));
    for flag in ["hidden", "away", "disabled"] {
        let mut blocked = tool.clone();
        blocked.props.insert(flag.into(), true.into());
        assert!(!target.matches(&blocked, &binding));
        assert!(TerminalTarget::new(&blocked, &binding).is_none());
    }
    let mut scripted = tool.clone();
    scripted.callbacks.insert("press".into(), 1);
    assert!(!target.matches(&scripted, &binding));
    tool.props.insert("data".into(), "after".into());
    assert!(!target.matches(&tool, &binding));
    tool.props.insert("data".into(), "a".repeat(1025).into());
    assert!(TerminalTarget::new(&tool, &binding).is_none());
    tool.props.insert("sheet".into(), "migration-return".into());
    tool.props.insert("data".into(), "before".into());
    assert_eq!(terminal_title(&tool), "Unavailable");
    assert!(TerminalTarget::new(&tool, &binding).is_none());
    tool.props.remove("data");
    let resume = TerminalTarget::new(&tool, &binding).unwrap();
    tool.props.insert("sheet".into(), "migration-dismiss".into());
    assert!(!resume.matches(&tool, &binding));
}

#[test]
fn only_an_available_sheet_in_the_terminal_body_confirms_a_page() {
    let mut tool = node("TerminalTool", vec![]);
    tool.props.insert("sheet".into(), "sample".into());
    tool.props.insert("name".into(), "another".into());
    let shown = |n| terminal_body(&view(vec![n]), Some("sample"));
    assert!(shown(node("Panel", vec![tool.clone()])));
    assert!(!terminal_body(&view(vec![tool.clone()]), Some("another")));
    for parent in ["Title", "Commands", "TerminalLayout"] {
        assert!(!shown(node(parent, vec![tool.clone()])));
    }
    for flag in ["hidden", "away", "disabled"] {
        let mut section = node("Section", vec![tool.clone()]);
        section.props.insert(flag.into(), true.into());
        assert!(!shown(section));
    }
    tool.props.insert("data".into(), "other".into());
    assert!(!shown(tool.clone()));
    tool.props.remove("data");
    tool.callbacks.insert("press".into(), 1);
    assert!(!shown(tool));
}

#[test]
fn only_the_first_frame_of_a_new_screenshot_window_requests_a_picture() {
    for (host, id, snapshot, restarted, asks) in [
        (Foundation::Capture, 1, false, false, true),
        (Foundation::Capture, 1, true, false, false),
        (Foundation::Capture, 1, false, true, false),
        (Foundation::Capture, 2, true, true, false),
        (Foundation::Capture, 2, false, true, true),
        (Foundation::None, 1, false, false, false),
    ] {
        let mut platform = Platform::default();
        platform.opening(host, id, snapshot, restarted);
        assert_eq!(platform.take_capture_request(), asks);
        assert!(!platform.take_capture_request());
    }
}

#[test]
fn the_host_must_match_and_no_parent_can_capture_an_action() {
    let folder = || node("FolderView", vec![]);
    let panel = || node("Panel", vec![folder()]);
    assert!(slot(&view(vec![panel()]), Foundation::Files).is_some());
    assert!(slot(&view(vec![panel()]), Foundation::None).is_none());
    assert!(slot(&view(vec![panel()]), Foundation::Activity).is_none());
    for kind in ["press", "context", "drag"] {
        let mut owner = panel();
        owner.callbacks.insert(kind.into(), 1);
        assert!(slot(&view(vec![owner]), Foundation::Files).is_none());
    }
    let mut hidden = panel();
    hidden.props.insert("away".into(), Value::Bool(true));
    assert!(slot(&view(vec![hidden]), Foundation::Files).is_none());
    let terminal = || node("TerminalLayout", vec![]);
    assert!(slot(&view(vec![terminal()]), Foundation::Rex).is_some());
    assert!(slot(&view(vec![terminal()]), Foundation::None).is_none());
    assert!(slot(&view(vec![terminal(), terminal()]), Foundation::Rex).is_none());
    assert!(slot(&view(vec![node("Button", vec![terminal()])]), Foundation::Rex).is_none());
    let mut display = node("RemoteDisplay", vec![]);
    display.callbacks.insert("change".into(), 1);
    display.props.insert("resolution".into(), "1600x900".into());
    display.props.insert("fit".into(), true.into());
    let mount = |nodes| slot(&view(nodes), Foundation::RemoteDisplay).is_some();
    assert!(mount(vec![node("Panel", vec![display.clone()])]));
    assert!(slot(&view(vec![display.clone()]), Foundation::None).is_none());
    assert!(!mount(vec![display.clone(), display.clone()]));
    assert!(!mount(vec![node("TerminalLayout", vec![display.clone()])]));
    for prop in ["hidden", "away", "disabled", "drag"] {
        let mut parent = node("Panel", vec![display.clone()]);
        parent.props.insert(prop.into(), if prop == "drag" { "item".into() } else { true.into() });
        assert!(!mount(vec![parent]));
    }
    display.props.insert("resolution".into(), "8192x8192".into());
    assert!(!mount(vec![display]));
    let screen = || node("CapturePreview", vec![]);
    let actions = || node("CaptureActions", vec![]);
    assert!(slot(&view(vec![screen(), actions(), actions()]), Foundation::Capture).is_none());
    assert!(slot(&view(vec![screen(), actions()]), Foundation::Capture).is_some());
    assert!(slot(&view(vec![node("VolumePicker", vec![]), node("UsageMap", vec![])]), Foundation::Storage).is_none());
}

#[test]
fn a_saved_login_belongs_only_to_its_native_sign_in_form() {
    const MIXED: &str = r#"app Connections {
        view {
            Row {
                DisplayModel("1280x800", true, id: "display", change: p => {}) {
                    DisplayLogin {
                        ComputerField(); AccountField(); RemotePassword()
                        SavedLogin(id: "desktop-login")
                        ConnectionIssue(); ConnectButton()
                    }
                    RemoteScreen()
                    DisplayBar { ConnectedComputer(); DisconnectButton() }
                }
                DocumentModel("databases", "browse", id: "browser", change: m => {}) {
                    DatabaseStart(server: true) { SavedLogin(id: "database-login") }
                    DataGrid("records")
                }
            }
        }
    }"#;
    let read = |source: &str| {
        let program = otalk_lang::compile(otalk_lang::Inputs { app: source, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
        let inspectors = DocumentModels::inspectors(&program);
        let mut app = otalk_runtime::Runtime::new(Arc::new(program)).unwrap();
        app.open().unwrap();
        let view = app.render(1000., 640.).unwrap();
        DocumentModels::read(&view, &inspectors)
    };
    let mixed = read(MIXED).unwrap();
    for (owner, key) in [("display", "desktop-login"), ("browser", "database-login")] {
        let choice = mixed.get(owner).unwrap().find("SavedLogin").unwrap();
        assert_eq!(choice.key, key);
        assert!(choice.children.is_empty() && choice.props.keys().all(|k| k == "id"));
    }
    let typed = read(&MIXED.replace(r#"SavedLogin(id: "desktop-login")"#, "").replace(r#" { SavedLogin(id: "database-login") }"#, "")).unwrap();
    assert!(typed.get("browser").unwrap().find("SavedLogin").is_none());
    assert!(typed.get("display").unwrap().find("SavedLogin").is_none());
    for (before, after) in [
        ("server: true", "server: false"),
        ("RemotePassword()", "RemotePassword(); SavedLogin()"),
        ("RemoteScreen()", "RemoteScreen(); SavedLogin()"),
        ("DatabaseStart(server: true)", "Column"),
        (r#"SavedLogin(id: "database-login")"#, "SavedLogin(); SavedLogin()"),
        (r#"SavedLogin(id: "database-login")"#, r#"Field("", name: "Account")"#),
        ("Row {", "Row { SavedLogin()"),
    ] {
        assert!(read(&MIXED.replace(before, after)).is_err(), "{after}");
    }
    let tables = MIXED.replace(r#""databases", "browse""#, r#""tables", "values""#).replace(r#"DataGrid("records")"#, "SheetGrid()");
    assert!(read(&tables).is_err());
}
