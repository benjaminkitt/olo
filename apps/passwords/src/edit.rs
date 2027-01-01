//! Editing an item (or making one): title, fields, websites, notes and
//! tags. New items start from their category's usual fields, with
//! 1Password's ids for the built-in ones. Values are taken as people
//! write them and saved in 1Password's forms (`onepassword::fields`: an
//! expiry of 8/29 is saved as 08/2029); an address is edited as its
//! parts. Saving what 1Password would refuse says why instead.

use std::sync::atomic::{AtomicU64, Ordering};

use olo_kit::{
    Bounds, Child, ClickEvent, Corner, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, Menu, ParentElement as _, Pixels, SharedString, Styled as _, WindowCx, canvas,
    div, menu, metrics as m, px, style, theme,
    widgets::{Button, MenuField, StringView, TextControl, TextField, TextFieldEvent, button_row, heading, text_field},
};
use onepassword::{AddressFieldDetails, AutofillBehavior, Item, ItemCategory, ItemField, ItemFieldDetails, ItemFieldType, ItemSection, VaultOverview, Website, fields};
use zeroize::{Zeroize as _, Zeroizing};

use crate::{
    Passwords, app,
    store::{Job, Tag},
    view::Detail,
};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EditField {
    pub id: String,
    pub section: Option<String>,
    pub label: String,
    pub kind: ItemFieldType,
    pub value: String,
    /// An address field's parts (its value is made from them).
    pub address: AddressFieldDetails,
    #[serde(skip)]
    pub reveal: bool,
    /// It hides its value since that was typed here, in plain sight, and
    /// goes on showing it: no Show was pressed, so the value saved elsewhere
    /// stays hidden.
    #[serde(skip)]
    pub turned: bool,
    /// Which row of the form it is, wherever it stands in the list.
    #[serde(skip, default = "number")]
    pub row: u64,
}

/// A website's row. (Read as the three alone, which an older Passwords
/// wrote of it in a draft.)
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct EditSite {
    pub url: String,
    pub label: String,
    pub autofill: AutofillBehavior,
    #[serde(skip, default = "number")]
    pub row: u64,
}

/// A value changed here and differently elsewhere since the editor opened:
/// which one to keep is asked under its field.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Clash {
    Title,
    Notes,
    /// A field, by its id.
    Field(String),
}

/// The item an editor was open on, deleted elsewhere.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Gone {
    pub title: String,
    /// Files were attached to it.
    pub files: bool,
}

/// A Save on its way to the store.
pub struct Saving {
    /// The item it was made from (none: a new one).
    pub base: Option<Zeroizing<Item>>,
    /// The item as it was when Save was pressed.
    pub item: Zeroizing<Item>,
    /// The id the store was given for it.
    pub sent: String,
    /// Which press it is of.
    press: u64,
    /// The last press since, saved next. (What is typed after that one stays
    /// unsaved.)
    next: Option<u64>,
    /// [`Editor::typed`] at the last press.
    pub typed: u64,
}

/// One press of Save, until it is answered: what it is to change. Neither item
/// follows what is saved elsewhere meanwhile. Once that is the very value Save
/// was pressed on, only the item it was typed over still tells that value from
/// one nobody has typed.
#[derive(Clone)]
struct Pressed {
    press: u64,
    /// The item as it was known then (None: a new one). It has what the presses
    /// before this one change, once they are answered.
    from: Option<Zeroizing<Item>>,
    /// The item as it was typed.
    item: Zeroizing<Item>,
}

/// One value of an item: as it is saved, as last heard, and as Save was pressed
/// on it.
struct Was<T> {
    saved: T,
    /// What each press that changes it was made from, and what it was pressed
    /// on.
    pressed: Vec<[T; 2]>,
}

impl<T: PartialEq> Was<T> {
    fn of<'a>(base: &'a Item, pressed: &'a [Pressed], value: impl Fn(&'a Item) -> T) -> Was<T> {
        let made = pressed.iter().filter_map(|p| Some([value(p.from.as_deref()?), value(&p.item)]));
        Was { saved: value(base), pressed: made.filter(|[from, to]| from != to).collect() }
    }

    /// Whether `mine` is nothing anybody typed: as it is saved, and changed by
    /// no press of Save that is yet to be answered.
    fn untouched(&self, mine: &T) -> bool {
        self.saved == *mine && self.pressed.is_empty()
    }

    /// Whether the person has seen it here, or typed it.
    fn knows(&self, value: &T) -> bool {
        self.saved == *value || self.pressed.iter().flatten().any(|v| v == value)
    }
}

/// An editor, and all that becomes of its draft: what is typed or put in a
/// field goes in by [`Editor::change`], the item as it is saved by
/// [`Editor::rebase`].
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Editor {
    /// Which editor it is: a save's answer, a key made or a password
    /// generated is for the one that asked, not one opened since.
    #[serde(skip, default = "number")]
    pub number: u64,
    /// The item as it is saved, as last heard (None: a new one, or one
    /// deleted since).
    pub base: Option<Item>,
    /// Older drafts reserve their ID on the next Add.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    creation: Option<crate::vault::Creation>,
    pub category: ItemCategory,
    /// The vault it saves in, by its id. (Not in an older Passwords' draft,
    /// which has it beside it.)
    #[serde(default)]
    pub vault_id: String,
    pub title: String,
    pub fields: Vec<EditField>,
    pub sections: Vec<ItemSection>,
    pub websites: Vec<EditSite>,
    pub notes: String,
    pub tags: String,
    /// Why the last Save didn't (what 1Password wouldn't take).
    #[serde(skip)]
    pub error: Option<String>,
    /// A key file being imported into an SSH key field that waits for its
    /// passphrase (asked for under the field).
    pub key_import: Option<KeyImport>,
    /// The SSH key fields a key is being made or opened for, on a worker
    /// thread each (an RSA key of 4096 bits takes a second or more).
    #[serde(skip)]
    pub key_busy: Vec<String>,
    /// What changed here and elsewhere, still to be chosen between.
    #[serde(default)]
    pub clashes: Vec<Clash>,
    /// Its item was deleted elsewhere: Add makes a new one of the draft.
    #[serde(default)]
    pub gone: Option<Gone>,
    /// Its item was archived elsewhere: Save leaves it there.
    #[serde(default)]
    pub archived: bool,
    #[serde(skip)]
    pub saving: Option<Saving>,
    /// Every press of Save not answered yet, in turn. A value put back after
    /// one is changed here, though it is as it was saved.
    #[serde(skip)]
    pressed: Vec<Pressed>,
    /// How often it was changed here ([`Self::change`]), or a value saved
    /// elsewhere taken by an answer.
    #[serde(skip)]
    pub typed: u64,
    /// The draft as the form still shows it, from before what was last taken
    /// from elsewhere (None: the form shows this one).
    #[serde(skip)]
    pub shown: Option<Box<Editor>>,
    /// The fields taken out elsewhere, by their ids: what each was called.
    #[serde(skip)]
    removed: Vec<(String, String)>,
}

/// A key file under a passphrase, being imported into field `field`.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct KeyImport {
    pub field: String,
    /// The file's text (its key still sealed by the passphrase).
    pub text: String,
    /// The last passphrase given didn't open it.
    pub wrong: bool,
    /// The file's name, the item's title if it has none.
    pub name: String,
}

/// A fresh custom field id, as 1Password makes them.
pub fn new_id() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    (0..26).map(|_| ALPHABET[onepassword::generate::below(ALPHABET.len())] as char).collect()
}

/// A number no other editor, field or website of an editor has, in this
/// run.
fn number() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

fn field(id: &str, label: &str, kind: ItemFieldType) -> EditField {
    EditField { id: id.into(), section: None, label: label.into(), kind, value: String::new(), address: AddressFieldDetails::default(), reveal: false, turned: false, row: number() }
}

impl Drop for EditField {
    fn drop(&mut self) {
        self.wipe();
    }
}

impl EditField {
    /// An item's field, to edit.
    fn of(f: &ItemField) -> EditField {
        EditField {
            id: f.id.clone(),
            section: f.section_id.clone(),
            label: f.title.clone(),
            kind: f.field_type,
            // In 1Password's form (one kept by an older Passwords as 202908
            // shows as 08/2029).
            value: fields::normalized(f.field_type, &f.value).unwrap_or_else(|_| f.value.clone()),
            address: fields::address(f),
            reveal: false,
            turned: false,
            row: number(),
        }
    }

    /// Whether its value is drawn as bullets.
    fn hidden(&self) -> bool {
        concealed(self.kind) && !self.reveal
    }

    /// Clears what is in it from memory.
    fn wipe(&mut self) {
        self.value.zeroize();
        self.address.zeroize();
    }

    /// Its type and value taken from `f`, as they are saved. What `f` hides
    /// is shown only if Show was pressed for this field.
    fn take(&mut self, f: &ItemField) {
        self.reveal &= concealed(self.kind) && !self.turned;
        self.turned = false;
        self.wipe();
        let mut saved = EditField::of(f);
        self.kind = saved.kind;
        (self.value, self.address) = (std::mem::take(&mut saved.value), std::mem::take(&mut saved.address));
    }

    /// Its type, once it is saved elsewhere as a `kind`, for the text typed
    /// here: whichever of the two hides more, so what was typed as a secret
    /// is never one anybody can read.
    fn turn(&mut self, kind: ItemFieldType) {
        if concealed(self.kind) || self.kind == kind || secret(self.kind) && !secret(kind) {
            return;
        }
        // (Typed as another kind of field: its text goes on.)
        let text = if self.kind == ItemFieldType::Address { fields::address_text(&self.address) } else { std::mem::take(&mut self.value) };
        self.wipe();
        if concealed(kind) {
            (self.reveal, self.turned) = (true, true);
        }
        self.kind = kind;
        if kind == ItemFieldType::Address { self.address.street = text } else { self.value = text }
    }

    /// What it is called: its label, or what a field of its type is.
    pub fn name(&self) -> String {
        named(&self.label, self.kind)
    }

    /// Whether nothing is in it.
    fn is_empty(&self) -> bool {
        self.value.is_empty() && fields::address_text(&self.address).is_empty()
    }
}

impl EditSite {
    fn new(url: String, label: String, autofill: AutofillBehavior) -> EditSite {
        EditSite { url, label, autofill, row: number() }
    }

    /// A website to fill in.
    pub fn blank() -> EditSite {
        EditSite::new(String::new(), "website".into(), AutofillBehavior::AnywhereOnWebsite)
    }
}

/// The fields a new item of `category` starts with.
fn template(category: ItemCategory) -> Vec<EditField> {
    use ItemFieldType::*;
    match category {
        ItemCategory::Login => vec![field("username", "username", Text), field("password", "password", Concealed)],
        ItemCategory::Password => vec![field("password", "password", Concealed)],
        ItemCategory::CreditCard => vec![
            field("cardholder", "cardholder name", Text),
            field("type", "type", CreditCardType),
            field("ccnum", "number", CreditCardNumber),
            field("cvv", "verification number", Concealed),
            field("expiry", "expiry date", MonthYear),
        ],
        ItemCategory::Identity => vec![field("firstname", "first name", Text), field("lastname", "last name", Text), field("email", "email", Email), field("phone", "phone", Phone)],
        ItemCategory::ApiCredentials => vec![field("username", "username", Text), field("credential", "credential", Concealed), field("hostname", "hostname", Text)],
        ItemCategory::Server => {
            vec![field("url", "URL", Text), field("username", "username", Text), field("password", "password", Concealed)]
        }
        ItemCategory::Database => {
            vec![field("hostname", "server", Text), field("port", "port", Text), field("database", "database", Text), field("username", "username", Text), field("password", "password", Concealed)]
        }
        ItemCategory::BankAccount => vec![
            field("bankName", "bank name", Text),
            field("owner", "name on account", Text),
            field("accountNo", "account number", Text),
            field("routingNo", "routing number", Text),
            field("telephonePin", "PIN", Concealed),
        ],
        ItemCategory::Email => vec![field("username", "username", Email), field("password", "password", Concealed), field("server", "server", Text)],
        ItemCategory::Router => vec![field("network_name", "network name", Text), field("wireless_password", "password", Concealed)],
        ItemCategory::SoftwareLicense => vec![field("reg_code", "license key", Concealed), field("reg_name", "licensed to", Text)],
        // (Made or imported with the field's New and Import…: 1Password's
        // id and label.)
        ItemCategory::SshKey => vec![field("private_key", "private key", SshKey)],
        _ => Vec::new(),
    }
}

/// The fields a new item of `category` starts with, as an item has them
/// (`op item create`'s and its templates').
pub fn starting_fields(category: ItemCategory) -> Vec<ItemField> {
    template(category).iter().map(|f| ItemField::new(&f.id, &f.label, f.kind, &f.value)).collect()
}

