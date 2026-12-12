//! Choosing a folder on the connected host: a panel over the daemon's own listing
//! (`Request::FsList`), since the folders an agent or a terminal works in are the host's and
//! this computer's file panel can't see them. As a file panel goes: the folder shown is in a
//! field you can type a path into, Up and Home, the folders by name, a double click to go in,
//! and Choose takes the folder selected, or the one shown when none is.

use std::sync::Arc;

use olo_armada_proto::{DirListing, Request, ResponseData};
use olo_kit::{
    Child, Cx, Element, IntoElement as _, Painter, ParentElement as _, Styled as _, View, WindowOptions, div, metrics as m, open_window, px,
    widgets::{Button, Cell, CheckBox, Column, ColumnListView, ListModel, StringView, TextControl, TextField, TextFieldEvent, button_row, divider_for, inline_error},
};

use crate::transport::ArmadaConn;

pub type OnFolderChosen = Arc<dyn Fn(String) + Send + Sync>;

pub struct RemoteFolderDialog {
    conn: Arc<ArmadaConn>,
    host_label: crate::HostName,
    path: Child<TextField>,
    listing: Option<DirListing>,
    list: ListModel,
    show_hidden: bool,
    loading: bool,
    /// Which listing is awaited: an answer to an earlier one is dropped.
    turn: u64,
    error: Option<String>,
    on_chosen: OnFolderChosen,
}

#[derive(Clone)]
pub enum RemoteFolderMsg {
    Go,
    Up,
    Home,
    Open(usize),
    Selected,
    ShowHidden(bool),
    Listed(u64, Result<DirListing, String>),
    Choose,
    Cancel,
}

/// A path joined as the host's are (it is a Linux host's, whatever this computer is).
fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

/// What a host's refusal to list means to the person, where the daemon's words don't say.
fn listing_error(e: String) -> String {
    if e.contains("unknown variant") || e.contains("fs_list") && e.contains("invalid") {
        olo_kit::words::tr("This host’s daemon is older than this app and can’t list folders. Update it with Hosts… ▸ Set Up Host, or type the folder’s path.").into()
    } else {
        e
    }
}

impl RemoteFolderDialog {
    /// Opens the panel on `start` (the account's home when empty or not there).
    pub fn open(conn: Arc<ArmadaConn>, host_label: crate::HostName, start: String, on_chosen: OnFolderChosen) {
        let opts = WindowOptions::new("Choose a Folder", 520.0, 440.0).dialog().child().fits_content();
        open_window(opts, move |cx| Self::new(conn, host_label, start, on_chosen, cx));
    }

    fn new(conn: Arc<ArmadaConn>, host_label: crate::HostName, start: String, on_chosen: OnFolderChosen, cx: &mut Cx<Self>) -> Self {
        let path = cx.new_view(|_| TextField::new().name("Folder").hint("/home/…").with_text(start.clone()));
        cx.subscribe(&path, |this, ev: &TextFieldEvent, cx| {
            if matches!(ev, TextFieldEvent::Entered) {
                this.message(RemoteFolderMsg::Go, cx);
            }
        });
        let mut this = Self { conn, host_label, path, listing: None, list: ListModel::new(false), show_hidden: false, loading: false, turn: 0, error: None, on_chosen };
        let start = start.trim().to_owned();
        this.load((!start.is_empty()).then_some(start), cx);
        this
    }

    fn load(&mut self, path: Option<String>, cx: &mut Cx<Self>) {
        self.turn += 1;
        self.loading = true;
        self.error = None;
        let (turn, conn, show_hidden) = (self.turn, self.conn.clone(), self.show_hidden);
        let messenger = cx.messenger();
        olo_kit::app_kit::pool::run(move || {
            let res = match conn.call(Request::FsList { path, show_hidden, with_files: false }) {
                Ok(ResponseData::DirListing(listing)) => Ok(listing),
                Ok(_) => Err(olo_kit::words::tr("The host answered something else than a folder’s listing.").into()),
                Err(e) => Err(listing_error(e)),
            };
            messenger.send(RemoteFolderMsg::Listed(turn, res));
        })
        .detach();
        cx.invalidate();
    }

    /// The folder Choose would take: the one selected, else the one shown.
    fn target(&self) -> Option<String> {
        let listing = self.listing.as_ref()?;
        Some(match self.list.state().single().and_then(|row| listing.entries.get(row)) {
            Some(entry) => join(&listing.path, &entry.name),
            None => listing.path.clone(),
        })
    }
}

impl View for RemoteFolderDialog {
    type Message = RemoteFolderMsg;

