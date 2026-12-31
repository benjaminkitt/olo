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

use super::{Extra, Request, State, field, state_of};
use crate::{PanelView, form::Ui};

// (On the 4-point grid: whole device pixels at every scale, so a menu's
// text and a field's under it line up at 1.25× too.)
const DIVIDER: f32 = 132.0;
const ADDRESS_EXAMPLE: &str = "192.168.1.20/24";
const ROUTER_EXAMPLE: &str = "192.168.1.1";

#[derive(Clone, PartialEq, Eq)]
struct Target {
    path: String,
    profile: Option<String>,
    identity: Option<nm::observed::WiredProfile>,
}

/// Preserve unfinished entries too, including a partially typed address or MTU.
struct Draft {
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

    pub(super) fn leave(&mut self, cx: &WindowCx) {
        if let Some((target, saved)) = self.loaded.take()
            && let Some(identity) = target.identity
            && self.edited(cx).as_ref().ok() != Some(&saved)
        {
            self.drafts.insert(
                identity,
                Draft {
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

    fn show(&mut self, target: Target, saved: &nm::Addressing, d: &Device, cx: &mut WindowCx) {
        if self.loaded.as_ref().is_some_and(|(was, _)| *was != target) {
            self.leave(cx);
        }
        if self.loaded.as_ref().is_none_or(|(_, was)| was != saved && self.edited(cx).as_ref().ok() == Some(was)) {
            let draft = target.identity.as_ref().and_then(|id| self.drafts.remove(id)).unwrap_or_else(|| Draft {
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
        }
        self.loaded = Some((target, saved.clone()));
        // The disabled fields follow the lease, even if the saved profile did not change.
        if !self.manual {
            for (field, value) in [(&self.address, d.addresses.first()), (&self.gateway, d.gateway.as_ref())] {
                let value = value.map(String::as_str).unwrap_or_default();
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
        header = header.child(MenuField::new("ethernet-adapter", names, index).label("Adapter:").divider(DIVIDER).on_change(pick));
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
    if let Some(p) = portal {
        ui.add(super::labelled(DIVIDER, "", super::portal_line(p)));
    } else if let Some(problem) = status.health.problem(&d.path) {
        super::problem_row(ui, link, problem);
    }

    // The connection's IPv4 settings.
    let (profile, saved) = extra.ipv4.iter().find(|(p, ..)| *p == d.path).map(|(_, p, v)| (p.clone(), v.clone())).unwrap_or((None, nm::Addressing::default()));
    let identity = profile.as_deref().and_then(|p| nm::observed::WiredProfile::find(&status.health.devices, &d.path, p));
    let target = Target { path: d.path.clone(), profile: profile.clone(), identity };
    e.show(target.clone(), &saved, &d, ui.cx);
    let manual = e.manual;
    for (f, example) in [(&e.address, ADDRESS_EXAMPLE), (&e.gateway, ROUTER_EXAMPLE)] {
        if f.read(ui.cx).enabled() != manual {
            f.update(ui.cx, |f, cx| {
                f.set_hint(if manual { example } else { "" }, cx);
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
    let changed = (profile.is_some() && edited.as_ref().is_ok_and(|a| *a != saved)) || edited.is_err();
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
        ui.add(TextControl::new(ui.cx, gateway).label("Router:").divider(DIVIDER));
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
        let (profile, device) = (profile.clone(), d.path.clone());
        let apply = ui.on_click_view(move |v, cx| {
            let Some(st) = state_of(v) else { return };
            if st.eth.loaded.as_ref().is_some_and(|(current, _)| *current == target)
                && let (Some(profile), Ok(ipv4)) = (profile.clone(), st.eth.edited(cx))
                && ipv4.check().is_ok()
            {
                let _ = st.link.tx.send(Request::Addressing { device: device.clone(), profile, identity: target.identity.clone(), ipv4 });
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
                .child(Button::new("Apply").default(changed).enabled(changed && valid.is_ok() && !busy).on_click(apply))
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
    super::rows(ui, DIVIDER, &[("Hardware address:", if d.hw_address.is_empty() { none.clone() } else { d.hw_address.clone() }), ("Interface:", d.interface.clone()), ("Traffic:", traffic)]);
}