/// What a field labelled `label` is called: that, or what a `kind` is.
fn named(label: &str, kind: ItemFieldType) -> String {
    let label = label.trim();
    if label.is_empty() { olo_kit::words::tr(kind_label(kind)).to_owned() } else { label.to_owned() }
}

/// The name used in clipboard notices. Translate the two standard
/// login fields, leaving labels supplied by the user as they are.
pub fn copy_label(field: &ItemField) -> String {
    match (field.id.as_str(), field.title.as_str()) {
        ("username", "username") => olo_kit::words::tr("username").to_owned(),
        ("password" | "wireless_password", "password") => olo_kit::words::tr("password").to_owned(),
        (_, "") => olo_kit::words::tr(kind_label(field.field_type)).to_owned(),
        _ => field.title.clone(),
    }
}

/// Use the same explanation in the form and the sync review. The SDK
/// keeps its English diagnostics for command-line callers.
pub fn refusal(why: fields::Refused) -> String {
    use fields::Refused::*;
    use olo_kit::words::tr;

    match why {
        DuplicateFieldIds => tr("Two fields in this item have the same ID.").into(),
        DuplicateSectionIds => tr("Two sections in this item have the same ID.").into(),
        MonthYear(name) => olo_kit::tr!("Enter a month and year in “{}”, such as 08/2029.", name),
        Date(name) => olo_kit::tr!("Enter a date in “{}”, such as 2029-08-31.", name),
        Year(name) => olo_kit::tr!("Use a year from 1000 to 2999 in “{}”.", name),
        Address(name) => olo_kit::tr!("Fill in the address fields for “{}”.", name),
        SshKeyOutsideSshKeyItem => tr("Only SSH Key items can contain an SSH key.").into(),
        SshKeys => tr("Each SSH Key item can contain only one key.").into(),
        SshKeyId => tr("Name the SSH key field “private key”.").into(),
        EmptyTag | BlankTag => tr("Remove the empty tag.").into(),
        NonAsciiTag => tr("1Password takes tags in plain letters, digits and punctuation only (no accents or emoji).").into(),
        DuplicateTags => tr("Remove the duplicate tag.").into(),
        Websites => tr("Only Login and Password items can contain websites.").into(),
    }
}

/// What a field type is called in the Add Field menu.
pub fn kind_label(kind: ItemFieldType) -> &'static str {
    match kind {
        ItemFieldType::Text => "Text",
        ItemFieldType::Concealed => "Password",
        ItemFieldType::Email => "Email",
        ItemFieldType::Url => "URL",
        ItemFieldType::Phone => "Phone",
        ItemFieldType::Totp => "One-Time Password",
        ItemFieldType::Date => "Date",
        ItemFieldType::MonthYear => "Month and Year",
        ItemFieldType::CreditCardNumber => "Card Number",
        ItemFieldType::CreditCardType => "Card Type",
        ItemFieldType::Address => "Address",
        ItemFieldType::SshKey => "SSH Key",
        ItemFieldType::Reference => "Reference",
        ItemFieldType::Menu => "Menu",
        ItemFieldType::Unsupported => "Other",
    }
}

const ADDABLE: [ItemFieldType; 9] = [
    ItemFieldType::Text,
    ItemFieldType::Concealed,
    ItemFieldType::Email,
    ItemFieldType::Url,
    ItemFieldType::Phone,
    ItemFieldType::Totp,
    ItemFieldType::Date,
    ItemFieldType::MonthYear,
    ItemFieldType::Address,
];

/// Whether a field's value is hidden until shown.
pub fn concealed(kind: ItemFieldType) -> bool {
    matches!(kind, ItemFieldType::Concealed | ItemFieldType::Totp | ItemFieldType::SshKey)
}

/// Whether a field's value is kept from agents reading the window, shown
/// or not: the hidden ones, and a card's number, which its item hides
/// until shown and the editor doesn't.
fn secret(kind: ItemFieldType) -> bool {
    concealed(kind) || kind == ItemFieldType::CreditCardNumber
}

/// A field's value, to compare with another's: an address by what it says,
/// a key by the key, the rest as 1Password has them.
fn value(f: &ItemField) -> Zeroizing<String> {
    Zeroizing::new(match f.field_type {
        ItemFieldType::Address => fields::address_text(&fields::address(f)),
        ItemFieldType::SshKey => crate::sshkey::normalized(&f.value),
        kind => fields::normalized(kind, &f.value).unwrap_or_else(|_| f.value.clone()),
    })
}

fn same_value(a: &ItemField, b: &ItemField) -> bool {
    a.field_type != ItemFieldType::Address && a.field_type == b.field_type && a.value == b.value || value(a) == value(b)
}

/// Whether two are the same field, and say the same.
fn same_field(a: &ItemField, b: &ItemField) -> bool {
    a.id == b.id && a.field_type == b.field_type && a.title == b.title && a.section_id == b.section_id && same_value(a, b)
}

/// Whether two items say the same, whenever and wherever each was saved.
pub fn same(a: &Item, b: &Item) -> bool {
    a.vault_id == b.vault_id
        && a.category == b.category
        && a.title == b.title
        && a.notes == b.notes
        && a.sections == b.sections
        && a.tags == b.tags
        && a.websites == b.websites
        && a.files == b.files
        && a.document == b.document
        && a.fields.len() == b.fields.len()
        && a.fields.iter().zip(&b.fields).all(|(a, b)| same_field(a, b))
}

/// What becomes of a value that may have changed on both sides.
#[derive(Clone, Copy, PartialEq)]
enum Merged {
    /// The one typed here, and there is nothing to ask.
    Mine,
    /// The one typed here; not changed elsewhere this time, so whether it is
    /// asked about stays as it was.
    Kept,
    /// The one saved.
    Saved,
    /// Not to be told: the person chooses.
    Clash,
}

/// `mine` and `now`, each made from what `was` saved. `gone`: there is nothing
/// in `now`, which leaves what is typed here.
fn merged_value<T: PartialEq>(mine: &T, was: &Was<T>, now: &T, gone: bool) -> Merged {
    if mine == now {
        Merged::Mine
    } else if was.saved == *now {
        Merged::Kept
    } else if was.untouched(mine) {
        Merged::Saved
    } else if gone || was.knows(now) {
        Merged::Mine
    } else {
        Merged::Clash
    }
}

/// Two lists made from `base` as one, each entry by its places in `mine` and
/// `now`: in the order of `now`, what was added in `mine` after what it came
/// after there. What one side took out is out, unless `back` (of its place in
/// `now`) or `stays` (in `mine`) says it changed on the other. One that is
/// `put` in or taken out in `mine` stays as it is there, whatever `base` has.
fn merged_list(mine: &[String], base: &[String], now: &[String], put: impl Fn(&String) -> bool, back: impl Fn(usize) -> bool, stays: impl Fn(usize) -> bool) -> Vec<(Option<usize>, Option<usize>)> {
    let at = |list: &[String], key: &String| list.iter().position(|k| k == key);
    let mut out: Vec<(Option<usize>, Option<usize>)> = Vec::new();
    for (n, key) in now.iter().enumerate() {
        match at(mine, key) {
            Some(m) => out.push((Some(m), Some(n))),
            None if at(base, key).is_none() && !put(key) || back(n) => out.push((None, Some(n))),
            None => {}
        }
    }
    for (m, key) in mine.iter().enumerate() {
        if at(now, key).is_some() || at(base, key).is_some() && !put(key) && !stays(m) {
            continue;
        }
        let after = out.iter().enumerate().filter(|(_, (i, _))| i.is_some_and(|i| i < m)).max_by_key(|(_, (i, _))| *i).map_or(0, |(k, _)| k + 1);
        out.insert(after, (Some(m), None));
    }
    out
}

/// Each of `list`, told from the same one before it there: a website there
/// twice is two, the first of it and the second.
fn numbered(list: Vec<String>) -> Vec<String> {
    list.iter().enumerate().map(|(i, key)| format!("{} {key}", list[..i].iter().filter(|k| *k == key).count())).collect()
}

/// Tags as their field has them.
fn tag_list(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in text.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if !out.iter().any(|o| o == t) {
            out.push(t.to_string());
        }
    }
    out
}

/// `mine`, made from `base`, as it is saved over the item as it is `now`:
/// with what each side changed. None where both changed one value.
pub fn merged(base: &Item, mine: &Item, now: &Item) -> Option<Item> {
    let (mut item, clash) = both(base, &[], mine, now);
    if clash {
        item.zeroize();
        return None;
    }
    Some(item)
}

/// [`merged`] for what became `mine` by way of `pressed` (which may end with it),
/// with `mine` of a value that both changed, and whether there is one.
fn both(base: &Item, pressed: &[Pressed], mine: &Item, now: &Item) -> (Item, bool) {
    if same(base, now) {
        return (mine.clone(), false);
    }
    let mut e = Editor::edit(mine);
    e.set_base(base.clone());
    e.merge(pressed, now);
    let mut item = e.to_item();
    if now.files == base.files {
        item.files = mine.files.clone();
    }
    if now.document == base.document {
        item.document = mine.document.clone();
    }
    if now.category == base.category {
        item.category = mine.category;
    }
    (item, !e.clashes.is_empty())
}

/// Item `now` with the change that made `after` of `before` taken back: Undo.
/// A value, type, website, tag or vault changed since stays as it is now, and
/// one cleared or taken out since stays so.
pub fn undone(after: &Item, before: &Item, now: &Item) -> Item {
    fn pick<T: Clone + PartialEq>(after: &T, before: &T, now: &T) -> T {
        if now == after { before.clone() } else { now.clone() }
    }
    /// The same for a list that tells its entries by what they say. One that
    /// the change put in another's place stands for that: taken out since,
    /// neither is there.
    fn list<T: Clone + PartialEq>(after: &[T], before: &[T], now: &[T], key: fn(&T) -> &String) -> Vec<T> {
        let has = |list: &[T], t: &T| list.iter().any(|x| key(x) == key(t));
        let replaced = |at: usize, t: &T| !has(after, t) && after.get(at).is_some_and(|a| !has(before, a) && !has(now, a));
        let before: Vec<T> = before.iter().enumerate().filter(|(at, t)| !replaced(*at, t)).map(|(_, t)| t.clone()).collect();
        let keys = |list: &[T]| numbered(list.iter().map(|t| key(t).clone()).collect());
        let (was, new) = (keys(after), keys(now));
        let changed = |n: usize| was.iter().position(|k| *k == new[n]).is_none_or(|a| after[a] != now[n]);
        let places = merged_list(&keys(&before), &was, &new, |_| false, changed, |_| false);
        places.into_iter().filter_map(|(b, n)| if n.is_some_and(changed) { n.map(|n| &now[n]) } else { b.map(|b| &before[b]) }.cloned()).collect()
    }
    if same(after, now) {
        return Item { id: now.id.clone(), ..before.clone() };
    }
    let ids = |i: &Item| i.fields.iter().map(|f| f.id.clone()).collect::<Vec<_>>();
    // (A type and its value go together.)
    let as_saved = |a: &ItemField, f: &ItemField| a.field_type == f.field_type && same_value(a, f);
    let changed = |n: usize| after.field(&now.fields[n].id).is_none_or(|a| !same_field(a, &now.fields[n]));
    let places = merged_list(&ids(before), &ids(after), &ids(now), |_| false, changed, |_| false);
    let fields: Vec<ItemField> = places
        .into_iter()
        .filter_map(|(b, n)| {
            let (Some(b), Some(n)) = (b.map(|b| &before.fields[b]), n.map(|n| &now.fields[n])) else { return n.map(|n| &now.fields[n]).or(b.map(|b| &before.fields[b])).cloned() };
            let Some(a) = after.field(&n.id) else { return Some(n.clone()) };
            let value = if as_saved(a, n) { b } else { n };
            Some(ItemField { title: pick(&a.title, &b.title, &n.title), section_id: pick(&a.section_id, &b.section_id, &n.section_id), ..value.clone() })
        })
        .collect();
    let of = |i: &Item| i.sections.iter().map(|s| s.id.clone()).collect::<Vec<_>>();
    let used = |id: &str| fields.iter().any(|f| f.section_id.as_deref() == Some(id));
    let titled = |id: &str| after.sections.iter().find(|s| s.id == id);
    let renamed = |s: &ItemSection| titled(&s.id).is_none_or(|a| a.title != s.title);
    let places = merged_list(&of(before), &of(after), &of(now), |_| false, |n| renamed(&now.sections[n]) || used(&now.sections[n].id), |b| used(&before.sections[b].id));
    let sections = places
        .into_iter()
        .filter_map(|(b, n)| match (b.map(|b| &before.sections[b]), n.map(|n| &now.sections[n])) {
            (Some(b), Some(n)) => Some(if renamed(n) { n } else { b }),
            (b, n) => n.or(b),
        })
        .cloned()
        .collect();
    // (Every field is named: a copy of all of `now` would leave its secrets
    // in memory.)
    Item {
        id: now.id.clone(),
        version: now.version,
        created_at: now.created_at,
        updated_at: now.updated_at,
        title: pick(&after.title, &before.title, &now.title),
        category: pick(&after.category, &before.category, &now.category),
        vault_id: pick(&after.vault_id, &before.vault_id, &now.vault_id),
        notes: pick(&after.notes, &before.notes, &now.notes),
        files: pick(&after.files, &before.files, &now.files),
        document: pick(&after.document, &before.document, &now.document),
        tags: list(&after.tags, &before.tags, &now.tags, |t| t),
        websites: list(&after.websites, &before.websites, &now.websites, |w| &w.url),
        fields,
        sections,
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        if let Some(base) = &mut self.base {
            base.zeroize();
        }
        if let Some(import) = &mut self.key_import {
            import.text.zeroize();
        }
        self.notes.zeroize();
    }
}

