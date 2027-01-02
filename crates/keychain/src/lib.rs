//! Passwords is Olo's keychain: while it runs it answers other Olo
//! programs (Chrome's extension host, the palette) on a Unix socket in
//! `$XDG_RUNTIME_DIR`. Each connection carries one JSON request and one
//! reply. An approved native sign-in uses a bounded binary reply. Other
//! replies are JSON. The service checks each caller before answering.
//!
//! Passwords decides what may be said: logins for a site only while it is
//! unlocked; a fill or save while locked brings it forward and waits for
//! the unlock (so those calls can take minutes).
//!
//! `op` (`olo-op`, apps/op) asks with [`Request::Cli`]: Passwords
//! answers in the shapes 1Password's own `op` prints as JSON, after the
//! person allows that terminal session.
//!
//! Passkeys work the same way: Chrome's extension asks for a page's
//! passkeys, and Passwords makes and keeps the keys and signs with them
//! once the person agrees, so private keys never leave it. Byte strings
//! are unpadded base64url, as in WebAuthn's JSON forms.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub mod app_login;
pub mod app_ssh;
pub mod carrier;
pub mod rex;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Vault {
        query: rex::Query,
    },
    #[serde(deserialize_with = "app_login::request")]
    AppLogin {
        query: app_login::Query,
    },
    #[serde(deserialize_with = "app_ssh::request")]
    AppSsh {
        query: app_ssh::Query,
    },
    /// The saved logins for the page at `url`.
    Logins { url: String },
    /// One login's username and password, to fill into the page at `url`.
    Fill { url: String, vault: String, id: String },
    /// The credit cards there are, to fill a card form on the page at
    /// `url` with: what may be said of each (never its number or code).
    /// Doesn't wait: `Locked` while locked.
    Cards { url: String },
    /// Card `vault`/`id`'s number, name, expiry and security code, to
    /// fill into the page at `url`: the person chose it in Chrome's
    /// context menu (a card isn't kept for a site, so any page can be
    /// given one, but only that way).
    FillCard { url: String, vault: String, id: String },
    /// Login `vault`/`id`'s one-time code as it is now (an authenticator's:
    /// the login has its secret), for a field on the page at `url` that
    /// waits for one: only for a site the login is for, and nothing else
    /// of it. Answered `Code`; an error if it has none. Doesn't wait:
    /// `Locked` while locked.
    Code { url: String, vault: String, id: String },
    /// Whether a login just used on `url` is already saved.
    Check { url: String, username: String, password: String },
    /// Save a login used on `url`: replacing `replace`'s password, or new.
    Save { url: String, title: String, username: String, password: String, replace: Option<(String, String)> },
    /// Bring Passwords forward and answer once it is unlocked.
    Unlock,
    /// The passkeys for relying party `rp_id` the page at `url` may use
    /// (only those in `allow`, if it isn't empty). Doesn't wait: `Locked`
    /// while locked.
    Passkeys { url: String, rp_id: String, allow: Vec<String> },
    /// Make a passkey for `rp_id`, once the person agrees; one whose id is
    /// in `exclude` already there means they have one.
    PasskeyCreate { url: String, rp_id: String, rp_name: String, user_id: String, user_name: String, display_name: String, exclude: Vec<String> },
    /// Sign in to `rp_id` with a passkey (one in `allow`, if it isn't
    /// empty): the person picks which and agrees, unless `chosen` (an
    /// item) was picked already, in Chrome's context menu.
    /// `client_data_hash` is the SHA-256 of the page's client data.
    PasskeySign { url: String, rp_id: String, allow: Vec<String>, chosen: Option<(String, String)>, client_data_hash: String },
    /// A picture of the page at `url` (a PNG or JPEG file, base64) that
    /// may show a QR code for setting up one-time codes (an `otpauth://`
    /// URI, as sites show to be scanned with a phone): read by Passwords
    /// and, once the person agrees, kept in the login for the site (added,
    /// or in place of the one it has); with no login for the site, a new
    /// one, titled `title` or as the code says. Answered `Saved`; `Known`
    /// if the login has that very code; `NoCode` if the picture shows
    /// none; `Declined`. Doesn't wait: `Locked` while locked.
    OtpScan { url: String, title: String, image: String },
    /// Items whose title, website or tags hold every word of `query`
    /// (the command palette). Only while unlocked; doesn't wait.
    Search { query: String },
    /// Keep an Olo program's own secret (DiskBackup's key) as a Password
    /// item titled `title`, with `note` saying what it is; one with that
    /// title and secret already there is left as it is. Answered once
    /// unlocked: `Saved`.
    KeepSecret { title: String, secret: String, note: String },
    /// The secrets of the Password items titled `title` (an Olo program's
    /// own, kept by `KeepSecret`), once unlocked: `Secrets`.
    Secrets { title: String },
    /// The secret an `op://` reference names (`op://vault/item/[section/]field`),
    /// for an Olo program the person gave the reference to (Weather's API
    /// key, kept in Passwords already): once unlocked and the person
    /// allows that program that secret, asked once while Passwords runs
    /// (as `op` is per terminal session). `purpose` says what it's for, in
    /// the question. Answered `Secrets` with its value.
    Reference {
        reference: String,
        purpose: String,
        /// The OTalk app that asks. They all run one program, so its file
        /// can't say which. Passwords goes by [`Incoming::app`], the
        /// checked copy.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app: Option<app_login::Owner>,
    },
    /// Like Secrets, but replies Locked without asking for an unlock.
    BackgroundSecrets { title: String },
    /// Like Reference, but returns Locked or Declined instead of opening a window.
    BackgroundReference { reference: String },
    /// Bring Passwords forward showing item `id` (once unlocked).
    Show { vault: String, id: String },
    /// From `op`: answered once unlocked and the asking terminal session
    /// is allowed.
    Cli { query: CliQuery },
    /// From Passwords' SSH agent, for a program asking it (ssh, git): the
    /// SSH keys there are, once unlocked.
    SshKeys,
    /// From Passwords' SSH agent: sign `data` (base64) with the key whose
    /// public key is `key` (base64, SSH's encoding), with `flags` as ssh
    /// gives them (2 and 4: RSA with SHA-256 or SHA-512); once unlocked and
    /// the asking program's terminal session is allowed.
    SshSign { key: String, data: String, flags: u32 },
    /// Rex or Armada requests the public keys and item titles for a host.
    /// Rex is the standalone client or the shipped OTalk app.
    /// Passwords checks the same host permission as [`Request::SshSignFor`]
    /// and asks for approval on the first request if needed.
    SshKeysFor { origin: SshOrigin },
    /// Rex or Armada requests a signature for a host. Passwords asks by
    /// name and address once unlocked, unless the host already has
    /// permission or automatic approval covers this request.
    SshSignFor { origin: SshOrigin, key: String, data: String, flags: u32 },
    /// What's shared with agent screens (Agent Screens' Passwords tab and
    /// Shared with Every Screen), with every item it could share: once
    /// unlocked. Never answered to a program on an agent screen.
    Shares,
    /// Share these with every screen (`everywhere`), or set what screen
    /// `screen` has besides (or without) those. Never from a program on
    /// an agent screen.
    SetShares { everywhere: Option<Vec<String>>, screen: Option<(String, ScreenShares)> },
}

/// What one agent screen has besides what every screen has (`add`), and
/// what it goes without of that (`remove`): item ids.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShares {
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

impl ScreenShares {
    /// Nothing besides or without: the screen has what every screen has.
    pub fn is_empty(&self) -> bool {
        self.add.is_empty() && self.remove.is_empty()
    }
}

/// An item that can be shared, as `Shares` lists it (no secrets).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Shareable {
    pub vault: String,
    /// Its vault's name.
    pub vault_title: String,
    pub id: String,
    pub title: String,
    /// Its website's host, or its username.
    pub subtitle: String,
    /// Its kind ("Login", "Secure Note").
    pub kind: String,
}

/// Where what's shared with agent screens is kept: a copy of the items
/// in Passwords' own format, sealed with a key kept beside it, so a
/// screen's Passwords opens it on its own (whether or not the person's
/// is open or unlocked). `None` is what every screen has; a screen given
/// more or less has a copy of its own.
pub mod shared {
    use std::path::PathBuf;

    /// The folder agent screens keep their things in.
    pub fn screens_dir() -> PathBuf {
        olo_xdg::screens_state_dir()
    }

    /// The copy for `screen` (None: every screen's).
    pub fn copy_path(screen: Option<&str>) -> PathBuf {
        copy_path_in(&screens_dir(), screen)
    }

    /// The copy for `screen` with the screens' things in `dir`.
    pub fn copy_path_in(dir: &std::path::Path, screen: Option<&str>) -> PathBuf {
        match screen {
            Some(name) => dir.join(name).join("passwords.vault"),
            None => dir.join("passwords.vault"),
        }
    }

    /// The key that opens a copy.
    pub fn key_path(copy: &std::path::Path) -> PathBuf {
        copy.with_extension("key")
    }

