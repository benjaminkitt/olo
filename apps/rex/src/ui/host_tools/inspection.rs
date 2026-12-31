//! Inspect the selected connection without starting a service or changing its
//! configuration. Only a click can request a fresh report. The native dialog
//! keeps the process information and policy details out of OTalk.

#[cfg(test)]
mod tests;

use super::{HostConnState, app_hub, sign_in};
use crate::hub::{HostRuntime, RexHub};
use olo_kit::{
    Cx, Element, InteractiveElement as _, KeyDownEvent, ParentElement as _, SharedString, Styled as _, View, WindowOptions, div, metrics as m, px,
    widgets::{Button, StringView},
};
use olo_rex_client::{Capabilities, ControlClient, PolicyRule, ServerStatus, ServerVersion, TailscaleStatus};
use std::time::Duration;
use tokio::task::AbortHandle;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Topic {
    Build,
    Access,
    Tailnet,
    Resources,
}

impl Topic {
    fn options(self) -> WindowOptions {
        WindowOptions::new(self.title(), 480., 1.).dialog().fits_content()
    }

    fn title(self) -> &'static str {
        match self {
            Self::Build => "Running Server",
            Self::Access => "Device Access",
            Self::Tailnet => "Tailscale Status",
            Self::Resources => "Server Resources",
        }
    }
}

// Permission to configure a listener says nothing about its current admission rule.
fn anonymous(status: &ServerStatus) -> bool {
    status.listeners.iter().flatten().any(|listener| listener.admission.as_deref() == Some("anonymous"))
}

fn managed_local(host: &HostRuntime) -> bool {
    host.key == "local" && host.is_local && host.server_socket.is_some() && matches!(host.endpoint, Some(olo_rex_client::RexEndpoint::Local { autostart: true }))
}

fn resources(host: &HostRuntime, client: &ControlClient) -> bool {
    managed_local(host) && client.capabilities().can_request_local_diagnostics()
}

pub(super) fn report(flags: &mut Vec<&'static str>, host: &HostRuntime, control: &ControlClient) {
    flags.push("server");
    if resources(host, control) {
        flags.push("resources");
    }
    if control.capabilities().api_server_revision > control.api_revision() {
        flags.push("older-api");
    }
    let Some(status) = host.server_status.as_ref() else { return };
    if anonymous(status) {
        flags.push("anonymous");
    }
    if let Some(policy) = &status.device_policy {
        if !policy.restart_required.is_empty() {
            flags.push("changes");
        }
        if [&policy.remote_access, &policy.pairing, &policy.tailscale, &policy.network_plugins].into_iter().flatten().any(|r| !r.allowed) {
            flags.push("limited");
        }
    }
    if let Some(network) = host.tailscale.as_ref().or(status.tailscale.as_ref()) {
        flags.push("tailnet");
        if network.state == "needs_login" {
            flags.push("network-login");
        }
    }
}

type Rows = Vec<(&'static str, SharedString)>;
type Answer<T = Rows> = Result<T, &'static str>;

const UNKNOWN: &str = "Not reported";
const GONE: &str = "This connection ended. Open Host Tools again to check the current server.";

// A build number or date can come from any remote server. Never use its text
// as a label, URL, error message or identifier for another operation.
fn build_rows(status: &ServerStatus, version: Option<&ServerVersion>, api: &Capabilities) -> Rows {
    let mut rows = Rows::new();
    let number = version.map(|v| &v.version).filter(|s| s.len() <= 40 && s.bytes().any(|b| b.is_ascii_digit()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b)));
    rows.push(("Running version", number.map_or_else(|| UNKNOWN.into(), |s| s.clone().into())));
    if let Some(version) = version {
        if (1..=32).contains(&version.platform.len()) && version.platform.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)) {
            rows.push(("Platform", version.platform.clone().into()));
        }
        if version.commit.len() == 40 && version.commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            rows.push(("Commit", version.commit[..12].to_owned().into()));
        }
        if version.dirty {
            rows.push(("Source", "Local changes".into()));
        }
    }
    rows.push(("Selected API", api.api_revision.to_string().into()));
    let range = |min: u32, max: u32| -> SharedString { if min == 0 || max < min { UNKNOWN.into() } else { olo_kit::tr!("{} to {}", min, max).into() } };
    rows.push(("Client API range", range(api.offered.min, api.offered.max)));
    rows.push(("Server API range", range(api.api_min_revision, api.api_server_revision)));
    if status.pid != 0 {
        rows.push(("Process ID", status.pid.to_string().into()));
    }
    let started = &status.started_at;
    if (19..=35).contains(&started.len()) && started.bytes().all(|b| b.is_ascii_digit() || b"T:Z+.-".contains(&b)) {
        rows.push(("Started", started.clone().into()));
    }
    rows.push(("Open sessions", status.session_count.to_string().into()));
    rows.push(("Stop when empty", yes_no(status.exit_empty).into()));
    rows
}

