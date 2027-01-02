//! A project's Vault table, sharing controls and Set Up offer.

use super::*;
use crate::vault_import_dialog::{Keeps, Target};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use olo_kit::search::{SearchEvent, SearchField, search_field};

#[derive(Clone, Copy, Debug)]
pub(crate) enum ShareChoice {
    On,
    Off,
    Minutes(i64),
    Tomorrow,
    Custom,
}

impl ShareChoice {
    fn from_command(command: &str) -> Option<Self> {
        match command {
            "vault.share.on" => Some(Self::On),
            "vault.share.off" => Some(Self::Off),
            "vault.share.15m" => Some(Self::Minutes(15)),
            "vault.share.1h" => Some(Self::Minutes(60)),
            "vault.share.4h" => Some(Self::Minutes(240)),
            "vault.share.tomorrow" => Some(Self::Tomorrow),
            "vault.share.custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

fn share_menu(enabled: bool, shared: bool) -> Menu {
    Menu::new("Share")
        .item("Share", "vault.share.on")
        .enabled(enabled)
        .item("Stop Sharing", "vault.share.off")
        .enabled(enabled && shared)
        .separator()
        .item("Share for 15 Minutes", "vault.share.15m")
        .enabled(enabled)
        .item("Share for 1 Hour", "vault.share.1h")
        .enabled(enabled)
        .item("Share for 4 Hours", "vault.share.4h")
        .enabled(enabled)
        .item("Share Until Tomorrow", "vault.share.tomorrow")
        .enabled(enabled)
        .item("Share Until…", "vault.share.custom")
        .enabled(enabled)
}

/// An open Import dialog, and the Vault it was opened for: its host
/// ([`ArmadaApp::host_key`]) and its project.
struct ImportWindow {
    host: String,
    tree: String,
    window: olo_kit::WindowHandle<VaultImportDialog>,
}

/// Keep the labels and their measured widths between draws.
pub struct VaultPane {
    pub(super) updated: Option<chrono::NaiveTime>,
    pub(crate) items: ListModel,
    pub(crate) search: Child<SearchField>,
    share_button: Option<Bounds<Pixels>>,
    query: String,
    rows: Vec<usize>,
    /// Only items that share a title need a label of their own.
    distinct_titles: HashMap<String, String>,
    tags: Vec<String>,
    uses: Vec<&'static str>,
    /// The item selected is to be brought into view at the next drawing (one just added,
    /// selected where it stands by name).
    reveal: bool,
    /// Each item's place (the host of its address) and when it was added, as the table says
    /// them, in the items' order.
    places: Vec<String>,
    added: Vec<String>,
    /// Who added each, in words that tell an agent from a person.
    bys: Vec<String>,
    sharing: Vec<String>,
    /// The language, clock and local day used for Added and Shared.
    format: Option<(&'static str, bool, i32)>,
    next_expiry: Option<i64>,
    /// How wide the short columns ask to be: as wide as the widest of what they hold.
    tag_w: f32,
    use_w: f32,
    user_w: f32,
    place_w: f32,
    by_w: f32,
    added_w: f32,
    share_w: f32,
    /// The selected item's pane under the table (issue #177).
    pub(crate) details: crate::vault_details::VaultDetails,
    /// How tall the room for the table and the pane was at the last layout.
    middle_h: Option<f32>,
    imports: Vec<ImportWindow>,
}

impl VaultPane {
    /// Use the same part of an item's ID in the table and the Remove question.
    /// Searching can hide the other copy, so compare the whole Vault first.
    fn distinguish_titles(&mut self, items: &[VaultItemSummary]) {
        fn suffix(id: &str, n: usize) -> &str {
            id.char_indices().rev().nth(n - 1).map_or(id, |(at, _)| &id[at..])
        }
        let mut groups = HashMap::<&str, Vec<&str>>::new();
        for item in items {
            groups.entry(&item.title).or_default().push(&item.item_id);
        }
        self.distinct_titles.clear();
        for (title, ids) in groups.iter().filter(|(_, ids)| ids.len() > 1) {
            // Vault IDs end in twelve hex digits. Keep four unless two agree.
            let width = (4..=12).find(|&n| {
                let mut seen = HashSet::new();
                ids.iter().all(|id| seen.insert(suffix(id, n)))
            });
            for &id in ids {
                let label = (width.unwrap_or(4)..=12)
                    .map(|n| format!("{title} ({})", suffix(id, n)))
                    .find(|s| width.is_some() && !groups.contains_key(s.as_str()))
                    .unwrap_or_else(|| format!("{title} ({id})"));
                self.distinct_titles.insert(id.to_owned(), label);
            }
        }
    }

    pub(crate) fn display_title<'a>(&'a self, item: &'a VaultItemSummary) -> &'a str {
        self.distinct_titles.get(&item.item_id).map_or(item.title.as_str(), String::as_str)
    }

    /// The tab's main control: what takes the keyboard as it is shown.
    pub(crate) fn main_list(&self) -> &ListModel {
        &self.items
    }

    /// How the item at `at` (in the Vault's order) is shared, as the table says it.
    pub(crate) fn shared_said(&self, at: usize) -> Option<String> {
        self.sharing.get(at).cloned()
    }
}

impl VaultPane {
    pub(crate) fn new(cx: &mut Cx<ArmadaApp>, kept_split: Option<(f32, bool)>) -> Self {
        let search = search_field(cx, "Search titles and tags");
        cx.subscribe(&search, |app: &mut ArmadaApp, event: &SearchEvent, cx| {
            if let SearchEvent::Changed = event {
                app.message(Msg::VaultFilter, cx);
            }
        });
        VaultPane {
            updated: None,
            search,
            share_button: None,
            query: String::new(),
            rows: Vec::new(),
            distinct_titles: HashMap::new(),
            tags: Vec::new(),
            uses: Vec::new(),
            items: ListModel::new(true),
            reveal: false,
            places: Vec::new(),
            added: Vec::new(),
            bys: Vec::new(),
            sharing: Vec::new(),
            format: None,
            next_expiry: None,
            tag_w: 0.0,
            use_w: 0.0,
            user_w: 90.0,
            place_w: 80.0,
            by_w: 80.0,
            added_w: 70.0,
            share_w: 74.0,
            details: crate::vault_details::VaultDetails::new(kept_split),
            middle_h: None,
            imports: Vec::new(),
        }
    }
}

/// Who uses what is put in a project's Vault, as its host says: the one source of every
/// sentence that says it (the empty Vault, the line under its heading, Add and Import, what
/// is said once an item is in, the Screens tab, Fill Password…'s tip and its sheet). An older host's Vault
/// is still its lead's: an item added there is the lead's alone, and this app has no way to
/// share it, so "every agent" there had a person wait for a builder that never got it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VaultReach {
    Keys,
    Selective,
    /// Every agent of the project: a host since a project's Vault became all of its agents'.
    Project,
    /// Its lead alone until the host is set up again: an older host.
    Lead,
    /// Not known yet (no project's Vault has come): nothing is said of who uses it.
    Unknown,
}

impl VaultReach {
    /// As the host's word on a project's Vault says (a daemon since says
    /// `shared_with_project`; an older one says nothing of it).
    pub(crate) fn of(vault: &VaultSnapshot) -> Self {
        if vault.storage == VaultStorage::Service {
            return if vault.supports_key_use { Self::Keys } else { Self::Selective };
        }
        match (vault.shared_with_project, vault.tree_id.is_empty()) {
            (true, _) => Self::Project,
            (false, false) => Self::Lead,
            (false, true) => Self::Unknown,
        }
    }

    /// Under "The Vault Is Empty".
    pub(crate) fn empty(self) -> &'static str {
        match self {
            Self::Keys | Self::Selective => olo_kit::tr!("Add items for yourself or share them with this project’s agents."),
            Self::Project => olo_kit::tr!("What you put here, every agent of this project can read and use."),
            Self::Lead => olo_kit::tr!("What you put here, only this project’s lead can use until this host is set up again."),
            Self::Unknown => olo_kit::tr!("Passwords and SSH keys you put here are kept for this project."),
        }
    }

    /// Under the heading of a Vault with items, where no notice says it.
    pub(crate) fn listed(self) -> Option<&'static str> {
        (self == Self::Project).then_some(olo_kit::tr!("Every agent of this project can read and use what is here."))
    }

    /// At the top of Add to the Vault, said before anything is typed.
    pub(crate) fn adding(self) -> Option<&'static str> {
        match self {
            Self::Keys => None,
            Self::Selective => Some(olo_kit::tr!("New items are shared with this project’s agents.")),
            Self::Project => Some(olo_kit::tr!("Every agent of this project can read and use what you add here.")),
            Self::Lead => Some(olo_kit::tr!("Only this project’s lead can use what you add here, until this host is set up again.")),
            Self::Unknown => None,
        }
    }

