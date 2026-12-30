//! Importing items from a person's own password store (Olo Passwords or 1Password, through
//! `op`) into a project’s Vault. (Adding
//! one by hand is the Vault's Add Item…, `vault_add_dialog`.)
//!
//! A real store has thousands of items, so the list is one to work in: it loads as the
//! window opens, narrows as you type (every word, in an item's name, vault, username or
//! address) and by vault, takes a selection of many (⌘ and ⇧, ⌘A), and imports them one
//! after another with what is done so far said and a Stop. One that fails doesn't end the
//! rest: what failed is listed when the others are in, and stays selected to be tried again.
//!
//! Each item comes whole (issue #187): every field, empty ones too, its web addresses, its
//! sections, its tags and its attachments. A host that keeps less is sent what it keeps
//! ([`Keeps`]), and the window stays when the import ends, with a card that lists what each
//! item lost and how to bring the rest. The app tells the window as its Vault changes
//! (`ArmadaApp::import_windows_told`), so a host set up or updated meanwhile is sent all of
//! the next item, on the connection it has by then.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use olo_armada_proto::{OpItemOverview, ResponseData, VaultItemSummary, VaultPrivateImport, VaultSnapshot, VaultStorage};
use olo_kit::{
    Bounds, Child, ClickEvent, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, Painter, ParentElement as _, Pixels, SharedString, Styled as _, View, WindowCx, WindowHandle,
    WindowOptions, div, metrics as m, open_window, px, style, theme,
    widgets::{BBox, Button, Cell, CheckBox, Column, ColumnListView, ListModel, MenuField, StringView, TextControl, TextField, TextFieldEvent, button_row, inline_error, list_height},
};

use crate::transport::ArmadaConn;
use crate::vault_tab::VaultReach;

/// How far the wait's busy bar has moved (a quarter each tick, four a second) when its
/// words are put up, and when they have stood long enough to be taken away.
const WORDS_AFTER: f32 = 0.5;
const WORDS_STAND: f32 = 1.0;

/// How tall the store's list is, and the least it gives way to while the card of what was
/// left out is under it (on a screen too short for both).
const LIST_TALL: f32 = 232.0;
const LIST_LEAST: f32 = 132.0;

/// The rows the card lists before it scrolls.
const CARD_ROWS: usize = 4;
/// The columns of the card's list, together: less than its room (520 beside the card's icon
/// and the scroll bar), which the last takes the rest of. Any wider, a bar to scroll it
/// sideways lay over its one row.
const CARD_COLUMNS: f32 = 510.0;

/// Told each item as it lands in the vault (the window stays open while more follow), with
/// what of it the host didn't keep, in words ("attachments"), where it kept less.
pub type OnVaultImported = Arc<dyn Fn(VaultItemSummary, Option<&'static str>) + Send + Sync>;

/// What a host keeps of an item imported whole, and so what the person can do for the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Keeps {
    /// All of it.
    Whole,
    /// Its fields, and its tags too where `tags`: an Olo from before whole imports.
    OlderOlo { tags: bool },
    /// Its fields in their sections: a Vault not set up yet.
    NotSetUp,
    /// Its fields: a Vault service that waits for its update.
    ServiceUpdate,
}

impl Keeps {
    /// As the host says of its Vault, or none while it can't (the Vault moves, can't be
    /// opened, or hasn't come yet).
    pub(crate) fn of(vault: &VaultSnapshot) -> Option<Self> {
        match vault.storage {
            VaultStorage::Moving | VaultStorage::Unavailable => None,
            _ if vault.tree_id.is_empty() => None,
            _ if vault.keeps_whole_items => Some(Self::Whole),
            VaultStorage::Service if vault.service_update => Some(Self::ServiceUpdate),
            VaultStorage::Legacy if vault.keeps_sections => Some(Self::NotSetUp),
            // (An Olo from before the Vault service doesn't say where its Vault is kept.)
            VaultStorage::Legacy | VaultStorage::Service | VaultStorage::Unknown => Some(Self::OlderOlo { tags: vault.supports_key_use }),
        }
    }

    fn files(self) -> bool {
        self == Self::Whole
    }

    fn sections(self) -> bool {
        matches!(self, Self::Whole | Self::NotSetUp)
    }

    /// Said before anything is imported: what `host` (none: this computer) leaves out, and
    /// what to do first to bring it too.
    fn before(self, host: Option<&str>) -> Option<String> {
        Some(match (self, host) {
            (Self::Whole, _) => return None,
            (Self::OlderOlo { tags: false }, Some(host)) => {
                olo_kit::tr!("{}’s Olo is older and keeps only each item’s fields. To bring attachments, sections and tags too, update Olo on {} before you import.", host, host)
            }
            (Self::OlderOlo { tags: false }, None) => {
                olo_kit::tr!("This computer’s Olo is older and keeps only each item’s fields. To bring attachments, sections and tags too, update Olo on this computer before you import.").into()
            }
            (Self::OlderOlo { tags: true }, Some(host)) => {
                olo_kit::tr!("{}’s Olo is older and keeps only each item’s fields and tags. To bring attachments and sections too, update Olo on {} before you import.", host, host)
            }
            (Self::OlderOlo { tags: true }, None) => {
                olo_kit::tr!("This computer’s Olo is older and keeps only each item’s fields and tags. To bring attachments and sections too, update Olo on this computer before you import.").into()
            }
            (Self::NotSetUp, _) => olo_kit::tr!("This host’s Vault can’t keep attachments or tags yet. To bring them too, set it up with “Set Up…” before you import.").into(),
            (Self::ServiceUpdate, _) => {
                olo_kit::tr!("This host’s Vault service is older and keeps only each item’s fields. To bring attachments, sections and tags too, update it with “Update…” before you import.").into()
            }
        })
    }

    /// Said once items are in without all they had: how to bring the rest.
    fn after(self, host: Option<&str>) -> String {
        match (self, host) {
            (Self::Whole, _) => olo_kit::tr!("This host can keep everything now. To bring the rest, import again. That adds new items, so remove the incomplete ones.").into(),
            (Self::OlderOlo { .. }, Some(host)) => olo_kit::tr!("To bring the rest, update Olo on {} and import again. That adds new items, so remove the incomplete ones.", host),
            (Self::OlderOlo { .. }, None) => olo_kit::tr!("To bring the rest, update Olo on this computer and import again. That adds new items, so remove the incomplete ones.").into(),
            (Self::NotSetUp, _) => olo_kit::tr!("To bring the rest, set up this host’s Vault with “Set Up…” and import again. That adds new items, so remove the incomplete ones.").into(),
            (Self::ServiceUpdate, _) => olo_kit::tr!("To bring the rest, update the Vault service with “Update…” and import again. That adds new items, so remove the incomplete ones.").into(),
        }
    }
}

/// The Vault an import goes to, as the app last heard of it.
#[derive(Clone)]
pub(crate) struct Target {
    pub(crate) conn: Arc<ArmadaConn>,
    /// What its host is called: none is this computer.
    pub(crate) host: Option<String>,
    /// Who will use what is imported.
    pub(crate) reach: VaultReach,
    pub(crate) keeps: Keeps,
}

/// What an item had that its host didn't keep.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lost {
    files: bool,
    sections: bool,
    tags: bool,
}

impl Lost {
    /// In the status line's sentence, "Imported “{}” into the Vault without its {}.", or
    /// none where the item is whole.
    fn said(self) -> Option<&'static str> {
        Some(match (self.files, self.sections, self.tags) {
            (false, false, false) => return None,
            (true, false, false) => olo_kit::tr!("attachments"),
            (false, true, false) => olo_kit::tr!("sections"),
            (false, false, true) => olo_kit::tr!("tags"),
            (true, true, false) => olo_kit::tr!("attachments and sections"),
            (true, false, true) => olo_kit::tr!("attachments and tags"),
            (false, true, true) => olo_kit::tr!("sections and tags"),
            (true, true, true) => olo_kit::tr!("attachments, sections and tags"),
        })
    }

    /// Under the card's Left Out.
    fn listed(self) -> &'static str {
        match (self.files, self.sections, self.tags) {
            (false, false, false) => "",
            (true, false, false) => olo_kit::tr!("Attachments"),
            (false, true, false) => olo_kit::tr!("Sections"),
            (false, false, true) => olo_kit::tr!("Tags"),
            (true, true, false) => olo_kit::tr!("Attachments and sections"),
            (true, false, true) => olo_kit::tr!("Attachments and tags"),
            (false, true, true) => olo_kit::tr!("Sections and tags"),
            (true, true, true) => olo_kit::tr!("Attachments, sections and tags"),
        }
    }
}

/// An item in the Vault: what of it was left out, and what the host turned out to keep.
#[derive(Clone)]
pub struct Landed {
    item: Box<VaultItemSummary>,
    lost: Lost,
    keeps: Keeps,
}

/// An import under way.
struct Batch {
    /// The items it was given, by their places in [`VaultImportDialog::items`], which stay as
    /// they are till it ends. (Not by their IDs: a store may list two with none.)
    items: Vec<usize>,
    /// Which of `items` are in the Vault, and which aren't and why, as each came through.
    landed: HashSet<usize>,
    failed: Vec<(usize, String)>,
    incomplete: Vec<(String, Lost)>,
    /// What the host kept of the last incomplete one.
    keeps: Keeps,
    /// [`VaultImportDialog::host_changes`] as it began: another by its end, and the host is
    /// no longer the one that kept so much.
    host_changes: u64,
    /// Search had the keyboard as it began.
    searching: bool,
    stop: Arc<AtomicBool>,
}

impl Batch {
    fn done(&self) -> usize {
        self.landed.len() + self.failed.len()
    }
}

/// What an import that ended has to say, until the next one or Close.
struct Ended {
    /// What failed, in a sentence.
    failed: Option<String>,
    /// The items that lost something, in the order they were imported.
    incomplete: Vec<(String, Lost)>,
    /// What the host keeps: as it answered the import, then as the app hears of it.
    keeps: Keeps,
    list: ListModel,
}

pub struct VaultImportDialog {
    to: Target,
    /// Counts the times its host came to be another, or to keep more or less.
    host_changes: u64,
    tree_id: String,
    /// Whether what is imported is shared, where the host offers no more than that; and
    /// where it offers nothing, what the person had chosen, which the import is sent with.
    share: bool,
    choice: Option<crate::vault_key::Choice>,
    /// Index in this listing. Different vaults can return the same item ID.
    chosen_key: Option<usize>,
    search: Child<TextField>,
    /// Every item the store listed, and what each is searched by (lower case).
    items: Vec<OpItemOverview>,
    haystacks: Vec<String>,
    /// The store's vaults by name, and which the list is narrowed to (0: all).
    vaults: Vec<String>,
    vault_idx: usize,
    /// The rows shown: indices into `items`, as narrowed.
    shown: Vec<usize>,
    list: ListModel,
    loading: bool,
    /// How many times the store was asked for its list: the number of the read under way, or
    /// of the last one.
    reads: u64,
    stop_listing: Arc<AtomicBool>,
    /// While the store is read: how far its busy bar has moved, and the timer that
    /// moves it (none once the store has answered: nothing runs at rest).
    phase: f32,
    tick: Option<olo_kit::TimerId>,
    /// The store's answer, come while the words of the wait had only just been put
    /// up: taken once they have stood half a second (they flashed, otherwise).
    answer: Option<Result<Vec<OpItemOverview>, String>>,
    /// The store has answered once, whatever it said: there is a list (with rows, or
    /// saying why it has none) for a Reload to keep up through its first half second.
    listed_once: bool,
    importing: Option<Batch>,
    /// The last import's end, where the window stayed for it.
    ended: Option<Ended>,
    /// How tall everything but the store's list was laid out.
    rest: f32,
    /// Why the store couldn't be read.
    error: Option<String>,
    on_imported: OnVaultImported,
}