impl Editor {
    fn blank(category: ItemCategory, vault_id: String) -> Editor {
        Editor {
            number: number(),
            base: None,
            creation: None,
            category,
            vault_id,
            title: String::new(),
            fields: Vec::new(),
            sections: Vec::new(),
            websites: Vec::new(),
            notes: String::new(),
            tags: String::new(),
            error: None,
            key_import: None,
            key_busy: Vec::new(),
            clashes: Vec::new(),
            gone: None,
            archived: false,
            saving: None,
            pressed: Vec::new(),
            typed: 0,
            shown: None,
            removed: Vec::new(),
        }
    }

    pub fn new_item(category: ItemCategory, vault_id: String, password: Option<String>) -> Editor {
        let mut e = Editor::blank(category, vault_id);
        e.fields = template(category);
        if let Some(pw) = password
            && let Some(f) = e.fields.iter_mut().find(|f| f.kind == ItemFieldType::Concealed)
        {
            f.value = pw;
        }
        if category == ItemCategory::Login {
            e.websites.push(EditSite::blank());
        }
        e
    }

    pub fn edit(item: &Item) -> Editor {
        let mut e = Editor::blank(item.category, item.vault_id.clone());
        e.base = Some(item.clone());
        e.title = item.title.clone();
        e.fields = item.fields.iter().map(EditField::of).collect();
        e.sections = item.sections.clone();
        e.websites = item.websites.iter().map(|w| EditSite::new(w.url.clone(), w.label.clone(), w.autofill_behavior)).collect();
        e.notes = item.notes.clone();
        e.tags = item.tags.join(", ");
        e
    }

    pub fn item_id(&self) -> Option<&str> {
        self.base.as_ref().map(|b| b.id.as_str())
    }

    /// A field as it would be saved.
    fn out_field(&self, f: &EditField) -> ItemField {
        let base = self.base.as_ref().and_then(|b| b.field(&f.id));
        let (value, details) = if f.kind == ItemFieldType::Address {
            // Its text as 1Password wrote it while the parts are the same.
            let value = base.filter(|b| fields::address(b) == f.address).map_or_else(|| fields::address_text(&f.address), |b| b.value.clone());
            (value, Some(ItemFieldDetails::Address(Some(f.address.clone()))))
        } else if f.kind == ItemFieldType::SshKey && base.is_none_or(|b| b.value != f.value) {
            // (A key typed or pasted in, kept as one made or imported is,
            // PKCS#8, as 1Password keeps it: so 1Password shows the same of
            // it.)
            (crate::sshkey::normalized(&f.value), None)
        } else {
            // Keep what 1Password computed unless the value changed.
            (f.value.clone(), base.filter(|b| b.field_type == f.kind && b.value == f.value).and_then(|b| b.details.clone()))
        };
        ItemField { id: f.id.clone(), title: f.label.trim().to_string(), section_id: f.section.clone(), field_type: f.kind, value, details }
    }

    fn out_fields(&self) -> Vec<ItemField> {
        self.fields.iter().filter(|f| !(f.label.is_empty() && f.is_empty())).map(|f| self.out_field(f)).collect()
    }

    /// Whether it can be saved; if not, says why under the form.
    pub fn ready(&mut self) -> bool {
        self.error = self.problem();
        self.error.is_none()
    }

    /// Why saving would fail, for the person: a value that isn't what its
    /// field holds, or anything 1Password wouldn't take.
    pub fn problem(&self) -> Option<String> {
        // for_core normalizes the values. Let check report any invalid
        // date or month with its field name and type.
        let out = Zeroizing::new(self.out_fields());
        let websites = self.out_websites();
        fields::check(self.category, &Zeroizing::new(fields::for_core(&out)), &self.sections, &self.out_tags(), &websites).err().map(refusal)
    }

    fn out_websites(&self) -> Vec<Website> {
        // (One kept without its scheme isn't changed by being shown.)
        let saved = |url: &str| self.base.as_ref().is_some_and(|b| b.websites.iter().any(|w| w.url == url));
        self.websites
            .iter()
            .filter(|w| !w.url.trim().is_empty())
            .map(|w| Website {
                url: if saved(&w.url) { w.url.clone() } else { whole_url(&w.url) },
                label: if w.label.is_empty() { "website".into() } else { w.label.clone() },
                autofill_behavior: w.autofill,
            })
            .collect()
    }

    fn out_tags(&self) -> Vec<String> {
        tag_list(&self.tags)
    }

    /// The title, or one made up from what there is.
    fn out_title(&self) -> String {
        if let Some(base) = self.base.as_ref().filter(|b| b.title == self.title) {
            return base.title.clone();
        }
        let title = self.title.trim();
        if !title.is_empty() {
            return title.into();
        }
        // (“www.” alone, typed so far, is a host with no name in it.)
        let host = self.out_websites().first().and_then(|w| Some(url::Url::parse(&w.url).ok()?.host_str()?.trim_start_matches("www.").to_string()));
        if let Some(host) = host.filter(|h| !h.is_empty()) {
            return host;
        }
        // The general Untitled pattern takes a file number. Here
        // the category is a noun and may need to come first.
        let pattern = olo_kit::words::tr_keyed("Untitled Passwords item {}", "Untitled {}");
        olo_kit::words::fill(pattern, &[&olo_kit::words::tr(self.category.label())])
    }

    /// The item as Save sends it (a new one: with no id yet).
    pub fn to_item(&self) -> Item {
        let base = self.base.as_ref();
        let now = chrono::Utc::now();
        Item {
            id: base.map(|b| b.id.clone()).unwrap_or_default(),
            title: self.out_title(),
            category: base.map_or(self.category, |b| b.category),
            vault_id: self.vault_id.clone(),
            fields: self.out_fields(),
            sections: self.sections.clone(),
            notes: self.notes.clone(),
            tags: self.out_tags(),
            websites: self.out_websites(),
            version: base.map_or(0, |b| b.version),
            files: base.map(|b| b.files.clone()).unwrap_or_default(),
            document: base.and_then(|b| b.document.clone()),
            created_at: base.map_or(now, |b| b.created_at),
            updated_at: base.map_or(now, |b| b.updated_at),
        }
    }

    /// Whether closing it now could lose something: what it holds that isn't
    /// saved, a key on its way into it, or a Save on its way, which may be
    /// refused, or be of something that was put back since.
    pub fn unfinished(&self) -> bool {
        self.saving.is_some() || !self.key_busy.is_empty() || self.changed()
    }

    /// Whether all it waits for is the answer to its Save: nothing was typed
    /// since, nothing is to be chosen and no key is on its way.
    pub fn only_saving(&self) -> bool {
        self.saving.as_ref().is_some_and(|s| s.typed == self.typed) && self.clashes.is_empty() && self.key_busy.is_empty() && self.key_import.is_none()
    }

    /// Whether it holds what isn't saved, as far as is known.
    pub fn changed(&self) -> bool {
        if self.key_import.is_some() || self.gone.is_some() {
            return true;
        }
        match &self.base {
            None => {
                !self.title.trim().is_empty()
                    || self.fields.iter().any(|f| !f.value.is_empty() || f.address != AddressFieldDetails::default())
                    || self.websites.iter().any(|w| !w.url.trim().is_empty())
                    || !self.sections.is_empty()
                    || !self.tags.trim().is_empty()
                    || !self.notes.is_empty()
            }
            Some(base) => !same(&Zeroizing::new(self.to_item()), base),
        }
    }

    /// Follows the item, saved elsewhere since the editor opened or by its
    /// own Save, as it is `now`. What was changed here stays, what was
    /// changed there is taken, and a value changed on both sides is left to
    /// the person ([`Self::clashes`]). Whether anything had changed.
    pub fn rebase(&mut self, now: &Item) -> bool {
        let Some(base) = &self.base else { return false };
        if same(base, now) {
            self.set_base(now.clone());
            return false;
        }
        self.follow(now);
        true
    }

    /// Takes what changed from its item as last heard to `now`.
    fn follow(&mut self, now: &Item) {
        if self.shown.is_none() {
            self.shown = Some(Box::new(self.draft()));
        }
        // (A next Save of a value both changed isn't made: the person chooses
        // first.)
        if let Some(next) = self.saving.as_ref().and_then(|s| s.next)
            && self.next_over(next, now).is_some_and(|(_, clash)| clash)
            && let Some(saving) = &mut self.saving
        {
            saving.next = None;
        }
        let pressed = std::mem::take(&mut self.pressed);
        self.merge(&pressed, now);
        self.pressed = pressed;
    }

    /// The item that press `next` of Save makes of it as it is `now`, and
    /// whether both changed a value.
    fn next_over(&self, next: u64, now: &Item) -> Option<(Zeroizing<Item>, bool)> {
        let at = self.pressed.iter().position(|p| p.press == next)?;
        let Pressed { from, item, .. } = &self.pressed[at];
        let (item, clash) = both(from.as_deref()?, &self.pressed[..=at], item, now);
        Some((Zeroizing::new(item), clash))
    }

    /// The draft, the item it is of and what Save was pressed on, alone.
    fn draft(&self) -> Editor {
        let mut e = Editor::blank(self.category, self.vault_id.clone());
        e.creation = self.creation.clone();
        (e.base, e.pressed) = (self.base.clone(), self.pressed.clone());
        (e.title, e.notes, e.tags) = (self.title.clone(), self.notes.clone(), self.tags.clone());
        (e.fields, e.sections, e.websites) = (self.fields.clone(), self.sections.clone(), self.websites.clone());
        e.clashes = self.clashes.clone();
        e
    }

    /// `change` made to the draft here: typed in the form, or put in one of
    /// its fields. What was taken from elsewhere and the form doesn't show
    /// yet counts as taken after it, so neither is lost: tags of both sides
    /// stay, a field or website taken out there comes back with what is
    /// typed in it, and a value both changed is asked about.
    pub fn change<T>(&mut self, change: impl FnOnce(&mut Editor) -> T) -> T {
        use std::mem::swap;
        self.typed += 1;
        let Some(mut shown) = self.shown.take() else { return change(self) };
        let done = change(&mut shown);
        if let Some(now) = &self.base {
            let mut e = shown.draft();
            e.merge(&shown.pressed, now);
            swap(&mut self.vault_id, &mut e.vault_id);
            swap(&mut self.title, &mut e.title);
            swap(&mut self.fields, &mut e.fields);
            swap(&mut self.sections, &mut e.sections);
            swap(&mut self.websites, &mut e.websites);
            swap(&mut self.notes, &mut e.notes);
            swap(&mut self.tags, &mut e.tags);
            swap(&mut self.clashes, &mut e.clashes);
            self.removed.append(&mut e.removed);
        }
        self.shown = Some(shown);
        done
    }

    /// What the form's field for `slot` was last known to hold.
    pub fn text(&self, slot: Slot) -> Option<&str> {
        let e = self.shown.as_deref().unwrap_or(self);
        let field = |row: u64| e.fields.iter().find(|f| f.row == row);
        match slot {
            Slot::Title => Some(&e.title),
            Slot::Label(row) => field(row).map(|f| f.label.as_str()),
            Slot::Value(row) => field(row).map(|f| if f.kind == ItemFieldType::Address { f.address.street.as_str() } else { f.value.as_str() }),
            Slot::Part(row, k) => field(row).and_then(|f| address_parts(&f.address).get(k).map(|(text, _)| *text)),
            Slot::Website(row) => e.websites.iter().find(|w| w.row == row).map(|w| w.url.as_str()),
            Slot::Tags => Some(&e.tags),
            Slot::Notes => Some(&e.notes),
        }
    }

