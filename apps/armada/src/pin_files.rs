//! A pin's files (ARMADA-HOST-3 F): what its agent put on it for the person, each a row of
//! its name, its size and when, and its note, with Save, or once saved Open and Show in
//! Folder. Nothing is fetched before Save; Save is Activity's (`saving`): fetched from the
//! host's own copy, checked against the size and SHA-256 the pin says, put in Downloads ▸
//! Olo Agent Armada ▸ HOST under its name, never over a file there and never runnable, and
//! what was saved remembered where Activity remembers its own. A program is never opened.
//! A file shows where its pin's view places it (a `file` block), else under its blocks; a
//! name is text, cut, its whole in its tip; a note is a pin's words. No picture of one is
//! made: an agent that wants one seen pins it as a picture.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

use olo_armada_proto::PinFile;
use olo_armada_proto::files::{Delivery, DeliveryKind, DeliveryOwner, NOTE_MAX};
use olo_kit::widgets::{SMALL_BUTTON_HEIGHT, button_width};
use olo_kit_base::files::format_size;

use super::*;
use crate::activity_tab::{SavedKey, SavedProbe, SavedReceipt, SavingEnd};
use crate::saving::{self, Progress};

/// The least a file's name keeps beside its buttons: less, and they go on the line under it.
const NAME_LEAST: f32 = 140.0;

/// What the tab keeps of its pins' files.
#[derive(Default)]
pub(crate) struct PinFiles {
    /// Where each was saved on this computer (by its item), as Activity's record has it for
    /// the host and project shown: read again each time the tab is drawn.
    pub(crate) saved: HashMap<String, std::path::PathBuf>,
    /// Each pin can save one batch. The application's workers run them.
    saving: Vec<PinSaving>,
    /// The files a block of the pin being drawn has placed, by key: the rest go under its
    /// blocks.
    placed: Vec<String>,
}

/// Files of a pin being saved: whose (the pin, of its project on its host), how far, and
/// the way to stop.
pub(crate) struct PinSaving {
    host: String,
    tree: String,
    pin: String,
    stop: Arc<AtomicBool>,
    progress: Progress,
    /// Its pin went from the pins while it ran, and the person was told.
    removed_said: bool,
}

#[derive(Clone)]
pub(crate) enum FilesMsg {
    /// These files of a pin (their items) saved: one, or those not saved yet.
    Save(String, Vec<String>),
    /// A saved file (its item) opened, or shown in its folder.
    Open(String),
    Show(String),
    /// A worker's answer to either: the file, whether it was still there, and what came of
    /// opening or showing it.
    Opened(SavedKey, SavedProbe, bool, Result<(), String>),
    Stop(Arc<AtomicBool>),
    Progress(Arc<AtomicBool>, Progress),
    /// One file saved and recorded, as the rest go on.
    Saved(SavedReceipt),
    /// The actual folder used, or why saving stopped.
    Ended(Arc<AtomicBool>, SavingEnd),
}

impl PinsPane {
    /// A pin's drawing begins: no file of it placed yet.
    pub(super) fn files_begin(&mut self) {
        self.files.placed.clear();
    }

    /// A `file` block: the pin's file of its `file` key, its `note` in place of the file's
    /// own where it gives one; a key the pin hasn't, said.
    pub(super) fn pin_file_block<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, block: &Value, width: f32, at: usize) -> Element {
        let data = self.binding(pin);
        let key = prop_text(block, data, "file");
        let note = block.get("note").is_some().then(|| prop_text(block, data, "note"));
        let Some(file) = pin.files.iter().find(|f| f.key == key) else {
            // (Its note's links spent all the same, as its host counts them.)
            if let Some(note) = &note {
                self.spend_words(pin, note, NOTE_MAX, true);
            }
            return StringView::new(olo_kit::tr!("(No file “{}” on this pin.)", clean(&key, MOST_LABEL))).small(true).dim(true).wrap(true).into_element();
        };
        self.files.placed.push(key);
        let beside = Self::buttons_beside(width);
        self.file_row(cx, pin, file, note, beside, (at, 0), width)
    }

    /// The pin's files no block placed, in the order put, and under them Save All, or the
    /// save under way: what goes between its blocks and its foot (nothing, where none).
    pub(super) fn pin_files_foot<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, width: f32) -> Option<Element> {
        let rest: Vec<&PinFile> = pin.files.iter().filter(|f| !self.files.placed.contains(&f.key)).collect();
        let unsaved: Vec<String> = pin.files.iter().filter(|f| !self.files.saved.contains_key(&f.item_id)).map(|f| f.item_id.clone()).collect();
        let saving = self.saving_of(pin);
        if rest.is_empty() && unsaved.len() < 2 && saving.is_none() {
            return None;
        }
        let beside = Self::buttons_beside(width);
        let mut col = div().flex().flex_col().gap(px(m::STACK)).w_full();
        for file in rest {
            // (Its note's place among the pin's words: under every block, by the file's own.
            // So is its place to Find.)
            let nth = pin.files.iter().position(|f| f.item_id == file.item_id).unwrap_or_default();
            self.path = olo_armada_proto::pin_view::outline::foot_path(nth);
            let things = self.find_things(pin);
            let found = self.found_in(pin, things.iter());
            let row = self.marked(found.clone(), |pane| pane.file_row(cx, pin, file, None, beside, (0, nth as u32), width));
            col = col.child(self.find_held(found.as_ref(), row));
        }
        self.path.clear();
        if let Some(saving) = self.saving_of(pin) {
            let pr = &saving.progress;
            let label = if pr.count > 1 { olo_kit::tr!("Saving {} of {}: {}…", pr.index, pr.count, pr.name) } else { olo_kit::tr!("Saving {}…", pr.name) };
            let fraction = if pr.total > 0 { pr.done as f32 / pr.total as f32 } else { 0.0 };
            let p = theme::palette();
            let bar = olo_kit::widgets::StatusBar::new(fraction).label(label).trailing(olo_kit_base::files::format_progress(pr.done, pr.total)).color(style::neutral_bar(&p)).bar_height(8.0);
            let stop = Button::new("Stop")
                .id(format!("pin {} files stop", pin.name))
                .small()
                .tip("Stop saving: what was saved is kept, the file being saved isn’t.")
                .on_click(cx.msg(H::pin_msg(PinsMsg::Files(FilesMsg::Stop(saving.stop.clone())))));
            col = col.child(div().flex().flex_row().items_end().gap(px(m::SPACING)).w_full().child(div().flex_1().min_w_0().child(bar)).child(div().flex_shrink_0().child(stop)));
        } else if unsaved.len() >= 2 {
            let n = unsaved.len() as u64;
            let all = Button::new("Save All")
                .id(format!("pin {} files save all", pin.name))
                .small()
                .enabled(self.conn.is_some() && self.saving_of(pin).is_none())
                .tip(olo_kit::words::count(n, "Save the 1 file of this pin not saved yet.", "Save the {n} files of this pin not saved yet."))
                .on_click(cx.msg(H::pin_msg(PinsMsg::Files(FilesMsg::Save(pin.name.clone(), unsaved)))));
            col = col.child(div().flex().flex_row().w_full().child(div().flex_1()).child(div().flex_shrink_0().child(all)));
        }
        Some(col.into_element())
    }

    /// The save under way, where it is of `pin`: the pin of that name in the save's project
    /// on its host. (By the name alone, a pin of that name in another project showed it.)
    pub(super) fn saving_of(&self, pin: &PinInfo) -> Option<&PinSaving> {
        self.files.saving.iter().find(|s| s.pin == pin.name && s.tree == pin.tree_id && s.host == self.host)
    }

    /// Whether a file's buttons stand beside its name in a pin `width` across (its name
    /// keeping [`NAME_LEAST`] beside the widest of them), or on the line under it: the same
    /// for every file of a pin, so its rows are alike.
    fn buttons_beside(width: f32) -> bool {
        width - button_width("Open", true) - button_width("Show in Folder", true) - 2.0 * m::TIGHT >= NAME_LEAST
    }

    /// One file: its name, its size and when it was put, and its note (`note`, a block's,
    /// in place of its own); Save, or once saved Open and Show in Folder, beside its name or
    /// on the line under it.
    #[allow(clippy::too_many_arguments)]
    fn file_row<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, file: &PinFile, note: Option<String>, beside: bool, place: words::WordsAt, width: f32) -> Element {
        let id = format!("pin {} file {}", pin.name, file.key);
        let idle = self.conn.is_some() && self.saving_of(pin).is_none();
        let size = if beside { style::PLAIN_SIZE } else { style::SMALL_SIZE };
        let mut buttons = div().flex().flex_row().gap(px(m::TIGHT)).flex_shrink_0();
        if self.files.saved.contains_key(&file.item_id) {
            buttons = buttons
                .child(
                    self.control(
                        Button::new("Open")
                            .id(format!("{id} open"))
                            .small()
                            .beside(size)
                            .tip("Opens with this computer’s app for its kind; a program is never opened.")
                            .on_click(cx.msg(H::pin_msg(PinsMsg::Files(FilesMsg::Open(file.item_id.clone()))))),
                    ),
                )
                .child(Button::new("Show in Folder").id(format!("{id} show")).small().beside(size).on_click(cx.msg(H::pin_msg(PinsMsg::Files(FilesMsg::Show(file.item_id.clone()))))));
        } else {
            let save = Button::new("Save")
                .id(format!("{id} save"))
                .small()
                .beside(size)
                .enabled(idle)
                .tip("Save to Downloads ▸ Olo Agent Armada, checked against what the agent sent.")
                .on_click(cx.msg(H::pin_msg(PinsMsg::Files(FilesMsg::Save(pin.name.clone(), vec![file.item_id.clone()])))));
            buttons = buttons.child(if idle { self.control(save) } else { save.into_element() });
        }
        // (Its name as text, never a link: cut, its whole in its tip and to agents.)
        let name = div().flex_1().min_w_0().child(StringView::new(clean(&file.name, 255)).name(true).height(SMALL_BUTTON_HEIGHT));
        let facts =
            div().flex_1().min_w_0().child(StringView::new(format!("{} · {}", format_size(file.size), crate::board::said_when(file.at_ms))).small(true).dim(true).cut_words(true).height(if beside {
                m::LABEL_ROW
            } else {
                SMALL_BUTTON_HEIGHT
            }));
        let (mut name_line, mut facts_line) =
            (div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().child(name), div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().child(facts));
        if beside {
            name_line = name_line.child(buttons);
        } else {
            facts_line = facts_line.child(buttons);
        }
        let mut row = div().flex().flex_col().w_full().child(name_line).child(facts_line);
        let note = self.linked(pin, &note.unwrap_or_else(|| file.note.clone()), NOTE_MAX, true);
        if !note.text.trim().is_empty() {
            // (Under the buttons where they are on the line under its name, a control's room
            // from them; else 2 points under that line's words. At 2 under Save, in Russian,
            // whose buttons go under a pin's name at wider pins, found-6 d.)
            let gap = if beside { 2.0 } else { m::TIGHT };
            let note = self.linked_words(cx, pin, place, note, words::Look::small_dim(), width);
            row = row.child(div().pt(px(gap)).w_full().child(note));
        }
        if let Some(keys) = self.keys.last_mut() {
            let h = olo_kit::FocusHandle::new();
            row = row.with_focus_handle(&h);
            keys.files.push((h, file.item_id.clone()));
        }
        row.into_element()
    }
}