#[derive(Clone)]
pub enum VaultImportMsg {
    Policy(crate::vault_key::Change),
    Reload,
    /// The store is still being read: its busy bar moves on.
    Tick,
    /// The store's answer to read `u64`.
    Loaded(u64, Result<Vec<OpItemOverview>, String>),
    Narrowed,
    SelectVault(usize),
    SelectionChanged,
    /// A title of the list's was clicked: its rows are sorted by it (kept while the dialog
    /// is open, through each search).
    Sorted,
    ImportSelected,
    Share(bool),
    /// The import's item `usize` is in the Vault, or isn't and why.
    Progress(usize, Result<Landed, String>),
    /// The import ended: stopped or through.
    ImportEnded,
    StopImport,
    /// The Vault it goes to, as the app hears of it.
    Told(Target),
    /// Everything but the store's list was laid out this tall.
    Laid(f32),
    Cancel,
}

/// What an item is searched by.
fn haystack(item: &OpItemOverview) -> String {
    format!("{}\n{}\n{}\n{}\n{}", item.tags.join("\n"), item.title, item.vault_name, item.username.as_deref().unwrap_or(""), item.url.as_deref().unwrap_or("")).to_lowercase()
}

/// The rows of `haystacks` that hold every word of `query`, in vault `vault` when one is named.
fn narrow(items: &[OpItemOverview], haystacks: &[String], query: &str, vault: Option<&str>) -> Vec<usize> {
    let query = query.to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    (0..items.len()).filter(|&i| vault.is_none_or(|v| items[i].vault_name == v) && words.iter().all(|w| haystacks[i].contains(w))).collect()
}

impl VaultImportDialog {
    pub(crate) fn open(to: Target, tree_id: String, on_imported: OnVaultImported) -> WindowHandle<Self> {
        let opts = WindowOptions { fixed: true, ..WindowOptions::new("Import into the Vault", 640.0, 1.0).dialog().child().fits_content() };
        open_window(opts, move |cx| Self::new(to, tree_id, on_imported, cx))
    }

    fn new(to: Target, tree_id: String, on_imported: OnVaultImported, cx: &mut Cx<Self>) -> Self {
        let search = cx.new_view(|_| TextField::new().name("Search").hint("Name, tag, vault, username or address"));

        cx.subscribe(&search, |this, ev: &TextFieldEvent, cx| match ev {
            TextFieldEvent::Changed | TextFieldEvent::Typed(_) => this.message(VaultImportMsg::Narrowed, cx),
            TextFieldEvent::Entered => this.message(VaultImportMsg::ImportSelected, cx),
        });
        search.focus(cx);

        let this = Self {
            choice: (to.reach == VaultReach::Keys).then(crate::vault_key::Choice::new),
            to,
            host_changes: 0,
            tree_id,
            chosen_key: None,
            share: true,
            search,
            items: Vec::new(),
            haystacks: Vec::new(),
            vaults: Vec::new(),
            vault_idx: 0,
            shown: Vec::new(),
            list: ListModel::new(true),
            loading: true,
            reads: 0,
            stop_listing: Default::default(),
            phase: 0.0,
            tick: None,
            answer: None,
            listed_once: false,
            importing: None,
            ended: None,
            rest: 0.0,
            error: None,
            on_imported,
        };
        // The store is asked once this window has drawn (two frames on: the first is
        // then with the window server), not as it is made. Olo Passwords answers `op`
        // by asking the person, in a window of its own: asked from here at once, that
        // window was up before this one, and this one then covered it ("Reading your
        // password store…" for good, with nothing to say why: seen with a real store,
        // 2026-12-05).
        let messenger = cx.messenger();
        cx.on_next_frame(move |cx| {
            cx.on_next_frame(move |_| {
                messenger.send(VaultImportMsg::Reload);
            })
        });
        this
    }

    fn reload(&mut self, cx: &mut Cx<Self>) {
        self.loading = true;
        self.reads += 1;
        self.error = None;
        self.phase = 0.0;
        self.answer = None;
        // (What was chosen goes with the list it was chosen in: left, the button went
        // on saying "Import 4 Items" of rows no longer shown.)
        self.list.state_mut().selected.clear();
        self.selection_changed();
        if self.tick.is_none() {
            self.tick = Some(cx.every(std::time::Duration::from_millis(250), || VaultImportMsg::Tick));
        }
        let (messenger, read) = (cx.messenger(), self.reads);
        let stop = self.stop_listing.clone();
        olo_kit::app_kit::pool::run(move || {
            let answer = olo_armada_proto::op_cli::list_items_until(None, &|| stop.load(Ordering::SeqCst));
            if let Some(res) = answer.transpose() {
                messenger.send(VaultImportMsg::Loaded(read, res.map_err(store_error)));
            }
        })
        .detach();
        cx.invalidate();
    }

    /// The store has answered: nothing waits, and nothing moves.
    fn read(&mut self, cx: &mut Cx<Self>) {
        self.loading = false;
        self.listed_once = true;
        if let Some(tick) = self.tick.take() {
            cx.cancel(tick);
        }
    }

    fn renarrow(&mut self, cx: &mut Cx<Self>) {
        let vault = self.vault_idx.checked_sub(1).and_then(|i| self.vaults.get(i)).cloned();
        self.shown = narrow(&self.items, &self.haystacks, self.search.read(cx).text(), vault.as_deref());
        // (A selection is of rows: what they were is gone once the rows change.)
        self.list.state_mut().selected.clear();
        self.selection_changed();
        cx.invalidate();
    }

    /// The places in `items` of those selected, in the list's order.
    fn selected_places(&self) -> Vec<usize> {
        self.list.selected_rows().into_iter().filter_map(|row| self.shown.get(row)).copied().filter(|&i| i < self.items.len()).collect()
    }

    /// The items selected, in the list's order.
    fn selected(&self) -> Vec<OpItemOverview> {
        self.selected_places().into_iter().map(|i| self.items[i].clone()).collect()
    }

    // A Key Use belongs to the one item selected when it was chosen.
    // Keep the sharing preset when selecting a new item or a batch.
    fn selection_changed(&mut self) {
        // An item without an ID can be shown, but not fetched. A title
        // could name another item in the same vault.
        let mut selected = std::mem::take(&mut self.list.state_mut().selected);
        selected.retain(|&row| self.shown.get(self.list.app_row(row)).and_then(|&i| self.items.get(i)).is_some_and(|item| !item.id.trim().is_empty()));
        self.list.state_mut().selected = selected;
        if let Some(place) = self.chosen_key
            && self.selected_places() != [place]
        {
            self.chosen_key = None;
            if let Some(choice) = &mut self.choice {
                choice.clear_use();
            }
        }
    }

