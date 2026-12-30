//! A pin's `attach` block (ARMADA-HOST-3 C; Ben, 2026-12-08: "also support pins that have
//! an attach file functionality on them so e.g. if an agent wants something from me, like
//! a screenshot, it can add a button for me to attach that"): the message bar's control
//! (`attachments.rs`), in a pin.
//!
//! `{"type": "attach", "id": "shot", "label": "…", "most": 1, "kind": "pictures"}`
//! (`pin_view::AttachBlock`): its label as a field's; Attach… and a line naming who gets
//! what is attached ("For b-api, sent with this pin’s next press": the agent's picture shows it
//! too, so it says no "you"); under them each file attached, its
//! name, size and a way to take it off. Files come by Attach… (the kit's file panel:
//! several where the block takes more than one, pictures first where it asks for them), by
//! a drop on the block itself (never elsewhere in the tab), or by Paste while the keyboard
//! is in the block (files copied, or a picture, its bytes held here). A file past what the
//! block takes, a folder, what isn't a file (a pipe, a device, a socket) or one that can't be
//! read is said, not attached.
//!
//! Nothing leaves this computer before a press of the pin's: until then what is attached
//! is this app's alone, held for that block of that pin and the owner it had then (its
//! [`PinSlot`] and [`Held::owner`]). The pin set again with another owner, or without the
//! block, or removed: what was held is emptied, said on the status line, and sent to
//! nobody. A pin made again by its name is another: it is given nothing of the first's, not
//! what was being chosen or pasted for that, nor what a press of that didn't take. Where the
//! block can't take files (not connected, a host older, an owner whose record is gone, a
//! program's pin), Attach… is off and one line says why; a drop or a paste on it says so
//! too. In the picture drawn for the pin's agent it is as set: never what a person attached,
//! nor why it is off here.
//!
//! A press of the pin's own buttons (never a grid row's) takes them: checked again against
//! the pin as it is shown then, taken out of their blocks while it goes, put in the owner's
//! own folder as the bar's are (`transfers::put_for_message`, all or none), and named to
//! the daemon by block (`Request::PinAction`'s `attached`), which checks them again and
//! names them to the owner under the press's words. One that can't be put (gone, or not
//! readable now) sends none of the press; a press refused takes away what was put for it:
//! either way the files are back on their blocks, and why is said there.

use olo_armada_proto::PinAttached;
use olo_armada_proto::pin_view::{AttachBlock, pin_attach_blocks};
use olo_kit::ExternalPaths;
use olo_kit::file_panel::{FilePanel, Filter, PanelResult};

use super::*;
use crate::attachments::{AttachFor, AttachMsg, Attached, Attachments, PinSlot, Unsized, attach_button_of, attached_row};
use crate::transfers::Clipboard;

/// The code of a press none of which went because its files couldn't all be put in its
/// owner's folder: the app's own, never a daemon's.
pub(super) const FILES_NOT_PUT: &str = "files_not_put";

/// Names of a press's files, by the block each is for.
pub(super) type FilesByBlock = std::collections::BTreeMap<String, Vec<String>>;

/// What a person attached to one attach block, held for its pin and the owner it had.
pub(crate) struct Held {
    owner: String,
    /// The pin's title, as said where what is held is emptied.
    title: String,
    files: Attachments,
}

/// Files travel with the press. Only the visit that sent them can
/// put a notice on the window's status line when the reply arrives.
pub(super) struct PressedFiles {
    connection: u64,
    project: u64,
    blocks: Vec<(PinSlot, Held)>,
}

impl ArmadaApp {
    /// What [`ArmadaApp::press_files`] took out of a pin's blocks goes with press `serial`: the
    /// files, by block.
    pub(super) fn files_pressed(&mut self, serial: u64, held: Vec<(PinSlot, Held)>) -> Vec<(PinSlot, Vec<Attached>)> {
        let files = held.iter().map(|(slot, held)| (slot.clone(), held.files.files().to_vec())).collect();
        if !held.is_empty() {
            self.pins_pane.pressing.insert(serial, PressedFiles { connection: self.connect_generation, project: self.project_generation, blocks: held });
        }
        files
    }
}

impl PinsPane {
    /// How many of `slot`'s files are on their way with presses.
    fn going(&self, slot: &PinSlot) -> usize {
        self.pressing.values().flat_map(|press| &press.blocks).filter(|(of, _)| of == slot).map(|(_, held)| held.files.files().len()).sum()
    }

