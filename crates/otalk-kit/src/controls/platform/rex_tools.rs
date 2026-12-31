//! A script can offer a Rex action by name. Only the real button can
//! ask the person for permission. The callback gets a fixed action and
//! the launcher supplies the profile, entirely outside the script.

use super::*;
use olo_kit::{
    WindowHandle,
    app_access::RememberedAccess,
    tr,
    widgets::{Alert, alert::open_protected_alert_over},
};
use std::sync::Weak;

pub(crate) fn tool_name(n: &Node) -> Option<&str> {
    if !n.callbacks.is_empty() || !n.children.is_empty() || ["data", "context", "drag", "drop", "host", "profile"].iter().any(|&key| n.props.contains_key(key)) {
        return None;
    }
    match n.kind.as_str() {
        "RexHostTool" => {
            let action = n.string("action");
            let suffix = match action {
                "permissions" => "grants",
                "add-host" => "add",
                "sessions" | "new-session" => return None,
                s if !s.is_empty() && s.len() <= 32 => s,
                _ => return None,
            };
            let olo_rex::TerminalSheet::Host(id, _) = olo_rex::TerminalSheet::named(&format!("host-{suffix}"))? else {
                return None;
            };
            Some(id)
        }
        "RexSessionTool" => Some(match n.string("action") {
            "sessions" => "host-sessions",
            "new-session" => "host-new-session",
            "colors" => "session-colors",
            "palette" => "palette",
            "shortcuts" => "shortcuts",
            _ => return None,
        }),
        "RexSetupTool" => Some(match n.string("step") {
            "setup" => "setup",
            "appearance" => "appearance",
            "agents" => "agents",
            "permissions" => "permissions",
            "migration" => "migration",
            "migration-agent" => "migration-agent",
            "migration-reload" => "migration-reload",
            "migration-return" => "migration-return",
            "migration-dismiss" => "migration-dismiss",
            "devices" => "devices",
            _ => return None,
        }),
        _ => None,
    }
}

pub(crate) fn sheet(n: &Node) -> Option<olo_rex::TerminalSheet> {
    olo_rex::TerminalSheet::named(tool_name(n)?)
}

/// The terminal profile's listener is the only caller. It cannot
/// provide a command line, a destination or a particular session.
pub fn open_rex_tool(action: &'static str, activation: Option<String>) -> Result<(), String> {
    olo_rex::HostedRex::open_personal_tool(action, activation)
}

#[derive(Clone, Copy, PartialEq)]
struct Personal {
    action: &'static str,
    shared: bool,
    title: &'static str,
}

impl Personal {
    fn read(n: &Node) -> Option<Self> {
        if n.flag("hidden") || n.flag("disabled") || n.flag("away") || n.flag("secret") {
            return None;
        }
        let name = tool_name(n)?;
        let (action, shared) = match name {
            "host-hosts" => ("hosts", true),
            "host-add" => ("add-host", true),
            "host-account" => ("account", true),
            "host-grants" => ("permissions", true),
            "host-remote-access" => ("remote-access", true),
            "host-ssh-forwarding" => ("ssh-forwarding", false),
            "host-sessions" => ("sessions", false),
            "session-colors" => ("colors", false),
            "setup" => ("setup", false),
            _ => return None,
        };
        Some(Self { action, shared, title: olo_rex::TerminalSheet::named(name)?.title() })
    }
}

#[derive(Clone)]
struct Target {
    key: String,
    kind: String,
    at: (u32, u32),
    label: String,
    role: String,
    tool: Personal,
}

impl Target {
    fn new(n: &Node) -> Option<Self> {
        let tool = Personal::read(n)?;
        let role = if n.kind == "RexSetupTool" { "step" } else { "action" };
        Some(Self { key: n.key.clone(), kind: n.kind.clone(), at: (n.start, n.end), label: n.label().to_owned(), role: n.string(role).to_owned(), tool })
    }
    fn matches(&self, n: &Node) -> bool {
        let role = if n.kind == "RexSetupTool" { "step" } else { "action" };
        n.key == self.key && n.kind == self.kind && (n.start, n.end) == self.at && n.label() == self.label && n.string(role) == self.role && Personal::read(n) == Some(self.tool)
    }
}

