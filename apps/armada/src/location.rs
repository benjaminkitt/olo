//! The location field at the head of the sidebar: the Helm, then each
//! host over its projects. A choice keeps the host and project it named
//! even if a listing changes while the menu is open.
use super::*;
use crate::helm::{Key, Link};
use olo_kit::{
    menu::{DetailText, DetailTone},
    words::tr,
};

#[derive(Clone, PartialEq, Eq)]
enum Choice {
    Helm,
    /// A host with no project to list: the host itself.
    Host(String),
    Local(String, String),
    Project(Key),
}

struct Place {
    pick: Choice,
    name: SharedString,
    detail: Option<DetailText>,
    /// How many of its agents and pins want the person.
    needs: usize,
    /// Its accent colour's chip, and the colour's name (`accent::chip`).
    chip: Option<(Rgba, SharedString)>,
}

impl ArmadaApp {
    /// The Helm when available, followed by each host's projects.
    /// Each heading gives the index of that host's first row.
    fn location_places(&self) -> (Vec<Place>, Vec<(usize, SharedString)>) {
        let mut rows = Vec::new();
        // When settings can't be read the Helm has no navigation history.
        // The connected hosts still know their projects.
        if self.settings_unread.is_none() {
            rows.push(Place { pick: Choice::Helm, name: tr("Helm").into(), detail: None, needs: 0, chip: None });
        }
        let mut hosts = Vec::new();
        for host in &self.config.hosts {
            let from = rows.len();
            hosts.push((from, host.shown_label().into()));
            let book = self.connections.helm(&host.id).map(|(book, _)| book).filter(|book| book.live);
            let needs = |tree: &str, requests: usize| requests + self.signing.project(&host.id, tree).count();
            if self.connected_host_id.as_ref() == Some(&host.id) {
                for tree in self.shown_projects() {
                    let asked = book.and_then(|b| b.projects.iter().find(|p| p.tree == tree.tree_id)).map(|p| needs(&p.tree, p.requests.len()));
                    let pick = Choice::Local(host.id.clone(), tree.tree_id.clone());
                    rows.push(Place {
                        pick,
                        name: projects::name(tree).to_owned().into(),
                        detail: Some(projects::running(tree, asked)),
                        needs: asked.unwrap_or(tree.attention_count + tree.pins_wanting),
                        chip: accent::chip(tree.accent.as_deref()),
                    });
                }
            } else if let Some(book) = book {
                for project in &book.projects {
                    let key = Key { host: host.id.clone(), tree: project.tree.clone(), link: Link::Project(project.lead.as_ref().map(|l| l.id.clone())) };
                    let asked = needs(&project.tree, project.requests.len());
                    let detail = projects::requests(asked).map(|words| DetailText { prefix: "".into(), status: Some((words.into(), DetailTone::Warning)) });
                    rows.push(Place { pick: Choice::Project(key), name: project.name.clone().into(), detail, needs: asked, chip: accent::chip(project.accent.as_deref()) });
                }
            }
            // (A host with nothing listed is still a place to go: its one
            // row shows the host.)
            if rows.len() == from {
                let detail = self.connections.route(&host.id).is_none().then(|| DetailText { prefix: tr("Disconnected").into(), status: None });
                rows.push(Place { pick: Choice::Host(host.id.clone()), name: tr("No Project").into(), detail, needs: 0, chip: None });
            }
        }
        (rows, hosts)
    }

    fn go_to(&mut self, pick: Choice, cx: &mut Cx<Self>) {
        // (A page confirmation opened while the menu was open; stay on
        // the current project.)
        if self.question_open() {
            return;
        }
        let (host, id) = match pick {
            Choice::Helm => return self.switch_helm(true, cx),
            Choice::Host(id) => return self.show_host(id, false, cx),
            Choice::Project(key) if self.settings_unread.is_none() => return self.jump_from_helm(key, cx),
            Choice::Project(key) => {
                if !self.still_in_helm(&key) || self.connections.route(&key.host).is_none() {
                    return;
                }
                self.show_host(key.host.clone(), false, cx);
                (key.host, key.tree)
            }
            Choice::Local(host, id) => (host, id),
        };
        if self.connected_host_id.as_ref() != Some(&host) {
            return;
        }
        if self.settings_unread.is_none()
            && let Some((book, _)) = self.connections.helm(&host)
            && let Some(p) = book.projects.iter().find(|p| book.live && p.tree == id)
        {
            let key = Key { host, tree: id, link: Link::Project(p.lead.as_ref().map(|l| l.id.clone())) };
            return self.jump_from_helm(key, cx);
        }
        let i = self.shown_projects().position(|p| p.tree_id == id);
        if let Some(i) = i {
            self.message(Msg::SelectTree(i), cx);
            self.side_pane.show_rest();
        }
    }

