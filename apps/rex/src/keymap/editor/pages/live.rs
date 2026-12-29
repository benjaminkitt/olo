//! Workspace names stay in the browser. A group can ask to list local
//! choices but never supplies the selected identifiers or a method.
use super::*;
use serde_json::json;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Session { id: String, tab: Option<String> },
    Mode(String),
}

impl Target {
    pub(super) fn action(&self) -> (&'static str, Value) {
        match self {
            Self::Session { id, tab: Some(tab) } => ("session.select", json!({"session_id": id, "window_id": tab})),
            Self::Session { id, tab: None } => ("session.select", json!({"session_id": id})),
            Self::Mode(name) => ("client.mode.enter", json!({"name": name})),
        }
    }
}

struct Entry {
    title: String,
    detail: String,
    target: Target,
    current: bool,
}

impl Entry {
    fn label(&self) -> &'static str {
        match &self.target {
            Target::Session { tab: Some(_), .. } => "Tab",
            Target::Session { .. } => "Session",
            Target::Mode(_) => "Key Mode",
        }
    }
}

#[derive(Default)]
pub(super) struct Choices {
    rows: Vec<Entry>,
    visible: Vec<usize>,
}

fn includes(pages: &[CommandPage], group: &str) -> bool {
    pages.iter().any(|p| p.groups.iter().any(|g| g == group) || includes(&p.children, group))
}

fn plain(name: &str) -> bool {
    !name.trim().is_empty() && !name.chars().any(char::is_control)
}

impl Choices {
    pub(super) fn snapshot(owner: &CommandTarget, config: &CommandBrowser, page: Option<&CommandPage>) -> Self {
        let mut entries = Self::default();
        let show = |group: &str| page.map_or_else(|| includes(&config.pages, group), |p| p.groups.iter().any(|s| s == group));
        if show("modes") {
            let app = ui::app();
            entries.modes(&app.keymap);
        }
        let (sessions, tabs) = (show("sessions"), show("tabs"));
        if (sessions || tabs)
            && let Some((id, selected, tab)) = owner.palette_location()
            && let Some(control) = owner.connection().filter(|c| !c.is_closed())
        {
            let hub = ui::the_hub();
            let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(host) = state.hosts.get(id).filter(|h| h.control.as_ref().is_some_and(|c| c.same_connection(control))) {
                for summary in &host.session_summaries {
                    let Some(session) = host.sessions.get(&summary.session_id) else { continue };
                    entries.session(session, &summary.label, sessions, tabs, selected, tab);
                }
            }
        }
        entries
    }

    fn modes(&mut self, engine: &KeymapEngine) {
        let mut names: Vec<_> = engine.modes.keys().filter(|name| plain(name)).collect();
        names.sort();
        self.rows.extend(names.into_iter().map(|name| Entry {
            title: name.clone(),
            detail: olo_kit::words::tr("Enter Key Mode").into(),
            current: engine.active_mode_name() == Some(name.as_str()),
            target: Target::Mode(name.clone()),
        }));
    }

    fn session(&mut self, view: &olo_rex_client::SessionView, label: &str, sessions: bool, tabs: bool, selected: Option<&str>, active: Option<&str>) {
        if !plain(&view.session_id) {
            return;
        }
        let title = [label, &view.label, &view.session_id].into_iter().find(|s| plain(s)).unwrap_or(&view.session_id);
        let current = selected == Some(view.session_id.as_str());
        if sessions {
            self.rows.push(Entry { title: title.to_owned(), detail: view.session_id.clone(), target: Target::Session { id: view.session_id.clone(), tab: None }, current });
        }
        if tabs {
            for (index, tab) in view.windows.iter().enumerate() {
                if !plain(&tab.window_id) {
                    continue;
                }
                self.rows.push(Entry {
                    title: if plain(&tab.label) { tab.label.clone() } else { olo_kit::tr!("Tab {}", index + 1) },
                    detail: format!("{title} · {} · {}", view.session_id, tab.window_id),
                    target: Target::Session { id: view.session_id.clone(), tab: Some(tab.window_id.clone()) },
                    current: current && active == Some(tab.window_id.as_str()),
                });
            }
        }
    }

    pub(super) fn search(&mut self, query: &str, root: bool, exact_command: bool) {
        self.visible.clear();
        if exact_command || (root && query.is_empty()) {
            return;
        }
        if query.is_empty() {
            self.visible.extend(0..self.rows.len());
            return;
        }
        let tokens = query.split_whitespace().collect::<Vec<_>>();
        let mut scores = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| {
                let fields = [row.title.as_str(), row.detail.as_str(), row.label()];
                score(&tokens, fields.into_iter()).map(|n| (i, std::cmp::Reverse(n)))
            })
            .collect::<Vec<_>>();
        scores.sort_by_key(|&(_, value)| value);
        self.visible.extend(scores.into_iter().map(|(i, _)| i));
    }

    pub(super) fn count(&self) -> usize {
        self.visible.len()
    }

    pub(super) fn row(&self, index: usize) -> Option<Link<'_>> {
        let item = self.rows.get(*self.visible.get(index)?)?;
        Some(Link { title: &item.title, hint: &item.detail, source: item.label(), current: item.current })
    }

    pub(super) fn target(&self, index: usize) -> Option<&Target> {
        self.rows.get(*self.visible.get(index)?).map(|entry| &entry.target)
    }

    pub(super) fn position(&self, wanted: &Target) -> Option<usize> {
        self.visible.iter().position(|&i| self.rows[i].target == *wanted)
    }

    pub(super) fn current(&self) -> Option<usize> {
        self.visible.iter().position(|&i| self.rows[i].current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_rex_client::{KeymapMode, SessionView, WindowView};

    fn session(id: &str, tab: &str) -> SessionView {
        SessionView { session_id: id.into(), label: "Studio".into(), windows: vec![WindowView { window_id: tab.into(), label: "Build".into(), ..Default::default() }], ..Default::default() }
    }

    #[test]
    fn switching_an_equal_title_uses_both_ids_and_never_falls_back_to_another_session() {
        let mut items = Choices::default();
        for (id, tab) in [("red", "one"), ("blue", "two")] {
            items.session(&session(id, tab), "", true, true, Some("blue"), Some("two"));
        }
        items.search("build studio", true, false);
        assert_eq!(items.count(), 2);
        let selected = items.target(1).unwrap().clone();
        assert_eq!(selected.action(), ("session.select", json!({"session_id":"blue", "window_id":"two"})));
        assert!(items.row(1).unwrap().current);
        items.search("red", false, false);
        assert_eq!(items.position(&selected), None);
        assert_eq!(items.target(0).unwrap().action(), ("session.select", json!({"session_id":"red"})));
    }

    #[test]
    fn names_in_the_mode_list_never_become_command_ids() {
        let mut engine = KeymapEngine::new(&[], &[KeymapMode { name: "session.close".into(), ..Default::default() }], &[]);
        engine.enter_mode("session.close".into(), false);
        let mut items = Choices::default();
        items.modes(&engine);
        items.search("", true, false);
        assert_eq!(items.count(), 0);
        items.search("session.close", true, true);
        assert_eq!(items.count(), 0);
        items.search("", false, false);
        assert_eq!(items.current(), Some(0));
        assert_eq!(items.target(0).unwrap().action(), ("client.mode.enter", json!({"name":"session.close"})));
    }
}