fn yes_no(value: bool) -> &'static str {
    if value { "Yes" } else { "No" }
}

fn permission(rule: Option<&PolicyRule>) -> &'static str {
    match rule.map(|r| r.allowed) {
        Some(true) => "Allowed by policy",
        Some(false) => "Blocked by policy",
        None => UNKNOWN,
    }
}

fn access_rows(status: &ServerStatus) -> Rows {
    let mut rows = Rows::new();
    if anonymous(status) {
        rows.push(("Listener access", "Accepts anonymous connections".into()));
    }
    if let Some(policy) = &status.device_policy {
        rows.push(("Managed device", yes_no(policy.managed).into()));
        for (label, rule) in [
            ("Remote access", &policy.remote_access),
            ("Device pairing", &policy.pairing),
            ("Tailscale", &policy.tailscale),
            ("Network plugins", &policy.network_plugins),
            ("Anonymous access", &policy.anonymous),
        ] {
            rows.push((label, permission(rule.as_ref()).into()));
        }
        rows.push(("Changes needing a restart", policy.restart_required.len().to_string().into()));
    } else {
        rows.push(("Device policy", UNKNOWN.into()));
    }
    if let Some(pairing) = &status.pairing {
        rows.push(("Paired devices", pairing.devices.len().to_string().into()));
        rows.push(("Connected devices", pairing.devices.iter().filter(|d| d.connected).count().to_string().into()));
        rows.push(("Connected guests", pairing.guests.iter().filter(|g| g.connected).count().to_string().into()));
    }
    rows
}

fn network_rows(network: &TailscaleStatus) -> Rows {
    let state = match network.state.as_str() {
        "starting" => "Starting…",
        "needs_login" => "Sign-in required",
        "needs_approval" => "Waiting for approval",
        "running" | "connected" => "Connected",
        "disabled" | "stopped" => "Off",
        _ if network.error.is_some() => "Unavailable",
        _ => UNKNOWN,
    };
    let https = match network.https.as_ref().map(|h| h.state.as_str()) {
        Some("ready" | "running") => "Ready",
        Some("starting" | "pending") => "Pending",
        Some("disabled" | "stopped") => "Off",
        _ => UNKNOWN,
    };
    let mut rows: Rows = vec![("Server connection", state.into()), ("HTTPS", https.into())];
    rows.push(("Outbound connections", network.outbound.map(yes_no).unwrap_or(UNKNOWN).into()));
    rows.push(("Other tailnet members", yes_no(network.allow_tailnet_members).into()));
    if let Some(tags) = &network.tags {
        rows.push(("Device tags", tags.len().to_string().into()));
    }
    rows
}

const NO_RESOURCES: &str = "The server didn’t report its resource use.";

