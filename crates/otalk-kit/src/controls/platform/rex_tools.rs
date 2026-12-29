//! A script can offer a Rex action by name. Only the real button can
//! ask the person for permission. The callback gets a fixed action and
//! the launcher supplies the profile, entirely outside the script.

use super::*;
use olo_kit::{app_access::RememberedAccess, tr, widgets::alert::open_protected_alert_over};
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
        let title = olo_kit::words::tr(self.target.tool.title);
        let mut message = if self.target.tool.shared {
            tr!("“{}” opens shared desktop preferences and may open a terminal in this app’s own Rex profile. The app can’t see your hosts or choices.", title)
        } else {
            tr!("“{}” may open a terminal in this app’s own Rex profile. Shared preferences stay closed. The app can’t see your sessions or choices.", title)
        };
        let keep = self.access.enabled();
        let buttons: &[&str] = if keep {
            message.push_str("\n\n");
            message.push_str(&tr!("Always Allow lets “{}” open this tool each time you choose it.", self.app));
            &["Open Rex", "Always Allow", "Cancel"]
        } else {
            &["Open Rex", "Cancel"]
        };
        let request = self.clone();
        let owner = cx.view_handle();
        open_protected_alert_over(cx.window_id(), tr!("Open this Rex tool?"), "warning", &message, buttons, move |answer| {
            let choice = match answer {
                Some(0) => Approval::Once,
                Some(1) if keep => Approval::Remember,
                _ => return,
            };
            let request = request.clone();
            owner.update(move |w, cx| request.approved(w, cx, choice));
        });
    }

    fn approved(self, w: &Window, cx: &Cx<Window>, choice: Approval) {
        if !self.current(w) {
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
        if !self.current(w) {
            return;
        }
        let owner = cx.view_handle();
        olo_kit::app_kit::pool::run(move || {
            if !owner.is_open() || self.worker.upgrade().is_none() || self.access.epoch(&self.permission) != self.epoch {
                return;
            }
            let result = match choice {
                Approval::Remember => self.access.remember_at(&self.permission, self.target.tool.title, self.epoch),
                Approval::Saved if !self.access.allows(&self.permission) || self.access.epoch(&self.permission) != self.epoch => return,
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
    use olo_kit::{Proxy, lint};

    #[test]
    fn approval_in_more_follows_neither_a_relabelled_button_nor_another_action() -> anyhow::Result<()> {
        let _lint = lint::Lint::new();
        let home = tempfile::Builder::new().prefix("rex-tools-").tempdir_in("/var/tmp")?;
        let root = home.path().join("rex-tools");
        let (send, receive) = std::sync::mpsc::channel();
        let registry = otalk_package::Registry::new(home.path());
        let mut package = otalk_package::Package::create("tools", "Tools", "local")?;
        let app = r#"app Tools {
                state actionName = "account"
                state label = "Account"
                view for line countUp {
                    Panel {
                        Toolbar(id: "tools") {
                            RexHostTool(actionName, name: label, id: "ask")
                        }
                        Button("Relabel", id: "label", press: () => label = "Other")
                        Button("Replace", id: "replace", press: () => actionName = "permissions")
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
        let access = RememberedAccess::open(&home.path().join("tools"), "test", "tools", "local");
        assert!(access.enabled());
        let desktop = desktop.remembered_access(access.clone());
        let mut hub = crate::Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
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