    fn message(&mut self, msg: RemoteFolderMsg, cx: &mut Cx<Self>) {
        match msg {
            RemoteFolderMsg::Go => {
                let typed = self.path.read(cx).text().trim().to_owned();
                self.load((!typed.is_empty()).then_some(typed), cx);
            }
            RemoteFolderMsg::Up => {
                if let Some(parent) = self.listing.as_ref().and_then(|l| l.parent.clone()) {
                    self.load(Some(parent), cx);
                }
            }
            RemoteFolderMsg::Home => self.load(None, cx),
            RemoteFolderMsg::Open(row) => {
                if let Some(listing) = &self.listing
                    && let Some(entry) = listing.entries.get(row)
                {
                    let inside = join(&listing.path, &entry.name);
                    self.load(Some(inside), cx);
                }
            }
            RemoteFolderMsg::Selected => cx.invalidate(),
            RemoteFolderMsg::ShowHidden(on) => {
                self.show_hidden = on;
                let shown = self.listing.as_ref().map(|l| l.path.clone());
                self.load(shown, cx);
            }
            RemoteFolderMsg::Listed(turn, res) => {
                if turn != self.turn {
                    return;
                }
                self.loading = false;
                match res {
                    Ok(listing) => {
                        self.path.update(cx, |f, cx| f.set_text(listing.path.clone(), cx));
                        self.list.state_mut().selected.clear();
                        self.listing = Some(listing);
                    }
                    // (What was shown stays: a path mistyped is put right where it stands.)
                    Err(e) => self.error = Some(e),
                }
                cx.invalidate();
            }
            RemoteFolderMsg::Choose => {
                // (Before any listing came — an older daemon's — the path as typed is the answer.)
                let chosen = self.target().unwrap_or_else(|| self.path.read(cx).text().trim().to_owned());
                if chosen.is_empty() {
                    return;
                }
                (self.on_chosen)(chosen);
                cx.close_window();
            }
            RemoteFolderMsg::Cancel => cx.close_window(),
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let div_x = divider_for(&["Folder:"]);
        let rows = self.listing.as_ref().map_or(0, |l| l.entries.len());
        let at_root = self.listing.as_ref().is_none_or(|l| l.parent.is_none());

        let table = ColumnListView::new(cx, "armada-host-folders", &self.list, vec![Column::new("Name", 440.0)], rows, move |this: &Self, cell: &mut Cell, g: &mut Painter| {
            if let Some(entry) = this.listing.as_ref().and_then(|l| l.entries.get(cell.row)) {
                cell.icon_text(g, "folder", "", entry.name.clone());
            }
        })
        .no_header()
        .type_select(|this: &Self, row| this.listing.as_ref().and_then(|l| l.entries.get(row)).map(|e| e.name.clone()).unwrap_or_default().into())
        .empty_text(if self.loading {
            "Reading the folder…"
        } else if self.listing.is_some() {
            "No folders in here."
        } else {
            ""
        })
        .on_select(cx.msg(RemoteFolderMsg::Selected))
        .on_open(cx.msg_with(|row: &usize| RemoteFolderMsg::Open(*row)));

        let said = match &self.listing {
            _ if self.loading => olo_kit::words::tr("Reading the folder…").to_owned(),
            Some(l) if l.truncated => olo_kit::tr!("The first {} folders of more. Type a path to go further in.", l.entries.len()),
            Some(l) => olo_kit::words::count(l.entries.len() as u64, "1 folder", "{n} folders"),
            None => String::new(),
        };

        let mut col = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .child(
                StringView::new(match self.host_label.in_sentence() {
                    Some(name) => olo_kit::tr!("On {}", name),
                    None => olo_kit::tr!("On this computer").to_owned(),
                })
                .small(true)
                .dim(true)
                .cut(true)
                .height(m::LABEL_ROW),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(m::TIGHT))
                    .w_full()
                    .child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.path).label("Folder:").divider(div_x)))
                    .child(Button::new("Up").height(m::CONTROL_HEIGHT).enabled(!at_root && !self.loading).on_click(cx.msg(RemoteFolderMsg::Up)))
                    .child(Button::new("Home").height(m::CONTROL_HEIGHT).enabled(!self.loading).on_click(cx.msg(RemoteFolderMsg::Home))),
            )
            .child(div().h(px(264.0)).w_full().child(table))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(m::SPACING))
                    .w_full()
                    .child(CheckBox::new("Show hidden folders", self.show_hidden).height(m::CONTROL_HEIGHT).on_toggle(cx.msg_with(|on: &bool| RemoteFolderMsg::ShowHidden(*on))))
                    .child(StringView::new(said).small(true).dim(true).height(m::LABEL_ROW)),
            );

        if let Some(err) = &self.error {
            col = col.child(inline_error(err.clone()));
        }

        let choose = match self.list.state().single().and_then(|row| self.listing.as_ref()?.entries.get(row)) {
            Some(_) => "Choose Selected",
            None => "Choose This Folder",
        };
        let buttons = button_row()
            .child(Button::new("Cancel").on_click(cx.msg(RemoteFolderMsg::Cancel)))
            .child(Button::new(choose).default(true).enabled(!self.loading).on_click(cx.msg(RemoteFolderMsg::Choose)));

        crate::dialog_csd_wrap(olo_kit::words::tr("Choose a Folder"), "armada-host-folders-border", col.child(buttons).into_element(), cx)
    }
}