    fn import_selected(&mut self, cx: &mut Cx<Self>) {
        self.selection_changed();
        let picked = self.selected();
        // (Nor while the store is read: the list of before stays up for the first half
        // second of a Reload, and a row of it opened then, by a double click or Return,
        // was imported though the button was off.)
        if picked.is_empty() || self.importing.is_some() || self.loading {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        self.importing = Some(Batch {
            items: self.selected_places(),
            landed: HashSet::new(),
            failed: Vec::new(),
            incomplete: Vec::new(),
            keeps: self.to.keeps,
            host_changes: self.host_changes,
            searching: self.search.is_focused(cx),
            stop: stop.clone(),
        });
        // (Off till it ends, so the list still holds every item the import was given.)
        self.search.update(cx, |field, cx| field.set_enabled(false, cx));
        self.error = None;
        self.ended = None;
        // (The connection and what the host keeps are as they are now, not as the window
        // opened: a host updated since has another of each.)
        let (to, tree_id, messenger) = (self.to.clone(), self.tree_id.clone(), cx.messenger());
        let (share, choice) = (self.share, self.choice);
        olo_kit::app_kit::pool::run(move || {
            let stopped = || stop.load(Ordering::SeqCst);
            for (i, item) in picked.into_iter().enumerate() {
                if stopped() {
                    break;
                }
                // (By its id, in its vault: two items may share a name, and a name may hold a `/`.)
                let got = olo_armada_proto::op_cli::fetch_item(&item.id, Some(&item.vault_name), &stopped).map_err(store_error);
                let through = match got.and_then(|got| got.map_or(Ok(None), |got| import_whole(&to, &tree_id, got, share, choice, &stopped))) {
                    Ok(Some(landed)) => Ok(landed),
                    Ok(None) => break,
                    Err(why) => Err(why),
                };
                messenger.send(VaultImportMsg::Progress(i, through));
            }
            messenger.send(VaultImportMsg::ImportEnded);
        })
        .detach();
        cx.invalidate();
    }

    /// The import is over. With every item in and whole, there is nothing more to say and
    /// the window goes. Otherwise it stays, with what isn't in the Vault selected (what
    /// failed, and what Stop left untried), for Import to go on with.
    fn import_ended(&mut self, cx: &mut Cx<Self>) {
        let Some(batch) = self.importing.take() else { return };
        let left: HashSet<usize> = batch.items.iter().enumerate().filter(|(n, _)| !batch.landed.contains(n)).map(|(_, &item)| item).collect();
        if left.is_empty() && batch.incomplete.is_empty() {
            cx.close_window();
            return;
        }
        let rows = (0..self.shown.len()).filter(|&row| self.shown.get(self.list.app_row(row)).is_some_and(|i| left.contains(i))).collect();
        {
            let mut state = self.list.state_mut();
            state.selected = rows;
            (state.anchor, state.cursor) = (None, None);
        }
        self.selection_changed();
        self.search.update(cx, |field, cx| field.set_enabled(true, cx));
        if batch.searching {
            self.search.focus_if_none(cx);
        }
        let failed = batch.failed.first().map(|(n, why)| {
            let first = &self.items[batch.items[*n]].title;
            match batch.failed.len() {
                1 => olo_kit::tr!("“{}” was not imported: {}", first, why),
                n => olo_kit::tr!("{} were not imported. “{}”: {}", olo_kit::words::count(n as u64, "1 item", "{n} items"), first, why),
            }
        });
        let keeps = if batch.host_changes == self.host_changes { batch.keeps } else { self.to.keeps };
        self.ended = Some(Ended { failed, incomplete: batch.incomplete, keeps, list: ListModel::new(false) });
        cx.invalidate();
    }

    /// The Vault it goes to, as the app hears of it: what is said and offered here, and the
    /// next import, follow it. (The items the card lists stay: that import's end.)
    fn told(&mut self, to: Target, cx: &mut Cx<Self>) {
        let same_conn = Arc::ptr_eq(&to.conn, &self.to.conn);
        if same_conn && to.host == self.to.host && to.reach == self.to.reach && to.keeps == self.to.keeps {
            return;
        }
        if to.reach != self.to.reach {
            // (What the person chose stays, or comes to share less: never more.)
            if let Some(choice) = self.choice.take() {
                self.share = choice.stays_shared();
            }
            self.choice = (to.reach == VaultReach::Keys).then(|| crate::vault_key::Choice::from_shared(self.share));
            self.chosen_key = None;
        }
        // (Not where nothing changed: a host may keep less than it says, and what it kept
        // of the import is what counts until it is another.)
        if !same_conn || to.keeps != self.to.keeps {
            self.host_changes += 1;
            if let Some(ended) = &mut self.ended {
                ended.keeps = to.keeps;
            }
        }
        self.to = to;
        cx.invalidate();
    }
}

/// Translate Olo's reason for refusing the item. Keep the store's own errors intact.
fn store_error(error: olo_armada_proto::op_cli::OpError) -> String {
    // The CLI reports a Passwords denial on stderr, with the timestamp
    // from op's say_error. Other stores supply their own diagnostics.
    const STAMP: &str = "[ERROR] %Y/%m/%d %H:%M:%S";
    match error {
        olo_armada_proto::op_cli::OpError::Refused(why) => olo_kit::words::of_said(&why),
        olo_armada_proto::op_cli::OpError::CommandFailed(ref why)
            if why.strip_suffix(" Passwords: not allowed").is_some_and(|prefix| chrono::NaiveDateTime::parse_from_str(prefix, STAMP).is_ok_and(|when| when.format(STAMP).to_string() == prefix)) =>
        {
            olo_kit::words::tr("Passwords didn’t allow this request.").to_owned()
        }
        other => other.to_string(),
    }
}

/// `got` put in the Vault whole, its attachments read from the store first: what the host
/// keeps of it, and to an older host, which knows no whole import, its fields the way it
/// took them before. None once `stopped` says so, asked before each thing is read or sent:
/// the item isn't in the Vault then, and the host holds nothing of it.
fn import_whole(
    to: &Target,
    tree_id: &str,
    mut got: olo_armada_proto::op_cli::ImportedOpItem,
    share: bool,
    choice: Option<crate::vault_key::Choice>,
    stopped: &dyn Fn() -> bool,
) -> Result<Option<Landed>, String> {
    use olo_armada_proto::op_cli;
    let (conn, mut keeps) = (&to.conn, to.keeps);
    let refused = |why| match why {
        op_cli::FilesError::NotKept(why) => olo_kit::words::of_said(why),
        op_cli::FilesError::Read { name, why } => olo_kit::tr!("couldn’t read its attachment “{}”: {}", name, store_error(why)),
    };
    // (Of the attachments a host doesn't keep too: only what can be told apart can be said
    // to be left out.)
    op_cli::files_named(&got).map_err(refused)?;
    let tags = std::mem::take(&mut got.tags);
    let (had_files, had_sections) = (!got.files.is_empty(), got.has_sections());
    // (Tags go with the choice of a key's use and sharing: a Vault that offers none has no
    // place for them.)
    let mut lost = Lost { files: had_files && !keeps.files(), sections: had_sections && !keeps.sections(), tags: !tags.is_empty() && choice.is_none() };
    if lost.files {
        got.files.clear();
    }
    if lost.sections {
        for field in &mut got.fields {
            field.section = None;
        }
    }
    let Some(contents) = op_cli::read_files(&got, stopped).map_err(refused)? else { return Ok(None) };
    // (What an older host is sent instead: the fields, outside any section.)
    let mut fields = got.fields.clone();
    for field in &mut fields {
        field.section = None;
    }
    let older = VaultPrivateImport {
        tree_id: tree_id.to_owned(),
        title: got.title.clone(),
        category: got.category.clone(),
        url: got.url.clone(),
        username: got.username.clone(),
        source_op_ref: Some(got.source_op_ref.clone()),
        fields,
    };
    let options = choice.map(|choice| choice.options(Some(tags.clone())));
    let requests = op_cli::whole_import(tree_id, got, &contents, share, options);
    let release = op_cli::uploads_drop(&requests);
    let host = to.host.clone().map_or(crate::HostName::Here, crate::HostName::Named);
    let sent = (|| {
        let mut last = None;
        for request in requests {
            if stopped() {
                return Ok(None);
            }
            let reply = crate::vault_details::reply_of(conn, &host, request)?;
            if crate::advanced::is_older(&reply) {
                if stopped() {
                    return Ok(None);
                }
                let request = match choice {
                    Some(choice) => olo_armada_proto::Request::VaultPut { item: older, options: choice.options(Some(tags)) },
                    None => older.request(share),
                };
                last = Some(crate::vault_details::answer_of(conn, &host, request).map_err(|why| olo_kit::words::of_said(&why))?);
                (lost.files, lost.sections) = (had_files, had_sections);
                keeps = Keeps::OlderOlo { tags: choice.is_some() };
                break;
            }
            if !reply.ok {
                return Err(reply.error.map_or_else(|| olo_kit::en!("daemon error").into(), |why| olo_kit::words::of_said(&why)));
            }
            last = reply.data;
        }
        match last {
            Some(ResponseData::VaultItem(item)) => Ok(Some(Landed { item: Box::new(item), lost, keeps })),
            _ => Err(olo_kit::words::tr("the host answered something else than the item").into()),
        }
    })();
    // (Ended before the item was in: the attachments sent for it are let go of, or the host
    // holds them for minutes and has no room for the next item's.)
    if !matches!(sent, Ok(Some(_)))
        && let Some(release) = release
    {
        let _ = conn.call_reply(release);
    }
    sent
}

/// A click on Import or Stop, which stand in one place: the second click of a double click
/// on one isn't a click on the other.
fn first_click(send: impl Fn(&ClickEvent, &mut WindowCx) + 'static) -> impl Fn(&ClickEvent, &mut WindowCx) + 'static {
    move |click, cx| {
        if click.click_count() == 1 {
            send(click, cx);
        }
    }
}

impl View for VaultImportDialog {
    type Message = VaultImportMsg;

    fn window_closing(&mut self, _cx: &mut Cx<Self>) {
        self.stop_listing.store(true, Ordering::SeqCst);
        // (An import under way ends with its window: nothing more is asked of the store.)
        if let Some(batch) = &self.importing {
            batch.stop.store(true, Ordering::SeqCst);
        }
    }

    fn message(&mut self, msg: VaultImportMsg, cx: &mut Cx<Self>) {
        match msg {
            // (Off while an import runs, whose items are places in this list: pressed in the
            // frame Import was, it still comes.)
            VaultImportMsg::Reload if self.importing.is_some() => {}
            // (Nor is the store read twice at once: pressed again before the button is drawn
            // off, or before the read `new` asks for. That one waits too, but isn't under way.)
            VaultImportMsg::Reload if self.loading && self.reads > 0 => {}
            VaultImportMsg::Reload => self.reload(cx),
            VaultImportMsg::Tick => {
                if self.loading {
                    self.phase += 0.25;
                    if self.phase >= WORDS_STAND
                        && let Some(answer) = self.answer.take()
                    {
                        self.message(VaultImportMsg::Loaded(self.reads, answer), cx);
                    }
                    // (Nothing is drawn of the wait before its words are: the ticks
                    // till then change nothing to see.)
                    if self.phase >= WORDS_AFTER {
                        cx.invalidate();
                    }
                }
            }
            // (The answer to no read under way: the list stays. So it does all through an
            // import, which starts only once the store has answered.)
            VaultImportMsg::Loaded(read, _) if !self.loading || read != self.reads => {}
            // (Come while the wait's words had only just been put up: kept till they
            // have stood their half second.)
            VaultImportMsg::Loaded(_, answer) if (WORDS_AFTER..WORDS_STAND).contains(&self.phase) => self.answer = Some(answer),
            VaultImportMsg::Loaded(_, Ok(mut items)) => {
                self.read(cx);
                // (By name, as a list to find something in is: the store gives them
                // newest first, "Stripe staging 3000" over "Backblaze internal 2999".)
                items.sort_by_cached_key(|i| (i.title.to_lowercase(), i.vault_name.to_lowercase()));
                self.haystacks = items.iter().map(haystack).collect();
                let mut vaults: Vec<&str> = items.iter().map(|i| i.vault_name.as_str()).collect();
                vaults.sort_by_cached_key(|&name| (name.to_lowercase(), name));
                vaults.dedup();
                self.vaults = vaults.into_iter().map(str::to_owned).collect();
                self.vault_idx = 0;
                self.items = items;
                self.renarrow(cx);
            }
            VaultImportMsg::Loaded(_, Err(e)) => {
                self.read(cx);
                self.error = Some(olo_kit::tr!("Couldn’t read your password store: {}", e));
                cx.invalidate();
            }
            // (Both are off while an import runs.)
            VaultImportMsg::Narrowed | VaultImportMsg::SelectVault(_) if self.importing.is_some() => {}
            VaultImportMsg::Narrowed => self.renarrow(cx),
            VaultImportMsg::SelectVault(i) => {
                self.vault_idx = i;
                self.renarrow(cx);
            }
            VaultImportMsg::SelectionChanged | VaultImportMsg::Sorted => {
                self.selection_changed();
                cx.invalidate();
            }
            VaultImportMsg::ImportSelected => self.import_selected(cx),
            VaultImportMsg::Policy(change) => {
                if matches!(change, crate::vault_key::Change::Use(_)) {
                    let selected = self.selected_places();
                    let [place] = selected.as_slice() else { return };
                    self.chosen_key = Some(*place);
                }
                if let Some(choice) = &mut self.choice {
                    choice.change(change);
                    cx.invalidate();
                }
            }
            VaultImportMsg::Share(share) => {
                self.share = share;
                cx.invalidate();
            }
            VaultImportMsg::Progress(i, came) => {
                let Some(batch) = &mut self.importing else { return };
                match came {
                    Ok(Landed { item, lost, keeps }) => {
                        batch.landed.insert(i);
                        if lost != Lost::default() {
                            batch.incomplete.push((item.title.clone(), lost));
                            batch.keeps = keeps;
                        }
                        (self.on_imported)(*item, lost.said());
                    }
                    Err(why) => batch.failed.push((i, why)),
                }
                cx.invalidate();
            }
            VaultImportMsg::ImportEnded => self.import_ended(cx),
            VaultImportMsg::StopImport => {
                if let Some(batch) = &self.importing {
                    batch.stop.store(true, Ordering::SeqCst);
                    cx.invalidate();
                }
            }
            VaultImportMsg::Told(to) => self.told(to, cx),
            VaultImportMsg::Laid(rest) => {
                let was = self.list_tall();
                self.rest = rest;
                if self.list_tall() != was {
                    cx.invalidate();
                }
            }
            VaultImportMsg::Cancel => cx.close_window(),
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let list_tall = self.list_tall();
        let chosen = self.list.state().selected.len();
        let busy = self.importing.is_some();

        let cols = if self.items.iter().any(|item| !item.tags.is_empty()) {
            vec![Column::new("Item", 180.0), Column::new("Vault", 100.0), Column::new("Username", 150.0), Column::new("Tags", 130.0)]
        } else {
            vec![Column::new("Item", 250.0), Column::new("Vault", 120.0), Column::new("Username", 190.0)]
        };
        let cols = crate::fit_titles(cols, 0, 140.0);
        // (The rows found, in the order of the title clicked: by name, by vault, by username,
        // an item with none last.)
        let (items, shown) = (&self.items, &self.shown);
        self.list.sort_rows(cx, shown.len(), |row, column| {
            let item = &items[shown[row]];
            match column {
                0 => crate::sort_text(&item.title),
                1 => crate::sort_text(&item.vault_name),
                3 => crate::sort_text(item.tags.join(", ")),
                _ => crate::sort_text(item.username.as_deref().unwrap_or_default()),
            }
        });
        let table = ColumnListView::new(cx, "armada-vault-import", &self.list, cols, self.shown.len(), move |this: &Self, cell: &mut Cell, g: &mut Painter| {
            let Some(item) = this.shown.get(this.list.app_row(cell.row)).and_then(|&i| this.items.get(i)) else { return };
            let p = theme::palette();
            let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
            match cell.column {
                0 if item.id.trim().is_empty() => cell.text_with(g, format!("{} · {}", olo_kit::words::tr("Unavailable"), item.title), style::ui_font(FontWeight::NORMAL), quiet),
                0 => cell.text(g, item.title.clone()),
                3 => cell.text_with(g, item.tags.join(", "), style::ui_font(FontWeight::NORMAL), quiet),
                1 => cell.text_with(g, item.vault_name.clone(), style::ui_font(FontWeight::NORMAL), quiet),
                2 => cell.text_with(g, item.username.clone().unwrap_or_else(|| "—".into()), style::ui_font(FontWeight::NORMAL), quiet),
                _ => {}
            }
        })
        .type_select(|this: &Self, row| this.shown.get(this.list.app_row(row)).and_then(|&i| this.items.get(i)).map(|i| i.title.clone()).unwrap_or_default().into())
        .empty_text(if self.loading {
            ""
        } else if self.items.is_empty() {
            "Your password store has no items, or isn’t unlocked."
        } else {
            "Nothing matches."
        })
        .on_select(cx.msg(VaultImportMsg::SelectionChanged))
        .on_sort(cx.msg(VaultImportMsg::Sorted))
        .on_open(cx.msg_with(|_: &usize| VaultImportMsg::ImportSelected));

        let mut vault_opts: Vec<SharedString> = vec!["All Vaults".into()];
        vault_opts.extend(self.vaults.iter().map(|v| SharedString::from(v.clone())));
        // (As wide as its longest vault's name asks, within reason: never cut.)
        let vault_w = (self.vaults.iter().map(|v| v.chars().count()).max().unwrap_or(0).max(10) as f32 * 8.0 + 48.0).min(240.0);

        // A list already there (with rows or without: a store that was locked, a read
        // that failed) stays through the first half second of reading the store again
        // (Reload): one that answers at once changes only the rows that changed, where
        // the list and its header went and came back.
        let shows_list = !self.loading || (self.phase < WORDS_AFTER && self.listed_once);
        // (What the list holds, under it. While the store is read, and where it has
        // nothing, the list's own place says so: said here too, it was said twice. And
        // how many are chosen is the button's to say, "Import 4 Items".)
        let all = olo_kit::words::count(self.items.len() as u64, "1 item", "{n} items");
        let said = match (&self.importing, !shows_list, self.shown.len(), self.items.len()) {
            (Some(batch), ..) => olo_kit::tr!("Importing {} of {}…", (batch.done() + 1).min(batch.items.len()), batch.items.len()),
            (None, true, ..) | (None, _, _, 0) => String::new(),
            (None, _, shown, n) if shown == n => all,
            (None, _, shown, _) => olo_kit::tr!("{} of {}", shown, all),
        };

        let import_label = match chosen {
            0 | 1 => olo_kit::words::tr("Import").to_owned(),
            n => olo_kit::words::count(n as u64, "Import 1 Item", "Import {n} Items"),
        };
        let mut actions = div().flex().flex_row().items_center().justify_between().gap(px(m::SPACING)).w_full().child(StringView::new(said).small(true).dim(true).cut(true).height(m::LABEL_ROW));
        // (Stop waits, once pressed, for the item under way to end.)
        actions = actions.child(if let Some(batch) = &self.importing {
            Button::new("Stop").enabled(!batch.stop.load(Ordering::SeqCst)).on_click(first_click(cx.msg(VaultImportMsg::StopImport)))
        } else {
            Button::new(import_label).default(chosen > 0 && !self.loading).enabled(chosen > 0 && !busy && !self.loading).on_click(first_click(cx.msg(VaultImportMsg::ImportSelected)))
        });

        // While the store is read, its list's place says so as the app says anything that
        // is being made: the words a third of the way down, a busy bar under them.
        // (They were one grey line in the middle of the list, with nothing moving: a
        // wait that may be the person's own, for Passwords' question, looked like a
        // hang, and Passwords' window came up across the line.) Not in the first half
        // second, when the well is bare: a store that answers at once isn't announced.
        // (The list itself isn't drawn till there is one: its header came, went with
        // the words, and came again.)
        let listed = if shows_list {
            table.into_element()
        } else if self.phase < WORDS_AFTER {
            crate::armada_blank_well()
        } else {
            let bar = div().w(px(200.0)).child(olo_kit::widgets::StatusBar::busy(self.phase).color(crate::host_wizard::neutral_bar_color())).into_element();
            crate::armada_empty_well_with("passwords", "Reading Your Password Store", "If Passwords asks, allow it there.", true, 300.0, vec![bar])
        };

        let mut store_box = BBox::new("From Your Password Store")
            .child(
                div().flex().flex_row().items_center().gap(px(m::SPACING)).w_full().child(div().flex_1().min_w_0().child(TextControl::new(cx, &self.search).label("Search:"))).child(
                    MenuField::new("armada-vault-import-vault", vault_opts, self.vault_idx)
                        .width(vault_w)
                        .enabled(!self.loading && !busy && !self.vaults.is_empty())
                        .on_change(cx.msg_with(|i: &usize| VaultImportMsg::SelectVault(*i))),
                ),
            )
            .child(div().h(px(list_tall)).w_full().child(listed));
        if let Some(choice) = self.choice {
            let divider = olo_kit::widgets::divider_for(&["Key Use:", "Sharing:"]);
            store_box = store_box.child(choice.controls(cx, VaultImportMsg::Policy, divider, !busy, chosen == 1));
        } else if self.to.reach == VaultReach::Selective {
            store_box = store_box.child(CheckBox::new("Share with project’s agents", self.share).enabled(!busy).on_toggle(cx.msg_with(|v: &bool| VaultImportMsg::Share(*v))));
        }
        let store_box = store_box.child(actions);

        // (Who can use it, said before anything is chosen, and under it what an older host
        // leaves out: until the card says so of what was imported.)
        let card = self.incomplete_card(cx);
        let less = if card.is_none() { self.to.keeps.before(self.to.host.as_deref()) } else { None };
        let mut col = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .on_window_key_down(cx.listener(|_, e: &olo_kit::KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    cx.close_window();
                }
            }))
            .on_bounds_changed(cx.msg_with(move |b: &Bounds<Pixels>| VaultImportMsg::Laid(f32::from(b.size.height) - list_tall)))
            .child(StringView::new(self.to.reach.importing()).wrap(true))
            .children(less.map(|less| StringView::new(less).wrap(true)))
            .child(store_box);
        for err in self.error.iter().chain(self.ended.iter().filter_map(|ended| ended.failed.as_ref())) {
            col = col.child(inline_error(err.clone()));
        }
        col = col.children(card);
        // (With nothing left to import, Return closes the window: it doesn't import again.)
        let buttons = button_row()
            .child(Button::new("Reload").enabled(!self.loading && !busy).on_click(cx.msg(VaultImportMsg::Reload)))
            .child(Button::new("Close").default(self.ended.is_some() && chosen == 0).on_click(cx.msg(VaultImportMsg::Cancel)));

        crate::dialog_csd_wrap(olo_kit::words::tr("Import into the Vault"), "vault-import-border", col.child(buttons).into_element(), cx)
    }
}

impl VaultImportDialog {
    /// How tall the store's list is: less where the card is under it and the screen hasn't
    /// room for both.
    fn list_tall(&self) -> f32 {
        let card = self.ended.as_ref().is_some_and(|ended| !ended.incomplete.is_empty());
        let bar = if crate::is_standalone_csd_env() { crate::CSD_BAR_HEIGHT } else { 0.0 };
        if card { (olo_kit::screen_room() - bar - self.rest).floor().clamp(LIST_LEAST, LIST_TALL) } else { LIST_TALL }
    }