    /// Attach block `block` of pin `pin` (`at` its place among the pin's blocks), `width`
    /// across.
    pub(super) fn pin_attach_block<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, block: &Value, width: f32, at: usize) -> Element {
        // (Said for its agent, as the pins' other notes are.)
        let note = |what: String| StringView::new(what).small(true).dim(true).wrap(true).into_element();
        let Some(attach) = AttachBlock::of(block) else { return note(String::new()) };
        // (A grid row's press is about its row: it carries no files. Said in English, for its agent,
        // never a catalog's word.)
        const IN_A_ROW: &str = "(An attach block can’t be in a grid’s row: its files go with a press of the pin’s own buttons.)";
        if self.row.is_some() {
            return note(IN_A_ROW.into());
        }
        if !olo_armada_proto::pin_picture_key_ok(&attach.id) {
            return note("(An attach block’s \"id\" is letters, digits, '-', '_' and '.', at most 64 of them.)".into());
        }
        self.asks.controls.attachments.push(attach.clone());
        let data = self.binding(pin);
        let agent_id = self.pin_attach_target.as_ref().and_then(|r| r.as_ref().ok()).cloned().unwrap_or_default();
        let slot = PinSlot { of: self.of(pin), block: attach.id.clone(), agent_id };
        let files: Vec<Attached> = self.attached.get(&slot).filter(|held| held.owner == pin.owner).map(|held| held.files.files().to_vec()).unwrap_or_default();
        // (Drawn for its agent: as set, never why it is off here, nor what a press of the
        // person's is doing with it; but a program's, which no press gives files, said as one.)
        let person = self.decided.is_none();
        let why = match self.decided {
            None => self.pin_attach_target.as_ref().and_then(|r| r.as_ref().err()).cloned(),
            Some(_) => self.owners.get(&pin.owner).filter(|(cli, _)| *cli == CliKind::Command).map(|_| olo_kit::tr!("{} is a program: a press gives it words alone, never files.", pin.owner)),
        };
        let going = person.then(|| self.attach_progress.get(&slot).cloned()).flatten();
        let said = person.then(|| self.attach_said.get(&slot).cloned()).flatten();
        let sending = person && self.sending_on(pin).is_some();
        let full = files.len() + self.going(&slot) >= attach.most;
        let of = AttachFor::Pin(slot);

        let mut col = div().flex().flex_col().gap(px(LABEL_OVER)).w_full();
        let label = clean(&prop_text(block, data, "label"), MOST_LABEL);
        if !label.is_empty() {
            let (label, said) = label_lines(label, width, self.set.small);
            if let Some(said) = said {
                self.decide(format!("{}: {said}", olo_armada_proto::pin_view::named(block, data, at)));
            }
            col = col.child(label);
        }
        let tip = match &why {
            Some(why) => why.clone(),
            None if full => takes_said(attach.most),
            None => olo_kit::tr!("Files for {}: each is put in its own folder when you press one of this pin’s buttons, and it is told where.", pin.owner),
        };
        let (button, button_w) = attach_button_of(
            Some(format!("pin {} attach {}", pin.name, attach.id)),
            why.is_none() && !full && !sending && self.conn.is_some(),
            tip,
            cx.msg(H::pin_msg(PinsMsg::Attach(AttachMsg::Choose(of.clone())))),
        );
        // (Who gets it, or why it can't go: beside Attach… where it fits whole, else under it.)
        let line = why.unwrap_or_else(|| olo_kit::tr!("For {}, sent with this pin’s next press", pin.owner));
        let line_w = f32::from(style::text_width(SharedString::from(line.clone()), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
        let control = if button_w + m::TIGHT + line_w <= width {
            div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().child(button).child(StringView::new(line).small(true).dim(true).height(m::CONTROL_HEIGHT).beside(style::PLAIN_SIZE))
        } else {
            div().flex().flex_col().gap(px(m::TIGHT)).w_full().child(div().flex().flex_row().child(button)).child(StringView::new(line).small(true).dim(true).lines(2))
        };
        let mut under = div().flex().flex_col().gap(px(m::TIGHT)).w_full().child(control);
        // (Its files as its press puts them in the owner's folder, as the bar's say it.)
        if let Some(p) = &going {
            under = under.child(crate::attachments::progress_line(p));
        }
        if !files.is_empty() {
            let ids = format!("pin {} attach {} file", pin.name, attach.id);
            under = under.child(attached_row(&files, width, &ids, |i| cx.msg(H::pin_msg(PinsMsg::Attach(AttachMsg::Remove(of.clone(), i))))));
        }
        if let Some(said) = said {
            under = under.child(olo_kit::widgets::inline_error(said));
        }
        // (A drop on the block is for it alone: the bar at the tab's foot takes its own.)
        let (dropped, keyed) = (of.clone(), of);
        col.child(under)
            .on_drop(cx.msg_with(move |paths: &ExternalPaths| H::pin_msg(PinsMsg::Attach(AttachMsg::Dropped(dropped.clone(), paths.paths().to_vec())))))
            .on_focus_changed(cx.msg_with(move |on: &bool| H::pin_msg(PinsMsg::Attach(AttachMsg::Keyboard(keyed.clone(), *on)))))
            .into_element()
    }
}

/// That a block takes `most` files at most, and how to attach another.
fn takes_said(most: usize) -> String {
    olo_kit::tr!("It takes {} at most: take one off to attach another.", olo_kit::words::count(most as u64, "1 file", "{n} files"))
}

impl ArmadaApp {
    /// The current agent on this pin, or why it can't take files.
    pub(super) fn pin_attach_target(&self, pin: &PinInfo) -> Result<&str, String> {
        if self.conn.is_none() {
            return Err(olo_kit::words::tr("Not connected to olo-armadad.").to_owned());
        }
        // (In the words the tab has for a host older: a fed pin's menu, Full Width.)
        if !self.status.as_ref().is_some_and(|s| s.pin_attach >= 1) {
            return Err(match self.connection_name() {
                crate::HostName::Here => olo_kit::tr!("Update Olo on this computer to attach files to a pin.").to_owned(),
                crate::HostName::Named(host) => olo_kit::tr!("Update Olo on {} to attach files to a pin.", host),
                crate::HostName::Unknown => olo_kit::tr!("Update Olo on the host to attach files to a pin.").to_owned(),
            });
        }
        match self.agents.iter().find(|a| a.tree_id == pin.tree_id && a.handle == pin.owner && !a.agent_id.is_empty()) {
            None => Err(olo_kit::tr!("{} is no longer in this project: nothing can be sent to it.", pin.owner)),
            Some(agent) if agent.cli == CliKind::Command => Err(olo_kit::tr!("{} is a program: it is given your words alone, never files.", pin.owner)),
            Some(agent) => Ok(&agent.agent_id),
        }
    }

    /// The pin and attach block `slot` names, where they are shown now (this host, this
    /// project).
    fn attach_shown(&self, slot: &PinSlot) -> Option<(&PinInfo, AttachBlock)> {
        let pin = self.pin_here(&slot.of)?;
        let attach = pin_attach_blocks(pin).into_iter().find(|a| a.id == slot.block)?;
        Some((pin, attach))
    }

    pub(crate) fn focused_pin_attachment(&self) -> Option<AttachFor> {
        let slot = self.pins_pane.attach_keyboard.as_ref()?;
        let (pin, attach) = self.attach_shown(slot)?;
        let used = self.pins_pane.attached.get(slot).filter(|held| held.owner == pin.owner).map_or(0, |held| held.files.files().len()) + self.pins_pane.going(slot);
        (used < attach.most && self.pin_attach_target(pin).is_ok_and(|id| id == slot.agent_id) && self.pins_pane.sending_on(pin).is_none()).then(|| AttachFor::Pin(slot.clone()))
    }

    /// A pin's attach block's messages (the bar's are `attachments.rs`'s).
    pub(crate) fn pin_attach_message(&mut self, msg: AttachMsg, cx: &mut Cx<Self>) {
        match msg {
            AttachMsg::Choose(AttachFor::Pin(slot)) => {
                let Some((pin, attach)) = self.attach_shown(&slot) else { return };
                if !self.pin_attach_target(pin).is_ok_and(|id| id == slot.agent_id) {
                    return;
                }
                let owner = pin.owner.clone();
                let held = self.pins_pane.attached.get(&slot).map_or(0, |held| held.files.files().len());
                let mut panel = FilePanel::open(std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()));
                if attach.most.saturating_sub(held) > 1 {
                    panel = panel.multiple();
                }
                // (Pictures first where it asks for them: the app's filter, no more.)
                if attach.pictures {
                    panel = panel.filters(vec![Filter::new("Pictures").mime("image/*"), Filter::new("All Files").glob("*")], 0);
                }
                let (to, of) = (cx.messenger(), AttachFor::Pin(slot));
                olo_kit::file_panel::show("Attach Files", panel, move |answer| {
                    let chosen = match answer.result {
                        PanelResult::Chosen(path) => vec![path],
                        PanelResult::Several(paths) => paths,
                        PanelResult::Cancelled => return,
                    };
                    to.send(Msg::Attach(AttachMsg::Chosen(of, owner, chosen)));
                });
            }
            AttachMsg::Chosen(AttachFor::Pin(slot), owner, paths) => self.pin_attach_add(slot, &owner, paths.into_iter().map(Attached::file).collect(), cx),
            AttachMsg::Dropped(AttachFor::Pin(slot), paths) => {
                let Some(owner) = self.attach_shown(&slot).map(|(pin, _)| pin.owner.clone()) else { return };
                self.pin_attach_add(slot, &owner, paths.into_iter().map(Attached::file).collect(), cx);
            }
            AttachMsg::Paste(AttachFor::Pin(slot)) => {
                let Some(owner) = self.attach_shown(&slot).map(|(pin, _)| pin.owner.clone()) else { return };
                let (to, of) = (cx.messenger(), AttachFor::Pin(slot));
                crate::transfers::read_files_or_picture(move |held| {
                    to.send(Msg::Attach(AttachMsg::Pasted(of, owner, held)));
                });
            }
            AttachMsg::Pasted(AttachFor::Pin(slot), owner, held) => {
                let files = match held {
                    Clipboard::Files(paths) => paths.into_iter().map(Attached::file).collect(),
                    Clipboard::Picture { mime, bytes } => vec![Attached::picture(&mime, bytes)],
                    Clipboard::Text(_) | Clipboard::TextTooLarge | Clipboard::Nothing => {
                        self.say(olo_kit::words::tr("The clipboard holds no file or picture to attach.").to_owned(), true, cx);
                        return;
                    }
                };
                self.pin_attach_add(slot, &owner, files, cx);
            }
            // (Where Paste attaches: Edit ▸ Paste while the keyboard is in the block.)
            AttachMsg::Keyboard(AttachFor::Pin(slot), on) => {
                if on {
                    self.pins_pane.attach_keyboard = Some(slot);
                } else if self.pins_pane.attach_keyboard.as_ref() == Some(&slot) {
                    self.pins_pane.attach_keyboard = None;
                }
                cx.invalidate();
            }
            AttachMsg::Progress(AttachFor::Pin(slot), p) => {
                if self.pins_pane.going(&slot) > 0 {
                    self.pins_pane.attach_progress.insert(slot, p);
                    cx.invalidate();
                }
            }
            AttachMsg::Remove(AttachFor::Pin(slot), i) => {
                self.pins_pane.attach_said.remove(&slot);
                if let Some(held) = self.pins_pane.attached.get_mut(&slot) {
                    held.files.remove(i);
                    if held.files.is_empty() {
                        self.pins_pane.attached.remove(&slot);
                    }
                }
                cx.invalidate();
            }
            _ => {}
        }
    }

    /// `files` attached to `slot`'s block for `owner` (its pin's owner when the person chose
    /// them), as many as it takes; what isn't, said on the status line with why.
    fn pin_attach_add(&mut self, slot: PinSlot, owner: &str, files: Vec<Attached>, cx: &mut Cx<Self>) {
        let Some((pin, attach)) = self.attach_shown(&slot) else {
            self.say(olo_kit::tr!("Nothing was attached: “{}” isn’t shown now.", slot.of.name), true, cx);
            return;
        };
        let (title, now) = (pin.title.clone(), pin.owner.clone());
        let agent = match self.pin_attach_target(pin) {
            Ok(agent) => agent,
            Err(why) => return self.say(why, true, cx),
        };
        if now != owner || agent != slot.agent_id {
            self.say(olo_kit::tr!("Nothing was attached: “{}” is {}’s now.", title, now), true, cx);
            return;
        }
        let (files, unread): (Vec<Attached>, Vec<Attached>) = files.into_iter().partition(|file| file.size.is_ok());
        self.pins_pane.attach_said.remove(&slot);
        // (Those on their way with a press count: back on the block, they are its again.)
        let going = self.pins_pane.going(&slot);
        let held = self.pins_pane.attached.entry(slot.clone()).or_insert_with(|| Held { owner: now, title, files: Attachments::default() });
        let left = held.files.add(files, attach.most.saturating_sub(going));
        if held.files.is_empty() {
            self.pins_pane.attached.remove(&slot);
        }
        let said = match unread.first() {
            Some(file) if file.size == Err(Unsized::Folder) => Some(olo_kit::tr!("“{}” is a folder: attach the files in it.", file.name)),
            Some(file) if file.size == Err(Unsized::NotAFile) => Some(olo_kit::tr!("“{}” isn’t a file: it wasn’t attached.", file.name)),
            Some(file) => Some(olo_kit::tr!("“{}” can’t be read: it wasn’t attached.", file.name)),
            None if left > 0 => Some(takes_said(attach.most)),
            None => None,
        };
        if let Some(said) = said {
            self.say(said, true, cx);
        }
        cx.invalidate();
    }

    /// What is held for this project's attach blocks kept only where its pin is still
    /// shown with that block and that owner: the rest emptied, said, and sent to nobody.
    pub(super) fn attached_kept(&mut self, cx: &mut Cx<Self>) {
        self.check_attachments(true, cx);
    }

    fn check_attachments(&mut self, report: bool, cx: &mut Cx<Self>) {
        if !self.pins_confirmed() {
            return;
        }
        let pins = &self.pins;
        let mut emptied = Vec::new();
        let mut attached = std::mem::take(&mut self.pins_pane.attached);
        attached.retain(|slot, held| {
            if !self.pins_pane.is_here(&slot.of) {
                return true;
            }
            let said = match pins.iter().find(|p| self.pins_pane.is_of(&slot.of, p)) {
                None => olo_kit::tr!("What you attached to “{}” was taken off and sent to nobody: the pin was removed.", held.title),
                Some(pin) if !pin_attach_blocks(pin).iter().any(|a| a.id == slot.block) => {
                    olo_kit::tr!("What you attached to “{}” was taken off and sent to nobody: it no longer asks for files.", pin.title)
                }
                Some(pin) if pin.owner != held.owner || self.pin_attach_target(pin).is_ok_and(|id| id != slot.agent_id) => {
                    olo_kit::tr!("What you attached to “{}” was taken off and sent to nobody: it is {}’s now.", pin.title, pin.owner)
                }
                Some(pin) => {
                    held.title.clone_from(&pin.title);
                    return true;
                }
            };
            if report {
                emptied.push(said);
            }
            false
        });
        self.pins_pane.attached = attached;
        if self.pins_pane.attach_keyboard.as_ref().is_some_and(|slot| self.attach_shown(slot).is_none()) {
            self.pins_pane.attach_keyboard = None;
        }
        let gone: Vec<PinSlot> = self.pins_pane.attach_said.keys().filter(|slot| self.pins_pane.is_here(&slot.of) && self.attach_shown(slot).is_none()).cloned().collect();
        for slot in gone {
            self.pins_pane.attach_said.remove(&slot);
        }
        for said in emptied {
            self.say(said, true, cx);
        }
    }

    /// What is attached to pin `of`'s blocks, to go with a press of it, by block: checked
    /// again against the pin as it is shown now ([`Self::attached_kept`]: what was held for
    /// another owner, or a block it no longer has, emptied, said and sent to nobody), and
    /// taken out of the blocks while it goes ([`Self::files_pressed`]). Err where the pin
    /// can't take them now (a host older, its owner a program or gone): said on each block, and
    /// nothing of the press sent.
    pub(super) fn press_files(&mut self, of: &PinOf, visible: &[AttachBlock], cx: &mut Cx<Self>) -> Result<Vec<(PinSlot, Held)>, ()> {
        self.attached_kept(cx);
        let mut slots: Vec<PinSlot> = self.pins_pane.attached.keys().filter(|slot| slot.of == *of).cloned().collect();
        if slots.is_empty() {
            return Ok(Vec::new());
        }
        let why = self.pin_here(of).and_then(|p| self.pin_attach_target(p).err());
        if let Some(why) = why {
            for slot in slots {
                self.pins_pane.attach_said.insert(slot, why.clone());
            }
            cx.invalidate();
            return Err(());
        }
        // A grid can put Attach past the last block this window draws.
        // Keep the files in case the person folds the grid's section.
        let order: HashMap<_, _> = visible.iter().enumerate().map(|(i, a)| (a.id.as_str(), i)).collect();
        if slots.iter().any(|slot| !order.contains_key(slot.block.as_str())) {
            self.say(olo_kit::words::tr("The pin no longer shows the files you attached. Nothing was sent.").to_owned(), true, cx);
            return Err(());
        }
        slots.sort_by_key(|slot| order[slot.block.as_str()]);
        let mut out = Vec::new();
        for slot in slots {
            let Some(held) = self.pins_pane.attached.remove(&slot) else { continue };
            let files = held.files.files();
            self.pins_pane.attach_said.remove(&slot);
            if let Some(first) = files.first() {
                let progress = crate::transfers::Progress { name: first.name.clone(), index: 1, count: files.len(), done: 0, total: 0 };
                self.pins_pane.attach_progress.insert(slot.clone(), progress);
            }
            out.push((slot, held));
        }
        cx.invalidate();
        Ok(out)
    }

    /// Press `serial`'s end, for the blocks whose files went with it: sent, they are gone
    /// from them; not sent, they are back on them, before what was attached since, and why is
    /// said there (where the daemon kept the press as not given its agent, the pin's own
    /// line says it), with those of its files that may still be in the owner's folder (`left`).
    /// Whether it was said there.
    pub(super) fn press_files_ended(&mut self, serial: u64, sent: &Result<(), Option<(String, String)>>, mut left: FilesByBlock, cx: &mut Cx<Self>) -> bool {
        let Some(pressed) = self.pins_pane.pressing.remove(&serial) else { return false };
        let here = pressed.connection == self.connect_generation && pressed.project == self.project_generation && !self.leaving_host();
        // (Where any of its files may be on the host, no block says that nothing was sent.)
        let nothing = left.values().all(Vec::is_empty);
        // All blocks in a press upload to the same owner's folder.
        let owner = pressed.blocks.first().filter(|_| here && !nothing).map(|(_, held)| held.owner.clone());
        let mut said_there = false;
        let mut warned = Vec::new();
        let mut moved = None;
        for (slot, pressed) in pressed.blocks {
            if self.pins_pane.going(&slot) == 0 {
                self.pins_pane.attach_progress.remove(&slot);
            }
            if sent.is_ok() {
                continue;
            }
            let left = left.get(&slot.block).and_then(|names| crate::transfers::left_said(&pressed.owner, names));
            match self.pins_pane.attached.get_mut(&slot) {
                Some(since) if since.owner == pressed.owner => since.files.give_back(pressed.files),
                // (The pin is another's since, and has files for them: these were not.)
                Some(since) => {
                    if here {
                        moved = Some(olo_kit::tr!("What you attached to “{}” was taken off and sent to nobody: it is {}’s now.", since.title, since.owner));
                    }
                    continue;
                }
                None => {
                    self.pins_pane.attached.insert(slot.clone(), pressed);
                }
            }
            let mut said = None;
            if let Err(Some((code, why))) = sent
                && code != olo_armada_proto::PIN_PRESS_NOT_SENT
            {
                // (The app's own sentence, why a file wasn't put, whole after it; a host's
                // refusal, its words, after a colon.)
                let refused = why.trim_end_matches('.');
                said = Some(match (code == FILES_NOT_PUT, &left) {
                    (true, _) if nothing => olo_kit::tr!("Nothing was sent. {}", why),
                    (true, None) => olo_kit::tr!("Not sent. {}", why),
                    (true, Some(left)) => olo_kit::tr!("Not sent. {}", format!("{why} {left}")),
                    (false, _) if nothing => olo_kit::tr!("Nothing was sent: {}", refused),
                    (false, None) => olo_kit::tr!("Not sent: {}", refused),
                    (false, Some(left)) => olo_kit::tr!("Not sent: {}", format!("{refused}. {left}")),
                });
                said_there = true;
            }
            if let Some(said) = said.or(left) {
                self.pins_pane.attach_said.insert(slot.clone(), said);
                warned.push(slot);
            }
        }
        // (Back on a pin that is another's now, or gone: emptied, said, sent to nobody.)
        self.check_attachments(here, cx);
        // Leave each visible block's warning there. The status line
        // must name the remaining files together or one hides another.
        if let Some(owner) = owner {
            for slot in warned {
                if self.pins_pane.attach_said.contains_key(&slot) {
                    left.remove(&slot.block);
                }
            }
            let names = left.into_values().flatten().collect::<Vec<_>>();
            if let Some(warning) = crate::transfers::left_said(&owner, &names) {
                moved = Some(match moved {
                    Some(why) => format!("{why} {warning}"),
                    None => warning,
                });
            }
        }
        if let Some(said) = moved {
            self.say(said, true, cx);
        }
        cx.invalidate();
        said_there
    }
}