// Project the numeric totals only. Even if a server sends extra sections,
// no per-session, terminal or client details reach the window.
fn resource_rows(status: &ServerStatus, data: &serde_json::Value) -> Answer {
    if status.pid == 0 || status.instance_id.is_empty() || data["pid"].as_u64() != Some(u64::from(status.pid)) || data["instance_id"].as_str() != Some(status.instance_id.as_str()) {
        return Err(GONE);
    }
    let mut rows = Rows::new();
    for (label, name) in
        [("Open sessions", "sessions"), ("Windows", "windows"), ("Blocks", "blocks"), ("Control clients", "clients"), ("Session attachments", "attachments"), ("Data streams", "data_streams")]
    {
        let count = data["counts"][name].as_u64().ok_or(NO_RESOURCES)?;
        rows.push((label, count.to_string().into()));
    }
    for (label, name) in [("Memory (bytes)", "memory_bytes"), ("Open file count", "open_files")] {
        if let Some(value) = data["process"][name].as_u64() {
            rows.push((label, value.to_string().into()));
        }
    }
    Ok(rows)
}

async fn read(topic: Topic, client: &ControlClient) -> Answer {
    if !client.supports("server.status") {
        return Err(GONE);
    }
    if topic == Topic::Resources && !client.capabilities().can_request_local_diagnostics() {
        return Err(NO_RESOURCES);
    }
    let status = client.server_status().await.map_err(|_| "Couldn’t read the server status. Try refreshing.")?.payload;
    match topic {
        Topic::Build => {
            let version = if client.supports("server.version") { client.server_version().await.ok().map(|r| r.payload) } else { None };
            Ok(build_rows(&status, version.as_ref(), &client.capabilities()))
        }
        Topic::Access => Ok(access_rows(&status)),
        Topic::Resources => {
            // The empty request leaves garbage collection alone and asks for no extra sections.
            let data = client.call_raw("server.diagnostics", Some(serde_json::json!({}))).await.map_err(|_| NO_RESOURCES)?;
            resource_rows(&status, &data.payload)
        }
        Topic::Tailnet => status.tailscale.as_ref().map(network_rows).ok_or("The server didn’t report its Tailscale status."),
    }
}

fn limitation(api: &Capabilities, supported: bool, required: u32) -> SharedString {
    if !supported {
        olo_kit::words::tr("This client doesn’t support this action.").into()
    } else if api.offered.max < required {
        olo_kit::tr!("Needs API {}. The client offered up to {}.", required, api.offered.max).into()
    } else if api.api_server_revision > 0 && api.api_server_revision < required {
        olo_kit::tr!("Needs API {}. The server supports up to {}.", required, api.api_server_revision).into()
    } else if api.api_revision < required {
        olo_kit::tr!("Needs API {}. This connection uses {}.", required, api.api_revision).into()
    } else {
        olo_kit::words::tr("The server didn’t offer this action.").into()
    }
}

// Check the same commands as the palette. Device permissions and host
// policy have a separate report. No labels come from the server.
fn unavailable(client: &ControlClient, local: bool) -> Rows {
    let mut rows = Rows::new();
    if client.is_closed() {
        return rows;
    }
    let api = client.capabilities();
    for spec in crate::keymap::action_catalog().iter().filter(|s| s.minimum_revision > 0) {
        if !spec.supports_connection(Some(client)) {
            rows.push((spec.title, limitation(&api, spec.supported, spec.minimum_revision)));
        }
    }
    if local && !api.can_request_local_diagnostics() {
        rows.push(("Server Resources", limitation(&api, true, 75)));
    }
    rows
}

struct Report {
    rows: Rows,
    unavailable: Rows,
}

impl Report {
    fn new(topic: Topic, client: &ControlClient, local: bool, rows: Rows) -> Self {
        Self { rows, unavailable: if topic == Topic::Build { unavailable(client, local) } else { Rows::new() } }
    }
}

struct Inspection {
    key: String,
    client: ControlClient,
    screen: Option<sign_in::Screen>,
    topic: Topic,
    result: Option<Answer<Report>>,
    request: Option<AbortHandle>,
    disconnect: AbortHandle,
}

enum Event {
    Refresh,
    Ready(Answer<Report>),
    Closed,
}

fn connected(host: &HostRuntime, topic: Topic) -> Option<&ControlClient> {
    host.control.as_ref().filter(|client| host.conn_state == HostConnState::Connected && client.supports("server.status") && (topic != Topic::Resources || resources(host, client)))
}

