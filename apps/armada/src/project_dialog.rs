//! New Project… and Rename Project… (ARMADA-HOST-12): a project made from a name and a
//! folder on the host, or given another name. The daemon makes its id from its name
//! (`olo_armada_proto::project::project_id`), which the dialog shows as it is typed: what
//! `oa` and an agent's `$OLO_ARMADA_TREE` call it. A folder that isn't there is made only
//! once the person says so, in the dialog.
//!
//! On a host whose daemon is older than projects (`DaemonStatus::projects` false) a project
//! is made as that daemon makes a tree (`Request::TreeCreate`), its folder one that is
//! there; such a daemon can't make a folder, nor rename a project.

use std::sync::Arc;

use olo_armada_proto::project::{checked_name, name_key, project_id};
use olo_armada_proto::{Request, ResponseData, TreeSummary};
use olo_kit::{
    Child, Cx, Element, IntoElement as _, ParentElement as _, Styled as _, View, WindowOptions, div, metrics as m, open_window, px,
    widgets::{Button, StringView, TextControl, TextField, TextFieldEvent, button_row, divider_for, inline_error},
};

use crate::remote_folder_dialog::RemoteFolderDialog;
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
    /// The host's projects as the window knew them: for the id shown as the name is typed,
    /// and a name taken said before the host is asked.
    trees: Vec<TreeSummary>,
    name: Child<TextField>,
    folder: Child<TextField>,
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
    Submit,
    MakeFolder,
    DontMakeFolder,
    Done(Result<(String, Vec<TreeSummary>), Refused>),
    Cancel,
}

impl ProjectDialog {
    pub fn open(conn: Arc<ArmadaConn>, host_label: crate::HostName, home: String, ask: ProjectAsk, projects: bool, trees: Vec<TreeSummary>, on_done: OnProject) {
        let title = match ask {
            ProjectAsk::New => "New Project",
            ProjectAsk::Rename { .. } => "Rename Project",
        };
        open_window(Self::options(title).child(), move |cx| Self::new(conn, host_label, home, ask, projects, trees, on_done, cx));
    }

    /// Its window, `title`'s. Its height its least: what it shows sets it. Fixed: it holds
    /// fields and words only, so it follows them both ways and is as short again once Make
    /// the Folder? is answered. (Fitted alone, it grew for the question and stayed grown.)
    pub(crate) fn options(title: &'static str) -> WindowOptions {
        WindowOptions { fixed: true, ..WindowOptions::new(title, 480.0, 120.0).dialog().fits_content() }
    }

