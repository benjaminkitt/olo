//! Importing items from a person's own password store (Olo Passwords or 1Password, through
//! `op`) into a project’s Vault. (Adding
//! one by hand is the Vault's Add Item…, `vault_add_dialog`.)
//!
//! A real store has thousands of items, so the list is one to work in: it loads as the
//! window opens, narrows as you type (every word, in an item's name, vault, username or
//! address) and by vault, takes a selection of many (⌘ and ⇧, ⌘A), and imports them one
//! after another with what is done so far said and a Stop. One that fails doesn't end the
//! rest: what failed is listed when the others are in.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use olo_armada_proto::{OpItemOverview, ResponseData, VaultItemSummary, VaultPrivateImport};
use olo_kit::{
    Child, Cx, Element, FontWeight, IntoElement as _, Painter, ParentElement as _, SharedString, Styled as _, View, WindowOptions, div, metrics as m, open_window, px, style, theme,
    widgets::{BBox, Button, Cell, CheckBox, Column, ColumnListView, ListModel, MenuField, StringView, TextControl, TextField, TextFieldEvent, button_row, inline_error},
};

use crate::transport::ArmadaConn;

/// How far the wait's busy bar has moved (a quarter each tick, four a second) when its
/// words are put up, and when they have stood long enough to be taken away.
const WORDS_AFTER: f32 = 0.5;
const WORDS_STAND: f32 = 1.0;

/// Told each item as it lands in the vault (the window stays open while more follow).
pub type OnVaultImported = Arc<dyn Fn(VaultItemSummary) + Send + Sync>;

pub struct VaultImportDialog {
    conn: Arc<ArmadaConn>,
    tree_id: String,
    /// Who will use what is imported, as the host says.
    reach: crate::vault_tab::VaultReach,
    share: bool,
    choice: Option<crate::vault_key::Choice>,
    chosen_key: Option<String>,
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
    /// An import under way: how many of how many are done, and its Stop.
    importing: Option<(usize, usize, Arc<AtomicBool>)>,
    error: Option<String>,
    on_imported: OnVaultImported,
}

#[derive(Clone)]
pub enum VaultImportMsg {
    Policy(crate::vault_key::Change),
    Reload,
    /// The store is still being read: its busy bar moves on.
    Tick,
    Loaded(Result<Vec<OpItemOverview>, String>),
    Narrowed,
    SelectVault(usize),
    SelectionChanged,
    /// A title of the list's was clicked: its rows are sorted by it (kept while the dialog
    /// is open, through each search).
    Sorted,
    ImportSelected,
    Share(bool),
    /// One item is in the vault (`Ok`), or failed (its name and why).
    Progress(Result<Box<VaultItemSummary>, (String, String)>),
    /// The import ended: stopped or through, with the failures.
    ImportEnded(Vec<(String, String)>),
    StopImport,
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
    pub fn open(conn: Arc<ArmadaConn>, tree_id: String, reach: crate::vault_tab::VaultReach, on_imported: OnVaultImported) {
        let opts = WindowOptions::new("Import into the Vault", 640.0, 480.0).dialog().child().fits_content();
        open_window(opts, move |cx| Self::new(conn, tree_id, reach, on_imported, cx));
    }

