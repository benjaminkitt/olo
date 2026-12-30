//! One history for the window. The host subscription belongs to Connections.
//! A visit keeps identities and view settings only, even across an upgrade.
use super::*;
use crate::{activity_tab::Filter, board::BoardView, sidebar_filter::RowKey};
use olo_kit::history::History;
#[path = "helm_navigation.rs"]
mod helm_navigation;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Destination {
    host: String,
    address: String,
    socket: Option<String>,
    account: String,
    tree: Option<String>,
    agent: Option<String>,
    tab: MainTab,
    status: Option<usize>,
    pin: Option<(String, i64)>,
    job: Option<String>,
    activity: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Focus {
    /// The sidebar's rows: the pages' or the tree's. (Its name from before the pages were
    /// counted, kept so a place saved then still reads. The pages weren't: Back to a page
    /// left from them gave its list the keyboard, and the next arrow moved in the list.)
    Agents,
    Search,
    JobSearch,
    JobOutput,
    ScreensSearch,
    Page,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Place {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    helm: Option<helm::ViewState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<helm::Key>,
    to: Destination,
    search: String,
    stopped: bool,
    /// The agents folded there; none on a place gone to and not shown yet, which takes the
    /// project's folds as they are.
    #[serde(default)]
    folds: Option<Vec<String>>,
    entries: Vec<String>,
    job_filter: String,
    activity_filter: Filter,
    /// Activity's search there (none where an older build kept the place: its filter).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activity_query: Option<String>,
    screen_filter: String,
    focus: Focus,
    anchor: Option<String>,
    pin_offset: Option<f32>,
}

impl Place {
    /// Activity's search at this place: as kept, else its filter's.
    fn activity_query(&self) -> String {
        self.activity_query.clone().unwrap_or_else(|| crate::activity_tab::query_of(self.activity_filter))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Saved {
    version: u8,
    places: Vec<Place>,
    at: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    other_mode: Option<Place>,
}

impl Saved {
    /// Every recorded visit to this host ID must agree with the destination
    /// of a draft that predates address keys.
    pub(super) fn agrees_with_host(&self, host: &HostEntry, account: &str) -> bool {
        self.version == 1 && self.at < self.places.len() && self.places.len() <= olo_kit::history::MOST
            && self.places.iter().chain(self.other_mode.iter()).filter(|p| p.to.host == host.id).all(|p| p.to.matches(host, account))
    }
}

#[derive(Default)]
pub(super) struct Navigation {
    pub(super) fallback: olo_kit::FocusHandle,
    // Back can leave the last project ahead of us. A new visit drops
    // forward history, but the mode switch should still resume it.
    other_mode: Option<Place>,
    visits: Option<History<Place>>,
    restoring: bool,
    installing: Option<Destination>,
    reconnecting: bool,
    held: Option<String>,
    pin: Option<(String, i64)>,
    anchor: Option<String>,
    pending: Option<Pending>,
    serial: u64,
    refresh: Option<(u64, u64, u64, olo_kit::TimerId)>,
}

struct Pending {
    visits: History<Place>,
    by: isize,
    /// The place's row wasn't listed, with marks of the person's on their way to its host:
    /// looked for again once these are answered.
    after: Option<crate::activity_marks::Of>,
    /// The pins and bands its host told of its project while that was read for it: newer than
    /// those read, or as new.
    pins: Option<(Vec<olo_armada_proto::PinInfo>, Vec<olo_armada_proto::pin_board::PinBand>)>,
}

impl Pending {
    fn new(visits: History<Place>, by: isize) -> Self {
        Pending { visits, by, after: None, pins: None }
    }
}

impl Navigation {
    /// Host `host` says that project `tree`'s pins are `pins`.
    pub(super) fn pins_told(&mut self, host: &str, tree: &str, pins: &[olo_armada_proto::PinInfo], bands: &[olo_armada_proto::pin_board::PinBand]) {
        if let Some(pending) = &mut self.pending
            && pending.visits.here().to.host == host
            && pending.visits.here().to.tree.as_deref() == Some(tree)
        {
            pending.pins = Some((pins.to_vec(), bands.to_vec()));
        }
    }
}

/// What came of reading what a place shows.
#[derive(Clone)]
pub(super) enum Visited {
    Here(Box<Loaded>),
    /// What it is of is gone.
    Gone,
    /// Its Activity row isn't listed, as read after these marks of the person's
    /// ([`ArmadaApp::activity_marks_settled`]). Gone back to all the same, it shows this.
    NotListed(Option<u64>, Option<Box<Loaded>>),
}

impl Navigation {
    pub(super) fn new(saved: Option<Saved>) -> Self {
        let Some(saved) = saved.filter(|s| s.version == 1 && s.at < s.places.len() && s.places.len() <= olo_kit::history::MOST) else { return Self::default() };
        // Older windows only saved the visit list.
        let in_helm = saved.places[saved.at].helm.is_some();
        let other_mode = saved.other_mode.or_else(|| {
            saved.places[..saved.at].iter().rev().chain(&saved.places[saved.at + 1..]).find(|p| p.helm.is_some() != in_helm).cloned()
        });
        let visits = History::with_places(saved.places, saved.at);
        Self { restoring: visits.is_some(), visits, other_mode, ..Default::default() }
    }

    pub(super) fn leaving_mode(&mut self, helm: bool) {
        if let Some(place) = self.visits.as_ref().map(History::here).filter(|p| p.helm.is_some() == helm) {
            self.other_mode = Some(place.clone());
        }
    }

    #[cfg(test)]
    pub(super) fn waiting_for_test(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn cancel_visit(&mut self) {
        self.pending = None;
        self.reconnecting = false;
    }

    pub(super) fn saved(&self) -> Option<Saved> {
        let (places, at) = self.visits.as_ref()?.places();
        Some(Saved { version: 1, places: places.to_vec(), at, other_mode: self.other_mode.clone() })
    }

    /// Older comment drafts named a pin without saying when it was made.
    /// Recover the date only if the saved visits agree on that exact pin.
    pub(super) fn pin_creation(&self, host: &str, tree: &str, name: &str) -> Option<i64> {
        let (id, address) = host.split_once('\n')?;
        let mut pins = self.visits.as_ref()?.places().0.iter().chain(self.other_mode.iter()).filter_map(|place| {
            let to = &place.to;
            let (pin, made) = to.pin.as_ref()?;
            (to.host == id && to.address == address && to.tree.as_deref() == Some(tree) && pin == name).then_some((&to.account, &to.socket, *made))
        });
        let first = pins.next()?;
        pins.all(|other| other == first).then_some(first.2)
    }

    pub(super) fn mark_pin(&mut self, pin: Option<&olo_armada_proto::PinInfo>) {
        self.pin = pin.map(|p| (p.name.clone(), p.created_at));
    }
}

// Resolve even a disabled command. A bound key at the end of history
// still belongs to the window, including in a job's terminal.
pub(super) fn chord(k: &olo_kit::Keystroke) -> Option<isize> {
    if k.is_ime_in_progress() {
        return None;
    }
    [("back", -1), ("forward", 1)].into_iter().find_map(|(name, by)| {
        let key = olo_kit_base::keys::known(name, true)?.keys?.0?;
        if key.command && olo_kit_base::keys::command_key() && !olo_kit::right_control_held() {
            return None;
        }
        olo_kit::keys::pressed(&key, k).then_some(by)
    })
}

impl Destination {
    fn matches(&self, host: &HostEntry, account: &str) -> bool {
        host.id == self.host && self.address == host.address && self.socket == host.socket_path && self.account == account
    }

    fn exists(&self, agents: &[AgentView], pins: &[olo_armada_proto::PinInfo]) -> bool {
        self.agent.as_ref().is_none_or(|id| agents.iter().any(|a| a.agent_id == *id && Some(&a.tree_id) == self.tree.as_ref()))
            && self.pin.as_ref().is_none_or(|(name, made)| pins.iter().any(|p| p.name == *name && p.created_at == *made && Some(&p.tree_id) == self.tree.as_ref()))
    }
}

enum Visit {
    Draw,
    Leaving,
    BackOrForward,
}

impl ArmadaApp {
    pub(super) fn navigation_blocked(&self) -> bool {
        self.settings_unread.is_some() || self.question_open()
    }

    /// Whether the window is asking a question: a sheet or a confirmation in the page
    /// (Activity's too, `asking_in_page`), an alert about the agent shown (Full
    /// Permissions, Unlock), a project being started or removed, a review. Leaving the
    /// project would discard the question unanswered, so the commands that leave it do
    /// nothing until it is answered. (The agent's alert wasn't counted: a terminal that came
    /// chose itself, and the alert, about an agent no longer chosen, closed unanswered.)
    pub(super) fn question_open(&self) -> bool {
        self.asking_in_page() || self.asking.is_some() || self.starting_project.is_some() || self.removing.is_some() || self.review.is_some()
    }

    pub(super) fn capture_navigation(&mut self, event: &olo_kit::KeyDownEvent, cx: &mut Cx<Self>) {
        let k = &event.keystroke;
        if !k.is_ime_in_progress() && self.screen_key(event, cx) {
            return;
        }
        if self.helm.active && self.helm.sidebar && k.key == "escape" && !k.is_ime_in_progress() {
            self.helm_message(helm::Message::Sidebar(false), cx);
            cx.stop_propagation();
            return;
        }
        if self.navigation_blocked() || k.is_ime_in_progress() {
            return;
        }
        if !event.is_held {
            self.navigation.held = None;
        } else if self.navigation.held.as_deref() == Some(&k.key) {
            cx.stop_propagation();
            return;
        }
        if shortcuts::command_held(k)
            && let Some(command) = olo_kit::menu::shortcut_command(cx, k)
            && shortcuts::window_command(&command)
        {
            cx.stop_propagation();
            if !event.is_held {
                self.navigation.held = Some(k.key.clone());
                self.command(&command, cx);
            }
            return;
        }
        if let Some(by) = chord(k) {
            cx.stop_propagation();
            if !event.is_held {
                self.navigation.held = Some(k.key.clone());
                self.message(Msg::Go(by), cx);
            }
        }
    }

    pub(super) fn navigate_mouse(&mut self, event: &olo_kit::MouseDownEvent, cx: &mut Cx<Self>) {
        let MouseButton::Navigate(dir) = event.button else { return };
        if self.navigation_blocked() {
            return;
        }
        cx.stop_propagation();
        self.message(Msg::Go(if dir == olo_kit::NavigationDirection::Back { -1 } else { 1 }), cx);
    }

    fn remember_destination(&self, leaving: bool) -> Option<Destination> {
        let host = self.connected_host.as_ref()?;
        if self.reading_project || self.conn.is_none() || self.config.active_host_id.as_ref() != Some(&host.id) {
            return None;
        }
        let status = (self.tab == MainTab::Board).then(|| self.board_pane.view.index());
        let job = (status == Some(BoardView::Jobs.index())).then(|| self.chosen_job()).flatten().map(|j| &j.job_id);
        let activity = if self.tab == MainTab::Activity {
            self.activity.want.map(|item| item.seq).or_else(|| (self.activity.selected.len() == 1).then(|| *self.activity.selected.first().unwrap()))
        } else {
            None
        };
        let pin = (self.tab == MainTab::Pins).then_some(self.navigation.pin.as_ref()).flatten();
        // Files hides the agent from menu commands. Keep its ID so
        // closing the file manager after a reload returns to that agent.
        let agent = self.selected_agent.as_ref().and_then(|handle| self.agents.iter().find(|a| a.handle == *handle)).map(|a| &a.agent_id);
        // A terminal can redraw on every frame. Allocate a place only
        // when the destination changes or we need its view settings.
        if !leaving && let Some(h) = &self.navigation.visits {
            let d = &h.here().to;
            if d.matches(host, &self.config.user.handle)
                && d.tree == self.active_tree
                && d.tab == self.tab
                && d.agent.as_ref() == agent
                && d.status == status
                && d.pin.as_ref() == pin
                && d.job.as_ref() == job
                && d.activity == activity
            {
                return None;
            }
        }
        Some(Destination {
            host: host.id.clone(),
            address: host.address.clone(),
            socket: host.socket_path.clone(),
            account: self.config.user.handle.clone(),
            tree: self.active_tree.clone(),
            agent: agent.cloned(),
            tab: self.tab,
            status,
            job: job.cloned(),
            pin: pin.cloned(),
            activity,
        })
    }

    fn here(&self, to: Destination, cx: &Cx<Self>) -> Place {
        let folds = self.sidebar_folds.get(&self.active_fold_key()).into_iter().flatten().filter_map(|key| key.as_agent().map(str::to_owned)).collect();
        let bounds = self.agent_list.rows_bounds();
        let anchor = self
            .agent_list
            .row_under(point(bounds.left() + px(1.), bounds.top() + px(1.)))
            .flatten()
            .and_then(|i| self.side_rows.get(i)?.key.as_agent())
            .and_then(|handle| self.agents.iter().find(|a| a.handle == handle))
            .map(|a| a.agent_id.clone());
        Place {
            helm: None,
            source: None,
            to,
            search: self.sidebar_query.clone(),
            stopped: self.sidebar_show_stopped,
            folds: Some(folds),
            entries: self.selected_board_entries.clone(),
            job_filter: self.jobs_pane.query.clone(),
            activity_filter: self.activity_filter(),
            activity_query: Some(self.activity.query.clone()),
            screen_filter: self.screens_pane.query().to_owned(),
            focus: if self.agent_list.is_focused(cx) || self.pages_keys.contains_focused(cx) {
                Focus::Agents
            } else if self.sidebar_search.read(cx).is_focused(cx) {
                Focus::Search
            } else if self.jobs_pane.search_focused(cx) {
                Focus::JobSearch
            } else if self.jobs_pane.output.is_focused(cx) {
                Focus::JobOutput
            } else if self.screens_pane.search_focused(cx) {
                Focus::ScreensSearch
            } else {
                Focus::Page
            },
            anchor,
            pin_offset: self.pin_offset(),
        }
    }

    // A redraw can complete a visit begun by a click, an arrival or a
    // connection. Keep scroll and filter changes on the current entry.
    pub(super) fn note_place(&mut self, cx: &Cx<Self>, leaving: bool) {
        self.record_place(cx, if leaving { Visit::Leaving } else { Visit::Draw });
    }

    fn record_place(&mut self, cx: &Cx<Self>, when: Visit) {
        if self.settings_unread.is_some() || self.navigation.restoring || self.navigation.installing.is_some() {
            return;
        }
        let leaving = !matches!(when, Visit::Draw);
        if self.helm.active {
            self.remember_helm(cx, leaving);
            return;
        }
        if self.tab != MainTab::Pins {
            self.navigation.pin = None;
        }
        let Some(to) = self.remember_destination(leaving) else { return };
        let same = self.navigation.visits.as_ref().is_some_and(|v| v.here().to == to);
        // A command can select an agent and then its tab. Skip that
        // intermediate view. Back and Forward start a new command, so
        // the preceding choice is complete even before its first draw.
        if matches!(when, Visit::Leaving) && !same && self.navigation.visits.is_some() {
            return;
        }
        let place = self.here(to, cx);
        match &mut self.navigation.visits {
            None => self.navigation.visits = Some(History::new(place)),
            Some(h) if same => h.update(Place { source: h.here().source.clone(), ..place }),
            Some(h)
                if h.here().to.tab == MainTab::Activity
                    && place.to.tab == MainTab::Activity
                    && h.here().to.host == place.to.host
                    && h.here().to.tree == place.to.tree
                    && place.to.activity.is_none() =>
            {
                h.update(place)
            }
            Some(h) => {
                self.navigation.pending = None;
                h.visit(place);
            }
        }
    }

    fn available(&self, p: &Place) -> bool {
        if p.helm.is_some() { return p.to.account == self.config.user.handle }
        if let Some(key) = &p.source && self.connections.helm(&key.host).is_some_and(|(book,_)| book.live) && !self.still_in_helm(key) {
            return false;
        }
        let d = &p.to;
        if !self.config.hosts.iter().any(|h| d.matches(h, &self.config.user.handle)) {
            return false;
        }
        // Helm can know about a new project or pin before the background
        // listing does. The fresh project reply checks the destination.
        if p.source.is_some() {
            return true;
        }
        let (trees, tree, agents, pins) = if self.foreground_host(&d.host) {
            (&self.trees, &self.active_tree, &self.agents, &self.pins)
        } else if let Some(s) = self.connections.listing(&d.host) {
            (&s.trees, &s.active_tree, &s.agents, &s.pins)
        } else {
            return true; // Offer Reconnect.
        };
        d.tree.as_ref().map_or(tree.is_none(), |id| trees.iter().any(|t| t.tree_id == *id)) && (tree != &d.tree || d.exists(agents, pins))
    }

    pub(super) fn can_go(&self, by: isize) -> bool {
        !self.navigation_blocked() && self.navigation.visits.as_ref().is_some_and(|v| self.back_to_screen_list(by) || v.can_step(by, |p| self.available(p)))
    }

    pub(super) fn last_project_label(&self) -> Option<String> {
        let id = self.config.active_host_id.as_ref()?;
        let (places, at) = self.navigation.visits.as_ref()?.places();
        let tree = places[..=at].iter().rev().find(|p| p.helm.is_none() && &p.to.host == id)?.to.tree.as_ref()?;
        let (book, _) = self.connections.helm(id)?;
        Some(book.projects.iter().find(|p| &p.tree == tree)?.name.clone())
    }

    pub(super) fn arrows(&self, cx: &Cx<Self>) -> Element {
        let arrow = |by, label: &'static str| {
            let next = self.navigation.visits.as_ref().and_then(|h| {
                if self.back_to_screen_list(by) {
                    return Some(h.here());
                }
                let (places, at) = h.places();
                if by < 0 { places[..at].iter().rev().find(|p| self.available(p)) } else { places[at + 1..].iter().find(|p| self.available(p)) }
            });
            let name = olo_kit::words::tr(label);
            let tip = next
                .and_then(|p| {
                    if p.helm.is_some() {
                        return Some(format!("{} · {}", name, olo_kit::words::tr("Helm")));
                    }
                    let host = self.config.hosts.iter().find(|h| h.id == p.to.host)?;
                    Some(format!("{} · {} · {}", name, host.shown_label(), olo_kit::words::tr(LONG_TABS[p.to.tab.index()])))
                })
                .unwrap_or_else(|| name.to_string());
            let button = if by < 0 { ArrowButton::back(tip) } else { ArrowButton::on(tip) };
            button.enabled(next.is_some() && !self.navigation_blocked()).on_click(cx.msg(Msg::Go(by)))
        };
        div().flex().flex_row().items_center().flex_shrink_0().child(arrow(-1, "Back")).child(arrow(1, "Forward")).into_element()
    }

    pub(super) fn restore_anchor(&mut self, cx: &mut Cx<Self>) {
        if let Some(id) = self.navigation.anchor.take()
            && let Some(a) = self.agents.iter().find(|a| a.agent_id == id)
            && let Some(row) = self.side_rows.iter().position(|r| r.key.as_agent() == Some(&a.handle))
        {
            self.agent_list.reveal(cx, row);
        }
    }
}

// A different project may need a listing. Its reply is valid only for
// this attempt, on this subscription, with the starting place unchanged.
#[derive(Clone, Default)]
pub(super) struct Loaded {
    held: bool,
    project: Option<FullSnapshot>,
    activity: Option<olo_armada_proto::activity::ActivityPage>,
    // The person's marks that page was read after (`activity_marks_settled`).
    marks: Option<u64>,
    job: Option<JobRecord>,
}

impl ArmadaApp {
    pub(super) fn go(&mut self, by: isize, cx: &mut Cx<Self>) {
        if self.navigation_blocked() {
            return;
        }
        if self.back_to_screen_list(by) {
            self.navigation.cancel_visit();
            self.screens_message(crate::screens_tab::ScreensMsg::ShowList, cx);
            if self.side_pages && self.side_pane.showing() {
                olo_kit::widgets::sidebar::focus(cx, shell::PAGES);
            } else {
                self.give_tab_keyboard(cx);
            }
            return;
        }
        self.record_place(cx, Visit::BackOrForward);
        self.navigation.pending = None;
        let Some(h) = self.navigation.visits.clone() else { return };
        self.try_step(h, by, cx);
    }

    fn try_step(&mut self, mut visits: History<Place>, by: isize, cx: &mut Cx<Self>) {
        if by == 0 || visits.step(by, |p| self.available(p)).is_none() {
            return;
        }
        self.prepare(Pending::new(visits, by), cx);
    }

    fn prepare(&mut self, mut pending: Pending, cx: &mut Cx<Self>) {
        pending.pins = None;
        let p = pending.visits.here();
        let d = &p.to;
        self.navigation.reconnecting = false;
        self.navigation.serial += 1;
        let serial = self.navigation.serial;
        if let Some(view) = p.helm.clone() {
            self.enter_helm(view, cx);
            self.navigation.visits = Some(pending.visits);
            return;
        }
        let Some(conn) = self.connections.route(&d.host) else {
            let Some(host) = self.config.hosts.iter().find(|h| h.id == d.host) else { return };
            let text = format!("{} · {}", host.shown_label(), olo_kit::words::tr("Disconnected"));
            let to = cx.messenger();
            if olo_kit::widgets::open_alert(cx, "Olo Agent Armada", "warning", &text, &["Reconnect", "Cancel"], move |choice, _| {
                to.send(Msg::ResumeVisit(serial, *choice == Some(0)));
            })
            .is_some()
            {
                self.navigation.pending = Some(pending);
            }
            return;
        };
        let front = self.foreground_host(&d.host);
        let listed = if front { self.active_tree.as_ref() } else { self.connections.listing(&d.host).and_then(|s| s.active_tree.as_ref()) };
        let tree = d.tree.as_ref().filter(|tree| p.source.is_some() || Some(*tree) != listed).cloned();
        let activity =
            d.activity.filter(|seq| !front || listed != d.tree.as_ref() || self.activity.query != p.activity_query() || !self.activity.items.iter().any(|i| i.seq == *seq || i.seqs.contains(seq)));
        let job = d.job.clone().filter(|id| !self.listed_jobs(&d.host).iter().any(|j| j.job_id == *id) || tree.is_some());
        if tree.is_none() && activity.is_none() && job.is_none() {
            self.arrive(pending, Loaded::default(), cx);
            return;
        }
        // A Helm link names a particular lead, run or request. Validate
        // that identity against the held listing before showing the page.
        if activity.is_none()
            && let Some(tree) = tree.as_deref()
            && let Some(project) = self.held_project(&d.host, tree)
            && d.exists(&project.agents, &project.pins)
        {
            let detail = d.job.as_ref().and_then(|id| project.jobs.iter().find(|j| j.job_id == *id)).cloned();
            if (d.job.is_none() || detail.is_some()) && p.source.as_ref().is_none_or(|key| self.confirm_jump(key, Some(&project), detail.as_ref())) {
                self.arrive(pending, Loaded { held: true, project: Some(project), job: detail, ..Loaded::default() }, cx);
                return;
            }
        }
        // (As the host gone to can be asked, not the one in front.)
        let status = if front { self.status.as_ref() } else { self.connections.listing(&d.host).and_then(|s| s.status.as_ref()) };
        let query = p.activity_query();
        let shown = crate::activity_tab::Shown::of(&query, status, olo_armada_proto::now_ms());
        let here = front && listed == d.tree.as_ref();
        // (Only the project listed has rows drawn new. A search of another goes by the marks.)
        let fresh = if here { self.activity_still_new(&shown) } else { Vec::new() };
        let order = crate::activity_tab::order_on(self.activity.sort, status);
        let counts = crate::activity_tab::searches(status);
        // (A place whose row is gone is passed by, but for one by `is:`: its row left the list
        // as it was read or left, and the search is what the person goes back to. Not where
        // that very search is in front already: nothing would change.)
        let same = here && self.tab == MainTab::Activity && !self.helm.active && self.activity.query == query;
        let pass_by = p.source.is_some() || same || !shown.find.as_ref().is_some_and(|f| f.asks_seen());
        let marks = d.tree.as_ref().and_then(|tree| self.activity_marks_settled(&format!("{}\n{}", d.host, d.address), tree));
        let project = d.tree.clone();
        let check_lead = matches!(p.source.as_ref().map(|s| &s.link), Some(helm::Link::Project(_)));
        let from = Arc::downgrade(&conn);
        self.navigation.pending = Some(pending);
        cx.work(
            move || {
                let mut loaded = Loaded::default();
                if let Some(tree) = tree {
                    let mut project = fetch_project(&conn, tree, None).map_err(|_| ())?;
                    if check_lead {
                        let reply = conn.call_reply(Request::TreeList).map_err(|_| ())?;
                        let Some(ResponseData::Trees(trees)) = reply.data else { return Err(()) };
                        project.trees = trees;
                    }
                    loaded.project = Some(project);
                }
                if let Some(job_id) = job {
                    let reply = conn.call_reply(Request::JobShow { job_id }).map_err(|_| ())?;
                    match reply.data {
                        Some(ResponseData::Job(job)) if reply.ok => loaded.job = Some(job),
                        _ if reply.error_code.as_deref() == Some("no_job") => return Ok(Visited::Gone),
                        _ => return Err(()),
                    }
                }
                if let Some(seq) = activity {
                    let (page, found) = crate::activity_tab::visit_page(&conn, project.ok_or(())?, shown, fresh, order, counts, seq)?;
                    (loaded.activity, loaded.marks) = (Some(page), marks);
                    if !found {
                        return Ok(Visited::NotListed(marks, (!pass_by).then(|| Box::new(loaded))));
                    }
                }
                Ok(Visited::Here(Box::new(loaded)))
            },
            move |reply| Msg::VisitReady(serial, from, reply),
        );
    }

    pub(super) fn resume_visit(&mut self, serial: u64, reconnect: bool, cx: &mut Cx<Self>) {
        if serial != self.navigation.serial {
            return;
        }
        let Some(pending) = self.navigation.pending.take() else { return };
        let host = &pending.visits.here().to.host;
        if !reconnect || self.navigation_blocked() || !self.available(pending.visits.here()) {
            return;
        }
        if self.connections.route(host).is_some() {
            self.prepare(pending, cx);
        } else {
            self.navigation.reconnecting = true;
            self.retry_for_visit(host, cx);
            self.navigation.pending = Some(pending);
        }
    }

    pub(super) fn visit_failed(&mut self, host: &str, cx: &mut Cx<Self>) {
        if self.navigation.pending.as_ref().is_some_and(|p| p.visits.here().to.host == host) {
            self.navigation.cancel_visit();
            self.say(olo_kit::words::tr("Unreachable").to_owned(), true, cx);
        }
    }

    pub(super) fn visit_connected(&mut self, host: &str, cx: &mut Cx<Self>) {
        if self.navigation.reconnecting && self.navigation.pending.as_ref().is_some_and(|p| p.visits.here().to.host == host) {
            self.navigation.reconnecting = false;
            self.resume_visit(self.navigation.serial, true, cx);
        }
    }

    pub(super) fn visit_ready(&mut self, serial: u64, from: std::sync::Weak<ArmadaConn>, result: Result<Visited, ()>, cx: &mut Cx<Self>) {
        if serial != self.navigation.serial {
            return;
        }
        let Some(mut pending) = self.navigation.pending.take() else { return };
        let p = pending.visits.here();
        if self.navigation_blocked() || self.connections.route(&p.to.host).is_none_or(|c| !from.ptr_eq(&Arc::downgrade(&c))) {
            return;
        }
        match result {
            Ok(Visited::Here(loaded)) => self.arrive(pending, *loaded, cx),
            Ok(Visited::NotListed(marks, stays)) => {
                // (Brought back or marked by the person as it was read, it may be listed now,
                // or once their marks are on the host. Nothing waits here but the visit, and
                // going anywhere else, or another search or selection, ends that.)
                let of = (format!("{}\n{}", p.to.host, p.to.address), p.to.tree.clone().unwrap_or_default());
                match self.activity_marks_settled(&of.0, &of.1) {
                    None => {
                        pending.after = Some(of);
                        self.navigation.pending = Some(pending);
                    }
                    now if now != marks => self.prepare(pending, cx),
                    _ => match stays {
                        Some(loaded) => self.arrive(pending, *loaded, cx),
                        None => self.try_step(pending.visits, pending.by, cx),
                    },
                }
            }
            Ok(Visited::Gone) => self.try_step(pending.visits, pending.by, cx),
            Err(()) => {
                self.say(olo_kit::words::tr("Unreachable").to_owned(), true, cx);
            }
        }
    }

    /// The marks on their way to project `of` are answered: a visit that waited for them
    /// looks for its row again.
    pub(super) fn visit_after_marks(&mut self, of: &crate::activity_marks::Of, cx: &mut Cx<Self>) {
        let Some(mut pending) = self.navigation.pending.take_if(|p| p.after.as_ref() == Some(of)) else { return };
        pending.after = None;
        if !self.navigation_blocked() && self.available(pending.visits.here()) {
            self.prepare(pending, cx);
        }
    }

    fn listed_jobs(&self, host: &str) -> &[JobRecord] {
        if self.foreground_host(host) { &self.jobs } else { self.connections.listing(host).map_or(&[], |s| &s.jobs) }
    }

    fn arrive(&mut self, mut pending: Pending, mut loaded: Loaded, cx: &mut Cx<Self>) {
        // (Told as the project was read: applied as they were read, a pin removed was back,
        // and what was written for it with it.)
        if let (Some(snap), Some((pins, bands))) = (&mut loaded.project, pending.pins.take()) {
            (snap.pins, snap.pin_bands, snap.pins_failed, snap.busy.pin_bands) = (pins, bands, false, false);
        }
        let p = pending.visits.here();
        let d = &p.to;
        if !self.available(p) || loaded.project.as_ref().is_some_and(|s| s.active_tree != d.tree || !d.exists(&s.agents, &s.pins)) {
            self.try_step(pending.visits, pending.by, cx);
            return;
        }
        if loaded.project.is_none() {
            let listed = if self.foreground_host(&d.host) { self.active_tree.as_ref() } else { self.connections.listing(&d.host).and_then(|s| s.active_tree.as_ref()) };
            if listed != d.tree.as_ref() {
                return;
            }
        }
        if let Some(job) = &loaded.job
            && (Some(&job.job_id) != d.job.as_ref() || Some(&job.tree_id) != d.tree.as_ref())
        {
            return;
        }
        if let Some(key) = &p.source
            && !self.confirm_jump(key, loaded.project.as_ref(), loaded.job.as_ref()) {
            self.try_step(pending.visits, pending.by, cx);
            return;
        }
        if self.helm.active {
            self.navigation.leaving_mode(true);
            self.helm.active = false;
            Self::menus_go_with_the_project(cx);
            self.keep_counting(cx);
            self.sync_screens_visibility(cx);
            self.flush_jobs_dirty(cx);
            self.flush_accounts_refresh(cx);
        }
        let host = d.host.clone();
        self.selected_files = None;
        self.navigation.installing = Some(d.clone());
        if !self.foreground_host(&host) {
            self.connect_host(&host, cx);
        }
        if let Some(snap) = loaded.project
            && (!loaded.held || self.active_tree != snap.active_tree)
        {
            self.apply_snapshot(snap, false, cx);
            self.persist_profile();
        }
        self.navigation.installing = None;
        if self.landed(d) {
            // (Read before a mark the person made on its items since, the list is asked for
            // again.)
            let old = loaded.activity.is_some() && d.tree.as_ref().is_some_and(|tree| loaded.marks.is_none() || loaded.marks != self.activity_marks_settled(&self.activity.host, tree));
            self.restore_visit(p.clone(), loaded.activity, loaded.job, cx);
            if old {
                self.activity_message(crate::activity_tab::ActivityMsg::Ask, cx);
            }
            if loaded.held {
                // Leave room for the first agent click from Status. On a slow
                // link the whole job list could get ahead of the terminal.
                if let Some((.., timer)) = self.navigation.refresh.take() {
                    cx.cancel(timer);
                }
                let timer = cx.after_do(std::time::Duration::from_millis(400), |app, cx| {
                    if app.term_sync.asking(app.term_sync.attachment()) && let Some((.., timer)) = &mut app.navigation.refresh {
                        *timer = cx.after_do(std::time::Duration::from_millis(1600), Self::refresh_visited_project);
                    } else {
                        app.refresh_visited_project(cx);
                    }
                });
                self.navigation.refresh = Some((self.navigation.serial, self.connect_generation, self.project_generation, timer));
            }
            self.navigation.visits = Some(pending.visits);
        }
        self.flush_jobs_dirty(cx);
    }

    pub(super) fn refresh_visited_project(&mut self, cx: &mut Cx<Self>) {
        let Some((serial, host, project, timer)) = self.navigation.refresh.take() else { return };
        cx.cancel(timer);
        if !self.helm.active && serial == self.navigation.serial && host == self.connect_generation && project == self.project_generation {
            self.refresh_project(cx);
            self.flush_jobs_dirty(cx);
        }
    }

    pub(super) fn restore_saved_visit(&mut self, cx: &mut Cx<Self>) {
        if std::mem::take(&mut self.navigation.restoring)
            && let Some(p) = self.navigation.visits.as_ref().map(History::here)
            && self.landed(&p.to)
        {
            self.restore_visit(p.clone(), None, None, cx);
        }
    }

    // A handle from the previous listing can now belong to another
    // agent. Match the saved ID before attaching a terminal.
    pub(super) fn restoring_agent(&mut self) -> bool {
        let d = if let Some(d) = &self.navigation.installing {
            d
        } else if self.navigation.restoring
            && let Some(h) = &self.navigation.visits
        {
            &h.here().to
        } else {
            return false;
        };
        self.selected_agent = self
            .agents
            .iter()
            .find(|a| Some(&a.agent_id) == d.agent.as_ref() && Some(&a.tree_id) == d.tree.as_ref() && self.connected_host.as_ref().is_some_and(|h| d.matches(h, &self.config.user.handle)))
            .map(|a| a.handle.clone());
        true
    }

    pub(super) fn bringing_activity(&self) -> bool {
        self.navigation.installing.as_ref().is_some_and(|d| d.activity.is_some())
    }

    pub(super) fn installing_visit(&self) -> bool {
        self.navigation.installing.is_some()
    }

    fn landed(&self, d: &Destination) -> bool {
        self.conn.is_some() && self.connected_host.as_ref().is_some_and(|h| d.matches(h, &self.config.user.handle)) && self.active_tree == d.tree && d.exists(&self.agents, &self.pins)
    }

    fn restore_visit(&mut self, p: Place, page: Option<olo_armada_proto::activity::ActivityPage>, job: Option<JobRecord>, cx: &mut Cx<Self>) {
        let query = p.activity_query();
        let d = p.to;
        self.sidebar_query = p.search.clone();
        self.sidebar_search.update(cx, |s, cx| s.set_text(p.search, cx));
        self.sidebar_show_stopped = p.stopped;
        // A tile opens the agent without a saved scroll position. On Back
        // and Forward, prefer the row the person left at the top.
        self.navigation.anchor = match p.anchor {
            None if p.source.is_some() && d.tab == MainTab::Agent => d.agent.clone(),
            anchor => anchor,
        };
        self.selected_agent = self.agents.iter().find(|a| Some(&a.agent_id) == d.agent.as_ref()).map(|a| a.handle.clone());
        match (p.folds, self.selected_agent.clone()) {
            (Some(folds), _) => {
                self.sidebar_folds.insert(self.active_fold_key(), folds.into_iter().map(RowKey::Agent).collect());
            }
            (None, Some(handle)) => self.unfold_to(handle),
            (None, None) => {}
        }

        self.side_pane.show_rest();
        if let Some(view) = d.status {
            self.board_pane.view = BoardView::from_index(view);
            self.selected_board_entries = p.entries.into_iter().filter(|id| self.board.iter().any(|e| e.id == *id)).collect();
            if self.board_pane.view == BoardView::Jobs {
                self.visit_jobs(d.job, p.job_filter, job, cx);
            }
        }
        self.navigation.pin = None;
        self.handle(Msg::SelectTab(d.tab.index()), cx);
        if let Some((name, _)) = d.pin {
            self.restore_pin(name, p.pin_offset, cx);
        }
        if d.tab == MainTab::Activity {
            self.activity.want = None;
            let read = page.is_some();
            if let Some(page) = page {
                self.activity_put_query(query, cx);
                self.activity_took(page, false, cx);
            } else {
                self.activity_search_for(query, cx);
            }
            self.activity.selected.clear();
            self.activity_sync_rows();
            // (Its row selected, or waited for where the list is still to come. In a list
            // read for this without it, it is gone.)
            if let Some(seq) = d.activity.filter(|seq| !read || self.activity.items.iter().any(|i| i.seq == *seq || i.seqs.contains(seq))) {
                self.activity_select(seq, cx);
            }
        }
        if d.tab == MainTab::Screens {
            self.screens_pane.search_view().update(cx, |s, cx| s.set_text(p.screen_filter, cx));
        }
        match p.focus {
            // (The sidebar's keyboard goes back to the list that has the selection. A
            // screen opened from its row comes back as its page, whose own row is
            // selected. With the keyboard in a tree that had no row selected, ↑ chose the
            // tree's last row and showed another agent.)
            Focus::Agents if self.side_pane.showing() => {
                if self.tab == MainTab::Agent || self.banded_side_key().is_some() {
                    self.agent_list.focus(cx);
                } else if self.side_pages {
                    olo_kit::widgets::sidebar::focus(cx, shell::PAGES);
                }
            }
            Focus::Search if self.side_pane.showing() => self.sidebar_search.update(cx, |s, cx| s.focus(cx)),
            Focus::JobSearch if d.status == Some(BoardView::Jobs.index()) => self.jobs_pane.focus_search(cx),
            Focus::JobOutput if d.status == Some(BoardView::Jobs.index()) => self.jobs_pane.output.focus(cx),
            Focus::ScreensSearch if d.tab == MainTab::Screens => self.screens_pane.focus_search(cx),
            _ => (),
        }
        cx.invalidate();
    }
}

#[cfg(test)]
#[test]
fn opening_an_agent_from_helm_reveals_its_row_once() {
    use crate::projects::test_host::{ask, project};
    let _lint = olo_kit::lint::Lint::new();
    let (window, _asked, _dir) = crate::tree_rows::app_on_a_host(1060., 680.);
    ask(&window, |app, cx| {
        app.trees = vec![project("t", "Site", 60)];
        app.agents = (0..60).map(|i| crate::tree_rows::agent(&format!("agent-{i:02}"), AgentState::Idle)).collect();
        app.choose_agent("agent-00".into());
        cx.invalidate();
    });
    olo_kit::lint::settle(&window);
    ask(&window, |app, cx| {
        let mut visit = app.here(
            Destination {
                host: "host".into(),
                address: String::new(),
                socket: None,
                account: "dana".into(),
                tree: Some("t".into()),
                agent: Some("agent-59".into()),
                tab: MainTab::Agent,
                status: None,
                pin: None,
                job: None,
                activity: None,
            },
            cx,
        );
        visit.source = Some(helm::Key { host: "host".into(), tree: "t".into(), link: helm::Link::Project(visit.to.agent.clone()) });
        visit.anchor = None;
        visit.folds = None;
        visit.focus = Focus::Page;
        app.restore_visit(visit, None, None, cx);
    });
    let visible = || {
        olo_kit::lint::settle(&window);
        ask(&window, |app, _| {
            let list = app.agent_list.rows_bounds();
            let row = app.agent_list.state().single().expect("no row selected");
            assert_eq!(app.side_rows[row].key.as_agent(), Some("agent-59"));
            let bounds = app.agent_list.row_bounds(row);
            bounds.top() >= list.top() && bounds.bottom() <= list.bottom()
        })
    };
    assert!(visible(), "the selected agent is below the visible tree");
    ask(&window, |app, cx| {
        app.agent_list.scroll().set_offset(cx, point(px(0.), px(0.)));
        app.agents[0].status_note = Some("Working".into());
        cx.invalidate();
    });
    assert!(!visible(), "a later redraw scrolled the tree back to the selected agent");
    window.close();
}

#[cfg(test)]
#[test]
fn activity_history_restores_its_filter_during_a_save_check() {
    use crate::{
        activity_tab::tests::file_control_conn,
        projects::test_host::{WAIT, ask, serve, status},
    };
    use olo_armada_proto::activity::{ActivityKind, ActivityPage};

    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("activity-history-filter");
    let sock = dir.join("host.sock");
    let asked = serve(&sock, |request| match request {
        Request::ActivityList { .. } => Ok(ResponseData::Activity(ActivityPage::default())),
        _ => Ok(ResponseData::Ok),
    });
    let conn = file_control_conn(sock);
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), move |cx| {
        let mut app = ArmadaApp::with_config(None, Default::default(), cx);
        let mut host = status(true);
        host.activity = true;
        app.status = Some(host);
        app.conn = Some(conn);
        app.active_tree = Some("t".into());
        app.activity.tree_id = Some("t".into());
        app
    });
    let filters = ask(&app, |app, cx| {
        let mut visit = app.here(
            Destination {
                host: String::new(),
                address: String::new(),
                socket: None,
                account: String::new(),
                tree: Some("t".into()),
                agent: None,
                tab: MainTab::Activity,
                status: None,
                pin: None,
                job: None,
                activity: None,
            },
            cx,
        );
        // (A place an older build kept: its filter, no search.)
        (visit.activity_filter, visit.activity_query) = (Filter::Files, None);
        assert!(app.reserve_activity_save(None, cx).is_some());
        app.restore_visit(visit.clone(), None, None, cx);
        let without_page = app.activity.query.clone();
        app.activity.query = String::new();
        app.restore_visit(visit, Some(ActivityPage::default()), None, cx);
        (without_page, app.activity.query.clone())
    });
    assert_eq!(filters, ("kind:files".to_owned(), "kind:files".to_owned()));
    let kinds = loop {
        if let Request::ActivityList { kinds, .. } = asked.recv_timeout(WAIT).expect("history should request the Files list")
            && !kinds.is_empty()
        {
            break kinds;
        }
    };
    assert_eq!(kinds, [ActivityKind::File]);
    app.close();
}
