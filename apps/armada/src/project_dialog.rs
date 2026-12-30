//! New Project… and Rename Project… (ARMADA-HOST-12): a project made from a name and a
//! folder on the host, or given another name. The daemon makes its id from its name
//! (`olo_armada_proto::project::project_id`), which the dialog shows as it is typed: what
//! `oa` and an agent's `$OLO_ARMADA_TREE` call it. A folder that isn't there is made only
//! once the person says so, in the dialog.
//!
//! On a host whose daemon is older than projects (`DaemonStatus::projects` false) a project
//! is made as that daemon makes a tree (`Request::TreeCreate`), its folder one that is
//! there; such a daemon can't make a folder, nor rename a project.
//!
//! New Project also asks for the project's accent colour, None to begin with, where the
//! host's daemon keeps one (`DaemonStatus::project_accents`); elsewhere, and in Rename
//! Project, it doesn't ask.

use std::sync::Arc;

use olo_armada_proto::project::{checked_name, name_key, project_id};
use olo_armada_proto::{Request, ResponseData, TreeSummary};
use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, IntoElement as _, ParentElement as _, Styled as _, View, WindowOptions, div, metrics as m, open_window, px,
    widgets::{Button, MenuField, StringView, TextControl, TextField, TextFieldEvent, button_row, divider_for, inline_error},
};
use olo_theme::Hue;

use crate::remote_folder_dialog::{RemoteFolderDialog, host_folder, path_in};
use crate::transport::ArmadaConn;
use olo_kit::widgets::WARNING_AMBER;

/// A project made or renamed: its id, and the host's projects as they are now.
pub type OnProject = Arc<dyn Fn(String, Vec<TreeSummary>) + Send + Sync>;

#[derive(Clone)]
pub enum ProjectAsk {
    New,
    /// The project of this id, now called this.
    Rename { tree_id: String, name: String },
}

/// What the host said no with: its code, where it gave one, and its words.
#[derive(Clone)]
pub struct Refused {
    code: Option<String>,
    words: String,
}

impl Refused {
    fn said(words: impl Into<String>) -> Self {
        Self { code: None, words: words.into() }
    }
}

pub struct ProjectDialog {
    conn: Arc<ArmadaConn>,
    host_label: crate::HostName,
    /// The daemon's account's home, for a folder given from `~` to a daemon from before.
    home: String,
    ask: ProjectAsk,
    /// The daemon makes projects (`DaemonStatus::projects`).
    projects: bool,
    /// The daemon keeps a project's accent colour (`DaemonStatus::project_accents`).
    accents: bool,
    /// The accent colour chosen: none, or one of [`COLOURS`] (its place there, from 1).
    accent: usize,
    /// The host's projects as the window knew them: for the id shown as the name is typed,
    /// and a name taken said before the host is asked.
    trees: Vec<TreeSummary>,
    name: Child<TextField>,
    folder: Child<TextField>,
    /// The folder last chosen with Choose….
    chosen: Option<String>,
    busy: bool,
    name_error: Option<String>,
    folder_error: Option<String>,
    error: Option<String>,
    /// The folder the host has no folder of, as typed, while the person is asked whether
    /// to make it.
    make_asked: Option<String>,
    on_done: OnProject,
}

#[derive(Clone)]
pub enum ProjectMsg {
    NameChanged,
    FolderChanged,
    ChooseFolder,
    FolderChosen(String),
    /// Accent colour: a choice of its pop-up (0 for None).
    AccentChosen(usize),
    Submit,
    MakeFolder,
    DontMakeFolder,
    Done(Result<(String, Vec<TreeSummary>), Refused>),
    Cancel,
}

/// The accent colours New Project offers after None, in the menus' order.
const COLOURS: [Hue; 3] = [Hue::Teal, Hue::Purple, Hue::Pink];