#[derive(Clone)]
struct Toolbar {
    key: String,
    caption: String,
    at: (u32, u32),
}

#[derive(Clone)]
pub(in crate::controls) struct Request {
    target: Target,
    toolbar: Option<Toolbar>,
    worker: Weak<()>,
    launch: crate::RexToolsLaunch,
    access: RememberedAccess,
    permission: String,
    epoch: u64,
    app: String,
}

#[derive(Clone, Copy)]
enum Approval {
    Once,
    Remember,
    Saved,
}

struct Question {
    token: Arc<()>,
    request: Request,
    alert: WindowHandle<Alert>,
}

pub(super) fn access_changed(cx: &mut WindowCx) {
    cx.window_state::<Vec<Question>>().retain(|q| {
        let pending = q.request.permission_current(Approval::Once);
        if !pending {
            q.alert.close();
        }
        pending
    });
}

impl Request {
    fn new(w: &Window, target: Target) -> Option<Self> {
        if matches!(w.controls.platform.session, Some(Session::Terminal(_))) {
            return None;
        }
        let launch = w.rex_tools()?.clone();
        let (access, app) = w.app_permissions();
        let permission = format!("rex:open:{}", target.tool.action);
        let epoch = access.epoch(&permission);
        Some(Self { target, toolbar: None, worker: w.component_owner()?, launch, access, permission, epoch, app })
    }

    pub(in crate::controls) fn from_menu(w: &Window, row: &Node, n: &Node) -> Option<Self> {
        let mut request = Self::new(w, Target::new(n)?)?;
        request.toolbar = Some(Toolbar { key: row.key.clone(), caption: row.menu_caption().to_owned(), at: (row.start, row.end) });
        request.current(w).then_some(request)
    }

    fn visible(&self, n: &Node) -> bool {
        if n.flag("away") || n.flag("hidden") || n.flag("disabled") || n.flag("secret") || !n.callbacks.is_empty() || n.props.contains_key("drag") || n.props.contains_key("context") {
            return false;
        }
        if let Some(toolbar) = &self.toolbar {
            if n.key == toolbar.key {
                return n.kind == "Toolbar" && toolbar.at == (n.start, n.end) && n.menu_caption() == toolbar.caption && n.children.iter().any(|child| self.target.matches(child));
            }
        } else if n.key == self.target.key {
            return self.target.matches(n);
        }
        !matches!(n.kind.as_str(), "Commands" | "CommandMenu" | "Title" | "TerminalLayout" | "DocumentModel") && n.children.iter().any(|part| self.visible(part))
    }

    fn current(&self, w: &Window) -> bool {
        self.access.epoch(&self.permission) == self.epoch && self.target_visible(w)
    }

    // A first grant keeps the revocation epoch. Only a fresh click or
    // the question that saved the grant can use the remembered choice.
    fn permission_current(&self, choice: Approval) -> bool {
        self.access.allows(&self.permission) == matches!(choice, Approval::Saved) && self.access.epoch(&self.permission) == self.epoch
    }

    fn target_visible(&self, w: &Window) -> bool {
        !matches!(w.controls.platform.session, Some(Session::Terminal(_)))
            && w.rex_tools().is_some_and(|launch| Arc::ptr_eq(launch, &self.launch))
            && w.component_owner().is_some_and(|owner| owner.ptr_eq(&self.worker))
            && w.component_view().is_some_and(|view| view.nodes.iter().any(|part| self.visible(part)))
    }

