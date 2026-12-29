//! What arrives for the person in a tab of the window (an item of Activity: a file an agent
//! sent, a pin made, what an agent asks of them), said as a desktop notification: one note for what
//! comes together (within about a second, of one tab of one tree), none while that tab of
//! that tree is in front in the window the person is using, and pressed, the window comes
//! forward showing the tab, the tree and the item.
//!
//! A tab says what arrived with [`ArmadaApp::arrived`], giving what one item alone says
//! and how a note of several is said ([`Many`]); [`Arrivals`] gathers them, and when the
//! second is up shows what is still not in front. A note pressed comes back as
//! [`Msg::Arrival`], which shows its tab and calls the tab's own `select` (Activity's
//! `activity_select`).

use std::collections::HashMap;
use std::time::Duration;

use olo_kit::{Cx, View as _};
use olo_kit_base::notify::{NoteEvent, NoteId, Notifier};

use crate::{ArmadaApp, MainTab, Msg};

/// How long arrivals are gathered into one note.
const TOGETHER: Duration = Duration::from_millis(1200);

/// One thing that arrived: where it is (the host, as the app keys it; its tree; the tab
/// that shows it; its id there), who it is from and what a note of it alone says.
#[derive(Clone, Debug)]
pub struct Arrival {
    pub host: String,
    pub tree_id: String,
    pub tab: MainTab,
    /// Another tab that shows it as it comes, and the agent selected there where it must
    /// be: in front, no note is needed either (an agent's approval with that agent's
    /// terminal shown).
    pub also: Option<(MainTab, Option<String>)>,
    /// Of the Agent tab, the agent whose messages have it: a reply. In front, that agent is.
    pub agent: Option<String>,
    pub item_id: String,
    pub from: String,
    pub title: String,
    pub body: String,
    /// It asks for the person (a Wants You item): with other news of its item in one note
    /// (a pin pinned as it asks), it alone is said.
    pub asks: bool,
}

/// What a note of several says (its title and body), of the arrivals (two or more, of one
/// tab of one tree).
pub type Many = fn(&[Arrival]) -> (String, String);

/// What a note shown takes the person to, pressed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shows {
    pub host: String,
    pub tree_id: String,
    pub tab: MainTab,
    pub agent: Option<String>,
    pub item_id: String,
}

#[derive(Default)]
pub struct Arrivals {
    notifier: Option<Notifier>,
    /// Gathered, by tab and tree, in the order they came, with how several are said.
    waiting: Vec<(Arrival, Many)>,
    gathering: bool,
    shown: HashMap<NoteId, Shows>,
    /// What a test's window would have said, each note's title and body: a test sends no
    /// note to the desktop it runs on.
    #[cfg(test)]
    pub(crate) said: Vec<(String, String)>,
}

impl Arrivals {
    /// Notes still on the screen about `tab` of `tree_id` on `host` (it has come into
    /// view), and of the Agent tab about `agent`: read, and they leave.
    fn seen(&mut self, host: &str, tree_id: &str, tab: MainTab, agent: Option<&str>) {
        let Some(notifier) = &self.notifier else { return };
        self.shown.retain(|id, s| {
            let about = s.host == host && s.tree_id == tree_id && s.tab == tab && s.agent.as_deref() == agent;
            if about {
                notifier.seen(*id);
            }
            !about
        });
    }
}

impl ArmadaApp {
    /// `arrival` happened: said in a note with what else comes within a second, unless its
    /// tab of its tree is in front in the window the person is using then.
    pub(crate) fn arrived(&mut self, arrival: Arrival, many: Many, cx: &mut Cx<Self>) {
        if self.looked_at(&arrival, cx) {
            return;
        }
        self.arrivals.waiting.push((arrival, many));
        if !std::mem::replace(&mut self.arrivals.gathering, true) {
            cx.after(TOGETHER, Msg::ArrivalsDue);
        }
    }

    /// The second is up: what was gathered, said, a note for each tab of each tree, of
    /// what isn't in front now.
    pub(crate) fn arrivals_due(&mut self, cx: &mut Cx<Self>) {
        self.arrivals.gathering = false;
        let waiting = std::mem::take(&mut self.arrivals.waiting);
        let mut groups: Vec<(Vec<Arrival>, Many)> = Vec::new();
        for (arrival, many) in waiting {
            if self.looked_at(&arrival, cx) {
                continue;
            }
            match groups.iter_mut().find(|(g, _)| g[0].host == arrival.host && g[0].tree_id == arrival.tree_id && g[0].tab == arrival.tab && g[0].agent == arrival.agent) {
                Some((group, _)) => group.push(arrival),
                None => groups.push((vec![arrival], many)),
            }
        }
        if groups.is_empty() {
            return;
        }
        for (group, _) in &mut groups {
            let asking: Vec<String> = group.iter().filter(|a| a.asks).map(|a| a.item_id.clone()).collect();
            group.retain(|a| a.asks || !asking.contains(&a.item_id));
        }
        self.arrivals_said(groups, cx);
    }