    /// The agent screen this process is on, if it is on one (its
    /// session sets `OLO_SCREEN`).
    pub fn this_screen() -> Option<String> {
        std::env::var("OLO_SCREEN").ok().filter(|s| !s.is_empty())
    }

    /// Writes in screen `screen`'s history (what Agent Screens shows of
    /// it, `olo-screen history`) something done there that wasn't an
    /// action of `olo-screen`'s: a passkey used without asking. One line
    /// of its `actions.jsonl`, as olo-screen writes its own (when, a kind,
    /// its arguments). The append runs in the background.
    pub fn log(screen: &str, kind: &str, args: &[String]) {
        let _ = log_queued(screen, kind, args);
    }

    /// Queue a history row and return a receipt for callers that need
    /// to know when the append finishes.
    pub fn log_queued(screen: &str, kind: &str, args: &[String]) -> std::io::Result<olo_screen_codec::history_files::ActionReceipt> {
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        let line = serde_json::json!({"at": at, "ms": 0, "kind": kind, "args": args});
        olo_screen_codec::history_files::queue_action(screens_dir(), screen.to_owned(), line.to_string())
    }

    /// Whether process `pid` runs on an agent screen.
    pub fn on_a_screen(pid: i32) -> bool {
        std::fs::read(format!("/proc/{pid}/environ")).map_or(true, |env| env.split(|b| *b == 0).any(|kv| kv.starts_with(b"OLO_SCREEN=") && kv.len() > b"OLO_SCREEN=".len()))
    }
}

/// What `op` asks. Items and vaults are named by ID or by name (any case).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CliQuery {
    /// The accounts, as `op account list --format json` prints them. No
    /// permission needed.
    Accounts,
    /// Ask the person now (`op signin`), if this session isn't allowed.
    Signin,
    Vaults,
    Items {
        vault: Option<String>,
        #[serde(default)]
        include_archive: bool,
    },
    /// One item with its fields' values.
    Item {
        vault: Option<String>,
        item: String,
        #[serde(default)]
        include_archive: bool,
    },
    /// `op://` references' values, in order.
    Resolve {
        references: Vec<String>,
        /// A local lookup can leave missing references for the connected
        /// desktop. Only a miss gives JSON null. A local attachment gives
        /// `{"attachment":true}` so `op read` can ask FileGet for its bytes.
        /// Older callers expect strings or a single error for the batch.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        local_first: bool,
    },
    /// `op item create`: an item made in `vault` (else where new items
    /// go), or what it would be (`dry_run`), answered as `Item` is. Olo's
    /// `op` reads the template and parses the assignments; Passwords does
    /// the rest (the category's fields, a password made, the vault).
    Create {
        vault: Option<String>,
        change: ItemChange,
        dry_run: bool,
    },
    /// `op item edit`: item `item` changed as `change` says (or what it
    /// would be: `dry_run`), answered as `Item` is.
    Edit {
        vault: Option<String>,
        item: String,
        change: ItemChange,
        dry_run: bool,
        #[serde(default)]
        include_archive: bool,
    },
    /// `op item delete` and `op document delete`: deleted (Edit ▸ Undo
    /// makes it again while Passwords is open), or to the Archive.
    Delete {
        vault: Option<String>,
        item: String,
        archive: bool,
        #[serde(default)]
        include_archive: bool,
    },
    /// `op item unarchive`: restores an archived item to Active.
    Unarchive {
        vault: Option<String>,
        item: String,
    },
    /// `op item move`: to vault `to` (in 1Password a new item there, the
    /// old one deleted: its ID changes), answered as `Item` is.
    Move {
        vault: Option<String>,
        item: String,
        to: String,
        #[serde(default)]
        include_archive: bool,
    },
    /// `op item template get CATEGORY`, or (none) `op item template list`.
    Template {
        category: Option<String>,
    },
    /// `op document get`: the file of a Document item, base64.
    DocumentGet {
        vault: Option<String>,
        item: String,
        include_archive: bool,
    },
    /// `op document list`.
    Documents {
        vault: Option<String>,
        include_archive: bool,
    },
    /// `op read` of an `op://` reference that names an attachment (or a
    /// Document item's file) rather than a field: its content, base64, or
    /// `pending`, why it isn't here yet (one its item lists and no sync has
    /// brought).
    FileGet {
        reference: String,
    },
}

impl CliQuery {
    /// Whether it changes anything (asked about on its own, each time
    /// or for its session: never taken from a session allowed to read).
    pub fn writes(&self) -> bool {
        matches!(self, CliQuery::Create { dry_run: false, .. } | CliQuery::Edit { dry_run: false, .. } | CliQuery::Delete { .. } | CliQuery::Unarchive { .. } | CliQuery::Move { .. })
    }
}

/// What `op item create` and `op item edit` ask for, as 1Password's own
/// `op` takes it (its flags, assignment statements and template).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ItemChange {
    /// 1Password's item JSON (`--template FILE`, or on standard input),
    /// as `op item get --format json` prints an item or `op item template
    /// get` a template: assignments are made over it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<serde_json::Value>,
    /// `--category` (a new item's; any case, spaces or none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `--url`: the website it suggests and fills for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// `--tags`: these and no others (empty: none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// `--favorite`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    /// `--generate-password[=recipe]`: its recipe ("" for 32 letters,
    /// digits and symbols).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generate_password: Option<String>,
    /// `--ssh-generate-key[=kind]` (`ed25519`, `rsa`, `rsa2048`…).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_generate_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<Assignment>,
}

/// An assignment statement, `[section.]field[[type]]=value`: a field set,
/// made, given another type, or (`[delete]`) taken away.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    pub field: String,
    /// Its type as written (`text`, `password`, `monthYear`, `delete`…).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// None where no `=` was written (a type changed alone; `[delete]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

impl Assignment {
    /// As 1Password's `op` reads one: a backslash escapes a period, an
    /// equals sign or a backslash in the section's and field's names
    /// (never in the value); the first period not escaped ends the
    /// section; the type is in brackets at the name's end.
    pub fn parse(text: &str) -> Result<Assignment, String> {
        // The value may be a password. Point to the mistake without
        // quoting any part of the assignment.
        let bad = |at: usize, why: &str| Err(format!("Invalid assignment at character {at} ({why}). Use [section.]field[[type]]=value."));
        // The name, read up to the first `=` not escaped; what's after
        // it is the value, as it is.
        let (mut name, mut value) = (Vec::<(char, bool)>::new(), None);
        let mut chars = text.char_indices();
        while let Some((at, c)) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some((_, e)) => name.push((e, true)),
                    None => return bad(text.chars().count(), "it ends with a backslash"),
                },
                '=' => {
                    value = Some(&text[at + 1..]);
                    break;
                }
                c => name.push((c, false)),
            }
        }
        // The type: `[…]` at the name's end, not escaped.
        let mut kind = None;
        if name.last() == Some(&(']', false))
            && let Some(open) = name.iter().rposition(|&p| p == ('[', false))
        {
            kind = Some(name[open + 1..name.len() - 1].iter().map(|(c, _)| *c).collect::<String>());
            name.truncate(open);
        }
        let (section, field) = match name.iter().position(|&p| p == ('.', false)) {
            Some(dot) => (Some(name[..dot].iter().map(|(c, _)| *c).collect::<String>()), name[dot + 1..].iter().map(|(c, _)| *c).collect::<String>()),
            None => (None, name.iter().map(|(c, _)| *c).collect()),
        };
        // Count the backslashes too, as they appear in the input.
        let after_name = || 1 + name.len() + name.iter().filter(|(_, escaped)| *escaped).count();
        if field.is_empty() {
            return bad(after_name(), "no field named");
        }
        if section.as_deref() == Some("") {
            return bad(1, "no section before the period");
        }
        if kind.as_deref() == Some("") {
            return bad(after_name() + 1, "no type in the brackets");
        }
        Ok(Assignment { section, field, kind, value: value.map(str::to_owned) })
    }
}

