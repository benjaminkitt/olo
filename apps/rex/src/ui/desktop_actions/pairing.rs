//! Pairing belongs to the local server. A link lives only in this dialog.
//! A replacement connection or invitation invalidates every old button.

use super::*;
use olo_kit::Cx;
use olo_rex_client::{ControlClient, DevicePolicy, PairedDevice, PairingResponse, PairingStatus, ServerStatus};
use std::sync::Mutex;
use zeroize::Zeroizing;

static DIALOG: Mutex<Option<WindowHandle<Devices>>> = Mutex::new(None);

pub(super) fn refresh() {
    if let Some(dialog) = DIALOG.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        dialog.messenger().send(Event::Refresh);
    }
}

pub(super) fn open() -> ProviderRun {
    let mut current = DIALOG.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(window) = current.as_ref().filter(|window| window.is_open()) {
        window.with(|cx| cx.activate_window());
        return ProviderRun::done(json!({"visible":true}));
    }
    let (tx, opened) = tokio::sync::oneshot::channel();
    let spec = WindowOptions::new("Pair a Device", 460., 280.).floating().fits_content();
    *current = Some(crate::ui::open_tool_window(spec, move |cx| {
        cx.on_next_frame(move |_| {
            let _ = tx.send(());
        });
        let mut dialog = Devices::new();
        dialog.watch(cx, true);
        dialog
    }));
    ProviderRun::pending(async move {
        tokio::time::timeout(Duration::from_secs(5), opened)
            .await
            .map_err(|_| "The device list took too long to open.".to_owned())?
            .map_err(|_| "The device list closed before it opened.".to_owned())?;
        Ok(json!({"visible":true}))
    })
}

fn denied(policy: Option<&DevicePolicy>) -> Option<String> {
    let policy = policy?;
    for rule in [policy.remote_access.as_ref(), policy.pairing.as_ref()].into_iter().flatten() {
        if !rule.allowed {
            return Some(rule.reason.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "Your administrator has turned off pairing.".into()));
        }
    }
    None
}

fn local() -> Option<(ControlClient, ServerStatus)> {
    let hub = app_hub()?;
    let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
    let host = state.hosts.get("local").filter(|h| h.is_local && h.server_socket.is_some())?;
    let client = host.control.as_ref().filter(|c| !c.is_closed())?;
    Some((client.clone(), host.server_status.clone()?))
}

#[derive(Clone)]
enum Operation {
    Invite,
    Cancel(String),
    Confirm(String, String),
    Reject(String, String),
    Remove(PairedDevice),
}

// Reconnecting a device keeps its pairing. Pairing it again can reuse
// the same ID, so confirm the row the user saw, including its date.
fn same_pair(a: &PairedDevice, b: &PairedDevice) -> bool {
    !a.id.is_empty() && a.id == b.id && a.name == b.name && a.paired_at == b.paired_at
}

fn still_paired(chosen: &PairedDevice, current: &PairingStatus) -> bool {
    let mut rows = current.devices.iter().filter(|d| d.id == chosen.id);
    rows.next().is_some_and(|row| same_pair(chosen, row)) && rows.next().is_none()
}