    #[allow(clippy::too_many_arguments)]
    fn new(conn: Arc<ArmadaConn>, host_label: crate::HostName, home: String, ask: ProjectAsk, projects: bool, trees: Vec<TreeSummary>, on_done: OnProject, cx: &mut Cx<Self>) -> Self {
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
        Self { conn, host_label, home, ask, projects, trees, name, folder, busy: false, name_error: None, folder_error: None, error: None, make_asked: None, on_done }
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

    fn submit(&mut self, make_folder: bool, cx: &mut Cx<Self>) {
        if self.busy || (self.make_asked.is_some() && !make_folder) {
            return;
        }
        let name = match checked_name(self.name.read(cx).text()) {
            Ok(name) => name,
            Err(why) => {
                self.name_error = Some(why);
                cx.invalidate();
                return;
            }
        };
        if let Some(other) = self.taken_by(&name) {
            self.name_error = Some(olo_kit::tr!("There’s already a project named “{}” on this host. Choose another name.", other));
            cx.invalidate();
            return;
        }
        let folder = self.folder.read(cx).text().trim().to_owned();
        let request = match &self.ask {
            ProjectAsk::Rename { tree_id, .. } => Ok(Request::ProjectEdit { tree_id: tree_id.clone(), name: Some(name), root_cwd: None, make_folder: false, accent: None }),
            ProjectAsk::New if folder.is_empty() => {
                self.folder_error = Some(olo_kit::words::tr("A project needs a folder on the host.").to_owned());
                cx.invalidate();
                return;
            }
            ProjectAsk::New if self.projects => Ok(Request::ProjectCreate { name, root_cwd: folder, make_folder, accent: None }),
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
        _ => Err(Refused { code: reply.error_code, words: reply.error.unwrap_or_else(|| olo_kit::words::tr("daemon error").into()) }),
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
    let listed = conn.call(Request::FsList { path: Some(path), show_hidden: false, with_files: false });
    let Ok(ResponseData::DirListing(listing)) = listed else {
        return Err(Refused {
            code: Some("invalid_folder".into()),
            words: olo_kit::tr!(
                "There’s no folder {} on this host, and its Olo Agent Armada is older than this app: it can’t make one. Make the folder there, or update the host (Armada ▸ Set Up This Host Again…).",
                folder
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
                let start = self.folder.read(cx).text().trim().to_owned();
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
                self.folder.update(cx, |f, cx| f.set_text(folder, cx));
                self.folder_error = None;
                self.make_asked = None;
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
                    Some("folder_missing") => self.make_asked = Some(self.folder.read(cx).text().trim().to_owned()),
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
        let div_x = divider_for(&["Name:", "Folder:"]);
        let typed = self.name.read(cx).text().to_owned();
        let mut col = div()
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
    use crate::projects::test_host::{comes_to_show, drained, project, serve};
    use olo_armada_proto::{AuthLevel, DirListing, TreeManifest, UserIdentity};
    use std::sync::mpsc;

    /// New Project… on `sock`'s host (one that makes projects, or one from before), its
    /// projects `trees`; and the ids it says were made.
    fn dialog_on(sock: &std::path::Path, projects: bool, trees: Vec<TreeSummary>) -> (olo_kit::WindowHandle<ProjectDialog>, mpsc::Receiver<String>) {
        let user = UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock.to_owned(), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let (made, made_rx) = mpsc::channel();
        let made = std::sync::Mutex::new(made);
        let on_done: OnProject = Arc::new(move |tree_id, _| {
            let _ = made.lock().unwrap().send(tree_id);
        });
        let opts = ProjectDialog::options("New Project");
        let window = olo_kit::open_window(opts, move |cx| ProjectDialog::new(conn, crate::HostName::Named("build-box".into()), "/home/zoe".into(), ProjectAsk::New, projects, trees, on_done, cx));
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
        let (window, made) = dialog_on(&sock, true, vec![project("site", "Site", 0)]);
        typed(&window, " SITE ", "~/src/site");
        // (The words in the person's language, so the test passes in German too.)
        let taken = olo_kit::tr!("There’s already a project named “{}” on this host. Choose another name.", "Site");
        assert!(comes_to_show(&window, &taken), "a name taken isn't said under the name");
        assert!(drained(&asked).is_empty(), "a name taken was asked of the host");
        typed(&window, "Été 2026", "~/src/x");
        assert!(comes_to_show(&window, olo_kit::words::tr("Make Folder")), "a folder that isn't there isn't asked about");
        assert!(made.try_recv().is_err(), "made with no folder");
        window.update(|d, cx| d.message(ProjectMsg::MakeFolder, cx));
        assert_eq!(made.recv_timeout(crate::projects::test_host::WAIT).as_deref(), Ok("été-2026"));
        let creates: Vec<(String, String, bool)> = drained(&asked)
            .into_iter()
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
            Request::FsList { path: Some(path), .. } if path == "/home/zoe/src/x" => Ok(ResponseData::DirListing(DirListing { path: path.clone(), home: "/home/zoe".into(), ..Default::default() })),
            Request::FsList { .. } => Err(("not_found".into(), "no such folder".into())),
            Request::TreeList => Ok(ResponseData::Trees(vec![project("été-2026", "Été 2026", 0)])),
            _ => Ok(ResponseData::Ok),
        });
        let (window, made) = dialog_on(&sock, false, Vec::new());
        typed(&window, "Été 2026", "~/src/x");
        assert_eq!(made.recv_timeout(crate::projects::test_host::WAIT).as_deref(), Ok("été-2026"));
        let manifest: TreeManifest = drained(&asked)
            .into_iter()
            .find_map(|r| match r {
                Request::TreeCreate { manifest } => Some(manifest),
                _ => None,
            })
            .expect("the tree made");
        let defaults: TreeManifest = serde_json::from_value(serde_json::json!({ "tree_id": "", "name": "", "root_cwd": "" })).unwrap();
        assert_eq!((manifest.tree_id.as_str(), manifest.name.as_str(), manifest.root_cwd.as_str()), ("été-2026", "Été 2026", "/home/zoe/src/x"));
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
        let (window, _made) = dialog_on(&sock, true, Vec::new());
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
        window.update(|d, cx| d.message(ProjectMsg::DontMakeFolder, cx));
        let answered = height();
        assert!(!crate::projects::test_host::shows(&window, make), "the question stays after Don’t Make It");
        assert_eq!(answered, first, "the question answered");
        window.close();
    }
}
