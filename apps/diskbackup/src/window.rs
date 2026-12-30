//! DiskBackup's main window, built on the shared [`olo_diskbackup_ui`] crate
//! (shared with Olo Rex's per-host Backups tab in Preferences).
//!
//! Keeps desktop-specific capabilities here: native menu bar, Edit ▸ Undo /
//! Redo history, local FilePanel folder pickers, Google Drive setup window,
//! and live inotify tracking of the local DiskBackup service.

use std::{path::PathBuf, rc::Rc};

use olo_diskbackup_ui::{
    BackupAct, BackupMode, apply_settings_act, ui,
    words::{DESTINATION, TABS, busy_with, delete_confirm_message, disconnect_confirm_message, erase_all_confirm_message, patterns_of, validate_full_confirm_message},
};
use olo_kit::{
    Child, Cx, Element, Menu, MenuBar, ParentElement as _, SharedString, Styled as _, View, div,
    file_panel::{self, FilePanel, PanelResult},
    metrics as m, px, style, theme,
    undo::{History, Purpose},
    widgets::{Button, ListModel, StringView, TabView, TextField, TextFieldEvent, open_alert, text_field},
};
use olo_protocol::diskbackup::{Request, Settings, SnapshotInfo, Stage, State, Target};

use crate::{
    app::{Changed, Msg, keep_in_passwords, put_back, step_name, tilde},
    target::{self, Where},
};

/// What the main window is told: by the hub, its workers, its alerts and
/// its panels.
pub enum WinMsg {
    /// The state or the settings changed (the files, followed): as read.
    Changed(Settings, State),
    /// Something done in the background: what to say (an error if Err).
    Note(Result<String, String>),
    /// This computer's backups, from the service (None: service hasn't read them yet).
    Snapshots(Option<Result<Vec<SnapshotInfo>, String>>),
    /// Where backups go, looked at (its disk's space, or Google's answer).
    Where(Target, Result<Where, String>),
    /// Asked of the service, once the person said so.
    Ask(Request),
    /// Disconnect Google Drive: the person said so.
    Disconnect,
    /// Back up to this folder (chosen).
    SetUpFolder(PathBuf),
    /// Back this folder up too (chosen).
    AddFolder(PathBuf),
    /// Google Drive was set up (the setup window, or its agent).
    SetUp,
    /// Action emitted by the shared DiskBackup UI.
    Act(BackupAct),
}

pub struct MainWindow {
    pub settings: Settings,
    /// Edit ▸ Undo and Redo of the settings changed here.
    history: History<Changed>,
    pub state: State,
    /// What was last said (and whether it's an error).
    note: Option<(String, bool)>,
    /// Setting up, or keeping the key: a worker is on it.
    busy: bool,
    /// This computer's backups (None: being asked).
    snapshots: Option<Result<Vec<SnapshotInfo>, String>>,
    /// Where backups go, as last looked at (None inside: looking).
    where_: Option<(Target, Option<Result<Where, String>>)>,
    tab: usize,
    patterns: Child<TextField>,
    /// The Backups tab's list (several may be chosen, to delete).
    list: ListModel,
    /// Drawn for the layout lint: nothing asked of the service or looked at.
    lint: bool,
}

impl MainWindow {
    pub fn new(cx: &mut Cx<Self>) -> MainWindow {
        let w = MainWindow::with(Settings::load(), State::load(), false, cx);
        w.load_snapshots(cx);
        w
    }

    /// For the layout lint: `settings` and `state` as given, no backups listed,
    /// nothing watched or asked.
    #[cfg(test)]
    pub fn for_lint(settings: Settings, state: State, cx: &mut Cx<Self>) -> MainWindow {
        let mut w = MainWindow::with(settings, state, true, cx);
        w.snapshots = Some(Ok(Vec::new()));
        w
    }

