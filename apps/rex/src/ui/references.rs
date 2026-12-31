//! Each popup owns the exact panes it offered. The clipboard is unchanged
//! if the connection or the chosen pane disappears before selection.

use super::*;
use crate::hub::PaneReference;
use olo_rex_client::{SessionView, WindowView};

#[cfg(test)]
mod tests;

type Choice = (String, PaneReference);

#[derive(Default)]
pub(super) struct ReferenceMenu {
    tabs: Vec<(String, Vec<Choice>)>,
}

impl ReferenceMenu {
    pub(super) fn session(st: &HubState, host: &str, session: &SessionView) -> Self {
        let names = crate::hub::session_tab_names(st, host, session);
        let tabs = session
            .windows
            .iter()
            .zip(names)
            .filter_map(|(window, name)| {
                let panes = choices(st, host, &session.session_id, window);
                (!panes.is_empty()).then_some((name, panes))
            })
            .collect();
        Self { tabs }
    }

    pub(super) fn tab(st: &HubState, host: &str, session: &str, window: &WindowView) -> Self {
        let panes = choices(st, host, session, window);
        if panes.is_empty() { Self::default() } else { Self { tabs: vec![(String::new(), panes)] } }
    }

    /// Most Activity rows identify a pane directly, even when its tab
    /// has other panes. Only an agent-created tab stands for a whole tab.
    pub(super) fn activity(hub: &RexHub, key: &BlockKey, title: &str, tab: Option<&str>) -> Self {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = tab {
            let window = st
                .hosts
                .get(&key.host_key)
                .and_then(|host| host.sessions.get(&key.session_id))
                .and_then(|view| view.windows.iter().find(|w| w.window_id == id && w.find_block(&key.block_id).is_some()));
            return window.map_or_else(Self::default, |w| Self::tab(&st, &key.host_key, &key.session_id, w));
        }
        let Some(target) = st.pane_reference(key, title) else { return Self::default() };
        Self { tabs: vec![(String::new(), vec![(title.into(), target)])] }
    }

    pub(super) fn add_to(&self, menu: Menu) -> Menu {
        self.add_as(menu, "pane.copy_ref")
    }

    pub(super) fn add_as(&self, menu: Menu, direct: impl Into<olo_kit::SharedString>) -> Menu {
        let mut copy = Menu::new("Copy Reference");
        let command = |tab, pane| format!("pane.copy_ref#{tab}:{pane}");
        let add_panes = |menu: Menu, tab: usize, panes: &[Choice]| labels(panes).into_iter().enumerate().fold(menu, |m, (i, title)| m.item(title, command(tab, i)));
        match self.tabs.as_slice() {
            [] => return menu.item("Copy Reference", direct).enabled(false),
            [(_, panes)] if panes.len() == 1 => return menu.item("Copy Reference", direct),
            [(_, panes)] => copy = add_panes(copy, 0, panes),
            tabs => {
                for (tab, (title, (_, panes))) in labels(tabs).into_iter().zip(tabs).enumerate() {
                    copy = if panes.len() == 1 { copy.item(title, command(tab, 0)) } else { copy.submenu(add_panes(Menu::new(title), tab, panes)) };
                }
            }
        }
        menu.submenu(copy)
    }

    pub(super) fn choose(&self, win_id: WinId, command: &str) -> bool {
        let choice = match command {
            "pane.copy_ref" | "row.copy_ref" | "sub.copy_ref" => match self.tabs.as_slice() {
                [(_, panes)] if panes.len() == 1 => panes.first(),
                _ => None,
            },
            _ => {
                let Some((tab, pane)) = command.strip_prefix("pane.copy_ref#").and_then(|id| id.split_once(':')) else { return false };
                tab.parse::<usize>().ok().and_then(|i| self.tabs.get(i)).and_then(|(_, panes)| panes.get(pane.parse::<usize>().ok()?))
            }
        };
        copy_pane_reference(win_id, choice.map(|(_, target)| target));
        true
    }
}