/// A pin's file as the item `saving` fetches.
fn item_of(tree: &str, pin: &str, file: &PinFile) -> Delivery {
    Delivery {
        item_id: file.item_id.clone(),
        tree_id: tree.to_owned(),
        kind: DeliveryKind::File,
        from_handle: file.by.clone(),
        from_agent_id: None,
        at_ms: file.at_ms,
        name: file.name.clone(),
        size: file.size,
        sha256: file.sha256.clone(),
        note: String::new(),
        owner: DeliveryOwner::Pin { name: pin.to_owned(), file: Some(file.key.clone()) },
        pixels: None,
    }
}

impl ArmadaApp {
    /// What of the pins' files is saved on this computer, as Activity's record says for the
    /// host and project shown, but for a file a worker found moved or deleted. Read from
    /// memory: no disk is asked here ([`Self::check_saved_paths`] has workers ask).
    pub(crate) fn pin_files_known(&mut self) {
        let host = self.host_key();
        let saved = &self.activity.saved;
        let files = self.pins.iter().flat_map(|pin| pin.files.iter().map(move |f| (pin, f)));
        self.pins_pane.files.saved = files
            .filter_map(|(pin, f)| {
                let path = saved.get(&host, &pin.tree_id, &f.item_id)?;
                let key = SavedKey { host: host.clone(), tree: pin.tree_id.clone(), item: f.item_id.clone() };
                (!saved.missing(&key)).then(|| (f.item_id.clone(), path.clone()))
            })
            .collect();
    }

