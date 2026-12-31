//! Choosing a folder on the connected host: a panel over the daemon's own listing
//! (`Request::FsList`), since the folders an agent or a terminal works in are the host's and
//! this computer's file panel can't see them. As a file panel goes: the folder shown is in a
//! field you can type a path into, Up and Home, the folders by name, a double click to go in,
//! and Choose takes the folder selected, or the one shown when none is. New Folder names a
//! folder in a row of its own at the top, made in the folder shown when Return takes the
//! name, or another row is chosen (`Request::FsMakeFolder`, only inside the host's home).
//! It is then selected, or gone into where the list leaves it out (a name that starts with a
//! dot), so that Choose takes it. A row chosen since stays chosen. A name the host refuses is
//! there to type again. Escape keeps the name it was given, as the file panels' New Folder
//! does.

use std::sync::Arc;

use olo_armada_proto::{DirListing, Request, ResponseData};
use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, IntoElement as _, Painter, ParentElement as _, Styled as _, View, WindowOptions, canvas, div, metrics as m, open_window, px, style, theme,
    widgets::{Button, Cell, CheckBox, Column, ColumnListView, ListModel, StringView, TextControl, TextField, TextFieldEvent, button_row, divider_for, inline_error, text_field},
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
    /// Where it was opened.
    start: String,
    /// Whether the host's daemon makes folders for it (none: not yet said).
    makes_folders: Option<bool>,
    /// A new folder's name, being typed in its row (the first) before it is made.
    naming: Option<Child<TextField>>,
    /// A folder made (its full path), whose folder is being listed again to select it, and
    /// whether to go into it where the list leaves it out.
    made: Option<(String, bool)>,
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
    /// Whether the daemon makes folders.
    Makes(bool),
    NewFolder,
    /// The new folder's name ended.
    NameDone(Named),
    /// The folder made in listing `.0` (its full path), or why not; and how its name, `.3`,
    /// ended.
    FolderMade(u64, Result<String, String>, Named, String),
}

/// How a new folder's name ended.
#[derive(Clone, Copy, PartialEq)]
pub enum Named {
    /// Return: the name typed.
    Return,
    /// Another row chosen: the name typed.
    Elsewhere,
    /// Escape: the name it was given ("New Folder", or the next free one).
    Escape,
}

/// A path joined as the host's are (it is a Linux host's, whatever this computer is).
fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

/// What a host's refusal to list means to the person, where the daemon's words don't say.
fn listing_error(e: String) -> String {
    if e.contains("unknown variant") || e.contains("fs_list") && e.contains("invalid") {
        olo_kit::tr!("This host’s older version of Armada can’t list folders. Choose {} to update Armada or type the folder’s path.", olo_kit::words::menu_path(&["Armada", "Set Up This Host Again…"]))
    } else {
        e
    }
}

/// The path a field holds, given the one put there for the person (`given`: what this picker
/// answered, or a project's folder). That one is taken as it is, since a name can end in a
/// space; one typed or pasted, without the space about it.
pub(crate) fn path_in<'a>(text: &'a str, given: Option<&str>) -> &'a str {
    if given == Some(text) { text } else { text.trim() }
}