impl Operation {
    fn method(&self) -> &'static str {
        match self {
            Self::Invite => "server.pairing.open",
            Self::Cancel(_) => "server.pairing.close",
            Self::Confirm(..) => "server.pairing.confirm",
            Self::Reject(..) => "server.pairing.reject",
            Self::Remove(_) => "server.pairing.remove",
        }
    }

    fn matches(&self, current: &PairingStatus) -> bool {
        match self {
            Self::Invite => current.open_until.is_none() && current.request.is_none(),
            Self::Cancel(expires) => current.open_until.as_ref() == Some(expires),
            Self::Confirm(id, code) | Self::Reject(id, code) => current.request.as_ref().is_some_and(|r| !r.code.is_empty() && r.code == *code && r.device_id == *id),
            Self::Remove(chosen) => still_paired(chosen, current),
        }
    }

    async fn apply(self, client: &ControlClient) -> Result<PairingResponse, &'static str> {
        let status = client.server_status().await.map_err(|_| "Couldn’t check the local server.")?.payload;
        if !client.supports(self.method()) || !local().is_some_and(|(active, _)| active.same_connection(client)) {
            return Err("The local server changed. Try again.");
        }
        if !self.matches(&status.pairing.unwrap_or_default()) {
            return Err("The device list changed. Check the request again.");
        }
        if matches!(self, Self::Invite | Self::Confirm(..)) && denied(status.device_policy.as_ref()).is_some() {
            return Err("Pairing is turned off on this computer.");
        }
        let response = match self {
            Self::Invite => client.pairing_open(None).await,
            Self::Cancel(_) => client.pairing_close().await,
            Self::Confirm(id, _) => client.pairing_confirm(&id).await,
            Self::Reject(id, _) => client.pairing_reject(&id).await,
            Self::Remove(chosen) => client.pairing_remove(&chosen.id).await,
        };
        response.map(|r| r.payload).map_err(|_| "The server couldn’t change the pairing. Check the device list and try again.")
    }
}

// Dropping an unanswered invitation also covers a dialog closed during
// the open RPC. Check the expiration again before closing the invitation.
struct Invitation {
    expires: String,
    code: Option<Arc<qrcode::QrCode>>,
    client: Option<ControlClient>,
}

impl Drop for Invitation {
    fn drop(&mut self) {
        if let (Some(hub), Some(client)) = (app_hub(), self.client.take()) {
            let cancel = Operation::Cancel(self.expires.clone());
            hub.rt.spawn(async move {
                let _ = cancel.apply(&client).await;
            });
        }
    }
}

const EXPIRED: &str = "The invitation expired. Create another one to try again.";

struct Snapshot {
    pairing: PairingStatus,
    blocked: Option<String>,
}

impl Snapshot {
    fn new(client: &ControlClient, status: ServerStatus) -> Self {
        Self {
            pairing: status.pairing.unwrap_or_default(),
            blocked: denied(status.device_policy.as_ref()).or_else(|| (!client.supports("server.pairing.open")).then(|| "This server does not offer pairing.".into())),
        }
    }
}

struct Reading {
    id: Arc<()>,
    task: tokio::task::AbortHandle,
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.task.abort();
    }
}

enum Event {
    Refresh,
    Expire(String),
    Read(Arc<()>, Option<Snapshot>),
    Done(ControlClient, Result<(PairingStatus, Option<Invitation>), &'static str>),
}

struct Devices {
    client: Option<ControlClient>,
    cached: Option<Snapshot>,
    reading: Option<Reading>,
    state: PairingStatus,
    blocked: Option<String>,
    invitation: Option<Invitation>,
    confirm_remove: Option<PairedDevice>,
    expiry: Option<(String, olo_kit::TimerId)>,
    expired: Option<String>,
    busy: bool,
    problem: Option<&'static str>,
}

impl Devices {
    fn new() -> Self {
        let mut dialog = Self {
            client: None,
            cached: None,
            reading: None,
            state: PairingStatus::default(),
            blocked: None,
            invitation: None,
            confirm_remove: None,
            expiry: None,
            expired: None,
            busy: false,
            problem: None,
        };
        dialog.sync();
        dialog
    }

    // The dialog can know more than the hub. An unrelated window
    // change must not replace a fresh invitation with the old snapshot.
    fn sync(&mut self) -> bool {
        let Some((active, status)) = local() else {
            self.client = None;
            self.reading = None;
            self.cached = None;
            self.retire();
            self.confirm_remove = None;
            self.expired = None;
            self.problem = None;
            self.state = PairingStatus::default();
            self.blocked = Some("Connect to the local Rex server to pair a device.".into());
            return false;
        };
        let changed = !self.client.as_ref().is_some_and(|old| old.same_connection(&active));
        if changed {
            self.cached = None;
            self.retire();
            self.confirm_remove = None;
            self.expired = None;
            self.problem = None;
        }
        let status = Snapshot::new(&active, status);
        self.client = Some(active);
        if self.cached.as_ref().is_none_or(|old| old.pairing != status.pairing) {
            self.reading = None;
            self.update(status.pairing.clone());
        }
        if self.cached.as_ref().is_none_or(|old| old.blocked != status.blocked) {
            self.blocked = status.blocked.clone();
        }
        self.cached = Some(status);
        changed
    }