    fn with(settings: Settings, state: State, lint: bool, cx: &mut Cx<Self>) -> MainWindow {
        let now = settings.excludes.join(", ");
        let patterns = text_field(cx, |f| f.hint("~/Videos/raw, **/*.iso").with_text(now));
        cx.subscribe(&patterns, |w: &mut MainWindow, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Changed) {
                let typed = patterns_of(w.patterns.read(cx).text());
                w.change(|s| s.excludes = typed, cx);
            }
        });
        MainWindow { settings, history: History::default(), state, note: None, busy: false, snapshots: None, where_: None, tab: 0, patterns, list: ListModel::new(true), lint }
    }

    fn mode(&self) -> BackupMode {
        BackupMode::Desktop { home: target::home().display().to_string() }
    }

    fn load_snapshots(&self, cx: &mut Cx<Self>) {
        if self.lint {
            return;
        }
        cx.work(
            || match olo_protocol::diskbackup::call(&Request::Snapshots) {
                Ok(olo_protocol::diskbackup::Reply::Snapshots { read: false, .. }) => None,
                Ok(olo_protocol::diskbackup::Reply::Snapshots { snapshots, .. }) => Some(Ok(snapshots)),
                Ok(other) => Some(Err(olo_kit::tr!("the service answered {}", format!("{:?}", other)))),
                Err(e) => Some(Err(e)),
            },
            WinMsg::Snapshots,
        );
    }

    fn settings_changed(&mut self, cx: &mut Cx<Self>) {
        if self.tab == DESTINATION {
            self.look_at_target(false, cx);
        }
        let now = self.settings.excludes.clone();
        if patterns_of(self.patterns.read(cx).text()) != now {
            self.patterns.update(cx, |f, cx| f.set_text(now.join(", "), cx));
        }
        cx.invalidate();
    }

    fn delete(&mut self, ids: Vec<String>, unfinished: bool, cx: &mut Cx<Self>) {
        if ids.is_empty() && !unfinished {
            return;
        }
        let sent = self.state.unfinished.as_ref().map_or(0, |u| u.sent);
        let message = delete_confirm_message(ids.len(), unfinished, sent);
        self.confirm("Delete Backups", "warning", &message, "Delete", Request::Delete { snapshots: ids, unfinished }, cx);
    }

    fn confirm(&mut self, title: &str, icon: &str, message: &str, button: &str, request: Request, cx: &mut Cx<Self>) {
        let to = cx.messenger();
        open_alert(cx, title, icon, message, &["Cancel", button], move |choice, _| {
            if *choice == Some(1) {
                to.send(WinMsg::Ask(request.clone()));
            }
        });
    }

    fn validate(&mut self, ids: Vec<String>, full: bool, cx: &mut Cx<Self>) {
        if ids.is_empty() {
            return;
        }
        if !full {
            return self.ask(Request::Validate { snapshots: ids, full }, "", cx);
        }
        let message = validate_full_confirm_message(ids.len(), self.state.size, &self.settings.target);
        self.confirm("Validate Fully", "info", &message, "Validate Fully", Request::Validate { snapshots: ids, full: true }, cx);
    }

    fn look_at_target(&mut self, again: bool, cx: &mut Cx<Self>) {
        let t = self.settings.target.clone();
        if self.lint || t == Target::None || (!again && self.where_.as_ref().is_some_and(|(w, _)| *w == t)) {
            return;
        }
        self.where_ = Some((t.clone(), None));
        cx.work(
            move || {
                let r = target::look_at(&t);
                (t, r)
            },
            |(t, r)| WinMsg::Where(t, r),
        );
    }

    fn disconnect(&mut self, cx: &mut Cx<Self>) {
        let Target::GoogleDrive { account, .. } = &self.settings.target else { return };
        let message = disconnect_confirm_message(account, None);
        let to = cx.messenger();
        open_alert(cx, "Disconnect Google Drive", "warning", &message, &["Cancel", "Disconnect"], move |choice, _| {
            if *choice == Some(1) {
                to.send(WinMsg::Disconnect);
            }
        });
    }

    fn disconnect_now(&mut self, cx: &mut Cx<Self>) {
        self.busy = true;
        self.note = Some((olo_kit::words::tr("Disconnecting from Google Drive…").into(), false));
        cx.work(|| crate::disconnect_drive().map(|said| format!("{said}.")), WinMsg::Note);
    }

    fn erase_all(&mut self, cx: &mut Cx<Self>) {
        let message = erase_all_confirm_message(&self.settings.target, self.settings.automatic);
        self.confirm("Erase All Backups", "warning", &message, "Erase All Backups", Request::EraseAll, cx);
    }

    fn change(&mut self, f: impl FnOnce(&mut Settings), cx: &mut Cx<Self>) {
        let mut s = self.settings.clone();
        f(&mut s);
        if s != self.settings {
            let name = step_name(&self.settings, &s);
            let step = Changed { before: self.settings.clone(), after: s.clone() };
            if name == "Patterns" {
                self.history.done_merging("patterns", name, step, |was, now| was.after = now.after);
            } else {
                self.history.done(name, step);
            }
            self.save(s, cx);
        }
    }

    fn save(&mut self, s: Settings, cx: &mut Cx<Self>) {
        if let Err(e) = s.save() {
            self.note = Some((olo_kit::tr!("Couldn’t save the settings: {}", olo_kit::words::of_said(&e.to_string())), true));
        }
        self.settings = s;
        self.settings_changed(cx);
    }

    fn undo_redo(&mut self, redo: bool, cx: &mut Cx<Self>) {
        let Some(step) = (if redo { self.history.take_redo() } else { self.history.take_undo() }) else { return };
        let mut s = self.settings.clone();
        put_back(&mut s, &step.change.before, &step.change.after);
        let purpose = if redo { Purpose::Redo } else { Purpose::Undo };
        self.history.record(purpose, step.name, Changed { before: step.change.after, after: step.change.before });
        self.save(s, cx);
    }

    fn handle_act(&mut self, act: BackupAct, cx: &mut Cx<Self>) {
        match act {
            BackupAct::BackUpNow => self.ask(Request::BackUpNow, "", cx),
            BackupAct::Stop => {
                if self.state.doing == olo_protocol::diskbackup::Doing::BackingUp
                    && let Some(p) = self.state.progress.as_mut()
                {
                    p.stage = Stage::Stopping;
                }
                self.ask(Request::Stop, "", cx);
            }
            BackupAct::ChooseFolder => {
                let to = cx.messenger();
                file_panel::show("Back Up to a Folder", FilePanel::folder(target::home()), move |a| {
                    if let PanelResult::Chosen(path) = a.result {
                        to.send(WinMsg::SetUpFolder(path));
                    }
                });
            }
            BackupAct::OpenDriveSetup => {
                olo_kit::proxy().send(Msg::OpenDrive);
            }
            BackupAct::OpenIntegrations => olo_kit::app_menu::open_settings("integrations"),
            BackupAct::AskDisconnectDrive => self.disconnect(cx),
            BackupAct::DisconnectDrive => self.disconnect_now(cx),
            BackupAct::ShowTarget => {
                let at = match &self.settings.target {
                    Target::GoogleDrive { folder, .. } => Some(olo_xdg::open::Target::Url(format!("https://drive.google.com/drive/folders/{folder}"))),
                    Target::Folder { path } => Some(olo_xdg::open::Target::Path(target::expand(path))),
                    Target::None => None,
                };
                if let Some(at) = at
                    && let Err(e) = olo_xdg::open::open(&at)
                {
                    self.note = Some((olo_kit::tr!("It didn’t open: {}.", olo_kit::words::of_said(&e.to_string())), true));
                }
            }
            BackupAct::AddFolderDialog => {
                let to = cx.messenger();
                file_panel::show("Back Up a Folder", FilePanel::folder(target::home()), move |a| {
                    if let PanelResult::Chosen(path) = a.result {
                        to.send(WinMsg::AddFolder(path));
                    }
                });
            }
            BackupAct::KeepKeyInPasswords => self.keep_key(cx),
            BackupAct::OpenRestore => {
                olo_kit::proxy().send(Msg::OpenRestore);
            }
            BackupAct::Validate { snapshots, full } => self.validate(snapshots, full, cx),
            BackupAct::AskValidateFull { snapshots } => self.validate(snapshots, true, cx),
            BackupAct::Delete { snapshots, unfinished } => self.ask(Request::Delete { snapshots, unfinished }, "", cx),
            BackupAct::AskDelete { snapshots, unfinished } => self.delete(snapshots, unfinished, cx),
            BackupAct::EraseAll => self.ask(Request::EraseAll, "", cx),
            BackupAct::AskEraseAll => self.erase_all(cx),
            BackupAct::RefreshTarget => self.look_at_target(true, cx),
            other => {
                self.change(
                    |s| {
                        let _ = apply_settings_act(s, &other);
                    },
                    cx,
                );
            }
        }
        cx.invalidate();
    }

    fn do_command(&mut self, cmd: &str, cx: &mut Cx<Self>) {
        match cmd {
            "back-up-now" => self.handle_act(BackupAct::BackUpNow, cx),
            "pause" => self.handle_act(BackupAct::Pause, cx),
            "resume" => self.handle_act(BackupAct::Resume, cx),
            "stop" => self.handle_act(BackupAct::Stop, cx),
            "choose-folder" => self.handle_act(BackupAct::ChooseFolder, cx),
            "google-drive" => self.handle_act(BackupAct::OpenDriveSetup, cx),
            "disconnect" => self.handle_act(BackupAct::AskDisconnectDrive, cx),
            "show-target" => self.handle_act(BackupAct::ShowTarget, cx),
            "add-folder" => self.handle_act(BackupAct::AddFolderDialog, cx),
            "keep-key" => self.handle_act(BackupAct::KeepKeyInPasswords, cx),
            "erase-all" => self.handle_act(BackupAct::AskEraseAll, cx),
            "undo" => self.undo_redo(false, cx),
            "redo" => self.undo_redo(true, cx),
            "restore" => self.handle_act(BackupAct::OpenRestore, cx),
            "close" => cx.close_window(),
            "quit" => olo_kit::quit(),
            _ => {}
        }
    }

    fn ask(&mut self, r: Request, said: &'static str, cx: &mut Cx<Self>) {
        cx.work(move || crate::ask(r).map(|()| said.to_owned()), WinMsg::Note);
        cx.invalidate();
    }

    fn set_up_folder(&mut self, dir: PathBuf, cx: &mut Cx<Self>) {
        self.busy = true;
        self.note = Some((olo_kit::tr!("Setting up backups to {}…", dir.display()), false));
        cx.work(
            move || {
                crate::set_up_folder(&dir.display().to_string()).map(|()| {
                    let mut s = Settings::load();
                    match keep_in_passwords() {
                        Ok(()) => {
                            s.key_in_passwords = true;
                            let _ = s.save();
                            olo_kit::tr!("Backing up to {}. Its key is kept in Passwords.", dir.display())
                        }
                        Err(e) => olo_kit::tr!("Backing up to {}. Keep its key in Passwords when you can ({}).", dir.display(), e),
                    }
                })
            },
            WinMsg::Note,
        );
    }

    fn keep_key(&mut self, cx: &mut Cx<Self>) {
        self.busy = true;
        self.note = Some((olo_kit::words::tr("Keeping the key in Passwords (unlock it if it asks)…").into(), false));
        cx.work(
            || {
                keep_in_passwords().map(|()| {
                    let mut s = Settings::load();
                    s.key_in_passwords = true;
                    let _ = s.save();
                    olo_kit::words::tr("The key is kept in Passwords as “DiskBackup Key”.").to_owned()
                })
            },
            WinMsg::Note,
        );
    }

    fn menus(&self) -> Vec<Menu> {
        let set_up = self.settings.target != Target::None;
        let running = busy_with(&self.state);
        vec![
            Menu::new("File")
                .app_items(Some("backup"))
                .item("Back Up Now", "back-up-now")
                .key("b")
                .enabled(set_up && !running && self.settings.enabled)
                .item("Stop", "stop")
                .enabled(running)
                .item(if self.settings.enabled { "Pause Backups" } else { "Resume Backups" }, if self.settings.enabled { "pause" } else { "resume" })
                .enabled(set_up)
                .item("Restore…", "restore")
                .key("r")
                .enabled(set_up)
                .separator()
                .item("Erase All Backups…", "erase-all")
                .enabled(set_up && !running)
                .close_quit(),
            self.history.edit_items(Menu::new("Edit")),
        ]
    }
}