    /// The items the last import left something out of, what of each, and how to bring the
    /// rest.
    fn incomplete_card(&self, cx: &mut Cx<Self>) -> Option<Element> {
        let ended = self.ended.as_ref().filter(|ended| !ended.incomplete.is_empty())?;
        let n = ended.incomplete.len();
        let lost_w = crate::vault_tab::column_width(ended.incomplete.iter().map(|(_, lost)| lost.listed()));
        let cols = crate::fit_titles(vec![Column::new("Item", CARD_COLUMNS - lost_w), Column::new("Left Out", lost_w)], 0, 140.0);
        let rows = ColumnListView::new(cx, "armada-vault-incomplete", &ended.list, cols, n, |this: &Self, cell: &mut Cell, g: &mut Painter| {
            let Some((title, lost)) = this.ended.as_ref().and_then(|ended| ended.incomplete.get(cell.row)) else { return };
            match cell.column {
                0 => cell.text(g, title.clone()),
                _ => cell.text(g, lost.listed()),
            }
        });
        let said = StringView::new(ended.keeps.after(self.to.host.as_deref())).small(true).dim(true).wrap(true);
        let body = vec![div().w_full().h(px(list_height(n.min(CARD_ROWS), m::LIST_ROW, true))).child(rows).into_element(), said.into_element()];
        let title = olo_kit::words::count(n as u64, "1 Item Is Incomplete", "{n} Items Are Incomplete");
        Some(crate::beos_alert_card_opt("vault-import-incomplete", "info", theme::palette().keyboard_navigation, title, body, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pins::pin_files::tests::in_a_home_of_its_own;
    use crate::projects::test_host::{WAIT, ask, serve};
    use olo_armada_proto::Request;
    use olo_kit_base::commands::UiNode;
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::sync::mpsc::Receiver;

    fn item(title: &str, vault: &str, user: Option<&str>, url: Option<&str>) -> OpItemOverview {
        OpItemOverview { tags: vec![], id: title.to_lowercase(), title: title.into(), vault_name: vault.into(), category: "LOGIN".into(), username: user.map(Into::into), url: url.map(Into::into) }
    }

    /// The dialog as `new` makes it, without its ask of the person's password store: a test
    /// gives it the list as the store would.
    fn dialog(to: Target, on_imported: OnVaultImported, cx: &mut Cx<VaultImportDialog>) -> VaultImportDialog {
        VaultImportDialog {
            choice: (to.reach == VaultReach::Keys).then(crate::vault_key::Choice::new),
            to,
            host_changes: 0,
            tree_id: "t".into(),
            chosen_key: None,
            share: true,
            search: cx.new_view(|_| TextField::new()),
            items: Vec::new(),
            haystacks: Vec::new(),
            vaults: Vec::new(),
            vault_idx: 0,
            shown: Vec::new(),
            list: ListModel::new(true),
            loading: true,
            reads: 0,
            stop_listing: Default::default(),
            phase: 0.0,
            tick: None,
            answer: None,
            listed_once: false,
            importing: None,
            ended: None,
            rest: 0.0,
            error: None,
            on_imported,
        }
    }

    fn open_dialog(to: Target, items: Vec<OpItemOverview>) -> WindowHandle<VaultImportDialog> {
        let options = WindowOptions::new("Import into the Vault", 640.0, 480.0).fits_content();
        let window = olo_kit::open_window(options, move |cx| dialog(to, Arc::new(|_, _| {}), cx));
        ask(&window, move |dialog, cx| dialog.message(VaultImportMsg::Loaded(0, Ok(items)), cx));
        window
    }

    fn conn_to(sock: PathBuf) -> Arc<ArmadaConn> {
        let user = olo_armada_proto::UserIdentity { handle: "dana".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT })
    }

    fn nowhere(dir: &crate::test_dir::TestDir, reach: VaultReach, keeps: Keeps) -> Target {
        Target { conn: conn_to(dir.join("nowhere.sock")), host: None, reach, keeps }
    }

    /// A host that takes every import: whole, or as one from before whole imports does. It
    /// refuses an item titled Refused.
    fn host(sock: PathBuf, whole: bool) -> (Arc<ArmadaConn>, Receiver<Request>) {
        host_after(sock, whole, |_| {})
    }

    /// [`host`], which does `first` before it answers a request.
    fn host_after(sock: PathBuf, whole: bool, first: impl Fn(&Request) + Send + Sync + 'static) -> (Arc<ArmadaConn>, Receiver<Request>) {
        let landed = |title: &str| {
            Ok(ResponseData::VaultItem(
                serde_json::from_value(serde_json::json!({ "item_id": title, "tree_id": "t", "title": title, "category": "LOGIN", "created_by": "dana", "created_at": 0, "updated_at": 0 })).unwrap(),
            ))
        };
        let answer = move |req: &Request| match req {
            Request::VaultFilePart { .. } | Request::VaultImportWhole { .. } if !whole => Err(("invalid_json".into(), "unknown variant `vault_import_whole`".into())),
            Request::VaultFilePart { .. } | Request::VaultUploadsDrop { .. } => Ok(ResponseData::Ok),
            Request::VaultImportWhole { item, .. } if item.title == "Refused" => Err(("vault_full".into(), "The Vault is full.".into())),
            Request::VaultImportWhole { item, .. } => landed(&item.title),
            Request::VaultImport { title, .. } => landed(title),
            _ => Err(("not_here".into(), "not in this test".into())),
        };
        let asked = serve(&sock, move |req| {
            first(req);
            answer(req)
        });
        (conn_to(sock), asked)
    }

    /// The person's password store: an `op` that gives each item put in it. The test runs
    /// in a process of its own, whose `op` it is.
    struct Store(PathBuf);

    impl Store {
        fn new(home: &std::path::Path) -> Self {
            use std::os::unix::fs::PermissionsExt as _;
            let op = home.join("op");
            // (`item list …`, which adds a line to the file `lists`; `item get ID …`; and `read
            // --no-newline op://…`, which leaves the file `read`. Each of the last two waits on
            // its pipe, `held-item` or `held-read`, where there is one.)
            let script = format!(
                "#!/bin/sh\ncd '{}' || exit 1\nif [ \"$2\" = list ]; then echo >> lists; [ -p held-list ] && exec cat held-list; exec cat list.json; fi\n[ \"$1\" = read ] && : > read\n[ -p \"held-$1\" ] && exec cat \"held-$1\"\ncase \"$1\" in item) exec cat \"$3.json\" ;; read) printf abc ;; esac\n",
                home.display()
            );
            std::fs::write(&op, script).unwrap();
            std::fs::set_permissions(&op, std::fs::Permissions::from_mode(0o755)).unwrap();
            // SAFETY: the process is this test's alone, with no window up yet.
            unsafe { std::env::set_var("OLO_ARMADA_OP_BIN", &op) };
            Store(home.to_owned())
        }

        /// Item `title` as the store gives it whole.
        fn put(&self, title: &str, file: bool, section: bool, tags: &[&str]) {
            let field = |section: bool| if section { serde_json::json!({ "id": "s", "label": "Production" }) } else { serde_json::Value::Null };
            let files = if file { serde_json::json!([{ "id": "f1", "name": "a.key", "size": 3 }]) } else { serde_json::json!([]) };
            let item = serde_json::json!({
                "id": title.to_lowercase(), "title": title, "vault": { "id": "v1", "name": "Work" }, "category": "LOGIN", "tags": tags, "files": files,
                "fields": [{ "id": "password", "label": "password", "purpose": "PASSWORD", "type": "CONCEALED", "value": "p", "section": field(section) }]
            });
            std::fs::write(self.0.join(format!("{}.json", title.to_lowercase())), item.to_string()).unwrap();
        }

        /// The next attachment read waits for the pipe this gives once it is asked for.
        fn hold(&self) -> Receiver<std::fs::File> {
            self.hold_next("read")
        }

        /// The next `op item` or `op read` waits for the pipe this gives once it is asked for.
        fn hold_next(&self, what: &str) -> Receiver<std::fs::File> {
            let held = self.0.join(format!("held-{what}"));
            if !held.exists() {
                assert!(std::process::Command::new("mkfifo").arg(&held).status().unwrap().success());
            }
            let (tx, rx) = std::sync::mpsc::channel();
            // (Opened to write once `op` reads it.)
            std::thread::spawn(move || tx.send(std::fs::File::options().write(true).open(held).unwrap()));
            rx
        }
    }

    fn message(window: &WindowHandle<VaultImportDialog>, msg: VaultImportMsg) {
        ask(window, move |dialog, cx| dialog.message(msg, cx));
    }

    fn select(window: &WindowHandle<VaultImportDialog>, rows: std::ops::Range<usize>) {
        ask(window, move |dialog, cx| {
            dialog.list.state_mut().selected = rows.collect();
            dialog.message(VaultImportMsg::SelectionChanged, cx);
        });
    }

    fn selected(window: &WindowHandle<VaultImportDialog>) -> Vec<String> {
        ask(window, |dialog, _| dialog.selected().into_iter().map(|i| i.title).collect())
    }

    fn ended(window: &WindowHandle<VaultImportDialog>) {
        olo_kit::lint::until_drawn(window, "the import to end", |dialog, _| dialog.importing.is_none());
    }

    fn button(window: &WindowHandle<VaultImportDialog>, name: &str) -> Option<UiNode> {
        ask(window, |_, _| ());
        olo_kit::lint::nodes(window).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name))
    }