impl Request {
    /// How long a reply can take.
    pub fn timeout(&self) -> Duration {
        match self {
            Request::AppLogin { query: app_login::Query::Use { .. } } | Request::Vault { query: rex::Query::Link { .. } } | Request::AppSsh { query: app_ssh::Query::Authorize { .. } } => {
                Duration::from_secs(300)
            }
            Request::AppLogin { .. }
            | Request::Vault { .. }
            | Request::AppSsh { .. }
            | Request::Logins { .. }
            | Request::Code { .. }
            | Request::Cards { .. }
            | Request::Search { .. }
            | Request::Passkeys { .. }
            | Request::BackgroundSecrets { .. }
            | Request::BackgroundReference { .. } => Duration::from_secs(15),
            Request::Check { .. } => Duration::from_secs(60),
            // These wait for you to unlock Passwords.
            Request::Fill { .. }
            | Request::FillCard { .. }
            | Request::Save { .. }
            | Request::Unlock
            | Request::Show { .. }
            | Request::PasskeyCreate { .. }
            | Request::PasskeySign { .. }
            | Request::Cli { .. }
            | Request::SshKeys
            | Request::SshSign { .. }
            | Request::SshKeysFor { .. }
            | Request::SshSignFor { .. }
            | Request::Shares
            | Request::SetShares { .. }
            | Request::KeepSecret { .. }
            | Request::Secrets { .. }
            | Request::OtpScan { .. }
            | Request::Reference { .. } => Duration::from_secs(300),
        }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        match self {
            Request::Check { password, .. } | Request::Save { password, .. } | Request::KeepSecret { secret: password, .. } => password.zeroize(),
            Request::AppSsh { query: app_ssh::Query::Sign { key, data, .. } } => {
                key.zeroize();
                data.zeroize();
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Login {
    pub vault: String,
    pub id: String,
    pub title: String,
    pub username: String,
    /// It has a one-time code (TOTP) to offer.
    #[serde(default)]
    pub otp: bool,
}

/// A credit card, as a page's menu shows it: its title, the name on it,
/// its brand, its number's last four digits and its expiry ("08/2029").
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Card {
    pub vault: String,
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub cardholder: String,
    #[serde(default)]
    pub brand: String,
    #[serde(default)]
    pub last4: String,
    #[serde(default)]
    pub expiry: String,
}

/// An item `Search` found.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Found {
    pub vault: String,
    pub id: String,
    pub title: String,
    /// Its website's host, or its kind ("Secure Note").
    pub subtitle: String,
}

/// A passkey kept in Passwords (one per login item).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Passkey {
    pub vault: String,
    pub id: String,
    pub title: String,
    pub user_name: String,
    pub credential_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Vault {
        reply: rex::Reply,
    },
    #[serde(deserialize_with = "app_login::response")]
    AppLogin {
        reply: app_login::Reply,
    },
    #[serde(deserialize_with = "app_ssh::response")]
    AppSsh {
        reply: app_ssh::Reply,
    },
    Logins {
        logins: Vec<Login>,
    },
    Credentials {
        username: String,
        password: String,
        otp: Option<String>,
    },
    /// For `Code`: the one-time code now, and the seconds it has left.
    Code {
        code: String,
        seconds: u64,
    },
    /// For `Cards`.
    Cards {
        cards: Vec<Card>,
    },
    /// For `FillCard`: the card's number (digits only), the name on it,
    /// its expiry (month "08", year "2029") and security code, and its
    /// brand ("Visa"), as far as it has them.
    CardDetails {
        number: String,
        cardholder: String,
        expiry_month: String,
        expiry_year: String,
        code: String,
        brand: String,
    },
    /// For `Check`.
    Known,
    New,
    Changed {
        vault: String,
        id: String,
        title: String,
    },
    Saved {
        title: String,
        updated: bool,
    },
    Unlocked,
    /// For `OtpScan`: the picture shows no one-time code's QR code.
    NoCode,
    /// Passwords is locked (for `Logins` and `Check`, which don't wait).
    Locked,
    /// Passwords has no 1Password account set up yet.
    NotSetUp,
    /// For `Search`.
    Items {
        items: Vec<Found>,
    },
    /// For `Secrets`.
    Secrets {
        values: Vec<String>,
    },
    /// For `Show`.
    Shown,
    Passkeys {
        passkeys: Vec<Passkey>,
    },
    /// A new passkey: `public_key` is its SubjectPublicKeyInfo (DER).
    PasskeyCreated {
        title: String,
        credential_id: String,
        attestation_object: String,
        authenticator_data: String,
        public_key: String,
    },
    /// One of `exclude` is already saved.
    PasskeyExists,
    Assertion {
        credential_id: String,
        authenticator_data: String,
        signature: String,
        user_handle: String,
    },
    /// For `PasskeySign`: there's none for the site.
    NoPasskey,
    /// The person said no (to a passkey made or used).
    Declined,
    /// The person chose a passkey on another device (a phone, by its QR
    /// code, or a security key): the browser's own way.
    OtherDevice,
    Error {
        message: String,
    },
    /// For `Cli`: JSON as 1Password's `op` prints it.
    Cli {
        json: serde_json::Value,
    },
    /// For `Shares`: every item that could be shared, what every screen
    /// has, and what each screen has besides or without.
    Shares {
        items: Vec<Shareable>,
        everywhere: Vec<String>,
        screens: std::collections::BTreeMap<String, ScreenShares>,
    },
    /// For `SetShares`: kept, and the screens' copies written.
    Shared,
    /// For `SshKeys`.
    SshKeys {
        keys: Vec<SshKey>,
    },
    /// For `SshSign`: the signature, base64 of SSH's encoding.
    SshSignature {
        signature: String,
    },
}

/// Who, on another machine, asks for the SSH agent through an Olo
/// program that carries its request here (Rex, for a host's terminals):
/// the host as it is called here and its address ("you@build.example").
/// It is said in Passwords' question. The person's leave is kept by the
/// address and the key.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct SshOrigin {
    pub host: String,
    pub address: String,
    /// The terminal there that asks, where the carrier knows it (an Olo Agent Armada
    /// terminal's name): said in the question, never part of what is allowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// What tells the host from the next machine at its address: the public
    /// key that it proved on this connection, as OpenSSH writes it and with
    /// no comment, or "unix:" and the socket's path for Armada's daemon on
    /// this computer. Without one, an answer covers one request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// An SSH key Passwords has: its public key (base64 of SSH's encoding) and
/// what it's called (the item's title).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SshKey {
    pub key: String,
    pub comment: String,
}

impl Drop for Response {
    fn drop(&mut self) {
        match self {
            Response::Credentials { password, otp, .. } => {
                password.zeroize();
                if let Some(otp) = otp {
                    otp.zeroize();
                }
            }
            Response::CardDetails { number, code, .. } => {
                number.zeroize();
                code.zeroize();
            }
            Response::Code { code, .. } => code.zeroize(),
            Response::Secrets { values } => values.iter_mut().for_each(|v| v.zeroize()),
            _ => {}
        }
    }
}

#[derive(Debug)]
pub enum CallError {
    /// Passwords isn't running.
    NotRunning,
    Io(std::io::Error),
    Protocol(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::NotRunning => f.write_str("Passwords isn’t running"),
            CallError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => f.write_str("Passwords didn’t answer in time"),
            CallError::Io(e) => write!(f, "Couldn’t talk to Passwords: {e}"),
            CallError::Protocol(e) => write!(f, "Passwords answered oddly: {e}"),
        }
    }
}

impl std::error::Error for CallError {}

/// The service's socket for this Wayland display.
pub fn socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("OLO_KEYCHAIN_SOCKET") {
        return PathBuf::from(p);
    }
    let rt = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
    // (By its name, if given as its socket's full path.)
    let display = display.rsplit('/').next().unwrap_or_default();
    rt.join(format!("olo-keychain-{display}.sock"))
}

/// Passwords replaces this file once per unlock on this display. It is
/// only a wakeup. The service still checks every request.
pub fn unlock_path() -> PathBuf {
    socket_path().with_extension("unlock")
}

pub fn unlock_generation() -> u64 {
    std::fs::read_to_string(unlock_path()).ok().and_then(|s| s.parse().ok()).unwrap_or_default()
}

/// Ask Passwords; blocks (call it from a worker thread).
pub fn call(request: &Request) -> Result<Response, CallError> {
    let stream = connect(request)?;
    write_request(&stream, request)?;
    finish(stream)
}

/// Check the peer before writing anything from the request.
fn connect(request: &Request) -> Result<UnixStream, CallError> {
    if matches!(request, Request::AppLogin { .. }) {
        return Err(CallError::Protocol("Use the native app sign-in client.".into()));
    }
    open(request)
}

fn open(request: &Request) -> Result<UnixStream, CallError> {
    if let Request::AppSsh { query } = request {
        if !query.valid() {
            return Err(CallError::Protocol("invalid app SSH request".into()));
        }
        if std::env::var_os("OLO_SCREEN").is_some_and(|s| !s.is_empty()) {
            return Err(CallError::NotRunning);
        }
    }
    let s = UnixStream::connect(socket_path()).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => CallError::NotRunning,
        _ => CallError::Io(e),
    })?;
    if matches!(request, Request::Vault { .. } | Request::AppSsh { .. } | Request::AppLogin { .. }) {
        let peer = trusted(&s).map_err(|_| CallError::NotRunning)?;
        if !rex::sibling(peer.2.as_deref(), &["olo-passwords"]) || matches!(request, Request::AppSsh { .. } | Request::AppLogin { .. }) && shared::on_a_screen(peer.1) {
            return Err(CallError::NotRunning);
        }
    }
    s.set_read_timeout(Some(request.timeout())).map_err(CallError::Io)?;
    s.set_write_timeout(Some(Duration::from_secs(5))).map_err(CallError::Io)?;
    Ok(s)
}