impl View for MainWindow {
    type Message = WinMsg;

    fn message(&mut self, message: WinMsg, cx: &mut Cx<Self>) {
        match message {
            WinMsg::Changed(settings, state) => {
                let was = (self.state.last_ok, self.state.snapshots, self.state.doing.clone(), self.state.read);
                self.settings = settings;
                self.state = state;
                if (self.state.last_ok, self.state.snapshots, self.state.doing.clone(), self.state.read) != was {
                    self.load_snapshots(cx);
                }
            }
            WinMsg::Snapshots(r) => self.snapshots = r,
            WinMsg::Where(t, r) => match &mut self.where_ {
                Some((now, looked)) if *now == t => *looked = Some(r),
                _ => return,
            },
            WinMsg::Note(r) => {
                self.busy = false;
                self.settings = Settings::load();
                self.note = match r {
                    Ok(s) if s.is_empty() => None,
                    Ok(s) => Some((s, false)),
                    Err(e) => Some((e, true)),
                };
            }
            WinMsg::Ask(r) => return self.ask(r, "", cx),
            WinMsg::Disconnect => self.disconnect_now(cx),
            WinMsg::SetUpFolder(dir) => self.set_up_folder(dir, cx),
            WinMsg::AddFolder(path) => return self.change(|s| s.paths.push(tilde(&path)), cx),
            WinMsg::SetUp => {
                self.settings = Settings::load();
                self.note = None;
            }
            WinMsg::Act(act) => return self.handle_act(act, cx),
        }
        self.settings_changed(cx);
    }