impl ProjectDialog {
    #[allow(clippy::too_many_arguments)]
    pub fn open(conn: Arc<ArmadaConn>, host_label: crate::HostName, home: String, ask: ProjectAsk, projects: bool, accents: bool, trees: Vec<TreeSummary>, on_done: OnProject) {
        let title = match ask {
            ProjectAsk::New => "New Project",
            ProjectAsk::Rename { .. } => "Rename Project",
        };
        open_window(Self::options(title).child(), move |cx| Self::new(conn, host_label, home, ask, projects, accents, trees, on_done, cx));
    }

    /// Its window, `title`'s. Its height its least: what it shows sets it. Fixed: it holds
    /// fields and words only, so it follows them both ways and is as short again once Make
    /// the Folder? is answered. (Fitted alone, it grew for the question and stayed grown.)
    pub(crate) fn options(title: &'static str) -> WindowOptions {
        WindowOptions { fixed: true, ..WindowOptions::new(title, 480.0, 120.0).dialog().fits_content() }
    }

    #[allow(clippy::too_many_arguments)]
    fn new(conn: Arc<ArmadaConn>, host_label: crate::HostName, home: String, ask: ProjectAsk, projects: bool, accents: bool, trees: Vec<TreeSummary>, on_done: OnProject, cx: &mut Cx<Self>) -> Self {
        let first = match &ask {
            ProjectAsk::New => String::new(),
            ProjectAsk::Rename { name, .. } => name.clone(),
        };
        let name = cx.new_view(|_| TextField::new().name("Name").hint("e.g. Website").with_text(first));
        let folder = cx.new_view(|_| TextField::new().name("Folder").hint("A folder on the host, e.g. ~/src/website"));
        cx.subscribe(&name, |this, ev: &TextFieldEvent, cx| match ev {
            TextFieldEvent::Changed | TextFieldEvent::Typed(_) => this.message(ProjectMsg::NameChanged, cx),
            TextFieldEvent::Entered => this.message(ProjectMsg::Submit, cx),
        });
        cx.subscribe(&folder, |this, ev: &TextFieldEvent, cx| match ev {
            TextFieldEvent::Changed | TextFieldEvent::Typed(_) => this.message(ProjectMsg::FolderChanged, cx),
            TextFieldEvent::Entered => this.message(ProjectMsg::Submit, cx),
        });
        name.focus(cx);
        Self { conn, host_label, home, ask, projects, accents, accent: 0, trees, name, folder, chosen: None, busy: false, name_error: None, folder_error: None, error: None, make_asked: None, on_done }
    }

    /// Whether it asks for an accent colour: a new project, on a host that keeps one.
    fn asks_accent(&self) -> bool {
        matches!(self.ask, ProjectAsk::New) && self.projects && self.accents
    }

    /// The accent colour chosen, by the host's name for it: none for None.
    fn accent_chosen(&self) -> Option<String> {
        let hue = COLOURS.get(self.accent.checked_sub(1)?).filter(|_| self.asks_accent())?;
        Some(hue.name().to_lowercase())
    }

    /// The project being renamed, if one is.
    fn renamed(&self) -> Option<&str> {
        match &self.ask {
            ProjectAsk::Rename { tree_id, .. } => Some(tree_id),
            ProjectAsk::New => None,
        }
    }

    /// Another project of the host's with `name` (by its key), as the window knew them.
    fn taken_by(&self, name: &str) -> Option<String> {
        let key = name_key(name);
        self.trees.iter().find(|t| Some(t.tree_id.as_str()) != self.renamed() && name_key(&t.name) == key).map(|t| t.name.clone())
    }

    /// The id the project would have, as the window can tell (the host's own says, once made).
    fn id_to_be(&self, name: &str) -> String {
        project_id(name, |id| self.trees.iter().any(|t| t.tree_id == id))
    }

    fn folder_typed(&self, cx: &Cx<Self>) -> String {
        path_in(self.folder.read(cx).text(), self.chosen.as_deref()).to_owned()
    }

