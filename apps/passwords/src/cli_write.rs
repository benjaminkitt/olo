//! `op`'s changes, in 1Password's own `op`'s terms (Ben, 2026-11-24:
//! "make our op compatible and follow the same so that clients that know
//! how to use op can use it to talk to olo passwords without learning a
//! new cli"): items made (`op item create`), changed (`op item edit`),
//! deleted or archived (`op item delete`, `op document delete`), moved
//! (`op item move`); and what reads them: templates (`op item template`)
//! and documents (`op document get`, `op document list`). Made in the
//! store as the window's own edits are (`Vault::create`, `put`, `delete`,
//! `archive`): synced to 1Password, undone by Edit ▸ Undo, seen at once in
//! the window.
//!
//! What 1Password's `op` does that Olo's can't yet is refused, saying why:
//! a file made here (`op document create`, `edit`, a `[file]` assignment)
//! isn't sent to 1Password yet (TODO, "files added and removed synced
//! up"), and Olo keeps no favourites.

use base64::Engine;
use chrono::Utc;
use olo_keychain::{Assignment, CliQuery, ItemChange};
use onepassword::{AutofillBehavior, Item, ItemCategory, ItemCreateParams, ItemField, ItemFieldType, ItemSection, ItemState, Website};
use serde_json::{Value, json};

use crate::{
    cli,
    vault::{Data, Entry, Vault},
};

/// What a change did, for the window (Edit ▸ Undo, its list).
pub enum Done {
    /// Nothing changed (a dry run or no-op).
    Nothing,
    Made(Box<Item>),
    Changed {
        item: Box<Item>,
        was: Box<Item>,
        state: ItemState,
    },
    Deleted {
        was: Box<Item>,
    },
    Archived {
        item: String,
    },
    Unarchived {
        item: Box<Item>,
        old_id: String,
    },
}

/// The categories `op item template list` names, with 1Password's ids
/// for them, in its order.
pub const TEMPLATES: [(&str, &str, ItemCategory); 22] = [
    ("112", "API Credential", ItemCategory::ApiCredentials),
    ("101", "Bank Account", ItemCategory::BankAccount),
    ("002", "Credit Card", ItemCategory::CreditCard),
    ("115", "Crypto Wallet", ItemCategory::CryptoWallet),
    ("102", "Database", ItemCategory::Database),
    ("006", "Document", ItemCategory::Document),
    ("103", "Driver License", ItemCategory::DriverLicense),
    ("111", "Email Account", ItemCategory::Email),
    ("004", "Identity", ItemCategory::Identity),
    ("001", "Login", ItemCategory::Login),
    ("113", "Medical Record", ItemCategory::MedicalRecord),
    ("105", "Membership", ItemCategory::Membership),
    ("104", "Outdoor License", ItemCategory::OutdoorLicense),
    ("106", "Passport", ItemCategory::Passport),
    ("005", "Password", ItemCategory::Password),
    ("107", "Reward Program", ItemCategory::Rewards),
    ("003", "Secure Note", ItemCategory::SecureNote),
    ("110", "Server", ItemCategory::Server),
    ("108", "Social Security Number", ItemCategory::SocialSecurityNumber),
    ("100", "Software License", ItemCategory::SoftwareLicense),
    ("114", "SSH Key", ItemCategory::SshKey),
    ("109", "Wireless Router", ItemCategory::Router),
];

/// A name as 1Password compares names: any case, spaces, underscores and
/// hyphens left out ("Social Security Number", "socialsecuritynumber",
/// "SOCIAL_SECURITY_NUMBER").
fn squeezed(name: &str) -> String {
    name.chars().filter(|c| !matches!(c, ' ' | '_' | '-')).flat_map(char::to_lowercase).collect()
}

/// The category a name (`--category`, a template's `category`) means.
pub fn category_named(name: &str) -> Result<ItemCategory, String> {
    let want = squeezed(name);
    TEMPLATES
        .iter()
        .find(|(id, title, c)| squeezed(title) == want || squeezed(cli::category(*c)) == want || *id == want)
        .map(|(_, _, c)| *c)
        .ok_or_else(|| format!("“{name}” isn’t a category (op item template list lists them)"))
}

/// A field's type as an assignment writes it (`password`, `text`,
/// `monthYear`…) or a template does (`CONCEALED`, `STRING`…).
pub fn field_type_named(name: &str) -> Result<ItemFieldType, String> {
    Ok(match squeezed(name).as_str() {
        "password" | "concealed" => ItemFieldType::Concealed,
        "text" | "string" => ItemFieldType::Text,
        "email" => ItemFieldType::Email,
        "url" => ItemFieldType::Url,
        "date" => ItemFieldType::Date,
        "monthyear" => ItemFieldType::MonthYear,
        "phone" => ItemFieldType::Phone,
        "otp" | "totp" => ItemFieldType::Totp,
        "sshkey" => ItemFieldType::SshKey,
        "creditcardnumber" => ItemFieldType::CreditCardNumber,
        "creditcardtype" => ItemFieldType::CreditCardType,
        "menu" => ItemFieldType::Menu,
        "address" => ItemFieldType::Address,
        "reference" => ItemFieldType::Reference,
        "file" => return Err(files_not_yet()),
        _ => return Err(format!("“{name}” isn’t a field type (password, text, email, url, date, monthYear, phone, otp)")),
    })
}

fn files_not_yet() -> String {
    "Olo’s op can’t attach files yet: a file made here isn’t sent to 1Password yet. Attach it in 1Password.".into()
}

/// `op item template get CATEGORY`: a new item's fields, as 1Password's
/// templates give them, to fill in and give to `op item create`.
pub fn template(category: ItemCategory) -> Value {
    let mut fields: Vec<Value> = crate::edit::starting_fields(category)
        .iter()
        .map(|f| {
            let mut x = json!({ "id": f.id, "type": cli::field_type(f.field_type), "label": f.title, "value": "" });
            match f.id.as_str() {
                "username" => x["purpose"] = json!("USERNAME"),
                "password" => x["purpose"] = json!("PASSWORD"),
                _ => {}
            }
            x
        })
        .collect();
    fields.push(json!({ "id": "notesPlain", "type": "STRING", "purpose": "NOTES", "label": "notesPlain", "value": "" }));
    json!({ "title": "", "category": cli::category(category), "fields": fields })
}

/// `op item template list`.
pub fn templates() -> Value {
    Value::Array(TEMPLATES.iter().map(|(id, name, _)| json!({ "uuid": id, "name": name })).collect())
}

/// What a query answers that only reads, but that the store answers
/// with more than the store's data (a document's file).
pub fn document(v: &Vault, vault: Option<&str>, key: &str, include_archive: bool) -> Result<Value, String> {
    let e = find_document(&v.data, vault, key, include_archive)?;
    let Some(doc) = &e.item.document else {
        return Err(format!("“{}” has no file", e.item.title));
    };
    let content = v.file(&doc.id).ok_or_else(|| format!("“{}”’s file isn’t here yet: it comes with the next sync", e.item.title))?;
    Ok(json!({ "file_name": doc.name, "content": base64::engine::general_purpose::STANDARD.encode(&content[..]) }))
}

/// `op read` of a file: the content of the attachment (or Document
/// item's file) `reference` names. One that hasn't come yet is answered as
/// `pending`: an error would say that nothing has the name, as `op` takes it.
pub fn attachment(v: &Vault, reference: &str) -> Result<Value, String> {
    let (id, name) = cli::attachment(&v.data, reference)?;
    let Some(content) = v.file(&id) else {
        return Ok(json!({ "pending": format!("“{name}” isn’t here yet: it comes with the next sync") }));
    };
    Ok(json!({ "file_name": name, "content": base64::engine::general_purpose::STANDARD.encode(&content[..]) }))
}

fn find_document<'a>(data: &'a Data, vault: Option<&str>, key: &str, include_archive: bool) -> Result<&'a Entry, String> {
    let e = cli::item_in(data, vault, key, include_archive)?;
    if e.item.category != ItemCategory::Document {
        return Err(format!("“{}” isn’t a document", e.item.title));
    }
    Ok(e)
}