    /// At the top of Import into the Vault, said before anything is chosen.
    pub(crate) fn importing(self) -> &'static str {
        match self {
            Self::Keys | Self::Selective => olo_kit::tr!("Imported items stay in your password store."),
            Self::Project => olo_kit::tr!("Every agent of this project can read and use what you import here. It stays in your password store as it is."),
            Self::Lead => olo_kit::tr!("Only this project’s lead can use what you import here, until this host is set up again. It stays in your password store as it is."),
            Self::Unknown => olo_kit::tr!("What you import here stays in your password store as it is."),
        }
    }

    /// Said once `title` is in (`imported` from a password store, or added by hand): whole
    /// sentences, each through the words layer.
    pub(crate) fn landed(self, item: &VaultItemSummary, imported: bool) -> String {
        let title = &item.title;
        match (self, imported) {
            (Self::Keys | Self::Selective, true) => olo_kit::tr!("Imported “{}” into the Vault.", title),
            (Self::Keys | Self::Selective, false) => olo_kit::tr!("Added “{}” to the Vault.", title),
            (Self::Project, true) => olo_kit::tr!("Imported “{}” into the Vault: every agent of this project can use it.", title),
            (Self::Project, false) => olo_kit::tr!("Added “{}” to the Vault: every agent of this project can use it.", title),
            (Self::Lead, true) => olo_kit::tr!("Imported “{}” into the Vault: only this project’s lead can use it until this host is set up again.", title),
            (Self::Lead, false) => olo_kit::tr!("Added “{}” to the Vault: only this project’s lead can use it until this host is set up again.", title),
            (Self::Unknown, true) => olo_kit::tr!("Imported “{}” into the Vault.", title),
            (Self::Unknown, false) => olo_kit::tr!("Added “{}” to the Vault.", title),
        }
    }

    /// The Screens tab's word on where a screen's passwords come from.
    pub(crate) fn screens(self) -> &'static str {
        match self {
            Self::Keys | Self::Selective => olo_kit::tr!("Agent Screens can use items shared with their project."),
            Self::Project => olo_kit::tr!("Every agent’s screens have every item in its project’s Vault."),
            Self::Lead => olo_kit::tr!("On this host a lead’s screens have every item in its project’s Vault, and another agent’s only what its lead shares with it, until the host is set up again."),
            Self::Unknown => olo_kit::tr!("An agent’s screens are filled from its project’s Vault."),
        }
    }

    /// Where Fill Password…'s sheet types from, as the screen's project's Vault came for it.
    pub(crate) fn filling(self) -> &'static str {
        match self {
            Self::Keys | Self::Selective => olo_kit::tr!("Choose a password from this project’s Vault."),
            Self::Project => olo_kit::tr!("From this project’s Vault, which every agent of it can use."),
            Self::Lead => olo_kit::tr!("From this project’s Vault as this older host gives it: every item to its lead’s screens, and to another agent’s only what the lead shares with it."),
            Self::Unknown => olo_kit::tr!("From this project’s Vault."),
        }
    }

    /// Fill Password…'s tip for an agent's screen, its project's Vault empty.
    pub(crate) fn nothing_to_fill(self) -> &'static str {
        match self {
            Self::Lead => olo_kit::tr!("This project’s Vault has no password to type yet. On this host only its lead’s screens are filled from what you add, until the host is set up again."),
            Self::Project | Self::Keys | Self::Selective | Self::Unknown => olo_kit::tr!("This project’s Vault has no password to type yet: add one in the Vault tab."),
        }
    }
}

pub(crate) fn column_width<'a>(labels: impl Iterator<Item = &'a str>) -> f32 {
    let widths = labels.map(|text| f32::from(style::text_width(text.to_owned(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))));
    (widths.fold(0.0, f32::max) + 14.0).ceil()
}

/// The least room an item's title is given before a short column goes: an ordinary title's.
const TITLE_ROOM: f32 = 160.0;

impl VaultPane {
    /// The item selected is brought into view when the tab is next drawn.
    pub(crate) fn show_selected(&mut self) {
        self.reveal = true;
    }
}

/// Whether `item` is an SSH key (to sign with, never typed): of that kind, or holding nothing
/// but a private key and what is said of it.
pub(crate) fn is_ssh_key(item: &olo_armada_proto::VaultItemSummary) -> bool {
    matches!(item.category.to_ascii_uppercase().replace([' ', '-'], "_").as_str(), "SSH_KEY" | "SSHKEY")
        || (item.field_keys.iter().any(|k| k == "private_key") && item.field_keys.iter().all(|k| matches!(k.as_str(), "private_key" | "public_key" | "fingerprint" | "key_type" | "notesPlain")))
}

/// What removing `item` does, as Remove's question says it: what it can do (no agent reads
/// it or signs with it any more), and what it can't (a password an agent read, it may keep).
pub(crate) fn removal_said(item: &olo_armada_proto::VaultItemSummary) -> &'static str {
    if item.source_op_ref.is_some() {
        "Agents stop being able to read it from the Vault, and an SSH key in it stops signing. An agent that has already read a password may still have it: change it where it is used. It stays in the password store it was imported from."
    } else {
        "Agents stop being able to read it from the Vault, and an SSH key in it stops signing. An agent that has already read a password may still have it: change it where it is used."
    }
}

