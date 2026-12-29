//! Network ▸ Service Order, as a Mac's Set Service Order: the kinds of
//! link in the order traffic prefers them (Ethernet, then Wi-Fi, unless
//! changed), the one in use checked. Applied as each kind's route metric
//! by default in NetworkManager's configuration (`olo_system::netconf`,
//! written as root), so a network joined later, by anything, falls in
//! line; links connected take it at once, without disconnecting.

use olo_kit::{
    Cx, IntoElement, ParentElement as _, Styled as _, div, metrics as m, px,
    widgets::{Button, Column, ColumnListView, ListModel},
};
use olo_system::{
    netconf::{NetConf, Service},
    network::Status,
};

use super::{Extra, Request, State, check, state_of};
use crate::{PanelView, form::Ui};

pub struct Edit {
    /// The order as moved here, not yet applied.
    pub(super) pending: Option<Vec<Service>>,
    list: ListModel,
}

impl Edit {
    pub fn new(_cx: &mut Cx<PanelView>) -> Edit {
        Edit { pending: None, list: ListModel::new(false) }
    }
}

/// A working IPv6 route can coexist with a missing IPv4 route.
fn service_state(service: Service, status: &Status, extra: &Extra, in_use: bool) -> &'static str {
    let mut devices = status.devices.iter().filter(|d| d.kind == service.kind()).peekable();
    if devices.peek().is_none() {
        return "No adapter";
    }
    let mut connected = false;
    let mut addressed = false;
    let mut missing = false;
    for d in devices.filter(|d| d.connected()) {
        if d.gateway.is_some() {
            return if in_use { "In use" } else { "Connected" };
        }
        connected = true;
        addressed |= !d.addresses.is_empty();
        missing |= extra.candidate(d).is_some();
    }
    if missing {
        "No default IPv4 route"
    } else if in_use {
        "In use"
    } else if !connected {
        "Not connected"
    } else if extra.repairs.is_some() && addressed {
        "No IPv4 router"
    } else {
        "Connected"
    }
}

pub fn ui(ui: &mut Ui, st: &mut State, status: &Status, extra: &Extra, busy: bool) {
    let applied = extra.conf.order.clone();
    let order = st.order.pending.clone().unwrap_or_else(|| applied.clone());
    let primary = super::primary(status);
    ui.note("Move services into the order you prefer. The check mark shows the one in use.");
    let rows = order.clone();
    let states: Vec<_> = order.iter().map(|s| service_state(*s, status, extra, Some(s.kind()) == primary)).collect();
    let columns = vec![Column::new("", 22.0), Column::new("Service", 164.0).no_sort().fits_title(), Column::new("Status", 224.0)];
    let list = ColumnListView::new(ui.cx, "service-order", &st.order.list, columns, rows.len(), move |_: &PanelView, cell, g| {
        let s = rows[cell.row];
        match cell.column {
            0 if Some(s.kind()) == primary => {
                check(g, cell.bounds, cell.text_color);
                if states[cell.row] != "In use" {
                    cell.say(olo_kit::words::tr("In use"));
                }
            }
            1 => cell.text(g, olo_kit::words::tr(s.name())),
            2 => cell.text(g, olo_kit::words::tr(states[cell.row])),
            _ => {}
        }
    })
    .on_select(ui.cx.listener(|_: &mut PanelView, _: &(), cx| cx.notify()));
    ui.add(div().h(px(m::LIST_ROW * 4.0 + 2.0)).child(list));
    let selected = st.order.list.state().single().filter(|&i| i < order.len());
    let moved = |by: isize| -> Option<(Vec<Service>, usize)> {
        let from = selected?;
        let to = from.checked_add_signed(by).filter(|&to| to < order.len())?;
        let mut o = order.clone();
        o.swap(from, to);
        Some((o, to))
    };
    let set = |next: Option<(Vec<Service>, usize)>| {
        ui.on_click_view(move |v, cx| {
            let Some(st) = state_of(v) else { return };
            if let Some((o, to)) = next.clone() {
                st.order.pending = Some(o);
                st.order.list.state_mut().select(to);
            }
            cx.notify();
        })
    };
    let (up, down) = (moved(-1), moved(1));
    let (can_up, can_down) = (up.is_some(), down.is_some());
    let (up, down) = (set(up), set(down));
    let changed = order != applied;
    let default = order == Service::ALL;
    let to_default = ui.on_click_view(|v, cx| {
        if let Some(st) = state_of(v) {
            st.order.pending = Some(Service::ALL.to_vec());
        }
        cx.notify();
    });
    let revert = ui.on_click_view(|v, cx| {
        if let Some(st) = state_of(v) {
            st.order.pending = None;
        }
        cx.notify();
    });
    let dns = extra.conf.dns.clone();
    let pending = order.clone();
    let apply = ui.on_click_view(move |v, cx| {
        let Some(st) = state_of(v) else { return };
        let _ = st.link.tx.send(Request::Conf(NetConf { order: pending.clone(), dns: dns.clone() }));
        st.order.pending = None;
        cx.notify();
    });
    ui.add(
        div()
            .flex()
            .flex_row()
            .gap(px(m::SPACING))
            .child(Button::new("Move Up").enabled(can_up && !busy).on_click(up))
            .child(Button::new("Move Down").enabled(can_down && !busy).on_click(down))
            .child(div().flex_1())
            .child(Button::new("Restore Order").enabled(!default && !busy).on_click(to_default))
            .into_element(),
    );
    ui.note("Applying asks for an administrator's password once while this window is open.");
    if let Some([candidate]) = extra.repairs.as_deref()
        && let Some(device) = status.devices.iter().find(|d| extra.candidate(d) == Some(candidate))
    {
        let pending = super::ethernet::pending_tab(st.eth.unsaved(ui.cx), changed);
        let label = olo_kit::widgets::StringView::new(super::interface_name(device));
        super::ethernet::repair_row(ui, st.link, candidate, extra, busy, pending, label);
    }
    ui.add(div().flex_1());
    ui.add(
        div()
            .flex()
            .flex_row()
            .gap(px(m::SPACING))
            .child(div().flex_1())
            .child(Button::new("Revert").enabled(changed && !busy).on_click(revert))
            .child(Button::new("Apply").default(changed).enabled(changed && !busy).on_click(apply))
            .into_element(),
    );
}