    fn command(&mut self, name: &str, cx: &mut Cx<Self>) -> bool {
        self.do_command(name, cx);
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let (s, st) = (self.settings.clone(), self.state.clone());
        let mode = self.mode();
        let set_up = s.target != Target::None;
        let running = busy_with(&st);
        let bar = MenuBar::of(self, cx, |w, _| w.menus());
        let p = theme::palette();
        let width = f32::from(cx.viewport_size().width);
        let on_act: olo_diskbackup_ui::ui::OnAct = Rc::new(cx.msg_with(|act: &BackupAct| WinMsg::Act(act.clone())));

        let mut body = div().flex_1().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET));
        if !set_up {
            body = body.child(ui::welcome_desktop(width, self.busy, &on_act));
        } else {
            body = body.child(ui::header(&s, &st, &mode, false, &on_act));
            if !s.key_in_passwords {
                let on_keep = on_act.clone();
                body = body.child(ui::notice(
                    "The key is only on this computer: keep it in Passwords, to restore anywhere else.",
                    Button::new("Keep Key in Passwords").enabled(!self.busy).on_click(move |_, cx| on_keep(&BackupAct::KeepKeyInPasswords, cx)),
                ));
            }
            if !running && let Some(c) = st.last.as_ref().and_then(|l| l.check.as_ref()).filter(|c| !c.problems.is_empty()) {
                let on_now = on_act.clone();
                body = body.child(ui::notice(
                    olo_kit::tr!("The last backup isn’t whole: {}. The next backup sends again what it can.", c.problems.join("; ")),
                    Button::new("Back Up Now").id("damage-back-up").enabled(!running).on_click(move |_, cx| on_now(&BackupAct::BackUpNow, cx)),
                ));
            }
            let avail = (width - 2.0 * m::WINDOW_INSET - 2.0 * m::SPACING).max(360.0);
            let looked = self.where_.as_ref().filter(|(t, _)| *t == s.target).and_then(|(_, r)| r.as_ref());
            let items: Vec<Element> = match self.tab {
                0 => ui::schedule(&s, &mode, avail, &on_act),
                1 => ui::files(cx, &s, &st, &mode, avail, &self.patterns, None, &on_act),
                2 => ui::backups(cx, &s, &st, self.snapshots.as_ref(), &self.list, &mode, avail, cx.listener(|_: &mut MainWindow, _: &(), cx| cx.invalidate()), &on_act),
                3 => ui::speed(&s, &mode, &on_act),
                _ => ui::destination(&s, &st, looked, &mode, self.busy, &on_act),
            };
            let tabs: Vec<SharedString> = TABS.into_iter().map(SharedString::from).collect();
            body = body.child(
                div().flex_1().flex().flex_col().child(
                    TabView::new("diskbackup-tabs", tabs, self.tab)
                        .grows()
                        .on_select(cx.listener(|w: &mut MainWindow, i: &usize, cx| {
                            w.tab = *i;
                            if *i == DESTINATION {
                                w.look_at_target(true, cx);
                            }
                            cx.invalidate();
                        }))
                        .child(div().flex_1().flex().flex_col().gap(px(m::SPACING)).p(px(m::SPACING)).children(items)),
                ),
            );
        }
        if let Some((text, error)) = self.note.clone() {
            body = body.child(StringView::new(text).wrap(true).color(if error { style::failure_ink(&p, p.panel_background) } else { style::disabled_text(&p) }));
        }
        div().size_full().flex().flex_col().child(bar).child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::lint;

    #[test]
    fn the_backup_actions_follow_the_selection_in_german() {
        let dir = tempfile::tempdir().unwrap();
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env_clear().env("HOME", dir.path()).env("OLO_DISKBACKUP_DIR", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).env("OLO_LANGUAGE", "de");
            let package = std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into());
            child.env("OLO_DATA", std::path::Path::new(&package).join("../../data"));
        })
        .is_some()
        {
            return;
        }
        olo_kit::words::set("de");
        let mut lint = lint::Lint::new();
        for (selected, validate, delete) in [(1, "Prüfen", "Löschen …"), (2, "2 prüfen", "2 Sicherungen löschen …")] {
            let nodes = lint.tree_after(
                &crate::app::main_options(),
                |cx| {
                    let settings = Settings { target: Target::Folder { path: "~/Backups".into() }, key_in_passwords: true, ..Default::default() };
                    MainWindow::for_lint(settings, State::default(), cx)
                },
                move |w, cx| {
                    w.tab = 2;
                    w.snapshots = Some(Ok(["a", "b"].into_iter().map(|id| SnapshotInfo { id: id.into(), ..Default::default() }).collect()));
                    w.list.state_mut().selected.extend(0..selected);
                    cx.invalidate();
                },
            );
            let buttons: Vec<_> = nodes.iter().filter(|node| node.role == "Button").filter_map(|node| node.name.as_deref()).collect();
            assert!(buttons.contains(&validate) && buttons.contains(&delete), "{buttons:?}");
        }
    }
}
