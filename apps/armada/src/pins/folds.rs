//! The folds this window keeps for a project, and board edits waiting
//! for the host. Lists without an ID and cells in a grid follow their
//! contents when an agent changes the pin.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Weak};

use olo_armada_proto::pin_board::{PinBand, PinResolved, RESOLVED_BAND};
use olo_armada_proto::pin_view::moved::{Moved, fold_at};
use olo_armada_proto::pin_view::section_ids;
use olo_armada_proto::{PinAttention, PinInfo, Request, ResponseData};
use olo_kit::{Cx, View as _};
use serde_json::Value;

use super::{ArmadaApp, ArmadaConn, Msg, PinsMsg, PinsPane, find, rows};

/// A project's folds that the window keeps ([`PinsPane::sections_here`],
/// [`PinsPane::opened_here`]), and the pins they are of where it has those no more
/// ([`PinsPane::folds_of`]).
#[derive(Default)]
pub(crate) struct FoldsHere {
    sections: HashMap<(String, String), bool>,
    opened: HashSet<(String, String)>,
    of: Option<Vec<PinInfo>>,
    edits: Edits,
    used_push: bool,
}

/// A project's pins by name.
pub(super) fn by_name(pins: &[PinInfo]) -> HashMap<&str, &PinInfo> {
    pins.iter().map(|p| (p.name.as_str(), p)).collect()
}

impl PinsPane {
    /// The project's folds, as it is left: the next one's pins may have the same names.
    pub(crate) fn folds_left(&mut self) -> FoldsHere {
        FoldsHere {
            edits: std::mem::take(&mut self.edits),
            sections: std::mem::take(&mut self.sections_here),
            opened: std::mem::take(&mut self.opened_here),
            of: self.folds_of.take(),
            used_push: false,
        }
    }

    /// Those of the project chosen, as they were left.
    pub(crate) fn folds_back(&mut self, folds: FoldsHere) {
        self.edits = folds.edits;
        self.edits.check_on_return = self.edits.writes.iter().any(|edit| edit.saved);
        (self.sections_here, self.opened_here, self.folds_of) = (folds.sections, folds.opened, folds.of);
    }

    /// Whether the person has `pin`'s section `section` folded, whatever Find holds open; in a
    /// grid's cell, by its path there.
    pub(super) fn has_folded(&self, pin: &PinInfo, section: &Value, cell: Option<&[usize]>) -> bool {
        match cell {
            None => self.own_section_folded(pin, section),
            Some(path) => self.own_cell_folded(pin, section, path),
        }
    }

    /// The project's pins came: `now`, and `was` before, by name, those of `changed` changed since.
    /// The folds of a pin that is gone go with it (made again by that name, it is folded as
    /// its agent folds it), and each kept by its place is where what it folds is now, Find's
    /// too. What came there in its place is folded as its view says.
    pub(super) fn folds_placed(&mut self, was: &HashMap<&str, &PinInfo>, now: &HashMap<&str, &PinInfo>, changed: &HashSet<String>) {
        if self.sections_here.is_empty() && self.opened_here.is_empty() && self.find.is_none() {
            return;
        }
        let kept_pin = |name: &str| now.get(name).filter(|pin| was.get(name).is_none_or(|old| old.created_at == pin.created_at));
        self.sections_here.retain(|(name, _), _| kept_pin(name).is_some());
        let mut ids: HashMap<String, HashSet<String>> = HashMap::new();
        self.opened_here.retain(|(name, part)| {
            let Some(pin) = kept_pin(name) else { return false };
            if part.is_empty() || part.starts_with(rows::LOCAL_FOLD) {
                return true;
            }
            match ids.entry(name.clone()) {
                Entry::Occupied(ids) => ids.into_mut(),
                Entry::Vacant(unread) => unread.insert(section_ids(&pin.view).into_iter().collect()),
            }
            .contains(part)
        });
        let mut kept: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (pin, part) in self.sections_here.keys().chain(&self.opened_here).filter(|(pin, part)| part.starts_with(rows::LOCAL_FOLD) && changed.contains(pin)) {
            kept.entry(pin.clone()).or_default().insert(part.clone());
        }
        let finds = self.find.as_ref().and_then(find::PinFind::places).filter(|(pin, parts)| changed.contains(*pin) && !parts.is_empty());
        let finds = finds.map(|(pin, parts)| (pin.to_owned(), parts));
        if let Some((pin, parts)) = &finds {
            kept.entry(pin.clone()).or_default().extend(parts.iter().cloned());
        }
        for (name, parts) in kept {
            let Some(pin) = now.get(name.as_str()) else { continue };
            // (What of the pin moved where, looked for once for all of its folds.)
            let before = was.get(name.as_str()).copied();
            let mut moved = before.map(|p| Moved::new((&p.view, &p.data), (&pin.view, &pin.data)));
            let placed: HashMap<String, Option<String>> = parts
                .into_iter()
                .map(|part| {
                    let to = place_now(before.zip(moved.as_mut()), pin, &part);
                    (part, to)
                })
                .collect();
            // (All taken out, then put where they are: one may go where another was.)
            let mut taken = Vec::new();
            for (part, to) in placed.iter().filter(|(part, to)| to.as_ref() != Some(part)) {
                let key = (name.clone(), part.clone());
                taken.push((self.sections_here.remove(&key), self.opened_here.remove(&key), to));
            }
            for (folded, opened, to) in taken {
                let Some(to) = to else { continue };
                let key = (name.clone(), to.clone());
                if opened {
                    self.opened_here.insert(key.clone());
                }
                if let Some(folded) = folded {
                    self.sections_here.insert(key, folded);
                }
            }
            if let Some(find) = self.find.as_mut().filter(|_| finds.as_ref().is_some_and(|(pin, _)| *pin == name)) {
                find.placed = placed;
            }
        }
    }
}