fn write_request(mut s: &UnixStream, request: &Request) -> Result<(), CallError> {
    let mut line = serde_json::to_string(request).map_err(|e| CallError::Protocol(e.to_string()))?;
    line.push('\n');
    let written = s.write_all(line.as_bytes());
    line.zeroize();
    written.map_err(CallError::Io)
}

/// The reply to the request sent on `s`.
fn finish(s: UnixStream) -> Result<Response, CallError> {
    let mut reply = String::new();
    let read = BufReader::new(&s).read_line(&mut reply);
    let result = match read {
        Ok(0) => Err(CallError::Protocol("no reply".into())),
        Ok(_) => serde_json::from_str(&reply).map_err(|e| CallError::Protocol(e.to_string())),
        Err(e) => Err(CallError::Io(e)),
    };
    reply.zeroize();
    result
}

/// A secret from Passwords by its reference (`op://vault/item/field`),
/// for the program asking: how an app takes a key or a login kept in
/// Passwords (Weather's provider key). The first time, Passwords asks the
/// person whether this program may have it, `purpose` saying what for
/// ("for Tomorrow.io’s forecasts"): Approve Always (kept, across
/// restarts and upgrades, until taken back in Passwords' File ▸ Apps
/// Allowed…), Approve Once, or Deny. Blocks while it asks (and while
/// Passwords is unlocked for it): call it from a worker thread.
pub fn read_reference(reference: &str, purpose: &str) -> Result<zeroize::Zeroizing<String>, ReferenceError> {
    match call(&Request::Reference { reference: reference.to_owned(), purpose: purpose.to_owned(), app: None }) {
        Ok(Response::Secrets { ref values }) => match values.iter().find(|v| !v.trim().is_empty()) {
            Some(v) => Ok(zeroize::Zeroizing::new(v.trim().to_owned())),
            None => Err(ReferenceError::Empty),
        },
        Ok(Response::Error { ref message }) => Err(ReferenceError::Refused(message.clone())),
        Ok(Response::Locked) => Err(ReferenceError::Locked),
        Ok(Response::NotSetUp) => Err(ReferenceError::NotSetUp),
        Ok(_) => Err(ReferenceError::Refused("it answered something else".into())),
        Err(e) => Err(ReferenceError::Unreachable(e)),
    }
}

/// Why [`read_reference`] gave no secret; its `Display` is for the person.
#[derive(Debug)]
pub enum ReferenceError {
    /// The secret there is empty.
    Empty,
    /// Passwords said no (the person denied it, or the item isn't there).
    Refused(String),
    Locked,
    NotSetUp,
    Unreachable(CallError),
}

impl std::fmt::Display for ReferenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReferenceError::Empty => f.write_str("That secret is empty in Passwords."),
            ReferenceError::Refused(m) => write!(f, "Passwords: {m}"),
            ReferenceError::Locked => f.write_str("Passwords is locked."),
            ReferenceError::NotSetUp => f.write_str("Passwords isn’t set up yet: open it to set it up, then try again."),
            ReferenceError::Unreachable(e) => write!(f, "Passwords can’t be reached ({e}). Is it running?"),
        }
    }
}

/// As [`call`], handing `keep` the connection first, so another thread
/// can end it (`shutdown`) to give up waiting: the asker went away.
/// Passwords sees that as [`Incoming::gone`].
pub fn call_keeping(request: &Request, keep: impl FnOnce(UnixStream)) -> Result<Response, CallError> {
    let stream = connect(request)?;
    if matches!(request, Request::AppSsh { .. }) {
        // Rex can retire the connection while Passwords is opening. Give it
        // a chance to cancel before the first byte of the request goes out.
        keep(stream.try_clone().map_err(CallError::Io)?);
        write_request(&stream, request)?;
    } else {
        write_request(&stream, request)?;
        if let Ok(clone) = stream.try_clone() {
            keep(clone);
        }
    }
    finish(stream)
}

/// A request waiting for its answer; answer it once, from any thread.
pub struct Incoming {
    pub request: Request,
    /// The asking program’s file name. The development OTalk binary is `otalk`.
    pub from: String,
    /// Its process.
    pub pid: i32,
    /// Its file, as it was when it connected: read of the process that connected, never
    /// of another given its number since (None: a request of Passwords' own, or the kernel
    /// couldn't pin its process, `SO_PEERPIDFD`, so its file can't be known to be its).
    pub exe: Option<PathBuf>,
    /// The asker is the shipped OTalk Rex app ([`carrier::shipped`]). The
    /// service and Passwords' SSH agent set this. No request can.
    pub shipped_rex: bool,
    /// The host behind an `op` that Rex started ([`carrier::host_op`]).
    pub host_op: Option<carrier::HostOp>,
    /// The OTalk app that asks for a [`Request::Reference`]. The service
    /// sets this once it knows that OTalk's own program sent the request.
    pub app: Option<app_login::Owner>,
    stream: Arc<UnixStream>,
    forwarded: Option<Arc<UnixStream>>,
}

impl Incoming {
    /// Check the same peer before the picker opens and after any wait for
    /// a decision. Keep procfs and peer checks on the socket or store worker.
    pub fn vault_peer(&self) -> bool {
        self.otalk_peer()
    }

    /// Recheck the live OTalk connection before answering a forwarding request.
    pub fn app_ssh_peer(&self) -> bool {
        matches!(self.request, Request::AppSsh { .. }) && self.otalk_peer()
    }

    /// Recheck the native caller on the worker before presenting a login or using its grant.
    pub fn app_login_peer(&self) -> bool {
        matches!(&self.request, Request::AppLogin { query } if query.valid()) && self.otalk_peer()
    }

    fn otalk_peer(&self) -> bool {
        if self.forwarded.is_some() || self.exe.is_none() || self.gone() || std::env::var_os("OLO_SCREEN").is_some_and(|s| !s.is_empty()) {
            return false;
        }
        let Ok((_, pid, exe)) = trusted(&self.stream) else { return false };
        pid == self.pid && exe == self.exe && rex::sibling(exe.as_deref(), &["otalk", "olo-otalk"]) && !shared::on_a_screen(pid)
    }

    /// The app that a request for a reference names, if OTalk sent it.
    fn asking_app(&self) -> Option<app_login::Owner> {
        let Request::Reference { app: Some(app), .. } = &self.request else { return None };
        (app.valid() && self.otalk_peer()).then(|| app.clone())
    }

    /// A local request on behalf of a socket client. The client's
    /// lifetime extends through the last write to that socket.
    pub fn forwarded(mut self, caller: Arc<UnixStream>) -> Self {
        self.forwarded = Some(caller);
        self
    }

    /// Lets the server shut down a pending reply without keeping the
    /// connection open after the request ends.
    pub fn caller(&self) -> Weak<UnixStream> {
        Arc::downgrade(self.forwarded.as_ref().unwrap_or(&self.stream))
    }

    /// Whether the asker has hung up (given up waiting).
    pub fn gone(&self) -> bool {
        use std::os::fd::AsRawFd;
        let mut fd = libc::pollfd { fd: self.forwarded.as_ref().unwrap_or(&self.stream).as_raw_fd(), events: libc::POLLRDHUP, revents: 0 };
        // SAFETY: one valid pollfd, not waiting.
        let n = unsafe { libc::poll(&mut fd, 1, 0) };
        n > 0 && fd.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
    }

    /// A request made in this process for another program (Passwords'
    /// SSH agent, for ssh at `pid`): answered on the stream given back, a
    /// line of JSON as over the socket ([`read_reply`]).
    pub fn local(request: Request, from: String, pid: i32) -> std::io::Result<(Incoming, UnixStream)> {
        let (ours, theirs) = UnixStream::pair()?;
        Ok((Incoming { request, from, pid, exe: None, shipped_rex: false, host_op: None, app: None, stream: Arc::new(ours), forwarded: None }, theirs))
    }

    pub fn reply(self, response: Response) {
        if matches!(self.request, Request::AppLogin { .. }) || matches!(response, Response::AppLogin { .. }) {
            return app_login::deliver(self, response);
        }
        self.send(&response);
    }

    fn send(self, response: &Response) {
        let Ok(mut line) = serde_json::to_string(response) else { return };
        line.push('\n');
        let _ = (&*self.stream).write_all(line.as_bytes());
        line.zeroize();
    }
}

impl std::fmt::Debug for Incoming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Incoming")
    }
}

/// The answer to an [`Incoming::local`] request, read from its stream
/// (None if it was dropped unanswered).
pub fn read_reply(stream: &UnixStream) -> Option<Response> {
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    let r = serde_json::from_str(&line).ok();
    line.zeroize();
    r
}

fn request_listener(path: &std::path::Path) -> std::io::Result<UnixListener> {
    use rustix::net::{self, AddressFamily, SocketFlags, SocketType};

    // A client can write before accept. Ask for sender credentials before listening.
    let socket = net::socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None)?;
    net::sockopt::set_socket_passcred(&socket, true)?;
    net::bind(&socket, &net::SocketAddrUnix::new(path)?)?;
    net::listen(&socket, libc::SOMAXCONN)?;
    Ok(UnixListener::from(socket))
}