    fn update(&mut self, state: PairingStatus) {
        self.state = state;
        if self.confirm_remove.as_ref().is_some_and(|d| !still_paired(d, &self.state)) {
            self.confirm_remove = None;
        }
        if self.invitation.as_ref().is_some_and(|invite| Some(&invite.expires) != self.state.open_until.as_ref()) {
            self.retire();
        }
    }

    // The server has already closed or replaced this invitation.
    fn retire(&mut self) {
        if let Some(mut invite) = self.invitation.take() {
            invite.client = None;
        }
    }

    // Rex can receive a pairing request without sending an event. Read
    // once on open and once per second while the invitation is active.
    fn watch(&mut self, cx: &mut Cx<Self>, initial: bool) {
        self.watch_expiry(cx);
        if self.busy || self.reading.is_some() || (!initial && self.expiry.is_none()) {
            return;
        }
        let Some(client) = self.client.clone() else { return };
        let to = cx.messenger();
        let id = Arc::new(());
        let token = id.clone();
        let task = the_hub().spawn(async move {
            if !initial {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let answer = if local().is_some_and(|(active, _)| active.same_connection(&client)) { client.server_status().await.ok().map(|reply| Snapshot::new(&client, reply.payload)) } else { None };
            to.send(Event::Read(token, answer));
        });
        self.reading = Some(Reading { id, task });
    }

    fn expire(&mut self, deadline: String) {
        self.reading = None;
        self.expired = Some(deadline);
        self.state.open_until = None;
        self.retire();
        if self.state.request.is_none() && self.blocked.is_none() {
            self.problem = Some(EXPIRED);
        }
    }

    // The server can report the same open invitation again before its
    // closing event arrives. Never bring an expired code back on screen.
    fn watch_expiry(&mut self, cx: &mut Cx<Self>) {
        if self.expiry.as_ref().is_some_and(|(at, _)| Some(at) == self.state.open_until.as_ref()) {
            return;
        }
        if let Some((_, timer)) = self.expiry.take() {
            cx.cancel(timer);
        }
        if self.problem == Some(EXPIRED) && (self.blocked.is_some() || self.state.request.is_some()) {
            self.problem = None;
        }
        let Some(deadline) = self.state.open_until.clone() else { return };
        let duration = deadline
            .parse::<jiff::Timestamp>()
            .ok()
            .map(|end| Duration::from_millis((end.as_millisecond() - jiff::Timestamp::now().as_millisecond()).max(0) as u64))
            .unwrap_or(Duration::ZERO)
            .min(Duration::from_secs(300));
        if duration.is_zero() || self.expired.as_ref() == Some(&deadline) {
            self.expire(deadline);
            return;
        }
        if self.problem == Some(EXPIRED) {
            self.problem = None;
        }
        let at = deadline.clone();
        let timer = cx.after_do(duration, move |v, cx| v.message(Event::Expire(at), cx));
        self.expiry = Some((deadline, timer));
    }

    fn begin(&mut self, operation: Operation, cx: &mut Cx<Self>) {
        if self.busy || !operation.matches(&self.state) {
            return;
        }
        let Some(client) = self.client.clone() else { return };
        let to = cx.messenger();
        self.problem = None;
        self.reading = None;
        self.busy = true;
        self.confirm_remove = None;
        cx.invalidate();
        the_hub().rt.spawn(async move {
            let result = operation.apply(&client).await.map(|mut response| {
                let invitation = response.link.take().map(Zeroizing::new).zip(response.pairing.open_until.clone()).map(|(link, expires)| {
                    let code = qrcode::QrCode::new(link.as_bytes()).ok().map(Arc::new);
                    Invitation { expires, code, client: Some(client.clone()) }
                });
                (response.pairing, invitation)
            });
            to.send(Event::Done(client, result));
        });
    }

    fn action(&self, label: &'static str, operation: Operation, cx: &Cx<Self>) -> Button {
        let allowed = self.client.as_ref().is_some_and(|client| client.supports(operation.method())) && (self.blocked.is_none() || !matches!(operation, Operation::Confirm(..) | Operation::Invite));
        Button::new(label).enabled(!self.busy && allowed).on_click(cx.listener(move |v: &mut Self, _, cx| v.begin(operation.clone(), cx)))
    }
}

fn paired_date(device: &PairedDevice) -> Option<String> {
    let at = device.paired_at.as_deref()?.parse::<jiff::Timestamp>().ok()?;
    let day = olo_kit::when::local_day(at.as_second()).written(true, true);
    Some(format!("{} · {day}", olo_kit::words::tr("Paired")))
}

impl View for Devices {
    type Message = Event;