    /// A test window's notes, each group's title and body, kept for it to read.
    #[cfg(test)]
    fn arrivals_said(&mut self, groups: Vec<(Vec<Arrival>, Many)>, _cx: &mut Cx<Self>) {
        for (group, many) in groups {
            let said = if group.len() == 1 { (group[0].title.clone(), group[0].body.clone()) } else { many(&group) };
            self.arrivals.said.push(said);
        }
    }

    /// A note on the desktop of something that went wrong away from this window (a host's
    /// file dropped on another app's): its title and why. (In a test, kept with the rest.)
    pub(crate) fn note_said(&mut self, title: String, body: String, cx: &mut Cx<Self>) {
        #[cfg(test)]
        {
            let _ = cx;
            self.arrivals.said.push((title, body));
        }
        #[cfg(not(test))]
        {
            let to = cx.messenger();
            let notifier = self.arrivals.notifier.get_or_insert_with(|| {
                Notifier::with_events("Olo Agent Armada", "olo-armada", move |e| {
                    to.send(Msg::Arrival(e));
                })
            });
            notifier.show(None, olo_kit_base::notify::Note::new(title).body(body).icon("agent-armada"));
        }
    }

    /// A note for each group, pressed, showing its first.
    #[cfg(not(test))]
    fn arrivals_said(&mut self, groups: Vec<(Vec<Arrival>, Many)>, cx: &mut Cx<Self>) {
        let to = cx.messenger();
        let notifier = self.arrivals.notifier.get_or_insert_with(|| {
            Notifier::with_events("Olo Agent Armada", "olo-armada", move |e| {
                to.send(Msg::Arrival(e));
            })
        });
        for (group, many) in groups {
            let (title, body) = if group.len() == 1 { (group[0].title.clone(), group[0].body.clone()) } else { many(&group) };
            // (Pressed, the first of them: the list shows the rest about it.)
            let first = &group[0];
            let shows = Shows { host: first.host.clone(), tree_id: first.tree_id.clone(), tab: first.tab, agent: first.agent.clone(), item_id: first.item_id.clone() };
            let id = notifier.show(None, olo_kit_base::notify::Note::new(title).body(body).icon("agent-armada").action("default", olo_kit::tr!("Show")));
            self.arrivals.shown.insert(id, shows);
        }
    }

    /// What the person did with a note of ours.
    pub(crate) fn arrival_event(&mut self, event: NoteEvent, cx: &mut Cx<Self>) {
        match event {
            NoteEvent::Action { id, token, .. } => {
                let Some(shows) = self.arrivals.shown.remove(&id) else { return };
                match token.as_deref() {
                    Some(token) => cx.activate_window_with_token(token),
                    None => cx.activate_window(),
                }
                self.show_arrival(shows, cx);
            }
            NoteEvent::Closed { id } => {
                self.arrivals.shown.remove(&id);
            }
            NoteEvent::Replied { .. } => {}
        }
    }

    /// `tab` of `tree_id` has come into view: its notes are read.
    pub(crate) fn arrivals_seen(&mut self, tab: MainTab, cx: &mut Cx<Self>) {
        let (host, tree) = (self.host_key(), self.active_tree.clone().unwrap_or_default());
        if self.in_front(&host, &tree, tab, cx) {
            self.arrivals.seen(&host, &tree, tab, None);
        }
    }

    /// The messages of agent `handle` have come into view: the notes of its replies are read.
    pub(crate) fn replies_seen(&mut self, tree: &str, handle: &str) {
        let host = self.host_key();
        self.arrivals.seen(&host, tree, MainTab::Agent, Some(handle));
    }

    /// Whether what `arrival` is about is in front: its tab of its tree, or the other tab
    /// that shows it (with its agent's terminal in front, where it must be: not behind a
    /// file manager).
    fn looked_at(&self, arrival: &Arrival, cx: &Cx<Self>) -> bool {
        // (A reply is where the line over the message bar has it: on its agent's page, or on
        // Status or Agent Pins where the bar writes to that agent.)
        let here = match &arrival.agent {
            Some(agent) => cx.is_window_active() && self.host_key() == arrival.host && self.messages_with().is_some_and(|to| to.tree_id == arrival.tree_id && to.handle == *agent),
            None => self.in_front(&arrival.host, &arrival.tree_id, arrival.tab, cx),
        };
        here || arrival.also.as_ref().is_some_and(|(tab, agent)| self.in_front(&arrival.host, &arrival.tree_id, *tab, cx) && agent.as_deref().is_none_or(|a| self.agent_in_front() == Some(a)))
    }