    #[test]
    fn closing_import_stops_a_stalled_password_store_list() {
        use std::os::fd::AsRawFd as _;
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::closing_import_stops_a_stalled_password_store_list") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let store = Store::new(&home);
        for tab in [false, true] {
            let held = store.hold_next("list");
            let window = open_dialog(Target { conn: conn_to(home.join("unused.sock")), host: None, reach: VaultReach::Keys, keeps: Keeps::Whole }, Vec::new());
            message(&window, VaultImportMsg::Reload);
            let mut pipe = held.recv_timeout(WAIT).expect("the store started listing");
            pipe.write_all(b"[").unwrap();
            window.update(move |dialog, cx| {
                if tab {
                    cx.request_close();
                } else {
                    dialog.message(VaultImportMsg::Cancel, cx);
                }
            });
            // The writer sees POLLERR when the last reader closes the pipe.
            let mut fd = libc::pollfd { fd: pipe.as_raw_fd(), events: 0, revents: 0 };
            // SAFETY: the pipe owns the descriptor throughout this call.
            assert_eq!(unsafe { libc::poll(&mut fd, 1, 10_000) }, 1, "the store kept reading after the dialog closed (tab {tab})");
            assert_ne!(fd.revents & libc::POLLERR, 0);
        }
    }

    #[test]
    fn a_denied_passwords_import_explains_the_refusal_and_preserves_other_failures() {
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::a_denied_passwords_import_explains_the_refusal_and_preserves_other_failures") else { return };
        let _store = Store::new(&home);
        let _lint = olo_kit::lint::Lint::new();
        let window = open_dialog(Target { conn: conn_to(home.join("unused.sock")), host: None, reach: VaultReach::Keys, keeps: Keeps::Whole }, Vec::new());
        for (line, denied) in [
            ("[ERROR] 2026/12/12 14:25:31 Passwords: not allowed for this account", false),
            ("[ERROR] 2026/12/99 14:25:31 Passwords: not allowed", false),
            ("[ERROR] 2026/12/12 14:25:31 Passwords: not allowed", true),
        ] {
            std::fs::write(home.join("op"), format!("#!/bin/sh\nprintf '%s\\n' '{line}' >&2\nexit 1\n")).unwrap();
            message(&window, VaultImportMsg::Reload);
            olo_kit::lint::until_drawn(&window, "the store to refuse the listing", |dialog, _| !dialog.loading);
            let (error, empty) = ask(&window, |dialog, _| (dialog.error.clone().unwrap(), dialog.shown.is_empty()));
            assert!(empty);
            if denied {
                assert!(error.contains(olo_kit::words::tr("Passwords didn’t allow this request.")));
                assert!(!error.contains("[ERROR]") && !error.contains("`op` failed"));
            } else {
                assert!(error.contains(line));
            }
        }
        window.close();
    }

    #[test]
    fn an_oversized_password_store_list_offers_no_partial_import() {
        use std::io::Read as _;
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::an_oversized_password_store_list_offers_no_partial_import") else { return };
        let _lint = olo_kit::lint::Lint::new();
        Store::new(&home).put("Alpha", false, false, &[]);
        // A valid list followed by spaces. A reader that parses the first
        // 64 MiB alone would offer Alpha for import.
        let first = br#"[{"id":"alpha","title":"Alpha","vault":{"name":"Work"}}]"#;
        let mut listing = std::fs::File::create(home.join("list.json")).unwrap();
        listing.write_all(first).unwrap();
        let mut padding = std::io::repeat(b' ').take((64 << 20) + 1 - first.len() as u64);
        std::io::copy(&mut padding, &mut listing).unwrap();
        drop(listing);
        let (conn, asked) = host(home.join("d.sock"), true);
        let window = open_dialog(Target { conn, host: None, reach: VaultReach::Keys, keeps: Keeps::Whole }, Vec::new());
        message(&window, VaultImportMsg::Reload);
        olo_kit::lint::until_drawn(&window, "the listing to finish", |dialog, _| !dialog.loading);
        assert!(
            ask(&window, |dialog, _| dialog.error.as_ref().is_some_and(|why| why.contains(olo_kit::tr!("The item list exceeds 64 MB. Nothing was imported."))) && dialog.shown.is_empty()),
            "the oversized list was accepted"
        );
        select(&window, 0..1);
        assert!(!button(&window, "Import").unwrap().enabled);
        message(&window, VaultImportMsg::ImportSelected);
        ended(&window);
        assert!(asked.try_recv().is_err());
        window.close();
    }

