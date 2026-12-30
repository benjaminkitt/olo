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

use super::{Candidate, Extra, Link, RepairNotice, Request, State, field, state_of};
use crate::{PanelView, form::Ui};

// (On the 4-point grid: whole device pixels at every scale, so a menu's
// text and a field's under it line up at 1.25× too.)
const DIVIDER: f32 = 132.0;
const ADDRESS_HINT: &str = "192.168.1.20/24";
const ROUTER_HINT: &str = "192.168.1.1";

pub struct Edit {
    device: Option<String>,
    manual: bool,
    address: Child<TextField>,
    gateway: Child<TextField>,
    dns: Child<TextField>,
    ipv6: nm::Ipv6,
    mtu: Child<TextField>,
    /// What the fields were filled from (the link, its connection's
    /// settings): filled again as that changes, not as it's typed in.
    loaded: Option<(String, nm::Addressing)>,
}

impl Edit {
    pub fn new(cx: &mut Cx<PanelView>) -> Edit {
        Edit {
            device: None,
            manual: false,
            address: field(cx, ADDRESS_HINT),
            gateway: field(cx, ROUTER_HINT),
            dns: field(cx, "From the network"),
            ipv6: nm::Ipv6::Auto,
            mtu: field(cx, "Automatic"),
            loaded: None,
        }
    }

    pub(super) fn unsaved(&self, cx: &WindowCx) -> bool {
        self.loaded.as_ref().is_some_and(|(_, saved)| !self.edited(cx).is_ok_and(|now| now == *saved))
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

pub(super) fn pending_tab(ethernet: bool, order: bool) -> Option<&'static str> {
    if ethernet {
        Some("Ethernet")
    } else if order {
        Some("Service Order")
    } else {
        None
    }
}

/// The request names this lease, even if another adapter connects before
/// the worker receives it. Repair never applies the person's draft settings.
pub(super) fn repair_row(ui: &mut Ui, link: &'static Link, candidate: &Candidate, extra: &Extra, busy: bool, pending: Option<&'static str>, label: StringView) {
    let target = candidate.clone();
    let repair = ui.on_click_view(move |v, cx| {
        let Some(st) = state_of(v) else { return };
        if st.eth.unsaved(cx) {
            return;
        }
        let mut shared = link.shared.lock().unwrap();
        if shared.busy || st.order.pending.as_ref().is_some_and(|order| *order != shared.extra.conf.order) || !shared.extra.repairs.as_ref().is_some_and(|r| r.contains(&target)) {
            return;
        }
        shared.busy = link.tx.send(Request::Repair(Box::new(target.clone()))).is_ok();
        drop(shared);
        cx.notify();
    });
    let button = Button::new("Repair Ethernet").id("repair-ethernet").agent_value(candidate.interface.clone()).enabled(!busy && pending.is_none()).on_click(repair);
    ui.add(div().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(label)).child(button));
    let notice = extra.last_repair.as_ref().filter(|(c, _)| c == candidate).map(|(_, result)| *result);
    if let Some(tab) = pending {
        ui.note(olo_kit::tr!("Apply or revert your changes in {} first.", olo_kit::words::tr(tab)));
    } else if !busy {
        match notice {
            Some(RepairNotice::Submitted) => ui.note("Repair requested. The default IPv4 route is still missing."),
            Some(RepairNotice::Blocked) => ui.problem_note("NetworkManager didn’t allow the repair."),
            Some(RepairNotice::Failed) => ui.problem_note("Ethernet couldn’t be repaired."),
            None => ui.note("Olo can retry automatically while this connection is active."),
        }
    }
}