/// Where `url` signs in, as the table says it: its host ("https://staging.example.com/login"
/// → "staging.example.com").
fn place_of(url: &str) -> String {
    let rest = url.trim().split_once("://").map_or(url.trim(), |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    host.rsplit_once('@').map_or(host, |(_, host)| host).to_owned()
}

impl ArmadaApp {
    /// The details pane's split: there while the tab lists items, none over a whole-page
    /// state (the Vault moving or unavailable, no project, nothing in it).
    pub(crate) fn vault_split(&self) -> Option<&olo_kit::widgets::Split> {
        let listing = self.active_tree.is_some() && !self.vault.items.is_empty() && !matches!(self.vault.storage, VaultStorage::Moving | VaultStorage::Unavailable);
        listing.then_some(&self.vault_pane.details.split)
    }

    /// Import into the Vault's window, for project `tree_id`'s.
    pub(crate) fn open_vault_import(&mut self, conn: Arc<ArmadaConn>, tree_id: String, landed: crate::vault_import_dialog::OnVaultImported) {
        let host = self.host_key();
        self.vault_pane.imports.retain(|import| import.window.is_open());
        let open = self.vault_pane.imports.iter().find(|import| import.host == host && import.tree == tree_id);
        if olo_kit::raise(open.map(|import| &import.window)) {
            return;
        }
        // (Where the Vault can't say what it keeps, an item is sent whole: refused, it is
        // said why, and nothing is left out unsaid.)
        let to = self.vault_import_target(&host, &tree_id).unwrap_or_else(|| Target { conn, host: self.vault_host_name(), reach: VaultReach::of(&self.vault), keeps: Keeps::Whole });
        let window = VaultImportDialog::open(to, tree_id.clone(), landed);
        self.vault_pane.imports.push(ImportWindow { host, tree: tree_id, window });
    }

    /// Where an import into the Vault of `host`'s project `tree` goes now, whether or not
    /// this window shows it. None while the host is away, or can't say what it keeps.
    fn vault_import_target(&self, host: &str, tree: &str) -> Option<Target> {
        let (conn, vault) = self.held_vault(host, tree)?;
        Some(Target { conn, host: self.host_named(host.split('\n').next()?), reach: VaultReach::of(vault), keeps: Keeps::of(vault)? })
    }

    /// Tells each open Import dialog of its Vault as it is now (one that has heard the same
    /// does nothing). Its host may have been set up or updated since it opened, on a new
    /// connection, and may not be the one this window shows.
    pub(crate) fn import_windows_told(&mut self) {
        self.vault_pane.imports.retain(|import| import.window.is_open());
        for import in &self.vault_pane.imports {
            if let Some(to) = self.vault_import_target(&import.host, &import.tree) {
                let _ = import.window.messenger().send(crate::vault_import_dialog::VaultImportMsg::Told(to));
            }
        }
    }

    fn can_install_vault(&self) -> bool {
        matches!(self.vault.storage, VaultStorage::Legacy | VaultStorage::Unavailable) || self.vault.service_update
    }

    pub(crate) fn vault_set_up(&mut self, cx: &mut Cx<Self>) {
        if !self.can_install_vault() || self.vault_setting_up.is_some() {
            return;
        }
        match self.elevation_host().cloned() {
            Some(host) if !host.is_local() => {
                if let Some(admin) = host.admin_address.clone() {
                    let keys = crate::elevation::Credentials { admin, auth: host.effective_ssh_auth() };
                    self.run_vault_setup(Some(keys), cx);
                } else {
                    let key = self.host_key();
                    let tell = cx.messenger();
                    crate::elevation::select_admin(host, move |keys| {
                        tell.send(Msg::VaultSetUpWith(key.clone(), keys));
                    });
                }
            }
            _ => self.run_vault_setup(None, cx),
        }
    }

    pub(crate) fn run_vault_setup(&mut self, admin: Option<crate::elevation::Credentials>, cx: &mut Cx<Self>) {
        if !self.can_install_vault() || self.vault_setting_up.is_some() {
            return;
        }
        let Some(status) = self.status.clone() else { return };
        let host = self.elevation_host().cloned();
        let key = self.host_key();
        self.vault_setting_up = Some(key.clone());
        cx.work(move || crate::host_setup::set_up_vault(host.as_ref(), admin.as_ref(), &status), move |result| Msg::VaultSetUpDone(key, result));
        cx.invalidate();
    }

    fn selection_has_a_live_share(&self) -> bool {
        let now = chrono::Utc::now().timestamp_millis();
        let selected: HashSet<_> = self.selected_vault_items.iter().collect();
        self.vault.items.iter().any(|item| item.share.allows(now) && selected.contains(&item.item_id))
    }

    pub(crate) fn choose_vault_share(&mut self, choice: ShareChoice, cx: &mut Cx<Self>) {
        if self.vault.storage != VaultStorage::Service || self.selected_vault_items.is_empty() || self.pending_confirm.is_some() {
            return;
        }
        // A timed share can expire while the menu is open.
        if matches!(choice, ShareChoice::Off) && !self.selection_has_a_live_share() {
            return;
        }
        let Some(tree) = self.active_tree.clone() else { return };
        let host = self.host_key();
        let items = self.selected_vault_items.clone();
        let now = Local::now();
        let share = match choice {
            ShareChoice::Minutes(60) if self.vault.supports_key_use => {
                let options = olo_armada_proto::VaultOptions { sharing: Some(olo_armada_proto::VaultSharing::Hour), ..Default::default() };
                self.run_daemon_action(Request::VaultEdit { tree_id: tree, item_ids: items, options }, "", cx);
                return;
            }
            ShareChoice::On => VaultShare::On,
            ShareChoice::Off => VaultShare::Off,
            ShareChoice::Minutes(minutes) => VaultShare::Until(now.timestamp_millis() + minutes * 60_000),
            ShareChoice::Tomorrow => {
                let tomorrow = now.date_naive().succ_opt().and_then(|d| d.and_hms_opt(0, 0, 0));
                let end = tomorrow.and_then(|midnight| Local.from_local_datetime(&midnight).earliest())
                    .unwrap_or_else(|| now + chrono::Duration::days(1));
                VaultShare::Until(end.timestamp_millis())
            }
            ShareChoice::Custom => {
                let tell = cx.messenger();
                CustomShare::open(now, move |end| {
                    tell.send(Msg::VaultShareAt { host: host.clone(), tree: tree.clone(), items: items.clone(), share: VaultShare::Until(end) });
                });
                return;
            }
        };
        self.message(Msg::VaultShareAt { host, tree, items, share }, cx);
    }

    /// The Vault changed (the host's word on it, or an item just added): its items by name,
    /// what the table says of each, and the widths its short columns ask.
    pub(crate) fn vault_changed(&mut self) {
        crate::vault_by_name(&mut self.vault.items);
        self.vault_pane.distinguish_titles(&self.vault.items);
        self.integrations.vault_changed(&self.vault);
        self.vault_pane.tags = self.vault.items.iter().map(|i| i.tags.join(", ")).collect();
        self.filter_vault_items();
        let pane = &mut self.vault_pane;
        pane.places = self.vault.items.iter().map(|i| i.url.as_deref().map(place_of).unwrap_or_default()).collect();
        pane.tag_w = if pane.tags.iter().any(|s| !s.is_empty()) { column_width(pane.tags.iter().map(String::as_str)).clamp(80.0, 160.0) } else { 0.0 };
        pane.user_w = column_width(self.vault.items.iter().filter_map(|i| i.username.as_deref())).clamp(90.0, 180.0);
        pane.place_w = column_width(pane.places.iter().map(String::as_str)).clamp(80.0, 180.0);
        pane.format = None;
        self.import_windows_told();
    }

    pub(crate) fn clear_vault_filter(&mut self, cx: &mut Cx<Self>) {
        self.vault_pane.query.clear();
        self.vault_pane.search.update(cx, |s, cx| s.set_text("", cx));
    }

    pub(crate) fn vault_filter(&mut self, cx: &mut Cx<Self>) {
        self.vault_pane.query = self.vault_pane.search.read(cx).text(cx).trim().to_lowercase();
        self.filter_vault_items();
        cx.invalidate();
    }

    fn filter_vault_items(&mut self) {
        let pane = &mut self.vault_pane;
        let query = if self.vault.supports_key_use { pane.query.as_str() } else { "" };
        pane.rows = self
            .vault
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                (query.is_empty() || pane.display_title(item).to_lowercase().contains(query) || pane.tags.get(index).is_some_and(|tags| tags.to_lowercase().contains(query))).then_some(index)
            })
            .collect();
        if !matches!(self.vault.storage, VaultStorage::Moving | VaultStorage::Unavailable) {
            let ids: HashSet<_> = pane.rows.iter().map(|&i| &self.vault.items[i].item_id).collect();
            let still: Vec<String> = self.selected_vault_items.iter().filter(|id| ids.contains(id)).cloned().collect();
            if still != self.selected_vault_items {
                self.select_vault_items(still);
            }
        }
        self.keep_vault_question();
    }

    /// Items `ids` selected. What was read of the one selected before is forgotten here and
    /// now, a secret still on its way too: the window may not draw before that one is
    /// selected again.
    pub(crate) fn select_vault_items(&mut self, ids: Vec<String>) {
        if self.selected_vault_items != ids {
            self.selected_vault_items = ids;
            self.vault_pane.details.forget_secrets();
        }
    }

    /// Whether the items selected are exactly `ids`.
    pub(crate) fn vault_selection_is(&self, ids: &[String]) -> bool {
        if matches!(self.vault.storage, VaultStorage::Moving | VaultStorage::Unavailable) {
            return false;
        }
        let selected: HashSet<_> = self.selected_vault_items.iter().collect();
        ids.len() == selected.len() && ids.iter().all(|id| selected.contains(id))
    }

    /// The selection changed. The question about removing several items is put away
    /// unless they are still the selection: its card counts them, and would remove some no
    /// longer highlighted. One item alone is named by its card, and its question stays.
    pub(crate) fn keep_vault_question(&mut self) {
        if matches!(&self.pending_confirm, Some(ConfirmAction::RemoveVaultItems { item_ids, .. }) if !self.vault_selection_is(item_ids)) {
            self.pending_confirm = None;
        }
    }

    fn refresh_vault_labels(&mut self, now: i64) {
        let pane = &mut self.vault_pane;
        let language = olo_kit::words::current().code;
        let h24 = olo_kit::when::twenty_four_hour();
        let format = (language, h24, olo_kit::when::day_number(now));
        if pane.format == Some(format) && pane.next_expiry.is_none_or(|end| end > now * 1000) {
            return;
        }
        if pane.format.is_none_or(|old| old.0 != language) {
            pane.uses = self.vault.items.iter().map(|i| i.key_use.map(crate::vault_key::label).unwrap_or("")).collect();
            pane.use_w = if pane.uses.iter().any(|s| !s.is_empty()) { column_width(pane.uses.iter().copied()) } else { 0.0 };
            pane.bys = self.vault.items.iter().map(|i| if i.added_by_agent { olo_kit::tr!("agent {}", i.created_by) } else { i.created_by.clone() }).collect();
            pane.by_w = column_width(pane.bys.iter().map(String::as_str)).clamp(80.0, 160.0);
        }
        pane.format = Some(format);
        pane.next_expiry = None;
        pane.added = self.vault.items.iter().map(|i| olo_kit::when::short(i.created_at / 1000, now, h24)).collect();
        pane.sharing = self.vault.items.iter().map(|i| match i.share {
            VaultShare::On => olo_kit::words::tr("Shared").to_owned(),
            VaultShare::Until(end) if end > now * 1000 => {
                pane.next_expiry = Some(pane.next_expiry.map_or(end, |earlier| earlier.min(end)));
                olo_kit::tr!("Until {}", olo_kit::when::ahead(end / 1000, now, h24))
            }
            _ => olo_kit::words::tr("Not Shared").to_owned(),
        }).collect();
        // The widest dates at 1× are Spanish. With the cell insets, Added needs 118 points and Shared needs 226.
        pane.added_w = column_width(pane.added.iter().map(String::as_str)).clamp(70.0, 120.0);
        pane.share_w = column_width(pane.sharing.iter().map(String::as_str)).clamp(74.0, 228.0);
    }

    /// The table's selection is made to say what is selected (by id), as the table is
    /// ordered now.
    fn sync_vault_selection(&self) {
        let list = &self.vault_pane.items;
        let ids: HashSet<_> = self.selected_vault_items.iter().collect();
        let selected: BTreeSet<_> = (0..self.vault_pane.rows.len())
            .filter(|shown| self.vault_pane.rows.get(list.app_row(*shown)).and_then(|&i| self.vault.items.get(i)).is_some_and(|item| ids.contains(&item.item_id)))
            .collect();
        let mut state = list.state_mut();
        if state.selected != selected {
            let first = selected.first().copied();
            state.anchor = first;
            state.cursor = first;
            state.selected = selected;
        }
    }

    /// The table's selection changed.
    pub(crate) fn vault_picked(&mut self, cx: &mut Cx<Self>) {
        let picked =
            self.vault_pane.items.selected_rows().into_iter().filter_map(|row| self.vault_pane.rows.get(row).and_then(|&i| self.vault.items.get(i)).map(|item| item.item_id.clone())).collect();
        self.select_vault_items(picked);
        self.keep_vault_question();
        cx.invalidate();
    }

    /// A row's own menu: what the foot's buttons do for it, there too where the window is
    /// too narrow for them.
    pub(crate) fn vault_context(&mut self, row: usize, at: olo_kit::Point<olo_kit::Pixels>, cx: &mut Cx<Self>) {
        let Some(item) = self.vault_pane.rows.get(self.vault_pane.items.app_row(row)).and_then(|&i| self.vault.items.get(i)) else { return };
        if !self.selected_vault_items.contains(&item.item_id) {
            let picked = vec![item.item_id.clone()];
            self.select_vault_items(picked);
            self.keep_vault_question();
        }
        let idle = self.pending_confirm.is_none() && self.sheet == InlineSheet::None;
        let mut menu = Menu::new("Item");
        if self.vault.supports_key_use {
            menu = menu.item("Edit…", "edit").enabled(idle && self.selected_vault_items.len() == 1);
        }
        if self.vault.storage == VaultStorage::Service && idle {
            menu = menu.submenu(share_menu(true, self.selection_has_a_live_share()));
        }
        let menu = menu.item(self.remove_vault_label(), "remove").enabled(idle).separator().item("Copy Reference", "reference");
        let view = cx.view_ref();
        olo_kit::menu::context_menu(cx, menu, at, move |command, wcx| match command {
            "edit" => view.send(wcx, Msg::VaultEdit),
            "remove" => view.send(wcx, Msg::RemoveSelectedVaultItem),
            "reference" => view.send(wcx, Msg::VaultReference),
            other => {
                if let Some(choice) = ShareChoice::from_command(other) {
                    view.send(wcx, Msg::VaultShareChoice(choice));
                }
            }
        });
        cx.invalidate();
    }

    fn vault_selection_available(&self) -> bool {
        self.pending_confirm.is_none()
            && self.sheet == InlineSheet::None
            && !self.selected_vault_items.is_empty()
            && !self.vault.items.is_empty()
            && !matches!(self.vault.storage, VaultStorage::Moving | VaultStorage::Unavailable)
    }

    pub(super) fn open_vault_share_menu(&self, cx: &mut Cx<Self>) -> bool {
        let Some(bounds) = self.vault_pane.share_button else { return false };
        if self.vault.storage != VaultStorage::Service || !self.vault_selection_available() {
            return false;
        }
        let view = cx.view_ref();
        olo_kit::menu::popup(cx, share_menu(true, self.selection_has_a_live_share()), bounds, olo_kit::Corner::BottomLeft, move |command, wcx| {
            if let Some(choice) = ShareChoice::from_command(command) {
                view.send(wcx, Msg::VaultShareChoice(choice));
            }
        })
        .is_some()
    }

    pub(super) fn vault_actions(&self, mut menu: Menu) -> Menu {
        let available = self.vault_selection_available();
        if self.vault.storage == VaultStorage::Service {
            menu = menu.submenu(share_menu(available, available && self.selection_has_a_live_share()).open_with("Share…", "vault.share"));
        }
        if self.vault.supports_key_use {
            menu = menu.item("Edit…", "vault.edit").enabled(available && self.selected_vault_items.len() == 1);
        }
        menu = menu.item(self.remove_vault_label(), "vault.remove").enabled(available);
        menu = menu.separator().item("Copy Reference", "vault.reference").enabled(available);
        if self.can_install_vault() {
            let label = match self.vault.storage {
                VaultStorage::Legacy => "Set Up…",
                VaultStorage::Unavailable => "Install Again…",
                _ => "Update…",
            };
            menu = menu.separator().item(label, "vault.setup").enabled(self.conn.is_some() && self.vault_setting_up.as_ref() != Some(&self.host_key()));
        }
        if self.vault.storage == VaultStorage::Unavailable {
            menu = menu.separator().item("Try Again", "vault.retry");
        }
        menu
    }

    pub(super) fn vault_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let msg = match command {
            "vault.edit" => Msg::VaultEdit,
            "vault.remove" => Msg::RemoveSelectedVaultItem,
            "vault.setup" => Msg::VaultSetUp,
            "vault.retry" => Msg::VaultRetry,
            "vault.reference" => Msg::VaultReference,
            _ => {
                let Some(choice) = ShareChoice::from_command(command) else { return false };
                Msg::VaultShareChoice(choice)
            }
        };
        self.message(msg, cx);
        true
    }

    fn remove_vault_label(&self) -> &'static str {
        if self.selected_vault_items.len() > 1 { "Remove Items…" } else { "Remove Item…" }
    }

    /// Where the update that shared the Vault with every agent is said, as this person closed
    /// it: by host, project and the update's time.
    pub(crate) fn vault_notice_key(&self) -> Option<String> {
        let became = self.vault.became_shared.as_ref()?;
        Some(format!("{}\n{}\n{}", self.connected_host_id.as_deref().unwrap_or_default(), self.vault.tree_id, became.at))
    }

    /// What the update that shared the Vault changed, as its notice says it: when, and how
    /// many items only the lead could use before (the SSH keys among them apart: every agent
    /// now signs with them).
    fn vault_became_shared_said(became: &olo_armada_proto::BecameShared) -> String {
        let h24 = olo_kit::when::twenty_four_hour();
        let when = olo_kit::when::day_at(became.at / 1000, olo_kit::when::now(), h24);
        let items = olo_kit::words::count(u64::from(became.items), "1 item", "{n} items");
        match (became.items, became.keys) {
            (0, _) => olo_kit::tr!("Since this host was updated {}, every agent of this project can use what is here.", when),
            (_, 0) => olo_kit::tr!("Since this host was updated {}, every agent of this project can use what is here: {} only its lead could use before.", when, items),
            (1, _) => olo_kit::tr!("Since this host was updated {}, every agent of this project can use what is here: 1 item only its lead could use before, an SSH key every agent can now sign in with.", when),
            (_, keys) => {
                let keys = olo_kit::words::count(u64::from(keys), "1 of them an SSH key", "{n} of them SSH keys");
                olo_kit::tr!("Since this host was updated {}, every agent of this project can use what is here: {} only its lead could use before, {} every agent can now sign in with.", when, items, keys)
            }
        }
    }

    /// The notices over the table: an older host's (its Vault is still its lead's), or the
    /// update's, until this person closes it.
    fn vault_notice(&self, cx: &mut Cx<Self>) -> Option<Element> {
        let p = theme::palette();
        if VaultReach::of(&self.vault) == VaultReach::Lead {
            let said = "This host runs an older Olo Agent Armada: there, other agents of a project use only what its lead shares with them. Set the host up again to update it and share its Vault with every agent.";
            let actions = button_row().child(Button::new("Set Up This Host Again…").on_click(cx.msg(Msg::UpdateHost)));
            return Some(beos_alert_card("vault-older-host", "warning", WARNING_AMBER, "This Host’s Vault Is Its Lead’s", vec![StringView::new(said).small(true).dim(true).wrap(true).into_element()], actions));
        }
        let became = self.vault.became_shared.as_ref()?;
        let key = self.vault_notice_key()?;
        if self.config.vault_notices_closed.contains(&key) {
            return None;
        }
        let said = Self::vault_became_shared_said(became);
        let actions = button_row().child(Button::new("Close").on_click(cx.msg(Msg::CloseVaultNotice)));
        Some(beos_alert_card(
            "vault-became-shared",
            "info",
            p.keyboard_navigation,
            "Every Agent of This Project Can Use Its Vault",
            vec![StringView::new(said).small(true).dim(true).wrap(true).into_element()],
            actions,
        ))
    }

    pub(crate) fn build_vault_tab(&mut self, cx: &mut Cx<Self>, avail_w: f32, avail_h: f32) -> Element {
        let has_project = self.active_tree.is_some();
        let storage = self.vault.storage;
        let ready = !matches!(storage, VaultStorage::Moving | VaultStorage::Unavailable);
        let can_add = self.conn.is_some() && has_project && ready;

        // The columns: the title has the room first; the short columns are as wide as what
        // they hold asks, each going whole where there isn't room for it (where it signs in
        // first, then when it was added, then who added it, then its username).
        let table_w = avail_w - self.page_insets() - 4.0 - olo_kit::widgets::SCROLL_BAR;
        self.refresh_vault_labels(olo_kit::when::now());
        let pane = &self.vault_pane;
        // (Kept in the order they are shown; dropped in the order named. Each as wide as its
        // title in the person's language too before the title's room is worked out: German's
        // "Hinzugefügt von" and "Hinzugefügt" grew after, and the last went out of the well.)
        let mut short: Vec<(&'static str, Column)> = [("Shared", pane.share_w), ("Username", pane.user_w), ("Site", pane.place_w), ("Added By", pane.by_w), ("Added", pane.added_w)]
            .into_iter()
            .filter(|(name, _)| *name != "Shared" || storage == VaultStorage::Service)
            .map(|(name, w)| (name, Column::new(name, w).fits_title()))
            .collect();
        if self.vault.supports_key_use {
            if pane.tag_w > 0.0 {
                short.insert(1, ("Tags", Column::new("Tags", pane.tag_w).fits_title()));
            }
            if pane.use_w > 0.0 {
                short.insert(1, ("Key Use", Column::new("Key Use", pane.use_w).fits_title()));
            }
        }
        for drop in ["Site", "Added", "Added By", "Username", "Tags", "Key Use", "Shared"] {
            if TITLE_ROOM + short.iter().map(|c| c.1.width).sum::<f32>() <= table_w {
                break;
            }
            short.retain(|c| c.0 != drop);
        }
        let shown: Vec<&'static str> = short.iter().map(|c| c.0).collect();
        // (Its rows in the order the person sorted them, the item chosen kept by its id; then
        // its selection made to say so, in that order.)
        let titles: Vec<&'static str> = std::iter::once("Title").chain(shown.iter().copied()).collect();
        let items = &self.vault.items;
        self.sorted(cx, "vault-items", &self.vault_pane.items, &titles, pane.rows.len(), |row, title| {
            let row = pane.rows[row];
            match title {
                "Tags" => sort_text(pane.tags.get(row).map_or("", String::as_str)),
                "Key Use" => sort_text(pane.uses.get(row).copied().unwrap_or("")),
                "Title" => sort_text(pane.display_title(&items[row])),
                "Shared" => SortKey::Time(match items[row].share {
                    VaultShare::Off => 0,
                    VaultShare::On => i64::MAX,
                    VaultShare::Until(end) => end,
                }),
                "Username" => sort_text(items[row].username.as_deref().unwrap_or_default()),
                "Site" => sort_text(self.vault_pane.places.get(row).map_or("", String::as_str)),
                "Added By" => sort_text(self.vault_pane.bys.get(row).map_or("", String::as_str)),
                _ => SortKey::Time(items[row].created_at),
            }
        });
        self.sync_vault_selection();
        if std::mem::take(&mut self.vault_pane.reveal)
            && let Some(shown) =
                self.selected_vault_items.first().and_then(|id| self.vault_pane.rows.iter().position(|&i| &self.vault.items[i].item_id == id)).and_then(|row| self.vault_pane.items.shown_row(row))
        {
            self.vault_pane.items.reveal(cx, shown);
        }
        let title_w = (table_w - short.iter().map(|c| c.1.width).sum::<f32>()).max(90.0);
        let mut cols = vec![Column::new("Title", title_w)];
        cols.extend(short.into_iter().map(|(_, column)| column));
        let table = ColumnListView::new(cx, "vault-items", &self.vault_pane.items, cols, self.vault_pane.rows.len(), move |this: &Self, cell: &mut Cell, g: &mut Painter| {
            let Some(&row) = this.vault_pane.rows.get(this.vault_pane.items.app_row(cell.row)) else { return };
            let Some(item) = this.vault.items.get(row) else { return };
            let p = theme::palette();
            let quiet = if cell.selected { cell.text_color } else { style::secondary_text(&p) };
            let or_none = |text: &str| if text.trim().is_empty() { "—".to_owned() } else { text.to_owned() };
            let said = match cell.column.checked_sub(1).and_then(|c| shown.get(c)) {
                // (No key before each: every row had the same one, which says nothing.)
                None => {
                    if let Some(tail) = this.vault_pane.distinct_titles.get(&item.item_id).and_then(|title| title.strip_prefix(item.title.as_str())) {
                        return cell.text_keeping(g, &item.title, tail);
                    }
                    return cell.text(g, item.title.clone());
                }
                Some(&"Tags") => or_none(this.vault_pane.tags.get(row).map_or("", String::as_str)),
                Some(&"Key Use") => or_none(this.vault_pane.uses.get(row).copied().unwrap_or("")),
                Some(&"Shared") => or_none(this.vault_pane.sharing.get(row).map_or("", String::as_str)),
                Some(&"Username") => or_none(item.username.as_deref().unwrap_or_default()),
                Some(&"Site") => or_none(this.vault_pane.places.get(row).map_or("", String::as_str)),
                Some(&"Added By") => or_none(this.vault_pane.bys.get(row).map_or("", String::as_str)),
                Some(_) => or_none(this.vault_pane.added.get(row).map_or("", String::as_str)),
            };
            cell.text_with(g, said, style::ui_font(FontWeight::NORMAL), quiet);
        })
        .type_select(|this: &Self, row| {
            this.vault_pane
                .rows
                .get(this.vault_pane.items.app_row(row))
                .and_then(|&i| this.vault.items.get(i))
                .map(|i| SharedString::from(this.vault_pane.display_title(i).to_owned()))
                .unwrap_or_default()
        })
        .empty_text("No matching items")
        .on_open(cx.msg_with(|_: &usize| Msg::VaultEdit))
        .on_select(cx.msg(Msg::VaultPicked))
        .on_context(cx.msg_with(|(row, at): &(usize, olo_kit::Point<olo_kit::Pixels>)| Msg::VaultContext(*row, *at)));
        let table = sorts(table, cx, "vault-items", &self.vault_pane.items, &titles);
        let items: Element = if storage == VaultStorage::Moving {
            armada_empty_well_with("passwords", "Moving the Vault", "", true, avail_w.min(360.0), vec![olo_kit::widgets::turning_of(READING_RING)])
        } else if storage == VaultStorage::Unavailable {
            let retry = Button::new("Try Again").on_click(cx.msg(Msg::VaultRetry)).into_element();
            armada_empty_well_with("passwords", "Vault Service Unavailable", "Try the Vault again after the host’s service is running.", true, avail_w.min(360.0), vec![retry])
        } else if !has_project {
            armada_empty_well_for("passwords", "No Project Yet", "A Vault is a project’s. Launch a lead agent to make this host’s first project.", avail_h)
        } else if self.vault.items.is_empty() {
            armada_empty_well_for("passwords", "The Vault Is Empty", VaultReach::of(&self.vault).empty(), avail_h)
        } else {
            div().size_full().on_key_down(cx.listener(|this, e: &olo_kit::KeyDownEvent, cx| {
                if matches!(e.keystroke.key.as_str(), "delete" | "backspace") && !e.keystroke.modifiers.modified() {
                    this.message(Msg::RemoveSelectedVaultItem, cx);
                }
            })).child(table).into_element()
        };

        // Its heading, beside the way back to the agents where a page has that in its head.
        // (No count over the empty well, which says it.)
        let count = if has_project && !self.vault.items.is_empty() { olo_kit::words::count(self.vault_pane.rows.len() as u64, "1 item", "{n} items") } else { String::new() };
        let label_h = if self.tabs_folded { m::LABEL_ROW } else { m::CONTROL_HEIGHT };
        let mut heading = div().flex().flex_row().items_center().justify_between().w_full().flex_shrink_0().child(StringView::new("Vault").bold(true).height(label_h));
        if self.vault.supports_key_use && !self.vault.items.is_empty() {
            heading = heading.gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(&self.vault_pane.search));
        }
        if !count.is_empty() && avail_w > 380.0 {
            heading = heading.child(StringView::new(count).small(true).beside(style::PLAIN_SIZE).dim(true).height(m::LABEL_ROW));
        }
        let heading = if self.back_in_page() {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::TIGHT))
                .w_full()
                .flex_shrink_0()
                .child(ArrowButton::back("Show Agents").on_click(cx.msg(Msg::ShowSidebar)))
                .child(div().flex_1().min_w_0().child(heading))
                .into_element()
        } else {
            heading.into_element()
        };

        // (Under the table, the selected item's pane, as Activity's preview is under its
        // list; not over a whole-page state. The room for both is what the last layout gave,
        // told as it is laid out: on the first, a guess, put right before anything is drawn.)
        let show_split = self.vault_split().is_some();
        let guess = (avail_h - 4.0 * (m::CONTROL_HEIGHT + m::STACK)).max(0.0);
        let middle_h = self.vault_pane.middle_h.unwrap_or(guess);
        let rest = olo_kit::widgets::list_height(3, m::LIST_ROW, true);
        let split = self.vault_pane.details.split.clone();
        let (pane_h, _) = if show_split { crate::board::split_heights(&split, middle_h, rest) } else { (0.0, middle_h) };
        let behind_sidebar = self.side_pane.alone() && self.side_pane.showing();
        self.vault_details_show(show_split && pane_h > 0.0 && !split.gave_way() && !behind_sidebar, cx);
        let middle = if show_split {
            let on_change = cx.msg(Msg::VaultDetails(crate::vault_details::DetailsMsg::SplitMoved));
            let inner_w = avail_w - self.page_insets();
            crate::board::split_under(&split, pane_h, "Vault Details", on_change, items, |h| self.build_vault_details(cx, inner_w, h))
        } else {
            div().flex_1().min_h_0().w_full().child(items).into_element()
        };
        let middle = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .on_bounds_changed(cx.listener(|this: &mut Self, b: &Bounds<Pixels>, cx| {
                let h = f32::from(b.size.height);
                if this.vault_pane.middle_h != Some(h) {
                    this.vault_pane.middle_h = Some(h);
                    cx.invalidate();
                }
            }))
            .child(middle);

        let mut page =
            div().size_full().flex().flex_col().gap(px(m::STACK)).child(div().flex().flex_col().w_full().flex_shrink_0().gap(px(self.signing_gap(cx))).child(heading).children(self.signing_row(cx)));
        if self.can_install_vault() {
            let (label, description) = match storage {
                VaultStorage::Legacy => ("Set Up…", "Give the Vault its own account to protect the files that hold its passwords and keys."),
                VaultStorage::Unavailable => ("Install Again…", "Install the Vault service again if it doesn’t start."),
                _ => ("Update…", "Update the Vault service to match this host’s Armada daemon."),
            };
            let setting_up = self.vault_setting_up.as_ref() == Some(&self.host_key());
            let said = if setting_up { "Setting up the Vault service…" } else { description };
            let mut install = Button::new(label).enabled(!setting_up && self.conn.is_some()).on_click(cx.msg(Msg::VaultSetUp));
            if storage == VaultStorage::Legacy {
                install = install.tip("Armada will move the Vault. Backups made before the move may still contain the old key.");
            }
            page = page.child(
                div().w_full().flex().flex_row().items_center().gap(px(m::SPACING)).flex_shrink_0()
                    .child(div().flex_1().min_w_0().child(StringView::new(said).small(true).dim(true).wrap(true)))
                    .child(install),
            );
        }
        // (Whose it all is, said once: under the heading while there is anything in it and no
        // notice is shown. The update's notice says it; an older host's says otherwise, where
        // it would be false; the empty well says it in its own words. It stays while an alert
        // is open, the table giving the room, so nothing above it moves. In a window as short
        // as a horizontal third it gives way to the list, which kept a row and a half beside
        // it: the heading and the count stay.)
        let notice = self.vault_notice(cx);
        if let Some(said) = VaultReach::of(&self.vault).listed().filter(|_| storage != VaultStorage::Legacy && !self.vault.items.is_empty() && notice.is_none() && avail_h >= 200.0) {
            page = page.child(StringView::new(said).small(true).dim(true).wrap(true));
        }
        if let Some(notice) = notice {
            page = page.child(notice);
        }
        page = page.child(middle);
        if let Some(alert) = self.build_confirm_alert_for_tab(MainTab::Vault, cx) {
            page = page.child(alert);
        }
        if let Some(bar) = self.vault_saving_bar(cx) {
            page = page.child(bar);
        }

        // The footer: put one in by hand or from a person's store, take one out; when it was
        // last asked, and asking again. (Each button whole or not there, the last to go
        // first: what goes is in the row's menu, and the app's.)
        let has_item = !self.selected_vault_items.is_empty() && !self.vault.items.is_empty() && ready;
        let idle = self.pending_confirm.is_none() && self.sheet == InlineSheet::None;
        let tip = |button: Button| if has_project { button } else { button.tip("A Vault is a project’s: launch a lead agent to make this host’s first project.") };
        let default = has_project && self.vault.items.is_empty() && self.page_default();
        let add = tip(Button::new("Add Item…").default(default).enabled(can_add).on_click(cx.msg(Msg::OpenVaultAddDialog)));
        // (The ring round the default button takes room on both sides.)
        let ring = if default { 2. * olo_kit::widgets::DEFAULT_RING } else { 0. };
        let mut room = avail_w - self.page_insets() - add.natural_width() - ring;
        let mut fit = |button: Button| {
            let need = m::TIGHT + button.natural_width();
            if need > room {
                return None;
            }
            room -= need;
            Some(button)
        };
        // Reserve the project’s Edit and Share controls before fitting
        // the longer Import label between them.
        let edit = self.vault.supports_key_use.then(|| Button::new("Edit…").enabled(has_item && idle && self.selected_vault_items.len() == 1).on_click(cx.msg(Msg::VaultEdit))).and_then(&mut fit);
        let share = (storage == VaultStorage::Service).then(|| Button::new("Share").menu().enabled(has_item && idle)).and_then(&mut fit);
        let import = fit(tip(Button::new("Import from Passwords…").enabled(can_add).on_click(cx.msg(Msg::OpenVaultImportDialog))));
        let remove = import.as_ref().and_then(|_| fit(Button::new(self.remove_vault_label()).enabled(has_item && idle).on_click(cx.msg(Msg::RemoveSelectedVaultItem))));
        let mut footer = div().flex().flex_row().items_center().gap(px(m::TIGHT)).w_full().flex_shrink_0().child(add).children(edit).children(import);
        if let Some(share) = share {
            let button = share
                .on_click(cx.listener(|app, _, cx| {
                    app.open_vault_share_menu(cx);
                }))
                .into_element()
                .on_bounds_changed(cx.listener(|app, bounds: &Bounds<Pixels>, _| {
                    app.vault_pane.share_button = Some(*bounds);
                }));
            footer = footer.child(button);
        } else {
            self.vault_pane.share_button = None;
        }
        if let Some(remove) = remove {
            footer = footer.child(remove);
            let refresh = Button::new("Refresh").on_click(cx.listener(|this, _, cx| this.refresh_live(cx)));
            room -= refresh.natural_width() + 2. * m::TIGHT;
            if room >= 0. {
                footer = footer.child(div().flex_1().min_w_0());
                if let Some(at) = self.vault_pane.updated {
                    let text = olo_kit::tr!("Updated {}", crate::hhmm(at));
                    let width = f32::from(style::text_width(text.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
                    if width + m::TIGHT <= room {
                        footer = footer.child(StringView::new(text).small(true).beside(style::PLAIN_SIZE).dim(true).height(m::LABEL_ROW));
                    }
                }
                footer = footer.child(refresh);
            }
        }
        page.child(footer).into_element()
    }
}

