//! The menu fields that open under themselves, in one window, to picture
//! each with its menu open: a field of places under headings that says
//! more than its choice's words, with a count and commands (Agent
//! Armada's location field); the same choices in a form's field, the
//! choice over the field; and fields of several whose menus stay open
//! while their checks are turned, one wide enough for its names and one
//! that says how many of them are on.

use olo_kit::{
    Cx, Element, IntoElement as _, Menu, ParentElement as _, SharedString, Styled as _, View, WindowOptions, div,
    menu::{DetailText, DetailTone},
    metrics as m, px,
    widgets::{MenuField, StringView, WARNING_AMBER, heading, separator},
};

/// A project: its name, its host, how it stands and how many of its
/// requests wait for the person.
const PROJECTS: [(&str, &str, &str, usize); 6] = [
    ("olo", "harbor", "Working", 2),
    ("jato", "harbor", "Working", 0),
    ("website", "harbor", "Idle", 1),
    ("backups", "harbor", "Stopped", 0),
    ("notes", "localhost", "Blocked", 2),
    ("recipes", "localhost", "Idle", 0),
];

struct Fields {
    /// Where the window is: 0 the Helm, then the projects.
    place: usize,
    /// The leads shown, one for each project.
    leads: Vec<bool>,
}

enum Msg {
    Place(usize),
    Leads(Vec<bool>),
}

/// Each host over the first of its projects, `first` choices after the
/// field's first.
fn hosts(first: usize) -> Vec<(usize, SharedString)> {
    let mut over = Vec::new();
    for (i, (_, host, ..)) in PROJECTS.iter().enumerate() {
        if i == 0 || PROJECTS[i - 1].1 != *host {
            over.push((i + first, SharedString::from(*host)));
        }
    }
    over
}

/// How each project stands, and what waits for the person in amber.
fn stands() -> Vec<Option<DetailText>> {
    PROJECTS
        .iter()
        .map(|(_, _, state, needs)| {
            let status = match needs {
                0 => None,
                1 => Some((SharedString::from("1 needs you"), DetailTone::Warning)),
                n => Some((SharedString::from(format!("{n} need you")), DetailTone::Warning)),
            };
            Some(DetailText { prefix: SharedString::from(*state), status })
        })
        .collect()
}

impl View for Fields {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Place(i) => self.place = i,
            Msg::Leads(on) => self.leads = on,
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let row = |label: &'static str, what: Element| div().flex().items_center().gap(px(m::SPACING)).child(div().w(px(150.0)).flex_shrink_0().child(StringView::new(label).dim(true))).child(what);
        let places = || std::iter::once("Helm").chain(PROJECTS.iter().map(|p| p.0)).map(SharedString::from).collect::<Vec<_>>();
        let details = || std::iter::once(Some(DetailText { prefix: "6 projects on 2 hosts".into(), status: None })).chain(stands()).collect::<Vec<_>>();
        let place = |id: &'static str| MenuField::new(id, places(), self.place).name(id).headings(hosts(1)).details(details()).width(220.0).on_change(cx.msg_with(|i: &usize| Msg::Place(*i)));
        // What waits in the projects the window isn't in.
        let elsewhere: usize = PROJECTS.iter().enumerate().filter(|(i, _)| i + 1 != self.place).map(|(_, p)| p.3).sum();
        let mut below = place("below").opens_below().actions(Menu::new("").item("New Project…", "project.new").item("Manage Hosts…", "hosts"), |_, _| {});
        if let Some((name, host, ..)) = self.place.checked_sub(1).and_then(|i| PROJECTS.get(i)) {
            below = below.said(format!("{name} on {host}"));
        }
        if elsewhere > 0 {
            below = below.mark(elsewhere.to_string(), WARNING_AMBER, format!("{elsewhere} requests wait in other projects"));
        }
        let leads = |id: &'static str, wide: f32| {
            MenuField::many(id, PROJECTS.map(|p| SharedString::from(format!("{} lead", p.0))).to_vec(), self.leads.clone(), "No Leads")
                .all("All Leads")
                .name(id)
                .headings(hosts(0))
                .details(stands())
                .width(wide)
                .on_chosen(cx.msg_with(|on: &[bool]| Msg::Leads(on.to_vec())))
        };
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .child(heading("One choice"))
            .child(row("Opens below", below.into_element()))
            .child(row("Opens over itself", place("over").into_element()))
            .child(separator())
            .child(heading("Several"))
            .child(row("Room for the names", leads("wide", 300.0).into_element()))
            .child(row("No room for them", leads("narrow", 120.0).into_element()))
    }
}

fn main() {
    olo_kit::run("olo.fields-example", |_| {
        olo_kit::open_window(WindowOptions::new("Fields", 520.0, 236.0), |_| Fields { place: 1, leads: vec![true, false, true, false, false, false] });
    });
}
