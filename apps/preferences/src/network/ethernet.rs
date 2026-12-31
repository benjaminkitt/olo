//! Network ▸ Ethernet: each wired link (an adapter menu when there are
//! several): whether a cable's in and it's connected, Connect and
//! Disconnect, and its connection's IPv4 settings, from DHCP or its own
//! (address, router), with DNS servers of its own, applied at once
//! without disconnecting (`nm::set_addressing_in`, then `Reapply`).

use olo_kit::{
    Child, Cx, IntoElement, ParentElement as _, SharedString, Styled as _, WindowCx, div, metrics as m, px,
    widgets::{Button, MenuField, StringView, TextControl, TextField},
};
use olo_system::network::{self as nm, AddressingError, Device, Kind, Status};

use super::{Candidate, Extra, Problem, RepairNotice, Request, State, field, state_of};
use crate::{PanelView, form::Ui};

// (On the 4-point grid: whole device pixels at every scale, so a menu's
// text and a field's under it line up at 1.25× too.)
const DIVIDER: f32 = 132.0;
const ADDRESS_EXAMPLE: &str = "192.168.1.20/24";
const ROUTER_EXAMPLE: &str = "192.168.1.1";

#[derive(Clone, PartialEq, Eq)]
struct Target {
    owner: Option<String>,
    path: String,
    profile: Option<String>,
    identity: Option<nm::observed::WiredProfile>,
}

impl Target {
    // A key press or click can arrive after the next snapshot was
    // published and before the panel has drawn the new controls.
    fn current<'a>(&self, st: &State, shared: &'a super::Shared) -> Option<&'a nm::Addressing> {
        let status = shared.status.as_ref()?.as_ref().ok()?;
        let profile = self.profile.as_deref()?;
        if shared.busy
            || st.eth.device.as_ref() != Some(&self.path)
            || st.eth.loaded.as_ref().is_none_or(|(current, _)| current != self)
            || status.owner != self.owner
            || nm::observed::WiredProfile::find(&status.health.devices, &self.path, profile) != self.identity
        {
            return None;
        }
        shared.extra.ipv4.iter().find(|(device, path, _)| *device == self.path && path == &self.profile)?.2.as_ref()
    }
}

/// Preserve unfinished entries too, including a partially typed address or MTU.
struct Draft {
    before: nm::Addressing,
    manual: bool,
    address: String,
    gateway: String,
    dns: String,
    ipv6: nm::Ipv6,
    mtu: String,
}

pub struct Edit {
    device: Option<String>,
    drafts: std::collections::HashMap<nm::observed::WiredProfile, Draft>,
    manual: bool,
    address: Child<TextField>,
    gateway: Child<TextField>,
    dns: Child<TextField>,
    ipv6: nm::Ipv6,
    mtu: Child<TextField>,
    /// What the fields were filled from (the link, its connection's
    /// settings): filled again as that changes, not as it's typed in.
    loaded: Option<(Target, nm::Addressing)>,
}

impl Edit {
    pub fn new(cx: &mut Cx<PanelView>) -> Edit {
        Edit {
            device: None,
            drafts: Default::default(),
            manual: false,
            address: field(cx, ADDRESS_EXAMPLE),
            gateway: field(cx, ROUTER_EXAMPLE),
            dns: field(cx, "From the network"),
            ipv6: nm::Ipv6::Auto,
            mtu: field(cx, "Automatic"),
            loaded: None,
        }
    }

    fn edited_fields(&self, cx: &WindowCx) -> bool {
        self.loaded.as_ref().is_some_and(|(_, saved)| self.edited(cx).as_ref().ok() != Some(saved))
    }