struct CustomShare {
    date: Child<TextField>,
    apply: Arc<dyn Fn(i64) + Send + Sync>,
    error: bool,
}

impl CustomShare {
    fn open(now: DateTime<Local>, apply: impl Fn(i64) + Send + Sync + 'static) -> olo_kit::WindowHandle<Self> {
        let text = (now + chrono::Duration::hours(1)).format("%Y-%m-%d %H:%M").to_string();
        let apply = Arc::new(apply);
        // (Fixed, as every short form is: HACKING, "Windows fit what they show".)
        open_window(WindowOptions { fixed: true, ..WindowOptions::new("End Vault Share", 390.0, 1.0).dialog().child().fits_content() }, move |cx| {
            let date = cx.new_view(|_| TextField::new().name("End Date and Time").with_text(text.clone()));
            cx.subscribe(&date, |this: &mut Self, event: &TextFieldEvent, cx| match event {
                TextFieldEvent::Entered => this.message(true, cx),
                TextFieldEvent::Changed | TextFieldEvent::Typed(_) if this.error => {
                    this.error = false;
                    cx.invalidate();
                }
                _ => {}
            });
            date.focus(cx);
            Self { date, apply: apply.clone(), error: false }
        })
    }
}

impl View for CustomShare {
    type Message = bool;