/// Check the connecting process on each read of the one JSON line.
/// Only that client can receive a JSON parse error in reply.
/// The flag says whether this read ended at the first newline.
fn read_request(stream: &UnixStream, pid: i32) -> std::io::Result<(serde_json::Result<Request>, bool)> {
    use rustix::{
        net::{self, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags},
        process::{Pid, getuid},
    };
    use std::{
        io::{ErrorKind, IoSliceMut},
        mem::MaybeUninit,
    };
    use zeroize::Zeroizing;

    let peer = Pid::from_raw(pid).ok_or(ErrorKind::PermissionDenied)?;
    let uid = getuid();
    net::sockopt::set_socket_passcred(stream, true)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = Zeroizing::new(vec![0u8; 8192]);
    let mut used: usize = 0;
    let (length, single_request) = loop {
        if used == line.len() {
            // Some requests carry a picture. Wipe the old allocation as we grow.
            let len = used.checked_mul(2).ok_or(ErrorKind::OutOfMemory)?;
            let mut next = Zeroizing::new(Vec::new());
            next.try_reserve_exact(len).map_err(|_| ErrorKind::OutOfMemory)?;
            next.extend_from_slice(&line);
            next.resize(len, 0);
            line = next;
        }
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmCredentials(1))];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let msg = match net::recvmsg(stream, &mut [IoSliceMut::new(&mut line[used..])], &mut ancillary, RecvFlags::CMSG_CLOEXEC) {
            Err(rustix::io::Errno::INTR) => continue,
            other => other?,
        };
        if msg.flags.intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC) {
            return Err(ErrorKind::InvalidData.into());
        }
        if msg.bytes == 0 {
            // read_line also accepted a final line terminated by EOF.
            break (used, false);
        }
        let mut parts = ancillary.drain();
        if !matches!(parts.next(), Some(RecvAncillaryMessage::ScmCredentials(c)) if c.pid == peer && c.uid == uid) || parts.next().is_some() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let end = used + msg.bytes;
        if let Some(at) = line[used..end].iter().position(|&b| b == b'\n') {
            // The worker watching an SSH forwarding request for cancellation
            // cannot see any extra bytes we already read after the newline.
            break (used + at + 1, at + 1 == msg.bytes);
        }
        used = end;
    };
    let text = std::str::from_utf8(&line[..length]).map_err(|_| ErrorKind::InvalidData)?;
    Ok((serde_json::from_str(text), single_request))
}

/// Serve requests: each goes to `deliver` (from a thread) as an
/// [`Incoming`]. Fails if another Passwords already serves this display.
pub fn serve(deliver: impl Fn(Incoming) + Send + Sync + 'static) -> std::io::Result<()> {
    let path = socket_path();
    if UnixStream::connect(&path).is_ok() {
        return Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "already served"));
    }
    let _ = std::fs::remove_file(&path);
    let listener = request_listener(&path)?;
    let deliver = std::sync::Arc::new(deliver);
    std::thread::Builder::new().name("keychain".into()).spawn(move || {
        for stream in listener.incoming().flatten() {
            let deliver = deliver.clone();
            std::thread::spawn(move || {
                let (from, pid, exe) = match trusted(&stream) {
                    Ok(from) => from,
                    Err(e) => {
                        tracing::warn!("keychain: refused a caller: {e}");
                        let message = "Passwords answers only Olo’s own apps.".into();
                        Incoming { request: Request::Unlock, from: String::new(), pid: 0, exe: None, shipped_rex: false, host_op: None, app: None, stream: Arc::new(stream), forwarded: None }
                            .reply(Response::Error { message });
                        return;
                    }
                };
                let Ok((parsed, single_request)) = read_request(&stream, pid) else { return };
                let shipped_rex = carrier::shipped(exe.as_deref(), pid);
                match parsed {
                    Ok(request) if from == "otalk" && !shipped_rex && !matches!(request, Request::Vault { .. } | Request::AppSsh { .. } | Request::AppLogin { .. }) => (),
                    Ok(request) => {
                        let host_op = if matches!(request, Request::Cli { .. }) { carrier::host_op(exe.as_deref(), pid) } else { None };
                        let mut incoming = Incoming { request, from, pid, exe, shipped_rex, host_op, app: None, stream: Arc::new(stream), forwarded: None };
                        incoming.app = incoming.asking_app();
                        let allowed = match &incoming.request {
                            Request::Vault { .. } => incoming.vault_peer(),
                            Request::AppLogin { .. } => single_request && incoming.app_login_peer(),
                            Request::AppSsh { query } => single_request && incoming.app_ssh_peer() && query.valid(),
                            _ => true,
                        };
                        if !allowed {
                            return incoming.reply(Response::Declined);
                        }
                        deliver(incoming);
                    }
                    Err(e) => {
                        let message = if matches!(from.as_str(), "otalk" | "olo-otalk") { "Invalid request from OTalk.".into() } else { e.to_string() };
                        Incoming { request: Request::Unlock, from, pid, exe, shipped_rex, host_op: None, app: None, stream: Arc::new(stream), forwarded: None }.reply(Response::Error { message });
                    }
                }
            });
        }
    })?;
    Ok(())
}

/// The process at the other end of `stream`, as it connected (`SO_PEERPIDFD`), where the
/// kernel can say: a number another process may have been given since can't stand for it.
fn peer_pidfd(stream: &UnixStream) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    /// `SO_PEERPIDFD` (Linux 6.5).
    const SO_PEERPIDFD: libc::c_int = 77;
    let mut fd: libc::c_int = -1;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: an int and its length for getsockopt to write.
    let r = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, SO_PEERPIDFD, (&raw mut fd).cast(), &mut len) };
    // SAFETY: a descriptor the kernel just gave us.
    (r == 0 && fd >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// Our own user, running one of our programs: its file name, pid and file (None where the
/// kernel can't pin the process: what only a carrier of hosts may ask is then refused).
fn trusted(stream: &UnixStream) -> Result<(String, i32, Option<PathBuf>), String> {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len are valid for getsockopt to write.
    let r = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    if r != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: getuid can't fail.
    if cred.uid != unsafe { libc::getuid() } {
        return Err(format!("uid {}", cred.uid));
    }
    let pidfd = peer_pidfd(stream);
    let exe = std::fs::read_link(format!("/proc/{}/exe", cred.pid)).map_err(|e| e.to_string())?;
    // (The file read is the connecting process's: it still runs, so its number is still
    // its own. Ended, the number may be another's, whose file was read.)
    if let Some(pidfd) = &pidfd {
        // SAFETY: signal 0 (none sent) through a pidfd of ours.
        let alive = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, pidfd.as_raw_fd(), 0, std::ptr::null::<libc::siginfo_t>(), 0) } == 0;
        if !alive {
            return Err("it went away".into());
        }
    }
    // A program still running after an upgrade replaced its file.
    let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("").trim_end_matches(" (deleted)");
    // Or still running from before the rename (Tabula), until it
    // re-executes as the new program: known by its new name.
    let name = match name.strip_prefix("tabula-") {
        Some(rest) => format!("olo-{rest}"),
        None => name.to_owned(),
    };
    // A development build of the installed olo-otalk binary is called
    // otalk. The native vault, login and SSH forwarding requests accept
    // this name. Other requests accept it only from the shipped Rex app.
    if !name.starts_with("olo-") && !(name == "otalk" && pidfd.is_some() && rex::sibling(Some(&exe), &["otalk"])) {
        return Err(format!("{} isn’t an Olo program", exe.display()));
    }
    Ok((name, cred.pid, pidfd.is_some().then_some(exe)))
}

/// The host a login's website names, without `www.`.
pub fn host(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).or_else(|_| url::Url::parse(&format!("https://{url}"))).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    Some(host.strip_prefix("www.").map(str::to_string).unwrap_or(host))
}

/// Whether a login saved for `website` belongs on the page at `page`: the
/// same site, as 1Password matches (the same registrable domain, so a
/// login saved on mail.google.com fills accounts.google.com, but one on
/// alice.github.io never fills bob.github.io), or the same host where
/// there is no such domain (localhost, addresses); and never an https
/// login into a plain-http page unless it's this machine.
pub fn matches(website: &str, page: &str) -> bool {
    let Ok(page_url) = url::Url::parse(page) else {
        return false;
    };
    if !matches!(page_url.scheme(), "http" | "https") {
        return false;
    }
    let (Some(site), Some(here)) = (host(website), host(page)) else {
        return false;
    };
    let same_site = match (psl::domain_str(&site), psl::domain_str(&here)) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    };
    if !(same_site || here == site || here.ends_with(&format!(".{site}"))) {
        return false;
    }
    let local = matches!(here.as_str(), "localhost" | "127.0.0.1" | "[::1]");
    let website_https = !website.starts_with("http://");
    !(website_https && page_url.scheme() == "http" && !local)
}