    pub(in crate::controls) fn ask(&self, w: &Window, cx: &mut Cx<Window>) {
        if olo_kit::agent::invoking() || !cx.is_window_active() || !self.current(w) {
            return;
        }
        if self.access.allows(&self.permission) {
            self.clone().approved(w, cx, Approval::Saved);
            return;
        }
        let tool = self.target.tool;
        let app = self.app.clone();
        let keep = self.access.enabled();
        let describe = move || {
            let title = olo_kit::words::tr(tool.title);
            let mut message = if tool.action == "ssh-forwarding" {
                tr!("This opens SSH Agent Forwarding in this app’s Rex profile. Forwarding requires separate approval in Passwords for this app and the remote account.").to_owned()
            } else if tool.shared {
                tr!("“{}” opens shared desktop preferences and may open a terminal in this app’s own Rex profile. The app can’t see your hosts or choices.", title)
            } else {
                tr!("“{}” may open a terminal in this app’s own Rex profile. Shared preferences stay closed. The app can’t see your sessions or choices.", title)
            };
            if keep {
                message.push_str("\n\n");
                message.push_str(&tr!("Always Allow lets “{}” open this tool each time you choose it.", app));
            }
            message
        };
        let buttons: &'static [&'static str] = if keep { &["Open Rex", "Always Allow", "Cancel"] } else { &["Open Rex", "Cancel"] };
        let token = Arc::new(());
        let issued = token.clone();
        let owner = cx.view_handle();
        let alert = open_protected_alert_over(cx.window_id(), tr!("Open this Rex tool?"), "warning", &describe(), buttons, move |answer| {
            let token = issued.clone();
            owner.update(move |w, cx| {
                let pending = cx.window_state::<Vec<Question>>();
                let Some(index) = pending.iter().position(|q| Arc::ptr_eq(&q.token, &token)) else { return };
                let question = pending.swap_remove(index);
                let choice = match answer {
                    Some(0) => Approval::Once,
                    Some(1) if keep => Approval::Remember,
                    _ => return,
                };
                question.request.approved(w, cx, choice);
            });
        });
        alert.update(move |a, _| a.follow_language("Open this Rex tool?", buttons, describe));
        cx.window_state::<Vec<Question>>().push(Question { token, request: self.clone(), alert });
    }

    fn approved(self, w: &Window, cx: &Cx<Window>, choice: Approval) {
        if !self.permission_current(choice) || !self.target_visible(w) {
            return;
        }
        if matches!(choice, Approval::Remember) {
            return self.dispatch(w, cx, choice, None);
        }
        // An existing Rex window has no recent input of its own. Hand
        // it the activation token from this click, outside the script.
        let owner = cx.view_handle();
        cx.activation_token(move |activation| {
            owner.update(move |w, cx| self.dispatch(w, cx, choice, activation));
        });
    }

    fn dispatch(self, w: &Window, cx: &Cx<Window>, choice: Approval, activation: Option<String>) {
        if !self.permission_current(choice) || !self.target_visible(w) {
            return;
        }
        let owner = cx.view_handle();
        olo_kit::app_kit::pool::run(move || {
            if !owner.is_open() || self.worker.upgrade().is_none() || !self.permission_current(choice) {
                return;
            }
            let result = match choice {
                Approval::Remember => self.access.remember_at(&self.permission, self.target.tool.title, self.epoch),
                _ => (self.launch)(self.target.tool.action, activation),
            };
            if result.is_err() || matches!(choice, Approval::Remember) {
                // A save can outlive a toolbar or its owning worker. Only
                // the still-visible native button can continue the launch.
                owner.update(move |w, cx| match result {
                    Ok(()) => self.approved(w, cx, Approval::Saved),
                    Err(why) if self.target_visible(w) => {
                        let _ = olo_kit::widgets::open_alert(cx, tr!("Couldn’t open Rex"), "stop", &why, &["OK"], |_, _| {});
                    }
                    Err(_) => {}
                });
            }
        })
        .detach();
    }
}