    /// The recorded files of `pins`, as Activity's record keys them: what
    /// [`Self::check_saved_paths`] is given, for a first check as a pin is drawn or for a
    /// check of each when the window is looked at again.
    pub(crate) fn pin_file_keys<'a>(&self, pins: impl Iterator<Item = &'a PinInfo>) -> BTreeSet<SavedKey> {
        let host = self.host_key();
        let saved = &self.activity.saved;
        let files = pins.flat_map(|pin| pin.files.iter().map(move |f| (pin, f)));
        files.filter(|(pin, f)| saved.get(&host, &pin.tree_id, &f.item_id).is_some()).map(|(pin, f)| SavedKey { host: host.clone(), tree: pin.tree_id.clone(), item: f.item_id.clone() }).collect()
    }

    /// The pins a person can see now: Agent Pins' own in front, or the one pin Activity's
    /// preview draws; none on another tab or under Helm.
    fn pins_shown(&self) -> impl Iterator<Item = &PinInfo> {
        let (all, one) = match self.tab {
            _ if self.helm.active => (None, None),
            MainTab::Pins => (Some(self.pins.iter()), None),
            MainTab::Activity => (None, self.previewed_pin()),
            _ => (None, None),
        };
        all.into_iter().flatten().chain(one)
    }

    /// The recorded files of the pins shown now.
    pub(crate) fn pin_file_keys_shown(&self) -> BTreeSet<SavedKey> {
        self.pin_file_keys(self.pins_shown())
    }

    fn can_stop_pin_save(&self, saving: &PinSaving) -> bool {
        if self.helm.active || saving.host != self.host_key() {
            return false;
        }
        let its_pin = |pin: &PinInfo| pin.name == saving.pin && pin.tree_id == saving.tree;
        self.pins_shown().any(its_pin) || (self.tab == MainTab::Pins && self.active_tree.as_deref() == Some(saving.tree.as_str()) && !self.pins.iter().any(its_pin))
    }

    /// The menu can stop a save whose pin disappeared. Where several
    /// are running, only the focused pin identifies which one to stop.
    pub(super) fn pin_save_to_stop(&self, cx: &Cx<Self>) -> Option<Arc<AtomicBool>> {
        let mut here = self.pins_pane.files.saving.iter().filter(|s| self.can_stop_pin_save(s));
        let first = here.next()?;
        if here.next().is_none() {
            return Some(first.stop.clone());
        }
        let pin = self.pins_pane.focused_pin(cx)?;
        self.pins_pane.files.saving.iter().find(|s| s.pin == pin.name && self.can_stop_pin_save(s)).map(|s| s.stop.clone())
    }

    /// Whether pin `pin` of project `tree`, on the host shown, is the pin of the save under
    /// way, its removal not said yet: the pins that come without it will say so
    /// ([`Self::pin_of_save_gone`]).
    pub(crate) fn pin_save_will_say_gone(&self, pin: &str, tree: &str) -> bool {
        self.pins_pane.files.saving.iter().any(|saving| !saving.removed_said && saving.pin == pin && saving.tree == tree && saving.host == self.host_key())
    }

    /// The pins came without the pin of the save under way, with the save's host and
    /// project in front: said once for the save. The save goes on, and the words name
    /// where it is stopped, since its row went with the pin: Agent Pins, whichever tab is
    /// in front (Activity's Stop Saving is for Activity's own saves).
    pub(crate) fn pin_of_save_gone(&mut self, cx: &mut Cx<Self>) {
        let host = self.host_key();
        let mut notices = Vec::new();
        for saving in &mut self.pins_pane.files.saving {
            if saving.removed_said
                || saving.host != host
                || self.active_tree.as_deref() != Some(saving.tree.as_str())
                || self.pins.iter().any(|pin| pin.name == saving.pin && pin.tree_id == saving.tree)
            {
                continue;
            }
            saving.removed_said = true;
            notices.push(olo_kit::tr!("The pin was removed while “{}” was being saved. To stop saving, choose View ▸ Actions ▸ Stop Saving on Agent Pins.", saving.progress.name));
        }
        for said in notices {
            self.say_for(said, false, crate::FAILED_FOR, cx);
        }
    }

    /// A saved file opened (or shown in its folder, `show`) by a worker, once it has found
    /// the file still there: its kind is read and the desktop asked off the window's thread.
    fn open_pin_file(&mut self, item: String, show: bool, cx: &mut Cx<Self>) {
        if !self.pins_pane.files.saved.contains_key(&item) {
            return;
        }
        let Some((tree, name)) = self.pins.iter().find_map(|pin| pin.files.iter().find(|f| f.item_id == item).map(|f| (pin.tree_id.clone(), f.name.clone()))) else { return };
        let key = SavedKey { host: self.host_key(), tree, item };
        let Some(probe) = self.activity.saved.probe(key.clone()) else { return };
        cx.work(
            move || {
                let there = probe.check();
                let done = match (there, show) {
                    (false, _) => Ok(()),
                    (true, true) => saving::show_in_folder(probe.path()),
                    (true, false) => saving::open_saved(probe.path(), &name),
                };
                (key, probe, there, done)
            },
            |(key, probe, there, done)| Msg::Pins(PinsMsg::Files(FilesMsg::Opened(key, probe, there, done))),
        );
    }

    pub(crate) fn pin_files_message(&mut self, msg: FilesMsg, cx: &mut Cx<Self>) {
        match msg {
            FilesMsg::Save(pin, items) => {
                let Some(conn) = self.conn.clone() else { return };
                self.pin_files_known();
                let saved = &self.pins_pane.files.saved;
                let Some(info) = self.pins.iter().find(|p| p.name == pin) else { return };
                let tree = info.tree_id.clone();
                let host = self.host_key();
                if self.pins_pane.files.saving.iter().any(|s| s.pin == pin && s.tree == tree && s.host == host) {
                    return;
                }
                let files: Vec<Delivery> = info.files.iter().filter(|f| items.contains(&f.item_id) && !saved.contains_key(&f.item_id)).map(|f| item_of(&tree, &pin, f)).collect();
                let Some(first) = files.first() else { return };
                let stop = Arc::new(AtomicBool::new(false));
                let progress = Progress { name: first.name.clone(), index: 1, count: files.len(), done: 0, total: files.iter().map(|f| f.size).sum() };
                let writer = self.activity.saved.writer();
                self.pins_pane.files.saving.push(PinSaving { host: host.clone(), tree: tree.clone(), pin, stop: stop.clone(), progress, removed_said: false });
                let label = self.saves_under();
                let to = cx.messenger();
                let token = stop.clone();
                cx.work(
                    move || {
                        if stop.load(Ordering::Relaxed) {
                            return SavingEnd::Stopped;
                        }
                        let folder = saving::save_folder(&label);
                        if stop.load(Ordering::Relaxed) {
                            return SavingEnd::Stopped;
                        }
                        let (told, saved_to) = (to.clone(), to.clone());
                        let failed = saving::save_items(
                            &conn,
                            &files,
                            &folder,
                            &stop,
                            &mut |file, path| {
                                let key = SavedKey { host: host.clone(), tree: file.tree_id.clone(), item: file.item_id.clone() };
                                saved_to.send(Msg::Pins(PinsMsg::Files(FilesMsg::Saved(writer.record(key, path)))));
                            },
                            &mut |p| {
                                told.send(Msg::Pins(PinsMsg::Files(FilesMsg::Progress(stop.clone(), p))));
                            },
                        );
                        match failed {
                            Some(why) => SavingEnd::Failed(why),
                            None if stop.load(Ordering::Relaxed) => SavingEnd::Stopped,
                            None => SavingEnd::Saved(folder),
                        }
                    },
                    move |ended| Msg::Pins(PinsMsg::Files(FilesMsg::Ended(token, ended))),
                );
                cx.invalidate();
            }
            FilesMsg::Open(item) => self.open_pin_file(item, false, cx),
            FilesMsg::Show(item) => self.open_pin_file(item, true, cx),
            FilesMsg::Opened(key, probe, there, done) => {
                // (A file found gone: its row offers Save again, as Activity's does.)
                if self.activity.saved.observe(probe, there, true) {
                    self.update_picture_windows();
                    cx.invalidate();
                }
                // (Said where it was asked: not over another host's or project's pins.)
                if let Err(why) = done
                    && key.host == self.host_key()
                    && self.active_tree.as_deref() == Some(key.tree.as_str())
                {
                    self.say(why, true, cx);
                }
            }
            FilesMsg::Stop(token) => {
                if self.pins_pane.files.saving.iter().any(|s| Arc::ptr_eq(&s.stop, &token) && self.can_stop_pin_save(s)) {
                    token.store(true, Ordering::Relaxed);
                }
            }
            FilesMsg::Progress(token, progress) => {
                if let Some(saving) = self.pins_pane.files.saving.iter_mut().find(|s| Arc::ptr_eq(&s.stop, &token)) {
                    saving.progress = progress;
                    cx.invalidate();
                }
            }
            FilesMsg::Saved(receipt) => {
                self.activity.saved.recorded(receipt);
                self.pin_files_known();
                cx.invalidate();
            }
            FilesMsg::Ended(token, ended) => {
                self.pins_pane.files.saving.retain(|s| !Arc::ptr_eq(&s.stop, &token));
                match ended {
                    SavingEnd::Failed(why) => self.say(why, true, cx),
                    SavingEnd::Stopped => self.say(olo_kit::tr!("Saving stopped: what was saved before is kept.").to_owned(), false, cx),
                    SavingEnd::Saved(folder) => self.say(olo_kit::tr!("Saved in {}.", folder.display()), false, cx),
                }
                cx.invalidate();
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::tests::{HostSays, WAIT, ask, conn_to, inside, named, on_pins, pin, pins_host, pins_host_saying, until_nodes};
    use super::*;
    use crate::picture_window::saved_io_test;
    use olo_kit_base::commands::UiNode;
    use sha2::Digest as _;
    use std::path::{Path, PathBuf};

    /// A file of pin docs's.
    fn file(key: &str, name: &str, bytes: &[u8], note: &str) -> PinFile {
        let sha256 = sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
        PinFile { key: key.into(), item_id: format!("i-{key}"), name: name.into(), size: bytes.len() as u64, sha256, note: note.into(), at_ms: olo_armada_proto::now_ms() - 120_000, by: "b-x".into() }
    }

    /// Test `name` run again in a process of its own, whose home (its Downloads, the app's
    /// state) is a folder of the test's: that home, there, where the test goes on; none
    /// here, once that run has passed.
    pub(crate) fn in_a_home_of_its_own(name: &str) -> Option<std::path::PathBuf> {
        let invocation = crate::test_invocation::Invocation { marker: "OLO_ARMADA_TEST_PIN_FILES_HOME", test: name, args: &[name, "--exact", "--nocapture", "--test-threads", "1"] };
        if invocation.is_child() {
            return Some(std::env::var_os("HOME").unwrap().into());
        }
        let home = crate::test_dir::TestDir::new("pin-files-home");
        let mut run = std::process::Command::new(std::env::current_exe().unwrap());
        invocation.prepare(&mut run).env("HOME", &*home);
        for (variable, folder) in [("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_DATA_HOME", "data"), ("XDG_CACHE_HOME", "cache")] {
            run.env(variable, home.join(folder));
        }
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
        let (status, said) = run_to_its_end(run, HANG_GUARD);
        let Some(status) = status else { panic!("hang guard: {name}, in a home of its own, didn't end within {HANG_GUARD:?}:\n{said}") };
        assert!(status.success() && said.contains("1 passed"), "{name}, in a home of its own:\n{said}");
        None
    }

    /// How `run` ended, none where it was still going when `guard` was over and was killed; and
    /// all it said by then. (Both of its outputs go to a file. Read from pipes, it was taken to
    /// end when they did, which one that closes them and goes on, or leaves them to a process it
    /// started, does at another time.)
    fn run_to_its_end(mut run: std::process::Command, guard: std::time::Duration) -> (Option<std::process::ExitStatus>, String) {
        let dir = crate::test_dir::TestDir::new("run-said");
        let said = std::fs::File::create(dir.join("said")).unwrap();
        run.stdin(std::process::Stdio::null()).stdout(said.try_clone().unwrap()).stderr(said);
        let status = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let mut child = tokio::process::Command::from(run).spawn().unwrap();
            match tokio::time::timeout(guard, child.wait()).await {
                Ok(status) => Some(status.unwrap()),
                Err(_) => {
                    child.kill().await.unwrap();
                    None
                }
            }
        });
        (status, String::from_utf8_lossy(&std::fs::read(dir.join("said")).unwrap()).into_owned())
    }

    /// A test run in a process of its own is waited for by its process, whatever becomes of
    /// its outputs. (Faults: one that closed both and hung was waited for without end, past the
    /// hang guard; and one that passed was failed as hung while a process it had started still
    /// held them.)
    #[test]
    fn a_run_of_its_own_ends_with_its_process_and_not_its_outputs() {
        let sh = |script: &str| {
            let mut run = std::process::Command::new("/bin/sh");
            run.args(["-c", script]);
            run
        };
        // (Ends by itself long after: only the guard ends it now.)
        let (status, _) = run_to_its_end(sh("exec >&- 2>&-; exec sleep 600"), std::time::Duration::from_secs(1));
        assert!(status.is_none(), "it ended by itself: {status:?}");
        let (status, said) = run_to_its_end(sh("sleep 600 & echo $!"), WAIT);
        let left: i32 = said.trim().parse().expect("the process it left");
        // SAFETY: a signal to the `sleep` started above, which nothing has waited for.
        assert_eq!(unsafe { libc::kill(left, libc::SIGKILL) }, 0, "the process it left had ended");
        assert!(status.is_some_and(|status| status.success()), "taken to hang: {status:?}");
    }

    fn choose_downloads(home: &Path, name: &str) -> PathBuf {
        let config = home.join("config");
        let downloads = home.join(name);
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::write(config.join("user-dirs.dirs"), format!("XDG_DOWNLOAD_DIR=\"$HOME/{name}\"\n")).unwrap();
        downloads
    }

    fn pin_with_report() -> PinInfo {
        let mut docs = pin("docs", "Docs Handoff", false, serde_json::json!({ "type": "text", "text": "The pages, for you." }), Value::Null, 1);
        docs.files = vec![file("report", "report.md", b"report", "")];
        docs
    }

    fn save_report(app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>) {
        app.message(Msg::Pins(PinsMsg::Files(FilesMsg::Save("docs".into(), vec!["i-report".into()]))), cx);
    }

    /// A window on pin docs with its report recorded as saved at `path`, and which thread
    /// checks that file, each time from the window's opening on, until
    /// [`saved_io_test::unwatch`].
    fn on_a_saved_report(path: &Path) -> (olo_kit::WindowHandle<ArmadaApp>, std::sync::mpsc::Receiver<std::thread::ThreadId>) {
        on_a_saved_report_in(path, 1060.0)
    }

    /// [`on_a_saved_report`] in a window `width` wide.
    fn on_a_saved_report_in(path: &Path, width: f32) -> (olo_kit::WindowHandle<ArmadaApp>, std::sync::mpsc::Receiver<std::thread::ThreadId>) {
        let receipt = crate::activity_tab::Saved::default().writer().record(SavedKey { host: String::new(), tree: "t".into(), item: "i-report".into() }, path.to_path_buf());
        let checks = saved_io_test::watch(path.to_path_buf());
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", width, 760.0), move |cx| {
            let mut app = on_pins(vec![pin_with_report()], None, cx);
            app.activity.saved.recorded(receipt);
            app
        });
        (window, checks)
    }

    /// A window on pin docs whose report is being saved, the save held as it starts to
    /// write: the window, what lets the save go on, its folder, and the host's channels.
    fn a_held_save(home: &Path) -> (olo_kit::WindowHandle<ArmadaApp>, std::sync::mpsc::Sender<()>, PathBuf, impl Sized) {
        a_held_save_on(home, |_| None)
    }

    /// [`a_held_save`] on a host that answers some requests as `says`.
    fn a_held_save_on(home: &Path, says: HostSays) -> (olo_kit::WindowHandle<ArmadaApp>, std::sync::mpsc::Sender<()>, PathBuf, impl Sized) {
        let socket = home.join("d.sock");
        let (asked, fetched) = pins_host_saying(&socket, vec![("i-report".into(), b"report".to_vec())], 0, says);
        let conn = conn_to(&socket);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(vec![pin_with_report()], Some(conn), cx));
        let folder = choose_downloads(home, "Inbound").join("Olo Agent Armada/olo-armadad");
        let (entered, release) = saved_io_test::hold(folder.clone());
        window.update(save_report);
        assert_eq!(fetched.recv_timeout(WAIT).unwrap(), "i-report");
        entered.recv_timeout(WAIT).unwrap();
        (window, release, folder, (asked, fetched))
    }

    /// The menu's Stop Saving, as the window stands: whether it is offered, and whether
    /// choosing it stopped the save.
    fn stop_saving(app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>) -> (bool, bool) {
        let offered = app.pin_actions(olo_kit::Menu::new("Actions"), cx).find_action("pins.stop_save").is_some_and(|a| a.enabled);
        app.pin_action_command("pins.stop_save", cx);
        (offered, app.pins_pane.files.saving.iter().any(|s| s.stop.load(Ordering::Relaxed)))
    }

    /// The same from another host's pins, the window put back after.
    fn stop_saving_from_another_host(app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>) -> (bool, bool) {
        app.connected_host = Some(serde_json::from_value(serde_json::json!({ "id": "other", "label": "Other", "address": "sam@other.example" })).unwrap());
        let stopped = stop_saving(app, cx);
        app.connected_host = None;
        stopped
    }

    /// Activity in front with two rows of pin docs: the pin's own (2) and a question of it
    /// (1).
    fn show_the_pin_in_activity(app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>) {
        use crate::activity_tab::tests::item;
        use olo_armada_proto::activity::{ActivityItem, ActivityKind, ActivityTarget};
        let of_the_pin = |kind, seq| ActivityItem { kind, target: ActivityTarget::Pin { name: "docs".into() }, seen: true, ..item(seq) };
        (app.tab, app.activity.tree_id, app.activity.listed) = (MainTab::Activity, Some("t".into()), true);
        app.activity.items = vec![of_the_pin(ActivityKind::Pin, 2), of_the_pin(ActivityKind::WantsYou, 1)];
        app.activity_sync_rows();
        cx.invalidate();
    }

    /// What the window says of a pin removed while its report is being saved.
    fn removed_while_saving() -> String {
        olo_kit::tr!("The pin was removed while “{}” was being saved. To stop saving, choose View ▸ Actions ▸ Stop Saving on Agent Pins.", "report.md")
    }

    /// The host's news that project t has no pins left.
    fn no_pins_left() -> Msg {
        Msg::Push(Box::new(olo_armada_proto::ServerPush::PinsUpdated { tree_id: "t".into(), pins: Vec::new(), bands: Vec::new() }))
    }

    fn press(window: &olo_kit::WindowHandle<ArmadaApp>, msg: FilesMsg) {
        ask(window, move |app, cx| app.message(Msg::Pins(PinsMsg::Files(msg)), cx));
    }

    /// Whether a saved pin file is still on this computer is found out by a worker, once,
    /// and kept: drawing Agent Pins again reads no disk. Looked at again, the window finds
    /// a file gone, and its row offers Save. (Fault: every drawing of the tab asked the
    /// disk about every saved file, on the window's thread.)
    #[test]
    fn a_pins_saved_files_are_checked_off_the_window_thread() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-files-presence");
        let path = dir.join("report.md");
        std::fs::write(&path, "report").unwrap();
        let (window, checks) = on_a_saved_report(&path);
        let looper = ask(&window, |_, _| std::thread::current().id());
        until_nodes(&window, "Open for the saved file", |nodes| named(nodes, "Button", olo_kit::words::tr("Open")).len() == 1);
        let first = checks.recv_timeout(WAIT).expect("the saved file is checked");
        for _ in 0..4 {
            ask(&window, |_, cx| cx.invalidate());
        }
        let again = checks.try_iter().count();
        std::fs::remove_file(&path).unwrap();
        ask(&window, |app, cx| {
            olo_kit::View::window_activated(app, true, cx);
            cx.invalidate();
        });
        until_nodes(&window, "Save once the file is gone", |nodes| named(nodes, "Button", olo_kit::words::tr("Open")).is_empty() && named(nodes, "Button", olo_kit::words::tr("Save")).len() == 1);
        let after: Vec<_> = checks.try_iter().collect();
        saved_io_test::unwatch(&path);
        window.close();
        assert_eq!((first == looper, again, after.contains(&looper)), (false, 0, false), "the first check on the window's thread; checks in four more drawings; a later check on the window's thread");
    }

    /// Open and Show in Folder find out the file's kind and ask the desktop on a worker,
    /// after a check that the file is there. One that has gone opens nothing, and its row
    /// offers Save. (Fault: both ran in the window's message handler.)
    #[test]
    fn a_pins_file_opens_and_shows_off_the_window_thread() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-files-open");
        let path = dir.join("report.md");
        std::fs::write(&path, "report").unwrap();
        let (window, _checks) = on_a_saved_report(&path);
        let looper = ask(&window, |_, _| std::thread::current().id());
        until_nodes(&window, "Open for the saved file", |nodes| named(nodes, "Button", olo_kit::words::tr("Open")).len() == 1);
        let by = saving::test_open::watch_thread(path.clone());
        let opened = saving::test_open::watch(path.clone());
        press(&window, FilesMsg::Open("i-report".into()));
        let open = (opened.recv_timeout(WAIT), by.recv_timeout(WAIT).map(|thread| thread == looper));
        let shown = saving::test_open::watch(path.clone());
        press(&window, FilesMsg::Show("i-report".into()));
        let show = (shown.recv_timeout(WAIT), by.recv_timeout(WAIT).map(|thread| thread == looper));
        std::fs::remove_file(&path).unwrap();
        let gone = saving::test_open::watch(path.clone());
        press(&window, FilesMsg::Open("i-report".into()));
        ask(&window, |_, cx| cx.invalidate());
        until_nodes(&window, "Save once the file is found gone", |nodes| {
            named(nodes, "Button", olo_kit::words::tr("Open")).is_empty() && named(nodes, "Button", olo_kit::words::tr("Save")).len() == 1
        });
        let opened_gone = gone.try_recv().is_ok();
        saving::test_open::unwatch(&path);
        saved_io_test::unwatch(&path);
        window.close();
        assert_eq!((open, show, opened_gone), ((Ok(false), Ok(false)), (Ok(true), Ok(false)), false), "Open and Show: what was done, and whether on the window's thread; a file gone opened");
    }

    #[test]
    fn a_second_pin_can_save_its_file_while_the_first_one_is_waiting() {
        let Some(home) = in_a_home_of_its_own("pins::pin_files::tests::a_second_pin_can_save_its_file_while_the_first_one_is_waiting") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let folder = choose_downloads(&home, "Inbound").join("Olo Agent Armada/olo-armadad");
        let sock = home.join("d.sock");
        let (_asked, fetched) = pins_host(&sock, vec![("i-report".into(), b"report".to_vec()), ("i-note".into(), b"note".to_vec())], 0);
        let conn = conn_to(&sock);
        let mut draft = pin("draft", "Draft", false, serde_json::json!({"type":"text","text":"For review"}), Value::Null, 2);
        draft.files = vec![file("note", "note.md", b"note", "")];
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(vec![pin_with_report(), draft], Some(conn), cx));
        let (entered, release) = saved_io_test::hold(folder.clone());
        window.update(save_report);
        assert_eq!(fetched.recv_timeout(WAIT).unwrap(), "i-report");
        entered.recv_timeout(WAIT).unwrap();
        let nodes = until_nodes(&window, "the report's Stop button", |nodes| named(nodes, "Button", "Stop").len() == 1);
        let draft = named(&nodes, "Group", "Draft")[0];
        let save = named(&nodes, "Button", "Save").into_iter().find(|node| inside(node, draft)).unwrap();
        assert!(save.enabled, "the report's transfer disabled Save on the other pin");
        click(&window, save);
        assert_eq!(fetched.recv_timeout(WAIT).unwrap(), "i-note");
        until_nodes(&window, "the saved note and the report's Stop button", |nodes| named(nodes, "Button", "Open").len() == 1 && named(nodes, "Button", "Stop").len() == 1);
        let stopped = ask(&window, stop_saving);
        release.send(()).unwrap();
        until_nodes(&window, "the first transfer to stop", |nodes| named(nodes, "Button", "Stop").is_empty());
        window.close();
        assert_eq!(stopped, (true, true));
        assert_eq!(std::fs::read(folder.join("note.md")).unwrap(), b"note");
        assert!(!folder.join("report.md").exists());
    }

    /// A save's progress and Stop show on the pin it is of, on its host and in its project,
    /// and View ▸ Actions ▸ Stop Saving stops it only where that pin is shown. (Faults: kept
    /// by the pin's name alone, they showed on a pin of that name in another project; and
    /// the menu's command stopped a save from another project's or host's pins.)
    #[test]
    fn a_save_is_shown_and_stopped_only_where_its_pin_is() {
        let Some(home) = in_a_home_of_its_own("pins::pin_files::tests::a_save_is_shown_and_stopped_only_where_its_pin_is") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let (window, release, _folder, _host) = a_held_save(&home);
        let own = until_nodes(&window, "the save's Stop on its pin", |nodes| !named(nodes, "Group", "Docs Handoff").is_empty());
        let on_its_own = named(&own, "Button", olo_kit::words::tr("Stop")).len();
        ask(&window, |app, cx| {
            let mut other = pin_with_report();
            other.tree_id = "u".into();
            app.pins = vec![other];
            app.active_tree = Some("u".into());
            cx.invalidate();
        });
        ask(&window, |_, _| ());
        let other = olo_kit::lint::nodes(&window);
        let (drawn, on_the_other) = (named(&other, "Group", "Docs Handoff").len(), named(&other, "Button", olo_kit::words::tr("Stop")).len());
        let from_the_other_project = ask(&window, stop_saving);
        let from_another_host = ask(&window, |app, cx| {
            (app.pins, app.active_tree) = (vec![pin_with_report()], Some("t".into()));
            stop_saving_from_another_host(app, cx)
        });
        let from_its_own = ask(&window, stop_saving);
        release.send(()).unwrap();
        olo_kit::lint::until_drawn(&window, "the pin-file save to finish", |app, _| app.pins_pane.files.saving.is_empty());
        window.close();
        assert_eq!((on_its_own, drawn, on_the_other), (1, 1, 0), "Stop on the save's own pin; the other project's pin drawn; Stop on it");
        assert_eq!(
            (from_the_other_project, from_another_host, from_its_own),
            ((false, false), (false, false), (true, true)),
            "Stop Saving offered, and the save stopped: from another project, from another host, from its own pins"
        );
    }

    /// A pin Activity's preview draws follows its saved file as Agent Pins does: looked at
    /// again, the window finds a file gone, or back, on a worker, for a pin's row and for a
    /// pin's question. (Fault: Activity checked again only its own file rows, so the
    /// preview kept Open for a file deleted, and Save for one put back.)
    #[test]
    fn a_pin_in_activitys_preview_follows_its_saved_file() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-files-preview");
        let path = dir.join("report.md");
        std::fs::write(&path, "report").unwrap();
        let (window, checks) = on_a_saved_report(&path);
        let looper = ask(&window, |_, _| std::thread::current().id());
        let choose = |seq: u64| {
            ask(&window, move |app, cx| {
                app.activity.selected = [seq].into();
                app.activity_sync_rows();
                cx.invalidate();
            })
        };
        let look = || {
            ask(&window, |app, cx| {
                olo_kit::View::window_activated(app, true, cx);
                cx.invalidate();
            })
        };
        // (The pin's own buttons, in its box: Activity's foot has an Open and a Save too.)
        let offers = |what: &str, open: usize, save: usize| {
            until_nodes(&window, what, |nodes| {
                let Some(boxed) = named(nodes, "Group", "Docs Handoff").first().copied() else { return false };
                let within = |label: &'static str| named(nodes, "Button", olo_kit::words::tr(label)).into_iter().filter(|b| inside(b, boxed)).count();
                (within("Open"), within("Save")) == (open, save)
            });
        };
        ask(&window, show_the_pin_in_activity);
        choose(2);
        offers("Open in the pin's preview", 1, 0);
        std::fs::remove_file(&path).unwrap();
        look();
        offers("Save in the pin's preview once the file is gone", 0, 1);
        choose(1);
        offers("Save in the preview of the pin's question", 0, 1);
        std::fs::write(&path, "report").unwrap();
        look();
        offers("Open in the preview of the pin's question once the file is back", 1, 0);
        let by: Vec<_> = checks.try_iter().collect();
        saved_io_test::unwatch(&path);
        window.close();
        assert!(!by.is_empty() && !by.contains(&looper), "the file's checks: {}, on the window's thread: {}", by.len(), by.contains(&looper));
    }

    /// A pin removed while its file is being saved leaves the save running, says so once,
    /// and leaves the way to stop it: View ▸ Actions ▸ Stop Saving, on Agent Pins in the
    /// save's project on its host. (Fault: with the pin gone nothing stopped the save, and
    /// every other pin's Save stayed disabled until it ended.)
    #[test]
    fn a_save_whose_pin_is_removed_can_still_be_stopped() {
        let Some(home) = in_a_home_of_its_own("pins::pin_files::tests::a_save_whose_pin_is_removed_can_still_be_stopped") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let (window, release, folder, _host) = a_held_save(&home);
        let said = removed_while_saving();
        let toast = ask(&window, |app, cx| {
            app.pins_came(Vec::new(), cx);
            cx.invalidate();
            app.toast.clone()
        });
        ask(&window, |_, _| ());
        let drawn = olo_kit::lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some(said.as_str()));
        let again = ask(&window, |app, cx| {
            app.toast = None;
            app.pins_came(Vec::new(), cx);
            app.toast.clone()
        });
        let from_another_project = ask(&window, |app, cx| {
            app.active_tree = Some("u".into());
            let stopped = stop_saving(app, cx);
            app.active_tree = Some("t".into());
            stopped
        });
        let from_another_host = ask(&window, stop_saving_from_another_host);
        let from_its_own = ask(&window, stop_saving);
        release.send(()).unwrap();
        olo_kit::lint::until_drawn(&window, "the pin-file save to end", |app, _| app.pins_pane.files.saving.is_empty());
        let left = std::fs::read_dir(&folder).map_or(0, |files| files.count());
        window.close();
        assert_eq!(
            ((toast, drawn, again), (from_another_project, from_another_host, from_its_own, left)),
            ((Some((said, false)), true, None), ((false, false), (false, false), (true, true), 0)),
            "what was said as the pin went, in plain ink, whether the window shows it, and what the next pins said; Stop Saving offered and the save stopped from another project, from another host \
             and from its own, and the files left in the folder"
        );
    }

    /// A pin in Activity's preview is a pin shown only while the preview is drawn. With the
    /// preview hidden, looking at the window checks none of its files, and nothing there
    /// stops a save of it. (Fault: the row selected was enough, also with no preview on
    /// screen.)
    #[test]
    fn a_pin_in_a_hidden_preview_is_not_a_pin_shown() {
        // (The window looked at, and Stop sent for a save of the pin: the checks of saved
        // files started, and whether the save was stopped.)
        fn looked_and_stopped(app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>) -> (usize, bool) {
            let stop = Arc::new(AtomicBool::new(false));
            let progress = Progress { name: "report.md".into(), index: 1, count: 1, done: 0, total: 6 };
            app.pins_pane.files.saving.push(PinSaving { host: String::new(), tree: "t".into(), pin: "docs".into(), stop: stop.clone(), progress, removed_said: false });
            olo_kit::View::window_activated(app, true, cx);
            app.pin_action_command("pins.stop_save", cx);
            app.pins_pane.files.saving.clear();
            (app.activity.checks_under_way(), stop.load(Ordering::Relaxed))
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-files-hidden-preview");
        let path = dir.join("report.md");
        std::fs::write(&path, "report").unwrap();
        let (window, _checks) = on_a_saved_report(&path);
        let settled = |what: &str| olo_kit::lint::until_drawn(&window, what, |app, _| app.activity.checks_under_way() == 0);
        until_nodes(&window, "Open for the saved file", |nodes| named(nodes, "Button", olo_kit::words::tr("Open")).len() == 1);
        ask(&window, |app, cx| {
            show_the_pin_in_activity(app, cx);
            app.activity.selected = [2].into();
            app.activity_sync_rows();
            assert!(app.command("preview", cx) && app.activity.split.collapsed(), "View ▸ Hide Preview");
        });
        until_nodes(&window, "Activity with its preview hidden", |nodes| named(nodes, "Group", "Docs Handoff").is_empty() && !named(nodes, "Splitter", "Activity Preview").is_empty());
        settled("the first check of the file");
        let hidden = ask(&window, looked_and_stopped);
        ask(&window, |app, cx| assert!(app.command("preview", cx) && !app.activity.split.collapsed(), "View ▸ Show Preview"));
        until_nodes(&window, "the pin in Activity's preview", |nodes| !named(nodes, "Group", "Docs Handoff").is_empty());
        settled("the checks started before");
        let shown = ask(&window, looked_and_stopped);
        // (No host: the notice that none is connected stands in the page's place.)
        ask(&window, |app, cx| {
            app.connecting = false;
            cx.invalidate();
        });
        until_nodes(&window, "the notice in the page's place", |nodes| named(nodes, "Group", "Docs Handoff").is_empty());
        settled("the checks started before");
        let disconnected = ask(&window, looked_and_stopped);
        saved_io_test::unwatch(&path);
        window.close();
        // (A window too narrow for the sidebar and the page: one at a time.)
        let (narrow, _checks) = on_a_saved_report_in(&path, 407.0);
        let settled = |what: &str| olo_kit::lint::until_drawn(&narrow, what, |app, _| app.activity.checks_under_way() == 0);
        ask(&narrow, |app, cx| {
            show_the_pin_in_activity(app, cx);
            app.activity.selected = [2].into();
            app.activity_sync_rows();
            app.message(Msg::SidePagePressed, cx);
        });
        until_nodes(&narrow, "the pin in Activity's preview, the page in front", |nodes| !named(nodes, "Group", "Docs Handoff").is_empty());
        ask(&narrow, |app, cx| {
            app.message(Msg::ShowSidebar, cx);
            assert!(app.side_pane.alone() && app.side_pane.showing(), "at 407 points the sidebar doesn't stand alone in front");
        });
        until_nodes(&narrow, "the sidebar in the page's place", |nodes| named(nodes, "Group", "Docs Handoff").is_empty());
        settled("the checks started before");
        let behind_the_sidebar = ask(&narrow, looked_and_stopped);
        saved_io_test::unwatch(&path);
        narrow.close();
        assert_eq!(
            (hidden, shown, disconnected, behind_the_sidebar),
            ((0, false), (1, true), (0, false), (0, false)),
            "checks started and the save stopped: with the preview hidden, with it shown, with no host connected, with the sidebar alone in a narrow window"
        );
    }

    /// The host of a project t whose pins are gone.
    fn with_no_pins(request: &Request) -> Option<Result<ResponseData, &'static str>> {
        match request {
            Request::TreeList => Some(Ok(ResponseData::Trees(vec![crate::projects::test_host::project("t", "t", 0)]))),
            Request::PinList { .. } => Some(Ok(ResponseData::Pins(Vec::new()))),
            _ => None,
        }
    }

    /// Remove Pin chosen for the pin whose report is being saved, the host's news of the
    /// pins coming before the answer (`told_first`, the daemon's order) or after it: what
    /// the window says once Remove Pin is answered, and once it has the news too.
    fn remove_the_pin_being_saved(test: &str, told_first: bool) {
        let Some(home) = in_a_home_of_its_own(test) else { return };
        let _lint = olo_kit::lint::Lint::new();
        let (window, release, _folder, _host) = a_held_save_on(&home, with_no_pins);
        ask(&window, move |app, cx| {
            app.message(Msg::Pins(PinsMsg::Remove("docs".into())), cx);
            if told_first {
                app.message(no_pins_left(), cx);
            }
        });
        olo_kit::lint::until_drawn(&window, "Remove Pin to be answered", |app, _| app.actions_out == 0);
        let answered = ask(&window, |app, _| app.toast.clone());
        let told = ask(&window, |app, cx| {
            app.message(no_pins_left(), cx);
            app.toast.clone()
        });
        release.send(()).unwrap();
        olo_kit::lint::until_drawn(&window, "the pin-file save to end", |app, _| app.pins_pane.files.saving.is_empty());
        window.close();
        let said = Some((removed_while_saving(), false));
        assert_eq!((answered, told), (said.clone(), said), "what the window says once Remove Pin is answered, and once the host has told of the pins too");
    }

    /// A person who removes the pin whose file is being saved is told the save goes on and
    /// where to stop it, and that stays up. (Fault: Remove Pin's own “Removed …” took its
    /// place as soon as the host answered, and the notice is said once for a save.)
    #[test]
    fn a_pin_removed_here_while_saving_keeps_its_notice() {
        remove_the_pin_being_saved("pins::pin_files::tests::a_pin_removed_here_while_saving_keeps_its_notice", true);
    }

    /// The same where the host's answer comes before its news of the pins.
    #[test]
    fn a_pin_removed_here_keeps_its_notice_when_the_news_comes_last() {
        remove_the_pin_being_saved("pins::pin_files::tests::a_pin_removed_here_keeps_its_notice_when_the_news_comes_last", false);
    }

    /// A host that fails to list its pins.
    fn with_pins_unlisted(request: &Request) -> Option<Result<ResponseData, &'static str>> {
        matches!(request, Request::PinList { .. }).then_some(Err("The pins could not be read."))
    }

    /// A listing of the project whose pins the host failed to read says nothing of a pin
    /// removed: the pin may be there still. The host's next news that it is gone is said.
    /// (Fault: the failed listing counted as no pins, so the window said the pin was
    /// removed, and had nothing left to say when it was.)
    #[test]
    fn a_pin_listing_that_failed_removes_no_pin() {
        let Some(home) = in_a_home_of_its_own("pins::pin_files::tests::a_pin_listing_that_failed_removes_no_pin") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let (window, release, _folder, _host) = a_held_save_on(&home, with_pins_unlisted);
        window.update(|app, cx| app.refresh_project(cx));
        olo_kit::lint::until_drawn(&window, "the project read again", |app, _| app.last_updated.is_some());
        let unlisted = ask(&window, |app, _| (app.toast.take(), app.pins_pane.files.saving.iter().any(|saving| saving.removed_said)));
        let removed = ask(&window, |app, cx| {
            app.message(no_pins_left(), cx);
            app.toast.clone()
        });
        release.send(()).unwrap();
        olo_kit::lint::until_drawn(&window, "the pin-file save to end", |app, _| app.pins_pane.files.saving.is_empty());
        window.close();
        assert_eq!(
            (unlisted, removed),
            ((None, false), Some((removed_while_saving(), false))),
            "what the failed listing said, and whether the save's notice was spent on it; what the host's news of the pin gone said"
        );
    }

    #[test]
    fn a_pin_file_resolves_downloads_once_off_the_window_looper() {
        let Some(home) = in_a_home_of_its_own("pins::pin_files::tests::a_pin_file_resolves_downloads_once_off_the_window_looper") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let socket = home.join("d.sock");
        let (_asked, fetched) = pins_host(&socket, vec![("i-report".into(), b"report".to_vec())], 0);
        let conn = conn_to(&socket);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(vec![pin_with_report()], Some(conn), cx));
        let looper = ask(&window, |_, _| std::thread::current().id());
        let folder = choose_downloads(&home, "Inbound").join("Olo Agent Armada/olo-armadad");
        let config = home.join("config/user-dirs.dirs");
        let resolutions = saved_io_test::watch(config.clone());
        let (entered, release) = saved_io_test::hold(config.clone());
        window.update(save_report);
        let resolver = entered.recv_timeout(WAIT).unwrap();
        if resolver != looper {
            assert!(ask(&window, |app, _| !app.pins_pane.files.saving.is_empty()));
        }
        release.send(()).unwrap();
        assert_eq!(fetched.recv_timeout(WAIT).unwrap(), "i-report");
        olo_kit::lint::until_drawn(&window, "the pin-file save to finish", |app, _| app.pins_pane.files.saving.is_empty());
        saved_io_test::unwatch(&config);
        assert_eq!(std::fs::read(folder.join("report.md")).unwrap(), b"report");
        window.close();
        assert_ne!(resolver, looper, "pin-file Save resolved Downloads on Armada's window looper");
        assert_eq!(resolutions.try_iter().collect::<Vec<_>>(), [resolver], "completion must use the worker's folder without resolving Downloads again");
    }

    #[test]
    fn a_pin_file_save_reports_its_original_folder_after_a_host_switch() {
        let Some(home) = in_a_home_of_its_own("pins::pin_files::tests::a_pin_file_save_reports_its_original_folder_after_a_host_switch") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let source = home.join("a.sock");
        let next = home.join("b.sock");
        let (_source_requests, fetched) = pins_host(&source, vec![("i-report".into(), b"report".to_vec())], 0);
        let (_next_requests, next_fetches) = pins_host(&next, Vec::new(), 0);
        let (source_conn, next_conn) = (conn_to(&source), conn_to(&next));
        let host = |id: &str, label: &str| serde_json::from_value::<crate::config::HostEntry>(serde_json::json!({"id": id, "label": label, "address": "local"})).unwrap();
        let (alpha, beta) = (host("alpha", "Alpha"), host("beta", "Beta"));
        let first_host = alpha.clone();
        let second_host = beta.clone();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| {
            let mut app = on_pins(vec![pin_with_report()], Some(source_conn), cx);
            app.config.hosts = vec![alpha.clone(), beta];
            app.config.active_host_id = Some(alpha.id.clone());
            app.connected_host_id = Some(alpha.id.clone());
            app.connected_host = Some(alpha);
            app
        });
        let folder = choose_downloads(&home, "Inbound A").join("Olo Agent Armada/Alpha");
        let (entered, release) = saved_io_test::hold(folder.clone());
        window.update(save_report);
        assert_eq!(fetched.recv_timeout(WAIT).unwrap(), "i-report");
        entered.recv_timeout(WAIT).unwrap();
        let other = choose_downloads(&home, "Inbound B").join("Olo Agent Armada/Beta");
        ask(&window, move |app, cx| {
            app.leave_host(cx);
            app.config.active_host_id = Some(second_host.id.clone());
            app.connected_host_id = Some(second_host.id.clone());
            app.connected_host = Some(second_host);
            app.conn = Some(next_conn);
            assert_eq!(app.saves_under(), "Beta");
        });
        release.send(()).unwrap();
        olo_kit::lint::until_drawn(&window, "the original pin-file save to finish", |app, _| app.pins_pane.files.saving.is_empty());
        let notice = ask(&window, |app, _| app.toast.clone()).unwrap();
        assert_eq!(std::fs::read(folder.join("report.md")).unwrap(), b"report");
        assert!(!other.exists());
        assert!(next_fetches.try_recv().is_err());
        let stored = ask(&window, move |app, _| app.activity.saved.get(&format!("{}\n{}", first_host.id, first_host.address), "t", "i-report").cloned());
        assert_eq!(stored, Some(folder.join("report.md")));
        window.close();
        assert_eq!(notice, (olo_kit::tr!("Saved in {}.", folder.display()), false));
    }

    fn stop_before_fetching_a_pin_file(test: &str, while_resolving: bool) {
        let Some(home) = in_a_home_of_its_own(test) else { return };
        let _lint = olo_kit::lint::Lint::new();
        let socket = home.join("d.sock");
        let (_asked, fetched) = pins_host(&socket, vec![("i-report".into(), b"report".to_vec()), ("i-empty".into(), Vec::new())], 0);
        let conn = conn_to(&socket);
        let mut docs = pin_with_report();
        if while_resolving {
            docs.files.clear();
        }
        docs.files.push(file("empty", "empty.md", b"", ""));
        let items = docs.files.iter().map(|f| f.item_id.clone()).collect();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(vec![docs], Some(conn), cx));
        let folder = choose_downloads(&home, "Inbound").join("Olo Agent Armada/olo-armadad");
        let first = folder.join("report.md");
        let held = if while_resolving { home.join("config/user-dirs.dirs") } else { first.clone() };
        let (entered, release) = saved_io_test::hold(held);
        window.update(move |app, cx| app.message(Msg::Pins(PinsMsg::Files(FilesMsg::Save("docs".into(), items))), cx));
        entered.recv_timeout(WAIT).unwrap();
        ask(&window, |app, cx| {
            assert!(!app.pins_pane.files.saving.is_empty());
            app.pin_action_command("pins.stop_save", cx);
        });
        release.send(()).unwrap();
        olo_kit::lint::until_drawn(&window, "the stopped pin-file save to release its slot", |app, _| app.pins_pane.files.saving.is_empty());
        let (notice, saved_first, saved_empty) =
            ask(&window, |app, _| (app.toast.clone().unwrap(), app.activity.saved.get("", "t", "i-report").cloned(), app.activity.saved.get("", "t", "i-empty").cloned()));
        let state = crate::activity_tab::Saved::file_in(&olo_kit::state_dir());
        let persisted: Value = match std::fs::read(state) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
            Err(e) => panic!("could not read the saved-pin record: {e}"),
        };
        let expected_fetches = if while_resolving { Vec::new() } else { vec!["i-report".to_owned()] };
        assert_eq!(notice, (olo_kit::tr!("Saving stopped: what was saved before is kept.").to_owned(), false));
        if !while_resolving {
            assert_eq!(std::fs::read(&first).unwrap(), b"report");
            assert_eq!(saved_first, Some(first));
            assert!(persisted["hosts"][""]["t"]["i-report"].is_string());
        }
        window.close();
        let actual = (fetched.try_iter().collect::<Vec<_>>(), folder.join("empty.md").exists(), saved_empty, persisted["hosts"][""]["t"]["i-empty"].is_null());
        assert_eq!(actual, (expected_fetches, false, None, true), "Stop must skip the pending Get and leave the empty file unsaved");
    }

    #[test]
    fn stopping_a_pin_save_during_folder_lookup_skips_the_first_get() {
        stop_before_fetching_a_pin_file("pins::pin_files::tests::stopping_a_pin_save_during_folder_lookup_skips_the_first_get", true);
    }

    #[test]
    fn stopping_a_pin_save_after_one_file_skips_the_next_get() {
        stop_before_fetching_a_pin_file("pins::pin_files::tests::stopping_a_pin_save_after_one_file_skips_the_next_get", false);
    }

    /// The middle of `node`, clicked as the person clicks it.
    fn click(window: &olo_kit::WindowHandle<ArmadaApp>, node: &UiNode) {
        let at = olo_kit::point(px(node.x + node.width / 2.0), px(node.y + node.height / 2.0));
        ask(window, move |_, cx| cx.click_at(at));
    }

    /// A file's Save, pressed, fetches it from the host the pin is on and puts its bytes,
    /// checked, in Downloads ▸ Olo Agent Armada ▸ HOST under its name, never runnable; its
    /// row then offers Open and Show in Folder, still in a window opened after (what was
    /// saved remembered where Activity remembers its own). Nothing else is fetched, and
    /// nothing else is left in the folder. (In a home of its own: a Save writes in the
    /// home's Downloads.)
    #[test]
    fn a_pins_file_saved_is_in_downloads_checked_and_then_opened_from_there() {
        let Some(home) = in_a_home_of_its_own("pins::pin_files::tests::a_pins_file_saved_is_in_downloads_checked_and_then_opened_from_there") else { return };
        let _lint = olo_kit::lint::Lint::new();
        const REPORT: &[u8] = b"#!/bin/sh\necho the week's report\n";
        let sock = home.join("d.sock");
        let (_, fetched) = pins_host(&sock, vec![("i-report.md".into(), REPORT.to_vec()), ("i-notes.md".into(), b"notes".to_vec())], 0);
        let mut docs = pin("docs", "Docs Handoff", false, serde_json::json!({ "type": "text", "text": "The pages, for you." }), Value::Null, 1);
        docs.files = vec![file("report.md", "report.md", REPORT, "The week's report."), file("notes.md", "notes.md", b"notes", "")];
        let open = |docs: PinInfo| {
            let conn = conn_to(&sock);
            olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_pins(vec![docs], Some(conn), cx))
        };
        let window = open(docs.clone());
        let nodes = until_nodes(&window, "each file's Save", |nodes| named(nodes, "Button", "Save").len() == 2);
        assert_eq!(named(&nodes, "Button", "Save All").len(), 1, "Save All, with two files not saved");
        let name = named(&nodes, "Label", "report.md")[0];
        let save = *named(&nodes, "Button", "Save").iter().find(|b| b.y < name.y + name.height && name.y < b.y + b.height).expect("report.md's Save beside its name");
        click(&window, save);
        assert_eq!(fetched.recv_timeout(WAIT).ok().as_deref(), Some("i-report.md"));
        until_nodes(&window, "its Open and Show in Folder", |nodes| named(nodes, "Button", "Open").len() == 1 && named(nodes, "Button", "Show in Folder").len() == 1 && named(nodes, "Button", "Save").len() == 1);
        let folder = home.join("Downloads").join("Olo Agent Armada").join("olo-armadad");
        let saved = folder.join("report.md");
        assert_eq!(std::fs::read(&saved).unwrap(), REPORT);
        let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&saved).unwrap().permissions());
        assert_eq!(mode & 0o111, 0, "a saved file can be run: {mode:o}");
        let names: Vec<String> = std::fs::read_dir(&folder).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["report.md"]);
        window.close();
        let again = open(docs);
        until_nodes(&again, "Open, in a window opened after", |nodes| named(nodes, "Button", "Open").len() == 1);
        again.close();
        assert!(fetched.try_recv().is_err(), "something else was fetched");
    }

    /// A pin with files draws clean in every look and scale in the tab's narrowest column
    /// (about 290 points, two across) and in one and three: a name of 140 characters cut
    /// on its line, inside its pin, as are its buttons; a note of three lines; a file a
    /// block places, one under the blocks, one saved (Open and Show in Folder), and Save
    /// All for the two that aren't; its note a control's room under its buttons where they
    /// go under its name. In English, and in Russian, whose buttons are wider and go under
    /// a name in wider pins, run alone in a process of its own. (Faults: a name run out of
    /// its box, buttons pushed past the pin's edge; a note 2 points under Save, in Russian,
    /// found-6 d.)
    #[test]
    fn ui_lint_a_pins_files_fit_its_narrowest_column() {
        crate::projects::test_host::alone_in("ru", "pins::pin_files::tests::ui_lint_a_pins_files_fit_its_narrowest_column");
        let mut lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-files-lint");
        std::fs::write(dir.join("summary.md"), "saved").unwrap();
        let long = format!("{}.md", "the-release-notes-for-every-host-and-every-agent-in-this-project-with-each-change-said-in-full-for-the-person-to-read-before-the-upgrade-goes".chars().take(137).collect::<String>());
        let view = serde_json::json!({ "type": "column", "children": [{ "type": "text", "text": "What I made for you this week." }, { "type": "file", "file": "summary.md", "note": "Read this first." }] });
        let mut docs = pin("docs", "Docs Handoff", false, view, Value::Null, 1);
        docs.files = vec![
            file("summary.md", "summary.md", b"saved", ""),
            file("notes", &long, &[b'n'; 48_000], "The notes for the release, each host's changes in turn.\nRead them before Thursday.\nAsk me for anything left out."),
            file("plan.md", "plan.md", &[b'p'; 3_000], ""),
        ];
        let others = ["Alpha", "Beta"].map(|t| pin(&t.to_lowercase(), t, false, serde_json::json!({ "type": "text", "text": t }), Value::Null, 1));
        let pins: Vec<PinInfo> = std::iter::once(docs).chain(others).collect();
        let saved: crate::activity_tab::Saved = serde_json::from_value(serde_json::json!({ "hosts": { "": { "t": { "i-summary.md": dir.join("summary.md") } } } })).unwrap();
        let (mut widths, mut under) = (Vec::new(), false);
        for width in [760.0, 923.0, 955.0, 1500.0] {
            let options = WindowOptions::new("Olo Agent Armada", width, 760.0);
            let build = {
                let (pins, saved) = (pins.clone(), saved.clone());
                move |cx: &mut Cx<ArmadaApp>| {
                    let mut app = on_pins(pins.clone(), None, cx);
                    app.activity.saved = saved.clone();
                    app
                }
            };
            let found: Vec<_> = lint.window(&options, build.clone()).into_iter().filter(|f| f.kind != "fit" || !(f.text.contains("above its bottom") || f.text.contains("empty at the bottom"))).collect();
            olo_kit::lint::assert_clean(&format!("a pin's files, {width} wide"), &found);
            let trees = lint.trees(&options, build);
            let nodes = trees.iter().map(|(_, nodes)| nodes).find(|nodes| !named(nodes, "Group", "Docs Handoff").is_empty()).expect("the pin is drawn");
            let boxed = named(nodes, "Group", "Docs Handoff")[0];
            widths.push(boxed.width.round());
            let name = named(nodes, "Label", &long);
            assert!(name.len() == 1 && inside(name[0], boxed), "{width}: the long name inside its pin: {name:?}");
            for label in ["Save", "Save All", "Open", "Show in Folder"].map(olo_kit::words::tr) {
                let buttons = named(nodes, "Button", label);
                assert!(!buttons.is_empty() && buttons.iter().all(|b| inside(b, boxed)), "{width}: {label} inside the pin: {buttons:?}");
            }
            assert_eq!(named(nodes, "Button", olo_kit::words::tr("Save")).len(), 2, "{width}: Save for the two not saved");
            // (The long file's note, and the nearest button over it: its Save, beside its
            // name or under it.)
            let note = nodes.iter().find(|n| n.role == "Label" && n.name.as_deref().is_some_and(|s| s.starts_with("The notes for the release"))).expect("the note is drawn");
            let over = nodes
                .iter()
                .filter(|n| n.role == "Button" && n.y + n.height <= note.y + 0.5 && n.x < note.x + note.width && note.x < n.x + n.width)
                .max_by(|a, b| (a.y + a.height).total_cmp(&(b.y + b.height)))
                .expect("its Save");
            let gap = note.y - (over.y + over.height);
            assert!(gap >= m::TIGHT - 0.5, "{width}: the note {gap:.1} under {:?}", over.name);
            under |= named(nodes, "Label", &long).first().is_some_and(|name| over.y >= name.y + name.height - 0.5);
        }
        assert!(widths.iter().any(|w| *w <= 300.0), "the narrowest column wasn't tried: {widths:?}");
        assert!(under, "a file's buttons never went under its name: {widths:?}");
    }
}
