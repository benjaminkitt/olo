//! Network ▸ VPN: the VPNs saved (WireGuard, and NetworkManager's VPN
//! plugins': OpenVPN, IPsec…), each Connected or not, brought up and
//! down; a WireGuard configuration (`wg-quick`'s `.conf`) imported
//! natively (`nm::import_wireguard`), and a VPN removed.

use olo_kit::{
    Cx, IntoElement, ParentElement as _, Styled as _, div,
    file_panel::{self, FilePanel, PanelResult},
    metrics as m, px,
    widgets::{Button, Column, ColumnListView, EmptyState, ListModel},
};

use super::{Extra, Request, State, check, state_of};
use crate::{PanelView, form::Ui};

pub struct Edit {
    list: ListModel,
    /// The VPN chosen (its saved connection; the list reorders).
    selected: Option<String>,
}

impl Edit {
    pub fn new(_cx: &mut Cx<PanelView>) -> Edit {
        Edit { list: ListModel::new(false), selected: None }
    }
}

pub fn ui(ui: &mut Ui, st: &mut State, extra: &Extra, busy: bool) {
    let vpns = &extra.vpns;
    let at = st.vpn.selected.as_ref().and_then(|p| vpns.iter().position(|v| v.profile == *p));
    {
        let mut l = st.vpn.list.state_mut();
        l.selected.clear();
        if let Some(i) = at {
            l.select(i);
        }
    }
    let list = if vpns.is_empty() {
        EmptyState::new("No VPNs").icon("network-prefs").detail("Import a WireGuard configuration or add a VPN with your provider’s app.").into_element()
    } else {
        let rows = vpns.clone();
        let columns = vec![Column::new("", 22.0), Column::new("Name", 186.0), Column::new("Kind", 100.0), Column::new("Status", 140.0)];
        let profiles: Vec<String> = vpns.iter().map(|v| v.profile.clone()).collect();
        let model = st.vpn.list.clone();
        let pick = ui.on_view(move |v, _: &(), cx| {
            let row = model.state().single();
            if let Some(st) = state_of(v) {
                st.vpn.selected = row.and_then(|i| profiles.get(i).cloned());
            }
            cx.notify();
        });
        ColumnListView::new(ui.cx, "vpns", &st.vpn.list, columns, rows.len(), move |_: &PanelView, cell, g| {
            let v = &rows[cell.row];
            match cell.column {
                0 if v.state == 2 => check(g, cell.bounds, cell.text_color),
                1 => cell.text(g, v.name.clone()),
                2 => cell.text(g, v.kind.clone()),
                3 => cell.text(g, olo_kit::words::tr(v.state_text())),
                _ => {}
            }
        })
        .on_select(move |_window, cx| pick(&(), cx))
        .into_element()
    };
    ui.add(div().flex_1().min_h(px(m::LIST_ROW * 6.0 + 2.0)).child(list));
    let chosen = at.and_then(|i| vpns.get(i)).cloned();
    let link = st.link;
    let toggle = chosen.clone().map(|v| {
        let label = if v.active.is_some() { "Disconnect" } else { "Connect" };
        Button::new(label).default(true).enabled(!busy).on_click(move |_, _| {
            let _ = link.tx.send(match &v.active {
                Some(a) => Request::Deactivate(a.clone()),
                None => Request::VpnUp(v.profile.clone()),
            });
        })
    });
    // (Asked first: its keys go with it.)
    let remove = chosen.clone().map(|v| {
        Button::new("Remove").enabled(!busy && v.active.is_none()).on_click(move |_, cx| {
            let profile = v.profile.clone();
            let message = olo_kit::tr!("Remove the VPN “{}”? Its settings and keys go with it.", v.name);
            olo_kit::widgets::open_alert(cx, "Network", "warning", &message, &["Cancel", "Remove"], move |choice, _| {
                if *choice == Some(1) {
                    let _ = link.tx.send(Request::Delete(profile.clone()));
                }
            });
        })
    });
    let import = ui.on_click_view(move |_, _cx| {
        let dir = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        file_panel::show("Import a WireGuard Configuration", FilePanel::open(dir).types(&["conf"]), move |a| {
            if let PanelResult::Chosen(path) = a.result {
                let _ = link.tx.send(Request::ImportWireguard(path));
            }
        });
    });
    let mut row = div().flex().flex_row().gap(px(m::SPACING)).child(Button::new("Import WireGuard…").enabled(!busy).on_click(import)).child(div().flex_1());
    if let Some(r) = remove {
        row = row.child(r);
    }
    if let Some(t) = toggle {
        row = row.child(t);
    }
    ui.add(row.into_element());
    ui.note("Olo keeps the WireGuard keys and uses only the VPN’s DNS while connected.");
}