    // A draft on another visible adapter still needs Apply or Revert.
    // Unplugging it must not prevent repair on a different dock.
    fn unsaved(&self, cx: &WindowCx, status: &Status) -> bool {
        let current = self.loaded.as_ref().filter(|_| self.edited_fields(cx)).map(|(t, _)| t);
        if current.is_none() && self.drafts.is_empty() {
            return false;
        }
        if current.is_some_and(|t| t.identity.is_none() && status.devices.iter().any(|d| d.path == t.path)) {
            return true;
        }
        status.health.devices.iter().any(|d| {
            let Some(profile) = &d.profile else { return false };
            let Some(id) = nm::observed::WiredProfile::find(&status.health.devices, &d.device.path, profile) else { return false };
            current.and_then(|t| t.identity.as_ref()) == Some(&id) || self.drafts.contains_key(&id)
        })
    }

    pub(super) fn leave(&mut self, cx: &WindowCx) {
        if let Some((target, saved)) = self.loaded.take()
            && let Some(identity) = target.identity
            && self.edited(cx).as_ref().ok() != Some(&saved)
        {
            self.drafts.insert(
                identity,
                Draft {
                    before: saved,
                    manual: self.manual,
                    address: self.address.read(cx).text().to_owned(),
                    gateway: self.gateway.read(cx).text().to_owned(),
                    dns: self.dns.read(cx).text().to_owned(),
                    ipv6: self.ipv6,
                    mtu: self.mtu.read(cx).text().to_owned(),
                },
            );
        }
    }

    fn show(&mut self, target: Target, saved: &nm::Addressing, d: &Device, router: Option<&str>, cx: &mut WindowCx) {
        if self.loaded.as_ref().is_some_and(|(was, _)| *was != target) {
            self.leave(cx);
        }
        if self.loaded.as_ref().is_none_or(|(_, was)| was != saved && self.edited(cx).as_ref().ok() == Some(was)) {
            let draft = target.identity.as_ref().and_then(|id| self.drafts.remove(id)).unwrap_or_else(|| Draft {
                before: saved.clone(),
                manual: saved.manual,
                address: saved.address.clone(),
                gateway: saved.gateway.clone(),
                dns: saved.dns.join(", "),
                ipv6: saved.ipv6,
                mtu: if saved.mtu == 0 { String::new() } else { saved.mtu.to_string() },
            });
            self.manual = draft.manual;
            self.ipv6 = draft.ipv6;
            for (f, text) in [(&self.address, draft.address), (&self.gateway, draft.gateway), (&self.dns, draft.dns), (&self.mtu, draft.mtu)] {
                f.update(cx, |f, cx| f.set_text(text, cx));
            }
            self.loaded = Some((target, draft.before));
        }
        // A successful Apply can arrive as a signal. Keep a dirty draft's
        // original settings until the saved values actually match it.
        if self.loaded.as_ref().is_some_and(|(_, was)| was != saved) && self.edited(cx).as_ref().ok() == Some(saved) {
            self.loaded.as_mut().unwrap().1.clone_from(saved);
        }
        // The disabled fields follow the lease, even if the saved profile did not change.
        if !self.manual {
            for (field, value) in [(&self.address, d.addresses.first().map(String::as_str)), (&self.gateway, router)] {
                let value = value.unwrap_or_default();
                if field.read(cx).text() != value {
                    field.update(cx, |f, cx| f.set_text(value.to_owned(), cx));
                }
            }
        }
    }

    /// The settings as the fields have them (from DHCP, the address and
    /// router shown are DHCP's, not settings); Err if the MTU isn't a
    /// number.
    fn edited(&self, cx: &WindowCx) -> Result<nm::Addressing, String> {
        let dns = self.dns.read(cx).text().split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
        let mtu = match self.mtu.read(cx).text().trim() {
            "" => 0,
            t => t.parse::<u32>().map_err(|_| olo_kit::words::tr("The MTU is a number of bytes.").to_owned())?,
        };
        if !self.manual {
            return Ok(nm::Addressing { manual: false, dns, ipv6: self.ipv6, mtu, ..nm::Addressing::default() });
        }
        let address = self.address.read(cx).text().trim().to_owned();
        let address = if address.is_empty() || address.contains('/') { address } else { format!("{address}/24") };
        Ok(nm::Addressing { manual: true, address, gateway: self.gateway.read(cx).text().trim().to_owned(), dns, ipv6: self.ipv6, mtu })
    }
}