    /// [`Self::rebase`], for a draft whose item has changed, Save having been
    /// pressed on `pressed` since that was as it is known here.
    fn merge(&mut self, pressed: &[Pressed], now: &Item) {
        let Some(base) = self.base.clone().map(Zeroizing::new) else { return };
        let mut clashes = Vec::new();
        let mut ask = |of: &Editor, what: Clash, is: Merged| {
            if is == Merged::Clash || is == Merged::Kept && of.clashes.contains(&what) {
                clashes.push(what);
            }
        };

        let is = merged_value(&self.out_title().as_str(), &Was::of(&base, pressed, |i| i.title.as_str()), &now.title.as_str(), false);
        ask(self, Clash::Title, is);
        if is == Merged::Saved {
            self.title = now.title.clone();
        }

        let ids = |list: &[ItemField]| list.iter().map(|f| f.id.clone()).collect::<Vec<_>>();
        let mine: Zeroizing<Vec<ItemField>> = Zeroizing::new(self.fields.iter().map(|f| self.out_field(f)).collect());
        let values = |id: &str| Was::of(&base, pressed, |i| i.field(id).map(value).unwrap_or_default());
        let labels = |id: &str| Was::of(&base, pressed, |i| i.field(id).map(|f| f.title.clone()).unwrap_or_default());
        let put = |id: &String| !Was::of(&base, pressed, |i| i.field(id).is_some()).pressed.is_empty();
        // (A value taken out here that has another one now comes back.)
        let back = |n: usize| !values(&now.fields[n].id).knows(&value(&now.fields[n]));
        let stays = |m: usize| !labels(&mine[m].id).untouched(&mine[m].title) || !values(&mine[m].id).untouched(&value(&mine[m]));
        let places = merged_list(&ids(&mine), &ids(&base.fields), &ids(&now.fields), put, back, stays);
        let mut was: Vec<Option<EditField>> = std::mem::take(&mut self.fields).into_iter().map(Some).collect();
        for (m, n) in places {
            let (mut f, m) = match m.and_then(|m| was[m].take().map(|f| (f, m))) {
                Some(mine) => mine,
                None => {
                    self.fields.extend(n.map(|n| EditField::of(&now.fields[n])));
                    continue;
                }
            };
            if let Some(saved) = n.map(|n| &now.fields[n]) {
                let (was, typed, text) = (values(&f.id), value(&mine[m]), value(saved));
                ask(self, Clash::Field(f.id.clone()), merged_value(&typed, &was, &text, text.trim().is_empty()));
                // (A value and its type go together: both as they are saved,
                // where nothing was typed here.)
                if !was.untouched(&typed) {
                    f.turn(saved.field_type);
                } else if typed != text || f.kind != saved.field_type {
                    f.take(saved);
                }
                if labels(&f.id).untouched(&mine[m].title) && mine[m].title != saved.title {
                    f.label = saved.title.clone();
                }
                f.section = saved.section_id.clone();
            }
            self.fields.push(f);
        }
        self.removed.extend(was.iter().flatten().map(|f| (f.id.clone(), f.name())));

        // Its sections as they are now, with those only here that a field is
        // in or that were made here.
        let extra: Vec<ItemSection> = std::mem::take(&mut self.sections)
            .into_iter()
            .filter(|s| !now.sections.iter().any(|x| x.id == s.id))
            .filter(|s| !base.sections.iter().any(|x| x.id == s.id) || self.fields.iter().any(|f| f.section.as_ref() == Some(&s.id)))
            .collect();
        self.sections = now.sections.iter().cloned().chain(extra).collect();

        if now.websites != base.websites {
            let urls = |list: &mut dyn Iterator<Item = &String>| numbered(list.map(|url| if url.trim().is_empty() { String::new() } else { whole_url(url) }).collect());
            let mine = urls(&mut self.websites.iter().map(|w| &w.url));
            let of = |item: &Item| urls(&mut item.websites.iter().map(|w| &w.url));
            let put = |url: &String| !Was::of(&base, pressed, |i| of(i).contains(url)).pressed.is_empty();
            let places = merged_list(&mine, &of(&base), &of(now), put, |_| false, |_| false);
            let was = std::mem::take(&mut self.websites);
            for (m, n) in places {
                let saved = n.map(|n| &now.websites[n]);
                let mut site = match (m, saved) {
                    (Some(m), _) => was[m].clone(),
                    (None, Some(w)) => EditSite::new(w.url.clone(), String::new(), w.autofill_behavior),
                    (None, None) => continue,
                };
                if let Some(w) = saved {
                    (site.label, site.autofill) = (w.label.clone(), w.autofill_behavior);
                }
                self.websites.push(site);
            }
        }

        if now.tags != base.tags {
            // (The new ones before what is being typed at the end.)
            let mine = self.out_tags();
            let stays = |t: &String| !Was::of(&base, pressed, |i| i.tags.contains(t)).untouched(&mine.contains(t));
            let there = now.tags.iter().filter(|t| mine.contains(t) || !stays(t));
            let here = mine.iter().filter(|t| !now.tags.contains(t) && stays(t));
            let tags = there.chain(here).cloned().collect::<Vec<_>>().join(", ");
            // (A comma typed for the next one stays.)
            self.tags = if self.tags.trim_end().ends_with(',') { format!("{tags}, ") } else { tags };
        }

        let is = merged_value(&self.notes.as_str(), &Was::of(&base, pressed, |i| i.notes.as_str()), &now.notes.as_str(), now.notes.trim().is_empty());
        ask(self, Clash::Notes, is);
        if is == Merged::Saved {
            self.notes = now.notes.clone();
        }

        if Was::of(&base, pressed, |i| &i.vault_id).untouched(&&self.vault_id) {
            self.vault_id = now.vault_id.clone();
        }
        self.category = now.category;
        self.clashes = clashes;
        self.set_base(now.clone());
    }

    fn set_base(&mut self, item: Item) {
        self.creation = None;
        if let Some(mut was) = self.base.replace(item) {
            was.zeroize();
        }
    }

    /// Save pressed: the item as it is now is to be saved, or, while one is
    /// being saved, after that one. Whether it is to be sent now.
    pub fn press_save(&mut self) -> bool {
        let (item, typed) = (Zeroizing::new(self.to_item()), self.typed);
        let as_before = self.saving.is_some() && self.as_pressed() && self.shown.as_deref().is_none_or(Editor::as_pressed);
        let press = self.pressed.last().filter(|_| as_before).map_or_else(number, |p| p.press);
        if !as_before {
            if let Some(shown) = &mut self.shown {
                shown.pressed_on(press);
            }
            self.pressed_on(press);
        }
        if let Some(saving) = &mut self.saving {
            saving.typed = typed;
            saving.next = (press != saving.press).then_some(press);
            return false;
        }
        self.saving = Some(Saving { base: self.base.clone().map(Zeroizing::new), item, sent: String::new(), press, next: None, typed });
        true
    }

    /// Whether it is as it was, over the same item, when Save was last pressed.
    fn as_pressed(&self) -> bool {
        self.pressed.last().is_some_and(|p| same(&p.item, &Zeroizing::new(self.to_item())) && p.from.as_deref().zip(self.base.as_ref()).is_none_or(|(from, base)| same(from, base)))
    }

    fn pressed_on(&mut self, press: u64) {
        let (from, item) = (self.base.clone().map(Zeroizing::new), Zeroizing::new(self.to_item()));
        self.pressed.push(Pressed { press, from, item });
    }

    /// Its Save was answered with the item as saved. Whether another is to be
    /// sent: what Save was pressed on again meanwhile.
    pub fn saved(&mut self, item: &Item) -> bool {
        let Some(press) = self.saving.as_ref().map(|s| s.press) else { return false };
        // (From what was sent on, here and in the form: what was typed since
        // stays. Followed even where the item is just that, for a type taken
        // from elsewhere that this Save put back.)
        self.gone = None;
        self.is_sent(press, &item.id);
        if let Some(shown) = &mut self.shown {
            shown.is_sent(press, &item.id);
        }
        self.follow(item);
        self.settle();
        self.save_next(item)
    }

    /// Its Save wasn't made: the item is another one `now`, and one value was
    /// changed on both sides. Whether another is to be sent: what Save was
    /// pressed on again meanwhile, where that has no such value. (What was
    /// typed since that press is not in it.)
    pub fn refused(&mut self, now: &Item) -> bool {
        // (Before the presses go: a value put back after one is the person's.)
        self.rebase(now);
        self.save_next(now)
    }

    /// The Save on its way is answered, and the item is as `item`: the next
    /// one's turn, if there is one with something to save and nothing to ask.
    fn save_next(&mut self, item: &Item) -> bool {
        // (The presses between the two are saved with it. The form's stay with
        // it until it is drawn: what is typed there is still from before them.)
        let next = self.saving.take().and_then(|s| Some((s.next?, s.typed)));
        let next = next.and_then(|(press, typed)| Some((press, typed, self.next_over(press, item).filter(|(_, clash)| !clash)?.0)));
        self.pressed.clear();
        if let Some((press, typed, next)) = next.filter(|(_, _, next)| !same(next, item)) {
            let base = Some(Zeroizing::new(item.clone()));
            self.pressed.push(Pressed { press, from: base.clone(), item: next.clone() });
            self.saving = Some(Saving { base, item: next, sent: String::new(), press, next: None, typed });
        }
        self.saving.is_some()
    }

    /// What `press` sent is saved, as item `id`: what it changed is so in the
    /// item as it was last heard, and in what each press since was made from.
    fn is_sent(&mut self, press: u64, id: &str) {
        let Some(at) = self.pressed.iter().position(|p| p.press == press) else { return };
        let sent: Vec<Pressed> = self.pressed.drain(..=at).collect();
        let Pressed { from, item, .. } = &sent[at];
        let with = |known: Option<&Item>| {
            let item = from.as_deref().zip(known).map_or_else(|| Item::clone(item), |(from, known)| both(from, &sent, item, known).0);
            Item { id: id.to_owned(), ..item }
        };
        for p in &mut self.pressed {
            p.from = Some(Zeroizing::new(with(p.from.as_deref())));
            p.item.id = id.to_owned();
        }
        self.set_base(with(self.base.as_ref()));
    }

    /// Its Save, for the store to make.
    pub fn save_job(&mut self, tag: Option<Tag>) -> Option<Job> {
        let editor = Some(self.number);
        let saving = self.saving.as_mut()?;
        saving.sent = saving.item.id.clone();
        Some(match &saving.base {
            Some(base) => Job::Put { base: Box::new(Item::clone(base)), item: Box::new(Item::clone(&saving.item)), editor, tag },
            None => {
                let creation = self.creation.get_or_insert_with(|| crate::vault::Creation::new(&saving.item.vault_id));
                Job::Create { params: Box::new(crate::undo::params_of(&saving.item)), editor: Some((self.number, creation.clone())), tag }
            }
        })
    }

    /// Its Save is not on its way any more, and wasn't made. (After
    /// [`Self::rebase`] with what is saved, where that is known.)
    pub fn end_save(&mut self) -> Option<Saving> {
        self.pressed.clear();
        self.saving.take()
    }

    /// A missing local Add might have failed before publication, or
    /// someone might have deleted it since the draft was sealed. Let
    /// the next Add reserve a fresh ID so it inherits no permissions.
    pub fn restored(&mut self, vault: &crate::vault::Vault) -> bool {
        let renamed = self.renamed(&vault.renamed);
        if self.creation.as_ref().is_some_and(|c| c.needs_new_id(vault)) {
            self.creation = None;
            return true;
        }
        renamed
    }

    /// The vaults and items that 1Password gave another id go by it, `ids`
    /// having it by the one before. Whether any is one of the draft's.
    pub fn renamed(&mut self, ids: &std::collections::HashMap<String, String>) -> bool {
        let mut any = self.creation.as_mut().is_some_and(|c| c.renamed(ids));
        any |= self.shown.as_mut().is_some_and(|e| e.renamed(ids));
        let mut rename = |id: &mut String| {
            if let Some(new) = ids.get(id) {
                id.clone_from(new);
                any = true;
            }
        };
        rename(&mut self.vault_id);
        let saving = self.saving.as_mut().into_iter().flat_map(|s| s.base.iter_mut().chain([&mut s.item])).chain(self.pressed.iter_mut().flat_map(|p| p.from.iter_mut().chain([&mut p.item])));
        for item in self.base.iter_mut().chain(saving.map(|item| &mut **item)) {
            rename(&mut item.id);
            rename(&mut item.vault_id);
        }
        any
    }