/// Older daemons trim both ends of a path. A slash keeps the last
/// folder's trailing spaces inside the path until the host resolves it.
pub(crate) fn host_folder(mut path: String) -> String {
    if path.ends_with(char::is_whitespace) {
        path.push('/');
    }
    path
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
        let mut this = Self {
            conn,
            host_label,
            path,
            listing: None,
            list: ListModel::new(false),
            show_hidden: false,
            loading: false,
            turn: 0,
            error: None,
            on_chosen,
            start: start.clone(),
            makes_folders: None,
            naming: None,
            made: None,
        };
        this.load((!start.trim().is_empty()).then_some(start), cx);
        // (Whether New Folder can be pressed: an older daemon has no such ask.)
        let (conn, messenger) = (this.conn.clone(), cx.messenger());
        olo_kit::app_kit::pool::run(move || {
            if let Ok(ResponseData::DaemonStatus(status)) = conn.call(Request::DaemonStatus) {
                messenger.send(RemoteFolderMsg::Makes(status.fs_make_folder));
            }
        })
        .detach();
        this
    }

    /// Why New Folder can't be pressed here, or none.
    fn no_new_folder(&self) -> Option<String> {
        let host = self.host_label.in_sentence();
        if self.makes_folders == Some(false) {
            return Some(match host {
                Some(name) => olo_kit::tr!("Update Olo on {} to make folders.", name),
                None => olo_kit::tr!("Update Olo on this computer to make folders.").to_owned(),
            });
        }
        let listing = self.listing.as_ref()?;
        let home = listing.home.trim_end_matches('/');
        let inside = listing.path == home || listing.path.strip_prefix(home).is_some_and(|rest| rest.starts_with('/'));
        (!inside).then(|| match host {
            Some(name) => olo_kit::tr!("Folders can be made only inside the home folder on {}.", name),
            None => olo_kit::tr!("Folders can be made only inside the home folder on this computer.").to_owned(),
        })
    }

    /// The listing's rows: its folders, after the new one being named.
    fn row_entry(&self, row: usize) -> Option<&olo_armada_proto::DirEntryInfo> {
        let row = if self.naming.is_some() { row.checked_sub(1)? } else { row };
        self.listing.as_ref()?.entries.get(row)
    }

    fn load(&mut self, path: Option<String>, cx: &mut Cx<Self>) {
        self.turn += 1;
        self.loading = true;
        self.error = None;
        // (Another folder gives up a name being typed: nothing was made yet. And a folder
        // made is selected in the listing asked for it alone.)
        self.naming = None;
        self.made = None;
        let (turn, conn, show_hidden) = (self.turn, self.conn.clone(), self.show_hidden);
        let messenger = cx.messenger();
        olo_kit::app_kit::pool::run(move || {
            let res = match conn.call(Request::FsList { path: path.map(host_folder), show_hidden, with_files: false }) {
                Ok(ResponseData::DirListing(listing)) => Ok(listing),
                Ok(_) => Err(olo_kit::words::tr("The host answered something else than a folder’s listing.").into()),
                Err(e) => Err(listing_error(e)),
            };
            messenger.send(RemoteFolderMsg::Listed(turn, res));
        })
        .detach();
        cx.invalidate();
    }

    /// A row at the top for a new folder's name, `text` in it to edit, all of it selected.
    fn name_folder(&mut self, text: String, cx: &mut Cx<Self>) {
        let field = text_field(cx, |f| f.keeps_enter().name("Name"));
        field.update(cx, |f, cx| {
            let all = text.len();
            f.set_text(text, cx);
            f.set_selection(0..all, cx);
        });
        cx.subscribe(&field, |_: &mut Self, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Entered) {
                cx.send(RemoteFolderMsg::NameDone(Named::Return));
            }
        });
        field.focus(cx);
        self.naming = Some(field);
        self.list.state_mut().selected.clear();
        self.list.state_mut().select(0);
        self.list.reveal(cx, 0);
        cx.invalidate();
    }

    /// The folder selected (its full path).
    fn chosen(&self) -> Option<String> {
        let entry = self.list.state().single().and_then(|row| self.row_entry(row))?;
        Some(join(&self.listing.as_ref()?.path, &entry.name))
    }

    /// The folder Choose would take: the one selected, else the one shown.
    fn target(&self) -> Option<String> {
        self.chosen().or_else(|| self.listing.as_ref().map(|l| l.path.clone()))
    }

    /// The path in the field: the folder shown (before any is, the one it was opened on), or
    /// another typed.
    fn typed(&self, cx: &Cx<Self>) -> String {
        let shown = self.listing.as_ref().map_or(&self.start, |l| &l.path);
        path_in(self.path.read(cx).text(), Some(shown)).to_owned()
    }
}