    fn new(conn: Arc<ArmadaConn>, tree_id: String, reach: crate::vault_tab::VaultReach, on_imported: OnVaultImported, cx: &mut Cx<Self>) -> Self {
        let search = cx.new_view(|_| TextField::new().name("Search").hint("Name, tag, vault, username or address"));

        cx.subscribe(&search, |this, ev: &TextFieldEvent, cx| match ev {
            TextFieldEvent::Changed | TextFieldEvent::Typed(_) => this.message(VaultImportMsg::Narrowed, cx),
            TextFieldEvent::Entered => this.message(VaultImportMsg::ImportSelected, cx),
        });
        search.focus(cx);

        let this = Self {
            conn,
            tree_id,
            reach,
            choice: (reach == crate::vault_tab::VaultReach::Keys).then(crate::vault_key::Choice::new),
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
            phase: 0.0,
            tick: None,
            answer: None,
            listed_once: false,
            importing: None,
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
        let messenger = cx.messenger();
        olo_kit::app_kit::pool::run(move || {
            let res = olo_armada_proto::op_cli::list_items(None).map_err(|e| e.to_string());
            messenger.send(VaultImportMsg::Loaded(res));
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

    /// The items selected, in the list's order.
    fn selected(&self) -> Vec<OpItemOverview> {
        self.list.selected_rows().into_iter().filter_map(|row| self.shown.get(row)).filter_map(|&i| self.items.get(i)).cloned().collect()
    }

    // A Key Use belongs to the one item selected when it was chosen.
    // Keep the sharing preset when selecting a new item or a batch.
    fn selection_changed(&mut self) {
        if let Some(id) = &self.chosen_key
            && !matches!(self.selected().as_slice(), [item] if &item.id == id)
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
        self.importing = Some((0, picked.len(), stop.clone()));
        self.error = None;
        let (conn, tree_id, messenger) = (self.conn.clone(), self.tree_id.clone(), cx.messenger());
        let share = self.share;
        let choice = self.choice;
        olo_kit::app_kit::pool::run(move || {
            let mut failed = Vec::new();
            for item in picked {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                // (By its id, in its vault: two items may share a name, and a name may hold a `/`.)
                let res = olo_armada_proto::op_cli::fetch_item(&item.id, Some(&item.vault_name)).map_err(|e| e.to_string()).and_then(|got| {
                    let item = VaultPrivateImport {
                        tree_id: tree_id.clone(),
                        title: got.title,
                        category: got.category,
                        url: got.url,
                        username: got.username,
                        source_op_ref: Some(got.source_op_ref),
                        fields: got.fields,
                    };
                    let request = if let Some(choice) = choice { olo_armada_proto::Request::VaultPut { item, options: choice.options(Some(got.tags)) } } else { item.request(share) };
                    match conn.call(request)? {
                        ResponseData::VaultItem(summary) => Ok(Box::new(summary)),
                        _ => Err(olo_kit::words::tr("the host answered something else than the item").into()),
                    }
                });
                match res {
                    Ok(summary) => {
                        messenger.send(VaultImportMsg::Progress(Ok(summary)));
                    }
                    Err(why) => {
                        failed.push((item.title.clone(), why.clone()));
                        messenger.send(VaultImportMsg::Progress(Err((item.title, why))));
                    }
                }
            }
            messenger.send(VaultImportMsg::ImportEnded(failed));
        })
        .detach();
        cx.invalidate();
    }
}

impl View for VaultImportDialog {
    type Message = VaultImportMsg;

    fn window_closing(&mut self, _cx: &mut Cx<Self>) {
        // (An import under way ends with its window: nothing more is asked of the store.)
        if let Some((_, _, stop)) = &self.importing {
            stop.store(true, Ordering::SeqCst);
        }
    }

    fn message(&mut self, msg: VaultImportMsg, cx: &mut Cx<Self>) {
        match msg {
            VaultImportMsg::Reload => self.reload(cx),
            VaultImportMsg::Tick => {
                if self.loading {
                    self.phase += 0.25;
                    if self.phase >= WORDS_STAND
                        && let Some(answer) = self.answer.take()
                    {
                        self.message(VaultImportMsg::Loaded(answer), cx);
                    }
                    // (Nothing is drawn of the wait before its words are: the ticks
                    // till then change nothing to see.)
                    if self.phase >= WORDS_AFTER {
                        cx.invalidate();
                    }
                }
            }
            // (Come while the wait's words had only just been put up: kept till they
            // have stood their half second.)
            VaultImportMsg::Loaded(answer) if self.loading && (WORDS_AFTER..WORDS_STAND).contains(&self.phase) => self.answer = Some(answer),
            VaultImportMsg::Loaded(Ok(mut items)) => {
                self.read(cx);
                // (By name, as a list to find something in is: the store gives them
                // newest first, "Stripe staging 3000" over "Backblaze internal 2999".)
                items.sort_by_cached_key(|i| (i.title.to_lowercase(), i.vault_name.to_lowercase()));
                self.haystacks = items.iter().map(haystack).collect();
                let mut vaults: Vec<String> = items.iter().map(|i| i.vault_name.clone()).collect();
                vaults.sort_by_key(|v| v.to_lowercase());
                vaults.dedup();
                self.vaults = vaults;
                self.vault_idx = 0;
                self.items = items;
                self.renarrow(cx);
            }
            VaultImportMsg::Loaded(Err(e)) => {
                self.read(cx);
                self.error = Some(olo_kit::tr!("Couldn’t read your password store: {}", e));
                cx.invalidate();
            }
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
                    let selected = self.selected();
                    let [item] = selected.as_slice() else { return };
                    self.chosen_key = Some(item.id.clone());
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
            VaultImportMsg::Progress(res) => {
                if let Some((done, _, _)) = &mut self.importing {
                    *done += 1;
                }
                if let Ok(summary) = res {
                    (self.on_imported)(*summary);
                }
                cx.invalidate();
            }
            VaultImportMsg::ImportEnded(failed) => {
                let stopped = self.importing.take().is_some_and(|(done, of, _)| done < of);
                if failed.is_empty() && !stopped {
                    cx.close_window();
                    return;
                }
                if !failed.is_empty() {
                    let (first, why) = &failed[0];
                    self.error = Some(match failed.len() {
                        1 => olo_kit::tr!("“{}” was not imported: {}", first, why),
                        n => olo_kit::tr!("{} were not imported. “{}”: {}", olo_kit::words::count(n as u64, "1 item", "{n} items"), first, why),
                    });
                }
                cx.invalidate();
            }
            VaultImportMsg::StopImport => {
                if let Some((_, _, stop)) = &self.importing {
                    stop.store(true, Ordering::SeqCst);
                }
            }
            VaultImportMsg::Cancel => cx.close_window(),
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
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
            (Some((done, of, _)), ..) => olo_kit::tr!("Importing {} of {}…", (done + 1).min(*of), of),
            (None, true, ..) | (None, _, _, 0) => String::new(),
            (None, _, shown, n) if shown == n => all,
            (None, _, shown, _) => olo_kit::tr!("{} of {}", shown, all),
        };

        let import_label = match chosen {
            0 | 1 => olo_kit::words::tr("Import").to_owned(),
            n => olo_kit::words::count(n as u64, "Import 1 Item", "Import {n} Items"),
        };
        let mut actions = div().flex().flex_row().items_center().justify_between().gap(px(m::SPACING)).w_full().child(StringView::new(said).small(true).dim(true).cut(true).height(m::LABEL_ROW));
        actions = actions.child(if self.importing.is_some() {
            Button::new("Stop").on_click(cx.msg(VaultImportMsg::StopImport))
        } else {
            Button::new(import_label).default(chosen > 0 && !self.loading).enabled(chosen > 0 && !busy && !self.loading).on_click(cx.msg(VaultImportMsg::ImportSelected))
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
                        .enabled(!self.loading && !self.vaults.is_empty())
                        .on_change(cx.msg_with(|i: &usize| VaultImportMsg::SelectVault(*i))),
                ),
            )
            .child(div().h(px(232.0)).w_full().child(listed));
        if let Some(choice) = self.choice {
            let divider = olo_kit::widgets::divider_for(&["Key Use:", "Sharing:"]);
            store_box = store_box.child(choice.controls(cx, VaultImportMsg::Policy, divider, !busy, chosen == 1));
        } else if self.reach == crate::vault_tab::VaultReach::Selective {
            store_box = store_box.child(CheckBox::new("Share with project’s agents", self.share).enabled(!busy).on_toggle(cx.msg_with(|v: &bool| VaultImportMsg::Share(*v))));
        }
        let store_box = store_box.child(actions);

        // (Whose it will be, said before anything is chosen, as the host has it.)
        let mut col = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .child(StringView::new(self.reach.importing()).wrap(true))
            .child(store_box);
        if let Some(err) = &self.error {
            col = col.child(inline_error(err.clone()));
        }
        let buttons =
            button_row().child(Button::new("Reload").enabled(!self.loading && !busy).on_click(cx.msg(VaultImportMsg::Reload))).child(Button::new("Close").on_click(cx.msg(VaultImportMsg::Cancel)));

        crate::dialog_csd_wrap(olo_kit::words::tr("Import into the Vault"), "vault-import-border", col.child(buttons).into_element(), cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, vault: &str, user: Option<&str>, url: Option<&str>) -> OpItemOverview {
        OpItemOverview { tags: vec![], id: title.to_lowercase(), title: title.into(), vault_name: vault.into(), category: "LOGIN".into(), username: user.map(Into::into), url: url.map(Into::into) }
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
        use crate::projects::test_host::{WAIT, ask};
        use olo_kit::{MouseButton, point};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::TestDir::new("import-sort");
        let user = olo_armada_proto::UserIdentity { handle: "dana".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: dir.join("nowhere.sock"), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT });
        // (Made as `new` makes it, without its ask of the person's password store: the list
        // is given as the store would give it.)
        let window = olo_kit::open_window(WindowOptions::new("Import into the Vault", 640.0, 480.0), move |cx| VaultImportDialog {
            conn,
            tree_id: "t".into(),
            reach: crate::vault_tab::VaultReach::Keys,
            choice: Some(crate::vault_key::Choice::new()),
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
            phase: 0.0,
            tick: None,
            answer: None,
            listed_once: false,
            importing: None,
            error: None,
            on_imported: Arc::new(|_| {}),
        });
        let items = vec![item("GitHub", "Work", Some("octo"), None), item("build server", "Private", None, None), item("Mail", "Work", Some("dana"), None)];
        ask(&window, move |dialog, cx| dialog.message(VaultImportMsg::Loaded(Ok(items)), cx));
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