/// Walk the saved splits in the order Rex lays them out. Zoom and
/// minimization affect the visible surfaces, never this inventory.
fn pane_ids(layer: &olo_rex_client::LayerView) -> Vec<&str> {
    fn visit<'a>(node: &'a LayoutNode, ids: &mut Vec<&'a str>) {
        if let Some(split) = &node.split {
            visit(&split.before, ids);
            visit(&split.after, ids);
        } else if let Some(id) = node.block_id.as_deref() {
            ids.push(id);
        }
    }
    let mut ids = Vec::new();
    if let Some(layout) = &layer.layout {
        visit(layout, &mut ids);
    } else {
        ids.extend(layer.blocks.iter().map(|b| b.block_id.as_str()));
    }
    ids
}

fn choices(st: &HubState, host: &str, session: &str, tab: &WindowView) -> Vec<Choice> {
    let local = st.hosts.get(host).filter(|h| h.is_local).and_then(|_| crate::hub::local_home());
    let mut panes = Vec::new();
    for layer in &tab.layers {
        for id in pane_ids(layer) {
            let Some(info) = crate::workspace::block(layer, id) else { continue };
            let key = BlockKey { host_key: host.into(), session_id: session.into(), block_id: id.into() };
            let title = match st.blocks.get(&key) {
                Some(block) => block.lock().unwrap_or_else(|e| e.into_inner()).heading(local.as_deref()).0,
                None => crate::hub::pane_title("", &info.label, None, ""),
            };
            if let Some(target) = st.pane_reference(&key, &title) {
                panes.push((title, target));
            }
        }
    }
    panes
}

/// Long titles must leave room for the next menu. Number any that still
/// read alike after shortening, keeping literal titles such as “Shell · 1”.
fn labels<T>(items: &[(String, T)]) -> Vec<String> {
    let mut labels: Vec<String> = items
        .iter()
        .map(|(name, _)| {
            let title = name.trim().replace(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'), " ");
            let (shown, _) = style::fit_name_width(&title, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), 320.);
            olo_kit::words::ellipsis(shown).to_string()
        })
        .collect();
    for (i, title) in numbered(labels.iter().map(String::as_str).enumerate()) {
        labels[i] = title;
    }
    labels
}

/// Activity lists panes in creation order. Assign the same numbers as
/// the tab menu without moving rows or their children. Do this before
/// filtering so a search never renumbers the remaining panes.
pub(super) fn number_activity(tab: &WindowView, rows: &mut [ActivityRow]) {
    if rows.len() < 2 || (rows.len() == 2 && rows[0].title != rows[1].title) {
        return;
    }
    let index: HashMap<_, _> = rows.iter().enumerate().map(|(i, row)| (row.bk.block_id.as_str(), i)).collect();
    let titles = tab.layers.iter().flat_map(pane_ids).filter_map(|id| {
        let &i = index.get(id)?;
        Some((i, rows[i].title.as_str()))
    });
    for (i, title) in numbered(titles) {
        let row = &mut rows[i];
        row.original_title = Some(std::mem::replace(&mut row.title, title));
    }
}

fn numbered<'a>(titles: impl Iterator<Item = (usize, &'a str)> + Clone) -> Vec<(usize, String)> {
    let mut used = HashSet::new();
    let mut repeated = HashMap::new();
    for (_, name) in titles.clone() {
        if !used.insert(name) {
            repeated.insert(name, 0);
        }
    }
    let mut changes = Vec::new();
    if !repeated.is_empty() {
        for (i, name) in titles {
            if let Some(number) = repeated.get_mut(name) {
                loop {
                    *number += 1;
                    let unique = format!("{name} · {number}");
                    if !used.contains(unique.as_str()) {
                        changes.push((i, unique));
                        break;
                    }
                }
            }
        }
    }
    changes
}

pub(super) fn copy_pane_reference(win_id: WinId, chosen: Option<&PaneReference>) {
    let feedback = Feedback::start(win_id);
    let failed = move |reason| {
        let title = olo_kit::words::tr("Couldn’t copy a reference.");
        let detail = olo_kit::words::tr(reason);
        if wins().map.get(&win_id).is_some_and(|w| matches!(w.role, WinRole::Activity(_))) {
            feedback.say(&format!("{title} {detail}"));
        } else {
            feedback.problem(title, detail);
        }
    };
    let Some(text) = chosen.and_then(|target| the_hub().resolve_reference(target)) else {
        return failed("That pane or its connection changed.");
    };
    crate::hub::copy_terminal_text(text, move |accepted| {
        if !accepted {
            failed("The display did not accept the copy.");
        }
    });
}