/// The IPv6 menu's choices (Manually only when it is, set elsewhere).
fn ipv6_choices(now: nm::Ipv6) -> Vec<(nm::Ipv6, &'static str)> {
    let mut c = vec![(nm::Ipv6::Auto, "Automatically"), (nm::Ipv6::LinkLocal, "Link-Local Only"), (nm::Ipv6::Off, "Off")];
    if now == nm::Ipv6::Manual {
        c.push((nm::Ipv6::Manual, "Manually (Set Elsewhere)"));
    }
    c
}

/// A link's state in words, as the tab heads it (`behind`: a captive
/// portal wants a sign-in first).
fn state_text(d: &Device, behind: bool) -> String {
    match d.state {
        20 => olo_kit::words::tr("No cable").into(),
        100 => {
            let mut text = d.connection.as_ref().map_or_else(|| olo_kit::words::tr("Connected").to_owned(), |name| olo_kit::tr!("Connected to “{}”", name));
            if let Some(speed) = d.speed {
                text.push_str(&format!(", {}", nm::speed_text(speed)));
            }
            if behind {
                text.push_str(&format!(": {}", olo_kit::words::tr(super::SIGN_IN_NEEDED)));
            }
            text
        }
        _ => olo_kit::words::tr(d.state_text()).to_owned(),
    }
}

fn pending_tab(ethernet: bool, order: bool) -> Option<&'static str> {
    if ethernet {
        Some("Ethernet")
    } else if order {
        Some("Service Order")
    } else {
        None
    }
}

pub(super) fn no_router(d: &Device, status: &Status, extra: &Extra) -> bool {
    d.connected()
        && d.gateway.is_none()
        && !d.addresses.is_empty()
        && extra.repairs.is_some()
        && !status.portal.as_ref().is_some_and(|p| p.device == d.path)
        && status.health.device(&d.path).is_none_or(|o| o.v4.gateway_known && o.v4.default == Some(false) && o.v4.lease_router.is_none())
}

/// Keep Doctor on the same incident and Repair on the same lease, even
/// when the list of adapters changes after the window draws.
pub(super) fn repair_row(ui: &mut Ui, st: &State, status: &Status, extra: &Extra, busy: bool, candidate: &Candidate, report: Option<(&Problem, String)>) {
    use olo_kit::words::tr;

    let link = st.link;
    let pending = pending_tab(st.eth.unsaved(ui.cx, status), st.order.pending.as_ref().is_some_and(|order| *order != extra.conf.order));
    let target = candidate.clone();
    let repair = ui.on_click_view(move |v, cx| {
        let Some(st) = state_of(v) else { return };
        let mut shared = link.shared.lock().unwrap();
        let Some(Ok(status)) = &shared.status else { return };
        if shared.busy
            || st.eth.unsaved(cx, status)
            || st.order.pending.as_ref().is_some_and(|order| *order != shared.extra.conf.order)
            || !status.devices.iter().any(|d| shared.extra.candidate(d) == Some(&target))
        {
            return;
        }
        shared.busy = link.tx.send(Request::Repair(Box::new(target.clone()))).is_ok();
        drop(shared);
        cx.notify();
    });
    let button = Button::new("Repair Ethernet").id("repair-ethernet").agent_value(candidate.interface.clone()).enabled(!busy && pending.is_none()).on_click(repair);
    let notice = extra.last_repair.as_ref().filter(|(c, _)| c == candidate).map(|(_, result)| *result);
    let doctor = report.as_ref().map(|(p, _)| Button::new("Open Doctor…").on_click(super::doctor(link, p)));
    let text = match (notice, report) {
        (Some(RepairNotice::Submitted), _) if !busy && pending.is_none() => format!("{} · {}", candidate.interface, tr("Repair requested. The default IPv4 route is still missing.")),
        (_, Some((_, note))) if !status.health.device(&candidate.device).is_some_and(|d| d.v6.default == Some(true)) => note,
        _ => format!("{} · {}", candidate.interface, tr("No default IPv4 route")),
    };
    let label = StringView::new(text).wrap(true).color(olo_kit::style::c(olo_kit::theme::palette().failure));
    ui.add(div().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(label)).children(doctor).child(button));
    if let Some(tab) = pending {
        ui.note(olo_kit::tr!("Apply or revert your changes in {} first.", tr(tab)));
    } else if !busy {
        match notice {
            Some(RepairNotice::Submitted) => {}
            Some(RepairNotice::Blocked) => ui.problem_note("NetworkManager didn’t allow the repair."),
            Some(RepairNotice::Failed) => ui.problem_note("Ethernet couldn’t be repaired."),
            None => ui.note("Olo can retry automatically while this connection is active."),
        }
    }
}