impl Platform {
    pub(in crate::controls) fn rex_tool(&self, n: &Node, cx: &Cx<Window>) -> Element {
        if matches!(self.session, Some(Session::Terminal(_))) {
            return self.terminal_tool(n, cx);
        }
        let button = Button::new(terminal_title(n));
        if !self.personal_rex_tools {
            return button.enabled(false).into_element();
        }
        let Some(target) = Target::new(n) else { return button.enabled(false).into_element() };
        button
            .on_click(cx.listener(move |w, e: &olo_kit::ClickEvent, cx| {
                if e.standard_click()
                    && let Some(request) = Request::new(w, target.clone())
                {
                    request.ask(w, cx);
                }
            }))
            .into_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::{Proxy, lint, widgets::alert::AlertMessage};
    use std::{
        path::{Path, PathBuf},
        sync::mpsc,
    };

    fn tools_desktop(home: &Path, send: mpsc::Sender<(PathBuf, &'static str)>) -> anyhow::Result<crate::Desktop> {
        let root = home.join("rex-tools");
        let registry = otalk_package::Registry::new(home);
        let mut package = otalk_package::Package::create("tools", "Tools", "local")?;
        let app = r#"app Tools {
                state actionName = "account"
                state label = "Account"
                view for line countUp {
                    Panel {
                        Toolbar(id: "tools") {
                            RexHostTool(actionName, name: label, id: "ask")
                            RexSetupTool("setup", id: "setup")
                        }
                        Button("Relabel", id: "label", press: () => label = "Other")
                        Button("Replace", id: "replace", press: () => actionName = "permissions")
                        RexHostTool("ssh-forwarding", id: "forwarding")
                    }
                }
            }"#;
        package.files.insert("app.otalk".into(), app.as_bytes().to_vec());
        package.files.insert("checks.otalk".into(), br#"check countUp "Offer a tool" { expect screen.has("ask") }"#.to_vec());
        registry.activate(&registry.propose(package)?, "person", |app| Ok(otalk_package::Proof::new(&app.compile(&[])?)))?;
        let program = Arc::new(registry.launch("tools", false)?.compile(&[])?);
        let build = move || -> anyhow::Result<otalk_sandbox::Runtime> { Ok(otalk_runtime::Runtime::new(program.clone())?.into()) };
        let desktop = crate::Desktop::new("olo.otalk-tools", "Tools", build.clone()).sandboxed_revisions(&registry, "tools", move |_| build())?.rex_tools_root(&root, move |path, action, _| {
            send.send((path.to_owned(), action)).unwrap();
            Ok(())
        });
        let access = RememberedAccess::open(&home.join("tools"), "test", "tools", "local");
        assert!(access.enabled());
        Ok(desktop.remembered_access(access))
    }

    fn tools(home: &Path, send: mpsc::Sender<(PathBuf, &'static str)>) -> anyhow::Result<crate::Hub> {
        let desktop = tools_desktop(home, send)?;
        Ok(crate::Hub::new(Arc::new(desktop.options), Proxy::new(|_| {})))
    }

    #[test]
    fn private_safe_and_preview_windows_disable_personal_rex_buttons() -> anyhow::Result<()> {
        let _lint = lint::Lint::new();
        for mode in ["private", "safe", "preview"] {
            let home = tempfile::Builder::new().prefix("rex-disabled-").tempdir_in("/var/tmp")?;
            let (send, _receive) = mpsc::channel();
            let mut desktop = tools_desktop(home.path(), send)?;
            match mode {
                "private" => desktop = desktop.private(true),
                "safe" => desktop.options.rex_tools = None,
                _ => {
                    desktop = desktop.preview();
                    desktop.isolate_preview();
                }
            }
            let mut hub = crate::Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
            hub.open(None);
            let window = &hub.windows[&1];
            lint::until_drawn(window, "the personal tool", |w, _| w.component_node("forwarding").is_some());
            lint::drawn(window, move |cx| {
                let title = olo_kit::words::tr("SSH Agent Forwarding…");
                let button = cx.agent_nodes().into_iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == title)).expect("forwarding button");
                assert!(!button.enabled, "{mode} showed an available Rex tool");
            });
            window.close();
        }
        Ok(())
    }

    #[test]
    fn opening_ssh_forwarding_remembers_only_the_personal_tool_launch() -> anyhow::Result<()> {
        // Another test counts every protected Open Rex question in its process.
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("OLO_LANGUAGE", "en").env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        })
        .is_some()
        {
            return Ok(());
        }
        let _lint = lint::Lint::new();
        let home = tempfile::Builder::new().prefix("rex-forwarding-").tempdir_in("/var/tmp")?;
        let (send, receive) = mpsc::channel();
        let mut hub = tools(home.path(), send)?;
        hub.open(None);
        let window = &hub.windows[&1];
        let access = hub.options.remembered.clone();
        let ask = || {
            lint::drawn(window, |cx| cx.headless_active(true));
            lint::until_drawn(window, "the personal forwarding button", |w, cx| cx.is_window_active() && w.component_node("forwarding").is_some());
            lint::drawn(window, |cx| {
                let at = cx
                    .agent_nodes()
                    .iter()
                    .find(|n| n.role == "Button" && n.enabled && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::words::tr("SSH Agent Forwarding…")))
                    .expect("visible forwarding tool")
                    .bounds
                    .center();
                cx.click_at(at);
            });
            lint::until_drawn(window, "the protected launch question", |_, cx| !cx.window_state::<Vec<Question>>().is_empty());
            let alert = lint::drawn(window, |cx| cx.window_state::<Vec<Question>>()[0].alert.clone());
            lint::until_drawn(&alert, "the choice to remember opening the tool", |_, cx| {
                cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_str() == olo_kit::words::tr("Always Allow")))
            });
            assert!(lint::nodes(&alert).is_empty());
            alert
        };
        let pending = ask();
        assert!(access.list().is_empty() && receive.try_recv().is_err());
        assert!(olo_kit::words::set("de"));
        olo_kit::refresh_all_windows();
        lint::settle(&pending);
        let escaped = lint::drawn(&pending, |cx| {
            assert_eq!(cx.window_title(), "Dieses Rex-Werkzeug öffnen?");
            assert!(olo_kit::agent::tree(cx).nodes.is_empty());
            let nodes = cx.agent_nodes();
            let buttons: Vec<_> = nodes.iter().filter(|n| n.role == "Button").filter_map(|n| n.name.as_ref().map(|s| s.as_str())).collect();
            assert_eq!(buttons, ["Rex öffnen", "Immer erlauben", "Abbrechen"]);
            let body = nodes.iter().filter_map(|n| n.name.as_ref().map(|s| s.as_str())).collect::<Vec<_>>().join(" ");
            assert!(body.contains("SSH-Agent") && body.contains("Passwords") && body.contains("Tools"), "{body}");
            cx.headless_key("escape")
        });
        escaped.recv_timeout(lint::HANG_GUARD)?;
        lint::until_drawn(window, "cancelled launch", |_, cx| cx.window_state::<Vec<Question>>().is_empty());
        assert!(access.list().is_empty() && receive.try_recv().is_err());
        ask().messenger().send(AlertMessage::Choose(1));
        assert_eq!(receive.recv_timeout(lint::HANG_GUARD)?, (home.path().join("rex-tools"), "ssh-forwarding"));
        assert_eq!(access.list(), [("rex:open:ssh-forwarding".to_owned(), "SSH Agent Forwarding…".to_owned())]);
        assert!(receive.try_recv().is_err());
        window.close();
        Ok(())
    }

    #[test]
    fn remembering_setup_retires_other_questions_without_opening_rex_again() -> anyhow::Result<()> {
        let _lint = lint::Lint::new();
        let home = tempfile::Builder::new().prefix("rex-overlap-").tempdir_in("/var/tmp")?;
        let (send, receive) = mpsc::channel();
        let mut hub = tools(home.path(), send)?;
        let ask = |window: &WindowHandle<Window>| {
            lint::drawn(window, |cx| cx.headless_active(true));
            lint::until_drawn(window, "the active setup tool", |w, cx| cx.is_window_active() && w.component_node("setup").is_some());
            window.update(|w, cx| Request::from_menu(w, w.component_node("tools").unwrap(), w.component_node("setup").unwrap()).unwrap().ask(w, cx));
        };
        let questions = |count| {
            let deadline = Instant::now() + lint::HANG_GUARD;
            loop {
                let open = olo_kit::ask_windows(deadline.saturating_duration_since(Instant::now()), |cx| {
                    if cx.window_title().as_ref() != tr!("Open this Rex tool?") {
                        return None;
                    }
                    cx.update_main_view(|_: &mut Alert, cx| cx.view_handle())
                });
                assert!(Instant::now() < deadline, "expected {count} Rex questions, found {}", open.len());
                if open.len() == count {
                    return open;
                }
            }
        };
        for id in 1..=3 {
            hub.open(None);
            ask(&hub.windows[&id]);
        }
        let alerts = questions(3);
        alerts[0].messenger().send(AlertMessage::Choose(1));
        let expected = (home.path().join("rex-tools"), "setup");
        assert_eq!(receive.recv_timeout(lint::HANG_GUARD)?, expected);
        assert!(hub.options.remembered.allows("rex:open:setup"));

        // The test hub delivers its notification by hand. One late
        // click arrives first and the third question is still open.
        alerts[1].messenger().send(AlertMessage::Choose(0));
        questions(1);
        hub.event(HubEvent::AccessChanged);
        questions(0);
        assert!(receive.try_recv().is_err());

        ask(&hub.windows[&2]);
        assert_eq!(receive.recv_timeout(lint::HANG_GUARD)?, expected);
        questions(0);
        for window in hub.windows.values() {
            window.close();
        }
        Ok(())
    }

    #[test]
    fn approval_in_more_follows_neither_a_relabelled_button_nor_another_action() -> anyhow::Result<()> {
        let _lint = lint::Lint::new();
        let home = tempfile::Builder::new().prefix("rex-tools-").tempdir_in("/var/tmp")?;
        let root = home.path().join("rex-tools");
        let (send, receive) = mpsc::channel();
        let mut hub = tools(home.path(), send)?;
        let access = hub.options.remembered.clone();
        hub.open(None);
        let window = &hub.windows[&1];
        let menu = |name: &'static str, operation: &'static str| {
            lint::until_drawn(window, "the offered tool", move |w, _| w.component_node("ask").is_some_and(|n| n.label() == name && n.string("action") == operation));
            lint::drawn(window, |cx| cx.update_main_view(|w: &mut Window, _| Request::from_menu(w, w.component_node("tools").unwrap(), w.component_node("ask").unwrap()).unwrap()).unwrap())
        };
        let first = menu("Account", "account");
        assert!(receive.try_recv().is_err());
        window.update(|w, cx| w.invoke("label", "press", vec![], cx));
        let second = menu("Other", "account");
        window.update(move |w, cx| {
            assert!(!first.current(w));
            first.approved(w, cx, Approval::Remember);
            w.invoke("replace", "press", vec![], cx);
        });
        let current = menu("Other", "permissions");
        window.update(move |w, cx| {
            assert!(!second.current(w));
            second.approved(w, cx, Approval::Remember);
            current.approved(w, cx, Approval::Remember);
        });
        assert_eq!(receive.recv_timeout(Duration::from_secs(5))?, (root.clone(), "permissions"));
        let key = "rex:open:permissions";
        assert_eq!(access.list(), [(key.to_owned(), "Host Permissions…".to_owned())]);
        let saved = menu("Other", "permissions");
        lint::drawn(window, |cx| cx.headless_active(true));
        lint::until_drawn(window, "the active toolbar", |_, cx| cx.is_window_active());
        window.update(move |w, cx| saved.ask(w, cx));
        assert_eq!(receive.recv_timeout(Duration::from_secs(5))?, (root.clone(), "permissions"));

        let pending = menu("Other", "permissions");
        access.revoke(key).map_err(anyhow::Error::msg)?;
        let once = menu("Other", "permissions");
        window.update(move |w, cx| {
            assert!(!pending.current(w));
            pending.approved(w, cx, Approval::Remember);
            once.approved(w, cx, Approval::Once);
        });
        assert_eq!(receive.recv_timeout(Duration::from_secs(5))?, (root, "permissions"));
        assert!(access.list().is_empty());
        window.close();
        Ok(())
    }
}