impl View for RemoteFolderDialog {
    type Message = RemoteFolderMsg;

    fn message(&mut self, msg: RemoteFolderMsg, cx: &mut Cx<Self>) {
        match msg {
            RemoteFolderMsg::Go => {
                let typed = self.typed(cx);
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
                    && let Some(entry) = self.row_entry(row)
                {
                    let inside = join(&listing.path, &entry.name);
                    self.load(Some(inside), cx);
                }
            }
            RemoteFolderMsg::Selected => {
                // (Another row chosen takes the name being typed, as the file panels do.)
                if self.naming.is_some() && self.list.state().single() != Some(0) {
                    return self.message(RemoteFolderMsg::NameDone(Named::Elsewhere), cx);
                }
                cx.invalidate();
            }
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
                        // (The same folder again: the row chosen in it stays chosen.)
                        let chosen = self.chosen().filter(|_| self.listing.as_ref().is_some_and(|l| l.path == listing.path));
                        let made = self.made.take().filter(|_| chosen.is_none());
                        let row = |path: &str| listing.entries.iter().position(|e| join(&listing.path, &e.name) == path);
                        let found = chosen.as_ref().or(made.as_ref().map(|(path, _)| path)).and_then(|path| row(path));
                        self.list.state_mut().selected.clear();
                        self.listing = Some(listing);
                        match (found, made) {
                            (Some(row), made) => {
                                self.list.state_mut().select(row);
                                if made.is_some() {
                                    self.list.reveal(cx, row);
                                    self.list.focus(cx);
                                }
                            }
                            (None, Some((path, true))) => return self.load(Some(path), cx),
                            (None, _) => {}
                        }
                    }
                    // (What was shown stays: a path mistyped is put right where it stands.)
                    Err(e) => self.error = Some(olo_kit::words::of_said(&e)),
                }
                cx.invalidate();
            }
            RemoteFolderMsg::Choose => {
                // (Before any listing came — an older daemon's — the path as typed is the answer.)
                let chosen = self.target().unwrap_or_else(|| self.typed(cx));
                if chosen.is_empty() {
                    return;
                }
                (self.on_chosen)(chosen);
                cx.close_window();
            }
            RemoteFolderMsg::Cancel => cx.close_window(),
            RemoteFolderMsg::Makes(makes) => {
                self.makes_folders = Some(makes);
                cx.invalidate();
            }
            RemoteFolderMsg::NewFolder => {
                if self.loading || self.naming.is_some() || self.no_new_folder().is_some() || self.listing.is_none() {
                    return;
                }
                self.error = None;
                self.name_folder(olo_kit::words::tr("New Folder").to_owned(), cx);
            }
            RemoteFolderMsg::NameDone(ended) => {
                let Some(field) = self.naming.take() else { return };
                self.error = None;
                let given = olo_kit::words::tr("New Folder").to_owned();
                let typed = field.read(cx).text().to_owned();
                // (A name typed is made as it is, or refused when taken; the name given
                // takes the next free one, as the file panels' New Folder does.)
                let (name, exact) = if ended != Named::Escape && !typed.is_empty() && typed != given { (typed, true) } else { (given, false) };
                // (Another row chosen stays chosen, a row higher now this one is gone.)
                let chosen = self.list.state().single().filter(|_| ended == Named::Elsewhere).and_then(|row| row.checked_sub(1));
                self.list.state_mut().selected.clear();
                if let Some(row) = chosen {
                    self.list.state_mut().select(row);
                }
                self.list.focus(cx);
                let Some(dir) = self.listing.as_ref().map(|l| l.path.clone()) else { return cx.invalidate() };
                self.loading = true;
                let (turn, conn, messenger) = (self.turn, self.conn.clone(), cx.messenger());
                olo_kit::app_kit::pool::run(move || {
                    let made = match conn.call(Request::FsMakeFolder { dir, name: name.clone(), exact }) {
                        Ok(ResponseData::FolderMade { path }) => Ok(path),
                        Ok(_) => Err(olo_kit::words::tr("The host gave an unexpected reply.").into()),
                        Err(e) => Err(olo_kit::words::of_said(&e)),
                    };
                    messenger.send(RemoteFolderMsg::FolderMade(turn, made, ended, name));
                })
                .detach();
                cx.invalidate();
            }
            RemoteFolderMsg::FolderMade(turn, made, ended, name) => {
                if turn != self.turn {
                    return;
                }
                self.loading = false;
                match made {
                    Ok(path) => {
                        let dir = path.rsplit_once('/').map_or("/", |(dir, _)| if dir.is_empty() { "/" } else { dir }).to_owned();
                        self.load(Some(dir), cx);
                        self.made = Some((path, ended != Named::Elsewhere));
                    }
                    Err(why) => {
                        self.error = Some(why);
                        // (Unless a row was chosen meanwhile: that is what the person is at.)
                        if ended == Named::Return && self.list.state().single().is_none() {
                            self.name_folder(name, cx);
                        }
                        cx.invalidate();
                    }
                }
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let div_x = divider_for(&["Folder:"]);
        let rows = self.listing.as_ref().map_or(0, |l| l.entries.len()) + usize::from(self.naming.is_some());
        let at_root = self.listing.as_ref().is_none_or(|l| l.parent.is_none());
        let columns = vec![Column::new("Name", 440.0)];
        // (A new folder's name being typed: the field over its row's name, in its frame.)
        let naming = self.naming.as_ref().map(|field| {
            let cell = self.list.cell_bounds(&columns, 0, 0);
            // (Where `icon_text` puts a name: 2 points past the icon, then the cell's inset.)
            let left = px(m::CELL_INSET + 16.0 + 2.0 + m::CELL_INSET - 4.0);
            // Use equal whole-pixel insets so the editor shares the row’s text baseline.
            let scale = cx.scale_factor();
            let inset = px(style::line_pixels(scale) / scale);
            let frame = canvas(|g, b| {
                let p = theme::palette();
                style::fill_rect(g, b, style::c(p.document_background));
                style::frame_rect(g, b, style::c(p.keyboard_navigation));
            })
            .absolute()
            .inset_0();
            div().absolute().left(left).top(inset).bottom(inset).w(cell.size.width - left - px(1.0)).child(frame).child(div().absolute().left(px(4.0)).right(px(1.0)).top_0().bottom_0().child(field))
        });

        let table = ColumnListView::new(cx, "armada-host-folders", &self.list, columns, rows, move |this: &Self, cell: &mut Cell, g: &mut Painter| {
            if this.naming.is_some() && cell.row == 0 {
                cell.icon_text(g, "folder", "", "");
            } else if let Some(entry) = this.row_entry(cell.row) {
                cell.icon_text(g, "folder", "", entry.name.clone());
            }
        })
        .no_header()
        .type_select(|this: &Self, row| this.row_entry(row).map(|e| e.name.clone()).unwrap_or_default().into())
        .empty_text(if self.loading {
            "Reading the folder…"
        } else if self.listing.as_ref().is_some_and(|l| !l.truncated) {
            "No folders in here."
        } else {
            ""
        })
        .on_select(cx.msg(RemoteFolderMsg::Selected))
        .on_open(cx.msg_with(|row: &usize| RemoteFolderMsg::Open(*row)));
        let table = match naming {
            Some(field) => table.over_cell(0, 0, field),
            None => table,
        };

        let said = match &self.listing {
            _ if self.loading => olo_kit::words::tr("Reading the folder…").to_owned(),
            Some(l) if l.truncated && l.entries.len() < DirListing::MAX => olo_kit::tr!("Some folder names can’t be shown.").to_owned(),
            Some(l) if l.truncated => olo_kit::tr!("The first {} folders of more. Type a path to go further in.", l.entries.len()),
            Some(l) => olo_kit::words::count(l.entries.len() as u64, "1 folder", "{n} folders"),
            None => String::new(),
        };

        let mut col = div()
            // (Before the field and the dialog have it: Escape while naming ends the name.)
            .capture_key_down(cx.listener(|v: &mut Self, e: &olo_kit::KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() && v.naming.is_some() {
                    cx.send(RemoteFolderMsg::NameDone(Named::Escape));
                    cx.stop_propagation();
                }
            }))
            .on_window_key_down(cx.listener(|v: &mut Self, e: &olo_kit::KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() && !e.is_held && v.naming.is_none() {
                    cx.stop_propagation();
                    cx.send(RemoteFolderMsg::Cancel);
                }
            }))
            .w_full()
            .flex_1()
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
            // (The list has what the window is taller by: made so by the person, or by an error
            // that has gone since.)
            .child(div().flex_1().min_h(px(264.0)).w_full().child(table))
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

        let choose = match self.list.state().single().and_then(|row| self.row_entry(row)) {
            Some(_) => "Choose Selected",
            None => "Choose This Folder",
        };
        let no_new = self.no_new_folder();
        let mut new_folder = Button::new("New Folder").enabled(no_new.is_none() && !self.loading && self.naming.is_none() && self.listing.is_some()).on_click(cx.msg(RemoteFolderMsg::NewFolder));
        if let Some(why) = no_new {
            new_folder = new_folder.tip(why);
        }
        let buttons = div().flex().flex_row().items_center().justify_between().gap(px(m::SPACING)).w_full().child(new_folder).child(
            button_row()
                .child(Button::new("Cancel").on_click(cx.msg(RemoteFolderMsg::Cancel)))
                .child(Button::new(choose).default(self.naming.is_none()).enabled(!self.loading && self.naming.is_none()).on_click(cx.msg(RemoteFolderMsg::Choose))),
        );

        crate::dialog_csd_wrap(olo_kit::words::tr("Choose a Folder"), "armada-host-folders-border", col.child(buttons).into_element(), cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::test_host::{WAIT, ask, serve, status};
    use olo_armada_proto::{AuthLevel, DirEntryInfo, UserIdentity};

    fn open_picker(sock: std::path::PathBuf, start: String) -> (olo_kit::WindowHandle<RemoteFolderDialog>, std::sync::mpsc::Receiver<String>) {
        let user = UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let opts = WindowOptions::new("Choose a Folder", 520.0, 440.0).dialog().child().fits_content();
        let (chosen, answer) = std::sync::mpsc::channel();
        let window = open_window(opts, move |cx| RemoteFolderDialog::new(conn, crate::HostName::Named("build-box".into()), start, Arc::new(move |path| drop(chosen.send(path))), cx));
        (window, answer)
    }

    /// The picker on the host whose daemon answers at `sock`, its first folder listed.
    fn picker(sock: std::path::PathBuf) -> (olo_kit::WindowHandle<RemoteFolderDialog>, std::sync::mpsc::Receiver<String>) {
        let (window, answer) = open_picker(sock, String::new());
        olo_kit::lint::until_drawn(&window, "the folders", |v, _| v.listing.is_some() && !v.loading && v.makes_folders == Some(true));
        (window, answer)
    }

    #[test]
    fn an_old_hosts_folder_picker_names_the_update_command_and_keeps_the_path() {
        use crate::projects::test_host::{alone_in, drawn_until};
        if !alone_in("de", "remote_folder_dialog::tests::an_old_hosts_folder_picker_names_the_update_command_and_keeps_the_path") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("old-folder-host");
        let sock = dir.join("d.sock");
        let _asked = serve(&sock, |request| match request {
            Request::DaemonStatus => Ok(ResponseData::DaemonStatus(status(false))),
            Request::FsList { .. } => Err(("invalid_request".into(), "unknown variant `fs_list`".into())),
            _ => panic!("unexpected folder request"),
        });
        let path = "/home/zoe/Archive O'Neil";
        let (window, answer) = open_picker(sock, path.into());
        let error = drawn_until(&window, |nodes| nodes.iter().find(|n| n.role == "Error").and_then(|n| n.name.clone())).unwrap();
        let menu = olo_kit::words::menu_path(&["Armada", "Set Up This Host Again…"]);
        assert!(error.contains("Ordner") && error.contains(&menu), "{error}");
        assert!(olo_kit::lint::nodes(&window).iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some(path)));
        assert!(answer.try_recv().is_err());
        window.close();
    }

    /// The folder made is the one Choose takes: gone into where the list leaves it out (its
    /// name starts with a dot), and left alone where another row was chosen as the host made
    /// it. Its name is sent as it was typed. (Faults: Choose took the folder it was made in;
    /// the row chosen since was let go; space at the ends of the name went.)
    #[test]
    fn a_folder_made_is_the_one_chosen_unless_another_is() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("folder-picker-made");
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("src")).unwrap();
        std::fs::create_dir(home.join(".private")).unwrap();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (at, wait) = (home.clone(), std::sync::Mutex::new(wait));
        let _asked = serve(&dir.join("d.sock"), move |request| match request {
            Request::DaemonStatus => Ok(ResponseData::DaemonStatus(olo_armada_proto::DaemonStatus { fs_make_folder: true, ..status(true) })),
            Request::FsList { path, .. } => {
                // Older hosts trim the request before resolving it.
                let path = path.as_deref().map_or(at.clone(), |path| std::path::PathBuf::from(path.trim())).canonicalize().unwrap();
                let mut names: Vec<String> = std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| !n.starts_with('.')).collect();
                names.sort();
                let text = |p: &std::path::Path| p.to_str().unwrap().to_owned();
                Ok(ResponseData::DirListing(DirListing {
                    path: text(&path),
                    parent: path.parent().map(text),
                    home: text(&at),
                    entries: names.into_iter().map(|name| DirEntryInfo { name, is_dir: true }).collect(),
                    truncated: false,
                }))
            }
            Request::FsMakeFolder { dir, name, .. } => {
                let _ = wait.lock().unwrap().recv_timeout(WAIT);
                let path = join(dir, name);
                std::fs::create_dir(&path).unwrap();
                Ok(ResponseData::FolderMade { path })
            }
            _ => Ok(ResponseData::Ok),
        });
        let (window, _answer) = picker(dir.join("d.sock"));
        let make = |name: &'static str| {
            ask(&window, move |v, cx| {
                v.message(RemoteFolderMsg::NewFolder, cx);
                v.naming.as_ref().unwrap().update(cx, |f, cx| f.set_text(name.to_owned(), cx));
                v.message(RemoteFolderMsg::NameDone(Named::Return), cx);
            });
        };
        let chosen = |what: &'static str, path: &std::path::Path| {
            let path = path.to_str().unwrap().to_owned();
            olo_kit::lint::until_drawn(&window, what, move |v, _| !v.loading && v.target().as_deref() == Some(&*path));
        };
        make(" odd ");
        go.send(()).unwrap();
        chosen("the folder made to be selected, by the name typed", &home.join(" odd "));
        ask(&window, |v, cx| {
            v.list.state_mut().selected.clear();
            v.message(RemoteFolderMsg::Selected, cx);
        });

        make("later");
        // (“src”, pressed before the host has answered.)
        ask(&window, |v, cx| {
            let row = v.listing.as_ref().unwrap().entries.iter().position(|e| e.name == "src").unwrap();
            v.list.state_mut().select(row);
            v.message(RemoteFolderMsg::Selected, cx);
        });
        go.send(()).unwrap();
        olo_kit::lint::until_drawn(&window, "the folder made to be listed", |v, _| !v.loading && v.listing.as_ref().unwrap().entries.iter().any(|e| e.name == "later"));
        chosen("the row chosen since to stay so", &home.join("src"));
        ask(&window, |v, cx| {
            v.list.state_mut().selected.clear();
            v.message(RemoteFolderMsg::Selected, cx);
        });

        make(".private ");
        go.send(()).unwrap();
        let from = home.to_str().unwrap().to_owned();
        olo_kit::lint::until_drawn(&window, "the hidden folder", move |v, _| !v.loading && v.listing.as_ref().is_some_and(|listing| listing.path != from));
        assert_eq!(ask(&window, |v, _| v.target()).as_deref(), home.join(".private ").to_str());
        assert!(ask(&window, |v, _| v.chosen().is_none()), "a row is selected in it");
        window.close();
    }

    /// A name the host refuses is there to type again, all of it selected, with why; and
    /// another row chosen instead of Return stays chosen, with only why. (Fault: what was
    /// typed was gone, New Folder to press again.)
    #[test]
    fn a_name_the_host_refuses_is_there_to_type_again() {
        const TAKEN: &str = "There’s already an item named “t” in this folder.";
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("folder-picker");
        let sock = dir.join("d.sock");
        let asked = serve(&sock, |request| match request {
            Request::DaemonStatus => Ok(ResponseData::DaemonStatus(olo_armada_proto::DaemonStatus { fs_make_folder: true, ..status(true) })),
            Request::FsList { .. } => Ok(ResponseData::DirListing(DirListing {
                path: "/home/zoe".into(),
                parent: Some("/home".into()),
                home: "/home/zoe".into(),
                entries: ["src", "t"].map(|name| DirEntryInfo { name: name.into(), is_dir: true }).into(),
                truncated: false,
            })),
            Request::FsMakeFolder { name, .. } if name == "t" => Err(("taken".into(), TAKEN.into())),
            Request::FsMakeFolder { name, .. } => Ok(ResponseData::FolderMade { path: format!("/home/zoe/{name}") }),
            _ => Ok(ResponseData::Ok),
        });
        let (window, answer) = picker(sock);
        let key = |key: &'static str| ask(&window, move |_, cx| cx.headless_key(key)).recv_timeout(WAIT).expect("the display thread takes the key");
        let edited = |text: &'static str, refused: bool| {
            olo_kit::lint::until_drawn(&window, "the name to type", move |v, cx| v.error.is_some() == refused && v.naming.as_ref().is_some_and(|f| f.is_focused(cx) && f.read(cx).text() == text))
        };
        let named = || {
            ask(&window, |v, cx| v.message(RemoteFolderMsg::NewFolder, cx));
            edited(olo_kit::words::tr("New Folder"), false);
            key("t->t");
        };
        named();
        key("enter");
        edited("t", true);
        assert_eq!(ask(&window, |v, _| v.error.clone()).as_deref(), Some(TAKEN));
        key("u->u");
        key("enter");
        olo_kit::lint::until_drawn(&window, "the folder made by the name typed over it", |v, _| v.naming.is_none() && v.error.is_none() && !v.loading);

        named();
        // (“src”, under the row being named.)
        ask(&window, |v, cx| {
            v.list.state_mut().select(1);
            v.message(RemoteFolderMsg::Selected, cx);
        });
        olo_kit::lint::until_drawn(&window, "why, with the row chosen kept", |v, _| v.naming.is_none() && v.error.as_deref() == Some(TAKEN) && v.target().as_deref() == Some("/home/zoe/src"));
        named();
        key("escape");
        olo_kit::lint::until_drawn(&window, "the suggested name to be kept", |v, _| v.naming.is_none() && v.error.is_none() && !v.loading);
        let made: Vec<String> = asked.try_iter().filter_map(|r| if let Request::FsMakeFolder { name, .. } = r { Some(name) } else { None }).collect();
        assert_eq!(made, ["t", "u", "t", olo_kit::words::tr("New Folder")]);
        window.update(|_, cx| drop(cx.headless_key("escape")));
        assert_eq!(answer.recv_timeout(std::time::Duration::from_secs(5)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected), "Escape cancels the picker");
    }
}