/// A press's files (`files`, by block) put in `owner`'s own folder (that agent's, by its id:
/// [`ArmadaApp::id_for_files`]) as a message's are, each block's progress told to its block:
/// what the press names them by (none where nothing is attached). One that can't be put:
/// those put before it taken away again, and why, in words, with those that may still be there.
pub(super) fn put_press_files(
    conn: &Arc<crate::transport::ArmadaConn>,
    tree_id: &str,
    owner: &str,
    owner_id: Option<&str>,
    files: Vec<(PinSlot, Vec<Attached>)>,
    told: &olo_kit::Messenger<Msg>,
) -> Result<Option<PinAttached>, (String, FilesByBlock)> {
    if files.is_empty() {
        return Ok(None);
    }
    let mut put = PinAttached { owner: owner.to_owned(), files: std::collections::BTreeMap::new() };
    for (slot, attached) in files {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let of = AttachFor::Pin(slot.clone());
        let up = crate::transfers::put_for_message(conn, tree_id, owner, owner_id, attached, &stop, &|p| {
            told.send(Msg::Attach(AttachMsg::Progress(of.clone(), p)));
        });
        if let Some(why) = up.failed {
            let mut left = take_press_files(conn, tree_id, owner_id, Some(put));
            left.insert(slot.block, up.left);
            return Err((why, left));
        }
        let names = up.paths.iter().filter_map(|p| std::path::Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned())).collect();
        put.files.insert(slot.block, names);
    }
    Ok(Some(put))
}

