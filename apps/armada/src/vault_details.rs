//! The Vault tab's details pane (issue #177): the item selected in the table, with its
//! fields, websites, sections and attachments, under the table as Activity's preview is
//! under its list. Its outline is asked on a worker and holds no secret. A secret is read
//! only when the person asks to see it or copy it, and it is forgotten (its memory zeroed)
//! when the selection, the tab or the project changes, the pane is put away, or the host
//! is lost. Agents reading the window always read a secret as bullets, revealed or not.

use super::*;
use crate::vault_reference::PublicKey;
use olo_armada_proto::{VaultFieldOutline, VaultFileRef, VaultItemOutline, VaultKeyUse};
use olo_kit::{FocusHandle, KeyDownEvent, MouseDownEvent, ScrollHandle, TextRun, agent, widgets::ScrollView};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use zeroize::Zeroizing;

/// The pane's height as it first opens, and the least it can be dragged to.
pub(crate) const DETAILS_HEIGHT: f32 = 240.0;
pub(crate) const DETAILS_LEAST: f32 = 132.0;
/// The About column beside the fields, where the pane is wide enough for both.
const ABOUT_W: f32 = 240.0;
const GUTTER: f32 = 24.0;
/// How far a row's highlight reaches past its words and buttons, on both sides, as a table's
/// row does.
const EDGE: f32 = m::CELL_INSET;
const TWO_COLUMNS: f32 = 600.0;
/// A group's labels are as wide as its widest, at most this; less in a narrow pane.
const LABEL_MOST: f32 = 160.0;
const LABEL_NARROW: f32 = 96.0;
const NARROW: f32 = 360.0;
/// Between the title and the item's kind.
const HEAD_GAP: f32 = 8.0;
/// Between an attachment's name and its section.
const SECTION_GAP: f32 = 8.0;
/// An attachment's size, right-aligned in a column of its own.
const SIZE_W: f32 = 72.0;
const BUTTON_W: f32 = 48.0;
/// A revealed secret's lines, in the row it grows.
const LINE: f32 = 16.0;
/// Where a row's words, buttons and spinner are centred, down from its top: a point above its
/// middle, so that a button a line of words is level with has the same room over and under it.
const ROW_MIDDLE: f32 = m::CONTROL_HEIGHT / 2.0 - 1.0;
/// What a secret shows until it is revealed, and what agents read of it always.
const MASK: &str = "••••••••";
/// How long a copied secret stays on the clipboard where Passwords' setting can't be read.
const CLEAR_AFTER: u32 = 90;

/// A secret's value as read for the person: one copy, shared by the messages that carry it
/// and zeroed when the last of them is dropped. (It has no `Debug`, so it is never printed.)
#[derive(Clone)]
pub(crate) struct SecretText(Arc<Zeroizing<String>>);

impl SecretText {
    fn new(value: String) -> Self {
        SecretText(Arc::new(Zeroizing::new(value)))
    }

    fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// Why an outline didn't come.
#[derive(Clone)]
pub(crate) enum Refused {
    /// The host can't say an item's fields: its Olo is older (none), or its Vault service
    /// waits for its update (the daemon's words).
    Older(Option<String>),
    Failed(String),
}

#[derive(Clone, Default)]
enum Outline {
    /// Not asked: no item, or no host to ask.
    #[default]
    Idle,
    Reading,
    Ready(Box<VaultItemOutline>),
    Failed(String),
    Older(Option<String>),
}

/// What a secret is read for.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Purpose {
    Reveal,
    Copy,
}

/// What the person asks of a row: by its button, its menu, a key or a double-click.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Act {
    Copy,
    Reveal,
    Hide,
    Save,
    Open,
    Reference,
}

/// What the pane's rows are drawn of: the connection, the project, the item and its last
/// change. An act that comes once it is another does nothing: its row is another item's.
pub(crate) type Stamp = (u64, u64, String, i64);

#[derive(Clone)]
pub(crate) enum DetailsMsg {
    Outline(u64, Result<Box<VaultItemOutline>, Refused>),
    /// A secret read: the read's number, the field's key, and its value with how long a
    /// copy of it stays.
    Secret(u64, String, Purpose, Result<(SecretText, u32), String>),
    /// The clipboard has the field labelled so, for this many seconds, or why it hasn't.
    Copied(String, u32, Result<(), String>),
    Act(Stamp, String, Act),
    Retry,
    SplitMoved,
    /// A save, by its number: how much of it has come, how it ended (its error a reason
    /// alone), and the person's Stop.
    Progress(u64, u64),
    SaveEnded(u64, Result<Option<PathBuf>, String>, Option<PathBuf>),
    StopSaving(u64),
}

/// A Vault this window can show: its host (`ArmadaApp::host_key`) and its project's id.
type VaultPlace = (String, String);

/// An attachment being saved.
struct Saving {
    number: u64,
    /// The host's id, and its name as the save began: it may be taken off the list meanwhile.
    /// None is this computer.
    host: Option<(String, String)>,
    name: String,
    done: u64,
    total: u64,
    stop: Arc<AtomicBool>,
}

/// The pane's state, kept by the Vault tab.
pub(crate) struct VaultDetails {
    pub(crate) split: olo_kit::widgets::Split,
    focus: FocusHandle,
    scroll: ScrollHandle,
    /// What was last drawn, and so what the outline was asked for. A reply to an older ask
    /// is dropped.
    shown: Option<Stamp>,
    asked: u64,
    outline: Outline,
    /// Secrets revealed, by field key, and the number of each being read: a field is read
    /// to be shown and to be copied apart, and one copy at most is under way.
    revealed: HashMap<String, SecretText>,
    reading: HashMap<(String, Purpose), u64>,
    reads: u64,
    /// What this program had copied when the secret being read to be copied was asked for
    /// ([`olo_kit::clipboard::copies`]).
    copies: u64,
    /// Counts the times secrets were forgotten, for what is drawn of them.
    secrets: u64,
    /// The row the keyboard is on, and the one under the pointer (by row id).
    cursor: Option<String>,
    hover: Option<String>,
    /// The website's row whose address the pointer is over.
    link: Option<String>,
    /// The cursor moved by a key: brought into view at the next drawing.
    reveal_cursor: bool,
    /// The attachment being saved from each Vault, one at a time. It goes on while the
    /// window shows another.
    saving: HashMap<VaultPlace, Saving>,
    saves: u64,
    /// Whether the pane was drawn at the last build, so the View menu knows.
    pub(crate) drawn: bool,
}

impl VaultDetails {
    pub(crate) fn new(kept: Option<(f32, bool)>) -> Self {
        let split = olo_kit::widgets::Split::new(DETAILS_HEIGHT, DETAILS_LEAST).restored(kept.map(|(h, _)| h), kept.is_some_and(|(_, away)| away));
        VaultDetails {
            split,
            focus: FocusHandle::new(),
            scroll: ScrollHandle::new(),
            shown: None,
            asked: 0,
            outline: Outline::Idle,
            revealed: HashMap::new(),
            reading: HashMap::new(),
            reads: 0,
            copies: 0,
            secrets: 0,
            cursor: None,
            hover: None,
            link: None,
            reveal_cursor: false,
            saving: HashMap::new(),
            saves: 0,
            drawn: false,
        }
    }

    /// Every secret revealed or being read forgotten, its memory zeroed as it is dropped.
    pub(crate) fn forget_secrets(&mut self) {
        if !self.revealed.is_empty() || !self.reading.is_empty() {
            self.revealed.clear();
            self.reading.clear();
        }
        self.secrets += 1;
    }

    fn reading(&self, key: &str) -> bool {
        self.reading.keys().any(|(k, _)| k == key)
    }

    /// A secret's read begun: its number, or none where the same is under way. The clipboard
    /// gets what was asked for last, so a copy ends the one before it, and begins again where
    /// something else was copied since.
    fn read_begun(&mut self, key: &str, purpose: Purpose) -> Option<u64> {
        let read = (key.to_owned(), purpose);
        if self.reading.contains_key(&read) && !(purpose == Purpose::Copy && self.copied_since()) {
            return None;
        }
        if purpose == Purpose::Copy {
            self.reading.retain(|(_, purpose), _| *purpose != Purpose::Copy);
            self.copies = olo_kit::clipboard::copies();
        }
        self.reads += 1;
        self.reading.insert(read, self.reads);
        Some(self.reads)
    }

    /// Whether anything was copied in this program since the secret being read to be copied
    /// was asked for: it isn't put in that one's place.
    fn copied_since(&self) -> bool {
        self.copies != olo_kit::clipboard::copies()
    }
}

/// What a row is, and so what it offers.
#[derive(Clone, PartialEq)]
enum Kind {
    /// A value shown whole and copied. `key`: its field's; none where only the item's
    /// summary has it.
    Plain {
        key: Option<String>,
    },
    /// Shown, not copied (an SSH key's type).
    Info {
        key: Option<String>,
    },
    Secret {
        key: String,
    },
    Website {
        key: Option<String>,
        url: String,
    },
    /// A private key: never shown, an agent signs with it. `public`: the key of the field
    /// that holds its public key, none where the host can make none from it.
    PrivateKey {
        public: Option<String>,
    },
    File {
        id: String,
        name: String,
        size: u64,
        section: Option<String>,
    },
    /// An empty field ("—").
    Empty {
        key: Option<String>,
    },
    /// What the item is: copied where it has a value.
    About,
}

#[derive(Clone, PartialEq)]
struct Row {
    id: String,
    kind: Kind,
    label: String,
    /// Olo's own label in English, for a reference (which an agent reads); none for a label
    /// the item gives, the same in every language.
    english: Option<&'static str>,
    value: String,
    /// Cut in its middle rather than at its end (a key, a fingerprint, a file's name).
    middle: bool,
    /// The value in secondary ink ("—", a private key's note).
    dim: bool,
    /// A tip of its own, beside the value's whole where it is cut (Added's full time).
    tip: Option<String>,
}

impl Row {
    fn new(id: impl Into<String>, kind: Kind, label: impl Into<String>, value: impl Into<String>) -> Self {
        Row { id: id.into(), kind, label: label.into(), english: None, value: value.into(), middle: false, dim: false, tip: None }
    }

    fn english(mut self, label: &'static str) -> Self {
        self.english = Some(label);
        self
    }

    fn middle(mut self) -> Self {
        self.middle = true;
        self
    }

    fn dim(mut self) -> Self {
        self.dim = true;
        self
    }

    /// The label a status line names it by.
    fn named(&self) -> String {
        match &self.kind {
            Kind::Website { .. } => olo_kit::words::tr("Website").to_owned(),
            Kind::File { name, .. } => name.clone(),
            _ => self.label.clone(),
        }
    }

    /// Whether Copy copies it (a secret's after it is read).
    fn copies(&self) -> bool {
        match self.kind {
            Kind::Plain { .. } | Kind::Secret { .. } | Kind::Website { .. } => true,
            Kind::About => self.value != "—",
            _ => false,
        }
    }

    fn has_reference(&self) -> bool {
        matches!(self.kind, Kind::Plain { .. } | Kind::Info { .. } | Kind::Secret { .. } | Kind::Website { .. } | Kind::PrivateKey { .. } | Kind::File { .. } | Kind::Empty { .. })
    }
}

/// A line of the Fields group.
enum Line {
    Heading(String),
    Row(Row),
    Reading,
    Failed(String),
    Older(String),
}

/// The selected item's lines: its Fields group and its About group.
struct Shown {
    item: VaultItemSummary,
    fields: Vec<Line>,
    about: Vec<Row>,
}

impl Shown {
    /// The rows the keyboard goes through, in reading order: Fields, then About.
    fn rows(&self) -> impl Iterator<Item = &Row> {
        self.fields.iter().filter_map(|line| if let Line::Row(row) = line { Some(row) } else { None }).chain(&self.about)
    }

    fn row(&self, id: &str) -> Option<&Row> {
        self.rows().find(|row| row.id == id)
    }
}

/// Whether an item keeps `field` outside its sections.
fn in_no_section(field: &VaultFieldOutline) -> bool {
    field.section.as_deref().is_none_or(|section| section.trim().is_empty())
}

/// The field of `fields` the item keeps as `key` outside its sections, where its value is said.
fn field_said<'a>(fields: &'a [VaultFieldOutline], key: &str) -> Option<&'a VaultFieldOutline> {
    fields.iter().find(|f| in_no_section(f) && f.key == key && f.value.as_deref().is_some_and(|v| !v.trim().is_empty()))
}

/// The field in place of an item's first private key: the public key the host made from it,
/// empty where it can make none.
fn made_public_key(fields: &[VaultFieldOutline]) -> Option<&VaultFieldOutline> {
    fields.iter().find(|f| f.public_key_of.is_some())
}

/// The field an SSH key's public key is shown from, and the item's reference names: the
/// item's own `public_key` where its value is said, else the one made from its private key.
fn public_key_field(fields: &[VaultFieldOutline]) -> Option<&VaultFieldOutline> {
    field_said(fields, "public_key").or_else(|| made_public_key(fields).filter(|f| !f.empty))
}