    fn submit(&mut self, make_folder: bool, cx: &mut Cx<Self>) {
        if self.busy || (self.make_asked.is_some() && !make_folder) {
            return;
        }
        let name = match checked_name(self.name.read(cx).text()) {
            Ok(name) => name,
            Err(why) => {
                self.name_error = Some(olo_kit::words::of_said(&why));
                cx.invalidate();
                return;
            }
        };
        if let Some(other) = self.taken_by(&name) {
            self.name_error = Some(olo_kit::tr!("There’s already a project named “{}” on this host. Choose another name.", other));
            cx.invalidate();
            return;
        }
        let folder = self.folder_typed(cx);
        let request = match &self.ask {
            ProjectAsk::Rename { tree_id, .. } => Ok(Request::ProjectEdit { tree_id: tree_id.clone(), name: Some(name), root_cwd: None, make_folder: false, accent: None }),
            ProjectAsk::New if folder.is_empty() => {
                self.folder_error = Some(olo_kit::words::tr("A project needs a folder on the host.").to_owned());
                cx.invalidate();
                return;
            }
            ProjectAsk::New if self.projects => Ok(Request::ProjectCreate { name, root_cwd: host_folder(folder), make_folder, accent: self.accent_chosen() }),
            ProjectAsk::New => Err((name, folder)),
        };
        self.busy = true;
        self.error = None;
        self.make_asked = None;
        cx.invalidate();
        let conn = self.conn.clone();
        let messenger = cx.messenger();
        let (taken, home): (Vec<String>, String) = (self.trees.iter().map(|t| t.tree_id.clone()).collect(), self.home.clone());
        olo_kit::app_kit::pool::run(move || {
            let done = match request {
                Ok(request) => asked(&conn, request),
                Err((name, folder)) => made_as_a_tree(&conn, &name, &folder, &home, &taken),
            };
            messenger.send(ProjectMsg::Done(done));
        })
        .detach();
    }
}

/// `request` (a project made or changed) asked of the host: the project's id and the host's
/// projects, or its refusal.
fn asked(conn: &ArmadaConn, request: Request) -> Result<(String, Vec<TreeSummary>), Refused> {
    let reply = conn.call_reply(request).map_err(Refused::said)?;
    match reply.data {
        Some(ResponseData::Project { tree_id, trees }) if reply.ok => Ok((tree_id, trees)),
        _ if reply.ok => Err(Refused::said(olo_kit::words::tr("The host answered something else than the project."))),
        _ => Err(Refused { code: reply.error_code, words: reply.error.as_deref().map(olo_kit::words::of_said).unwrap_or_else(|| olo_kit::words::tr("daemon error").into()) }),
    }
}

/// A project made on a daemon from before projects: as it makes a tree, by the id made from
/// its name, in a folder that is there (it can't make one).
fn made_as_a_tree(conn: &ArmadaConn, name: &str, folder: &str, home: &str, taken: &[String]) -> Result<(String, Vec<TreeSummary>), Refused> {
    let path = match folder {
        "~" => home.to_owned(),
        _ if folder.starts_with("~/") => format!("{}/{}", home.trim_end_matches('/'), &folder[2..]),
        _ => folder.to_owned(),
    };
    let listed = conn.call(Request::FsList { path: Some(host_folder(path)), show_hidden: false, with_files: false });
    let Ok(ResponseData::DirListing(listing)) = listed else {
        return Err(Refused {
            code: Some("invalid_folder".into()),
            words: olo_kit::tr!(
                "Armada couldn’t find the folder {} on this host. The host’s older version of Armada can’t create it. Create the folder on the host or choose {} to update Armada.",
                folder,
                olo_kit::words::menu_path(&["Armada", "Set Up This Host Again…"])
            ),
        });
    };
    let tree_id = project_id(name, |id| taken.iter().any(|t| t == id));
    // (Through serde, for the defaults a daemon reads a manifest with: redaction on, its
    // stagger and its retention, which `Default` would make zero.)
    let manifest = serde_json::from_value(serde_json::json!({ "tree_id": tree_id, "name": name, "root_cwd": listing.path })).map_err(|e| Refused::said(e.to_string()))?;
    conn.call(Request::TreeCreate { manifest }).map_err(Refused::said)?;
    match conn.call(Request::TreeList) {
        Ok(ResponseData::Trees(trees)) => Ok((tree_id, trees)),
        _ => Ok((tree_id, Vec::new())),
    }
}