    fn message(&mut self, save: bool, cx: &mut Cx<Self>) {
        if save {
            let end = NaiveDateTime::parse_from_str(self.date.read(cx).text().trim(), "%Y-%m-%d %H:%M").ok()
                .and_then(|date| Local.from_local_datetime(&date).single()).filter(|end| *end > Local::now());
            let Some(end) = end else {
                self.error = true;
                cx.invalidate();
                return;
            };
            (self.apply)(end.timestamp_millis());
        }
        cx.close_window();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let body = div().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET)).w_full()
            .child(StringView::new("Enter the local date and time as YYYY-MM-DD HH:MM.").wrap(true))
            .child(TextControl::new(cx, &self.date).label("End Date and Time"))
            .children(self.error.then(|| olo_kit::widgets::inline_error("Enter a valid date and time in the future.")))
            .child(button_row().child(Button::new("Cancel").on_click(cx.msg(false))).child(Button::new("Set").default(true).on_click(cx.msg(true))));
        crate::dialog_csd_wrap(olo_kit::words::tr("End Vault Share"), "vault-share", body.into_element(), cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::test_host::{ask, columns, folded_and_not};

    #[test]
    fn correcting_a_share_date_clears_the_warning_before_the_next_submit() {
        let _lint = olo_kit::lint::Lint::new();
        let window = CustomShare::open(Local::now(), |_| panic!("an invalid date changed the share"));
        let warning = || olo_kit::lint::nodes(&window).iter().any(|n| n.role == "Error");
        ask(&window, |dialog, cx| {
            dialog.date.update(cx, |field, cx| field.set_text("2000-01-01 10:00", cx));
            dialog.message(true, cx);
        });
        assert!(warning());
        ask(&window, |_, cx| cx.headless_key("backspace")).recv_timeout(crate::projects::test_host::WAIT).unwrap();
        let (edited, focused) = ask(&window, |dialog, cx| (dialog.date.read(cx).text().to_owned(), dialog.date.is_focused(cx)));
        let still_shown = warning();
        window.close();
        assert_eq!(edited, "2000-01-01 10:0");
        assert!(focused);
        assert!(!still_shown, "the warning still describes the previous date");
    }

    #[test]
    fn stop_sharing_requires_a_live_share_in_the_selection() {
        let _lint = olo_kit::lint::Lint::new();
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = open_window(WindowOptions::new("Olo Agent Armada", 1060., 680.), move |cx| ArmadaApp::with_config(None, config, cx));
        let choices = ask(&window, |app, cx| {
            let item = |id, share: VaultShare| {
                serde_json::from_value(serde_json::json!({
                    "item_id": id, "tree_id": "t", "title": id, "share": share,
                    "category": "login", "created_by": "sam", "created_at": 0, "updated_at": 0
                }))
                .unwrap()
            };
            app.connecting = true;
            app.active_tree = Some("t".into());
            app.tab = MainTab::Vault;
            app.vault = VaultSnapshot {
                tree_id: "t".into(),
                storage: VaultStorage::Service,
                items: vec![item("private", VaultShare::Off), item("expired", VaultShare::Until(1)), item("shared", VaultShare::On)],
                ..Default::default()
            };
            app.vault_changed();
            cx.invalidate();
            [vec!["private"], vec!["expired"], vec!["private", "shared"]].map(|ids| {
                app.select_vault_items(ids.into_iter().map(str::to_owned).collect());
                let menus = app.menus(cx);
                ["vault.share.on", "vault.share.off"].map(|command| menus.iter().find_map(|m| m.find_action(command)).unwrap().enabled)
            })
        });
        assert_eq!(choices, [[true, false], [true, false], [true, true]]);
        olo_kit::lint::settle(&window);
        assert!(ask(&window, |app, cx| app.command("vault.share", cx)));
        let popup = olo_kit::lint::drawn(&window, olo_kit::menu::shown).expect("Share opens at the button");
        assert!(popup.find_action("vault.share.off").is_some_and(|a| a.enabled));
        window.close();
    }

    #[test]
    fn reimported_vault_items_keep_distinct_names_through_search_and_remove() {
        const TITLE: &str = "Sam’s long signing key for the staging database";
        let root = crate::test_dir::TestDir::new("vault-titles");
        if !crate::projects::test_host::alone_with("en", "vault_tab::tests::reimported_vault_items_keep_distinct_names_through_search_and_remove", |child| {
            child.env_clear().env("OLO_LANGUAGE", "en").env("HOME", &*root).env("XDG_RUNTIME_DIR", &*root).env("TMPDIR", &*root);
        }) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = open_window(WindowOptions::new("Olo Agent Armada", 520., 680.), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, |app, cx| {
            let item = |id: &str, title: &str| {
                serde_json::from_value(serde_json::json!({
                    "item_id": id, "tree_id": "t", "title": title, "source_op_ref": "op://work/key",
                    "category": "login", "created_by": "sam", "created_at": 0, "updated_at": 0
                }))
                .unwrap()
            };
            app.connecting = true;
            app.active_tree = Some("t".into());
            app.vault = VaultSnapshot {
                tree_id: "t".into(),
                supports_key_use: true,
                storage: VaultStorage::Service,
                items: vec![item("vi-0000000a1234", TITLE), item("vi-0000000b1234", TITLE), item("vi-0000000c1234", "Single")],
                ..Default::default()
            };
            app.vault_changed();
            app.tab = MainTab::Vault;
            app.side_pane.set_collapsed(true);
            cx.invalidate();
        });
        let rows = || {
            olo_kit::lint::drawn(&window, |cx| {
                olo_kit::agent::tree(cx)
                    .nodes
                    .into_iter()
                    .filter(|n| n.role == "Row")
                    .filter_map(|n| {
                        let title = n.name?.split("  ").next()?.to_owned();
                        (title.starts_with(TITLE) || title.starts_with("Single")).then_some(title)
                    })
                    .collect::<Vec<_>>()
            })
        };
        let search = |text: String| {
            ask(&window, move |app, cx| {
                app.vault_pane.search.update(cx, |s, cx| s.set_text(text, cx));
                app.vault_filter(cx);
            })
        };
        assert!(rows().contains(&"Single".to_owned()));
        search(TITLE.to_owned());
        let shown = rows();
        assert_eq!(shown.len(), 2, "{shown:?}");
        assert_ne!(shown[0], shown[1]);
        search(shown[1].clone());
        assert_eq!(rows(), [shown[1].clone()]);
        ask(&window, |app, cx| {
            app.vault_pane.items.state_mut().selected = [0].into_iter().collect();
            app.message(Msg::VaultPicked, cx);
            app.message(Msg::RemoveSelectedVaultItem, cx);
            assert_eq!(app.selected_vault_items, ["vi-0000000b1234"]);
            assert_eq!(app.vault.items[1].title, TITLE);
        });
        let question = format!("Remove “{}” from the Vault?", shown[1]);
        assert!(olo_kit::lint::drawn(&window, move |cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref() == Some(question.as_str()))));
        window.close();
    }

    #[test]
    fn the_vault_footer_dates_only_its_own_projects_updates() {
        let _lint = olo_kit::lint::Lint::new();
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = open_window(WindowOptions::new("Olo Agent Armada", 1240., 680.), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, |app, cx| {
            app.connecting = true;
            app.active_tree = Some("t".into());
            app.tab = MainTab::Vault;
            app.side_pane.set_collapsed(true);
            app.vault = VaultSnapshot { tree_id: "t".into(), storage: VaultStorage::Service, ..Default::default() };
            app.vault_changed();
            cx.invalidate();
        });
        let pushed = |tree: &'static str| {
            ask(&window, move |app, cx| {
                let snapshot = VaultSnapshot { tree_id: tree.into(), storage: VaultStorage::Service, ..Default::default() };
                app.message(Msg::Push(Box::new(olo_armada_proto::ServerPush::VaultUpdated(snapshot))), cx);
            });
            olo_kit::lint::settle(&window);
            olo_kit::lint::nodes(&window).into_iter().filter_map(|node| node.name).collect::<Vec<_>>()
        };
        let now = || chrono::Local::now().time();
        let stamp = |at| olo_kit::tr!("Updated {}", crate::hhmm(at));
        let before = now();
        let other = pushed("other");
        let here = pushed("t");
        let times = [stamp(before), stamp(now())];
        assert!(!times.iter().any(|time| other.contains(time)), "another project stamped this Vault");
        assert!(times.iter().any(|time| here.contains(time)), "the Vault omitted the time of its last push");
        assert!(ask(&window, |app, _| app.last_updated.is_none()), "the Vault changed the Providers timestamp");
        window.close();
    }

    #[test]
    fn vault_footer_actions_stay_on_one_line_as_the_window_narrows() {
        use crate::projects::test_host::{alone_in_each, drawn_sized};
        if alone_in_each(&["en", "de", "ru"], "vault_tab::tests::vault_footer_actions_stay_on_one_line_as_the_window_narrows").is_none() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = open_window(WindowOptions::new("Olo Agent Armada", 1060., 680.), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, |app, cx| {
            app.connecting = true;
            app.active_tree = Some("t".into());
            app.vault = VaultSnapshot { tree_id: "t".into(), shared_with_project: true, storage: VaultStorage::Service, supports_key_use: true, ..Default::default() };
            app.vault_changed();
            app.tab = MainTab::Vault;
            app.vault_pane.updated = chrono::NaiveTime::from_hms_opt(13, 48, 0);
            app.side_pane.set_collapsed(true);
            cx.invalidate();
        });
        let labels = ["Add Item…", "Edit…", "Import from Passwords…", "Share", "Remove Item…", "Refresh"].map(olo_kit::words::tr);
        for width in [1060., 820., 700., 620., 512., 430., 400., 380., MIN_WIDTH] {
            let (nodes, _) = drawn_sized(&window, width, 680., |nodes| nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(labels[0])));
            let buttons: Vec<_> = nodes.iter().filter(|n| n.role == "Button" && n.name.as_deref().is_some_and(|word| labels.contains(&word))).collect();
            let add = buttons.iter().find(|n| n.name.as_deref() == Some(labels[0])).unwrap();
            if width == 1060. {
                assert_eq!(buttons.len(), labels.len(), "{labels:?}");
            }
            for button in &buttons {
                assert!(!button.offscreen && (add.y - button.y).abs() < 1. && button.x + button.width <= width + 0.5, "at {width} pt: {button:?}, Add at {}", add.y);
            }
        }
        window.close();
    }

    /// The Vault's columns are laid out for the page's own width, its tabs folded into their
    /// pop-up or not: a page as wide either way has the same columns, each as wide. (Fault:
    /// folded, no panel is round the page and it is told its own width, but the panel's 16
    /// points were taken off it all the same: the last column drew 16 points wider than
    /// given and the Title 16 narrower, and a short column went where it fitted: builder-6,
    /// folded-width.)
    #[test]
    fn the_vaults_columns_have_the_pages_width_folded_or_not() {
        let _lint = olo_kit::lint::Lint::new();
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 640.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let item = |id: &str, title: &str| serde_json::json!({ "item_id": id, "tree_id": "t", "title": title, "category": "login", "username": "sam", "created_by": "sam", "created_at": 0, "updated_at": 0 });
        let vault: VaultSnapshot = serde_json::from_value(serde_json::json!({ "tree_id": "t", "owner_handle": "", "items": [item("v1", "Stripe"), item("v2", "Staging database")] })).unwrap();
        ask(&window, move |app, cx| {
            app.connecting = true;
            app.active_tree = Some("t".into());
            app.vault = vault;
            app.vault_changed();
            app.tab = MainTab::Vault;
            cx.invalidate();
        });
        let (folded, unfolded) = folded_and_not(&window, |nodes| columns(nodes).iter().any(|(title, _)| title == "Title"));
        assert_eq!(columns(&folded), columns(&unfolded), "the Vault's columns folded, and unfolded in a page as wide");
        window.close();
    }

    /// An Import window that is open hears of its host's update as the app does. (Fault: it
    /// went on saying what to do before an import that had been done since, and left out
    /// what the host could keep by then.)
    #[test]
    fn an_open_import_window_hears_of_its_hosts_update() {
        use crate::projects::test_host::{WAIT, comes_to_show};
        const BEFORE: &str = "This computer’s Olo is older and keeps only each item’s fields and tags. To bring attachments and sections too, update Olo on this computer before you import.";
        if crate::pins::pin_files::tests::in_a_home_of_its_own("vault_tab::tests::an_open_import_window_hears_of_its_hosts_update").is_none() {
            return;
        }
        // SAFETY: the process is this test's alone, with no window up yet. (The window asks
        // the person's password store for its list: none here.)
        unsafe { std::env::set_var("OLO_ARMADA_OP_BIN", "/bin/false") };
        let _lint = olo_kit::lint::Lint::new();
        let vault = |whole: bool| {
            serde_json::from_value::<VaultSnapshot>(
                serde_json::json!({ "tree_id": "t", "owner_handle": "", "supports_key_use": true, "keeps_whole_items": whole, "keeps_sections": whole, "items": [] }),
            )
            .unwrap()
        };
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: "/nowhere".into(), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        let older = vault(false);
        let import = ask(&window, move |app, _| {
            app.connecting = false;
            app.conn = Some(conn.clone());
            app.active_tree = Some("t".into());
            app.vault = older;
            app.vault_changed();
            app.open_vault_import(conn, "t".into(), Arc::new(|_, _| {}));
            app.vault_pane.imports[0].window.clone()
        });
        assert!(comes_to_show(&import, BEFORE), "nothing is said of what an older Olo leaves out");
        let news = vault(true);
        ask(&window, move |app, cx| app.message(Msg::Push(Box::new(olo_armada_proto::ServerPush::VaultUpdated(news))), cx));
        let until = std::time::Instant::now() + WAIT;
        while crate::projects::test_host::shows(&import, BEFORE) {
            assert!(std::time::Instant::now() < until, "the open window never heard of the update");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        olo_kit::lint::settle(&import);
        let close = olo_kit::lint::nodes(&import).into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Close")).unwrap();
        let bottom = ask(&import, |_, cx| f32::from(cx.viewport_size().height)) - close.y - close.height;
        let open = ask(&window, |app, cx| {
            app.message(Msg::OpenVaultImportDialog, cx);
            app.vault_pane.imports.iter().filter(|i| i.window.is_open()).count()
        });
        let (send, queued) = std::sync::mpsc::channel();
        import.update(move |_, cx| send.send(cx.headless_key("escape")).unwrap());
        queued.recv_timeout(WAIT).unwrap().recv_timeout(WAIT).unwrap();
        let (send, replied) = std::sync::mpsc::channel();
        import.update(move |_, _| send.send(()).unwrap());
        let closed = replied.recv_timeout(WAIT) == Err(std::sync::mpsc::RecvTimeoutError::Disconnected);
        window.close();
        assert!(open == 1 && closed && bottom <= m::WINDOW_INSET + 2., "{open} imports open, Escape closed the first {closed}, {bottom} pt under Close");
    }

    /// The question about removing several items goes with the selection it was asked over.
    /// Another selection, a row's menu on another row, an item gone in the host's news, an
    /// item of the window's own landing, or a search that hides one of them puts it away,
    /// and an answer sent after reaches nobody. The same selection said again, news that
    /// keeps every item and a search that hides none leave it. One item's question names
    /// it, and stays. (Fault: the card stood while other rows were selected. It counted
    /// items no longer highlighted, and its answer removed them.)
    #[test]
    fn a_remove_question_about_several_items_goes_with_the_selection() {
        use crate::projects::test_host::{WAIT, serve};
        fn item(id: &str, title: &str) -> serde_json::Value {
            serde_json::json!({ "item_id": id, "tree_id": "t", "title": title, "category": "login", "username": "sam", "created_by": "sam", "created_at": 0, "updated_at": 0 })
        }
        // (Alpha, Beta and Gamma, as the table orders them, less the one named.)
        fn vault(without: &str) -> VaultSnapshot {
            let items: Vec<_> = [("v1", "Alpha"), ("v2", "Beta"), ("v3", "Gamma")].into_iter().filter(|(id, _)| *id != without).map(|(id, title)| item(id, title)).collect();
            serde_json::from_value(serde_json::json!({ "tree_id": "t", "owner_handle": "", "supports_key_use": true, "items": items })).unwrap()
        }
        // (The host's news of the Vault.)
        fn news(app: &mut ArmadaApp, without: &str, cx: &mut Cx<ArmadaApp>) {
            app.message(Msg::Push(Box::new(olo_armada_proto::ServerPush::VaultUpdated(vault(without)))), cx);
        }
        fn search(app: &mut ArmadaApp, text: &'static str, cx: &mut Cx<ArmadaApp>) {
            app.vault_pane.search.update(cx, |s, cx| s.set_text(text, cx));
            app.message(Msg::VaultFilter, cx);
        }
        fn asked_about(app: &ArmadaApp) -> Option<Vec<String>> {
            match &app.pending_confirm {
                Some(ConfirmAction::RemoveVaultItems { item_ids, .. }) => Some(item_ids.clone()),
                _ => None,
            }
        }
        // (A late answer sent, then the question put away, so the next case starts clean.)
        fn answer_late(app: &mut ArmadaApp, cx: &mut Cx<ArmadaApp>) {
            app.message(Msg::ExecuteConfirm, cx);
            app.message(Msg::CancelConfirm, cx);
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("vault-question-test");
        let sock = dir.join("d.sock");
        let asked = serve(&sock, |req| match req {
            Request::VaultRemove { .. } | Request::VaultRemoveMany { .. } => Ok(ResponseData::Ok),
            _ => Err(("not_here".into(), "not in this test".into())),
        });
        let user = UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        let config = crate::config::ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, move |app, cx| {
            app.connecting = false;
            app.conn = Some(conn);
            app.active_tree = Some("t".into());
            app.vault = vault("");
            app.vault_changed();
            app.tab = MainTab::Vault;
            cx.invalidate();
        });
        let ids = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        let select = |rows: &'static [usize]| {
            ask(&window, move |app, cx| {
                app.vault_pane.items.state_mut().selected = rows.iter().copied().collect();
                app.message(Msg::VaultPicked, cx);
            })
        };
        // (The question about two rows, opened as the foot's Remove Items… opens it: about
        // Alpha and Gamma where it must not be answered, about Beta and Gamma in the end.)
        let ask_of = |rows: &'static [usize], about: &[&str]| {
            select(rows);
            let asked = ask(&window, |app, cx| {
                app.message(Msg::RemoveSelectedVaultItem, cx);
                asked_about(app)
            });
            assert_eq!(asked, Some(ids(about)), "Remove asked nothing of two items");
        };
        let ask_outer = || ask_of(&[0, 2], &["v1", "v3"]);
        let mut wrong: Vec<String> = Vec::new();

        for storage in [VaultStorage::Moving, VaultStorage::Unavailable] {
            ask_outer();
            let stands = ask(&window, move |app, cx| {
                let mut changed = vault("");
                changed.storage = storage;
                app.message(Msg::Push(Box::new(olo_armada_proto::ServerPush::VaultUpdated(changed))), cx);
                let stands = asked_about(app).is_some();
                answer_late(app, cx);
                news(app, "", cx);
                stands
            });
            if stands {
                wrong.push(format!("Remove still offered while storage was {storage:?}"));
            }
        }

        for removed in [false, true] {
            let title = ask(&window, move |app, cx| {
                let landed = serde_json::from_value(item("v1", "Original")).unwrap();
                let delayed = Msg::VaultItemLanded(app.project_generation, app.pushed.count(), landed, removed, None);
                news(app, if removed { "v1" } else { "" }, cx);
                app.message(delayed, cx);
                let title = app.vault.items.iter().find(|i| i.item_id == "v1").map(|i| i.title.clone());
                news(app, "", cx);
                title
            });
            if title.as_deref() != (!removed).then_some("Alpha") {
                wrong.push(format!("the late Vault reply undid a change, leaving {title:?}"));
            }
        }

        // The same rows said again leave the question. Another row puts it away.
        ask_outer();
        select(&[0, 2]);
        let stood = ask(&window, |app, _| asked_about(app).is_some());
        select(&[1]);
        let stands = ask(&window, |app, cx| {
            let stands = app.pending_confirm.is_some();
            answer_late(app, cx);
            stands
        });
        if (stood, stands) != (true, false) {
            wrong.push(format!("the same rows selected again, then another: the question stood, stands: {:?}", (stood, stands)));
        }

        // A row's menu: on a row of the selection it leaves the question; on another it
        // selects that row alone, and the question goes.
        ask_outer();
        let came = ask(&window, |app, cx| {
            let at = olo_kit::point(olo_kit::px(40.0), olo_kit::px(40.0));
            app.message(Msg::VaultContext(0, at), cx);
            olo_kit::menu::put_away(cx);
            let own = asked_about(app).is_some();
            app.message(Msg::VaultContext(1, at), cx);
            olo_kit::menu::put_away(cx);
            let came = (own, app.pending_confirm.is_some(), app.selected_vault_items.clone());
            answer_late(app, cx);
            came
        });
        if came != (true, false, ids(&["v2"])) {
            wrong.push(format!("a row's menu: the question stood over a row of the selection, stands over another, what is selected: {came:?}"));
        }

        // The host's news of the Vault. With every item there the question stands. With
        // Alpha gone, Gamma alone is selected and the question goes.
        ask_outer();
        let came = ask(&window, |app, cx| {
            news(app, "", cx);
            let stood = asked_about(app).is_some();
            news(app, "v1", cx);
            let came = (stood, app.pending_confirm.is_some(), app.selected_vault_items.clone());
            answer_late(app, cx);
            news(app, "", cx);
            came
        });
        if came != (true, false, ids(&["v3"])) {
            wrong.push(format!("the Vault's news: the question stood with every item there, stands with Alpha gone, what is selected: {came:?}"));
        }

        // An item this window added lands, and is selected alone.
        ask_outer();
        let came = ask(&window, |app, cx| {
            let landed: olo_armada_proto::VaultItemSummary = serde_json::from_value(item("v4", "Delta")).unwrap();
            app.message(Msg::VaultItemLanded(app.project_generation, app.pushed.count(), landed, false, None), cx);
            let came = (app.pending_confirm.is_some(), app.selected_vault_items.clone());
            answer_late(app, cx);
            news(app, "", cx);
            came
        });
        if came != (false, ids(&["v4"])) {
            wrong.push(format!("an item landed: the question stands, what is selected: {came:?}"));
        }

        // The search. One that hides neither item leaves the question. One that hides
        // Gamma leaves Alpha selected, and the question goes.
        ask_outer();
        let came = ask(&window, |app, cx| {
            search(app, "a", cx);
            let stood = asked_about(app).is_some();
            search(app, "alp", cx);
            let came = (stood, app.pending_confirm.is_some(), app.selected_vault_items.clone());
            answer_late(app, cx);
            search(app, "", cx);
            came
        });
        if came != (true, false, ids(&["v1"])) {
            wrong.push(format!("the search: the question stood with neither item hidden, stands with Gamma hidden, what is selected: {came:?}"));
        }

        // One item's question names it, and stays whatever is selected after.
        select(&[0]);
        let stands = ask(&window, |app, cx| {
            app.message(Msg::RemoveSelectedVaultItem, cx);
            app.vault_pane.items.state_mut().selected = [1].into();
            app.message(Msg::VaultPicked, cx);
            let stands = matches!(&app.pending_confirm, Some(ConfirmAction::RemoveVaultItem { item_id, .. }) if item_id == "v1");
            app.message(Msg::CancelConfirm, cx);
            stands
        });
        if !stands {
            wrong.push("the question about Alpha alone went as Beta was selected".to_owned());
        }

        // An answer looks at the selection too. (Set apart by hand: no press leaves the
        // question over another selection now.)
        ask_outer();
        ask(&window, |app, cx| {
            app.selected_vault_items = vec!["v2".to_owned()];
            app.message(Msg::ExecuteConfirm, cx);
        });

        // Asked of Beta and Gamma, and answered: the first removal the daemon hears, and
        // of those two. Alpha was asked about only where no answer may be taken.
        ask_of(&[1, 2], &["v2", "v3"]);
        ask(&window, |app, cx| app.message(Msg::ExecuteConfirm, cx));
        let heard = loop {
            match asked.recv_timeout(WAIT).expect("the daemon is asked to remove") {
                Request::VaultRemoveMany { item_ids, .. } => break format!("remove {}", item_ids.join(" ")),
                Request::VaultRemove { item_id, .. } => break format!("remove {item_id}"),
                _ => {}
            }
        };
        assert_eq!((wrong, heard.as_str()), (Vec::new(), "remove v2 v3"));
        window.close();
    }
}
