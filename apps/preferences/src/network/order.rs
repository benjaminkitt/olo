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

/// A connected service can be local only. Neither a gateway nor its
/// position in this list tells us which service is in use.
fn service_state(s: Service, status: &Status, extra: &Extra) -> &'static str {
    use olo_kit::words::tr;
    if let Some(p) = service_problem(s, status) {
        if p.issue == super::Issue::MissingRoute
            && let Some(local) = &p.local
            && status.health.device(&local.path).is_some_and(|d| d.v6.default == Some(true))
        {
            return tr("No default IPv4 route");
        }
        return super::issue_name(p.issue);
    }
    let mut present = false;
    let mut local = false;
    let mut missing = false;
    for d in status.devices.iter().filter(|d| d.kind == s.kind()) {
        present = true;
        if !d.connected() {
            continue;
        }
        if extra.candidate(d).is_some() {
            missing = true;
        } else if super::ethernet::no_router(d, status, extra) {
            local = true;
        } else {
            return tr("Connected");
        }
    }
    if missing {
        tr("No default IPv4 route")
    } else if local {
        tr("No IPv4 router")
    } else if present {
        tr("Not connected")
    } else {
        tr("No adapter")
    }
}

fn service_problem(s: Service, status: &Status) -> Option<&super::Problem> {
    let p = status.health.service_problem(s.kind())?;
    let path = &p.local.as_ref()?.path;
    (!status.portal.as_ref().is_some_and(|portal| &portal.device == path)).then_some(p)
}

pub fn ui(ui: &mut Ui, st: &mut State, status: &Status, extra: &Extra, busy: bool) {
    let applied = extra.conf.order.clone();
    let order = st.order.pending.clone().unwrap_or_else(|| applied.clone());
    // A missing IPv4 route can coexist with a working IPv6 route.
    let in_use = super::primary(status);
    ui.note("Olo prefers services in the order shown. The checkmark shows which service is in use.");
    let rows = order.clone();
    let states: Vec<_> = order.iter().map(|s| service_state(*s, status, extra)).collect();
    let columns = vec![Column::new("", 22.0), Column::new("Service", 164.0).no_sort().fits_title(), Column::new("Status", 224.0)];
    let list = ColumnListView::new(ui.cx, "service-order", &st.order.list, columns, rows.len(), move |_: &PanelView, cell, g| {
        let s = rows[cell.row];
        match cell.column {
            0 if Some(s.kind()) == in_use => {
                check(g, cell.bounds, cell.text_color);
                cell.say(olo_kit::words::tr("In use"));
            }
            1 => cell.text(g, olo_kit::words::tr(s.name())),
            2 => cell.text(g, states[cell.row]),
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
    ui.note("Applying asks for an administrator’s password once while this window is open.");
    // Only a single unambiguous adapter can be repaired from this list.
    let repair = match extra.repairs.as_deref() {
        Some([c]) if status.devices.iter().any(|d| extra.candidate(d) == Some(c)) => Some(c),
        _ => None,
    };
    let mut report = None;
    if let Some(problem) = applied.iter().find_map(|&s| service_problem(s, status)) {
        use olo_kit::words::tr;
        let note = if status.portal.is_none()
            && applied == status.health.order
            && let Some(active) = status.health.using_instead(problem)
            && in_use == Some(active.kind())
            && let (Some(preferred), Some(local)) = (applied.first(), &problem.local)
        {
            let link = olo_kit::tr!("{} ({})", tr(preferred.name()), local.interface);
            olo_kit::tr!("Olo is using {}. {} has no default route.", tr(active.name()), link)
        } else {
            super::explanation(problem)
        };
        if repair.is_some_and(|c| problem.local.as_ref().is_some_and(|local| local.path == c.device)) {
            report = Some((problem, note));
        } else {
            super::problem_note(ui, st.link, problem, note);
        }
    }
    if let Some(candidate) = repair {
        super::ethernet::repair_row(ui, st, status, extra, busy, candidate, report);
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
