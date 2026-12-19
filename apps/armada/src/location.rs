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
    /// The Helm, then each host's projects, and where each host's rows
    /// start with the host's name: the menu's headings.
    fn location_places(&self) -> (Vec<Place>, Vec<(usize, SharedString)>) {
        let mut rows = vec![Place { pick: Choice::Helm, name: tr("Helm").into(), detail: None, needs: 0, chip: None }];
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
        if self.navigation_blocked() {
            return;
        }
        match pick {
            Choice::Helm => self.switch_helm(true, cx),
            Choice::Project(key) => self.jump_from_helm(key, cx),
            Choice::Host(id) => self.show_host(id, false, cx),
            Choice::Local(host, id) => {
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
    pub(super) fn location_field(&self, w: f32, cx: &Cx<Self>) -> Element {
        let (places, hosts) = self.location_places();
        let id = self.config.active_host_id.as_deref();
        let host = self.config.hosts.iter().find(|h| Some(h.id.as_str()) == id).map(|h| h.shown_label()).unwrap_or_default();
        let project = self.shown_project().map(projects::name).map(str::to_owned).or_else(|| self.last_project_label()).unwrap_or_else(|| tr("No Project").to_owned());
        let here = if host.is_empty() { project.clone() } else { olo_kit::tr!("{} on {}", project, host) };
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
        let read = colour.map(|colour| if host.is_empty() { olo_kit::tr!("{}, {}", project, colour) } else { olo_kit::tr!("{} on {}, {}", project, host, colour) });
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
            .enabled(!self.navigation_blocked())
            .actions(
                Menu::new("").item("New Project…", "new").item("Manage Hosts…", "hosts"),
                cx.listener(|app: &mut Self, command: &str, cx| {
                    // (A menu open as the page began to ask opens nothing from its foot either,
                    // as the field it hangs from is disabled.)
                    if app.navigation_blocked() {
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
    /// nothing while the page asks a question (`navigation_blocked`).
    pub(super) fn open_location(&mut self, cx: &mut Cx<Self>) {
        // (The field is disabled while the page asks a question.)
        if self.navigation_blocked() || self.location.open(cx) {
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