fn current(hub: &RexHub, key: &str, client: &ControlClient, topic: Topic) -> bool {
    let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    state.hosts.get(key).and_then(|host| connected(host, topic)).is_some_and(|active| active.same_connection(client))
}

pub(super) fn open(key: &str, topic: Topic) {
    let Some(hub) = app_hub() else { return };
    let client = {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(client) = state.hosts.get(key).and_then(|host| connected(host, topic)) else { return };
        client.clone()
    };
    let key = key.to_owned();
    let screen = sign_in::screen();
    let options = topic.options();
    crate::ui::open_tool_window(options, move |cx| {
        olo_kit::agent::protect(cx, true);
        let watched = client.clone();
        let to = cx.messenger();
        let disconnect = hub.spawn(async move {
            watched.disconnected().await;
            to.send(Event::Closed);
        });
        cx.send(Event::Refresh);
        Inspection { key, client, screen, topic, result: None, request: None, disconnect }
    });
}

impl Drop for Inspection {
    fn drop(&mut self) {
        self.disconnect.abort();
        if let Some(request) = self.request.take() {
            request.abort();
        }
    }
}

impl View for Inspection {
    type Message = Event;

    fn message(&mut self, event: Event, cx: &mut Cx<Self>) {
        let Some(hub) = app_hub() else { return cx.request_close() };
        if !sign_in::available() || self.screen != sign_in::screen() {
            return cx.request_close();
        }
        if matches!(event, Event::Closed) || !current(&hub, &self.key, &self.client, self.topic) {
            if let Some(request) = self.request.take() {
                request.abort();
            }
            self.result = Some(Err(GONE));
        } else if let Event::Ready(answer) = event {
            self.request = None;
            self.result = Some(answer);
        } else if self.request.is_none() {
            self.result = None;
            let client = self.client.clone();
            let topic = self.topic;
            let local = topic == Topic::Build && hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(&self.key).is_some_and(managed_local);
            let to = cx.messenger();
            self.request = Some(hub.spawn(async move {
                let answer = tokio::time::timeout(Duration::from_secs(8), read(topic, &client)).await.unwrap_or(Err("The server took too long. Try refreshing."));
                let report = answer.map(|rows| Report::new(topic, &client, local, rows));
                to.send(Event::Ready(report));
            }));
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(olo_kit::words::of(self.topic.title()));
        let mut body = div().w_full().flex().flex_col().p(px(m::WINDOW_INSET)).gap(px(m::SECTION)).on_key_down(cx.listener(|_: &mut Self, event: &KeyDownEvent, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                cx.request_close();
            }
        }));
        let mut refresh = self.request.is_none();
        match &self.result {
            None => body = body.child(StringView::new("Reading the server status…").wrap(true)),
            Some(Err(why)) => {
                refresh = *why != GONE;
                body = body.child(StringView::new(*why).wrap(true));
            }
            Some(Ok(report)) => {
                let table = |rows: &Rows| {
                    let mut table = div().w_full().flex().flex_col().gap(px(m::SPACING));
                    for (label, value) in rows {
                        table = table.child(
                            div()
                                .w_full()
                                .flex()
                                .gap(px(m::SECTION))
                                .child(div().flex_1().min_w_0().child(StringView::new(*label).dim(true).wrap(true)))
                                .child(div().flex_1().min_w_0().child(StringView::new(value.clone()).right(true).wrap(true))),
                        );
                    }
                    table
                };
                body = body.child(table(&report.rows));
                if !report.unavailable.is_empty() {
                    body = body.child(div().w_full().flex().flex_col().gap(px(m::SPACING)).child(StringView::new("Unavailable").bold(true)).child(table(&report.unavailable)));
                }
            }
        }
        body.child(
            div()
                .w_full()
                .flex()
                .justify_end()
                .gap(px(m::SPACING))
                .child(Button::new("Refresh").enabled(refresh).on_click(cx.listener(|_: &mut Self, _, cx| cx.send(Event::Refresh))))
                .child(Button::new(if self.request.is_some() { "Cancel" } else { "Done" }).default(true).on_click(cx.listener(|_: &mut Self, _, cx| cx.request_close()))),
        )
    }
}
