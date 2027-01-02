//! Only a native window can ask Passwords about the selected connection.
//! The OTalk view knows the tool name, never the account or the decision.
//! In the Rex app that Olo ships, the host permission decides instead.

use super::{HostConnState, RexWindow, app_hub, sign_in};
use crate::hub::forwarding::{Selection, State, Status};
use olo_kit::{
    Cx, Element, InteractiveElement as _, KeyDownEvent, ParentElement as _, Styled as _, View, WindowHandle, WindowOptions, agent, div, metrics as m, px,
    widgets::{Button, StringView},
};

#[derive(Clone, PartialEq)]
enum Next {
    Add,
    Switch,
    Connect,
    Permissions,
    Change(Selection),
}

const PERMISSION: &str = "Sign in to other hosts with your SSH keys";

#[derive(Clone, PartialEq)]
struct Page {
    host: String,
    instance: u64,
    connection: u64,
    label: String,
    account: Option<String>,
    /// `{}` stands for [`PERMISSION`].
    status: &'static str,
    offered: Option<bool>,
    /// The names of the keys this host was offered, or why there are none.
    keys: Option<Result<Vec<String>, String>>,
    actions: Vec<(&'static str, Next)>,
}

impl Page {
    fn read(workspace: &RexWindow) -> Option<Self> {
        if workspace.host_tools_blocked() || !sign_in::available() {
            return None;
        }
        let hub = app_hub()?;
        let host = &workspace.active_host;
        let status = hub.forwarding(host);
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let current = state.hosts.get(host);
        let (instance, connection) = current.map_or((0, 0), |h| (h.host_instance_id, h.control_generation()));
        let mut label = String::new();
        let mut account = None;
        let mut offered = None;
        let (status, actions) = match status {
            Status::Unavailable => ("SSH agent forwarding is unavailable in this window.", Vec::new()),
            Status::NoHost | Status::NotSsh => {
                let others = state.settings.saved_hosts.iter().any(|h| h.id != *host && matches!(crate::setup::address(&h.endpoint), crate::setup::Address::Ssh(_)));
                if workspace.presentation.pinned.is_some() {
                    ("SSH agent forwarding is unavailable in this window.", Vec::new())
                } else {
                    ("Choose a saved SSH host.", vec![if others { ("Switch Hosts…", Next::Switch) } else { ("Add Host…", Next::Add) }])
                }
            }
            Status::NotConnected => {
                if let Some(h) = current {
                    label.clone_from(&h.label);
                }
                if current.is_some_and(|h| matches!(h.conn_state, HostConnState::Connecting)) {
                    ("Connecting…", Vec::new())
                } else {
                    ("Connect to this host to verify the SSH account.", vec![("Connect", Next::Connect)])
                }
            }
            Status::WaitingForIdentity => ("Rex is verifying the SSH account…", Vec::new()),
            Status::NeedsPermission { account: id } => {
                account = Some(id);
                ("Turn on “{}” in Host Permissions.", vec![("Host Permissions…", Next::Permissions)])
            }
            Status::Ready { account: id, state, selection, offered: live } => {
                account = Some(id);
                if matches!(state, State::Allowed | State::Once | State::Remembered) {
                    offered = Some(live);
                }
                match state {
                    State::Allowed => {
                        let always = current.and_then(|h| h.verified_ssh.as_ref()).is_some_and(|peer| crate::app_ssh::remembers(host, peer));
                        let status = if always {
                            "“{}” is on in Host Permissions. You chose Always Allow for this account, so Passwords doesn’t ask. You can revoke that in Review Access."
                        } else {
                            "“{}” is on in Host Permissions. Passwords asks before programs on this host can use your keys."
                        };
                        (status, vec![("Host Permissions…", Next::Permissions), ("Stop", Next::Change(selection))])
                    }
                    State::Stopped => (
                        "Stopped until Rex connects to this host again. To keep it off, turn off “{}” in Host Permissions.",
                        vec![("Host Permissions…", Next::Permissions), ("Start", Next::Change(selection))],
                    ),
                    State::Off => ("Forwarding is off. Ask Passwords to allow this app to use your SSH agent on this account.", vec![("Request Access…", Next::Change(selection))]),
                    State::Requesting => ("Waiting for your choice in Passwords…", Vec::new()),
                    State::Once => ("Allowed for this connection only.", vec![("Stop", Next::Change(selection))]),
                    State::Remembered => ("Allowed for this account, including when this app reconnects.", vec![("Revoke", Next::Change(selection))]),
                    State::Stopping => ("Stopping SSH agent forwarding…", Vec::new()),
                }
            }
        };
        let keys = current.filter(|_| offered.is_some()).and_then(|h| h.agent_keys.clone());
        Some(Self { host: host.clone(), instance, connection, label, account, status, offered, keys, actions })
    }

    // Losing the agent does not take away the right to stop or revoke.
    fn same_action(&self, shown: &Self) -> bool {
        self.host == shown.host && self.instance == shown.instance && self.connection == shown.connection && self.account == shown.account && self.label == shown.label && self.actions == shown.actions
    }
}

pub(super) struct Panel {
    owner: WindowHandle<RexWindow>,
    screen: Option<sign_in::Screen>,
    page: Page,
    problem: Option<String>,
}

impl RexWindow {
    pub(in crate::ui) fn open_forwarding(&mut self, cx: &mut Cx<Self>) {
        if agent::invoking() {
            return;
        }
        self.refresh_forwarding();
        if let Some(panel) = &self.presentation.last_host_tools.forwarding {
            return crate::ui::windows::raise_panel(panel);
        }
        let Some(page) = Page::read(self) else { return };
        let owner = cx.view_handle();
        let screen = sign_in::screen();
        let options = WindowOptions::new("SSH Agent Forwarding", 450., 1.).dialog().closes_with_parent();
        self.presentation.last_host_tools.forwarding = Some(olo_kit::open_window_over(cx.window_id(), options, move |_| Panel { owner, screen, page, problem: None }));
    }