    /// Whether field `id` still takes a `kind`, which was made for it. If
    /// not, what to say (nothing: the person took the field out).
    pub fn takes(&self, id: &str, kind: ItemFieldType) -> Result<(), Option<String>> {
        let said = match self.fields.iter().find(|f| f.id == id) {
            Some(f) if f.kind == kind => return Ok(()),
            Some(f) if kind == ItemFieldType::SshKey => olo_kit::tr!("Not used: “{}” is no longer an SSH key field.", named(&f.label, kind)),
            Some(f) => olo_kit::tr!("Not used: “{}” is no longer a password field.", named(&f.label, kind)),
            None => match self.removed.iter().rfind(|(gone, _)| gone == id) {
                Some((_, name)) => olo_kit::tr!("Not used: “{}” was removed elsewhere.", name),
                None => return Err(None),
            },
        };
        Err(Some(said))
    }

    /// `value` put in field `id`, shown or hidden.
    pub fn put_value(&mut self, id: &str, value: String, shown: bool) {
        self.change(|e| {
            if let Some(f) = e.fields.iter_mut().find(|f| f.id == id) {
                f.wipe();
                (f.value, f.reveal, f.turned) = (value, shown, false);
            }
        });
    }

    /// Its item was deleted elsewhere: the draft is a new item's from now on.
    pub fn part(&mut self) {
        let Some(mut base) = self.base.take() else { return };
        self.gone = Some(Gone { title: base.title.clone(), files: !crate::undo::can_come_back(&base) });
        self.clashes.clear();
        self.shown = None;
        base.zeroize();
    }

    /// The title of the item it is open on, as it is saved (or was, before
    /// it was deleted); None for a new one.
    pub fn saved_title(&self) -> Option<&str> {
        self.base.as_ref().map(|b| b.title.as_str()).or_else(|| self.gone.as_ref().map(|g| g.title.as_str()))
    }

    /// Whether what `what` is about is the same here and as it is saved, or
    /// isn't in the form any more.
    fn agrees(&self, what: &Clash) -> bool {
        let Some(base) = &self.base else { return true };
        match what {
            Clash::Title => self.out_title() == base.title,
            Clash::Notes => self.notes == base.notes,
            Clash::Field(id) => match (self.fields.iter().find(|f| f.id == *id), base.field(id)) {
                (Some(f), Some(b)) => same_value(&Zeroizing::new(self.out_field(f)), b),
                _ => true,
            },
        }
    }

    /// Lets go of the questions that have answered themselves. Whether there
    /// were any.
    pub fn settle(&mut self) -> bool {
        let asked = std::mem::take(&mut self.clashes);
        let count = asked.len();
        self.clashes = asked.into_iter().filter(|c| !self.agrees(c)).collect();
        self.clashes.len() != count
    }

    /// The value saved elsewhere, in place of the one here: a field's with
    /// its type.
    pub fn take_saved(&mut self, what: &Clash) {
        self.clashes.retain(|c| c != what);
        self.typed += 1;
        let Some(base) = &self.base else { return };
        match what {
            Clash::Title => self.title = base.title.clone(),
            Clash::Notes => self.notes = base.notes.clone(),
            Clash::Field(id) => {
                if let (Some(f), Some(b)) = (self.fields.iter_mut().find(|f| f.id == *id), base.field(id)) {
                    f.take(b);
                }
            }
        }
    }

    /// The notes saved elsewhere under the ones here.
    pub fn keep_both(&mut self) {
        self.clashes.retain(|c| *c != Clash::Notes);
        self.typed += 1;
        if let Some(base) = &self.base {
            self.notes = format!("{}\n\n{}", self.notes.trim_end_matches('\n'), base.notes);
        }
    }

    /// The first question in the form, from its top.
    pub fn first_clash(&self) -> Option<&Clash> {
        let field = |i: usize| self.clashes.iter().find(|c| matches!(c, Clash::Field(id) if *id == self.fields[i].id));
        let has = |what: Clash| self.clashes.iter().find(|c| **c == what);
        has(Clash::Title).or_else(|| self.groups().into_iter().flat_map(|(_, list)| list).find_map(field)).or_else(|| has(Clash::Notes))
    }

    /// Where `what` is in the form.
    pub fn slot_of(&self, what: &Clash) -> Option<Slot> {
        match what {
            Clash::Title => Some(Slot::Title),
            Clash::Notes => Some(Slot::Notes),
            Clash::Field(id) => self.fields.iter().find(|f| f.id == *id).map(|f| Slot::Value(f.row)),
        }
    }

    /// What `what` is called, in the language chosen.
    pub fn name_of(&self, what: &Clash) -> String {
        match what {
            Clash::Title => olo_kit::words::tr("Title").to_owned(),
            Clash::Notes => olo_kit::words::tr("Notes").to_owned(),
            Clash::Field(id) => self.fields.iter().find(|f| f.id == *id).map(EditField::name).unwrap_or_default(),
        }
    }

    /// The fields as the form shows them: the built-in ones and those of
    /// untitled sections first (`None`), then each titled section in
    /// turn, one with no fields yet too (so it can be added to); each
    /// with its fields' indices.
    pub fn groups(&self) -> Vec<(Option<String>, Vec<usize>)> {
        let mut groups: Vec<(Option<String>, Vec<usize>)> = vec![(None, Vec::new())];
        for s in self.sections.iter().filter(|s| !s.title.is_empty()) {
            if !groups.iter().any(|(k, _)| k.as_deref() == Some(s.id.as_str())) {
                groups.push((Some(s.id.clone()), Vec::new()));
            }
        }
        for (i, f) in self.fields.iter().enumerate() {
            let key = f.section.as_ref().filter(|id| groups.iter().any(|(k, _)| k.as_ref() == Some(*id)));
            if let Some((_, list)) = groups.iter_mut().find(|(k, _)| k.as_ref() == key) {
                list.push(i);
            }
        }
        groups
    }

    /// A field of `kind` added at the end of `section`'s (a titled
    /// section's id; `None`: the first group, in the untitled section
    /// custom fields go in); where it went.
    pub fn add_field(&mut self, kind: ItemFieldType, section: Option<&str>) -> usize {
        let label = match kind {
            ItemFieldType::Totp => "one-time password",
            ItemFieldType::Concealed => "password",
            ItemFieldType::Email => "email",
            ItemFieldType::Url => "website",
            ItemFieldType::Phone => "phone",
            ItemFieldType::Date => "date",
            ItemFieldType::Address => "address",
            _ => "",
        };
        let at = self.groups().into_iter().find(|(k, _)| k.as_deref() == section).and_then(|(_, list)| list.last().copied()).map_or(self.fields.len(), |i| i + 1);
        // Custom fields go in a section, as 1Password's apps put them.
        let section = match section {
            Some(id) => Some(id.to_owned()),
            None => self.custom_section(),
        };
        let mut new = field(&new_id(), label, kind);
        (new.section, new.reveal) = (section, true);
        self.fields.insert(at, new);
        at
    }

    /// The untitled section custom fields go in (made when first needed).
    fn custom_section(&mut self) -> Option<String> {
        if let Some(s) = self.sections.iter().find(|s| s.title.is_empty()) {
            return Some(s.id.clone());
        }
        let id = new_id();
        self.sections.push(ItemSection { id: id.clone(), title: String::new() });
        Some(id)
    }
}

/// A website as it is saved: one typed without its scheme is `https`.
fn whole_url(url: &str) -> String {
    let url = url.trim();
    if url.contains("://") { url.to_string() } else { format!("https://{url}") }
}

/// One of the form's text fields: which of the editor's values it is (a
/// field's or a website's by its row, wherever that has moved to).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Slot {
    Title,
    Label(u64),
    Value(u64),
    /// An address's city, state, ZIP code or country (0 to 3).
    Part(u64, usize),
    Website(u64),
    Tags,
    Notes,
}

impl Slot {
    /// What it is laid out with: a field's label and its address's parts
    /// with its value.
    pub fn group(self) -> Slot {
        match self {
            Slot::Label(row) | Slot::Part(row, _) => Slot::Value(row),
            slot => slot,
        }
    }

    /// Puts `text` (typed in its field) into `ed`.
    pub fn put(self, ed: &mut Editor, text: String) {
        let row = |row: u64| move |f: &&mut EditField| f.row == row;
        match self {
            Slot::Title => ed.title = text,
            Slot::Label(i) => {
                if let Some(f) = ed.fields.iter_mut().find(row(i)) {
                    f.label = text
                }
            }
            Slot::Value(i) => {
                if let Some(f) = ed.fields.iter_mut().find(row(i)) {
                    let to = if f.kind == ItemFieldType::Address { &mut f.address.street } else { &mut f.value };
                    to.zeroize();
                    *to = text;
                }
            }
            Slot::Part(i, k) => {
                if let Some(f) = ed.fields.iter_mut().find(row(i)) {
                    let a: &mut AddressFieldDetails = &mut f.address;
                    match k {
                        0 => a.city = text,
                        1 => a.state = text,
                        2 => a.zip = text,
                        _ => a.country = text,
                    }
                }
            }
            Slot::Website(i) => {
                if let Some(w) = ed.websites.iter_mut().find(|w| w.row == i) {
                    w.url = text
                }
            }
            Slot::Tags => ed.tags = text,
            Slot::Notes => ed.notes = text,
        }
    }
}

/// The editor's text fields (the item pane's: `view::Detail`), made from
/// its values; what's typed goes back into the editor. A field stays the
/// same one, with its caret and its undo, for as long as its row is there
/// ([`Self::follow`]).
pub struct EditForm {
    /// The editor it was made for ([`Editor::number`]).
    pub editor: u64,
    pub title: Child<TextField>,
    /// The editor's fields', in their order, and its websites'.
    rows: Vec<FormRow>,
    websites: Vec<(u64, Child<TextField>)>,
    notes: Child<TextField>,
    tags: Child<TextField>,
    /// A key file's passphrase, while an import waits for one.
    pub passphrase: Child<TextField>,
}

/// A field's.
struct FormRow {
    row: u64,
    kind: ItemFieldType,
    label: Child<TextField>,
    value: Child<TextField>,
    /// An address's city, state, ZIP code and country (others: none).
    parts: Vec<Child<TextField>>,
}

/// `text` in `f`, if it hasn't got it: the caret stays where it is in what
/// is the same of both.
fn show_text(f: &Child<TextField>, text: &str, cx: &mut WindowCx) {
    f.update(cx, |f, cx| {
        if f.text() == text {
            return;
        }
        let at = f.selection();
        let same = at.end < f.text().len() && f.text().get(..at.end).is_some_and(|t| text.starts_with(t));
        f.set_text(text.to_owned(), cx);
        if same {
            f.set_selection(at, cx);
        }
    });
}

/// (`with`: what else it is made with.)
fn make_field(cx: &mut Cx<Detail>, name: &str, hint: &str, text: &str, slot: Slot, with: impl FnOnce(TextField) -> TextField) -> Child<TextField> {
    let f = text_field(cx, |f| with(f.name(name.to_owned()).hint(hint.to_owned())));
    f.update(cx, |f, cx| f.set_text(text.to_owned(), cx));
    cx.subscribe(&f, move |d: &mut Detail, ev: &TextFieldEvent, cx| {
        if let TextFieldEvent::Changed = ev {
            d.typed(slot, cx);
        }
    });
    f
}

fn plain_field(cx: &mut Cx<Detail>, name: &str, hint: &str, text: &str, slot: Slot) -> Child<TextField> {
    make_field(cx, name, hint, text, slot, |f| f)
}

fn site_field(cx: &mut Cx<Detail>, w: &EditSite) -> (u64, Child<TextField>) {
    (w.row, plain_field(cx, "Website", "example.com", &w.url, Slot::Website(w.row)))
}