pub fn ui(ui: &mut Ui, st: &mut State, status: &Status, extra: &Extra, busy: bool) {
    let wired: Vec<Device> = status.devices.iter().filter(|d| d.kind == Kind::Ethernet).cloned().collect();
    if wired.is_empty() {
        st.eth.leave(ui.cx);
        ui.add(olo_kit::widgets::EmptyState::new("No Ethernet adapter").icon("network-prefs").detail("Plug in a USB or Thunderbolt adapter to see its settings."));
        return;
    }
    let link = st.link;
    let e = &mut st.eth;
    let index = wired.iter().position(|d| Some(&d.path) == e.device.as_ref()).unwrap_or(0);
    e.device = Some(wired[index].path.clone());
    let mut header = div().flex().flex_col().gap(px(m::STACK));
    if wired.len() > 1 {
        let names: Vec<SharedString> = wired.iter().map(|d| SharedString::from(d.interface.clone())).collect();
        let paths: Vec<_> = wired.iter().map(|d| d.path.clone()).collect();
        let pick = ui.on_view(move |v, i: &usize, cx| {
            if let Some(st) = state_of(v) {
                st.eth.device = paths.get(*i).cloned();
            }
            cx.notify();
        });
        let can_leave = !e.edited_fields(ui.cx) || e.loaded.as_ref().is_some_and(|(target, _)| target.identity.is_some());
        header = header.child(MenuField::new("ethernet-adapter", names, index).label("Adapter:").divider(DIVIDER).enabled(!busy && can_leave).on_change(pick));
    }
    let d = wired[index].clone();
    let path = d.path.clone();
    let action = if d.connected() || matches!(d.state, 40..=90) {
        Button::new("Disconnect").enabled(!busy).on_click(move |_, _| {
            let _ = link.tx.send(Request::Disconnect(path.clone()));
        })
    } else {
        Button::new("Connect").enabled(!busy && d.state != 20).on_click(move |_, _| {
            let _ = link.tx.send(Request::Connect(path.clone()));
        })
    };
    let portal = status.portal.as_ref().filter(|p| p.device == d.path);
    ui.add(header.child(super::labelled(
        DIVIDER,
        "Status:",
        div().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w(px(0.0)).child(StringView::new(state_text(&d, portal.is_some())).wrap(true))).child(action),
    )));
    let repair = extra.candidate(&d);
    let router = repair.map(|c| c.router().to_string()).or_else(|| d.gateway.clone());

    // The connection's IPv4 settings.
    let (profile, saved) = extra.ipv4.iter().find(|(p, ..)| *p == d.path).map(|(_, p, v)| (p.clone(), v.as_ref())).unwrap_or((None, None));
    let identity = profile.as_deref().and_then(|p| nm::observed::WiredProfile::find(&status.health.devices, &d.path, p));
    let target = Target { owner: status.owner.clone(), path: d.path.clone(), profile, identity };
    if let Some(saved) = saved {
        e.show(target.clone(), saved, &d, router.as_deref(), ui.cx);
    } else if e.loaded.as_ref().is_some_and(|(was, _)| was.path != target.path || was.owner != target.owner || target.profile.is_some() && *was != target) {
        e.leave(ui.cx);
    }
    let loaded = e.loaded.as_ref().filter(|(current, _)| *current == target).map(|(_, value)| value);
    let conflict = saved.zip(loaded).is_some_and(|(now, was)| now != was);
    let editable = saved.is_some() && target.profile.is_some() && target.owner.is_some() && !conflict;
    let manual = e.manual;
    for (f, example) in [(&e.address, ADDRESS_EXAMPLE), (&e.gateway, ROUTER_EXAMPLE)] {
        f.update(ui.cx, |f, cx| {
            f.set_hint(if manual { example } else { "" }, cx);
            f.set_enabled(manual && editable, cx);
        });
    }
    for f in [&e.dns, &e.mtu] {
        if f.read(ui.cx).enabled() != editable {
            f.update(ui.cx, |f, cx| f.set_enabled(editable, cx));
        }
    }
    let edited = e.edited(ui.cx);
    let valid = edited.as_ref().map_err(String::clone).and_then(|a| {
        a.validate().map_err(|problem| match problem {
            AddressingError::Mtu(mtu) => olo_kit::tr!("An MTU of {} is outside the range of 576 to 65535 bytes.", mtu),
            AddressingError::Ipv6Mtu => olo_kit::words::tr("IPv6 needs an MTU of at least 1280 bytes.").to_owned(),
            AddressingError::Address("") => olo_kit::words::tr("Enter an IPv4 address, for example 192.168.1.20/24.").to_owned(),
            AddressingError::Address(_) => {
                // The entry as typed, without the default /24 added by edited().
                let address = e.address.read(ui.cx);
                olo_kit::tr!("“{}” isn’t a valid IPv4 address. Use the format 192.168.1.20/24.", address.text().trim())
            }
            AddressingError::Router(router) => olo_kit::tr!("“{}” isn’t an IPv4 address for the router.", router),
            AddressingError::Dns(server) => olo_kit::tr!("“{}” isn’t an IPv4 address.", server),
        })
    });
    let changed = loaded.is_some_and(|was| edited.as_ref().ok() != Some(was));
    let visible = loaded.is_some();
    let problem = status.health.problem(&d.path);
    if let Some(p) = portal {
        ui.add(super::labelled(DIVIDER, "", super::portal_line(p)));
    } else if let Some(candidate) = repair {
        repair_row(ui, st, status, extra, busy, candidate, problem.map(|p| (p, super::explanation(p))));
    } else if let Some(p) = problem {
        super::problem_row(ui, link, p);
    } else if no_router(&d, status, extra) {
        ui.note("No IPv4 router");
    }
    let e = &st.eth;
    let (address, gateway, dns, mtu, ipv6) = (&e.address, &e.gateway, &e.dns, &e.mtu, e.ipv6);
    ui.bbox("TCP/IP", |ui| {
        let retry = saved.is_none().then(|| {
            Button::new("Try Again").enabled(!busy).on_click(move |_, _| {
                let _ = link.tx.send(Request::Refresh);
            })
        });
        if !visible {
            ui.problem_note("NetworkManager couldn’t read this connection’s settings.");
            ui.add(div().flex().flex_row().justify_end().children(retry));
            return;
        }
        let how: Vec<SharedString> = ["Using DHCP", "Manually"].into_iter().map(SharedString::from).collect();
        let choose = ui.on_view(|v, i: &usize, cx| {
            if let Some(st) = state_of(v) {
                st.eth.manual = *i == 1;
            }
            cx.notify();
        });
        ui.add(MenuField::new("ethernet-ipv4", how, usize::from(manual)).label("Configure IPv4:").divider(DIVIDER).enabled(editable).on_change(choose));
        ui.add(TextControl::new(ui.cx, address).label("IP address:").divider(DIVIDER));
        let router_label = if repair.is_some() && !manual { "DHCP router:" } else { "Router:" };
        ui.add(TextControl::new(ui.cx, gateway).label(router_label).divider(DIVIDER));
        ui.add(TextControl::new(ui.cx, dns).label("DNS servers:").divider(DIVIDER));
        let choices = ipv6_choices(ipv6);
        let names: Vec<SharedString> = choices.iter().map(|(_, n)| SharedString::from(*n)).collect();
        let at = choices.iter().position(|(c, _)| *c == ipv6).unwrap_or(0);
        let pick6 = ui.on_view(move |v, i: &usize, cx| {
            if let (Some(st), Some((c, _))) = (state_of(v), choices.get(*i)) {
                st.eth.ipv6 = *c;
            }
            cx.notify();
        });
        ui.add(MenuField::new("ethernet-ipv6", names, at).label("Configure IPv6:").divider(DIVIDER).enabled(editable).on_change(pick6));
        ui.add(TextControl::new(ui.cx, mtu).label("MTU:").divider(DIVIDER));
        if saved.is_none() {
            ui.problem_note("NetworkManager couldn’t read this connection’s settings.");
        } else if conflict {
            ui.problem_note("These settings changed elsewhere. Choose Revert to load them.");
        } else if target.profile.is_none() {
            ui.note("Connect it once to have settings of its own.");
        } else {
            ui.note("Leave the DNS servers empty to use the network’s. DNS servers set for every link (the DNS tab) take the place of these.");
            if let (true, Err(why)) = (changed, &valid) {
                ui.problem_note(why.clone());
            }
        }
        let revert_target = target.clone();
        let revert = ui.on_click_view(move |v, cx| {
            if let Some(st) = state_of(v)
                && revert_target.current(st, &st.link.shared.lock().unwrap()).is_some()
            {
                st.eth.loaded = None;
                cx.notify();
            }
        });
        let can_apply = editable && changed && valid.is_ok() && !busy;
        let before = saved.cloned();
        let apply = ui.on_click_view(move |v, cx| {
            let Some(st) = state_of(v) else { return };
            let (Some(profile), Some(owner), Some(before)) = (&target.profile, &target.owner, &before) else { return };
            let mut shared = st.link.shared.lock().unwrap();
            if !can_apply || target.current(st, &shared) != Some(before) || st.eth.loaded.as_ref().is_none_or(|(_, was)| was != before) {
                return;
            }
            let Ok(ipv4) = st.eth.edited(cx) else { return };
            if ipv4.check().is_ok() && &ipv4 != before {
                let request =
                    Request::Addressing { device: target.path.clone(), profile: profile.clone(), owner: owner.clone(), identity: target.identity.clone(), before: Box::new(before.clone()), ipv4 };
                shared.busy = st.link.tx.send(request).is_ok();
                drop(shared);
                cx.notify();
            }
        });
        ui.add(
            div()
                .flex()
                .flex_row()
                .gap(px(m::SPACING))
                .child(div().flex_1())
                .children(retry)
                .child(Button::new("Revert").enabled(saved.is_some() && changed && !busy).on_click(revert))
                .child(Button::new("Apply").default(can_apply).enabled(can_apply).on_click(apply))
                .into_element(),
        );
    });
    let none = "—".to_owned();
    let traffic = extra
        .traffic
        .iter()
        .find(|(interface, _)| interface == &d.interface)
        .map(|&(_, (r, s))| olo_kit::tr!("{} received, {} sent", olo_kit::files::format_size(r), olo_kit::files::format_size(s)))
        .unwrap_or_else(|| none.clone());
    let divider = DIVIDER.max(crate::form::divider_for(&["Hardware address:", "Interface:", "Traffic:"]));
    super::rows(ui, divider, &[("Hardware address:", if d.hw_address.is_empty() { none.clone() } else { d.hw_address.clone() }), ("Interface:", d.interface.clone()), ("Traffic:", traffic)]);
}