/// `op document list`: the Document items, as `op item list` lists items.
pub fn documents(data: &Data, vault: Option<&str>, include_archive: bool) -> Result<Value, String> {
    let in_vault = match vault {
        Some(v) => Some(cli::vault(data, v)?.id.clone()),
        None => None,
    };
    let list = data
        .entries
        .iter()
        .filter(|e| e.item.category == ItemCategory::Document)
        .filter(|e| e.state == ItemState::Active || include_archive && e.state == ItemState::Archived)
        .filter(|e| in_vault.as_ref().is_none_or(|v| &e.item.vault_id == v))
        .map(|e| {
            let mut x = cli::overview(data, e);
            if let Some(d) = &e.item.document {
                x["overview"] = json!({ "file_name": d.name, "size": d.size });
            }
            x
        })
        .collect();
    Ok(Value::Array(list))
}

/// Make the change `query` asks for (a write: `CliQuery::writes`, or its
/// dry run): the answer for `op` (the item as `op item get --format json`
/// gives it; nothing for a deletion) and what was done.
pub fn write(v: &mut Vault, query: &CliQuery) -> Result<(Value, Done), String> {
    match query {
        CliQuery::Create { vault, change, dry_run } => {
            let vault_id = match vault {
                Some(key) => cli::vault(&v.data, key)?.id.clone(),
                None => Vault::default_vault(&v.data.vaults).map(|x| x.id.clone()).ok_or("There’s no vault to make it in.")?,
            };
            let category = match (change.category.as_deref(), change.template.as_ref().and_then(|t| t.get("category")).and_then(Value::as_str)) {
                (Some(c), _) | (None, Some(c)) => category_named(c)?,
                (None, None) => return Err("Give the item a category (--category) or a template (--template, or one on standard input).".into()),
            };
            if category == ItemCategory::Document {
                return Err("A document is made with op document create, which Olo’s op can’t do yet: a file made here isn’t sent to 1Password yet.".into());
            }
            let now = Utc::now();
            let mut item = Item {
                id: String::new(),
                title: String::new(),
                category,
                vault_id,
                fields: crate::edit::starting_fields(category),
                sections: Vec::new(),
                notes: String::new(),
                tags: Vec::new(),
                websites: Vec::new(),
                version: 0,
                files: Vec::new(),
                document: None,
                created_at: now,
                updated_at: now,
            };
            change_item(&mut item, change, true)?;
            if item.title.trim().is_empty() {
                item.title = format!("Untitled {} item", TEMPLATES.iter().find(|t| t.2 == category).map_or("", |t| t.1));
            }
            if *dry_run {
                return Ok((preview(&v.data, item, ItemState::Active), Done::Nothing));
            }
            let params = ItemCreateParams {
                category: item.category,
                vault_id: item.vault_id.clone(),
                title: item.title.clone(),
                fields: item.fields.clone(),
                sections: item.sections.clone(),
                notes: (!item.notes.is_empty()).then(|| item.notes.clone()),
                tags: item.tags.clone(),
                websites: item.websites.clone(),
                files: Vec::new(),
                document: None,
            };
            let made = v.create(&params).map_err(|e| e.to_string())?;
            Ok((answer(&v.data, &made.id), Done::Made(Box::new(made))))
        }
        CliQuery::Edit { vault, item, change, dry_run, include_archive } => {
            let e = cli::item_in(&v.data, vault.as_deref(), item, *include_archive)?;
            let (was, state) = (e.item.clone(), e.state);
            let mut new = was.clone();
            change_item(&mut new, change, false)?;
            // A template can leave the private key blank. If generation or
            // an assignment supplied it later, the old public key and
            // fingerprint in the template would hide the new ones.
            if change.template.is_some() && (change.ssh_generate_key.is_some() || !change.assignments.is_empty()) {
                omit_derived_fields(&was, &mut new.fields);
            }
            if *dry_run {
                return Ok((preview(&v.data, new, state), Done::Nothing));
            }
            let saved = v.put(&new).map_err(|e| e.to_string())?;
            Ok((answer(&v.data, &saved.id), Done::Changed { item: Box::new(saved), was: Box::new(was), state }))
        }
        CliQuery::Delete { vault, item, archive, include_archive } => {
            let e = cli::item_in(&v.data, vault.as_deref(), item, *include_archive)?;
            let (vault_id, id, was_state) = (e.item.vault_id.clone(), e.item.id.clone(), e.state);
            if *archive {
                if was_state == ItemState::Archived {
                    return Ok((Value::Null, Done::Nothing));
                }
                v.archive(&vault_id, &id).map_err(|e| e.to_string())?;
                Ok((Value::Null, Done::Archived { item: id }))
            } else {
                let was = v.delete(&vault_id, &id).map_err(|e| e.to_string())?;
                Ok((Value::Null, Done::Deleted { was: Box::new(was) }))
            }
        }
        CliQuery::Move { vault, item, to, include_archive } => {
            let e = cli::item_in(&v.data, vault.as_deref(), item, *include_archive)?;
            let (was, was_state) = (e.item.clone(), e.state);
            let to = cli::vault(&v.data, to)?.id.clone();
            if was.vault_id == to && was_state == ItemState::Active {
                return Err(format!("“{}” is in that vault already", was.title));
            }
            let moved = v.move_items(std::slice::from_ref(&was.id), &to, true).map_err(|e| e.to_string())?;
            let Some(moved) = moved.into_iter().next() else {
                return Err(format!("“{}” couldn’t be moved", was.title));
            };
            Ok((answer(&v.data, &moved.item.id), Done::Changed { item: Box::new(moved.item), was: Box::new(was), state: moved.state }))
        }
        CliQuery::Unarchive { vault, item } => {
            let e = cli::item_in(&v.data, vault.as_deref(), item, true)?;
            if e.state != ItemState::Archived {
                return Err(format!("“{}” isn’t archived", e.item.title));
            }
            let id = e.item.id.clone();
            let (old_id, restored) = v.unarchive(&id).map_err(|e| e.to_string())?;
            Ok((answer(&v.data, &restored.id), Done::Unarchived { item: Box::new(restored), old_id }))
        }
        _ => Err("unexpected".into()),
    }
}

/// An item as `op item get --format json` gives it, by its id.
fn answer(data: &Data, id: &str) -> Value {
    data.entries.iter().find(|e| e.item.id == id).map_or(Value::Null, |e| cli::full(data, e))
}

/// An item not made (a dry run), as it would be given.
fn preview(data: &Data, item: Item, state: ItemState) -> Value {
    let entry = Entry { item, state, remote: None, dirty: true, rev: 0, added: None };
    cli::full(data, &entry)
}

/// `change` made to `item`, in 1Password's order: the template, then the
/// flags, then the assignments (which win over both).
fn change_item(item: &mut Item, change: &ItemChange, new: bool) -> Result<(), String> {
    // A template can omit the old field before the assignments run.
    // Its replacement still needs an explicit SSHKEY type.
    let legacy_key = !new && item.category == ItemCategory::SshKey && item.field("private_key").is_some_and(|f| f.field_type != ItemFieldType::SshKey);
    if let Some(t) = &change.template {
        from_template(item, t, new)?;
    }
    if let Some(title) = &change.title {
        item.title = title.clone();
    }
    if let Some(url) = &change.url {
        match item.websites.first_mut() {
            Some(w) => w.url = url.clone(),
            None => item.websites.push(Website { url: url.clone(), label: "website".into(), autofill_behavior: AutofillBehavior::AnywhereOnWebsite }),
        }
    }
    if let Some(tags) = &change.tags {
        item.tags = tags.iter().map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()).collect();
    }
    if let Some(recipe) = &change.generate_password {
        if !matches!(item.category, ItemCategory::Login | ItemCategory::Password) {
            return Err("--generate-password gives a Login or a Password item its password.".into());
        }
        let password = generate(recipe)?;
        match item.fields.iter_mut().find(|f| f.id == "password" && f.section_id.is_none()) {
            Some(f) => f.value = password,
            None => item.fields.push(ItemField::new("password", "password", ItemFieldType::Concealed, password)),
        }
    }
    if let Some(kind) = &change.ssh_generate_key {
        if item.category != ItemCategory::SshKey {
            return Err("--ssh-generate-key makes an SSH Key item’s key.".into());
        }
        let kind = match squeezed(kind).as_str() {
            "" | "ed25519" => crate::sshkey::Kind::Ed25519,
            "rsa" | "rsa4096" => crate::sshkey::Kind::Rsa(4096),
            "rsa3072" => crate::sshkey::Kind::Rsa(3072),
            "rsa2048" => crate::sshkey::Kind::Rsa(2048),
            _ => return Err(format!("“{kind}” isn’t a kind of SSH key (ed25519, rsa, rsa2048, rsa3072, rsa4096)")),
        };
        let key = crate::sshkey::generate(kind).map_err(|e| e.to_string())?;
        match item.fields.iter_mut().find(|f| f.field_type == ItemFieldType::SshKey) {
            Some(f) => f.value = key,
            None => item.fields.push(ItemField::new("private_key", "private key", ItemFieldType::SshKey, key)),
        }
    }
    for a in &change.assignments {
        assign(item, a, legacy_key)?;
    }
    Ok(())
}