pub fn ui(ui: &mut Ui, st: &mut State, status: &Status, extra: &Extra, busy: bool) {
    let wired: Vec<Device> = status.devices.iter().filter(|d| d.kind == Kind::Ethernet).cloned().collect();
    if wired.is_empty() {
        ui.add(olo_kit::widgets::EmptyState::new("No Ethernet adapter").icon("network-prefs").detail("Plug in a USB or Thunderbolt adapter to see its settings."));
        return;
    }
    let link = st.link;
    let order_changed = st.order.pending.as_ref().is_some_and(|order| *order != extra.conf.order);
    let e = &mut st.eth;
    // A new adapter can change the list order during a repair.
    let selected = wired.iter().position(|d| Some(&d.path) == e.device.as_ref()).unwrap_or(0);
    let d = &wired[selected];
    e.device = Some(d.path.clone());
    let mut connection = div().flex().flex_col().gap(px(m::STACK));
    if wired.len() > 1 {
        let names: Vec<SharedString> = wired.iter().map(|d| SharedString::from(d.interface.clone())).collect();
        let paths: Vec<_> = wired.iter().map(|d| d.path.clone()).collect();
        let pick = ui.on_view(move |v, i: &usize, cx| {
            if let Some(st) = state_of(v) {
                st.eth.device = paths.get(*i).cloned();
            }
            cx.notify();
        });
        let enabled = !busy && !e.unsaved(ui.cx);
        connection = connection.child(MenuField::new("ethernet-adapter", names, selected).label("Adapter:").divider(DIVIDER).enabled(enabled).on_change(pick));
    }
    let repair = extra.candidate(d);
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
    connection = connection.child(super::labelled(
        DIVIDER,
        "Status:",
        div().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().child(StringView::new(state_text(d, portal.is_some())).wrap(true))).child(action),
    ));
    ui.add(connection);
    if let Some(p) = portal {
        ui.add(super::labelled(DIVIDER, "", super::portal_line(p)));
    }

    // The connection's IPv4 settings.
    let (profile, saved) = extra.ipv4.iter().find(|(p, ..)| *p == d.path).map(|(_, p, v)| (p.clone(), v.clone())).unwrap_or((None, nm::Addressing::default()));
    let key = (d.path.clone(), saved.clone());
    let router = repair.map(|c| c.router().to_string()).or_else(|| d.gateway.clone()).unwrap_or_default();
    if e.loaded.as_ref() != Some(&key) {
        // From DHCP: what it gave, to see (and start from, made one's own).
        let (address, gateway) = if saved.manual { (saved.address.clone(), saved.gateway.clone()) } else { (d.addresses.first().cloned().unwrap_or_default(), router.clone()) };
        let dns = saved.dns.join(", ");
        let mtu = if saved.mtu == 0 { String::new() } else { saved.mtu.to_string() };
        e.manual = saved.manual;
        e.ipv6 = saved.ipv6;
        for (f, text) in [(&e.address, address), (&e.gateway, gateway), (&e.dns, dns), (&e.mtu, mtu)] {
            f.update(ui.cx, |f, cx| f.set_text(text, cx));
        }
        e.loaded = Some(key);
    } else if !e.manual && !saved.manual {
        // A new DHCP lease need not change the saved profile. Refresh only
        // the read-only fields, keeping any DNS and MTU edits in the form.
        for (f, text) in [(&e.address, d.addresses.first().map_or("", String::as_str)), (&e.gateway, router.as_str())] {
            if f.read(ui.cx).text() != text {
                f.update(ui.cx, |f, cx| f.set_text(text.to_owned(), cx));
            }
        }
    }
    let manual = e.manual;
    // A disabled field should never show an example as a DHCP value.
    for (f, hint) in [(&e.address, ADDRESS_HINT), (&e.gateway, ROUTER_HINT)] {
        if f.read(ui.cx).enabled() != manual {
            f.update(ui.cx, |f, cx| {
                f.set_hint(if manual { hint } else { "" }, cx);
                f.set_enabled(manual, cx);
            });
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
    let changed = !edited.as_ref().is_ok_and(|a| *a == saved);
    if let Some(candidate) = repair {
        let problem = if super::primary(status) == Some(Kind::Wifi) { "Ethernet has no default IPv4 route. Wi-Fi is in use." } else { "Ethernet has no default IPv4 route." };
        let label = StringView::new(problem).wrap(true).color(olo_kit::style::c(olo_kit::theme::palette().failure));
        repair_row(ui, link, candidate, extra, busy, pending_tab(changed, order_changed), label);
    } else if d.connected() && d.gateway.is_none() && !d.addresses.is_empty() && extra.repairs.is_some() {
        ui.note("No IPv4 router");
    }
    let (address, gateway, dns, mtu, ipv6) = (&e.address, &e.gateway, &e.dns, &e.mtu, e.ipv6);
    ui.bbox("TCP/IP", |ui| {
        let how: Vec<SharedString> = ["Using DHCP", "Manually"].into_iter().map(SharedString::from).collect();
        let choose = ui.on_view(|v, i: &usize, cx| {
            if let Some(st) = state_of(v) {
                st.eth.manual = *i == 1;
            }
            cx.notify();
        });
        ui.add(MenuField::new("ethernet-ipv4", how, usize::from(manual)).label("Configure IPv4:").divider(DIVIDER).enabled(profile.is_some()).on_change(choose));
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
        ui.add(MenuField::new("ethernet-ipv6", names, at).label("Configure IPv6:").divider(DIVIDER).enabled(profile.is_some()).on_change(pick6));
        ui.add(TextControl::new(ui.cx, mtu).label("MTU:").divider(DIVIDER));
        ui.note(if profile.is_none() {
            "Connect it once to have settings of its own."
        } else {
            "Leave the DNS servers empty to use the network’s. DNS servers set for every link (the DNS tab) take the place of these."
        });
        if let (true, Err(why)) = (changed, &valid) {
            ui.problem_note(why.clone());
        }
        let revert = ui.on_click_view(|v, cx| {
            if let Some(st) = state_of(v) {
                st.eth.loaded = None;
            }
            cx.notify();
        });
        let can_apply = profile.is_some() && changed && valid.is_ok() && !busy;
        let (profile, device) = (profile.clone(), d.path.clone());
        let apply = ui.on_click_view(move |v, cx| {
            let Some(st) = state_of(v) else { return };
            if let (Some(profile), Ok(ipv4)) = (profile.clone(), st.eth.edited(cx))
                && ipv4.check().is_ok()
            {
                let _ = st.link.tx.send(Request::Addressing { device: device.clone(), profile, ipv4 });
            }
            cx.notify();
        });
        ui.add(
            div()
                .flex()
                .flex_row()
                .gap(px(m::SPACING))
                .child(div().flex_1())
                .child(Button::new("Revert").enabled(changed && !busy).on_click(revert))
                .child(Button::new("Apply").default(can_apply).enabled(can_apply).on_click(apply))
                .into_element(),
        );
    });
    let none = "—".to_owned();
    let traffic = extra
        .traffic
        .iter()
        .find(|(name, _)| *name == d.interface)
        .map(|(_, (r, s))| olo_kit::tr!("{} received, {} sent", olo_kit::files::format_size(*r), olo_kit::files::format_size(*s)))
        .unwrap_or_else(|| none.clone());
    super::rows(ui, DIVIDER, &[("Hardware address:", if d.hw_address.is_empty() { none.clone() } else { d.hw_address.clone() }), ("Interface:", d.interface.clone()), ("Traffic:", traffic)]);
}
