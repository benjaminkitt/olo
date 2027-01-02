//! The AppChooser portal (`org.freedesktop.impl.portal.AppChooser`): which
//! app opens a file or a link, when xdg-desktop-portal's OpenURI asks (a
//! Flatpak opening a document, a type with no default, an app asking to
//! choose). As BeOS's Open With window: what is being opened, a list of
//! the apps that handle it (icon, name, what kind of app), the one chosen
//! last selected; Open (or a double-click, or Enter) answers with the app,
//! Cancel or Escape with none. The list follows UpdateChoices (an app
//! installed meanwhile), the selection kept. xdg-desktop-portal launches
//! the app and remembers the choice.

use std::collections::HashMap;

use olo_kit::{
    ClickEvent, Cx, Element, FontWeight, InteractiveElement as _, KeyDownEvent, ParentElement as _, SharedString, Styled as _, View, WindowHandle, WindowOptions, canvas, div, metrics as m, px,
    style::{self, Align},
    theme,
    widgets::{Button, Column, ColumnListView, ListModel, button_row},
};
use olo_xdg::{desktop_entry, experimental};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::{
    portal::ToUi,
    ui::{self, Answer},
};

/// An app offered, as Olo shows it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Offer {
    /// Its desktop entry's id (what the portal answers with).
    pub id: String,
    pub name: String,
    /// What kind of app it is ("Web Browser"), if it says.
    pub kind: String,
    pub icon: String,
    otalk: bool,
}

// Keep the full request so an open chooser can follow the switch in
// either direction without touching the filesystem on the UI thread.
fn candidates(ids: &[String]) -> Vec<Offer> {
    candidates_among(ids, &desktop_entry::all_with_otalk(true))
}

fn candidates_among(ids: &[String], all: &[desktop_entry::DesktopEntry]) -> Vec<Offer> {
    ids.iter()
        .map(|id| match desktop_entry::find_among_with_otalk(all, id, true) {
            // Olo's own (`olo.viewer`, the entries olo-session writes), by
            // Olo's name and icon.
            e if let Some((name, icon)) = id.starts_with("olo.").then(|| olo_xdg::apps::our_app(id)).flatten() => {
                Offer { id: id.clone(), name: name.into(), kind: e.and_then(|e| e.generic_name.clone()).unwrap_or_default(), icon: icon.into(), otalk: experimental::is_otalk_id(id) }
            }
            Some(e) => Offer {
                id: id.clone(),
                name: e.name.clone(),
                kind: e.generic_name.clone().or_else(|| e.comment.clone()).unwrap_or_default(),
                icon: e.icon.clone().filter(|i| !i.is_empty()).unwrap_or_else(|| "application".into()),
                otalk: e.is_otalk() || experimental::is_otalk_id(id),
            },
            None => Offer { id: id.clone(), name: id.rsplit('.').next().unwrap_or(id).to_owned(), kind: String::new(), icon: "application".into(), otalk: experimental::is_otalk_id(id) },
        })
        .collect()
}

/// What the chooser was asked (from the portal).
pub struct Ask {
    pub request: String,
    pub parent: String,
    /// What is opened: a file's name, or the link.
    pub what: String,
    pub offers: Vec<Offer>,
    /// The app chosen last time, if any.
    pub last: String,
    /// The selected app, or None if cancelled.
    pub reply: async_channel::Sender<Option<Offer>>,
}

pub struct AppChooser {
    pub to_ui: std::sync::Arc<dyn Fn(ToUi) + Send + Sync>,
}

fn string(options: &HashMap<String, OwnedValue>, key: &str) -> String {
    options.get(key).and_then(|v| String::try_from(v.try_clone().ok()?).ok()).unwrap_or_default()
}

/// How to name what is opened: a file by its name, a `file:` link by its
/// file's, any other link whole.
pub fn what(filename: &str, uri: &str) -> String {
    if !filename.is_empty() {
        return std::path::Path::new(filename).file_name().map_or_else(|| filename.to_owned(), |n| n.to_string_lossy().into_owned());
    }
    match olo_xdg::open::Target::parse(uri) {
        olo_xdg::open::Target::Path(p) => p.file_name().map_or_else(|| uri.to_owned(), |n| n.to_string_lossy().into_owned()),
        olo_xdg::open::Target::Url(u) => u,
    }
}