    fn show_host(&mut self, id: String, new: bool, cx: &mut Cx<Self>) {
        if !self.config.hosts.iter().any(|h| h.id == id) {
            return;
        }
        self.navigation.cancel_visit();
        self.note_place(cx, true);
        if self.helm.active {
            self.navigation.leaving_mode(true);
            self.helm.deck.hide(cx);
            self.helm.active = false;
            Self::menus_go_with_the_project(cx);
            self.sync_screens_visibility(cx);
            self.flush_jobs_dirty(cx);
            self.flush_accounts_refresh(cx);
        }
        if let Some(i) = self.config.hosts.iter().position(|h| h.id == id) {
            self.message(Msg::SelectHost(i), cx);
        }
        self.side_pane.show_rest();
        if new {
            if self.conn.is_some() && self.connected_host_id.as_ref() == Some(&id) {
                self.message(Msg::OpenNewProject, cx);
            } else {
                self.new_project_host = Some(id);
            }
        }
        cx.invalidate();
    }

    pub(super) fn new_project_here(&mut self, cx: &mut Cx<Self>) {
        if let Some(host) = self.helm.scoped_host().or(self.config.active_host_id.as_ref()).cloned() {
            self.show_host(host, true, cx);
        } else {
            self.message(Msg::OpenManageHosts, cx);
        }
    }