/// How near a login saved for `website` is to the page at `page`, to list
/// the nearest first: 0 for the page's own host, then its parent domains
/// from the nearest (the number of labels dropped), then the site's other
/// hosts (more labels in common first). None if it doesn't belong there.
pub fn closeness(website: &str, page: &str) -> Option<u32> {
    if !matches(website, page) {
        return None;
    }
    let (site, here) = (host(website)?, host(page)?);
    if site == here {
        return Some(0);
    }
    if here.ends_with(&format!(".{site}")) {
        return Some((here.split('.').count() - site.split('.').count()) as u32);
    }
    let shared = site.rsplit('.').zip(here.rsplit('.')).take_while(|(a, b)| a == b).count();
    Some(100u32.saturating_sub(shared as u32))
}

/// Whether a page at `url` may use passkeys for `rp_id`: a secure page
/// (or this machine's) whose host is `rp_id` or under it, where `rp_id`
/// isn't a public suffix (`com`, `github.io`) or an address.
pub fn rp_id_fits(rp_id: &str, url: &str) -> bool {
    let Ok(page) = url::Url::parse(url) else {
        return false;
    };
    let Some(url::Host::Domain(here)) = page.host().map(|h| h.to_owned()) else {
        return false;
    };
    let here = here.to_ascii_lowercase();
    let rp_id = rp_id.to_ascii_lowercase();
    let local = here == "localhost" || here.ends_with(".localhost");
    let secure = page.scheme() == "https" || (page.scheme() == "http" && local);
    let under = here == rp_id || here.ends_with(&format!(".{rp_id}"));
    let suffix = !(rp_id == "localhost" || rp_id.ends_with(".localhost")) && psl::suffix_str(&rp_id).is_none_or(|s| s == rp_id);
    secure && !rp_id.is_empty() && under && !suffix
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::Assignment;

    #[test]
    fn assignment_errors_never_echo_values() {
        for (bad, at, reason) in [
            ("=fixture", 1, "no field"),
            ("section.=fixture", 9, "no field"),
            (".field=fixture", 1, "no section"),
            (r"section.key\=1[]=fixture=rest", 16, "no type"),
            ("field[]=fixture\nsecond line", 7, "no type"),
            ("clé[]=fixture", 5, "no type"),
            (r"fixture\", 8, "backslash"),
        ] {
            let error = Assignment::parse(bad).unwrap_err();
            assert!(!error.contains("fixture") && !error.contains("second line"));
            assert!(error.contains(&format!("character {at}")), "{error}");
            assert!(error.contains(reason) && error.contains("[section.]field[[type]]=value"), "{error}");
        }
    }

    /// Assignment statements as 1Password's `op` reads them.
    #[test]
    fn assignments_read_as_1passwords_op_reads_them() {
        let a = |t: &str| Assignment::parse(t).unwrap();
        let it = |section: Option<&str>, field: &str, kind: Option<&str>, value: Option<&str>| Assignment {
            section: section.map(str::to_owned),
            field: field.into(),
            kind: kind.map(str::to_owned),
            value: value.map(str::to_owned),
        };
        assert_eq!(a("username=jane@acme.com"), it(None, "username", None, Some("jane@acme.com")));
        assert_eq!(a("Subscription Info.Renewal Date[date]=2022-12-31"), it(Some("Subscription Info"), "Renewal Date", Some("date"), Some("2022-12-31")));
        assert_eq!(a("DatabaseCredentials.host[text]=33.166.240.221"), it(Some("DatabaseCredentials"), "host", Some("text"), Some("33.166.240.221")));
        // A value keeps its periods, equals signs and backslashes.
        assert_eq!(a("note=a=b.c\\d"), it(None, "note", None, Some("a=b.c\\d")));
        // Escaped in the names: a period, an equals sign, a backslash.
        assert_eq!(a("my\\.section.key\\=1\\\\x=v"), it(Some("my.section"), "key=1\\x", None, Some("v")));
        // No value: a type alone, a field taken away; an empty value.
        assert_eq!(a("field1[password]"), it(None, "field1", Some("password"), None));
        assert_eq!(a("section2.field5[delete]"), it(Some("section2"), "field5", Some("delete"), None));
        assert_eq!(a("username="), it(None, "username", None, Some("")));
        // Not one.
        for t in ["=value", ".field=x", "field[]=x", "field\\"] {
            assert!(Assignment::parse(t).is_err(), "{t}");
        }
    }

    use super::*;

    #[test]
    fn nearest_logins_first() {
        let page = "https://accounts.google.com/signin";
        fn order<'a>(sites: &[&'a str], page: &str) -> Vec<&'a str> {
            let mut v = sites.to_vec();
            v.sort_by_key(|s| closeness(s, page));
            v
        }
        assert_eq!(
            order(&["https://mail.google.com", "https://google.com", "https://accounts.google.com", "https://www.google.com/x"], page),
            ["https://accounts.google.com", "https://google.com", "https://www.google.com/x", "https://mail.google.com"]
        );
        assert_eq!(closeness("https://login.accounts.google.com", page), Some(97));
        assert_eq!(closeness("https://example.com", page), None);
        // Two levels up comes after one.
        assert!(closeness("https://b.c.example.com", "https://a.b.c.example.com") < closeness("https://example.com", "https://a.b.c.example.com"));
    }

    #[test]
    fn matching() {
        assert!(matches("https://github.com", "https://github.com/login"));
        assert!(matches("github.com", "https://www.github.com/login"));
        assert!(matches("https://example.com", "https://login.example.com/"));
        // The same site, as 1Password matches.
        assert!(matches("https://login.example.com", "https://example.com/"));
        assert!(matches("https://mail.google.com", "https://accounts.google.com/v3/signin"));
        assert!(matches("google.com", "https://accounts.google.com/"));
        assert!(!matches("https://alice.github.io", "https://bob.github.io/"));
        assert!(!matches("https://a.co.uk", "https://b.co.uk/"));
        assert!(!matches("https://192.168.1.2", "https://192.168.1.3/"));
        assert!(!matches("https://example.com", "https://badexample.com/"));
        assert!(!matches("https://example.com", "https://example.com.evil.net/"));
        assert!(!matches("https://example.com", "http://example.com/"));
        assert!(matches("http://example.com", "http://example.com/"));
        assert!(matches("http://localhost", "http://localhost:8080/login"));
        assert!(matches("https://localhost", "http://localhost:8080/login"));
        assert!(!matches("https://example.com", "file:///example.com"));
    }

    #[test]
    fn rp_ids() {
        assert!(rp_id_fits("example.com", "https://example.com/"));
        assert!(rp_id_fits("example.com", "https://login.example.com/"));
        assert!(rp_id_fits("Example.COM", "https://LOGIN.example.com/"));
        assert!(!rp_id_fits("login.example.com", "https://example.com/"));
        assert!(!rp_id_fits("example.com", "http://example.com/"));
        assert!(!rp_id_fits("example.com", "https://badexample.com/"));
        assert!(!rp_id_fits("com", "https://example.com/"));
        assert!(!rp_id_fits("github.io", "https://alice.github.io/"));
        assert!(rp_id_fits("alice.github.io", "https://alice.github.io/"));
        assert!(!rp_id_fits("co.uk", "https://bbc.co.uk/"));
        assert!(rp_id_fits("localhost", "http://localhost:8765/"));
        assert!(!rp_id_fits("127.0.0.1", "http://127.0.0.1:8765/"));
        assert!(!rp_id_fits("", "https://example.com/"));
    }

    #[test]
    fn round_trip() {
        let r = Request::Save { url: "https://a.example".into(), title: "A".into(), username: "me".into(), password: "pw".into(), replace: Some(("v".into(), "i".into())) };
        let text = serde_json::to_string(&r).unwrap();
        assert!(text.contains("\"type\":\"save\""));
        let back: Request = serde_json::from_str(&text).unwrap();
        assert!(matches!(back, Request::Save { replace: Some(_), .. }));
        let r: Response = serde_json::from_str(r#"{"type":"logins","logins":[{"vault":"v","id":"i","title":"T","username":"u"}]}"#).unwrap();
        assert!(matches!(r, Response::Logins { ref logins } if logins.len() == 1));
    }

    fn forwarding_scope() -> app_ssh::Scope {
        app_ssh::Scope {
            installation: [1; 16],
            epoch: 0,
            app_id: "sample-app".into(),
            app: "Sample App".into(),
            host_id: "host-1".into(),
            hostname: "build.example".into(),
            port: 22,
            user: "jo".into(),
            host_key: [2; 32],
        }
    }

    #[test]
    fn forwarding_names_the_verified_account_and_rejects_disguised_destinations() {
        use app_ssh::{Query, Scope};
        let scope = forwarding_scope();
        assert!(scope.valid());
        assert_eq!(scope.account(), "jo@build.example:22");
        let v6 = Scope { hostname: "2001:db8::1".into(), port: 2222, ..scope.clone() };
        assert!(v6.valid());
        assert_eq!(v6.account(), "jo@[2001:db8::1]:2222");
        for app in ["", " ", "Example\nOther", "Example\u{2028}Other", "Example\u{202e}Other", "Example\u{2068}Other", "\u{200b}"] {
            assert!(!Scope { app: app.into(), ..scope.clone() }.valid());
        }
        for hostname in ["", "a@build.example", "a:22", "a..example", "[::1]", "build/path", "999.0.0.1", "::"] {
            assert!(!Scope { hostname: hostname.into(), ..scope.clone() }.valid());
        }
        for bad in [
            Scope { installation: [0; 16], ..scope.clone() },
            Scope { host_key: [0; 32], ..scope.clone() },
            Scope { port: 0, ..scope.clone() },
            Scope { app_id: "sample/app".into(), ..scope.clone() },
            Scope { host_id: "local".into(), ..scope.clone() },
            Scope { user: "jo@other".into(), ..scope.clone() },
        ] {
            assert!(!Query::Authorize { scope: bad, connection: [3; 16] }.valid());
        }
        assert!(!Query::Authorize { scope, connection: [0; 16] }.valid());
    }

    #[test]
    fn forwarding_rejects_extra_authority_and_redacts_agent_messages() {
        use app_ssh::{Query, Reply, Ticket};
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let proof = rex::Proof("private_receipt".into());
        let ticket = Ticket { scope: forwarding_scope(), connection: [3; 16], remember: false, proof: proof.clone() };
        let sign = |data, flags| Query::Sign { ticket: ticket.clone(), key: STANDARD.encode(b"key"), data, flags };
        let data = STANDARD.encode(b"challenge");
        let query = sign(data.clone(), agent::RSA_SHA2_256);
        let request = Request::AppSsh { query: query.clone() };
        let wire = serde_json::to_value(&request).unwrap();
        let back: Request = serde_json::from_value(wire.clone()).unwrap();
        assert!(matches!(&back, Request::AppSsh { query: q } if *q == query && q.valid()));
        let debug = format!("{back:?}");
        for secret in [&proof.0, &data, &STANDARD.encode(b"key")] {
            assert!(!debug.contains(secret.as_str()));
        }
        for path in ["", "/query/Sign", "/query/Sign/ticket", "/query/Sign/ticket/scope"] {
            let mut tampered = wire.clone();
            tampered.pointer_mut(path).unwrap()["approved"] = true.into();
            assert!(serde_json::from_value::<Request>(tampered).is_err());
        }
        let reply = Reply::Granted { proof, remember: false };
        let response = Response::AppSsh { reply: reply.clone() };
        let mut wire = serde_json::to_value(&response).unwrap();
        let back: Response = serde_json::from_value(wire.clone()).unwrap();
        assert!(matches!(&back, Response::AppSsh { reply: r } if *r == reply));
        assert!(!format!("{back:?}").contains("private_receipt"));
        wire["reply"]["Granted"]["proof"] = "x".repeat(129).into();
        assert!(serde_json::from_value::<Response>(wire).is_err());
        assert!(!sign(data, 6).valid());
        assert!(!sign("?".into(), 0).valid());
        // The tag, string lengths, flags and three key bytes take 16 bytes.
        assert!(sign(STANDARD.encode(vec![0; agent::MAX_MESSAGE - 16]), 0).valid());
        assert!(!sign(STANDARD.encode(vec![0; agent::MAX_MESSAGE - 15]), 0).valid());
        assert!(!Query::Keys { ticket: Ticket { proof: rex::Proof("x".repeat(129)), ..ticket } }.valid());
    }

    #[test]
    fn service() {
        let scratch = super::test_dir::with_limit("keychain-test-", 107 - "/k.sock".len());
        let dir = scratch.path();
        // A regular stream client writes no ancillary messages. Queue the
        // first part before accept and cross several reads before the newline.
        let path = dir.join("r.sock");
        let listener = request_listener(&path).unwrap();
        let url = format!("https://example.invalid/{}", "a".repeat(16384));
        let line = serde_json::to_vec(&Request::Logins { url: url.clone() }).unwrap();
        for same_client in [true, false] {
            let mut client = UnixStream::connect(&path).unwrap();
            client.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            client.write_all(&line[..16]).unwrap();
            let (reader, _) = listener.accept().unwrap();
            client.write_all(&line[16..]).unwrap();
            client.write_all(b"\n").unwrap();
            let pid = rustix::net::sockopt::socket_peercred(&reader).unwrap().pid.as_raw_nonzero().get();
            if same_client {
                assert!(matches!(&read_request(&reader, pid).unwrap(), (Ok(Request::Logins { url: got }), true) if got == &url));
            } else {
                assert!(matches!(read_request(&reader, i32::MAX), Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied));
            }
        }
        // A final line without a newline was also accepted by the original reader.
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(b"{\"type\":\"logins\",\"url\":\"https://example.invalid/\"}").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let (reader, _) = listener.accept().unwrap();
        let pid = std::process::id() as i32;
        assert!(matches!(&read_request(&reader, pid).unwrap(), (Ok(Request::Logins { url }), false) if url == "https://example.invalid/"));

        // App SSH needs one complete line. A second command in the same
        // write must still cause a refusal after the first one parses.
        let request = Request::AppSsh { query: app_ssh::Query::Authorize { scope: forwarding_scope(), connection: [3; 16] } };
        let mut bytes = serde_json::to_vec(&request).unwrap();
        bytes.extend_from_slice(b"\n{}\n");
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&bytes).unwrap();
        let (reader, _) = listener.accept().unwrap();
        assert!(matches!(read_request(&reader, pid).unwrap(), (Ok(Request::AppSsh { .. }), false)));

        // SAFETY: tests in this module don't read the environment concurrently.
        unsafe { std::env::set_var("OLO_KEYCHAIN_SOCKET", dir.join("k.sock")) };
        serve(|incoming| {
            let response = match &incoming.request {
                Request::Logins { url } => Response::Logins { logins: vec![Login { vault: "v".into(), id: "i".into(), title: url.clone(), username: "u".into(), otp: false }] },
                _ => Response::Locked,
            };
            incoming.reply(response);
        })
        .unwrap();
        // The test binary isn't called olo-*, so it's refused.
        let r = call(&Request::Logins { url: "https://a.example/".into() });
        assert!(matches!(r, Ok(Response::Error { .. })), "{r:?}");
        // The same socket cannot receive a forwarding request in place of Passwords.
        let r = call(&request);
        assert!(matches!(r, Err(CallError::NotRunning)), "{r:?}");
        // Nor can a local or forwarded caller vouch for itself by supplying an executable path.
        let (mut incoming, _caller) = Incoming::local(request, "olo-otalk".into(), std::process::id() as i32).unwrap();
        assert!(!incoming.app_ssh_peer());
        incoming.exe = Some(std::env::current_exe().unwrap().with_file_name("olo-otalk"));
        assert!(!incoming.app_ssh_peer());
        let (socket, remote) = UnixStream::pair().unwrap();
        let forwarded = incoming.forwarded(Arc::new(socket));
        assert!(!forwarded.app_ssh_peer());
        drop(remote);
        assert!(forwarded.gone());
        assert!(!forwarded.app_ssh_peer());
    }
}