/// A password made from 1Password's recipe ("letters,digits,symbols,32";
/// none: all three, 32 long).
fn generate(recipe: &str) -> Result<String, String> {
    use onepassword::PasswordRecipe;
    let (mut letters, mut digits, mut symbols, mut length) = (false, false, false, None);
    for part in recipe.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "letters" => letters = true,
            "digits" => digits = true,
            "symbols" => symbols = true,
            n => match n.parse::<u32>() {
                Ok(n) if (1..=64).contains(&n) => length = Some(n),
                _ => return Err(format!("“{recipe}” isn’t a password recipe: a length from 1 to 64, and letters, digits or symbols")),
            },
        }
    }
    if !(letters || digits || symbols) {
        (letters, digits, symbols) = (true, true, true);
    }
    let length = length.unwrap_or(32);
    let recipe = if digits && !letters && !symbols {
        PasswordRecipe::Pin { length }
    } else if !letters {
        return Err("A password of digits and symbols without letters isn’t one Passwords makes: add letters, or ask for digits alone.".into());
    } else {
        PasswordRecipe::Random { include_digits: digits, include_symbols: symbols, length }
    };
    onepassword::generate::password(recipe).map_err(|e| e.to_string())
}

const PRIVATE_KEY_TYPE: &str = "Use SSHKEY for the private_key field of an SSH key item.";

/// Sync requires this exact label even when op accepts another spelling.
fn private_key_label(label: &str) -> Result<&'static str, String> {
    if label.is_empty() || names(label, "private_key", "private key") { Ok("private key") } else { Err("Use “private key” as the label for the private_key field.".into()) }
}

fn check_notes_type(kind: ItemFieldType) -> Result<(), String> {
    if crate::edit::concealed(kind) || kind == ItemFieldType::CreditCardNumber {
        return Err("Notes are visible. Use a separate field for a secret.".into());
    }
    Ok(())
}

/// Only omit rows that op could have added for this key. An item can
/// have a fingerprint of its own, even in the same section.
fn omit_derived_fields(item: &Item, fields: &mut Vec<ItemField>) {
    use crate::agent::{FINGERPRINT, KEY_TYPE, PUBLIC_KEY};
    if !fields.iter().any(|f| matches!(f.id.as_str(), PUBLIC_KEY | FINGERPRINT | KEY_TYPE)) {
        return;
    }
    let mut derived = Vec::new();
    for key in fields.iter().filter(|f| f.field_type == ItemFieldType::SshKey && !f.value.is_empty()) {
        let Some(details) = crate::agent::derived(&key.value) else { continue };
        derived.extend(crate::agent::derived_fields(item, key, &details));
        // An edit can replace only the private key in an export. Storing
        // the old public key and fingerprint would hide the new ones.
        if let Some(old) = item.field(&key.id)
            && old.field_type == ItemFieldType::SshKey
            && !old.value.is_empty()
            && (old.value != key.value || old.section_id != key.section_id)
            && let Some(previous) = crate::agent::derived(&old.value)
        {
            derived.extend(crate::agent::derived_fields(item, old, &previous));
        }
    }
    fields.retain(|f| !derived.contains(f));
}

/// What a template says, over `item`: for a new item its fields and all,
/// for an item edited what it gives (1Password's: "use a JSON template to
/// edit an item"), the item's own fields where it has none.
fn from_template(item: &mut Item, t: &Value, new: bool) -> Result<(), String> {
    let Some(t) = t.as_object() else { return Err("The template isn’t a JSON object.".into()) };
    if let Some(title) = t.get("title").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        item.title = title.to_owned();
    }
    if !new
        && let Some(c) = t.get("category").and_then(Value::as_str)
        && category_named(c)? != item.category
    {
        return Err("An item’s category can’t be changed.".into());
    }
    if let Some(sections) = t.get("sections").and_then(Value::as_array) {
        item.sections = sections
            .iter()
            .filter_map(|s| {
                let id = s.get("id").and_then(Value::as_str).filter(|x| !x.is_empty()).map_or_else(crate::edit::new_id, str::to_owned);
                Some(ItemSection { id, title: s.get("label").and_then(Value::as_str).unwrap_or_default().to_owned() })
            })
            .collect();
    }
    if let Some(fields) = t.get("fields").and_then(Value::as_array) {
        let mut made = Vec::new();
        for f in fields {
            let metadata = |name: &str| f.get(name).map(|v| v.as_str().ok_or_else(|| format!("The field’s {name} must be a string."))).transpose();
            let declared = metadata("type")?;
            let given = declared.map(field_type_named).transpose()?;
            let purpose = metadata("purpose")?;
            let id = f["id"].as_str().unwrap_or_default().to_owned();
            let value = f["value"].as_str().unwrap_or_default().to_owned();
            let section = f["section"]["id"].as_str().map(str::to_owned);
            let key = cli::private_key_field(item.category, &id);
            if let Some(p) = purpose {
                let agrees = match id.as_str() {
                    "notesPlain" => p.eq_ignore_ascii_case("NOTES"),
                    "password" => p.eq_ignore_ascii_case("PASSWORD"),
                    "username" if section.is_none() => p.eq_ignore_ascii_case("USERNAME"),
                    _ => !key,
                };
                if !agrees || given == Some(ItemFieldType::SshKey) {
                    return Err("The field’s ID or type conflicts with its purpose.".into());
                }
            }
            if id == "notesPlain" || purpose.is_some_and(|p| p.eq_ignore_ascii_case("NOTES")) {
                if let Some(kind) = given {
                    check_notes_type(kind)?;
                }
                item.notes = value;
                continue;
            }
            let kind = if key {
                // op exports older text keys as CONCEALED. Editing another
                // part of the item must leave that field out of the SSH agent.
                if !new
                    && let Some(old) = item.field(&id)
                    && old.field_type != ItemFieldType::SshKey
                    && given != Some(ItemFieldType::SshKey)
                {
                    let label = if old.title.is_empty() { &old.id } else { &old.title };
                    if declared == Some("CONCEALED") && f["value"] == old.value && f["label"] == *label && section == old.section_id {
                        made.push(old.clone());
                        continue;
                    }
                    return Err(PRIVATE_KEY_TYPE.into());
                }
                if given.is_some_and(|t| t != ItemFieldType::SshKey) {
                    return Err(PRIVATE_KEY_TYPE.into());
                }
                ItemFieldType::SshKey
            } else if purpose.is_some_and(|p| p.eq_ignore_ascii_case("PASSWORD")) {
                // The store keeps the field type. A custom ID or section
                // would lose the PASSWORD purpose on the next read.
                if !matches!(given, None | Some(ItemFieldType::Text | ItemFieldType::Concealed)) {
                    return Err("The field’s ID or type conflicts with its PASSWORD purpose.".into());
                }
                ItemFieldType::Concealed
            } else {
                given.unwrap_or(ItemFieldType::Text)
            };
            let label = if key { private_key_label(metadata("label")?.unwrap_or_default())? } else { f["label"].as_str().filter(|l| !l.is_empty()).unwrap_or(&id) }.to_owned();
            let mut field = ItemField::new(if id.is_empty() { crate::edit::new_id() } else { id }, label, kind, value);
            field.section_id = section;
            made.push(field);
        }
        omit_derived_fields(item, &mut made);
        for f in &made {
            if let Some(s) = &f.section_id
                && !item.sections.iter().any(|x| &x.id == s)
            {
                item.sections.push(ItemSection { id: s.clone(), title: String::new() });
            }
        }
        item.fields = made;
    }
    if let Some(urls) = t.get("urls").and_then(Value::as_array) {
        let mut sites: Vec<(bool, Website)> = urls
            .iter()
            .filter_map(|u| {
                let href = u.get("href").and_then(Value::as_str)?;
                let label = u.get("label").and_then(Value::as_str).filter(|l| !l.is_empty()).unwrap_or("website");
                Some((u.get("primary").and_then(Value::as_bool).unwrap_or(false), Website { url: href.to_owned(), label: label.to_owned(), autofill_behavior: AutofillBehavior::AnywhereOnWebsite }))
            })
            .collect();
        sites.sort_by_key(|(primary, _)| !*primary);
        item.websites = sites.into_iter().map(|(_, w)| w).collect();
    }
    if let Some(tags) = t.get("tags").and_then(Value::as_array) {
        item.tags = tags.iter().filter_map(Value::as_str).map(str::to_owned).collect();
    }
    Ok(())
}