    /// The location field, `w` wide: where the window is ("olo on
    /// harbor", or the Helm), and in its menu every place to go, each
    /// project with its accent colour's chip where it has one. In a
    /// project, its amber count is what the other projects listed need
    /// of the person, on every host. (With the Helm's summary live the
    /// picker once left the count to the Helm's Needs You, a segment
    /// away over it. The Helm is a row of this menu now, so without the
    /// count a decision waiting in another project was seen only by
    /// opening the menu: request 94's fault again.)
    /// Fingerprint of every Helm-backed field shown in Project mode's location
    /// picker (rows, project names, accents, lead jump targets, request counts,
    /// signing counts, and tooltip labels). Used by `helm::Message::Received`
    /// to avoid repainting Project mode on unrelated background Helm ticks.
    pub(super) fn location_picker_fingerprint(&self) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for host in &self.config.hosts {
            host.id.hash(&mut h);
            let book = self.connections.helm(&host.id).map(|(b, _)| b).filter(|b| b.live);
            book.is_some().hash(&mut h);
            if let Some(book) = book {
                book.projects.len().hash(&mut h);
                for p in &book.projects {
                    p.tree.hash(&mut h);
                    p.name.hash(&mut h);
                    p.accent.hash(&mut h);
                    p.lead.as_ref().map(|l| l.id.as_str()).hash(&mut h);
                    p.requests.len().hash(&mut h);
                    self.signing.project(&host.id, &p.tree).count().hash(&mut h);
                }
            }
        }
        h.finish()
    }

    pub(super) fn location_field(&self, w: f32, cx: &Cx<Self>) -> Element {
        let (places, hosts) = self.location_places();
        let id = self.config.active_host_id.as_deref();
        let host = self.config.hosts.iter().find(|h| Some(h.id.as_str()) == id);
        let local = host.is_some_and(|h| h.is_this_computer());
        let host = host.map_or("", |h| h.label.as_str());
        let project = self.shown_project().map(projects::name).map(str::to_owned).or_else(|| self.last_project_label()).unwrap_or_else(|| tr("No Project").to_owned());
        let here = if local {
            olo_kit::tr!("{} on this computer", project)
        } else if host.is_empty() {
            project.clone()
        } else {
            olo_kit::tr!("{} on {}", project, host)
        };
        let tree = self.active_tree.as_deref();
        let selected = if self.helm.active {
            Some(0)
        } else {
            let at = |listed: bool| {
                places.iter().position(|p| match &p.pick {
                    Choice::Local(h, t) => listed && Some(h.as_str()) == id && Some(t.as_str()) == tree,
                    Choice::Project(key) => listed && Some(key.host.as_str()) == id && Some(key.tree.as_str()) == tree,
                    Choice::Host(h) => !listed && Some(h.as_str()) == id,
                    Choice::Helm => false,
                })
            };
            at(true).or_else(|| at(false))
        };
        let picks: Rc<[Choice]> = places.iter().map(|p| p.pick.clone()).collect();
        // (What agents read of where the window is: its colour too, where the field shows its chip.)
        let colour = selected.and_then(|i| places.get(i)).and_then(|p| p.chip.as_ref()).map(|(_, name)| name.clone()).filter(|_| !self.helm.active);
        let read = colour.map(|colour| if local || host.is_empty() { olo_kit::tr!("{}, {}", here, colour) } else { olo_kit::tr!("{} on {}, {}", project, host, colour) });
        let swatches = places.iter().map(|p| p.chip.clone()).collect();
        let elsewhere = projects::others_need(places.iter().enumerate().filter(|(i, _)| Some(*i) != selected).map(|(_, p)| (p.name.as_ref(), p.needs)));
        let mut field = MenuField::new("location", places.iter().map(|p| p.name.clone()).collect(), selected.unwrap_or(usize::MAX))
            .name("Switch project")
            .opens_below()
            .opener(&self.location)
            .headings(hosts)
            .details(places.into_iter().map(|p| p.detail).collect())
            .swatches(swatches)
            .width(w)
            .enabled(!self.question_open())
            .actions(
                Menu::new("").item("New Project…", "new").item("Manage Hosts…", "hosts"),
                cx.listener(|app: &mut Self, command: &str, cx| {
                    // (A menu open as the page began to ask opens nothing from its foot either,
                    // as the field it hangs from is disabled.)
                    if app.question_open() {
                        return;
                    }
                    match command {
                        "new" => app.new_project_here(cx),
                        _ => app.message(Msg::OpenManageHosts, cx),
                    }
                }),
            )
            .on_change(cx.listener(move |app: &mut Self, i: &usize, cx| {
                if let Some(pick) = picks.get(*i) {
                    app.go_to(pick.clone(), cx);
                }
            }));
        if self.helm.active {
            return field.into_element();
        }
        // (A project the menu doesn't list yet, its host still connecting,
        // is still what the field says.)
        // (In a sidebar too narrow for "olo on harbor", the project alone, whole.)
        field = if selected.is_some() { field.said(here.clone()).said_short(project) } else { field.empty(here.clone()) };
        if let Some(read) = read {
            field = field.read_as(read);
        }
        let mut tip = self.shown_project().map(|p| format!("{here}\n{}", projects::tip(p, self.host_home_ref()))).unwrap_or_else(|| here.clone());
        if let Some((count, words)) = elsewhere {
            tip.push('\n');
            tip.push_str(&words);
            field = field.mark(count, WARNING_AMBER, words);
        }
        field.tip(tip).into_element()
    }

    /// Switch Project…: the location field's menu, as a press on the
    /// field opens it. A sidebar that is put away comes back first, and
    /// the menu opens once the window has drawn the field. It opens
    /// nothing while the page asks a question.
    pub(super) fn open_location(&mut self, cx: &mut Cx<Self>) {
        // (The field is disabled while the page asks a question.)
        if self.question_open() || self.location.open(cx) {
            return;
        }
        if self.helm.active {
            self.helm_message(helm::Message::Sidebar(true), cx);
        } else {
            if self.side_pane.collapsed() {
                self.side_pane.toggle();
            }
            self.side_pane.show_pane();
        }
        cx.invalidate();
        let location = self.location.clone();
        cx.flush_then(move |cx| {
            location.open(cx);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_fingerprint_detects_swapped_project_requests_and_renames() {
        use olo_armada_proto::helm::{Need, Project, Target};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("location-fp");
        let sock = dir.join("unused.sock");
        let h: HostEntry = serde_json::from_value(serde_json::json!({"id":"H","label":"Studio","address":"local","socket_path":sock})).unwrap();
        let config = ClientConfig { hosts: vec![h], active_host_id: Some("H".into()), ..Default::default() };
        let window = open_window(WindowOptions::new("Location FP", 800., 600.), move |cx| ArmadaApp::with_config(None, config, cx));
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |app, _cx| {
            app.active_tree = Some("active".into());
            let mk_proj = |tree: &str, name: &str, reqs: usize| {
                let requests = (0..reqs).map(|i| Need {
                    at: i as i64,
                    by: None,
                    text: "help".into(),
                    target: Target::Decision { id: format!("d-{i}") },
                }).collect();
                Arc::new(Project {
                    tree: tree.into(),
                    name: name.into(),
                    accent: None,
                    lead: None,
                    handles: Vec::new(),
                    working: 0,
                    idle: 0,
                    blocked: 0,
                    stopped: 0,
                    jobs: 0,
                    history: None,
                    highlight: String::new(),
                    latest: None,
                    requests,
                })
            };
            app.connections.set_test_book("H", true, vec![mk_proj("p1", "Alpha", 1), mk_proj("p2", "Beta", 0)]);
            let f1 = app.location_picker_fingerprint();
            // Swap which project has the single request (same project count = 1, total = 1, different tooltip!).
            app.connections.set_test_book("H", true, vec![mk_proj("p1", "Alpha", 0), mk_proj("p2", "Beta", 1)]);
            let f2 = app.location_picker_fingerprint();
            // Rename Beta -> Gamma with same count.
            app.connections.set_test_book("H", true, vec![mk_proj("p1", "Alpha", 0), mk_proj("p2", "Gamma", 1)]);
            let f3 = app.location_picker_fingerprint();
            let _ = tx.send((f1, f2, f3));
        });
        let (f1, f2, f3) = rx.recv_timeout(crate::projects::test_host::WAIT).unwrap();
        window.close();
        assert_ne!(f1, f2, "swapping which project needs attention must invalidate tooltip/picker");
        assert_ne!(f2, f3, "renaming a project must invalidate location picker");
    }
}