    pub(in crate::ui) fn retire_forwarding(&mut self) {
        if let Some(panel) = self.presentation.last_host_tools.forwarding.take() {
            panel.close();
        }
    }

    pub(super) fn refresh_forwarding(&mut self) {
        let Some(panel) = &self.presentation.last_host_tools.forwarding else { return };
        if !panel.is_open() {
            self.presentation.last_host_tools.forwarding = None;
            return;
        }
        let Some(page) = Page::read(self) else { return self.retire_forwarding() };
        panel.update(move |v, cx| {
            if v.page != page {
                v.page = page;
                v.problem = None;
                cx.invalidate();
            }
        });
    }
}

impl Panel {
    fn act(&self, shown: &Page, action: usize, cx: &mut Cx<Self>) {
        if agent::invoking() || !cx.is_window_active() || !cx.is_window_shown() || !self.page.same_action(shown) {
            return;
        }
        if !sign_in::available() || self.screen != sign_in::screen() {
            return cx.request_close();
        }
        let panel = cx.view_handle();
        let page = shown.clone();
        let screen = self.screen;
        // The workspace owns the selection. Its host or connection can change
        // while this window still shows the previous frame.
        self.owner.update(move |workspace, cx| {
            let current = workspace.presentation.last_host_tools.forwarding.as_ref();
            if !current.is_some_and(|w| w.is_open() && w.id() == panel.id()) || screen != sign_in::screen() {
                return;
            }
            if !Page::read(workspace).is_some_and(|current| current.same_action(&page)) {
                return workspace.refresh_forwarding();
            }
            let Some((_, next)) = page.actions.get(action).cloned() else { return };
            match next {
                Next::Add => workspace.execute_action("client.host.add", None, cx),
                Next::Switch => workspace.execute_action("client.host.switch", None, cx),
                Next::Permissions => workspace.execute_action("host.permissions", None, cx),
                Next::Connect => {
                    let Some(hub) = app_hub() else { return };
                    // Check again under the lock that starts this connection.
                    let result = hub.connect_host_checked(&page.host, |state| {
                        let current = state
                            .hosts
                            .get(&page.host)
                            .is_some_and(|host| !host.is_local && host.host_instance_id == page.instance && host.control_generation() == page.connection && host.label == page.label);
                        current.then_some(()).ok_or_else(|| olo_kit::tr!("The host or its connection changed. Choose the host again.").into())
                    });
                    if result.is_err() {
                        workspace.refresh_forwarding();
                    }
                }
                Next::Change(selection) => {
                    let Some(hub) = app_hub() else { return };
                    let owner = cx.view_handle();
                    hub.change_forwarding(selection, move |answer| {
                        owner.update(move |workspace, _| {
                            workspace.refresh_forwarding();
                            if let Err(why) = answer {
                                panel.update(move |v, cx| {
                                    if v.page.same_action(&page) {
                                        v.problem = Some(why);
                                        cx.invalidate();
                                    }
                                });
                            }
                        });
                    });
                    workspace.refresh_forwarding();
                }
            }
        });
    }
}

impl View for Panel {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(olo_kit::tr!("SSH Agent Forwarding"));
        let mut body = div().w_full().flex().flex_col().p(px(m::WINDOW_INSET)).gap(px(m::SPACING)).on_key_down(cx.listener(|_: &mut Self, event: &KeyDownEvent, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                cx.request_close();
            }
        }));
        if let Some(account) = &self.page.account {
            body = body.child(StringView::new("Verified SSH account").bold(true)).child(StringView::private_lines(account.clone(), 24));
        } else if !self.page.label.is_empty() {
            body = body.child(StringView::private_lines(self.page.label.clone(), 4).bold(true));
        }
        let status = olo_kit::words::fill(olo_kit::words::tr(self.page.status), &[&olo_kit::words::tr(PERMISSION)]);
        body = body.child(StringView::new(status).wrap(true));
        if let Some(offered) = self.page.offered {
            let availability = if offered { "The SSH agent is available on this host." } else { "The SSH agent is not available on this host right now." };
            body = body.child(StringView::new(availability).wrap(true));
        }
        body = match &self.page.keys {
            Some(Ok(names)) if names.is_empty() => body.child(StringView::new("Passwords has no SSH keys to offer.").wrap(true)),
            Some(Ok(names)) => body.child(StringView::private_lines(olo_kit::tr!("SSH keys offered: {}.", names.join(", ")), 8)),
            Some(Err(why)) => body.child(StringView::new(format!("{}.", why.trim_end_matches('.'))).wrap(true)),
            None => body,
        };
        if let Some(why) = &self.problem {
            let p = olo_kit::theme::palette();
            body = body.child(StringView::new(why.clone()).wrap(true).color(olo_kit::style::failure_ink(&p, p.panel_background)));
        }
        let mut footer = div().flex().justify_end().gap(px(m::SPACING)).mt(px(m::SPACING));
        for (action, (label, _)) in self.page.actions.iter().enumerate() {
            let shown = self.page.clone();
            footer = footer.child(Button::new(*label).on_click(cx.listener(move |v: &mut Self, _, cx| v.act(&shown, action, cx))));
        }
        body.child(footer.child(Button::new("Done").default(true).on_click(cx.listener(|_: &mut Self, _, cx| cx.request_close()))))
    }
}