/// `~/.ssh/config` and Passwords' SSH agent: ssh uses the agent in
/// `SSH_AUTH_SOCK` unless an `IdentityAgent` line names another (1Password's
/// app writes `IdentityAgent ~/.1password/agent.sock`).
/// The SSH agent protocol's messages (draft-miller-ssh-agent, section
/// 6), read once for the two that answer them: Passwords' own agent, for
/// the programs of this computer, and Rex, for a host's terminals (an
/// agent connection forwarded over SSH, answered here). Each message
/// becomes a keychain request, and Passwords decides.
pub mod agent {
    use base64::{Engine as _, engine::general_purpose::STANDARD as B64};

    use super::{Request, Response, SshOrigin};

    pub const FAILURE: u8 = 5;
    pub const REQUEST_IDENTITIES: u8 = 11;
    pub const IDENTITIES_ANSWER: u8 = 12;
    pub const SIGN_REQUEST: u8 = 13;
    pub const SIGN_RESPONSE: u8 = 14;
    /// A signature request's flags: an RSA key signs with SHA-2 (256,
    /// 512) where one is set, with SHA-1 for an old server otherwise.
    pub const RSA_SHA2_256: u32 = 2;
    pub const RSA_SHA2_512: u32 = 4;
    /// The most a message may be (OpenSSH's own limit).
    pub const MAX_MESSAGE: usize = 256 * 1024;

    /// A string as the agent protocol encodes it: its length, then it.
    pub fn put(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(bytes);
    }