/// A name as an assignment may give it: as it is, by id, or without its
/// spaces ("You can omit spaces in the section or field name").
fn names(written: &str, id: &str, title: &str) -> bool {
    id == written || title.eq_ignore_ascii_case(written) || squeezed(title) == squeezed(written) || squeezed(id) == squeezed(written)
}

/// One assignment statement made to `item`.
fn assign(item: &mut Item, a: &Assignment, legacy_key: bool) -> Result<(), String> {
    let kind = a.kind.as_deref().map(squeezed);
    // The notes, which aren't a field in Passwords.
    if a.section.is_none() && matches!(squeezed(&a.field).as_str(), "notesplain" | "notes") {
        if kind.as_deref() == Some("delete") {
            item.notes.clear();
        } else {
            if let Some(k) = &kind {
                check_notes_type(field_type_named(k)?)?;
            }
            if let Some(v) = &a.value {
                item.notes = v.clone();
            }
        }
        return Ok(());
    }
    if kind.as_deref() == Some("file") {
        return Err(files_not_yet());
    }
    let section = match &a.section {
        Some(s) => match item.sections.iter().find(|x| names(s, &x.id, &x.title)) {
            Some(x) => Some(x.id.clone()),
            None if kind.as_deref() == Some("delete") => return Err(format!("“{}” has no section “{s}”", item.title)),
            None => {
                let id = crate::edit::new_id();
                item.sections.push(ItemSection { id: id.clone(), title: s.clone() });
                Some(id)
            }
        },
        None => None,
    };
    // The field: in its section if one is named, else the one of that
    // name (a built-in field first; several of the name: say which).
    let matching: Vec<usize> = item.fields.iter().enumerate().filter(|(_, f)| names(&a.field, &f.id, &f.title) && (section.is_none() || f.section_id == section)).map(|(i, _)| i).collect();
    let at = match matching[..] {
        [] => None,
        [i] => Some(i),
        _ => match matching.iter().find(|&&i| item.fields[i].section_id.is_none()) {
            Some(&i) => Some(i),
            None => return Err(format!("More than one section of “{}” has a field “{}”: name its section (section.field=value)", item.title, a.field)),
        },
    };
    let built_in = |f: &ItemField| f.section_id.is_none() && crate::edit::starting_fields(item.category).iter().any(|b| b.id == f.id);
    match (at, kind.as_deref()) {
        (Some(i), Some("delete")) => {
            if built_in(&item.fields[i]) {
                return Err(format!(
                    "“{}” is built into a {} item: it can be set to nothing (\"{}=\") but not taken away",
                    a.field,
                    cli::category(item.category).to_lowercase().replace('_', " "),
                    a.field
                ));
            }
            let gone = item.fields.remove(i);
            // (A section left with no field goes with it.)
            if let Some(s) = gone.section_id
                && !item.fields.iter().any(|f| f.section_id.as_ref() == Some(&s))
            {
                item.sections.retain(|x| x.id != s);
            }
        }
        (None, Some("delete")) => return Err(format!("“{}” has no field “{}”", item.title, a.field)),
        (Some(i), kind) => {
            let f = &mut item.fields[i];
            let private_key = cli::private_key_field(item.category, &f.id);
            if let Some(k) = kind {
                let next = field_type_named(k)?;
                if (f.field_type == ItemFieldType::SshKey || private_key) && next != ItemFieldType::SshKey {
                    return Err(PRIVATE_KEY_TYPE.into());
                }
                if private_key {
                    f.title = private_key_label(&f.title)?.into();
                }
                f.field_type = next;
            }
            if let Some(v) = &a.value {
                if private_key && f.field_type != ItemFieldType::SshKey && *v != f.value {
                    return Err(PRIVATE_KEY_TYPE.into());
                }
                f.value = v.clone();
            }
        }
        (None, kind) => {
            // A new field: a password unless its type is given (as
            // 1Password's), or a built-in one of the category. Accept
            // the same private key names even if the template omitted it.
            let template = crate::edit::starting_fields(item.category).into_iter().find(|b| {
                let key = b.field_type == ItemFieldType::SshKey && names(&a.field, &b.id, &b.title);
                section.is_none() && (b.id == a.field || key)
            });
            let (id, title, field_type) = match (template, kind) {
                (Some(b), None) if legacy_key && b.field_type == ItemFieldType::SshKey => return Err(PRIVATE_KEY_TYPE.into()),
                (Some(b), None) => (b.id, b.title, b.field_type),
                (Some(b), Some(k)) if b.field_type == ItemFieldType::SshKey => {
                    if field_type_named(k)? != ItemFieldType::SshKey {
                        return Err(PRIVATE_KEY_TYPE.into());
                    }
                    (b.id, b.title, b.field_type)
                }
                (_, Some(k)) => (crate::edit::new_id(), a.field.clone(), field_type_named(k)?),
                (None, None) => (crate::edit::new_id(), a.field.clone(), ItemFieldType::Concealed),
            };
            let mut field = ItemField::new(id, title, field_type, a.value.clone().unwrap_or_default());
            field.section_id = section;
            item.fields.push(field);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;

    /// A fresh store with a second vault, a login, an SSH key and a note.
    fn fixture() -> (Vault, TestDir) {
        let dir = TestDir::new("op-write-");
        let mut v = Vault::open_at(dir.join("passwords.vault"), Some(&dir.join("key"))).unwrap();
        let home = v.data.vaults[0].id.clone();
        v.create_vault("Shared", "").unwrap();
        let mut p = ItemCreateParams::new(ItemCategory::Login, home.clone(), "GitHub");
        p.fields = vec![ItemField::new("username", "username", ItemFieldType::Text, "octo"), ItemField::new("password", "password", ItemFieldType::Concealed, "hunter2")];
        p.notes = Some("a note".into());
        p.tags = vec!["work".into()];
        p.websites = vec![Website { url: "https://github.com".into(), label: "website".into(), autofill_behavior: AutofillBehavior::AnywhereOnWebsite }];
        v.create(&p).unwrap();
        let mut k = ItemCreateParams::new(ItemCategory::SshKey, home.clone(), "Deploy key");
        k.fields = vec![ItemField::new("private_key", "private key", ItemFieldType::SshKey, crate::sshkey::generate(crate::sshkey::Kind::Ed25519).unwrap())];
        v.create(&k).unwrap();
        let mut n = ItemCreateParams::new(ItemCategory::SecureNote, home, "Plans");
        n.notes = Some("go".into());
        v.create(&n).unwrap();
        (v, dir)
    }

    fn query_change(assignments: &[&str]) -> ItemChange {
        ItemChange { assignments: assignments.iter().map(|a| Assignment::parse(a).unwrap()).collect(), ..Default::default() }
    }

    /// An attachment its item lists and no sync has brought is said to be on its way, and
    /// one no item has is an error. (Fault: both were errors, which `op read` takes for a
    /// reference to nothing.)
    #[test]
    fn an_attachment_that_has_not_come_yet_is_said_to_be_on_its_way() {
        use onepassword::{FileAttributes, ItemFile};
        let (mut v, _dir) = fixture();
        let attributes = FileAttributes { name: "deploy.p12".into(), id: "f1".into(), size: 4 };
        v.data.entries[0].item.files = vec![ItemFile { attributes, ..Default::default() }];
        let of = format!("op://{}/{}", v.data.entries[0].item.vault_id, v.data.entries[0].item.id);
        let answer = attachment(&v, &format!("{of}/f1")).unwrap();
        assert!(answer["pending"].as_str().unwrap().contains("deploy.p12") && answer.get("content").is_none(), "{answer}");
        assert!(attachment(&v, &format!("{of}/f2")).is_err());
    }

    /// `op item create`: a category's fields, the flags and the
    /// assignments; a password made by the recipe; in the vault new items
    /// go to unless one is named; a dry run makes nothing.
    #[test]
    fn op_makes_an_item_as_1passwords_does() {
        let (mut v, _dir) = fixture();
        let before = v.data.entries.len();
        let change = ItemChange {
            category: Some("login".into()),
            title: Some("HBO Max".into()),
            url: Some("https://www.hbomax.com".into()),
            tags: Some(vec!["tutorial".into(), "entertainment".into()]),
            generate_password: Some("letters,digits,20".into()),
            assignments: vec![Assignment::parse("username=john.doe@acme.org").unwrap(), Assignment::parse("Subscription Info.Renewal Date[date]=2022-12-31").unwrap()],
            ..Default::default()
        };
        let (dry, done) = write(&mut v, &CliQuery::Create { vault: None, change: change.clone(), dry_run: true }).unwrap();
        assert!(matches!(done, Done::Nothing) && v.data.entries.len() == before && dry["title"] == "HBO Max");
        let (made, done) = write(&mut v, &CliQuery::Create { vault: None, change, dry_run: false }).unwrap();
        let Done::Made(item) = done else { panic!("not made") };
        assert_eq!(v.data.entries.len(), before + 1);
        assert_eq!((made["title"].as_str(), made["category"].as_str()), (Some("HBO Max"), Some("LOGIN")));
        let field = |id: &str| item.fields.iter().find(|f| f.id == id || f.title == id).map(|f| f.value.clone());
        assert_eq!(field("username").as_deref(), Some("john.doe@acme.org"));
        let password = field("password").unwrap();
        assert_eq!(password.chars().count(), 20);
        assert!(password.chars().all(|c| c.is_ascii_alphanumeric()), "{password}");
        assert_eq!(field("Renewal Date").as_deref(), Some("2022-12-31"));
        assert_eq!(item.sections.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["Subscription Info"]);
        assert_eq!(item.websites[0].url, "https://www.hbomax.com");
        assert_eq!(item.tags, ["tutorial", "entertainment"]);
        // No category, no template: said.
        assert!(write(&mut v, &CliQuery::Create { vault: None, change: ItemChange::default(), dry_run: false }).is_err());
        // A file attached: not yet, and said why.
        let e = write(&mut v, &CliQuery::Create { vault: None, change: ItemChange { category: Some("Secure Note".into()), ..query_change(&["key[file]=/tmp/x"]) }, dry_run: false });
        assert!(e.err().is_some_and(|e| e.contains("isn’t sent to 1Password yet")));
    }

    #[test]
    fn a_password_in_a_template_stays_hidden_under_any_id_or_section() {
        let (mut v, _dir) = fixture();
        let template = json!({"category": "LOGIN", "fields": [
            {"id": "custom", "type": "STRING", "purpose": "PASSWORD", "value": "first"},
            {"id": "password", "type": "STRING", "purpose": "PASSWORD", "section": {"id": "extra"}, "value": "second"},
            {"label": "another", "purpose": "PASSWORD", "value": "third"},
            {"id": "plain", "type": "STRING", "value": "visible"}
        ]});
        let change = ItemChange { template: Some(template), ..Default::default() };
        for dry_run in [true, false] {
            let (item, done) = write(&mut v, &CliQuery::Create { vault: None, change: change.clone(), dry_run }).unwrap();
            let fields = &item["fields"];
            assert_eq!(fields[0]["id"], "custom");
            assert_eq!(fields[1]["section"]["id"], "extra");
            for (i, value) in ["first", "second", "third"].iter().enumerate() {
                assert_eq!(fields[i]["type"], "CONCEALED");
                assert_eq!(fields[i]["value"], *value);
            }
            assert_eq!(fields[3]["type"], "STRING");
            if let Done::Made(saved) = done {
                assert!(saved.fields[..3].iter().all(|f| f.field_type == ItemFieldType::Concealed));
            }
        }
    }

    #[test]
    fn an_ssh_template_can_omit_the_key_type() {
        let (mut v, _dir) = fixture();
        let template = json!({"category": "SSH_KEY", "fields": [
            {"id": "private_key", "value": "fixture"},
            {"id": "public_key", "type": "STRING", "value": "derived"}
        ]});
        let change = ItemChange { template: Some(template), ..Default::default() };
        let (item, done) = write(&mut v, &CliQuery::Create { vault: None, change, dry_run: false }).unwrap();
        let Done::Made(saved) = done else { panic!("not saved") };
        assert_eq!(saved.fields[0].field_type, ItemFieldType::SshKey);
        assert_eq!(saved.fields.len(), 2);
        assert_eq!(saved.fields[1].value, "derived");
        assert_eq!(saved.fields[0].title, "private key");
        assert_eq!(item["fields"][0]["type"], "SSHKEY");
        assert_eq!(item["fields"][0]["value"], "fixture");
    }

    fn create_and_edit(item: &str, change: &ItemChange, dry_run: bool) -> [CliQuery; 2] {
        [CliQuery::Create { vault: None, change: change.clone(), dry_run }, CliQuery::Edit { vault: None, item: item.into(), change: change.clone(), dry_run, include_archive: false }]
    }

    fn check_for_sync(item: &Item) {
        use onepassword::fields;
        let out = fields::for_core(&item.fields);
        fields::check(item.category, &out, &item.sections, &item.tags, &item.websites).unwrap();
    }

    #[test]
    fn rotating_a_key_updates_its_public_key_and_fingerprint() {
        let replacement = crate::sshkey::generate(crate::sshkey::Kind::Ed25519).unwrap();
        check_rotation(Some(&replacement), ItemChange::default(), Some(&replacement));
    }

    #[test]
    fn generating_a_key_after_a_blank_template_updates_the_public_fields() {
        for placeholder in [Some(""), None] {
            check_rotation(placeholder, ItemChange { ssh_generate_key: Some("ed25519".into()), ..Default::default() }, None);
        }
    }

    #[test]
    fn public_fields_can_be_kept_without_the_private_key() {
        let (mut v, _dir) = fixture();
        let entry = v.data.entries.iter().find(|e| e.item.category == ItemCategory::SshKey).unwrap();
        let id = entry.item.id.clone();
        let mut exported = cli::full(&v.data, entry);
        exported["fields"].as_array_mut().unwrap().retain(|f| f["id"] != "private_key");
        let change = ItemChange { template: Some(exported.clone()), ..Default::default() };
        for dry_run in [true, false] {
            let edit = CliQuery::Edit { vault: None, item: id.clone(), change: change.clone(), dry_run, include_archive: false };
            let (shown, _) = write(&mut v, &edit).unwrap();
            assert!(shown["fields"] == exported["fields"]);
        }
    }

    #[test]
    fn assigning_a_key_after_a_blank_template_updates_the_public_fields() {
        let replacement = crate::sshkey::generate(crate::sshkey::Kind::Ed25519).unwrap();
        for placeholder in [Some(""), Some("placeholder"), None] {
            check_rotation(placeholder, query_change(&[&format!("private_key={replacement}")]), Some(&replacement));
        }
    }

    fn check_rotation(template_key: Option<&str>, mut change: ItemChange, expected: Option<&str>) {
        let (mut v, _dir) = fixture();
        let entry = v.data.entries.iter().find(|e| e.item.category == ItemCategory::SshKey).unwrap();
        let id = entry.item.id.clone();
        let old = crate::agent::derived(&entry.item.fields[0].value).unwrap();
        let mut exported = cli::full(&v.data, entry);
        let fields = exported["fields"].as_array_mut().unwrap();
        if let Some(value) = template_key {
            fields.iter_mut().find(|f| f["id"] == "private_key").unwrap()["value"] = json!(value);
        } else {
            fields.retain(|f| f["id"] != "private_key");
        }
        change.template = Some(exported);
        for dry_run in [true, false] {
            let edit = CliQuery::Edit { vault: None, item: id.clone(), change: change.clone(), dry_run, include_archive: false };
            let (shown, _) = write(&mut v, &edit).unwrap();
            let fields = shown["fields"].as_array().unwrap();
            let key = fields.iter().find(|f| f["id"] == "private_key").unwrap()["value"].as_str().unwrap();
            assert!(expected.is_none_or(|value| key == value));
            let new = crate::agent::derived(key).unwrap();
            assert!(old.public != new.public && old.fingerprint != new.fingerprint);
            for (name, before, after) in [("public_key", &old.public, &new.public), ("fingerprint", &old.fingerprint, &new.fingerprint)] {
                let row = fields.iter().find(|f| f["id"] == name).unwrap();
                assert!(row["value"] == *after, "{name}");
                let read = cli::resolve(&v.data, row["reference"].as_str().unwrap()).unwrap();
                assert!(&read == if dry_run { before } else { after }, "{name}");
            }
            let stored = v.get("", &id).unwrap();
            assert_eq!(stored.fields.len(), 1);
            check_for_sync(&stored);
        }
    }

    #[test]
    fn rotating_a_key_keeps_the_items_own_fields() {
        let replacement = crate::sshkey::generate(crate::sshkey::Kind::Ed25519).unwrap();
        check_stored_fields(&replacement, ItemChange::default());
        check_stored_fields("", ItemChange { ssh_generate_key: Some("ed25519".into()), ..Default::default() });
        check_stored_fields("", query_change(&[&format!("private_key={replacement}")]));
    }

    fn check_stored_fields(template_key: &str, mut change: ItemChange) {
        let (mut v, _dir) = fixture();
        let mut item = v.data.entries.iter().find(|e| e.item.category == ItemCategory::SshKey).unwrap().item.clone();
        let key = &item.fields[0];
        let [public, fingerprint, mut kind] = crate::agent::derived_fields_from(key, &crate::agent::derived(&key.value).unwrap());
        kind.value = "keep".into();
        item.sections.push(ItemSection { id: "other".into(), title: "Other".into() });
        item.fields.extend([public, fingerprint.in_section("other"), kind]);
        v.put(&item).unwrap();
        let mut exported = answer(&v.data, &item.id);
        exported["fields"][0]["value"] = json!(template_key);
        change.template = Some(exported);
        for dry_run in [true, false] {
            let edit = CliQuery::Edit { vault: None, item: item.id.clone(), change: change.clone(), dry_run, include_archive: false };
            let (shown, _) = write(&mut v, &edit).unwrap();
            let fields = shown["fields"].as_array().unwrap();
            for own in &item.fields[1..] {
                let row = fields.iter().find(|f| f["id"] == own.id).unwrap();
                assert!(row["value"] == own.value);
                assert!(cli::resolve(&v.data, row["reference"].as_str().unwrap()).unwrap() == own.value);
            }
            let saved = v.get("", &item.id).unwrap();
            assert_eq!(saved.fields[0].value == item.fields[0].value, dry_run);
            assert!(saved.fields[1..] == item.fields[1..]);
            check_for_sync(&saved);
        }
    }

    #[test]
    fn only_the_keys_own_derived_fields_are_omitted() {
        let (mut v, _dir) = fixture();
        let entry = v.data.entries.iter().find(|e| e.item.category == ItemCategory::SshKey).unwrap();
        let id = entry.item.id.clone();
        let mut exported = cli::full(&v.data, entry);
        let fields = exported["fields"].as_array_mut().unwrap();
        let fingerprint = fields.iter_mut().find(|f| f["id"] == "fingerprint").unwrap();
        fingerprint["section"] = json!({"id": "other"});
        fields.iter_mut().find(|f| f["id"] == "key_type").unwrap()["value"] = json!("keep");
        fields.insert(0, json!({"id": "spare", "type": "SSHKEY", "section": {"id": "other"}, "value": ""}));
        let empty = json!({"category": "SSH_KEY", "fields": [
            {"id": "private_key", "value": ""},
            {"id": "fingerprint", "type": "STRING", "section": {"id": "other"}, "value": "keep"},
            {"id": "key_type", "type": "STRING", "value": "keep"}
        ]});
        for (template, kept) in [(empty, 3), (exported, 4)] {
            let change = ItemChange { template: Some(template), ..Default::default() };
            for dry_run in [true, false] {
                for query in create_and_edit(&id, &change, dry_run) {
                    let (item, done) = write(&mut v, &query).unwrap();
                    let fields = item["fields"].as_array().unwrap();
                    assert!(fields.iter().any(|f| f["id"] == "fingerprint" && f["section"]["id"] == "other"));
                    assert!(fields.iter().any(|f| f["id"] == "key_type" && f["value"] == "keep"));
                    if let Done::Made(saved) | Done::Changed { item: saved, .. } = done {
                        assert_eq!(saved.fields.len(), kept);
                        assert!(saved.field("public_key").is_none());
                    }
                }
            }
        }
    }

    fn rejects_ssh_change(v: &mut Vault, change: ItemChange) {
        let before = serde_json::to_value(&v.data).unwrap();
        for dry_run in [true, false] {
            for query in create_and_edit("Deploy key", &change, dry_run) {
                let error = write(v, &query).err().expect("invalid change accepted");
                assert!(!error.contains("fixture"));
                assert!(serde_json::to_value(&v.data).unwrap() == before);
            }
        }
    }

    #[test]
    fn private_key_labels_use_the_spelling_sync_accepts() {
        let (mut v, _dir) = fixture();
        for label in ["Private Key", "private_key", "PRIVATE-KEY"] {
            let template = json!({"category": "SSH_KEY", "fields": [{"id": "private_key", "label": label, "value": "fixture"}]});
            let change = ItemChange { template: Some(template), ..Default::default() };
            for dry_run in [true, false] {
                for query in create_and_edit("Deploy key", &change, dry_run) {
                    let (shown, done) = write(&mut v, &query).unwrap();
                    assert_eq!(shown["fields"][0]["label"], "private key");
                    if let Done::Made(saved) | Done::Changed { item: saved, .. } = done {
                        check_for_sync(&saved);
                    }
                }
            }
        }
    }

    #[test]
    fn an_unrelated_label_cannot_name_the_private_key() {
        let (mut v, _dir) = fixture();
        for label in [json!("public key"), json!(false)] {
            let template = json!({"category": "SSH_KEY", "fields": [{"id": "private_key", "label": label, "value": "fixture"}]});
            rejects_ssh_change(&mut v, ItemChange { template: Some(template), ..Default::default() });
        }
    }

    #[test]
    fn only_missing_metadata_can_be_inferred() {
        let (mut v, _dir) = fixture();
        for (name, value) in [("type", json!(false)), ("type", Value::Null), ("purpose", json!(1)), ("purpose", Value::Null)] {
            let mut field = json!({"id": "private_key", "value": "fixture"});
            field[name] = value;
            let template = json!({"category": "SSH_KEY", "fields": [field]});
            rejects_ssh_change(&mut v, ItemChange { template: Some(template), ..Default::default() });
        }
    }

    #[test]
    fn a_purpose_must_agree_with_the_field() {
        let (mut v, _dir) = fixture();
        for (id, purpose) in [("private_key", "USERNAME"), ("private_key", "nOtEs"), ("password", "notes"), ("notesPlain", "Password")] {
            let template = json!({"category": "SSH_KEY", "fields": [{"id": id, "purpose": purpose, "value": "fixture"}]});
            rejects_ssh_change(&mut v, ItemChange { template: Some(template), ..Default::default() });
        }
    }

    #[test]
    fn a_template_cannot_put_a_secret_field_in_plain_notes() {
        let (mut v, _dir) = fixture();
        for field in [
            json!({"id": "notesPlain", "type": "CONCEALED", "value": "fixture"}),
            json!({"purpose": "NOTES", "type": "SSHKEY", "value": "fixture"}),
            json!({"purpose": "nOtEs", "type": "PASSWORD", "value": "fixture"}),
        ] {
            let template = json!({"category": "SSH_KEY", "fields": [field]});
            rejects_ssh_change(&mut v, ItemChange { template: Some(template), ..Default::default() });
        }
    }

    #[test]
    fn an_assignment_cannot_put_a_secret_in_plain_notes() {
        let (mut v, _dir) = fixture();
        for assignment in ["notes[password]=fixture", "notesPlain[concealed]=fixture", "notes[sshkey]=fixture"] {
            rejects_ssh_change(&mut v, ItemChange { category: Some("SSH_KEY".into()), ..query_change(&[assignment]) });
        }
    }

    #[test]
    fn a_missing_private_key_still_uses_its_builtin_type() {
        let (mut v, _dir) = fixture();
        let template = json!({"category": "SSH_KEY", "fields": []});
        for assignment in ["private key[text]=fixture", "PRIVATE_KEY[text]=fixture"] {
            rejects_ssh_change(&mut v, ItemChange { template: Some(template.clone()), ..query_change(&[assignment]) });
        }
        let change = ItemChange { template: Some(template), ..query_change(&["private key=fixture", "notes[text]=visible"]) };
        let (item, _) = write(&mut v, &CliQuery::Create { vault: None, change, dry_run: true }).unwrap();
        assert_eq!(item["fields"][0]["id"], "private_key");
        assert_eq!(item["fields"][0]["type"], "SSHKEY");
        assert_eq!(item["fields"][1]["value"], "visible");
    }

    #[test]
    fn editing_an_export_keeps_an_old_text_key_out_of_the_agent() {
        let (mut v, _dir) = fixture();
        let mut old = v.data.entries.iter().find(|e| e.item.category == ItemCategory::SshKey).unwrap().item.clone();
        old.fields[0].field_type = ItemFieldType::Text;
        v.put(&old).unwrap();
        let exported = answer(&v.data, &old.id);
        assert_eq!(exported["fields"][0]["type"], "CONCEALED");
        for (name, value) in [("value", json!("fixture")), ("label", json!("new label")), ("section", json!({"id": "other"}))] {
            let mut changed = exported.clone();
            changed["fields"][0][name] = value;
            rejects_ssh_change(&mut v, ItemChange { template: Some(changed), ..Default::default() });
        }
        let change = ItemChange { template: Some(exported.clone()), title: Some("Renamed".into()), ..Default::default() };
        for dry_run in [true, false] {
            let query = CliQuery::Edit { vault: None, item: old.id.clone(), change: change.clone(), dry_run, include_archive: false };
            let (item, _) = write(&mut v, &query).unwrap();
            assert_eq!(item["title"], "Renamed");
            let field = &item["fields"][0];
            assert_eq!(field["type"], "CONCEALED");
            assert!(field["value"] == exported["fields"][0]["value"]);
            assert!(field["reference"] != exported["fields"][0]["reference"]);
            assert!(v.get("", &old.id).unwrap().fields == old.fields);
        }
    }

    #[test]
    fn changing_a_legacy_text_key_requires_an_explicit_key_type() {
        let (mut v, _dir) = fixture();
        let mut old = v.data.entries.iter().find(|e| e.item.category == ItemCategory::SshKey).unwrap().item.clone();
        old.fields[0] = ItemField::new("private_key", "Private Key", ItemFieldType::Text, "old");
        v.put(&old).unwrap();
        for template in [None, Some(answer(&v.data, &old.id)), Some(json!({"fields": []}))] {
            v.put(&old).unwrap();
            let omitted = template.as_ref().is_some_and(|t| t["fields"] == json!([]));
            for dry_run in [true, false] {
                let edit = |assignment| {
                    let change = ItemChange { template: template.clone(), ..query_change(&[assignment]) };
                    CliQuery::Edit { vault: None, item: old.id.clone(), change, dry_run, include_archive: false }
                };
                let before = serde_json::to_value(&v.data).unwrap();
                let error = write(&mut v, &edit("private_key=fixture")).err().expect("changed a text key");
                assert!(!error.contains("fixture"));
                assert!(serde_json::to_value(&v.data).unwrap() == before);
                if omitted {
                    // An empty template may remove the field. Putting even
                    // the same value back mustn't turn it into an SSH key.
                    let change = ItemChange { template: template.clone(), ..Default::default() };
                    let query = CliQuery::Edit { vault: None, item: old.id.clone(), change, dry_run: true, include_archive: false };
                    let (removed, _) = write(&mut v, &query).unwrap();
                    assert!(removed["fields"].as_array().unwrap().iter().all(|f| f["id"] != "private_key"));
                    assert!(write(&mut v, &edit("private_key=old")).is_err());
                } else {
                    let (same, _) = write(&mut v, &edit("private_key=old")).unwrap();
                    assert_eq!(same["fields"][0]["type"], "CONCEALED");
                }
                assert!(v.get("", &old.id).unwrap().fields == old.fields);
                let (changed, _) = write(&mut v, &edit("private key[sshkey]=fixture")).unwrap();
                assert_eq!(changed["fields"][0]["type"], "SSHKEY");
                assert_eq!(changed["fields"][0]["label"], "private key");
                let saved = v.get("", &old.id).unwrap();
                assert_eq!(saved.fields[0].value, if dry_run { "old" } else { "fixture" });
                check_for_sync(&saved);
            }
        }
    }

    #[test]
    fn contradictory_templates_leave_the_store_alone() {
        let (mut v, _dir) = fixture();
        let before = v.data.entries.len();
        for field in [
            json!({"id": "private_key", "purpose": "NOTES"}),
            json!({"id": "notesPlain", "purpose": "PASSWORD"}),
            json!({"id": "username", "purpose": "PASSWORD"}),
            json!({"id": "custom", "type": "URL", "purpose": "PASSWORD"}),
        ] {
            let template = json!({"category": "SSH_KEY", "fields": [field]});
            let change = ItemChange { template: Some(template), ..Default::default() };
            assert!(write(&mut v, &CliQuery::Create { vault: None, change, dry_run: false }).is_err());
        }
        assert_eq!(v.data.entries.len(), before);
    }

    #[test]
    fn an_edit_cannot_turn_the_private_key_into_text() {
        let (mut v, _dir) = fixture();
        let before = v.data.entries.iter().find(|e| e.item.category == ItemCategory::SshKey).unwrap().item.clone();
        let template = json!({"fields": [{"id": "private_key", "type": "STRING", "value": "fixture"}]});
        for change in [query_change(&["private_key[text]"]), query_change(&["private key[string]=fixture"]), ItemChange { template: Some(template), ..Default::default() }] {
            for dry_run in [false, true] {
                let edit = CliQuery::Edit { vault: None, item: before.id.clone(), change: change.clone(), dry_run, include_archive: false };
                let message = write(&mut v, &edit).err().expect("the edit must fail");
                assert!(!message.contains("fixture"));
                assert!(v.get("", &before.id).unwrap().fields == before.fields);
            }
        }
    }

    /// A template given back as `op item get` printed it makes the same
    /// item (its SSH key's worked-out fields not kept as fields).
    #[test]
    fn an_item_got_makes_the_same_item() {
        let (mut v, _dir) = fixture();
        let e = v.data.entries.iter().find(|e| e.item.category == ItemCategory::Login).unwrap().clone();
        let got = cli::full(&v.data, &e);
        let change = ItemChange { template: Some(got), title: Some("Copy".into()), ..Default::default() };
        let (_, done) = write(&mut v, &CliQuery::Create { vault: None, change, dry_run: false }).unwrap();
        let Done::Made(copy) = done else { panic!("not made") };
        let values = |i: &Item| {
            let mut x: Vec<(String, String)> = i.fields.iter().map(|f| (f.title.clone(), f.value.clone())).collect();
            x.sort();
            x
        };
        assert_eq!((copy.category, values(&copy), copy.notes.clone()), (e.item.category, values(&e.item), e.item.notes.clone()));
        let key = v.data.entries.iter().find(|e| e.item.category == ItemCategory::SshKey).unwrap().clone();
        let change = ItemChange { template: Some(cli::full(&v.data, &key)), ..Default::default() };
        let (_, done) = write(&mut v, &CliQuery::Create { vault: None, change, dry_run: false }).unwrap();
        let Done::Made(copy) = done else { panic!("not made") };
        assert_eq!(copy.fields.len(), key.item.fields.len(), "{:?}", copy.fields.iter().map(|f| &f.id).collect::<Vec<_>>());
    }

    /// `op item edit`: a value, a type alone, a new field in a new section,
    /// a field taken away (its section with it), a built-in one kept;
    /// the title and tags; the item's own id kept.
    #[test]
    fn op_changes_an_item_as_1passwords_does() {
        let (mut v, _dir) = fixture();
        let e = v.data.entries.iter().find(|e| e.item.category == ItemCategory::Login).unwrap().clone();
        let id = e.item.id.clone();
        let edit = |v: &mut Vault, change: ItemChange| write(v, &CliQuery::Edit { vault: None, item: id.clone(), change, dry_run: false, include_archive: false });
        let (_, done) = edit(&mut v, ItemChange { title: Some("Renamed".into()), tags: Some(vec![]), ..query_change(&["username=lucky", "section2.field5[phone]=1-234-567-8910"]) }).unwrap();
        let Done::Changed { item, was, .. } = done else { panic!("not changed") };
        assert_eq!((item.id.as_str(), was.id.as_str(), item.title.as_str()), (id.as_str(), id.as_str(), "Renamed"));
        assert!(item.tags.is_empty());
        assert_eq!(item.fields.iter().find(|f| f.id == "username").unwrap().value, "lucky");
        let phone = item.fields.iter().find(|f| f.title == "field5").unwrap();
        assert_eq!((phone.field_type, phone.value.as_str()), (ItemFieldType::Phone, "1-234-567-8910"));
        // A type alone keeps the value.
        let (_, done) = edit(&mut v, query_change(&["field5[text]"])).unwrap();
        let Done::Changed { item, .. } = done else { panic!() };
        let phone = item.fields.iter().find(|f| f.title == "field5").unwrap();
        assert_eq!((phone.field_type, phone.value.as_str()), (ItemFieldType::Text, "1-234-567-8910"));
        // Taken away, and its section with it; a built-in one can't be.
        let (_, done) = edit(&mut v, query_change(&["section2.field5[delete]"])).unwrap();
        let Done::Changed { item, .. } = done else { panic!() };
        assert!(!item.fields.iter().any(|f| f.title == "field5") && !item.sections.iter().any(|s| s.title == "section2"));
        assert!(edit(&mut v, query_change(&["username[delete]"])).is_err());
        let (_, done) = edit(&mut v, query_change(&["username="])).unwrap();
        let Done::Changed { item, .. } = done else { panic!() };
        assert_eq!(item.fields.iter().find(|f| f.id == "username").unwrap().value, "");
        // A dry run changes nothing.
        let (dry, done) = write(&mut v, &CliQuery::Edit { vault: None, item: id.clone(), change: query_change(&["username=x"]), dry_run: true, include_archive: false }).unwrap();
        assert!(matches!(done, Done::Nothing) && dry["fields"].as_array().unwrap().iter().any(|f| f["value"] == "x"));
        assert_eq!(v.data.entries.iter().find(|e| e.item.id == id).unwrap().item.fields.iter().find(|f| f.id == "username").unwrap().value, "");
    }

    /// `op item delete`: gone (or to the Archive); `op item move`: in the
    /// other vault; `--include-archive` and `op item unarchive`.
    #[test]
    fn op_deletes_archives_and_moves() {
        let (mut v, _dir) = fixture();
        let ids: Vec<String> = v.data.entries.iter().filter(|e| e.state == ItemState::Active).map(|e| e.item.id.clone()).take(3).collect();
        let (_, done) = write(&mut v, &CliQuery::Delete { vault: None, item: ids[0].clone(), archive: false, include_archive: false }).unwrap();
        assert!(matches!(done, Done::Deleted { .. }) && !v.data.entries.iter().any(|e| e.item.id == ids[0]));
        let (_, done) = write(&mut v, &CliQuery::Delete { vault: None, item: ids[1].clone(), archive: true, include_archive: false }).unwrap();
        assert!(matches!(done, Done::Archived { .. }) && v.data.entries.iter().find(|e| e.item.id == ids[1]).unwrap().state == ItemState::Archived);
        let e = v.data.entries.iter().find(|e| e.item.id == ids[2]).unwrap().clone();
        let other = v.data.vaults.iter().find(|x| x.id != e.item.vault_id).unwrap().clone();
        let (moved, _) = write(&mut v, &CliQuery::Move { vault: None, item: ids[2].clone(), to: other.title.clone(), include_archive: false }).unwrap();
        assert_eq!(moved["vault"]["name"], other.title.as_str());
        assert!(write(&mut v, &CliQuery::Move { vault: None, item: moved["id"].as_str().unwrap().to_owned(), to: other.title.clone(), include_archive: false }).is_err());

        // Archived item (ids[1]): hidden without --include-archive, visible & editable & unarchivable with it.
        let archived_id = ids[1].clone();
        assert!(matches!(cli::answer(&v.data, &CliQuery::Item { vault: None, item: archived_id.clone(), include_archive: false }), olo_keychain::Response::Error { .. }));
        let olo_keychain::Response::Cli { ref json } = cli::answer(&v.data, &CliQuery::Item { vault: None, item: archived_id.clone(), include_archive: true }) else {
            panic!("archived item should be returned with include_archive");
        };
        assert_eq!(json["state"], "ARCHIVED");
        let olo_keychain::Response::Cli { json: ref list_no } = cli::answer(&v.data, &CliQuery::Items { vault: None, include_archive: false }) else { panic!() };
        let olo_keychain::Response::Cli { json: ref list_yes } = cli::answer(&v.data, &CliQuery::Items { vault: None, include_archive: true }) else { panic!() };
        assert_eq!(list_yes.as_array().unwrap().len(), list_no.as_array().unwrap().len() + 1);
        assert!(
            write(
                &mut v,
                &CliQuery::Edit { vault: None, item: archived_id.clone(), change: ItemChange { title: Some("Archived Renamed".into()), ..Default::default() }, dry_run: false, include_archive: false }
            )
            .is_err()
        );
        let (edited, Done::Changed { state, .. }) = write(
            &mut v,
            &CliQuery::Edit { vault: None, item: archived_id.clone(), change: ItemChange { title: Some("Archived Renamed".into()), ..Default::default() }, dry_run: false, include_archive: true },
        )
        .unwrap() else {
            panic!("not changed");
        };
        assert_eq!((edited["title"].as_str(), edited["state"].as_str(), state), (Some("Archived Renamed"), Some("ARCHIVED"), ItemState::Archived));
        // Unarchive restores it to Active.
        let (restored, Done::Unarchived { item: restored_item, .. }) = write(&mut v, &CliQuery::Unarchive { vault: None, item: archived_id.clone() }).unwrap() else {
            panic!("not unarchived");
        };
        assert_eq!(restored["title"].as_str(), Some("Archived Renamed"));
        assert!(restored.get("state").is_none());
        assert_eq!(v.data.entries.iter().find(|e| e.item.id == restored_item.id).unwrap().state, ItemState::Active);
        // Archive again, then move with --include-archive -> unarchives into destination vault.
        v.archive("", &restored_item.id).unwrap();
        let (moved_arch, _) = write(&mut v, &CliQuery::Move { vault: None, item: restored_item.id.clone(), to: other.title.clone(), include_archive: true }).unwrap();
        assert_eq!(moved_arch["vault"]["name"], other.title.as_str());
        assert!(moved_arch.get("state").is_none());
        // Archive again, then permanently delete with --include-archive.
        let moved_id = moved_arch["id"].as_str().unwrap().to_owned();
        v.archive("", &moved_id).unwrap();
        assert!(write(&mut v, &CliQuery::Delete { vault: None, item: moved_id.clone(), archive: false, include_archive: false }).is_err());
        let (_, done) = write(&mut v, &CliQuery::Delete { vault: None, item: moved_id.clone(), archive: false, include_archive: true }).unwrap();
        assert!(matches!(done, Done::Deleted { .. }) && !v.data.entries.iter().any(|e| e.item.id == moved_id));
    }

    /// Categories by any of their names; templates as 1Password's.
    #[test]
    fn categories_and_templates() {
        for (name, c) in [
            ("login", ItemCategory::Login),
            ("Secure Note", ItemCategory::SecureNote),
            ("socialsecuritynumber", ItemCategory::SocialSecurityNumber),
            ("API_CREDENTIAL", ItemCategory::ApiCredentials),
            ("SSH Key", ItemCategory::SshKey),
        ] {
            assert_eq!(category_named(name).unwrap(), c, "{name}");
        }
        assert!(category_named("spaceship").is_err());
        let t = template(ItemCategory::Login);
        assert_eq!(t["category"], "LOGIN");
        let ids: Vec<&str> = t["fields"].as_array().unwrap().iter().map(|f| f["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["username", "password", "notesPlain"]);
        assert_eq!(templates().as_array().unwrap().len(), TEMPLATES.len());
        assert_eq!(generate("digits,6").unwrap().len(), 6);
        assert!(generate("letters,99").is_err() && generate("symbols").is_err());
        assert_eq!(generate("").unwrap().chars().count(), 32);
    }
}