    #[test]
    fn the_import_menu_lists_each_vault_once_and_keeps_distinct_spellings() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("import-names");
        let items = [("Alpha", "Work"), ("Beta", "work"), ("Gamma", "Work")].map(|(title, vault)| item(title, vault, None, None));
        let window = open_dialog(nowhere(&dir, VaultReach::Keys, Keeps::Whole), items.into());
        let all = olo_kit::words::tr("All Vaults");
        let field = olo_kit::lint::nodes(&window).into_iter().find(|n| n.role == "ComboBox" && n.value.as_deref() == Some(all)).expect("vault menu");
        let at = olo_kit::point(px(field.x + field.width / 2.), px(field.y + field.height / 2.));
        ask(&window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
        for down in [true, false] {
            ask(&window, move |_, cx| cx.headless_button(at, olo_kit::MouseButton::Left, down)).recv_timeout(WAIT).unwrap();
        }
        let choices = ask(&window, |_, cx| {
            olo_kit::menu::open_menus(cx)
                .into_iter()
                .flat_map(|m| m.items)
                .filter_map(|i| match i {
                    olo_kit::MenuItem::Action(a) => Some(a.label.to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        window.close();
        assert_eq!(choices, [all, "Work", "work"]);
    }

    #[test]
    fn key_use_stays_with_the_selected_source_vault() {
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::key_use_stays_with_the_selected_source_vault") else { return };
        let _lint = olo_kit::lint::Lint::new();
        Store::new(&home).put("Alpha", false, false, &[]);
        let (conn, asked) = host(home.join("d.sock"), true);
        let items = ["Personal", "Work"].map(|vault| item("Alpha", vault, None, None));
        let window = open_dialog(Target { conn, host: None, reach: VaultReach::Keys, keeps: Keeps::Whole }, items.into());
        select(&window, 0..1);
        message(&window, VaultImportMsg::Policy(crate::vault_key::Change::Use(1)));
        select(&window, 1..2);
        window.update(|dialog, cx| dialog.message(VaultImportMsg::ImportSelected, cx));
        let Request::VaultImportWhole { options: Some(options), .. } = asked.recv_timeout(WAIT).unwrap() else { panic!("missing whole import") };
        window.close();
        assert_eq!(options.key_use, None, "Work inherited Personal's key use");
        assert_eq!(options.sharing, Some(olo_armada_proto::VaultSharing::Off));
    }

    /// An import stopped, or whose window is closed, while an item or its attachment is read
    /// from the store ends then, though the store never says another word, and sends the host
    /// none of that item; and the attachments of one the host refuses are let go of. (Faults:
    /// both ended the batch only between items: the item under way was still read whole, sent
    /// and put in the Vault, after the person had stopped it; a store that stopped answering
    /// left the dialog with everything in it off, Stop too; and the host held a refused
    /// item's attachments for minutes, with no room for the next one's.)
    #[test]
    fn an_import_stopped_or_closed_sends_nothing_of_the_item_under_way() {
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::an_import_stopped_or_closed_sends_nothing_of_the_item_under_way") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let store = Store::new(&home);
        store.put("Deploy", true, false, &[]);
        let (conn, asked) = host(home.join("d.sock"), true);

        store.put("Refused", true, false, &[]);
        let window = open_dialog(Target { conn: conn.clone(), host: None, reach: VaultReach::Keys, keeps: Keeps::Whole }, vec![item("Refused", "Work", None, None)]);
        select(&window, 0..1);
        message(&window, VaultImportMsg::ImportSelected);
        ended(&window);
        window.close();
        let sent: Vec<_> = asked.try_iter().collect();
        assert!(
            matches!(sent.as_slice(), [Request::VaultFilePart { upload, .. }, Request::VaultImportWhole { .. }, Request::VaultUploadsDrop { uploads }] if uploads == std::slice::from_ref(upload)),
            "{sent:?}"
        );

        for (what, close) in [("read", false), ("read", true), ("item", false), ("item", true)] {
            let to = Target { conn: conn.clone(), host: None, reach: VaultReach::Keys, keeps: Keeps::Whole };
            let window = open_dialog(to, vec![item("Deploy", "Work", None, None)]);
            let held = store.hold_next(what);
            select(&window, 0..1);
            message(&window, VaultImportMsg::ImportSelected);
            // (A byte of it comes, and nothing more: held till the import has ended.)
            let mut pipe = held.recv_timeout(WAIT).expect("it is read");
            pipe.write_all(b"a").unwrap();
            if close {
                window.update(|dialog, cx| dialog.message(VaultImportMsg::Cancel, cx));
            } else {
                message(&window, VaultImportMsg::StopImport);
            }
            // (The import lets go of the connection as it ends, the window as it goes.)
            let until = std::time::Instant::now() + WAIT;
            let held_by = if close { 1 } else { 2 };
            while Arc::strong_count(&conn) > held_by {
                assert!(std::time::Instant::now() < until, "{what}, closed: {close}: the import never ended");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            drop(pipe);
            std::fs::remove_file(home.join(format!("held-{what}"))).unwrap();
            assert_eq!(asked.try_iter().count(), 0, "{what}, closed: {close}: the host was sent some of it");
            if !close {
                ended(&window);
                assert_eq!(selected(&window), ["Deploy"], "what Stop left isn't selected");
                window.close();
            }
        }
    }

    /// A host that says it keeps everything and turns out to be older is sent what it takes,
    /// and what each item lost is listed when the import ends, the first's too, with what
    /// failed. The host updated meanwhile, the list stays, what to do about it follows, and
    /// the next import goes whole, on the connection the host has by then. (Faults: a line
    /// for each item, which the next took the place of; the window closed on the last, or
    /// was left saying an update was needed that had been made; and it went on asking the
    /// connection it opened with.)
    #[test]
    fn what_an_import_left_out_stays_listed_until_the_next() {
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::what_an_import_left_out_stays_listed_until_the_next") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let store = Store::new(&home);
        store.put("Alpha", true, true, &["release"]);
        store.put("Gamma", false, false, &["work"]);
        let (older, _older_asked) = host(home.join("older.sock"), false);
        let to = Target { conn: older, host: Some("Lab".into()), reach: VaultReach::Project, keeps: Keeps::Whole };
        let window = open_dialog(to, ["Alpha", "Beta", "Gamma"].map(|title| item(title, "Work", None, None)).into());
        select(&window, 0..3);
        message(&window, VaultImportMsg::ImportSelected);
        ended(&window);
        // (Read at the height the window asked for: its list has less room till it has it.)
        let said = || {
            olo_kit::lint::settle(&window);
            olo_kit::lint::nodes(&window)
        };
        let shows = |nodes: &[UiNode], words: &str| nodes.iter().any(|n| [&n.name, &n.value].iter().any(|t| t.as_deref().is_some_and(|t| t.contains(words))));
        let listed = |nodes: &[UiNode]| nodes.iter().filter(|n| n.role == "Row").filter_map(|n| n.name.clone()).filter(|n| n.contains("ttachments") || n.contains("Tags")).collect::<Vec<_>>();
        let nodes = said();
        assert!(shows(&nodes, "2 Items Are Incomplete") && shows(&nodes, "“Beta” was not imported"), "{:?}", nodes.iter().map(|n| (&n.name, &n.value)).collect::<Vec<_>>());
        let rows = listed(&nodes);
        assert!(matches!(rows.as_slice(), [a, c] if a.contains("Alpha") && a.contains("Attachments, sections and tags") && c.contains("Gamma") && c.contains("Tags")), "{rows:?}");
        assert!(!nodes.iter().any(|n| n.name.as_deref() == Some(olo_kit::words::tr("Scroll Right"))), "the card's list scrolls sideways, its bar over the rows");
        assert!(shows(&nodes, "To bring the rest, update Olo on Lab and import again. That adds new items, so remove the incomplete ones."));
        assert_eq!(selected(&window), ["Beta"], "only what failed is to be tried again");

        store.put("Beta", true, true, &["work"]);
        let (updated, asked) = host(home.join("updated.sock"), true);
        message(&window, VaultImportMsg::Told(Target { conn: updated, host: Some("Lab".into()), reach: VaultReach::Keys, keeps: Keeps::Whole }));
        let nodes = said();
        assert_eq!(listed(&nodes), rows, "the list went with the host's update");
        assert!(shows(&nodes, "This host can keep everything now."), "the update isn't said");
        window.update(|dialog, cx| dialog.message(VaultImportMsg::ImportSelected, cx));
        let sent = loop {
            match asked.recv_timeout(WAIT).expect("the import comes on the new connection") {
                Request::VaultImportWhole { item, files, .. } => break (item.title, item.fields[0].section.clone(), files.len()),
                Request::VaultFilePart { .. } => {}
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(sent, ("Beta".into(), Some("Production".into()), 1));
    }

    /// An import failure selects its own row even if another vault uses
    /// the same ID. A missing ID cannot identify anything to import.
    #[test]
    fn only_identified_items_can_be_imported_and_only_failures_stay_selected() {
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::only_identified_items_can_be_imported_and_only_failures_stay_selected") else { return };
        let _lint = olo_kit::lint::Lint::new();
        Store::new(&home).put("Refused", false, false, &[]);
        let (conn, asked) = host(home.join("d.sock"), true);
        let items = [
            OpItemOverview { id: "refused".into(), ..item("Alpha", "Personal", None, None) },
            OpItemOverview { id: "refused".into(), ..item("Beta", "Work", None, None) },
            OpItemOverview { id: String::new(), ..item("Gamma", "Work", None, None) },
        ];
        let window = open_dialog(Target { conn, host: None, reach: VaultReach::Keys, keeps: Keeps::Whole }, items.into());
        select(&window, 2..3);
        assert!(!button(&window, "Import").unwrap().enabled, "Gamma has no ID");
        message(&window, VaultImportMsg::ImportSelected);
        ended(&window);
        assert!(asked.try_recv().is_err());
        select(&window, 1..3);
        message(&window, VaultImportMsg::ImportSelected);
        ended(&window);
        assert_eq!(asked.try_iter().filter(|m| matches!(m, Request::VaultImportWhole { .. })).count(), 1);
        assert_eq!(selected(&window), ["Beta"]);
        window.close();
    }

    /// Stop leaves selected what isn't in the Vault, what failed and what wasn't reached,
    /// and Import and Stop, which stand in one place, each take one click of a double
    /// click. (Faults: only what failed was selected, and the untried were to be found
    /// again by hand; and the second click of a double click on Stop started the import
    /// again, or on Import stopped it.)
    #[test]
    fn stop_leaves_the_rest_selected_and_a_double_click_on_it_imports_nothing() {
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::stop_leaves_the_rest_selected_and_a_double_click_on_it_imports_nothing") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let store = Store::new(&home);
        store.put("Alpha", false, false, &[]);
        store.put("Gamma", true, false, &[]);
        // (Held at the host with Gamma's attachment, whose answer Stop waits for.)
        let ((came, comes), (go, goes)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let goes = std::sync::Mutex::new(goes);
        let (conn, asked) = host_after(home.join("d.sock"), true, move |req| {
            if matches!(req, Request::VaultFilePart { .. }) {
                let _ = came.send(());
                let _ = goes.lock().unwrap().recv_timeout(WAIT);
            }
        });
        let window = open_dialog(Target { conn, host: None, reach: VaultReach::Keys, keeps: Keeps::Whole }, ["Alpha", "Beta", "Gamma", "Omega"].map(|title| item(title, "Work", None, None)).into());
        select(&window, 0..4);
        // The press and release that are click `count` of a quick run, on `at`.
        let click = |at: olo_kit::Point<Pixels>, count: usize| {
            for down in [true, false] {
                ask(&window, move |_, cx| cx.headless_clicks(at, olo_kit::MouseButton::Left, down, Default::default(), count)).recv_timeout(WAIT).expect("the display thread takes it");
            }
            ask(&window, |_, _| ());
        };
        let place = |n: UiNode| olo_kit::point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0));

        let at = place(button(&window, "Import 4 Items").expect("no Import"));
        click(at, 1);
        comes.recv_timeout(WAIT).expect("Gamma's attachment is sent");
        click(at, 2);
        let stop = button(&window, "Stop").expect("no Stop");
        assert!(stop.enabled, "the second click on Import stopped it");
        let at = place(stop);
        click(at, 1);
        assert!(!button(&window, "Stop").expect("Stop went before the item under way ended").enabled, "Stop can be pressed again");
        go.send(()).unwrap();
        ended(&window);
        assert_eq!(selected(&window), ["Beta", "Gamma", "Omega"], "what isn't in the Vault");
        assert!(button(&window, "Import 3 Items").is_some_and(|n| place(n).x >= at.x - px(60.0)), "Import isn't where Stop was");
        click(at, 2);
        assert!(!ask(&window, |dialog, _| dialog.importing.is_some()), "the second click on Stop imported again");
        assert_eq!(asked.try_iter().filter(|r| matches!(r, Request::VaultImportWhole { .. })).count(), 1, "the host took more than Alpha");
        window.close();
    }

    /// An item the person chose to keep from the project's agents goes to the host unshared,
    /// whatever that host has come to offer for sharing while the dialog was open. (Fault:
    /// each change of what the host offers put sharing back on, and the next Import gave a
    /// password kept private, or a key kept for release signing, to every agent.)
    #[test]
    fn a_choice_not_to_share_outlives_what_the_host_offers() {
        use crate::vault_key::Change;
        use VaultReach::{Keys, Project, Selective};
        use olo_armada_proto::VaultSharing;
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::a_choice_not_to_share_outlives_what_the_host_offers") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let store = Store::new(&home);
        store.put("Alpha", false, false, &[]);
        let (conn, asked) = host(home.join("d.sock"), true);
        let to = |reach| Target { conn: conn.clone(), host: None, reach, keeps: Keeps::Whole };
        let share = |on| VaultImportMsg::Share(on);
        let term = |i| VaultImportMsg::Policy(Change::Share(i));
        let key_use = |i| VaultImportMsg::Policy(Change::Use(i));
        // What the dialog opens on, what the person chooses there, what the host then turns
        // into, one after another, and whether Alpha goes out shared.
        type Case = (&'static str, VaultReach, Vec<VaultImportMsg>, Vec<VaultReach>, bool);
        let cases: Vec<Case> = vec![
            ("unchecked, then Key Use offered", Selective, vec![share(false)], vec![Keys], false),
            ("checked, then Key Use offered", Selective, vec![], vec![Keys], true),
            ("Not Shared, then a check box", Keys, vec![term(0)], vec![Selective], false),
            ("Shared, then a check box", Keys, vec![], vec![Selective], true),
            ("For 1 Hour, then a check box", Keys, vec![term(2)], vec![Selective], false),
            ("For 1 Hour, a check box, then Key Use again", Keys, vec![term(2)], vec![Selective, Keys], false),
            ("a signing key shared, then a check box", Keys, vec![key_use(1), term(1)], vec![Selective], false),
            ("a disabled key shared, a check box, then Key Use again", Keys, vec![key_use(4), term(1)], vec![Selective, Keys], false),
            ("unchecked, then a Vault not set up", Selective, vec![share(false)], vec![Project], false),
            ("unchecked, a Vault not set up, then Key Use", Selective, vec![share(false)], vec![Project, Keys], false),
            ("nothing to choose, then Key Use offered", Project, vec![], vec![Keys], true),
        ];
        let mut wrong = Vec::new();
        for (what, opens, chosen, then, shared) in cases {
            let window = open_dialog(to(opens), vec![item("Alpha", "Work", None, None)]);
            select(&window, 0..1);
            for msg in chosen {
                message(&window, msg);
            }
            for reach in then {
                message(&window, VaultImportMsg::Told(to(reach)));
            }
            window.update(|dialog, cx| dialog.message(VaultImportMsg::ImportSelected, cx));
            let sent = match asked.recv_timeout(WAIT).expect("the import comes") {
                Request::VaultImportWhole { options: Some(options), .. } => !matches!(options.sharing, Some(VaultSharing::Off)),
                Request::VaultImportWhole { shared, .. } => shared,
                other => panic!("{what}: {other:?}"),
            };
            if sent != shared {
                wrong.push(format!("{what}: sent shared: {sent}"));
            }
            window.close();
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The host updated while an item it could only keep part of was on its way: once the
    /// import ends, what was left out is listed, with what to do on the host as it is by
    /// then. (Fault: the card said to update a host that had been, and nothing the host sent
    /// after could change it.)
    #[test]
    fn a_host_updated_during_an_import_is_not_said_to_need_it_after() {
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::a_host_updated_during_an_import_is_not_said_to_need_it_after") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let store = Store::new(&home);
        store.put("Alpha", true, true, &[]);
        let (older, _older_asked) = host(home.join("older.sock"), false);
        let (updated, _asked) = host(home.join("updated.sock"), true);
        let window = open_dialog(Target { conn: older, host: Some("Lab".into()), reach: VaultReach::Project, keeps: Keeps::Whole }, vec![item("Alpha", "Work", None, None)]);
        let held = store.hold();
        select(&window, 0..1);
        message(&window, VaultImportMsg::ImportSelected);
        let mut pipe = held.recv_timeout(WAIT).expect("Alpha's attachment is read");
        let now = Target { conn: updated, host: Some("Lab".into()), reach: VaultReach::Keys, keeps: Keeps::Whole };
        message(&window, VaultImportMsg::Told(now.clone()));
        pipe.write_all(b"abc").unwrap();
        drop(pipe);
        ended(&window);
        message(&window, VaultImportMsg::Told(now));
        olo_kit::lint::settle(&window);
        let nodes = olo_kit::lint::nodes(&window);
        let shows = |words: &str| nodes.iter().any(|n| [&n.name, &n.value].iter().any(|t| t.as_deref().is_some_and(|t| t.contains(words))));
        assert!(shows("1 Item Is Incomplete") && shows("Attachments and sections"), "what was left out isn't listed");
        assert!(shows("This host can keep everything now.") && !shows("update Olo on Lab"), "the card's advice is the older host's");
        window.close();
    }

    /// An item with an attachment that has no name, no ID it can be read by, or another's ID,
    /// is refused whole on every host, before any of it is read or sent, and the dialog says
    /// why. (Faults: the attachment was passed over, and the item reported as imported with
    /// everything it had; and a host that keeps no attachments took the item, said to lack
    /// what the host left out alone.)
    #[test]
    fn an_item_with_a_nameless_attachment_is_refused_whole() {
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::an_item_with_a_nameless_attachment_is_refused_whole") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let _store = Store::new(&home);
        let mut wrong = Vec::new();
        let missing = "the item lists no ID it can be read by";
        let cases = [
            ("f2", "", "An attachment needs a name of one line, up to 255 characters."),
            ("", "b.key", missing),
            (" ", "b.key", missing),
            ("/", "b.key", missing),
            ("f1", "b.key", "another attachment has the same ID"),
        ];
        for (case, (id, name, why)) in cases.into_iter().enumerate() {
            let whole = serde_json::json!({
                "id": "alpha", "title": "Alpha", "vault": { "id": "v1", "name": "Work" }, "category": "LOGIN", "fields": [],
                "files": [{ "id": "f1", "name": "a.key", "size": 3 }, { "id": id, "name": name, "size": 3 }]
            });
            std::fs::write(home.join("alpha.json"), whole.to_string()).unwrap();
            for (n, (which, keeps)) in
                [("whole", Keeps::Whole), ("not set up", Keeps::NotSetUp), ("service update", Keeps::ServiceUpdate), ("older", Keeps::OlderOlo { tags: true })].into_iter().enumerate()
            {
                // The import dialog translates Olo's own refusal. The CLI
                // and the bytes in an external program's error stay intact.
                let language = if n % 2 == 0 { "en" } else { "de" };
                olo_kit::words::set(language);
                assert_eq!(olo_kit::words::current().code, language);
                let why = olo_kit::words::tr(why);
                let which = format!("{which}, {id:?}, {language}");
                let (conn, asked) = host(home.join(format!("{case}{n}.sock")), true);
                let window = open_dialog(Target { conn, host: None, reach: VaultReach::Keys, keeps }, vec![item("Alpha", "Work", None, None)]);
                select(&window, 0..1);
                window.update(|dialog, cx| dialog.message(VaultImportMsg::ImportSelected, cx));
                // (The window closes on an import with nothing to say, so what the host was
                // asked is looked at first, and once more when the import has ended.)
                let until = std::time::Instant::now() + WAIT;
                let sent = loop {
                    match asked.recv_timeout(std::time::Duration::from_millis(20)) {
                        Ok(_) => break true,
                        Err(_) if ask(&window, |dialog, _| dialog.importing.is_none()) => break asked.try_iter().next().is_some(),
                        Err(_) => assert!(std::time::Instant::now() < until, "{which}, {why}: the import never ended"),
                    }
                };
                if home.join("read").exists() {
                    std::fs::remove_file(home.join("read")).unwrap();
                    wrong.push(format!("{which}, {why}: an attachment was read"));
                }
                if sent {
                    // (Its window closes, so nothing can be asked of it.)
                    wrong.push(format!("{which}, {why}: some of the item was sent"));
                    continue;
                }
                let nodes = olo_kit::lint::nodes(&window);
                if !nodes.iter().any(|n| [&n.name, &n.value].iter().any(|t| t.as_deref().is_some_and(|t| t.contains(why)))) {
                    wrong.push(format!("{which}: the dialog doesn't say {why}"));
                }
                window.close();
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// While an import runs, Search and the vault menu are off and keep what they had, so
    /// Stop finds every item it leaves; and Search, which had the keyboard, has it again
    /// after. Nor is the list read again meanwhile, by a Reload pressed as Import was.
    /// (Fault: words typed during an import hid the items Stop was to select, and what was
    /// left was to be found again by hand.)
    #[test]
    fn search_is_off_during_an_import_so_stop_selects_all_that_is_left() {
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::search_is_off_during_an_import_so_stop_selects_all_that_is_left") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let store = Store::new(&home);
        store.put("Alpha", false, false, &[]);
        store.put("Gamma", true, false, &[]);
        let (conn, _asked) = host(home.join("d.sock"), true);
        let mut items: Vec<_> = ["Alpha", "Beta", "Gamma", "Omega"].map(|title| item(title, "Work", None, None)).into();
        items.push(item("Private one", "Home", None, None));
        let window = open_dialog(Target { conn, host: None, reach: VaultReach::Keys, keeps: Keeps::Whole }, items);
        ask(&window, |dialog, cx| {
            dialog.search.update(cx, |f, cx| f.set_text("work", cx));
            dialog.message(VaultImportMsg::SelectVault(2), cx);
            dialog.message(VaultImportMsg::Narrowed, cx);
            dialog.search.focus(cx);
        });
        let held = store.hold();
        select(&window, 0..4);
        message(&window, VaultImportMsg::ImportSelected);
        let held = held.recv_timeout(WAIT).expect("Gamma's attachment is read");
        for key in ["x", "y"] {
            ask(&window, move |_, cx| cx.headless_key(key)).recv_timeout(WAIT).expect("the display thread takes the key");
        }
        ask(&window, |dialog, cx| dialog.message(VaultImportMsg::Narrowed, cx));
        ask(&window, |dialog, cx| dialog.message(VaultImportMsg::SelectVault(1), cx));
        let read_again = ask(&window, |dialog, cx| {
            dialog.message(VaultImportMsg::Reload, cx);
            dialog.loading
        });
        let nodes = olo_kit::lint::nodes(&window);
        let off: Vec<_> = nodes.iter().filter(|n| matches!(n.role.as_str(), "TextInput" | "SearchInput" | "ComboBox")).map(|n| (n.value.clone().unwrap_or_default(), n.enabled)).collect();
        message(&window, VaultImportMsg::StopImport);
        ended(&window);
        drop(held);
        assert!(!read_again, "the list was read again during the import");
        assert_eq!(selected(&window), ["Beta", "Gamma", "Omega"], "what Stop left");
        assert!(off.iter().any(|(value, on)| value == "work" && !on) && off.iter().any(|(value, on)| value == "Work" && !on), "Search and the vault menu during the import: {off:?}");
        assert!(ask(&window, |dialog, cx| dialog.search.is_focused(cx)), "Search doesn't have the keyboard again");
        ask(&window, |dialog, cx| {
            dialog.search.update(cx, |f, cx| f.set_text("omega", cx));
            dialog.message(VaultImportMsg::Narrowed, cx);
        });
        assert!(selected(&window).is_empty(), "a search after the import left rows selected");
        window.close();
    }

    /// Reload pressed twice before the window draws reads the store once, and an answer that
    /// comes while an import runs, whatever it lists, leaves the list as it is: what failed is
    /// named and selected as itself. (Fault: both read the store. The first answer let Import
    /// start, and the second then took the place of the list whose rows it was working on: a
    /// shorter one ended the app as the import ended, and one in another order selected items
    /// nobody had chosen.)
    #[test]
    fn a_second_answer_never_takes_the_list_from_an_import() {
        let Some(home) = in_a_home_of_its_own("vault_import_dialog::tests::a_second_answer_never_takes_the_list_from_an_import") else { return };
        let _lint = olo_kit::lint::Lint::new();
        let store = Store::new(&home);
        let listed = ["Alpha", "Beta", "Gamma"].map(|title| serde_json::json!({ "id": title.to_lowercase(), "title": title, "vault": { "id": "v1", "name": "Work" } }));
        std::fs::write(home.join("list.json"), serde_json::json!(listed).to_string()).unwrap();
        let (conn, _asked) = host(home.join("d.sock"), true);
        for late in [&["Alpha"][..], &["Aardvark", "Alpha", "Beta", "Gamma"]] {
            let _ = std::fs::remove_file(home.join("lists"));
            let to = Target { conn: conn.clone(), host: None, reach: VaultReach::Keys, keeps: Keeps::Whole };
            let window = olo_kit::open_window(WindowOptions::new("Import into the Vault", 640.0, 480.0).fits_content(), move |cx| dialog(to, Arc::new(|_, _| {}), cx));
            ask(&window, |dialog, cx| {
                dialog.message(VaultImportMsg::Reload, cx);
                dialog.message(VaultImportMsg::Reload, cx);
            });
            olo_kit::lint::until_drawn(&window, "the store's list", |dialog, _| !dialog.loading && dialog.items.len() == 3);
            // (The store has neither: both fail once it answers.)
            let held = store.hold_next("item");
            select(&window, 1..3);
            message(&window, VaultImportMsg::ImportSelected);
            let pipe = held.recv_timeout(WAIT).expect("Beta is read");
            let late: Vec<_> = late.iter().map(|title| item(title, "Work", None, None)).collect();
            again(&window, late.clone());
            std::fs::remove_file(home.join("held-item")).unwrap();
            drop(pipe);
            ended(&window);
            assert_eq!(selected(&window), ["Beta", "Gamma"], "after an answer that lists {}", late.len());
            let said = ask(&window, |dialog, _| dialog.ended.as_ref().and_then(|ended| ended.failed.clone()));
            assert!(said.as_ref().is_some_and(|said| said.contains("“Beta”")), "{said:?}");
            assert_eq!(std::fs::read_to_string(home.join("lists")).unwrap().lines().count(), 1, "the store was read for each press");
            window.close();
        }
    }

    /// The store's answer to a read that has been answered before.
    fn again(window: &WindowHandle<VaultImportDialog>, items: Vec<OpItemOverview>) {
        for read in [0, 1] {
            message(window, VaultImportMsg::Loaded(read, Ok(items.clone())));
        }
    }

    /// On an older host that shares its Vault with the whole project, the dialog says first
    /// that every agent there can use what is imported, and under it what the host leaves
    /// out. (Fault: the second took the first's place, and a person imported a password
    /// without being told who would read it.)
    #[test]
    fn an_older_hosts_import_says_who_can_use_the_items_and_what_is_left_out() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("import-older");
        let older = "Lab’s Olo is older and keeps only each item’s fields. To bring attachments, sections and tags too, update Olo on Lab before you import.";
        let window = open_dialog(Target { host: Some("Lab".into()), ..nowhere(&dir, VaultReach::Project, Keeps::OlderOlo { tags: false }) }, Vec::new());
        let nodes = olo_kit::lint::nodes(&window);
        let at = |words: &str| nodes.iter().find(|n| n.name.as_deref() == Some(words) || n.value.as_deref() == Some(words)).map(|n| n.y);
        let (who, less) = (at(VaultReach::Project.importing()), at(older));
        assert!(who.is_some() && less.is_some() && who < less, "who can use the items at {who:?}, what is left out at {less:?}");
        window.close();
    }

    /// What a person types finds an item by any of what it is known by, every word
    /// counting and case not, and a vault chosen narrows further: with 1,400 items this is
    /// the only way to the one wanted.
    #[test]
    fn a_search_finds_items_by_every_word_in_any_of_their_parts() {
        let mut items = vec![
            item("Staging Stripe", "Work", Some("qa@example.com"), Some("https://dashboard.stripe.com")),
            item("Stripe (personal)", "Private", Some("me@example.org"), None),
            item("GitHub", "Work", Some("octo"), Some("https://github.com/login")),
        ];
        items[1].tags.push("Receipts".into());
        let hay: Vec<String> = items.iter().map(haystack).collect();
        assert_eq!(narrow(&items, &hay, "stripe receip", None), vec![1]);
        assert_eq!(narrow(&items, &hay, "", None), vec![0, 1, 2]);
        assert_eq!(narrow(&items, &hay, "STRIPE", None), vec![0, 1]);
        assert_eq!(narrow(&items, &hay, "stripe qa@", None), vec![0]);
        assert_eq!(narrow(&items, &hay, "github.com", None), vec![2]);
        assert_eq!(narrow(&items, &hay, "stripe", Some("Private")), vec![1]);
        assert_eq!(narrow(&items, &hay, "work", Some("Private")), Vec::<usize>::new());
    }
    /// The store's items sorted by a click on a column's title (here Username: none last,
    /// whichever way), turned by a second click, the arrow on that title; the item chosen
    /// stays chosen, and is the one Import takes, wherever it is now. (Fault: the titles
    /// took the click, drew their arrow and left the rows as the store gave them, request
    /// 99.)
    #[test]
    fn a_title_clicked_sorts_the_stores_items_and_import_takes_the_one_chosen() {
        use olo_kit::{MouseButton, point};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("import-sort");
        let items = vec![item("GitHub", "Work", Some("octo"), None), item("build server", "Private", None, None), item("Mail", "Work", Some("dana"), None)];
        let window = open_dialog(nowhere(&dir, VaultReach::Keys, Keeps::Whole), items);
        let nodes = || {
            ask(&window, |_, _| ());
            olo_kit::lint::nodes(&window)
        };
        let middle = |n: &olo_kit_base::commands::UiNode| point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0));
        let click = |at| {
            let queued = |rx: std::sync::mpsc::Receiver<()>| rx.recv_timeout(WAIT).expect("the display thread takes it");
            queued(ask(&window, move |_, cx| cx.headless_move(at, None, Default::default())));
            queued(ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, true)));
            queued(ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Left, false)));
        };
        // (The rows by their items' names, the one selected, and how Username says the list
        // is sorted.)
        let shown = || {
            let nodes = nodes();
            let name = |n: &olo_kit_base::commands::UiNode| n.name.clone().unwrap_or_default().split("  ").next().unwrap_or_default().to_owned();
            let rows: Vec<_> = nodes.iter().filter(|n| n.role == "Row").collect();
            let title = nodes.iter().find(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("Username")).expect("no Username title");
            (rows.iter().map(|n| name(n)).collect::<Vec<_>>(), rows.iter().find(|n| n.selected == Some(true)).map(|n| name(n)), title.value.clone().filter(|_| title.selected == Some(true)))
        };
        let said = |names: [&str; 3], way: Option<&str>| (names.map(str::to_owned).to_vec(), Some("GitHub".to_owned()), way.map(str::to_owned));
        let nodes_now = nodes();
        click(middle(nodes_now.iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|n| n.starts_with("GitHub"))).expect("no GitHub row")));
        assert_eq!(shown(), said(["build server", "GitHub", "Mail"], None), "by name, as it came");
        ask(&window, |dialog, cx| dialog.message(VaultImportMsg::Policy(crate::vault_key::Change::Use(1)), cx));
        let shows_ask = || nodes().iter().any(|n| n.name.as_deref() == Some("Ask Before Signing"));
        assert!(shows_ask());
        let title = middle(nodes_now.iter().find(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("Username")).unwrap());
        click(title);
        assert_eq!(shown(), said(["Mail", "GitHub", "build server"], Some("ascending")));
        click(title);
        assert_eq!(shown(), said(["GitHub", "Mail", "build server"], Some("descending")));
        assert_eq!(ask(&window, |dialog, _| dialog.selected().into_iter().map(|i| i.title).collect::<Vec<_>>()), ["GitHub"], "Import takes another item");
        assert!(shows_ask(), "Sorting lost the key choice");
        click(middle(nodes().iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|n| n.starts_with("Mail"))).unwrap()));
        assert!(!shows_ask(), "A different item inherited the signing policy");
        window.close();
    }
}