    /// The next string in `msg` from `at`.
    pub fn take<'a>(msg: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
        let len = u32::from_be_bytes(msg.get(*at..*at + 4)?.try_into().ok()?) as usize;
        let s = msg.get(*at + 4..*at + 4 + len)?;
        *at += 4 + len;
        Some(s)
    }

    /// A message as it goes on the wire: its length, then it. (None: a
    /// failure, which is a message of its own.)
    pub fn framed(answer: Option<Vec<u8>>) -> Vec<u8> {
        let answer = answer.unwrap_or_else(|| vec![FAILURE]);
        let mut out = (answer.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&answer);
        out
    }

    /// The answer to one message (None: a failure). `ask` puts a
    /// keychain request to Passwords and gives back its answer (None:
    /// it couldn't be asked). `origin`: the message is a program's on
    /// another machine, and the request says so.
    pub fn answer(msg: &[u8], origin: Option<&SshOrigin>, ask: &dyn Fn(Request) -> Option<Response>) -> Option<Vec<u8>> {
        match *msg.first()? {
            REQUEST_IDENTITIES => {
                let request = match origin {
                    Some(origin) => Request::SshKeysFor { origin: origin.clone() },
                    None => Request::SshKeys,
                };
                let Some(Response::SshKeys { ref keys }) = ask(request) else {
                    // (Locked and not unlocked, turned off: no keys, so
                    // ssh goes on to its others.)
                    return Some(vec![IDENTITIES_ANSWER, 0, 0, 0, 0]);
                };
                let mut out = vec![IDENTITIES_ANSWER];
                let keys: Vec<(Vec<u8>, &str)> = keys.iter().filter_map(|k| Some((B64.decode(&k.key).ok()?, k.comment.as_str()))).collect();
                out.extend_from_slice(&(keys.len() as u32).to_be_bytes());
                for (blob, comment) in keys {
                    put(&mut out, &blob);
                    put(&mut out, comment.as_bytes());
                }
                Some(out)
            }
            SIGN_REQUEST => {
                let mut at = 1;
                let key = B64.encode(take(msg, &mut at)?);
                let data = B64.encode(take(msg, &mut at)?);
                let flags = msg.get(at..at + 4).and_then(|f| f.try_into().ok()).map_or(0, u32::from_be_bytes);
                let request = match origin {
                    Some(origin) => Request::SshSignFor { origin: origin.clone(), key, data, flags },
                    None => Request::SshSign { key, data, flags },
                };
                let Some(Response::SshSignature { ref signature }) = ask(request) else { return None };
                let mut out = vec![SIGN_RESPONSE];
                put(&mut out, &B64.decode(signature).ok()?);
                Some(out)
            }
            // Adding and removing keys, locking, extensions: Passwords
            // keeps the keys; ssh goes on without.
            _ => None,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn origin() -> SshOrigin {
            SshOrigin { host: "build".into(), address: "you@build.example".into(), terminal: None, key: None }
        }

        #[test]
        fn the_keys_are_asked_for_as_whose_request_it_is() {
            let seen = std::cell::RefCell::new(Vec::new());
            let ask = |request: Request| {
                seen.borrow_mut().push(format!("{request:?}"));
                Some(Response::SshKeys { keys: vec![super::super::SshKey { key: B64.encode(b"blob"), comment: "work laptop".into() }] })
            };
            // A program here; then one on a host, carried by Rex.
            let here = answer(&[REQUEST_IDENTITIES], None, &ask).unwrap();
            let there = answer(&[REQUEST_IDENTITIES], Some(&origin()), &ask).unwrap();
            assert_eq!(here, there);
            // One key: its blob, then what it is called.
            let mut at = 5;
            assert_eq!((here[0], &here[1..5]), (IDENTITIES_ANSWER, &[0, 0, 0, 1][..]));
            assert_eq!(take(&here, &mut at), Some(&b"blob"[..]));
            assert_eq!(take(&here, &mut at), Some(&b"work laptop"[..]));
            let seen = seen.borrow();
            assert_eq!(seen[0], "SshKeys");
            assert!(seen[1].starts_with("SshKeysFor") && seen[1].contains("you@build.example"), "{}", seen[1]);
        }

        #[test]
        fn a_signature_is_asked_for_with_its_key_its_data_and_its_flags() {
            let mut msg = vec![SIGN_REQUEST];
            put(&mut msg, b"key blob");
            put(&mut msg, b"what is signed");
            msg.extend_from_slice(&4u32.to_be_bytes());
            let ask = |request: Request| match &request {
                Request::SshSignFor { origin, key, data, flags } => {
                    assert_eq!((origin.host.as_str(), B64.decode(key).unwrap(), B64.decode(data).unwrap(), *flags), ("build", b"key blob".to_vec(), b"what is signed".to_vec(), 4));
                    Some(Response::SshSignature { signature: B64.encode(b"signed") })
                }
                other => panic!("{other:?}"),
            };
            let out = answer(&msg, Some(&origin()), &ask).unwrap();
            let mut at = 1;
            assert_eq!((out[0], take(&out, &mut at)), (SIGN_RESPONSE, Some(&b"signed"[..])));
            // Refused, locked or gone: a failure, as a message of its own.
            assert_eq!(answer(&msg, Some(&origin()), &|_| Some(Response::Declined)), None);
            assert_eq!(framed(None), [0, 0, 0, 1, FAILURE]);
            assert_eq!(framed(Some(vec![SIGN_RESPONSE, 7])), [0, 0, 0, 2, SIGN_RESPONSE, 7]);
        }

        #[test]
        fn no_keys_is_an_answer_and_what_isnt_understood_a_failure() {
            // Locked, or turned off: no keys, and ssh goes on to its others.
            assert_eq!(answer(&[REQUEST_IDENTITIES], None, &|_| Some(Response::Locked)), Some(vec![IDENTITIES_ANSWER, 0, 0, 0, 0]));
            assert_eq!(answer(&[REQUEST_IDENTITIES], None, &|_| None), Some(vec![IDENTITIES_ANSWER, 0, 0, 0, 0]));
            // Add a key, lock, an extension: not Passwords' to do.
            assert_eq!(answer(&[17, 1, 2, 3], None, &|_| panic!("nothing is asked")), None);
            assert_eq!(answer(&[], None, &|_| panic!("nothing is asked")), None);
            // A signature request cut short.
            assert_eq!(answer(&[SIGN_REQUEST, 0, 0, 0, 9, 1], None, &|_| panic!("nothing is asked")), None);
        }
    }
}

pub mod ssh_config {
    /// The person's ssh configuration.
    pub fn path() -> std::path::PathBuf {
        std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".ssh/config")
    }

    /// The agent `text` sends ssh to instead of `SSH_AUTH_SOCK`'s, if it
    /// names one (its first `IdentityAgent` that isn't `SSH_AUTH_SOCK` or
    /// `none`).
    pub fn other_agent(text: &str) -> Option<String> {
        text.lines().find_map(|l| {
            let (key, value) = split(l)?;
            (key.eq_ignore_ascii_case("IdentityAgent") && !value.eq_ignore_ascii_case("SSH_AUTH_SOCK") && !value.eq_ignore_ascii_case("none")).then(|| value.to_owned())
        })
    }

    /// `text` with each `IdentityAgent` naming another agent set to
    /// `SSH_AUTH_SOCK` (Passwords'), the line it was kept above as a
    /// comment, to put back by hand.
    pub fn use_session_agent(text: &str) -> String {
        let mut out = String::new();
        for l in text.split_inclusive('\n') {
            let line = l.trim_end_matches('\n');
            match split(line) {
                Some((key, value)) if key.eq_ignore_ascii_case("IdentityAgent") && !value.eq_ignore_ascii_case("SSH_AUTH_SOCK") && !value.eq_ignore_ascii_case("none") => {
                    let indent = &line[..line.len() - line.trim_start().len()];
                    out.push_str(&format!("{indent}# {} (before Olo Passwords was the SSH agent: Preferences ▸ Security)\n", line.trim()));
                    out.push_str(&format!("{indent}IdentityAgent SSH_AUTH_SOCK\n"));
                }
                _ => out.push_str(l),
            }
        }
        out
    }

    /// A line's keyword and value (`Key value` or `Key=value`), comments
    /// and blank lines none.
    fn split(line: &str) -> Option<(&str, &str)> {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            return None;
        }
        let at = t.find(|c: char| c.is_whitespace() || c == '=')?;
        let value = t[at..].trim_start_matches(|c: char| c.is_whitespace() || c == '=').trim().trim_matches('"');
        Some((&t[..at], value))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn finds_and_replaces_another_agent() {
            let text = "Host *\n\tIdentityAgent ~/.1password/agent.sock\n\nHost work\n  User me\n";
            assert_eq!(other_agent(text).as_deref(), Some("~/.1password/agent.sock"));
            let new = use_session_agent(text);
            assert_eq!(
                new,
                "Host *\n\t# IdentityAgent ~/.1password/agent.sock (before Olo Passwords was the SSH agent: Preferences ▸ Security)\n\tIdentityAgent SSH_AUTH_SOCK\n\nHost work\n  User me\n"
            );
            assert_eq!(other_agent(&new), None);
            assert_eq!(other_agent("Host x\n  IdentityAgent none\n"), None);
            assert_eq!(other_agent("IdentityAgent=\"/run/a.sock\"\n").as_deref(), Some("/run/a.sock"));
        }
    }
}