/// What the fold of `pin` kept by its place as `part` is kept by now, by where what it folds
/// went since the pin was `before`: none where that is gone. (One not of the pin as it was is of
/// what is there now: opened as the pin was on its way.)
fn place_now(before: Option<(&PinInfo, &mut Moved)>, pin: &PinInfo, part: &str) -> Option<String> {
    let path = rows::local_path(part)?;
    let to = match before.filter(|(was, _)| fold_at(&was.view, &was.data, &path).is_some()) {
        Some((_, moved)) => moved.to(&path)?,
        None => path,
    };
    fold_at(&pin.view, &pin.data, &to).map(|fold| find::fold_key(&fold)).filter(|key| key.starts_with(rows::LOCAL_FOLD))
}

/// The daemon sends complete boards. A board already on its way can contain
/// new words from an agent and an old choice from the person reading them.
pub(super) enum Choice {
    Fold { id: String, mine: bool, fold: Option<bool> },
    Band(bool),
    Width(bool),
    Resolve(Option<PinResolved>),
    GotIt(String),
}

impl Choice {
    fn same_control(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Fold { id, mine, .. }, Self::Fold { id: b, mine: m, .. }) => id == b && mine == m,
            (Self::Band(_), Self::Band(_)) | (Self::Width(_), Self::Width(_)) | (Self::Resolve(_), Self::Resolve(_)) => true,
            (Self::GotIt(a), Self::GotIt(b)) => a == b,
            _ => false,
        }
    }

    // Resolve also clears each reader's whole-pin choice.
    fn overwrites(&self, other: &Self) -> bool {
        self.same_control(other) || matches!(self, Self::Resolve(Some(_))) && matches!(other, Self::Fold { id, mine: true, .. } if id.is_empty())
    }

    fn apply(&self, pin: &mut PinInfo, me: &str) {
        match self {
            Self::Fold { id, mine, fold } => {
                let folds = if *mine { pin.person_folds.entry(me.to_owned()).or_default() } else { &mut pin.folds };
                match fold {
                    Some(value) => folds.insert(id.clone(), *value),
                    None => folds.remove(id),
                };
            }
            Self::Width(wide) => pin.wide_by_person = Some(*wide),
            Self::GotIt(id) => {
                pin.attention.take_if(|ask| ask.ask_id == *id);
            }
            Self::Resolve(resolved) => {
                if resolved.is_some() && pin.resolved.is_none() {
                    for folds in pin.person_folds.values_mut() {
                        folds.remove("");
                    }
                    if let Some(thread) = pin.thread.as_mut().filter(|t| t.is_open()) {
                        thread.resolved.clone_from(resolved);
                    }
                }
                pin.resolved.clone_from(resolved);
            }
            Self::Band(_) => unreachable!(),
        }
    }

    fn matches(&self, pin: &PinInfo, me: &str) -> bool {
        match self {
            Self::Fold { id, mine, fold } => {
                let folds = if *mine { pin.person_folds.get(me) } else { Some(&pin.folds) };
                folds.and_then(|f| f.get(id)) == fold.as_ref()
            }
            Self::Width(wide) => pin.wide_by_person == Some(*wide),
            Self::GotIt(id) => pin.attention.as_ref().is_none_or(|a| a.ask_id != *id),
            Self::Resolve(resolved) => pin.resolved.is_some() == resolved.is_some(),
            Self::Band(_) => unreachable!(),
        }
    }
}