/// An SSH public key's SHA-256 fingerprint ("SHA256:…"), as `ssh-keygen -l` says it.
fn fingerprint_of(public: &str) -> Option<String> {
    use base64::Engine as _;
    use sha2::Digest as _;
    let blob = base64::engine::general_purpose::STANDARD.decode(public.split_whitespace().nth(1)?).ok()?;
    Some(format!("SHA256:{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(sha2::Sha256::digest(&blob))))
}

/// `text` in lines of at most `per` characters, its own line ends kept: pieces of it, never
/// a copy.
fn wrapped(text: &str, per: usize) -> Vec<&str> {
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let mut rest = line.trim_end_matches('\r');
        loop {
            let cut = rest.char_indices().nth(per.max(1)).map_or(rest.len(), |(at, _)| at);
            let (line, more) = rest.split_at(cut);
            lines.push(line);
            rest = more;
            if rest.is_empty() {
                break;
            }
        }
    }
    lines
}

/// A line of a revealed secret painted as it is, with nothing noted of it: no tip, no
/// review record, nothing agents read, and none of its text in the caches of lines laid
/// out, which outlive what was drawn.
fn paint_secret_line(g: &mut Painter, x: Pixels, center_y: Pixels, text: &str, color: Hsla) {
    let run = TextRun { len: text.len(), font: style::mono_font(FontWeight::NORMAL), color, background_color: None, underline: None, strikethrough: None, size: None };
    let line = g.text_system().layout_secret_line(text, px(style::MONO_SIZE), &[run]);
    let baseline = style::snap_coord(g, center_y + px(style::MONO_SIZE * style::CAP_HEIGHT / 2.0));
    let mut glyphs = Vec::new();
    for run in &line.runs {
        for glyph in &run.glyphs {
            let at = point(x + glyph.position.x, baseline);
            if glyph.is_emoji {
                let _ = g.paint_emoji(at, run.font_id, glyph.id, run.font_size);
            } else {
                glyphs.push((at, run.font_id, glyph.id, run.font_size, color));
            }
        }
    }
    g.paint_glyphs(glyphs);
}

impl ArmadaApp {
    /// Called at every build of the window: the secrets go when the Vault tab isn't shown or
    /// the host is lost. (What is shown stays, to be asked again on the way back.)
    pub(crate) fn vault_details_keep(&mut self) {
        let shown = self.tab == MainTab::Vault && !self.helm.active && self.conn.is_some();
        let d = &mut self.vault_pane.details;
        if !shown && (!d.revealed.is_empty() || !d.reading.is_empty()) {
            d.forget_secrets();
        }
        if !shown {
            d.drawn = false;
        }
    }

    /// The item the pane shows: one selected, as the table has it now.
    fn vault_details_item(&self) -> Option<&VaultItemSummary> {
        match self.selected_vault_items.as_slice() {
            [id] => self.vault.items.iter().find(|i| i.item_id == *id),
            _ => None,
        }
    }

    /// What the pane's rows are of now, drawn yet or not. None where one item isn't selected.
    fn vault_details_stamp(&self) -> Option<Stamp> {
        self.vault_details_item().map(|i| (self.connect_generation, self.project_generation, i.item_id.clone(), i.updated_at))
    }

    /// Whether the pane is there for the person to see, as the window was last drawn and
    /// after what they have chosen since.
    fn vault_details_in_sight(&self) -> bool {
        let d = &self.vault_pane.details;
        let behind_sidebar = self.side_pane.alone() && self.side_pane.showing();
        self.tab == MainTab::Vault && !self.helm.active && !behind_sidebar && d.drawn && !d.split.collapsed()
    }

    /// [`Self::vault_details_stamp`] where the pane shows it and has a host to read from.
    fn vault_details_now(&self) -> Option<Stamp> {
        self.vault_details_stamp().filter(|_| self.conn.is_some() && self.vault_details_in_sight())
    }

    /// The Vault the window shows, whatever its tab.
    fn vault_place(&self) -> Option<VaultPlace> {
        Some((self.host_key(), self.active_tree.clone()?))
    }

    /// The save under way from the Vault the window shows.
    fn vault_saving(&self) -> Option<&Saving> {
        self.vault_pane.details.saving.get(&self.vault_place()?)
    }

    /// The pane is drawn (`drawn`) for `item`: its outline asked when that is new, and the
    /// secrets forgotten when the item, the connection or the project changed, or the pane
    /// isn't drawn.
    pub(crate) fn vault_details_show(&mut self, drawn: bool, cx: &mut Cx<Self>) {
        let item = self.vault_details_item().filter(|_| drawn).cloned();
        let key = self.vault_details_stamp().filter(|_| drawn);
        let d = &mut self.vault_pane.details;
        d.drawn = drawn;
        if !drawn || self.conn.is_none() {
            d.forget_secrets();
        }
        if key == d.shown {
            return;
        }
        if d.shown.as_ref().map(|s| &s.2) != key.as_ref().map(|k| &k.2) {
            d.cursor = None;
            d.hover = None;
            d.link = None;
            d.scroll.set_offset(cx, point(px(0.0), px(0.0)));
        }
        d.forget_secrets();
        d.shown = key;
        d.asked += 1;
        d.outline = Outline::Idle;
        let (Some(item), Some(conn)) = (item, self.conn.clone()) else { return };
        d.outline = Outline::Reading;
        let asked = d.asked;
        let ask = Request::VaultOutline { tree_id: item.tree_id.clone(), item_id: item.item_id.clone() };
        let host = self.connection_name();
        cx.work(
            move || match reply_of(&conn, &host, ask) {
                Ok(reply) if crate::advanced::is_older(&reply) => Err(Refused::Older(None)),
                Ok(reply) if reply.error_code.as_deref() == Some("vault_update_required") => Err(Refused::Older(reply.error)),
                Ok(reply) if !reply.ok => Err(Refused::Failed(reply.error.unwrap_or_default())),
                Ok(reply) => match reply.data {
                    Some(ResponseData::VaultOutline(outline)) => Ok(Box::new(outline)),
                    _ => Err(Refused::Failed(olo_kit::words::tr("the host answered something else").to_owned())),
                },
                Err(why) => Err(Refused::Failed(why)),
            },
            move |got| Msg::VaultDetails(DetailsMsg::Outline(asked, got)),
        );
    }

    pub(crate) fn vault_details_message(&mut self, msg: DetailsMsg, cx: &mut Cx<Self>) {
        match msg {
            DetailsMsg::Outline(asked, got) => {
                let d = &mut self.vault_pane.details;
                if asked != d.asked {
                    return;
                }
                d.outline = match got {
                    Ok(outline) => Outline::Ready(outline),
                    Err(Refused::Older(said)) => Outline::Older(said),
                    Err(Refused::Failed(why)) => Outline::Failed(why),
                };
                cx.invalidate();
            }
            DetailsMsg::Secret(number, key, purpose, got) => {
                // (The selection, the tab or the host may have changed since the window was
                // last drawn, which is when the secrets are forgotten: a value that comes in
                // between is as late as one that comes after.)
                let now = self.vault_details_now();
                let d = &mut self.vault_pane.details;
                if now.is_none() || now != d.shown {
                    d.forget_secrets();
                    cx.invalidate();
                    return;
                }
                let read = (key.clone(), purpose);
                if d.reading.get(&read) != Some(&number) {
                    return;
                }
                d.reading.remove(&read);
                if purpose == Purpose::Copy && d.copied_since() {
                    cx.invalidate();
                    return;
                }
                let label = self.vault_details_shown().and_then(|s| s.rows().find(|r| r.kind == Kind::Secret { key: key.clone() }).map(Row::named)).unwrap_or_else(|| key.clone());
                match got {
                    Ok((value, seconds)) => {
                        if purpose == Purpose::Copy {
                            let to = cx.messenger();
                            olo_kit::copy::secret(value.as_str(), std::time::Duration::from_secs(u64::from(seconds)), move |went| {
                                to.send(Msg::VaultDetails(DetailsMsg::Copied(label, seconds, went.map_err(|e| e.to_string()))));
                            });
                        } else {
                            self.vault_pane.details.revealed.insert(key, value);
                        }
                    }
                    Err(why) => {
                        let why = olo_kit_base::words::of_said(why.trim_end_matches('.'));
                        self.say(olo_kit::tr!("Couldn’t read “{}”: {}.", label, why), true, cx);
                    }
                }
                cx.invalidate();
            }
            DetailsMsg::Copied(label, seconds, went) => match went {
                Ok(()) => self.say(olo_kit::tr!("Copied “{}”. It leaves the clipboard in {} seconds.", label, seconds), false, cx),
                Err(e) => self.say(olo_kit::tr!("“{}” couldn’t be copied: {}.", label, e), true, cx),
            },
            DetailsMsg::Act(of, id, act) => {
                if self.vault_details_stamp().as_ref() == Some(&of) {
                    self.vault_details_act(&id, act, cx);
                }
            }
            DetailsMsg::Retry => {
                self.vault_pane.details.shown = None;
                cx.invalidate();
            }
            DetailsMsg::SplitMoved => cx.invalidate(),
            DetailsMsg::Progress(number, done) => {
                let shown = self.vault_saving().is_some_and(|s| s.number == number);
                if let Some(saving) = self.vault_pane.details.saving.values_mut().find(|s| s.number == number) {
                    saving.done = done;
                }
                if shown {
                    cx.invalidate();
                }
            }
            DetailsMsg::SaveEnded(number, ended, hidden) => {
                let saves = &mut self.vault_pane.details.saving;
                let Some(place) = saves.iter().find(|(_, s)| s.number == number).map(|(place, _)| place.clone()) else { return };
                let Some(saving) = saves.remove(&place) else { return };
                self.vault_save_ended(&place, &saving, ended, hidden, cx);
                cx.invalidate();
            }
            DetailsMsg::StopSaving(number) => {
                if let Some(saving) = self.vault_pane.details.saving.values().find(|s| s.number == number) {
                    saving.stop.store(true, Ordering::Relaxed);
                }
            }
        }
    }

    /// Says how a save ended: from the Vault the window shows, as Activity's files are;
    /// from another, with whose Vault it was.
    fn vault_save_ended(&mut self, place: &VaultPlace, saving: &Saving, ended: Result<Option<PathBuf>, String>, hidden: Option<PathBuf>, cx: &mut Cx<Self>) {
        let name = &saving.name;
        let ended = ended.map_err(|why| olo_kit_base::words::of_said(why.trim_end_matches('.')));
        let warning = ended.is_err() || hidden.is_some();
        let here = self.vault_place().as_ref() == Some(place);
        let host = || saving.host.as_ref().map(|(id, name)| self.host_named(id).unwrap_or_else(|| name.clone()));
        let mut said = match ended {
            Ok(Some(path)) if here => olo_kit::tr!("Saved in {}.", path.parent().unwrap_or(&path).display()),
            Ok(None) if !here && hidden.is_none() => return,
            Ok(None) => olo_kit::tr!("Saving stopped: what was saved before is kept.").to_owned(),
            Err(why) if here => olo_kit::tr!("Couldn’t save {}: {}.", name, why),
            Ok(Some(_)) => match host() {
                Some(host) => olo_kit::tr!("Saved {} from the Vault on {}.", name, host),
                None => olo_kit::tr!("Saved {} from this computer’s Vault.", name),
            },
            Err(why) => match host() {
                Some(host) => olo_kit::tr!("Couldn’t save {} from the Vault on {}: {}.", name, host, why),
                None => olo_kit::tr!("Couldn’t save {} from this computer’s Vault: {}.", name, why),
            },
        };
        if let Some(path) = hidden {
            said.push(' ');
            said.push_str(&olo_kit::tr!("A hidden copy may remain at “{}”.", path.display()));
        }
        self.say(said, warning, cx);
    }

    /// The selected item's lines, as the pane shows them now.
    fn vault_details_shown(&self) -> Option<Shown> {
        let item = self.vault_details_item()?.clone();
        let d = &self.vault_pane.details;
        let outline = match &d.outline {
            Outline::Ready(outline) if outline.item.item_id == item.item_id => Some(outline),
            _ => None,
        };
        let mut fields = Vec::new();
        let ssh = crate::vault_tab::is_ssh_key(&item);
        // What a private key's row says in its place: who uses it, where anyone can.
        let unseen = match item.key_use {
            Some(VaultKeyUse::Signing(_)) => olo_kit::words::tr("Not shown. Only release signing uses it."),
            Some(VaultKeyUse::Inactive) => olo_kit::words::tr("Not shown. Nothing uses it while Key Use is Disabled."),
            None => olo_kit::words::tr("Not shown. Agents can’t sign in through SSH with it."),
            _ if !crate::vault_reference::shared(&item) => olo_kit::words::tr("Not shown. Agents can sign in through SSH with it once it is shared."),
            _ => olo_kit::words::tr("Not shown. Agents sign in through SSH with it."),
        };
        match outline {
            Some(outline) => {
                let all = &outline.fields;
                let mut used: HashSet<&str> = HashSet::new();
                let label_of = |f: &VaultFieldOutline| if f.label.trim().is_empty() { f.key.clone() } else { f.label.clone() };
                let row_of = |f: &VaultFieldOutline, label: String| -> Row {
                    let id = format!("f:{}", f.key);
                    if f.public_key_of.is_some() {
                        let label = if ssh { olo_kit::words::tr("Private Key").to_owned() } else { label.trim_end_matches(" (public)").to_owned() };
                        // (Not the field's id, which the Public Key row has where it shows this field.)
                        return Row::new(format!("private:{}", f.key), Kind::PrivateKey { public: (!f.empty).then(|| f.key.clone()) }, label, unseen).dim();
                    }
                    if f.empty {
                        return Row::new(id, Kind::Empty { key: Some(f.key.clone()) }, label, "—").dim();
                    }
                    if f.secret {
                        return Row::new(id, Kind::Secret { key: f.key.clone() }, label, MASK);
                    }
                    let value = f.value.clone().unwrap_or_default();
                    let middle = value.starts_with("ssh-") || value.starts_with("SHA256:");
                    let row = Row::new(id, Kind::Plain { key: Some(f.key.clone()) }, label, value);
                    if middle { row.middle() } else { row }
                };
                // Translate standard fields from the Vault and imports.
                // A custom field can have the same label.
                let field_row = |f: &VaultFieldOutline| match (f.key.as_str(), f.label.as_str()) {
                    ("password", "password" | "Password") => row_of(f, olo_kit::words::tr("Password").to_owned()).english("Password"),
                    ("notes", "Notes" | "notes" | "notesPlain") | ("notesPlain", "notesPlain") => row_of(f, olo_kit::words::tr("Notes").to_owned()).english("Notes"),
                    _ => row_of(f, label_of(f)),
                };
                // Username first, then the websites.
                if let Some(f) = all.iter().find(|f| in_no_section(f) && f.key.eq_ignore_ascii_case("username")) {
                    used.insert(f.key.as_str());
                    fields.push(Line::Row(row_of(f, olo_kit::words::tr("Username").to_owned()).english("Username")));
                }
                let websites: Vec<&VaultFieldOutline> = all.iter().filter(|f| f.kind.as_deref() == Some(olo_armada_proto::VAULT_WEBSITE) && !f.empty).collect();
                let heading = if websites.len() > 1 { olo_kit::words::tr("Websites") } else { olo_kit::words::tr("Website") };
                for (n, f) in websites.iter().enumerate() {
                    used.insert(f.key.as_str());
                    let url = f.value.clone().unwrap_or_default();
                    let label = if n == 0 { heading.to_owned() } else { String::new() };
                    fields.push(Line::Row(Row::new(format!("f:{}", f.key), Kind::Website { key: Some(f.key.clone()), url: url.clone() }, label, url)));
                }
                if websites.is_empty()
                    && let Some(url) = item.url.as_deref().filter(|u| !u.trim().is_empty())
                {
                    fields.push(Line::Row(Row::new("url", Kind::Website { key: None, url: url.to_owned() }, heading, url)));
                }
                // An SSH key's public key, fingerprint and type, then its private key. An import
                // keeps the first three as secrets, whose values an outline doesn't give: they
                // are then what the daemon says of the private key, and each stands in for the
                // item's own field.
                if ssh {
                    let public_text = if let Some(f) = public_key_field(all) {
                        let text = f.value.clone().unwrap_or_default();
                        used.extend(["public_key", f.key.as_str()]);
                        fields
                            .push(Line::Row(Row::new(format!("f:{}", f.key), Kind::Plain { key: Some(f.key.clone()) }, olo_kit::words::tr("Public Key"), text.clone()).english("Public Key").middle()));
                        text
                    } else {
                        String::new()
                    };
                    let own = |key: &str| field_said(all, key).map(|f| (format!("f:{key}"), Some(f.key.clone()), f.value.clone().unwrap_or_default()));
                    if let Some((id, key, print)) = own("fingerprint").or_else(|| fingerprint_of(&public_text).map(|print| ("fingerprint".into(), None, print))) {
                        used.insert("fingerprint");
                        fields.push(Line::Row(Row::new(id, Kind::Plain { key }, olo_kit::words::tr("Fingerprint"), print).english("Fingerprint").middle()));
                    }
                    if let Some((id, key, kind)) = own("key_type").or_else(|| public_text.split_whitespace().next().map(|kind| ("key_type".into(), None, kind.to_owned()))) {
                        used.insert("key_type");
                        fields.push(Line::Row(Row::new(id, Kind::Info { key }, olo_kit::words::tr("Key Type"), kind).english("Key Type")));
                    }
                    if let Some(f) = made_public_key(all) {
                        used.insert(f.key.as_str());
                        fields.push(Line::Row(row_of(f, String::new())));
                    }
                }
                // The rest of the fields outside sections, in their order; then each section.
                for f in all.iter().filter(|f| in_no_section(f) && !used.contains(f.key.as_str()) && f.kind.as_deref() != Some(olo_armada_proto::VAULT_WEBSITE)) {
                    fields.push(Line::Row(field_row(f)));
                }
                // (But for the private key that is at the top already, whose section it is.)
                let topmost = made_public_key(all).filter(|_| ssh).map(|f| f.key.as_str());
                let sectioned: Vec<&VaultFieldOutline> =
                    all.iter().filter(|f| !in_no_section(f) && f.kind.as_deref() != Some(olo_armada_proto::VAULT_WEBSITE) && Some(f.key.as_str()) != topmost).collect();
                let mut sections: Vec<&str> = Vec::new();
                for f in &sectioned {
                    let section = f.section.as_deref().unwrap_or_default();
                    if !sections.contains(&section) {
                        sections.push(section);
                    }
                }
                for section in sections {
                    fields.push(Line::Heading(section.to_owned()));
                    fields.extend(sectioned.iter().filter(|f| f.section.as_deref() == Some(section)).map(|f| Line::Row(field_row(f))));
                }
                if !outline.files.is_empty() {
                    fields.push(Line::Heading(olo_kit::words::tr("Attachments").to_owned()));
                }
                for file in &outline.files {
                    let section = file.section.clone().filter(|s| !s.trim().is_empty());
                    let kind = Kind::File { id: file.id.clone(), name: file.name.clone(), size: file.size, section };
                    fields.push(Line::Row(Row::new(format!("file:{}", file.id), kind, "", file.name.clone()).middle()));
                }
            }
            None => {
                // From what the table knows, while the rest is read, or where it can't be.
                if let Some(user) = item.username.as_deref().filter(|u| !u.is_empty()) {
                    let key = item.field_keys.iter().any(|k| k == "username").then(|| "username".to_owned());
                    fields.push(Line::Row(Row::new("username", Kind::Plain { key }, olo_kit::words::tr("Username"), user).english("Username")));
                }
                if let Some(url) = item.url.as_deref().filter(|u| !u.trim().is_empty()) {
                    fields.push(Line::Row(Row::new("url", Kind::Website { key: None, url: url.to_owned() }, olo_kit::words::tr("Website"), url)));
                }
                match &d.outline {
                    Outline::Reading => fields.push(Line::Reading),
                    Outline::Failed(why) => fields.push(Line::Failed(why.clone())),
                    Outline::Older(said) => {
                        let said = match said {
                            Some(said) => olo_kit_base::words::of_said(said),
                            None => match self.vault_host_name() {
                                Some(host) => olo_kit::tr!("Update Olo on {} to see this item’s other fields here.", host),
                                None => olo_kit::words::tr("Update Olo on this computer to see this item’s other fields here.").to_owned(),
                            },
                        };
                        fields.push(Line::Older(said));
                    }
                    _ => {}
                }
            }
        }
        Some(Shown { about: self.vault_about(&item), fields, item })
    }

    /// The host's name as the pane says it, none for this computer.
    pub(crate) fn vault_host_name(&self) -> Option<String> {
        self.host_named(self.connected_host_id.as_deref()?)
    }

    /// What host `id` is called: none is this computer.
    pub(crate) fn host_named(&self, id: &str) -> Option<String> {
        self.config.hosts.iter().find(|h| h.id == id && !h.is_local()).map(|h| h.shown_label().trim().to_owned()).filter(|l| !l.is_empty())
    }

    /// The About group: how the item is shared and used, its tags, who added it and when,
    /// and where it came from.
    fn vault_about(&self, item: &VaultItemSummary) -> Vec<Row> {
        let or_none = |text: String| if text.trim().is_empty() { "—".to_owned() } else { text };
        let mut about = Vec::new();
        let at = self.vault.items.iter().position(|i| i.item_id == item.item_id);
        if self.vault.storage != VaultStorage::Legacy {
            let shared = at.and_then(|at| self.vault_pane.shared_said(at)).unwrap_or_default();
            about.push(Row::new("a:shared", Kind::About, olo_kit::words::tr("Shared"), or_none(shared)));
        }
        if crate::vault_tab::is_ssh_key(item) && self.vault.supports_key_use {
            about.push(Row::new("a:use", Kind::About, olo_kit::words::tr("Key Use"), or_none(item.key_use.map(crate::vault_key::label).unwrap_or_default().to_owned())));
        }
        about.push(Row::new("a:tags", Kind::About, olo_kit::words::tr("Tags"), or_none(item.tags.join(", "))));
        let now = olo_kit::when::now();
        let h24 = olo_kit::when::twenty_four_hour();
        let by = if item.added_by_agent { olo_kit::tr!("agent {}", item.created_by) } else { item.created_by.clone() };
        let when = olo_kit::when::short(item.created_at / 1000, now, h24);
        let mut added = Row::new("a:added", Kind::About, olo_kit::words::tr("Added"), if by.is_empty() { when } else { olo_kit::tr!("{}, {}", by, when) });
        added.tip = Some(olo_kit::when::date_and_time(item.created_at / 1000, now, h24));
        about.push(added);
        let from = if item.source_op_ref.is_some() { olo_kit::words::tr("Passwords").to_owned() } else { String::new() };
        about.push(Row::new("a:from", Kind::About, olo_kit::words::tr("Imported From"), or_none(from)));
        for row in &mut about {
            row.dim = row.value == "—";
        }
        about
    }

    /// The line Copy Reference copies for `item` (an SSH key's with the field its public key is
    /// shown from, where it is known).
    pub(crate) fn vault_item_reference(&self, item: &VaultItemSummary) -> String {
        let d = &self.vault_pane.details;
        // (The outline stays until the window draws again: until then it may be of an item no
        // longer selected alone, changed since, or in a pane put away.)
        let current = self.vault_details_in_sight() && self.vault_details_stamp() == d.shown;
        let outline = match &d.outline {
            Outline::Ready(outline) if current && outline.item.item_id == item.item_id => Some(outline),
            _ => None,
        };
        let (public, signs) = match outline {
            Some(outline) => (public_key_field(&outline.fields).map(|f| f.key.clone()), made_public_key(&outline.fields).is_some_and(|f| !f.empty)),
            // (The pane is hidden, several are selected, or it hasn't come: whether the key is
            // one agents can sign with, only the outline says.)
            None if self.vault.keeps_sections => (None, false),
            // (A host too old to give outlines gives the public key of the private key an import
            // keeps by this name, whatever else the item has.)
            None => (item.field_keys.iter().any(|key| key == "private_key").then(|| "private_key_public".to_owned()), true),
        };
        self.vault_reference(item, crate::vault_reference::VaultTarget::Item, public.as_deref().map(|key| PublicKey { key, signs }))
    }

    fn vault_reference(&self, item: &VaultItemSummary, target: crate::vault_reference::VaultTarget, public: Option<PublicKey>) -> String {
        let project = self.trees.iter().find(|p| p.tree_id == item.tree_id).map_or(item.tree_id.as_str(), |p| p.name.as_str());
        crate::vault_reference::vault_reference(item, target, project, self.vault_host_name().as_deref(), public)
    }

    /// Copy Reference for the items selected in the table: a line each.
    pub(crate) fn copy_vault_references(&mut self, cx: &mut Cx<Self>) {
        let items: Vec<&VaultItemSummary> = match self.selected_vault_items.as_slice() {
            [] => return,
            [_] => self.vault_details_item().into_iter().collect(),
            ids => {
                // The selection follows the table's sort order. The host
                // can list these items in a different order.
                let mut by_id = HashMap::with_capacity(self.vault.items.len());
                for item in &self.vault.items {
                    by_id.entry(item.item_id.as_str()).or_insert(item);
                }
                ids.iter().filter_map(|id| by_id.get(id.as_str()).copied()).collect()
            }
        };
        let lines: Vec<String> = items.iter().map(|item| self.vault_item_reference(item)).collect();
        if lines.is_empty() {
            return;
        }
        let said = match items.as_slice() {
            [item] => olo_kit::tr!("Copied a reference to “{}”.", item.title),
            many => olo_kit::words::count(many.len() as u64, "Copied a reference to 1 item.", "Copied references to {n} items."),
        };
        let selected = self.selected_vault_items.clone();
        self.copy_and_say(lines.join("\n"), said, cx, move |app| app.selected_vault_items == selected);
    }

    /// The selected row's Copy, for Edit ▸ Copy: where the pane has the keyboard and the row
    /// copies.
    pub(crate) fn vault_details_copyable(&self, cx: &Cx<Self>) -> Option<Msg> {
        let d = &self.vault_pane.details;
        if self.tab != MainTab::Vault || !d.drawn || !d.focus.is_focused(cx) {
            return None;
        }
        let id = d.cursor.clone()?;
        let of = d.shown.clone()?;
        let shown = self.vault_details_shown()?;
        shown.row(&id).filter(|row| row.copies()).map(|_| Msg::VaultDetails(DetailsMsg::Act(of, id, Act::Copy)))
    }

    /// `act` done to row `id`, by a press, a key or a menu on what was last drawn: nothing
    /// where that is no longer the item selected, as it is now, or the pane has gone (a menu's
    /// choice can come after the person went to another tab).
    fn vault_details_act(&mut self, id: &str, act: Act, cx: &mut Cx<Self>) {
        if !self.vault_details_in_sight() || self.vault_details_stamp() != self.vault_pane.details.shown {
            return;
        }
        let Some(shown) = self.vault_details_shown() else { return };
        let Some(row) = shown.row(id).cloned() else { return };
        let item = shown.item;
        self.vault_pane.details.cursor = Some(row.id.clone());
        match (act, &row.kind) {
            (Act::Reference, kind) => {
                use crate::vault_reference::VaultTarget;
                let target = match kind {
                    Kind::Plain { key: Some(key) } | Kind::Info { key: Some(key) } | Kind::Secret { key } | Kind::Empty { key: Some(key) } => {
                        VaultTarget::Field { key, label: row.english.unwrap_or(&row.label) }
                    }
                    Kind::Website { key, url } => VaultTarget::Website { key: key.as_deref(), url },
                    Kind::File { id, name, size, section } => VaultTarget::File { id, name, size: *size, section: section.as_deref() },
                    Kind::PrivateKey { public } => {
                        let line = self.vault_reference(&item, VaultTarget::Item, public.as_deref().map(|key| PublicKey { key, signs: true }));
                        return self.copy_vault_reference(line, &row.named(), &item.title, cx);
                    }
                    _ => {
                        let line = self.vault_item_reference(&item);
                        return self.copy_vault_reference(line, &row.named(), &item.title, cx);
                    }
                };
                let line = self.vault_reference(&item, target, None);
                self.copy_vault_reference(line, &row.named(), &item.title, cx);
            }
            (Act::Open, Kind::Website { url, .. }) => crate::provider_login_dialog::open_url_in_browser(if url.contains("://") { url.clone() } else { format!("https://{url}") }),
            (Act::Reveal, Kind::Secret { key }) if !self.vault_pane.details.revealed.contains_key(key) => self.read_vault_secret(&item, key, Purpose::Reveal, cx),
            (Act::Hide, Kind::Secret { key }) => {
                self.vault_pane.details.revealed.remove(key);
            }
            (Act::Copy, Kind::Secret { key }) => match self.vault_pane.details.revealed.get(key).cloned() {
                Some(value) => self.read_vault_secret_held(key, value, cx),
                None => self.read_vault_secret(&item, key, Purpose::Copy, cx),
            },
            (Act::Copy, _) if row.copies() => {
                let value = match &row.kind {
                    Kind::Website { url, .. } => url.clone(),
                    _ => row.value.clone(),
                };
                self.copy_vault_field(value, olo_kit::tr!("Copied “{}”.", row.named()), cx);
            }
            (Act::Save, Kind::File { id, name, size, .. }) => self.save_vault_file(&item, id, name, *size, cx),
            _ => {}
        }
        cx.invalidate();
    }

    fn copy_vault_reference(&mut self, line: String, named: &str, title: &str, cx: &mut Cx<Self>) {
        self.copy_vault_field(line, olo_kit::tr!("Copied a reference to “{}” of “{}”.", named, title), cx);
    }

    fn copy_vault_field(&mut self, text: String, said: String, cx: &mut Cx<Self>) {
        let stamp = self.vault_details_stamp();
        let row = self.vault_pane.details.cursor.clone();
        self.copy_and_say(text, said, cx, move |app| app.vault_details_in_sight() && app.vault_details_stamp() == stamp && app.vault_pane.details.cursor == row);
    }

    /// A secret field read for the person, on a worker: to be shown, or copied.
    fn read_vault_secret(&mut self, item: &VaultItemSummary, key: &str, purpose: Purpose, cx: &mut Cx<Self>) {
        let Some(conn) = self.conn.clone() else { return };
        let Some(number) = self.vault_pane.details.read_begun(key, purpose) else { return };
        let key = key.to_owned();
        let ask = Request::VaultRead { tree_id: item.tree_id.clone(), item_id: item.item_id.clone(), field: Some(key.clone()), screen_id: None, screen_token: None };
        let host = self.connection_name();
        let of = (item.item_id.clone(), key.clone());
        cx.work(
            move || {
                let ResponseData::VaultSecret(secret) = answer_of(&conn, &host, ask)? else { return Err(olo_kit::words::tr("the host answered something else").to_owned()) };
                let value = SecretText::new(secret.value);
                // (Another item's, or another field's: not what the person asked to see.)
                if (secret.item_id, secret.field) != of {
                    return Err(olo_kit::words::tr("the host answered something else").to_owned());
                }
                Ok((value, if purpose == Purpose::Copy { clear_after() } else { 0 }))
            },
            move |got| Msg::VaultDetails(DetailsMsg::Secret(number, key, purpose, got)),
        );
        cx.invalidate();
    }

    /// A secret shown already, copied: Passwords' time for it read on a worker first.
    fn read_vault_secret_held(&mut self, key: &str, value: SecretText, cx: &mut Cx<Self>) {
        let Some(number) = self.vault_pane.details.read_begun(key, Purpose::Copy) else { return };
        let key = key.to_owned();
        cx.work(move || Ok((value, clear_after())), move |got| Msg::VaultDetails(DetailsMsg::Secret(number, key, Purpose::Copy, got)));
    }

    /// An attachment saved where Activity saves what this host sends (in Downloads, under
    /// the host's name), never over a file there, readable only by the person.
    fn save_vault_file(&mut self, item: &VaultItemSummary, file: &str, name: &str, size: u64, cx: &mut Cx<Self>) {
        let (Some(conn), Some(place)) = (self.conn.clone(), self.vault_place()) else { return };
        let host = self.connected_host_id.clone().zip(self.vault_host_name());
        let d = &mut self.vault_pane.details;
        if d.saving.contains_key(&place) {
            return;
        }
        d.saves += 1;
        let (save, stop) = (d.saves, Arc::new(AtomicBool::new(false)));
        d.saving.insert(place, Saving { number: save, host, name: name.to_owned(), done: 0, total: size, stop: stop.clone() });
        let (tree, item_id, file, name) = (item.tree_id.clone(), item.item_id.clone(), file.to_owned(), name.to_owned());
        let (label, from) = (self.saves_under(), self.connection_name());
        let to = cx.messenger();
        let told = to.clone();
        let worker = std::thread::Builder::new().name("vault-save".into()).spawn(move || {
            let folder = crate::saving::save_folder(&label);
            let mut hidden = None;
            let ended = save_attachment((&conn, &from), (&tree, &item_id, &file), &name, size, (&folder, &mut hidden), &stop, &mut |done| {
                told.send(Msg::VaultDetails(DetailsMsg::Progress(save, done)));
            });
            to.send(Msg::VaultDetails(DetailsMsg::SaveEnded(save, ended, hidden)));
        });
        if let Err(e) = worker {
            cx.send(Msg::VaultDetails(DetailsMsg::SaveEnded(save, Err(e.to_string()), None)));
        }
        cx.invalidate();
    }

    /// The bar that says an attachment is being saved from the Vault shown, with Stop.
    pub(crate) fn vault_saving_bar(&self, cx: &mut Cx<Self>) -> Option<Element> {
        let saving = self.vault_saving()?;
        let p = theme::palette();
        let fraction = if saving.total > 0 { saving.done as f32 / saving.total as f32 } else { 0.0 };
        let bar = olo_kit::widgets::StatusBar::new(fraction)
            .label(olo_kit::tr!("Saving {}…", saving.name))
            .trailing(olo_kit_base::files::format_progress(saving.done, saving.total))
            .color(style::neutral_bar(&p))
            .bar_height(8.0);
        let stop = Button::new("Stop").small().tip("Stop saving: what was saved is kept, the file being saved isn’t.").on_click(cx.msg(Msg::VaultDetails(DetailsMsg::StopSaving(saving.number))));
        Some(div().flex().flex_row().items_end().gap(px(m::SPACING)).w_full().flex_shrink_0().child(div().flex_1().min_w_0().child(bar)).child(div().flex_shrink_0().child(stop)).into_element())
    }

    /// A row's own menu.
    fn vault_details_menu(&mut self, id: &str, at: olo_kit::Point<Pixels>, cx: &mut Cx<Self>) {
        let drawn_of = |of: &Stamp| self.vault_details_in_sight() && self.vault_pane.details.shown.as_ref() == Some(of);
        let Some(of) = self.vault_details_stamp().filter(drawn_of) else { return };
        let Some(shown) = self.vault_details_shown() else { return };
        let Some(row) = shown.row(id).cloned() else { return };
        self.vault_pane.details.cursor = Some(row.id.clone());
        let connected = self.conn.is_some();
        let revealed = matches!(&row.kind, Kind::Secret { key } if self.vault_pane.details.revealed.contains_key(key));
        let mut menu = Menu::new("Field");
        match &row.kind {
            Kind::Website { .. } => menu = menu.item("Open Website", "open").item("Copy", "copy").separator().item("Copy Reference", "reference"),
            Kind::Secret { .. } => {
                menu = menu
                    .item("Copy", "copy")
                    .enabled(connected || revealed)
                    .item(if revealed { "Hide" } else { "Reveal" }, if revealed { "hide" } else { "reveal" })
                    .enabled(connected || revealed)
                    .separator()
                    .item("Copy Reference", "reference")
            }
            Kind::File { .. } => menu = menu.item("Save…", "save").enabled(connected && self.vault_saving().is_none()).separator().item("Copy Reference", "reference"),
            Kind::About if row.copies() => menu = menu.item("Copy", "copy"),
            Kind::Plain { .. } => menu = menu.item("Copy", "copy").separator().item("Copy Reference", "reference"),
            _ if row.has_reference() => menu = menu.item("Copy Reference", "reference"),
            _ => return,
        }
        let view = cx.view_ref();
        let id = row.id.clone();
        olo_kit::menu::context_menu(cx, menu, at, move |command, wcx| {
            let act = match command {
                "open" => Act::Open,
                "reveal" => Act::Reveal,
                "hide" => Act::Hide,
                "save" => Act::Save,
                "reference" => Act::Reference,
                _ => Act::Copy,
            };
            view.send(wcx, Msg::VaultDetails(DetailsMsg::Act(of.clone(), id.clone(), act)));
        });
        cx.invalidate();
    }

    /// A key on the pane: Up and Down move along its rows, Return does a row's first thing
    /// (Copy, or Save… for an attachment) and Space shows or hides a secret.
    fn vault_details_key(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        if e.keystroke.modifiers.modified() {
            return;
        }
        let Some(shown) = self.vault_details_shown() else { return };
        let ids: Vec<String> = shown.rows().map(|r| r.id.clone()).collect();
        let at = self.vault_pane.details.cursor.as_ref().and_then(|c| ids.iter().position(|id| id == c));
        match e.keystroke.key.as_str() {
            "up" | "down" => {
                let next = match (e.keystroke.key.as_str(), at) {
                    (_, None) => 0,
                    ("up", Some(at)) => at.saturating_sub(1),
                    (_, Some(at)) => (at + 1).min(ids.len().saturating_sub(1)),
                };
                if let Some(id) = ids.get(next) {
                    let d = &mut self.vault_pane.details;
                    d.cursor = Some(id.clone());
                    d.reveal_cursor = true;
                }
            }
            "enter" => {
                let Some(row) = at.and_then(|at| shown.row(&ids[at])) else { return };
                let act = if matches!(row.kind, Kind::File { .. }) { Act::Save } else { Act::Copy };
                let id = row.id.clone();
                self.vault_details_act(&id, act, cx);
            }
            "space" => {
                let Some(Row { id, kind: Kind::Secret { key }, .. }) = at.and_then(|at| shown.row(&ids[at])) else { return };
                let act = if self.vault_pane.details.revealed.contains_key(key) { Act::Hide } else { Act::Reveal };
                self.vault_details_act(id, act, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.invalidate();
    }

    /// The pane under the table, `pane_h` tall and `inner_w` wide.
    pub(crate) fn build_vault_details(&mut self, cx: &mut Cx<Self>, inner_w: f32, pane_h: f32) -> Element {
        match self.selected_vault_items.len() {
            0 => return armada_empty_well_for("passwords", olo_kit::words::tr("No Item Selected"), olo_kit::words::tr("Select an item above to see its fields here."), pane_h),
            1 => {}
            n => {
                let title = olo_kit::words::count(n as u64, "1 Item Selected", "{n} Items Selected");
                return armada_empty_well_for("passwords", title, olo_kit::words::tr("Choose one item alone to see its fields."), pane_h);
            }
        }
        let Some(shown) = self.vault_details_shown() else {
            return armada_empty_well_for("passwords", olo_kit::words::tr("No Item Selected"), olo_kit::words::tr("Select an item above to see its fields here."), pane_h);
        };
        let p = theme::palette();
        let focused = self.vault_pane.details.focus.is_focused(cx);
        // (Inside the well's frame and its scroll bar, and the room round what it holds.)
        let inner = (inner_w - 4.0 - olo_kit::widgets::SCROLL_BAR - 2.0 * m::BOX_INSET).max(120.0);
        let item = &shown.item;
        // The head: the title, bold, and its kind.
        let category = crate::vault_reference::category_word(&item.category).map_or_else(|| crate::vault_reference::category_name(&item.category), |w| olo_kit::words::tr(w).to_owned());
        // (A line that is cut takes the room it is given and has no width of its own, so the
        // title is given its words' width, or what its kind leaves of the row.)
        let wide = |text: &str, weight| f32::from(style::text_width(text.to_owned(), style::PLAIN_SIZE, style::ui_font(weight))).ceil();
        let title_w = wide(&item.title, FontWeight::BOLD).min((inner - HEAD_GAP - wide(&category, FontWeight::NORMAL)).max(0.0));
        let head = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(HEAD_GAP))
            .w_full()
            .h(px(m::LABEL_ROW))
            .flex_shrink_0()
            .child(div().w(px(title_w)).flex_shrink_0().child(StringView::new(item.title.clone()).bold(true).cut(true).height(m::LABEL_ROW)))
            .child(div().flex_shrink_0().child(StringView::new(category).dim(true).height(m::LABEL_ROW)));
        let two = inner >= TWO_COLUMNS;
        let fields_w = if two { inner - ABOUT_W - GUTTER } else { inner };
        let about_w = if two { ABOUT_W } else { inner };
        let most = if inner < NARROW { LABEL_NARROW } else { LABEL_MOST };
        let widest = |labels: &mut dyn Iterator<Item = &str>| {
            labels.map(|l| f32::from(style::text_width(l.to_owned(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil()).fold(0.0, f32::max).min(most)
        };
        let mut fields_label = widest(&mut shown.fields.iter().filter_map(|l| if let Line::Row(r) = l { Some(r.label.as_str()) } else { None }));
        let mut about_label = widest(&mut shown.about.iter().map(|r| r.label.as_str()));
        if !two {
            // (One column of labels, and so one of values, down both groups.)
            fields_label = fields_label.max(about_label);
            about_label = fields_label;
        }
        // (Where each row is in what scrolls, for the keyboard's row to be brought into view.)
        let y = m::BOX_INSET + m::LABEL_ROW + m::SPACING;
        let mut spans: Vec<(String, f32, f32)> = Vec::new();
        // (Each group is as wide as its rows' highlight, which reaches `EDGE` past their
        // words on both sides; what isn't a row is set in by as much.)
        let mut fields_col = div().flex().flex_col().w(px(fields_w + 2.0 * EDGE)).flex_shrink_0();
        let mut fy = y;
        for line in &shown.fields {
            match line {
                Line::Heading(text) => {
                    fields_col = fields_col.child(div().w_full().px(px(EDGE)).pt(px(m::SPACING)).pb(px(m::TIGHT)).child(StringView::new(text.clone()).bold(true).cut(true).height(m::LABEL_ROW)));
                    fy += m::SPACING + m::LABEL_ROW + m::TIGHT;
                }
                Line::Row(row) => {
                    let (element, h) = self.vault_detail_row(cx, row, fields_w, fields_label);
                    spans.push((row.id.clone(), fy, fy + h));
                    fy += h;
                    fields_col = fields_col.child(element);
                }
                Line::Reading => {
                    fields_col = fields_col.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(m::TIGHT))
                            .px(px(EDGE))
                            .h(px(m::CONTROL_HEIGHT))
                            .pb(px(m::CONTROL_HEIGHT - 2.0 * ROW_MIDDLE))
                            .child(olo_kit::widgets::turning_of(12.0))
                            .child(StringView::new("Reading fields…").dim(true).height(m::LABEL_ROW)),
                    );
                    fy += m::CONTROL_HEIGHT;
                }
                Line::Failed(why) => {
                    let why = olo_kit_base::words::of_said(why);
                    let connected = self.conn.is_some();
                    let (above, gap) = (ROW_MIDDLE - m::LABEL_ROW / 2.0, 4.0);
                    fy += above + m::LABEL_ROW + gap + olo_kit::widgets::paragraph_height(&why, fields_w) + gap + m::TIGHT + m::CONTROL_HEIGHT;
                    fields_col = fields_col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(gap))
                            .px(px(EDGE))
                            .pt(px(above))
                            .child(StringView::new("Couldn’t read this item’s fields").color(style::c(p.failure)).height(m::LABEL_ROW))
                            .child(StringView::new(why).dim(true).wrap(true))
                            .child(div().pt(px(m::TIGHT)).child(Button::new("Try Again").enabled(connected).on_click(cx.msg(Msg::VaultDetails(DetailsMsg::Retry))))),
                    );
                }
                Line::Older(said) => {
                    // (Its first line where a row's words would be.)
                    let above = ROW_MIDDLE - style::PLAIN_SIZE * style::LINE_HEIGHT / 2.0;
                    fy += above + olo_kit::widgets::paragraph_height(said, fields_w);
                    fields_col = fields_col.child(div().px(px(EDGE)).pt(px(above)).child(StringView::new(said.clone()).dim(true).wrap(true)));
                }
            }
        }
        let mut about_col = div().flex().flex_col().w(px(about_w + 2.0 * EDGE)).flex_shrink_0();
        let mut ay = if two { y } else { fy + m::SPACING };
        for row in &shown.about {
            let (element, h) = self.vault_detail_row(cx, row, about_w, about_label);
            spans.push((row.id.clone(), ay, ay + h));
            ay += h;
            about_col = about_col.child(element);
        }
        let body = if two {
            div().flex().flex_row().items_start().gap(px(GUTTER - 2.0 * EDGE)).w_full().child(fields_col).child(about_col)
        } else {
            div().flex().flex_col().gap(px(m::SPACING)).w_full().child(fields_col).child(about_col)
        };
        let content = div().flex().flex_col().w_full().px(px(m::BOX_INSET - EDGE)).py(px(m::BOX_INSET)).child(div().w_full().px(px(EDGE)).child(head)).child(div().h(px(m::SPACING))).child(body);
        let d = &mut self.vault_pane.details;
        if std::mem::take(&mut d.reveal_cursor)
            && let Some((_, top, bottom)) = spans.iter().find(|(id, ..)| Some(id) == d.cursor.as_ref())
        {
            // (A row at the top brings the item's title with it, and the lowest what is under it.)
            let lowest = spans.iter().fold(0.0, |low, (.., bottom)| f32::max(low, *bottom));
            let from = if *top <= y { 0.0 } else { *top };
            let to = if *bottom >= lowest { fy.max(ay) + m::BOX_INSET } else { *bottom };
            d.scroll.reveal_span(px(from), px(to));
        }
        let well = ScrollView::new(&d.scroll).background(p.document_background).focused(focused).child(content);
        div()
            .size_full()
            .track_focus(&d.focus)
            .tab_stop()
            .on_key_down(cx.listener(|this: &mut Self, e: &KeyDownEvent, cx| this.vault_details_key(e, cx)))
            .child(div().w_full().h(px(pane_h)).child(well))
            .into_element()
    }

    /// One row: its label, its value and, while it is pointed at or the keyboard's, its
    /// buttons at its right, `width` for all of them and [`EDGE`] more on both sides. Returns
    /// it and its height.
    fn vault_detail_row(&self, cx: &mut Cx<Self>, row: &Row, width: f32, label_w: f32) -> (Element, f32) {
        let d = &self.vault_pane.details;
        let focused = d.focus.is_focused(cx);
        let selected = d.cursor.as_deref() == Some(row.id.as_str());
        let hovered = d.hover.as_deref() == Some(row.id.as_str());
        let connected = self.conn.is_some();
        let secret_key = if let Kind::Secret { key } = &row.kind { Some(key.clone()) } else { None };
        let revealed = secret_key.as_ref().and_then(|key| d.revealed.get(key)).cloned();
        let busy = secret_key.as_ref().is_some_and(|key| d.reading(key));
        // (Said in the value's place, so not over one that shows.)
        let reading = busy && revealed.is_none();
        // Its buttons, while pointed at or chosen.
        let mut buttons: Vec<(&'static str, Act, bool)> = Vec::new();
        if hovered || selected {
            match &row.kind {
                Kind::Secret { .. } => {
                    buttons.push(if revealed.is_some() { ("Hide", Act::Hide, true) } else { ("Reveal", Act::Reveal, connected && !busy) });
                    buttons.push(("Copy", Act::Copy, connected && !busy));
                }
                Kind::File { .. } => buttons.push(("Save…", Act::Save, connected && self.vault_saving().is_none())),
                _ if row.copies() => buttons.push(("Copy", Act::Copy, true)),
                _ => {}
            }
        }
        // (Reveal and Hide take the same room, so the button stays under the pointer.)
        let button_w = |label: &'static str| {
            let wide = |label| olo_kit::widgets::button_width(label, true).max(BUTTON_W);
            if matches!(label, "Reveal" | "Hide") { wide("Reveal").max(wide("Hide")) } else { wide(label) }
        };
        let buttons_w: f32 = buttons.iter().map(|(label, ..)| button_w(label)).sum::<f32>() + m::TIGHT * buttons.len().saturating_sub(1) as f32;
        // (An attachment has no label: its name is at the row's left.)
        let value_x = if matches!(row.kind, Kind::File { .. }) { 0.0 } else { label_w + m::SPACING };
        let size_room = if matches!(row.kind, Kind::File { .. }) { SIZE_W } else { 0.0 };
        let room = (width - value_x - size_room - if buttons.is_empty() { 0.0 } else { buttons_w + m::TIGHT }).max(0.0);
        // A revealed secret, in lines of the monospaced face, the row grown to hold them.
        let cell = f32::from(style::text_width("0", style::MONO_SIZE, style::mono_font(FontWeight::NORMAL))).max(1.0);
        let per = (room / cell).floor().max(8.0) as usize;
        let lines = revealed.as_ref().map_or(1, |value| wrapped(value.as_str(), per).len());
        let height = if lines > 1 { lines as f32 * LINE + (m::CONTROL_HEIGHT - LINE) } else { m::CONTROL_HEIGHT };
        // An attachment's size, and the section it is in beside its name.
        let (size_text, section) = match &row.kind {
            Kind::File { size, section, .. } => (olo_kit_base::files::format_size(*size), section.clone()),
            _ => (String::new(), None),
        };
        let file_said: Option<SharedString> = matches!(row.kind, Kind::File { .. }).then(|| match &section {
            Some(section) => olo_kit::tr!("{}, {}", section, size_text).into(),
            None => size_text.clone().into(),
        });
        let website = matches!(row.kind, Kind::Website { .. });
        // (An address opens where it is drawn: the pointer's hand, its underline and a click
        // are for that room, not the row's.)
        let link_w = if website { f32::from(style::text_width(row.value.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).min(room) } else { 0.0 };
        let linked = d.link.as_deref() == Some(row.id.as_str());
        // (A second website's row draws no label, and is one to agents all the same.)
        // (An attachment's is its file's.)
        let name =
            if row.label.is_empty() && (website || file_said.is_some()) { Some(SharedString::from(row.named())) } else { (!row.label.is_empty()).then(|| SharedString::from(row.label.clone())) };
        let (label, value, middle, dim, tip) = (SharedString::from(style::one_line(&row.label).into_owned()), SharedString::from(row.value.clone()), row.middle, row.dim, row.tip.clone());
        let section = section.map(|s| SharedString::from(style::one_line(&s).into_owned()));
        let held = revealed.clone();
        let key = style::key((&row.label, &row.value, selected, hovered, focused, label_w.to_bits(), room.to_bits(), lines, d.secrets, revealed.is_some(), (&size_text, &section, reading, linked)));
        let face = canvas(move |g, b| {
            let p = theme::palette();
            let ground = if selected {
                style::selection_ground(&p, p.document_background, focused)
            } else if !hovered {
                p.document_background
            } else if p.mode == ThemeMode::Dark {
                olo_theme::mix(p.document_background, p.document_text, 0.07)
            } else {
                p.shade(p.document_background, 1.04)
            };
            if selected || hovered {
                style::fill_rect(g, style::snap(g, b), style::c(ground));
            }
            let ink = if selected { style::c(style::selection_text(&p, p.document_text, focused)) } else { style::c(p.document_text) };
            let quiet = if selected { ink } else { style::secondary_text(&p) };
            let first = b.top() + px(ROW_MIDDLE);
            let x = b.left() + px(EDGE);
            let mut drawn = (!label.is_empty()).then(|| style::label_fit(g, x, first, style::Align::Left, label.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), quiet, px(label_w)));
            let vx = x + px(value_x);
            let said: SharedString = match &held {
                // (A revealed secret: painted with nothing noted of it.)
                Some(value) => {
                    for (i, line) in wrapped(value.as_str(), per).into_iter().enumerate() {
                        paint_secret_line(g, vx, first + px(i as f32 * LINE), line, ink);
                    }
                    MASK.into()
                }
                None if reading => {
                    style::label_fit(
                        g,
                        vx + px(16.0),
                        first,
                        style::Align::Left,
                        olo_kit::words::tr("Reading…"),
                        style::PLAIN_SIZE,
                        style::ui_font(FontWeight::NORMAL),
                        quiet,
                        px((room - 16.0).max(0.0)),
                    );
                    MASK.into()
                }
                None if let Some(section) = &section => {
                    let font = style::ui_font(FontWeight::NORMAL);
                    let file = SharedString::from(style::one_line(&value).into_owned());
                    let wide = |text: &SharedString| f32::from(style::text_width(text.clone(), style::PLAIN_SIZE, font.clone())).ceil();
                    let (file_w, whole_w, both) = (wide(&file), wide(section), (room - SECTION_GAP).max(0.0));
                    let cut = file_w + whole_w > both;
                    // (Where they don't both fit, each has half the room, or what the other
                    // leaves of it.)
                    let section_w = if cut { whole_w.min((both / 2.0).floor().max(both - file_w)) } else { whole_w };
                    let shown = style::fit_middle(g, file.clone(), style::PLAIN_SIZE, &font, px(both - section_w));
                    let at = style::label(g, vx, first, style::Align::Left, shown, style::PLAIN_SIZE, font.clone(), ink);
                    let shown = style::fit(g, section.clone(), style::PLAIN_SIZE, &font, px(section_w));
                    let words = at.union(&style::label(g, at.right() + px(SECTION_GAP), first, style::Align::Left, shown, style::PLAIN_SIZE, font, quiet));
                    if cut {
                        g.note_cut(olo_kit::tr!("{}, {}", file, section).into(), words);
                    }
                    drawn = Some(words);
                    file_said.clone().unwrap_or_default()
                }
                None => {
                    let color = if dim {
                        quiet
                    } else if website && !selected {
                        style::link_ink(&p, ground)
                    } else {
                        ink
                    };
                    let font = style::ui_font(FontWeight::NORMAL);
                    // (A note's lines are one here: a line of text is laid out whole.)
                    let line = SharedString::from(style::one_line(&value).into_owned());
                    let at = if middle {
                        style::label_fit_middle(g, vx, first, style::Align::Left, line, style::PLAIN_SIZE, font, color, px(room))
                    } else {
                        style::label_fit(g, vx, first, style::Align::Left, line, style::PLAIN_SIZE, font, color, px(room))
                    };
                    if linked {
                        let base = style::snap_coord(g, first + px(style::PLAIN_SIZE * style::CAP_HEIGHT / 2.0 + 2.0));
                        style::fill_rect(g, Bounds { origin: point(at.left(), base), size: olo_kit::size(at.size.width, style::hairline(g)) }, color);
                    }
                    if let Some(tip) = &tip {
                        g.note_cut(SharedString::from(tip.clone()), at);
                    }
                    drawn = Some(drawn.map_or(at, |label| label.union(&at)));
                    file_said.clone().unwrap_or_else(|| value.clone())
                }
            };
            if !size_text.is_empty() {
                let right = b.right() - px(EDGE + if buttons_w > 0.0 { buttons_w + m::TIGHT } else { 0.0 });
                style::label(g, right, first, style::Align::Right, size_text.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), quiet);
            }
            // What agents read: a secret as bullets always.
            // (Its lines' own height: the row's reached to the next row's button.)
            let words = Bounds { origin: point(vx, first - px(LINE / 2.0)), size: olo_kit::size(px(room), px(lines as f32 * LINE)) };
            agent::record(
                g,
                agent::Node {
                    role: "Label",
                    name: name.clone(),
                    value: Some(said),
                    bounds: drawn.map_or(words, |drawn| drawn.union(&words)),
                    enabled: true,
                    clickable: true,
                    selected: Some(selected),
                    ..Default::default()
                },
            );
        })
        .paint_key(key)
        .absolute()
        .inset_0();
        let id = row.id.clone();
        let (hover_id, down_id, menu_id) = (id.clone(), id.clone(), id.clone());
        let double = match row.kind {
            Kind::File { .. } => Some(Act::Save),
            _ if row.copies() => Some(Act::Copy),
            _ => None,
        };
        let mut element = div()
            .id(SharedString::from(format!("vault-detail-{id}")))
            .relative()
            .w(px(width + 2.0 * EDGE))
            .h(px(height))
            .flex_shrink_0()
            .child(face)
            .on_hover(cx.listener(move |this: &mut Self, over: &bool, cx| {
                let d = &mut this.vault_pane.details;
                let here = d.hover.as_deref() == Some(hover_id.as_str());
                if *over && !here {
                    d.hover = Some(hover_id.clone());
                    cx.invalidate();
                } else if !*over && here {
                    d.hover = None;
                    cx.invalidate();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this: &mut Self, e: &MouseDownEvent, cx| {
                    this.vault_pane.details.cursor = Some(down_id.clone());
                    this.vault_pane.details.focus.focus(cx);
                    // (Not on its buttons, which do their own.)
                    let b = cx.listener_bounds();
                    if buttons_w > 0.0 && e.position.x >= b.right() - px(EDGE + buttons_w + m::TIGHT) {
                        cx.invalidate();
                        return;
                    }
                    if e.click_count == 2
                        && let Some(act) = double
                    {
                        this.vault_details_act(&down_id, act, cx);
                    }
                    cx.invalidate();
                }),
            )
            .on_mouse_down(MouseButton::Right, cx.listener(move |this: &mut Self, e: &MouseDownEvent, cx| this.vault_details_menu(&menu_id, e.position, cx)));
        if website {
            let (over_id, open_id) = (id.clone(), id.clone());
            element = element.child(
                div()
                    .id(SharedString::from(format!("vault-link-{id}")))
                    .absolute()
                    .left(px(EDGE + value_x))
                    .top(px(ROW_MIDDLE - LINE / 2.0))
                    .w(px(link_w))
                    .h(px(LINE))
                    .cursor(olo_kit::CursorStyle::PointingHand)
                    .on_hover(cx.listener(move |this: &mut Self, over: &bool, cx| {
                        let d = &mut this.vault_pane.details;
                        if *over {
                            d.link = Some(over_id.clone());
                        } else if d.link.as_deref() == Some(over_id.as_str()) {
                            d.link = None;
                        }
                        cx.invalidate();
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this: &mut Self, e: &MouseDownEvent, cx| {
                            if e.click_count == 1 {
                                this.vault_details_act(&open_id, Act::Open, cx);
                            }
                        }),
                    ),
            );
        }
        if let Some(of) = d.shown.as_ref().filter(|_| !buttons.is_empty()) {
            let mut row_buttons = div().absolute().right(px(EDGE)).top(px(ROW_MIDDLE - olo_kit::widgets::SMALL_BUTTON_HEIGHT / 2.0)).flex().flex_row().gap(px(m::TIGHT));
            for (label, act, enabled) in buttons {
                row_buttons = row_buttons.child(
                    Button::new(label)
                        .small()
                        .beside(style::PLAIN_SIZE)
                        .min_width(button_w(label))
                        .id(format!("vault-{}-{id}", label.trim_end_matches('…').to_lowercase()))
                        .enabled(enabled)
                        .on_click(cx.msg(Msg::VaultDetails(DetailsMsg::Act(of.clone(), id.clone(), act)))),
                );
            }
            element = element.child(row_buttons);
        }
        if reading {
            element = element.child(div().absolute().left(px(EDGE + value_x)).top(px(ROW_MIDDLE - 6.0)).child(olo_kit::widgets::turning_of(12.0)));
        }
        (element.into_element(), height)
    }
}

/// How long Passwords keeps a copied secret on the clipboard (Preferences ▸ Security), read
/// from the desktop's settings without unlocking anything; 90 seconds where they can't be read.
fn clear_after() -> u32 {
    olo_kit::settings::current().map_or(CLEAR_AFTER, |s| s.security.passwords.clear_seconds).max(1)
}

/// The answer of `conn`'s host, `host`, to `ask`, or why none came: a host that said nothing
/// in time is told of in the app's words for it, where the socket's are "Resource
/// temporarily unavailable (os error 11)".
pub(crate) fn reply_of(conn: &ArmadaConn, host: &crate::HostName, ask: Request) -> Result<olo_armada_proto::RpcReply, String> {
    conn.call_reply(ask).map_err(|why| if crate::transport::unanswered(&why) { host.trouble(&why) } else { why })
}

/// What `conn`'s host answered `ask` with, or why it didn't do it ([`reply_of`]).
pub(crate) fn answer_of(conn: &ArmadaConn, host: &crate::HostName, ask: Request) -> Result<ResponseData, String> {
    let reply = reply_of(conn, host, ask)?;
    if !reply.ok {
        return Err(reply.error.unwrap_or_else(|| olo_kit::en!("daemon error").into()));
    }
    Ok(reply.data.unwrap_or(ResponseData::Ok))
}

/// Attachment `file` (its ID) of `item` in `tree`, read part by part and saved in `folder` under its
/// name (the next free one where a file has it), readable by the person alone: none when
/// stopped, and a failure as its reason alone.
fn save_attachment(
    (conn, host): (&ArmadaConn, &crate::HostName),
    (tree, item, file): (&str, &str, &str),
    name: &str,
    size: u64,
    destination: (&std::path::Path, &mut Option<PathBuf>),
    stop: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<Option<PathBuf>, String> {
    use olo_armada_proto::{BadPart, VaultFileReceiver};
    use olo_kit_base::files::format_size;
    use sha2::Digest as _;
    let wrong = || olo_kit::words::tr("the host answered something else").to_owned();
    let mut got = VaultFileReceiver::new(tree, item, VaultFileRef::Id(file.to_owned()), Some(size));
    while let Some(ask) = got.asks() {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let ResponseData::VaultFile(part) = answer_of(conn, host, ask)? else { return Err(wrong()) };
        got.take(part).map_err(|why| match why {
            BadPart::Short => olo_kit::tr!("the host stopped sending it ({} of {})", format_size(got.got()), format_size(size)),
            BadPart::Wrong => wrong(),
        })?;
        progress(got.got());
    }
    let data = got.whole();
    let digest: String = sha2::Sha256::digest(&data[..]).iter().map(|b| format!("{b:02x}")).collect();
    match crate::saving::write_private(name, size, &digest, &mut &data[..], destination, stop, &mut |_| {}) {
        Ok(path) => Ok(Some(path)),
        Err(why) if why.is_empty() => Ok(None),
        Err(why) => Err(why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::test_host::{ask, comes_to_show, drawn_sized, serve};
    use olo_kit::WindowHandle;
    use olo_kit_base::commands::UiNode;
    use std::sync::mpsc::Receiver;

    /// What the host keeps under each item's Password.
    const SECRET: &str = "correct-horse-battery-staple";

    fn summary(id: &str, title: &str) -> serde_json::Value {
        serde_json::json!({ "item_id": id, "tree_id": "t", "title": title, "category": "LOGIN", "username": "sam", "field_keys": ["username", "password"], "created_by": "sam", "created_at": 0, "updated_at": 0 })
    }

    fn outline(id: &str, title: &str) -> VaultItemOutline {
        serde_json::from_value(serde_json::json!({
            "item": summary(id, title),
            "fields": [
                { "key": "username", "label": "username", "secret": false, "empty": false, "value": "sam" },
                { "key": "password", "label": "Password", "secret": true, "empty": false },
                { "key": "pin", "label": "PIN", "secret": true, "empty": false }
            ],
            "files": []
        }))
        .unwrap()
    }

    /// An item with a note of two lines, two attachments of one name and size, each in a
    /// section of its own, and one in none.
    fn filed_outline(id: &str) -> VaultItemOutline {
        serde_json::from_value(serde_json::json!({
            "item": { "item_id": id, "tree_id": "t", "title": "Certificates", "category": "LOGIN", "field_keys": ["notes"], "created_by": "sam", "created_at": 0, "updated_at": 0 },
            "fields": [{ "key": "notes", "label": "notesPlain", "secret": false, "empty": false, "kind": "notes", "value": NOTE }],
            "files": [
                { "id": "vf-1", "name": "cert.der", "size": 7, "section": "ai" },
                { "id": "vf-2", "name": "cert.der", "size": 7, "section": "web" },
                { "id": "vf-3", "name": "notes.txt", "size": 3 }
            ]
        }))
        .unwrap()
    }

    const NOTE: &str = "Renew in May.\nAsk Dana first.";

    /// A login as an import keeps it: 1Password's own labels, two websites, an empty note and
    /// no attachment.
    fn imported_outline(id: &str) -> VaultItemOutline {
        serde_json::from_value(serde_json::json!({
            "item": { "item_id": id, "tree_id": "t", "title": "Stripe", "category": "LOGIN", "username": "sam", "url": "https://dashboard.stripe.example.com", "field_keys": ["username", "password"], "created_by": "sam", "created_at": 0, "updated_at": 0 },
            "fields": [
                { "key": "username", "label": "username", "secret": false, "empty": false, "value": "sam" },
                { "key": "password", "label": "password", "secret": true, "empty": false },
                { "key": "notes", "label": "notesPlain", "secret": false, "empty": true, "kind": "notes" },
                { "key": "client_id", "label": "client id", "secret": false, "empty": false, "value": "ca_1" },
                { "key": "website", "label": "website", "secret": false, "empty": false, "kind": "website", "value": "https://dashboard.stripe.example.com" },
                { "key": "website_2", "label": "website", "secret": false, "empty": false, "kind": "website", "value": "https://status.stripe.example.com" }
            ],
            "files": []
        }))
        .unwrap()
    }

    const TITLES: [(&str, &str); 4] = [("v1", "Alpha"), ("v2", "Beta"), ("v3", "Gamma"), ("v4", "Delta")];

    /// A key made for this test, and its fingerprint as `ssh-keygen -l` says it.
    const PUBLIC: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKHxRNw21PEkIfwc9z8YjX8vBgCaaikYSGNyC9vt1VjR";
    const FINGERPRINT: &str = "SHA256:0OwiiVXK2fQPdfy1XIc+tSsmqOxyh3ktv4296WDof94";

    /// An SSH key as an import keeps it: its public key and type are secrets, and the daemon
    /// gives the public key in the private key's place.
    fn ssh_outline(id: &str) -> VaultItemOutline {
        serde_json::from_value(serde_json::json!({
            "item": { "item_id": id, "tree_id": "t", "title": "Zeta deploy key", "category": "SSH_KEY", "field_keys": ["private_key", "public_key", "key_type"], "created_by": "sam", "created_at": 0, "updated_at": 0 },
            "fields": [
                { "key": "private_key_public", "label": "private key (public)", "secret": false, "empty": false, "kind": "sshkey", "value": PUBLIC, "public_key_of": "private_key" },
                { "key": "public_key", "label": "public key", "secret": true, "empty": false, "kind": "string" },
                { "key": "key_type", "label": "key type", "secret": true, "empty": false, "kind": "string" }
            ],
            "files": []
        }))
        .unwrap()
    }

    /// The host at `sock`, as this window reaches one.
    fn conn_to(sock: PathBuf) -> Arc<ArmadaConn> {
        conn_waiting(sock, crate::transport::ANSWER_WAIT)
    }

    fn conn_waiting(sock: PathBuf, wait: std::time::Duration) -> Arc<ArmadaConn> {
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait })
    }

    /// Armada's window on the Vault tab of a host that gives each item's outline and its
    /// password, and what the host is asked.
    fn vault_window(dir: &crate::test_dir::TestDir, saved: Option<crate::SavedWindowState>) -> (WindowHandle<ArmadaApp>, Receiver<Request>) {
        let sock = dir.join(format!("d{}.sock", saved.is_some() as u8));
        let asked = serve(&sock, |req| match req {
            Request::VaultOutline { item_id, .. } if item_id == "ssh" => Ok(ResponseData::VaultOutline(ssh_outline(item_id))),
            Request::VaultOutline { item_id, .. } if item_id == "filed" => Ok(ResponseData::VaultOutline(filed_outline(item_id))),
            Request::VaultOutline { item_id, .. } if item_id == "imported" => Ok(ResponseData::VaultOutline(imported_outline(item_id))),
            Request::VaultOutline { item_id, .. } if item_id == "local" => {
                let mut item = imported_outline(item_id);
                for field in &mut item.fields {
                    match field.key.as_str() {
                        "password" => field.label = "Password".into(),
                        "notes" => field.label = "Notes".into(),
                        "client_id" => field.label = "Password".into(),
                        _ => {}
                    }
                }
                Ok(ResponseData::VaultOutline(item))
            }
            // (As a daemon from before outlines refuses one.)
            Request::VaultOutline { item_id, .. } if item_id == "older" => Err(("invalid_json".into(), "unknown variant `vault_outline`".into())),
            Request::VaultOutline { item_id, .. } => {
                let title = TITLES.iter().find(|(id, _)| id == item_id).map_or("", |(_, title)| title);
                Ok(ResponseData::VaultOutline(outline(item_id, title)))
            }
            Request::VaultRead { item_id, field: Some(field), .. } if field == "password" => {
                Ok(ResponseData::VaultSecret(olo_armada_proto::VaultSecretValue { item_id: item_id.clone(), title: String::new(), field: field.clone(), value: SECRET.into() }))
            }
            // (A host that mixes its answers up: Alpha's PIN is answered with its Password,
            // and Beta's with another item's PIN.)
            Request::VaultRead { item_id, field: Some(field), .. } if field == "pin" => {
                let (item_id, field) = if item_id == "v1" { ("v1", "password") } else { ("v1", "pin") };
                Ok(ResponseData::VaultSecret(olo_armada_proto::VaultSecretValue { item_id: item_id.into(), title: String::new(), field: field.into(), value: SECRET.into() }))
            }
            _ => Err(("not_here".into(), "not in this test".into())),
        });
        let conn = conn_to(sock);
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(saved, config, cx));
        let items: Vec<_> = TITLES.iter().map(|(id, title)| summary(id, title)).collect();
        let vault: VaultSnapshot = serde_json::from_value(serde_json::json!({ "tree_id": "t", "owner_handle": "", "supports_key_use": true, "items": items })).unwrap();
        ask(&window, move |app, cx| {
            app.connecting = false;
            app.conn = Some(conn);
            app.active_tree = Some("t".into());
            app.vault = vault;
            app.vault_changed();
            app.tab = MainTab::Vault;
            cx.invalidate();
        });
        (window, asked)
    }

    /// The table's row `row` selected alone, as a click selects it.
    fn pick(app: &mut ArmadaApp, row: usize, cx: &mut Cx<ArmadaApp>) {
        app.vault_pane.items.state_mut().selected = [row].into();
        app.message(Msg::VaultPicked, cx);
    }

    /// The selected item's Password revealed, as its Reveal button reveals it, once its
    /// fields have come.
    fn reveal(window: &WindowHandle<ArmadaApp>) {
        assert!(comes_to_show(window, "Password"), "the item's fields didn't come");
        ask(window, |app, cx| act(app, "f:password", Act::Reveal, cx));
        assert!(comes_to_show(window, "Hide"), "the Password wasn't revealed");
    }

    /// `item` alone in the Vault, and selected.
    fn alone(window: &WindowHandle<ArmadaApp>, item: VaultItemSummary) {
        ask(window, |app, cx| {
            app.vault.items = vec![item];
            app.vault_changed();
            pick(app, 0, cx);
        });
    }

    /// What the person does to a row of the pane.
    fn act(app: &mut ArmadaApp, row: &str, act: Act, cx: &mut Cx<ArmadaApp>) {
        let of = app.vault_details_stamp().expect("an item selected");
        app.message(Msg::VaultDetails(DetailsMsg::Act(of, row.into(), act)), cx);
    }

    /// The host's answer to the secret read last asked for when `reads` were.
    fn answered(app: &mut ArmadaApp, reads: u64, key: &str, purpose: Purpose, value: &str, cx: &mut Cx<ArmadaApp>) {
        app.message(Msg::VaultDetails(DetailsMsg::Secret(reads, key.into(), purpose, Ok((SecretText::new(value.into()), 90)))), cx);
    }

    /// What the program's clipboard has. (All of its tests': for one in a process of its own.)
    fn clipboard() -> String {
        let (tx, rx) = std::sync::mpsc::channel();
        olo_kit::clipboard::paste_item(move |item| {
            let _ = tx.send(item.and_then(|i| i.text()).unwrap_or_default());
        });
        rx.recv_timeout(crate::projects::test_host::WAIT).expect("the clipboard answers")
    }

    fn holds_secret(nodes: &[UiNode]) -> bool {
        nodes.iter().any(|n| serde_json::to_string(n).unwrap_or_default().contains(SECRET))
    }

    /// A secret is read from the host only when the person asks for it, and agents reading
    /// the window never read it, revealed or not. (Fault: the pane read every secret to show
    /// it, or a revealed value went into the window's tree, where an agent on the screen
    /// reads it.)
    #[test]
    fn a_secret_is_read_only_when_asked_and_agents_never_read_it() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-asked");
        let (window, asked) = vault_window(&dir, None);
        ask(&window, |app, cx| pick(app, 0, cx));
        assert!(comes_to_show(&window, "Password"), "the item's fields didn't come");
        let reads = |asked: &Receiver<Request>| asked.try_iter().filter(|r| matches!(r, Request::VaultRead { .. })).count();
        assert_eq!(reads(&asked), 0, "a secret was read before anyone asked");
        assert!(olo_kit::lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("Password") && n.value.as_deref() == Some(MASK)), "the Password row doesn't read as bullets");

        reveal(&window);
        assert_eq!(reads(&asked), 1, "Reveal read the secret other than once");
        let nodes = olo_kit::lint::nodes(&window);
        assert!(!holds_secret(&nodes), "the revealed secret is in the window's tree");
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Password") && n.value.as_deref() == Some(MASK)), "the revealed Password doesn't read as bullets");
        window.close();
    }

    /// A secret the host gives under another field's name, or another item's, is neither
    /// shown nor copied. (Fault: the answer's own item and field were thrown away, and
    /// whatever value came was shown as the field asked for.)
    #[test]
    fn a_secret_is_taken_only_from_the_answer_to_what_was_asked() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-mixed");
        let (window, _asked) = vault_window(&dir, None);
        for (row, what) in [(0, Act::Reveal), (1, Act::Reveal), (0, Act::Copy)] {
            ask(&window, move |app, cx| {
                app.toast = None;
                pick(app, row, cx);
            });
            assert!(comes_to_show(&window, "PIN"), "the item's fields didn't come");
            ask(&window, move |app, cx| act(app, "f:pin", what, cx));
            olo_kit::lint::until_drawn(&window, "the read to end", |app, _| app.vault_pane.details.reading.is_empty());
            let (held, said) = ask(&window, |app, _| (app.vault_pane.details.revealed.len(), app.toast.clone()));
            assert_eq!(held, 0, "row {row}: another's secret is shown as its PIN");
            assert!(said.as_ref().is_some_and(|(_, failed)| *failed), "row {row}: the status line says {said:?}");
        }
        window.close();
    }

    /// Hide, chosen in a menu left open while the item was updated (which hides the secret
    /// itself), hides and reads nothing. (Fault: Hide was sent as the same word as Reveal,
    /// so it read the secret from the host and showed it.)
    #[test]
    fn hide_in_a_menu_left_open_never_reads_the_secret_again() {
        use olo_kit::MenuItem;
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-menu");
        let (window, asked) = vault_window(&dir, None);
        ask(&window, |app, cx| pick(app, 0, cx));
        reveal(&window);
        ask(&window, |app, cx| app.vault_details_menu("f:password", olo_kit::point(px(300.0), px(500.0)), cx));
        let menu = ask(&window, |_, cx| olo_kit::menu::shown(cx)).expect("the row's menu");
        let hide = menu.items.iter().find_map(|i| if let MenuItem::Action(a) = i { (a.label.as_ref() == "Hide").then(|| a.command.clone()) } else { None }).expect("no Hide in the menu");
        ask(&window, |app, cx| {
            app.vault.items[0].updated_at += 1;
            cx.invalidate();
        });
        olo_kit::lint::until_drawn(&window, "the updated item's fields", |app, _| matches!(app.vault_pane.details.outline, Outline::Ready(_)) && app.vault_pane.details.revealed.is_empty());
        asked.try_iter().for_each(drop);
        assert!(olo_kit::lint::drawn(&window, move |cx| olo_kit::menu::choose_shown(cx, &hide)), "Hide can't be chosen");
        ask(&window, |_, _| ());
        let reading = ask(&window, |app, _| (app.vault_pane.details.reading.len(), app.vault_pane.details.revealed.len()));
        assert_eq!(reading, (0, 0), "Hide reads the secret");
        assert!(!asked.try_iter().any(|r| matches!(r, Request::VaultRead { .. })), "Hide asked the host for the secret");
        window.close();
    }

    /// A choice made in a row's menu that comes once the person has left the pane, for
    /// another tab, with Hide Details, or for the agents' list where that covers it, does
    /// nothing, though the same item is still selected and the window hasn't drawn since.
    /// (Fault: it read the secret from the host and copied it over what the person had copied
    /// since, with nothing on screen to say so.)
    #[test]
    fn a_choice_in_a_menu_does_nothing_once_the_pane_is_out_of_sight() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-left");
        let (window, asked) = vault_window(&dir, None);
        ask(&window, |app, cx| pick(app, 0, cx));
        let mut wrong = Vec::new();
        for left in ["another tab", "Hide Details", "Show Agents"] {
            if left == "Show Agents" {
                drawn_sized(&window, 420.0, 680.0, |ns| ns.iter().any(|n| n.name.as_deref() == Some("Password")));
            }
            assert!(comes_to_show(&window, "Password"), "the item's fields didn't come");
            let leave = move |app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>| match left {
                "another tab" => app.message(Msg::SelectTab(if app.tab == MainTab::Vault { MainTab::Activity } else { MainTab::Vault }.index()), cx),
                "Hide Details" => assert!(app.command("preview", cx)),
                _ if app.side_pane.showing() => app.side_pane.show_rest(),
                _ => {
                    assert!(app.side_pane.alone(), "the agents' list doesn't cover the page");
                    app.message(Msg::ShowSidebar, cx);
                }
            };
            asked.try_iter().for_each(drop);
            wrong.extend(ask(&window, move |app, cx| {
                let of = app.vault_details_stamp().expect("an item selected");
                leave(app, cx);
                let mut wrong = Vec::new();
                for (what, row, act) in [("Reveal", "f:password", Act::Reveal), ("Copy", "f:password", Act::Copy), ("Copy", "f:username", Act::Copy), ("Copy Reference", "f:username", Act::Reference)]
                {
                    app.toast = None;
                    app.message(Msg::VaultDetails(DetailsMsg::Act(of.clone(), row.into(), act)), cx);
                    let (reading, said) = (app.vault_pane.details.reading.drain().count(), app.toast.take());
                    if reading != 0 || said.is_some() {
                        wrong.push(format!("{left}, {what} of {row}: {reading} secrets asked for, and the status line says {said:?}"));
                    }
                }
                wrong
            }));
            ask(&window, |_, _| ());
            if asked.try_iter().any(|r| matches!(r, Request::VaultRead { .. })) {
                wrong.push(format!("{left}: the host was asked for the secret"));
            }
            ask(&window, leave);
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        window.close();
    }

    /// An imported SSH key's public key, fingerprint and type are shown, and choosing the
    /// public key's row chooses it alone. (Fault: the import keeps them as secrets, and their
    /// rows were blank, though the daemon says the public key; and the title beside the
    /// item's kind was cut to "…" whatever its room.)
    #[test]
    fn an_imported_ssh_key_shows_its_public_key_under_its_whole_title() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-ssh");
        let (window, _asked) = vault_window(&dir, None);
        alone(&window, ssh_outline("ssh").item);
        assert!(comes_to_show(&window, "Private Key"), "the key's fields didn't come");
        ask(&window, |app, cx| {
            app.vault_pane.details.cursor = Some("f:private_key_public".into());
            cx.invalidate();
        });
        let nodes = olo_kit::lint::nodes(&window);
        let row = |name: &str| nodes.iter().find(|n| n.role == "Label" && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no {name} row"));
        assert_eq!(row("Public Key").value.as_deref(), Some(PUBLIC));
        assert_eq!(row("Fingerprint").value.as_deref(), Some(FINGERPRINT));
        assert_eq!(row("Key Type").value.as_deref(), Some("ssh-ed25519"));
        assert_eq!((row("Public Key").selected, row("Private Key").selected), (Some(true), Some(false)));
        let title = f32::from(style::text_width("Zeta deploy key", style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD)));
        assert!(row("Zeta deploy key").width >= title.floor(), "the title is cut: {} of {title} points", row("Zeta deploy key").width);
        window.close();
    }

    /// An SSH key kept in a section has each of its rows once, its private key at the top
    /// with the public key, and a section left with nothing isn't named. (Fault: the private
    /// key was at the top and in its section, two rows that were one to the keyboard and to
    /// agents, so Down never got past the first.)
    #[test]
    fn an_ssh_key_kept_in_a_section_is_shown_once() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-ssh-section");
        let (window, _asked) = vault_window(&dir, None);
        for (rest, headings) in [(Some("Keys"), &["Keys"][..]), (Some("Old"), &["Old"]), (None, &[])] {
            let mut outline = ssh_outline("ssh");
            outline.fields[0].section = Some("Keys".into());
            for field in &mut outline.fields[1..] {
                field.section = rest.map(str::to_owned);
            }
            let shown = ask(&window, move |app, cx| {
                app.vault.items = vec![outline.item.clone()];
                app.vault_changed();
                pick(app, 0, cx);
                app.vault_details_show(true, cx);
                app.vault_pane.details.outline = Outline::Ready(Box::new(outline));
                let shown = app.vault_details_shown().expect("the item's rows");
                let headings: Vec<String> = shown.fields.iter().filter_map(|l| if let Line::Heading(text) = l { Some(text.clone()) } else { None }).collect();
                (shown.rows().map(|r| r.id.clone()).collect::<Vec<_>>(), shown.rows().filter(|r| matches!(r.kind, Kind::PrivateKey { .. })).count(), headings)
            });
            let each: HashSet<_> = shown.0.iter().collect();
            assert_eq!((each.len(), shown.1), (shown.0.len(), 1), "the rest in {rest:?}: {:?}", shown.0);
            assert_eq!(shown.2, headings, "the rest in {rest:?}: the sections named");
        }
        window.close();
    }

    /// The reference to an SSH key gives the field its public key is read by, the one the pane
    /// shows, as the host names it, and lists the item's fields where it has none. So does its
    /// Private Key row's, for the public key made from that private key; and neither says that
    /// agents sign with a key the host makes no public key from. Of an item whose outline isn't
    /// here (the pane is hidden, or several are selected) neither is known, and nothing is said
    /// of them, but for a host too old to give one. (Faults: a key item whose private key is
    /// empty was given with `--field private_key_public`, which no field is; the row named a
    /// field with nothing in it; an item whose own `public_key` is shown was given with
    /// another, or none; and with the pane hidden, each was given as a key agents sign with.)
    #[test]
    fn an_ssh_keys_reference_names_the_public_key_the_host_has() {
        // (A process of its own: the clipboard is the whole program's.)
        if crate::pins::pin_files::tests::in_a_home_of_its_own("vault_details::tests::an_ssh_keys_reference_names_the_public_key_the_host_has").is_none() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-ssh-reference");
        let (window, _asked) = vault_window(&dir, None);
        let public = |key: &str| serde_json::json!({ "key": key, "label": "private key (public)", "secret": false, "empty": false, "kind": "sshkey", "value": PUBLIC, "public_key_of": "private_key" });
        let secret = |key: &str, empty: bool| serde_json::json!({ "key": key, "label": key, "secret": true, "empty": empty });
        let none = || serde_json::json!({ "key": "private_key_public", "label": "private key (public)", "secret": false, "empty": true, "kind": "sshkey", "public_key_of": "private_key" });
        let own = || serde_json::json!({ "key": "public_key", "label": "public key", "secret": false, "empty": false, "value": "ssh-ed25519 AAAAown" });
        const MADE: &str = "--field private_key_public";
        const OWN: &str = "--field public_key";
        // Each item's fields, how the item's reference ends and whether it says agents sign with
        // the key, and how its Public Key and its Private Key rows' end, where it has them.
        let cases = [
            ("a key alone", vec!["private_key"], vec![public("private_key_public")], (MADE, true), Some(MADE), Some((MADE, true))),
            ("a key no public key is made from", vec!["private_key"], vec![none()], ("--outline", false), None, Some(("--outline", false))),
            ("a public key of its own", vec!["private_key", "public_key"], vec![public("private_key_public"), own()], (OWN, true), Some(OWN), Some((MADE, true))),
            ("only a public key of its own", vec!["private_key", "public_key"], vec![none(), own()], (OWN, false), Some(OWN), Some(("--outline", false))),
            (
                "a field with the public key's name",
                vec!["private_key", "private_key_public"],
                vec![public("private_key_public_2"), secret("private_key_public", false)],
                ("--field private_key_public_2", true),
                Some("--field private_key_public_2"),
                Some(("--field private_key_public_2", true)),
            ),
            ("no private key in it", vec!["private_key"], vec![secret("private_key", true)], ("--outline", false), None, None),
            (
                "none, and a field with a public key's name",
                vec!["private_key", "private_key_public"],
                vec![secret("private_key", true), secret("private_key_public", false)],
                ("--outline", false),
                None,
                None,
            ),
        ];
        let mut wrong = Vec::new();
        for (what, keys, fields, item, public_row, private_row) in cases {
            let mut outline = ssh_outline("ssh");
            outline.item.share = olo_armada_proto::VaultShare::On;
            outline.item.key_use = Some(VaultKeyUse::Ssh);
            outline.item.field_keys = keys.into_iter().map(str::to_owned).collect();
            outline.fields = fields.into_iter().map(|f| serde_json::from_value(f).unwrap()).collect();
            // What Copy Reference copies of the item, or of the row that `is` one: none where
            // the pane has no such row.
            let copied = |is: Option<fn(&Row) -> bool>| {
                let outline = outline.clone();
                let done = ask(&window, move |app, cx| {
                    app.vault.items = vec![outline.item.clone()];
                    app.vault_changed();
                    pick(app, 0, cx);
                    app.vault_details_show(true, cx);
                    app.vault_pane.details.outline = Outline::Ready(Box::new(outline));
                    let Some(is) = is else {
                        app.message(Msg::VaultReference, cx);
                        return true;
                    };
                    let row = app.vault_details_shown().and_then(|shown| shown.rows().find(|row| is(row)).map(|row| row.id.clone()));
                    row.map(|row| act(app, &row, Act::Reference, cx)).is_some()
                });
                done.then(clipboard)
            };
            let mut check = |which: &str, line: Option<String>, want: Option<(&str, bool)>| {
                let right = match (&line, want) {
                    (Some(line), Some((ends, signs))) => line.ends_with(&format!(" ssh {ends}")) && line.contains("Agents sign through SSH with it.") == signs,
                    (line, want) => line.is_none() && want.is_none(),
                };
                if !right {
                    wrong.push(format!("{what}, {which}: {line:?}"));
                }
            };
            check("the item", copied(None), Some(item));
            check("Public Key", copied(Some(|row| row.english == Some("Public Key"))), public_row.map(|ends| (ends, false)));
            check("Private Key", copied(Some(|row| matches!(row.kind, Kind::PrivateKey { .. }))), private_row);
        }
        for (what, outlines, want) in [("a host that gives outlines", true, ("--outline", false)), ("an older host", false, (MADE, false))] {
            for selected in 1..=2 {
                let items: Vec<_> = ["ssh", "ssh-2"]
                    .map(|id| VaultItemSummary { item_id: id.into(), share: olo_armada_proto::VaultShare::On, field_keys: vec!["private_key".into()], ..ssh_outline("ssh").item })
                    .into();
                ask(&window, move |app, cx| {
                    app.vault.keeps_sections = outlines;
                    app.vault.items = items;
                    app.vault_changed();
                    app.vault_pane.items.state_mut().selected = (0..selected).collect();
                    app.message(Msg::VaultPicked, cx);
                    app.vault_details_show(false, cx);
                    // The host's order can differ from the selection order.
                    app.vault.items.reverse();
                    app.message(Msg::VaultReference, cx);
                });
                let copied = clipboard();
                let right = |(line, id): (&str, &str)| line.ends_with(&format!(" {id} {}", want.0)) && line.contains("Agents sign through SSH with it.") == want.1;
                if copied.lines().count() != selected || !copied.lines().zip(["ssh", "ssh-2"]).all(right) {
                    wrong.push(format!("{what}, no outline here, {selected} selected: {copied}"));
                }
            }
        }
        // An outline that is here, of the first item as it was: another is selected with it, the
        // item changes, or the pane is put away, and the reference is asked for before the window
        // draws again. It is the one that is copied once it has.
        type Change = fn(&mut ArmadaApp, &mut Cx<ArmadaApp>);
        let changes: [(&str, Change); 3] = [
            ("another selected with it", |app, cx| {
                app.vault_pane.items.state_mut().selected = (0..2).collect();
                app.message(Msg::VaultPicked, cx);
            }),
            ("changed since", |app, _| app.vault.items[0].updated_at += 1),
            ("the pane put away", |app, _| app.vault_pane.details.split.toggle()),
        ];
        for (what, change) in changes {
            let items: Vec<_> = ["ssh", "ssh-2"].map(|id| VaultItemSummary { item_id: id.into(), share: olo_armada_proto::VaultShare::On, ..ssh_outline("ssh").item }).into();
            ask(&window, move |app, cx| {
                app.vault.keeps_sections = true;
                app.vault.items = items;
                app.vault_changed();
                pick(app, 0, cx);
                app.vault_details_show(true, cx);
                app.vault_pane.details.outline = Outline::Ready(Box::new(VaultItemOutline { item: app.vault.items[0].clone(), ..ssh_outline("ssh") }));
                app.message(Msg::VaultReference, cx);
            });
            assert!(clipboard().ends_with(MADE), "{what}, before that: its outline isn't used");
            let selected = ask(&window, move |app, cx| {
                change(app, cx);
                app.message(Msg::VaultReference, cx);
                app.selected_vault_items.len()
            });
            let copied = clipboard();
            if copied.lines().count() != selected || !copied.lines().all(|line| line.ends_with(" --outline") && !line.contains("Agents sign")) {
                wrong.push(format!("{what}, before the window draws: {copied}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        window.close();
    }

    /// The private key's row, and the reference copied from it, say that agents sign in with
    /// the key only where they can: not while its Key Use is Disabled, nor while it isn't
    /// shared, a share whose time has ended among them. (Fault: they said so of every key, so
    /// a person took a key no agent could use for one in use.)
    #[test]
    fn a_private_key_says_agents_sign_in_with_it_only_where_they_can() {
        use olo_armada_proto::VaultShare;
        const USED: &str = "Not shown. Agents sign in through SSH with it.";
        const UNSHARED: &str = "Not shown. Agents can sign in through SSH with it once it is shared.";
        const DISABLED: &str = "Not shown. Nothing uses it while Key Use is Disabled.";
        const MISSING: &str = "Not shown. Agents can’t sign in through SSH with it.";
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-key-use");
        let (window, _asked) = vault_window(&dir, None);
        let mut wrong = Vec::new();
        for (share, key_use, said) in [
            (VaultShare::On, Some(VaultKeyUse::Ssh), USED),
            (VaultShare::Until(i64::MAX), Some(VaultKeyUse::Ssh), USED),
            (VaultShare::Off, Some(VaultKeyUse::Ssh), UNSHARED),
            (VaultShare::Until(1), Some(VaultKeyUse::Ssh), UNSHARED),
            (VaultShare::On, Some(VaultKeyUse::Inactive), DISABLED),
            (VaultShare::Off, Some(VaultKeyUse::Inactive), DISABLED),
            (VaultShare::On, None, MISSING),
            (VaultShare::Off, None, MISSING),
        ] {
            alone(&window, VaultItemSummary { share, key_use, ..ssh_outline("ssh").item });
            assert!(comes_to_show(&window, "Private Key"), "the key's fields didn't come");
            let row = olo_kit::lint::nodes(&window).into_iter().find(|n| n.name.as_deref() == Some("Private Key")).and_then(|n| n.value).unwrap_or_default();
            let reference = ask(&window, |app, _| app.vault_item_reference(&app.vault.items[0].clone()));
            if row != said {
                wrong.push(format!("{share:?}, {key_use:?}: the row says {row:?}"));
            }
            if reference.contains("Agents sign through SSH with it.") != (said == USED) || reference.contains("not shared with agents") != !share.allows(i64::MAX - 1) {
                wrong.push(format!("{share:?}, {key_use:?}: the reference says {reference:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        window.close();
    }

    /// The URL and its underline use the same ink. Measure that ink
    /// against the band the pointer actually lit behind this row.
    #[test]
    fn a_website_in_the_vault_stays_readable_under_the_pointer() {
        use olo_kit::{lint, review};
        let test = std::thread::current();
        for (look, mode) in [("classic", "light"), ("classic", "dark"), ("night-owl", "dark"), ("cobalt2", "dark")] {
            if lint::own_program_with(test.name().unwrap(), |child| {
                child.env("OLO_LANGUAGE", "en").env("OLO_LOOK", look).env("OLO_THEME", mode);
            })
            .is_none()
            {
                let _lint = lint::Lint::new();
                let dir = crate::test_dir::TestDir::new("vault-website");
                let (window, _asked) = vault_window(&dir, None);
                alone(&window, imported_outline("imported").item);
                drawn_sized(&window, 700.0, 1000.0, |nodes| nodes.iter().any(|n| n.value.as_deref() == Some("https://status.stripe.example.com")));
                let at = lint::drawn(&window, |cx| {
                    let url = review::drawn_text(cx).into_iter().find(|t| t.label.starts_with("https://status")).expect("the website is visible");
                    olo_kit::point(px(url.left + 6.), px(url.middle))
                });
                ask(&window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(lint::DRAWN_GUARD).unwrap();
                let fills = lint::drawn(&window, review::drawn_fills);
                window.close();
                let at = olo_kit_base::layout_review::pos2(f32::from(at.x), f32::from(at.y));
                let ink = fills
                    .iter()
                    .find(|f| f.rect.left() <= at.x && at.x <= f.rect.right() && f.rect.width() > 60. && f.rect.height() <= 1. && (f.rect.top() - at.y).abs() < LINE / 2.)
                    .expect("underlined URL");
                let paper = fills.iter().find(|f| f.rect.contains(at) && (f.rect.height() - m::CONTROL_HEIGHT).abs() < 1.).expect("highlighted row");
                let rgba = |[h, s, l, a]: [f32; 4]| {
                    let c = olo_interface::Rgba::from(olo_interface::Hsla { h, s, l, a });
                    [c.r, c.g, c.b, c.a].map(|n| (n * 255.).round() as u8)
                };
                let ratio = olo_theme::contrast(rgba(ink.color), rgba(paper.color));
                assert!(ratio >= 4.5, "website contrast {ratio:.2}");
                return;
            }
        }
    }

    #[test]
    fn german_vault_rows_translate_standard_fields_and_keep_custom_names() {
        crate::test_language::in_language("de", || {
            let _lint = olo_kit::lint::Lint::new();
            let dir = crate::test_dir::TestDir::new("vault-words");
            let (window, _asked) = vault_window(&dir, None);
            for id in ["local", "imported"] {
                alone(&window, imported_outline(id).item);
                let custom = if id == "local" { "Password" } else { "client id" };
                let (nodes, _) = drawn_sized(&window, 920., 740., move |ns| ns.iter().any(|n| n.name.as_deref() == Some(custom)));
                let count = |label: &str| nodes.iter().filter(|n| n.role == "Label" && n.selected.is_some() && n.name.as_deref() == Some(label)).count();
                assert_eq!((count("Passwort"), count("Notizen"), count(custom)), (1, 1, 1), "{id}");
            }
            window.close();
        });
    }

    /// In a narrow pane an imported login's own fields come before what the Vault adds of it,
    /// under names a person reads, and nothing stands for the attachments it hasn't; each
    /// website is named one, on the status line and to agents. (Fault: Tags and Added pushed
    /// the password out of sight, the rows were named “password” and “notesPlain”, a second
    /// website's row had no name, and copying the first said “Copied the Websites.”.)
    #[test]
    fn a_narrow_pane_shows_an_imported_logins_fields_first_under_readable_names() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-narrow");
        let (window, _asked) = vault_window(&dir, None);
        alone(&window, imported_outline("imported").item);
        assert!(comes_to_show(&window, "client id"), "the item's fields didn't come");
        let (nodes, _) = drawn_sized(&window, 700.0, 1000.0, |ns| ns.iter().any(|n| n.name.as_deref() == Some("client id")));
        let row = |name: &str| nodes.iter().find(|n| n.role == "Label" && n.selected.is_some() && n.name.as_deref() == Some(name));
        let mut wrong = Vec::new();
        for name in ["Password", "Notes", "client id", "Username"] {
            if row(name).is_none() {
                wrong.push(format!("no row named {name}"));
            }
        }
        let (field, tags) = (row("client id").unwrap(), row("Tags").expect("no Tags row"));
        assert_eq!(field.x, tags.x, "the pane isn't one column at this width");
        if field.y > tags.y {
            wrong.push(format!("the fields are under Tags: {} and {}", field.y, tags.y));
        }
        if nodes.iter().any(|n| n.name.as_deref() == Some("Attachments") || n.value.as_deref() == Some("Attachments")) {
            wrong.push("Attachments is said of an item without any".into());
        }
        let second = nodes.iter().find(|n| n.value.as_deref() == Some("https://status.stripe.example.com")).expect("no second website");
        if second.name.as_deref() != Some("Website") {
            wrong.push(format!("the second website is named {:?}", second.name));
        }
        crate::tree_rows::refused_copy(|| ask(&window, |app, cx| super::tests::act(app, "f:website", Act::Copy, cx)));
        assert_eq!(ask(&window, |app, _| app.toast.clone()), Some(("Couldn’t be copied".into(), true)));
        for (id, act, said) in
            [("f:website", Act::Copy, "Copied “Website”."), ("f:website_2", Act::Reference, "Copied a reference to “Website” of “Stripe”."), ("f:client_id", Act::Copy, "Copied “client id”.")]
        {
            ask(&window, move |app, cx| super::tests::act(app, id, act, cx));
            olo_kit::lint::until_drawn(&window, said, move |app, _| app.toast.as_ref().is_some_and(|(s, failed)| !failed && s == said));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        window.close();
    }

    /// Down to the last row brings it into view with the room under it, below an older host's
    /// note that wraps, and Up to the first brings the item's title back. (Fault: the note's
    /// height wasn't counted, so the last row stayed out of sight; and no key brought back
    /// the title once the pane had scrolled.)
    #[test]
    fn the_keyboard_reaches_both_ends_of_a_narrow_pane_under_an_older_hosts_note() {
        use crate::projects::test_host::WAIT;
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-older");
        let (window, _asked) = vault_window(&dir, None);
        alone(&window, VaultItemSummary { url: Some("https://example.com".into()), ..imported_outline("older").item });
        let note = |ns: &[UiNode]| ns.iter().any(|n| [&n.name, &n.value].iter().any(|t| t.as_deref().is_some_and(|t| t.starts_with("Update Olo on this computer"))));
        ask(&window, |app, cx| {
            app.vault_pane.details.split = olo_kit::widgets::Split::new(DETAILS_LEAST, DETAILS_LEAST);
            app.vault_pane.details.focus.focus(cx);
        });
        drawn_sized(&window, 420.0, 680.0, note);
        // The row `name` once `key` has been pressed enough to reach the end, and the pane.
        let pressed = |key: &'static str, name: &str| {
            for _ in 0..8 {
                ask(&window, move |_, cx| cx.headless_key(key)).recv_timeout(WAIT).expect("the key taken");
            }
            let (nodes, _) = drawn_sized(&window, 420.0, 680.0, note);
            let pane = ask(&window, |app, _| app.vault_pane.details.scroll.bounds());
            let row = nodes.into_iter().find(|n| n.role == "Label" && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no {name}"));
            (row, f32::from(pane.top()), f32::from(pane.bottom()))
        };
        let (last, _, bottom) = pressed("down", "Imported From");
        assert_eq!(last.selected, Some(true), "the keyboard isn't on the last row");
        assert!(last.y + last.height + m::BOX_INSET <= bottom, "the last row ends at {}, the pane at {bottom}", last.y + last.height);
        let (title, top, _) = pressed("up", "Stripe");
        assert!(title.y >= top, "the item's title is at {}, over the pane's top at {top}", title.y);
        window.close();
    }

    /// A revealed secret is forgotten when another item is selected, the tab or the project
    /// changes, the pane is put away or the host is lost; and a read or an outline that
    /// comes back after the person moved on is dropped. (Fault: a secret stayed in memory
    /// and came back on screen after the person had left it, or a slow reply showed one
    /// item's fields under another.)
    #[test]
    fn a_revealed_secret_goes_when_the_person_moves_on() {
        type Step = Box<dyn FnOnce(&mut ArmadaApp, &mut Cx<ArmadaApp>) + Send>;
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-forget");
        let (window, _asked) = vault_window(&dir, None);
        ask(&window, |app, cx| pick(app, 0, cx));
        let mut wrong = Vec::new();

        // A read and an outline asked for Alpha, come once Beta is selected: dropped.
        assert!(comes_to_show(&window, "Password"), "the item's fields didn't come");
        let late = ask(&window, |app, cx| {
            act(app, "f:password", Act::Reveal, cx);
            let (asked, reads) = (app.vault_pane.details.asked, app.vault_pane.details.reads);
            pick(app, 1, cx);
            app.vault_details_show(true, cx);
            answered(app, reads, "password", Purpose::Reveal, SECRET, cx);
            app.message(Msg::VaultDetails(DetailsMsg::Outline(asked, Ok(Box::new(outline("v1", "Alpha"))))), cx);
            let shows_alpha = matches!(&app.vault_pane.details.outline, Outline::Ready(o) if o.item.item_id == "v1");
            pick(app, 0, cx);
            (app.vault_pane.details.revealed.len(), shows_alpha)
        });
        if late != (0, false) {
            wrong.push(format!("a late reply: secrets held, Alpha's outline shown under Beta: {late:?}"));
        }

        let held = |window: &WindowHandle<ArmadaApp>| {
            ask(window, |_, _| ());
            ask(window, |app, _| app.vault_pane.details.revealed.len() + app.vault_pane.details.reading.len())
        };
        let causes: Vec<(&str, Step, Step)> = vec![
            ("another item selected", Box::new(|app, cx| pick(app, 1, cx)), Box::new(|app, cx| pick(app, 0, cx))),
            (
                "another item selected, and this one again before the window drew",
                Box::new(|app, cx| {
                    pick(app, 1, cx);
                    pick(app, 0, cx);
                }),
                Box::new(|_, _| {}),
            ),
            ("another tab", Box::new(|app, _| app.tab = MainTab::Activity), Box::new(|app, _| app.tab = MainTab::Vault)),
            ("another project", Box::new(|app, _| app.project_generation += 1), Box::new(|_, _| {})),
            (
                "the pane put away",
                Box::new(|app, cx| {
                    app.command("preview", cx);
                }),
                Box::new(|app, cx| {
                    app.command("preview", cx);
                }),
            ),
            ("the host lost", Box::new(|app, _| app.conn = None), Box::new(|_, _| {})),
        ];
        for (cause, step, back) in causes {
            reveal(&window);
            ask(&window, move |app, cx| {
                step(app, cx);
                cx.invalidate();
            });
            if held(&window) != 0 {
                wrong.push(format!("{cause}: the secret is still held"));
            }
            ask(&window, move |app, cx| {
                back(app, cx);
                cx.invalidate();
            });
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        window.close();
    }

    /// The clipboard keeps what was copied last: a secret still being read when something
    /// else is copied, in the pane or not, isn't copied when it comes. Nor is one that comes once
    /// the person has moved on, before the window has drawn that. (Faults: a slow secret
    /// took the place of what was copied after it; and one whose item was no longer
    /// selected, or whose host was lost, was copied all the same.)
    #[test]
    fn the_clipboard_keeps_what_was_copied_last_and_no_secret_that_comes_late() {
        type Step = Box<dyn FnOnce(&mut ArmadaApp, &mut Cx<ArmadaApp>) + Send>;
        // (A process of its own: the clipboard is the whole program's.)
        if crate::pins::pin_files::tests::in_a_home_of_its_own("vault_details::tests::the_clipboard_keeps_what_was_copied_last_and_no_secret_that_comes_late").is_none() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-copies");
        let (window, _asked) = vault_window(&dir, None);
        // What the clipboard has once Alpha's Password was asked for, `then` done and the
        // Password come, all before the window draws again.
        let after = |then: Step| {
            ask(&window, |app, cx| {
                app.tab = MainTab::Vault;
                pick(app, 0, cx);
            });
            assert!(comes_to_show(&window, "PIN"), "the item's fields didn't come");
            ask(&window, move |app, cx| {
                olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string("before".into()));
                act(app, "f:password", Act::Copy, cx);
                let reads = app.vault_pane.details.reads;
                then(app, cx);
                answered(app, reads, "password", Purpose::Copy, SECRET, cx);
            });
            clipboard()
        };
        let copied: [(&str, Step, &str); 6] = [
            ("nothing else", Box::new(|_, _| {}), SECRET),
            ("a plain value", Box::new(|app, cx| act(app, "f:username", Act::Copy, cx)), "sam"),
            (
                "another secret",
                Box::new(|app, cx| {
                    act(app, "f:pin", Act::Copy, cx);
                    let reads = app.vault_pane.details.reads;
                    answered(app, reads, "pin", Purpose::Copy, "4711", cx);
                }),
                "4711",
            ),
            ("a row's reference", Box::new(|app, cx| act(app, "f:username", Act::Reference, cx)), "Field “Username” of Vault item “Alpha”"),
            ("the table's reference", Box::new(|app, cx| app.message(Msg::VaultReference, cx)), "Vault item “Alpha”"),
            (
                "words in Search",
                Box::new(|app, cx| {
                    app.vault_pane.search.update(cx, |search, cx| {
                        search.set_text("my own words", cx);
                        search.field().update(cx, |f, cx| {
                            f.select_all_text(cx);
                            f.copy_to_clipboard();
                        });
                    });
                }),
                "my own words",
            ),
        ];
        let mut wrong = Vec::new();
        for (what, then, has) in copied {
            let got = after(then);
            if !got.starts_with(has) {
                wrong.push(format!("{what} copied after it: the clipboard has {got:?}"));
            }
        }
        let moved: [(&str, Step); 7] = [
            ("another item selected", Box::new(|app, cx| pick(app, 1, cx))),
            (
                "another item selected, and this one again",
                Box::new(|app, cx| {
                    pick(app, 1, cx);
                    pick(app, 0, cx);
                }),
            ),
            ("the item changed", Box::new(|app, _| app.vault.items[0].updated_at += 1)),
            ("another tab", Box::new(|app, _| app.tab = MainTab::Activity)),
            ("the pane put away", Box::new(|app, cx| assert!(app.command("preview", cx)))),
            ("the agents' list over it", Box::new(|app, cx| app.message(Msg::ShowSidebar, cx))),
            ("the host lost", Box::new(|app, _| app.conn = None)),
        ];
        for (what, then) in moved {
            if what == "the agents' list over it" {
                drawn_sized(&window, 420.0, 680.0, |ns| ns.iter().any(|n| n.name.as_deref() == Some("PIN")));
                assert!(ask(&window, |app, _| app.side_pane.alone()), "the agents' list doesn't cover the page");
            }
            let got = after(then);
            if got != "before" {
                wrong.push(format!("{what}: the clipboard has {got:?}"));
            }
            // (Shown again, for the next.)
            ask(&window, move |app, cx| {
                if what == "the pane put away" {
                    app.command("preview", cx);
                }
                app.side_pane.show_rest();
            });
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        window.close();
    }

    /// A secret shown and hidden again is in nothing the program keeps of the text it laid
    /// out, nor while it shows. (Fault: the window's lines and the program's shaped words
    /// kept it, readable in memory long after Hide, another item or a lost host.)
    #[test]
    fn a_revealed_secret_is_kept_in_no_cache_of_laid_out_text() {
        const PIECE: &str = "horse-battery";
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-kept");
        let (window, _asked) = vault_window(&dir, None);
        ask(&window, |app, cx| pick(app, 0, cx));
        reveal(&window);
        let kept = |text: &'static str| ask(&window, move |_, cx| cx.text_system().keeps_text(text));
        assert!(kept("Alpha"), "the item's title isn't found: this looks in the wrong place");
        assert!(!kept(PIECE), "the secret is kept while it shows");
        ask(&window, |app, cx| act(app, "f:password", Act::Hide, cx));
        assert!(comes_to_show(&window, "Reveal"), "the Password wasn't hidden");
        assert!(!kept(PIECE), "the secret is kept once it was hidden");
        window.close();
    }

    /// Two attachments of one name and size are told apart by their sections, on screen and
    /// to agents; and a note of several lines is on one, and read whole. (Faults: both rows
    /// were the same “cert.der, 7 bytes”; and a note with a line break stopped the window.)
    #[test]
    fn attachments_of_one_name_are_told_apart_by_their_sections() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-sections");
        let (window, _asked) = vault_window(&dir, None);
        alone(&window, filed_outline("filed").item);
        assert!(comes_to_show(&window, "Attachments"), "the item's attachments didn't come");
        let nodes = olo_kit::lint::nodes(&window);
        let mut rows: Vec<_> = nodes.iter().filter(|n| n.selected.is_some() && n.name.as_deref().is_some_and(|n| n.contains('.'))).collect();
        rows.sort_by(|a, b| a.y.total_cmp(&b.y));
        let said: Vec<_> = rows.iter().map(|n| (n.name.as_deref().unwrap(), n.value.as_deref().unwrap_or_default())).collect();
        assert_eq!(said, [("cert.der", "ai, 7 bytes"), ("cert.der", "web, 7 bytes"), ("notes.txt", "3 bytes")]);
        let note = nodes.iter().find(|n| n.name.as_deref() == Some("Notes")).and_then(|n| n.value.as_deref());
        assert_eq!(note, Some(NOTE));
        window.close();
    }

    /// An attachment being saved is its own Vault's: another Vault shown meanwhile has no
    /// bar for it and can save one of its own, and the first, ending there, is said to be
    /// the host's it came from. One stopped before the person left ends unsaid. (Fault: the
    /// bar, its Stop and the switched-off Save… followed the person to every host, and the
    /// end said “Saved in …” as if of the Vault shown.)
    #[test]
    fn a_save_goes_on_for_its_own_vault_while_another_is_shown() {
        use crate::projects::test_host::WAIT;
        use olo_armada_proto::{VaultFileContent, VaultFileData, VaultFileRef};
        let Some(home) = crate::pins::pin_files::tests::in_a_home_of_its_own("vault_details::tests::a_save_goes_on_for_its_own_vault_while_another_is_shown") else { return };
        let _lint = olo_kit::lint::Lint::new();
        // (Alpha gives an attachment only when told to go on.)
        let host = |name: &str, gate: Option<std::sync::Mutex<Receiver<()>>>| {
            let sock = home.join(name);
            let asked = serve(&sock, move |req| match req {
                Request::VaultOutline { item_id, .. } => Ok(ResponseData::VaultOutline(filed_outline(item_id))),
                Request::VaultReadFile { item_id, file, offset, .. } => {
                    if let Some(gate) = &gate {
                        let _ = gate.lock().unwrap().recv_timeout(WAIT);
                    }
                    let VaultFileRef::Id(file) = file else { panic!("asked for by name") };
                    if file == "vf-1" {
                        return Err(("vault_error".into(), "The disk is full.".into()));
                    }
                    let file = filed_outline(item_id).files.into_iter().find(|f| f.id == *file).unwrap();
                    Ok(ResponseData::VaultFile(VaultFileContent { item_id: item_id.clone(), file, offset: *offset, data: VaultFileData::encode(b"abc") }))
                }
                _ => Err(("not_here".into(), "not in this test".into())),
            });
            (conn_to(sock), asked)
        };
        let (go, gate) = std::sync::mpsc::channel();
        let ((alpha, _a), (beta, _b)) = (host("a.sock", Some(std::sync::Mutex::new(gate))), host("b.sock", None));
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        // The Vault of host `name`, its item selected and the row of an attachment chosen.
        let show = |name: &'static str, conn: &Arc<ArmadaConn>| {
            let conn = conn.clone();
            ask(&window, move |app, cx| {
                let entry = |label: &str| {
                    serde_json::from_value::<crate::config::HostEntry>(serde_json::json!({ "id": label.to_lowercase(), "label": label, "address": format!("{}.example.com", label.to_lowercase()) }))
                        .unwrap()
                };
                app.config.hosts = vec![entry("Alpha"), entry("Beta")];
                let entry = entry(name);
                app.config.active_host_id = Some(entry.id.clone());
                app.connected_host_id = Some(entry.id.clone());
                app.connected_host = Some(entry);
                app.connecting = false;
                app.conn = Some(conn);
                app.connect_generation += 1;
                app.active_tree = Some("t".into());
                app.vault = serde_json::from_value(serde_json::json!({ "tree_id": "t", "owner_handle": "", "supports_key_use": true, "items": [filed_outline("filed").item] })).unwrap();
                app.vault_changed();
                app.tab = MainTab::Vault;
                app.toast = None;
                pick(app, 0, cx);
            });
            assert!(comes_to_show(&window, "Attachments"), "{name}: the item's attachments didn't come");
            ask(&window, |app, cx| {
                app.vault_pane.details.cursor = Some("file:vf-3".into());
                cx.invalidate();
            });
        };
        let save = |row: &'static str| ask(&window, move |app, cx| act(app, row, Act::Save, cx));
        let button = |name: &str| olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name)).map(|n| n.enabled);
        let ended = |left: usize| {
            olo_kit::lint::until_drawn(&window, "the save to end", move |app, _| app.vault_pane.details.saving.len() == left);
            ask(&window, |app, _| app.toast.clone())
        };

        show("Alpha", &alpha);
        save("file:vf-3");
        assert_eq!((button("Stop"), button("Save…")), (Some(true), Some(false)), "Alpha's own save");
        show("Beta", &beta);
        assert_eq!((button("Stop"), button("Save…")), (None, Some(true)), "Beta, while Alpha's attachment is saved");
        save("file:vf-3");
        let saves = home.join("Downloads/Olo Agent Armada");
        assert_eq!(ended(1), Some((olo_kit::tr!("Saved in {}.", saves.join("Beta").display()), false)));
        go.send(()).unwrap();
        assert_eq!(ended(0), Some(("Saved notes.txt from the Vault on Alpha.".into(), false)));
        assert_eq!(std::fs::read(saves.join("Alpha/notes.txt")).unwrap(), b"abc");

        // One that fails there, its host off the list by then, and one stopped before the
        // person left.
        show("Alpha", &alpha);
        save("file:vf-1");
        show("Beta", &beta);
        ask(&window, |app, _| app.config.hosts.retain(|h| h.id != "alpha"));
        go.send(()).unwrap();
        assert_eq!(ended(0), Some(("Couldn’t save cert.der from the Vault on Alpha: The disk is full.".into(), true)));
        show("Alpha", &alpha);
        save("file:vf-3");
        ask(&window, |app, cx| {
            let number = app.vault_saving().expect("Alpha's save").number;
            app.message(Msg::VaultDetails(DetailsMsg::StopSaving(number)), cx);
        });
        show("Beta", &beta);
        go.send(()).unwrap();
        assert_eq!(ended(0), None, "a stopped save's end is said of another Vault");
        window.close();
    }

    #[test]
    fn a_vault_save_reports_the_hidden_copy_after_success_a_stop_or_an_error() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-hidden");
        let (window, _asked) = vault_window(&dir, None);
        let path = dir.join(".attachment.olo-part-1");
        let expected = olo_kit::tr!("A hidden copy may remain at “{}”.", path.display());
        for (ended, reason) in [(Ok(Some(dir.join("attachment"))), "Saved in"), (Ok(None), "Saving stopped"), (Err("disk full".into()), "disk full")] {
            let hidden = path.clone();
            let said = ask(&window, move |app, cx| {
                let place = app.vault_place().unwrap();
                let saving = Saving { number: 4, host: None, name: "attachment".into(), done: 3, total: 3, stop: Arc::default() };
                app.vault_pane.details.saving.insert(place, saving);
                app.message(Msg::VaultDetails(DetailsMsg::SaveEnded(4, ended, Some(hidden))), cx);
                app.toast.clone()
            });
            assert!(said.is_some_and(|(text, warning)| warning && text.contains(reason) && text.contains(&expected)), "{reason} without the hidden file warning");
        }
        window.close();
    }

    /// An attachment is saved whole from its parts, readable by the person alone, and beside
    /// a file of its name rather than over it; one the host stops sending short of its size,
    /// or whose first part it gives again as the second, leaves nothing behind. (Fault: a
    /// key saved readable by every account, the person's own file of that name written over,
    /// an attachment kept as if whole that wasn't, or a silent host told of as “Resource
    /// temporarily unavailable (os error 11)”.)
    #[test]
    fn an_attachment_is_saved_whole_for_the_person_alone_and_never_over_a_file() {
        use olo_armada_proto::{VaultFileContent, VaultFileData, VaultFileSummary};
        use std::os::unix::fs::PermissionsExt as _;
        let dir = crate::test_dir::TestDir::new("vault-details-save");
        let content: Vec<u8> = (0..5000u32).map(|i| (i * 7 % 251) as u8).collect();
        let sent = content.clone();
        let sock = dir.join("d.sock");
        let _asked = serve(&sock, move |req| match req {
            // (In parts of 2,048 bytes. Item "short" stops sending at 4,096, and "again" gives
            // the first of them each time.)
            Request::VaultReadFile { item_id, offset, .. } => {
                let end = if item_id == "short" { 4096 } else { sent.len() };
                let offset = if item_id == "again" { &0 } else { offset };
                let at = usize::try_from(*offset).unwrap_or(usize::MAX).min(end);
                let to = (at + 2048).min(end);
                let file = VaultFileSummary { id: "vf-1".into(), name: "id_ed25519".into(), size: sent.len() as u64, section: None };
                Ok(ResponseData::VaultFile(VaultFileContent { item_id: item_id.clone(), file, offset: *offset, data: VaultFileData::encode(&sent[at..to]) }))
            }
            _ => Err(("not_here".into(), "not in this test".into())),
        });
        let conn = conn_to(sock);
        let folder = dir.join("Downloads");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("id_ed25519"), b"the person's own").unwrap();
        let listed = || {
            let mut names: Vec<_> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name()).collect();
            names.sort();
            names
        };
        let stop = AtomicBool::new(false);
        let size = content.len() as u64;
        let lab = crate::HostName::Named("Lab".into());

        let mut hidden = None;
        let saved = save_attachment((&conn, &lab), ("t", "v1", "vf-1"), "id_ed25519", size, (&folder, &mut hidden), &stop, &mut |_| {}).expect("the attachment wasn't saved").expect("saving stopped");
        assert_eq!(hidden, None);
        assert_ne!(saved, folder.join("id_ed25519"), "saved over the file of its name");
        assert_eq!(std::fs::read(folder.join("id_ed25519")).unwrap(), b"the person's own", "the file of its name changed");
        assert!(std::fs::read(&saved).unwrap() == content, "what was saved isn't what the host sent");
        assert_eq!(std::fs::metadata(&saved).unwrap().permissions().mode() & 0o777, 0o600, "the attachment is readable by others");

        let before = listed();
        for item in ["short", "again"] {
            let wrong = save_attachment((&conn, &lab), ("t", item, "vf-1"), "id_ed25519", size, (&folder, &mut hidden), &stop, &mut |_| {});
            assert!(wrong.is_err(), "{item}: the attachment was saved: {wrong:?}");
            assert_eq!(listed(), before, "{item}: the attachment left a file");
        }

        // (A host that takes the request and says nothing.)
        let silent = dir.join("silent.sock");
        let _taken = std::os::unix::net::UnixListener::bind(&silent).unwrap();
        let conn = conn_waiting(silent, std::time::Duration::from_millis(20));
        let unanswered = save_attachment((&conn, &lab), ("t", "v1", "vf-1"), "id_ed25519", size, (&folder, &mut hidden), &stop, &mut |_| {});
        assert_eq!(unanswered.unwrap_err(), "Lab didn’t answer");
    }

    /// In a window too short for the table's header and three rows with the pane under
    /// them, the pane gives way and the rows stay; taller, it comes back. Its height and
    /// Hide Details are the window's to keep across a reload. (Fault: the pane squeezed the
    /// table to its header in a horizontal third; the pane came back at its first height,
    /// shown, after an upgrade.)
    #[test]
    fn the_details_pane_gives_way_in_a_short_window_and_is_kept_across_a_reload() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-details-split");
        let (window, _asked) = vault_window(&dir, None);
        ask(&window, |app, cx| pick(app, 0, cx));
        let splitter = |ns: &[UiNode]| ns.iter().find(|n| n.role == "Splitter" && n.name.as_deref() == Some("Vault Details")).map(|n| n.value.clone().unwrap_or_default());
        let rows = |ns: &[UiNode]| ns.iter().filter(|n| n.role == "Row").count();
        let (tall, _) = drawn_sized(&window, 900.0, 680.0, |ns| splitter(ns).is_some());
        assert!(splitter(&tall).is_some(), "no pane in a tall window");

        let (short, _) = drawn_sized(&window, 900.0, 266.0, |ns| splitter(ns).is_none() && rows(ns) >= 3);
        assert!(splitter(&short).is_none(), "the pane stayed in a short window");
        assert!(rows(&short) >= 3, "the table kept {} rows in a short window", rows(&short));

        let (back, _) = drawn_sized(&window, 900.0, 680.0, |ns| splitter(ns).is_some());
        assert!(splitter(&back).is_some(), "the pane didn't come back in a tall window");

        let saved = ask(&window, |app, cx| {
            app.vault_pane.details.split = olo_kit::widgets::Split::new(DETAILS_HEIGHT, DETAILS_LEAST).restored(Some(300.0), false);
            assert!(app.command("preview", cx), "View ▸ Hide Details did nothing");
            app.save_state(cx).expect("save_state")
        });
        window.close();
        let saved: crate::SavedWindowState = serde_json::from_str(&saved).unwrap();
        let (window, _asked) = vault_window(&dir, Some(saved));
        let kept = ask(&window, |app, _| (app.vault_pane.details.split.height(), app.vault_pane.details.split.collapsed()));
        assert_eq!(kept, (300.0, true), "the pane's height and Hide Details weren't kept");
        window.close();
    }
}