    /// Whether `tab` of `tree_id` on `host` is what the window shows, in front.
    fn in_front(&self, host: &str, tree_id: &str, tab: MainTab, cx: &Cx<Self>) -> bool {
        cx.is_window_active() && self.tab == tab && self.host_key() == host && self.active_tree.as_deref() == Some(tree_id)
    }

    /// The tab, the tree and the item a note pressed was about, shown (on the host it
    /// came from: from another, nothing).
    fn show_arrival(&mut self, shows: Shows, cx: &mut Cx<Self>) {
        if self.host_key() != shows.host {
            return;
        }
        if self.active_tree.as_deref() != Some(shows.tree_id.as_str()) {
            let Some(i) = self.shown_projects().position(|t| t.tree_id == shows.tree_id) else { return };
            self.message(Msg::SelectTree(i), cx);
        }
        if let Some(agent) = shows.agent {
            return self.show_message(agent, shows.item_id, cx);
        }
        self.message(Msg::SelectTab(shows.tab.index()), cx);
        if shows.tab == MainTab::Pins {
            self.pin_reveal(shows.item_id.clone(), cx);
        }
        if shows.tab == MainTab::Activity
            && self.activity.host == shows.host
            && self.activity.tree_id.as_ref() == Some(&shows.tree_id)
            && let Ok(seq) = shows.item_id.parse::<u64>()
        {
            self.activity_select(seq, cx);
        }
    }
}

#[test]
fn a_filtered_notification_cannot_select_another_hosts_item() {
    use crate::{
        activity_tab::{Filter, tests::item},
        heard_while_listed::{local, window_of},
        projects::test_host::{ask, project, serve, status},
    };
    use olo_armada_proto::{Request, ResponseData, activity::ActivityPage};
    fn click(app: &mut ArmadaApp, tree: &str, cx: &mut Cx<ArmadaApp>) {
        app.show_arrival(Shows { host: app.host_key(), tree_id: tree.into(), tab: MainTab::Activity, agent: None, item_id: "7".into() }, cx);
    }
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("arrival-host");
    let hosts = ["Office", "Studio"].map(|host| {
        let sock = dir.join(format!("{host}.sock"));
        let _ = serve(&sock, move |request| {
            let mut status = status(true);
            status.activity = true;
            let trees = vec![project("site", "Site", 0)];
            Ok(match request {
                Request::Hello { .. } => ResponseData::Hello { status, profile: Default::default(), trees, presence: vec![], queued_notifications: vec![] },
                Request::TreeList => ResponseData::Trees(trees),
                Request::DaemonStatus => ResponseData::DaemonStatus(status),
                Request::ActivityList { kinds, .. } if kinds.is_empty() => {
                    let mut row = item(7);
                    row.line = format!("{host} stopped");
                    ResponseData::Activity(ActivityPage { items: vec![row], total: 1, ..Default::default() })
                }
                Request::ActivityList { .. } => ResponseData::Activity(ActivityPage::default()),
                _ => ResponseData::Ok,
            })
        });
        local(host, &sock)
    });
    let window = window_of(hosts.into());
    olo_kit::lint::until_drawn(&window, "Office activity", |app, _| app.activity.listed);
    let files_only = || {
        ask(&window, |app, cx| app.activity_set_filter(Filter::Files, cx));
        olo_kit::lint::until_drawn(&window, "only files", |app, _| !app.activity.asking && app.activity.items.is_empty());
    };
    files_only();
    ask(&window, |app, cx| {
        click(app, "site", cx);
        app.message(Msg::SelectHost(1), cx);
    });
    olo_kit::lint::until_drawn(&window, "Studio activity", |app, _| app.connected_host_id.as_deref() == Some("Studio") && app.activity.listed);
    ask(&window, |app, cx| app.activity_set_filter(Filter::All, cx));
    olo_kit::lint::until_drawn(&window, "Studio's own item", |app, _| app.activity.items.iter().any(|i| i.line == "Studio stopped"));
    assert!(ask(&window, |app, _| app.activity.selected.is_empty()), "Office selected Studio’s event 7");
    files_only();
    ask(&window, |app, cx| {
        click(app, "site", cx);
        app.activity_set_filter(Filter::All, cx);
    });
    olo_kit::lint::until_drawn(&window, "all items again", |app, _| !app.activity.asking && !app.activity.items.is_empty());
    ask(&window, |app, cx| {
        assert!(app.activity.selected.is_empty(), "clearing the filter revived the old click");
        click(app, "gone", cx);
        assert!(app.activity.selected.is_empty(), "a missing project selected Site’s event 7");
        click(app, "site", cx);
        assert!(app.activity.selected.contains(&7));
    });
    window.close();
}