/// What was put for a press that didn't go, taken away again from its owner's folder: what may
/// still be there ([`crate::transfers::take_away`]).
pub(super) fn take_press_files(conn: &Arc<crate::transport::ArmadaConn>, tree_id: &str, owner_id: Option<&str>, put: Option<PinAttached>) -> FilesByBlock {
    let Some(mut put) = put else { return FilesByBlock::new() };
    let left = crate::transfers::take_away(conn, tree_id, &put.owner, owner_id, put.files.values().flatten().cloned().collect());
    put.files.retain(|_, names| {
        names.retain(|name| left.contains(name));
        !names.is_empty()
    });
    put.files
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use olo_armada_proto::{AgentView, DaemonStatus};
    use olo_kit::WindowHandle;

    use std::sync::mpsc;

    use super::super::tests::{Gate, HUNG_UP, HostSays, REFUSED as REFUSED_WORDS, WAIT, ask, conn_to, named, on_pins, pin, pins_host, pins_host_saying, until_nodes};
    use super::*;

    /// Pin "deploy" ("Deploy"), `owner`'s, set at `stamp`: a block asking for `most`
    /// pictures, and Deploy.
    fn asking(owner: &str, most: u64, stamp: i64) -> PinInfo {
        let view = serde_json::json!({ "type": "column", "children": [
            { "type": "attach", "id": "shot", "label": "A screenshot of the Providers tab", "most": most, "kind": "pictures" },
            { "type": "button", "label": "Deploy", "action": "deploy", "default": true },
        ]});
        PinInfo { owner: owner.into(), ..pin("deploy", "Deploy", false, view, Value::Null, stamp) }
    }

    fn agent(handle: &str, cli: CliKind) -> AgentView {
        serde_json::from_value(serde_json::json!({ "agent_id": handle, "handle": handle, "tree_id": "t", "cli": cli, "cwd": "/var/tmp", "state": olo_armada_proto::AgentState::Idle, "updated_at": 0 }))
            .unwrap()
    }

    /// A daemon's status, its presses taking files where `takes`.
    fn status(takes: bool) -> DaemonStatus {
        serde_json::from_value(serde_json::json!({
            "version": "test", "protocol_version": olo_armada_proto::PROTOCOL_VERSION, "pid": 1, "user": "dana", "home": "/home/dana", "uptime_secs": 1,
            "trees": 1, "live_agents": 0, "connected_users": 1, "ordered_views": true, "projects": true, "pins": olo_armada_proto::PINS_LEVEL, "pin_attach": u32::from(takes), "replies": true
        }))
        .unwrap()
    }

    /// The app on its Pins tab showing `pins` over `conn`, of a host whose presses take
    /// files: b-x and b-2 harnesses' agents, p-1 a program.
    fn on_attach_pins(pins: Vec<PinInfo>, conn: Arc<crate::transport::ArmadaConn>, cx: &mut Cx<ArmadaApp>) -> ArmadaApp {
        let mut app = on_pins(pins, Some(conn), cx);
        app.agents = vec![agent("b-x", CliKind::Claude), agent("b-2", CliKind::Codex), agent("p-1", CliKind::Command)];
        app.status = Some(status(true));
        app
    }

    /// Deploy's block, as the app keys it (no host's entry: none connected by one).
    fn shot() -> AttachFor {
        slot_of(1, "b-x")
    }

    /// That of the pin of its name made at `made`.
    fn slot_of(made: i64, agent_id: &str) -> AttachFor {
        AttachFor::Pin(PinSlot { of: PinOf { host: String::new(), tree: "t".into(), name: "deploy".into(), made }, block: "shot".into(), agent_id: agent_id.into() })
    }

    /// Files of `dir`, each named and of as many bytes as said.
    fn files_in(dir: &std::path::Path, files: &[(&str, usize)]) -> Vec<PathBuf> {
        files
            .iter()
            .map(|(name, size)| {
                let path = dir.join(name);
                std::fs::write(&path, vec![b'x'; *size]).unwrap();
                path
            })
            .collect()
    }

    /// What the status line says now.
    fn said(window: &WindowHandle<ArmadaApp>) -> Option<String> {
        ask(window, |app, _| app.toast.as_ref().map(|(text, _)| text.clone()))
    }

    fn says(nodes: &[olo_kit_base::commands::UiNode], words: &str) -> bool {
        nodes.iter().any(|n| n.name.as_deref() == Some(words))
    }

    /// What a person attaches to a pin's block is held for that pin and the owner it had,
    /// and nothing of it goes to the host: as many as the block takes, the rest and a
    /// folder said; each with its name, its size and a way to take it off. The pin set
    /// again with another owner, without the block, or removed: emptied, said, sent to
    /// nobody; files chosen for the owner it had arrive to nothing. (Faults: a file a person
    /// meant for one agent sent with a press to the pin's next owner; files held for a
    /// block or a pin that is gone; anything asked of the host before a press.)
    #[test]
    fn what_is_attached_to_a_pin_is_held_for_its_pin_and_owner_alone() {
        let dir = crate::test_dir::TestDir::new("pin-attach-held");
        let sock = dir.join("host.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let paths = files_in(&dir, &[("shot.png", 3), ("log.txt", 5000), ("more.txt", 1)]);
        std::fs::create_dir(dir.join("screens")).unwrap();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_attach_pins(vec![asking("b-x", 2, 1)], conn.clone(), cx));
        let nodes = until_nodes(&window, "Deploy's Attach…", |nodes| !named(nodes, "Button", "Attach…").is_empty());
        assert!(named(&nodes, "Button", "Attach…")[0].enabled, "Attach… is on");
        assert!(says(&nodes, "For b-x, sent with this pin’s next press"), "it names who gets it");
        let choose = |owner: &str, paths: Vec<PathBuf>| {
            let owner = owner.to_owned();
            ask(&window, move |app, cx| app.attach_message(AttachMsg::Chosen(slot_of(1, &owner), owner, paths), cx));
        };

        // (A folder chosen: said, not attached. Three files, of a block that takes two: two
        // attached, the third said.)
        choose("b-x", vec![dir.join("screens")]);
        assert_eq!(said(&window).as_deref(), Some("“screens” is a folder: attach the files in it."));
        // (Nor what is neither a file nor a folder, a socket here: taken as a file of no bytes,
        // it was refused only at the press.)
        let socket = dir.join("a.sock");
        let _listening = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        choose("b-x", vec![socket]);
        assert_eq!(said(&window).as_deref(), Some("“a.sock” isn’t a file: it wasn’t attached."));
        choose("b-x", paths.clone());
        let nodes = until_nodes(&window, "two attached", |nodes| !named(nodes, "Button", "Remove log.txt").is_empty());
        assert_eq!((named(&nodes, "Button", "Remove shot.png").len(), named(&nodes, "Button", "Remove more.txt").len()), (1, 0), "the first two");
        assert!(named(&nodes, "Button", "Remove a.sock").is_empty(), "the socket was attached");
        assert!(says(&nodes, &format!("({})", olo_kit_base::files::format_size(5000))), "each with its size");
        assert!(!named(&nodes, "Button", "Attach…")[0].enabled, "full, Attach… is off");
        assert_eq!(said(&window).as_deref(), Some("It takes 2 files at most: take one off to attach another."));

        ask(&window, |app, cx| {
            app.pins_replaced(Vec::new(), cx);
            cx.invalidate();
        });
        ask(&window, |app, cx| {
            app.pins_came(vec![asking("b-x", 2, 1)], cx);
            cx.invalidate();
        });
        assert_eq!(attached(&window), ["shot.png", "log.txt"], "a refused listing discarded the staged files");

        // (Set again with another owner: emptied, said. What was chosen for the owner it
        // had, arriving after, is attached to nothing.)
        ask(&window, |app, cx| {
            app.pins_came(vec![asking("b-2", 2, 2)], cx);
            cx.invalidate();
        });
        let nodes = until_nodes(&window, "emptied for b-2", |nodes| named(nodes, "Button", "Remove shot.png").is_empty() && says(nodes, "For b-2, sent with this pin’s next press"));
        assert!(named(&nodes, "Button", "Remove log.txt").is_empty());
        assert_eq!(said(&window).as_deref(), Some("What you attached to “Deploy” was taken off and sent to nobody: it is b-2’s now."));
        choose("b-x", vec![paths[0].clone()]);
        assert_eq!(said(&window).as_deref(), Some("Nothing was attached: “Deploy” is b-2’s now."));
        assert!(ask(&window, |app, _| app.pins_pane.attached.is_empty()));

        // (Attached for b-2, then the block taken out of its view; attached again, then the
        // pin removed: each emptied, said.)
        choose("b-2", vec![paths[0].clone()]);
        assert!(!ask(&window, |app, _| app.pins_pane.attached.is_empty()), "attached for b-2");
        ask(&window, |app, cx| {
            let without = PinInfo { view: serde_json::json!({ "type": "column", "children": [{ "type": "button", "label": "Deploy", "action": "deploy" }] }), ..asking("b-2", 2, 3) };
            app.pins_came(vec![without], cx);
        });
        assert_eq!(said(&window).as_deref(), Some("What you attached to “Deploy” was taken off and sent to nobody: it no longer asks for files."));
        assert!(ask(&window, |app, _| app.pins_pane.attached.is_empty()));
        ask(&window, |app, cx| app.pins_came(vec![asking("b-2", 2, 4)], cx));
        choose("b-2", vec![paths[0].clone()]);
        ask(&window, |app, cx| app.pins_came(Vec::new(), cx));
        assert_eq!(said(&window).as_deref(), Some("What you attached to “Deploy” was taken off and sent to nobody: the pin was removed."));
        assert!(ask(&window, |app, _| app.pins_pane.attached.is_empty()));

        // (Removed and made again before the app was told: another pin of its name.)
        ask(&window, |app, cx| app.pins_came(vec![asking("b-2", 2, 5)], cx));
        choose("b-2", vec![paths[0].clone()]);
        assert!(!ask(&window, |app, _| app.pins_pane.attached.is_empty()), "attached to the pin set again");
        ask(&window, |app, cx| app.pins_came(vec![PinInfo { created_at: 6, ..asking("b-2", 2, 6) }], cx));
        assert!(ask(&window, |app, _| app.pins_pane.attached.is_empty()), "files for a pin that is gone wait on the next of its name");

        let host_asked: Vec<Request> = asked.try_iter().collect();
        assert!(host_asked.is_empty(), "nothing goes to the host before a press: {host_asked:?}");
        window.close();
    }

    /// The files on the project's attach blocks, by name.
    fn attached(window: &WindowHandle<ArmadaApp>) -> Vec<String> {
        ask(window, |app, _| app.pins_pane.attached.values().flat_map(|held| held.files.files().iter().map(|f| f.name.clone())).collect())
    }

    /// Deploy as `owner` made it at `made`, in place of the one there.
    fn made_again(window: &WindowHandle<ArmadaApp>, owner: &'static str, made: i64) {
        ask(window, move |app, cx| {
            app.pins_came(vec![PinInfo { created_at: made, ..asking(owner, 2, made) }], cx);
            app.toast = None;
            cx.invalidate();
        });
    }

    /// A press refused after its pin was made again for another agent, or given to one, gives
    /// that agent's pin nothing: not where files wait on it, nor where a press of it is on its
    /// way, which that answer doesn't end. Faults caught: a file a person sent to one agent
    /// put among those for the next and uploaded to it; the files of the second press back on
    /// its block, taken as not sent, while it was on its way.
    #[test]
    fn a_press_refused_after_its_pin_was_made_again_leaves_the_new_pins_files_alone() {
        static ANSWERS: [Gate; 6] = [const { Gate::new() }; 6];
        const NAMES: [&str; 6] = ["first.png", "second.png", "third.png", "fourth.png", "fifth.png", "sixth.png"];
        // (By the file it brings, each once the test says: the fourth taken, the rest refused.)
        fn says(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            let Request::PinAction { attached: Some(attached), .. } = request else { return None };
            let nth = NAMES.iter().position(|name| attached.files.values().flatten().any(|file| file == name)).expect("a file of the test's");
            ANSWERS[nth].wait();
            (nth != 3).then_some(Err("it isn’t running"))
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-attach-again");
        let sock = dir.join("host.sock");
        let (asked, put) = pins_host_saying(&sock, Vec::new(), 0, says);
        let conn = conn_to(&sock);
        let paths = files_in(&dir, &NAMES.map(|name| (name, 3)));
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_attach_pins(vec![asking("b-x", 2, 1)], conn.clone(), cx));
        let choose = |made: i64, owner: &'static str, nth: usize| {
            let path = paths[nth].clone();
            ask(&window, move |app, cx| app.attach_message(AttachMsg::Chosen(slot_of(made, owner), owner.into(), vec![path]), cx));
        };
        let go = || {
            ask(&window, |app, cx| {
                let pin = app.pins_pane.of(&app.pins[0]);
                app.message(Msg::Pins(PinsMsg::Press { pin, action: "deploy".into(), row: None, button: "deploy".into() }), cx);
            });
            put.recv_timeout(WAIT).expect("its file is put on the host")
        };
        // (A refusal's end: said to be off the pin that is gone, or its files on the one there.)
        let refused = |was: usize| _ = until_nodes(&window, "the refusal's end", |_| said(&window).is_some() || attached(&window).len() > was);

        choose(1, "b-x", 0);
        assert_eq!(go(), "put b-x/first.png");
        made_again(&window, "b-2", 6);
        choose(6, "b-2", 3);
        ANSWERS[0].open();
        refused(1);
        assert_eq!(attached(&window), ["fourth.png"], "the refused press's file is on the new pin");
        assert_eq!(said(&window).as_deref(), Some("What you attached to “Deploy” was taken off and sent to nobody: the pin was removed."));

        // (The same pin, another agent's now.)
        made_again(&window, "b-x", 7);
        choose(7, "b-x", 1);
        assert_eq!(go(), "put b-x/second.png");
        made_again(&window, "b-2", 7);
        choose(7, "b-2", 3);
        ANSWERS[1].open();
        refused(1);
        assert_eq!(attached(&window), ["fourth.png"], "b-x's file is among b-2's");
        assert_eq!(said(&window).as_deref(), Some("What you attached to “Deploy” was taken off and sent to nobody: it is b-2’s now."));

        made_again(&window, "b-x", 8);
        choose(8, "b-x", 2);
        assert_eq!(go(), "put b-x/third.png");
        made_again(&window, "b-2", 9);
        choose(9, "b-2", 3);
        assert_eq!(go(), "put b-2/fourth.png");
        ANSWERS[2].open();
        refused(0);
        assert_eq!(attached(&window), Vec::<String>::new(), "the refused press ended the new pin's");
        ANSWERS[3].open();
        until_nodes(&window, "the last press's end", |_| ask(&window, |app, _| !app.pins_pane.locals.values().any(|own| own.asking)));
        assert_eq!(attached(&window), Vec::<String>::new(), "sent, still on the block");

        // A refused listing cannot tell us whether the pin was removed.
        made_again(&window, "b-x", 10);
        choose(10, "b-x", 4);
        assert_eq!(go(), "put b-x/fifth.png");
        ask(&window, |app, cx| app.pins_replaced(Vec::new(), cx));
        ANSWERS[4].open();
        let settled = || olo_kit::lint::until_drawn(&window, "the press to return its files", |app, _| app.pins_pane.pressing.is_empty());
        settled();
        made_again(&window, "b-x", 10);
        let returned = attached(&window);

        // Another owner has a file on the same block. A refusal from
        // this visit must leave the next visit's status line alone.
        made_again(&window, "b-x", 11);
        choose(11, "b-x", 5);
        assert_eq!(go(), "put b-x/sixth.png");
        made_again(&window, "b-2", 11);
        choose(11, "b-2", 3);
        ask(&window, |app, cx| {
            app.set_active_tree(Some("other".into()), cx);
            app.pins_came(Vec::new(), cx);
            app.set_active_tree(Some("t".into()), cx);
            app.pins_came(vec![PinInfo { created_at: 11, ..asking("b-2", 2, 11) }], cx);
            app.toast = None;
        });
        ANSWERS[5].open();
        settled();
        assert_eq!((returned, said(&window)), (vec![String::from("fifth.png")], None));
        assert_eq!(attached(&window), ["fourth.png"]);

        let went = asked.try_iter().filter_map(|request| match request {
            Request::PinAction { attached: Some(attached), .. } => Some(format!("{}: {}", attached.owner, attached.files.into_values().flatten().collect::<Vec<_>>().join(", "))),
            _ => None,
        });
        assert_eq!(went.collect::<Vec<_>>(), ["b-x: first.png", "b-x: second.png", "b-x: third.png", "b-2: fourth.png", "b-x: fifth.png", "b-x: sixth.png"]);
        window.close();
    }

    #[test]
    fn a_removed_pin_reports_surviving_uploads_from_both_blocks() {
        static REPLY: Gate = Gate::new();
        fn refused(request: &Request) -> Option<Result<ResponseData, &'static str>> {
            if !matches!(request, Request::PinAction { .. }) {
                return None;
            }
            REPLY.wait();
            Some(Err("it isn’t running"))
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-removed-uploads");
        let sock = dir.join("host.sock");
        let (_asked, put) = pins_host_saying(&sock, Vec::new(), 0, refused);
        let conn = conn_to(&sock);
        let paths = files_in(&dir, &[("before.png", 3), ("after.png", 3)]);
        let mut pin = asking("b-x", 1, 1);
        pin.view["children"].as_array_mut().unwrap().insert(1, serde_json::json!({"type": "attach", "id": "result", "label": "After deployment", "most": 1, "kind": "pictures"}));
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_attach_pins(vec![pin], conn, cx));
        until_nodes(&window, "both attachment blocks", |nodes| named(nodes, "Button", "Attach…").iter().filter(|button| button.enabled).count() >= 2);
        ask(&window, move |app, cx| {
            // Older hosts cannot remove a file by agent ID.
            app.status.as_mut().unwrap().replies = false;
            let AttachFor::Pin(mut result) = shot() else { unreachable!() };
            result.block = "result".into();
            for (slot, path) in [shot(), AttachFor::Pin(result)].into_iter().zip(paths) {
                app.attach_message(AttachMsg::Chosen(slot, "b-x".into(), vec![path]), cx);
            }
            let pin = app.pins_pane.of(&app.pins[0]);
            app.message(Msg::Pins(PinsMsg::Press { pin, action: "deploy".into(), row: None, button: "deploy".into() }), cx);
        });
        for _ in 0..2 {
            put.recv_timeout(WAIT).expect("both files reach the host");
        }
        ask(&window, |app, cx| app.pins_came(Vec::new(), cx));
        REPLY.open();
        olo_kit::lint::until_drawn(&window, "the refused press", |app, _| app.pins_pane.pressing.is_empty());
        let message = said(&window).expect("the user needs the names of both uploads");
        window.close();
        assert!(message.contains("before.png") && message.contains("after.png"), "{message}");
    }

    #[test]
    fn a_replacement_agent_with_the_same_handle_receives_no_staged_or_pending_files() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-owner-reused");
        let sock = dir.join("host.sock");
        let (_asked, fetched) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let paths = files_in(&dir, &[("early.png", 3), ("late.png", 5)]);
        let window = olo_kit::open_window(WindowOptions::new("Armada", 1060.0, 760.0), move |cx| on_attach_pins(vec![asking("b-x", 3, 1)], conn, cx));
        let late = AttachMsg::Chosen(shot(), "b-x".into(), vec![paths[1].clone()]);
        let paste = AttachMsg::Pasted(shot(), "b-x".into(), Clipboard::Picture { mime: "image/png".into(), bytes: vec![1, 2] });
        ask(&window, move |app, cx| {
            app.attach_message(AttachMsg::Chosen(shot(), "b-x".into(), vec![paths[0].clone()]), cx);
            app.pins_came(vec![asking("b-x", 3, 2)], cx);
        });
        assert_eq!(attached(&window), ["early.png"], "a refresh lost the same agent’s file");
        ask(&window, move |app, cx| {
            app.agents[0].agent_id = "successor".into();
            app.pins_came(vec![asking("b-x", 3, 3)], cx);
            app.attach_message(late, cx);
            app.attach_message(paste, cx);
        });
        let held = attached(&window);
        press(&window);
        window.close();
        let uploads = fetched.try_iter().collect::<Vec<_>>();
        assert!(held.is_empty() && uploads.is_empty(), "files on the replacement’s pin {held:?}, put on the host {uploads:?}");
    }

    #[test]
    fn a_grid_expanding_before_attach_cannot_send_files_for_an_unseen_block() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-grid-attach");
        let sock = dir.join("host.sock");
        let (_asked, fetched) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let paths = files_in(&dir, &[("staged.png", 3)]);
        let window = olo_kit::open_window(WindowOptions::new("Armada", 1060.0, 760.0), move |cx| on_attach_pins(vec![asking("b-x", 1, 1)], conn, cx));
        ask(&window, move |app, cx| {
            app.attach_message(AttachMsg::Chosen(shot(), "b-x".into(), paths), cx);
            let mut next = asking("b-x", 1, 2);
            let children = next.view["children"].as_array_mut().unwrap();
            let attach = children.remove(0);
            children.extend(vec![serde_json::json!({"type":"divider"}); MOST_BLOCKS - 4]);
            children.push(serde_json::json!({"type":"grid","columns":["Target"],"rows":"{{sites}}"}));
            children.push(attach);
            next.data = serde_json::json!({"sites":[[{"type":"text","text":"Production"}]]});
            app.pins_came(vec![next], cx);
            cx.invalidate();
        });
        let nodes = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        assert!(!named(&nodes, "Button", "Deploy").is_empty());
        let visible = !named(&nodes, "Button", &olo_kit::tr!("Remove {}", "staged.png")).is_empty();
        press(&window);
        assert_eq!((visible, fetched.try_iter().collect::<Vec<_>>()), (false, Vec::<String>::new()), "block 401 received a file");

        // Here folding one section brings Attach back into reach. Keep
        // the file, but don't upload it until the user can see it again.
        let path = dir.join("staged.png");
        let mut long = asking("b-x", 1, 4);
        let children = long.view["children"].as_array_mut().unwrap();
        let attach = children.remove(0);
        children.push(serde_json::json!({"type":"section", "id":"more", "title":"More", "children":vec![serde_json::json!({"type":"divider"}); MOST_BLOCKS]}));
        children.push(attach);
        let open = long.clone();
        ask(&window, move |app, cx| {
            app.pins_came(vec![asking("b-x", 1, 3)], cx);
            app.attach_message(AttachMsg::Chosen(shot(), "b-x".into(), vec![path]), cx);
            app.pins_came(vec![open], cx);
            cx.invalidate();
        });
        press(&window);
        assert_eq!(said(&window).as_deref(), Some(olo_kit::words::tr("The pin no longer shows the files you attached. Nothing was sent.")));
        assert!(fetched.try_iter().next().is_none());
        long.folds.insert("more".into(), true);
        ask(&window, move |app, cx| {
            app.pins_came(vec![long], cx);
            cx.invalidate();
        });
        let nodes = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        assert!(!named(&nodes, "Button", &olo_kit::tr!("Remove {}", "staged.png")).is_empty());
        press(&window);
        window.close();
        assert_eq!(fetched.try_iter().collect::<Vec<_>>(), ["put b-x/staged.png"]);
    }

    /// Files chosen, or read from the clipboard, for a pin that was removed and made again
    /// meanwhile, its owner the same, are attached to nothing: what the new pin asks for is
    /// another thing. Fault caught: a file chosen for what one pin asked sent with the first
    /// press of the next.
    #[test]
    fn files_chosen_or_pasted_for_a_pin_made_again_since_are_attached_to_nothing() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-attach-late");
        let sock = dir.join("host.sock");
        let _host = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let paths = files_in(&dir, &[("shot.png", 3)]);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_attach_pins(vec![asking("b-x", 2, 1)], conn.clone(), cx));
        made_again(&window, "b-x", 6);
        let picture = Clipboard::Picture { mime: "image/png".into(), bytes: vec![1, 2, 3] };
        for late in [AttachMsg::Chosen(shot(), "b-x".into(), paths), AttachMsg::Pasted(shot(), "b-x".into(), picture)] {
            ask(&window, move |app, cx| {
                app.toast = None;
                app.attach_message(late, cx);
            });
            assert_eq!(attached(&window), Vec::<String>::new(), "on the pin made since");
            assert_eq!(said(&window).as_deref(), Some("Nothing was attached: “deploy” isn’t shown now."));
        }
        window.close();
    }

    /// Deploy pressed, as its button does.
    fn press(window: &WindowHandle<ArmadaApp>) {
        ask(window, |app, cx| {
            let pin = app.pins_pane.of(&app.pins[0]);
            app.message(Msg::Pins(PinsMsg::Press { pin, action: "deploy".into(), row: None, button: "deploy".into() }), cx);
        });
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while ask(window, |app, _| app.pins_pane.locals.values().any(|l| l.asking)) {
            assert!(std::time::Instant::now() < until, "the press never ended");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// A press of a pin takes what is attached to its blocks to the owner the person chose:
    /// put in its folder first, and named by block in the press; gone from the block once
    /// sent. A file gone at the press sends none of it, puts nothing, and is said on its
    /// block, the files kept; a press refused takes away what was put for it, the files back,
    /// why said there. (An older host would take it from whoever has the owner's name: there it
    /// stays, and the block names it.) And the owner is checked again as it is pressed: files
    /// held for b-x, the pin b-2's as it is shown then, go to nobody. (Faults: a press sent
    /// without its files, or with them to an owner the person didn't choose; files left in an
    /// owner's folder by a press that didn't go, and nothing said of them; the person's files
    /// lost with it, or another agent's of the same name.)
    #[test]
    fn a_press_takes_what_is_attached_to_its_owner_and_nothing_else() {
        let dir = crate::test_dir::TestDir::new("pin-attach-press");
        let sock = dir.join("host.sock");
        let (asked, put) = pins_host(&sock, Vec::new(), 2);
        let conn = conn_to(&sock);
        let paths = files_in(&dir, &[("shot.png", 3), ("gone.png", 2), ("refused.png", 2)]);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_attach_pins(vec![asking("b-x", 2, 1)], conn.clone(), cx));
        until_nodes(&window, "Deploy's Attach…", |nodes| named(nodes, "Button", "Attach…").first().is_some_and(|b| b.enabled));
        let chosen = paths[..2].to_vec();
        ask(&window, move |app, cx| app.attach_message(AttachMsg::Chosen(shot(), "b-x".into(), chosen), cx));
        let held = attached;
        assert_eq!(held(&window), ["shot.png", "gone.png"]);
        let presses = |asked: &mpsc::Receiver<Request>| asked.try_iter().filter(|r| matches!(r, Request::PinAction { .. } | Request::PastedRemove { .. })).collect::<Vec<_>>();

        // (A file gone at the press: nothing put, nothing pressed; said on its block, both kept.)
        std::fs::remove_file(&paths[1]).unwrap();
        press(&window);
        let nodes = until_nodes(&window, "said on the block", |nodes| says(nodes, "Nothing was sent. Couldn’t upload “gone.png”: it’s no longer there."));
        assert!(!named(&nodes, "Button", "Remove shot.png").is_empty(), "its files kept on the block");
        assert_eq!(held(&window), ["shot.png", "gone.png"]);
        assert!(presses(&asked).is_empty() && put.try_iter().next().is_none(), "something went");

        // (An older host that takes the first and refuses the second, and then one that refuses
        // the press: what was put stays there and is named, the files back.)
        let menu = olo_kit::words::menu_path(&["Agent", "Remove Pasted Files…"]);
        let stays = format!("“shot.png” may still be in b-x’s folder. To remove all files pasted there, open b-x and choose {menu}.");
        let second = vec![paths[2].clone()];
        ask(&window, |app, cx| {
            app.status.as_mut().unwrap().replies = false;
            app.attach_message(AttachMsg::Remove(shot(), 1), cx);
            app.attach_message(AttachMsg::Chosen(shot(), "b-x".into(), second), cx);
        });
        press(&window);
        until_nodes(&window, "what stays said on the block", |nodes| says(nodes, &format!("Not sent. Couldn’t upload “refused.png”: the disk is full. {stays}")));
        assert!(presses(&asked).is_empty() && put.try_iter().count() == 1, "taken away by the name alone");
        ask(&window, |app, cx| app.attach_message(AttachMsg::Remove(shot(), 1), cx));
        press(&window);
        until_nodes(&window, "the refusal said on the block", |nodes| says(nodes, &format!("Not sent: {REFUSED_WORDS}. {stays}")));
        assert!(matches!(presses(&asked).as_slice(), [Request::PinAction { .. }]) && put.try_iter().count() == 1);
        assert_eq!(held(&window), ["shot.png"]);

        // (And by one of today: what was put taken away again, why said there.)
        ask(&window, |app, _| app.status.as_mut().unwrap().replies = true);
        press(&window);
        until_nodes(&window, "the refusal said on the block", |nodes| says(nodes, &format!("Nothing was sent: {}", REFUSED_WORDS)));
        assert_eq!(put.try_iter().collect::<Vec<_>>(), ["put b-x/shot.png"]);
        match presses(&asked).as_slice() {
            [press @ Request::PinAction { attached: Some(attached), .. }, Request::PastedRemove { handle, agent_id, names, .. }] => {
                let params = &serde_json::to_value(press).unwrap()["params"];
                assert_eq!(params["owner_id"], "b-x");
                assert_eq!(params["expected_created_at"], 1);
                assert_eq!((attached.owner.as_str(), attached.files.get("shot").map(Vec::as_slice)), ("b-x", Some(&["shot.png".to_owned()][..])));
                assert_eq!((handle.as_str(), agent_id.as_deref(), names.as_slice()), ("b-x", Some("b-x"), &["shot.png".to_owned()][..]), "what was put, taken away");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(held(&window), ["shot.png"], "back on its block");

        // (Pressed again, taken: sent with its file, the block emptied.)
        press(&window);
        assert_eq!(put.try_iter().collect::<Vec<_>>(), ["put b-x/shot.png"]);
        match presses(&asked).as_slice() {
            [Request::PinAction { attached: Some(attached), .. }] => assert_eq!(attached.files.get("shot").map(Vec::len), Some(1)),
            other => panic!("{other:?}"),
        }
        assert!(held(&window).is_empty(), "sent, still on the block");
        until_nodes(&window, "nothing said on the block", |nodes| !nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.starts_with("Nothing was sent"))));

        // (Held for b-x; the pin shown as b-2's when pressed, no push between: nothing put,
        // the press sent alone, what was held said and emptied.)
        let again = vec![paths[0].clone()];
        ask(&window, move |app, cx| app.attach_message(AttachMsg::Chosen(shot(), "b-x".into(), again), cx));
        ask(&window, |app, _| app.pins = vec![asking("b-2", 2, 1)]);
        press(&window);
        assert_eq!(said(&window).as_deref(), Some("What you attached to “Deploy” was taken off and sent to nobody: it is b-2’s now."));
        assert!(put.try_iter().next().is_none(), "put for a press of b-2's pin");
        match presses(&asked).as_slice() {
            [Request::PinAction { attached: None, .. }] => {}
            other => panic!("{other:?}"),
        }
        window.close();
    }

    /// A press an older host kept as not sent is said by the pin's own line: its block says
    /// only which file stays. With no answer from the host it says nothing of files, since the
    /// owner may have the press, and need them. (Faults: a file left on the host and nothing
    /// said of it; the person sent to remove files the owner was told of.)
    #[test]
    fn a_press_kept_or_unanswered_says_of_its_files_what_is_known() {
        let kept: HostSays = |r| matches!(r, Request::PinAction { .. }).then_some(Err(olo_armada_proto::PIN_PRESS_NOT_SENT));
        let unanswered: HostSays = |r| matches!(r, Request::PinAction { .. }).then_some(Err(HUNG_UP));
        let menu = olo_kit::words::menu_path(&["Agent", "Remove Pasted Files…"]);
        let stays = format!("“shot.png” may still be in b-x’s folder. To remove all files pasted there, open b-x and choose {menu}.");
        for (host, stay) in [(kept, true), (unanswered, false)] {
            let dir = crate::test_dir::TestDir::new("pin-attach-kept");
            let sock = dir.join("host.sock");
            let (_asked, put) = pins_host_saying(&sock, Vec::new(), 0, host);
            let conn = conn_to(&sock);
            let paths = files_in(&dir, &[("shot.png", 3)]);
            let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_attach_pins(vec![asking("b-x", 1, 1)], conn.clone(), cx));
            until_nodes(&window, "Deploy's Attach…", |nodes| named(nodes, "Button", "Attach…").first().is_some_and(|b| b.enabled));
            ask(&window, move |app, cx| {
                app.status.as_mut().unwrap().replies = false;
                app.attach_message(AttachMsg::Chosen(shot(), "b-x".into(), paths), cx);
            });
            press(&window);
            assert_eq!(put.try_iter().collect::<Vec<_>>(), ["put b-x/shot.png"]);
            let said = ask(&window, |app, _| app.pins_pane.attach_said.values().cloned().collect::<Vec<_>>());
            assert_eq!(said, if stay { vec![stays.clone()] } else { Vec::new() });
            window.close();
        }
    }

    /// An attach block that can't take files has Attach… off and one line saying why, and
    /// a drop on it says so and attaches nothing: not connected, a host older, an owner
    /// whose record is gone, a program's pin. (Faults: a control that looks usable where
    /// the host would send the press without its files; a drop that does nothing, unsaid.)
    #[test]
    fn an_attach_block_that_cant_take_files_is_off_and_says_why() {
        let dir = crate::test_dir::TestDir::new("pin-attach-off");
        let sock = dir.join("host.sock");
        let _host = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let paths = files_in(&dir, &[("shot.png", 3)]);
        let opened = conn.clone();
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_attach_pins(vec![asking("b-x", 1, 1)], opened.clone(), cx));
        until_nodes(&window, "Deploy's Attach…", |nodes| named(nodes, "Button", "Attach…").first().is_some_and(|b| b.enabled));
        for (case, why) in [
            ("not connected", "Not connected to olo-armadad."),
            ("older", "Update Olo on the host to attach files to a pin."),
            ("gone", "b-gone is no longer in this project: nothing can be sent to it."),
            ("program", "p-1 is a program: it is given your words alone, never files."),
        ] {
            let conn = conn.clone();
            ask(&window, move |app, cx| {
                (app.conn, app.connecting, app.status) = (Some(conn), false, Some(status(true)));
                match case {
                    "not connected" => (app.conn, app.connecting) = (None, true),
                    "older" => app.status = Some(status(false)),
                    _ => {}
                }
                let owner = match case {
                    "gone" => "b-gone",
                    "program" => "p-1",
                    _ => "b-x",
                };
                app.pins_came(vec![asking(owner, 1, 1)], cx);
                cx.invalidate();
            });
            let nodes = until_nodes(&window, case, |nodes| says(nodes, why));
            assert!(!named(&nodes, "Button", "Attach…")[0].enabled, "{case}: Attach… is off");
            let dropped = vec![paths[0].clone()];
            ask(&window, move |app, cx| app.attach_message(AttachMsg::Dropped(shot(), dropped), cx));
            assert_eq!(said(&window).as_deref(), Some(why), "{case}: a drop says why");
            assert!(ask(&window, |app, _| app.pins_pane.attached.is_empty()), "{case}: nothing attached");
        }
        window.close();
    }

    /// What its agent is shown of a pin is the pin as set: an attach block's Attach… and who
    /// it is for, never what a person attached to it in the tab; a program's pin, that it
    /// takes none. (Faults: a person's file, chosen and not sent, named to an agent in its
    /// picture; a program's pin shown as sending files with a press.)
    #[test]
    fn a_pin_drawn_for_its_agent_shows_none_of_what_a_person_attached() {
        let mut lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-attach-drawn");
        let sock = dir.join("host.sock");
        let _host = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let paths = files_in(&dir, &[("shot.png", 3)]);
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| on_attach_pins(vec![asking("b-x", 1, 1)], conn.clone(), cx));
        until_nodes(&window, "Deploy's Attach…", |nodes| !named(nodes, "Button", "Attach…").is_empty());
        ask(&window, move |app, cx| app.attach_message(AttachMsg::Chosen(shot(), "b-x".into(), paths), cx));
        until_nodes(&window, "attached in the tab", |nodes| !named(nodes, "Button", "Remove shot.png").is_empty());
        let pinned = asking("b-x", 1, 1);
        let trees = lint.trees(&WindowOptions::new("Drawn", 320.0, 200.0), move |_| crate::pin_draw::PinDrawing::fresh(pinned.clone(), 290.0, Vec::new(), None, Default::default()));
        let names: Vec<&str> = trees.iter().flat_map(|(_, nodes)| nodes.iter().filter_map(|n| n.name.as_deref())).collect();
        assert!(!names.iter().any(|n| n.contains("shot.png")), "the person's file isn't in its picture: {names:?}");
        assert!(names.contains(&"Attach…") && names.contains(&"For b-x, sent with this pin’s next press"), "{names:?}");
        let program = asking("p-1", 1, 1);
        let owners = std::collections::HashMap::from([("p-1".to_owned(), (CliKind::Command, true))]);
        let trees = lint.trees(&WindowOptions::new("Drawn", 320.0, 200.0), move |_| crate::pin_draw::PinDrawing::fresh(program.clone(), 290.0, Vec::new(), None, Default::default()).owned_by(owners.clone()));
        let names: Vec<&str> = trees.iter().flat_map(|(_, nodes)| nodes.iter().filter_map(|n| n.name.as_deref())).collect();
        assert!(names.contains(&"p-1 is a program: a press gives it words alone, never files.") && !names.iter().any(|n| n.starts_with("For p-1")), "{names:?}");
        window.close();
    }

    /// A pin asking for files is clean in every look and at every scale with what it holds
    /// and when it can't take any: in the tab of a window at its least width (one column),
    /// three files attached, one with a name too long for its row, each size right after
    /// its name; beside it a program's pin, its line saying why; and as its agent is shown
    /// it, at its narrowest. (Faults: a size crowding its ✕; a cut name's box as wide as the
    /// room, its size floating off it.)
    #[test]
    fn ui_lint_a_pin_asking_for_files_is_clean_at_its_narrowest() {
        let mut lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("pin-attach-lint");
        let sock = dir.join("host.sock");
        let _host = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let long = "Screenshot from 2026-12-09 06-15-03, the Providers tab with its quota bar.png";
        let paths = files_in(&dir, &[(long, 412_000), ("log.txt", 5000), ("b.png", 3)]);
        let program = PinInfo { name: "notes".into(), title: "Notes".into(), ..asking("p-1", 1, 1) };
        let pins = vec![asking("b-x", 3, 1), program];
        let (drawn, drawn_program) = (pins[0].clone(), pins[1].clone());
        let options = WindowOptions::new("Olo Agent Armada", crate::MIN_WIDTH, 760.0);
        let build = move |cx: &mut Cx<ArmadaApp>| {
            let mut app = on_attach_pins(pins.clone(), conn.clone(), cx);
            let AttachFor::Pin(slot) = shot() else { unreachable!() };
            let mut files = Attachments::default();
            files.add(paths.iter().cloned().map(Attached::file).collect(), 3);
            app.pins_pane.attached.insert(slot, Held { owner: "b-x".into(), title: "Deploy".into(), files });
            app
        };
        // (The pin box's latch under the tab's section pop-up, 4 points apart at this width,
        // is the tab's with any pin of a daemon that folds, an attach block or none: told to
        // the lead, 2026-12-09, not this block's.)
        let found: Vec<_> = lint
            .window(&options, build.clone())
            .into_iter()
            .filter(|f| f.kind != "fit" || !(f.text.contains("above its bottom") || f.text.contains("empty at the bottom")))
            .filter(|f| !(f.kind == "control-edges" && f.text.contains("ComboBox \"Section\"") && f.text.contains("DisclosureTriangle")))
            .collect();
        olo_kit::lint::assert_clean("a pin asking for files in the tab of a window at its least width", &found);
        let nodes = lint.trees(&options, build).swap_remove(0).1;
        for (name, size) in [(long, 412_000), ("log.txt", 5000)] {
            let size = format!("({})", olo_kit_base::files::format_size(size));
            let (Some(named), Some(sized)) = (nodes.iter().find(|n| n.name.as_deref() == Some(name)), nodes.iter().find(|n| n.name.as_deref() == Some(size.as_str()))) else {
                panic!("{name} and {size} aren't both read: {:?}", nodes.iter().filter_map(|n| n.name.as_deref()).collect::<Vec<_>>());
            };
            let gap = sized.x - (named.x + named.width);
            assert!((0.0..=5.0).contains(&gap), "{name}: its size is {gap} points after it");
        }
        let column = crate::pin_draw::NARROWEST_COLUMN;
        let options = WindowOptions::new("Drawn", column + 2.0 * m::WINDOW_INSET, 100.0).fits_content();
        olo_kit::lint::assert_clean(
            "a pin asking for files drawn for its agent at its narrowest",
            &lint.window(&options, move |_| crate::pin_draw::PinDrawing::fresh(drawn.clone(), column, Vec::new(), None, Default::default())),
        );
        let owners = std::collections::HashMap::from([("p-1".to_owned(), (CliKind::Command, true))]);
        olo_kit::lint::assert_clean(
            "a program's pin asking for files drawn for its agent at its narrowest",
            &lint.window(&options, move |_| crate::pin_draw::PinDrawing::fresh(drawn_program.clone(), column, Vec::new(), None, Default::default()).owned_by(owners.clone())),
        );
    }
}