/// Keep only the fields the window can change. A refusal must leave the
/// latest text, images, form values and comments alone.
struct Before {
    made: i64,
    folds: BTreeMap<String, bool>,
    personal: BTreeMap<String, BTreeMap<String, bool>>,
    wide: Option<bool>,
    resolved: Option<PinResolved>,
    thread: Option<PinResolved>,
    attention: Option<PinAttention>,
}

impl Before {
    fn of(pin: &PinInfo) -> Self {
        Self {
            made: pin.created_at,
            folds: pin.folds.clone(),
            personal: pin.person_folds.clone(),
            wide: pin.wide_by_person,
            resolved: pin.resolved.clone(),
            thread: pin.thread.as_ref().and_then(|t| t.resolved.clone()),
            attention: pin.attention.clone(),
        }
    }

    fn restore(self, pin: &mut PinInfo) {
        pin.folds = self.folds;
        pin.person_folds = self.personal;
        pin.wide_by_person = self.wide;
        pin.resolved = self.resolved;
        pin.attention = self.attention;
        if let Some(thread) = &mut pin.thread {
            thread.resolved = self.thread;
        }
    }
}

#[derive(PartialEq, Eq)]
enum Echo {
    Waiting,
    Seen,
    Ambiguous,
}

struct Edit {
    serial: u64,
    choice: Choice,
    /// Pin names paired with their creation times, or a band name.
    targets: Vec<(String, i64)>,
    saved: bool,
    echo: Echo,
}

fn target_key((name, made): &(String, i64)) -> (&str, i64) {
    #[cfg(test)]
    tests::VISITS.set(tests::VISITS.get() + 1);
    (name, *made)
}

// An empty selection means every pin. A single click needs no index.
pub(super) fn selected(names: &[String]) -> impl Fn(&str) -> bool + '_ {
    let index = (names.len() > 1).then(|| names.iter().map(String::as_str).collect::<HashSet<_>>());
    move |name| match &index {
        Some(index) => index.contains(name),
        None => names.first().is_none_or(|only| only == name),
    }
}

impl Edit {
    // Keep the targets in board order for the request. Borrow them for
    // repeated lookups so removing a target never leaves a stale index.
    fn index(&self) -> impl Fn(&str, i64) -> bool + '_ {
        let index = (self.targets.len() > 1).then(|| self.targets.iter().map(target_key).collect::<HashSet<_>>());
        move |name, made| match &index {
            Some(index) => index.contains(&(name, made)),
            None => self.targets.first().is_some_and(|t| target_key(t) == (name, made)),
        }
    }

    fn overlaps(&self, pending: &[Edit]) -> bool {
        let targets = self.index();
        pending.iter().any(|old| old.choice.overwrites(&self.choice) && old.targets.iter().any(|(name, made)| targets(name, *made)))
    }

    fn request(&self, tree_id: String) -> Request {
        let name = || self.targets[0].0.clone();
        match &self.choice {
            Choice::Fold { id, mine, fold } => Request::PinFold {
                tree_id,
                names: self.targets.iter().map(|(name, _)| name.clone()).collect(),
                fold: *fold,
                ids: (!id.is_empty()).then(|| id.clone()).into_iter().collect(),
                mine: *mine,
                bands: Vec::new(),
            },
            Choice::Band(fold) => Request::PinFold { tree_id, names: Vec::new(), fold: Some(*fold), ids: Vec::new(), mine: true, bands: vec![name()] },
            Choice::Width(wide) => Request::PinPlace { tree_id, name: name(), wide: Some(*wide) },
            Choice::Resolve(resolved) => Request::PinResolve { tree_id, name: name(), resolved: resolved.is_some() },
            Choice::GotIt(id) => Request::PinAttention { tree_id, name: name(), why: None, expected_created_at: Some(self.targets[0].1), expected_ask_id: Some(id.clone()) },
        }
    }
}