impl View for ProjectDialog {
    type Message = ProjectMsg;

    fn message(&mut self, msg: ProjectMsg, cx: &mut Cx<Self>) {
        match msg {
            ProjectMsg::NameChanged => {
                self.name_error = None;
                self.error = None;
                cx.invalidate();
            }
            ProjectMsg::FolderChanged => {
                if self.folder_error.is_some() || self.make_asked.is_some() || self.error.is_some() {
                    self.folder_error = None;
                    self.make_asked = None;
                    self.error = None;
                    cx.invalidate();
                }
            }
            ProjectMsg::ChooseFolder => {
                let start = self.folder_typed(cx);
                let messenger = cx.messenger();
                RemoteFolderDialog::open(
                    self.conn.clone(),
                    self.host_label.clone(),
                    start,
                    Arc::new(move |folder| {
                        messenger.send(ProjectMsg::FolderChosen(folder));
                    }),
                );
            }
            ProjectMsg::FolderChosen(folder) => {
                self.chosen = Some(folder.clone());
                self.folder.update(cx, |f, cx| f.set_text(folder, cx));
                self.folder_error = None;
                self.make_asked = None;
                cx.invalidate();
            }
            ProjectMsg::AccentChosen(i) => {
                self.accent = i.min(COLOURS.len());
                cx.invalidate();
            }
            ProjectMsg::Submit => self.submit(false, cx),
            ProjectMsg::MakeFolder => self.submit(true, cx),
            ProjectMsg::DontMakeFolder => {
                self.make_asked = None;
                self.folder.focus(cx);
                cx.invalidate();
            }
            ProjectMsg::Done(Ok((tree_id, trees))) => {
                self.busy = false;
                (self.on_done)(tree_id, trees);
                cx.close_window();
            }
            ProjectMsg::Done(Err(refused)) => {
                self.busy = false;
                // (Each said by what it is about: the name under the name, the folder under
                // the folder; a folder not there asked about, there.)
                match refused.code.as_deref() {
                    Some("invalid_name" | "name_taken") => self.name_error = Some(refused.words),
                    Some("folder_missing") => self.make_asked = Some(self.folder_typed(cx)),
                    Some("invalid_folder" | "not_a_folder" | "folder_unreadable" | "folder_unmade") => self.folder_error = Some(refused.words),
                    _ => self.error = Some(refused.words),
                }
                cx.invalidate();
            }
            ProjectMsg::Cancel => cx.close_window(),
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let new = matches!(self.ask, ProjectAsk::New);
        let asks_accent = self.asks_accent();
        // (The fields start after the longest label shown.)
        let div_x = if asks_accent { divider_for(&["Name:", "Folder:", "Accent color:"]) } else { divider_for(&["Name:", "Folder:"]) };
        let typed = self.name.read(cx).text().to_owned();
        let mut col = div()
            .on_window_key_down(cx.listener(|v: &mut Self, e: &olo_kit::KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() && !e.is_held {
                    cx.stop_propagation();
                    cx.send(if v.make_asked.is_some() { ProjectMsg::DontMakeFolder } else { ProjectMsg::Cancel });
                }
            }))
            .w_full()
            .flex()
            .flex_col()
            .gap(px(m::STACK))
            .p(px(m::WINDOW_INSET))
            .child(TextControl::new(cx, &self.name).label("Name:").divider(div_x).error(self.name_error.is_some()));
        // (Under the name, set close to it as its note: why it can't be, or the id it makes,
        // which `oa` and the project's agents call it.)
        let under_name = match (&self.name_error, &self.ask) {
            (Some(why), _) => inline_error(why.clone()),
            (None, ProjectAsk::Rename { tree_id, .. }) => StringView::new(olo_kit::tr!("Its id, for oa, stays {}.", tree_id)).small(true).dim(true).cut(true).into_element(),
            (None, ProjectAsk::New) if typed.trim().is_empty() => StringView::new("Its id, for oa, is made from its name.").small(true).dim(true).cut(true).into_element(),
            (None, ProjectAsk::New) => StringView::new(olo_kit::tr!("Its id, for oa: {}", self.id_to_be(&typed))).small(true).dim(true).cut(true).into_element(),
        };
        col = col.child(div().pl(px(div_x)).mt(px(m::TIGHT - m::STACK)).w_full().child(under_name));
        if new {
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(m::TIGHT))
                    .w_full()
                    .child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.folder).label("Folder:").divider(div_x).error(self.folder_error.is_some())))
                    .child(Button::new("Choose…").height(m::CONTROL_HEIGHT).enabled(!self.busy).on_click(cx.msg(ProjectMsg::ChooseFolder))),
            );
            if let Some(why) = &self.folder_error {
                col = col.child(div().pl(px(div_x)).mt(px(m::TIGHT - m::STACK)).w_full().child(inline_error(why.clone())));
            }
        }
        if asks_accent {
            let palette = olo_kit::theme::palette();
            let options = std::iter::once("None").chain(COLOURS.iter().map(|hue| hue.name())).map(Into::into).collect();
            let swatches = std::iter::once(None).chain(COLOURS.iter().map(|&hue| Some((palette.hue(hue), crate::accent::said(hue))))).collect();
            let field = MenuField::new("project-accent", options, self.accent)
                .label("Accent color:")
                .divider(div_x)
                .swatches(swatches)
                .enabled(!self.busy)
                .on_change(cx.msg_with(|i: &usize| ProjectMsg::AccentChosen(*i)));
            col = col.child(div().flex().flex_row().w_full().child(field));
        }
        if let Some(folder) = &self.make_asked {
            let actions =
                button_row().child(Button::new("Don’t Make It").on_click(cx.msg(ProjectMsg::DontMakeFolder))).child(Button::new("Make Folder").default(true).on_click(cx.msg(ProjectMsg::MakeFolder)));
            col = col.child(crate::beos_alert_card(
                "make-project-folder",
                "warning",
                WARNING_AMBER,
                olo_kit::tr!("Make the folder {}?", folder),
                vec![
                    StringView::new(match self.host_label.in_sentence() {
                        Some(host) => olo_kit::tr!("There’s no folder {} on {} yet. It is made, with any folders above it, and the project works there.", folder, host),
                        None => olo_kit::tr!("There’s no folder {} on this computer yet. It is made, with any folders above it, and the project works there.", folder),
                    })
                    .small(true)
                    .dim(true)
                    .wrap(true)
                    .into_element(),
                ],
                actions,
            ));
        }
        if let Some(err) = &self.error {
            col = col.child(inline_error(err.clone()));
        }
        let (doing, done) = if new { ("Creating…", "Create Project") } else { ("Renaming…", "Rename") };
        let buttons = button_row().child(Button::new("Cancel").on_click(cx.msg(ProjectMsg::Cancel))).child(
            Button::new(if self.busy { doing } else { done })
                .default(self.make_asked.is_none())
                .enabled(!self.busy && self.make_asked.is_none())
                .on_click(cx.msg(ProjectMsg::Submit)),
        );
        let title = if new { olo_kit::words::tr("New Project") } else { olo_kit::words::tr("Rename Project") };
        crate::dialog_csd_wrap(title, "project-dialog-border", col.child(buttons).into_element(), cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::test_host::{comes_to_show, project, serve};
    use olo_armada_proto::{AuthLevel, DirListing, TreeManifest, UserIdentity};
    use std::sync::mpsc;

    /// A project dialog on the private host and the IDs it reports.
    fn dialog_on(sock: &std::path::Path, ask: ProjectAsk, projects: bool, accents: bool, trees: Vec<TreeSummary>) -> (olo_kit::WindowHandle<ProjectDialog>, mpsc::Receiver<String>) {
        let user = UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock.to_owned(), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let (made, made_rx) = mpsc::channel();
        let made = std::sync::Mutex::new(made);
        let on_done: OnProject = Arc::new(move |tree_id, _| {
            let _ = made.lock().unwrap().send(tree_id);
        });
        let opts = ProjectDialog::options(match ask {
            ProjectAsk::New => "New Project",
            ProjectAsk::Rename { .. } => "Rename Project",
        });
        let window = olo_kit::open_window(opts, move |cx| ProjectDialog::new(conn, crate::HostName::Named("build-box".into()), "/home/zoe".into(), ask, projects, accents, trees, on_done, cx));
        (window, made_rx)
    }

    /// The name and folder typed and Create pressed, not waited for: made, the dialog closes
    /// itself, and can before it draws (`ask`). Each caller waits for what it shows or
    /// reports.
    fn typed(window: &olo_kit::WindowHandle<ProjectDialog>, name: &'static str, folder: &'static str) {
        window.update(move |d, cx| {
            d.name.update(cx, |f, cx| f.set_text(name, cx));
            d.folder.update(cx, |f, cx| f.set_text(folder, cx));
            d.message(ProjectMsg::Submit, cx);
        });
    }

    #[test]
    fn new_and_renamed_projects_refuse_bad_names_in_german() {
        use crate::projects::test_host::{alone_in, ask};
        use olo_armada_proto::project::MAX_NAME_LETTERS;
        if !alone_in("de", "project_dialog::tests::new_and_renamed_projects_refuse_bad_names_in_german") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("project-names");
        let sock = dir.join("d.sock");
        let asked = serve(&sock, |_| Ok(ResponseData::Ok));
        for task in [ProjectAsk::New, ProjectAsk::Rename { tree_id: "site".into(), name: "Site".into() }] {
            let (window, _made) = dialog_on(&sock, task, true, false, vec![project("site", "Site", 0)]);
            for (name, reason) in [
                (" ".to_owned(), "braucht einen Namen".to_owned()),
                ("A\u{7}B".to_owned(), "Steuerzeichen".to_owned()),
                ("x".repeat(MAX_NAME_LETTERS + 1), format!("höchstens {MAX_NAME_LETTERS} Zeichen")),
            ] {
                ask(&window, move |d, cx| {
                    d.name.update(cx, |field, cx| field.set_text(name, cx));
                    d.message(ProjectMsg::Submit, cx);
                });
                let error = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Error").and_then(|n| n.name);
                assert!(error.as_deref().is_some_and(|s| s.contains(&reason)), "expected {reason}, saw {error:?}");
            }
            window.close();
        }
        assert!(asked.try_recv().is_err(), "an invalid project name reached the host");
    }

    #[test]
    fn a_missing_folder_on_an_older_host_names_the_menu_action_in_german() {
        use crate::projects::test_host::{alone_in, drawn_until};
        if !alone_in("de", "project_dialog::tests::a_missing_folder_on_an_older_host_names_the_menu_action_in_german") {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("old-project-host");
        let sock = dir.join("old.sock");
        let asked = serve(&sock, |_| Err(("not_found".into(), "no such folder".into())));
        let (window, made) = dialog_on(&sock, ProjectAsk::New, false, false, Vec::new());
        let folder = "~/src/Archive O'Neil";
        typed(&window, "Site", folder);
        let error = drawn_until(&window, |nodes| nodes.iter().find(|n| n.role == "Error").and_then(|n| n.name.clone())).unwrap();
        let menu = olo_kit::words::menu_path(&["Armada", "Set Up This Host Again…"]);
        assert!(error.contains(folder) && error.contains(&menu), "{error}");
        assert!(matches!(asked.try_recv(), Ok(Request::FsList { .. })));
        assert!(asked.try_recv().is_err() && made.try_recv().is_err());
        window.close();
    }

    /// A project is made as its host makes one: from its name and its folder by a daemon
    /// that knows projects (a folder that isn't there made only once the person says so),
    /// and as a tree, with a manifest's own defaults, by one from before; a name another
    /// project has is said under the name, and nothing is asked.
    #[test]
    fn a_project_is_made_as_its_host_makes_one() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("new-project-test");

        // A daemon that makes projects; ~/src/x isn't there till it's made.
        let sock = dir.join("new.sock");
        let asked = serve(&sock, |request| match request {
            Request::ProjectCreate { make_folder: false, .. } => Err(("folder_missing".into(), "There’s no folder ~/src/x on this host.".into())),
            Request::ProjectCreate { make_folder: true, .. } => Ok(ResponseData::Project { tree_id: "été-2026".into(), trees: vec![project("site", "Site", 0), project("été-2026", "Été 2026", 0)] }),
            _ => Ok(ResponseData::Ok),
        });
        let (window, made) = dialog_on(&sock, ProjectAsk::New, true, true, vec![project("site", "Site", 0)]);
        typed(&window, " SITE ", "~/src/site");
        // (The words in the person's language, so the test passes in German too.)
        let taken = olo_kit::tr!("There’s already a project named “{}” on this host. Choose another name.", "Site");
        assert!(comes_to_show(&window, &taken), "a name taken isn't said under the name");
        assert!(matches!(asked.try_recv(), Err(mpsc::TryRecvError::Empty)), "a name taken was asked of the host");
        typed(&window, "Été 2026", "~/src/x");
        assert!(comes_to_show(&window, olo_kit::words::tr("Make Folder")), "a folder that isn't there isn't asked about");
        assert!(made.try_recv().is_err(), "made with no folder");
        window.update(|d, cx| d.message(ProjectMsg::MakeFolder, cx));
        assert_eq!(made.recv_timeout(crate::projects::test_host::WAIT).as_deref(), Ok("été-2026"));
        let creates: Vec<(String, String, bool)> = asked
            .try_iter()
            .filter_map(|r| match r {
                Request::ProjectCreate { name, root_cwd, make_folder, .. } => Some((name, root_cwd, make_folder)),
                _ => None,
            })
            .collect();
        assert_eq!(creates, [("Été 2026".to_owned(), "~/src/x".to_owned(), false), ("Été 2026".to_owned(), "~/src/x".to_owned(), true)]);
        // (Made, the dialog has closed itself.)

        // A daemon from before projects: its tree made, in the folder it lists.
        let sock = dir.join("old.sock");
        let asked = serve(&sock, |request| match request {
            Request::FsList { path: Some(path), .. } => Ok(ResponseData::DirListing(DirListing { path: path.trim().trim_end_matches('/').to_owned(), home: "/home/zoe".into(), ..Default::default() })),
            Request::FsList { .. } => Err(("not_found".into(), "no such folder".into())),
            Request::TreeList => Ok(ResponseData::Trees(vec![project("été-2026", "Été 2026", 0)])),
            _ => Ok(ResponseData::Ok),
        });
        let (window, made) = dialog_on(&sock, ProjectAsk::New, false, false, Vec::new());
        window.update(|d, cx| {
            d.name.update(cx, |f, cx| f.set_text("Été 2026", cx));
            d.message(ProjectMsg::FolderChosen("~/src/x ".into()), cx);
            d.message(ProjectMsg::Submit, cx);
        });
        assert_eq!(made.recv_timeout(crate::projects::test_host::WAIT).as_deref(), Ok("été-2026"));
        let manifest: TreeManifest = asked
            .try_iter()
            .find_map(|r| match r {
                Request::TreeCreate { manifest } => Some(manifest),
                _ => None,
            })
            .expect("the tree made");
        let defaults: TreeManifest = serde_json::from_value(serde_json::json!({ "tree_id": "", "name": "", "root_cwd": "" })).unwrap();
        assert_eq!((manifest.tree_id.as_str(), manifest.name.as_str(), manifest.root_cwd.as_str()), ("été-2026", "Été 2026", "/home/zoe/src/x "));
        assert!(
            manifest.redaction_enabled && manifest.retention_days == defaults.retention_days && manifest.default_stagger_ms == defaults.default_stagger_ms,
            "made without a manifest's defaults: {manifest:?}"
        );
    }

    /// New Project grows for Make the Folder? and is as short as it was once the question is
    /// answered Don’t Make It. (Fault: it grew for the question and stayed grown, the room
    /// the question took left empty under its buttons.)
    #[test]
    fn new_project_is_as_short_again_once_its_question_is_answered() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("new-project-size");
        let sock = dir.join("new.sock");
        let _asked = serve(&sock, |request| match request {
            Request::ProjectCreate { .. } => Err(("folder_missing".into(), "There’s no folder ~/src/x on this host.".into())),
            _ => Ok(ResponseData::Ok),
        });
        let (window, made) = dialog_on(&sock, ProjectAsk::New, true, true, Vec::new());
        let height = || {
            olo_kit::lint::settle(&window);
            crate::projects::test_host::ask(&window, |_, cx| f32::from(cx.viewport_size().height))
        };
        let first = height();
        typed(&window, "Site", "~/src/x");
        // (The button's name in the person's language, so the test passes in German too.)
        let make = olo_kit::words::tr("Make Folder");
        assert!(comes_to_show(&window, make), "a folder that isn't there isn't asked about");
        let asking = height();
        assert!(asking > first + 40.0, "asking, the window is {asking} tall; {first} before");
        crate::projects::test_host::ask(&window, |_, cx| cx.headless_key("escape")).recv_timeout(crate::projects::test_host::WAIT).unwrap();
        let answered = height();
        assert!(!crate::projects::test_host::shows(&window, make), "the question stays after Don’t Make It");
        assert_eq!(answered, first, "the question answered");
        window.update(|_, cx| drop(cx.headless_key("escape")));
        assert_eq!(made.recv_timeout(std::time::Duration::from_secs(5)), Err(mpsc::RecvTimeoutError::Disconnected), "Escape cancels New Project");
    }

    /// New Project asks for an accent colour on a host that keeps them, with None chosen
    /// as it opens, and sends the colour chosen; on a host that makes projects but keeps no
    /// colours it doesn't ask, and sends none. (Faults it would catch: a colour chosen and
    /// not sent, one sent though None was left chosen, and the field offered by a host that
    /// would answer as if it had kept the colour.)
    #[test]
    fn new_project_sends_the_accent_colour_chosen_where_its_host_keeps_one() {
        use crate::projects::test_host::{choose, open_field, read_menu};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("new-project-accent");
        let field = olo_kit::words::label_name(olo_kit::words::tr("Accent color:")).to_owned();
        for (i, (keeps, chosen, sent)) in [(true, Some("1"), Some("teal")), (true, None, None), (false, None, None)].into_iter().enumerate() {
            let sock = dir.join(format!("{i}.sock"));
            let asked = serve(&sock, |request| match request {
                Request::ProjectCreate { name, .. } => Ok(ResponseData::Project { tree_id: "site".into(), trees: vec![project("site", name, 0)] }),
                _ => Ok(ResponseData::Ok),
            });
            let (window, made) = dialog_on(&sock, ProjectAsk::New, true, keeps, Vec::new());
            crate::projects::test_host::ask(&window, |_, _| ());
            let value = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(field.as_str())).map(|n| n.value.unwrap_or_default());
            if !keeps {
                assert_eq!(value, None, "a host that keeps no colours is asked for one");
            } else {
                assert_eq!(value.as_deref(), Some(olo_kit::words::tr("None")), "the field doesn't open on None");
                if let Some(row) = chosen {
                    let menu = open_field(&window, &field).expect("the field opened no menu");
                    let tr = olo_kit::words::tr;
                    assert_eq!(read_menu(&menu), [format!("✓ {}", tr("None")), tr("Teal").to_owned(), tr("Purple").to_owned(), tr("Pink").to_owned()]);
                    assert!(choose(&window, row), "Teal can't be chosen");
                    assert!(comes_to_show(&window, olo_kit::words::tr("Teal")), "the field doesn't show Teal once it is chosen");
                }
            }
            typed(&window, "Site", "~/src/site");
            assert_eq!(made.recv_timeout(crate::projects::test_host::WAIT).as_deref(), Ok("site"));
            let accents: Vec<Option<String>> = asked
                .try_iter()
                .filter_map(|r| match r {
                    Request::ProjectCreate { accent, .. } => Some(accent),
                    _ => None,
                })
                .collect();
            assert_eq!(accents, [sent.map(str::to_owned)], "case {i}");
        }
    }
}