// The setting can change between the click and the portal's reply.
fn choice(chosen: Option<Offer>, otalk: bool) -> (u32, HashMap<String, OwnedValue>) {
    match chosen.filter(|app| !app.otalk || otalk) {
        Some(app) => (0, HashMap::from([("choice".to_owned(), OwnedValue::try_from(Value::from(app.id)).expect("a string"))])),
        None => (1, HashMap::new()),
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.AppChooser")]
impl AppChooser {
    async fn choose_application(
        &self,
        handle: OwnedObjectPath,
        _app_id: String,
        parent_window: String,
        choices: Vec<String>,
        options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let what = what(&string(&options, "filename"), &string(&options, "uri"));
        let offers = blocking::unblock(move || candidates(&choices)).await;
        let (tx, rx) = async_channel::bounded(1);
        let request = crate::portal::RequestObject { handle: handle.to_string(), to_ui: self.to_ui.clone() };
        let _ = server.at(handle.as_ref(), request).await;
        (self.to_ui)(ToUi::Choose(Ask { request: handle.to_string(), parent: parent_window, what, offers, last: string(&options, "last_choice"), reply: tx }));
        let chosen = rx.recv().await.ok().flatten();
        let _ = server.remove::<crate::portal::RequestObject, _>(handle.as_ref()).await;
        choice(chosen, experimental::otalk_enabled())
    }

    async fn update_choices(&self, handle: OwnedObjectPath, choices: Vec<String>) {
        let offers = blocking::unblock(move || candidates(&choices)).await;
        (self.to_ui)(ToUi::Offers(handle.to_string(), offers));
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

/// The chooser on screen.
pub struct Dialog {
    answer: Answer<Option<Offer>>,
    what: String,
    offers: Vec<Offer>,
    shown: Vec<usize>,
    otalk: bool,
    last: String,
    list: ListModel,
}

/// What the chooser is told: the apps offered changed.
pub struct Offers(pub Vec<Offer>);

const SIZE: (f32, f32) = (440.0, 340.0);

/// The app chosen last (the default) at the top, as BeOS's Open With put
/// the preferred app first.
fn first(offers: &mut [Offer], last: &str) {
    if let Some(i) = offers.iter().position(|o| o.id == last) {
        offers[..=i].rotate_right(1);
    }
}

/// Opens the chooser.
pub fn open(ask: Ask) -> WindowHandle<Dialog> {
    let options = ui::over(WindowOptions::new("Open With", SIZE.0, SIZE.1).min_size(340.0, 240.0).dialog(), &ask.parent);
    ui::open(options, move |cx| {
        let dialog = Dialog::new(ask, experimental::otalk_enabled());
        dialog.list.focus(cx);
        dialog
    })
}

impl Dialog {
    fn new(ask: Ask, otalk: bool) -> Self {
        let mut dialog = Self { answer: Answer::new(ask.reply, None), what: ask.what, offers: Vec::new(), shown: Vec::new(), otalk, last: ask.last, list: ListModel::new(false) };
        dialog.update(Some(ask.offers), otalk);
        dialog
    }

    fn row(&self, at: usize) -> Option<&Offer> {
        self.offers.get(*self.shown.get(at)?)
    }

    fn update(&mut self, offers: Option<Vec<Offer>>, otalk: bool) {
        let select_first = self.shown.is_empty() || offers.is_some() && self.otalk == otalk;
        let chosen = self.list.state().single().and_then(|i| self.row(i)).map(|o| o.id.clone());
        if let Some(offers) = offers {
            self.offers = offers;
            first(&mut self.offers, &self.last);
        }
        self.otalk = otalk;
        self.shown.clear();
        self.shown.extend(self.offers.iter().enumerate().filter_map(|(i, o)| (otalk || !o.otalk).then_some(i)));
        // A held click must not move to a different app when a row disappears.
        self.list.cancel_row_press();
        let at = chosen.and_then(|id| self.shown.iter().position(|&i| self.offers[i].id == id));
        self.list.state_mut().remap_rows(|_| at);
        if at.is_none() && select_first && !self.shown.is_empty() {
            self.list.state_mut().select(0);
        }
    }

    /// Answered (None: cancelled); the window goes.
    fn finish(&mut self, chosen: Option<usize>, cx: &mut Cx<Self>) {
        let answer = if let Some(row) = chosen {
            let Some(offer) = self.row(row).filter(|o| !o.otalk || experimental::otalk_enabled()) else { return };
            Some(offer.clone())
        } else {
            None
        };
        self.answer.give(answer);
        cx.close_window();
    }
}

impl View for Dialog {
    type Message = Offers;

    /// The apps offered changed: shown, the selection kept.
    fn message(&mut self, Offers(offers): Offers, cx: &mut Cx<Self>) {
        self.update(Some(offers), experimental::otalk_enabled());
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let otalk = experimental::otalk_enabled();
        if self.otalk != otalk {
            self.update(None, otalk);
        }
        // What is opened, on one line (cut short if it must be).
        let head = format!("Open “{}” with:", self.what);
        let heading = canvas({
            let head = head.clone();
            move |g, b| {
                let p = theme::palette();
                let r = style::label_fit(g, b.left(), b.center().y, Align::Left, head.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), style::c(p.panel_text), b.size.width);
                olo_kit::agent::record(g, olo_kit::agent::Node::label(head.clone(), r));
            }
        })
        .paint_key(style::key(&head))
        .w_full()
        .h(px(m::LABEL_ROW));
        // (The last column fills what the first leaves.)
        let width = SIZE.0 - 2.0 * m::WINDOW_INSET;
        let columns = [Column::new("Name", (width * 0.5).round()), Column::new("Kind", 100.0)];
        let list = ColumnListView::new(cx, "chooser", &self.list, columns, self.shown.len(), |d: &Dialog, cell, g| {
            let Some(o) = d.row(cell.row) else { return };
            match cell.column {
                0 => cell.icon_text(g, &o.icon, "application", o.name.clone()),
                _ => cell.text(g, o.kind.clone()),
            }
        })
        .empty_text("No apps open this.")
        .type_select(|d: &Dialog, i| SharedString::from(d.row(i).map(|o| o.name.clone()).unwrap_or_default()))
        .on_open(cx.listener(|d: &mut Dialog, i: &usize, cx| d.finish(Some(*i), cx)))
        .on_select(cx.listener(|_: &mut Dialog, _: &(), cx| cx.invalidate()));
        let chosen = self.list.state().single();
        let cancel = Button::new("Cancel").on_click(cx.listener(|d: &mut Dialog, _: &ClickEvent, cx| d.finish(None, cx)));
        let open = Button::new("Open").default(true).enabled(chosen.is_some()).on_click(cx.listener(|d: &mut Dialog, _: &ClickEvent, cx| {
            let chosen = d.list.state().single();
            if chosen.is_some() {
                d.finish(chosen, cx);
            }
        }));
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .on_window_key_down(cx.listener(|d: &mut Dialog, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    d.finish(None, cx);
                }
            }))
            .child(heading)
            .child(div().mt(px(m::TIGHT)).flex_1().min_h_0().child(list))
            .child(div().mt(px(m::SPACING)).child(button_row().child(cancel).child(open)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_visible_chooser_keeps_its_selection_and_refuses_a_hidden_answer() {
        let copy = desktop_entry::DesktopEntry { id: "copy".into(), name: "My notebook".into(), otalk_launcher: true, ..Default::default() };
        let offers = candidates_among(&["olo.otalk.packages".into(), "reader".into(), "copy".into()], &[copy]);
        let (reply, _rx) = async_channel::bounded(1);
        let ask = Ask { request: String::new(), parent: String::new(), what: "Notes".into(), offers, last: "copy".into(), reply };
        let mut dialog = Dialog::new(ask, false);
        assert_eq!(dialog.row(0).unwrap().id, "reader");
        assert!(dialog.row(1).is_none());
        dialog.update(None, true);
        let selected = dialog.list.state().single().unwrap();
        assert_eq!(dialog.row(selected).unwrap().id, "reader");
        assert_eq!(string(&choice(dialog.row(selected).cloned(), false).1, "choice"), "reader");
        assert_eq!(dialog.row(0).unwrap().id, "copy");
        // One of OTalk's own windows follows the same switch.
        let packages = dialog.row(1).unwrap();
        assert_eq!((packages.id.as_str(), packages.name.as_str()), ("olo.otalk.packages", "otalk Packages"));
        assert_eq!(string(&choice(Some(packages.clone()), true).1, "choice"), "olo.otalk.packages");
        let held = [dialog.row(0).cloned(), dialog.row(1).cloned()];
        dialog.list.state_mut().select(0);
        dialog.update(None, false);
        assert!(dialog.list.state().single().is_none());
        assert_eq!(dialog.row(0).unwrap().id, "reader");
        assert!(dialog.row(1).is_none());
        for hidden in held {
            let (status, answer) = choice(hidden, false);
            assert_eq!(status, 1);
            assert!(answer.is_empty());
        }
    }

    #[test]
    fn the_default_comes_first() {
        let offer = |id: &str| Offer { id: id.into(), name: id.into(), kind: String::new(), icon: String::new(), otalk: false };
        let mut offers = vec![offer("a"), offer("b"), offer("olo.viewer"), offer("c")];
        first(&mut offers, "olo.viewer");
        assert_eq!(offers.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(), ["olo.viewer", "a", "b", "c"]);
        first(&mut offers, "missing");
        assert_eq!(offers[0].id, "olo.viewer");
    }

    #[test]
    fn what_is_opened() {
        assert_eq!(what("/home/a/Report 2026.pdf", ""), "Report 2026.pdf");
        assert_eq!(what("", "file:///home/a/My%20Notes.md"), "My Notes.md");
        assert_eq!(what("", "https://example.com/a?b"), "https://example.com/a?b");
        assert_eq!(what("", "mailto:someone@example.com"), "mailto:someone@example.com");
    }
}