/// The queue travels with its project. There is one outstanding call per
/// queue. Each worker exits after posting its answer, even if the window closed.
#[derive(Default)]
pub(super) struct Edits {
    from: Weak<ArmadaConn>,
    me: String,
    writes: VecDeque<Edit>,
    writing: Option<u64>,
    observed: u64,
    check_on_return: bool,
    // The worker keeps the check alive until the window handles its
    // reply. If another project is showing then, dropping the reply
    // frees this queue to check again when the person returns.
    reading: Weak<()>,
    before: HashMap<String, Before>,
}

/// A list can predate a click. A push includes the board's bands. A
/// verification read covers only the changes saved before it started.
enum Arrival<'a> {
    List,
    Push(&'a [PinBand]),
    Cached(&'a [PinBand]),
    Checked(u64),
}

impl Edits {
    fn reset(&mut self, pins: &mut [PinInfo]) {
        self.writes.clear();
        self.show(pins);
        *self = Self::default();
    }

    /// Apply choices in click order over the most recent board, including
    /// anything the person chose while a previous request was on the wire.
    fn show(&mut self, pins: &mut [PinInfo]) {
        for pin in pins.iter_mut() {
            if let Some(before) = self.before.remove(&pin.name).filter(|b| b.made == pin.created_at) {
                before.restore(pin);
            }
        }
        for edit in self.writes.iter().filter(|e| !matches!(e.choice, Choice::Band(_))) {
            let targets = edit.index();
            for pin in pins.iter_mut().filter(|pin| targets(&pin.name, pin.created_at)) {
                self.before.entry(pin.name.clone()).or_insert_with(|| Before::of(pin));
                edit.choice.apply(pin, &self.me);
            }
        }
    }

    // A PinList has no bands. Keep the bands received from the host intact
    // so that a listing can't confirm the window's own preview.
    pub(super) fn band(&self, name: &str) -> Option<bool> {
        self.writes.iter().rev().find_map(|edit| match edit.choice {
            Choice::Band(fold) if edit.targets[0].0 == name => Some(fold),
            _ => None,
        })
    }

    fn superseded(&mut self, serial: u64) {
        let Some(at) = self.writes.iter().position(|e| e.serial == serial) else { return };
        if at > 0 {
            let (older, later) = self.writes.make_contiguous().split_at_mut(at);
            let new = &later[0];
            let targets = new.index();
            for old in older {
                if new.choice.overwrites(&old.choice) {
                    old.targets.retain(|(name, made)| !targets(name, *made));
                }
            }
        }
        self.writes.retain(|e| !e.targets.is_empty());
    }

    /// A push can precede the reply or follow it when the daemon combines
    /// several changes. Only an edit already sent can have an echo.
    fn received(&mut self, pins: &mut [PinInfo], arrival: Arrival<'_>) {
        let by_name = by_name(pins);
        let mut resolving = HashSet::new();
        let mut confirmed = Vec::new();
        for edit in &mut self.writes {
            let sent = edit.saved || self.writing == Some(edit.serial);
            let mut same = true;
            edit.targets.retain(|(name, made)| {
                if let Choice::Band(fold) = edit.choice {
                    let (Arrival::Push(bands) | Arrival::Cached(bands)) = arrival else { return true };
                    let band = bands.iter().find(|b| b.name == *name);
                    same = band.and_then(|b| b.folded_by.get(&self.me)) == Some(&fold);
                    return band.is_some() || name == RESOLVED_BAND;
                }
                let Some(pin) = by_name.get(name.as_str()).filter(|p| p.created_at == *made) else { return false };
                match &edit.choice {
                    Choice::Fold { id, .. } if !id.is_empty() && !section_ids(&pin.view).contains(id) => return false,
                    // A new resolution elsewhere clears whole-pin choices. An
                    // open queued after our own Resolve still belongs to us.
                    Choice::Resolve(Some(_)) => {
                        resolving.insert(pin.name.as_str());
                    }
                    Choice::Fold { id, mine: true, .. }
                        if id.is_empty() && pin.resolved.is_some() && !resolving.contains(pin.name.as_str()) && self.before.get(name).is_some_and(|was| was.resolved != pin.resolved) =>
                    {
                        return false;
                    }
                    Choice::GotIt(id) if pin.attention.as_ref().is_none_or(|ask| ask.ask_id != *id) => return false,
                    _ => {}
                }
                same &= edit.choice.matches(pin, &self.me);
                true
            });
            // Validate later clicks while earlier resolutions are still
            // here, even when the read settles those resolutions.
            let settles = match arrival {
                Arrival::List | Arrival::Cached(_) => false,
                Arrival::Push(_) if edit.echo == Echo::Ambiguous => false,
                Arrival::Push(_) => {
                    edit.echo = if sent && same { Echo::Seen } else { Echo::Waiting };
                    edit.echo == Echo::Seen
                }
                Arrival::Checked(through) => edit.serial <= through && !matches!(edit.choice, Choice::Band(_)),
            };
            if edit.saved && settles && !edit.targets.is_empty() {
                confirmed.push(edit.serial);
            }
        }
        for &serial in &confirmed {
            self.superseded(serial);
        }
        self.writes.retain(|edit| !edit.targets.is_empty() && !confirmed.contains(&edit.serial));
        self.before.clear();
        self.show(pins);
    }

    fn push(&mut self, edit: Edit, pins: &mut [PinInfo]) {
        // Keep the last toggle in a run of unsent clicks. Resolve also
        // closes the comment thread, even when followed by Reopen.
        if let Some(last) = self.writes.back()
            && !last.saved
            && Some(last.serial) != self.writing
            && !matches!(last.choice, Choice::Resolve(_))
            && last.targets == edit.targets
            && last.choice.same_control(&edit.choice)
        {
            self.writes.pop_back();
        }
        self.writes.push_back(edit);
        self.show(pins);
    }
}

#[derive(Clone)]
pub enum Answer {
    Saved(Option<bool>),
    Refused(String),
    Lost(String),
}

impl Edits {
    fn send_next(&mut self, tree_id: String, cx: &mut Cx<ArmadaApp>) {
        if self.writing.is_some() {
            return;
        }
        let Some(next) = self.writes.iter().position(|e| !e.saved) else { return };
        let Some(conn) = self.from.upgrade() else { return };
        // A push can combine clicks. Open may be the state before Close,
        // or a new choice after Resolve and Reopen. Keep the reset and
        // the later choice together until a read covers them.
        let (pending, ready) = self.writes.make_contiguous().split_at_mut(next);
        let edit = &mut ready[0];
        if !pending.is_empty() && edit.overlaps(pending) {
            edit.echo = Echo::Ambiguous;
        }
        let serial = edit.serial;
        self.writing = Some(serial);
        let request = edit.request(tree_id);
        let width = match edit.choice {
            Choice::Width(wide) => Some(wide),
            _ => None,
        };
        let to = cx.messenger();
        let worker = std::thread::Builder::new().name("armada-pin-edit".into()).spawn(move || {
            let answer = match conn.call_reply(request) {
                Ok(reply) if reply.ok => Answer::Saved(width),
                Ok(reply) => Answer::Refused(reply.error.unwrap_or_else(|| olo_kit::words::tr("daemon error").into())),
                Err(trouble) => Answer::Lost(trouble),
            };
            to.send(Msg::Pins(PinsMsg::Edited(serial, answer)));
        });
        if let Err(error) = worker {
            cx.messenger().send(Msg::Pins(PinsMsg::Edited(serial, Answer::Refused(error.to_string()))));
        }
    }

    fn finish(&mut self, serial: u64, answer: &Answer, pins: &mut [PinInfo]) -> bool {
        self.writing = None;
        let Some(edit) = self.writes.iter_mut().find(|e| e.serial == serial) else { return false };
        if matches!(answer, Answer::Saved(_)) {
            edit.saved = true;
            let seen = edit.echo == Echo::Seen;
            // Resolve clears whole-pin folds and closes the thread only
            // when the pin was open. Until the board confirms both clicks,
            // replay Reopen and Resolve in the order they were made.
            if edit.echo != Echo::Ambiguous || !matches!(edit.choice, Choice::Resolve(_)) {
                self.superseded(serial);
            }
            if seen {
                self.writes.retain(|e| e.serial != serial);
                self.show(pins);
            }
        } else {
            self.writes.retain(|e| e.serial != serial);
            self.show(pins);
        }
        true
    }
}

impl ArmadaApp {
    pub(super) fn edit_board(&mut self, names: Vec<String>, choice: Choice, cx: &mut Cx<Self>) {
        let Some(tree) = self.active_tree.clone() else { return };
        let selected = selected(&names);
        let targets: Vec<_> = match choice {
            Choice::Band(_) => names.iter().map(|n| (n.clone(), 0)).collect(),
            _ => self.pins.iter().filter(|p| selected(&p.name)).map(|p| (p.name.clone(), p.created_at)).collect(),
        };
        if targets.is_empty() {
            return;
        }
        let confirmed = self.pins_confirmed();
        let Some(conn) = self.conn.as_ref().filter(|_| confirmed) else {
            if !confirmed && !matches!(choice, Choice::Fold { .. }) {
                return;
            }
            self.pins_pane.edits.reset(&mut self.pins);
            if matches!(choice, Choice::Fold { .. }) {
                for pin in self.pins.iter_mut().filter(|p| selected(&p.name)) {
                    choice.apply(pin, &self.config.user.handle);
                }
            } else {
                self.say(olo_kit::words::tr("Not connected to olo-armadad.").into(), true, cx);
            }
            return cx.invalidate();
        };
        let pane = &mut self.pins_pane;
        pane.edit_number += 1;
        let edits = &mut pane.edits;
        if !edits.from.ptr_eq(&Arc::downgrade(conn)) || edits.me != self.config.user.handle {
            edits.reset(&mut self.pins);
            edits.from = Arc::downgrade(conn);
            edits.me.clone_from(&self.config.user.handle);
        }
        edits.observed = self.pushed.count();
        edits.push(Edit { serial: pane.edit_number, choice, targets, saved: false, echo: Echo::Waiting }, &mut self.pins);
        edits.send_next(tree, cx);
        cx.invalidate();
    }

    pub(super) fn board_answer(&mut self, serial: u64, answer: Answer, cx: &mut Cx<Self>) {
        if self.pins_pane.edits.writing != Some(serial) {
            // A project left during a write finishes independently. Never
            // put a refusal for one board on another board's status line.
            if let Some(((_, tree), left)) = self.left_projects.iter_mut().find(|(_, left)| left.pin_folds.edits.writing == Some(serial)) {
                let edits = &mut left.pin_folds.edits;
                if self.conn.as_ref().is_none_or(|conn| !edits.from.ptr_eq(&Arc::downgrade(conn))) || edits.me != self.config.user.handle {
                    edits.reset(&mut left.pins);
                    return;
                }
                if let Some((pins, bands)) = &left.pins_told {
                    // The local folds still belong to the pins the person
                    // saw before leaving. Compare them on return even if
                    // this reply already applies a replacement by name.
                    if left.pin_folds.of.is_none() && (!left.pin_folds.sections.is_empty() || !left.pin_folds.opened.is_empty()) {
                        left.pin_folds.of = Some(std::mem::take(&mut left.pins));
                    }
                    // Keep checking for replacements. Only the first reply
                    // can know this push arrived after its request went out.
                    left.pins.clone_from(pins);
                    let used = std::mem::replace(&mut left.pin_folds.used_push, true);
                    edits.received(&mut left.pins, if used { Arrival::Cached(bands) } else { Arrival::Push(bands) });
                }
                edits.finish(serial, &answer, &mut left.pins);
                edits.send_next(tree.clone(), cx);
            }
            return;
        }
        if !self.still_connected_by(&self.pins_pane.edits.from) || self.pins_pane.edits.me != self.config.user.handle {
            self.pins_pane.edits.reset(&mut self.pins);
            return cx.invalidate();
        }
        let Some(tree) = self.active_tree.clone() else { return };
        let edits = &mut self.pins_pane.edits;
        let confirmed_resolution = edits.writes.iter().any(|e| e.serial == serial && e.echo == Echo::Seen && matches!(e.choice, Choice::Resolve(Some(_))));
        let current = edits.finish(serial, &answer, &mut self.pins);
        edits.send_next(tree, cx);
        let from = edits.from.clone();
        let saved = matches!(answer, Answer::Saved(_));
        if saved && edits.writes.iter().any(|edit| edit.saved) {
            self.check_edits(cx);
        }
        match answer {
            Answer::Saved(None) if confirmed_resolution => cx.invalidate(),
            Answer::Saved(width) => {
                if let Some(wide) = width.filter(|_| current) {
                    let said = if wide { olo_kit::tr!("It sits across the whole tab now.") } else { olo_kit::tr!("It sits in the columns now.") };
                    self.call_trouble = None;
                    self.say(said.to_owned(), false, cx);
                }
            }
            Answer::Refused(why) if current => self.say(why, true, cx),
            Answer::Lost(why) if current => self.message(Msg::CallTrouble(from, why), cx),
            _ => return,
        }
        if !saved {
            self.pins_pane.folds += 1;
            self.find_kept();
            cx.invalidate();
        }
    }

    // Switching back can show the cached board before any listing arrives.
    pub(super) fn resume_board(&mut self, cx: &mut Cx<Self>) {
        if std::mem::take(&mut self.pins_pane.edits.check_on_return) {
            self.check_edits(cx);
        }
    }

    pub(super) fn board_arrived(&mut self, pins: &mut [PinInfo], checked_through: Option<u64>, cx: &mut Cx<Self>) {
        let edits = &mut self.pins_pane.edits;
        edits.check_on_return = false;
        if edits.writes.is_empty() && edits.writing.is_none() {
            edits.before.clear();
            return;
        }
        if edits.me != self.config.user.handle || self.conn.as_ref().is_none_or(|conn| !edits.from.ptr_eq(&Arc::downgrade(conn))) {
            *edits = Edits::default();
            return;
        }
        let pushed = self.pushed.pins_since(edits.observed);
        edits.observed = self.pushed.count();
        if let Some(through) = checked_through {
            edits.received(pins, Arrival::Checked(through));
            return;
        }
        if pushed {
            edits.received(pins, Arrival::Push(&self.pin_bands));
        } else if pins != self.pins.as_slice() {
            // as_pushed_since can reuse the window's own preview. Keep the
            // fields to restore on refusal when a listing repeats that copy.
            edits.received(pins, Arrival::List);
        }
        if edits.writes.iter().any(|edit| edit.saved) {
            self.check_edits(cx);
        } else if let Some((_, timer)) = self.pins_pane.checking.take() {
            cx.cancel(timer);
        }
    }
}

/// Two windows can make opposite choices before the daemon sends its
/// combined push. If the echo never comes, read the disputed part once.
#[derive(Clone)]
pub struct Checked {
    read: Arc<()>,
    at: u64,
    through: u64,
    visit: u64,
    pins: Option<Vec<PinInfo>>,
    bands: Option<Vec<PinBand>>,
}

impl ArmadaApp {
    fn check_edits(&mut self, cx: &mut Cx<Self>) {
        if self.pins_pane.edits.reading.upgrade().is_some() {
            return;
        }
        if let Some((visit, timer)) = self.pins_pane.checking {
            if visit == self.project_generation {
                return;
            }
            cx.cancel(timer);
        }
        // Two one-second push intervals allow a combined update to arrive.
        let visit = self.project_generation;
        let timer = cx.after_do(std::time::Duration::from_secs(2), move |app, cx| {
            if app.pins_pane.checking.take_if(|(armed, _)| *armed == visit).is_none() || visit != app.project_generation {
                return;
            }
            let edits = &app.pins_pane.edits;
            let Some(last) = edits.writes.iter().rfind(|e| e.saved) else { return };
            let Some(conn) = edits.from.upgrade().filter(|_| app.still_connected_by(&edits.from)) else { return };
            let Some(tree_id) = app.active_tree.clone() else { return };
            let pins = edits.writes.iter().any(|e| e.saved && !matches!(e.choice, Choice::Band(_)));
            let bands = edits.writes.iter().any(|e| e.saved && matches!(e.choice, Choice::Band(_)));
            let mut result = Checked { read: Arc::new(()), at: app.pushed.ask(), through: last.serial, visit, pins: None, bands: None };
            app.pins_pane.edits.reading = Arc::downgrade(&result.read);
            let to = cx.messenger();
            let worker = std::thread::Builder::new().name("armada-pin-check".into()).spawn(move || {
                if pins && let Ok(ResponseData::Pins(now)) = conn.call(Request::PinList { tree_id: tree_id.clone() }) {
                    result.pins = Some(now);
                }
                if bands && let Ok(ResponseData::PinBands(now)) = conn.call(Request::PinBands { tree_id, ask: olo_armada_proto::pin_board::PinBandAsk::List }) {
                    result.bands = Some(now);
                }
                to.send(Msg::Pins(PinsMsg::Checked(result)));
            });
            if worker.is_err() {
                app.pins_pane.edits.reading = Weak::new();
            }
        });
        self.pins_pane.checking = Some((visit, timer));
    }

    pub(super) fn board_checked(&mut self, check: Checked, cx: &mut Cx<Self>) {
        let edits = &self.pins_pane.edits;
        if !edits.reading.ptr_eq(&Arc::downgrade(&check.read)) || !self.still_connected_by(&edits.from) || edits.me != self.config.user.handle {
            return;
        }
        let edits = &mut self.pins_pane.edits;
        edits.reading = Weak::new();
        let previous_visit = check.visit != self.project_generation;
        let newer_pins = previous_visit || self.pushed.pins_since(check.at);
        let newer_bands = previous_visit || self.pushed.pin_bands_since(check.at);
        let pending = |e: &Edit| e.saved && e.serial <= check.through;
        let pins = check.pins.filter(|_| !newer_pins && edits.writes.iter().any(|e| pending(e) && !matches!(e.choice, Choice::Band(_))));
        let bands = check.bands.filter(|_| !newer_bands && edits.writes.iter().any(|e| pending(e) && matches!(e.choice, Choice::Band(_))));
        let changed = bands.is_some() || pins.is_some();
        if let Some(bands) = bands {
            edits.writes.retain(|edit| {
                if !matches!(edit.choice, Choice::Band(_)) {
                    return true;
                }
                let name = &edit.targets[0].0;
                (!edit.saved || edit.serial > check.through) && (name == RESOLVED_BAND || bands.iter().any(|b| b.name == *name))
            });
            self.pin_bands = bands;
            self.pushed.pin_bands_loaded(check.at);
        }
        if let Some(pins) = pins {
            self.pins_read(pins, Some(check.through), cx);
            self.pushed.pins_loaded(check.at);
        }
        // Recheck a newer save or a reply overtaken by a push or listing.
        // A failed read alone must not start a polling loop.
        let needs_check = |e: &Edit| {
            let stale = if matches!(e.choice, Choice::Band(_)) { newer_bands } else { newer_pins };
            e.saved && (stale || e.serial > check.through)
        };
        if self.pins_pane.edits.writes.iter().any(needs_check) {
            self.check_edits(cx);
        }
        if changed {
            cx.invalidate();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::pin;
    use super::*;

    thread_local! {
        pub(super) static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn bulk_folds_visit_each_target_a_bounded_number_of_times() {
        let mut pins: Vec<_> = (0..256).map(|i| pin(&format!("pin-{i}"), "Plan", false, Value::Null, Value::Null, 1)).collect();
        let all = |serial, fold, targets| Edit { serial, choice: Choice::Fold { id: String::new(), mine: false, fold: Some(fold) }, targets, saved: true, echo: Echo::Waiting };
        let targets: Vec<_> = pins.iter().rev().map(|p| (p.name.clone(), p.created_at)).collect();
        let mut edits = Edits::default();
        edits.writes.push_back(all(1, true, targets.clone()));
        pins[0].created_at += 1;
        VISITS.set(0);
        edits.show(&mut pins);
        let preview = VISITS.get();
        assert!(!pins[0].is_folded());
        assert!(pins[1..].iter().all(PinInfo::is_folded));

        let replaced = all(2, false, targets.iter().map(|(name, made)| (name.clone(), made + 1)).collect());
        VISITS.set(0);
        assert!(!replaced.overlaps(edits.writes.make_contiguous()));
        let overlap = VISITS.get();

        let mut next = targets;
        next.last_mut().unwrap().1 += 1;
        edits.writes.push_back(all(2, false, next));
        VISITS.set(0);
        edits.superseded(2);
        let superseded = VISITS.get();
        assert_eq!(edits.writes[0].targets, [("pin-0".into(), 1)]);
        for (action, visits) in [("preview", preview), ("overlap", overlap), ("supersede", superseded)] {
            assert!((1..=2 * pins.len()).contains(&visits), "{action} visited {visits} targets for {} pins", pins.len());
        }
    }
}