/// An address's parts after its street, and what each is called.
fn address_parts(a: &AddressFieldDetails) -> [(&str, &'static str); 4] {
    [(&a.city, "city"), (&a.state, "state"), (&a.zip, "ZIP code"), (&a.country, "country")]
}

impl FormRow {
    fn new(f: &EditField, cx: &mut Cx<Detail>) -> FormRow {
        let label = plain_field(cx, "Label", kind_label(f.kind), &f.label, Slot::Label(f.row));
        let hint = match f.kind {
            ItemFieldType::Totp => "otpauth:// URI or secret",
            ItemFieldType::MonthYear => "MM/YYYY",
            ItemFieldType::Date => "YYYY-MM-DD",
            ItemFieldType::Address => "street",
            ItemFieldType::Url => "https://",
            _ => "",
        };
        let value = if f.kind == ItemFieldType::Address { &f.address.street } else { &f.value };
        // Agents get no value even while the secret is visible. Hidden
        // and revealed text use the same monospaced face.
        let value = make_field(cx, kind_label(f.kind), hint, value, Slot::Value(f.row), |v| {
            let v = v.secret(secret(f.kind)).password(f.hidden());
            if concealed(f.kind) { v.font(style::mono_font(FontWeight::NORMAL)) } else { v }
        });
        let parts = if f.kind == ItemFieldType::Address {
            address_parts(&f.address).into_iter().enumerate().map(|(k, (text, hint))| plain_field(cx, hint, hint, text, Slot::Part(f.row, k))).collect()
        } else {
            Vec::new()
        };
        FormRow { row: f.row, kind: f.kind, label, value, parts }
    }

    fn texts(&self) -> impl Iterator<Item = &Child<TextField>> {
        [&self.label, &self.value].into_iter().chain(&self.parts)
    }

    /// Takes the keyboard, where `was` has it: the row of the same field, as
    /// it was before its type changed.
    fn stand_in_for(&self, was: &FormRow, cx: &mut WindowCx) {
        let Some((now, was)) = self.texts().zip(was.texts()).find(|(_, was)| was.is_focused(cx)) else { return };
        let at = was.read(cx).selection();
        now.focus(cx);
        now.update(cx, |f, cx| {
            if f.text().is_char_boundary(at.start) && f.text().is_char_boundary(at.end) {
                f.set_selection(at, cx);
            }
        });
    }

    /// Shows field `f` as it is now, hidden or not.
    fn follow(&self, f: &EditField, cx: &mut WindowCx) {
        show_text(&self.label, &f.label, cx);
        show_text(&self.value, if f.kind == ItemFieldType::Address { &f.address.street } else { &f.value }, cx);
        for (part, (text, _)) in self.parts.iter().zip(address_parts(&f.address)) {
            show_text(part, text, cx);
        }
        self.value.update(cx, |v, cx| v.set_password(f.hidden(), cx));
    }
}

impl EditForm {
    /// Focuses field `i` of `e`: its label while it has none, else its
    /// value.
    pub fn focus_field(&self, e: &Editor, i: usize, cx: &mut WindowCx) {
        let named = e.fields.get(i).is_some_and(|f| !f.label.is_empty());
        if let Some(f) = self.rows.get(i).map(|f| if named { &f.value } else { &f.label }) {
            f.focus(cx);
        }
    }

    /// The field that is `slot`.
    pub fn field(&self, slot: Slot) -> Option<&Child<TextField>> {
        let row = |row: u64| self.rows.iter().find(|f| f.row == row);
        match slot {
            Slot::Title => Some(&self.title),
            Slot::Label(i) => row(i).map(|f| &f.label),
            Slot::Value(i) => row(i).map(|f| &f.value),
            Slot::Part(i, k) => row(i).and_then(|f| f.parts.get(k)),
            Slot::Website(i) => self.websites.iter().find(|(row, _)| *row == i).map(|(_, f)| f),
            Slot::Tags => Some(&self.tags),
            Slot::Notes => Some(&self.notes),
        }
    }

    /// Where the keyboard is, by what it is laid out with ([`Slot::group`]).
    pub fn focused(&self, e: &Editor, cx: &WindowCx) -> Option<Slot> {
        let has = |f: &Child<TextField>| f.is_focused(cx);
        if has(&self.passphrase) {
            let import = e.key_import.as_ref()?;
            return e.fields.iter().find(|f| f.id == import.field).map(|f| Slot::Value(f.row));
        }
        let row = self.rows.iter().find(|f| has(&f.label) || has(&f.value) || f.parts.iter().any(has)).map(|f| Slot::Value(f.row));
        row.or_else(|| self.websites.iter().find(|(_, f)| has(f)).map(|(row, _)| Slot::Website(*row)))
            .or_else(|| [Slot::Title, Slot::Tags, Slot::Notes].into_iter().find(|s| self.field(*s).is_some_and(has)))
    }

    pub fn new(e: &Editor, cx: &mut Cx<Detail>) -> EditForm {
        let title = plain_field(cx, "Title", olo_kit::words::tr(e.category.label()), &e.title, Slot::Title);
        let rows = e.fields.iter().map(|f| FormRow::new(f, cx)).collect();
        let websites = e.websites.iter().map(|w| site_field(cx, w)).collect();
        let tags = plain_field(cx, "Tags", olo_kit::words::tr("work, family"), &e.tags, Slot::Tags);
        let notes = text_field(cx, |f| f.name("Notes").multiline(false));
        notes.update(cx, |f, cx| f.set_text(e.notes.clone(), cx));
        cx.subscribe(&notes, |d: &mut Detail, ev: &TextFieldEvent, cx| {
            if let TextFieldEvent::Changed = ev {
                d.typed(Slot::Notes, cx);
            }
        });
        // (Its Return imports the key: the window's default button, Add or
        // Save, would take it.)
        let passphrase = text_field(cx, |f| f.name("Passphrase").password(true).secret(true).keeps_enter());
        cx.subscribe(&passphrase, |d: &mut Detail, ev: &TextFieldEvent, cx| {
            if let TextFieldEvent::Entered = ev {
                d.open_key(cx);
            }
        });
        EditForm { editor: e.number, title, rows, websites, notes, tags, passphrase }
    }

    /// Shows `e` as it is now, for what changed it but typing: its rows
    /// that came and went, and its values (one generated, or taken from
    /// elsewhere).
    pub fn follow(&mut self, e: &Editor, cx: &mut Cx<Detail>) {
        let mut rows = std::mem::take(&mut self.rows);
        self.rows = e
            .fields
            .iter()
            .map(|f| match rows.iter().position(|r| r.row == f.row && r.kind == f.kind) {
                Some(at) => {
                    let row = rows.swap_remove(at);
                    row.follow(f, cx);
                    row
                }
                None => {
                    let row = FormRow::new(f, cx);
                    if let Some(was) = rows.iter().find(|r| r.row == f.row) {
                        row.stand_in_for(was, cx);
                    }
                    row
                }
            })
            .collect();
        let mut websites = std::mem::take(&mut self.websites);
        self.websites = e
            .websites
            .iter()
            .map(|w| match websites.iter().position(|(row, _)| *row == w.row) {
                Some(at) => {
                    let site = websites.swap_remove(at);
                    show_text(&site.1, &w.url, cx);
                    site
                }
                None => site_field(cx, w),
            })
            .collect();
        show_text(&self.title, &e.title, cx);
        show_text(&self.tags, &e.tags, cx);
        show_text(&self.notes, &e.notes, cx);
    }

    /// Puts what is in `e` for `slot` into its fields as a step of their
    /// own undo. A value of another type now, or hidden that was shown, has a
    /// new field: ⌘Z would show the one hidden, or bring back a secret as
    /// plain text.
    pub fn put_back(&mut self, e: &Editor, slot: Slot, cx: &mut Cx<Detail>) {
        let put = |f: Option<&Child<TextField>>, text: &str, cx: &mut WindowCx| {
            if let Some(f) = f {
                f.update(cx, |f, cx| f.replace_all(text, cx));
            }
        };
        match slot {
            Slot::Title => put(Some(&self.title), &e.title, cx),
            Slot::Notes => put(Some(&self.notes), &e.notes, cx),
            _ => {
                if let Some(f) = e.fields.iter().find(|f| Slot::Value(f.row) == slot) {
                    if let Some(row) = self.rows.iter_mut().find(|r| r.row == f.row)
                        && (row.kind != f.kind || f.hidden() && !row.value.read(cx).is_password())
                    {
                        *row = FormRow::new(f, cx);
                        return;
                    }
                    put(self.field(slot), if f.kind == ItemFieldType::Address { &f.address.street } else { &f.value }, cx);
                    for (k, (text, _)) in address_parts(&f.address).into_iter().enumerate() {
                        put(self.field(Slot::Part(f.row, k)), text, cx);
                    }
                }
            }
        }
    }
}

/// A key's fingerprint by the ends of its hash, which are what people check
/// one by.
fn short_print(fingerprint: &str) -> String {
    let hash: Vec<char> = fingerprint.trim_start_matches("SHA256:").chars().collect();
    if hash.len() > 16 { format!("{}…{}", hash[..8].iter().collect::<String>(), hash[hash.len() - 7..].iter().collect::<String>()) } else { hash.iter().collect() }
}

/// Close under an SSH key's field, once it holds a key: what it is, its
/// type and its fingerprint's hash cut in the middle (people check a
/// fingerprint by its ends: the whole is in the item once it's saved), the
/// hash in the monospaced face as everywhere else; and when another item
/// has the same key, which. "Working on the key…" while one is made or
/// opened; nothing while a file waits for its passphrase (the key line
/// above its question would read as the file's).
fn key_line(e: &Editor, f: &EditField, label_w: f32, same: Option<&String>) -> Option<Element> {
    if e.key_import.as_ref().is_some_and(|k| k.field == f.id) {
        return None;
    }
    let busy = e.key_busy.contains(&f.id);
    let d = (!busy && !f.value.is_empty()).then(|| crate::view::derived_of(&f.value)).flatten();
    if !busy && d.is_none() {
        return None;
    }
    let (kind, hash, whole) = match &d {
        Some(d) => (format!("{} · ", d.kind), short_print(&d.fingerprint), format!("{} · {}", d.kind, d.fingerprint)),
        None => (olo_kit::words::tr("Working on the key…").to_owned(), String::new(), String::new()),
    };
    let same: Option<String> = same.map(|t| olo_kit::tr!("Already saved as “{}”.", t).to_string());
    let lines = 1 + same.is_some() as usize;
    let line_h = (style::SMALL_SIZE * style::LINE_HEIGHT).ceil();
    let key = style::key((&kind, &hash, &same));
    let face = canvas(move |g, b| {
        let p = theme::palette();
        let ink = style::disabled_text(&p);
        let x = b.left() + px(label_w + m::TIGHT);
        let room = (b.right() - x).max(px(0.0));
        // (Its letters 2 points under the field's foot: the field's row has
        // 2 under it, and a line's box 2.5 over its letters; drawn up in its
        // own box. Set up by a negative margin instead, it had the layout
        // put what follows the field beside its buttons: taffy's fault,
        // fixed, vendor/README.md.)
        let y = b.top() + px(line_h / 2.0 - 2.0);
        let k = style::label_fit(g, x, y, style::Align::Left, kind.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), ink, room);
        let mut all = k;
        if !hash.is_empty() {
            let h = style::label_fit(g, k.right(), y, style::Align::Left, hash.clone(), style::SMALL_SIZE, style::mono_font(FontWeight::NORMAL), ink, (b.right() - k.right()).max(px(0.0)));
            all = all.union(&h);
        }
        // (That it's already saved in the warning's ink: about to be saved
        // twice, the one thing here to act on.)
        if let Some(same) = &same {
            let warn = style::c(olo_theme::readable(p.warning, p.document_background, 4.5));
            let s = style::label_fit(g, x, y + px(line_h), style::Align::Left, same.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), warn, room);
            all = all.union(&s);
        }
        let said: SharedString = match &same {
            Some(same) if !whole.is_empty() => format!("{whole}. {same}").into(),
            _ if !whole.is_empty() => whole.clone().into(),
            _ => kind.clone().into(),
        };
        olo_kit::agent::record(g, olo_kit::agent::Node { role: "Label", name: Some("key".into()), value: Some(said), bounds: all, enabled: true, ..Default::default() });
    })
    .paint_key(key)
    .absolute()
    .inset_0();
    Some(div().relative().w_full().h(px(lines as f32 * line_h - 2.0)).flex_shrink_0().child(face).into_any_element())
}

/// While a key file waits for its passphrase, under its SSH key field: a
/// line naming it (in the warning's ink once a passphrase didn't open
/// it), the passphrase in a row of its own as the title's is, and Cancel
/// and Import (the window's default meanwhile) at its end. One line each,
/// so a wrong passphrase doesn't move the form.
fn passphrase_rows(e: &Editor, form: &EditForm, f: &EditField, label_w: f32, minus: f32, cx: &mut Cx<Detail>) -> Vec<Element> {
    let Some(import) = e.key_import.as_ref().filter(|k| k.field == f.id) else { return Vec::new() };
    let p = theme::palette();
    let said = if import.wrong { olo_kit::tr!("That passphrase didn’t open “{}”.", import.name) } else { olo_kit::tr!("“{}” is under a passphrase.", import.name) };
    let mut sentence = StringView::new(said).wrap(true);
    sentence = if import.wrong { sentence.color(style::c(olo_theme::readable(p.warning, p.document_background, 4.5))) } else { sentence.dim(true) };
    let busy = !e.key_busy.is_empty();
    let line = || div().flex().flex_row().items_center().gap(px(m::TIGHT)).h(px(m::CONTROL_HEIGHT + 4.0)).flex_shrink_0();
    vec![
        div().mt(px(m::SPACING)).child(sentence).into_any_element(),
        line()
            .mt(px(2.0))
            .child(div().flex_1().min_w_0().child(TextControl::new(cx, &form.passphrase).label("Passphrase:").divider(label_w + m::TIGHT)))
            .child(div().w(px(minus)).flex_shrink_0())
            .into_any_element(),
        line()
            .mt(px(2.0))
            .justify_end()
            .gap(px(m::SPACING))
            .child(Button::new("Cancel").id("edit-key-cancel").on_click(|_: &ClickEvent, _| app().cancel_key_import()))
            .child(Button::new("Import").id("edit-key-open").default(true).enabled(!busy).on_click(cx.listener(|d: &mut Detail, _: &ClickEvent, cx| d.open_key(cx))))
            .child(div().w(px(minus + m::TIGHT - m::SPACING)).flex_shrink_0())
            .into_any_element(),
    ]
}