    fn message(&mut self, message: Event, cx: &mut Cx<Self>) {
        let mut initial = false;
        match message {
            Event::Refresh if self.busy => return,
            Event::Refresh => initial = self.sync(),
            Event::Read(id, status) => {
                if self.reading.as_ref().is_none_or(|read| !Arc::ptr_eq(&read.id, &id)) {
                    return;
                }
                initial = self.sync();
                if self.reading.take().is_some() {
                    match status {
                        Some(status) if status.pairing != self.state || status.blocked != self.blocked => {
                            self.update(status.pairing);
                            self.blocked = status.blocked;
                        }
                        _ => {
                            self.watch(cx, false);
                            return;
                        }
                    }
                }
            }
            Event::Expire(deadline) => {
                if self.state.open_until.as_ref() != Some(&deadline) {
                    return;
                }
                self.expiry = None;
                self.expire(deadline);
            }
            Event::Done(issued, result) => {
                self.busy = false;
                initial = self.sync();
                if !self.client.as_ref().is_some_and(|c| c.same_connection(&issued)) {
                    self.problem = Some("The local server changed. Try again.");
                } else {
                    match result {
                        Err(message) => {
                            self.problem = Some(message);
                            initial = true;
                        }
                        Ok((state, invitation)) => {
                            // Reject leaves the invitation open without repeating its link.
                            self.update(state);
                            if invitation.is_some() {
                                self.invitation = invitation;
                            }
                        }
                    }
                }
            }
        }
        self.watch(cx, initial);
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let pending = self.state.request.is_some() || self.confirm_remove.is_some();
        crate::ui::tool_confirmation(cx, pending);
        olo_kit::agent::protect(cx, pending || self.state.open_until.is_some() || self.invitation.is_some());
        let mut page = div().flex().flex_col().p(px(m::WINDOW_INSET)).gap(px(m::SPACING)).child(StringView::new("This computer").bold(true));
        if let Some(problem) = self.problem {
            let p = theme::palette();
            page = page.child(StringView::new(problem).lines(3).color(style::failure_ink(&p, p.panel_background)));
        }
        if let Some(reason) = &self.blocked {
            page = page.child(StringView::new(reason.clone()).lines(4).dim(true));
        }
        if let Some(request) = self.state.request.as_ref() {
            let name = request.name.as_deref().unwrap_or("Device");
            let code = request.code.clone();
            let id = request.device_id.clone();
            page = page
                .child(StringView::new(name.to_owned()).cut(true).bold(true))
                .child(StringView::new("Check that both devices show the same code.").lines(2))
                .child(StringView::new(code.clone()).size(22.).bold(true))
                .child(div().flex().gap(px(m::SPACING)).justify_end().child(self.action("Reject", Operation::Reject(id.clone(), code.clone()), cx)).child(self.action(
                    "Codes Match",
                    Operation::Confirm(id, code),
                    cx,
                )));
        } else if let Some(end) = self.state.open_until.as_ref() {
            if let Some(qr) = self.invitation.as_ref().and_then(|i| i.code.clone()) {
                page = page.child(StringView::new("Scan this code with Rex on the other device.").lines(2)).child(div().flex().justify_center().child(code_drawn(end, qr, 212.)));
            } else {
                page = page.child(StringView::new("A pairing invitation is open on this computer.").lines(2));
            }
            page = page.child(div().flex().justify_end().child(self.action("Cancel Invitation", Operation::Cancel(end.clone()), cx)));
        } else if self.blocked.is_none() {
            page = page.child(StringView::new("Create an invitation to connect Rex on another device.").lines(2)).child(div().flex().justify_end().child(self.action(
                "Create Invitation",
                Operation::Invite,
                cx,
            )));
        }
        if !self.state.devices.is_empty() {
            page = page.child(StringView::new("Paired devices").bold(true));
        }
        for device in &self.state.devices {
            let label = device.name.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| device.id.clone());
            let mut identity = div().flex_1().min_w_0().flex().flex_col().child(StringView::new(label).cut(true));
            if let Some(date) = paired_date(device) {
                identity = identity.child(StringView::new(date).dim(true).wrap(true));
            }
            let mut row = div().flex().items_center().gap(px(m::SPACING)).child(identity).child(StringView::new(if device.connected { "Connected" } else { "Disconnected" }).dim(true));
            if self.confirm_remove.as_ref().is_some_and(|chosen| same_pair(chosen, device)) {
                row = row
                    .child(Button::new("Cancel").on_click(cx.listener(|v, _, cx| {
                        v.confirm_remove = None;
                        cx.invalidate()
                    })))
                    .child(self.action("Remove", Operation::Remove(device.clone()), cx));
            } else {
                let chosen = device.clone();
                row = row.child(Button::new("Remove…").id(format!("rex-pairing-remove-{}", chosen.id)).enabled(!self.busy && !chosen.id.is_empty()).on_click(cx.listener(move |v, _, cx| {
                    if still_paired(&chosen, &v.state) {
                        v.confirm_remove = Some(chosen.clone());
                    }
                    cx.invalidate()
                })));
            }
            page = page.child(row);
        }
        if self.busy {
            page = page.child(StringView::new("Waiting for the local server…").dim(true));
        }
        page.child(div().flex().justify_end().child(Button::new("Done").on_click(|_, cx| cx.close_window())))
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.reading = None;
        if let Some((_, timer)) = self.expiry.take() {
            cx.cancel(timer);
        }
        self.invitation = None;
        DIALOG.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

fn code_drawn(said: &str, code: Arc<qrcode::QrCode>, side: f32) -> Element {
    canvas(move |g, b| {
        let p = theme::palette();
        style::fill_rect(g, b, style::c([255, 255, 255, 255]));
        style::sunken(g, b, &p, false);
        let w = code.width();
        let avail = f32::from(b.size.width).min(f32::from(b.size.height)) - 4.0;
        let scale = g.scale_factor();
        let cell = ((avail / (w + 8) as f32) * scale).floor().max(1.0) / scale;
        let total = cell * w as f32;
        let ox = f32::from(b.left()) + ((f32::from(b.size.width) - total) / 2.0 * scale).round() / scale;
        let oy = f32::from(b.top()) + ((f32::from(b.size.height) - total) / 2.0 * scale).round() / scale;
        let dark = style::c([0, 0, 0, 255]);
        for y in 0..w {
            for x in 0..w {
                if code[(x, y)] == qrcode::Color::Dark {
                    g.paint_quad(olo_kit::fill(Bounds::new(point(px(ox + x as f32 * cell), px(oy + y as f32 * cell)), olo_kit::size(px(cell), px(cell))), dark));
                }
            }
        }
    })
    .paint_key(style::key(said))
    .w(px(side))
    .h(px(side))
}

#[cfg(test)]
mod tests;