/// The form its buttons were drawn in.
#[derive(Clone, Copy)]
struct Drawn {
    /// The editor's number, and the count of its form's changes (`Ui::form`).
    editor: u64,
    form: u64,
}

impl Drawn {
    /// What a button does, pressed in the form as it still is. Where that has
    /// changed and isn't drawn yet, the button was another's, or its question
    /// about another value: nothing is done, and the form is drawn.
    fn press(self, act: impl FnOnce(&mut Passwords)) {
        self.of_editor(|a| if a.ui.form == self.form { act(a) } else { a.changed() });
    }

    /// What a menu's command or Save does: it isn't of a row's place, only of
    /// the editor.
    fn of_editor(self, act: impl FnOnce(&mut Passwords)) {
        let mut a = app();
        if a.editor.as_ref().is_some_and(|e| e.number == self.editor) {
            act(&mut a);
        }
    }
}

/// The widths of buttons `own` wide, in rows of `room`: as many to a row as
/// fit. Those in the first share what is left of it equally, so it ends where
/// the room does.
fn button_rows(own: &[f32], room: f32) -> Vec<Vec<f32>> {
    let across = |row: &[f32]| row.iter().map(|w| w + m::TIGHT).sum::<f32>() - m::TIGHT;
    let mut rows: Vec<Vec<f32>> = Vec::new();
    for w in own {
        match rows.last_mut() {
            Some(row) if across(row) + m::TIGHT + w <= room => row.push(*w),
            _ => rows.push(vec![*w]),
        }
    }
    if let Some(row) = rows.first_mut() {
        let left = (room - across(row)).max(0.0);
        // (On the two-point grid of every button's width: the last takes what
        // is over.)
        let share = (left / row.len() as f32 / 2.0).floor() * 2.0;
        let over = left - share * row.len() as f32;
        row.iter_mut().for_each(|w| *w += share);
        row.iter_mut().last().into_iter().for_each(|w| *w += over);
    }
    rows
}

/// Which of the two values of a [`Clash`] a button keeps.
#[derive(Clone, Copy, PartialEq)]
pub enum Keep {
    Mine,
    Saved,
    /// Notes: the saved ones under those typed.
    Both,
}

/// The ink of what the form warns of.
fn warning() -> olo_kit::Hsla {
    let p = theme::palette();
    style::c(olo_theme::readable(p.warning, p.document_background, 4.5))
}

/// Under a value changed here and differently elsewhere: what it was changed
/// to, and which to keep. The sentence starts at the form's left edge and the
/// buttons end at its right (`width`), beside it where there is room for
/// both. `slack`: the room its field's row leaves under the field. `place`:
/// what tells its buttons from another value's.
fn clash_rows(e: &Editor, what: Clash, place: &str, slack: f32, width: f32, cx: &mut Cx<Detail>) -> Option<Element> {
    let saved = e.base.as_ref().filter(|_| e.clashes.contains(&what))?;
    let sentence = |value: &str| olo_kit::tr!("Changed elsewhere to “{}”.", value);
    // As the item's page writes it; and, for a secret, what agents read.
    let (text, said) = match &what {
        Clash::Title => (sentence(&saved.title), None),
        Clash::Notes => (olo_kit::words::tr("Changed elsewhere while you were editing.").to_owned(), None),
        Clash::Field(id) => {
            let f = saved.field(id)?;
            let here = e.fields.iter().find(|x| x.id == *id)?;
            let hidden = || sentence(olo_kit::agent::MASKED);
            // (Hidden on either side, it is on both: until its Show, and to
            // agents always.)
            let is = |what: fn(ItemFieldType) -> bool| what(f.field_type) || what(here.kind);
            match f.field_type {
                // (What a key is can be read by anyone.)
                ItemFieldType::SshKey => (crate::view::derived_of(&f.value).map_or_else(hidden, |d| sentence(&format!("{} · {}", d.kind, short_print(&d.fingerprint)))), None),
                _ if is(concealed) && !(here.reveal && !here.turned) => (hidden(), None),
                ItemFieldType::Totp => (sentence(&f.value), Some(hidden())),
                _ => (sentence(&crate::view::shown(f, true).0.replace('\n', " ⏎ ")), is(secret).then(hidden)),
            }
        }
    };
    let line = StringView::new(text.clone()).lines(3).color(warning());
    let (line, said): (StringView, SharedString) = match said {
        Some(said) => (line.secret(), said.into()),
        None => (line.unlabelled(), text.into()),
    };
    let mut keep = vec![(Keep::Mine, "Keep Mine", format!("edit-keep-{place}")), (Keep::Saved, "Use Saved", format!("edit-use-saved-{place}"))];
    if what == Clash::Notes {
        keep.insert(0, (Keep::Both, "Keep Both", "edit-keep-both".into()));
    }
    let across = keep.iter().map(|(_, label, _)| olo_kit::widgets::button_width(label, false) + m::SPACING).sum::<f32>();
    let beside = width > across && line.lines_at(width - across) == 1;
    // (4 under one line. 6 under a paragraph, which is what the layout lint
    // asks for.)
    let under = if line.lines_at(width) > 1 { m::TIGHT } else { 4.0 };
    let name: SharedString = e.name_of(&what).into();
    let key = style::key((&name, &said));
    let note = canvas(move |g, b| {
        olo_kit::agent::record(g, olo_kit::agent::Node { role: "Label", name: Some(name.clone()), value: Some(said.clone()), bounds: b, enabled: true, ..Default::default() });
    })
    .paint_key(key)
    .absolute()
    .inset_0();
    let line = div().relative().min_w_0().child(line).child(note);
    // (A row 4 taller than its buttons, as the form's others are.)
    let buttons = div().flex().flex_row().flex_wrap().justify_end().gap_x(px(m::SPACING)).gap_y(px(m::TIGHT)).py(px(2.0)).flex_shrink_0().children(keep.into_iter().map(|(keep, label, id)| {
        let what = what.clone();
        Button::new(label).id(id).on_click(cx.listener(move |d: &mut Detail, _: &ClickEvent, cx| d.keep(&what, keep, cx)))
    }));
    let above = m::TIGHT - slack;
    Some(if beside {
        div().mt(px(above - 2.0)).flex().flex_row().items_center().gap(px(m::SPACING)).child(line.flex_1()).child(buttons).into_any_element()
    } else {
        div().mt(px(above)).flex().flex_col().child(line).child(buttons.mt(px(under - 2.0))).into_any_element()
    })
}

/// The form: the title, each section's fields (their labels and values,
/// a secret's Show and New, −) and its own Add Field…, the websites, notes and tags, why it
/// can't be saved, and Cancel and Save; `width` wide.
/// `same_key`: for an SSH key field, the title of another item that has
/// the same key. `rev`: which of its changes the form shows (`Ui::form`).
pub fn view(e: &Editor, form: &EditForm, rev: u64, vaults: &[VaultOverview], width: f32, same_key: &std::collections::HashMap<String, String>, cx: &mut Cx<Detail>) -> Element {
    let p = theme::palette();
    let drawn = Drawn { editor: e.number, form: rev };
    // (Even, as every button's width is: the last button of a row that fills
    // an odd one ended a point past the form's edge.)
    let width = (width / 2.0).floor() * 2.0;
    // (As wide as the longest label is in the language chosen: “Schlagwörter:” pushed its own
    // field out of line with the title's.)
    let labels: &[&str] = if e.category == ItemCategory::SshKey { &["Title:", "Vault:", "SSH Key:", "Passphrase:", "Tags:"] } else { &["Title:", "Vault:", "Tags:"] };
    let divider = olo_kit::widgets::divider_for(labels).max(84.0);
    let minus = m::CONTROL_HEIGHT + 8.0;
    // (Where each part of the form is: to scroll to one, and to keep the one
    // being typed in where it is as what is over it grows.)
    let placed = |slot: Slot, part: Element, cx: &mut Cx<Detail>| part.on_bounds_changed(cx.listener(move |d: &mut Detail, b: &Bounds<Pixels>, cx| d.placed(slot, b, cx)));
    let mut col = div().w(px(width)).flex().flex_col().gap(px(m::SPACING));
    if let Some(gone) = &e.gone {
        let mut text = olo_kit::words::tr("Deleted elsewhere. Add saves it as a new item.").to_owned();
        if gone.files {
            text = format!("{text} {}", olo_kit::words::tr("Its attached files can’t come back."));
        }
        col = col.child(StringView::new(text).wrap(true).color(warning()));
    }
    let title = div().flex().flex_col().child(TextControl::new(cx, &form.title).label("Title:").divider(divider)).children(clash_rows(e, Clash::Title, "title", 0.0, width, cx));
    col = col.child(placed(Slot::Title, title, cx));
    if vaults.len() > 1 {
        let names: Vec<SharedString> = vaults.iter().map(|v| SharedString::from(v.title.clone())).collect();
        let ids: Vec<String> = vaults.iter().map(|v| v.id.clone()).collect();
        let at = ids.iter().position(|id| *id == e.vault_id).unwrap_or(0);
        col = col.child(MenuField::new("edit-vault", names, at).label("Vault:").divider(divider).on_change(move |i: &usize, _| {
            let id = ids.get(*i).cloned();
            drawn.of_editor(|a| {
                if let (Some(ed), Some(id)) = (a.editor.as_mut(), id) {
                    ed.change(|e| e.vault_id = id);
                }
                a.changed();
            });
        }));
    }
    let row = || div().flex().flex_row().items_center().gap(px(m::TIGHT)).h(px(m::CONTROL_HEIGHT + 4.0)).flex_shrink_0();
    // Each section's fields under its heading, then its own Add Field….
    for (g, (section, list)) in e.groups().into_iter().enumerate() {
        if let Some(title) = section.as_ref().and_then(|s| e.sections.iter().find(|x| &x.id == s)).map(|s| s.title.clone()) {
            col = col.child(div().h(px(m::TIGHT))).child(heading(title));
        }
        for i in list {
            let f = &e.fields[i];
            let row_id = f.row;
            let made = &form.rows[i];
            // A secret's New and Show beside it, or under it when they would
            // leave too little of the value column to type in.
            let mut secret_buttons: Vec<Button> = Vec::new();
            if f.kind == ItemFieldType::Concealed {
                let id = f.id.clone();
                secret_buttons.push(Button::new("New").id(format!("edit-new-{row_id}")).min_width(56.0).on_click(move |_: &ClickEvent, _| drawn.press(|a| a.generate_for(id.clone()))));
            }
            // (An SSH key's New, a key of the kind chosen, as 1Password's
            // Generate offers them; and Import…, a key file.)
            // (All three dimmed while it's worked on or a file waits for
            // its passphrase: what's under it is the one thing to do.)
            let key_busy = f.kind == ItemFieldType::SshKey && (!e.key_busy.is_empty() || e.key_import.as_ref().is_some_and(|k| k.field == f.id));
            if f.kind == ItemFieldType::SshKey {
                let id = f.id.clone();
                secret_buttons.push(Button::new("New").id(format!("edit-new-{row_id}")).menu().min_width(56.0).enabled(!key_busy).on_click(move |_: &ClickEvent, cx| {
                    // (Ed25519 set apart: the one to choose.)
                    let mut m = Menu::new("New Key");
                    for (n, kind) in crate::sshkey::Kind::ALL.iter().enumerate() {
                        m = m.item(kind.label(), format!("key:{n}"));
                        if n == 0 {
                            m = m.separator();
                        }
                    }
                    let id = id.clone();
                    let b = cx.listener_bounds();
                    menu::popup(cx, m, b, Corner::BottomLeft, move |cmd, _| {
                        if let Some(kind) = cmd.strip_prefix("key:").and_then(|n| n.parse::<usize>().ok()).and_then(|n| crate::sshkey::Kind::ALL.get(n)) {
                            drawn.of_editor(|a| a.make_key(id.clone(), *kind));
                        }
                    });
                }));
                let id = f.id.clone();
                let import = Button::new("Import…").id(format!("edit-import-{row_id}")).min_width(56.0).enabled(!key_busy);
                secret_buttons.push(import.on_click(move |_: &ClickEvent, _| drawn.press(|a| a.import_key(id.clone()))));
            }
            if concealed(f.kind) {
                // (Nothing to show while it's empty, and no other value is
                // asked about.)
                let other = e.clashes.iter().any(|c| matches!(c, Clash::Field(id) if *id == f.id));
                // (As wide as the wider of its two labels, so nothing moves
                // when it is pressed.)
                let own = ["Show", "Hide"].map(|label| Button::new(label).min_width(56.0).natural_width());
                secret_buttons.push(
                    Button::new(if f.reveal { "Hide" } else { "Show" })
                        .id(format!("edit-show-{row_id}"))
                        .min_width(own[0].max(own[1]))
                        .enabled((!f.value.is_empty() || other) && !key_busy)
                        .on_click(move |_: &ClickEvent, _| drawn.press(|a| a.toggle_edit_reveal(row_id))),
                );
            }
            // The store requires this exact name. A nonstandard label from
            // an imported item still needs an editor so it can be corrected.
            let key = e.category == ItemCategory::SshKey && f.kind == ItemFieldType::SshKey && f.id == "private_key" && f.label == "private key";
            let label_w = if key { divider - m::TIGHT } else { 124.0 };
            let own: Vec<f32> = secret_buttons.iter().map(Button::natural_width).collect();
            let buttons = own.iter().map(|w| w + m::TIGHT).sum::<f32>();
            let below = buttons > 0.0 && width - label_w - minus - 2.0 * m::TIGHT - buttons < 96.0;
            let asking = f.kind == ItemFieldType::SshKey && e.key_import.as_ref().is_some_and(|k| k.field == f.id);
            let remove = Button::new("−").id(format!("edit-remove-{row_id}")).min_width(minus).enabled(!asking).on_click(move |_: &ClickEvent, _| drawn.press(|a| a.remove_edit_field(row_id)));
            let mut line = row();
            let mut value = TextControl::new(cx, &made.value);
            if key {
                value = value.label("SSH Key:").divider(divider);
            } else {
                line = line.child(div().w(px(label_w)).flex_shrink_0().child(TextControl::new(cx, &made.label)));
            }
            line = line.child(div().flex_1().min_w_0().child(value));
            let mut under = None;
            if asking {
                // (Not while a key file asks its passphrase: what's under
                // it is the one thing to do, and its room is the prompt's.)
            } else if below {
                // (From the value's left edge to the right one of its −; from
                // the label's left edge where they don't all fit there.)
                let mut left = label_w + m::TIGHT;
                let mut rows = button_rows(&own, width - left);
                if rows.len() > 1 || own.iter().any(|w| *w > width - left) {
                    left = 0.0;
                    rows = button_rows(&own, width);
                }
                let mut buttons = secret_buttons.into_iter();
                // (2 between the rows, and 2 over and under the buttons in
                // each: 6 from button to button.)
                let rows = rows.into_iter().map(|widths| row().children(widths.into_iter().zip(buttons.by_ref()).map(|(w, b)| b.min_width(w)).collect::<Vec<_>>()));
                under = Some(div().flex().flex_col().gap(px(2.0)).pl(px(left)).children(rows.collect::<Vec<_>>()));
            } else {
                line = line.children(secret_buttons);
            }
            // The field, what it holds (an SSH key's line, close under it),
            // its buttons, and a key file's passphrase: one group, the
            // form's spacing round it, not inside it.
            let mut group = div().flex().flex_col().child(line.child(remove));
            let described = f.kind == ItemFieldType::SshKey && {
                let k = key_line(e, f, label_w, same_key.get(&f.id));
                let some = k.is_some();
                group = group.children(k);
                some
            };
            // (What the last of its rows leaves under what is in it.)
            let slack = if described && under.is_none() { 0.0 } else { 2.0 };
            if let Some(under) = under {
                // (6 points under the field, or 8 under what's said of it.)
                group = group.child(under.mt(px(if described { 4.0 } else { 2.0 })));
            }
            if f.kind == ItemFieldType::SshKey {
                group = group.children(passphrase_rows(e, form, f, label_w, minus, cx));
            }
            if !made.parts.is_empty() {
                // The rest of the address under its street, on the label and
                // value columns: the city under the label and the rest across
                // the value, or two by two if the value is narrow.
                let value_w = width - label_w - 2.0 * m::TIGHT - minus;
                let per_row = if (value_w - 2.0 * m::TIGHT) / 3.0 >= 72.0 { 4 } else { 2 };
                group = div().flex().flex_col().gap(px(m::SPACING)).child(group);
                for chunk in made.parts.chunks(per_row) {
                    let mut r = row();
                    for (k, part) in chunk.iter().enumerate() {
                        r = r.child(if k == 0 { div().w(px(label_w)).flex_shrink_0() } else { div().flex_1().min_w_0() }.child(TextControl::new(cx, part)));
                    }
                    group = group.child(r.child(div().w(px(minus)).flex_shrink_0()));
                }
            }
            if let Some(clash) = clash_rows(e, Clash::Field(f.id.clone()), &row_id.to_string(), slack, width, cx) {
                group = div().flex().flex_col().child(group).child(clash);
            }
            col = col.child(placed(Slot::Value(f.row), group, cx));
        }
        // (A passkey's fields are its own.)
        if section.as_deref() == Some(crate::passkey::SECTION) {
            continue;
        }
        col = col.child(div().flex().child(Button::new("Add Field…").id(format!("edit-add-field-{g}")).on_click(move |_: &ClickEvent, cx| {
            let mut m = Menu::new("Add Field");
            for kind in ADDABLE {
                m = m.item(kind_label(kind), format!("field:{}", kind.as_str()));
            }
            let section = section.clone();
            let b = cx.listener_bounds();
            menu::popup(cx, m, b, Corner::BottomLeft, move |cmd, _| {
                if let Some(kind) = cmd.strip_prefix("field:").and_then(|k| ItemFieldType::ALL.iter().find(|t| t.as_str() == k)) {
                    drawn.of_editor(|a| a.add_edit_field(*kind, section.as_deref()));
                }
            });
        })));
    }

    if e.category == ItemCategory::Login || !e.websites.is_empty() {
        col = col.child(div().h(px(m::TIGHT))).child(heading("Websites"));
        for (at, field) in &form.websites {
            let at = *at;
            let site = row()
                .child(div().flex_1().min_w_0().child(TextControl::new(cx, field)))
                .child(Button::new("−").id(format!("edit-site-remove-{at}")).min_width(minus).on_click(move |_: &ClickEvent, _| drawn.press(|a| a.remove_edit_website(at))));
            col = col.child(placed(Slot::Website(at), site, cx));
        }
        col = col.child(div().flex().child(Button::new("Add Website").on_click(move |_: &ClickEvent, _| drawn.of_editor(|a| a.add_edit_website()))));
    }

    col = col.child(div().h(px(m::TIGHT))).child(heading("Notes"));
    let well = canvas(|g, b| {
        let p = theme::palette();
        let inner = style::inset(g, b, 2.0);
        style::fill_rect(g, inner, style::c(p.document_background));
        style::sunken(g, b, &p, false);
    })
    .absolute()
    .inset_0();
    let notes = div().relative().h(px(96.0)).flex_shrink_0().child(well).child(div().absolute().inset(px(2.0 + m::TIGHT)).child(&form.notes));
    let notes = div().flex().flex_col().child(notes).children(clash_rows(e, Clash::Notes, "notes", 0.0, width, cx));
    let tags = div().child(TextControl::new(cx, &form.tags).label("Tags:").divider(divider));
    col = col.child(placed(Slot::Notes, notes, cx)).child(placed(Slot::Tags, tags, cx));
    if let Some(error) = &e.error {
        col = col.child(StringView::new(error.clone()).wrap(true).color(style::c(p.failure)));
    }
    col = col.child(div().h(px(m::SPACING))).child(
        button_row()
            .child(Button::new("Cancel").on_click(move |_: &ClickEvent, _| drawn.of_editor(|a| a.cancel_editor())))
            // (Not the default while a key file waits for its passphrase:
            // its Import is. Off while a key is made or opened: it would be
            // left out.)
            .child(
                Button::new(if e.base.is_some() { "Save" } else { "Add" })
                    .default(e.key_import.is_none())
                    .enabled(e.key_busy.is_empty())
                    .on_click(move |_: &ClickEvent, _| drawn.of_editor(|a| a.save_editor())),
            ),
    );
    div()
        .on_key_down(|ev: &KeyDownEvent, cx| {
            if ev.keystroke.key == "escape" && !ev.keystroke.modifiers.modified() {
                cx.stop_propagation();
                app().cancel_editor();
            }
        })
        .child(col)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A login with a titled section between its built-in fields and an
    /// untitled one, and an empty titled section.
    fn editor() -> Editor {
        let mut e = Editor::new_item(ItemCategory::Login, String::new(), None);
        e.sections = vec![ItemSection { id: "bank".into(), title: "Bank".into() }, ItemSection { id: "more".into(), title: String::new() }, ItemSection { id: "empty".into(), title: "Later".into() }];
        let f = |id: &str, section: &str| {
            let mut f = field(id, id, ItemFieldType::Text);
            f.section = Some(section.into());
            f
        };
        e.fields.push(f("iban", "bank"));
        e.fields.push(f("extra", "more"));
        e.fields.push(f("bic", "bank"));
        e
    }

    /// A new SSH Key starts with its private key, by 1Password's id and
    /// label; a key pasted in is kept as PKCS#8 (as one made or imported
    /// is, and as 1Password keeps keys), and an item's key left as it was
    /// isn't touched (or Discard would be asked of an item not changed).
    #[test]
    fn a_pasted_key_is_kept_as_one_made_here_is() {
        let mut e = Editor::new_item(ItemCategory::SshKey, String::new(), None);
        assert_eq!(e.fields.iter().map(|f| (f.id.as_str(), f.label.as_str(), f.kind)).collect::<Vec<_>>(), [("private_key", "private key", ItemFieldType::SshKey)]);
        e.fields[0].value = crate::agent::RSA_KEY.to_owned();
        let out = e.out_fields();
        assert!(out[0].value.starts_with("-----BEGIN PRIVATE KEY-----"), "{}", out[0].value);
        assert_eq!(crate::agent::derived(&out[0].value), crate::agent::derived(crate::agent::RSA_KEY));
        // (A key under a passphrase as it was: it says so where it is.)
        e.fields[0].value = crate::agent::LOCKED_KEY.to_owned();
        assert_eq!(e.out_fields()[0].value, crate::agent::LOCKED_KEY);
        // An item's own key, unchanged: as it is.
        let now = chrono::Utc::now();
        let item = Item {
            id: "i1".into(),
            title: "Server".into(),
            category: ItemCategory::SshKey,
            vault_id: "v1".into(),
            fields: vec![ItemField::new("private_key", "private key", ItemFieldType::SshKey, crate::agent::RSA_KEY)],
            sections: vec![],
            notes: String::new(),
            tags: vec![],
            websites: vec![],
            version: 1,
            files: vec![],
            document: None,
            created_at: now,
            updated_at: now,
        };
        let e = Editor::edit(&item);
        assert_eq!(e.out_fields()[0].value, crate::agent::RSA_KEY);
        assert!(!e.changed());
    }

    #[test]
    fn untitled_sections_show_with_the_built_in_fields() {
        let e = editor();
        let ids = |list: &[usize]| list.iter().map(|&i| e.fields[i].id.clone()).collect::<Vec<_>>();
        let groups = e.groups();
        assert_eq!(groups.iter().map(|(k, _)| k.as_deref()).collect::<Vec<_>>(), [None, Some("bank"), Some("empty")]);
        assert_eq!(ids(&groups[0].1), ["username", "password", "extra"]);
        assert_eq!(ids(&groups[1].1), ["iban", "bic"]);
        assert!(groups[2].1.is_empty());
    }

    #[test]
    fn a_field_goes_at_the_end_of_its_own_section() {
        let mut e = editor();
        let at = e.add_field(ItemFieldType::Phone, Some("bank"));
        assert_eq!((e.fields[at].section.as_deref(), at), (Some("bank"), 5));
        assert_eq!(e.groups()[1].1.last(), Some(&at));
        // The first group's go in its untitled section, after its fields.
        let at = e.add_field(ItemFieldType::Email, None);
        assert_eq!((e.fields[at].section.as_deref(), e.fields[at].label.as_str()), (Some("more"), "email"));
        assert_eq!(e.groups()[0].1.last(), Some(&at));
        // A section with none yet takes one; a new item makes its untitled section.
        let at = e.add_field(ItemFieldType::Text, Some("empty"));
        assert_eq!(e.groups()[2].1, [at]);
        let mut fresh = Editor::new_item(ItemCategory::Login, String::new(), None);
        let at = fresh.add_field(ItemFieldType::Text, None);
        assert_eq!((fresh.sections.len(), fresh.fields[at].section.as_ref()), (1, Some(&fresh.sections[0].id)));
        assert_eq!(at, 2);
    }
}
