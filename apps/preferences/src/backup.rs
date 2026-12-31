//! Backup: every Olo setting and piece of saved state, in one file and
//! back, on this computer or another. A backup is a zstd-compressed tar
//! of `config/` (the settings directory, `~/.config/olo`) and `state/`
//! (`~/.local/state/olo`), with `manifest.json` first saying what it
//! holds and where it was made (`Origin`), and the GPUs' tuning, which
//! the computer keeps as root (`GPUS`: put back through polkit, as
//! Preferences ▸ Power does). Left out: the automatic backups, and Agent
//! Screens' own homes (`LEFT_OUT`).
//!
//! Sealed with a passphrase (`Seal::Passphrase`: Argon2id, then
//! XChaCha20-Poly1305 a megabyte at a time), a backup also holds the
//! secrets Olo keeps in the login keyring (`olo_system::secrets::KEPT`:
//! the keys to Passwords' and Token Manager's vaults, the GitHub token,
//! Telegram's API ID and sign-in), so what it holds opens on another
//! computer; open, it holds no secret of the keyring's, and vaults whose
//! keys it lacks are left alone on another computer.
//!
//! Importing shows what a backup holds and asks before replacing
//! anything; what is there is saved first (`state/backups`, the last few,
//! sealed with a key kept in the keyring, secrets and all), so an import
//! can be undone by importing that. Files the backup doesn't have are
//! left alone. On another computer (`Origin::computer`), paths under the
//! old home folder are moved to this one's (`rehome`), Telegram's
//! sign-in stays behind (each computer signs in as itself:
//! `Carry::SameComputer`), and Token Manager's accounts come in paused
//! (`ARRIVED`); what doesn't come along is said (`Imported::notes`).
//! Export and import run on a worker thread with progress.
//!
//! What goes in, and what comes back, is chosen a kind at a time
//! (`Choice`, of the `parts`): each app's files (`app_of`) with the
//! keyring's secrets that go with them (`part_of_secret`), and the saved
//! Wi-Fi networks. The panel and `--only` pass the parts chosen from
//! the list they showed.
//!
//! Agents: `olo-preferences --export FILE [--sealed]`, `--inspect FILE`
//! and `--import FILE` do the same without a window (the summary on
//! stdout; a passphrase read from stdin), `--only "Token Manager,Passwords"`
//! for some of it.

use std::{
    ffi::{CString, OsStr},
    fs::{File, Metadata},
    io::{self, Read, Seek, Write},
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::{
            ffi::OsStrExt as _,
            fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
        },
    },
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, channel},
    },
    time::{Duration, SystemTime},
};

use base64::Engine as _;
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use olo_kit::{
    Bounds, Child, ClickEvent, Cx, Element, InteractiveElement as _, IntoElement as _, Painter, ParentElement as _, Pixels, ScrollHandle, Styled as _, WindowCx, canvas, div,
    file_panel::{self, FilePanel, PanelResult},
    metrics as m, px,
    style::{self, c},
    theme,
    widgets::{Button, CheckBox, DEFAULT_RING, EmptyState, ScrollView, StatusBar, StringView, TextControl, TextField, Tone},
};
use olo_protocol::Settings;
use olo_system::{
    gpu_tuning::{self, Tuning},
    meters,
    network::{self, SavedWifi},
    secrets::{self, Carry},
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{PanelMsg, PanelView, form::Ui, panel};

pub const EXTENSION: &str = "olo-backup";
/// Backups made before the rename (Tabula), which still import.
pub const OLD_EXTENSION: &str = "tabula-backup";

/// Recognise backup names, including the separators older catalogs translated.
pub fn is_backup_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".olo-backup", ".tabula-backup", "。olo-backup", "।olo-backup"].iter().any(|suffix| lower.ends_with(*suffix))
}

const FORMAT: &str = "olo-backup";
const OLD_FORMAT: &str = "tabula-backup";
const VERSION: u32 = 2;
const MANIFEST: &str = "manifest.json";
/// A sealed backup's payload, after its manifest: a zstd tar of its files
/// and `SECRETS`, sealed.
const SEALED: &str = "sealed";
/// In a sealed payload: the keyring's secrets (`Secret`s), and the
/// saved Wi-Fi networks (`Wifi`).
const SECRETS: &str = "secrets.json";
const WIFI: &str = "wifi.json";
/// Automatic backups made before an import that are kept.
const KEEP: usize = 5;
/// Never in a backup, nor put back from one: the automatic backups,
/// Agent Screens' own homes (an agent's desktop on this computer: their
/// apps' settings and files, gigabytes of them), and Token Manager's
/// machine-local CA private keys / certificates / lock / shell helper files
/// (each machine generates and manages its own local proxy trust material).
const LEFT_OUT: &[&str] = &[
    "config/secrets.store",
    "config/secrets.login",
    "state/backups",
    "state/screens",
    "config/pool-ca.key",
    "config/pool-agy-ca.key",
    "config/pool-ca.pem",
    "config/pool-agy-ca.pem",
    "config/pool-ca-bundle.pem",
    "config/pool-ca.lock",
    "config/pool-clients.lock",
    "config/pool-agy.env",
    "config/pool-agy.sh",
    // (What a restore leaves beside the pool for its next opening, never
    // copied as a file of its own: carried so, it paused this computer's
    // own accounts on a keyless import; Astra's second review, 2026-11-28,
    // #9.)
    "config/pool-arrived.json",
    "config/pool-later-arrived.json",
    "config/pool-restored.json",
    "config/pool.lock",
    "config/passwords.lock",
    // (Token Manager's one notice about Antigravity, read in the app: a
    // thing of this computer's, said once, never carried to another.)
    "state/pool/agy-notice.json",
    // (Remote Desktop's TLS key and certificate, its NLA secret, and the
    // record of this computer's own connections and notices: each
    // computer makes and keeps its own. Its settings come along, and its
    // password only in a sealed backup, to this computer.)
    "state/remote-desktop",
];
/// Beside Token Manager's store, from a backup imported on another
/// computer: the pool pauses its accounts as it next opens
/// (`olo_token_pool::store::ARRIVED`).
const ARRIVED: &str = "config/pool-arrived.json";
/// The same for the sidecar's accounts (`olo_token_pool::store::
/// LATER_ARRIVED`), written before its files and taken away only once they
/// are paused: a pool from before the sidecar, opening the pair first,
/// takes the other marker away having paused the vault's alone (Astra's
/// second review, 2026-11-28, #9).
const LATER_ARRIVED: &str = "config/pool-later-arrived.json";
/// Beside the pool's store once its files are put back from a backup: a
/// pool running now opens them again rather than save its own over them
/// (`olo_token_pool::store::RESTORED`; Astra's second review, #17).
const RESTORED: &str = "config/pool-restored.json";

/// Token Manager's store lock (`olo_token_pool::store::lock_at`'s, an
/// `flock`), held while its pair is read or written, so neither straddles
/// one of the pool's saves (Astra's second review, 2026-11-28, #17).
fn pool_lock(roots: &[(&'static str, PathBuf)], files: &dyn Files) -> io::Result<Locked> {
    let path = target(roots, Path::new("config/pool.lock")).ok_or(io::ErrorKind::InvalidInput)?;
    let lock = || {
        let held = Destination::open(&roots[0].1, &path, true)?;
        files.lock(&held.path).map(Locked)
    };
    lock().inspect_err(|e: &io::Error| tracing::warn!("backup: Token Manager's lock {} can't be taken: {e}", path.display()))
}

/// [`Files::lock`] on this computer's disk.
fn lock_file(path: &Path) -> io::Result<std::fs::File> {
    use std::os::{fd::AsRawFd as _, unix::fs::OpenOptionsExt as _};
    std::fs::create_dir_all(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let f = File::options().create(true).truncate(false).write(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // (A renewal holds it for seconds at most.)
    loop {
        // SAFETY: flock on a file we hold open.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(f);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// A member's name as the file it's written to is found by ([`target`]):
/// its parts alone, no `.` or `//` in it, never `..` (None then); what
/// grouping, the vaults left alone and the files written all go by, so no
/// two of them take one member for different files (Astra's second
/// review, 2026-11-28, #8: `config//pool.vault` was left alone by name and
/// written by its parts).
fn normal(name: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for c in name.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Token Manager's pair, as kept in a backup.
const POOL_PAIR: [&str; 2] = ["config/pool.vault", "config/pool-later.vault"];
const PASSWORDS_VAULT: &str = "config/passwords.vault";

/// The GPUs' tuning and what each power mode puts them on, in a backup:
/// the computer's own, kept by root (`gpu_tuning::FILE`), not in the
/// settings' folders.
const GPUS: &str = "system/gpus.json";
pub const POWER_PART: &str = "Power (Preferences)";
/// The vaults whose keys are in the keyring: on another computer, one
/// comes only with its key. Token Manager's is two files, sealed with
/// one key (`olo_token_pool::store::LATER`, its Antigravity accounts'),
/// that come or stay together (Astra's and Neon's reviews, 2026-11-28: a
/// keyless backup left this computer's vault and wrote its sidecar over,
/// which the pool then set aside as another key's).
const VAULTS: &[(&str, secrets::Kept)] = &[(PASSWORDS_VAULT, secrets::PASSWORDS_KEY), ("config/pool.vault", secrets::POOL_KEY), ("config/pool-later.vault", secrets::POOL_KEY)];

/// What a backup holds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    pub format: String,
    pub version: u32,
    /// When it was made (RFC 3339, local time).
    pub created: String,
    pub files: Vec<FileEntry>,
    /// Where it was made (none before version 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Origin>,
    /// How its files are sealed (none: open).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed: Option<Sealing>,
    /// The keyring's secrets it holds, by what they are ("Passwords").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    /// Whether the login keyring's files or key were left out when reading the manifest.
    #[serde(skip)]
    pub omitted_login: bool,
    /// Local warnings reported to the exporter. Never include the
    /// names of files that stayed here in the archive.
    #[serde(skip)]
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileEntry {
    /// `config/…` or `state/…`.
    pub path: String,
    pub size: u64,
}

/// Where a backup was made.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Origin {
    /// The home folder its paths are under.
    pub home: String,
    /// Which computer and person: a digest of the machine's id and the
    /// user's (the same both ways is the same computer; it says nothing
    /// more about either).
    pub computer: String,
    /// The processor ("aarch64", "x86_64").
    pub arch: String,
}

impl Origin {
    pub fn here() -> Origin {
        use sha2::Digest as _;
        let id = std::fs::read_to_string("/etc/machine-id").unwrap_or_default();
        // SAFETY: getuid can't fail.
        let uid = unsafe { libc::getuid() };
        let digest = sha2::Sha256::digest(format!("olo-backup\n{}\n{uid}", id.trim()).as_bytes());
        Origin { home: std::env::var("HOME").unwrap_or_default(), computer: digest[..12].iter().map(|b| format!("{b:02x}")).collect(), arch: std::env::consts::ARCH.into() }
    }
}

/// How a backup's files are sealed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Sealing {
    /// "passphrase" (Argon2id of what the person typed, with `salt` and
    /// these costs), or "keyring" (a key kept in the login keyring, the
    /// item named by `salt`: the backups made before an import).
    pub with: String,
    pub salt: String,
    #[serde(default)]
    pub m_kib: u32,
    #[serde(default)]
    pub passes: u32,
}

/// How to seal a backup being made.
pub enum Seal {
    /// Not: no secret of the keyring's in it.
    Open,
    /// With what the person typed.
    Passphrase(Zeroizing<String>),
    /// With a new key kept in the login keyring (the backups made before
    /// an import, which only this computer and person can open).
    Keyring,
}

/// Argon2id's costs for a passphrase: 64 MiB, three passes (a third of a
/// second or so, on the worker).
const ARGON_M_KIB: u32 = if cfg!(test) { 256 } else { 64 * 1024 };
const ARGON_PASSES: u32 = if cfg!(test) { 1 } else { 3 };
/// A sealed payload goes in pieces this big, each sealed on its own.
const CHUNK: usize = 1 << 20;
/// The sealed payload's header: magic and format, then a 16-byte nonce
/// prefix (each piece's nonce is it and the piece's number).
const SEAL_MAGIC: &[u8; 4] = b"OLOB";
const SEAL_FORMAT: u8 = 1;
/// The keyring item a "keyring" sealed backup's key is in.
fn backup_key_attrs(id: &str) -> [(&str, &str); 3] {
    [("application", "olo"), ("purpose", "backup-key"), ("backup", id)]
}

/// This computer, as Backup sees it: its keyring, its saved networks,
/// the files an import changes, and where it is (tests make their own).
pub struct Here<'a> {
    pub keyring: &'a dyn Keyring,
    pub networks: &'a dyn Networks,
    pub system: &'a dyn System,
    pub files: &'a dyn Files,
    pub origin: Origin,
}

impl Here<'static> {
    /// The computer this runs on.
    pub fn this() -> Here<'static> {
        Here { keyring: &Login, networks: &NetworkManager, system: &Root, files: &Disk, origin: Origin::here() }
    }
}

/// What the computer keeps as root, as Backup uses it: the GPUs' tuning
/// and what each power mode puts them on (`gpu_tuning::FILE`, set by
/// `olo-gpu-tune` through polkit; tests use their own).
pub trait System: Sync {
    /// The local time used in an automatic backup's name.
    fn now(&self) -> jiff::Zoned {
        jiff::Zoned::now()
    }
    /// The tuning kept, as its file has it (None: there's none).
    fn tuning(&self) -> io::Result<Option<Vec<u8>>>;
    /// Keep `tuning` and apply it (polkit asks for an administrator's
    /// password first).
    fn set_tuning(&self, tuning: &Tuning) -> Result<(), String>;
}

/// This computer's.
pub struct Root;

impl System for Root {
    fn tuning(&self) -> io::Result<Option<Vec<u8>>> {
        match std::fs::read(gpu_tuning::FILE) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn set_tuning(&self, tuning: &Tuning) -> Result<(), String> {
        restore_tuning(tuning).map(|_| ())
    }
}

/// The saved Wi-Fi networks, as Backup uses them (NetworkManager's; tests
/// use their own).
pub trait Networks: Sync {
    /// Those that can go to another computer, with their passwords, and
    /// the names of those that can't (enterprise ones). An error: there's
    /// no NetworkManager.
    fn saved(&self) -> Result<(Vec<SavedWifi>, Vec<String>), String>;
    fn has(&self, ssid: &[u8]) -> Result<bool, String>;
    fn add(&self, network: &SavedWifi) -> Result<(), String>;
}

/// NetworkManager's (`olo_system::network`).
pub struct NetworkManager;

impl Networks for NetworkManager {
    fn saved(&self) -> Result<(Vec<SavedWifi>, Vec<String>), String> {
        network::saved_wifi().map_err(|e| e.to_string())
    }
    fn has(&self, ssid: &[u8]) -> Result<bool, String> {
        network::has_wifi(ssid).map_err(|e| e.to_string())
    }
    fn add(&self, network: &SavedWifi) -> Result<(), String> {
        network::add_wifi(network).map_err(|e| e.to_string())
    }
}

/// A sealed backup's saved Wi-Fi networks, and those left behind.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Wifi {
    networks: Vec<SavedWifi>,
    left: Vec<String>,
}

/// What a sealed backup holds besides its files.
#[derive(Default)]
struct Sealed {
    secrets: Vec<Secret>,
    wifi: Option<Wifi>,
}

/// The login keyring, as Backup uses it (tests use their own).
pub trait Keyring: Sync {
    /// There is one to keep secrets in.
    fn available(&self) -> bool;
    fn lookup(&self, attributes: &[(&str, &str)]) -> Result<Option<Vec<u8>>, String>;
    fn find(&self, attributes: &[(&str, &str)]) -> Result<Option<Vec<u8>>, String>;
    fn put_secret(&self, label: &str, attributes: &[(&str, &str)], expected: Option<&[u8]>, secret: &[u8]) -> Result<(), String>;
    fn delete(&self, attributes: &[(&str, &str)]) -> Result<(), String>;
}

/// The person's login keyring (`olo_system::secrets`). Its errors are a
/// few fixed words (`secrets::trouble`), never the service's own text.
pub struct Login;

fn trouble(e: olo_system::Error) -> String {
    olo_kit::words::tr(secrets::trouble(&e)).into()
}

impl Keyring for Login {
    fn available(&self) -> bool {
        secrets::present()
    }
    fn lookup(&self, attributes: &[(&str, &str)]) -> Result<Option<Vec<u8>>, String> {
        secrets::lookup(attributes).map_err(trouble)
    }
    fn find(&self, attributes: &[(&str, &str)]) -> Result<Option<Vec<u8>>, String> {
        secrets::find(attributes).map_err(trouble)
    }
    fn put_secret(&self, label: &str, attributes: &[(&str, &str)], expected: Option<&[u8]>, secret: &[u8]) -> Result<(), String> {
        secrets::put(label, attributes, expected, secret).map_err(trouble)
    }
    fn delete(&self, attributes: &[(&str, &str)]) -> Result<(), String> {
        secrets::delete_exact(attributes).map_err(trouble)
    }
}

// Older archives, saved selections and --only use this name for
// keyring items that this version of Backup doesn't recognize.
const UNKNOWN_SECRET: &str = "A secret";

/// A secret of the keyring's, in a sealed backup.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Secret {
    label: String,
    attributes: Vec<(String, String)>,
    /// Base64.
    secret: String,
}

impl Secret {
    fn attrs(&self) -> Vec<(&str, &str)> {
        self.attributes.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
    }

    fn what(&self) -> &'static str {
        self.kept().map_or(UNKNOWN_SECRET, |k| k.what)
    }

    fn valid(&self) -> bool {
        let attrs = self.attrs();
        let mut names = std::collections::HashSet::new();
        !attrs.is_empty()
            && attrs.iter().all(|(k, _)| *k != "xdg:schema" && names.insert(*k))
            && !(attrs.contains(&("application", "olo")) && attrs.contains(&("purpose", "backup-key")))
            && !secrets::KEPT.iter().any(|k| attrs.len() > k.attributes.len() && k.attributes.iter().all(|a| attrs.contains(a)))
    }

    /// Which of Olo's it is, if one this Olo knows.
    fn kept(&self) -> Option<secrets::Kept> {
        secrets::KEPT.iter().copied().find(|k| k.attributes.len() == self.attributes.len() && k.attributes.iter().all(|(a, b)| self.attributes.iter().any(|(x, y)| x == a && y == b)))
    }
}

enum InstallError {
    /// The keyring's error, a whole sentence (`secrets::trouble`).
    Refused(String),
    /// The value here changed after the undo backup saved it.
    Moved,
    Uncertain { replaced: bool },
}

/// An incoming secret and the local value found before the undo backup.
struct Change<'a> {
    item: &'a Secret,
    before: Option<Zeroizing<Vec<u8>>>,
    incoming: Zeroizing<Vec<u8>>,
}

fn keyring_label(what: &str) -> &str {
    if what == UNKNOWN_SECRET { olo_kit::words::tr("Other secrets") } else { part_name(what) }
}

fn missed_key(what: &str) -> String {
    olo_kit::tr!("{}: Backup couldn’t save a copy from the login keyring first. Nothing was changed, since the import couldn’t be undone.", keyring_label(what))
}

/// Only the fixed explanations from `secrets::trouble` can appear in a
/// refusal. A service error can include a secret.
fn keyring_reason(why: &str) -> &'static str {
    use olo_kit::words::tr;
    ["The login keyring isn’t running.", "The login keyring is locked.", "The login keyring didn’t answer.", "There is no login keyring."]
        .into_iter()
        .map(tr)
        .find(|s| *s == why)
        .unwrap_or_else(|| tr("The login keyring reported an error."))
}

/// What to do about a keyring write that couldn't be confirmed. Where a
/// value was replaced, the whole undo backup is named only if `full_undo`
/// says its import is safe. Otherwise the note names the item's part, to
/// import alone.
fn uncertain_key(what: &str, replaced: bool, undo: Option<&Path>, full_undo: bool) -> String {
    let name = keyring_label(what);
    if !replaced {
        return olo_kit::tr!("{}: writing to the login keyring failed, and Backup couldn’t check whether the value was saved. Import the backup again once the login keyring answers.", name);
    }
    let undo = undo.expect("a replacement has an undo backup");
    if full_undo {
        return olo_kit::tr!("{}: writing to the login keyring failed, and Backup couldn’t check whether the value changed. Import “{}” to restore what was here before.", name, undo.display());
    }
    let part = part_of_secret(what);
    olo_kit::tr!(
        "{}: writing to the login keyring failed, and Backup couldn’t check whether the value changed. To restore what was here before, import “{}” with only {} checked.",
        name,
        undo.display(),
        keyring_label(&part)
    )
}

fn find_key(keyring: &dyn Keyring, attrs: &[(&str, &str)], what: &str) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
    keyring.find(attrs).map(|v| v.map(Zeroizing::new)).map_err(|e| format!("{} {}", missed_key(what), keyring_reason(&e)))
}

impl Change<'_> {
    fn replaced(&self) -> Option<&[u8]> {
        self.before.as_ref().map(|v| v.as_slice()).filter(|v| *v != self.incoming.as_slice())
    }
    /// Return true only if the import changed the value and rollback may need to undo it.
    fn install(&self, keyring: &dyn Keyring) -> Result<bool, InstallError> {
        let attrs = self.item.attrs();
        let now = keyring.find(&attrs).map_err(InstallError::Refused)?.map(Zeroizing::new);
        if now.as_ref() == Some(&self.incoming) {
            return Ok(false);
        }
        if now != self.before {
            return Err(InstallError::Moved);
        }
        match keyring.put_secret(&self.item.label, &attrs, self.replaced(), &self.incoming) {
            Ok(()) => Ok(true),
            Err(e) => {
                let uncertain = InstallError::Uncertain { replaced: self.replaced().is_some() };
                let Ok(after) = keyring.find(&attrs) else { return Err(uncertain) };
                let after = after.map(Zeroizing::new);
                if after.as_ref() == Some(&self.incoming) {
                    Ok(true)
                } else if after == self.before {
                    Err(InstallError::Refused(e))
                } else {
                    Err(uncertain)
                }
            }
        }
    }
}

impl Manifest {
    /// The files by app: (app, files, bytes), apps by name.
    pub fn groups(&self) -> Vec<(String, usize, u64)> {
        let mut groups: Vec<(String, usize, u64)> = Vec::new();
        for f in &self.files {
            let app = app_of(&f.path);
            match groups.iter_mut().find(|g| g.0 == app) {
                Some(g) => {
                    g.1 += 1;
                    g.2 += f.size;
                }
                None => groups.push((app, 1, f.size)),
            }
        }
        groups.sort_by_key(|g| g.0.to_lowercase());
        groups
    }

    /// What it holds, part by part (`Choice`): (part, files, bytes), by
    /// name; a sealed backup's secrets and Wi-Fi networks with the part
    /// they go with (one of their own: no files).
    pub fn parts(&self) -> Vec<(String, usize, u64)> {
        let mut parts = self.groups();
        for what in &self.secrets {
            let part = part_of_secret(what);
            if !parts.iter().any(|p| p.0 == part) {
                parts.push((part, 0, 0));
            }
        }
        parts.sort_by_key(|p| p.0.to_lowercase());
        parts
    }

    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// "Oct 27, 2026, 2:20 AM" (or as written, if it can't be read).
    pub fn created_text(&self) -> String {
        self.created.parse::<jiff::Timestamp>().map(|t| olo_kit::when::full(t.as_second(), olo_kit::when::twenty_four_hour())).unwrap_or_else(|_| self.created.clone())
    }

    /// Sealed with a passphrase (asked for before importing).
    pub fn needs_passphrase(&self) -> bool {
        self.sealed.as_ref().is_some_and(|s| s.with == "passphrase")
    }

    /// Made on another computer (or by another person) than `here`.
    pub fn from_elsewhere(&self, here: &Origin) -> bool {
        self.from.as_ref().is_some_and(|f| f.computer != here.computer)
    }
}

/// The saved Wi-Fi networks, as a part of a backup (`Choice`).
pub const WIFI_PART: &str = "Wi-Fi Networks";
const WIFI_SECRET: &str = "Wi-Fi networks";

// The manifest used to store this label in the exporter's language.
const LEGACY_WIFI_SECRETS: &[&str] =
    &["WLAN-Netze", "Redes Wi-Fi", "Réseaux Wi-Fi", "Wi-Fi नेटवर्क", "Reti Wi-Fi", "Wi-Fiネットワーク", "Wi-Fi 네트워크", "Wifinetwerken", "Сети Wi-Fi", "Wi-Fi 网络", "Wi-Fi 網路"];

/// The part of a backup a secret of the keyring's goes with (by what
/// it is, `Kept::what`): Telegram's sign-in with Telegram, the rest
/// with what they open (Token Manager's key with its accounts), or one
/// of their own (GitHub).
fn part_of_secret(what: &str) -> String {
    match what {
        "Telegram sign-in" => "Telegram".into(),
        WIFI_SECRET => WIFI_PART.into(),
        w => w.into(),
    }
}

/// Older releases group both vaults and their key under the stored name.
pub fn part_name(part: &str) -> &str {
    if part == secrets::POOL_KEY.what { "Token Manager" } else { part }
}

/// The unrestricted default, or the parts chosen from a particular list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Choice {
    All,
    Only(std::collections::BTreeSet<String>),
}

impl Choice {
    /// Everything.
    pub fn all() -> Choice {
        Choice::All
    }

    fn selected(parts: impl IntoIterator<Item = String>) -> Choice {
        Choice::Only(parts.into_iter().collect())
    }

    pub fn has(&self, part: &str) -> bool {
        match self {
            Choice::All => true,
            Choice::Only(parts) => parts.contains(part),
        }
    }

    /// Only `wanted` (as the parts are named, in any case) of `parts`;
    /// an error names those that aren't parts, and the parts.
    pub fn only(wanted: &[String], parts: &[String]) -> Result<Choice, String> {
        let found = |w: &String| {
            let name = w.trim();
            let unique = |matches: &dyn Fn(&str) -> bool| {
                let mut matches = parts.iter().filter(|p| matches(p));
                let first = matches.next()?;
                matches.next().is_none().then_some(first)
            };
            let exact = parts.iter().find(|p| p.as_str() == name);
            exact.or_else(|| unique(&|p| part_name(p) == name)).or_else(|| unique(&|p| p.eq_ignore_ascii_case(name) || part_name(p).eq_ignore_ascii_case(name)))
        };
        let unknown: Vec<&String> = wanted.iter().filter(|w| found(w).is_none()).collect();
        if !unknown.is_empty() {
            let names = parts.iter().map(|p| part_name(p)).collect::<Vec<_>>().join(", ");
            return Err(olo_kit::tr!("not parts of it: {}; its parts are {}", unknown.iter().map(|u| format!("“{u}”")).collect::<Vec<_>>().join(", "), names));
        }
        Ok(Choice::selected(wanted.iter().filter_map(found).cloned()))
    }

    pub fn set(&mut self, part: &str, on: bool) {
        if let Choice::Only(parts) = self {
            if on {
                parts.insert(part.to_owned());
            } else {
                parts.remove(part);
            }
        }
    }
}

/// This computer's parts, as an export holds them: (part, files, bytes),
/// by name; the secrets' parts without files of their own (GitHub) and
/// the Wi-Fi networks go only in a sealed backup. Walks the settings'
/// folders: on a worker.
pub fn parts_here(roots: &[(&'static str, PathBuf)], system: &dyn System) -> Vec<(String, usize, u64)> {
    parts_checked(roots, system).unwrap_or_default()
}

/// List this computer's parts, or explain why Backup cannot read them.
pub fn parts_checked(roots: &[(&'static str, PathBuf)], system: &dyn System) -> Result<Parts, String> {
    parts_with(roots, system, &Disk)
}

fn parts_with(roots: &[(&'static str, PathBuf)], system: &dyn System, disk: &dyn Lookup) -> Result<Parts, String> {
    refuse(overlap_with(roots, disk))?;
    let mut parts = Vec::new();
    for (name, path) in collect(roots, &Protected::new(roots, disk)?)? {
        let size = std::fs::metadata(&path).map_or(0, |m| m.len());
        add_to(&mut parts, app_of(&name), size);
    }
    if let Ok(Some(tuning)) = system.tuning() {
        add_to(&mut parts, POWER_PART.into(), tuning.len() as u64);
    }
    for k in secrets::KEPT.iter().filter(|k| **k != secrets::SECRETS_KEY) {
        let part = part_of_secret(k.what);
        if !parts.iter().any(|p| p.0 == part) {
            parts.push((part, 0, 0));
        }
    }
    parts.push((WIFI_PART.into(), 0, 0));
    parts.sort_by_key(|p| p.0.to_lowercase());
    Ok(parts)
}

fn add_to(parts: &mut Vec<(String, usize, u64)>, part: String, bytes: u64) {
    match parts.iter_mut().find(|g| g.0 == part) {
        Some(g) => {
            g.1 += 1;
            g.2 += bytes;
        }
        None => parts.push((part, 1, bytes)),
    }
}

/// Which app a backed-up file belongs to, for the summary.
fn app_of(path: &str) -> String {
    // A file named for either spelling belongs with the vaults. Otherwise
    // an export could list two parts that the same --only would select.
    let name = file_group(path);
    let stored = secrets::POOL_KEY.what;
    if name.eq_ignore_ascii_case(stored) || name.eq_ignore_ascii_case(part_name(stored)) { stored.into() } else { name }
}

fn file_group(path: &str) -> String {
    if path == GPUS {
        return POWER_PART.into();
    }
    let rel = path.split_once('/').map_or(path, |(_, r)| r);
    for part in rel.split('/') {
        let stem = part.split('.').next().unwrap_or(part);
        match stem {
            "olo" | "tabula" | "" => continue,
            "app_server" | "updates" => return olo_kit::words::tr("Desktop (Preferences)").into(),
            "signatures" => return "Viewer".into(),
            "desktop" => return "Tracker".into(),
            "palette" => return "Palette".into(),
            "pool" | "pool-later" => return secrets::POOL_KEY.what.into(),
            // (One part with its password's: `--only "Remote Desktop"`
            // takes both.)
            "remote-desktop" => return secrets::REMOTE_DESKTOP.what.into(),
            _ => {}
        }
        if let Some((name, _)) = olo_xdg::apps::our_app(stem) {
            return name.into();
        }
        let mut name = stem.replace(['-', '_'], " ");
        if let Some(first) = name.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        return name;
    }
    "Other".into()
}

/// The directories a backup holds, by their name in it.
pub fn roots() -> Vec<(&'static str, PathBuf)> {
    vec![("config", olo_kit::config_dir()), ("state", olo_kit::state_dir())]
}

type Identity = (u64, u64);

trait Lookup {
    fn identity(&self, path: &Path) -> io::Result<Identity> {
        use std::os::unix::fs::MetadataExt;
        let m = path.metadata()?;
        Ok((m.dev(), m.ino()))
    }

    fn entries(&self, path: &Path) -> io::Result<std::fs::ReadDir> {
        std::fs::read_dir(path)
    }
}

struct Disk;
impl Lookup for Disk {}

/// The folders as `Files` lists them, and whether that can't be done with
/// `folder`: what is in it isn't found then, though it may be opened. (One that
/// isn't there has nothing in it.)
struct Listed<'a> {
    files: &'a dyn Files,
    folder: Option<&'a Path>,
    closed: std::cell::Cell<bool>,
}
impl Lookup for Listed<'_> {
    fn entries(&self, path: &Path) -> io::Result<std::fs::ReadDir> {
        let entries = self.files.list(path);
        if Some(path) == self.folder {
            self.closed.set(entries.as_ref().is_err_and(|e| e.kind() != io::ErrorKind::NotFound));
        }
        entries
    }
}

/// An import file name relative to its held parent directory.
pub struct Destination {
    path: PathBuf,
    parent: File,
    locked: bool,
}

impl Drop for Destination {
    fn drop(&mut self) {
        // A child between fork and exec can still have the directory open.
        if self.locked {
            let _ = self.parent.unlock();
        }
    }
}

impl Destination {
    fn open(root: &Path, path: &Path, create: bool) -> io::Result<Self> {
        let relative = path.strip_prefix(root).map_err(|_| io::ErrorKind::InvalidInput)?;
        let name = relative.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let mut directory = open_root(root, create)?;
        for part in relative.parent().ok_or(io::ErrorKind::InvalidInput)?.components() {
            let Component::Normal(part) = part else { return Err(io::ErrorKind::InvalidInput.into()) };
            directory = open_directory_at(&directory, part, create)?;
        }
        // Keep the descriptor alive across reads, draft creation and
        // publication so those paths resolve in the checked directory.
        Ok(Self { path: stage_contents(&directory).join(name), parent: directory, locked: false })
    }

    /// Whether `path` under `root` still goes into this folder. Another may
    /// have been put in its place since.
    fn is_at(&self, root: &Path, path: &Path) -> io::Result<bool> {
        match Self::open(root, path, false) {
            Ok(there) => Ok(folder_id(&there.parent)? == folder_id(&self.parent)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// The folder that `dest` goes into, the list of command shortcuts or the
/// desktop's settings, locked for as long as it is open. app_server locks it
/// too as it puts a list of its own there, or takes an earlier version's out of
/// the settings, and looks first for a file that was restored since it read
/// them (`desktop.rs`). Another folder may have its name once this has waited:
/// whoever goes by this one looks for that ([`Destination::is_at`]). On a disk
/// that can't lock a folder it is open and no more.
///
/// The import has the `state` folder locked. If that is the one there by now,
/// this is an error: it would wait for its own lock, and for good.
fn hold_config_folder(files: &dyn Files, root: &Path, dest: &Path, state: &File, cancel: &AtomicBool) -> io::Result<Destination> {
    let mut into = Destination::open(root, dest, true)?;
    if folder_id(&into.parent)? == folder_id(state)? {
        return Err(io::Error::from_raw_os_error(libc::EDEADLK));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match files.lock_folder(&into.parent, dest) {
            Ok(()) => into.locked = true,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if cancel.load(Ordering::Relaxed) || !into.is_at(root, dest)? {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if std::time::Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(e) if olo_protocol::shortcuts::cannot_lock(&e) => tracing::warn!("backup: the folder of {} can't be locked: {e}", dest.display()),
            Err(error) => return Err(error),
        }
        break;
    }
    Ok(into)
}

/// Which folder is open, whatever has its name by now.
fn folder_id(folder: &File) -> io::Result<Identity> {
    folder.metadata().map(|m| (m.dev(), m.ino()))
}

fn open_root(root: &Path, create: bool) -> io::Result<File> {
    let name = root.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = root.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if create {
        std::fs::create_dir_all(parent)?;
    }
    let above = File::options().read(true).custom_flags(libc::O_DIRECTORY).open(parent)?;
    open_directory_at(&above, name, create)
}

fn open_directory_at(parent: &File, name: &OsStr, create: bool) -> io::Result<File> {
    let name = CString::new(name.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let open = || {
        // SAFETY: the directory descriptor and the single component stay live.
        let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new descriptor owned by this call.
        Ok(unsafe { File::from_raw_fd(fd) })
    };
    match open() {
        Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
            // SAFETY: the directory descriptor and the single component stay live.
            if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(e);
                }
            }
            open()
        }
        result => result,
    }
}

/// The files an import writes, removes and reads back, and Token Manager's
/// store lock (tests fail chosen calls; this computer's disk otherwise).
pub trait Files: Sync {
    /// Wait for the disk to record a newly published file name.
    fn sync_parent(&self, dir: &Path) -> io::Result<()> {
        sync_directory(dir)
    }
    /// (Into the folder that is `held`, if there is one, and no other.
    /// `Interrupted`: another is in its place now, and nothing was written.)
    fn write(&self, root: &Path, dest: &Path, held: Option<&Destination>, bytes: &[u8], mode: u32) -> io::Result<()> {
        let Some(held) = held else { return write_atomic(&Destination::open(root, dest, true)?.path, dest, bytes, mode) };
        let draft = drafted(&held.path, bytes, mode)?;
        if held.is_at(root, dest)? { publish(draft, &held.path, dest) } else { Err(io::ErrorKind::Interrupted.into()) }
    }
    fn remove(&self, root: Option<&Path>, path: &Path) -> io::Result<()> {
        match root {
            Some(root) => std::fs::remove_file(&Destination::open(root, path, false)?.path),
            None => std::fs::remove_file(path),
        }
    }
    /// What is at `path`: a link itself, not what it leads to.
    fn look(&self, path: &Path) -> io::Result<Metadata> {
        path.symlink_metadata()
    }
    /// What is in a folder, to look through it for a backup.
    fn list(&self, folder: &Path) -> io::Result<std::fs::ReadDir> {
        std::fs::read_dir(folder)
    }
    /// The regular file at `path` (`open_regular`), to `read`.
    fn open(&self, path: &Path) -> io::Result<File> {
        open_regular(path)
    }
    fn read(&self, _path: &Path, mut file: File) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
    /// Whether `dest` already holds what `write` would leave there
    /// (`same_file`), so an import can leave it alone.
    fn same(&self, root: &Path, dest: &Path, held: Option<&Destination>, bytes: &[u8], mode: u32) -> bool {
        held.map_or_else(|| Destination::open(root, dest, false).is_ok_and(|there| same_file(&there.path, bytes, mode)), |held| same_file(&held.path, bytes, mode))
    }
    /// An `flock` on `path`, held while the file it returns is open.
    fn lock(&self, path: &Path) -> io::Result<std::fs::File> {
        lock_file(path)
    }
    /// Try to take the import or Passwords lock without waiting.
    fn try_lock(&self, file: &File) -> Result<(), std::fs::TryLockError> {
        file.try_lock()
    }
    /// An `flock` on the open `folder` that `dest` goes into.
    fn lock_folder(&self, folder: &File, _dest: &Path) -> io::Result<()> {
        match folder.try_lock() {
            Ok(()) => Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
    /// `from` renamed `to`, never over anything there (`rename_new`).
    fn rename_new(&self, from: &Path, to: &Path, _shown: &Path) -> io::Result<()> {
        rename_noreplace(from, to)
    }
}

impl Files for Disk {}

/// Refuse the move if the file system cannot reserve the new name
/// atomically. Unlinking after a hard link could delete a replacement.
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if tests::NO_RENAME.get() {
        return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
    }
    use std::os::unix::ffi::OsStrExt as _;
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::other("a name with a NUL in it"));
    let (from_c, to_c) = (c(from)?, c(to)?);
    // SAFETY: two NUL-terminated paths of our own.
    if unsafe { libc::renameat2(libc::AT_FDCWD, from_c.as_ptr(), libc::AT_FDCWD, to_c.as_ptr(), libc::RENAME_NOREPLACE) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Whether `path` is a regular file of this user's own, with no other
/// name (not a link, nor a hard link's), holding exactly `bytes`, with
/// `mode`'s permission bits and no setuid, setgid or sticky bit: what
/// writing it would leave. A file that can't be read, or anything that
/// differs, is written as usual.
fn same_file(path: &Path, bytes: &[u8], mode: u32) -> bool {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // (O_NONBLOCK: a pipe there can't hold the import up.)
    let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) else { return false };
    // SAFETY: geteuid has no preconditions and can't fail.
    let me = unsafe { libc::geteuid() };
    let mut held = Zeroizing::new(Vec::new());
    file.metadata().is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.uid() == me && m.mode() & 0o7777 == mode & 0o777 && m.len() == bytes.len() as u64)
        && (&file).take(bytes.len() as u64 + 1).read_to_end(&mut held).is_ok()
        && held.as_slice() == bytes
}

/// A folder overlap or path alias that prevents Backup from telling files apart.
#[derive(Clone, Debug)]
pub enum Overlap {
    Same(PathBuf),
    Nested { inner: PathBuf, outer: PathBuf },
    Alias { alias: PathBuf, protected: PathBuf },
}

impl Overlap {
    pub fn message(&self) -> String {
        match self {
            Self::Same(path) => olo_kit::tr!("Olo’s settings and state folders are the same place ({}), so Backup can’t tell their files apart. No files were read or written.", path.display()),
            Self::Nested { inner, outer } => {
                olo_kit::tr!("Olo’s settings and state folders overlap ({} is inside {}), so Backup can’t tell their files apart. No files were read or written.", inner.display(), outer.display())
            }
            Self::Alias { alias, protected } => {
                olo_kit::tr!("Two paths reach the same protected file or folder ({} is the same as {}), so Backup can’t tell them apart. Nothing was written.", alias.display(), protected.display())
            }
        }
    }
}

fn cancelled_message() -> String {
    olo_kit::tr!("{}.", olo_kit::words::tr("Canceled"))
}

fn unreadable(path: &Path, error: io::Error) -> io::Error {
    let why = match error.kind() {
        io::ErrorKind::PermissionDenied => olo_kit::tr!("{} can’t be read: permission denied.", olo_kit::tr!("“{}”", path.display())),
        io::ErrorKind::IsADirectory => olo_kit::tr!("{} is a folder.", olo_kit::tr!("“{}”", path.display())),
        _ => olo_kit::tr!("{} couldn’t be read: {}", olo_kit::tr!("“{}”", path.display()), error),
    };
    io::Error::new(error.kind(), why)
}

fn write_error(path: &Path, home: &str, error: &io::Error, pool: bool) -> String {
    let name = crate::terminal::tilde(path, Path::new(home));
    match error.kind() {
        io::ErrorKind::PermissionDenied => olo_kit::tr!("You don’t have permission to change “{}”.", name),
        io::ErrorKind::ReadOnlyFilesystem => olo_kit::tr!("“{}” is on a read-only disk.", name),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => olo_kit::tr!("There isn’t enough room on the disk for “{}”.", name),
        io::ErrorKind::IsADirectory => olo_kit::tr!("{} is a folder.", olo_kit::tr!("“{}”", name)),
        io::ErrorKind::NotFound => olo_kit::tr!("The folder “{}” can’t be found.", crate::terminal::tilde(path.parent().unwrap_or(path), Path::new(home))),
        _ if pool => olo_kit::tr!("Token Manager: “{}” couldn’t be written: {}", name, error),
        _ => olo_kit::tr!("{} couldn’t be written: {}", olo_kit::tr!("“{}”", name), error),
    }
}

/// A root split into its nearest existing path and remaining missing names.
struct Place<'a> {
    existing: PathBuf,
    id: Identity,
    missing: &'a Path,
}

impl<'a> Place<'a> {
    fn resolve(path: &'a Path, disk: &dyn Lookup) -> io::Result<Self> {
        for parent in path.ancestors() {
            match parent.canonicalize() {
                Ok(existing) => {
                    let id = disk.identity(&existing)?;
                    return Ok(Self { existing, id, missing: path.strip_prefix(parent).unwrap() });
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound && parent.file_name().is_some() => match parent.symlink_metadata() {
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err),
                    Ok(_) => return Err(e),
                },
                Err(e) => return Err(e),
            }
        }
        Err(io::ErrorKind::InvalidInput.into())
    }

    fn path(&self) -> PathBuf {
        if self.missing.as_os_str().is_empty() { self.existing.clone() } else { self.existing.join(self.missing) }
    }

    fn contains(&self, other: &Self, disk: &dyn Lookup) -> io::Result<bool> {
        if self.id == other.id {
            return Ok(other.missing.starts_with(self.missing));
        }
        if self.missing.as_os_str().is_empty() {
            for parent in other.existing.ancestors().skip(1) {
                if disk.identity(parent).map_err(|e| unreadable(parent, e))? == self.id {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// Check both roots for overlap without listing either folder.
pub fn overlap(roots: &[(&'static str, PathBuf)]) -> io::Result<Option<Overlap>> {
    overlap_with(roots, &Disk)
}

fn overlap_with(roots: &[(&'static str, PathBuf)], disk: &dyn Lookup) -> io::Result<Option<Overlap>> {
    let [(_, config), (_, state)] = roots else { return Err(io::ErrorKind::InvalidInput.into()) };
    let a = Place::resolve(config, disk).map_err(|e| unreadable(config, e))?;
    let b = Place::resolve(state, disk).map_err(|e| unreadable(state, e))?;
    let config = a.path();
    let state = b.path();
    Ok(if config == state || (a.id == b.id && a.missing == b.missing) {
        Some(Overlap::Same(config))
    } else if config.starts_with(&state) || b.contains(&a, disk)? {
        Some(Overlap::Nested { inner: config, outer: state })
    } else if state.starts_with(&config) || a.contains(&b, disk)? {
        Some(Overlap::Nested { inner: state, outer: config })
    } else {
        None
    })
}

/// Check both roots and return refusal text for the CLI or backup worker.
pub fn check_roots(roots: &[(&'static str, PathBuf)]) -> Result<(), String> {
    refuse(overlap(roots))
}

fn refuse(result: io::Result<Option<Overlap>>) -> Result<(), String> {
    match result {
        Ok(None) => Ok(()),
        Ok(Some(issue)) => Err(issue.message()),
        Err(e) => Err(e.to_string()),
    }
}

/// Files and folders that Backup must recognise under a second name.
struct Protected<'a> {
    disk: &'a dyn Lookup,
    paths: std::collections::HashMap<Identity, PathBuf>,
}

impl<'a> Protected<'a> {
    fn new(roots: &[(&'static str, PathBuf)], disk: &'a dyn Lookup) -> Result<Self, String> {
        let mut protected = Self { disk, paths: Default::default() };
        let names = LEFT_OUT.iter().copied().chain(VAULTS.iter().map(|(name, _)| *name)).chain(["config/app_server.json"]);
        let paths = names.filter_map(|name| target(roots, Path::new(name)));
        let mut parents = Vec::new();
        for (_, path) in roots {
            let place = Place::resolve(path, disk).map_err(|e| unreadable(path, e).to_string())?;
            if place.missing.as_os_str().is_empty() {
                protected.check(path, place.id)?;
                protected.paths.insert(place.id, path.clone());
            } else {
                parents.push(place);
            }
        }
        for path in paths {
            if let Some(id) = protected.existing(&path)? {
                protected.check(&path, id)?;
                protected.paths.insert(id, path);
            }
        }
        for parent in parents {
            protected.paths.entry(parent.id).or_insert(parent.existing);
        }
        Ok(protected)
    }

    fn existing(&self, path: &Path) -> Result<Option<Identity>, String> {
        match self.disk.identity(path) {
            Ok(id) => Ok(Some(id)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => match path.symlink_metadata() {
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(unreadable(path, err).to_string()),
                Ok(_) => Err(unreadable(path, e).to_string()),
            },
            Err(e) => Err(unreadable(path, e).to_string()),
        }
    }

    fn check(&self, path: &Path, id: Identity) -> Result<(), String> {
        if let Some(protected) = self.paths.get(&id)
            && protected != path
        {
            return Err(Overlap::Alias { alias: path.to_owned(), protected: protected.clone() }.message());
        }
        Ok(())
    }

    fn check_target(&self, roots: &[(&'static str, PathBuf)], name: &Path) -> Result<(), String> {
        if let Some(path) = target(roots, name) {
            for parent in path.ancestors().take(name.components().count() - 1) {
                if let Some(id) = self.existing(parent)? {
                    self.check(parent, id)?;
                }
            }
        }
        Ok(())
    }
}

/// Where automatic backups go (left out of backups themselves).
fn backups_dir(roots: &[(&'static str, PathBuf)]) -> Option<PathBuf> {
    roots.iter().find(|(n, _)| *n == "state").map(|(_, d)| d.join("backups"))
}

/// A name in a backup that is never backed up nor put back (`LEFT_OUT`).
fn left_out(name: &str) -> bool {
    LEFT_OUT.iter().any(|l| name == *l || name.strip_prefix(l).is_some_and(|rest| rest.starts_with('/')))
}

/// Every regular file under the roots: (name in the backup, path).
fn collect(roots: &[(&'static str, PathBuf)], protected: &Protected<'_>) -> Result<Vec<(String, PathBuf)>, String> {
    collect_noting(roots, protected, &AtomicBool::new(false), |_, _| {})
}

fn collect_noting(roots: &[(&'static str, PathBuf)], protected: &Protected<'_>, cancel: &AtomicBool, mut skipped: impl FnMut(&Path, io::Error)) -> Result<Vec<(String, PathBuf)>, String> {
    let stamp = |d: &Path| {
        d.metadata().map(|m| {
            let (id, changed) = version(&m);
            (id, changed, m.mtime(), m.mtime_nsec())
        })
    };
    let changed = || io::Error::other(olo_kit::words::tr("the item changed while it was read").to_string());
    // Passwords can create a missing config folder to take its lock
    // after the alias check. Hold both roots through the whole walk,
    // keeping the original identity of each one that existed then.
    let mut held = Vec::with_capacity(roots.len());
    for (_, dir) in roots {
        let original = protected.paths.iter().find_map(|(id, path)| (path == dir).then_some(*id));
        let folder = match File::options().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY).open(dir) {
            Ok(folder) => folder,
            Err(e) if original.is_none() && e.kind() == io::ErrorKind::NotFound => {
                held.push(None);
                continue;
            }
            Err(e) => return Err(unreadable(dir, e).to_string()),
        };
        let id = folder_id(&folder).map_err(|e| unreadable(dir, e).to_string())?;
        if original.is_some_and(|before| before != id) {
            return Err(unreadable(dir, changed()).to_string());
        }
        protected.check(dir, id)?;
        held.push(Some((id, folder)));
    }
    let mut out = Vec::new();
    for ((name, dir), root) in roots.iter().zip(&held) {
        let mut stack = vec![(dir.clone(), root.as_ref().map(|(id, _)| *id), false)];
        while let Some((d, expected, retry)) = stack.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err(cancelled_message());
            }
            let before = stamp(&d);
            let mut entries = match protected.disk.entries(&d) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound && expected.is_none() => continue,
                Err(e) => {
                    skipped(&d, e);
                    continue;
                }
            };
            let before = before.map_err(|e| unreadable(&d, e).to_string())?;
            // A second look must stay in the folder we checked for aliases.
            if expected != Some(before.0) {
                return Err(unreadable(&d, changed()).to_string());
            }
            let (files, folders) = (out.len(), stack.len());
            let mut missed = Vec::new();
            for entry in entries.by_ref() {
                if cancel.load(Ordering::Relaxed) {
                    return Err(cancelled_message());
                }
                let e = match entry {
                    Ok(e) => e,
                    Err(e) => {
                        missed.push((d.clone(), e));
                        continue;
                    }
                };
                let path = e.path();
                let Ok(rel) = path.strip_prefix(dir) else { continue };
                let Some(rel) = rel.to_str() else {
                    tracing::info!("backup: skipping {}: the name is not valid UTF-8", path.display());
                    continue;
                };
                let named = format!("{name}/{rel}");
                if left_out(&named) {
                    continue;
                }
                let t = match e.file_type() {
                    Ok(t) => t,
                    Err(e) => {
                        missed.push((path, e));
                        continue;
                    }
                };
                let file = e.file_name().to_string_lossy().into_owned();
                // Half-written files (atomic saves in progress).
                if !t.is_dir() && (!t.is_file() || file.ends_with(".saving") || file.ends_with(".tmp") || file.ends_with(".partial")) {
                    continue;
                }
                let id = match protected.disk.identity(&path) {
                    Ok(id) => id,
                    Err(e) => {
                        missed.push((path, e));
                        continue;
                    }
                };
                protected.check(&path, id)?;
                if t.is_dir() {
                    stack.push((path, Some(id), false));
                } else {
                    out.push((named, path));
                }
            }
            // An atomic save can move a name past the end of a Btrfs
            // listing. Discard this folder's results and try it once
            // more. A busy folder mustn't delay the others indefinitely.
            let after = stamp(&d).map_err(|e| unreadable(&d, e).to_string())?;
            if after.0 != before.0 {
                return Err(unreadable(&d, changed()).to_string());
            }
            if before != after {
                if !retry {
                    out.truncate(files);
                    stack.truncate(folders);
                    stack.push((d, Some(before.0), true));
                    continue;
                }
                skipped(&d, changed());
            }
            for (path, error) in missed {
                skipped(&path, error);
            }
        }
    }
    // A root already listed can be replaced while we walk the other.
    for ((_, dir), root) in roots.iter().zip(&held) {
        if let Some((id, _)) = root
            && protected.disk.identity(dir).map_err(|e| unreadable(dir, e).to_string())? != *id
        {
            return Err(unreadable(dir, changed()).to_string());
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("random bytes");
    b
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

/// The key a passphrase makes with `salt`.
fn passphrase_key(passphrase: &str, salt: &[u8], m_kib: u32, passes: u32) -> Result<Zeroizing<[u8; 32]>, String> {
    let params = argon2::Params::new(m_kib, passes, 1, Some(32)).map_err(|e| e.to_string())?;
    let mut key = Zeroizing::new([0u8; 32]);
    argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params).hash_password_into(passphrase.as_bytes(), salt, key.as_mut()).map_err(|e| e.to_string())?;
    Ok(key)
}

/// `plain` sealed: the header, then each `CHUNK` sealed with its number
/// and whether it's the last (so pieces can't be dropped, moved or cut
/// off the end unnoticed).
fn seal(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let prefix = random::<16>();
    let mut out = SEAL_MAGIC.to_vec();
    out.push(SEAL_FORMAT);
    out.extend_from_slice(&prefix);
    let cipher = XChaCha20Poly1305::new(key.into());
    let pieces: Vec<&[u8]> = if plain.is_empty() { vec![&[]] } else { plain.chunks(CHUNK).collect() };
    let n = pieces.len();
    for (i, piece) in pieces.into_iter().enumerate() {
        let (nonce, aad) = piece_nonce(&prefix, i as u64, i + 1 == n);
        out.extend(cipher.encrypt(&XNonce::from(nonce), Payload { msg: piece, aad: &aad }).expect("sealing"));
    }
    out
}

fn piece_nonce(prefix: &[u8; 16], i: u64, last: bool) -> ([u8; 24], [u8; 6]) {
    let mut nonce = [0u8; 24];
    nonce[..16].copy_from_slice(prefix);
    nonce[16..].copy_from_slice(&i.to_be_bytes());
    let mut aad = [0u8; 6];
    aad[..4].copy_from_slice(SEAL_MAGIC);
    aad[4] = SEAL_FORMAT;
    aad[5] = last as u8;
    (nonce, aad)
}

/// `seal` undone; an error if any of it was changed, or the key is
/// another's.
fn unseal(key: &[u8; 32], sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
    let damaged = || olo_kit::words::tr("The backup is damaged.").to_string();
    if sealed.len() < 5 + 16 + 16 || &sealed[..4] != SEAL_MAGIC || sealed[4] != SEAL_FORMAT {
        return Err(damaged());
    }
    let prefix: [u8; 16] = sealed[5..21].try_into().map_err(|_| damaged())?;
    let cipher = XChaCha20Poly1305::new(key.into());
    let mut out = Zeroizing::new(Vec::with_capacity(sealed.len()));
    let pieces: Vec<&[u8]> = sealed[21..].chunks(CHUNK + 16).collect();
    let n = pieces.len();
    for (i, piece) in pieces.into_iter().enumerate() {
        let (nonce, aad) = piece_nonce(&prefix, i as u64, i + 1 == n);
        let plain = cipher
            .decrypt(&XNonce::from(nonce), Payload { msg: piece, aad: &aad })
            .map_err(|_| if i == 0 { olo_kit::words::tr("That isn’t the backup’s password.").to_string() } else { damaged() })?;
        out.extend_from_slice(&plain);
    }
    Ok(out)
}

/// Progress: (bytes done, bytes in all).
pub type Progress<'a> = &'a dyn Fn(u64, u64);

/// Write a backup of `roots` to `dest` (atomically), sealed as `how`
/// says; a sealed one takes the keyring's secrets along. `here` is this
/// computer (`Origin::here`).
#[cfg(test)]
pub fn export(roots: &[(&'static str, PathBuf)], dest: &Path, how: &Seal, here: &Here, progress: Progress, cancel: &AtomicBool) -> Result<Manifest, String> {
    export_only(roots, dest, how, here, &Choice::all(), progress, cancel)
}

/// [`export`], of the parts `choice` has.
pub fn export_only(roots: &[(&'static str, PathBuf)], dest: &Path, how: &Seal, here: &Here, choice: &Choice, progress: Progress, cancel: &AtomicBool) -> Result<Manifest, String> {
    write_backup(roots, (dest, dest), how, here, Include::Parts(choice), progress, cancel).map(|(m, _)| m)
}

/// What to include in an export, or what an undo backup must save first.
#[derive(Clone, Copy)]
enum Include<'a> {
    Parts(&'a Choice),
    Undo(&'a [&'a Path], &'a [Change<'a>]),
}

/// Token Manager's pair as an undo backup holds it: each file's SHA-256 and
/// mode, in [`POOL_PAIR`]'s order; None where it wasn't here.
type SavedFile = Option<([u8; 32], u32)>;
type PairSaved = [SavedFile; 2];

#[derive(Default)]
struct SavedVaults {
    pool: PairSaved,
    passwords: SavedFile,
    undo_key: Option<UndoKey>,
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes).into()
}

fn write_backup(
    roots: &[(&'static str, PathBuf)],
    (dest, shown): (&Path, &Path),
    how: &Seal,
    here: &Here,
    include: Include,
    progress: Progress,
    cancel: &AtomicBool,
) -> Result<(Manifest, SavedVaults), String> {
    let all = Choice::all();
    let choice = match include {
        Include::Parts(choice) => choice,
        Include::Undo(..) => &all,
    };
    check_roots(roots)?;
    let keyring = here.keyring;
    let mut files = Vec::new();
    let mut data: Vec<(String, Zeroizing<Vec<u8>>, u32)> = Vec::new();
    // (The pool's pair found and read under its store's lock, taken before
    // the files are looked for: never one file of it as it was before a
    // save that moves rows between them and the other after, nor a sidecar
    // that save made missed; Astra's and Neon's third reviews, 2026-11-29,
    // #17 and #6.)
    // Check for aliases before creating pool.lock. Find the pool files again
    // under the lock so a concurrent save cannot split the pair.
    let with_pool = choice.has(&app_of(POOL_PAIR[0]));
    if with_pool
        && let Some(lock) = target(roots, Path::new("config/pool.lock"))
        && !lock.try_exists().map_err(|e| unreadable(&lock, e).to_string())?
    {
        collect_noting(roots, &Protected::new(roots, &Disk)?, cancel, |_, _| {})?;
    }
    let pool_held = with_pool.then(|| pool_lock(roots, here.files));
    let open = |files: &dyn Files, name: &str, path: &Path| {
        if matches!(include, Include::Undo(..)) {
            let (root, _) = import_target(roots, Path::new(name)).ok_or(io::ErrorKind::InvalidInput)?;
            files.open(&Destination::open(root, path, false)?.path)
        } else {
            files.open(path)
        }
    };
    let read = |files: &dyn Files, name: &str, path: &Path| read_with_mode(files, path, open(files, name, path)?);
    // The command shortcuts belong with the settings beside them. Those may
    // say which layout the commands' keys were recorded on, and an earlier
    // version's commands are in the settings themselves until app_server puts
    // them in their own file. Hold a copy of `commands.json` open while
    // reading the settings. An unchanged file at the same path means the two
    // were there together. If the name changed, read both again. A program
    // that keeps replacing the list or writing into the open settings can
    // keep export trying until it stops or the person cancels.
    //
    // A `commands.json` hides commands in the settings from app_server, also
    // one that isn't exported. The settings go without them then: an import
    // would take them for the only ones. So a look at that name counts only
    // while the settings that were opened are the ones there, and once they are
    // read it must still say the same. If a lookup fails, only a successful
    // read of the list lets us leave out the hidden commands. A simultaneous
    // replacement can then go undetected.
    let look = |name: &str| {
        let Some(path) = target(roots, Path::new(name)) else { return Ok(None) };
        match here.files.look(&path) {
            Ok(there) => Ok(Some(there)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(unreadable(&path, e).to_string()),
        }
    };
    let there = |name: &str| look(name).ok().flatten();
    // (A link hides them, and a file that can't be read. A folder doesn't: so
    // it is for app_server.)
    let hides = |list: &Option<Metadata>| list.as_ref().is_some_and(|m| !m.is_dir());
    let regular = |there: Option<Metadata>| there.filter(Metadata::is_file).map(|m| version(&m));
    let folder = target(roots, Path::new(SETTINGS));
    let chosen = [SETTINGS, COMMANDS].map(|name| choice.has(&app_of(name)));
    let (mut in_backup, mut there_once) = (false, false);
    let (found, mut commands, mut settings, without, mut skipped) = loop {
        let looks = Listed { files: here.files, folder: folder.as_deref().and_then(Path::parent), closed: Default::default() };
        // (One look says both that they are there and which they are: a link
        // may go before the next.)
        let before = [SETTINGS, COMMANDS].map(there);
        there_once |= before[0].is_some();
        let before = before.map(regular);
        let mut skipped = Vec::new();
        let found = collect_noting(roots, &Protected::new(roots, &looks)?, cancel, |p, e| skipped.push(unreadable(p, e).to_string()))?;
        let closed = looks.closed.get();
        let at = |name: &str| found.iter().find(|(n, _)| n == name).map(|(_, path)| path);
        // (They belong in it also where they went before the folder was
        // looked through.)
        in_backup |= at(SETTINGS).is_some() || !closed && before[0].is_some();
        there_once |= in_backup;
        let mut held = None;
        let commands = at(COMMANDS).filter(|_| chosen[1]).map(|path| {
            let file = open(here.files, COMMANDS, path)?;
            let opened = (version(&file.metadata()?), file.try_clone()?);
            let read = read_with_mode(here.files, path, file);
            if read.is_ok() {
                held = Some(opened);
            }
            read
        });
        // (The settings may not be among the parts chosen.)
        let undated = matches!(include, Include::Parts(_)) && commands.as_ref().is_some_and(|read| read.as_ref().is_ok_and(|(bytes, _)| commands_without_layout(bytes)));
        // (Whether a list hid the commands in the open settings, or why nobody
        // knows. None: others were there before that could be looked at.)
        let mut hidden = None;
        // (Whether the open settings are the ones there while there is no list
        // of commands, if that is so.)
        let alone = |settings: &File| {
            let opened = version(&settings.metadata()?);
            let (list, now) = (look(COMMANDS), look(SETTINGS));
            // (Ones that can't be looked at may be others, but never say so.)
            let same = now.as_ref().map_or(true, |now| regular(now.clone()) == Some(opened));
            hidden = same.then(|| now.and_then(|_| Ok(hides(list.as_ref().map_err(Clone::clone)?))));
            Ok(!chosen[1] || commands.is_some() || same && regular(list.ok().flatten()).is_none())
        };
        let settings = match at(SETTINGS) {
            Some(path) if chosen[0] || undated => open(here.files, SETTINGS, path).and_then(|file| read_whole(here.files, path, file, alone)).map(Some),
            None if undated => settings_beside(roots, here.files),
            _ => Ok(None),
        };
        let (settings_now, list) = (there(SETTINGS), look(COMMANDS));
        // (The settings without their commands, if they have some. A list that
        // is held was there all the time, or it has `changed`.)
        let without = settings.as_ref().ok().and_then(Option::as_ref).filter(|_| chosen[0]).and_then(|(bytes, _)| without_commands(bytes));
        let hidden = if held.is_some() { Some(Ok(true)) } else { hidden };
        let mut parted = false;
        if without.is_some() && held.is_none() {
            let hides = hides(list.as_ref().map_err(Clone::clone)?);
            parted = hidden.clone().transpose()? != Some(hides);
        }
        // (One that can't be looked at isn't gone. It may never be seen again.)
        let seen = list.is_ok();
        let now = [settings_now, list.ok().flatten()].map(regular);
        let changed = chosen[1] && seen && now[1] != held.as_ref().map_or(before[1], |(version, _)| Some(*version));
        // (They came while the folders were looked through, or were saved then:
        // a folder's list can leave out a file that is replaced as it is read.
        // A link isn't found the next time either.)
        let came = chosen[0] && at(SETTINGS).is_none() && now[0].is_some() && now[0] != before[0];
        // (They were being written, or others were there with a list of
        // commands. Or what was wrong is no longer so: they couldn't be read
        // and are gone, or were gone and are there again.)
        let unsure = settings.as_ref().is_err_and(|e| match e.kind() {
            io::ErrorKind::Interrupted => true,
            io::ErrorKind::NotFound => at(SETTINGS).is_some() && now[0].is_some(),
            _ => matches!(look(SETTINGS), Ok(None)),
        });
        // (Nor is anything found in a folder that can't be listed, whatever
        // comes and goes there.)
        if closed || !changed && !came && !unsure && !parted {
            break (found, commands, settings, without.filter(|_| hidden == Some(Ok(true))), skipped);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled_message());
        }
    };
    // (They were there and have gone since. That isn't the same as none.)
    if there_once && matches!(settings, Ok(None)) {
        settings = Err(io::ErrorKind::NotFound.into());
    }
    let gone = in_backup && settings.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
    let unread = |e| unreadable(folder.as_deref().unwrap_or(Path::new("")), e).to_string();
    let settings = settings.map_err(unread);
    if let Err(why) = &settings
        && gone
        && chosen[0]
    {
        return Err(why.clone());
    }
    // (An undo backup is read under Token Manager's lock or not made. It
    // holds every part, Token Manager's pair too wherever it's here, so an
    // import of it puts that pair back even after an import that left
    // Token Manager alone; two halves read across a save are neither set.
    // And an import of Token Manager's part compares the pair with it under
    // the lock again; code review, 2026-12-18.)
    let collected: Vec<(String, PathBuf)> = found.into_iter().filter(|(name, _)| choice.has(&app_of(name))).collect();
    if let Some(Err(e)) = &pool_held
        && (matches!(include, Include::Undo(..)) || collected.iter().any(|(name, _)| POOL_PAIR.contains(&name.as_str())))
    {
        return Err(pool_unlocked(e));
    }
    // (Hidden commands stay in the settings where the file that hides them is
    // damaged and in the backup too, as they may be the only good copy, and in
    // an undo backup that has it.)
    let mut without = without.filter(|_| !matches!(&commands, Some(Ok((bytes, _))) if matches!(include, Include::Undo(..)) || commands_read(bytes).is_none()));
    let mut saved = SavedVaults::default();
    for (name, path) in collected {
        // Read now, so the manifest and the archive agree.
        let now = match (name.as_str(), &settings) {
            (SETTINGS, Ok(Some((bytes, mode)))) => Ok((without.take().unwrap_or_else(|| bytes.clone()), *mode)),
            (SETTINGS, Err(why)) => {
                tracing::info!("backup: skipping the settings: {why}");
                skipped.push(why.clone());
                continue;
            }
            (COMMANDS, _) => commands.take().unwrap_or_else(|| Err(io::ErrorKind::NotFound.into())),
            _ => read(&Disk, &name, &path),
        };
        match now {
            Ok((mut bytes, mode)) => {
                if name == COMMANDS
                    && matches!(include, Include::Parts(_))
                    && commands_without_layout(&bytes)
                    && let Some((settings, _)) = settings.as_ref().map_err(Clone::clone)?
                    && let Some(on) = layout_said(settings).map_err(unread)?
                    && let Some(said) = commands_with_layout(&bytes, &on)
                {
                    bytes = said;
                }
                files.push(FileEntry { path: name.clone(), size: bytes.len() as u64 });
                if let Some(i) = POOL_PAIR.iter().position(|f| *f == name) {
                    saved.pool[i] = Some((digest(&bytes), mode));
                } else if name == PASSWORDS_VAULT {
                    saved.passwords = Some((digest(&bytes), mode));
                }
                data.push((name, bytes, mode));
            }
            // (One of the pool's pair there and unreadable: never a backup
            // that looks like one of the other alone, whose import would
            // take this one away; the undo backup too, Astra's second
            // review, 2026-11-28, #7.)
            Err(e) if POOL_PAIR.contains(&name.as_str()) || e.kind() != io::ErrorKind::NotFound && matches!(include, Include::Undo(targets, _) if targets.contains(&Path::new(&name))) => {
                return Err(unreadable(&path, e).to_string());
            }
            Err(e) => {
                tracing::info!("backup: skipping {}: {e}", path.display());
                skipped.push(unreadable(&path, e).to_string());
            }
        }
    }
    // The GPUs' tuning, from outside the settings' folders.
    if choice.has(POWER_PART) {
        match here.system.tuning() {
            Ok(Some(bytes)) => {
                files.push(FileEntry { path: GPUS.into(), size: bytes.len() as u64 });
                data.push((GPUS.into(), Zeroizing::new(bytes), 0o644));
            }
            Ok(None) => {}
            Err(e) => {
                tracing::info!("backup: skipping {}: {e}", gpu_tuning::FILE);
                skipped.push(unreadable(Path::new(gpu_tuning::FILE), e).to_string());
            }
        }
    }
    let changes = match include {
        Include::Undo(targets, changes) => {
            verify_undo(roots, targets, &files)?;
            if changes.iter().any(|c| c.item.kept() == Some(secrets::POOL_KEY) && c.replaced().is_some()) && !files.iter().any(|file| POOL_PAIR.contains(&file.path.as_str())) {
                return Err(olo_kit::words::tr("Token Manager: Backup can’t undo replacing this computer’s key without at least one of its files here. Nothing was changed. Restore the local files first, or leave Token Manager unchecked.").to_string());
            }
            if saved.passwords.is_none() && changes.iter().any(|c| c.item.kept() == Some(secrets::PASSWORDS_KEY) && c.replaced().is_some()) {
                return Err(olo_kit::words::tr("Passwords: Backup can’t undo replacing this computer’s key without “passwords.vault” here. Nothing was changed. Put the file back, or open Passwords to start a new vault, then import again. Or leave Passwords unchecked.").to_string());
            }
            changes
        }
        Include::Parts(_) => &[],
    };
    // The key, and the keyring's secrets, if it's sealed.
    let created = jiff::Timestamp::now();
    let undo = matches!(include, Include::Undo(..));
    let available = !matches!(how, Seal::Open) && keyring.available();
    let (mut key, sealing) = match how {
        Seal::Open => (None, None),
        // No store was attempted, so there is no draft key to clean up.
        // The checks below still refuse to replace an uncaptured secret.
        Seal::Keyring if undo && !available => (None, None),
        Seal::Passphrase(words) => {
            let salt = random::<16>();
            let key = passphrase_key(words, &salt, ARGON_M_KIB, ARGON_PASSES)?;
            (Some(key), Some(Sealing { with: "passphrase".into(), salt: b64().encode(salt), m_kib: ARGON_M_KIB, passes: ARGON_PASSES }))
        }
        Seal::Keyring => {
            let id: String = random::<8>().iter().map(|b| format!("{b:02x}")).collect();
            let key = Zeroizing::new(random::<32>());
            (Some(key), Some(Sealing { with: "keyring".into(), salt: id, m_kib: 0, passes: 0 }))
        }
    };
    let mut kept = Vec::new();
    let mut whats: Vec<String> = Vec::new();
    if available {
        let mut capture = |what: &str, label: &str, attrs: &[(&str, &str)]| -> Result<(), String> {
            let value = if undo {
                find_key(keyring, attrs, what)?
            } else {
                keyring.lookup(attrs).map_err(|e| olo_kit::tr!("Backup couldn’t read your passwords and sign-ins. {}", keyring_reason(&e)))?.map(Zeroizing::new)
            };
            if let Some(value) = value {
                kept.push(Secret { label: label.into(), attributes: attrs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(), secret: b64().encode(&value) });
                if !whats.iter().any(|w| w == what) {
                    whats.push(what.into());
                }
            }
            Ok(())
        };
        for k in secrets::KEPT.iter().filter(|k| **k != secrets::SECRETS_KEY && choice.has(&part_of_secret(k.what))) {
            capture(k.what, k.label, k.attributes)?;
        }
        for c in changes.iter().filter(|c| c.replaced().is_some() && c.item.kept().is_none()) {
            capture(c.item.what(), &c.item.label, &c.item.attrs())?;
        }
    }
    for change in changes {
        if let Some(before) = change.replaced() {
            let saved = kept.iter().find(|s| s.attributes.len() == change.item.attributes.len() && s.attributes.iter().all(|a| change.item.attributes.contains(a)));
            if !saved.is_some_and(|s| s.secret == b64().encode(before)) {
                let why = missed_key(change.item.what());
                return Err(if available { why } else { format!("{why} {}", olo_kit::words::tr("The login keyring isn’t running.")) });
            }
        }
    }
    // The saved Wi-Fi networks, with their passwords: in a backup sealed
    // with a password (one made before an import leaves them: an import
    // only adds networks, so undoing it needs none). No NetworkManager:
    // none.
    let wifi = match how {
        Seal::Passphrase(_) if choice.has(WIFI_PART) => here.networks.saved().ok().map(|(networks, left)| Wifi { networks, left }).filter(|w| !w.networks.is_empty() || !w.left.is_empty()),
        _ => None,
    };
    if wifi.as_ref().is_some_and(|w| !w.networks.is_empty()) {
        whats.push(WIFI_SECRET.into());
    }
    let mut manifest =
        Manifest { omitted_login: false, skipped, format: FORMAT.into(), version: VERSION, created: created.to_string(), files, from: Some(here.origin.clone()), sealed: sealing, secrets: whats };
    if let (Some(s), Some(bytes)) = (&manifest.sealed, &key)
        && s.with == "keyring"
    {
        let stamp = olo_kit::when::full(created.as_second(), olo_kit::when::twenty_four_hour());
        let attrs = backup_key_attrs(&s.salt);
        let undo_key = UndoKey { salt: s.salt.clone(), check: digest(bytes.as_ref()) };
        if let Err(e) = keyring.put_secret(&olo_kit::tr!("Olo settings before an import ({})", stamp), &attrs, None, bytes.as_ref()) {
            undo_key.discard_draft(roots, keyring);
            if !undo {
                return Err(e);
            }
            if let Some(c) = changes.iter().find(|c| c.replaced().is_some()) {
                return Err(format!("{} {}", missed_key(c.item.what()), keyring_reason(&e)));
            }
            tracing::info!("backup: the settings before couldn't be sealed ({e}); saved open, without the keyring's secrets");
            key = None;
            manifest.sealed = None;
            manifest.secrets.clear();
        } else {
            saved.undo_key = Some(undo_key);
        }
    }
    let total = manifest.bytes();
    let write = || -> Result<bool, String> {
        let failed = |e: io::Error| if undo { e.to_string() } else { write_error(shown, &here.origin.home, &e, false) };
        let private = undo || manifest.sealed.is_none();
        let mut draft = partial(dest, if private { 0o600 } else { 0o666 }).map_err(failed)?;
        let enc = zstd::Encoder::new(draft.as_file_mut(), 9).map_err(|e| e.to_string())?;
        let mut tar = tar::Builder::new(enc);
        let json = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
        append(&mut tar, MANIFEST, &json, 0o644)?;
        let mut done = 0;
        let mut each = |tar: &mut dyn FnMut(&str, &[u8], u32) -> Result<(), String>| -> Result<(), String> {
            for (name, bytes, mode) in &data {
                if cancel.load(Ordering::Relaxed) {
                    return Err(cancelled_message());
                }
                tar(name, bytes, *mode)?;
                done += bytes.len() as u64;
                progress(done, total);
            }
            Ok(())
        };
        match &key {
            None => each(&mut |name, bytes, mode| append(&mut tar, name, bytes, mode))?,
            Some(key) => {
                // The files and the secrets, in a tar of their own, sealed.
                let mut inner = tar::Builder::new(zstd::Encoder::new(Vec::new(), 9).map_err(|e| e.to_string())?);
                each(&mut |name, bytes, mode| append(&mut inner, name, bytes, mode))?;
                let secrets = Zeroizing::new(serde_json::to_vec(&kept).map_err(|e| e.to_string())?);
                append(&mut inner, SECRETS, &secrets, 0o600)?;
                if let Some(w) = &wifi {
                    append(&mut inner, WIFI, &Zeroizing::new(serde_json::to_vec(w).map_err(|e| e.to_string())?), 0o600)?;
                }
                let plain = Zeroizing::new(inner.into_inner().map_err(|e| e.to_string())?.finish().map_err(|e| e.to_string())?);
                append(&mut tar, SEALED, &seal(key, &plain), 0o600)?;
            }
        }
        let enc = tar.into_inner().map_err(|e| e.to_string())?;
        let file = enc.finish().map_err(|e| e.to_string())?;
        if private {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
        }
        sync_file(file).map_err(failed)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled_message());
        }
        publish_to(draft, dest, shown, here.files).map_err(failed)
    };
    match write() {
        Ok(confirmed) => {
            if !confirmed && !undo {
                manifest.skipped.insert(0, olo_kit::words::tr("The disk didn’t confirm the save. Export another copy before disconnecting the disk.").into());
            }
            Ok((manifest, saved))
        }
        Err(e) => {
            if let Some(key) = &saved.undo_key {
                key.discard_draft(roots, keyring);
            }
            Err(e)
        }
    }
}

fn append<W: Write>(tar: &mut tar::Builder<W>, name: &str, bytes: &[u8], mode: u32) -> Result<(), String> {
    let mut h = tar::Header::new_gnu();
    h.set_size(bytes.len() as u64);
    h.set_mode(mode);
    h.set_mtime(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()));
    h.set_entry_type(tar::EntryType::Regular);
    tar.append_data(&mut h, name, bytes).map_err(|e| e.to_string())
}

fn open_file<R: Read>(file: R) -> Result<tar::Archive<zstd::Decoder<'static, io::BufReader<R>>>, String> {
    use io::BufRead as _;
    let mut file = io::BufReader::new(file);
    // A broken zstd frame can fail before tar sees a single header.
    if !file.fill_buf().map_err(|e| e.to_string())?.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        return Err(not_backup());
    }
    let dec = zstd::Decoder::with_buffer(file).map_err(|_| damaged())?;
    Ok(tar::Archive::new(dec))
}

fn damaged() -> String {
    olo_kit::words::tr("The backup is damaged.").into()
}

fn not_backup() -> String {
    olo_kit::words::tr("This isn’t an Olo backup.").into()
}

/// What the backup at `path` holds (its manifest, checked).
pub fn inspect(path: &Path) -> Result<Manifest, String> {
    Ok(inspect_found(path)?.manifest)
}

/// Keep the file that supplied the preview open through Import. A link
/// can point elsewhere by the time the person enters the password.
pub struct Selected {
    path: PathBuf,
    file: File,
    id: FileId,
    pub manifest: Manifest,
}

pub fn inspect_found(path: &Path) -> Result<Selected, String> {
    let file = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(path).map_err(|e| unreadable(path, e).to_string())?;
    let meta = file.metadata().map_err(|e| unreadable(path, e).to_string())?;
    if !meta.is_file() {
        let error = if meta.is_dir() { io::ErrorKind::IsADirectory.into() } else { io::Error::other(olo_kit::words::tr("not a regular file")) };
        return Err(unreadable(path, error).to_string());
    }
    let manifest = manifest_of(open_file(&file)?)?;
    Ok(Selected { path: path.to_owned(), file, id: FileId::from(&meta), manifest })
}

fn manifest_of(mut archive: tar::Archive<impl Read>) -> Result<Manifest, String> {
    let mut entries = archive.entries().map_err(|_| damaged())?;
    let mut first = entries.next().ok_or_else(not_backup)?.map_err(|_| damaged())?;
    if first.path().ok().as_deref() != Some(Path::new(MANIFEST)) {
        return Err(not_backup());
    }
    let mut json = String::new();
    first.read_to_string(&mut json).map_err(|_| damaged())?;
    let mut manifest: Manifest = serde_json::from_str(&json).map_err(|_| damaged())?;
    manifest.omitted_login = manifest.secrets.iter().any(|what| what == secrets::SECRETS_KEY.what) || manifest.files.iter().any(|f| login_file(Path::new(&f.path)));
    manifest.secrets.retain(|what| what != secrets::SECRETS_KEY.what);
    for what in &mut manifest.secrets {
        if LEGACY_WIFI_SECRETS.contains(&what.as_str()) {
            *what = WIFI_SECRET.into();
        }
    }
    manifest.files.retain(|f| !login_file(Path::new(&f.path)) && f.path != "config/passwords.lock");
    if manifest.format != FORMAT && manifest.format != OLD_FORMAT {
        return Err(not_backup());
    }
    if manifest.version > VERSION || manifest.sealed.as_ref().is_some_and(|s| s.with != "passphrase" && s.with != "keyring") {
        return Err(olo_kit::words::tr("This backup was made by a newer Olo.").into());
    }
    Ok(manifest)
}

fn login_file(path: &Path) -> bool {
    path == Path::new("config/secrets.store") || path == Path::new("config/secrets.login")
}

/// Where a file named `name` in a backup goes, if it is one of ours.
fn target(roots: &[(&'static str, PathBuf)], name: &Path) -> Option<PathBuf> {
    import_target(roots, name).map(|(_, path)| path)
}

fn import_target<'a>(roots: &'a [(&'static str, PathBuf)], name: &Path) -> Option<(&'a Path, PathBuf)> {
    let mut parts = name.components();
    let Some(Component::Normal(root)) = parts.next() else { return None };
    let (_, dir) = roots.iter().find(|(n, _)| std::ffi::OsStr::new(n) == root)?;
    let rest: PathBuf = parts.clone().collect();
    if rest.as_os_str().is_empty() || !parts.all(|p| matches!(p, Component::Normal(_))) {
        return None;
    }
    Some((dir, dir.join(rest)))
}

/// `text` with the paths under `old` (a home folder) under `new`
/// instead: where `old` is a path's start ("/home/ben/x", `file://`
/// ones too) and the whole of a name (not "/home/benjamin", nor
/// "/srv/home/ben"). None if there are none.
fn rehome(text: &str, old: &str, new: &str) -> Option<String> {
    if old.is_empty() || old == new {
        return None;
    }
    let json = text.trim_start().starts_with(['{', '[', '"']);
    if !text.contains(old) && !(json && text.contains('\\')) {
        return None;
    }
    if !json || serde_json::from_str::<&serde_json::value::RawValue>(text).is_err() {
        return move_paths(text, old, new);
    }
    // Decode each string before matching a home that contains quotes
    // or backslashes. Leave every other byte, including numbers, intact.
    let (mut start, mut pos) = (0, 0);
    let mut out = String::new();
    while let Some(at) = text[pos..].find('"') {
        let at = pos + at;
        let mut strings = serde_json::Deserializer::from_str(&text[at..]).into_iter::<String>();
        let original = strings.next()?.ok()?;
        pos = at + strings.byte_offset();
        if original.contains(old)
            && let Some(moved) = move_paths(&original, old, new)
        {
            out.push_str(&text[start..at]);
            out.push_str(&serde_json::to_string(&moved).ok()?);
            start = pos;
        }
    }
    if start == 0 {
        return None;
    }
    out.push_str(&text[start..]);
    Some(out)
}

fn move_paths(text: &str, old: &str, new: &str) -> Option<String> {
    let name_char = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    while let Some(i) = rest.find(old) {
        let before = rest[..i].chars().next_back().or(out.chars().next_back());
        let after = rest[i + old.len()..].chars().next();
        let starts = before.is_none_or(|c| !name_char(c));
        let ends = after.is_none_or(|c| !name_char(c));
        out.push_str(&rest[..i]);
        if starts && ends {
            out.push_str(new);
            changed = true;
        } else {
            out.push_str(old);
        }
        rest = &rest[i + old.len()..];
    }
    out.push_str(rest);
    changed.then_some(out)
}

/// app_server's settings (`app_server.json`) from another computer,
/// without what was its own: displays known by their connector, not
/// their monitor (`is_connector_key`: on another computer the port means
/// another display, its built-in panel say), as the main display, with
/// their own settings or windowing modes. Edited as JSON, so what a newer
/// Olo saved comes along untouched. None if it changes nothing.
fn without_connectors(json: &[u8]) -> Option<Vec<u8>> {
    use serde_json::value::{RawValue, to_raw_value};
    let connector = |fields: &Fields, name| field::<String>(fields, name).is_some_and(|s| olo_protocol::is_connector_key(&s));
    let mut settings: Fields = serde_json::from_slice(json).ok()?;
    let mut changed = false;
    if let Some(mut display) = field::<Fields>(&settings, "display") {
        if connector(&display, "main") {
            display.insert("main".into(), to_raw_value(&()).ok()?);
            changed = true;
        }
        if let Some(mut outputs) = field::<Fields>(&display, "outputs") {
            let before = outputs.len();
            outputs.retain(|k, _| !olo_protocol::is_connector_key(k));
            if outputs.len() != before {
                display.insert("outputs".into(), to_raw_value(&outputs).ok()?);
                changed = true;
            }
        }
        if changed {
            settings.insert("display".into(), to_raw_value(&display).ok()?);
        }
    }
    if let Some(mut tiling) = field::<Fields>(&settings, "tiling")
        && let Some(mut modes) = field::<Vec<Box<RawValue>>>(&tiling, "modes")
    {
        let before = modes.len();
        modes.retain(|m| !serde_json::from_str::<Fields>(m.get()).is_ok_and(|mode| connector(&mode, "display")));
        if before != modes.len() {
            tiling.insert("modes".into(), to_raw_value(&modes).ok()?);
            settings.insert("tiling".into(), to_raw_value(&tiling).ok()?);
            changed = true;
        }
    }
    changed.then(|| serde_json::to_vec_pretty(&settings).ok()).flatten()
}

fn field<T: serde::de::DeserializeOwned>(fields: &Fields, name: &str) -> Option<T> {
    serde_json::from_str(fields.get(name)?.get()).ok()
}

/// Deskbar's widgets from another computer, on this one: one measuring a
/// GPU, disk, network interface, temperature sensor or volume this one
/// hasn't measures its default instead (the GPU it started on, every
/// disk, every interface, the processor's, the startup volume), each
/// said. None: nothing to change.
fn widgets_here(json: &[u8], here: &meters::Sources) -> Option<(Vec<u8>, Vec<String>)> {
    use serde_json::value::{RawValue, to_raw_value};
    let mut settings: Fields = serde_json::from_slice(json).ok()?;
    let mut deskbar: Fields = field(&settings, "deskbar")?;
    let mut widgets: Vec<Box<RawValue>> = field(&deskbar, "widgets")?;
    let mut said = Vec::new();
    for row in &mut widgets {
        let Ok(mut widget) = serde_json::from_str::<Fields>(row.get()) else { continue };
        let Some(mut measure) = field::<Fields>(&widget, "measure") else { continue };
        let (key, there, default, kind, instead) = match field::<String>(&measure, "kind").as_deref() {
            Some("gpu") => ("pci", &here.gpus, None, "GPU", "the GPU it started on"),
            Some("disk") => ("device", &here.disks, None, "disk", "every disk"),
            Some("network") => ("interface", &here.interfaces, None, "network", "every interface"),
            Some("temperature") => ("sensor", &here.sensors, None, "temperature", "the processor’s"),
            Some("space") => ("mount", &here.volumes, Some("/"), "disk space", "the startup volume’s"),
            _ => continue,
        };
        let Some(name) = field::<String>(&measure, key) else { continue };
        if name == "/" || there.iter().any(|(id, _)| *id == name) {
            continue;
        }
        measure.insert(key.into(), to_raw_value(&default).ok()?);
        widget.insert("measure".into(), to_raw_value(&measure).ok()?);
        *row = to_raw_value(&widget).ok()?;
        said.push(olo_kit::tr!("Deskbar: a {} widget measured “{}”, which this computer hasn’t; it measures {} instead.", kind, name, instead));
    }
    if said.is_empty() {
        return None;
    }
    deskbar.insert("widgets".into(), to_raw_value(&widgets).ok()?);
    settings.insert("deskbar".into(), to_raw_value(&deskbar).ok()?);
    Some((serde_json::to_vec_pretty(&settings).ok()?, said))
}

/// What an import did.
#[derive(Debug)]
pub struct Imported {
    pub manifest: Manifest,
    pub files: usize,
    /// The secrets put in the keyring.
    pub secrets: usize,
    /// The settings as they were, saved first.
    pub before: Option<PathBuf>,
    /// app_server's settings from the backup, to hand to it (it keeps its
    /// own copy and would write the old one back).
    pub settings: Option<Settings>,
    /// The import included the desktop's separate command list.
    commands: bool,
    /// What didn't come along, or came differently, and why.
    pub notes: Vec<String>,
}

impl Imported {
    /// Refresh a running desktop after the import has released its file
    /// locks. With no desktop, the next sign-in reads the restored list.
    pub fn reload_commands(&mut self) {
        if !self.commands {
            return;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let Ok(mut client) = olo_protocol::Client::connect_until(deadline) else { return };
        let warning = match client.request(&olo_protocol::Request::ReloadCommands) {
            Ok(olo_protocol::Reply::Ok) => return,
            Err(olo_protocol::ClientError::Server(_)) => olo_kit::words::tr("Olo couldn’t load the restored command shortcuts. The previous shortcuts are still active."),
            _ => olo_kit::words::tr("Olo couldn’t read command shortcuts. Check that the desktop is up to date."),
        };
        self.notes.push(warning.into());
    }
}

/// An import that didn't finish.
#[derive(Debug)]
pub enum ImportError {
    /// Nothing here was changed: why.
    Refused(String),
    /// Something of the backup's is here, or Backup couldn't tell.
    Left(Box<Left>),
}

/// What the command prints of an import that didn't finish: why it was
/// refused; or a heading, then each paragraph of what it left on a line of
/// its own, the undo backup by its full path.
impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::Refused(why) => f.write_str(why),
            ImportError::Left(l) => {
                f.write_str(olo_kit::words::tr("Import stopped part-way."))?;
                for p in l.paragraphs(&|p: &Path| p.display().to_string()) {
                    write!(f, "\n{p}")?;
                }
                Ok(())
            }
        }
    }
}

impl From<String> for ImportError {
    fn from(why: String) -> Self {
        ImportError::Refused(why)
    }
}

impl From<&str> for ImportError {
    fn from(why: &str) -> Self {
        ImportError::Refused(why.into())
    }
}

/// What an import that stopped part-way left here.
#[derive(Debug)]
pub struct Left {
    /// The step that failed: its file or the keyring, and the error.
    pub failed: String,
    /// The backup imported, and what has to change before it can be
    /// imported again.
    pub source: PathBuf,
    pub retry: Retry,
    /// Token Manager's pieces, when its part ran.
    pub pool: Option<PoolLeft>,
    /// The backup's other files written before the step that failed, and
    /// how many of those weren't here before.
    pub written: usize,
    pub new_here: usize,
    /// Files another program created after Backup saved the undo copy.
    replaced_without_copy: usize,
    /// A separate commands.json made from the settings. Whether the file
    /// was new here, or None if we didn't write one.
    commands_created: Option<bool>,
    /// Whether the desktop's settings file (`config/app_server.json`) was
    /// among them: the running desktop keeps its own settings, and may
    /// save them over it.
    pub settings_written: bool,
    /// The undo backup made first, and what importing it can put back:
    /// Token Manager (`undo_pool`), and the written files it holds the
    /// earlier copy of (`undo_files`). Neither where Backup would refuse
    /// to import it from the state left. It never takes away the files
    /// that were new here.
    pub undo: Option<PathBuf>,
    pub undo_pool: bool,
    pub undo_files: usize,
    /// Whether Backup would import this backup again from the state left.
    pub again: bool,
}

/// What has to change before the backup can be imported again: the file
/// that failed written or taken away, or the login keyring answering;
/// `Now`: nothing (the key read as another after the files went in).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retry {
    Write,
    Remove,
    Keyring,
    Now,
}

impl Left {
    /// The paragraphs of what's said under the heading: what failed; what
    /// is here now; what can put it right. `name` says the undo backup and
    /// the one imported (by its name in a window, by its path on the
    /// command line).
    pub fn paragraphs(&self, name: &dyn Fn(&Path) -> String) -> Vec<String> {
        use olo_kit::words::tr;
        let stop = |s: String| if s.ends_with(['.', '。', '।']) { s } else { s + "." };
        let mut first = vec![stop(self.failed.clone())];
        first.retain(|s| !s.is_empty());
        let mut now = self.pool.as_ref().map(PoolLeft::sentences).unwrap_or_default();
        if self.written > 0 {
            now.push(match self.written {
                1 => tr("1 of the backup’s files was already written here.").to_string(),
                n => olo_kit::tr!("{} of the backup’s files were already written here.", n),
            });
            match (self.new_here, self.written) {
                (0, _) => {}
                (1, 1) => now.push(tr("It was new here.").into()),
                (m, n) if m == n => now.push(tr("All of them were new here.").into()),
                (1, _) => now.push(tr("1 of them was new here.").into()),
                (m, _) => now.push(olo_kit::tr!("{} of them were new here.", m)),
            }
        }
        if self.replaced_without_copy > 0 {
            now.push(olo_kit::words::count(
                self.replaced_without_copy as u64,
                "A file appeared after Backup saved your settings. The earlier backup can’t restore its previous contents.",
                "{n} files appeared after Backup saved your settings. The earlier backup can’t restore their previous contents.",
            ));
        }
        if let Some(new) = self.commands_created {
            now.push(tr("Olo saved the command shortcuts from the backup’s settings in “commands.json”.").into());
            if new {
                now.push(tr("It was new here.").into());
            }
        }
        if self.settings_written {
            now.push(tr("The backup’s desktop settings are saved on disk, and the running desktop may save its own settings over them.").into());
        }
        let mut todo = Vec::new();
        if let Some(undo) = &self.undo {
            todo.push(olo_kit::tr!("A backup made before the import is saved in “{}”.", name(undo)));
        }
        let back = self.undo.is_some() && (self.undo_pool || self.undo_files > 0);
        if back {
            // (An arrival marker left here still pauses what the undo
            // backup puts back.)
            let pausing = if self.undo_pool { self.pool.as_ref().and_then(PoolLeft::pausing) } else { None };
            todo.push(match (self.undo_pool, self.undo_files) {
                (pool, files) if self.replaced_without_copy > 0 && files > 0 => {
                    let count = olo_kit::words::count(files as u64, "1 file", "{n} files");
                    let saved = if pool { olo_kit::tr!("{} and {}", tr("Token Manager"), count) } else { count };
                    olo_kit::tr!("Import it to restore {}.", saved)
                }
                (true, 0) if pausing.is_some() => tr("Import it to put back Token Manager’s files and key.").into(),
                (true, 0) => tr("Import it to put Token Manager back as it was.").into(),
                (false, 1) => tr("Import it to put back the file that was replaced.").into(),
                (false, k) => olo_kit::tr!("Import it to put back the {} files that were replaced.", k),
                (true, 1) => tr("Import it to put back Token Manager and the file that was replaced.").into(),
                (true, k) => olo_kit::tr!("Import it to put back Token Manager and the {} files that were replaced.", k),
            });
            match pausing {
                Some(true) => todo.push(tr("Token Manager may still pause its accounts when it next opens. Turn them back on there.").into()),
                Some(false) => todo.push(tr("Token Manager may still pause its saved Antigravity accounts when it next opens.").into()),
                None => {}
            }
            match self.new_here + usize::from(self.commands_created == Some(true)) {
                0 => {}
                1 => todo.push(tr("The file that was new here stays.").into()),
                _ => todo.push(tr("The files that were new here stay.").into()),
            }
        }
        if self.again {
            let this = name(&self.source);
            todo.push(match (self.retry, back) {
                (Retry::Write, false) => olo_kit::tr!("Import “{}” again once the file can be written.", this),
                (Retry::Remove, false) => olo_kit::tr!("Import “{}” again once the file can be removed.", this),
                (Retry::Keyring, false) => olo_kit::tr!("Import “{}” again once the login keyring answers.", this),
                (Retry::Now, false) => olo_kit::tr!("Import “{}” again.", this),
                (Retry::Write, true) => olo_kit::tr!("Or import “{}” again once the file can be written.", this),
                (Retry::Remove, true) => olo_kit::tr!("Or import “{}” again once the file can be removed.", this),
                (Retry::Keyring, true) => olo_kit::tr!("Or import “{}” again once the login keyring answers.", this),
                (Retry::Now, true) => olo_kit::tr!("Or import “{}” again.", this),
            });
        }
        [first, now, todo].into_iter().filter(|p| !p.is_empty()).map(|p| p.join(" ")).collect()
    }
}

/// Token Manager's pieces after an import that stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolLeft {
    /// Its key in the login keyring.
    pub key: Piece,
    /// `pool.vault`, and `pool-later.vault` (Antigravity's accounts and the
    /// Never Use Usage Credits choice).
    pub vault: Piece,
    pub later: Piece,
    /// The markers this import writes: `pool-arrived.json` pauses all the
    /// accounts as Token Manager next opens them, `pool-later-arrived.json`
    /// only the Antigravity ones, and `pool-restored.json` has a running
    /// Token Manager open its files again instead of saving over them. A
    /// marker that was here before the import is never removed.
    pub arrived: Piece,
    pub later_arrived: Piece,
    pub restored: Piece,
    /// What the key, the vault and the sidecar are known to be now.
    pub known: [Known; 3],
    /// Whether the step that failed already says what the key is.
    pub key_said: bool,
}

/// One of Token Manager's pieces after an import that stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece {
    /// As it was before the import, read again.
    AsItWas,
    /// The backup's (a marker: the one this import wrote), read again.
    Backups,
    /// A file the backup hasn't, missing here now (taken away by Backup, or
    /// by another program first).
    Taken,
    /// Its key only: a write was tried and failed, and it read as it was
    /// after, but that write can still land.
    Uncertain,
    /// Read as neither: something else changed it. Left as it is.
    Changed,
    /// Found missing, though neither this computer's nor the backup's is
    /// (a file, or the key). Left as it is.
    Gone,
    /// It couldn't be read again.
    Unchecked,
}

/// Whether one of Token Manager's key, vault and sidecar is here and known
/// to be this computer's as it was before the import, and the backup's
/// (both where the two are the same; neither where it's missing, couldn't
/// be read, or reads as another).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Known {
    pub this: bool,
    pub backup: bool,
}

impl PoolLeft {
    fn untouched() -> PoolLeft {
        let known = [Known::default(); 3];
        PoolLeft { key: Piece::AsItWas, vault: Piece::AsItWas, later: Piece::AsItWas, arrived: Piece::AsItWas, later_arrived: Piece::AsItWas, restored: Piece::AsItWas, known, key_said: false }
    }

    /// Everything as it was, the markers too: `pool-restored.json` left
    /// here has a running Token Manager refuse its next save and open its
    /// files again (code review, 2026-12-18).
    fn as_it_was(&self) -> bool {
        [self.key, self.vault, self.later, self.arrived, self.later_arrived, self.restored].iter().all(|p| *p == Piece::AsItWas)
    }

    /// Which accounts an arrival marker this import left still pauses once
    /// the undo backup is in, since an import leaves the markers where they
    /// are: all of them (`Some(true)`), the Antigravity ones (`Some(false)`),
    /// or none.
    fn pausing(&self) -> Option<bool> {
        if self.arrived != Piece::AsItWas {
            Some(true)
        } else {
            (self.later_arrived != Piece::AsItWas).then_some(false)
        }
    }

    /// A file here from one set and the key from the other: Token Manager
    /// can't open it.
    pub fn mismatched(&self) -> bool {
        let [key, vault, later] = self.known;
        [vault, later].iter().any(|f| (f.this && !f.backup && key.backup && !key.this) || (f.backup && !f.this && key.this && !key.backup))
    }

    /// What's said of Token Manager in a stopped import's second paragraph.
    fn sentences(&self) -> Vec<String> {
        use olo_kit::words::tr;
        let mut said = Vec::new();
        let key = if self.key_said { None } else { Some(self.key) };
        for state in [Piece::Backups, Piece::Taken, Piece::Uncertain, Piece::Changed, Piece::Gone, Piece::Unchecked] {
            let (v, l, k) = (self.vault == state, self.later == state, key == Some(state));
            if let Some(s) = pieces_sentence(state, v, l, k) {
                said.push(tr(s).to_string());
            }
        }
        // Every marker this import left here is said. An arrival marker
        // pauses whatever accounts Token Manager finds as it next opens (the
        // backup's came in paused). `pool-restored.json` has a running Token
        // Manager open its files again instead of saving them, which is what
        // it's for beside the backup's files. Markers Backup couldn't read
        // again are said once, for them all.
        let [key_known, vault, later] = self.known;
        let mut markers = Vec::new();
        let unsure = [self.arrived, self.later_arrived, self.restored].contains(&Piece::Unchecked);
        for (marker, file, all) in [(self.arrived, vault, true), (self.later_arrived, later, false)] {
            if matches!(marker, Piece::AsItWas | Piece::Unchecked) {
                continue;
            }
            let sentence = match (file.backup && key_known.backup, all) {
                (true, true) => "Token Manager: its accounts came in paused. Turn them on here once the other computer’s Token Manager no longer uses them: each sign-in renews itself, and two computers renewing one sign each other out.",
                (true, false) => "Token Manager’s saved Antigravity accounts came in paused.",
                (false, true) => "Token Manager will pause its accounts when it next opens them. Turn them on in Token Manager.",
                (false, false) => "Token Manager will pause its saved Antigravity accounts when it next opens them.",
            };
            markers.push(tr(sentence).to_string());
        }
        let reopens = !matches!(self.restored, Piece::AsItWas | Piece::Unchecked) && self.vault == Piece::AsItWas && self.later == Piece::AsItWas;
        if unsure {
            markers.push(tr("Backup couldn’t check whether Token Manager will pause its accounts or ask you to sign an account in again.").into());
        } else if reopens {
            markers.push(tr("A running Token Manager will reload its files instead of saving next time. An account renewed since its last save may need signing in again.").into());
        }
        // The rest as it was: some piece is, some isn't, and every marker
        // left here is said.
        let pieces = [self.vault, self.later, self.key];
        let quiet = !unsure && (self.restored == Piece::AsItWas || reopens);
        if quiet && pieces.contains(&Piece::AsItWas) && pieces.iter().any(|p| *p != Piece::AsItWas) {
            said.push(tr("The rest of Token Manager is as it was.").into());
        }
        if self.mismatched() {
            said.push(tr("Token Manager can’t open accounts with a key from another set.").into());
        }
        said.extend(markers);
        said
    }
}

/// The sentence for Token Manager's pieces in one state: whichever of the
/// vault, the sidecar and the key are in it, each set its own catalog
/// entry, so no language puts the pieces together itself.
fn pieces_sentence(state: Piece, vault: bool, later: bool, key: bool) -> Option<&'static str> {
    Some(match (state, vault, later, key) {
        (_, false, false, false) | (Piece::AsItWas, ..) => return None,
        (Piece::Uncertain, ..) if key => "Backup couldn’t confirm whether Token Manager’s key was saved.",
        (Piece::Uncertain, ..) => return None,
        (Piece::Taken, true, false, _) => "Token Manager’s accounts aren’t here, and the backup has none.",
        (Piece::Taken, false, true, _) => "Token Manager’s Antigravity accounts and Never Use Usage Credits choice aren’t here, and the backup has none.",
        (Piece::Taken, ..) => return None,
        (Piece::Gone, true, false, false) => "Token Manager’s accounts are missing.",
        (Piece::Gone, false, true, false) => "Token Manager’s Antigravity accounts and Never Use Usage Credits choice are missing.",
        (Piece::Gone, false, false, true) => "Token Manager’s key is missing from the login keyring.",
        (Piece::Gone, true, true, false) => "Token Manager’s accounts, Antigravity accounts and Never Use Usage Credits choice are missing.",
        (Piece::Gone, true, false, true) => "Token Manager’s accounts and its key in the login keyring are missing.",
        (Piece::Gone, false, true, true) => "Token Manager’s Antigravity accounts, Never Use Usage Credits choice and key in the login keyring are missing.",
        (Piece::Gone, true, true, true) => "Token Manager’s accounts, Antigravity accounts, Never Use Usage Credits choice and key in the login keyring are missing.",
        (Piece::Backups, true, false, false) => "Token Manager’s accounts here are the backup’s.",
        (Piece::Backups, false, true, false) => "Token Manager’s Antigravity accounts and Never Use Usage Credits choice here are the backup’s.",
        (Piece::Backups, false, false, true) => "Token Manager’s key in the login keyring here is the backup’s.",
        (Piece::Backups, true, true, false) => "Token Manager’s accounts, Antigravity accounts and Never Use Usage Credits choice here are the backup’s.",
        (Piece::Backups, true, false, true) => "Token Manager’s accounts and its key in the login keyring here are the backup’s.",
        (Piece::Backups, false, true, true) => "Token Manager’s Antigravity accounts, Never Use Usage Credits choice and key in the login keyring here are the backup’s.",
        (Piece::Backups, true, true, true) => "Token Manager’s accounts, Antigravity accounts, Never Use Usage Credits choice and key in the login keyring here are the backup’s.",
        (Piece::Changed, true, false, false) => "Backup read Token Manager’s accounts as neither this computer’s nor the backup’s and left them as they are.",
        (Piece::Changed, false, true, false) => "Backup read Token Manager’s Antigravity accounts and Never Use Usage Credits choice as neither this computer’s nor the backup’s and left them as they are.",
        (Piece::Changed, false, false, true) => "Backup read Token Manager’s key in the login keyring as neither this computer’s nor the backup’s and left it as it is.",
        (Piece::Changed, true, true, false) => "Backup read Token Manager’s accounts, Antigravity accounts and Never Use Usage Credits choice as neither this computer’s nor the backup’s and left them as they are.",
        (Piece::Changed, true, false, true) => "Backup read Token Manager’s accounts and its key in the login keyring as neither this computer’s nor the backup’s and left them as they are.",
        (Piece::Changed, false, true, true) => "Backup read Token Manager’s Antigravity accounts, Never Use Usage Credits choice and key in the login keyring as neither this computer’s nor the backup’s and left them as they are.",
        (Piece::Changed, true, true, true) => "Backup read Token Manager’s accounts, Antigravity accounts, Never Use Usage Credits choice and key in the login keyring as neither this computer’s nor the backup’s and left them as they are.",
        (Piece::Unchecked, true, false, false) => "Backup couldn’t check Token Manager’s accounts.",
        (Piece::Unchecked, false, true, false) => "Backup couldn’t check Token Manager’s Antigravity accounts and Never Use Usage Credits choice.",
        (Piece::Unchecked, false, false, true) => "Backup couldn’t check Token Manager’s key in the login keyring.",
        (Piece::Unchecked, true, true, false) => "Backup couldn’t check Token Manager’s accounts, Antigravity accounts and Never Use Usage Credits choice.",
        (Piece::Unchecked, true, false, true) => "Backup couldn’t check Token Manager’s accounts and its key in the login keyring.",
        (Piece::Unchecked, false, true, true) => "Backup couldn’t check Token Manager’s Antigravity accounts, Never Use Usage Credits choice and key in the login keyring.",
        (Piece::Unchecked, true, true, true) => "Backup couldn’t check Token Manager’s accounts, Antigravity accounts, Never Use Usage Credits choice and key in the login keyring.",
    })
}

/// The backup's files (name, mode, bytes) and secrets, opened: sealed
/// ones with `passphrase` (or the keyring's key, for those sealed so).
/// A folder has no body. Its name can still conflict with a file made
/// from the settings, even if the folder itself is empty.
fn contents(input: &Selected, passphrase: Option<&str>, keyring: &dyn Keyring, mut each: impl FnMut(&Path, u32, Option<Zeroizing<Vec<u8>>>) -> Result<(), String>) -> Result<Sealed, String> {
    let mut file = &input.file;
    let check = || {
        let meta = input.file.metadata().map_err(|e| unreadable(&input.path, e).to_string())?;
        if FileId::from(&meta) != input.id {
            return Err(olo_kit::tr!("“{}” changed outside this window.", name_of(&input.path)));
        }
        Ok(())
    };
    check()?;
    file.rewind().map_err(|e| unreadable(&input.path, e).to_string())?;
    let manifest = &input.manifest;
    let mut archive = open_file(file)?;
    let mut sealed = None;
    for entry in archive.entries().map_err(|_| damaged())? {
        let mut entry = entry.map_err(|_| damaged())?;
        let name = entry.path().map_err(|_| damaged())?.into_owned();
        if manifest.sealed.is_none() && entry.header().entry_type().is_dir() {
            each(&name, 0, None)?;
        }
        if name == Path::new(MANIFEST) || entry.header().entry_type() != tar::EntryType::Regular {
            continue;
        }
        let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
        let mut bytes = Zeroizing::new(Vec::new());
        entry.read_to_end(&mut bytes).map_err(|_| damaged())?;
        match &manifest.sealed {
            Some(_) if name == Path::new(SEALED) => sealed = Some(bytes),
            Some(_) => {}
            None => each(&name, mode, Some(bytes))?,
        }
    }
    // tar stops at the first end block. Ask zstd to check the end of
    // the frame too, before making the undo backup or writing any files.
    io::copy(&mut archive.into_inner(), &mut io::sink()).map_err(|_| damaged())?;
    check()?;
    let Some(how) = &manifest.sealed else { return Ok(Sealed::default()) };
    let sealed = sealed.ok_or_else(|| olo_kit::words::tr("The backup is damaged.").to_string())?;
    let key = match how.with.as_str() {
        "passphrase" => {
            let words = passphrase.ok_or_else(|| olo_kit::words::tr("The backup’s password is needed to open it.").to_string())?;
            let salt = b64().decode(&how.salt).map_err(|_| olo_kit::words::tr("The backup is damaged.").to_string())?;
            passphrase_key(words, &salt, how.m_kib, how.passes)?
        }
        _ => {
            let bytes =
                keyring.find(&backup_key_attrs(&how.salt))?.ok_or_else(|| olo_kit::words::tr("Its key isn’t in this login keyring: it opens only on the computer that made it.").to_string())?;
            Zeroizing::new(bytes.as_slice().try_into().map_err(|_| olo_kit::words::tr("Its key is damaged.").to_string())?)
        }
    };
    let plain = unseal(&key, &sealed)?;
    let mut inner = tar::Archive::new(zstd::Decoder::new(plain.as_slice()).map_err(|_| olo_kit::words::tr("The backup is damaged.").to_string())?);
    let mut kept = Sealed::default();
    for entry in inner.entries().map_err(|e| e.to_string())? {
        let mut entry = entry.map_err(|e| e.to_string())?;
        let name = entry.path().map_err(|e| e.to_string())?.into_owned();
        let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
        let mut bytes = Zeroizing::new(Vec::new());
        entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        if name == Path::new(SECRETS) {
            kept.secrets = serde_json::from_slice(&bytes).map_err(|_| olo_kit::words::tr("The backup is damaged.").to_string())?;
        } else if name == Path::new(WIFI) {
            kept.wifi = Some(serde_json::from_slice(&bytes).map_err(|_| olo_kit::words::tr("The backup is damaged.").to_string())?);
        } else if entry.header().entry_type() == tar::EntryType::Regular {
            each(&name, mode, Some(bytes))?;
        } else if entry.header().entry_type().is_dir() {
            each(&name, mode, None)?;
        }
    }
    Ok(kept)
}

/// [`import_only`] of everything (the tests'; the panel and `--import`
/// choose).
pub(crate) fn restore_tuning(tuning: &olo_system::gpu_tuning::Tuning) -> Result<String, String> {
    use std::{
        io::{BufRead, BufReader, Write},
        process::{Command, Stdio},
    };
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = std::path::PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)"));
    let tune = exe.with_file_name("olo-gpu-tune");
    let json = serde_json::to_string(tuning).map_err(|e| e.to_string())?;
    // (Polkit asks for the password with Olo's agent: there's no way
    // across to root in process. In tests, as this user: nothing changes.)
    let mut cmd = if olo_system::env::at_the_computer() {
        let mut c = Command::new("pkexec");
        c.arg("--disable-internal-agent").arg(&tune);
        c
    } else {
        return Err(olo_kit::words::tr("GPUs are tuned only in the person’s own session (polkit asks there).").into());
    };
    let mut child = cmd.arg("set").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| format!("{}: {e}", tune.display()))?;
    if let Some(mut input) = child.stdin.take() {
        let _ = input.write_all(json.as_bytes());
    }
    let errors: Vec<String> = child.stdout.take().map(|o| BufReader::new(o).lines().map_while(Result::ok).filter_map(|l| l.strip_prefix("error: ").map(str::to_owned)).collect()).unwrap_or_default();
    let status = child.wait().map_err(|e| e.to_string())?;
    match status.code() {
        Some(0) => Ok(olo_kit::words::tr("Applied: kept for this computer, and set again at every start.").into()),
        // pkexec: the password dialog dismissed, or not allowed.
        Some(126) | Some(127) => Err(olo_kit::words::tr("Not applied: an administrator’s password is needed.").into()),
        _ if !errors.is_empty() => Err(olo_kit::tr!("Not all of it applied: {}.", errors.join("; "))),
        _ => Err(olo_kit::words::tr("Not applied.").into()),
    }
}

#[cfg(test)]
pub fn import(roots: &[(&'static str, PathBuf)], src: &Path, passphrase: Option<&str>, here: &Here, progress: Progress, cancel: &AtomicBool) -> Result<Imported, ImportError> {
    import_only(roots, src, passphrase, here, &Choice::all(), progress, cancel)
}

/// The live settings before a command-line restore. A newer save while
/// the archive is being read cannot become the basis of an older edit.
pub fn settings_before(choice: &Choice) -> Option<Settings> {
    choice.has(&app_of(SETTINGS)).then(olo_kit::settings::current).flatten()
}

/// A backup's `settings` for this computer, which has `now`: shortcuts from
/// before they went by the keyboard's layout stay on their keys, and a
/// keyboard that goes by its computer's layout goes by this one's. A
/// security key's touches from before their number could be chosen are three
/// or never, whatever is chosen here. From before there was a choice at all
/// they are the ones here, and still left out where `now` isn't known.
/// Blocks: it may compile the layout.
pub fn for_here(settings: &mut olo_protocol::Settings, now: Option<&olo_protocol::Settings>) {
    // (Older ones have their shortcuts elsewhere.)
    settings.migrate();
    // The running desktop may have changed its choice since the file was restored.
    settings.otalk_enabled = None;
    let keyboard = &mut settings.keyboard;
    keyboard.from_before_letters(crate::keyboard_layouts::letters);
    // (Said, where nothing waits: left out, app_server goes by what waits
    // here.)
    keyboard.recorded_on.get_or_insert_default();
    if let Some(now) = now.map(|n| &n.keyboard)
        && keyboard.layout_from_computer()
        && now.layout_from_computer()
    {
        (keyboard.layout, keyboard.variant) = (now.layout.clone(), now.variant.clone());
    }
    settings.security.keys.put_back_touches(now.map(|n| &n.security.keys));
    lock_delay_for_here(settings, now);
}

/// Older desktops read whole minutes from the last input. On a backup
/// without a seconds field, keep the shorter delay here if both times
/// still agree, as app_server does for settings from an older client.
fn lock_delay_for_here(settings: &mut olo_protocol::Settings, now: Option<&olo_protocol::Settings>) {
    let saver = &mut settings.screen_saver;
    if let Some(now) = now {
        saver.keep_lock_delay(&now.screen_saver);
    } else if let Some(seconds) = saver.lock_delay_seconds {
        saver.set_lock_delay(seconds);
    }
}

/// app_server's command shortcuts, and the settings beside them.
const COMMANDS: &str = "config/commands.json";
const SETTINGS: &str = "config/app_server.json";

/// The list in `commands`, a `commands.json`. None: it is damaged.
fn commands_read(commands: &[u8]) -> Option<Vec<olo_protocol::shortcuts::CommandShortcut>> {
    olo_protocol::shortcuts::read_commands(serde_json::from_slice(commands).ok()?).ok()
}

/// Whether some of these `commands` don't say which keyboard layout their keys
/// were recorded on.
fn commands_without_layout(commands: &[u8]) -> bool {
    commands_read(commands).is_some_and(|rows| rows.iter().any(|c| c.recorded_on.is_none()))
}

/// Which file it is, and when anything about it last changed. Another file
/// never has the same for as long as this one is open.
fn version(file: &Metadata) -> (Identity, (i64, i64)) {
    ((file.dev(), file.ino()), (file.ctime(), file.ctime_nsec()))
}

/// The bytes and permissions of the open `file`. (`shown` is where it is.)
fn read_with_mode(files: &dyn Files, shown: &Path, file: File) -> io::Result<(Zeroizing<Vec<u8>>, u32)> {
    let mode = file.metadata()?.mode() & 0o777;
    Ok((Zeroizing::new(files.read(shown, file)?), mode))
}

/// [`read_with_mode`], or `Interrupted` where another program wrote into the
/// file meanwhile. (Not where it put another in its place.) So it is where
/// `alone` says no before it is read.
fn read_whole(files: &dyn Files, shown: &Path, file: File, alone: impl FnOnce(&File) -> io::Result<bool>) -> io::Result<(Zeroizing<Vec<u8>>, u32)> {
    let written = |file: &File| file.metadata().map(|m| (m.len(), m.mtime(), m.mtime_nsec()));
    let (held, before) = (file.try_clone()?, written(&file)?);
    if !alone(&held)? {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let read = read_with_mode(files, shown, file)?;
    if written(&held)? == before { Ok(read) } else { Err(io::ErrorKind::Interrupted.into()) }
}

/// app_server's settings where [`collect`] has none, read for the layout they
/// say the commands were recorded on. None: nothing has their name. Where they
/// can't be read the layout isn't known, and on another computer the commands
/// would come to other keys. So it is where they are gone once their name was
/// looked at: a link is followed, as app_server does, and may lead to a disk
/// that has gone away.
fn settings_beside(roots: &[(&'static str, PathBuf)], files: &dyn Files) -> io::Result<Option<(Zeroizing<Vec<u8>>, u32)>> {
    let Some(path) = target(roots, Path::new(SETTINGS)) else { return Ok(None) };
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
        Ok(_) => read_whole(files, &path, files.open(&path.canonicalize()?)?, |_| Ok(true)).map(Some),
    }
}

/// The layout that commands which don't say theirs were recorded on, by the
/// `settings` beside them, whether those are exported and imported too or not.
/// None: they say none. An error: they are damaged, and may have said it.
fn layout_said(settings: &[u8]) -> io::Result<Option<(String, String)>> {
    let mut settings: Fields = serde_json::from_slice(settings)?;
    let Some(keyboard) = settings.remove("keyboard") else { return Ok(None) };
    if !keyboard.get().starts_with('{') {
        return Ok(None);
    }
    Ok(recorded_layout(&serde_json::from_str(keyboard.get())?))
}

/// Keep newer fields as raw JSON. Even a valid number in one of them
/// can be too large for serde_json::Value.
fn recorded_layout(keyboard: &Fields) -> Option<(String, String)> {
    use olo_protocol::shortcuts::{COMMANDS_ON, commands_on};
    let fields = [COMMANDS_ON, "layout", "variant"].into_iter().filter_map(|key| Some((key.to_owned(), serde_json::from_str(keyboard.get(key)?.get()).ok()?)));
    commands_on(&serde_json::Value::Object(fields.collect()))
}

/// The `commands` of a backup, from before each said which keyboard layout
/// its keys were recorded `on`. Whatever else a newer Olo has in the list
/// stays there. None: the commands say it.
fn commands_with_layout(commands: &[u8], on: &(String, String)) -> Option<Zeroizing<Vec<u8>>> {
    use olo_protocol::shortcuts::read_commands;
    use serde_json::{from_slice, value::RawValue};
    // (Each field as it is written: a number there may be longer than this
    // Olo can hold.)
    let mut rows: Vec<std::collections::BTreeMap<String, Box<RawValue>>> = from_slice(commands).ok()?;
    let mut said = false;
    for (row, mut command) in rows.iter_mut().zip(read_commands(from_slice(commands).ok()?).ok()?).filter(|(_, c)| c.recorded_on.is_none()) {
        command.recorded_on(on);
        row.insert("recorded_on".into(), serde_json::value::to_raw_value(&command.recorded_on).ok()?);
        said = true;
    }
    said.then(|| serde_json::to_vec_pretty(&rows).ok().map(Zeroizing::new)).flatten()
}

/// The fields of a JSON object, each as it is written: a number there may be
/// longer than this Olo can hold.
type Fields = std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>;

/// Read this desktop's choice while holding the destination folder.
/// A retry can land in a different folder. Keep other fields as raw JSON
/// so a newer desktop's settings and number precision survive the import.
fn keep_otalk(files: &dyn Files, dest: &Path, held: &Destination, bytes: &mut Zeroizing<Vec<u8>>) -> io::Result<()> {
    const KEY: &str = "otalk_enabled";
    let choice = match files.open(&held.path) {
        Ok(file) => {
            let (local, _) = read_whole(files, dest, file, |_| Ok(true))?;
            serde_json::from_slice::<Fields>(&local).ok().and_then(|fields| fields.get(KEY)?.get().parse::<bool>().ok())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let mut fields = match serde_json::from_slice::<Fields>(bytes) {
        Ok(fields) => fields,
        // Pass through a non-object only if it leaves OTalk off here.
        Err(_) if choice.is_none() && !serde_json::from_slice::<Settings>(bytes).is_ok_and(|s| s.otalk_enabled()) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if let Some(enabled) = choice {
        if fields.get(KEY).is_some_and(|field| field.get().parse::<bool>().ok() == Some(enabled)) {
            return Ok(());
        }
        fields.insert(KEY.into(), serde_json::value::to_raw_value(&enabled)?);
    } else if fields.remove(KEY).is_none() {
        return Ok(());
    }
    *bytes = Zeroizing::new(serde_json::to_vec_pretty(&fields)?);
    Ok(())
}

/// The commands in a backup's `settings`, as a `commands.json` of their own.
/// app_server looks for them there only as it starts, and a running one writes
/// the settings again without them. No release kept them there, but builds from
/// before the first one with commands did. Those that don't say their layout
/// get the one that the settings say. Where they name none it is the one that
/// app_server has with such settings: a US one, in the variant they may name.
/// None: there are no commands, or they can't be read.
fn commands_in_settings(settings: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    use serde_json::{from_slice, from_str};
    let keyboard = from_slice::<Fields>(settings).ok()?.remove("keyboard")?;
    let mut fields = from_str::<Fields>(keyboard.get()).ok()?;
    let rows = fields.remove("commands")?;
    let rows = rows.get().as_bytes();
    if commands_read(rows)?.is_empty() {
        return None;
    }
    let on = recorded_layout(&fields).unwrap_or_else(|| {
        let keyboard = from_str::<olo_protocol::KeyboardSettings>(keyboard.get()).unwrap_or_default();
        (keyboard.layout, keyboard.variant)
    });
    Some(commands_with_layout(rows, &on).unwrap_or_else(|| Zeroizing::new(rows.to_vec())))
}

/// The `settings` without the commands in them. None: there are none, or they
/// can't be read.
fn without_commands(settings: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let mut settings: Fields = serde_json::from_slice(settings).ok()?;
    let mut keyboard: Fields = serde_json::from_str(settings.get("keyboard")?.get()).ok()?;
    keyboard.remove("commands")?;
    settings.insert("keyboard".into(), serde_json::value::to_raw_value(&keyboard).ok()?);
    serde_json::to_vec_pretty(&settings).ok().map(Zeroizing::new)
}

/// A replaced settings file can differ in choices we carry through
/// from this machine. Compare the rest as raw JSON, including new fields.
fn only_local_choices_changed(original: Option<(File, FileId)>, path: &Path, incoming: &[u8]) -> bool {
    use serde_json::value::to_raw_value;

    let Some((before, id)) = original else { return false };
    let Ok(current) = open_regular(path) else { return false };
    if !before.metadata().is_ok_and(|m| FileId::from(&m) == id) || !current.metadata().is_ok_and(|m| (m.dev(), m.ino()) != (id.dev, id.ino)) {
        return false;
    }
    let touches = serde_json::from_slice::<Settings>(incoming).is_ok_and(|s| s.security.keys.touches_omitted());
    let rest = |file: File| -> Option<Zeroizing<Vec<u8>>> {
        let mut fields: Fields = serde_json::from_reader(std::io::BufReader::new(file)).ok()?;
        fields.remove("otalk_enabled");
        if touches
            && let Some(mut security) = field::<Fields>(&fields, "security")
            && let Some(mut keys) = field::<Fields>(&security, "keys")
        {
            keys.remove("touches");
            keys.remove("three_touches_type");
            security.insert("keys".into(), to_raw_value(&keys).ok()?);
            fields.insert("security".into(), to_raw_value(&security).ok()?);
        }
        Some(Zeroizing::new(serde_json::to_vec(&fields).ok()?))
    };
    rest(before).is_some_and(|old| rest(current).is_some_and(|new| old == new))
}

/// Keep the lock delay and security key choice on disk too. With no live
/// desktop the next sign-in reads this file. A missing touch count would
/// turn typing on after three touches even where Never was chosen.
fn settings_for_disk(settings: &[u8], roots: &[(&'static str, PathBuf)], files: &dyn Files) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
    use serde_json::{from_slice, from_str, value::to_raw_value};
    let Ok(mut incoming) = from_slice::<olo_protocol::Settings>(settings) else { return Ok(None) };
    let touches = incoming.security.keys.touches_omitted();
    let here =
        if touches || incoming.screen_saver.lock_delay_seconds.is_none() { settings_beside(roots, files)?.and_then(|(bytes, _)| from_slice::<olo_protocol::Settings>(&bytes).ok()) } else { None };
    let before = (incoming.screen_saver.lock_minutes, incoming.screen_saver.lock_delay_seconds);
    lock_delay_for_here(&mut incoming, here.as_ref());
    let saver = incoming.screen_saver;
    let changed = before != (saver.lock_minutes, saver.lock_delay_seconds);
    let keys = here.filter(|h| touches && !h.security.keys.touches_omitted()).map(|h| h.security.keys);
    if keys.is_none() && !changed {
        return Ok(None);
    }
    let within = |fields: &Fields, name: &str| fields.get(name).map_or_else(|| Ok(Fields::new()), |inner| from_str(inner.get()));
    let mut settings: Fields = from_slice(settings)?;
    if let Some(mut keys) = keys {
        keys.put_back_touches(None);
        let mut security = within(&settings, "security")?;
        let mut said = within(&security, "keys")?;
        said.extend(from_str::<Fields>(to_raw_value(&keys)?.get())?);
        security.insert("keys".into(), to_raw_value(&said)?);
        settings.insert("security".into(), to_raw_value(&security)?);
    }
    if changed {
        let mut fields = within(&settings, "screen_saver")?;
        fields.insert("lock_minutes".into(), to_raw_value(&saver.lock_minutes)?);
        fields.insert("lock_delay_seconds".into(), to_raw_value(&saver.lock_delay_seconds)?);
        settings.insert("screen_saver".into(), to_raw_value(&fields)?);
    }
    Ok(Some(Zeroizing::new(serde_json::to_vec_pretty(&settings)?)))
}

// A child between fork and exec holds a copy of each open file. Unlock
// explicitly so a retry can start as soon as this import returns.
struct Locked(File);

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
fn import_only(roots: &[(&'static str, PathBuf)], src: &Path, passphrase: Option<&str>, here: &Here, choice: &Choice, progress: Progress, cancel: &AtomicBool) -> Result<Imported, ImportError> {
    check_roots(roots)?;
    import_selected(roots, &inspect_found(src)?, passphrase, here, choice, progress, cancel)
}

/// Replace the files under `roots` with the backup's parts that
/// `choice` has, and the keyring's secrets with theirs, saving what is
/// there first (all of it); the other parts stay as they are here.
/// `here` is this computer: one made elsewhere is moved in (`rehome`,
/// `Carry`).
pub fn import_selected(
    roots: &[(&'static str, PathBuf)],
    selected: &Selected,
    passphrase: Option<&str>,
    here: &Here,
    choice: &Choice,
    progress: Progress,
    cancel: &AtomicBool,
) -> Result<Imported, ImportError> {
    check_roots(roots)?;
    // Lock the state folder for the whole import, including pruning.
    let state = &roots[1].1;
    if !state.try_exists().map_err(|e| unreadable(state, e).to_string())? {
        collect_noting(roots, &Protected::new(roots, &Disk)?, cancel, |_, _| {})?;
    }
    let guard = open_root(state, true).map_err(|e| unreadable(state, e).to_string())?;
    let config = &roots[0].1;
    if let Err(e) = open_root(config, false)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(unreadable(config, e).to_string().into());
    }
    let guard = match here.files.try_lock(&guard) {
        Ok(()) => Locked(guard),
        Err(std::fs::TryLockError::WouldBlock) => return Err(olo_kit::words::tr("Another import is already running. Wait for it to finish, then try again.").into()),
        Err(std::fs::TryLockError::Error(e)) => return Err(e.to_string().into()),
    };
    let src = &selected.path;
    let input = (selected.id.dev, selected.id.ino);
    let keyring = here.keyring;
    let manifest = selected.manifest.clone();
    let elsewhere = manifest.from_elsewhere(&here.origin);
    let old_home = manifest.from.as_ref().map(|f| f.home.clone()).filter(|h| !h.is_empty() && *h != here.origin.home);
    // Opened first, so a wrong password replaces nothing.
    let mut files: Vec<(PathBuf, u32, Zeroizing<Vec<u8>>)> = Vec::new();
    let mut skipped_login = manifest.omitted_login;
    let (mut settings, mut has_commands) = (None, false);
    let mut commands_folder = false;
    let Sealed { secrets: mut kept, wifi } = contents(selected, passphrase, keyring, |name, mode, bytes| {
        // (By its name as the file it's written to is found: `normal`.)
        let Some(name) = normal(name) else {
            tracing::info!("backup: ignoring {}", name.display());
            return Ok(());
        };
        let path = Path::new(&name);
        commands_folder |= path.starts_with(COMMANDS) && (name != COMMANDS || bytes.is_none());
        let Some(bytes) = bytes else { return Ok(()) };
        if name == SETTINGS && settings.replace(bytes.clone()).is_some() || name == COMMANDS && has_commands {
            return Err(damaged());
        }
        has_commands |= name == COMMANDS;
        if login_file(Path::new(&name)) {
            skipped_login = true;
        } else if choice.has(&app_of(&name)) {
            files.push((PathBuf::from(name), mode, bytes));
        }
        Ok(())
    })?;
    // (Whether the commands go into a file that the backup hasn't.)
    let mut own_file = false;
    if let Some(settings) = settings {
        let at = |name: &str| files.iter().position(|(n, ..)| n == Path::new(name));
        if let Some(at) = at(COMMANDS) {
            // (Damaged ones say none, as if the backup had no settings.)
            if let Ok(Some(on)) = layout_said(&settings)
                && let Some(commands) = commands_with_layout(&files[at].2, &on)
            {
                files[at].2 = commands;
            }
        // (None: the settings aren't chosen, and the commands are part of
        // them.)
        } else if let Some(at) = at(SETTINGS) {
            if has_commands {
                // The backup's commands aren't chosen, and those in its
                // settings were no longer used. The next start would use them
                // if there is no `commands.json` here.
                if let Some(settings) = without_commands(&settings) {
                    files[at].2 = settings;
                }
            } else if let Some(commands) = commands_in_settings(&settings) {
                // Before the settings: app_server may write its own over those
                // as soon as they are there, and the commands in them are the
                // only ones until these are written.
                files.insert(at, (COMMANDS.into(), 0o600, commands));
                own_file = true;
            }
        }
    }
    if commands_folder && (has_commands || own_file) {
        return Err(damaged().into());
    }
    if kept.iter().any(|s| !s.valid()) {
        return Err(olo_kit::words::tr("The backup is damaged.").into());
    }
    kept.retain(|s| match s.kept() {
        Some(k) if k == secrets::SECRETS_KEY => {
            skipped_login = true;
            false
        }
        _ => choice.has(&part_of_secret(s.what())),
    });
    let wifi = wifi.filter(|_| choice.has(WIFI_PART));
    let mut notes = Vec::new();
    if skipped_login {
        notes.push(olo_kit::words::tr("Login keyring: its own files in this backup weren’t imported, so this computer’s login keyring stays as it is. Backups sealed with a password still import Olo’s own passwords and sign-ins through the keyring.").to_string());
    }
    // TABV 2 carries its own wrapped key. Passwords can open it with
    // the previous login password. Keep the choice to omit passwords
    // on an open export, and never replace a v1 key for a v2 vault.
    let mut vaults = files.iter().filter(|(name, ..)| name == Path::new(PASSWORDS_VAULT));
    let wrapped = vaults.next().filter(|(_, _, bytes)| bytes.starts_with(b"TABV\x02"));
    // The header, payload nonce and tag checked by Passwords' Header::read.
    if vaults.next().is_some() || wrapped.is_some_and(|(_, _, bytes)| bytes.len() < 141 + 24 + 16) {
        return Err(olo_kit::words::tr("The backup is damaged.").into());
    }
    let wrapped = wrapped.is_some();
    let has_secret = |k: &secrets::Kept| (*k == secrets::PASSWORDS_KEY && wrapped && manifest.sealed.is_some()) || kept.iter().any(|s| s.kept() == Some(*k));
    // (A backup that names no computer, one from before they did, may be
    // another's: the pool's pair comes only with its key then too; Astra's
    // second review, 2026-11-28, #8: taken for this computer's, it took
    // this one's sidecar away with no key to open the vault it brought.)
    let unknown = manifest.from.is_none();
    let mut skip: Vec<&str> = VAULTS.iter().filter(|(_, k)| (elsewhere || (unknown && *k == secrets::POOL_KEY)) && !has_secret(k)).map(|(f, _)| *f).collect();
    let mut left: Vec<&str> = Vec::new();
    for (_, k) in VAULTS.iter().filter(|(f, _)| skip.contains(f) && files.iter().any(|(n, ..)| n == Path::new(f))) {
        if !left.contains(&k.what) {
            left.push(k.what);
            notes.push(olo_kit::tr!("{}: left as it is here. The backup holds no key to open what it has of it (one exported without passwords and sign-ins holds none).", part_name(k.what)));
        }
    }
    let has = |f: &str| files.iter().any(|(n, ..)| n == Path::new(f));
    let pool_files: Vec<&str> = POOL_PAIR.into_iter().filter(|f| has(f) && !skip.contains(f)).collect();
    let passwords = has(PASSWORDS_VAULT) && !skip.contains(&PASSWORDS_VAULT);

    check_roots(roots)?;
    let protected = Protected::new(roots, &Disk)?;
    let mut targets = Vec::new();
    for (name, ..) in &files {
        let shown = name.to_string_lossy();
        if !left_out(&shown) && !skip.contains(&shown.as_ref()) && !POOL_PAIR.contains(&shown.as_ref()) && name != Path::new(GPUS) {
            targets.push(name.as_path());
        }
    }
    if !pool_files.is_empty() {
        targets.extend(POOL_PAIR.map(Path::new));
    }
    for name in &targets {
        protected.check_target(roots, name)?;
    }
    let mut changes = Vec::new();
    for item in &kept {
        let k = item.kept();
        let what = item.what();
        if k == Some(secrets::POOL_KEY) && pool_files.is_empty() {
            continue;
        }
        if k == Some(secrets::PASSWORDS_KEY) && (!passwords || wrapped) {
            continue;
        }
        if elsewhere && k.is_none_or(|k| k.carry == Carry::SameComputer) {
            notes.push(olo_kit::tr!("{}: sign in again on this computer (each computer signs in as itself).", keyring_label(what)));
            continue;
        }
        let incoming = Zeroizing::new(b64().decode(&item.secret).map_err(|_| olo_kit::words::tr("The backup is damaged.").to_string())?);
        let before = find_key(keyring, &item.attrs(), what)?;
        changes.push(Change { item, before, incoming });
    }
    let mut now = Tuning::default();
    if has(GPUS)
        && let Some(bytes) = here.system.tuning().map_err(|e| {
            tracing::warn!("backup: couldn't read {}: {e}", gpu_tuning::FILE);
            missed(Path::new(gpu_tuning::FILE))
        })?
    {
        now = serde_json::from_slice(&bytes).map_err(|e| {
            tracing::warn!("backup: couldn't parse {}: {e}", gpu_tuning::FILE);
            missed(Path::new(gpu_tuning::FILE))
        })?;
        targets.push(Path::new(GPUS));
    }
    let passwords_guard = if passwords {
        let path = config.join("passwords.lock");
        Some(passwords_lock(here.files, config, &path).map_err(|e| unreadable(&path, e).to_string())?)
    } else {
        None
    };
    // The running desktop takes this same folder lock to save settings.
    // It can finish a newer save while we're making the undo archive.
    let desktop_version = |into: &Destination| -> io::Result<_> {
        let file = match into.path.symlink_metadata() {
            Ok(m) => Some(version(&m)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Ok((folder_id(&into.parent)?, file))
    };
    // OTalk always stays local. An older backup can also leave the key's
    // touch count to the file already here. A new save of only those
    // choices is safe because the locked read below takes the newest ones.
    let mut original = None;
    let mut saved_desktop = if targets.contains(&Path::new(SETTINGS)) {
        let dest = config.join("app_server.json");
        match Destination::open(config, &dest, false).and_then(|d| {
            let saved = desktop_version(&d)?;
            if let Ok(file) = open_regular(&d.path)
                && let Ok(m) = file.metadata()
                && Some(version(&m)) == saved.1
            {
                original = Some((file, FileId::from(&m)));
            }
            Ok(saved)
        }) {
            Ok(saved) => Some(saved),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(unreadable(&dest, e).to_string().into()),
        }
    } else {
        None
    };
    let undo = match backups_dir(roots) {
        Some(dir) if !collect_noting(roots, &protected, cancel, |_, _| {})?.is_empty() || !changes.is_empty() || targets.contains(&Path::new(GPUS)) => {
            let folder = open_directory_at(&guard.0, OsStr::new("backups"), true).map_err(|e| unreadable(&dir, e).to_string())?;
            Some(save_before(roots, &dir, folder, here, cancel, &targets, &changes)?)
        }
        _ => {
            verify_undo(roots, &targets, &[])?;
            if let Some(c) = changes.iter().find(|c| c.replaced().is_some()) {
                return Err(missed_key(c.item.what()).into());
            }
            None
        }
    };
    let before = undo.as_ref().map(|u| u.path.clone());
    let input_salt = manifest.sealed.as_ref().map(|s| s.salt.clone());
    // (Refused: nothing here changed, so the undo backup made for it holds
    // nothing anyone needs. Kept, five retries that each made another undo
    // backup would push out the undo backup of an import that stopped
    // part-way, the only copy of what that import replaced.)
    let refuse = |why: String| {
        // (One run of text: the refusal, ended with its full stop, then what
        // became of a file at the undo backup's name that Backup didn't
        // delete.)
        let why = match discard_undo(undo.as_ref(), here, input_salt.as_deref()) {
            Some(moved) if why.ends_with(['.', '。', '।']) => format!("{why} {moved}"),
            Some(moved) => format!("{why}. {moved}"),
            None => why,
        };
        ImportError::Refused(why)
    };
    let mut protected = vec![input];
    protected.extend(undo.as_ref().map(|u| u.own.id));
    if cancel.load(Ordering::Relaxed) {
        return Err(refuse(cancelled_message()));
    }
    // Token Manager's pair and key, put in as one before anything else
    // (`put_pool`).
    let pool_key = changes.iter().find(|c| c.item.kept() == Some(secrets::POOL_KEY));
    // (`changed`: whether Token Manager's part changed anything, so that the
    // undo backup or this one can put it right; a skip changed nothing.)
    // (The arrival markers an import of this backup writes.)
    let marks = POOL_PAIR.map(|f| elsewhere && pool_key.is_some() && pool_files.contains(&f));
    // (`kept`: of the files written, those the undo backup holds a copy
    // of; a file another program made after it was saved isn't among
    // them; code review, 2026-12-18.)
    let stopped =
        |failed: FailureMessage, retry: Retry, pool: Option<PoolLeft>, changed: bool, written: usize, new_here: usize, kept: usize, settings_written: bool, commands_created: Option<bool>| {
            if let Some(undo) = &undo {
                undo.enroll_retention();
            }
            let (pool_back, undo_runs, again) = remedies(roots, here.files, marks, pool.as_ref(), undo.as_ref(), pool_key);
            // Count uncopied replacements before discounting a derived
            // commands.json or an undo that can no longer run.
            let replaced_without_copy = if undo.is_some() { written - new_here - kept } else { 0 };
            let undo_files = if undo_runs { kept } else { 0 };
            let failed = failed.text(before.as_deref(), undo_runs);
            // Undo can restore an earlier commands.json even when the archive
            // itself supplied only app_server.json.
            let written = written - usize::from(commands_created.is_some());
            let new_here = new_here - usize::from(commands_created == Some(true));
            ImportError::Left(Box::new(Left {
                failed,
                source: src.to_owned(),
                retry,
                pool,
                written,
                new_here,
                replaced_without_copy,
                commands_created,
                settings_written,
                undo: before.clone(),
                undo_pool: changed && pool_back,
                undo_files,
                again,
            }))
        };
    let (mut pool_written, mut written) = (0usize, 0usize);
    // (What Token Manager's part left, and whether it changed anything: a
    // skip changes nothing, whatever it read of the key.)
    let (mut pool, mut pool_changed, mut places) = (None, false, None);
    if !pool_files.is_empty() {
        let pair: Vec<(&Path, u32, &[u8])> = files.iter().filter(|(n, ..)| pool_files.iter().any(|f| n == Path::new(f))).map(|(n, mode, bytes)| (n.as_path(), *mode, bytes.as_slice())).collect();
        let saved = undo.as_ref().map_or([None, None], |u| u.pair);
        match put_pool(roots, here, pool_key, &pair, elsewhere && pool_key.is_some(), &saved) {
            Ok(PoolDone::In { written: n, left, places: found }) => {
                pool_written = n;
                pool_changed = !left.as_it_was();
                pool = Some(left);
                places = Some((found, true));
            }
            Ok(PoolDone::Skipped { why, left, places: found }) => {
                skip.extend(POOL_PAIR);
                notes.push(why);
                pool = Some(left);
                places = Some((found, false));
            }
            Err(PoolFailed { failed, left: None, .. }) => return Err(refuse(failed)),
            Err(PoolFailed { failed, retry, left }) => return Err(stopped(FailureMessage::Text(failed), retry, left, true, 0, 0, 0, false, None)),
        }
        written += pool_written;
    }
    // Read what Token Manager left when the import stops. A skipped part
    // changed nothing, even if another program saved it in the meantime.
    let refresh_pool = |pool: &mut Option<PoolLeft>, pool_changed: &mut bool| {
        if let Some((places, put_in)) = &places {
            let now = pool_now(roots, here, places, pool_key);
            if *put_in {
                *pool_changed = !now.as_it_was();
                *pool = pool_changed.then_some(now);
            } else {
                *pool = Some(now);
            }
        }
    };
    // From here on it runs to the end: each file is replaced whole. One that
    // can't be written stops the import, which then says what it wrote. So does
    // the person, if its folder is another one each time.
    let total: u64 = files.iter().map(|(_, _, b)| b.len() as u64).sum();
    let (mut done, mut settings): (u64, Option<Settings>) = (0, None);
    let mut commands = false;
    let mut commands_created = None;
    let (mut gpus, mut vault) = (None, None);
    let (mut others, mut new_here, mut kept, mut desktop_written) = (0usize, 0usize, 0usize, false);
    for (name, mode, bytes) in files {
        let shown = name.to_string_lossy();
        // (The pool's pair is put back above, as one with its key.)
        if left_out(&shown) || skip.contains(&shown.as_ref()) || POOL_PAIR.contains(&shown.as_ref()) {
            continue;
        }
        // (Put back as root, once the files are: below.)
        if name == Path::new(GPUS) {
            gpus = Some(bytes);
            continue;
        }
        if name == Path::new(PASSWORDS_VAULT) {
            vault = Some((mode, bytes));
            continue;
        }
        let Some((root, dest)) = import_target(roots, &name) else {
            tracing::info!("backup: ignoring {}", name.display());
            continue;
        };
        // Paths under the old home folder, under this one's.
        let moved = old_home.as_deref().and_then(|old| rehome(std::str::from_utf8(&bytes).ok()?, old, &here.origin.home)).map(|t| Zeroizing::new(t.into_bytes()));
        let incoming_len = bytes.len() as u64;
        let mut bytes = moved.unwrap_or(bytes);
        let desktop = name == Path::new(SETTINGS);
        commands |= name == Path::new(COMMANDS);
        if desktop {
            if elsewhere && let Some(own) = without_connectors(&bytes) {
                bytes = Zeroizing::new(own);
            }
            if elsewhere && let Some((own, said)) = widgets_here(&bytes, &meters::sources()) {
                bytes = Zeroizing::new(own);
                notes.extend(said);
            }
        }
        let holds = [COMMANDS, SETTINGS].map(Path::new).contains(&name.as_path());
        // Whether it was a new file here. None: nothing was written, as it was
        // there already. `Interrupted`: another folder has the name of the
        // locked one by now.
        let mut once = || {
            // (Only this file's folder: the state folder is locked already, and
            // waiting for that would never end.)
            let held = if holds { Some(hold_config_folder(here.files, root, &dest, &guard.0, cancel)?) } else { None };
            if desktop && let Some(held) = &held {
                let now = desktop_version(held)?;
                let newer = match saved_desktop {
                    Some((folder, saved)) => folder == now.0 && saved != now.1,
                    None => now.1.is_some(),
                };
                if newer && !only_local_choices_changed(original.take(), &held.path, &bytes) {
                    return Err(io::Error::other(olo_kit::words::tr(olo_protocol::settings_edit::CHANGED)));
                }
                saved_desktop = Some(now);
                keep_otalk(here.files, &dest, held, &mut bytes)?;
            }
            // (In the file alone: a running app_server knows better than the
            // file what is chosen, and is asked after this.)
            let filled = if desktop { settings_for_disk(&bytes, roots, here.files)? } else { None };
            let bytes = filled.as_ref().unwrap_or(&bytes);
            let same = here.files.same(root, &dest, held.as_ref(), bytes, mode);
            if desktop
                && let Some(held) = &held
                && saved_desktop != Some(desktop_version(held)?)
            {
                return Err(io::Error::other(olo_kit::words::tr(olo_protocol::settings_edit::CHANGED)));
            }
            if same {
                let there = held.as_ref().map_or(Ok(true), |held| held.is_at(root, &dest))?;
                return if there { Ok(None) } else { Err(io::ErrorKind::Interrupted.into()) };
            }
            let there = held.as_ref().map_or_else(|| Destination::open(root, &dest, false)?.path.symlink_metadata(), |held| held.path.symlink_metadata());
            let new = there.is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
            here.files.write(root, &dest, held.as_ref(), bytes, mode).map(|()| Some(new))
        };
        // (Then it goes into that one, unless the person has cancelled.)
        let put = loop {
            match once() {
                Err(e) if holds && e.kind() == io::ErrorKind::Interrupted && !cancel.load(Ordering::Relaxed) => {}
                put => break put,
            }
        };
        // (Already as the backup has it: left alone, as nothing would
        // change, so a folder that can't be written doesn't stop the
        // import there. The undo backup of an import stopped by such a
        // folder holds the file as it still is, and puts the rest back.)
        if matches!(put, Ok(None)) {
            if desktop {
                settings = serde_json::from_slice(&bytes).ok();
            }
            written += 1;
            done += incoming_len;
            progress(done, total);
            continue;
        }
        if let Err(e) = &put {
            let cancelled = holds && e.kind() == io::ErrorKind::Interrupted;
            let failed = if cancelled { cancelled_message() } else { write_error(&dest, &here.origin.home, e, false) };
            refresh_pool(&mut pool, &mut pool_changed);
            // (Nothing here changed yet: Token Manager's part skipped or
            // its files the same, and no other file written.)
            if others == 0 && !pool_changed {
                return Err(refuse(failed));
            }
            let retry = if cancelled { Retry::Now } else { Retry::Write };
            return Err(stopped(FailureMessage::Text(failed), retry, pool, pool_changed, others, new_here, kept, desktop_written, commands_created));
        }
        if desktop {
            settings = serde_json::from_slice(&bytes).ok();
            desktop_written = true;
        }
        written += 1;
        others += 1;
        // (A file the undo backup holds was here before the import, even
        // one another program took away just before Backup wrote it:
        // importing the undo backup puts its copy back. Only a file it
        // doesn't hold, and that wasn't here, is new and stays; code
        // review, 2026-12-18.)
        let held = undo.as_ref().is_some_and(|u| u.captured.contains(&name));
        let new = matches!(put, Ok(Some(true))) && !held;
        if own_file && name == Path::new(COMMANDS) {
            commands_created = Some(new);
        }
        new_here += usize::from(new);
        kept += usize::from(held);
        done += incoming_len;
        progress(done, total);
    }
    let mut stored = usize::from(pool_written > 0 && has_secret(&secrets::POOL_KEY));
    let passwords_put = vault.map(|(mode, bytes)| {
        let key = changes.iter().find(|c| c.item.kept() == Some(secrets::PASSWORDS_KEY));
        let result = put_passwords(here, config, config.join("passwords.vault"), undo.as_ref(), &bytes, mode, key);
        (result, bytes.len(), key.is_some())
    });
    drop(passwords_guard);
    if let Some((result, len, has_key)) = passwords_put {
        match result {
            Ok(()) => {
                written += 1;
                stored += usize::from(has_key);
                done += len as u64;
                progress(done, total);
            }
            Err(failure) => {
                refresh_pool(&mut pool, &mut pool_changed);
                if others == 0 && !pool_changed && !failure.key_attempted && failure.vault == Piece::AsItWas {
                    return Err(refuse(failure.reason.text(before.as_deref(), false)));
                }
                let saved = undo.as_ref().and_then(|u| u.passwords);
                let vault_written = failure.vault == Piece::Backups;
                let others = others + usize::from(vault_written);
                let new_here = new_here + usize::from(vault_written && saved.is_none());
                let kept = kept + usize::from(vault_written && saved.is_some());
                return Err(stopped(failure.reason, failure.retry, pool, pool_changed, others, new_here, kept, desktop_written, commands_created));
            }
        }
    }
    for change in changes.iter().filter(|c| !matches!(c.item.kept(), Some(secrets::POOL_KEY | secrets::PASSWORDS_KEY))) {
        let what = change.item.what();
        match change.install(keyring) {
            Ok(_) => stored += 1,
            Err(InstallError::Refused(e)) => notes.push(olo_kit::tr!("{}: couldn’t be saved. {} Import the backup again once the login keyring is ready.", keyring_label(what), e)),
            Err(InstallError::Moved) => notes.push(olo_kit::tr!("Olo skipped the backup’s copy of {} because the login keyring entry changed during the import.", keyring_label(what))),
            // The import has finished, so the whole undo backup is never
            // named here: it can put an old Token Manager vault back beside
            // the key this import brought. Items that share a name
            // (DiskBackup's two) are said once.
            Err(InstallError::Uncertain { replaced }) => {
                let note = uncertain_key(what, replaced, before.as_deref(), false);
                if !notes.contains(&note) {
                    notes.push(note);
                }
            }
        }
    }
    // The saved Wi-Fi networks this computer hasn't saved (one it has
    // keeps its own settings).
    if let Some(w) = &wifi {
        let mut added = Vec::new();
        for n in &w.networks {
            match here.networks.has(&n.ssid) {
                Ok(true) => {}
                Ok(false) => match here.networks.add(n) {
                    Ok(()) => added.push(n.name()),
                    Err(e) => notes.push(olo_kit::tr!("Wi-Fi: “{}” couldn’t be saved here ({}).", n.name(), e)),
                },
                Err(_) => {
                    notes.push(olo_kit::words::tr("Wi-Fi: there’s no NetworkManager here to save the networks in.").into());
                    break;
                }
            }
        }
        if !added.is_empty() {
            notes.push(olo_kit::tr!("Wi-Fi: {} saved here, {}.", if added.len() == 1 { "a network".to_string() } else { format!("{} networks", added.len()) }, list(&added)));
        }
        if !w.left.is_empty() {
            let (what, them) = if w.left.len() == 1 { ("an enterprise network", "it") } else { ("enterprise networks", "them") };
            notes.push(olo_kit::tr!("Wi-Fi: {} didn’t come along ({}, set up with the other computer’s certificates): join {} again here.", list(&w.left), what, them));
        }
    }
    // The GPUs' tuning, kept as Preferences ▸ Power keeps it: as root,
    // polkit asking first, only if it changes anything. From another
    // computer, only what each power mode puts them on: each GPU's own
    // clocks are this one's.
    if let Some(bytes) = gpus {
        match serde_json::from_slice::<Tuning>(&bytes) {
            Ok(theirs) => {
                // (The driver's limits are this computer's, noted as it's set.)
                let wanted = if elsewhere { Tuning { plan: theirs.plan, ..now.clone() } } else { Tuning { driver: now.driver.clone(), ..theirs } };
                if wanted != now {
                    match here.system.set_tuning(&wanted) {
                        Ok(()) if elsewhere => {
                            notes.push(olo_kit::words::tr("Power: what each power mode puts the processors and GPUs on came along; each GPU’s own clocks are this computer’s.").into())
                        }
                        Ok(()) => {}
                        Err(e) => notes.push(olo_kit::tr!("Power: the GPUs’ tuning is as it was here. {} Preferences ▸ Power sets it.", e)),
                    }
                }
            }
            Err(_) => notes.push(olo_kit::words::tr("Power: the backup’s GPU tuning couldn’t be read, so it’s as it was here.").into()),
        }
    }
    if elsewhere {
        // (Said of the pool's files actually put back, never of others
        // written: #6.)
        if pool_written > 0 && has_secret(&secrets::POOL_KEY) {
            notes.push(olo_kit::words::tr("Token Manager: its accounts came in paused. Turn them on here once the other computer’s Token Manager no longer uses them: each sign-in renews itself, and two computers renewing one sign each other out.").into());
        }
        notes.push(if wifi.is_some() {
            olo_kit::words::tr("Bluetooth devices and Touch ID fingerprints belong to each computer: pair and enroll them again here.").into()
        } else {
            olo_kit::words::tr("Bluetooth devices, Wi-Fi networks and Touch ID fingerprints belong to each computer: pair, join and enroll them again here.").into()
        });
        if settings.as_ref().is_some_and(|s| s.keyboard.profile.platform == olo_protocol::shortcuts::Platform::Mac) {
            notes.push(
                olo_kit::words::tr("Keyboard: the Mac profile came along, ⌘ on the Super key (the Windows key on most PC keyboards). Preferences ▸ Keyboard picks another for this keyboard.").into(),
            );
        }
    }
    if let Some(undo) = &undo {
        undo.enroll_retention();
    }
    // Only a completed import prunes older undo archives.
    if let Ok(dir) = open_directory_at(&guard.0, OsStr::new("backups"), false) {
        prune(&stage_contents(&dir), &state.join("backups"), &protected);
        forget_keys(&dir, keyring, None, input_salt.as_deref());
    }
    Ok(Imported { manifest, files: written - usize::from(own_file), secrets: stored, before, settings, commands, notes })
}

/// What Token Manager's part of an import did.
enum PoolDone {
    /// Put in: how many of its pair were written, and its pieces now.
    In { written: usize, left: PoolLeft, places: Places },
    /// Left as it is here, nothing of it touched: the note saying why
    /// (what was read of its key), and its pieces (the key as read).
    Skipped { why: String, left: PoolLeft, places: Places },
}

/// Token Manager's places as `put_pool` found and left them, and the
/// backup's copy of each of the pair (None: it hasn't the file), for a
/// later failure to read again (`pool_now`).
struct Places {
    spots: Vec<Spot>,
    theirs: [Option<Was>; 2],
}

/// Token Manager's part, stopped: the step that failed, what has to change
/// before it can run again, and its pieces (None: all as they were).
struct PoolFailed {
    failed: String,
    retry: Retry,
    left: Option<PoolLeft>,
}

/// One of Token Manager's files or markers as read: missing, a plain file
/// (its bytes and mode), or something else (a folder, a link).
#[derive(Clone, PartialEq, Eq)]
enum Was {
    Missing,
    File(Zeroizing<Vec<u8>>, u32),
    Other,
}

fn state(files: &dyn Files, root: &Path, path: &Path) -> io::Result<Was> {
    let held = match Destination::open(root, path, false) {
        Ok(held) => held,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Was::Missing),
        Err(e) => return Err(e),
    };
    match held.path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Was::Missing),
        Err(e) => Err(e),
        Ok(m) if m.file_type().is_file() => {
            let file = open_regular(&held.path)?;
            let mode = file.metadata()?.mode() & 0o777;
            Ok(Was::File(Zeroizing::new(files.read(path, file)?), mode))
        }
        Ok(_) => Ok(Was::Other),
    }
}

/// One of Token Manager's paths: what was there before the import, what
/// the import meant to put there (the backup's file, or nothing where it
/// takes the file away), and the same once it succeeded (`put`). Only what
/// succeeded is put back: a write that failed may still have landed, and
/// the same bytes there may be another program's.
struct Spot {
    path: PathBuf,
    was: Was,
    meant: Option<Was>,
    put: Option<Was>,
}

impl Spot {
    /// Put back what was here, where this import changed it and it still
    /// holds what the import put there (another change is left alone); then
    /// read again.
    fn undo(&self, files: &dyn Files, root: &Path) -> Piece {
        let Some(put) = &self.put else { return self.look(files, root) };
        match state(files, root, &self.path) {
            Err(_) => return Piece::Unchecked,
            Ok(now) if now == self.was => return Piece::AsItWas,
            Ok(Was::Missing) if *put != Was::Missing => return Piece::Gone,
            Ok(now) if now != *put => return Piece::Changed,
            Ok(_) => {}
        }
        let undone = match &self.was {
            Was::File(bytes, mode) => files.write(root, &self.path, None, bytes, *mode),
            Was::Missing => files.remove(Some(root), &self.path),
            // (Refused before anything changed.)
            Was::Other => Ok(()),
        };
        if let Err(e) = undone {
            tracing::warn!("backup: {} couldn't be put back: {e}", self.path.display());
        }
        self.look(files, root)
    }

    /// How it reads now.
    fn look(&self, files: &dyn Files, root: &Path) -> Piece {
        self.look_beside(files, root, None)
    }

    /// How it reads now, the backup's copy (`theirs`) counted as the
    /// backup's too: after a skip Backup meant nothing there, and another
    /// program can have put that copy in (code review, 2026-12-18).
    fn look_beside(&self, files: &dyn Files, root: &Path, theirs: Option<&Was>) -> Piece {
        match state(files, root, &self.path) {
            Err(_) => Piece::Unchecked,
            Ok(now) if now == self.was => Piece::AsItWas,
            Ok(Was::Missing) if self.meant == Some(Was::Missing) => Piece::Taken,
            Ok(now) if self.meant.as_ref() == Some(&now) || theirs == Some(&now) => Piece::Backups,
            Ok(Was::Missing) => Piece::Gone,
            Ok(_) => Piece::Changed,
        }
    }

    /// Whether it's here and known to be as it was, and the backup's
    /// (`theirs`: the backup's copy, None where it hasn't the file), from
    /// how it was last read (`piece`).
    fn known(&self, piece: Piece, theirs: Option<&Was>) -> Known {
        let now = match piece {
            Piece::AsItWas => &self.was,
            Piece::Backups => self.meant.as_ref().or(theirs).unwrap_or(&self.was),
            _ => return Known::default(),
        };
        match now {
            Was::File(bytes, _) => Known { this: matches!(&self.was, Was::File(was, _) if was == bytes), backup: matches!(theirs, Some(Was::File(b, _)) if b == bytes) },
            _ => Known::default(),
        }
    }

    /// What the import made of it, when it went through.
    fn done(&self) -> Piece {
        match &self.put {
            Some(Was::Missing) if self.was != Was::Missing => Piece::Taken,
            Some(put) if *put != self.was => Piece::Backups,
            _ => Piece::AsItWas,
        }
    }

    /// Write `bytes` there, and note it once it's done.
    fn write(&mut self, files: &dyn Files, root: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
        self.meant = Some(Was::File(Zeroizing::new(bytes.to_vec()), mode));
        files.write(root, &self.path, None, bytes, mode)?;
        self.put = self.meant.clone();
        Ok(())
    }

    /// Take the file away, and note it once it's done (one already gone
    /// was taken by something else).
    fn remove(&mut self, files: &dyn Files, root: &Path) -> Result<(), (String, Retry)> {
        self.meant = Some(Was::Missing);
        match files.remove(Some(root), &self.path) {
            Ok(()) => self.put = Some(Was::Missing),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err((olo_kit::tr!("Token Manager: “{}” couldn’t be taken away: {}", self.path.display(), e), Retry::Remove)),
        }
        Ok(())
    }
}

fn passwords_lock(files: &dyn Files, root: &Path, path: &Path) -> io::Result<Locked> {
    let held = Destination::open(root, path, true)?;
    let lock = File::options().write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(&held.path)?;
    if !lock.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    match files.try_lock(&lock) {
        Ok(()) => Ok(Locked(lock)),
        Err(std::fs::TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

enum FailureMessage {
    Text(String),
    PasswordsKey { replaced: bool, rollback: String },
}

impl FailureMessage {
    fn text(self, undo: Option<&Path>, full_undo: bool) -> String {
        match self {
            Self::Text(text) => text,
            Self::PasswordsKey { replaced, rollback } => {
                let mut text = uncertain_key(secrets::PASSWORDS_KEY.what, replaced, undo, full_undo);
                text.push_str(&rollback);
                text
            }
        }
    }
}

struct PasswordsFailed {
    reason: FailureMessage,
    retry: Retry,
    vault: Piece,
    key_attempted: bool,
}

/// Install a vault and its legacy key with Passwords' store lock held.
/// The undo archive contains the snapshot checked before the first write.
fn put_passwords(here: &Here, root: &Path, path: PathBuf, undo: Option<&Undo>, bytes: &[u8], mode: u32, key: Option<&Change<'_>>) -> Result<(), PasswordsFailed> {
    let files = here.files;
    let file_failure =
        |path: &Path, e: io::Error, vault| PasswordsFailed { reason: FailureMessage::Text(write_error(path, &here.origin.home, &e, false)), retry: Retry::Write, vault, key_attempted: false };
    let was = state(files, root, &path).map_err(|e| file_failure(&path, e, Piece::AsItWas))?;
    let recorded = match &was {
        Was::Missing => None,
        Was::File(bytes, mode) => Some((digest(bytes), *mode)),
        Was::Other => return Err(file_failure(&path, io::ErrorKind::InvalidInput.into(), Piece::AsItWas)),
    };
    if recorded != undo.and_then(|undo| undo.passwords) {
        return Err(file_failure(&path, io::ErrorKind::ResourceBusy.into(), Piece::AsItWas));
    }
    let what = secrets::PASSWORDS_KEY.what;
    let key_not_current = || FailureMessage::Text(olo_kit::words::tr("Backup couldn’t confirm that the Passwords key in the login keyring was still the same.").into());
    let same_key = |change: &Change<'_>| here.keyring.find(&change.item.attrs()).map(|now| now.map(Zeroizing::new) == change.before);
    if let Some(change) = key {
        let current = same_key(change);
        if !matches!(current, Ok(true)) {
            let retry = if current.is_err() { Retry::Keyring } else { Retry::Now };
            return Err(PasswordsFailed { reason: key_not_current(), retry, vault: Piece::AsItWas, key_attempted: false });
        }
    }
    let mut spot = Spot { path, was, meant: None, put: None };
    if !files.same(root, &spot.path, None, bytes, mode)
        && let Err(e) = spot.write(files, root, bytes, mode)
    {
        return Err(file_failure(&spot.path, e, spot.look(files, root)));
    }
    let Some(change) = key else { return Ok(()) };
    let attrs = change.item.attrs();
    let before = change.before.as_ref().map(|value| value.as_slice());
    let key_attempted = before != Some(change.incoming.as_slice());
    let (mut reason, retry) = if key_attempted {
        if here.keyring.put_secret(&change.item.label, &attrs, before, &change.incoming).is_ok() {
            return Ok(());
        }
        let current = here.keyring.find(&attrs).map(|value| value.map(Zeroizing::new));
        if current.as_ref().is_ok_and(|value| value.as_ref() == Some(&change.incoming)) {
            return Ok(());
        }
        let reason = if current.is_ok_and(|value| value == change.before) {
            let error = olo_kit::words::tr("The login keyring reported an error.");
            FailureMessage::Text(olo_kit::tr!("Couldn’t save {}: {}.", what, error.trim_end_matches(['.', '。', '।'])))
        } else {
            let replaced = before.is_some() && !matches!(spot.was, Was::Missing);
            FailureMessage::PasswordsKey { replaced, rollback: String::new() }
        };
        (reason, Retry::Keyring)
    } else {
        match same_key(change) {
            Ok(true) => return Ok(()),
            Ok(false) => (key_not_current(), Retry::Now),
            Err(_) => (key_not_current(), Retry::Keyring),
        }
    };
    let vault = spot.undo(files, root);
    if vault != Piece::AsItWas {
        let name = olo_kit::tr!("“{}”", crate::terminal::tilde(&spot.path, Path::new(&here.origin.home)));
        let rollback = if vault == Piece::Backups && matches!(spot.was, Was::Missing) { olo_kit::tr!("Couldn’t remove {}. {}", name, "") } else { olo_kit::tr!("Couldn’t restore: {}.", name) };
        let detail = match &mut reason {
            FailureMessage::Text(text) => text,
            FailureMessage::PasswordsKey { rollback, .. } => rollback,
        };
        detail.push(' ');
        detail.push_str(rollback.trim_end());
    }
    // A keyring write that did not answer can still land.
    Err(PasswordsFailed { reason, retry, vault, key_attempted })
}

/// What the key step does once the files are in.
#[derive(Clone, Copy)]
enum KeyStep<'c> {
    /// The backup has no key for Token Manager.
    Nothing,
    /// The key here is the backup's already: read again at the end, never
    /// written.
    Same(&'c Change<'c>),
    /// Written once, last.
    Put(&'c Change<'c>),
}

/// Token Manager's pair and key, put in as one under its store lock,
/// held to the end (Astra's second review, 2026-11-28, #6 and #17; the
/// reviews of 2026-12-18).
/// - Each piece is read first. One Backup couldn't put back (a folder, a
///   link, a file it can't read) refuses the import, as does a pair that
///   changed since the undo backup saved it (`saved`): Token Manager
///   saved meanwhile, and the undo backup would bring back older accounts.
/// - The key is read. If it isn't what the undo backup saved (`before`),
///   or can't be read, Token Manager is left as it is and the import goes
///   on without it.
/// - Then the files: `pool-restored.json` first (a running Token Manager
///   checks it before each save and opens its files again instead of
///   saving over them), the arrival markers from another computer, the pair,
///   and the member the backup lacks taken away.
/// - The key last, once. The keyring compares and writes in two calls, a
///   write that reported an error can still land after the read that
///   follows it, and a key written back could be another program's, so
///   Backup never writes it back.
///
/// On a failure only what this import wrote, and still finds there, is put
/// back, and each piece is read again for the report.
fn put_pool(roots: &[(&'static str, PathBuf)], here: &Here, key: Option<&Change>, pair: &[(&Path, u32, &[u8])], from_elsewhere: bool, saved: &PairSaved) -> Result<PoolDone, PoolFailed> {
    let refused = |failed: String| PoolFailed { failed, retry: Retry::Now, left: None };
    let files = here.files;
    let root = &roots[0].1;
    let _lock = pool_lock(roots, files).map_err(|e| refused(pool_unlocked(&e)))?;
    let has = |f: &str| pair.iter().any(|(n, ..)| *n == Path::new(f));
    // The pair, then `pool-restored.json` and the two arrival markers, and
    // whether this import writes each marker.
    let [vault_file, sidecar] = POOL_PAIR;
    let wanted = [true, true, true, from_elsewhere && has(vault_file), from_elsewhere && has(sidecar)];
    let mut spots = Vec::new();
    for (f, used) in [vault_file, sidecar, RESTORED, ARRIVED, LATER_ARRIVED].into_iter().zip(wanted) {
        let Some(path) = target(roots, Path::new(f)) else { return Err(refused(olo_kit::tr!("Token Manager: “{}” isn’t a plain file Backup can read.", f))) };
        let was = match state(files, root, &path) {
            Ok(Was::Other) if used => return Err(refused(olo_kit::tr!("Token Manager: “{}” isn’t a plain file Backup can read.", path.display()))),
            Ok(was) => was,
            Err(e) if used => return Err(refused(unreadable(&path, e).to_string())),
            Err(_) => Was::Other,
        };
        spots.push(Spot { path, was, meant: None, put: None });
    }
    for (spot, saved) in spots.iter().zip(saved) {
        let now = match &spot.was {
            Was::File(bytes, mode) => Some((digest(bytes), *mode)),
            _ => None,
        };
        if now != *saved {
            return Err(refused(olo_kit::words::tr("Token Manager’s files changed while Backup worked. Import the backup again.").into()));
        }
    }
    // (The backup's copy of each of the pair.)
    let theirs = POOL_PAIR.map(|f| pair.iter().find(|(n, ..)| *n == Path::new(f)).map(|(_, mode, b)| Was::File(Zeroizing::new(b.to_vec()), *mode)));
    let places = |spots: Vec<Spot>| Places { spots, theirs: theirs.clone() };
    // The key as the undo backup saved it, or Token Manager left as it is.
    let step = match key {
        None => KeyStep::Nothing,
        Some(c) => {
            let before = c.before.as_deref().map(|b| b.as_slice());
            // (Left as it is: what's known of each piece, the key as read.)
            let skipped = |why: String, key: Piece, spots: Vec<Spot>| {
                let incoming = key == Piece::Backups;
                let mut known = [Known { this: false, backup: incoming }, Known::default(), Known::default()];
                for (i, spot) in spots.iter().take(2).enumerate() {
                    known[i + 1] = spot.known(Piece::AsItWas, theirs[i].as_ref());
                }
                Ok(PoolDone::Skipped { why, left: PoolLeft { key, known, ..PoolLeft::untouched() }, places: places(spots) })
            };
            match here.keyring.find(&c.item.attrs()) {
                // (No keyring error is said or logged here or below: the
                // service's text could hold anything; code review,
                // 2026-12-18.)
                Err(_) => return skipped(olo_kit::words::tr("Token Manager: left as it is here, because the login keyring couldn’t be read.").into(), Piece::Unchecked, spots),
                Ok(now) if now.as_deref() != before => {
                    let (why, read) = match now.as_deref() {
                        Some(k) if k == c.incoming.as_slice() => ("Token Manager: left as it is here, because the login keyring already held the backup’s key when Backup checked it.", Piece::Backups),
                        None => ("Token Manager: left as it is here, because the login keyring no longer held its earlier key when Backup checked it.", Piece::Gone),
                        Some(_) => ("Token Manager: left as it is here, because the login keyring held a different key when Backup checked it.", Piece::Changed),
                    };
                    return skipped(olo_kit::words::tr(why).into(), read, spots);
                }
                Ok(_) if before == Some(c.incoming.as_slice()) => KeyStep::Same(c),
                Ok(_) => KeyStep::Put(c),
            }
        }
    };
    let [v, l, restored, arrived, later_arrived] = &mut spots[..] else { unreachable!("five spots") };
    let mut written = 0;
    let write = |spot: &mut Spot, bytes: &[u8], mode| spot.write(files, root, bytes, mode).map_err(|e| (write_error(&spot.path, &here.origin.home, &e, true), Retry::Write));
    let mut files_in = || -> Result<(), (String, Retry)> {
        if restored.was == Was::Missing {
            write(restored, b"{}\n", 0o600)?;
        }
        // (From elsewhere, its accounts paused as Token Manager next opens
        // them: said before they're there, #9.)
        for (marker, used) in [(&mut *arrived, wanted[3]), (&mut *later_arrived, wanted[4])] {
            if used && marker.was == Was::Missing {
                write(marker, b"{}\n", 0o600)?;
            }
        }
        for (spot, f) in [(&mut *v, vault_file), (&mut *l, sidecar)] {
            match pair.iter().find(|(n, ..)| *n == Path::new(f)) {
                Some((_, mode, bytes)) => {
                    write(spot, bytes, *mode)?;
                    written += 1;
                }
                // (Whichever of the pair the backup hasn't, taken away:
                // left here, it would come back beside the backup's, or fail
                // to open with its key; Astra's review, #1, the second, #5,
                // Neon's, #10.)
                None if matches!(spot.was, Was::File(..)) => spot.remove(files, root)?,
                None => {}
            }
        }
        Ok(())
    };
    let mut failed = files_in().err();
    let files_failed = failed.is_some();
    // The key, last and once: what the keyring holds at the end decides.
    // (`key_said`: the failure says what the key is.)
    let (mut key_piece, mut key_said) = (Piece::AsItWas, false);
    if failed.is_none() {
        match step {
            KeyStep::Nothing => {}
            KeyStep::Same(c) => match here.keyring.find(&c.item.attrs()) {
                Ok(Some(now)) if now == *c.incoming => {}
                Ok(None) => {
                    (key_piece, key_said) = (Piece::Gone, true);
                    failed = Some((olo_kit::words::tr("Token Manager’s key was missing from the login keyring after Backup wrote Token Manager’s files.").into(), Retry::Now));
                }
                Ok(Some(_)) => {
                    (key_piece, key_said) = (Piece::Changed, true);
                    failed = Some((olo_kit::words::tr("Token Manager’s key in the login keyring changed while Backup wrote Token Manager’s files.").into(), Retry::Now));
                }
                Err(_) => {
                    (key_piece, key_said) = (Piece::Unchecked, true);
                    failed = Some((olo_kit::words::tr("The login keyring couldn’t be read after Backup wrote Token Manager’s files.").into(), Retry::Keyring));
                }
            },
            KeyStep::Put(c) => {
                let attrs = c.item.attrs();
                key_piece = Piece::Backups;
                if here.keyring.put_secret(&c.item.label, &attrs, c.before.as_deref().map(|b| b.as_slice()), &c.incoming).is_err() {
                    tracing::warn!("backup: the login keyring didn't confirm Token Manager's key");
                    key_piece = match here.keyring.find(&attrs) {
                        Ok(Some(now)) if now == *c.incoming => Piece::Backups,
                        Ok(now) if now.as_deref() == c.before.as_deref().map(|b| b.as_slice()) => Piece::Uncertain,
                        Ok(None) => Piece::Gone,
                        Ok(Some(_)) => Piece::Changed,
                        Err(_) => Piece::Unchecked,
                    };
                    if key_piece != Piece::Backups {
                        failed = Some((olo_kit::words::tr("The login keyring reported an error while saving Token Manager’s key.").into(), Retry::Keyring));
                    }
                }
            }
        }
    }
    let known = |key_piece: Piece, v: &Spot, vault: Piece, l: &Spot, later: Piece| known_of(key, key_piece, [(v, vault, theirs[0].as_ref()), (l, later, theirs[1].as_ref())]);
    let Some((failed, retry)) = failed else {
        let (vault, later) = (v.done(), l.done());
        let known = known(key_piece, v, vault, l, later);
        let left = PoolLeft { key: key_piece, vault, later, arrived: arrived.done(), later_arrived: later_arrived.done(), restored: restored.done(), known, key_said };
        return Ok(PoolDone::In { written, left, places: places(spots) });
    };
    // What this import wrote, and still finds, put back; a marker it wrote
    // stays while the file it's for isn't back.
    let vault_piece = v.undo(files, root);
    let later_piece = l.undo(files, root);
    // The key, where a file failed before the key's step: read again, never
    // written, since another program can have changed it meanwhile (code
    // review, 2026-12-18). A write of Backup's that failed stays as it was
    // read after it (`Uncertain` and the rest).
    if files_failed && let KeyStep::Same(c) | KeyStep::Put(c) = step {
        let before = c.before.as_deref().map(|b| b.as_slice());
        key_piece = match here.keyring.find(&c.item.attrs()) {
            Ok(now) if now.as_deref() == before => Piece::AsItWas,
            Ok(Some(now)) if now == *c.incoming => Piece::Backups,
            Ok(None) => Piece::Gone,
            Ok(Some(_)) => Piece::Changed,
            Err(_) => Piece::Unchecked,
        };
    }
    // (A marker this import didn't try to write isn't its to report.)
    let back = |spot: &Spot, ok: bool| match (&spot.meant, &spot.put) {
        (None, _) => Piece::AsItWas,
        (_, Some(_)) if ok => spot.undo(files, root),
        _ => spot.look(files, root),
    };
    let left = PoolLeft {
        key: key_piece,
        vault: vault_piece,
        later: later_piece,
        restored: back(restored, vault_piece == Piece::AsItWas && later_piece == Piece::AsItWas),
        arrived: back(arrived, vault_piece == Piece::AsItWas),
        later_arrived: back(later_arrived, later_piece == Piece::AsItWas),
        known: known(key_piece, v, vault_piece, l, later_piece),
        key_said,
    };
    Err(PoolFailed { failed, retry, left: (!left.as_it_was()).then_some(left) })
}

/// What the key and the pair are known to be, from how each was last read
/// (each of the pair with the backup's copy of it, None where the backup
/// hasn't the file).
fn known_of(key: Option<&Change>, key_piece: Piece, pair: [(&Spot, Piece, Option<&Was>); 2]) -> [Known; 3] {
    let key = match key {
        None => Known { this: true, backup: true },
        Some(c) => {
            let same = c.before.as_deref().map(|b| b.as_slice()) == Some(c.incoming.as_slice());
            match key_piece {
                Piece::AsItWas => Known { this: true, backup: same },
                Piece::Backups => Known { this: same, backup: true },
                _ => Known::default(),
            }
        }
    };
    let [(v, vault, a), (l, later, b)] = pair;
    [key, v.known(vault, a), l.known(later, b)]
}

/// Token Manager's pieces as they are now, once a later file has stopped
/// the import. `put_pool` let its lock go when its part was in or left
/// as it is, and a running Token Manager can have opened, saved or taken
/// away its files and used its markers since, so each place it found is
/// read again under the lock, and the key from the keyring (code review,
/// 2026-12-18). Nothing is put back: another program may have used it
/// all. Without the lock, the files and markers are unchecked. A marker
/// this import didn't write isn't its to report.
fn pool_now(roots: &[(&'static str, PathBuf)], here: &Here, places: &Places, key: Option<&Change>) -> PoolLeft {
    let [v, l, restored, arrived, later_arrived] = &places.spots[..] else { unreachable!("five places") };
    let files = here.files;
    let lock = pool_lock(roots, files);
    let [a, b] = places.theirs.each_ref().map(Option::as_ref);
    let look = |spot: &Spot, theirs: Option<&Was>, ours: bool| match &lock {
        _ if !ours => Piece::AsItWas,
        Ok(_) => spot.look_beside(files, &roots[0].1, theirs),
        Err(_) => Piece::Unchecked,
    };
    let (vault, later) = (look(v, a, true), look(l, b, true));
    let key_piece = key.map_or(Piece::AsItWas, |c| {
        let before = c.before.as_deref().map(|b| b.as_slice());
        match here.keyring.find(&c.item.attrs()) {
            Ok(now) if now.as_deref() == before => Piece::AsItWas,
            Ok(Some(now)) if now == *c.incoming => Piece::Backups,
            Ok(None) => Piece::Gone,
            Ok(Some(_)) => Piece::Changed,
            Err(_) => Piece::Unchecked,
        }
    });
    PoolLeft {
        key: key_piece,
        vault,
        later,
        restored: look(restored, None, restored.meant.is_some()),
        arrived: look(arrived, None, arrived.meant.is_some()),
        later_arrived: look(later_arrived, None, later_arrived.meant.is_some()),
        known: known_of(key, key_piece, [(v, vault, a), (l, later, b)]),
        key_said: false,
    }
}

/// What can put things right from what an import left (`left`: Token
/// Manager's pieces, None where its part didn't run): whether Backup would
/// import the undo backup, and whether that would put back what isn't as
/// it was of Token Manager's (the undo backup holds its files, and its key
/// or the key wasn't touched); and whether Backup would import this backup
/// again. Each import is checked as it would find Token Manager's places
/// (`marks`: the arrival markers this backup writes): one that isn't a
/// plain file, or can't be read, refuses it before anything changes
/// (`put_pool`; code review, 2026-12-18). The undo backup isn't offered
/// where it holds Token Manager's pair without a key and the pair here is
/// no longer that one: it would put it back beside a key that can't open
/// it. An import that replaces a key
/// needs one of Token Manager's files here (`write_backup`'s undo check),
/// so with none here it runs only where the key is known to be the one it
/// brings.
fn remedies(roots: &[(&'static str, PathBuf)], files: &dyn Files, marks: [bool; 2], left: Option<&PoolLeft>, undo: Option<&Undo>, key: Option<&Change>) -> (bool, bool, bool) {
    let read = |f: &str| target(roots, Path::new(f)).map_or_else(|| Err(io::ErrorKind::InvalidInput.into()), |p| state(files, &roots[0].1, &p));
    let stuck = |r: &io::Result<Was>| matches!(r, Err(_) | Ok(Was::Other));
    let pair = POOL_PAIR.map(read);
    let here = pair.iter().any(|r| matches!(r, Ok(Was::File(..))));
    // (Token Manager's pair and `pool-restored.json` are read by every
    // import of its part, the arrival markers by one from elsewhere.)
    let blocked = pair.iter().any(stuck) || stuck(&read(RESTORED));
    let blocked_again = blocked || [ARRIVED, LATER_ARRIVED].into_iter().zip(marks).any(|(f, used)| used && stuck(&read(f)));
    let key_piece = left.map_or(Piece::AsItWas, |l| l.key);
    let before = key.and_then(|c| c.before.as_deref().map(|b| b.as_slice()));
    // What the key here can be now (None: not known). After a write of
    // Backup's own that it couldn't confirm, the one before or the
    // backup's; after a read of another, anything.
    let now: Option<Vec<Option<&[u8]>>> = key.and_then(|c| {
        let incoming = Some(c.incoming.as_slice());
        match key_piece {
            Piece::AsItWas => Some(vec![before]),
            Piece::Backups => Some(vec![incoming]),
            Piece::Gone => Some(vec![None]),
            Piece::Uncertain | Piece::Unchecked => Some(vec![before, incoming]),
            Piece::Changed | Piece::Taken => None,
        }
    });
    let runs = |brings: Option<&[u8]>| here || brings.is_none() || now.as_ref().is_some_and(|all| all.iter().all(|k| k.is_none() || *k == brings));
    // (An undo backup that holds Token Manager's pair and no key was made
    // with no key here, and its import puts that pair back beside whatever
    // key is here then. It runs only where the pair here is still the one
    // it holds, members missing too, whatever an import or another program
    // did since; code review, 2026-12-18.)
    let same_pair = |u: &Undo| {
        pair.iter().zip(u.pair).all(|(now, saved)| match now {
            Ok(Was::File(bytes, mode)) => saved == Some((digest(bytes), *mode)),
            Ok(Was::Missing) => saved.is_none(),
            _ => false,
        })
    };
    let keyless = |u: &Undo| u.pair.iter().any(Option::is_some) && !u.pool_key && !same_pair(u);
    let undo_runs = undo.is_some_and(|u| (!u.pool_key || runs(before)) && !(blocked && u.pair.iter().any(Option::is_some)) && !keyless(u));
    // (Only an arrival marker or `pool-restored.json` left: the undo backup
    // has nothing of Token Manager's to put back, and leaves the markers.)
    let changed = left.is_some_and(|l| [l.vault, l.later, l.key].iter().any(|p| *p != Piece::AsItWas));
    let pool_back = changed && undo_runs && undo.is_some_and(|u| u.pair.iter().any(Option::is_some) && (u.pool_key || key_piece == Piece::AsItWas));
    let again = runs(key.map(|c| c.incoming.as_slice())) && !(left.is_some() && blocked_again);
    (pool_back, undo_runs, again)
}

/// Translate the label without changing the name used by the archive,
/// a saved selection, an agent or `--only`.
fn part_label(part: &str) -> String {
    use olo_kit::words::{lookup, tr};
    let name = part_name(part);
    match name {
        UNKNOWN_SECRET => keyring_label(name).to_owned(),
        "Todo reminders" => lookup("To-Do Reminders").unwrap_or(name).to_owned(),
        WIFI_PART => lookup(WIFI_SECRET).unwrap_or(name).to_owned(),
        POWER_PART => olo_kit::tr!("{} ({})", tr("Power"), tr("Preferences")),
        _ => lookup(name).unwrap_or(name).to_owned(),
    }
}

/// A, B and C (unquoted).
fn list_plain(names: &[String]) -> String {
    match names.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => olo_kit::tr!("{} and {}", rest.join(", "), last),
        None => String::new(),
    }
}

/// "A, B and C".
fn list(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("“{n}”")).collect();
    match quoted.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}

fn partial(dest: &Path, mode: u32) -> io::Result<tempfile::NamedTempFile> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = dest.parent().ok_or(io::ErrorKind::InvalidInput)?;
    // (Opened here, not by `tempfile_in`: its errors, and those of writes
    // through the `NamedTempFile`, end with the draft's random name, which
    // a stopped import would show the person.)
    tempfile::Builder::new().suffix(".partial").make_in(dir, |path| std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(mode).open(path))
}

fn sync_folder(dest: &Path, shown: &Path) {
    sync_published(dest, shown, &Disk);
}

fn sync_published(dest: &Path, shown: &Path, files: &dyn Files) -> bool {
    // The rename has published the file. A folder sync failure must not
    // discard its key or start a rollback.
    let dir = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    loop {
        match files.sync_parent(dir) {
            Ok(()) => return true,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // Some file systems cannot sync folders. A write-only folder
            // may also prevent us from opening it for sync.
            Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP | libc::EACCES)) => return true,
            Err(e) => {
                tracing::warn!("backup: saved {}, but its folder couldn't be synced: {e}", shown.display());
                return false;
            }
        }
    }
}

fn sync_file(file: &File) -> io::Result<()> {
    #[cfg(test)]
    if tests::SKIP_SYNC.get() {
        return Ok(());
    }
    file.sync_all()
}

fn sync_directory(dir: &Path) -> io::Result<()> {
    sync_file(&File::options().read(true).custom_flags(libc::O_DIRECTORY).open(dir)?)
}

fn publish(draft: tempfile::NamedTempFile, dest: &Path, shown: &Path) -> io::Result<()> {
    publish_to(draft, dest, shown, &Disk).map(drop)
}

/// A published file stays in place even if the disk then reports an
/// error. Only a failure before publication allows discarding its key.
fn publish_to(draft: tempfile::NamedTempFile, dest: &Path, shown: &Path, files: &dyn Files) -> io::Result<bool> {
    draft.persist(dest).map_err(|e| e.error)?;
    Ok(sync_published(dest, shown, files))
}

fn write_atomic(dest: &Path, shown: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    std::fs::create_dir_all(dest.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    publish(drafted(dest, bytes, mode)?, dest, shown)
}

/// `bytes` on the disk beside `dest`, ready to be put there.
fn drafted(dest: &Path, bytes: &[u8], mode: u32) -> io::Result<tempfile::NamedTempFile> {
    use std::os::unix::fs::PermissionsExt;
    let mut draft = partial(dest, 0o600)?;
    draft.as_file_mut().write_all(bytes)?;
    draft.as_file().set_permissions(std::fs::Permissions::from_mode(mode))?;
    sync_file(draft.as_file())?;
    Ok(draft)
}

/// An import or its undo backup that couldn't take Token Manager's lock.
fn pool_unlocked(e: &io::Error) -> String {
    olo_kit::tr!("Backup couldn’t lock Token Manager’s files: {}", e)
}

fn missed(path: &Path) -> String {
    olo_kit::tr!("Backup couldn’t save a copy of “{}” first. Nothing was changed, since the import couldn’t be undone.", path.display())
}

/// Every local file the import would replace or delete must be in the undo backup.
fn verify_undo(roots: &[(&'static str, PathBuf)], targets: &[&Path], saved: &[FileEntry]) -> Result<(), String> {
    let captured: std::collections::HashSet<_> = saved.iter().map(|f| Path::new(&f.path)).collect();
    for &name in targets {
        if captured.contains(name) {
            continue;
        }
        if name == Path::new(GPUS) {
            return Err(missed(Path::new(gpu_tuning::FILE)));
        }
        if let Some((root, path)) = import_target(roots, name) {
            match Destination::open(root, &path, false).and_then(|held| held.path.symlink_metadata()) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(unreadable(&path, e).to_string()),
                Ok(m) if !m.is_file() && POOL_PAIR.map(Path::new).contains(&name) => return Err(olo_kit::tr!("Token Manager: “{}” isn’t a plain file Backup can read.", path.display())),
                Ok(m) if m.is_dir() => return Err(unreadable(&path, io::ErrorKind::IsADirectory.into()).to_string()),
                Ok(_) => return Err(missed(&path)),
            }
        }
    }
    Ok(())
}

/// Publish the finished backup under its localized timestamped name,
/// adding a number if another import already used it.
/// An undo backup made before an import: where it is, Token Manager's pair
/// as it holds it, and whether it holds Token Manager's key.
struct Undo {
    path: PathBuf,
    directory: File,
    pair: PairSaved,
    passwords: SavedFile,
    pool_key: bool,
    /// The files it holds (their names in a backup): the only ones its
    /// import can put back.
    captured: std::collections::HashSet<PathBuf>,
    /// The key of a draft that might still be withdrawn on refusal.
    key: Option<UndoKey>,
    /// The file as Backup wrote it (`held`), read before it was published:
    /// what has its name now may be another program's.
    own: Written,
    /// The original file and its retention record, held until the outcome
    /// is known.
    retention: Option<(File, Retention)>,
}

impl Undo {
    fn held_path(&self) -> PathBuf {
        stage_contents(&self.directory).join(self.path.file_name().expect("the published undo file has a name"))
    }

    fn enroll_retention(&self) {
        let Some((file, mark)) = &self.retention else { return };
        let Ok(meta) = file.metadata() else { return };
        if mark.matches(&meta) && self.held_path().symlink_metadata().is_ok_and(|published| published.is_file() && revision(&published) == revision(&meta)) {
            // The archive remains usable if this optional write fails.
            let _ = mark.write(file);
        }
    }
}

/// The regular file at `path`, opened once without following a link or
/// waiting on a pipe: something put there since it was looked at can't
/// hold Backup up.
fn open_regular(path: &Path) -> io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

/// A file as Backup wrote it: its identity, its length and the SHA-256 of
/// its bytes (None: not read, `held`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Written {
    id: Identity,
    len: u64,
    sha: Option<[u8; 32]>,
}

/// The regular file at `path` (not a link), read through one handle. With
/// `like`, its bytes are read only where its identity and length are
/// `like`'s, and then no more of them than that length and one byte: a
/// file another program is still writing can't keep Backup reading.
/// Another identity or length is what it found, its bytes not read; an
/// error is a file it couldn't read to tell.
fn held(path: &Path, like: Option<&Written>) -> io::Result<Written> {
    held_file(&open_regular(path)?, like)
}

fn held_file(file: &File, like: Option<&Written>) -> io::Result<Written> {
    use sha2::Digest as _;
    let m = file.metadata()?;
    let id = (m.dev(), m.ino());
    if like.is_some_and(|w| (w.id, w.len) != (id, m.len())) {
        return Ok(Written { id, len: m.len(), sha: None });
    }
    let mut hash = sha2::Sha256::new();
    let mut chunk = vec![0; 64 * 1024];
    let mut bytes = file.take(m.len().saturating_add(1));
    let mut len = 0;
    loop {
        match bytes.read(&mut chunk)? {
            0 => break,
            n => {
                hash.update(&chunk[..n]);
                len += n as u64;
            }
        }
    }
    Ok(Written { id, len, sha: Some(hash.finalize().into()) })
}

const RETENTION_ATTR: &std::ffi::CStr = c"user.olo.undo-retention-v1";
const PRUNE_ATTR_LIMIT: usize = 1024;

fn read_prune_attr<T: serde::de::DeserializeOwned>(file: &File, name: &std::ffi::CStr) -> io::Result<Option<T>> {
    let mut bytes = [0; PRUNE_ATTR_LIMIT];
    // SAFETY: the descriptor, attribute name and buffer are valid for this call.
    let n = unsafe { libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), bytes.as_mut_ptr().cast(), bytes.len()) };
    if n < 0 {
        let e = io::Error::last_os_error();
        return if e.raw_os_error() == Some(libc::ENODATA) { Ok(None) } else { Err(e) };
    }
    Ok(Some(serde_json::from_slice(&bytes[..n as usize])?))
}

fn write_prune_attr(file: &File, name: &std::ffi::CStr, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > PRUNE_ATTR_LIMIT {
        return Err(io::Error::other("prune attribute is too large"));
    }
    // SAFETY: the descriptor, attribute name and serialized bytes are valid for this call.
    if unsafe { libc::fsetxattr(file.as_raw_fd(), name.as_ptr(), bytes.as_ptr().cast(), bytes.len(), 0) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn clear_prune_attr(file: &File, name: &std::ffi::CStr) -> io::Result<()> {
    // SAFETY: the descriptor and attribute name are valid for this call.
    if unsafe { libc::fremovexattr(file.as_raw_fd(), name.as_ptr()) } != 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ENODATA) {
            return Err(e);
        }
    }
    Ok(())
}

/// Permission to prune this original under the name Backup published.
/// The birth time distinguishes copies even if an inode number is reused.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Retention {
    name: String,
    directory: u64,
    inode: u64,
    created: SystemTime,
    modified: SystemTime,
    len: u64,
    sha: [u8; 32],
}

impl Retention {
    fn matches(&self, m: &Metadata) -> bool {
        m.ino() == self.inode && m.len() == self.len && m.nlink() == 1 && m.created().ok() == Some(self.created) && m.modified().ok() == Some(self.modified)
    }

    fn read(file: &File) -> Option<Self> {
        read_prune_attr(file, RETENTION_ATTR).ok().flatten()
    }

    fn write(&self, file: &File) -> io::Result<()> {
        write_prune_attr(file, RETENTION_ATTR, self)
    }
}

/// Stop managing a file being returned after a refusal. If its marker
/// may still be present, avoid the original published name.
fn stop_retention<'a>(path: &Path, published_name: &'a std::ffi::OsStr) -> Option<&'a std::ffi::OsStr> {
    open_regular(path).and_then(|file| clear_prune_attr(&file, RETENTION_ATTR)).err().map(|_| published_name)
}

/// The undo backup of an import that then changed nothing, taken away, so
/// a refused import leaves no backup behind. What has its name is left
/// alone unless it is a regular file with the identity and length of the
/// file Backup wrote (`Undo::own`). Such a file is moved into a private
/// folder first, and removed there only if it is still that file (`held`).
/// Anything else, such as the undo backup rewritten in place or a file
/// that couldn't be read to tell, goes back (`put_back`). Only a confirmed
/// removal can retire a refused import's key. Where anything is in doubt, the
/// file and its key stay. Where a file Backup didn't delete can't go back
/// under its name, what is said of it, to follow the refusal: its name,
/// and where it is now.
fn discard_undo(undo: Option<&Undo>, here: &Here, input_salt: Option<&str>) -> Option<String> {
    let undo = undo?;
    let dir = stage_contents(&undo.directory);
    let name = undo.path.file_name()?;
    let published = undo.held_path();
    // (Only a reason to leave it: a file that looks like it is checked
    // again once moved.)
    match published.symlink_metadata() {
        Ok(m) if m.is_file() && ((m.dev(), m.ino()), m.len()) == (undo.own.id, undo.own.len) => {}
        // (Another program's, or the undo backup taken away: wherever it
        // went, it and its key stay.)
        Ok(_) => return None,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!("backup: couldn't take away {}: {e}", undo.path.display());
            }
            return None;
        }
    }
    // (Only ever emptied and then removed with `remove_dir`, never with
    // anything in it.)
    let private = match tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in(&dir) {
        Ok(private) => private.keep(),
        Err(e) => {
            tracing::warn!("backup: couldn't take away {}: {e}", undo.path.display());
            return None;
        }
    };
    let aside = private.join(name);
    let shown_aside = undo.path.with_file_name(name_of(&private)).join(name);
    if let Err(e) = here.files.rename_new(&published, &aside, &shown_aside) {
        // (NotFound: another program took it away, and wherever it went,
        // it and its key stay.)
        if e.kind() != io::ErrorKind::NotFound {
            tracing::warn!("backup: couldn't take away {}: {e}", undo.path.display());
        }
        let _ = std::fs::remove_dir(&private);
        return None;
    }
    sync_folder(&published, &undo.path);
    let ours = match held(&aside, Some(&undo.own)) {
        Ok(found) if found == undo.own => true,
        Ok(_) => {
            tracing::warn!("backup: {} isn't the undo backup Backup wrote", undo.path.display());
            false
        }
        // (Maybe Backup's own still: kept all the same.)
        Err(e) => {
            tracing::warn!("backup: couldn't check {}: {e}", shown_aside.display());
            false
        }
    };
    if ours {
        match here.files.remove(None, &aside) {
            Ok(()) => {
                let _ = std::fs::remove_dir(&private);
                forget_keys(&undo.directory, here.keyring, undo.key.as_ref(), input_salt);
                return None;
            }
            Err(e) => tracing::warn!("backup: couldn't remove {}: {e}", shown_aside.display()),
        }
    }
    // (Said only of a file that isn't the undo backup, or couldn't be read
    // to tell: an undo backup of Backup's own that couldn't be removed is
    // a backup like the others, and the import changed nothing it would
    // put back.)
    let whose = if ours { "the undo backup" } else { "the file" };
    let named = |path: &Path| path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    match put_back(here.files, &aside, &published, &undo.path, stop_retention(&aside, name)) {
        Ok(at) => {
            let _ = std::fs::remove_dir(&private);
            if at == undo.path {
                return None;
            }
            tracing::warn!("backup: {whose} at {} is now at {}", undo.path.display(), at.display());
            (!ours).then(|| olo_kit::tr!("“{}” wasn’t deleted. It’s now named “{}” in the backups folder.", named(&undo.path), named(&at)))
        }
        Err(e) => {
            tracing::warn!("backup: {whose} at {} is kept at {}: {e}", undo.path.display(), shown_aside.display());
            let shown = crate::terminal::tilde(&shown_aside, Path::new(&here.origin.home));
            (!ours).then(|| olo_kit::tr!("“{}” wasn’t deleted, though it couldn’t be put back there: {}. It is kept at {}.", named(&undo.path), e, shown))
        }
    }
}

/// `from` moved back to `wanted`, or to the next free numbered name beside
/// it, never over anything there (`Files::rename_new`).
fn put_back(files: &dyn Files, from: &Path, wanted: &Path, shown: &Path, avoid: Option<&std::ffi::OsStr>) -> io::Result<PathBuf> {
    let stem = wanted.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    for n in 1..=1000 {
        let to = if n == 1 { wanted.to_owned() } else { wanted.with_file_name(format!("{stem} {n}.{EXTENSION}")) };
        if avoid.is_some() && to.file_name() == avoid {
            continue;
        }
        let display = shown.with_file_name(to.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        match files.rename_new(from, &to, &display) {
            Ok(()) => {
                sync_folder(&to, &display);
                return Ok(display);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

fn save_before(roots: &[(&'static str, PathBuf)], dir: &Path, directory: File, here: &Here, cancel: &AtomicBool, targets: &[&Path], changes: &[Change<'_>]) -> Result<Undo, String> {
    let held_dir = stage_contents(&directory);
    let staging = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in(&held_dir).map_err(|e| e.to_string())?;
    let draft = staging.path().join("archive");
    let shown_draft = dir.join(name_of(staging.path())).join(name_of(&draft));
    let (manifest, saved) = write_backup(roots, (&draft, &shown_draft), &Seal::Keyring, here, Include::Undo(targets, changes), &|_, _| {}, cancel)?;
    let pool_key = manifest.secrets.iter().any(|w| w == secrets::POOL_KEY.what);
    let captured = manifest.files.iter().map(|f| PathBuf::from(&f.path)).collect();
    let publish = || -> io::Result<_> {
        // Read the draft while it is still in the private folder.
        let file = open_regular(&draft)?;
        let own = held_file(&file, None)?;
        let stamp = here.system.now().strftime("%Y-%m-%d %H.%M.%S").to_string();
        let stem = olo_kit::tr!("Before import {}", stamp);
        let retention = (|| {
            let meta = file.metadata().ok()?;
            Some(Retention {
                name: String::new(),
                directory: directory.metadata().ok()?.ino(),
                inode: meta.ino(),
                created: meta.created().ok()?,
                modified: meta.modified().ok()?,
                len: own.len,
                sha: own.sha?,
            })
        })();
        for n in 1..=u32::MAX {
            let suffix = if n == 1 { String::new() } else { format!(" {n}") };
            let name = format!("{stem}{suffix}.{EXTENSION}");
            let path = held_dir.join(&name);
            match rename_noreplace(&draft, &path) {
                Ok(()) => {
                    let shown = dir.join(&name);
                    sync_folder(&path, &shown);
                    let retention = retention.map(|mut mark| {
                        mark.name = name.clone();
                        (file, mark)
                    });
                    return Ok((shown, own, retention));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    };
    let (path, own, retention) = publish().map_err(|e| {
        if let Some(key) = &saved.undo_key {
            key.discard_draft(roots, here.keyring);
        }
        e.to_string()
    })?;
    Ok(Undo { path, directory, pair: saved.pool, passwords: saved.passwords, pool_key, captured, key: saved.undo_key, own, retention })
}

const PRUNE_STAGE: &str = ".olo-prune-";
const PRUNE_RANDOM: usize = 12;
const STAGE_ATTR: &std::ffi::CStr = c"user.olo.undo-prune-stage-v1";

/// The original name of the file this directory may hold after a crash.
#[derive(Serialize, Deserialize)]
struct StageRecord {
    directory: u64,
    inode: u64,
    created: SystemTime,
    name: String,
}

fn is_prune_stage(name: &std::ffi::OsStr) -> bool {
    name.to_str().and_then(|name| name.strip_prefix(PRUNE_STAGE)).is_some_and(|suffix| suffix.len() == PRUNE_RANDOM && suffix.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn prune_stage(dir: &Path, directory: u64, name: &str) -> io::Result<(PathBuf, File)> {
    // A collision can leave another program's file inside. Remove only empty directories.
    let path = tempfile::Builder::new().prefix(PRUNE_STAGE).rand_bytes(PRUNE_RANDOM).permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in(dir)?.keep();
    let start = || -> io::Result<File> {
        let file = open_prune_stage(&path)?;
        let meta = file.metadata()?;
        if !is_private_stage(&meta) {
            return Err(io::Error::other("prune staging directory is not private"));
        }
        let record = StageRecord { directory, inode: meta.ino(), created: meta.created()?, name: name.into() };
        write_prune_attr(&file, STAGE_ATTR, &record)?;
        sync_file(&file)?;
        sync_directory(dir)?;
        Ok(file)
    };
    match start() {
        Ok(file) => Ok((path, file)),
        Err(e) => {
            let _ = std::fs::remove_dir(path);
            Err(e)
        }
    }
}

fn open_prune_stage(path: &Path) -> io::Result<File> {
    File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path)
}

fn is_private_stage(meta: &Metadata) -> bool {
    // SAFETY: geteuid has no arguments or memory effects.
    meta.mode() & 0o777 == 0o700 && meta.uid() == unsafe { libc::geteuid() }
}

fn stage_contents(stage: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", stage.as_raw_fd()))
}

enum StageInspection {
    ConfirmedUnrelated,
    OwnedStage(File, StageRecord),
    Uncertain(io::Error),
}

fn read_prune_stage(path: &Path, directory: u64) -> StageInspection {
    let inspect = || {
        let file = open_prune_stage(path)?;
        let meta = file.metadata()?;
        let Some(record): Option<StageRecord> = read_prune_attr(&file, STAGE_ATTR)? else {
            return Ok(StageInspection::ConfirmedUnrelated);
        };
        if Path::new(&record.name).file_name() != Some(record.name.as_ref()) || !is_backup_name(&record.name) {
            return Err(io::Error::other("invalid file name in prune staging record"));
        }
        if record.directory != directory || record.inode != meta.ino() || record.created != meta.created()? {
            return Ok(StageInspection::ConfirmedUnrelated);
        }
        if !is_private_stage(&meta) {
            return Err(io::Error::other("prune staging directory is not private"));
        }
        Ok(StageInspection::OwnedStage(file, record))
    };
    inspect().unwrap_or_else(StageInspection::Uncertain)
}

fn return_staged(from: &Path, wanted: &Path, stage: &Path, display_dir: &Path) -> io::Result<()> {
    let shown = display_dir.join(wanted.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    match put_back(&Disk, from, wanted, &shown, None) {
        Ok(at) => {
            if at != shown {
                tracing::warn!("backup: returned {} as {}", shown.display(), at.display());
            }
            Ok(())
        }
        Err(e) => {
            tracing::warn!("backup: couldn't return {}; kept in {}: {e}", shown.display(), display_dir.join(name_of(stage)).display());
            Err(e)
        }
    }
}

/// An interrupted prune may have left a file here before verifying it.
/// Return it without overwriting anything and let the normal scan count it.
fn recover_prune(dir: &Path, display_dir: &Path, directory: u64) -> io::Result<()> {
    for stage in std::fs::read_dir(dir)? {
        let stage = stage?;
        if !is_prune_stage(&stage.file_name()) || !stage.file_type()?.is_dir() {
            continue;
        }
        let stage = stage.path();
        let (private, record) = match read_prune_stage(&stage, directory) {
            StageInspection::ConfirmedUnrelated => continue,
            StageInspection::OwnedStage(file, record) => (file, record),
            StageInspection::Uncertain(e) => return Err(e),
        };
        let aside = stage_contents(&private).join(&record.name);
        match aside.symlink_metadata() {
            Ok(_) => {
                return_staged(&aside, &dir.join(&record.name), &stage, display_dir)?;
                sync_file(&private)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        match std::fs::remove_dir(stage) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {
                clear_prune_attr(&private, STAGE_ATTR)?;
                sync_file(&private)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

struct PruneCandidate {
    path: PathBuf,
    id: Identity,
    marker: Retention,
}

fn revision(m: &Metadata) -> (u64, u64, i64, i64) {
    (m.dev(), m.ino(), m.ctime(), m.ctime_nsec())
}

struct PruneSurvivor {
    path: PathBuf,
    verified: Metadata,
    _file: File,
}

impl PruneSurvivor {
    fn still_here(&self) -> bool {
        self.path.symlink_metadata().is_ok_and(|m| m.is_file() && revision(&m) == revision(&self.verified))
    }
}

impl PruneCandidate {
    fn read(path: PathBuf, directory: u64) -> Option<Self> {
        #[cfg(test)]
        tests::before_prune_io(tests::PruneIo::Open, &path);
        let file = open_regular(&path).ok()?;
        let m = file.metadata().ok()?;
        let marker = Retention::read(&file)?;
        if marker.directory != directory || path.file_name()? != marker.name.as_str() || !marker.matches(&m) {
            return None;
        }
        Some(Self { path, id: (m.dev(), m.ino()), marker })
    }

    fn verify(&self, mut file: &File) -> Option<Metadata> {
        let before = file.metadata().ok()?;
        if !self.marker.matches(&before) || (before.dev(), before.ino()) != self.id {
            return None;
        }
        let expected = Written { id: self.id, len: self.marker.len, sha: Some(self.marker.sha) };
        if held_file(file, Some(&expected)).ok()? != expected {
            return None;
        }
        file.rewind().ok()?;
        manifest_of(open_file(file.take(self.marker.len)).ok()?).ok()?;
        if Retention::read(file).as_ref() != Some(&self.marker) {
            return None;
        }
        let after = file.metadata().ok()?;
        (revision(&before) == revision(&after) && self.marker.matches(&after)).then_some(after)
    }

    fn survivor(&self) -> Option<PruneSurvivor> {
        let file = open_regular(&self.path).ok()?;
        let verified = self.verify(&file)?;
        let survivor = PruneSurvivor { path: self.path.clone(), verified, _file: file };
        survivor.still_here().then_some(survivor)
    }

    fn remove(&self, dir: &Path, display_dir: &Path, keep: &[PruneSurvivor]) -> io::Result<()> {
        let (stage, private) = prune_stage(dir, self.marker.directory, &self.marker.name)?;
        let aside = stage_contents(&private).join(&self.marker.name);
        #[cfg(test)]
        tests::before_prune_io(tests::PruneIo::Move, &self.path);
        if let Err(e) = rename_noreplace(&self.path, &aside) {
            // Nothing was staged by Backup. Leave anything another writer placed here.
            let _ = clear_prune_attr(&private, STAGE_ATTR);
            let _ = sync_file(&private);
            let _ = std::fs::remove_dir(stage);
            return Err(e);
        }
        let remove = || {
            sync_file(&private)?;
            sync_directory(dir)?;
            if !aside.symlink_metadata()?.is_file() {
                return Err(io::Error::other("staged path is not a regular file"));
            }
            let file = open_regular(&aside)?;
            let verified = self.verify(&file).ok_or_else(|| io::Error::other("staged archive could not be verified"))?;
            let checked = PruneSurvivor { path: aside.clone(), verified, _file: file };
            if !keep.iter().all(PruneSurvivor::still_here) || !checked.still_here() {
                return Err(io::Error::other("an undo archive changed during pruning"));
            }
            std::fs::remove_file(&aside)
        };
        let result = remove();
        if result.is_err() {
            return_staged(&aside, &self.path, &stage, display_dir)?;
        }
        sync_file(&private)?;
        std::fs::remove_dir(stage)?;
        sync_directory(dir)?;
        result
    }
}

/// Prune only the archive files. A copy taken to another folder or
/// offline disk still needs the original key in this login keyring.
fn prune(dir: &Path, display_dir: &Path, protected: &[Identity]) {
    let Ok(meta) = dir.metadata() else { return };
    if let Err(e) = recover_prune(dir, display_dir, meta.ino()) {
        tracing::warn!("backup: couldn't recover interrupted pruning in {}: {e}", display_dir.display());
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let (active, mut candidates): (Vec<_>, Vec<_>) = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| is_backup_name(&e.file_name().to_string_lossy()))
        .filter_map(|e| PruneCandidate::read(e.path(), meta.ino()))
        .partition(|candidate| protected.contains(&candidate.id));
    if active.len() + candidates.len() <= KEEP {
        return;
    }
    candidates.sort_unstable_by(|a, b| (a.marker.modified, &a.path).cmp(&(b.marker.modified, &b.path)));
    // Verify enough archives to keep before attempting any deletion.
    let mut keep: Vec<_> = active.iter().filter_map(PruneCandidate::survivor).collect();
    while keep.len() < KEEP {
        let Some(candidate) = candidates.pop() else { return };
        keep.extend(candidate.survivor());
    }
    for candidate in candidates {
        if !keep.iter().all(PruneSurvivor::still_here) {
            break;
        }
        if let Err(e) = candidate.remove(dir, display_dir, &keep) {
            tracing::warn!("backup: couldn't prune {}: {e}", display_dir.join(&candidate.marker.name).display());
        }
    }
}

/// Only an unpublished draft or an undo removed after a refusal can
/// leave a key to discard. A retry must still find the same key.
#[derive(Clone)]
struct UndoKey {
    salt: String,
    check: [u8; 32],
}

impl UndoKey {
    fn discard(&self, keyring: &dyn Keyring) -> bool {
        let attrs = backup_key_attrs(&self.salt);
        match keyring.find(&attrs) {
            Ok(Some(value)) => digest(&Zeroizing::new(value)) != self.check || keyring.delete(&attrs).is_ok(),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    fn discard_draft(&self, roots: &[(&'static str, PathBuf)], keyring: &dyn Keyring) {
        if !self.discard(keyring)
            && let Ok(dir) = open_root(&roots[1].1, false).and_then(|root| open_directory_at(&root, OsStr::new("backups"), false))
        {
            self.defer(&dir);
        }
    }

    // Save only the key ID and fingerprint, never the key. Create one
    // private record per failed deletion under the excluded backups tree.
    fn defer(&self, dir: &File) {
        let write = || -> io::Result<()> {
            let pending = open_directory_at(dir, OsStr::new(".discarded-keys"), true)?;
            let path = stage_contents(&pending).join(&self.salt);
            let mut file = File::options().write(true).create_new(true).mode(0o600).open(path)?;
            file.write_all(&self.check)?;
            sync_file(&file)?;
            sync_file(&pending)
        };
        if let Err(e) = write() {
            tracing::warn!("backup: couldn’t record a pending key removal: {e}");
        }
    }

    fn pending(entry: std::fs::DirEntry) -> Option<Self> {
        let salt = entry.file_name().into_string().ok()?;
        if salt.len() != 16 || !salt.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut file = open_regular(&entry.path()).ok()?;
        let meta = file.metadata().ok()?;
        // SAFETY: geteuid has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 || meta.nlink() != 1 || meta.len() != 32 {
            return None;
        }
        let mut check = [0; 32];
        file.read_exact(&mut check).ok()?;
        Some(Self { salt, check })
    }
}

/// A file that names a key, including an input outside this folder,
/// retires the pending deletion. An unreadable file postpones it.
fn forget_keys(directory: &File, keyring: &dyn Keyring, discarded: Option<&UndoKey>, input_salt: Option<&str>) {
    let pending = open_directory_at(directory, OsStr::new(".discarded-keys"), false).ok();
    let mut keys = Vec::new();
    if let Some(folder) = &pending
        && let Ok(files) = std::fs::read_dir(stage_contents(folder))
    {
        keys.extend(files.flatten().filter_map(UndoKey::pending));
    }
    let deferred = keys.len();
    keys.extend(discarded.cloned());
    if keys.is_empty() {
        return;
    }
    let mut eligible: std::collections::HashSet<&str> = keys.iter().map(|k| k.salt.as_str()).filter(|salt| Some(*salt) != input_salt).collect();
    let mut inspect = || -> Option<()> {
        let id = directory.metadata().ok()?.ino();
        for entry in std::fs::read_dir(stage_contents(directory)).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            if kind.is_dir() && is_prune_stage(&entry.file_name()) && !matches!(read_prune_stage(&entry.path(), id), StageInspection::ConfirmedUnrelated) {
                return None;
            }
            if kind.is_file() {
                let manifest = manifest_of(open_file(open_regular(&entry.path()).ok()?).ok()?).ok()?;
                if let Some(s) = manifest.sealed {
                    eligible.remove(s.salt.as_str());
                }
            }
        }
        Some(())
    };
    let certain = inspect().is_some();
    for (index, key) in keys.iter().enumerate() {
        if eligible.contains(key.salt.as_str()) && (!certain || !key.discard(keyring)) {
            if index >= deferred {
                key.defer(directory);
            }
        } else if index < deferred
            && let Some(folder) = &pending
        {
            let _ = std::fs::remove_file(stage_contents(folder).join(&key.salt));
        }
    }
}

/// A size as people read it.
pub fn size_text(bytes: u64) -> String {
    match bytes {
        b if b < 1000 => format!("{b} bytes"),
        b if b < 1_000_000 => format!("{:.1} KB", b as f64 / 1e3),
        b => format!("{:.1} MB", b as f64 / 1e6),
    }
}

// ---- The panel ----

/// What the worker reports.
enum Report {
    Progress(u64, u64),
    Exported(PathBuf, Result<Manifest, String>),
    Inspected(PathBuf, Result<Selected, String>),
    Imported(Result<Box<Imported>, String>),
    Stopped(Remembered),
    Restored(Remembered),
}

enum Phase {
    Idle,
    Working {
        /// An export (its box shows the progress), else an import.
        export: bool,
        done: u64,
        total: u64,
        cancel: Arc<AtomicBool>,
        cancellable: bool,
    },
}

/// How many rows the Import box's list shows.
const WELL_ROWS: f32 = 7.0;
/// How many rows the Export box's list of what goes in shows.
const PARTS_ROWS: f32 = 5.0;
/// A part's row: a check box and room to the next (`TIGHT`; a list
/// row apart, check boxes crowd).
const PART_ROW: f32 = m::MARK_ROW + m::TIGHT;

/// This computer's parts, as an export holds them (`parts_here`).
type Parts = Vec<(String, usize, u64)>;

/// A file as found: its device, inode, size and modified time. Another
/// file put at its path, or one rewritten, is another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct FileId {
    dev: u64,
    ino: u64,
    size: u64,
    modified: (i64, i64),
}

impl From<&std::fs::Metadata> for FileId {
    fn from(m: &std::fs::Metadata) -> FileId {
        use std::os::unix::fs::MetadataExt;
        FileId { dev: m.dev(), ino: m.ino(), size: m.size(), modified: (m.mtime(), m.mtime_nsec()) }
    }
}

/// A stopped import keeps its report until another backup opens. The
/// choices survive until the next Import, even if the panel closes.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Remembered {
    id: FileId,
    created: String,
    choice: Choice,
    card: Option<(String, Option<PathBuf>)>,
}

impl Remembered {
    // Keep this out of exports and away from the archives checked by
    // forget_keys. Only the text shown on the card and the part IDs go
    // here with the file identity and undo path. Never save a password.
    const PATH: &str = "backups/.preferences/import.json";
    const LIMIT: u64 = 256 * 1024;

    fn read(state: &Path) -> Option<Self> {
        let held = Destination::open(state, &state.join(Self::PATH), false).ok()?;
        let file = open_regular(&held.path).ok()?;
        if file.metadata().ok()?.len() > Self::LIMIT {
            return None;
        }
        let saved: Self = serde_json::from_reader(io::BufReader::new(file.take(Self::LIMIT))).ok()?;
        if let Some((_, Some(undo))) = &saved.card
            && undo.parent() != Some(state.join("backups").as_path())
        {
            return None;
        }
        Some(saved)
    }

    fn keep(state: &Path, saved: Option<&Self>) {
        let path = state.join(Self::PATH);
        let write = || -> io::Result<()> {
            if let Some(saved) = saved {
                let bytes = serde_json::to_vec(saved)?;
                if bytes.len() as u64 > Self::LIMIT {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
                Disk.write(state, &path, None, &bytes, 0o600)
            } else {
                Disk.remove(Some(state), &path)
            }
        };
        if let Err(e) = write()
            && (saved.is_some() || e.kind() != io::ErrorKind::NotFound)
        {
            tracing::warn!("backup: couldn't update {}: {e}", path.display());
        }
    }

    /// The choice for `manifest`, the same backup chosen again: each part
    /// as it was, one it didn't list before left out.
    fn again(&self, manifest: &Manifest) -> Choice {
        Choice::selected(manifest.parts().into_iter().map(|p| p.0).filter(|p| self.choice.has(p)))
    }
}

impl Report {
    /// Save the report before the window can show it and close.
    fn finished(state: &Path, src: &Selected, choice: Choice, result: Result<Imported, ImportError>, live: Option<&Settings>) -> Report {
        match result {
            Err(ImportError::Left(mut l)) => {
                if let Some(undo) = &l.undo {
                    l.failed = l.failed.replace(undo.to_string_lossy().as_ref(), &name_of(undo));
                }
                let card = Some((l.paragraphs(&name_of).join("\n\n"), l.undo));
                let saved = Remembered { id: src.id, created: src.manifest.created.clone(), choice, card };
                Remembered::keep(state, Some(&saved));
                Report::Stopped(saved)
            }
            Err(ImportError::Refused(why)) => Report::Imported(Err(why)),
            Ok(mut imported) => {
                imported.reload_commands();
                if let Some(s) = &mut imported.settings {
                    for_here(s, live);
                }
                Report::Imported(Ok(Box::new(imported)))
            }
        }
    }
}

pub struct State {
    tab: usize,
    phase: Phase,
    rx: Option<Receiver<Report>>,
    /// Tracker can open another file while an export or preview finishes.
    pending_preview: Option<PathBuf>,
    /// The backup chosen to import, and what it holds.
    chosen: Option<Arc<Selected>>,
    /// How the last export went.
    exported: Option<(bool, String)>,
    /// How the last import (or reading a backup) went, and what it left
    /// behind or did differently.
    imported: Option<(bool, String)>,
    notes: Vec<String>,
    restoring: Option<Receiver<Option<Remembered>>>,
    remembered: Option<Remembered>,
    /// The settings as they were before the last import.
    before: Option<PathBuf>,
    /// What the running desktop showed when Import was pressed.
    live_before: Option<Arc<Settings>>,
    /// Passwords and sign-ins go in the export, sealed with the password
    /// typed twice.
    sealed: bool,
    password: Child<TextField>,
    again: Child<TextField>,
    /// A sealed backup's password, to import it.
    unlock: Child<TextField>,
    panel: olo_kit::Messenger<PanelMsg>,
    scroll: ScrollHandle,
    /// What an export holds, part by part (read on a thread as the panel
    /// opens, and after each export and import), and those left out.
    parts: Option<Parts>,
    parts_rx: Option<Receiver<Parts>>,
    export_choice: Choice,
    export_scroll: ScrollHandle,
    /// The parts of the backup chosen that come back.
    import_choice: Choice,
}

/// A backup opened from Tracker, for the panel to show (`open_later`):
/// its window may be made after it's asked.
static OPENED: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Show what `path` holds, ready to import, in the Backup panel: the one
/// open now (`take_opened`), or the next made.
pub fn open_later(path: PathBuf) {
    *OPENED.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
}

impl State {
    /// The backup opened from Tracker, if one waits: read it now.
    pub fn take_opened(&mut self) {
        if let Some(path) = OPENED.lock().unwrap_or_else(|e| e.into_inner()).take() {
            self.inspect(path);
        }
    }

    pub fn new(cx: &mut Cx<PanelView>) -> State {
        let field = |cx: &mut Cx<PanelView>| {
            let f = crate::form::text_field(cx, |f| f.password(true));
            // (The buttons it enables, redrawn as it's typed in.)
            cx.subscribe(&f, |_, _: &olo_kit::widgets::TextFieldEvent, cx| cx.notify());
            f
        };
        let (load, restoring) = channel();
        let mut st = State {
            tab: 0,
            phase: Phase::Idle,
            rx: None,
            pending_preview: None,
            chosen: None,
            exported: None,
            imported: None,
            restoring: Some(restoring),
            remembered: None,
            notes: Vec::new(),
            before: None,
            live_before: None,
            sealed: true,
            password: field(cx),
            again: field(cx),
            unlock: field(cx),
            panel: cx.messenger(),
            scroll: ScrollHandle::new(),
            parts: None,
            parts_rx: None,
            export_choice: Choice::all(),
            export_scroll: ScrollHandle::new(),
            import_choice: Choice::all(),
        };
        st.read_parts(Some(load));
        st.take_opened();
        st
    }

    /// This computer's parts, read again on a thread (it walks the
    /// settings' folders).
    fn read_parts(&mut self, load: Option<std::sync::mpsc::Sender<Option<Remembered>>>) {
        let (tx, rx) = channel();
        let panel = self.panel.clone();
        let spawned = std::thread::Builder::new().name("backup parts".into()).spawn(move || {
            let roots = roots();
            if let Some(load) = load {
                let _ = load.send(Remembered::read(&roots[1].1));
                panel.send(PanelMsg::Redraw);
            }
            #[cfg(not(test))]
            let system = &Root;
            #[cfg(test)]
            let system = &tests::NoSystem;
            let _ = tx.send(parts_here(&roots, system));
            panel.send(PanelMsg::Redraw);
        });
        if spawned.is_ok() {
            self.parts_rx = Some(rx);
        }
    }

    /// An export of what's chosen holds something.
    fn export_has_some(&self) -> bool {
        self.parts.as_ref().is_some_and(|parts| parts.iter().any(|(p, files, _)| self.export_choice.has(p) && (*files > 0 || self.sealed)))
    }

    fn work(&mut self, export: bool, cancellable: bool, job: impl FnOnce(&dyn Fn(Report), &AtomicBool) + Send + 'static) {
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let panel = self.panel.clone();
        std::thread::Builder::new()
            .name("backup".into())
            .spawn(move || {
                // Progress drawn at most twenty times a second.
                let last = std::cell::Cell::new(None::<std::time::Instant>);
                let send = move |r: Report| {
                    let progress = matches!(r, Report::Progress(..));
                    let _ = tx.send(r);
                    if !progress || last.get().is_none_or(|t| t.elapsed() > Duration::from_millis(50)) {
                        last.set(Some(std::time::Instant::now()));
                        panel.send(PanelMsg::Redraw);
                    }
                };
                job(&send, &flag);
            })
            .expect("thread");
        self.rx = Some(rx);
        if export {
            self.exported = None;
        } else {
            self.imported = None;
            self.notes.clear();
            self.before = None;
        }
        self.phase = Phase::Working { export, done: 0, total: 0, cancel, cancellable };
    }

    /// The file panel chose where to write the requested export.
    fn export_to(&mut self, dest: PathBuf, choice: Choice, how: Seal, cx: &mut Cx<PanelView>) {
        if matches!(self.phase, Phase::Working { .. }) {
            return;
        }
        self.tab = 0;
        let fields = [&self.password, &self.again];
        if let Seal::Passphrase(password) = &how
            && fields.iter().all(|field| field.read(cx).text() == password.as_str())
        {
            for field in fields {
                field.update(cx, |field, cx| field.set_text("", cx));
            }
        }
        self.work(true, true, move |send, cancel| {
            let r = export_only(&roots(), &dest, &how, &Here::this(), &choice, &|d, t| send(Report::Progress(d, t)), cancel);
            send(Report::Exported(dest, r));
        });
    }

    /// Keep the latest Open, unless it would hide the result of an import.
    pub fn inspect(&mut self, src: PathBuf) {
        if matches!(self.phase, Phase::Working { export: false, cancellable: true, .. }) {
            let message = olo_kit::words::tr("Another import is already running. Wait for it to finish, then try again.");
            olo_kit::widgets::open_app_alert("Preferences", "warning", message, &["OK"], |_| {});
            return;
        }
        self.chosen = None;
        self.pending_preview = Some(src);
    }

    fn inspect_pending(&mut self, cx: &mut Cx<PanelView>) {
        if !matches!(self.phase, Phase::Idle) {
            return;
        }
        let Some(src) = self.pending_preview.take() else { return };
        self.unlock.update(cx, |field, cx| field.clear_secret(cx));
        self.tab = 1;
        self.chosen = None;
        let restoring = self.restoring.take();
        let mut last = self.remembered.clone();
        self.work(false, false, move |send, _| {
            // Tracker may have opened a backup before the panel got its
            // first report. Apply the saved choices to that preview too.
            if let Some(saved) = restoring.and_then(|rx| rx.recv().ok().flatten()) {
                send(Report::Restored(saved.clone()));
                last = Some(saved);
            }
            let r = inspect_found(&src);
            if r.is_ok()
                && let Some(saved) = &mut last
                && saved.card.take().is_some()
            {
                Remembered::keep(&olo_kit::state_dir(), Some(saved));
            }
            send(Report::Inspected(src, r));
        });
    }

    fn import(&mut self, cx: &mut Cx<PanelView>) {
        let forget = self.remembered.is_some();
        let Some((src, choice)) = self.pressed() else { return };
        let live = self.live_before.clone();
        // (Never kept, whatever comes of it.)
        let words = Zeroizing::new(self.unlock.read(cx).text().to_owned());
        self.unlock.update(cx, |f, cx| f.set_text("", cx));
        self.work(false, true, move |send, cancel| {
            let words = Some(words.as_str()).filter(|w| !w.is_empty());
            let roots = roots();
            let state = &roots[1].1;
            if forget {
                Remembered::keep(state, None);
            }
            let r = import_selected(&roots, &src, words, &Here::this(), &choice, &|d, t| send(Report::Progress(d, t)), cancel);
            send(Report::finished(state, &src, choice, r, live.as_deref()));
        });
    }

    /// Import pressed: the backup chosen and its parts to import. Those
    /// are kept until it ends, for an import that stops part-way; an
    /// earlier stopped import's are forgotten.
    fn pressed(&mut self) -> Option<(Arc<Selected>, Choice)> {
        let src = self.chosen.clone()?;
        let choice = self.import_choice.clone();
        self.live_before = if choice.has(&app_of(SETTINGS)) { crate::prefs().settings.clone().map(Arc::new) } else { None };
        self.remembered = None;
        Some((src, choice))
    }

    /// Take in what the worker reported; app_server's settings from an
    /// import, when there were some.
    fn poll(&mut self) -> Option<Settings> {
        let mut settings = None;
        if let Some(previous) = self.restoring.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.restoring = None;
            if let Some(saved) = previous {
                self.take(Report::Restored(saved));
            }
        }
        if let Some(parts) = self.parts_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            if matches!(self.export_choice, Choice::All) || self.parts.as_ref().is_some_and(|old| old.iter().all(|(name, ..)| self.export_choice.has(name))) {
                self.export_choice = Choice::selected(parts.iter().map(|p| p.0.clone()));
            }
            self.parts = Some(parts);
            self.parts_rx = None;
        }
        while let Some(r) = self.rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            if let Some(s) = self.take(r) {
                settings = Some(s);
            }
        }
        settings
    }

    /// What one of the worker's reports changes; app_server's settings
    /// from an import, when there were some.
    fn take(&mut self, r: Report) -> Option<Settings> {
        let mut settings = None;
        match r {
            Report::Progress(d, t) => {
                if let Phase::Working { done, total, .. } = &mut self.phase {
                    (*done, *total) = (d, t);
                }
            }
            Report::Exported(dest, r) => {
                self.phase = Phase::Idle;
                self.read_parts(None);
                self.exported = Some(match r {
                    Ok(m) => {
                        let mut text = if m.sealed.is_some() { olo_kit::tr!("Saved “{}”, sealed.", name_of(&dest)) } else { olo_kit::tr!("Saved “{}”.", name_of(&dest)) };
                        if let Some((first, rest)) = m.skipped.split_first() {
                            text.push(' ');
                            text.push_str(first);
                            if !rest.is_empty() {
                                text = olo_kit::tr!("{} (and {} more)", text, rest.len());
                            }
                        }
                        (m.skipped.is_empty(), text)
                    }
                    Err(e) => (false, olo_kit::tr!("Not saved: {}", e)),
                });
            }
            Report::Inspected(src, r) => {
                self.phase = Phase::Idle;
                match r {
                    Ok(selected) => {
                        let m = &selected.manifest;
                        // (Everything it holds, until some is left out;
                        // the file of a stopped import, as it was left.)
                        self.import_choice = match &self.remembered {
                            Some(r) if selected.id == r.id && r.created == m.created => r.again(m),
                            _ => Choice::selected(m.parts().into_iter().map(|p| p.0)),
                        };
                        self.chosen = Some(Arc::new(selected));
                        // (A backup chosen takes a stopped import's place;
                        // one that can't be read leaves it, the undo
                        // backup still named.)
                        if let Some(last) = &mut self.remembered {
                            last.card = None;
                        }
                    }
                    Err(e) => self.imported = Some((false, olo_kit::tr!("“{}” can’t be imported. {}", name_of(&src), e))),
                }
            }
            Report::Restored(saved) => {
                if saved.card.is_some() && matches!(self.phase, Phase::Idle) {
                    self.tab = 1;
                }
                self.remembered = Some(saved);
            }
            Report::Stopped(saved) => {
                self.live_before = None;
                self.phase = Phase::Idle;
                self.read_parts(None);
                self.chosen = None;
                self.remembered = Some(saved);
            }
            Report::Imported(r) => {
                let live = self.live_before.take();
                self.phase = Phase::Idle;
                self.read_parts(None);
                match r {
                    Ok(i) => {
                        self.chosen = None;
                        self.before = i.before.clone();
                        self.notes = i.notes.clone();
                        if let Some(mut incoming) = i.settings {
                            // A SettingsChanged may reach the window between
                            // the file write and this report. Undo and the
                            // server must both see only the import's changes.
                            let prefs = crate::prefs();
                            let merged = live.zip(prefs.settings.as_ref()).and_then(|(old, now)| {
                                incoming.otalk_enabled = old.otalk_enabled;
                                now.with_edit(&old, &incoming).ok()
                            });
                            if let Some(changed) = merged {
                                settings = changed.map(|s| Settings { otalk_enabled: None, ..s });
                            } else {
                                self.notes.push(olo_kit::words::tr("The backup’s desktop settings are saved on disk, and the running desktop may save its own settings over them.").into());
                            }
                        }
                        let undo = match &i.before {
                            Some(p) => format!(" {}", olo_kit::tr!("Your settings as they were are in “{}”.", name_of(p))),
                            None => String::new(),
                        };
                        let mut what = olo_kit::words::count(i.files as u64, "1 file", "{n} files");
                        if i.secrets > 0 {
                            let secrets = olo_kit::words::count(i.secrets as u64, "1 password or sign-in", "{n} passwords and sign-ins");
                            what = olo_kit::tr!("{} and {}", what, secrets);
                        }
                        let parts = i.manifest.parts();
                        let chosen: Vec<_> = parts.iter().filter(|(p, ..)| self.import_choice.has(p)).map(|(p, ..)| part_label(p)).collect();
                        if chosen.len() < parts.len() {
                            what = olo_kit::tr!("{} from {}", what, list_plain(&chosen));
                        }
                        self.imported = Some((true, olo_kit::tr!("Imported {}. Apps that are open take some settings when they next start.{}", what, undo)));
                    }
                    // (Still chosen: a wrong password can be typed again.)
                    Err(why) => self.imported = Some((false, olo_kit::tr!("Not imported: {}", why))),
                }
            }
        }
        settings
    }
}

fn state_of(v: &mut PanelView) -> Option<&mut State> {
    match &mut v.state {
        panel::State::Backup(st) => Some(st),
        _ => None,
    }
}

fn name_of(p: &Path) -> String {
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// The name an export is offered under.
pub fn suggested_name() -> String {
    format!("{} {}.{}", olo_kit::words::tr("Olo Settings Backup"), jiff::Zoned::now().strftime("%Y-%m-%d"), EXTENSION)
}

/// A file panel for the backup (to export to, or to import), its answer
/// to this panel's window.
fn ask(ui: &Ui, export: bool) -> impl Fn(&ClickEvent, &mut WindowCx) + 'static {
    ui.on_click_view(move |v, cx| {
        let Some(st) = state_of(v) else { return };
        let request = if export {
            let how = if st.sealed {
                let password = st.password.read(cx).text();
                if password.is_empty() || password != st.again.read(cx).text() {
                    return;
                }
                Seal::Passphrase(Zeroizing::new(password.to_owned()))
            } else {
                Seal::Open
            };
            let parts = st.parts.iter().flatten().filter(|(part, files, _)| st.export_choice.has(part) && (*files > 0 || st.sealed));
            Some((Choice::selected(parts.map(|p| p.0.clone())), how))
        } else {
            None
        };
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let (title, panel) =
            if export { ("Export Settings", FilePanel::save(home, suggested_name()).types(&[EXTENSION])) } else { ("Import Settings", FilePanel::open(home).types(&[EXTENSION, OLD_EXTENSION])) };
        // The file panel answers on its own looper.
        let view = cx.doer();
        file_panel::show(olo_kit::words::tr(title), panel, move |a| {
            let PanelResult::Chosen(path) = a.result else { return };
            view.run(move |v, cx| {
                if let Some(st) = state_of(v) {
                    if let Some((choice, how)) = request {
                        st.export_to(path, choice, how, cx);
                    } else {
                        st.inspect(path);
                    }
                }
                cx.notify();
            });
        });
    })
}

/// A line of text cut short to fit (an ellipsis), in `color`: the kit's
/// own, so an agent reads it as it reads any label. (Drawn on a bare
/// canvas, "The two passwords aren’t the same." and "Saved …, sealed."
/// were in no tree: an agent saw Export… greyed with no reason, and
/// couldn't tell an export had gone through. QA 007.)
fn line(text: String, color: olo_kit::Hsla) -> impl olo_kit::IntoElement {
    div().w_full().min_w_0().child(StringView::new(text).cut(true).color(color))
}

/// The well a list of parts is in, as a `ScrollView` draws its own: the
/// document's ground inside the frame's two lines, and the sunken frame
/// (an empty one holds its empty state, not a list).
fn sunken_well(g: &mut Painter, b: Bounds<Pixels>) {
    let p = theme::palette();
    style::fill_rect(g, style::inset(g, b, 2.0), c(p.document_background));
    style::sunken(g, b, &p, false);
}

/// Progress, and Cancel if it can be.
fn progress(done: u64, total: u64, cancel: &Arc<AtomicBool>, cancellable: bool) -> Element {
    let fraction = if total > 0 { done as f32 / total as f32 } else { 0.0 };
    let mut row = div().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().child(StatusBar::new(fraction)));
    if cancellable {
        let cancel = cancel.clone();
        let stopping = cancel.load(Ordering::Relaxed);
        row = row.child(Button::new("Cancel").enabled(!stopping).on_click(move |_, _| cancel.store(true, Ordering::Relaxed)));
    }
    row
}

/// A part of a backup in a list: its check box, and what it holds on the
/// right (small, dim).
fn part_row(id: String, part: String, detail: (String, String), on: bool, enabled: bool, toggle: impl Fn(&bool, &mut WindowCx) + 'static) -> olo_kit::Element {
    let column = |text: String, width| div().w(px(width)).flex_shrink_0().child(StringView::new(text).small(true).height(PART_ROW).beside(style::PLAIN_SIZE).dim(true).cut(true));
    // What a person reads, which a backup may keep under an older name (a
    // part made as "Token Pool" is Token Manager's). The row's id keeps the
    // backup's own name, so an agent's script finds the same row as before.
    let label = part_label(&part);
    // An item of a list to agents (and so, being what's in it on this
    // computer, not one of the panel's settings to the palette's index).
    let name = label.clone();
    let item = canvas(move |g, b| {
        // (As much of it as shows: scrolled out of the list, none.)
        let shown = b.intersect(&g.content_mask().bounds);
        if shown.size.height > px(0.0) {
            olo_kit::agent::record(g, olo_kit::agent::Node { role: "ListItem", name: Some(name.clone().into()), bounds: shown, enabled: true, ..Default::default() });
        }
    })
    .absolute()
    .inset_0();
    div()
        .relative()
        .child(item)
        .flex()
        .flex_row()
        .items_center()
        .h(px(PART_ROW))
        .pl(px(m::TEXT_INSET))
        .pr(px(m::SPACING))
        .child(div().flex_1().min_w_0().child(CheckBox::new(label, on).id(id).height(PART_ROW).enabled(enabled).on_toggle(toggle)))
        .child(column(detail.0, CONTENTS))
        .child(column(detail.1, PROTECTION))
        .into_element()
}

/// The rows of `PART_ROW` a list scrolled by `scroll` shows (its height,
/// or `rows` of them before it's laid out): only those are built, the
/// others are room (a control scrolled out of sight would still say
/// it's there, where it isn't, to agents).
fn shown_rows(scroll: &ScrollHandle, rows: f32) -> std::ops::Range<usize> {
    let top = (-f32::from(scroll.offset().y)).max(0.0);
    let height = match f32::from(scroll.bounds().size.height) {
        h if h > 0.0 => h,
        _ => rows * PART_ROW + 4.0,
    };
    // (Rows from 2 points down; those reaching inside the 2 points of
    // padding at each end.)
    (top / PART_ROW).floor() as usize..((top + height - 4.0) / PART_ROW).ceil().max(0.0) as usize
}

/// One check box over a list of parts for all of them (`id` tells the
/// two lists' apart): checked with every one of `parts` in, a dash with
/// some, empty with none; a click puts every one in, or (all in) takes
/// every one out. Its box over the list's boxes, at their left (Opus's
/// look, 2026-11-28: Select All and Select None were "web links in a
/// desktop panel"; "one tri-state "All" checkbox", "its box at the
/// list's checkboxes' x").
fn all_box(ui: &Ui, id: &str, parts: Vec<String>, choice: &Choice, enabled: bool, set: fn(&mut State) -> &mut Choice) -> olo_kit::Element {
    let (all, some) = all_marked(&parts, choice);
    let toggle = ui.on_view(move |v, all: &bool, cx| {
        if let Some(st) = state_of(v) {
            let selected = set(st);
            for part in &parts {
                selected.set(part, *all);
            }
        }
        cx.notify();
    });
    // (The list's rim, then its rows' inset: where their boxes are. `TIGHT`
    // over the list it heads, not a stack: midway between the description
    // and the list, it belonged to neither: Opus's look, 2026-11-29.)
    let rim = olo_kit::widgets::list_height(0, 0.0, false) / 2.0;
    div()
        .h(px(ALL_ROW))
        .mb(px(m::TIGHT - m::STACK))
        .flex()
        .flex_row()
        .items_center()
        .pl(px(rim + m::TEXT_INSET))
        .child(mixed_to_agents(CheckBox::new("Select all", all).mixed(some).id(format!("{id}-all")).enabled(enabled).on_toggle(toggle).into_element(), some))
        .into_element()
}

/// The check box for all of a list's parts, as agents read it: a dash is
/// "mixed", neither checked nor not (the kit's check box says unchecked
/// for a dash, as for none: both reviews, 2026-11-29). Its own node, its
/// role, name and handlers as they are.
fn mixed_to_agents(boxed: olo_kit::Element, mixed: bool) -> olo_kit::Element {
    if mixed { boxed.agent_checked(None).agent_value("mixed") } else { boxed }
}

/// The check box for all of `parts`: checked with every one in (the
/// first), a dash with some in and some out (the second); empty with
/// none in, or none to choose.
fn all_marked(parts: &[String], choice: &Choice) -> (bool, bool) {
    let some_in = parts.iter().any(|p| choice.has(p));
    let some_out = parts.iter().any(|p| !choice.has(p));
    (some_in && !some_out, some_in && some_out)
}

const ALL_ROW: f32 = m::MARK_ROW;
const CONTENTS: f32 = 144.0;
const PROTECTION: f32 = 108.0;

fn part_detail(files: usize, bytes: u64, none: &'static str) -> (String, String) {
    if files == 0 {
        return (String::new(), olo_kit::words::tr(none).to_owned());
    }
    let size = match bytes {
        b if b < 1000 => olo_kit::files::byte_count(b),
        b if b < 1_000_000 => olo_kit::tr!("{} KB", olo_kit_base::numbers::fixed(b as f64 / 1e3, 1)),
        b => olo_kit::tr!("{} MB", olo_kit_base::numbers::fixed(b as f64 / 1e6, 1)),
    };
    (format!("{}, {size}", olo_kit::words::count(files as u64, "1 file", "{n} files")), String::new())
}

pub fn ui(ui: &mut Ui, st: &mut State) {
    if let Some(s) = st.poll() {
        // app_server keeps its own copy: hand it the backup's.
        crate::prefs().edit_as("", "Restore from Backup", |now| *now = s);
    }
    st.inspect_pending(ui.cx);
    let p = theme::palette();
    let idle = matches!(st.phase, Phase::Idle);
    let (export_it, choose_it) = (ask(ui, true), ask(ui, false));
    let divider = crate::form::divider_for(&["Password:", "Again:"]);
    let (password, again) = (st.password.read(ui.cx).text().to_owned(), st.again.read(ui.cx).text().to_owned());
    let sealed = st.sealed;
    let ready = !sealed || (!password.is_empty() && password == again);
    let ink = |ok: bool| if ok { c(p.panel_text) } else { crate::form::problem_ink() };

    let items = ui.collect(|ui| {
        if st.tab == 0 {
            ui.add(StringView::new("Choose what to save in the backup.").wrap(true));
            // A check box for each part (passwords, sign-ins and Wi-Fi
            // networks only in a sealed one).
            let mut rows: Vec<olo_kit::Element> = Vec::new();
            let shown = shown_rows(&st.export_scroll, PARTS_ROWS);
            for (i, (part, files, bytes)) in st.parts.clone().unwrap_or_default().into_iter().enumerate() {
                if !shown.contains(&i) {
                    rows.push(div().h(px(PART_ROW)).into_element());
                    continue;
                }
                let toggle = ui.on_view({
                    let part = part.clone();
                    move |v: &mut PanelView, on: &bool, cx: &mut Cx<PanelView>| {
                        if let Some(st) = state_of(v) {
                            st.export_choice.set(&part, *on);
                        }
                        cx.notify();
                    }
                });
                let usable = files > 0 || sealed;
                let detail = part_detail(files, bytes, if sealed { "sealed" } else { "sealed only" });
                rows.push(part_row(format!("export-part-{part}"), part.clone(), detail, usable && st.export_choice.has(&part), idle && usable, toggle));
            }
            if st.parts.is_none() {
                rows.push(div().pl(px(m::TEXT_INSET)).py(px(m::STACK / 2.0)).child(StringView::new("Looking…").color(style::disabled_text(&p))).into_element());
            }
            // (Those a backup that isn't sealed can't hold aren't counted.)
            let usable: Vec<String> = st.parts.iter().flatten().filter(|(_, files, _)| *files > 0 || sealed).map(|(p, ..)| p.clone()).collect();
            let some = !usable.is_empty();
            let all = all_box(ui, "export-parts", usable, &st.export_choice, idle && some, |st| &mut st.export_choice);
            ui.add(all);
            ui.add(
                div()
                    .flex()
                    .items_center()
                    .pl(px(m::TEXT_INSET))
                    .pr(px(m::SPACING + olo_kit::widgets::SCROLL_BAR))
                    .child(div().flex_1().child(StringView::new("Data").bold(true)))
                    .child(div().w(px(CONTENTS)).child(StringView::new("Contents").bold(true)))
                    .child(div().w(px(PROTECTION)).child(StringView::new("Protection").bold(true))),
            );
            // (As tall as its rows, its frame and their room above and
            // below: at the rows and 4, the last was 2 points down,
            // under the bottom bevel.)
            ui.add(
                div().h(px(olo_kit::widgets::list_height(PARTS_ROWS as usize, PART_ROW, false) + 4.0)).child(
                    ScrollView::new(&st.export_scroll)
                        .background(p.document_background)
                        .auto_hide(true)
                        // (Its rows in view are made as it scrolls: `shown_rows`.)
                        .on_scroll(ui.cx.listener(|_: &mut PanelView, _: &olo_kit::Point<olo_kit::Pixels>, cx| cx.notify()))
                        .child(div().flex().flex_col().py(px(2.0)).children(rows)),
                ),
            );
            let toggle = ui.on_view(|v, on: &bool, cx| {
                if let Some(st) = state_of(v) {
                    st.sealed = *on;
                }
                cx.notify();
            });
            ui.add_mark(CheckBox::new("Include passwords and sign-ins", sealed).enabled(idle).on_toggle(toggle));
            ui.note("Olo seals them with the password below.");
            let enabled = ui.enabled() && idle && sealed;
            for (field, label) in [(&st.password, "Password:"), (&st.again, "Again:")] {
                field.update(ui.cx, |f, cx| f.set_enabled(enabled, cx));
                ui.add(TextControl::new(ui.cx, field).label(label).divider(divider));
            }
            // How it's going, or went, beside the button (the box keeps its
            // height).
            let status = match &st.phase {
                Phase::Working { export: true, done, total, cancel, cancellable } => progress(*done, *total, cancel, *cancellable).into_element(),
                _ if sealed && !again.is_empty() && password != again => line(olo_kit::words::tr("The two passwords aren’t the same.").into(), crate::form::problem_ink()).into_element(),
                _ => match &st.exported {
                    Some((false, text)) => StringView::new(text.clone()).wrap(true).color(crate::form::problem_ink()).into_element(),
                    Some((ok, text)) => line(text.clone(), ink(*ok)).into_element(),
                    None => div().into_element(),
                },
            };
            let export = Button::new("Export…").enabled(idle && ready && st.export_has_some()).on_click(export_it);
            ui.add(div().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(status)).child(export));
        } else {
            ui.add(div().flex().items_center().justify_between().child(StringView::new("Backup file")).child(Button::new("Choose…").enabled(idle).on_click(choose_it)));
            // What the backup chosen holds; else what the last import did.
            let mut rows: Vec<olo_kit::Element> = Vec::new();
            // (Paragraphs a `STACK` apart, as notes are from what follows, and
            // clear of the scroll bar.)
            let text = |t: String, color| div().pl(px(m::TEXT_INSET)).pr(px(m::SPACING)).py(px(m::STACK / 2.0)).child(StringView::new(t).wrap(true).color(color)).into_element();
            if let Some(selected) = &st.chosen {
                let (src, manifest) = (&selected.path, &selected.manifest);
                let from = if manifest.from_elsewhere(&Origin::here()) { olo_kit::words::tr(", on another computer") } else { "" };
                ui.add(StringView::new(olo_kit::tr!("“{}”, made {}{}. What’s checked comes back:", name_of(src), manifest.created_text(), from)).wrap(true));
                let parts: Vec<String> = manifest.parts().into_iter().map(|p| p.0).collect();
                // (Greyed with nothing in it to choose, as Export's is.)
                let some = !parts.is_empty();
                let all = all_box(ui, "import-parts", parts, &st.import_choice, idle && some, |st| &mut st.import_choice);
                ui.add(all);
                let shown = shown_rows(&st.scroll, WELL_ROWS * m::LIST_ROW / PART_ROW);
                for (i, (part, files, bytes)) in manifest.parts().into_iter().enumerate() {
                    if !shown.contains(&i) {
                        rows.push(div().h(px(PART_ROW)).into_element());
                        continue;
                    }
                    let toggle = ui.on_view({
                        let part = part.clone();
                        move |v: &mut PanelView, on: &bool, cx: &mut Cx<PanelView>| {
                            if let Some(st) = state_of(v) {
                                st.import_choice.set(&part, *on);
                            }
                            cx.notify();
                        }
                    });
                    rows.push(part_row(format!("import-part-{part}"), part.clone(), part_detail(files, bytes, "sealed"), st.import_choice.has(&part), idle, toggle));
                }
            }
            // (A failure is said beside Import, never here.)
            if let Some((true, said)) = &st.imported {
                rows.push(text(said.clone(), c(p.document_text)));
                for note in &st.notes {
                    rows.push(text(format!("• {note}"), c(p.document_text)));
                }
            }
            let well = div().h(px(WELL_ROWS * m::LIST_ROW + 4.0));
            if let (Some((detail, undo)), None) = (st.remembered.as_ref().and_then(|last| last.card.as_ref()), &st.chosen) {
                // An import stopped part-way, nothing chosen: what it left,
                // in the list's place, the undo backup shown in Tracker from
                // it. At least as tall as the list's well, so the form under
                // it stays put as it comes and goes.
                let title = olo_kit::words::tr("Import stopped part-way");
                let card = match undo.clone() {
                    Some(undo) => {
                        let show = Button::new(olo_kit::tracker::LABEL).id("import-left-undo").on_click(move |_, _| {
                            // (Tracker started, or asked, off the window's thread.)
                            let undo = undo.clone();
                            std::thread::spawn(move || {
                                if let Err(e) = olo_kit::tracker::open(&undo) {
                                    tracing::warn!("couldn't open Tracker: {e}");
                                }
                            });
                        });
                        olo_kit::widgets::alert_card(Tone::Failure, title, detail.clone(), olo_kit::widgets::button_row().child(show).into_element())
                    }
                    None => olo_kit::widgets::alert_card_plain(Tone::Failure, title, detail.clone()),
                };
                // (A row stretches its child to the row's height, so the
                // card's fill reaches the well's height under short words.)
                ui.add(div().flex().flex_row().min_h(px(WELL_ROWS * m::LIST_ROW + 4.0)).child(card));
            } else if rows.is_empty() {
                // Nothing chosen yet, nothing imported: what the well is
                // for, a third of the way down it (an empty state, not a
                // grey sentence at its top: Opus's look, 2026-11-28, "Make
                // it a designed empty state"). A backup chosen that holds
                // nothing says so, as the same empty state (it said to
                // choose a backup, under the one chosen: both looks,
                // 2026-11-29).
                let empty = match st.chosen {
                    None => EmptyState::new("Choose a backup").icon("backup").detail("You can review its contents before importing."),
                    Some(_) => EmptyState::new("Empty").icon("backup"),
                };
                // (As tall as it is, the room above it a third of what's
                // spare and below two thirds: the kit's empty state fills
                // what it's given, and stood in the middle.)
                let room = || div().flex_1();
                ui.add(
                    well.child(
                        div()
                            .relative()
                            .size_full()
                            .flex()
                            .flex_col()
                            .items_center()
                            .px(px(m::SPACING))
                            .child(canvas(sunken_well).absolute().inset_0())
                            .child(room())
                            .child(div().flex_none().w_full().child(empty))
                            .child(room())
                            .child(room()),
                    ),
                );
            } else {
                ui.add(
                    well.child(
                        ScrollView::new(&st.scroll)
                            .background(p.document_background)
                            .auto_hide(true)
                            .on_scroll(ui.cx.listener(|_: &mut PanelView, _: &olo_kit::Point<olo_kit::Pixels>, cx| cx.notify()))
                            .child(div().flex().flex_col().py(px(2.0)).children(rows)),
                    ),
                );
            }
            let locked = st.chosen.as_ref().is_some_and(|s| s.manifest.needs_passphrase());
            let enabled = ui.enabled() && idle && locked;
            st.unlock.update(ui.cx, |f, cx| f.set_enabled(enabled, cx));
            ui.add(TextControl::new(ui.cx, &st.unlock).label("Password:").divider(divider));
            let some = st.chosen.as_ref().is_some_and(|s| s.manifest.parts().iter().any(|(part, ..)| st.import_choice.has(part)));
            let can = idle && some && (!locked || !st.unlock.read(ui.cx).text().is_empty());
            let status = match &st.phase {
                // (A control's height, centred on Import's.)
                Phase::Working { export: false, done, total, cancel, cancellable } => div().w_full().h(px(m::CONTROL_HEIGHT)).flex().flex_col().justify_center().child(progress(*done, *total, cancel, *cancellable)).into_element(),
                // Why the backup couldn't be read or imported, nothing
                // changed: its last line centred on Import.
                _ if matches!(st.imported, Some((false, _))) => {
                    let said = st.imported.as_ref().map(|(_, said)| said.clone()).unwrap_or_default();
                    div().pb(px((m::CONTROL_HEIGHT - style::PLAIN_SIZE * style::LINE_HEIGHT) / 2.0)).child(StringView::new(said).wrap(true).color(crate::form::problem_ink())).into_element()
                }
                _ => match st.before.clone() {
                    Some(before) if st.chosen.is_none() => Button::new(olo_kit::tracker::LABEL)
                        .on_click(move |_, _| {
                            if let Err(e) = olo_kit::tracker::open(&before) {
                                tracing::warn!("couldn't open Tracker: {e}");
                            }
                        })
                        .into_element(),
                    _ => div().into_element(),
                },
            };
            let go = ui.on_click_view(move |v, cx| {
                if let Some(st) = state_of(v) {
                    st.import(cx);
                }
                cx.notify();
            });
            // (While a failure shows in the cell, its last line is centred
            // on Import; anything else there is centred on Import whole.)
            let failed = !matches!(st.phase, Phase::Working { export: false, .. }) && matches!(st.imported, Some((false, _)));
            let footer = div().flex().flex_row().gap(px(m::SPACING));
            let footer = if failed { footer.items_end() } else { footer.items_center() };
            ui.add(footer.child(div().flex_1().min_w_0().child(status)).child({
                let import = Button::new("Import").default(can).enabled(can).on_click(go).into_element();
                if can { import } else { import.mx(px(DEFAULT_RING)) }
            }));
            ui.note("Olo saves your current data before replacing the items you choose.");
        }
    });
    let tabs = olo_kit::widgets::TabView::new("backup-tabs", vec!["Export".into(), "Import".into()], st.tab).enabled(idle).on_select(ui.on_view(|v, tab: &usize, cx| {
        if let Some(st) = state_of(v)
            && matches!(st.phase, Phase::Idle)
        {
            st.tab = *tab;
            cx.notify();
        }
    }));
    crate::windows::tabbed(ui, tabs, items, 548.0);
}

#[cfg(test)]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        collections::HashMap,
        sync::{Mutex, atomic::AtomicUsize},
    };

    fn write_atomic(dest: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
        super::write_atomic(dest, dest, bytes, mode)
    }

    thread_local! {
        pub(super) static SKIP_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        pub(super) static NO_RENAME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    // The parent keeps the directory until the kit has reaped the child,
    // even if the child hangs while holding a lock or aborts mid-write.
    fn in_own_scratch(run: impl FnOnce()) {
        let thread = std::thread::current();
        let mut scratch = None;
        let ran = olo_kit::lint::own_program_with(thread.name().unwrap(), |child| {
            let dir = scratch.insert(test_dir::new("olo-backup-")).path();
            child.env_clear().env("HOME", dir).env("TMPDIR", dir).current_dir(dir);
        });
        if ran.is_none() {
            // These two child processes test locks and names. Waiting for each
            // write to reach disk can exhaust the hang guard on a busy host.
            SKIP_SYNC.set(true);
            run();
        }
    }

    // A fresh fixture has no readers yet.
    fn fixture_file(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        File::options().create_new(true).write(true).mode(0o600).open(path).unwrap().write_all(bytes).unwrap();
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum PruneIo {
        Open,
        Move,
    }

    type PruneHook = Box<dyn FnMut(PruneIo, &Path)>;

    thread_local! {
        static PRUNE_HOOK: RefCell<Option<PruneHook>> = RefCell::default();
    }

    pub(super) fn before_prune_io(step: PruneIo, path: &Path) {
        PRUNE_HOOK.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                if path.starts_with("/proc/self/fd") {
                    let parent = path.parent().unwrap().canonicalize().unwrap();
                    hook(step, &parent.join(path.file_name().unwrap()));
                } else {
                    hook(step, path);
                }
            }
        });
    }

    struct Pruning {
        base: tempfile::TempDir,
        roots: Vec<(&'static str, PathBuf)>,
        keys: Memory,
        dir: PathBuf,
        incoming: PathBuf,
        cancel: AtomicBool,
    }

    impl Pruning {
        fn with_retention() -> Option<Self> {
            let setup = Self::new();
            retention_supported(&setup.dir).then_some(setup)
        }

        fn new() -> Self {
            let (base, roots) = dirs("prune");
            let (_source, source) = dirs("prune-source");
            let keys = Memory::default();
            let cancel = AtomicBool::new(false);
            let incoming = base.path().join("incoming.olo-backup");
            let dir = backups_dir(&roots).unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            fixture_file(&source[0].1.join("clock.json"), b"incoming");
            fixture_file(&roots[0].1.join("clock.json"), b"before");
            export(&source, &incoming, &Seal::Open, &on(&keys, &here("/home/local", "local")), &|_, _| {}, &cancel).unwrap();
            Self { base, roots, keys, dir, incoming, cancel }
        }

        fn here(&self) -> Here<'_> {
            on(&self.keys, &here("/home/local", "local"))
        }

        fn seed(&self, count: usize) -> Vec<PathBuf> {
            (0..count).map(|i| self.seed_one(i)).collect()
        }

        fn seed_one(&self, i: usize) -> PathBuf {
            let path = save_undo(&self.roots, &self.dir, &self.here(), &self.cancel);
            set_undo_modified(&path, SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64 + 60));
            path
        }

        fn import(&self) -> PathBuf {
            import(&self.roots, &self.incoming, None, &self.here(), &|_, _| {}, &self.cancel).unwrap().before.unwrap()
        }

        fn assert_pruned(&self, old: &[PathBuf], current: &Path) {
            assert!(!old[0].exists(), "the oldest automatic backup survived");
            for kept in old[1..].iter().map(PathBuf::as_path).chain(std::iter::once(current)) {
                assert!(kept.is_file(), "automatic backup missing: {}", kept.display());
            }
        }
    }

    fn save_undo(roots: &[(&'static str, PathBuf)], dir: &Path, here: &Here, cancel: &AtomicBool) -> PathBuf {
        let undo = save_before(roots, dir, open_root(dir, true).unwrap(), here, cancel, &[], &[]).unwrap();
        undo.enroll_retention();
        undo.path
    }

    fn oldest(path: &Path) {
        std::fs::File::open(path).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
    }

    fn retention_supported(dir: &Path) -> bool {
        let probe = tempfile::NamedTempFile::new_in(dir).unwrap();
        let created = probe.as_file().metadata().unwrap().created();
        let xattr = write_prune_attr(probe.as_file(), RETENTION_ATTR, &true);
        if created.is_err() || xattr.is_err() {
            println!("undo retention unavailable in this folder: creation time {created:?}, user attribute {xattr:?}");
            return false;
        }
        true
    }

    fn set_undo_modified(path: &Path, time: SystemTime) {
        let file = File::open(path).unwrap();
        let mut marker = Retention::read(&file).unwrap();
        file.set_modified(time).unwrap();
        marker.modified = file.metadata().unwrap().modified().unwrap();
        marker.write(&file).unwrap();
    }

    #[test]
    fn a_settings_import_keeps_this_desktops_otalk_choice() {
        for (local, incoming) in [(None, Some(true)), (Some(false), Some(true)), (Some(true), Some(false)), (Some(true), None), (Some(false), None)] {
            let [(source_dir, source), (_dest_dir, dest)] = [(); 2].map(|()| dirs("otalk-import"));
            let archive = source_dir.path().join("settings.olo-backup");
            let cancel = AtomicBool::new(false);
            let keys = Memory::default();
            let me = on(&keys, &here("/home/local", "local"));
            let theirs = on(&keys, &here("/home/other", "other"));
            let setting = incoming.map(|v| format!(r#","otalk_enabled":{v}"#)).unwrap_or_default();
            let payload = format!(r#"{{"workspace_count":5,"later":{{"number":12345678901234567890123}}{setting}}}"#);
            write_atomic(&source[0].1.join("app_server.json"), payload.as_bytes(), 0o600).unwrap();
            export(&source, &archive, &Seal::Open, &theirs, &|_, _| {}, &cancel).unwrap();
            let path = dest[0].1.join("app_server.json");
            if let Some(enabled) = local {
                write_atomic(&path, format!(r#"{{"otalk_enabled":{enabled}}}"#).as_bytes(), 0o600).unwrap();
            }
            let result = import(&dest, &archive, None, &me, &|_, _| {}, &cancel).unwrap();
            let bytes = std::fs::read(path).unwrap();
            let disk: Settings = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(disk.otalk_enabled(), local.unwrap_or(false));
            assert_eq!(disk.workspace_count, 5);
            let fields: Fields = serde_json::from_slice(&bytes).unwrap();
            assert!(fields["later"].get().contains("12345678901234567890123"));
            let mut settings = result.settings.unwrap();
            assert_eq!(settings.otalk_enabled(), disk.otalk_enabled());
            // The user can change the live setting while the import runs.
            let live = Settings { otalk_enabled: Some(!disk.otalk_enabled()), ..Settings::default() };
            for_here(&mut settings, Some(&live));
            assert_eq!(settings.workspace_count, 5);
            assert!(serde_json::to_value(&settings).unwrap().get("otalk_enabled").is_none());
        }
    }

    #[test]
    fn an_import_rechecks_otalk_after_the_config_folder_changes() {
        let [(source_dir, source), (dest_dir, dest)] = [(); 2].map(|()| dirs("otalk-retry"));
        let archive = source_dir.path().join("settings.olo-backup");
        let cancel = AtomicBool::new(false);
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        write_atomic(&source[0].1.join("app_server.json"), br#"{"workspace_count":5}"#, 0o600).unwrap();
        export(&source, &archive, &Seal::Open, &me, &|_, _| {}, &cancel).unwrap();
        let path = dest[0].1.join("app_server.json");
        write_atomic(&path, br#"{"otalk_enabled":false}"#, 0o600).unwrap();
        let moved = AtomicBool::new(false);
        let files = Steps(Mutex::new(|step: &str, _: Option<&File>| {
            if step == "the comparison" && !moved.swap(true, Ordering::Relaxed) {
                std::fs::rename(&dest[0].1, dest_dir.path().join("before"))?;
                write_atomic(&path, br#"{"otalk_enabled":true}"#, 0o600)?;
            }
            Ok(())
        }));
        import(&dest, &archive, None, &Here { files: &files, ..me }, &|_, _| {}, &cancel).unwrap();
        assert!(moved.load(Ordering::Relaxed));
        let settings: Settings = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!((settings.otalk_enabled(), settings.workspace_count), (true, 5));
    }

    /// A backup from before the number of a security key's touches could be
    /// chosen says three or never, and that is what comes back. One from
    /// before there was a choice says neither, and the one made here stays,
    /// also when app_server didn't say what that is. (Faults: with one touch
    /// chosen here, a backup that said three left it at one. One that said
    /// neither turned typing on over Never where app_server didn't answer.)
    #[test]
    fn an_older_backups_touches_are_put_back() {
        let on = serde_json::json!({ "security": { "keys": { "three_touches_type": true } } });
        let off = serde_json::json!({ "security": { "keys": { "three_touches_type": false } } });
        let mut here = olo_protocol::Settings::default();
        for (chosen, older) in [(0, false), (1, false), (3, false), (0, true), (3, true)] {
            here.security.keys.set_touches(chosen);
            if older {
                here.security.keys.touches = None;
            }
            for (backup, back) in [(&on, 3), (&off, 0), (&serde_json::json!({ "security": {} }), chosen), (&serde_json::json!({}), chosen)] {
                for answered in [true, false] {
                    let mut settings: olo_protocol::Settings = serde_json::from_value(backup.clone()).unwrap();
                    for_here(&mut settings, answered.then_some(&here));
                    crate::keep_server_support(&mut settings, &here);
                    let keys = settings.security.keys;
                    let case = format!("{backup} over {chosen}, an older app_server: {older}, it answered: {answered}");
                    assert_eq!((keys.touches, keys.three_touches_type), ((!older).then_some(back), back > 0), "{case}");
                }
            }
        }
    }

    /// A backup from before shortcuts went by the letter keeps them on the
    /// German keyboard's keys they were recorded on, and one of a keyboard
    /// that went by its computer's layout goes by this computer's, from the
    /// window and with `--import` alike.
    #[test]
    fn a_backups_keyboard_is_made_this_computers() {
        let settings = |keyboard: serde_json::Value| serde_json::from_value::<olo_protocol::Settings>(serde_json::json!({ "keyboard": keyboard })).unwrap();
        let here = settings(serde_json::json!({ "layout": "us", "layout_from_computer": true }));
        let mut old = settings(serde_json::json!({ "layout": "de", "profile": { "name": "Mine", "shortcuts": { "app.back": ["Cmd+BracketLeft"] } } }));
        for_here(&mut old, Some(&here));
        assert_eq!((old.keyboard.layout.as_str(), old.keyboard.layout_from_computer), ("de", Some(false)));
        assert_eq!(old.keyboard.profile.shortcuts["app.back"], ["Cmd+Key4122"], "Ü, which was [");
        assert_eq!(old.keyboard.recorded_on, Some(vec![]), "said: with no list, app_server goes by the one here");
        // One from before keyboard profiles, too.
        let older = serde_json::json!({ "keyboard": { "layout": "de" }, "shortcuts": { "app.back": ["Cmd+BracketLeft"] } });
        let mut older: olo_protocol::Settings = serde_json::from_value(older).unwrap();
        for_here(&mut older, Some(&here));
        assert_eq!(older.keyboard.profile.shortcuts["app.back"], ["Cmd+Key4122"]);
        let mut followed = settings(serde_json::json!({ "layout": "de", "layout_from_computer": true }));
        for_here(&mut followed, Some(&here));
        assert_eq!((followed.keyboard.layout.as_str(), followed.keyboard.layout_from_computer), ("us", Some(true)));

        // Its commands say for themselves which layout they were recorded on.
        // The settings with them did, and app_server writes those again from
        // its own. (The second one's were waiting for German on a US keyboard.)
        // The settings themselves needn't be imported, or exported. What a
        // newer Olo has in a row stays.
        const NEWER: &str = r#"{"name":"Newer","command":"/bin/true","keys":["Cmd+F7"],"recorded_on":[{"layout":"us","variant":"","keys":"Cmd+F7","since":3}]}"#;
        let waiting = r#"{"layout":"us","commands_on":["de",""]}"#;
        let alone = || Choice::selected([app_of(COMMANDS)]);
        for (tag, keyboard, layout, exported, imported) in [
            ("commands", r#"{"layout":"fr","variant":"bepo"}"#, ("fr", "bepo"), Choice::all(), Choice::all()),
            ("commands-waiting", waiting, ("de", ""), Choice::all(), Choice::all()),
            ("commands-alone", waiting, ("de", ""), Choice::all(), alone()),
            ("commands-exported-alone", waiting, ("de", ""), alone(), Choice::all()),
        ] {
            let (_theirs, theirs) = dirs(tag);
            let (_ours, ours) = dirs(tag);
            write_atomic(&theirs[0].1.join("app_server.json"), format!(r#"{{"keyboard":{keyboard}}}"#).as_bytes(), 0o600).unwrap();
            write_atomic(&theirs[0].1.join("commands.json"), format!(r#"[{{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"],"category":"book"}},{NEWER}]"#).as_bytes(), 0o600).unwrap();
            let (keys, cancel, backup) = (Memory::default(), AtomicBool::new(false), theirs[0].1.with_file_name("theirs.olo-backup"));
            let me = on(&keys, &self::here("/home/local", "local"));
            export_only(&theirs, &backup, &Seal::Open, &me, &exported, &|_, _| {}, &cancel).unwrap();
            import_only(&ours, &backup, None, &me, &imported, &|_, _| {}, &cancel).unwrap();
            assert_eq!(ours[0].1.join("app_server.json").exists(), matches!((exported, imported), (Choice::All, Choice::All)));
            let commands: serde_json::Value = serde_json::from_slice(&std::fs::read(ours[0].1.join("commands.json")).unwrap()).unwrap();
            assert_eq!(commands[0]["recorded_on"], serde_json::json!([{ "layout": layout.0, "variant": layout.1, "keys": "Cmd+Minus" }]));
            assert_eq!((&commands[0]["category"], &commands[1]), (&"book".into(), &serde_json::from_str(NEWER).unwrap()), "{tag}");
        }

        // Older exports could pair a broken settings file with commands
        // that say nothing about their layout. Restore the commands as
        // written even when this computer has a different layout.
        let (base, ours) = dirs("commands-legacy");
        let settings = ours[0].1.join("app_server.json");
        let local = br#"{"keyboard":{"layout":"de"}}"#;
        write_atomic(&settings, local, 0o600).unwrap();
        let commands = br#"[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"]}]"#;
        let manifest = serde_json::json!({
            "format": FORMAT, "version": 1, "created": "2026-09-01T09:00:00Z",
            "files": [{"path": SETTINGS, "size": 1}, {"path": COMMANDS, "size": commands.len()}]
        });
        let path = base.path().join("old.olo-backup");
        let mut archive = tar::Builder::new(zstd::Encoder::new(File::create(&path).unwrap(), 1).unwrap());
        append(&mut archive, MANIFEST, &serde_json::to_vec(&manifest).unwrap(), 0o600).unwrap();
        append(&mut archive, SETTINGS, b"{", 0o600).unwrap();
        append(&mut archive, COMMANDS, commands, 0o600).unwrap();
        archive.into_inner().unwrap().finish().unwrap();
        let keys = Memory::default();
        let me = on(&keys, &self::here("/home/local", "local"));
        import_only(&ours, &path, None, &me, &alone(), &|_, _| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(&settings).unwrap(), local);
        assert_eq!(std::fs::read(ours[0].1.join("commands.json")).unwrap(), commands);
    }

    #[test]
    fn a_backups_lock_delay_reaches_both_current_and_older_desktops() {
        let (base, source) = dirs("lock-delay");
        let no = AtomicBool::new(false);
        let keys = Memory::default();
        let me = on(&keys, &here("/home/sam", "here"));
        let mut current = Settings::default();
        current.screen_saver.run_minutes = 4;
        current.screen_saver.set_lock_delay(3);
        let archive = base.path().join("lock.olo-backup");
        for (saver, minutes, disk, live) in [
            (r#"{"run_minutes":4,"lock_minutes":9,"lock_delay_seconds":2,"future":1e400}"#, 5, 2, 2),
            (r#"{"run_minutes":4,"lock_minutes":5,"future":1e400}"#, 5, 5, 3),
            (r#"{"run_minutes":4,"lock_minutes":6,"future":1e400}"#, 6, 120, 120),
        ] {
            let (_target, target) = dirs("lock-delay-target");
            let file = target[0].1.join("app_server.json");
            write_atomic(&file, br#"{"screen_saver":{"run_minutes":4,"lock_minutes":5,"lock_delay_seconds":5}}"#, 0o600).unwrap();
            write_atomic(&source[0].1.join("app_server.json"), format!(r#"{{"screen_saver":{saver}}}"#).as_bytes(), 0o600).unwrap();
            export(&source, &archive, &Seal::Open, &me, &|_, _| {}, &no).unwrap();
            let mut settings = import(&target, &archive, None, &me, &|_, _| {}, &no).unwrap().settings.unwrap();
            let raw = std::fs::read_to_string(&file).unwrap();
            let stored = serde_json::from_str::<Settings>(&raw).unwrap().screen_saver;
            assert_eq!((stored.lock_delay_seconds, stored.lock_minutes), (Some(disk), minutes), "{saver}");
            assert!(raw.contains("1e400"), "{saver}");
            for_here(&mut settings, Some(&current));
            let got = settings.screen_saver;
            assert_eq!((got.lock_delay_seconds, got.lock_minutes), (Some(live), minutes), "{saver}");
        }
    }

    /// A build from before the first release with command shortcuts kept them in
    /// the settings, and a backup of it has no file of them. app_server looks
    /// for them there only as it starts. A running one gets the backup's
    /// settings and writes them again without the commands, which were gone. So
    /// they get their own file as the settings are imported, with the layout
    /// their keys were recorded on, and with this computer's home folder in
    /// their paths. The undo backup has the list that was here. Where there was a
    /// file of them, that one counts, whether it is exported and imported or
    /// not, and those in the settings stay behind: the next start would find
    /// them. An earlier Olo exported both as they were, and an undo backup still
    /// has them so. An empty list, or one that can't be read, replaces nothing.
    /// All else in the settings is as it was written.
    #[test]
    fn commands_in_a_backups_settings_get_their_own_file() {
        use std::os::unix::fs::PermissionsExt;
        const ROW: &str = r#"{"name":"Old one","command":"/home/alice/speak","keys":["Ctrl+Alt+Semicolon"],"since":184467440737095516161}"#;
        const SAYS: &str = r#"{"name":"Says","command":"/bin/true","keys":["Cmd+F8"],"recorded_on":[]}"#;
        const HERE: &str = r#"[{"name":"Here","command":"/bin/true","keys":["Cmd+F7"],"recorded_on":[]}]"#;
        const ITS_OWN: &str = r#"[{"name":"Its own","command":"/bin/true","keys":["Cmd+F9"],"recorded_on":[]}]"#;
        const LATER: &str = r#""later":{"b":1.10,"a":[12345678901234567890123]}"#;
        let made = |layout: &str, variant: &str| {
            let row = ROW.replace("alice", "bob");
            Some(format!(r#"[{},"recorded_on":[{{"layout":"{layout}","variant":"{variant}","keys":"Ctrl+Alt+Semicolon"}}]}},{SAYS}]"#, row.strip_suffix('}').unwrap()))
        };
        let both = format!("[{ROW},{SAYS}]");
        let [all, desktop, clock] = [Choice::all(), Choice::selected([app_of(SETTINGS)]), Choice::selected([app_of("config/clock.json")])];
        let (ours_now, its_own) = (|| Some(HERE.to_owned()), || Some(ITS_OWN.to_owned()));
        let parts = Include::Parts;
        let (exported_alone, as_they_were) = ((parts(&desktop), &all), (Include::Undo(&[], &[]), &desktop));
        let (all, desktop, clock) = ((parts(&all), &all), (parts(&all), &desktop), (parts(&all), &clock));
        for (case, keyboard, rows, file, (exported, chosen), there, expected) in [
            ("a new home", r#""layout":"de""#, both.as_str(), None, &all, None, made("de", "")),
            ("the settings alone", r#""layout":"fr","variant":"bepo""#, &both, None, &desktop, None, made("fr", "bepo")),
            ("recorded on another layout", r#""layout":"us","commands_on":["de",""]"#, &both, None, &all, None, made("de", "")),
            ("no layout said", r#""num_lock":true"#, &both, None, &all, None, made("us", "")),
            ("a variant alone", r#""variant":"dvorak""#, &both, None, &all, None, made("us", "dvorak")),
            ("a later keyboard setting", r#""layout":"de","future":1e400"#, &both, None, &all, None, made("de", "")),
            ("a variant with a later setting", r#""variant":"dvorak","future":1e400"#, &both, None, &all, None, made("us", "dvorak")),
            ("over those here", r#""layout":"de""#, &both, None, &all, ours_now(), made("de", "")),
            ("the settings alone, over those here", r#""layout":"de""#, &both, None, &desktop, ours_now(), made("de", "")),
            ("over an empty list here", r#""layout":"de""#, &both, None, &desktop, Some("[]".into()), made("de", "")),
            ("the settings not chosen", r#""layout":"de""#, &both, None, &clock, ours_now(), ours_now()),
            ("a file of its own", r#""layout":"de""#, &both, Some(ITS_OWN), &all, ours_now(), its_own()),
            ("an empty file of its own", r#""layout":"de""#, &both, Some("[]"), &all, ours_now(), Some("[]".into())),
            ("its own file not chosen", r#""layout":"de""#, &both, Some(ITS_OWN), &desktop, ours_now(), ours_now()),
            ("its own file not chosen, none here", r#""layout":"de""#, &both, Some(ITS_OWN), &desktop, None, None),
            ("its own file not chosen, both as they were", r#""layout":"de""#, &both, Some(ITS_OWN), &as_they_were, ours_now(), ours_now()),
            ("its own file not chosen, both as they were, none here", r#""layout":"de""#, &both, Some("[]"), &as_they_were, None, None),
            ("only the settings exported", r#""layout":"de""#, &both, Some(ITS_OWN), &exported_alone, ours_now(), ours_now()),
            ("only the settings exported, none here", r#""layout":"de""#, &both, Some("[]"), &exported_alone, None, None),
            ("only the settings, and no file", r#""layout":"de""#, &both, None, &exported_alone, ours_now(), made("de", "")),
            ("an empty list", r#""layout":"de""#, "[]", None, &all, ours_now(), ours_now()),
            ("a list that can't be read", r#""layout":"de""#, r#"[{"name":"Newer","program":"/bin/true"}]"#, None, &all, ours_now(), ours_now()),
        ] {
            let (_theirs, theirs) = dirs("commands-inside");
            let (_ours, ours) = dirs("commands-inside");
            let put = |path: PathBuf, text: &str| write_atomic(&path, text.as_bytes(), 0o644).unwrap();
            put(theirs[0].1.join("app_server.json"), &format!(r#"{{{LATER},"keyboard":{{{keyboard},"commands":{rows},{LATER}}}}}"#));
            put(theirs[0].1.join("clock.json"), "{}");
            if let Some(file) = file {
                put(theirs[0].1.join("commands.json"), file);
            }
            let commands = ours[0].1.join("commands.json");
            if let Some(there) = &there {
                put(commands.clone(), there);
            }
            let (keys, cancel, backup) = (Memory::default(), AtomicBool::new(false), theirs[0].1.with_file_name("theirs.olo-backup"));
            write_backup(&theirs, (&backup, &backup), &Seal::Open, &on(&keys, &here("/home/alice", "theirs")), *exported, &|_, _| {}, &cancel).unwrap();
            let me = on(&keys, &here("/home/bob", "ours"));
            let done = import_only(&ours, &backup, None, &me, chosen, &|_, _| {}, &cancel).unwrap();
            assert_eq!(done.files, done.manifest.files.iter().filter(|f| chosen.has(&app_of(&f.path))).count(), "{case}: the backup's own files");
            let now = std::fs::read_to_string(&commands).ok();
            let json = |text: &Option<String>| text.as_deref().map(|text| serde_json::from_str::<serde_json::Value>(text).unwrap());
            assert_eq!(json(&now), json(&expected), "{case}");
            if chosen.has(&app_of(SETTINGS)) {
                let settings = std::fs::read_to_string(ours[0].1.join("app_server.json")).unwrap();
                assert_eq!(settings.contains(r#""commands""#), file.is_none(), "{case}: {settings}");
                assert_eq!(settings.split_whitespace().collect::<String>().matches(LATER).count(), 2, "{case}: {settings}");
            }
            if now == there || file.is_some() {
                continue;
            }
            assert!(now.unwrap().contains("184467440737095516161"), "{case}: a number was cut short");
            assert_eq!(std::fs::metadata(&commands).unwrap().permissions().mode() & 0o777, 0o600, "{case}: others can read their arguments");
            if there.is_some() {
                import(&ours, &done.before.unwrap(), None, &me, &|_, _| {}, &cancel).unwrap();
                assert_eq!(std::fs::read_to_string(&commands).ok(), there, "{case}: the undo backup has other commands");
            }
        }
    }

    /// The settings leave commands behind that a `commands.json` hides from
    /// app_server, whichever way that file is there and whether it is exported
    /// or not. A folder of that name hides nothing. Where the file is in the
    /// backup and is damaged, those in the settings may be the only good copy,
    /// and stay. So they do in an undo backup that has the file too, which
    /// brings both back as they were.
    #[test]
    fn commands_that_a_file_hides_are_not_exported_with_the_settings() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        const OLD: &str = r#"{"keyboard":{"layout":"de","commands":[{"name":"Old one","command":"/bin/true","keys":["Cmd+Minus"]}]}}"#;
        const LIST: &str = r#"[{"name":"Its own","command":"/bin/true","keys":["Cmd+F9"],"recorded_on":[]}]"#;
        let (keys, cancel) = (Memory::default(), AtomicBool::new(false));
        let me = on(&keys, &here("/home/local", "local"));
        let [all, desktop] = [Choice::all(), Choice::selected([app_of(SETTINGS)])];
        // (The commands it restores, None: no file of them. And whether there
        // are some in the settings it restores.)
        for (there, exported, restores, inside) in [
            ("a list", &desktop, None, false),
            ("a link", &desktop, None, false),
            ("closed", &desktop, None, false),
            ("damaged", &desktop, None, false),
            ("a folder", &desktop, Some("Old one"), true),
            ("a list", &all, Some("Its own"), false),
            ("a link", &all, None, false),
            ("closed", &all, None, false),
            ("damaged", &all, Some("{"), true),
            ("a folder", &all, Some("Old one"), true),
        ] {
            let (_theirs, theirs) = dirs("commands-hidden");
            let (_ours, ours) = dirs("commands-hidden");
            write_atomic(&theirs[0].1.join("app_server.json"), OLD.as_bytes(), 0o600).unwrap();
            let (list, elsewhere) = (theirs[0].1.join("commands.json"), theirs[0].1.with_file_name("elsewhere.json"));
            match there {
                "a folder" => std::fs::create_dir(&list).unwrap(),
                "a link" => {
                    std::fs::write(&elsewhere, LIST).unwrap();
                    symlink(&elsewhere, &list).unwrap();
                }
                _ => std::fs::write(&list, if there == "damaged" { "{" } else { LIST }).unwrap(),
            }
            if there == "closed" {
                std::fs::set_permissions(&list, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
            let backup = theirs[0].1.with_file_name("theirs.olo-backup");
            export_only(&theirs, &backup, &Seal::Open, &me, exported, &|_, _| {}, &cancel).unwrap();
            import(&ours, &backup, None, &me, &|_, _| {}, &cancel).unwrap();
            let [settings, commands] = ["app_server.json", "commands.json"].map(|name| std::fs::read_to_string(ours[0].1.join(name)).ok());
            let case = format!("{there}, all exported: {}", exported == &all);
            assert_eq!((commands.is_some(), settings.unwrap().contains("Old one")), (restores.is_some(), inside), "{case}: {commands:?}");
            assert!(restores.is_none_or(|name| commands.unwrap().contains(name)), "{case}");

            // (A link isn't in an undo backup: nothing there replaces it.)
            if exported == &all && ["a list", "a link"].contains(&there) {
                let both = || ["app_server.json", "commands.json"].map(|name| std::fs::read_to_string(theirs[0].1.join(name)).unwrap());
                let before = import(&theirs, &backup, None, &me, &|_, _| {}, &cancel).unwrap().before.unwrap();
                assert!(!both()[0].contains("Old one"), "{case}");
                import(&theirs, &before, None, &me, &|_, _| {}, &cancel).unwrap();
                let [settings, commands] = both();
                assert_eq!((settings == OLD, settings.contains("Old one"), commands.as_str()), (there == "a list", there == "a list", LIST), "{case}: its undo backup");
                assert_eq!(list.is_symlink(), there == "a link", "{case}: its undo backup");
            }
        }
    }

    #[test]
    fn commands_are_not_omitted_when_both_lookup_and_read_fail() {
        struct Broken<'a>(OutOfSight<'a>);
        impl Files for Broken<'_> {
            fn look(&self, path: &Path) -> io::Result<Metadata> {
                self.0.look(path)
            }
            fn read(&self, path: &Path, file: File) -> io::Result<Vec<u8>> {
                if path.ends_with("commands.json") { Err(io::Error::other("the command list couldn’t be read")) } else { Disk.read(path, file) }
            }
        }
        let (base, roots) = dirs("commands-double-fault");
        let no = AtomicBool::new(false);
        let files = Broken(OutOfSight("commands.json", AtomicUsize::new(0), &no));
        let keys = Memory::default();
        let me = Here { files: &files, ..on(&keys, &here("/home/sam", "here")) };
        let backup = base.path().join("export.olo-backup");
        write_atomic(&roots[0].1.join("app_server.json"), br#"{"keyboard":{"commands":[{"name":"Old","command":"/bin/true","keys":["Cmd+F9"]}]}}"#, 0o600).unwrap();
        write_atomic(&roots[0].1.join("commands.json"), b"[]", 0o600).unwrap();
        let made = export(&roots, &backup, &Seal::Open, &me, &|_, _| {}, &no);
        assert!(made.is_err() && !backup.exists(), "export lost both possible lists of commands");
    }

    /// `commands.json` can't be looked at, by a fault of the disk, or the
    /// settings beside it can't. Nobody knows then whether the commands in the
    /// settings are in use or hidden, and they may be the only copy: they were
    /// left out as if they were hidden. So nothing is exported, unless the
    /// backup has the list itself. Nor is anything imported over them, as the
    /// undo backup hadn't got them.
    #[test]
    fn commands_that_may_be_in_use_are_not_left_out() {
        const OLD: &str = r#"{"keyboard":{"layout":"de","commands":[{"name":"Old one","command":"/bin/true","keys":["Cmd+Minus"]}]}}"#;
        const LIST: &str = r#"[{"name":"Its own","command":"/bin/true","keys":["Cmd+F9"],"recorded_on":[]}]"#;
        let (keys, cancel) = (Memory::default(), AtomicBool::new(false));
        let me = || on(&keys, &here("/home/local", "local"));
        let [all, desktop] = [Choice::all(), Choice::selected([app_of(SETTINGS)])];
        let (_theirs, theirs) = dirs("commands-unknown");
        write_atomic(&theirs[0].1.join("app_server.json"), b"{}", 0o600).unwrap();
        let incoming = theirs[0].1.with_file_name("theirs.olo-backup");
        export(&theirs, &incoming, &Seal::Open, &me(), &|_, _| {}, &cancel).unwrap();
        for list in [None, Some(LIST)] {
            let (_ours, ours) = dirs("commands-unknown");
            let [settings, commands] = ["app_server.json", "commands.json"].map(|name| ours[0].1.join(name));
            write_atomic(&settings, OLD.as_bytes(), 0o600).unwrap();
            if let Some(list) = list {
                write_atomic(&commands, list.as_bytes(), 0o600).unwrap();
            }
            let there = || (std::fs::read_to_string(&settings).unwrap(), std::fs::read_to_string(&commands).ok());
            let before = there();

            for (name, exported) in [("commands.json", &desktop), ("commands.json", &all), ("app_server.json", &desktop), ("app_server.json", &all)] {
                let backup = ours[0].1.with_file_name("ours.olo-backup");
                let files = OutOfSight(name, AtomicUsize::new(0), &cancel);
                let made = export_only(&ours, &backup, &Seal::Open, &Here { files: &files, ..me() }, exported, &|_, _| {}, &cancel);
                let case = format!("{name}, a list: {}, all exported: {}", list.is_some(), exported == &all);
                if list.is_some() && exported == &all {
                    assert!(made.unwrap().files.iter().any(|f| f.path == COMMANDS), "{case}");
                    std::fs::remove_file(&backup).unwrap();
                } else {
                    assert!(made.is_err_and(|why| why.contains(name)) && !backup.exists(), "{case}");
                }
            }

            let files = OutOfSight("commands.json", AtomicUsize::new(0), &cancel);
            let imported = import_only(&ours, &incoming, None, &Here { files: &files, ..me() }, &desktop, &|_, _| {}, &cancel);
            if list.is_some() {
                assert_eq!(there().0, "{}");
                import(&ours, &imported.unwrap().before.unwrap(), None, &me(), &|_, _| {}, &cancel).unwrap();
            } else {
                let why = refused(imported, "the only commands can't be saved first");
                assert!(why.contains("commands.json"), "{why}");
            }
            assert_eq!(there(), before);
        }
    }

    /// Those commands are written before the settings they were in. Where they
    /// can't be, or the list here can't be saved in the undo backup first, the
    /// settings aren't written either: the running app_server would write its
    /// own over them, and over the only copy of the commands here. Where the
    /// settings can't be written the import stops and says what it wrote, and
    /// its undo backup brings the earlier commands back.
    #[test]
    fn commands_in_a_backups_settings_are_written_before_them() {
        const HERE: &str = r#"[{"name":"Here","command":"/bin/true","keys":["Cmd+F7"],"recorded_on":[]}]"#;
        let (_theirs, theirs) = dirs("commands-first");
        let (_ours, ours) = dirs("commands-first");
        let old = r#"{"keyboard":{"layout":"de","commands":[{"name":"Old one","command":"/bin/true","keys":["Cmd+Minus"]}]}}"#;
        for (roots, name, text) in [(&theirs, "app_server.json", old), (&ours, "app_server.json", "{}"), (&ours, "commands.json", HERE)] {
            write_atomic(&roots[0].1.join(name), text.as_bytes(), 0o600).unwrap();
        }
        let there = || ["app_server.json", "commands.json"].map(|name| std::fs::read_to_string(ours[0].1.join(name)).unwrap());
        let (keys, cancel, backup) = (Memory::default(), AtomicBool::new(false), theirs[0].1.with_file_name("theirs.olo-backup"));
        let me = || on(&keys, &here("/home/local", "local"));
        export(&theirs, &backup, &Seal::Open, &me(), &|_, _| {}, &cancel).unwrap();
        // (Only the settings are chosen, as the backup lists no commands.)
        let desktop = Choice::selected([app_of(SETTINGS)]);
        let import_with = |name, fault| {
            let files = Faulty::new(vec![(name, fault)]);
            import_only(&ours, &backup, None, &Here { files: &files, ..me() }, &desktop, &|_, _| {}, &cancel)
        };

        for (fault, case) in [(Fault::Unreadable, "those here can't be saved first"), (Fault::Write, "the commands can't be written")] {
            let why = refused(import_with("commands.json", fault), case);
            assert!(why.contains("commands.json"), "{case}: {why}");
            assert_eq!(there(), ["{}", HERE], "{case}");
        }

        let left = left(import_with("app_server.json", Fault::Write), "the settings can't be written");
        assert_eq!((left.written, left.new_here, left.undo_files, left.settings_written), (0, 0, 1, false));
        assert!(left.paragraphs(&name_of).join(" ").contains("commands.json"), "the only file written was made from settings");
        assert_eq!(there()[0], "{}");
        assert!(there()[1].contains("Old one"));
        import(&ours, &left.undo.unwrap(), None, &me(), &|_, _| {}, &cancel).unwrap();
        assert_eq!(there(), ["{}", HERE]);

        std::fs::remove_file(ours[0].1.join("commands.json")).unwrap();
        let stopped = self::left(import_with("app_server.json", Fault::Write), "no previous command list");
        assert_eq!((stopped.written, stopped.new_here, stopped.undo_files), (0, 0, 0));
        assert!(stopped.paragraphs(&name_of).join(" ").contains("commands.json"));
        assert!(there()[1].contains("Old one"));
    }

    #[test]
    fn commands_and_settings_with_conflicting_archive_names_are_refused_before_writing() {
        let (base, roots) = dirs("commands-conflict");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/sam", "here"));
        let no = AtomicBool::new(false);
        let settings = br#"{"keyboard":{"commands":[{"name":"Old","command":"/bin/true","keys":["Cmd+F9"]}]}}"#;
        write_atomic(&roots[0].1.join("app_server.json"), settings, 0o600).unwrap();
        let m = export(&roots, &base.path().join("original.olo-backup"), &Seal::Open, &me, &|_, _| {}, &no).unwrap();
        for conflict in ["config//app_server.json", "config/commands.json/", "config/commands.json/nested"] {
            let (_target, target) = dirs("commands-conflict-target");
            let path = base.path().join("conflict.olo-backup");
            let mut archive = tar::Builder::new(zstd::Encoder::new(File::create(&path).unwrap(), 1).unwrap());
            append(&mut archive, MANIFEST, &serde_json::to_vec(&m).unwrap(), 0o600).unwrap();
            append(&mut archive, "config/terminal.json", b"incoming", 0o600).unwrap();
            append(&mut archive, SETTINGS, settings, 0o600).unwrap();
            let mut extra = tar::Header::new_gnu();
            extra.set_mode(0o600);
            extra.set_size(0);
            extra.set_entry_type(if conflict.ends_with('/') { tar::EntryType::Directory } else { tar::EntryType::Regular });
            extra.as_mut_bytes()[..conflict.len()].copy_from_slice(conflict.as_bytes());
            extra.set_cksum();
            archive.append(&extra, io::empty()).unwrap();
            archive.into_inner().unwrap().finish().unwrap();
            refused(import(&target, &path, None, &me, &|_, _| {}, &no), conflict);
            assert!(!target[0].1.join("terminal.json").exists(), "{conflict}");
        }
    }

    /// The settings can't be read, or are damaged, and only they say which layout
    /// the keys of an older release's commands were recorded on. Nothing is
    /// exported then: the backup said nothing of it, and the commands came to
    /// other keys where it was restored. So it is where they go away once Backup
    /// has looked at their name, also a link that goes right after the first
    /// look. It is made where the commands say it themselves, where there are no
    /// settings or they say no layout, and where a link leads to them.
    #[test]
    fn commands_are_not_exported_without_their_layout() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        const OLDER: &str = r#"{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"]}"#;
        const SAYS: &str = r#"{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"],"recorded_on":[]}"#;
        /// The link goes once somebody has looked at it.
        struct GoesAtOnce(PathBuf);
        impl Files for GoesAtOnce {
            fn look(&self, path: &Path) -> io::Result<Metadata> {
                let there = Disk.look(path);
                if path == self.0 {
                    let _ = std::fs::remove_file(path);
                }
                there
            }
        }
        let waits = serde_json::json!([{ "layout": "de", "variant": "", "keys": "Cmd+Minus" }]);
        let unknown = Some(serde_json::Value::Null);
        for (settings, row, layout) in [
            ("closed", OLDER, None),
            ("closed", SAYS, Some(serde_json::json!([]))),
            ("damaged", OLDER, None),
            ("damaged", SAYS, Some(serde_json::json!([]))),
            ("without a layout", OLDER, unknown.clone()),
            ("gone", OLDER, unknown),
            ("elsewhere", OLDER, Some(waits)),
            ("goes away", OLDER, None),
            ("goes at once", OLDER, None),
        ] {
            for exported in [Choice::all(), Choice::selected([app_of(COMMANDS)])] {
                let (_theirs, theirs) = dirs("commands-layout");
                let (_ours, ours) = dirs("commands-layout");
                let (path, elsewhere) = (theirs[0].1.join("app_server.json"), theirs[0].1.with_file_name("elsewhere.json"));
                write_atomic(&theirs[0].1.join("commands.json"), format!("[{row}]").as_bytes(), 0o600).unwrap();
                let there = if ["closed", "damaged", "without a layout"].contains(&settings) { &path } else { &elsewhere };
                let text = match settings {
                    "damaged" => "{",
                    "without a layout" => r#"{"keyboard":{}}"#,
                    _ => r#"{"keyboard":{"layout":"de"}}"#,
                };
                write_atomic(there, text.as_bytes(), 0o600).unwrap();
                match settings {
                    "closed" => std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap(),
                    "elsewhere" | "goes away" | "goes at once" => symlink(&elsewhere, &path).unwrap(),
                    _ => {}
                }
                let faulty = Faulty::new((settings == "goes away").then_some(("app_server.json", Fault::Gone)).into_iter().collect());
                let goes = GoesAtOnce(path.clone());
                let files: &dyn Files = if settings == "goes at once" { &goes } else { &faulty };
                let (keys, cancel, backup) = (Memory::default(), AtomicBool::new(false), theirs[0].1.with_file_name("theirs.olo-backup"));
                let me = on(&keys, &self::here("/home/local", "local"));
                let made = export_only(&theirs, &backup, &Seal::Open, &Here { files, ..on(&keys, &self::here("/home/local", "local")) }, &exported, &|_, _| {}, &cancel);
                let Some(layout) = &layout else {
                    assert!(made.is_err_and(|why| why.contains("app_server.json")) && !backup.exists(), "{settings}");
                    if settings == "goes away" {
                        // (Backup refuses a link that leads nowhere as it
                        // begins. This one did lead somewhere then.)
                        std::fs::remove_file(&elsewhere).unwrap();
                        assert!(settings_beside(&theirs, &Disk).is_err());
                    }
                    continue;
                };
                made.unwrap();
                import(&ours, &backup, None, &me, &|_, _| {}, &cancel).unwrap();
                let commands: serde_json::Value = serde_json::from_slice(&std::fs::read(ours[0].1.join("commands.json")).unwrap()).unwrap();
                assert_eq!(commands[0]["recorded_on"], *layout, "{settings}");
            }
        }
    }

    /// The commands and the settings are written while Backup reads them. An
    /// earlier version's commands leave the settings for their own file: they
    /// were in neither file of the backup. Those in their own file get the
    /// layout they were recorded on, and the settings no longer say it, or a
    /// backup is restored, and maybe the first again: the commands had the
    /// layout of other settings. Settings that come as the folders are looked
    /// through are in the backup of everything, not only the layout they say.
    /// So are those that are saved as their folder is listed, also in a backup of
    /// the settings alone: the list had left them out, and nothing was exported
    /// for a file that was there.
    /// Where the settings are taken away nothing is exported, also where they
    /// couldn't be read before that, or had gone before their folder was looked
    /// through. The backup had none, or had commands without their layout, and
    /// nobody was told. Where the commands get their own file and are back in
    /// the settings after that, they are in one of the two: they were in
    /// neither, as the settings were read without them. What a newer Olo has
    /// in a command is as it was, a number that is too long for this one too.
    /// Commands in the settings that a file of their own hides are hidden also
    /// where another folder takes the place of both, with neither: the settings
    /// were read from the first and the file looked for in the second, and the
    /// commands were restored as if they had been used.
    ///
    /// Atomic saves of the settings don't hold up an export with a stable
    /// command list. If the folder can't be listed, we skip both. Otherwise
    /// read a file only when exporting it or looking up a missing layout.
    #[test]
    fn commands_and_settings_are_exported_as_they_were_together() {
        /// Told of each file before it is opened, once it was, and before it is
        /// read, and of each folder (its name ends in a slash) before it is
        /// listed.
        struct Between<F>(Mutex<F>);
        impl<F: FnMut(&str) -> io::Result<()> + Send> Between<F> {
            fn tell(&self, path: &Path, ends: &str) -> io::Result<()> {
                (self.0.lock().unwrap())(&format!("{}{ends}", path.file_name().unwrap().to_str().unwrap()))
            }
        }
        impl<F: FnMut(&str) -> io::Result<()> + Send> Files for Between<F> {
            fn list(&self, folder: &Path) -> io::Result<std::fs::ReadDir> {
                self.tell(folder, "/")?;
                std::fs::read_dir(folder)
            }
            fn open(&self, path: &Path) -> io::Result<File> {
                self.tell(path, "")?;
                let file = open_regular(path)?;
                self.tell(path, " was opened")?;
                Ok(file)
            }
            fn read(&self, path: &Path, file: File) -> io::Result<Vec<u8>> {
                self.tell(path, " is open")?;
                Disk.read(path, file)
            }
        }
        const SINCE: &str = r#""since":184467440737095516161"#;
        const EARLIER: &str = r#"[{"name":"Read","command":"/bin/true","keys":["Cmd+Minus"],"since":184467440737095516161}]"#;
        const FRENCH: &str = r#"{"keyboard":{"layout":"fr"}}"#;
        const AMERICAN: &str = r#"{"keyboard":{"layout":"us"}}"#;
        let on = |layout: &str| EARLIER.replace("}]", &format!(r#","recorded_on":[{{"layout":"{layout}","variant":"","keys":"Cmd+Minus"}}]}}]"#));
        let (in_settings, german) = (format!(r#"{{"keyboard":{{"layout":"de","commands":{EARLIER}}}}}"#), r#"{"keyboard":{"layout":"us","commands_on":["de",""]}}"#);
        let others = EARLIER.replace("Read", "Other");
        let [all, alone, desktop] = [Choice::all(), Choice::selected([app_of(COMMANDS)]), Choice::selected([app_of(SETTINGS)])];
        // (Of everything, their folder is there: Token Manager's lock is made in it.)
        let two = Choice::selected([app_of(COMMANDS), app_of(SETTINGS)]);
        /// What happens before a file is opened, or a folder listed.
        enum Then<'a> {
            Nothing,
            /// The commands and the settings are these.
            Now(String, &'a str),
            /// The settings are these, and the commands have no file.
            Back(&'a str),
            /// The settings are gone.
            Gone,
            /// They can't be read, and are gone.
            Unread,
            /// They are gone for that moment only.
            Missing,
            /// Another program begins to write into them.
            Emptied,
        }
        use Then::*;
        // What there is, what happens in turn, and the file of commands that
        // the backup restores (None: nothing is exported. Nothing: it restores
        // no such file).
        type Case<'a> = (&'a str, &'a Choice, Option<String>, Option<&'a str>, Vec<(&'a str, Then<'a>)>, Option<String>);
        let (commands, settings) = ("commands.json", "app_server.json");
        let (earlier, empty, no_file) = (|| Some(EARLIER.to_owned()), || Some("[]".to_owned()), || Some(String::new()));
        let table: Vec<Case> = vec![
            ("a backup is restored", &alone, earlier(), Some(german), vec![(commands, Now(EARLIER.into(), FRENCH))], Some(on("fr"))),
            ("and the first again", &all, earlier(), Some(german), vec![(commands, Now(others.clone(), FRENCH)), (settings, Now(EARLIER.into(), german))], Some(on("de"))),
            ("and only the settings were read", &all, earlier(), Some(german), vec![(settings, Now(others.clone(), FRENCH)), ("app_server.json is open", Now(EARLIER.into(), german))], Some(on("de"))),
            ("they leave the settings", &all, None, Some(&in_settings), vec![(settings, Now(on("de"), AMERICAN))], Some(on("de"))),
            ("and are back at once", &all, None, Some(&in_settings), vec![(settings, Now(on("de"), AMERICAN)), ("app_server.json was opened", Back(&in_settings))], Some(on("de"))),
            ("and are back later", &all, None, Some(&in_settings), vec![(settings, Now(on("de"), AMERICAN)), ("app_server.json is open", Back(&in_settings))], Some(on("de"))),
            ("they get their layout", &alone, earlier(), Some(german), vec![(commands, Nothing), (settings, Now(on("de"), AMERICAN))], Some(on("de"))),
            ("the settings come", &all, earlier(), None, vec![("state/", Now(EARLIER.into(), FRENCH))], Some(on("fr"))),
            ("their folder comes", &two, None, None, vec![("state/", Now(on("fr"), FRENCH))], Some(on("fr"))),
            ("the settings are being written", &all, earlier(), Some(german), vec![("app_server.json is open", Emptied), (settings, Now(EARLIER.into(), FRENCH))], Some(on("fr"))),
            ("the settings are gone for a moment", &all, Some(on("de")), Some(german), vec![(settings, Missing)], Some(on("de"))),
            ("the settings go first", &alone, earlier(), Some(german), vec![(settings, Gone)], None),
            ("the settings go later", &alone, earlier(), Some(german), vec![(commands, Gone)], None),
            ("the settings of a whole backup go", &all, Some(on("de")), Some(german), vec![(settings, Gone)], None),
            ("and before they are found", &all, Some(on("de")), Some(german), vec![("config/", Gone)], None),
            ("they are saved as their folder is listed", &desktop, Some(on("de")), Some(german), vec![("config/", Gone), ("state/", Now(on("fr"), FRENCH))], no_file()),
            ("they can't be read, and go", &all, Some(on("de")), Some(german), vec![(settings, Unread)], None),
            ("a folder with neither takes their place", &desktop, empty(), Some(&in_settings), vec![("app_server.json was opened", Back(AMERICAN))], no_file()),
            ("and later", &desktop, empty(), Some(&in_settings), vec![("app_server.json is open", Back(AMERICAN))], no_file()),
            ("one with the only commands does", &desktop, empty(), Some(AMERICAN), vec![(settings, Back(&in_settings))], Some(on("de"))),
        ];
        let put = |path: &Path, text: &str| write_atomic(path, text.as_bytes(), 0o600).unwrap();
        for (case, exported, commands_before, settings_before, then, expected) in table {
            let (_theirs, theirs) = dirs("commands-between");
            let [settings, commands] = ["app_server.json", "commands.json"].map(|name| theirs[0].1.join(name));
            for (path, text) in [(&settings, settings_before), (&commands, commands_before.as_deref())] {
                if let Some(text) = text {
                    put(path, text);
                }
            }
            let (mut then, mut now) = (then.into_iter().peekable(), settings_before);
            let files = Between(Mutex::new(|what: &str| {
                match then.next_if(|(when, _)| *when == what) {
                    Some((_, Now(commands_now, settings_now))) => {
                        put(&commands, &commands_now);
                        put(&settings, settings_now);
                        now = Some(settings_now);
                    }
                    Some((_, Back(settings_now))) => {
                        put(&settings, settings_now);
                        std::fs::remove_file(&commands).unwrap();
                        now = Some(settings_now);
                    }
                    Some((_, gone @ (Gone | Unread))) => {
                        std::fs::remove_file(&settings).unwrap();
                        if matches!(gone, Unread) {
                            return Err(io::ErrorKind::PermissionDenied.into());
                        }
                    }
                    Some((_, Missing)) => return Err(io::ErrorKind::NotFound.into()),
                    Some((_, Emptied)) => std::fs::write(&settings, "").unwrap(),
                    Some((_, Nothing)) | None => {}
                }
                Ok(())
            }));
            let (keys, cancel, backup) = (Memory::default(), AtomicBool::new(false), theirs[0].1.with_file_name("theirs.olo-backup"));
            let me = Here { files: &files, ..self::on(&keys, &self::here("/home/local", "local")) };
            let made = export_only(&theirs, &backup, &Seal::Open, &me, exported, &|_, _| {}, &cancel);
            assert!(then.next().is_none(), "{case}: it never came to that");
            let Some(expected) = expected else {
                assert!(made.is_err_and(|why| why.contains("app_server.json")) && !backup.exists(), "{case}");
                continue;
            };
            made.unwrap();
            let (_ours, ours) = dirs("commands-between");
            import(&ours, &backup, None, &self::on(&keys, &self::here("/home/local", "local")), &|_, _| {}, &cancel).unwrap();
            let restored = |name: &str| std::fs::read_to_string(ours[0].1.join(name));
            let same = |a: &str, b: &str| assert_eq!(serde_json::from_str::<serde_json::Value>(a).unwrap(), serde_json::from_str::<serde_json::Value>(b).unwrap(), "{case}");
            let commands = restored("commands.json").unwrap_or_default();
            if expected.is_empty() {
                assert_eq!(commands, "", "{case}");
            } else {
                same(&commands, &expected);
                assert!(commands.replace(' ', "").contains(SINCE), "{case}: {commands}");
            }
            match restored("app_server.json") {
                Ok(settings) => same(&settings, now.unwrap()),
                Err(_) => assert!(!exported.has(&app_of(SETTINGS)), "{case}: the settings aren't in the backup"),
            }
        }

        // The settings are saved again each time somebody opens them.
        let both = vec![commands, settings];
        for (exported, there, saved, read) in
            [(&all, on("de"), german, both.clone()), (&alone, EARLIER.into(), german, both), (&alone, on("de"), german, vec![commands]), (&desktop, EARLIER.into(), &in_settings, vec![settings])]
        {
            let (_theirs, theirs) = dirs("commands-between");
            put(&theirs[0].1.join(settings), saved);
            put(&theirs[0].1.join(commands), &there);
            let (mut opened, cancel) = (Vec::new(), AtomicBool::new(false));
            let files = Between(Mutex::new(|what: &str| {
                if what == settings {
                    put(&theirs[0].1.join(settings), &format!("{saved}{}", " ".repeat(opened.len())));
                }
                if [commands, settings].contains(&what) {
                    opened.push(what.to_owned());
                }
                // (It would never end.)
                cancel.store(opened.len() > 8, Ordering::Relaxed);
                Ok(())
            }));
            let keys = Memory::default();
            let me = Here { files: &files, ..self::on(&keys, &self::here("/home/local", "local")) };
            let made = export_only(&theirs, &theirs[0].1.with_file_name("theirs.olo-backup"), &Seal::Open, &me, exported, &|_, _| {}, &cancel);
            assert_eq!((made.map(drop), opened), (Ok(()), read.iter().map(|name| name.to_string()).collect()), "{there}");
        }

        // Commands that can't be read are looked for once, and all else is
        // exported.
        let (_theirs, theirs) = dirs("commands-between");
        put(&theirs[0].1.join(settings), german);
        put(&theirs[0].1.join(commands), EARLIER);
        std::fs::set_permissions(theirs[0].1.join(commands), std::fs::Permissions::from_mode(0o000)).unwrap();
        let (mut looked, cancel) = (0, AtomicBool::new(false));
        let files = Between(Mutex::new(|what: &str| {
            looked += usize::from(what == commands);
            // (It would never end.)
            cancel.store(looked > 8, Ordering::Relaxed);
            Ok(())
        }));
        let keys = Memory::default();
        let me = Here { files: &files, ..self::on(&keys, &self::here("/home/local", "local")) };
        let made = export_only(&theirs, &theirs[0].1.with_file_name("theirs.olo-backup"), &Seal::Open, &me, &all, &|_, _| {}, &cancel);
        assert_eq!((made.map(drop), looked), (Ok(()), 1));

        // Their folder can't be listed, so nothing in it is found. That is no
        // change, and doesn't have them looked for again and again, though
        // both are saved each time.
        for exported in [&alone, &all] {
            let (_theirs, theirs) = dirs("commands-between");
            let save = |n: usize| {
                for (name, text) in [(settings, german), (commands, EARLIER)] {
                    put(&theirs[0].1.join(name), &format!("{text}{}", " ".repeat(n)));
                }
            };
            save(0);
            let may = |mode| std::fs::set_permissions(&theirs[0].1, std::fs::Permissions::from_mode(mode)).unwrap();
            may(0o300);
            let (mut looked, cancel) = (0, AtomicBool::new(false));
            let files = Between(Mutex::new(|what: &str| {
                if what == "state/" {
                    looked += 1;
                    save(looked);
                }
                // (It would never end.)
                cancel.store(looked > 8, Ordering::Relaxed);
                Ok(())
            }));
            let keys = Memory::default();
            let me = Here { files: &files, ..self::on(&keys, &self::here("/home/local", "local")) };
            let made = export_only(&theirs, &theirs[0].1.with_file_name("theirs.olo-backup"), &Seal::Open, &me, exported, &|_, _| {}, &cancel);
            may(0o700);
            assert_eq!((made.map(drop), looked), (Ok(()), 1));
        }

        // Nor is a file that can't be looked at, by a fault of the disk, whether
        // it can be read or not, and whether there are commands or not.
        for (name, mode, listed) in [(commands, 0o600, true), (settings, 0o600, false), (settings, 0o000, true)] {
            let (_theirs, theirs) = dirs("commands-between");
            put(&theirs[0].1.join(settings), german);
            if listed {
                put(&theirs[0].1.join(commands), &on("de"));
            }
            std::fs::set_permissions(theirs[0].1.join(name), std::fs::Permissions::from_mode(mode)).unwrap();
            let (keys, cancel) = (Memory::default(), AtomicBool::new(false));
            let files = OutOfSight(name, AtomicUsize::new(0), &cancel);
            let me = Here { files: &files, ..self::on(&keys, &self::here("/home/local", "local")) };
            let made = export_only(&theirs, &theirs[0].1.with_file_name("theirs.olo-backup"), &Seal::Open, &me, &all, &|_, _| {}, &cancel).unwrap();
            assert_eq!([commands, settings].map(|n| made.files.iter().any(|f| f.path.ends_with(n))), [listed, mode != 0], "{name}, {mode:o}");
        }
    }

    /// The file of this name can't be looked at. An export that tries it again
    /// and again is cancelled, or it would never end.
    struct OutOfSight<'a>(&'static str, AtomicUsize, &'a AtomicBool);
    impl Files for OutOfSight<'_> {
        fn look(&self, path: &Path) -> io::Result<Metadata> {
            if !path.ends_with(self.0) {
                return Disk.look(path);
            }
            self.2.store(self.1.fetch_add(1, Ordering::SeqCst) > 20, Ordering::SeqCst);
            Err(io::Error::other("it can’t be looked at"))
        }
    }

    #[test]
    fn an_import_keeps_desktop_settings_saved_after_the_undo_backup() {
        let [(home, source), (_dest, target)] = [(); 2].map(|()| dirs("desktop-revision"));
        let (keys, cancel) = (Memory::default(), AtomicBool::new(false));
        let me = on(&keys, &here("/home/local", "local"));
        let archive = home.path().join("source.olo-backup");
        write_atomic(&source[0].1.join("app_server.json"), br#"{"workspace_count":4}"#, 0o600).unwrap();
        export(&source, &archive, &Seal::Open, &me, &|_, _| {}, &cancel).unwrap();
        let file = target[0].1.join("app_server.json");
        write_atomic(&file, br#"{"workspace_count":2}"#, 0o600).unwrap();
        let saved = br#"{"workspace_count":7}"#;
        let files = Steps(Mutex::new(|step: &str, _: Option<&File>| {
            if step == "the lock" {
                write_atomic(&file, saved, 0o600)?;
            }
            Ok(())
        }));
        let result = import(&target, &archive, None, &Here { files: &files, ..me }, &|_, _| {}, &cancel);
        assert!(refused(result, "desktop saved during import").contains("app_server.json"));
        assert_eq!(std::fs::read(file).unwrap(), saved);
    }

    #[test]
    fn cancelling_an_import_releases_it_while_the_config_folder_is_busy() {
        let [(home, source), (_dest, target)] = [(); 2].map(|()| dirs("desktop-cancel"));
        let (keys, cancel) = (Memory::default(), AtomicBool::new(false));
        let me = on(&keys, &here("/home/local", "local"));
        let archive = home.path().join("source.olo-backup");
        write_atomic(&source[0].1.join("app_server.json"), b"{}", 0o600).unwrap();
        export(&source, &archive, &Seal::Open, &me, &|_, _| {}, &cancel).unwrap();
        let folder = &target[0].1;
        std::fs::create_dir_all(folder).unwrap();
        let held = File::open(folder).unwrap();
        held.try_lock().unwrap();
        let mut held = Some(held);
        let mut owner = None;
        let files = Steps(Mutex::new(|step: &str, _: Option<&File>| {
            if step == "the lock"
                && let Some(lock) = held.take()
            {
                cancel.store(true, Ordering::Relaxed);
                let (release, wait) = std::sync::mpsc::channel::<()>();
                let worker = std::thread::spawn(move || {
                    let signalled = wait.recv_timeout(olo_kit::lint::HANG_GUARD).is_ok();
                    drop(lock);
                    signalled
                });
                owner = Some((release, worker));
            }
            Ok(())
        }));
        let result = import(&target, &archive, None, &Here { files: &files, ..me }, &|_, _| {}, &cancel);
        let (release, owner) = owner.expect("the import never reached the busy folder");
        let _ = release.send(());
        assert!(owner.join().unwrap(), "Cancel waited for another program to release the folder");
        assert_eq!(refused(result, "cancelled waiting for the folder"), cancelled_message());
        assert!(!folder.join("app_server.json").exists());
    }

    /// Told before a folder is locked (which one), after a file for it was
    /// compared, and before that is written.
    struct Steps<F>(Mutex<F>);
    impl<F: FnMut(&str, Option<&File>) -> io::Result<()> + Send> Files for Steps<F> {
        fn lock_folder(&self, folder: &File, dest: &Path) -> io::Result<()> {
            (self.0.lock().unwrap())("the lock", Some(folder))?;
            Disk.lock_folder(folder, dest)
        }
        fn same(&self, root: &Path, dest: &Path, held: Option<&Destination>, bytes: &[u8], mode: u32) -> bool {
            let same = Disk.same(root, dest, held, bytes, mode);
            if held.is_some() {
                (self.0.lock().unwrap())("the comparison", None).unwrap();
            }
            same
        }
        fn write(&self, root: &Path, dest: &Path, held: Option<&Destination>, bytes: &[u8], mode: u32) -> io::Result<()> {
            if held.is_some() {
                (self.0.lock().unwrap())("the write", None)?;
            }
            Disk.write(root, dest, held, bytes, mode)
        }
    }

    /// The folder of the settings is put aside while a restored file waits for
    /// it, as it is compared with the one there, or as it is about to be put
    /// there, and app_server has the new one locked. The file goes into the new
    /// one, once app_server is done with that. It was put there while
    /// app_server was at it, by the lock on the old folder, which keeps nothing
    /// of it. So it does where the old folder had the same file already: the
    /// new one didn't get it. If there is another folder each time, the import
    /// ends when the person cancels it, and says so. If it has written another
    /// file by then, it can be made again at once.
    #[test]
    fn a_file_is_restored_into_the_folder_that_is_there_once_it_is_free() {
        for name in ["app_server.json", "commands.json"] {
            for (before, times) in [("the lock", 1), ("the comparison", 1), ("the write", 1), ("the lock", 9), ("the comparison", 9), ("the write", 9)] {
                let case = format!("{name}, {before}, {times}");
                let [(_theirs, theirs), (_ours, ours)] = [(); 2].map(|()| dirs("folder-replaced"));
                write_atomic(&theirs[0].1.join(name), b"[]", 0o600).unwrap();
                let another = times > 1 && name == "commands.json";
                if another {
                    write_atomic(&theirs[0].1.join("another.json"), b"{}", 0o600).unwrap();
                }
                let (keys, cancel, backup) = (Memory::default(), AtomicBool::new(false), theirs[0].1.with_file_name("theirs.olo-backup"));
                let me = on(&keys, &self::here("/home/local", "local"));
                export(&theirs, &backup, &Seal::Open, &me, &|_, _| {}, &cancel).unwrap();

                let folder = &ours[0].1;
                let had = if before == "the write" { vec![] } else { vec![name.to_owned()] };
                let put = || had.iter().for_each(|name| write_atomic(&folder.join(name), b"[]", 0o600).unwrap());
                std::fs::create_dir_all(folder).unwrap();
                put();
                let (mut replaced, mut app_server) = (0, None);
                let files = Steps(Mutex::new(|step: &str, locks: Option<&File>| {
                    // (Backup would wait for it from here on: app_server is done.)
                    app_server.take_if(|theirs| locks.is_some_and(|ours| folder_id(theirs).unwrap() == folder_id(ours).unwrap()));
                    if step == before && replaced < times {
                        std::fs::rename(folder, folder.with_file_name(format!("aside{replaced}"))).unwrap();
                        std::fs::create_dir(folder).unwrap();
                        replaced += 1;
                        if times > 1 {
                            put();
                            // (It would go on until there is no other.)
                            cancel.store(replaced == 3, Ordering::Relaxed);
                        } else {
                            let new = File::open(folder).unwrap();
                            new.lock().unwrap();
                            app_server = Some(new);
                        }
                    }
                    Ok(())
                }));
                let made = import(&ours, &backup, None, &Here { files: &files, ..me }, &|_, _| {}, &cancel);
                if times > 1 {
                    match made {
                        Err(ImportError::Refused(why)) if !another => assert_eq!(why, "Canceled.", "{case}"),
                        Err(ImportError::Left(left)) if another => assert_eq!((left.failed.as_str(), left.retry, left.written), ("Canceled.", Retry::Now, 1), "{case}"),
                        other => panic!("{case}: {:?}", other.map(drop)),
                    }
                    assert_eq!(replaced, 3, "{case}");
                    continue;
                }
                made.unwrap();
                assert!(replaced == 1 && app_server.is_none(), "{case}: app_server has the folder still");
                assert_eq!(std::fs::read(folder.join(name)).unwrap(), b"[]", "{case}");
                let mut left: Vec<_> = std::fs::read_dir(folder.with_file_name("aside0")).unwrap().map(|file| file.unwrap().file_name().into_string().unwrap()).collect();
                // (The undo backup was made under Token Manager's lock.)
                left.retain(|file| file != "pool.lock");
                assert_eq!(left, had, "{case}");
            }
        }
    }

    /// app_server saves Never as an older backup is about to go in: that is
    /// what stays, not what was chosen when the import began. Where the file
    /// can't be read by then, nobody knows what was chosen, and nothing is
    /// changed. (Fault: a key would type again after the next start.)
    #[test]
    fn an_older_backup_leaves_the_touches_saved_last() {
        for readable in [true, false] {
            let [(_theirs, theirs), (_ours, ours)] = [(); 2].map(|()| dirs("touches-saved"));
            let (keys, cancel, backup) = (Memory::default(), AtomicBool::new(false), theirs[0].1.with_file_name("theirs.olo-backup"));
            let me = on(&keys, &self::here("/home/local", "local"));
            write_atomic(&theirs[0].1.join("app_server.json"), b"{}", 0o600).unwrap();
            export(&theirs, &backup, &Seal::Open, &me, &|_, _| {}, &cancel).unwrap();

            let settings = ours[0].1.join("app_server.json");
            let save = |touches: u8| write_atomic(&settings, format!(r#"{{"security":{{"keys":{{"touches":{touches}}}}}}}"#).as_bytes(), 0o600).unwrap();
            save(1);
            let files = Steps(Mutex::new(|step: &str, _: Option<&File>| {
                if step == "the lock" {
                    save(0);
                    if !readable {
                        std::fs::remove_file(&settings).unwrap();
                        std::os::unix::fs::symlink("gone", &settings).unwrap();
                    }
                }
                Ok(())
            }));
            let made = import(&ours, &backup, None, &Here { files: &files, ..me }, &|_, _| {}, &cancel);
            if readable {
                made.unwrap();
                let now: olo_protocol::Settings = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
                assert_eq!(now.security.keys.touches, Some(0));
            } else {
                let why = refused(made, "the choice can't be read");
                assert!(why.contains("app_server.json") && settings.is_symlink(), "{why}");
            }
        }
    }

    /// The settings' folder is reached through a link, and that leads to the
    /// state folder by the time a file is restored: before the lock, or as the
    /// file is about to be put there. The import has the state folder locked.
    /// It ends and says which file it was: it waited for its own lock, for
    /// good.
    #[test]
    fn an_import_never_waits_for_its_own_lock() {
        for before in ["the lock", "the write"] {
            let [(_theirs, theirs), (ours, _)] = [(); 2].map(|()| dirs("own-lock"));
            let (keys, cancel, backup) = (Memory::default(), AtomicBool::new(false), theirs[0].1.with_file_name("theirs.olo-backup"));
            let me = on(&keys, &self::here("/home/local", "local"));
            write_atomic(&theirs[0].1.join("app_server.json"), b"{}", 0o600).unwrap();
            export(&theirs, &backup, &Seal::Open, &me, &|_, _| {}, &cancel).unwrap();

            let [link, config, state] = ["link", "config", "state"].map(|name| ours.path().join(name));
            for folder in [&config, &state] {
                std::fs::create_dir_all(folder.join("olo")).unwrap();
            }
            std::os::unix::fs::symlink(&config, &link).unwrap();
            let roots = [("config", link.join("olo")), ("state", state.join("olo"))];
            let mut own = false;
            let files = Steps(Mutex::new(|step: &str, locks: Option<&File>| {
                // (It would wait here.)
                if locks.is_some_and(|folder| folder_id(folder).unwrap() == folder_id(&File::open(state.join("olo")).unwrap()).unwrap()) {
                    own = true;
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                if step == before {
                    std::fs::remove_file(&link).unwrap();
                    std::os::unix::fs::symlink(&state, &link).unwrap();
                }
                Ok(())
            }));
            let made = import(&roots, &backup, None, &Here { files: &files, ..me }, &|_, _| {}, &cancel);
            assert!(!own, "{before}: it waits for its own lock");
            assert!(matches!(&made, Err(ImportError::Refused(why)) if why.contains("app_server.json")), "{before}: {:?}", made.map(drop));
            assert!(!state.join("olo/app_server.json").exists() && !config.join("olo/app_server.json").exists(), "{before}");
        }
    }

    #[test]
    fn inherited_descriptors_do_not_hold_back_the_next_backup() {
        // A duplicate shares the open file description just as it would after fork.
        #[derive(Default)]
        struct Inherited(Mutex<Vec<File>>);
        impl Files for Inherited {
            fn lock(&self, path: &Path) -> io::Result<File> {
                let file = Disk.lock(path)?;
                self.0.lock().unwrap().push(file.try_clone()?);
                Ok(file)
            }
            fn lock_folder(&self, folder: &File, dest: &Path) -> io::Result<()> {
                Disk.lock_folder(folder, dest)?;
                self.0.lock().unwrap().push(folder.try_clone()?);
                Ok(())
            }
        }
        let (_base, roots) = dirs("inherited");
        let files = Inherited::default();
        let config = &roots[0].1;
        let state = open_root(&roots[1].1, true).unwrap();
        let pool = pool_lock(&roots, &files).unwrap();
        let folder = hold_config_folder(&files, config, &config.join("commands.json"), &state, &AtomicBool::new(false)).unwrap();
        let available = || [config.join("pool.lock"), config.clone()].map(|path| File::open(path).unwrap().try_lock().is_ok());
        assert_eq!(available(), [false, false]);
        drop((pool, folder));
        assert_eq!(available(), [true, true]);
    }

    /// Backup locks the settings folder while restoring shortcuts and
    /// app_server.json. A commands.json in the state folder must never
    /// try to take the import's own lock.
    #[test]
    fn a_restored_list_of_commands_has_its_folder_to_itself() {
        in_own_scratch(|| {
            let (source, theirs) = dirs("commands-held");
            for (n, name) in [(0, "app_server.json"), (0, "clock.json"), (0, "commands.json"), (1, "commands.json"), (1, "recent-commands.json")] {
                fixture_file(&theirs[n].1.join(name), b"[]");
            }
            let backup = source.path().join("theirs.olo-backup");
            let cancel = AtomicBool::new(false);
            let origin = Origin::default();
            export(&theirs, &backup, &Seal::Open, &on(&Memory::default(), &origin), &|_, _| {}, &cancel).unwrap();
            let restore = |fault: Option<i32>| {
                println!("Restoring commands with lock error {fault:?}");
                let (_ours, ours) = dirs("commands-held");
                std::fs::create_dir_all(&ours[0].1).unwrap();
                let free = |path: &Path| File::open(path.parent().unwrap()).is_ok_and(|folder| folder.try_lock().is_ok());
                let written = Mutex::new(Vec::new());
                let faults = fault.map(|error| ("config/commands.json", Fault::Lock(error))).into_iter().collect();
                let files = Faulty::new(faults).meanwhile(|path, _| {
                    let Some((path, (root, dir))) = path.and_then(|path| Some((path, ours.iter().find(|(_, dir)| path.starts_with(dir))?))) else { return };
                    written.lock().unwrap().push((format!("{root}/{}", path.strip_prefix(dir).unwrap().display()), free(path)));
                });
                let keys = Memory::default();
                let me = Here { files: &files, ..on(&keys, &origin) };
                let restored = import(&ours, &backup, None, &me, &|_, _| {}, &cancel).is_ok();
                drop(files);
                let list = ours[0].1.join("commands.json");
                assert!(free(&list), "locked for good");
                (restored, list.exists(), written.into_inner().unwrap())
            };
            let all = restore(None);
            let locks = [libc::EIO, libc::ENOLCK, libc::EOPNOTSUPP, libc::ENOSYS].map(|error| restore(Some(error)));
            let files = [("config/app_server.json", false), ("config/clock.json", true), ("config/commands.json", false), ("state/commands.json", false), ("state/recent-commands.json", false)];
            assert_eq!(all, (true, true, files.map(|(file, free)| (file.to_owned(), free)).into()));
            assert_eq!(locks.map(|(restored, there, _)| (restored, there)), [(false, false), (false, false), (true, true), (true, true)]);
        });
    }

    #[test]
    fn prune_keeps_a_manual_export_at_an_undo_name() {
        let Some(setup) = Pruning::with_retention() else { return };
        let manual = setup.dir.join("Before import 2000-01-01 00.00.00.olo-backup");
        export(&setup.roots, &manual, &Seal::Open, &setup.here(), &|_, _| {}, &setup.cancel).unwrap();
        oldest(&manual);
        let bytes = std::fs::read(&manual).unwrap();
        let previous = setup.seed(KEEP);
        let current = setup.import();
        assert_eq!(std::fs::read(&manual).expect("manual export was pruned"), bytes);
        setup.assert_pruned(&previous, &current);
    }

    #[test]
    fn prune_keeps_importable_undos_when_retention_is_unavailable() {
        let setup = Pruning::new();
        let supported = retention_supported(&setup.dir);
        let previous: Vec<_> = (0..=KEEP)
            .map(|_| {
                let path = save_undo(&setup.roots, &setup.dir, &setup.here(), &setup.cancel);
                let file = File::open(&path).unwrap();
                if supported {
                    Retention::read(&file).expect("automatic undo missing its retention attribute");
                    clear_prune_attr(&file, RETENTION_ATTR).unwrap();
                }
                assert!(Retention::read(&file).is_none());
                file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(60)).unwrap();
                path
            })
            .collect();
        assert!(setup.import().is_file());
        assert!(previous.iter().all(|path| path.is_file()));
        import(&setup.roots, &previous[0], None, &setup.here(), &|_, _| {}, &setup.cancel).unwrap();
        assert_eq!(std::fs::read(setup.roots[0].1.join("clock.json")).unwrap(), b"before");
    }

    #[test]
    fn import_protects_the_backup_it_previewed_after_a_link_changes() {
        let Some(setup) = Pruning::with_retention() else { return };
        let previous = setup.seed(KEEP);
        let link = setup.base.path().join("chosen.olo-backup");
        std::os::unix::fs::symlink(&previous[0], &link).unwrap();
        let selected = inspect_found(&link).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&setup.incoming, &link).unwrap();
        let clock = setup.roots[0].1.join("clock.json");
        std::fs::write(&clock, b"current").unwrap();
        import_selected(&setup.roots, &selected, None, &setup.here(), &Choice::all(), &|_, _| {}, &setup.cancel).unwrap();
        assert_eq!(std::fs::read(&clock).unwrap(), b"before");
        assert!(previous[0].is_file());
        assert!(!previous[1].exists());
        import(&setup.roots, &previous[0], None, &setup.here(), &|_, _| {}, &setup.cancel).expect("pruning kept the selected file and key");
    }

    #[test]
    fn prune_keeps_copied_and_moved_undo_backups() {
        let Some(setup) = Pruning::with_retention() else { return };
        let original = setup.seed(1).pop().unwrap();
        let name = original.file_name().unwrap().to_str().unwrap();
        let copy = setup.dir.join(format!("Copy of {name}"));
        let moved = setup.dir.join(format!("Moved {name}"));
        let bytes = std::fs::read(&original).unwrap();
        let original_file = File::open(&original).unwrap();
        let marker = Retention::read(&original_file).unwrap();
        std::fs::copy(&original, &copy).unwrap();
        marker.write(&File::open(&copy).unwrap()).unwrap();
        std::fs::rename(&original, &moved).unwrap();
        oldest(&copy);
        // Also copy back to the exact original name with the same attributes.
        std::fs::copy(&moved, &original).unwrap();
        let same_name = File::open(&original).unwrap();
        same_name.set_modified(marker.modified).unwrap();
        marker.write(&same_name).unwrap();
        let previous = setup.seed(KEEP);
        let current = setup.import();
        assert_eq!(std::fs::read(&copy).expect("copied undo backup was pruned"), bytes);
        assert_eq!(std::fs::read(&moved).expect("moved undo backup was pruned"), bytes);
        assert_eq!(std::fs::read(&original).expect("copy at the original name was pruned"), bytes);
        setup.assert_pruned(&previous, &current);
    }

    #[test]
    fn prune_keeps_a_file_returned_under_a_numbered_name() {
        in_own_scratch(|| {
            olo_kit::words::set("en");
            for (name_taken, unreadable) in [(false, false), (true, false), (false, true)] {
                println!("Refusing an import with name_taken={name_taken}, unreadable={unreadable}");
                let Some(setup) = Pruning::with_retention() else { return };
                if unreadable {
                    let probe = tempfile::NamedTempFile::new_in(setup.base.path()).unwrap();
                    probe.as_file().set_permissions(std::fs::Permissions::from_mode(0o000)).unwrap();
                    match File::open(probe.path()) {
                        Ok(_) => {
                            println!("mode 000 still allows this user to read the undo");
                            continue;
                        }
                        Err(e) => assert_eq!(e.kind(), io::ErrorKind::PermissionDenied),
                    }
                }
                let public = setup.dir.join("Before import 2026-12-17 14.30.12.olo-backup");
                let numbered = public.with_file_name("Before import 2026-12-17 14.30.12 2.olo-backup");
                let saved = Mutex::new(None);
                let files = Faulty::new(vec![("clock.json", Fault::Write), ("Before import 2026-12-17 14.30.12.olo-backup", Fault::Remove)]).meanwhile(|path, _| {
                    if path.is_some_and(|p| p.ends_with("clock.json")) {
                        *saved.lock().unwrap() = Some((std::fs::read(&public).unwrap(), public.metadata().unwrap().modified().unwrap()));
                        if unreadable {
                            std::fs::set_permissions(&public, std::fs::Permissions::from_mode(0o000)).unwrap();
                        }
                    } else if name_taken && path == Some(public.as_path()) {
                        std::fs::write(&public, b"new occupant").unwrap();
                    }
                });
                let mut here = setup.here();
                here.files = &files;
                let (result, log) = logged(|| import(&setup.roots, &setup.incoming, None, &here, &|_, _| {}, &setup.cancel));
                let reason = refused(result, "refusal");
                let (bytes, modified) = saved.lock().unwrap().take().unwrap();
                let kept = if unreadable {
                    let kept = if public.exists() { &public } else { &numbered };
                    std::fs::set_permissions(kept, std::fs::Permissions::from_mode(0o600)).unwrap();
                    kept
                } else if name_taken {
                    assert_eq!(std::fs::read(&public).unwrap(), b"new occupant");
                    &numbered
                } else {
                    &public
                };
                println!("Creating the earlier undo backups");
                let previous = setup.seed(KEEP);
                println!("Pruning after a successful import");
                let current = setup.import();
                assert_eq!(std::fs::read(kept).expect("refusal-kept file was pruned"), bytes);
                assert_eq!(kept.metadata().unwrap().modified().unwrap(), modified);
                setup.assert_pruned(&previous, &current);
                let operation = if unreadable { "check" } else { "remove" };
                assert!(log.contains(&format!("couldn't {operation} {}/", setup.dir.display())) && !log.contains("/proc/self/fd/"), "{log}");
                if unreadable {
                    assert_eq!(kept, &numbered);
                    assert!(reason.contains(numbered.file_name().unwrap().to_str().unwrap()), "{reason}");
                }
            }
        });
    }

    #[test]
    fn prune_does_not_count_a_refused_undo_left_in_a_read_only_folder() {
        let Some(setup) = Pruning::with_retention() else { return };
        let previous = setup.seed(KEEP - 1);
        let permissions = |mode| std::fs::set_permissions(&setup.dir, std::fs::Permissions::from_mode(mode)).unwrap();
        permissions(0o500);
        let probe = tempfile::tempdir_in(&setup.dir);
        permissions(0o700);
        match probe {
            Ok(_) => {
                println!("mode 500 still allows this user to create a staging directory");
                return;
            }
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::PermissionDenied),
        }
        let files = Faulty::new(vec![("clock.json", Fault::Write)]).meanwhile(|path, _| {
            if path.is_some_and(|p| p.ends_with("clock.json")) {
                permissions(0o500);
            }
        });
        let mut here = setup.here();
        here.files = &files;
        let result = import(&setup.roots, &setup.incoming, None, &here, &|_, _| {}, &setup.cancel);
        permissions(0o700);
        refused(result, "refusal with a read-only backups folder");
        assert_eq!(std::fs::read_dir(&setup.dir).unwrap().count(), KEEP, "the refused undo should still be on disk");
        assert!(setup.import().is_file());
        let (_verify, roots) = dirs("read-only-backup-restore");
        for saved in previous {
            import(&roots, &saved, None, &setup.here(), &|_, _| {}, &setup.cancel).expect("an older undo stopped being usable after a refused import");
            assert_eq!(std::fs::read(roots[0].1.join("clock.json")).unwrap(), b"before");
        }
    }

    #[test]
    fn prune_keeps_the_key_for_an_archive_taken_out_of_the_folder() {
        let Some(setup) = Pruning::with_retention() else { return };
        let clock = setup.roots[0].1.join("clock.json");
        let contents: Vec<_> = (0u32..2048).flat_map(u32::to_le_bytes).collect();
        write_atomic(&clock, &contents, 0o600).unwrap();
        let previous = setup.seed(KEEP);
        write_atomic(&clock, b"external backup", 0o600).unwrap();
        let external = setup.base.path().join("external.olo-backup");
        let other = setup.dir.join("other.olo-backup");
        export(&setup.roots, &other, &Seal::Keyring, &setup.here(), &|_, _| {}, &setup.cancel).unwrap();
        let oldest = &previous[0];
        let old_salt = inspect(oldest).unwrap().sealed.unwrap().salt;
        let original = std::fs::read(oldest).unwrap();
        let modified = oldest.metadata().unwrap().modified().unwrap();
        let mut bytes = std::fs::read(&other).unwrap();
        assert!(bytes.len() < original.len());
        bytes.resize(original.len(), 0);
        std::fs::write(oldest, &bytes).unwrap();
        File::open(oldest).unwrap().set_modified(modified).unwrap();
        assert_eq!(inspect(oldest).unwrap().sealed, inspect(&other).unwrap().sealed);
        PRUNE_HOOK.with_borrow_mut(|hook| {
            let (oldest, external) = (oldest.clone(), external.clone());
            *hook = Some(Box::new(move |step, candidate| {
                if step == PruneIo::Move && candidate == oldest {
                    std::fs::write(&oldest, &original).unwrap();
                    File::open(&oldest).unwrap().set_modified(modified).unwrap();
                    std::fs::rename(&other, &external).unwrap();
                }
            }));
        });
        let current = setup.import();
        PRUNE_HOOK.with_borrow_mut(|hook| {
            *hook = None;
        });
        setup.assert_pruned(&previous, &current);
        import(&setup.roots, &external, None, &setup.here(), &|_, _| {}, &setup.cancel).expect("the external archive lost its key");
        assert_eq!(std::fs::read(clock).unwrap(), b"external backup");
        assert!(setup.keys.lookup(&backup_key_attrs(&old_salt)).unwrap().is_some());
    }

    #[test]
    fn prune_keeps_five_good_undos_beside_an_archive_with_a_mismatched_checksum() {
        let Some(setup) = Pruning::with_retention() else { return };
        let previous = setup.seed(KEEP);
        let file = File::open(previous.last().unwrap()).unwrap();
        let mut marker = Retention::read(&file).unwrap();
        marker.sha[0] ^= 1;
        marker.write(&file).unwrap();
        let oldest_salt = inspect(&previous[0]).unwrap().sealed.unwrap().salt;
        let current = setup.import();
        assert!(current.is_file());
        for undo in previous {
            assert!(undo.is_file(), "backup missing: {}", undo.display());
        }
        assert!(setup.keys.lookup(&backup_key_attrs(&oldest_salt)).unwrap().is_some());
    }

    #[test]
    fn prune_keeps_an_undo_whose_retention_attribute_was_removed() {
        let Some(setup) = Pruning::with_retention() else { return };
        let previous = setup.seed(KEEP);
        let path = previous[0].clone();
        let bytes = std::fs::read(&path).unwrap();
        PRUNE_HOOK.with_borrow_mut(|hook| {
            let path = path.clone();
            *hook = Some(Box::new(move |step, candidate| {
                if step == PruneIo::Move && candidate == path {
                    assert!(stop_retention(&path, path.file_name().unwrap()).is_none());
                    assert!(Retention::read(&File::open(&path).unwrap()).is_none());
                }
            }));
        });
        let current = setup.import();
        assert_eq!(std::fs::read(&path).expect("undo without a retention attribute was pruned"), bytes);
        assert!(previous[1..].iter().all(|p| p.is_file()));
        assert!(current.is_file());
    }

    #[test]
    fn prune_keeps_both_files_when_the_staging_name_is_taken() {
        let Some(setup) = Pruning::with_retention() else { return };
        let previous = setup.seed(KEEP);
        let path = previous[0].clone();
        let bytes = std::fs::read(&path).unwrap();
        let displaced = Arc::new(Mutex::new(None));
        PRUNE_HOOK.with_borrow_mut(|hook| {
            let (path, dir, displaced) = (path.clone(), setup.dir.clone(), displaced.clone());
            *hook = Some(Box::new(move |step, candidate| {
                if step == PruneIo::Move && candidate == path {
                    let stage = std::fs::read_dir(&dir).unwrap().map(Result::unwrap).find(|e| is_prune_stage(&e.file_name())).unwrap();
                    let taken = stage.path().join(path.file_name().unwrap());
                    std::fs::write(&taken, b"already in staging").unwrap();
                    *displaced.lock().unwrap() = Some(taken);
                }
            }));
        });
        let current = setup.import();
        let displaced = displaced.lock().unwrap().take().unwrap();
        assert_eq!(std::fs::read(&displaced).expect("file already in staging was overwritten"), b"already in staging");
        assert_eq!(std::fs::read(&path).expect("original backup was pruned"), bytes);
        assert!(previous[1..].iter().all(|p| p.is_file()));
        assert!(current.is_file());
    }

    #[test]
    fn prune_keeps_junk_and_gives_its_slots_to_undo_backups() {
        let Some(setup) = Pruning::with_retention() else { return };
        let small = setup.dir.join("Before import 2000-01-01 00.00.00.olo-backup");
        let large = setup.dir.join("Before import 2000-01-01 00.00.01.olo-backup");
        std::fs::write(&small, b"rubb.").unwrap();
        std::fs::File::create(&large).unwrap().set_len(64 << 20).unwrap();
        oldest(&large);
        let previous = setup.seed(KEEP);
        let current = setup.import();
        assert_eq!(std::fs::read(&small).expect("small junk file was pruned"), b"rubb.");
        assert_eq!(std::fs::metadata(&large).expect("large junk file was pruned").len(), 64 << 20);
        setup.assert_pruned(&previous, &current);
    }

    #[test]
    fn prune_keeps_a_replacement_at_the_oldest_undo_name() {
        let Some(setup) = Pruning::with_retention() else { return };
        let previous = setup.seed(KEEP + 1);
        let path = previous[0].clone();
        let replaced = setup.base.path().join("previous");
        let manual = setup.base.path().join("manual.olo-backup");
        std::fs::copy(&setup.incoming, &manual).unwrap();
        let bytes = std::fs::read(&manual).unwrap();
        PRUNE_HOOK.with_borrow_mut(|hook| {
            let path = path.clone();
            *hook = Some(Box::new(move |step, candidate| {
                if step == PruneIo::Move && candidate == path {
                    std::fs::rename(&path, &replaced).unwrap();
                    std::fs::rename(&manual, &path).unwrap();
                }
            }));
        });
        let current = setup.import();
        assert_eq!(std::fs::read(&path).expect("replacement file was pruned"), bytes);
        setup.assert_pruned(&previous[1..], &current);
    }

    /// A prune skips a FIFO put in the place of the undo file it is about
    /// to open, rather than wait on it. (In a child of its own, in a
    /// scratch folder of the parent's: the parent gives each step 75 s,
    /// since with the disks busy their fsyncs made the whole test take
    /// 49 s, and a child that stalls is stopped and reaped before the
    /// scratch goes, so nothing writes to it then.)
    #[test]
    fn prune_skips_a_fifo_that_takes_an_undo_name() {
        use std::io::BufRead as _;
        use std::os::unix::{ffi::OsStrExt as _, fs::FileTypeExt as _};
        const NAME: &str = "backup::tests::prune_skips_a_fifo_that_takes_an_undo_name";
        const CHILD: &str = "OLO_TEST_PRUNE_FIFO";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_PRUNE_PARENT", test: NAME, args: &["--exact", NAME, "--nocapture"] };
        const STEP: &str = "prune test step: ";
        const HANG_GUARD: Duration = Duration::from_secs(75);
        let vars = |scratch: &Path| -> std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString> { [CHILD, "HOME", "TMPDIR"].into_iter().map(|k| (k.into(), scratch.into())).collect() };
        let Some(scratch) = std::env::var_os(CHILD).filter(|_| invocation.is_child()).map(PathBuf::from) else {
            let dir = test_dir::new("olo-backup-prune-fifo-");
            // (As the child finds its working folder: through any link.)
            let scratch = dir.path().canonicalize().unwrap();
            let mut child = invocation
                .prepare(std::process::Command::new(std::env::current_exe().unwrap()).env_clear())
                .envs(vars(&scratch))
                .current_dir(&scratch)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let (said, heard) = std::sync::mpsc::channel();
            let out = child.stdout.take().unwrap();
            std::thread::spawn(move || {
                for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                    if let Some(step) = line.strip_prefix(STEP)
                        && said.send(step.to_owned()).is_err()
                    {
                        return;
                    }
                }
            });
            let mut at = "the start".to_owned();
            let mut deadline = std::time::Instant::now() + HANG_GUARD;
            loop {
                match heard.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
                    Ok(step) => {
                        at = step;
                        deadline = std::time::Instant::now() + HANG_GUARD;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("hang guard: the test stalled at {at}");
                    }
                }
            }
            let status = test_child::wait(&mut child, deadline);
            assert!(status.success() && at == "done", "the test's child: {status}, last at {at}");
            return;
        };
        // Only a child this test started goes on: a test runner that
        // inherited the variable isn't one.
        let mut expected = vars(&scratch);
        expected.insert(invocation.marker.into(), std::env::var_os(invocation.marker).unwrap());
        let started = std::env::vars_os().collect::<std::collections::BTreeMap<_, _>>() == expected && std::env::current_dir().is_ok_and(|cwd| cwd == scratch);
        assert!(started, "{scratch:?}: not a child this test started");
        let step = |name: &str| println!("{STEP}{name}");
        step("the setup");
        let Some(setup) = Pruning::with_retention() else {
            step("done");
            return;
        };
        let previous: Vec<_> = (0..=KEEP)
            .map(|i| {
                step(&format!("saving undo backup {}", i + 1));
                setup.seed_one(i)
            })
            .collect();
        let path = previous[0].clone();
        let replaced = setup.base.path().join("previous");
        PRUNE_HOOK.with_borrow_mut(|hook| {
            let path = path.clone();
            *hook = Some(Box::new(move |step, candidate| {
                if step == PruneIo::Open && candidate == path {
                    std::fs::rename(&path, &replaced).unwrap();
                    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
                    // SAFETY: the name is NUL-terminated and belongs to this test.
                    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
                }
            }));
        });
        step("the import that meets the FIFO");
        let current = setup.import();
        assert!(path.symlink_metadata().unwrap().file_type().is_fifo());
        setup.assert_pruned(&previous[1..], &current);
        step("the import after it");
        setup.import();
        step("done");
    }

    #[test]
    fn prune_returns_a_file_stranded_in_staging_without_replacing_its_name() {
        use std::os::unix::fs::DirBuilderExt as _;
        let Some(setup) = Pruning::with_retention() else { return };
        let previous = setup.seed(KEEP);
        let removed_salt = inspect(&previous[0]).unwrap().sealed.unwrap().salt;
        let unrelated = setup.dir.join(".olo-prune-abcdefghijkl");
        std::fs::DirBuilder::new().mode(0o700).create(&unrelated).unwrap();
        let personal = unrelated.join("personal.olo-backup");
        std::fs::write(&personal, b"personal archive").unwrap();
        let name = previous[KEEP - 1].file_name().unwrap();
        let (stage, _private) = prune_stage(&setup.dir, setup.dir.metadata().unwrap().ino(), name.to_str().unwrap()).unwrap();
        let stranded = stage.join(name);
        std::fs::copy(&setup.incoming, &stranded).unwrap();
        let bytes = std::fs::read(&stranded).unwrap();
        let original = setup.dir.join(name);
        let original_bytes = std::fs::read(&original).unwrap();
        let returned = original.with_file_name(format!("{} 2.olo-backup", original.file_stem().unwrap().to_str().unwrap()));
        let current = setup.import();
        assert_eq!(std::fs::read(returned).unwrap(), bytes);
        assert_eq!(std::fs::read(original).unwrap(), original_bytes);
        assert_eq!(std::fs::read(&personal).expect("unrelated staging lookalike was moved"), b"personal archive");
        assert!(!stage.exists());
        setup.assert_pruned(&previous, &current);
        assert!(setup.keys.lookup(&backup_key_attrs(&removed_salt)).unwrap().is_some());
    }

    #[test]
    fn prune_keeps_an_undo_recoverable_while_its_stage_is_read_only() {
        let Some(setup) = Pruning::with_retention() else { return };
        let previous = setup.seed(KEEP);
        let original = &previous[0];
        let name = original.file_name().unwrap().to_str().unwrap();
        let (stage, _private) = prune_stage(&setup.dir, setup.dir.metadata().unwrap().ino(), name).unwrap();
        let stranded = stage.join(name);
        std::fs::copy(original, &stranded).unwrap();
        let stranded_id = stranded.metadata().unwrap().ino();
        std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o500)).unwrap();
        let before_refusal = setup.keys.items.lock().unwrap().len();
        let files = Faulty::new(vec![("clock.json", Fault::Write)]);
        let mut here = setup.here();
        here.files = &files;
        refused(import(&setup.roots, &setup.incoming, None, &here, &|_, _| {}, &setup.cancel), "refusal beside an unsafe stage");
        let after_refusal = setup.keys.items.lock().unwrap().len();
        let (current, log) = logged(|| setup.import());
        let kept_original = original.is_file();
        assert!(stranded.is_file());
        std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o700)).unwrap();
        let next = setup.import();
        let mut paths = std::fs::read_dir(&setup.dir).unwrap().map(|entry| entry.unwrap().path());
        let returned = paths.find(|path| path.metadata().unwrap().ino() == stranded_id).expect("the stranded undo was not returned");
        assert!(!stage.exists());
        assert!(current.is_file() && next.is_file());
        import(&setup.roots, &returned, None, &setup.here(), &|_, _| {}, &setup.cancel).expect("the recovered undo lost its key");
        assert_eq!(std::fs::read(setup.roots[0].1.join("clock.json")).unwrap(), b"before");
        assert!(kept_original, "pruning continued while staging was unsafe");
        assert_eq!(after_refusal, before_refusal + 1, "refusal dropped a key while staging was unsafe");
        assert!(log.contains(&format!("couldn't recover interrupted pruning in {}", setup.dir.display())), "{log}");
    }

    #[test]
    fn a_recovered_undo_with_a_sync_error_logs_the_backups_path() {
        let (base, _) = dirs("sync-recovery");
        let backups = base.path().join("backups");
        let moved = base.path().join("moved-backups");
        std::fs::create_dir(&backups).unwrap();
        let held = open_root(&backups, false).unwrap();
        std::fs::rename(&backups, &moved).unwrap();
        std::fs::create_dir(&backups).unwrap();
        let stage = base.path().join("staging");
        let name = "old.olo-backup";
        let staged = stage.join(name);
        write_atomic(&staged, b"undo", 0o600).unwrap();
        let wanted = stage_contents(&held).join(name);
        let permissions = |mode| std::fs::set_permissions(&moved, std::fs::Permissions::from_mode(mode)).unwrap();
        permissions(0o300);
        let probe = File::open(&moved);
        let (returned, log) = logged(|| return_staged(&staged, &wanted, &stage, &backups));
        permissions(0o700);
        returned.unwrap();
        assert_eq!(std::fs::read(moved.join(name)).unwrap(), b"undo");
        assert!(!backups.join(name).exists());
        if let Err(e) = probe {
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            assert!(log.contains(&format!("saved {}, but its folder couldn't be synced", backups.join(name).display())) && !log.contains("/proc/self/fd/"), "{log}");
        } else {
            println!("mode 0300 still allows this user to read the backups folder");
        }
    }

    /// The check box for all of a list's parts: checked with all of them
    /// in, a dash with some, empty with none (or none to choose).
    #[test]
    fn all_of_a_list_in_one_box() {
        let parts: Vec<String> = ["Mail", "Terminal", "Deskbar"].map(String::from).to_vec();
        let mut choice = Choice::selected(parts.iter().cloned());
        assert_eq!(all_marked(&parts, &choice), (true, false));
        choice.set("Mail", false);
        assert_eq!(all_marked(&parts, &choice), (false, true));
        for p in &parts {
            choice.set(p, false);
        }
        assert_eq!(all_marked(&parts, &choice), (false, false));
        assert_eq!(all_marked(&[], &Choice::all()), (false, false));
    }

    /// What a test's keyring keeps: each item by its attributes, with its
    /// label and secret.
    type Items = HashMap<Vec<(String, String)>, (String, Vec<u8>)>;

    /// A keyring of the test's own.
    #[derive(Default)]
    struct Memory {
        items: Mutex<Items>,
        missing: Mutex<Option<(secrets::Kept, usize)>>,
        unavailable: Mutex<Option<usize>>,
        error_after_store: AtomicBool,
        fail_readback: AtomicBool,
        /// Items whose next write is stored and then reported as failed,
        /// with the read after it failing too.
        unconfirmed: Mutex<Vec<secrets::Kept>>,
        /// Token Manager's key: the next write of it refused, unwritten
        /// (and with `fail_readback`, the read after it failing too).
        refuse_pool_put: AtomicBool,
        refuse_passwords_put: AtomicBool,
        /// Token Manager's key: another program's value (None: none) put
        /// in as Backup writes it, before the keyring compares.
        writer: Mutex<Option<Option<Vec<u8>>>>,
        /// The text of every error, where set: a service's own, which
        /// Backup never says or logs.
        diagnostic: Mutex<Option<String>>,
    }

    fn key_of(attrs: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut k: Vec<(String, String)> = attrs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        k.sort();
        k
    }

    impl Keyring for Memory {
        fn available(&self) -> bool {
            let mut missed = self.unavailable.lock().unwrap();
            if let Some(n) = missed.as_mut() {
                if *n == 0 {
                    *missed = None;
                    return false;
                }
                *n -= 1;
            }
            true
        }
        fn lookup(&self, attributes: &[(&str, &str)]) -> Result<Option<Vec<u8>>, String> {
            let mut missed = self.missing.lock().unwrap();
            if let Some((k, n)) = missed.as_mut()
                && key_of(k.attributes) == key_of(attributes)
            {
                if *n == 0 {
                    *missed = None;
                    return Ok(None);
                }
                *n -= 1;
            }
            Ok(self.items.lock().unwrap().get(&key_of(attributes)).map(|(_, v)| v.clone()))
        }
        fn find(&self, attributes: &[(&str, &str)]) -> Result<Option<Vec<u8>>, String> {
            if !self.available() {
                return Err(self.err("there is no keyring"));
            }
            self.lookup(attributes)
        }
        /// As `olo_system::secrets::put`: nothing written where the value is
        /// there already, or where it isn't `expected`.
        fn put_secret(&self, label: &str, attributes: &[(&str, &str)], expected: Option<&[u8]>, secret: &[u8]) -> Result<(), String> {
            if attributes == secrets::PASSWORDS_KEY.attributes && self.refuse_passwords_put.swap(false, Ordering::SeqCst) {
                return Err(self.err("refused"));
            }
            let pool = attributes == secrets::POOL_KEY.attributes;
            if pool && self.refuse_pool_put.swap(false, Ordering::SeqCst) {
                if self.fail_readback.swap(false, Ordering::Relaxed) {
                    *self.unavailable.lock().unwrap() = Some(0);
                }
                return Err(self.err("refused"));
            }
            if pool && let Some(theirs) = self.writer.lock().unwrap().take() {
                let mut items = self.items.lock().unwrap();
                match theirs {
                    Some(v) => items.insert(key_of(attributes), (label.into(), v)),
                    None => items.remove(&key_of(attributes)),
                };
            }
            let now = self.items.lock().unwrap().get(&key_of(attributes)).map(|(_, v)| v.clone());
            if now.as_deref() == Some(secret) {
                return Ok(());
            }
            if now.as_deref() != expected {
                return Err(self.err("the matching keyring item changed"));
            }
            self.items.lock().unwrap().insert(key_of(attributes), (label.into(), secret.to_vec()));
            let mut unconfirmed = self.unconfirmed.lock().unwrap();
            if let Some(i) = unconfirmed.iter().position(|k| k.attributes == attributes) {
                unconfirmed.remove(i);
                *self.unavailable.lock().unwrap() = Some(0);
                return Err(self.err("refused"));
            }
            drop(unconfirmed);
            if (attributes == secrets::POOL_KEY.attributes || attributes == secrets::GITHUB.attributes || attributes == secrets::PASSWORDS_KEY.attributes)
                && self.error_after_store.swap(false, Ordering::Relaxed)
            {
                if self.fail_readback.swap(false, Ordering::Relaxed) {
                    *self.unavailable.lock().unwrap() = Some(0);
                }
                return Err(self.err("refused"));
            }
            Ok(())
        }
        fn delete(&self, attributes: &[(&str, &str)]) -> Result<(), String> {
            self.items.lock().unwrap().remove(&key_of(attributes));
            Ok(())
        }
    }

    impl Memory {
        fn err(&self, ours: &str) -> String {
            self.diagnostic.lock().unwrap().clone().unwrap_or_else(|| ours.into())
        }
        fn get(&self, k: secrets::Kept) -> Option<Vec<u8>> {
            self.lookup(k.attributes).unwrap()
        }
        /// `k` set to `v`, whatever it held.
        fn put(&self, k: secrets::Kept, v: &[u8]) {
            self.items.lock().unwrap().insert(key_of(k.attributes), (k.label.into(), v.to_vec()));
        }
    }

    /// No keyring at all (as with none on the bus).
    struct None_;

    impl Keyring for None_ {
        fn available(&self) -> bool {
            false
        }
        fn lookup(&self, _: &[(&str, &str)]) -> Result<Option<Vec<u8>>, String> {
            Ok(None)
        }
        fn find(&self, _: &[(&str, &str)]) -> Result<Option<Vec<u8>>, String> {
            Err("there is no keyring".into())
        }
        fn put_secret(&self, _: &str, _: &[(&str, &str)], _: Option<&[u8]>, _: &[u8]) -> Result<(), String> {
            Err("there is no keyring".into())
        }
        fn delete(&self, _: &[(&str, &str)]) -> Result<(), String> {
            Ok(())
        }
    }

    fn dirs(tag: &str) -> (tempfile::TempDir, Vec<(&'static str, PathBuf)>) {
        let base = test_dir::new(&format!("olo-backup-{tag}-"));
        let roots = vec![("config", base.path().join("config")), ("state", base.path().join("state"))];
        (base, roots)
    }

    /// No GPU tuning kept.
    pub(super) struct NoSystem;

    impl System for NoSystem {
        fn now(&self) -> jiff::Zoned {
            "2026-12-17T14:30:12[UTC]".parse().unwrap()
        }
        fn tuning(&self) -> io::Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn set_tuning(&self, _: &Tuning) -> Result<(), String> {
            Err("not here".into())
        }
    }

    /// GPU tuning of the test's own, and what was set.
    #[derive(Default)]
    struct Tuned(Mutex<Option<Vec<u8>>>, Mutex<Vec<Tuning>>);

    impl System for Tuned {
        fn tuning(&self) -> io::Result<Option<Vec<u8>>> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn set_tuning(&self, tuning: &Tuning) -> Result<(), String> {
            *self.0.lock().unwrap() = Some(serde_json::to_vec(tuning).unwrap());
            self.1.lock().unwrap().push(tuning.clone());
            Ok(())
        }
    }

    /// No NetworkManager.
    struct NoNets;

    impl Networks for NoNets {
        fn saved(&self) -> Result<(Vec<SavedWifi>, Vec<String>), String> {
            Err("no NetworkManager".into())
        }
        fn has(&self, _: &[u8]) -> Result<bool, String> {
            Err("no NetworkManager".into())
        }
        fn add(&self, _: &SavedWifi) -> Result<(), String> {
            Err("no NetworkManager".into())
        }
    }

    /// Saved networks of the test's own.
    #[derive(Default)]
    struct Nets(Mutex<Vec<SavedWifi>>, Vec<String>);

    impl Networks for Nets {
        fn saved(&self) -> Result<(Vec<SavedWifi>, Vec<String>), String> {
            Ok((self.0.lock().unwrap().clone(), self.1.clone()))
        }
        fn has(&self, ssid: &[u8]) -> Result<bool, String> {
            Ok(self.0.lock().unwrap().iter().any(|n| n.ssid == ssid))
        }
        fn add(&self, network: &SavedWifi) -> Result<(), String> {
            self.0.lock().unwrap().push(network.clone());
            Ok(())
        }
    }

    fn wifi(name: &str, psk: Option<&str>) -> SavedWifi {
        SavedWifi {
            id: name.into(),
            ssid: name.as_bytes().to_vec(),
            hidden: false,
            autoconnect: true,
            key_mgmt: if psk.is_some() { "wpa-psk".into() } else { String::new() },
            psk: psk.map(Into::into),
        }
    }

    /// This computer for a test: its keyring, no networks, `origin`.
    fn on<'a>(keyring: &'a dyn Keyring, origin: &Origin) -> Here<'a> {
        Here { system: &NoSystem, keyring, networks: &NoNets, files: &Disk, origin: origin.clone() }
    }

    fn here(home: &str, computer: &str) -> Origin {
        Origin { home: home.into(), computer: computer.into(), arch: "aarch64".into() }
    }

    fn words(w: &str) -> Seal {
        Seal::Passphrase(Zeroizing::new(w.into()))
    }

    #[test]
    fn import_keeps_files_outside_linked_destination_folders() {
        for late in [false, true] {
            let (base, roots) = dirs("linked-destination");
            let (_source, source) = dirs("linked-destination-source");
            let outside = base.path().join("outside");
            let link = roots[0].1.join("nested");
            let leaf = outside.join("terminal.json");
            let no = AtomicBool::new(false);
            let keys = Memory::default();
            let mut me = on(&keys, &here("/home/local", "local"));
            let archive = base.path().join("incoming.olo-backup");
            write_atomic(&source[0].1.join("nested/terminal.json"), b"incoming", 0o600).unwrap();
            write_atomic(&source[0].1.join("clock.json"), b"incoming", 0o600).unwrap();
            write_atomic(&roots[0].1.join("clock.json"), b"local", 0o600).unwrap();
            export(&source, &archive, &Seal::Open, &me, &|_, _| {}, &no).unwrap();
            if !late {
                std::fs::create_dir(&outside).unwrap();
                std::os::unix::fs::symlink(&outside, &link).unwrap();
            }
            let files = Faulty::new(vec![]).meanwhile(|path, _| {
                if late && path.is_some_and(|p| p.ends_with("clock.json")) {
                    std::os::unix::fs::symlink(&outside, &link).unwrap();
                    write_atomic(&leaf, b"outside", 0o600).unwrap();
                }
            });
            me.files = &files;
            let result = import(&roots, &archive, None, &me, &|_, _| {}, &no);
            if late {
                assert_eq!(std::fs::read(&leaf).unwrap(), b"outside");
            } else {
                assert!(!leaf.exists());
            }
            assert!(result.is_err());
            assert!(link.is_symlink());
        }
    }

    #[test]
    fn backups_leave_the_passwords_lock_inode_alone() {
        let (base, roots) = dirs("passwords-lock");
        let lock = roots[0].1.join("passwords.lock");
        write_atomic(&lock, b"local lock", 0o600).unwrap();
        let held = File::open(&lock).unwrap();
        let no = AtomicBool::new(false);
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        let mut m = export(&roots, &base.path().join("new.olo-backup"), &Seal::Open, &me, &|_, _| {}, &no).unwrap();
        let omitted = m.files.iter().all(|f| f.path != "config/passwords.lock");
        m.files = vec![FileEntry { path: "config/passwords.lock".into(), size: 8 }, FileEntry { path: "config/clock.json".into(), size: 8 }];
        let old = base.path().join("old.olo-backup");
        let mut archive = tar::Builder::new(zstd::Encoder::new(File::create(&old).unwrap(), 1).unwrap());
        append(&mut archive, MANIFEST, &serde_json::to_vec(&m).unwrap(), 0o644).unwrap();
        for f in &m.files {
            append(&mut archive, &f.path, b"incoming", 0o600).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
        import(&roots, &old, None, &me, &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(roots[0].1.join("clock.json")).unwrap(), b"incoming");
        assert_eq!((omitted, lock.metadata().unwrap().ino(), std::fs::read(&lock).unwrap()), (true, held.metadata().unwrap().ino(), b"local lock".to_vec()));
    }

    /// Remote Desktop's settings are one part with its password, and
    /// what the service keeps of this computer (its TLS key, its NLA
    /// secret, its connections) never leaves it nor comes in from a
    /// backup, an older one holding them too. Carried, another
    /// computer's certificate would stand in for this one's and every
    /// device that saved its fingerprint would be told it changed.
    #[test]
    fn remote_desktops_settings_come_along_and_its_keys_stay() {
        let (base, roots) = dirs("remote-desktop");
        let kept = roots[1].1.join("remote-desktop");
        write_atomic(&roots[0].1.join("remote-desktop.json"), b"{\"enabled\":true}", 0o600).unwrap();
        for (file, bytes) in [("cert.pem", "local cert"), ("key.pem", "local key"), ("recent.json", "{}"), ("seen", "1"), ("sound.json", "{}")] {
            write_atomic(&kept.join(file), bytes.as_bytes(), 0o600).unwrap();
        }
        let no = AtomicBool::new(false);
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        let parts: Vec<String> = parts_here(&roots, &NoSystem).into_iter().filter(|p| p.0.eq_ignore_ascii_case("Remote Desktop")).map(|p| format!("{} {}", p.0, p.1)).collect();
        assert_eq!(parts, ["Remote Desktop 1"], "the settings, in the password's part");
        let only = Choice::only(&["Remote Desktop".into()], &parts_here(&roots, &NoSystem).into_iter().map(|p| p.0).collect::<Vec<_>>()).unwrap();
        let mut m = export_only(&roots, &base.path().join("new.olo-backup"), &Seal::Open, &me, &only, &|_, _| {}, &no).unwrap();
        let files: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(files, ["config/remote-desktop.json"]);
        // A backup that holds them (made before they were left out).
        m.files = ["config/remote-desktop.json", "state/remote-desktop/key.pem", "state/remote-desktop/nla"].map(|path| FileEntry { path: path.into(), size: 8 }).into();
        let old = base.path().join("old.olo-backup");
        let mut archive = tar::Builder::new(zstd::Encoder::new(File::create(&old).unwrap(), 1).unwrap());
        append(&mut archive, MANIFEST, &serde_json::to_vec(&m).unwrap(), 0o644).unwrap();
        for f in &m.files {
            append(&mut archive, &f.path, b"incoming", 0o600).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
        import(&roots, &old, None, &me, &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(roots[0].1.join("remote-desktop.json")).unwrap(), b"incoming");
        assert_eq!((std::fs::read(kept.join("key.pem")).unwrap(), kept.join("nla").exists()), (b"local key".to_vec(), false));
    }

    #[test]
    fn a_failed_passwords_import_leaves_vault_and_key_matched() {
        let (base, roots) = dirs("passwords-pair");
        let (_source, source) = dirs("passwords-pair-source");
        let archive = base.path().join("incoming.olo-backup");
        let no = AtomicBool::new(false);
        let their_keys = Memory::default();
        their_keys.put(secrets::PASSWORDS_KEY, b"incoming key");
        write_atomic(&source[0].1.join("passwords.vault"), b"incoming vault", 0o600).unwrap();
        write_atomic(&source[0].1.join("terminal.json"), b"incoming", 0o600).unwrap();
        export(&source, &archive, &words("pw"), &on(&their_keys, &here("/home/other", "other")), &|_, _| {}, &no).unwrap();
        let vault = roots[0].1.join("passwords.vault");
        let mut observed = Vec::new();
        let mut kept_undo = false;
        for failed_file in [Some("terminal.json"), None, Some("passwords.vault")] {
            let keys = Memory::default();
            keys.put(secrets::PASSWORDS_KEY, b"local key");
            keys.refuse_passwords_put.store(failed_file.is_none(), Ordering::Relaxed);
            write_atomic(&vault, b"local vault", 0o600).unwrap();
            let terminal: &[u8] = if failed_file.is_none() { b"incoming" } else { b"local" };
            write_atomic(&roots[0].1.join("terminal.json"), terminal, 0o600).unwrap();
            let files = Faulty::new(failed_file.into_iter().map(|f| (f, Fault::Write)).collect());
            let mut me = on(&keys, &here("/home/local", "local"));
            me.files = &files;
            let result = import(&roots, &archive, Some("pw"), &me, &|_, _| {}, &no);
            if failed_file.is_none() {
                kept_undo = matches!(result, Err(ImportError::Left(left)) if left.undo.as_ref().is_some_and(|path| path.is_file()));
            }
            observed.push((std::fs::read(&vault).unwrap(), keys.get(secrets::PASSWORDS_KEY).unwrap()));
        }
        assert_eq!(observed, vec![(b"local vault".to_vec(), b"local key".to_vec()); 3]);
        assert!(kept_undo, "a failed key write must leave an undo even when the ordinary settings were already current");
    }

    fn passwords_restore_input(tag: &str) -> (tempfile::TempDir, Vec<(&'static str, PathBuf)>, PathBuf) {
        let (base, roots) = dirs(tag);
        let (_source, source) = dirs("passwords-restore-source");
        let archive = base.path().join("incoming.olo-backup");
        let keys = Memory::default();
        keys.put(secrets::PASSWORDS_KEY, b"incoming key");
        write_atomic(&source[0].1.join("passwords.vault"), b"incoming vault", 0o600).unwrap();
        export(&source, &archive, &words("pw"), &on(&keys, &here("/home/other", "other")), &|_, _| {}, &AtomicBool::new(false)).unwrap();
        (base, roots, archive)
    }

    #[test]
    fn passwords_releases_its_store_lock_before_applying_power_settings() {
        struct Power<'a> {
            root: &'a Path,
            plan: Option<Vec<u8>>,
            checked: AtomicBool,
        }
        impl System for Power<'_> {
            fn tuning(&self) -> io::Result<Option<Vec<u8>>> {
                Ok(self.plan.clone())
            }
            fn set_tuning(&self, _: &Tuning) -> Result<(), String> {
                self.checked.store(passwords_lock(&Disk, self.root, &self.root.join("passwords.lock")).is_ok(), Ordering::Relaxed);
                Ok(())
            }
        }
        let (base, roots) = dirs("passwords-power-lock");
        let (_src, source) = dirs("passwords-power-source");
        let root = &roots[0].1;
        let keys = Memory::default();
        keys.put(secrets::PASSWORDS_KEY, b"the key");
        write_atomic(&source[0].1.join("passwords.vault"), b"the vault", 0o600).unwrap();
        let mut plan = Tuning::default();
        plan.plan.chosen.insert("balanced/0000:01:00.0".into(), "cooler".into());
        let power = Power { root, plan: Some(serde_json::to_vec(&plan).unwrap()), checked: AtomicBool::new(false) };
        let archive = base.path().join("incoming.olo-backup");
        let no = AtomicBool::new(false);
        let mut me = on(&keys, &here("/home/local", "local"));
        me.system = &power;
        export(&source, &archive, &words("pw"), &me, &|_, _| {}, &no).unwrap();
        let installing = AtomicBool::new(false);
        let files = Faulty::new(vec![]).meanwhile(|path, _| {
            if path.is_some_and(|p| p.ends_with("passwords.vault")) {
                let busy = passwords_lock(&Disk, root, &root.join("passwords.lock")).is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock);
                installing.store(busy, Ordering::Relaxed);
            }
        });
        let power = Power { root, plan: None, checked: AtomicBool::new(false) };
        me.system = &power;
        me.files = &files;
        import(&roots, &archive, Some("pw"), &me, &|_, _| {}, &no).unwrap();
        assert!(installing.load(Ordering::Relaxed), "Passwords could open its store during installation");
        assert!(power.checked.load(Ordering::Relaxed), "Passwords was still locked while applying the power settings");
    }

    #[test]
    fn passwords_rollback_reports_the_vault_left_behind() {
        let mut outcomes = Vec::new();
        for existing in [true, false] {
            let (_base, roots, archive) = passwords_restore_input("passwords-rollback");
            let vault = roots[0].1.join("passwords.vault");
            let keys = Memory::default();
            if existing {
                keys.put(secrets::PASSWORDS_KEY, b"local key");
                write_atomic(&vault, b"local vault", 0o600).unwrap();
            }
            keys.refuse_passwords_put.store(true, Ordering::Relaxed);
            let files = Faulty::new(vec![("passwords.vault", if existing { Fault::WriteAfter(1) } else { Fault::Remove })]);
            let mut me = on(&keys, &here("/home/local", "local"));
            me.files = &files;
            let left = left(import(&roots, &archive, Some("pw"), &me, &|_, _| {}, &AtomicBool::new(false)), "vault rollback failed");
            assert_eq!(std::fs::read(&vault).unwrap(), b"incoming vault");
            assert_eq!(keys.get(secrets::PASSWORDS_KEY), existing.then(|| b"local key".to_vec()));
            assert!(left.undo.as_ref().is_some_and(|path| path.is_file()));
            outcomes.push((left.written, left.new_here, left.undo_files, left.failed.contains(vault.to_str().unwrap())));
        }
        assert_eq!(outcomes, [(1, 0, 1, true), (1, 1, 0, true)]);
    }

    #[test]
    fn passwords_unconfirmed_key_write_names_the_undo_that_restores_the_pair() {
        let (_base, roots, archive) = passwords_restore_input("passwords-key-readback");
        let vault = roots[0].1.join("passwords.vault");
        write_atomic(&vault, b"local vault", 0o600).unwrap();
        let keys = Memory::default();
        keys.put(secrets::PASSWORDS_KEY, b"local key");
        keys.error_after_store.store(true, Ordering::Relaxed);
        keys.fail_readback.store(true, Ordering::Relaxed);
        let me = on(&keys, &here("/home/local", "local"));
        let no = AtomicBool::new(false);
        let left = left(import(&roots, &archive, Some("pw"), &me, &|_, _| {}, &no), "key write with no readback");
        let undo = left.undo.as_ref().unwrap();
        assert!(left.failed.contains("Backup couldn’t check whether the value changed") && left.failed.contains(undo.to_str().unwrap()), "{}", left.failed);
        assert_eq!((left.written, left.new_here), (0, 0));
        assert_eq!(std::fs::read(&vault).unwrap(), b"local vault");
        assert_eq!(keys.get(secrets::PASSWORDS_KEY).unwrap(), b"incoming key");
        import(&roots, undo, None, &me, &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(&vault).unwrap(), b"local vault");
        assert_eq!(keys.get(secrets::PASSWORDS_KEY).unwrap(), b"local key");
    }

    #[test]
    fn passwords_keeps_no_undo_when_the_key_wasnt_written_and_the_vault_was_put_back() {
        let (_base, roots, archive) = passwords_restore_input("passwords-key-moved");
        let vault = roots[0].1.join("passwords.vault");
        write_atomic(&vault, b"local vault", 0o600).unwrap();
        let keys = Memory::default();
        keys.put(secrets::PASSWORDS_KEY, b"incoming key");
        let files = Faulty::new(vec![]).meanwhile(|path, n| {
            if n == 0 && path.is_some_and(|p| p.ends_with("passwords.vault")) {
                keys.put(secrets::PASSWORDS_KEY, b"another key");
            }
        });
        let mut me = on(&keys, &here("/home/local", "local"));
        me.files = &files;
        let result = import(&roots, &archive, Some("pw"), &me, &|_, _| {}, &AtomicBool::new(false));
        assert_eq!(std::fs::read(&vault).unwrap(), b"local vault");
        assert_eq!(keys.get(secrets::PASSWORDS_KEY).unwrap(), b"another key");
        let why = refused(result, "Passwords key changed without a write from Backup");
        assert!(why.contains(olo_kit::words::tr("Backup couldn’t confirm that the Passwords key in the login keyring was still the same.")), "{why}");
        assert_eq!(std::fs::read_dir(backups_dir(&roots).unwrap()).unwrap().count(), 0);
    }

    #[test]
    fn passwords_checks_the_keyring_before_creating_its_lock_file() {
        let (_base, roots, archive) = passwords_restore_input("passwords-lock-after-keyring");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        for reason in [olo_kit::words::tr("The login keyring isn’t running."), "private service diagnostic"] {
            *keys.diagnostic.lock().unwrap() = Some(reason.into());
            *keys.unavailable.lock().unwrap() = Some(0);
            let (result, log) = logged(|| import(&roots, &archive, Some("pw"), &me, &|_, _| {}, &AtomicBool::new(false)));
            let why = refused(result, "Passwords keyring unavailable");
            assert!(why.contains("Passwords"), "{why}");
            if reason == "private service diagnostic" {
                assert!(!why.contains(reason) && !log.contains(reason));
            } else {
                assert!(why.contains(reason), "{why}");
            }
        }
        assert!(!roots[0].1.exists(), "a refused keyring check created the settings folder");
    }

    #[test]
    fn only_keeps_the_parts_listed_before_export_or_import() {
        let (base, source) = dirs("late-part-source");
        let (_destination, roots) = dirs("late-part-destination");
        let no = AtomicBool::new(false);
        let keys = Memory::default();
        let here = on(&keys, &here("/home/local", "local"));
        write_atomic(&source[0].1.join("terminal.json"), b"terminal", 0o600).unwrap();
        let source_parts: Vec<_> = parts_here(&source, &NoSystem).into_iter().map(|part| part.0).collect();
        let export_choice = Choice::only(&["Terminal".into()], &source_parts).unwrap();
        let archive = base.path().join("source.olo-backup");
        let manifest = export(&source, &archive, &words("pw"), &here, &|_, _| {}, &no).unwrap();
        let import_parts: Vec<_> = manifest.parts().into_iter().map(|part| part.0).collect();
        let import_choice = Choice::only(&["Terminal".into()], &import_parts).unwrap();
        write_atomic(&source[0].1.join("late-part.json"), b"extra", 0o600).unwrap();
        export(&source, &archive, &words("pw"), &here, &|_, _| {}, &no).unwrap();
        import_only(&roots, &archive, Some("pw"), &here, &import_choice, &|_, _| {}, &no).unwrap();
        let filtered = base.path().join("filtered.olo-backup");
        let manifest = export_only(&source, &filtered, &words("pw"), &here, &export_choice, &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(roots[0].1.join("terminal.json")).unwrap(), b"terminal");
        assert_eq!((roots[0].1.join("late-part.json").exists(), manifest.files.len()), (false, 1));
    }

    #[test]
    fn only_distinguishes_parts_differing_by_case() {
        let cases = ["Terminal".to_owned(), "TERMINAL".to_owned()];
        for wanted in &cases {
            let choice = Choice::only(std::slice::from_ref(wanted), &cases).unwrap();
            for part in &cases {
                assert_eq!(choice.has(part), part == wanted);
            }
        }
        assert!(Choice::only(&["terMinal".into()], &cases).is_err());
    }

    #[test]
    fn only_prefers_an_exact_display_name_over_a_folded_match() {
        let parts = ["TOKEN MANAGER".to_owned(), secrets::POOL_KEY.what.to_owned()];
        let choice = Choice::only(&["Token Manager".into()], &parts).unwrap();
        assert!(choice.has(secrets::POOL_KEY.what));
        assert!(!choice.has("TOKEN MANAGER"));
        let choice = Choice::only(&["TOKEN MANAGER".into()], &parts).unwrap();
        assert!(choice.has("TOKEN MANAGER"));
        assert!(!choice.has(secrets::POOL_KEY.what));
        assert!(Choice::only(&["token manager".into()], &parts).is_err());
    }

    #[test]
    fn import_and_export_leave_existing_partial_files_alone() {
        use std::{fs, os::unix::fs::PermissionsExt};
        for linked in [true, false] {
            let (base, roots) = dirs("partial");
            let (_src, source) = dirs("partial-source");
            let archive = base.path().join("local.olo-backup");
            let settings = roots[0].1.join("terminal.json");
            let original = base.path().join("original");
            let occupied = [base.path().join(".local.olo-backup.partial"), roots[0].1.join(".terminal.json.partial")];
            write_atomic(&source[0].1.join("terminal.json"), b"incoming", 0o640).unwrap();
            write_atomic(&original, b"keep", 0o600).unwrap();
            fs::create_dir_all(&roots[0].1).unwrap();
            for path in &occupied {
                if linked {
                    fs::hard_link(&original, path).unwrap();
                } else {
                    fs::copy(&original, path).unwrap();
                }
            }
            let keys = Memory::default();
            let me = on(&keys, &here("/home/sam", "Blue"));
            let no = AtomicBool::new(false);
            export(&source, &archive, &Seal::Open, &me, &|_, _| {}, &no).unwrap();
            assert_eq!(archive.metadata().unwrap().mode() & 0o777, 0o600);
            import(&roots, &archive, None, &me, &|_, _| {}, &no).unwrap();
            assert_eq!(fs::read(&settings).unwrap(), b"incoming");
            assert_eq!(fs::metadata(&settings).unwrap().permissions().mode() & 0o777, 0o640);
            for path in occupied.iter().chain([&original]) {
                assert_eq!(fs::read(path).unwrap(), b"keep");
                assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
            }
        }
    }

    #[test]
    fn cancelled_and_failed_exports_keep_the_destination_and_discard_the_draft_and_key() {
        use std::fs;
        let (base, roots) = dirs("cancel");
        let folder = base.path().join("out");
        let archive = folder.join("saved.olo-backup");
        write_atomic(&roots[0].1.join("terminal.json"), b"incoming", 0o600).unwrap();
        write_atomic(&archive, b"original", 0o600).unwrap();
        let keys = Memory::default();
        let me = on(&keys, &here("/home/sam", "Blue"));
        let cancel = AtomicBool::new(false);
        let stop = |_, _| cancel.store(true, Ordering::Relaxed);
        assert!(export(&roots, &archive, &Seal::Keyring, &me, &stop, &cancel).is_err());
        assert_eq!(fs::read(&archive).unwrap(), b"original");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        assert!(keys.items.lock().unwrap().is_empty());

        cancel.store(false, Ordering::Relaxed);
        let occupied = folder.join("occupied");
        fs::create_dir(&occupied).unwrap();
        assert!(export(&roots, &occupied, &Seal::Keyring, &me, &|_, _| {}, &cancel).is_err());
        assert!(occupied.is_dir());
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
        assert!(keys.items.lock().unwrap().is_empty());
    }

    #[test]
    fn a_late_disk_error_warns_the_exporter_and_keeps_the_published_copy_usable() {
        struct LateError;
        impl Files for LateError {
            fn sync_parent(&self, _: &Path) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
        }

        let (base, roots) = dirs("late-write");
        let current = roots[0].1.join("terminal.json");
        let keys = Memory::default();
        let local = on(&keys, &here("/home/sam", "local"));
        let disk = Here { files: &LateError, ..on(&keys, &local.origin) };
        let no = AtomicBool::new(false);
        let path = base.path().join("Settings.olo-backup");
        write_atomic(&current, b"before", 0o600).unwrap();
        let result = export(&roots, &path, &Seal::Keyring, &disk, &|_, _| {}, &no).unwrap();
        assert_eq!(result.skipped.len(), 1, "the disk reported a failure after the rename");
        let copy = base.path().join("external.olo-backup");
        std::fs::copy(&path, &copy).unwrap();
        write_atomic(&current, b"after", 0o600).unwrap();
        import(&roots, &copy, None, &local, &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(current).unwrap(), b"before");
    }

    #[test]
    fn local_dates_backup_name_and_preview_match() {
        crate::test_language::in_language("ja", || {
            let (base, roots) = dirs("label");
            let memory = Memory::default();
            let file = base.path().join("Amber.olo-backup");
            let no = AtomicBool::new(false);
            olo_kit::clock::set_twenty_four_hour(true);
            let mut manifest = export(&roots, &file, &Seal::Keyring, &on(&memory, &here("/home/sam", "Blue")), &|_, _| {}, &no).unwrap();
            let items = memory.items.lock().unwrap();
            let label = &items.values().next().unwrap().0;
            assert!(label.contains(&manifest.created_text()), "{label}");
            manifest.created = "2026-11-14T15:21:00Z".into();
            assert_eq!(manifest.created_text(), "2026年11月14日 15:21");
            let name = suggested_name();
            assert!(name.starts_with("Olo設定バックアップ ") && name.ends_with(".olo-backup"), "{name}");
        });
    }

    #[test]
    fn pager_layout_returns_with_the_desktop_backup() {
        use olo_protocol::deskbar::{DeskbarSettings, Measure, Widget};
        let (base, roots) = dirs("pager");
        let folder = &roots[0].1;
        std::fs::create_dir_all(folder).unwrap();
        let mut bar = DeskbarSettings { running_group: true, widgets: vec![Widget::new(1, Measure::Power), Widget::new(2, Measure::WorkspacePager)], ..Default::default() };
        let saved = bar.clone();
        let file = folder.join("app_server.json");
        let companion = folder.join("app_server.widgets.json");
        write_atomic(&companion, &serde_json::to_vec(&bar.pagers()).unwrap(), 0o600).unwrap();
        bar.pagers_omitted.0 = true;
        write_atomic(&file, &serde_json::to_vec(&serde_json::json!({"deskbar": bar})).unwrap(), 0o600).unwrap();
        let archive = base.path().join("desk.olo-backup");
        let no = AtomicBool::new(false);
        let ring = Memory::default();
        let me = here("/home/sam", "laptop");
        let saved_files = export(&roots, &archive, &Seal::Open, &on(&ring, &me), &|_, _| {}, &no).unwrap();
        assert_eq!(saved_files.files.len(), 2);
        assert_eq!(saved_files.groups().len(), 1);
        write_atomic(&file, b"{}", 0o600).unwrap();
        std::fs::remove_file(&companion).unwrap();
        import(&roots, &archive, None, &on(&ring, &me), &|_, _| {}, &no).unwrap();
        let mut restored: olo_protocol::Settings = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        restored.deskbar.put_pagers(serde_json::from_slice(&std::fs::read(companion).unwrap()).unwrap());
        assert_eq!(restored.deskbar, saved);
    }

    #[test]
    fn backup_refuses_overlapping_roots_before_export_or_import() {
        let (source, separate) = dirs("separate");
        let keyring = Memory::default();
        let here = on(&keyring, &here("/home/ben", "mac"));
        let no = AtomicBool::new(false);
        let incoming = source.path().join("incoming.olo-backup");
        for (_, root) in &separate {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join("ordinary.json"), b"foreign").unwrap();
        }
        export(&separate, &incoming, &Seal::Open, &here, &|_, _| {}, &no).unwrap();

        for (config, state) in [("shared", "shared"), ("shared", "alias"), ("shared", "shared/inner"), ("shared/inner", "shared"), ("shared", "alias/missing/inner")] {
            let (base, _) = dirs("overlap");
            let shared = base.path().join("shared");
            std::fs::create_dir(&shared).unwrap();
            std::os::unix::fs::symlink(&shared, base.path().join("alias")).unwrap();
            let roots = [("config", base.path().join(config)), ("state", base.path().join(state))];
            for (_, root) in &roots {
                if !root.ends_with("missing/inner") {
                    std::fs::create_dir_all(root).unwrap();
                    std::fs::write(root.join("ordinary.json"), b"local").unwrap();
                }
            }
            let outgoing = base.path().join("outgoing.olo-backup");
            assert!(export(&roots, &outgoing, &Seal::Open, &here, &|_, _| {}, &no).is_err(), "{config}, {state}");
            assert!(!outgoing.exists());
            assert!(import(&roots, &incoming, None, &here, &|_, _| {}, &no).is_err(), "{config}, {state}");
            assert!(!shared.join("missing").exists());
            for (_, root) in &roots {
                if root.exists() {
                    assert_eq!(std::fs::read(root.join("ordinary.json")).unwrap(), b"local");
                    assert!(!root.join("pool.lock").exists());
                    assert!(!root.join("backups").exists());
                }
            }
        }
    }

    #[test]
    fn the_parts_list_stops_before_walking_overlapping_roots() {
        struct Bind {
            at: PathBuf,
            source: PathBuf,
            walked: std::cell::Cell<bool>,
        }
        impl Lookup for Bind {
            fn identity(&self, path: &Path) -> io::Result<Identity> {
                if let Ok(tail) = path.strip_prefix(&self.at) { Disk.identity(&self.source.join(tail)) } else { Disk.identity(path) }
            }
            fn entries(&self, path: &Path) -> io::Result<std::fs::ReadDir> {
                self.walked.set(true);
                Disk.entries(path)
            }
        }

        let (base, _) = dirs("bind");
        let dir = base.path().canonicalize().unwrap();
        let bind = Bind { at: dir.join("alias"), source: dir.join("state"), walked: std::cell::Cell::new(false) };
        std::fs::create_dir(&bind.at).unwrap();
        std::fs::create_dir(&bind.source).unwrap();
        let mut roots = [("config", bind.at.join("olo")), ("state", bind.source.clone())];
        for existing in [false, true] {
            if existing {
                std::fs::create_dir(&roots[0].1).unwrap();
                std::fs::create_dir(bind.source.join("olo")).unwrap();
            }
            assert!(parts_with(&roots, &NoSystem, &bind).is_err());
            roots.reverse();
            assert!(parts_with(&roots, &NoSystem, &bind).is_err());
            roots.reverse();
        }
        let mut missing = [("config", bind.at.join("new/inner")), ("state", bind.source.join("new"))];
        assert!(parts_with(&missing, &NoSystem, &bind).is_err());
        assert!(!bind.walked.get());
        missing[1].1 = bind.source.join("newer");
        assert!(parts_with(&missing, &NoSystem, &bind).is_ok());
    }

    #[test]
    fn the_walk_detects_a_bind_below_the_state_root_and_refuses_lookup_errors() {
        struct Bind(PathBuf, PathBuf);
        impl Lookup for Bind {
            fn identity(&self, path: &Path) -> io::Result<Identity> {
                if path == self.0 { Disk.identity(&self.1) } else { Disk.identity(path) }
            }
        }
        let (base, roots) = dirs("deep-bind");
        let bound = roots[1].1.join("sub/olo");
        std::fs::create_dir_all(&roots[0].1).unwrap();
        std::fs::create_dir_all(&bound).unwrap();
        let bind = Bind(bound.clone(), roots[0].1.clone());
        assert!(parts_with(&roots, &NoSystem, &bind).is_err());
        assert!(parts_checked(&roots, &NoSystem).is_ok());

        let alias = base.path().join("alias");
        std::fs::create_dir(&alias).unwrap();
        let missing = [("config", alias.join("olo")), roots[1].clone()];
        let bind = Bind(bound.parent().unwrap().to_owned(), alias);
        assert!(parts_with(&missing, &NoSystem, &bind).is_err());
        assert!(parts_checked(&missing, &NoSystem).is_ok());

        let link = roots[0].1.join("pool-ca.key");
        std::os::unix::fs::symlink(&link, &link).unwrap();
        assert!(parts_checked(&roots, &NoSystem).unwrap_err().contains(link.to_str().unwrap()));
        let bad = [("config", link.clone()), roots[1].clone()];
        assert!(overlap(&bad).unwrap_err().to_string().contains(link.to_str().unwrap()));
    }

    #[test]
    fn dangling_protected_links_do_not_create_files_when_export_takes_the_lock() {
        let (base, roots) = dirs("dangling");
        let k = Memory::default();
        let here = on(&k, &here("/home/alice", "mac"));
        let no = AtomicBool::new(false);
        for (_, dir) in &roots {
            std::fs::create_dir_all(dir).unwrap();
        }
        let lock = roots[0].1.join("pool.lock");
        let outgoing = base.path().join("outgoing.olo-backup");
        for (link, dest) in [(lock.clone(), roots[1].1.join("ordinary.json")), (roots[0].1.join("pool-ca.key"), lock)] {
            std::os::unix::fs::symlink(&dest, &link).unwrap();
            let error = export(&roots, &outgoing, &Seal::Open, &here, &|_, _| {}, &no).unwrap_err();
            assert!(error.contains(link.to_str().unwrap()));
            assert!(!dest.exists());
            assert!(!outgoing.exists());
            std::fs::remove_file(link).unwrap();
        }
    }

    #[test]
    fn an_atomic_save_during_export_cannot_silently_drop_an_ordinary_file() {
        #[derive(Clone, Copy)]
        enum During {
            SaveOnce,
            KeepSaving,
            ReplaceRoot,
            ReplaceEarlierRoot,
            Cancel,
        }
        struct Saving<'a> {
            folder: &'a Path,
            calls: AtomicUsize,
            during: During,
            cancel: AtomicBool,
        }
        impl Files for Saving<'_> {
            fn list(&self, folder: &Path) -> io::Result<std::fs::ReadDir> {
                if folder != self.folder {
                    return std::fs::read_dir(folder);
                }
                let pass = self.calls.fetch_add(1, Ordering::Relaxed);
                assert!(pass < 2, "a busy folder held up the whole backup");
                if pass == 1 && !matches!(self.during, During::KeepSaving) {
                    return std::fs::read_dir(folder);
                }
                if matches!(self.during, During::ReplaceRoot | During::ReplaceEarlierRoot) {
                    // Backup lists config before state. The replacement
                    // has an ordinary file with the same name.
                    let (root, name) = match self.during {
                        During::ReplaceEarlierRoot => (folder.with_file_name("config"), "other.json"),
                        _ => (folder.to_owned(), "terminal.json"),
                    };
                    std::fs::rename(&root, root.with_extension("old"))?;
                    write_atomic(&root.join(name), b"another profile", 0o600)?;
                    return std::fs::read_dir(folder);
                }
                // On Btrfs a replacement can move a name past the end
                // of an open listing. Model that result on any disk.
                let mut listed = std::fs::read_dir(folder)?;
                assert_eq!(listed.next().unwrap()?.file_name(), "terminal.json");
                write_atomic(&folder.join("terminal.json"), b"new settings", 0o600)?;
                File::open(folder)?.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1 + pass as u64))?;
                self.cancel.store(matches!(self.during, During::Cancel), Ordering::Relaxed);
                Ok(listed)
            }
        }
        for during in [During::SaveOnce, During::KeepSaving, During::ReplaceRoot, During::Cancel, During::ReplaceEarlierRoot] {
            let (base, roots) = dirs("while-listing");
            let folder = &roots[1].1;
            write_atomic(&folder.join("terminal.json"), b"original", 0o600).unwrap();
            write_atomic(&roots[0].1.join("other.json"), b"unaffected", 0o600).unwrap();
            let files = Saving { during, folder, calls: AtomicUsize::new(0), cancel: AtomicBool::new(false) };
            let keys = Memory::default();
            let me = Here { files: &files, ..on(&keys, &here("/home/local", "local")) };
            let dest = base.path().join("copy.olo-backup");
            let result = export(&roots, &dest, &Seal::Open, &me, &|_, _| {}, &files.cancel);
            match during {
                During::SaveOnce => {
                    assert!(result.unwrap().skipped.is_empty());
                    let (_other, other) = dirs("after-listing");
                    import(&other, &dest, None, &me, &|_, _| {}, &files.cancel).unwrap();
                    assert_eq!(std::fs::read(other[1].1.join("terminal.json")).unwrap(), b"new settings");
                }
                During::KeepSaving => {
                    let made = result.unwrap();
                    assert!(made.skipped.iter().any(|s| s.contains(folder.to_str().unwrap())));
                    assert!(made.files.iter().any(|f| f.path == "config/other.json"));
                }
                During::ReplaceRoot | During::ReplaceEarlierRoot | During::Cancel => assert!(result.is_err() && !dest.exists(), "an interrupted walk published {result:?}"),
            }
        }
    }

    #[test]
    fn an_unreadable_ordinary_folder_does_not_block_the_other_parts() {
        use std::os::unix::fs::PermissionsExt;
        let (base, roots) = dirs("unreadable");
        let closed = roots[1].1.join("closed");
        std::fs::create_dir_all(&closed).unwrap();
        std::fs::write(closed.join("missing.json"), b"hidden").unwrap();
        std::fs::write(roots[1].1.join("terminal.json"), b"visible").unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&closed).is_ok() {
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let k = Memory::default();
        let here = on(&k, &here("/home/alice", "mac"));
        let parts = parts_here(&roots, &NoSystem);
        let result = export(&roots, &base.path().join("out.olo-backup"), &Seal::Open, &here, &|_, _| {}, &AtomicBool::new(false));
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(parts.iter().any(|(name, count, _)| *name == app_of("state/terminal.json") && *count == 1));
        let manifest = result.unwrap();
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.files[0].path, "state/terminal.json");
    }

    #[test]
    fn a_second_name_for_a_private_key_stops_export_and_import_before_writing() {
        let (base, roots) = dirs("key-alias");
        let k = Memory::default();
        let here = on(&k, &here("/home/alice", "mac"));
        let no = AtomicBool::new(false);
        let incoming = base.path().join("incoming.olo-backup");
        let outgoing = base.path().join("outgoing.olo-backup");
        let (_source, separate) = dirs("incoming");
        std::fs::create_dir_all(&separate[1].1).unwrap();
        std::fs::write(separate[1].1.join("ordinary.json"), b"foreign").unwrap();
        export(&separate, &incoming, &Seal::Open, &here, &|_, _| {}, &no).unwrap();

        let config = &roots[0].1;
        let state = &roots[1].1;
        std::fs::create_dir_all(config).unwrap();
        std::fs::create_dir_all(state).unwrap();
        let key = config.join("pool-ca.key");
        std::fs::write(&key, b"dummy").unwrap();
        for alias in [state.join("ordinary.json"), config.join("app_server.json"), config.join("pool-agy-ca.key")] {
            std::fs::hard_link(&key, &alias).unwrap();
            assert!(export(&roots, &outgoing, &Seal::Open, &here, &|_, _| {}, &no).is_err());
            assert!(!outgoing.exists());
            assert!(import(&roots, &incoming, None, &here, &|_, _| {}, &no).is_err());
            assert!(!state.join("backups").exists());
            assert!(!config.join("pool.lock").exists());
            assert_eq!(std::fs::read(&alias).unwrap(), b"dummy");
            std::fs::remove_file(alias).unwrap();
        }
        let link = state.join("ordinary.json");
        std::os::unix::fs::symlink(&key, &link).unwrap();
        assert!(parts_checked(&roots, &NoSystem).is_ok());
        assert!(import(&roots, &incoming, None, &here, &|_, _| {}, &no).is_err());
        assert_eq!(std::fs::read_link(link).unwrap(), key);
        assert!(!state.join("backups").exists());
    }

    #[test]
    fn import_leaves_everything_alone_if_an_existing_target_cannot_be_saved_first() {
        use std::os::unix::fs::PermissionsExt;
        let (base, source) = dirs("incomplete-source");
        let no = AtomicBool::new(false);
        let keys = Memory::default();
        keys.put(secrets::PASSWORDS_KEY, b"incoming key");
        let incoming = base.path().join("incoming.olo-backup");
        let from = on(&keys, &here("/home/alice", "mac"));
        write_atomic(&source[0].1.join("passwords.vault"), b"incoming vault", 0o600).unwrap();
        write_atomic(&source[1].1.join("local/�.json"), b"incoming", 0o600).unwrap();
        export(&source, &incoming, &words("pw"), &from, &|_, _| {}, &no).unwrap();

        let open = base.path().join("open.olo-backup");
        export(&source, &open, &Seal::Open, &from, &|_, _| {}, &no).unwrap();
        for unreadable_folder in [false, true] {
            let (_base, roots) = dirs("incomplete-local");
            let vault = roots[0].1.join("passwords.vault");
            let path = roots[1].1.join("local/�.json");
            let local = Memory::default();
            let to = on(&local, &here("/home/alice", "mac"));
            write_atomic(&path, b"original", 0o600).unwrap();
            if !unreadable_folder {
                use std::os::unix::ffi::OsStrExt;
                std::fs::write(path.with_file_name(std::ffi::OsStr::from_bytes(b"\xff.json")), b"other").unwrap();
                local.put(secrets::PASSWORDS_KEY, b"local key");
                write_atomic(&vault, b"local vault", 0o600).unwrap();
            }
            let (hidden, mode, restore) = if unreadable_folder { (path.parent().unwrap(), 0o300, 0o700) } else { (path.as_path(), 0o000, 0o600) };
            std::fs::set_permissions(hidden, std::fs::Permissions::from_mode(mode)).unwrap();
            let readable = if unreadable_folder { std::fs::read_dir(hidden).is_ok() } else { std::fs::read(hidden).is_ok() };
            if readable {
                std::fs::set_permissions(hidden, std::fs::Permissions::from_mode(restore)).unwrap();
                continue;
            }
            let (file, password) = if unreadable_folder { (&open, None) } else { (&incoming, Some("pw")) };
            let result = import(&roots, file, password, &to, &|_, _| {}, &no);
            std::fs::set_permissions(hidden, std::fs::Permissions::from_mode(restore)).unwrap();
            assert!(result.unwrap_err().to_string().contains(path.to_str().unwrap()));
            assert_eq!(std::fs::read(&path).unwrap(), b"original");
            if unreadable_folder {
                assert!(!vault.exists());
                assert!(local.items.lock().unwrap().is_empty());
            } else {
                assert_eq!(local.get(secrets::PASSWORDS_KEY).unwrap(), b"local key");
                assert_eq!(std::fs::read(&vault).unwrap(), b"local vault");
                assert_eq!(local.items.lock().unwrap().len(), 1);
            }
            let dir = backups_dir(&roots).unwrap();
            assert!(!dir.exists() || std::fs::read_dir(dir).unwrap().next().is_none());
        }
    }

    #[test]
    fn an_omitted_pool_partner_must_be_saved_before_it_is_deleted() {
        let (base, source) = dirs("partner-source");
        let (_other, roots) = dirs("partner-target");
        let no = AtomicBool::new(false);
        let keys = Memory::default();
        let here = on(&keys, &here("/home/alice", "mac"));
        let incoming = base.path().join("incoming.olo-backup");
        write_atomic(&source[0].1.join("pool.vault"), b"new", 0o600).unwrap();
        write_atomic(&source[1].1.join("terminal.json"), b"new", 0o600).unwrap();
        export(&source, &incoming, &Seal::Open, &here, &|_, _| {}, &no).unwrap();
        let partner = roots[0].1.join("pool-later.vault");
        write_atomic(&roots[0].1.join("pool.vault"), b"old", 0o600).unwrap();
        std::fs::write(base.path().join("other"), b"held").unwrap();
        std::os::unix::fs::symlink(base.path().join("other"), &partner).unwrap();
        let error = import(&roots, &incoming, None, &here, &|_, _| {}, &no).unwrap_err().to_string();
        assert!(error.contains(partner.to_str().unwrap()), "{error}");
        assert_eq!(std::fs::read(roots[0].1.join("pool.vault")).unwrap(), b"old");
        let only = Choice::selected(inspect(&incoming).unwrap().parts().into_iter().map(|p| p.0).filter(|p| p != &app_of("config/pool.vault")));
        import_only(&roots, &incoming, None, &here, &only, &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(roots[1].1.join("terminal.json")).unwrap(), b"new");
        assert!(partner.is_symlink());
        std::fs::remove_file(&partner).unwrap();
        std::fs::create_dir(&partner).unwrap();
        let refusal = refused(import(&roots, &incoming, None, &here, &|_, _| {}, &no), "folder at the sidecar path");
        assert!(refusal.contains("pool-later.vault") && refusal.contains("isn’t a plain file"), "{refusal}");
        assert!(partner.is_dir());
        assert_eq!(std::fs::read(roots[0].1.join("pool.vault")).unwrap(), b"old");
    }

    #[test]
    fn every_catalog_makes_an_undo_name_that_preferences_opens() {
        crate::test_language::in_language("en", || {
            for language in &olo_kit::words::LANGUAGES {
                olo_kit::words::set(language.code);
                let (base, roots) = dirs("localized");
                let keys = Memory::default();
                let here = on(&keys, &here("/home/alice", "mac"));
                let undo = save_undo(&roots, base.path(), &here, &AtomicBool::new(false));
                assert_eq!(undo.extension().unwrap(), EXTENSION, "{}", undo.display());
            }
            let args = ["backup", "14.30.12。olo-backup", "14.30.12।olo-backup", "old.tabula-backup", "new.olo-backup"].map(String::from);
            let (files, panels) = crate::files_and_panels(&args);
            assert_eq!(files, args[1..].iter().collect::<Vec<_>>());
            assert_eq!(panels, [&args[0]]);
        });
    }

    #[test]
    fn import_keeps_its_undo_backup_after_the_clock_moves_back() {
        let (base, from) = dirs("clock-source");
        let (_other, roots) = dirs("clock-destination");
        let no = AtomicBool::new(false);
        let source = Memory::default();
        let local = Memory::default();
        let there = on(&source, &here("/home/alice", "source"));
        let here = on(&local, &here("/home/alice", "destination"));
        let incoming = base.path().join("incoming.olo-backup");
        let vault = roots[0].1.join("passwords.vault");
        source.put(secrets::PASSWORDS_KEY, b"new key");
        local.put(secrets::PASSWORDS_KEY, b"old key");
        write_atomic(&from[0].1.join("passwords.vault"), b"new vault", 0o600).unwrap();
        write_atomic(&vault, b"old vault", 0o600).unwrap();
        export(&from, &incoming, &words("pw"), &there, &|_, _| {}, &no).unwrap();
        let dir = backups_dir(&roots).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let supports_retention = retention_supported(&dir);
        let future = std::time::SystemTime::now() + Duration::from_secs(86400);
        let mut previous = Vec::new();
        for _ in 0..KEEP {
            let path = save_undo(&roots, &dir, &here, &no);
            if supports_retention {
                set_undo_modified(&path, future);
            }
            previous.push(path);
        }
        previous.sort();
        let oldest = &previous[0];
        let seal = inspect(oldest).unwrap().sealed.unwrap();
        let undo = import(&roots, &incoming, Some("pw"), &here, &|_, _| {}, &no).unwrap().before.unwrap();
        assert_eq!(local.get(secrets::PASSWORDS_KEY).unwrap(), b"new key");
        assert_eq!(std::fs::read(&vault).unwrap(), b"new vault");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), if supports_retention { KEEP } else { KEEP + 1 });
        assert_eq!(oldest.exists(), !supports_retention);
        assert!(local.lookup(&backup_key_attrs(&seal.salt)).unwrap().is_some());
        import(&roots, &undo, None, &here, &|_, _| {}, &no).unwrap();
        assert_eq!(local.get(secrets::PASSWORDS_KEY).unwrap(), b"old key");
        assert_eq!(std::fs::read(&vault).unwrap(), b"old vault");
    }

    #[test]
    fn older_backups_leave_the_login_keyring_and_its_wrapper_together() {
        let (base, source) = dirs("keyring-source");
        let keys = Memory::default();
        let no = AtomicBool::new(false);
        let me = on(&keys, &here("/home/alice", "here"));
        keys.put(secrets::SECRETS_KEY, b"incoming key");
        keys.put(secrets::GITHUB, b"sign-in");
        write_atomic(&source[0].1.join("secrets.store"), b"incoming store", 0o600).unwrap();
        write_atomic(&source[0].1.join("secrets.login"), b"incoming wrapper", 0o600).unwrap();
        write_atomic(&source[1].1.join("terminal.json"), b"incoming", 0o600).unwrap();
        let mut m = export(&source, &base.path().join("new.olo-backup"), &words("pw"), &me, &|_, _| {}, &no).unwrap();
        assert_eq!(m.files.len(), 1);
        assert_eq!(m.secrets, [secrets::GITHUB.what]);
        m.sealed = None;
        m.secrets.clear();
        let old = base.path().join("old.olo-backup");
        let mut archive = tar::Builder::new(zstd::Encoder::new(std::fs::File::create(&old).unwrap(), 1).unwrap());
        for name in ["config/secrets.store", "config/secrets.login"] {
            m.files.push(FileEntry { path: name.into(), size: 8 });
        }
        append(&mut archive, MANIFEST, &serde_json::to_vec(&m).unwrap(), 0o644).unwrap();
        for f in &m.files {
            append(&mut archive, &f.path, b"incoming", 0o600).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
        let listed = inspect(&old).unwrap();
        assert!(listed.omitted_login);
        assert_eq!(listed.parts(), [("Terminal".into(), 1, 8)]);
        for computer in ["here", "elsewhere"] {
            let (_dest, roots) = dirs("keyring-destination");
            let store = roots[0].1.join("secrets.store");
            let wrapper = roots[0].1.join("secrets.login");
            write_atomic(&store, b"local store", 0o600).unwrap();
            write_atomic(&wrapper, b"local wrapper", 0o600).unwrap();
            let local = Memory::default();
            let imported = import(&roots, &old, None, &on(&local, &here("/home/alice", computer)), &|_, _| {}, &no).unwrap();
            assert_eq!(imported.files, 1);
            assert_eq!(std::fs::read(&store).unwrap(), b"local store");
            assert_eq!(std::fs::read(&wrapper).unwrap(), b"local wrapper");
            assert_eq!(std::fs::read(roots[1].1.join("terminal.json")).unwrap(), b"incoming");
            if computer == "here" {
                assert_eq!(imported.notes.len(), 1);
            }
        }
    }

    #[test]
    fn undo_refuses_without_the_service_at_the_start() {
        missing_key(None, Some(0));
    }

    #[test]
    fn undo_refuses_without_the_service_at_capture() {
        missing_key(None, Some(2));
    }

    #[test]
    fn undo_refuses_a_missing_key_at_capture() {
        missing_key(Some(secrets::PASSWORDS_KEY), None);
        missing_key(Some(secrets::POOL_KEY), None);
    }

    fn missing_key(miss: Option<secrets::Kept>, unavailable: Option<usize>) {
        let (base, source) = dirs("missing-key-source");
        let no = AtomicBool::new(false);
        let incoming = base.path().join("incoming.olo-backup");
        let keys = Memory::default();
        for &(name, key) in VAULTS {
            keys.put(key, b"incoming key");
            write_atomic(&target(&source, Path::new(name)).unwrap(), b"incoming vault", 0o600).unwrap();
        }
        export(&source, &incoming, &words("pw"), &on(&keys, &here("/home/source", "source")), &|_, _| {}, &no).unwrap();
        let (_dest, roots) = dirs("missing-key-destination");
        let local = Memory::default();
        for &(name, key) in VAULTS {
            local.put(key, b"local key");
            write_atomic(&target(&roots, Path::new(name)).unwrap(), b"local vault", 0o600).unwrap();
        }
        let me = on(&local, &here("/home/local", "local"));
        *local.missing.lock().unwrap() = miss.map(|k| (k, 1));
        *local.unavailable.lock().unwrap() = unavailable;
        let result = import(&roots, &incoming, Some("pw"), &me, &|_, _| {}, &no);
        for &(name, key) in VAULTS {
            assert_eq!(local.get(key).unwrap(), b"local key", "{name}");
            assert_eq!(std::fs::read(target(&roots, Path::new(name)).unwrap()).unwrap(), b"local vault");
        }
        let error = result.unwrap_err().to_string();
        if miss == Some(secrets::POOL_KEY) {
            assert!(error.starts_with("Token Manager:"), "{error}");
        }
        assert_eq!(local.items.lock().unwrap().len(), 2);
    }

    #[test]
    fn undo_an_import_cannot_prune_another_import() {
        let (_base, roots) = dirs("busy");
        let (base, source) = dirs("busy-source");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        let no = AtomicBool::new(false);
        let first = base.path().join("first.olo-backup");
        let second = base.path().join("second.olo-backup");
        for (backup, value) in [(&first, b"one"), (&second, b"two")] {
            write_atomic(&source[1].1.join("terminal.json"), value, 0o600).unwrap();
            export(&source, backup, &Seal::Open, &me, &|_, _| {}, &no).unwrap();
        }
        let called = std::cell::Cell::new(false);
        import(
            &roots,
            &first,
            None,
            &me,
            &|_, _| {
                called.set(true);
                assert!(import(&roots, &second, None, &me, &|_, _| {}, &no).is_err());
            },
            &no,
        )
        .unwrap();
        assert!(called.get());
        assert_eq!(std::fs::read(roots[1].1.join("terminal.json")).unwrap(), b"one");
    }

    fn sealed_item(path: &Path, attrs: &[(&str, &str)]) {
        let mut inner = tar::Builder::new(zstd::Encoder::new(Vec::new(), 1).unwrap());
        let item = Secret { label: "Example".into(), attributes: attrs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(), secret: b64().encode(b"incoming") };
        append(&mut inner, SECRETS, &serde_json::to_vec(&[item]).unwrap(), 0o600).unwrap();
        append(&mut inner, "state/terminal.json", b"new", 0o600).unwrap();
        let mut archive = tar::Builder::new(zstd::Encoder::new(std::fs::File::create(path).unwrap(), 1).unwrap());
        let salt = random::<16>();
        let key = passphrase_key("fixture", &salt, ARGON_M_KIB, ARGON_PASSES).unwrap();
        let manifest = Manifest {
            format: FORMAT.into(),
            version: VERSION,
            created: jiff::Timestamp::now().to_string(),
            from: None,
            files: vec![FileEntry { path: "state/terminal.json".into(), size: 3 }],
            sealed: Some(Sealing { with: "passphrase".into(), salt: b64().encode(salt), m_kib: ARGON_M_KIB, passes: ARGON_PASSES }),
            secrets: vec!["A secret".into()],
            omitted_login: false,
            skipped: Vec::new(),
        };
        append(&mut archive, MANIFEST, &serde_json::to_vec(&manifest).unwrap(), 0o644).unwrap();
        append(&mut archive, SEALED, &seal(&key, &inner.into_inner().unwrap().finish().unwrap()), 0o600).unwrap();
        archive.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn undo_leaves_an_unchecked_secret_alone() {
        if private_backup_panel("de") {
            return;
        }
        let mut lint = olo_kit::lint::Lint::new();
        let (base, roots) = dirs("other-secret");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        let no = AtomicBool::new(false);
        let input = base.path().join("input.olo-backup");
        let item = secrets::Kept { label: "Example", attributes: &[("service", "example")], what: "A secret", carry: secrets::Carry::Anywhere };
        sealed_item(&input, item.attributes);
        let terminal = roots[1].1.join("terminal.json");
        write_atomic(&terminal, b"old", 0o600).unwrap();
        keys.put(item, b"original");
        keys.unconfirmed.lock().unwrap().push(item);
        let imported = import(&roots, &input, Some("fixture"), &me, &|_, _| {}, &no).unwrap();
        let undo = imported.before.unwrap();
        let selected = inspect_found(&undo).unwrap();
        let parts = selected.manifest.parts().into_iter().map(|p| p.0).collect::<Vec<_>>();
        assert!(Choice::only(&["A secret".into()], &parts).unwrap().has("A secret"));
        crate::set_for_tests(crate::lint::fresh_prefs());
        let nodes = lint.tree_after(
            &olo_kit::WindowOptions::new("Backup", 548.0, 462.0).fits_content(),
            |cx| PanelView::new(crate::panel::Panel::Backup, Default::default(), cx),
            move |v, cx| {
                let st = state_of(v).unwrap();
                st.tab = 1;
                st.take(Report::Inspected(selected.path.clone(), Ok(selected)));
                cx.notify();
            },
        );
        let label = "Andere Geheimnisse";
        assert!(nodes.iter().any(|n| n.role == "ListItem" && n.name.as_deref() == Some(label)));
        assert!(imported.notes.iter().any(|note| note.matches(label).count() == 2), "{:?}", imported.notes);
        let choice = Choice::selected(["Terminal".to_owned()]);
        import_only(&roots, &undo, None, &me, &choice, &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(terminal).unwrap(), b"old");
        assert_eq!(keys.get(item).unwrap(), b"incoming");
    }

    #[test]
    fn undo_rejects_ambiguous_secret_attributes_before_changing_files() {
        let (base, roots) = dirs("bad-attributes");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        let no = AtomicBool::new(false);
        let input = base.path().join("input.olo-backup");
        for attrs in [
            &[("a", "b"), ("a", "c")][..],
            &[],
            &[("xdg:schema", "extra")],
            &[("application", "olo"), ("purpose", "backup-key"), ("backup", "fixture")],
            &[("application", "olo"), ("purpose", "secrets-key"), ("extra", "value")],
            &[("application", "tabula-pool"), ("purpose", "pool-key"), ("extra", "value")],
        ] {
            sealed_item(&input, attrs);
            assert!(import(&roots, &input, Some("fixture"), &me, &|_, _| {}, &no).is_err(), "{attrs:?}");
            assert!(keys.items.lock().unwrap().is_empty());
            assert!(!roots[1].1.join("terminal.json").exists());
        }
    }

    #[test]
    fn undo_needs_a_local_pool_file_before_replacing_a_different_key() {
        let (base, roots) = dirs("absent-pool");
        let (_src, source) = dirs("incoming-pool");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        let no = AtomicBool::new(false);
        let input = base.path().join("input.olo-backup");
        keys.put(secrets::POOL_KEY, b"incoming");
        write_atomic(&source[0].1.join("pool.vault"), b"incoming", 0o600).unwrap();
        export(&source, &input, &words("pw"), &me, &|_, _| {}, &no).unwrap();
        keys.put(secrets::POOL_KEY, b"local");
        let file = roots[0].1.join("pool.vault");
        let later = roots[0].1.join("pool-later.vault");
        let error = import(&roots, &input, Some("pw"), &me, &|_, _| {}, &no).unwrap_err().to_string();
        assert!(error.starts_with("Token Manager:") && error.contains("leave Token Manager unchecked"), "{error}");
        assert_eq!(keys.get(secrets::POOL_KEY).unwrap(), b"local");
        assert!(!file.exists() && !later.exists());
        write_atomic(&later, b"local sidecar", 0o600).unwrap();
        let undo = import(&roots, &input, Some("pw"), &me, &|_, _| {}, &no).unwrap().before.unwrap();
        assert!(file.exists() && !later.exists());
        import(&roots, &undo, None, &me, &|_, _| {}, &no).unwrap();
        assert!(!file.exists());
        assert_eq!(std::fs::read(later).unwrap(), b"local sidecar");
        assert_eq!(keys.get(secrets::POOL_KEY).unwrap(), b"local");
    }

    #[test]
    fn undo_needs_the_local_passwords_vault_before_replacing_a_different_key() {
        // A child between fork and exec keeps copies of the open files.
        // Keep those copies through the refusal and both retries.
        struct Inherited(Mutex<Vec<File>>);
        impl Files for Inherited {
            fn try_lock(&self, file: &File) -> Result<(), std::fs::TryLockError> {
                file.try_lock()?;
                self.0.lock().unwrap().push(file.try_clone().unwrap());
                Ok(())
            }
        }
        let child = Inherited(Mutex::default());
        let (base, roots) = dirs("absent-passwords-vault");
        let (_src, source) = dirs("incoming-passwords-vault");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        let me = Here { files: &child, ..me };
        let no = AtomicBool::new(false);
        let input = base.path().join("input.olo-backup");
        keys.put(secrets::PASSWORDS_KEY, b"incoming key");
        write_atomic(&source[0].1.join("passwords.vault"), b"incoming vault", 0o600).unwrap();
        write_atomic(&source[0].1.join("terminal.json"), b"incoming settings", 0o600).unwrap();
        export(&source, &input, &words("pw"), &me, &|_, _| {}, &no).unwrap();
        let vault = roots[0].1.join("passwords.vault");
        let terminal = roots[0].1.join("terminal.json");
        keys.put(secrets::PASSWORDS_KEY, b"local key");
        write_atomic(&terminal, b"local settings", 0o600).unwrap();
        let error = refused(import(&roots, &input, Some("pw"), &me, &|_, _| {}, &no), "local Passwords key without its vault");
        assert!(error.contains("Backup can’t undo replacing this computer’s key without “passwords.vault”"), "{error}");
        assert_eq!(keys.get(secrets::PASSWORDS_KEY).as_deref(), Some(b"local key".as_slice()));
        assert_eq!(std::fs::read(terminal).unwrap(), b"local settings");
        assert!(!vault.exists());

        for has_key in [true, false] {
            if has_key {
                keys.put(secrets::PASSWORDS_KEY, b"incoming key");
            } else {
                keys.delete(secrets::PASSWORDS_KEY.attributes).unwrap();
            }
            import(&roots, &input, Some("pw"), &me, &|_, _| {}, &no).unwrap();
            assert_eq!(keys.get(secrets::PASSWORDS_KEY).as_deref(), Some(b"incoming key".as_slice()));
            assert_eq!(std::fs::read(&vault).unwrap(), b"incoming vault");
            std::fs::remove_file(&vault).unwrap();
        }
    }

    #[test]
    fn undo_advises_retry_after_an_unverified_first_write() {
        for k in [secrets::POOL_KEY, secrets::GITHUB] {
            let (base, roots) = dirs("first-write");
            let (_src, source) = dirs("first-write-source");
            let incoming = Memory::default();
            let no = AtomicBool::new(false);
            let input = base.path().join("input.olo-backup");
            let origin = here("/home/local", "local");
            incoming.put(k, b"new key");
            if k == secrets::POOL_KEY {
                write_atomic(&source[0].1.join("pool.vault"), b"new vault", 0o600).unwrap();
            }
            export(&source, &input, &words("pw"), &on(&incoming, &origin), &|_, _| {}, &no).unwrap();
            let keys = Memory::default();
            let me = on(&keys, &origin);
            keys.error_after_store.store(true, Ordering::Relaxed);
            keys.fail_readback.store(true, Ordering::Relaxed);
            let first = import(&roots, &input, Some("pw"), &me, &|_, _| {}, &no);
            let advice = if k == secrets::POOL_KEY {
                assert!(!roots[0].1.join("pool.vault").exists());
                let error = first.unwrap_err().to_string();
                assert!(error.contains("Token Manager’s key"), "{error}");
                error
            } else {
                first.unwrap().notes.join(" ")
            };
            // (The undo backup, named, can't put a first key back.)
            assert!(advice.contains("again") && !advice.contains("Import it"), "{advice}");
            let retry = import(&roots, &input, Some("pw"), &me, &|_, _| {}, &no).unwrap();
            assert_eq!(retry.secrets, 1);
            assert_eq!(keys.get(k).unwrap(), b"new key");
            if k == secrets::POOL_KEY {
                assert_eq!(std::fs::read(roots[0].1.join("pool.vault")).unwrap(), b"new vault");
            }
        }
    }

    #[test]
    fn undo_is_named_when_the_pool_key_cannot_be_checked_after_a_write() {
        let (base, roots) = dirs("uncertain");
        let (_src, source) = dirs("uncertain-source");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        let no = AtomicBool::new(false);
        let input = base.path().join("input.olo-backup");
        keys.put(secrets::POOL_KEY, b"new key");
        write_atomic(&source[0].1.join("pool.vault"), b"new vault", 0o600).unwrap();
        export(&source, &input, &words("pw"), &me, &|_, _| {}, &no).unwrap();
        keys.put(secrets::POOL_KEY, b"old key");
        let file = roots[0].1.join("pool.vault");
        write_atomic(&file, b"old vault", 0o600).unwrap();
        keys.error_after_store.store(true, Ordering::Relaxed);
        keys.fail_readback.store(true, Ordering::Relaxed);
        let error = import(&roots, &input, Some("pw"), &me, &|_, _| {}, &no).unwrap_err().to_string();
        let undo = std::fs::read_dir(backups_dir(&roots).unwrap()).unwrap().next().unwrap().unwrap().path();
        assert!(error.contains("Token Manager’s key") && error.contains(undo.to_str().unwrap()) && error.contains("Import it"), "{error}");
        assert_eq!(std::fs::read(&file).unwrap(), b"old vault");
        import(&roots, &undo, None, &me, &|_, _| {}, &no).unwrap();
        assert_eq!(keys.get(secrets::POOL_KEY).unwrap(), b"old key");
    }

    #[test]
    fn undo_installing_a_key_then_reporting_an_error_keeps_the_pair_usable() {
        let (_base, roots) = dirs("reported");
        let (base, source) = dirs("reported-source");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        let no = AtomicBool::new(false);
        let input = base.path().join("input.olo-backup");
        keys.put(secrets::POOL_KEY, b"new key");
        write_atomic(&source[0].1.join("pool.vault"), b"new vault", 0o600).unwrap();
        export(&source, &input, &words("pw"), &me, &|_, _| {}, &no).unwrap();
        keys.put(secrets::POOL_KEY, b"old key");
        let file = roots[0].1.join("pool.vault");
        write_atomic(&file, b"old vault", 0o600).unwrap();
        keys.error_after_store.store(true, Ordering::Relaxed);
        let undo = import(&roots, &input, Some("pw"), &me, &|_, _| {}, &no).unwrap().before.unwrap();
        assert_eq!(keys.get(secrets::POOL_KEY).unwrap(), b"new key");
        assert_eq!(std::fs::read(&file).unwrap(), b"new vault");
        import(&roots, &undo, None, &me, &|_, _| {}, &no).unwrap();
        assert_eq!(keys.get(secrets::POOL_KEY).unwrap(), b"old key");
        assert_eq!(std::fs::read(&file).unwrap(), b"old vault");
    }

    #[test]
    fn undo_a_failed_import_keeps_its_source_for_retry() {
        retry(false);
    }

    #[test]
    fn undo_a_failed_import_keeps_an_external_copys_key_for_retry() {
        retry(true);
    }

    fn retry(external: bool) {
        use std::os::unix::fs::PermissionsExt;
        let (base, roots) = dirs("retry");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        let no = AtomicBool::new(false);
        let dir = backups_dir(&roots).unwrap();
        let file = roots[1].1.join("local/terminal.json");
        write_atomic(&file, b"earlier", 0o600).unwrap();
        let original = save_undo(&roots, &dir, &me, &no);
        let supports_retention = retention_supported(&dir);
        if supports_retention {
            set_undo_modified(&original, SystemTime::UNIX_EPOCH + Duration::from_secs(1));
        } else {
            oldest(&original);
        }
        write_atomic(&file, b"current", 0o600).unwrap();
        for _ in 1..KEEP {
            save_undo(&roots, &dir, &me, &no);
        }
        let input = if external {
            let path = base.path().join("copy");
            std::fs::copy(&original, &path).unwrap();
            path
        } else {
            original.clone()
        };
        let parent = file.parent().unwrap();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o500)).unwrap();
        let can_write = std::fs::File::create(parent.join("probe")).is_ok();
        let result = import(&roots, &input, None, &me, &|_, _| {}, &no);
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        if can_write {
            return;
        }
        assert!(result.is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"current");
        import(&roots, &input, None, &me, &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"earlier");
        if supports_retention {
            assert_eq!(original.is_file(), !external, "retention should protect only the local input");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), KEEP);
        }
        import(&roots, &input, None, &me, &|_, _| {}, &no).expect("the retry lost access to its input");
        assert_eq!(std::fs::read(&file).unwrap(), b"earlier");
    }

    /// An import stopped part-way by a folder it can't write in (here the
    /// terminal's, in Olo's state) saves the one copy of what it replaced,
    /// its undo backup. Retried while the folder is still read-only, the
    /// import is refused and leaves no backup or key of its own, however
    /// often it runs, and prunes none of the older ones: five retries that
    /// each made another undo backup used to push that one out. A retry
    /// that changes something stops part-way and prunes nothing either. A
    /// retry leaves alone the files the stopped import wrote, as they are
    /// already the backup's. A file with the same bytes in another mode is
    /// still written, by the stopped import and again by the undo. The
    /// undo backup imports while the folder is still read-only: the file
    /// there is as the undo backup holds it, so it's left alone, and the
    /// others come back.
    #[test]
    fn a_stopped_import_is_retried_and_undone_while_its_folder_stays_read_only() {
        use std::os::unix::fs::PermissionsExt;
        /// The folder read-only while it lives, writable again after.
        struct ReadOnly<'a>(&'a Path);
        impl Drop for ReadOnly<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        let (theirs_dir, theirs) = dirs("stopped-theirs");
        let (_base, roots) = dirs("stopped");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "local"));
        let no = AtomicBool::new(false);
        let (clock, moded, session) = (roots[0].1.join("clock.json"), roots[0].1.join("mode.json"), roots[1].1.join("terminal/qa-session.json"));
        let read = |path: &Path| String::from_utf8(std::fs::read(path).unwrap()).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        write_atomic(&theirs[0].1.join("clock.json"), b"theirs", 0o600).unwrap();
        write_atomic(&theirs[0].1.join("mode.json"), b"same", 0o600).unwrap();
        write_atomic(&theirs[1].1.join("terminal/qa-session.json"), b"theirs", 0o600).unwrap();
        let backup = theirs_dir.path().join("theirs.olo-backup");
        export(&theirs, &backup, &Seal::Open, &me, &|_, _| {}, &no).unwrap();
        write_atomic(&clock, b"here", 0o600).unwrap();
        write_atomic(&moded, b"same", 0o644).unwrap();
        write_atomic(&session, b"here", 0o600).unwrap();
        let folder = session.parent().unwrap();
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        let _writable_again = ReadOnly(folder);
        if std::fs::File::create(folder.join("probe")).is_ok() {
            println!("not tried: a read-only folder doesn't stop this user (root?)");
            return;
        }

        let l = left(import(&roots, &backup, None, &me, &|_, _| {}, &no), "stopped");
        assert!(l.failed.contains("qa-session.json"), "{}", l.failed);
        let undo = l.undo.expect("an undo backup");
        assert_eq!((read(&clock), read(&moded), mode(&moded), read(&session)), ("theirs".into(), "same".into(), 0o600, "here".into()));
        let dir = backups_dir(&roots).unwrap();
        let backups = || std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect::<Vec<_>>();
        let backup_keys = || keys.items.lock().unwrap().keys().filter(|a| a.iter().any(|(k, v)| k == "purpose" && v == "backup-key")).count();
        for n in 0..=KEEP {
            refused(import(&roots, &backup, None, &me, &|_, _| {}, &no), &format!("retry {n}"));
            assert_eq!((backups(), backup_keys()), (vec![undo.clone()], 1), "retry {n}");
        }
        // Nor does a refused import prune: five older automatic backups
        // beside the undo backup are all still there after another retry.
        let supports_retention = retention_supported(&dir);
        let mut kept = Vec::new();
        for n in 1..=KEEP {
            let path = save_undo(&roots, &dir, &me, &no);
            if supports_retention {
                set_undo_modified(&path, SystemTime::UNIX_EPOCH + Duration::from_secs(n as u64));
            }
            kept.push(path);
        }
        refused(import(&roots, &backup, None, &me, &|_, _| {}, &no), "retry beside older backups");
        kept.push(undo.clone());
        kept.sort();
        let mut now = backups();
        now.sort();
        assert_eq!((now, backup_keys()), (kept.clone(), KEEP + 1));
        // (The clock's file saved again since: this retry changes it.)
        write_atomic(&clock, b"changed", 0o600).unwrap();
        let again = left(import(&roots, &backup, None, &me, &|_, _| {}, &no), "stopped again");
        kept.push(again.undo.expect("a second undo backup"));
        kept.sort();
        let mut now = backups();
        now.sort();
        assert_eq!((now, backup_keys()), (kept, KEEP + 2));

        import(&roots, &undo, None, &me, &|_, _| {}, &no).unwrap();
        assert_eq!((read(&clock), read(&moded), mode(&moded), read(&session)), ("here".into(), "same".into(), 0o644, "here".into()));
        let remaining = if supports_retention { KEEP } else { KEEP + 3 };
        assert_eq!((backups().len(), backup_keys()), (remaining, KEEP + 3));
    }

    /// Which names in a folder were opened or moved away since the watch
    /// began (inotify), to show a file was left alone, not only that it's
    /// still there.
    struct Watch(std::os::fd::OwnedFd);

    impl Watch {
        fn new(dir: &Path) -> Watch {
            use std::os::{
                fd::{AsRawFd, FromRawFd},
                unix::ffi::OsStrExt,
            };
            // SAFETY: no pointers; the descriptor it returns is ours alone.
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            // SAFETY: the descriptor just opened, owned from here on.
            let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
            let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
            // SAFETY: our own descriptor and a NUL-terminated path.
            assert!(unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), libc::IN_OPEN | libc::IN_MOVED_FROM) } >= 0, "{}", io::Error::last_os_error());
            Watch(fd)
        }

        fn touched(&self) -> Vec<std::ffi::OsString> {
            use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
            let mut events = vec![0u8; 64 * 1024];
            // SAFETY: our own descriptor, into a buffer of the length given.
            let read = unsafe { libc::read(self.0.as_raw_fd(), events.as_mut_ptr().cast(), events.len()) };
            // (Each event: wd, mask, cookie, then the name's length and the
            // name, padded with NULs.)
            let (mut names, mut at) = (Vec::new(), 0);
            while at + 16 <= read.max(0) as usize {
                let len = u32::from_ne_bytes(events[at + 12..at + 16].try_into().unwrap()) as usize;
                let name = events[at + 16..at + 16 + len].split(|b| *b == 0).next().unwrap_or_default();
                names.push(std::ffi::OsStr::from_bytes(name).to_owned());
                at += 16 + len;
            }
            names
        }
    }

    #[test]
    fn unsupported_no_replace_keeps_the_refused_undo_and_its_key() {
        let setup = Pruning::new();
        let files = Faulty::new(vec![("clock.json", Fault::Write)]).meanwhile(|path, _| {
            if path.is_some_and(|p| p.ends_with("clock.json")) {
                NO_RENAME.set(true);
            }
        });
        let mut here = setup.here();
        here.files = &files;
        let result = import(&setup.roots, &setup.incoming, None, &here, &|_, _| {}, &setup.cancel);
        NO_RENAME.set(false);
        refused(result, "unsupported no-replace move");
        let original = std::fs::read_dir(&setup.dir).unwrap().next().expect("the unmovable archive was unlinked").unwrap().path();
        import(&setup.roots, &original, None, &setup.here(), &|_, _| {}, &setup.cancel).unwrap();
    }

    #[test]
    fn a_refused_import_retries_only_its_own_key_after_a_blocker_is_removed() {
        let setup = Pruning::new();
        let published = save_undo(&setup.roots, &setup.dir, &setup.here(), &setup.cancel);
        let outside = setup.base.path().join("saved.olo-backup");
        std::fs::rename(published, &outside).unwrap();
        let blocked = setup.dir.join("unreadable");
        fixture_file(&blocked, b"could be another backup");
        let files = Faulty::new(vec![("clock.json", Fault::Write)]);
        let mut here = setup.here();
        here.files = &files;
        refused(import(&setup.roots, &setup.incoming, None, &here, &|_, _| {}, &setup.cancel), "refusal");
        let earlier = setup.keys.items.lock().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(earlier.len(), 2);
        std::fs::remove_file(&blocked).unwrap();
        setup.import();
        let remaining = earlier.iter().filter(|attrs| setup.keys.items.lock().unwrap().contains_key(*attrs)).count();
        assert_eq!(remaining, 1, "retry only the refused import’s key");
        import(&setup.roots, &outside, None, &setup.here(), &|_, _| {}, &setup.cancel).expect("a moved archive still needs its key");
        assert_eq!(std::fs::read(setup.roots[0].1.join("clock.json")).unwrap(), b"before");
    }

    #[test]
    fn a_refusal_keeps_both_files_when_the_staging_name_is_taken() {
        let setup = Pruning::new();
        let occupied = Mutex::new(None);
        let files = Faulty::new(vec![("clock.json", Fault::Write)]).meanwhile(|path, _| {
            if let Some(path) = path
                && path.parent().and_then(Path::parent) == Some(setup.dir.as_path())
            {
                fixture_file(path, b"already in staging");
                *occupied.lock().unwrap() = Some(path.to_owned());
            }
        });
        let mut here = setup.here();
        here.files = &files;
        refused(import(&setup.roots, &setup.incoming, None, &here, &|_, _| {}, &setup.cancel), "staging name taken");
        let staged = occupied.lock().unwrap().take().unwrap();
        assert_eq!(std::fs::read(&staged).unwrap(), b"already in staging");
        let original = setup.dir.join(staged.file_name().unwrap());
        import(&setup.roots, &original, None, &setup.here(), &|_, _| {}, &setup.cancel).expect("the original backup and its key are still usable");
    }

    /// A refused import takes away only the undo backup it wrote. While it
    /// runs, another program can move that undo backup aside and put a
    /// large file of its own under its name, rewrite it in place at its own
    /// length, or copy it. Whatever that program made stays (the large
    /// file never opened or moved), and so does a key that a backup left
    /// in the folder still needs.
    #[test]
    fn a_refused_import_takes_away_only_its_own_undo_backup() {
        for case in ["moved aside", "rewritten", "copied"] {
            let (theirs_dir, theirs) = dirs("own-undo-theirs");
            let (_base, roots) = dirs("own-undo");
            let keys = Memory::default();
            let no = AtomicBool::new(false);
            write_atomic(&theirs[0].1.join("clock.json"), b"theirs", 0o600).unwrap();
            let backup = theirs_dir.path().join("theirs.olo-backup");
            export(&theirs, &backup, &Seal::Open, &on(&keys, &here("/home/local", "local")), &|_, _| {}, &no).unwrap();
            write_atomic(&roots[0].1.join("clock.json"), b"here", 0o600).unwrap();
            let dir = backups_dir(&roots).unwrap();
            let (aside, copy) = (dir.join("moved aside.olo-backup"), dir.join("saved copy"));
            let undo = Mutex::new(None);
            let rewritten = Mutex::new(Vec::new());
            let watch = Mutex::new(None);
            // (As the clock's file, the backup's only one, fails to go in.)
            let meddling = Faulty::new(vec![("clock.json", Fault::Write)]).meanwhile(|path, _| {
                if !path.is_some_and(|p| p.ends_with("clock.json")) {
                    return;
                }
                let at = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).find(|p| p.to_string_lossy().contains("Before import")).unwrap();
                match case {
                    "moved aside" => {
                        std::fs::rename(&at, &aside).unwrap();
                        // (Large, so reading it whole would hold the import up.)
                        let theirs = std::fs::File::create(&at).unwrap();
                        (&theirs).write_all(b"another program's").unwrap();
                        theirs.set_len(1 << 36).unwrap();
                        drop(theirs);
                        *watch.lock().unwrap() = Some(Watch::new(&dir));
                    }
                    "rewritten" => {
                        // (Its own length, so only its bytes differ.)
                        let mut bytes = std::fs::read(&at).unwrap();
                        bytes.iter_mut().for_each(|b| *b = !*b);
                        std::fs::OpenOptions::new().write(true).open(&at).unwrap().write_all(&bytes).unwrap();
                        *rewritten.lock().unwrap() = bytes;
                    }
                    _ => {
                        std::fs::copy(&at, &copy).unwrap();
                    }
                }
                *undo.lock().unwrap() = Some(at);
            });
            let mut me = on(&keys, &here("/home/local", "local"));
            me.files = &meddling;
            refused(import(&roots, &backup, None, &me, &|_, _| {}, &no), case);
            let touched = watch.lock().unwrap().take().map(|w| w.touched()).unwrap_or_default();
            let at = undo.lock().unwrap().clone().expect("an undo backup");
            let mut now: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
            now.sort();
            let backup_keys = keys.items.lock().unwrap().keys().filter(|a| a.iter().any(|(k, v)| k == "purpose" && v == "backup-key")).count();
            let plain = on(&keys, &here("/home/local", "local"));
            match case {
                "moved aside" => {
                    assert!(!touched.iter().any(|name| at.file_name() == Some(name)), "{case}: opened or moved: {touched:?}");
                    assert_eq!((now, backup_keys), (vec![at.clone(), aside.clone()], 1), "{case}");
                    let mut start = Vec::new();
                    std::fs::File::open(&at).unwrap().take(17).read_to_end(&mut start).unwrap();
                    assert_eq!((std::fs::metadata(&at).unwrap().len(), start.as_slice()), (1 << 36, b"another program's".as_slice()));
                    import(&roots, &aside, None, &plain, &|_, _| {}, &no).unwrap();
                }
                "rewritten" => {
                    assert_eq!((now, backup_keys), (vec![at.clone()], 1), "{case}");
                    assert_eq!(std::fs::read(&at).unwrap(), *rewritten.lock().unwrap());
                }
                _ => {
                    assert_eq!((now, backup_keys), (vec![copy.clone()], 1), "{case}");
                    import(&roots, &copy, None, &plain, &|_, _| {}, &no).unwrap();
                }
            }
        }
    }

    /// Where another program's file at the undo backup's name can't go back
    /// under that name, the refusal says where it went: beside it under a
    /// numbered name where something newer has taken the name, or in the
    /// private folder, from `~`, where it can't be moved at all.
    #[test]
    fn a_refusal_says_where_another_programs_file_went() {
        for case in ["name taken", "can't go back"] {
            let (theirs_dir, theirs) = dirs("displaced-theirs");
            let (base, roots) = dirs("displaced");
            let home = base.path().to_str().unwrap().to_owned();
            let keys = Memory::default();
            let no = AtomicBool::new(false);
            write_atomic(&theirs[0].1.join("clock.json"), b"theirs", 0o600).unwrap();
            let backup = theirs_dir.path().join("theirs.olo-backup");
            export(&theirs, &backup, &Seal::Open, &on(&keys, &here(&home, "local")), &|_, _| {}, &no).unwrap();
            write_atomic(&roots[0].1.join("clock.json"), b"here", 0o600).unwrap();
            let dir = backups_dir(&roots).unwrap();
            let (undo, rewritten) = (Mutex::new(None::<PathBuf>), Mutex::new(Vec::new()));
            let mut faults = vec![("clock.json", Fault::Write)];
            if case == "can't go back" {
                faults.push(("backups", Fault::Rename));
            }
            let meddling = Faulty::new(faults).meanwhile(|path, _| {
                let Some(path) = path else { return };
                if path.ends_with("clock.json") {
                    // (As the clock's file fails to go in: the undo backup
                    // rewritten in place, at its own length.)
                    let at = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).find(|p| p.to_string_lossy().contains("Before import")).unwrap();
                    let mut bytes = std::fs::read(&at).unwrap();
                    bytes.iter_mut().for_each(|b| *b = !*b);
                    std::fs::OpenOptions::new().write(true).open(&at).unwrap().write_all(&bytes).unwrap();
                    *rewritten.lock().unwrap() = bytes;
                    *undo.lock().unwrap() = Some(at);
                } else if case == "name taken" && undo.lock().unwrap().as_deref() == Some(path) {
                    // (As it goes back: a newer file under its name.)
                    std::fs::write(path, b"newer").unwrap();
                }
            });
            let mut me = on(&keys, &here(&home, "local"));
            me.files = &meddling;
            let why = refused(import(&roots, &backup, None, &me, &|_, _| {}, &no), case);
            let at = undo.lock().unwrap().clone().expect("an undo backup");
            let name = at.file_name().unwrap().to_str().unwrap();
            let theirs = rewritten.lock().unwrap().clone();
            assert!(why.contains(&format!("the disk is full. “{name}” wasn’t deleted")), "{case}: {why}");
            if case == "name taken" {
                let numbered = at.with_file_name(format!("{} 2.olo-backup", at.file_stem().unwrap().to_str().unwrap()));
                assert!(why.ends_with(&format!("It’s now named “{}” in the backups folder.", numbered.file_name().unwrap().to_str().unwrap())), "{why}");
                assert_eq!((std::fs::read(&at).unwrap(), std::fs::read(&numbered).unwrap()), (b"newer".to_vec(), theirs));
            } else {
                let private = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).find(|p| p.is_dir()).expect("the private folder, kept");
                let kept = private.join(name);
                assert!(why.ends_with(&format!(", though it couldn’t be put back there: the disk is full. It is kept at ~/{}.", kept.strip_prefix(&home).unwrap().display())), "{why}");
                assert_eq!(std::fs::read(&kept).unwrap(), theirs);
                assert!(!at.exists());
            }
        }
    }

    /// A file with the backup's bytes that has another name too (a hard
    /// link), or a link to one that another program puts in place of a file
    /// while an import runs, isn't taken for the backup's file: the import
    /// puts a file of its own there, and the other file stays as it was.
    #[test]
    fn a_target_with_another_name_is_replaced_not_followed() {
        let (theirs_dir, theirs) = dirs("linked-theirs");
        let (base, roots) = dirs("linked");
        let keys = Memory::default();
        let no = AtomicBool::new(false);
        write_atomic(&theirs[0].1.join("clock.json"), b"theirs", 0o600).unwrap();
        write_atomic(&theirs[0].1.join("shared.json"), b"theirs", 0o600).unwrap();
        write_atomic(&theirs[0].1.join("terminal.json"), b"theirs", 0o600).unwrap();
        let backup = theirs_dir.path().join("theirs.olo-backup");
        export(&theirs, &backup, &Seal::Open, &on(&keys, &here("/home/local", "local")), &|_, _| {}, &no).unwrap();
        let (clock, shared, terminal) = (roots[0].1.join("clock.json"), roots[0].1.join("shared.json"), roots[0].1.join("terminal.json"));
        write_atomic(&clock, b"here", 0o600).unwrap();
        write_atomic(&terminal, b"here", 0o600).unwrap();
        let elsewhere = base.path().join("elsewhere.json");
        write_atomic(&elsewhere, b"theirs", 0o600).unwrap();
        let linked = base.path().join("linked.json");
        write_atomic(&linked, b"theirs", 0o600).unwrap();
        std::fs::hard_link(&linked, &shared).unwrap();
        // (As the clock's file goes in: the terminal's comes after it.)
        let linking = Faulty::new(vec![]).meanwhile(|path, _| {
            if path.is_some_and(|p| p.ends_with("clock.json")) {
                std::fs::remove_file(&terminal).unwrap();
                std::os::unix::fs::symlink(&elsewhere, &terminal).unwrap();
            }
        });
        let mut me = on(&keys, &here("/home/local", "local"));
        me.files = &linking;
        import(&roots, &backup, None, &me, &|_, _| {}, &no).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert!(!terminal.is_symlink());
        assert_eq!((std::fs::metadata(&shared).unwrap().nlink(), std::fs::metadata(&linked).unwrap().nlink()), (1, 1));
        for path in [&clock, &shared, &terminal, &elsewhere, &linked] {
            assert_eq!(std::fs::read(path).unwrap(), b"theirs", "{}", path.display());
        }
    }

    #[test]
    fn undo_pruning_keeps_a_key_used_by_an_external_copy() {
        let (base, roots) = dirs("copied");
        let dir = backups_dir(&roots).unwrap();
        let keys = Memory::default();
        let here = on(&keys, &here("/home/alice", "mac"));
        let no = AtomicBool::new(false);
        let target = roots[1].1.join("terminal.json");
        write_atomic(&target, b"before", 0o600).unwrap();
        let undo = save_undo(&roots, &dir, &here, &no);
        if !retention_supported(&dir) {
            return;
        }
        let retained = base.path().join("saved copy");
        std::fs::copy(&undo, &retained).unwrap();
        set_undo_modified(&undo, SystemTime::UNIX_EPOCH + Duration::from_secs(1));
        for _ in 0..KEEP {
            save_undo(&roots, &dir, &here, &no);
        }
        write_atomic(&target, b"after", 0o600).unwrap();
        prune(&dir, &dir, &[]);
        assert!(!undo.exists());
        import(&roots, &retained, None, &here, &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(target).unwrap(), b"before");
    }

    #[test]
    fn two_imports_in_one_second_keep_both_undo_backups() {
        let (base, source) = dirs("one-second-source");
        let (_base, roots) = dirs("one-second-target");
        let no = AtomicBool::new(false);
        let keys = Memory::default();
        let here = on(&keys, &here("/home/alice", "mac"));
        let incoming = base.path().join("incoming.olo-backup");
        write_atomic(&source[0].1.join("terminal.json"), b"new", 0o600).unwrap();
        export(&source, &incoming, &Seal::Open, &here, &|_, _| {}, &no).unwrap();
        let local = roots[0].1.join("terminal.json");
        let run = |bytes: &[u8]| {
            write_atomic(&local, bytes, 0o600).unwrap();
            import(&roots, &incoming, None, &here, &|_, _| {}, &no).unwrap().before.unwrap()
        };
        let first = run(b"first");
        let second = run(b"second");
        assert_eq!(second.file_stem().unwrap().to_string_lossy(), format!("{} 2", first.file_stem().unwrap().to_string_lossy()));
        for (path, expected) in [(first, "first"), (second, "second")] {
            import(&roots, &path, None, &here, &|_, _| {}, &no).unwrap();
            assert_eq!(std::fs::read_to_string(&local).unwrap(), expected);
        }
    }

    #[test]
    fn export_and_import_round_trip() {
        let (base, roots) = dirs("trip");
        let (cfg, state) = (roots[0].1.clone(), roots[1].1.clone());
        std::fs::create_dir_all(cfg.join("olo")).unwrap();
        std::fs::create_dir_all(state.join("notifications")).unwrap();
        std::fs::create_dir_all(state.join("screens/agent/home")).unwrap();
        std::fs::write(cfg.join("terminal.json"), b"{\"font\":12}").unwrap();
        std::fs::write(cfg.join("olo/palette.json"), b"[]").unwrap();
        write_atomic(&cfg.join("passwords.vault"), b"sealed", 0o600).unwrap();
        std::fs::write(cfg.join(".x.json.saving"), b"half").unwrap();
        std::fs::write(state.join("notifications/history.json"), b"[1,2]").unwrap();
        std::fs::write(state.join("screens/agent/home/big"), b"an agent's desktop").unwrap();
        let file = base.path().join("b.olo-backup");
        let no = AtomicBool::new(false);
        let keyring = Memory::default();
        let me = here("/home/ben", "mac");
        let m = export(&roots, &file, &Seal::Open, &on(&keyring, &me), &|_, _| {}, &no).unwrap();
        let names: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, ["config/olo/palette.json", "config/passwords.vault", "config/terminal.json", "state/notifications/history.json"], "Agent Screens' homes are left out");
        assert_eq!(inspect(&file).unwrap(), m);
        assert!(m.sealed.is_none() && m.secrets.is_empty());
        let groups: Vec<String> = m.groups().into_iter().map(|g| g.0).collect();
        assert_eq!(groups, ["Notifications", "Palette", "Passwords", "Terminal"]);

        // Change things, then bring the backup back (on the same computer).
        std::fs::write(cfg.join("terminal.json"), b"{\"font\":20}").unwrap();
        std::fs::remove_file(cfg.join("passwords.vault")).unwrap();
        std::fs::write(cfg.join("new.json"), b"{}").unwrap();
        let i = import(&roots, &file, None, &on(&keyring, &me), &|_, _| {}, &no).unwrap();
        assert_eq!(i.files, 4);
        assert!(i.notes.is_empty(), "{:?}", i.notes);
        assert_eq!(std::fs::read(cfg.join("terminal.json")).unwrap(), b"{\"font\":12}");
        assert_eq!(std::fs::read(cfg.join("passwords.vault")).unwrap(), b"sealed");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(cfg.join("passwords.vault")).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(cfg.join("new.json").exists(), "files the backup doesn't have are left alone");
        // What was there before was saved, sealed with a key in the
        // keyring, and isn't itself backed up.
        let before = inspect(i.before.as_ref().unwrap()).unwrap();
        assert!(before.files.iter().any(|f| f.path == "config/new.json"));
        assert_eq!(before.sealed.as_ref().unwrap().with, "keyring");
        assert!(collect(&roots, &Protected::new(&roots, &Disk).unwrap()).unwrap().iter().all(|(n, _)| !n.starts_with("state/backups")));
    }

    #[test]
    fn a_sealed_backup_moves_a_password_wrapped_vault_without_replacing_a_legacy_key() {
        let (base, source) = dirs("vault-source");
        let (_target, target) = dirs("vault-target");
        let no = AtomicBool::new(false);
        let archive = base.path().join("vault.olo-backup");
        let vault = target[0].1.join("passwords.vault");
        let source_keys = Memory::default();
        let origin = on(&source_keys, &here("/home/other", "other"));
        let keys = Memory::default();
        keys.put(secrets::PASSWORDS_KEY, b"a legacy key");
        let local = on(&keys, &here("/home/sam", "new"));
        write_atomic(&vault, b"local vault", 0o600).unwrap();
        let wrapped = [b"TABV\x02".as_slice(), &[7; 176]].concat();
        write_atomic(&source[0].1.join("passwords.vault"), &wrapped, 0o600).unwrap();
        write_atomic(&source[0].1.join("terminal.json"), b"{}", 0o600).unwrap();
        export(&source, &archive, &Seal::Open, &origin, &|_, _| {}, &no).unwrap();
        import(&target, &archive, None, &local, &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(&vault).unwrap(), b"local vault");
        export(&source, &archive, &words("pw"), &origin, &|_, _| {}, &no).unwrap();
        import_only(&target, &archive, Some("pw"), &local, &Choice::selected(["Terminal".into()]), &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(&vault).unwrap(), b"local vault");
        import_only(&target, &archive, Some("pw"), &local, &Choice::selected(["Passwords".into()]), &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(&vault).unwrap(), wrapped);
        assert_eq!(keys.get(secrets::PASSWORDS_KEY).unwrap(), b"a legacy key");
        // An older export might still include the retiring v1 key.
        source_keys.put(secrets::PASSWORDS_KEY, b"old source key");
        export(&source, &archive, &words("pw"), &origin, &|_, _| {}, &no).unwrap();
        import(&target, &archive, Some("pw"), &local, &|_, _| {}, &no).unwrap();
        assert_eq!(keys.get(secrets::PASSWORDS_KEY).unwrap(), b"a legacy key");
    }

    /// A sealed backup brings Passwords and the rest to another computer
    /// and person: the keyring's secrets with it, paths moved to the new
    /// home, Telegram's sign-in left behind, the pool's accounts paused.
    #[test]
    fn sealed_onto_another_computer() {
        let (base, mac) = dirs("mac");
        let (_target, thinkpad) = dirs("thinkpad");
        let no = AtomicBool::new(false);
        let (old, new) = ("/home/ben", "/home/bfrank");
        std::fs::create_dir_all(&mac[0].1).unwrap();
        std::fs::write(mac[0].1.join("places.json"), format!("[\"{old}/src\",\"file://{old}/Pictures\",\"{old}\",\"{old}benjamin/x\",\"/srv{old}/y\"]")).unwrap();
        write_atomic(&mac[0].1.join("passwords.vault"), b"vault sealed with key A", 0o600).unwrap();
        write_atomic(&mac[0].1.join("pool.vault"), b"pool sealed with key P", 0o600).unwrap();
        let a = Memory::default();
        a.put(secrets::PASSWORDS_KEY, b"key A");
        a.put(secrets::POOL_KEY, b"key P");
        a.put(secrets::GITHUB, b"ghp_token");
        a.put(secrets::TELEGRAM_API, b"{\"id\":1}");
        a.put(secrets::TELEGRAM_SESSION, b"auth keys");
        let file = base.path().join("mac.olo-backup");
        let m = export(&mac, &file, &words("correct horse"), &on(&a, &here(old, "mac")), &|_, _| {}, &no).unwrap();
        assert_eq!(m.secrets, ["Passwords", "Token Pool", "GitHub", "Telegram", "Telegram sign-in"]);
        let raw = std::fs::read(&file).unwrap();
        for secret in [&b"key A"[..], b"ghp_token", b"auth keys", b"vault sealed"] {
            assert!(!raw.windows(secret.len()).any(|w| w == secret), "sealed: {}", String::from_utf8_lossy(secret));
        }
        assert!(m.needs_passphrase());

        // The ThinkPad has a vault of its own, and its own keyring.
        std::fs::create_dir_all(&thinkpad[0].1).unwrap();
        write_atomic(&thinkpad[0].1.join("passwords.vault"), b"empty vault, key B", 0o600).unwrap();
        let b = Memory::default();
        b.put(secrets::PASSWORDS_KEY, b"key B");
        let there = here(new, "thinkpad");
        assert!(m.from_elsewhere(&there));
        // A wrong password replaces nothing.
        let e = import(&thinkpad, &file, Some("wrong"), &on(&b, &there), &|_, _| {}, &no).unwrap_err().to_string();
        assert!(e.contains("password"), "{e}");
        assert_eq!(std::fs::read(thinkpad[0].1.join("passwords.vault")).unwrap(), b"empty vault, key B");
        assert_eq!(b.get(secrets::PASSWORDS_KEY).unwrap(), b"key B");
        assert!(import(&thinkpad, &file, None, &on(&b, &there), &|_, _| {}, &no).is_err(), "sealed: a password is needed");

        let i = import(&thinkpad, &file, Some("correct horse"), &on(&b, &there), &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(thinkpad[0].1.join("passwords.vault")).unwrap(), b"vault sealed with key A");
        assert_eq!(b.get(secrets::PASSWORDS_KEY).unwrap(), b"key A");
        assert_eq!(b.get(secrets::GITHUB).unwrap(), b"ghp_token");
        assert_eq!(b.get(secrets::TELEGRAM_API).unwrap(), b"{\"id\":1}");
        assert_eq!(b.get(secrets::TELEGRAM_SESSION), None, "each computer signs in to Telegram as itself");
        assert_eq!(i.secrets, 4);
        assert!(thinkpad[0].1.join("pool-arrived.json").exists(), "the pool's accounts come in paused");
        assert!(i.notes.iter().any(|n| n.starts_with("Telegram sign-in")), "{:?}", i.notes);
        assert!(i.notes.iter().any(|n| n.starts_with("Token Manager")), "{:?}", i.notes);
        let places = std::fs::read_to_string(thinkpad[0].1.join("places.json")).unwrap();
        assert_eq!(places, format!("[\"{new}/src\",\"file://{new}/Pictures\",\"{new}\",\"{old}benjamin/x\",\"/srv{old}/y\"]"));

        // Undone: the ThinkPad's own vault, and its key, back.
        let undo = i.before.unwrap();
        let back = import(&thinkpad, &undo, None, &on(&b, &there), &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(thinkpad[0].1.join("passwords.vault")).unwrap(), b"empty vault, key B");
        assert_eq!(b.get(secrets::PASSWORDS_KEY).unwrap(), b"key B");
        assert!(back.notes.is_empty(), "{:?}", back.notes);
        // Its key opens it on this computer alone.
        assert!(import(&mac, &undo, None, &on(&a, &here(old, "mac")), &|_, _| {}, &no).is_err());
    }

    /// Back on the computer it came from, a sealed backup brings back
    /// Telegram's sign-in too, and the pool as it was.
    #[test]
    fn sealed_back_onto_the_same_computer() {
        let (base, roots) = dirs("same");
        let no = AtomicBool::new(false);
        std::fs::create_dir_all(&roots[0].1).unwrap();
        write_atomic(&roots[0].1.join("pool.vault"), b"pool", 0o600).unwrap();
        let k = Memory::default();
        k.put(secrets::TELEGRAM_SESSION, b"auth keys");
        k.put(secrets::POOL_KEY, b"key P");
        let me = here("/home/ben", "mac");
        let file = base.path().join("b.olo-backup");
        export(&roots, &file, &words("pw"), &on(&k, &me), &|_, _| {}, &no).unwrap();
        // The keyring lost them (a fresh login keyring, say).
        let fresh = Memory::default();
        let i = import(&roots, &file, Some("pw"), &on(&fresh, &me), &|_, _| {}, &no).unwrap();
        assert!(i.notes.is_empty(), "{:?}", i.notes);
        assert_eq!(fresh.get(secrets::TELEGRAM_SESSION).unwrap(), b"auth keys");
        assert_eq!(fresh.get(secrets::POOL_KEY).unwrap(), b"key P");
        assert!(!roots[0].1.join("pool-arrived.json").exists());
    }

    /// Token Manager's vault and its sidecar (its Antigravity accounts')
    /// come and stay as one: a keyless backup onto another computer leaves
    /// both of that computer's as they are, said once (Astra's review,
    /// 2026-11-28, #1; Neon's, #1: it wrote the sidecar over, and the pool
    /// set that computer's accounts aside); one with its key brings both,
    /// the accounts paused, even where all it has is the sidecar; and the
    /// sidecar is a part of Token Manager's, never one of its own.
    #[test]
    fn the_pools_vault_and_sidecar_come_together() {
        let (base, mac) = dirs("sidecar-mac");
        let (_target, other) = dirs("sidecar-other");
        let no = AtomicBool::new(false);
        std::fs::create_dir_all(&mac[0].1).unwrap();
        write_atomic(&mac[0].1.join("pool.vault"), b"pool, key P", 0o600).unwrap();
        write_atomic(&mac[0].1.join("pool-later.vault"), b"agy, key P", 0o600).unwrap();
        let file = base.path().join("open.olo-backup");
        let m = export(&mac, &file, &Seal::Open, &on(&Memory::default(), &here("/home/alice", "mac")), &|_, _| {}, &no).unwrap();
        assert!(m.parts().iter().all(|p| p.0 != "Pool later"), "{:?}", m.parts());
        std::fs::create_dir_all(&other[0].1).unwrap();
        write_atomic(&other[0].1.join("pool.vault"), b"pool, key Q", 0o600).unwrap();
        write_atomic(&other[0].1.join("pool-later.vault"), b"agy, key Q", 0o600).unwrap();
        let there = here("/home/x", "other");
        let i = import(&other, &file, None, &on(&Memory::default(), &there), &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(other[0].1.join("pool.vault")).unwrap(), b"pool, key Q");
        assert_eq!(std::fs::read(other[0].1.join("pool-later.vault")).unwrap(), b"agy, key Q", "this computer's Antigravity accounts written over");
        assert_eq!(i.notes.iter().filter(|n| n.starts_with("Token Manager: left as it is")).count(), 1, "{:?}", i.notes);
        assert!(!other[0].1.join("pool-arrived.json").exists());
        // With its key, all the sidecar a backup has: brought, paused.
        std::fs::remove_file(mac[0].1.join("pool.vault")).unwrap();
        let a = Memory::default();
        a.put(secrets::POOL_KEY, b"key P");
        let sealed = base.path().join("sealed.olo-backup");
        export(&mac, &sealed, &words("pw"), &on(&a, &here("/home/alice", "mac")), &|_, _| {}, &no).unwrap();
        let b = Memory::default();
        import(&other, &sealed, Some("pw"), &on(&b, &there), &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(other[0].1.join("pool-later.vault")).unwrap(), b"agy, key P");
        // (The vault here, sealed with Q, gone with it: what's left is the
        // backup's alone, opened with its key; Astra's and Neon's second
        // reviews, #5 and #10.)
        assert!(!other[0].1.join("pool.vault").exists(), "a vault sealed with another key left beside the sidecar put back");
        assert_eq!(b.get(secrets::POOL_KEY).unwrap(), b"key P");
        // (Its accounts paused as the pool next opens them: the sidecar's
        // too, by a marker of its own, #9; and a pool running now told to
        // open them again, #17.)
        assert!(other[0].1.join("pool-later-arrived.json").exists(), "the sidecar's accounts didn't come in paused");
        assert!(other[0].1.join("pool-restored.json").exists(), "a pool running now not told");
    }

    /// Token Manager's vault put back from a backup made before it had a
    /// sidecar: the sidecar made since goes (its accounts would come back
    /// beside the backup's: Astra's review, 2026-11-28, #1), and what was
    /// saved before the import has it.
    #[test]
    fn a_vault_put_back_without_its_sidecar_takes_the_one_since() {
        let (base, roots) = dirs("sidecar-since");
        let no = AtomicBool::new(false);
        std::fs::create_dir_all(&roots[0].1).unwrap();
        write_atomic(&roots[0].1.join("pool.vault"), b"pool then", 0o600).unwrap();
        let k = Memory::default();
        k.put(secrets::POOL_KEY, b"key P");
        let me = here("/home/alice", "mac");
        let file = base.path().join("then.olo-backup");
        export(&roots, &file, &words("pw"), &on(&k, &me), &|_, _| {}, &no).unwrap();
        write_atomic(&roots[0].1.join("pool.vault"), b"pool now", 0o600).unwrap();
        write_atomic(&roots[0].1.join("pool-later.vault"), b"agy since", 0o600).unwrap();
        let i = import(&roots, &file, Some("pw"), &on(&k, &me), &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(roots[0].1.join("pool.vault")).unwrap(), b"pool then");
        assert!(!roots[0].1.join("pool-later.vault").exists(), "the sidecar made since kept beside the vault put back");
        assert!(inspect(i.before.as_ref().unwrap()).unwrap().files.iter().any(|f| f.path == "config/pool-later.vault"), "not saved before the import");
    }

    /// One of the pool's pair there and unreadable fails the export, the
    /// undo export too, never a backup that looks like the other alone
    /// (Astra's second review, 2026-11-28, #7); and the markers a restore
    /// leaves beside the pool are never carried as files (#9).
    #[test]
    fn the_pools_pair_is_exported_whole_or_not_at_all() {
        use std::os::unix::fs::PermissionsExt as _;
        let (base, roots) = dirs("pair-whole");
        let no = AtomicBool::new(false);
        std::fs::create_dir_all(&roots[0].1).unwrap();
        write_atomic(&roots[0].1.join("pool.vault"), b"pool", 0o600).unwrap();
        write_atomic(&roots[0].1.join("pool-arrived.json"), b"{}", 0o600).unwrap();
        write_atomic(&roots[0].1.join("pool-later.vault"), b"agy", 0o600).unwrap();
        let me = here("/home/alice", "mac");
        let m = export(&roots, &base.path().join("ok.olo-backup"), &Seal::Open, &on(&Memory::default(), &me), &|_, _| {}, &no).unwrap();
        assert!(m.files.iter().all(|f| !f.path.ends_with("arrived.json")), "a restore's marker carried as a file");
        std::fs::set_permissions(roots[0].1.join("pool-later.vault"), std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(roots[0].1.join("pool-later.vault")).is_err() {
            assert!(export(&roots, &base.path().join("half.olo-backup"), &Seal::Open, &on(&Memory::default(), &me), &|_, _| {}, &no).is_err(), "the vault exported without its unreadable sidecar");
        }
        std::fs::set_permissions(roots[0].1.join("pool-later.vault"), std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// The pool's pair is looked for under its store's lock, taken before
    /// the files are found: a sidecar the pool's save makes while the lock
    /// is held is in the backup, never missed (Astra's and Neon's third
    /// reviews, 2026-11-29, #17 and #6).
    #[test]
    fn the_pools_pair_is_looked_for_under_its_lock() {
        let (base, roots) = dirs("pair-lock");
        std::fs::create_dir_all(&roots[0].1).unwrap();
        write_atomic(&roots[0].1.join("pool.vault"), b"pool", 0o600).unwrap();
        // The pool saving: its lock held, its sidecar not there yet.
        let held = pool_lock(&roots, &Disk).expect("the pool's lock");
        let (r, f) = (roots.clone(), base.path().join("locked.olo-backup"));
        let (attempt, locking) = std::sync::mpsc::channel();
        let exporting = std::thread::spawn(move || {
            let k = Memory::default();
            let files = Faulty::new(Vec::new()).meanwhile(move |path, n| {
                if path.is_none() && n == 0 {
                    let _ = attempt.send(());
                }
            });
            let mut me = on(&k, &here("/home/alice", "mac"));
            me.files = &files;
            export(&r, &f, &Seal::Open, &me, &|_, _| {}, &AtomicBool::new(false))
        });
        let attempted = locking.recv_timeout(olo_kit::lint::HANG_GUARD);
        write_atomic(&roots[0].1.join("pool-later.vault"), b"agy", 0o600).unwrap();
        drop(held);
        let m = exporting.join().unwrap().unwrap();
        attempted.expect("the export did not reach the pool lock");
        assert!(m.files.iter().any(|f| f.path == "config/pool-later.vault"), "the sidecar the pool's save made missed: {:?}", m.files.iter().map(|f| &f.path).collect::<Vec<_>>());
    }

    #[test]
    fn export_refuses_to_read_the_pools_pair_without_its_lock() {
        let (base, roots) = dirs("export-pair-lock");
        let config = &roots[0].1;
        write_atomic(&config.join("pool.vault"), b"pool", 0o600).unwrap();
        write_atomic(&config.join("pool-later.vault"), b"later", 0o600).unwrap();
        write_atomic(&config.join("terminal.json"), b"terminal", 0o600).unwrap();
        let actual = base.path().join("actual-config");
        let keys = Memory::default();
        let no = AtomicBool::new(false);
        let mut fault = Faulty::new(vec![]);
        fault.refuse_lock = Some(0);
        let mut me = on(&keys, &here("/home/local", "local"));
        let mut outcomes = vec![];
        for linked in [false, true] {
            if linked {
                std::fs::rename(config, &actual).unwrap();
                std::os::unix::fs::symlink(&actual, config).unwrap();
            }
            me.files = if linked { &Disk } else { &fault };
            let archive = base.path().join(format!("linked-{linked}.olo-backup"));
            outcomes.push((export(&roots, &archive, &Seal::Open, &me, &|_, _| {}, &no).is_err(), archive.exists()));
            let selected = base.path().join(format!("selected-{linked}.olo-backup"));
            let only = Choice::selected(["Terminal".to_owned()]);
            let manifest = export_only(&roots, &selected, &Seal::Open, &me, &only, &|_, _| {}, &no).unwrap();
            assert_eq!(manifest.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["config/terminal.json"]);
        }
        assert_eq!(outcomes, [(true, false); 2]);
    }

    /// What `Faulty` does to calls on a path ending in its name.
    #[derive(Clone, Copy)]
    enum Fault {
        PermissionDenied,
        /// Each write fails, nothing written.
        Write,
        /// The first `n` writes go through, the rest fail.
        WriteAfter(usize),
        /// The write lands, then reports an error (its folder not synced).
        Landed,
        /// The removal fails.
        Remove,
        /// Each read fails.
        Unreadable,
        /// The file is there no more when it is read.
        Gone,
        /// Each rename to it, or into it (a folder), fails.
        Rename,
        /// Locking the folder it goes into fails, with this errno.
        Lock(i32),
    }

    /// Another program, as Backup works: run before each of Backup's
    /// writes and renames (with its path) or locks (with its number, from 0).
    type Meanwhile<'a> = Mutex<Box<dyn FnMut(Option<&Path>, usize) + Send + 'a>>;

    /// This computer's disk, but for chosen faults: `faults` by the end of
    /// the path, the lock numbered `refuse_lock` refused, and `meanwhile`
    /// before each write, rename and lock.
    struct Faulty<'a> {
        faults: Vec<(&'static str, Fault)>,
        refuse_lock: Option<usize>,
        meanwhile: Meanwhile<'a>,
        locks: AtomicUsize,
        writes: Mutex<HashMap<PathBuf, usize>>,
    }

    impl<'a> Faulty<'a> {
        fn new(faults: Vec<(&'static str, Fault)>) -> Self {
            Faulty { faults, refuse_lock: None, meanwhile: Mutex::new(Box::new(|_, _| {})), locks: AtomicUsize::new(0), writes: Mutex::default() }
        }
        fn meanwhile(mut self, f: impl FnMut(Option<&Path>, usize) + Send + 'a) -> Self {
            self.meanwhile = Mutex::new(Box::new(f));
            self
        }
        fn fault(&self, path: &Path) -> Option<Fault> {
            self.faults.iter().find(|(f, _)| path.ends_with(f)).map(|(_, f)| *f)
        }
    }

    impl Files for Faulty<'_> {
        fn write(&self, root: &Path, dest: &Path, held: Option<&Destination>, bytes: &[u8], mode: u32) -> io::Result<()> {
            let n = {
                let mut writes = self.writes.lock().unwrap();
                let n = writes.entry(dest.into()).or_default();
                *n += 1;
                *n - 1
            };
            (self.meanwhile.lock().unwrap())(Some(dest), n);
            match self.fault(dest) {
                Some(Fault::PermissionDenied) => Err(io::Error::from_raw_os_error(libc::EACCES)),
                Some(Fault::Write) => Err(io::Error::other("the disk is full")),
                Some(Fault::WriteAfter(k)) if n >= k => Err(io::Error::other("the disk is full")),
                Some(Fault::Landed) => Disk.write(root, dest, held, bytes, mode).and(Err(io::Error::other("its folder couldn’t be synced"))),
                _ => Disk.write(root, dest, held, bytes, mode),
            }
        }
        fn remove(&self, root: Option<&Path>, path: &Path) -> io::Result<()> {
            match self.fault(path) {
                Some(Fault::Remove) => Err(io::Error::other("it’s in use")),
                _ => Disk.remove(root, path),
            }
        }
        fn read(&self, path: &Path, file: File) -> io::Result<Vec<u8>> {
            match self.fault(path) {
                Some(Fault::Unreadable) => Err(io::Error::other("it can’t be read")),
                Some(Fault::Gone) => Err(io::ErrorKind::NotFound.into()),
                _ => Disk.read(path, file),
            }
        }
        fn same(&self, root: &Path, dest: &Path, held: Option<&Destination>, bytes: &[u8], mode: u32) -> bool {
            !matches!(self.fault(dest), Some(Fault::Unreadable)) && Disk.same(root, dest, held, bytes, mode)
        }
        fn rename_new(&self, from: &Path, to: &Path, shown: &Path) -> io::Result<()> {
            let n = {
                let mut writes = self.writes.lock().unwrap();
                let n = writes.entry(shown.into()).or_default();
                *n += 1;
                *n - 1
            };
            (self.meanwhile.lock().unwrap())(Some(shown), n);
            match self.fault(shown).or_else(|| self.fault(shown.parent()?)) {
                Some(Fault::Rename) => Err(io::Error::other("the disk is full")),
                _ => rename_noreplace(from, to),
            }
        }
        fn lock_folder(&self, folder: &File, dest: &Path) -> io::Result<()> {
            match self.fault(dest) {
                Some(Fault::Lock(error)) => Err(io::Error::from_raw_os_error(error)),
                _ => Disk.lock_folder(folder, dest),
            }
        }
        fn lock(&self, path: &Path) -> io::Result<std::fs::File> {
            let n = self.locks.fetch_add(1, Ordering::SeqCst);
            (self.meanwhile.lock().unwrap())(None, n);
            if self.refuse_lock == Some(n) {
                return Err(io::Error::other("the lock was refused"));
            }
            lock_file(path)
        }
    }

    /// Token Manager on two computers: a backup sealed on "mac" with its
    /// pair (the sidecar when `sidecar`), key P and Terminal's settings;
    /// and "other", with a vault and key Q of its own.
    struct Pool {
        _mac: tempfile::TempDir,
        _other: tempfile::TempDir,
        roots: Vec<(&'static str, PathBuf)>,
        sealed: PathBuf,
        keys: Memory,
    }

    fn pool(tag: &str, sidecar: bool) -> Pool {
        pool_fixture(tag, sidecar, false)
    }

    fn pool_fixture(tag: &str, sidecar: bool, passwords: bool) -> Pool {
        let (mac_dir, mac) = dirs(&format!("{tag}-mac"));
        let (other_dir, roots) = dirs(&format!("{tag}-other"));
        std::fs::create_dir_all(&mac[0].1).unwrap();
        write_atomic(&mac[0].1.join("pool.vault"), b"pool, key P", 0o600).unwrap();
        if sidecar {
            write_atomic(&mac[0].1.join("pool-later.vault"), b"agy, key P", 0o600).unwrap();
        }
        write_atomic(&mac[0].1.join("terminal.json"), b"{\"font\":\"mac\"}", 0o644).unwrap();
        let a = Memory::default();
        a.put(secrets::POOL_KEY, b"key P");
        if passwords {
            write_atomic(&mac[0].1.join("passwords.vault"), b"incoming vault", 0o600).unwrap();
            a.put(secrets::PASSWORDS_KEY, b"incoming key");
        }
        let sealed = mac_dir.path().join("sealed.olo-backup");
        export(&mac, &sealed, &words("pw"), &on(&a, &here("/home/alice", "mac")), &|_, _| {}, &AtomicBool::new(false)).unwrap();
        std::fs::create_dir_all(&roots[0].1).unwrap();
        write_atomic(&roots[0].1.join("pool.vault"), b"pool, key Q", 0o600).unwrap();
        let keys = Memory::default();
        keys.put(secrets::POOL_KEY, b"key Q");
        Pool { _mac: mac_dir, _other: other_dir, roots, sealed, keys }
    }

    impl Pool {
        fn import(&self, files: &dyn Files) -> Result<Imported, ImportError> {
            let mut me = on(&self.keys, &here("/home/x", "other"));
            me.files = files;
            import(&self.roots, &self.sealed, Some("pw"), &me, &|_, _| {}, &AtomicBool::new(false))
        }
        fn path(&self, f: &str) -> PathBuf {
            self.roots[0].1.join(f)
        }
        fn read(&self, f: &str) -> Option<Vec<u8>> {
            std::fs::read(self.path(f)).ok()
        }
        fn key(&self) -> Vec<u8> {
            self.keys.get(secrets::POOL_KEY).unwrap()
        }
        /// Nothing here changed: the vault and key Q, no sidecar, marker
        /// or Terminal settings.
        fn untouched(&self, case: &str) {
            assert_eq!(self.read("pool.vault").as_deref(), Some(&b"pool, key Q"[..]), "{case}");
            assert_eq!(self.key(), b"key Q", "{case}");
            for f in ["pool-later.vault", "pool-arrived.json", "pool-later-arrived.json", "pool-restored.json", "terminal.json"] {
                assert!(!self.path(f).exists(), "{case}: {f}");
            }
        }
    }

    fn left(r: Result<Imported, ImportError>, case: &str) -> Left {
        match r {
            Err(ImportError::Left(l)) => *l,
            Err(ImportError::Refused(why)) => panic!("{case}: refused: {why}"),
            Ok(_) => panic!("{case}: imported"),
        }
    }

    fn refused(r: Result<Imported, ImportError>, case: &str) -> String {
        match r {
            Err(ImportError::Refused(why)) => why,
            Err(e) => panic!("{case}: {e}"),
            Ok(_) => panic!("{case}: imported"),
        }
    }

    /// Token Manager's part is refused, with nothing here changed, when its
    /// lock can't be taken for the undo backup or for the import, when it
    /// saved its accounts after the undo backup read them (the undo would
    /// bring older accounts back), and when a marker's place holds a
    /// folder Backup couldn't put back.
    #[test]
    fn token_managers_part_is_refused_before_anything_changes() {
        let restyle = |p: &Path| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o640)).unwrap();
        };
        type Edit = fn(&Path, &dyn Fn(&Path));
        let cases: [(&str, Option<usize>, Edit, &str); 6] = [
            ("the undo backup's lock", Some(0), |_, _| {}, "lock"),
            ("the import's lock", Some(1), |_, _| {}, "lock"),
            ("a save of the same length", None, |c, _| write_atomic(&c.join("pool.vault"), b"pool, key R", 0o600).unwrap(), "changed while Backup worked"),
            ("a sidecar saved", None, |c, _| write_atomic(&c.join("pool-later.vault"), b"agy, key Q", 0o600).unwrap(), "changed while Backup worked"),
            ("the vault's mode alone", None, |c, mode| mode(&c.join("pool.vault")), "changed while Backup worked"),
            ("a folder for a marker", None, |c, _| std::fs::create_dir_all(c.join("pool-arrived.json/x")).unwrap(), "isn’t a plain file"),
        ];
        for (case, refuse, change, says) in cases {
            let p = pool("refused", false);
            let config = p.roots[0].1.clone();
            let mut faulty = Faulty::new(vec![]).meanwhile(move |path, n| {
                if path.is_none() && n == 1 {
                    change(&config, &restyle);
                }
            });
            faulty.refuse_lock = refuse;
            let why = refused(p.import(&faulty), case);
            assert!(why.contains(says), "{case}: {why}");
            if case == "a folder for a marker" {
                std::fs::remove_dir_all(p.path("pool-arrived.json")).unwrap();
            }
            if refuse.is_some() {
                p.untouched(case);
            } else {
                assert_eq!(p.key(), b"key Q", "{case}");
                assert!(!p.path("pool-restored.json").exists() && !p.path("terminal.json").exists(), "{case}");
            }
        }

        // An import that leaves Token Manager alone is refused too when the
        // undo backup can't take the lock: it would hold the pair here read
        // across a save, and an import of it puts that pair back (code
        // review, 2026-12-18).
        let (base, mac) = dirs("refused-plain-mac");
        let (_other, roots) = dirs("refused-plain-other");
        std::fs::create_dir_all(&mac[0].1).unwrap();
        write_atomic(&mac[0].1.join("terminal.json"), b"{\"font\":\"mac\"}", 0o644).unwrap();
        let plain = base.path().join("plain.olo-backup");
        export(&mac, &plain, &Seal::Open, &on(&Memory::default(), &here("/home/alice", "mac")), &|_, _| {}, &AtomicBool::new(false)).unwrap();
        std::fs::create_dir_all(&roots[0].1).unwrap();
        for f in ["pool.vault", "pool-later.vault"] {
            write_atomic(&roots[0].1.join(f), b"key Q", 0o600).unwrap();
        }
        let keys = Memory::default();
        let mut faulty = Faulty::new(vec![]);
        faulty.refuse_lock = Some(0);
        let mut me = on(&keys, &here("/home/x", "other"));
        me.files = &faulty;
        let why = refused(import(&roots, &plain, None, &me, &|_, _| {}, &AtomicBool::new(false)), "a plain import");
        assert!(why.contains("lock") && !roots[0].1.join("terminal.json").exists(), "{why}");
    }

    /// A step of Token Manager's part that fails puts back what the import
    /// wrote, and only that: a marker that was here before stays, as does
    /// one whose file couldn't be put back. With everything as it was, the
    /// import is refused; otherwise it says what each piece is, and what
    /// each marker it left will do.
    #[test]
    fn a_failed_pool_step_puts_back_what_it_wrote() {
        // The sidecar can't be written: the vault and the markers go back.
        let p = pool("rollback-sidecar", true);
        let why = refused(p.import(&Faulty::new(vec![("pool-later.vault", Fault::Write)])), "the sidecar");
        assert!(why.contains("pool-later.vault"), "{why}");
        p.untouched("the sidecar");
        // An earlier restore's marker stays; this one's goes.
        write_atomic(&p.path("pool-later-arrived.json"), b"{}\n", 0o600).unwrap();
        refused(p.import(&Faulty::new(vec![("pool-later.vault", Fault::Write)])), "an earlier marker");
        assert!(p.path("pool-later-arrived.json").exists() && !p.path("pool-arrived.json").exists());
        std::fs::remove_file(p.path("pool-later-arrived.json")).unwrap();
        p.untouched("an earlier marker");

        // The key refused, and read as it was: the files go back, and the
        // key's write may still land.
        let p = pool("rollback-key", false);
        p.keys.refuse_pool_put.store(true, Ordering::SeqCst);
        let e = p.import(&Disk);
        let text = e.as_ref().err().map(|e| e.to_string()).unwrap_or_default();
        let l = left(e, "the key refused");
        let pieces = l.pool.unwrap();
        assert_eq!((pieces.key, pieces.vault, pieces.arrived, pieces.restored), (Piece::Uncertain, Piece::AsItWas, Piece::AsItWas, Piece::AsItWas));
        assert!(l.undo_pool && l.again && l.written == 0, "{l:?}");
        assert!(text.contains(l.undo.as_ref().unwrap().to_str().unwrap()), "{text}");
        p.untouched("the key refused");

        // ... and the vault can't be put back: it and its marker stay the
        // backup's, said so.
        let p = pool("rollback-stuck", false);
        p.keys.refuse_pool_put.store(true, Ordering::SeqCst);
        let pieces = left(p.import(&Faulty::new(vec![("pool.vault", Fault::WriteAfter(1))])), "the vault stuck").pool.unwrap();
        assert_eq!((pieces.vault, pieces.arrived, pieces.restored), (Piece::Backups, Piece::Backups, Piece::Backups));
        assert_eq!(p.read("pool.vault").as_deref(), Some(&b"pool, key P"[..]));
        assert!(p.path("pool-arrived.json").exists() && p.path("pool-restored.json").exists());

        // The sidecar can't be written and the vault's marker can't be
        // taken away: the vault and key are this computer's, and its
        // accounts will open paused, said so.
        let p = pool("rollback-marker", true);
        let e = p.import(&Faulty::new(vec![("pool-later.vault", Fault::Write), ("pool-arrived.json", Fault::Remove)]));
        let text = e.as_ref().err().map(|e| e.to_string()).unwrap_or_default();
        let l = left(e, "the marker stuck");
        let pieces = l.pool.unwrap();
        assert_eq!((pieces.arrived, pieces.vault, pieces.key), (Piece::Backups, Piece::AsItWas, Piece::AsItWas));
        assert!(text.contains("will pause its accounts"), "{text}");
        // (The undo backup has nothing of Token Manager's to put back, and
        // would leave the marker: it isn't offered for Token Manager.)
        assert!(!l.undo_pool && !text.contains("back as it was"), "{text}");

        // With no sidecar here, the sidecar's marker can't be taken away:
        // what it will do is said all the same (code review, 2026-12-18).
        let p = pool("rollback-later-marker", true);
        let e = p.import(&Faulty::new(vec![("pool-later.vault", Fault::Write), ("pool-later-arrived.json", Fault::Remove)]));
        let text = e.as_ref().err().map(|e| e.to_string()).unwrap_or_default();
        let pieces = left(e, "the sidecar's marker stuck").pool.unwrap();
        assert_eq!((pieces.later_arrived, pieces.later, pieces.vault), (Piece::Backups, Piece::AsItWas, Piece::AsItWas));
        assert!(text.contains("will pause its saved Antigravity accounts"), "{text}");

        // `pool-restored.json` can't be taken away, or its write landed and
        // reported an error: the files are as they were, and a running
        // Token Manager will reload them, said so. One that can't be read
        // again is said to be unchecked instead.
        let cases = [
            ("removal", vec![("pool-later.vault", Fault::Write), ("pool-restored.json", Fault::Remove)], Piece::Backups),
            ("landed", vec![("pool-restored.json", Fault::Landed)], Piece::Backups),
            ("unread", vec![("pool-later.vault", Fault::Write), ("pool-restored.json", Fault::Unreadable)], Piece::Unchecked),
        ];
        for (case, faults, restored) in cases {
            let p = pool("rollback-restored", true);
            let e = p.import(&Faulty::new(faults));
            let text = e.as_ref().err().map(|e| e.to_string()).unwrap_or_default();
            let pieces = left(e, case).pool.unwrap();
            assert_eq!((pieces.restored, pieces.vault, pieces.later, pieces.key), (restored, Piece::AsItWas, Piece::AsItWas, Piece::AsItWas), "{case}");
            assert!(p.path("pool-restored.json").exists(), "{case}");
            let unread = restored == Piece::Unchecked;
            assert_eq!((text.contains("reload its files instead of saving"), text.contains("couldn’t check whether Token Manager will pause")), (!unread, unread), "{case}: {text}");
        }
    }

    /// What another program changed while Backup worked stays as it is, and
    /// is said: a write of Backup's that failed is never undone (it may have
    /// landed, and the same bytes may be another's), nor a file another
    /// program wrote over or took away.
    #[test]
    fn a_rollback_leaves_what_another_program_changed() {
        // The sidecar's write lands and fails: it stays, the backup's.
        let p = pool("other-landed", true);
        let pieces = left(p.import(&Faulty::new(vec![("pool-later.vault", Fault::Landed)])), "landed").pool.unwrap();
        assert_eq!((pieces.vault, pieces.later, pieces.later_arrived), (Piece::AsItWas, Piece::Backups, Piece::Backups));
        assert_eq!(p.read("pool-later.vault").as_deref(), Some(&b"agy, key P"[..]));
        assert_eq!(p.read("pool.vault").as_deref(), Some(&b"pool, key Q"[..]));

        // Token Manager saves its vault as Backup writes the sidecar,
        // which fails: its save stays.
        let p = pool("other-saved", true);
        let vault = p.path("pool.vault");
        let faulty = Faulty::new(vec![("pool-later.vault", Fault::Write)]).meanwhile(|path, _| {
            if path.is_some_and(|f| f.ends_with("pool-later.vault")) {
                write_atomic(&vault, b"pool, key Q, saved", 0o600).unwrap();
            }
        });
        let pieces = left(p.import(&faulty), "saved").pool.unwrap();
        assert_eq!(pieces.vault, Piece::Changed);
        assert_eq!(p.read("pool.vault").as_deref(), Some(&b"pool, key Q, saved"[..]));
        assert_eq!(p.key(), b"key Q");

        // The backup has no sidecar and this computer does; Token Manager
        // takes it away itself, and the key is refused: it isn't brought
        // back.
        let p = pool("other-removed", false);
        write_atomic(&p.path("pool-later.vault"), b"agy, key Q", 0o600).unwrap();
        let sidecar = p.path("pool-later.vault");
        p.keys.refuse_pool_put.store(true, Ordering::SeqCst);
        let faulty = Faulty::new(vec![]).meanwhile(|path, _| {
            if path.is_some_and(|f| f.ends_with("pool.vault")) && sidecar.exists() {
                std::fs::remove_file(&sidecar).unwrap();
            }
        });
        let pieces = left(p.import(&faulty), "removed").pool.unwrap();
        assert_eq!((pieces.vault, pieces.later), (Piece::AsItWas, Piece::Taken));
        assert!(!sidecar.exists());

        // A folder put in the vault's place as the sidecar fails: neither
        // the undo backup nor this one again is offered, since each would
        // be refused (code review, 2026-12-18).
        let p = pool("other-folder", true);
        let vault = p.path("pool.vault");
        let faulty = Faulty::new(vec![("pool-later.vault", Fault::Write)]).meanwhile(|path, _| {
            if path.is_some_and(|f| f.ends_with("pool-later.vault")) {
                std::fs::remove_file(&vault).unwrap();
                std::fs::create_dir(&vault).unwrap();
            }
        });
        let l = left(p.import(&faulty), "a folder");
        assert_eq!(l.pool.unwrap().vault, Piece::Changed);
        assert!(!l.undo_pool && !l.again && l.undo_files == 0, "{l:?}");

        // Another program puts the backup's key in as the sidecar fails:
        // the key is read again, whether the vault went back or stays the
        // backup's (code review, 2026-12-18).
        for stuck in [true, false] {
            let p = pool("other-key", true);
            let keys = &p.keys;
            let mut faults = vec![("pool-later.vault", Fault::Write)];
            if stuck {
                faults.push(("pool.vault", Fault::WriteAfter(1)));
            }
            let faulty = Faulty::new(faults).meanwhile(|path, _| {
                if path.is_some_and(|f| f.ends_with("pool-later.vault")) {
                    keys.put(secrets::POOL_KEY, b"key P");
                }
            });
            let e = p.import(&faulty);
            let text = e.as_ref().err().map(|e| e.to_string()).unwrap_or_default();
            let pieces = left(e, "the key put in").pool.unwrap();
            assert_eq!((pieces.key, pieces.vault), (Piece::Backups, if stuck { Piece::Backups } else { Piece::AsItWas }), "{text}");
            assert_eq!(text.contains("a key from another set"), !stuck, "{text}");
        }
    }

    /// The key is written once, last, and what the keyring holds after
    /// decides: the backup's key, written by another program too, is in;
    /// another key, or one that can't be read, stops the import with the
    /// files put back and the key left as it is. A key already the
    /// backup's is read again, never written.
    #[test]
    fn the_key_is_written_last_and_its_answer_decides() {
        let p = pool("key-theirs-same", false);
        *p.keys.writer.lock().unwrap() = Some(Some(b"key P".to_vec()));
        let i = p.import(&Disk).unwrap();
        assert_eq!(i.secrets, 1);
        assert_eq!((p.key(), p.read("pool.vault").unwrap()), (b"key P".to_vec(), b"pool, key P".to_vec()));

        let p = pool("key-theirs-other", false);
        *p.keys.writer.lock().unwrap() = Some(Some(b"key R".to_vec()));
        let pieces = left(p.import(&Disk), "another key").pool.unwrap();
        assert_eq!((pieces.key, pieces.vault), (Piece::Changed, Piece::AsItWas));
        assert_eq!(p.key(), b"key R");

        let p = pool("key-unread", false);
        p.keys.refuse_pool_put.store(true, Ordering::SeqCst);
        p.keys.fail_readback.store(true, Ordering::SeqCst);
        let pieces = left(p.import(&Disk), "unread").pool.unwrap();
        assert_eq!((pieces.key, pieces.vault), (Piece::Unchecked, Piece::AsItWas));

        // Key P here already: changed, or unreadable, as the files go in.
        for unreadable in [false, true] {
            let p = pool("key-same", false);
            p.keys.put(secrets::POOL_KEY, b"key P");
            let keys = &p.keys;
            let mut once = true;
            let faulty = Faulty::new(vec![]).meanwhile(|path, _| {
                if path.is_some_and(|f| f.ends_with("pool.vault")) && std::mem::take(&mut once) {
                    if unreadable {
                        *keys.unavailable.lock().unwrap() = Some(0);
                    } else {
                        keys.put(secrets::POOL_KEY, b"key R");
                    }
                }
            });
            let pieces = left(p.import(&faulty), "the same key").pool.unwrap();
            assert_eq!(pieces.key, if unreadable { Piece::Unchecked } else { Piece::Changed });
            assert_eq!(pieces.vault, Piece::AsItWas);
            assert_eq!(p.read("pool.vault").as_deref(), Some(&b"pool, key Q"[..]));
        }
    }

    /// A key changed, or unreadable, after the undo backup saved it leaves
    /// Token Manager as it is, said in a note, and the rest of the backup
    /// is imported.
    #[test]
    fn a_changed_key_leaves_token_manager_and_imports_the_rest() {
        for unreadable in [false, true] {
            let p = pool("key-moved", true);
            let keys = &p.keys;
            let faulty = Faulty::new(vec![]).meanwhile(|path, n| {
                if path.is_none() && n == 1 {
                    if unreadable {
                        *keys.unavailable.lock().unwrap() = Some(0);
                    } else {
                        keys.put(secrets::POOL_KEY, b"key R");
                    }
                }
            });
            let i = p.import(&faulty).unwrap();
            assert!(i.notes.iter().any(|n| n.starts_with("Token Manager: left as it is here")), "{:?}", i.notes);
            assert_eq!(p.read("pool.vault").as_deref(), Some(&b"pool, key Q"[..]));
            assert!(!p.path("pool-later.vault").exists() && !p.path("pool-restored.json").exists());
            assert!(p.path("terminal.json").exists());
            assert_eq!(p.key(), if unreadable { b"key Q".to_vec() } else { b"key R".to_vec() });
        }
    }

    /// What's logged on this thread while `f` runs.
    fn logged<T>(f: impl FnOnce() -> T) -> (T, String) {
        use std::{cell::RefCell, fmt::Write as _};
        thread_local! {
            static CAUGHT: RefCell<Option<String>> = const { RefCell::new(None) };
        }
        struct Fields<'a>(&'a mut String);
        impl tracing::field::Visit for Fields<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, "{}={value:?} ", field.name());
            }
        }
        /// Each event, to the thread's `CAUGHT` where it's catching.
        struct Catch;
        impl tracing::Subscriber for Catch {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                CAUGHT.with(|c| {
                    if let Some(text) = c.borrow_mut().as_mut() {
                        event.record(&mut Fields(text));
                        text.push('\n');
                    }
                });
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        // Two, kept for good: with one alone, a thread first at a log line
        // asks only its own default whether to log there, and its "never"
        // holds for every thread (tracing-core's `has_just_one`); this
        // test failed one run in two beside the others so.
        static CATCH: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
        let [catch, _] = CATCH.get_or_init(|| {
            let both = [tracing::Dispatch::new(Catch), tracing::Dispatch::new(Catch)];
            tracing::callsite::rebuild_interest_cache();
            both
        });
        CAUGHT.with(|c| *c.borrow_mut() = Some(String::new()));
        let r = tracing::dispatcher::with_default(catch, || {
            tracing::warn!("logged: probe");
            f()
        });
        let text = CAUGHT.with(|c| c.borrow_mut().take()).unwrap_or_default();
        assert!(text.contains("logged: probe"), "nothing logged was caught: {text}");
        (r, text)
    }

    /// No text of the keyring service's own reaches what Token Manager's
    /// part says or logs: a service can put anything in an error, a
    /// secret's too (code review, 2026-12-18).
    #[test]
    fn the_keyrings_own_words_are_never_said_or_logged() {
        const SAID: &str = "service-text-7f3a9c";
        let check = |case: &str, said: &str, log: &str| {
            assert!(!said.contains(SAID) && !log.contains(SAID), "{case}: {said}\n{log}");
        };
        // The key unreadable as Token Manager's part starts: left as it is.
        let p = pool("words-skip", false);
        *p.keys.diagnostic.lock().unwrap() = Some(SAID.into());
        let keys = &p.keys;
        let faulty = Faulty::new(vec![]).meanwhile(|path, n| {
            if path.is_none() && n == 1 {
                *keys.unavailable.lock().unwrap() = Some(0);
            }
        });
        let (i, log) = logged(|| p.import(&faulty));
        let notes = i.unwrap().notes.join("\n");
        assert!(notes.contains("because the login keyring couldn’t be read."), "{notes}");
        check("skipped", &notes, &log);
        // Its write refused.
        let p = pool("words-put", false);
        *p.keys.diagnostic.lock().unwrap() = Some(SAID.into());
        p.keys.refuse_pool_put.store(true, Ordering::SeqCst);
        let (e, log) = logged(|| p.import(&Disk));
        let said = e.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(said.contains("reported an error while saving") && log.contains("didn't confirm Token Manager's key"), "{said}\n{log}");
        check("refused", &said, &log);
        // Unreadable after the files went in (the key the backup's already),
        // and after a file failed.
        for (case, failing) in [("after", vec![]), ("after a failure", vec![("pool.vault", Fault::Write)])] {
            let p = pool("words-read", false);
            if failing.is_empty() {
                p.keys.put(secrets::POOL_KEY, b"key P");
            }
            *p.keys.diagnostic.lock().unwrap() = Some(SAID.into());
            let keys = &p.keys;
            let faulty = Faulty::new(failing).meanwhile(|path, _| {
                if path.is_some_and(|f| f.ends_with("pool.vault")) {
                    *keys.unavailable.lock().unwrap() = Some(0);
                }
            });
            let (e, log) = logged(|| p.import(&faulty));
            let l = left(e, case);
            assert_eq!(l.pool.unwrap().key, Piece::Unchecked, "{case}");
            check(case, &l.paragraphs(&|p| p.display().to_string()).join("\n"), &log);
        }
    }

    /// One of the other files that can't be written refuses the import
    /// while nothing has changed here, and stops it with what it left
    /// otherwise: Token Manager's pair in, how many files, how many of them
    /// new here, and the desktop's settings among them.
    #[test]
    fn a_later_failure_says_what_the_import_left() {
        let (mac_dir, mac) = dirs("later-mac");
        let (_other_dir, roots) = dirs("later-other");
        std::fs::create_dir_all(&mac[0].1).unwrap();
        for (f, b) in [("app_server.json", "{\"mac\":1}"), ("clock.json", "{}"), ("terminal.json", "{}"), ("pool.vault", "pool, key P")] {
            write_atomic(&mac[0].1.join(f), b.as_bytes(), 0o600).unwrap();
        }
        let a = Memory::default();
        a.put(secrets::POOL_KEY, b"key P");
        let sealed = mac_dir.path().join("sealed.olo-backup");
        export(&mac, &sealed, &words("pw"), &on(&a, &here("/home/alice", "mac")), &|_, _| {}, &AtomicBool::new(false)).unwrap();
        std::fs::create_dir_all(&roots[0].1).unwrap();
        write_atomic(&roots[0].1.join("app_server.json"), b"{\"other\":1}", 0o600).unwrap();
        let keys = Memory::default();
        let mut me = on(&keys, &here("/home/x", "other"));
        let faulty = Faulty::new(vec![("terminal.json", Fault::Write)]);
        me.files = &faulty;
        let no = AtomicBool::new(false);
        // Token Manager's part skipped (its key moved after the undo
        // backup): nothing changed before the failure.
        let first = Faulty::new(vec![("app_server.json", Fault::Write)]).meanwhile(|path, n| {
            if path.is_none() && n == 1 {
                keys.put(secrets::POOL_KEY, b"key R");
            }
        });
        let mut skipped = on(&keys, &here("/home/x", "other"));
        skipped.files = &first;
        refused(import(&roots, &sealed, Some("pw"), &skipped, &|_, _| {}, &no), "skipped");
        keys.put(secrets::POOL_KEY, b"key Q");
        write_atomic(&roots[0].1.join("pool.vault"), b"pool, key Q", 0o600).unwrap();
        // Token Manager's pair in, then two of the three others.
        let l = left(import(&roots, &sealed, Some("pw"), &me, &|_, _| {}, &no), "later");
        assert!(l.failed.contains("terminal.json"), "{}", l.failed);
        assert_eq!((l.written, l.new_here, l.settings_written, l.undo_files), (2, 1, true, 1));
        let pieces = l.pool.unwrap();
        assert_eq!((pieces.key, pieces.vault), (Piece::Backups, Piece::Backups));
        assert_eq!(keys.get(secrets::POOL_KEY).unwrap(), b"key P");
        assert!(l.undo_pool && l.again, "{l:?}");
        // (From elsewhere: its arrival marker stays, and still pauses what
        // the undo backup puts back.)
        let text = l.paragraphs(&|p| p.display().to_string()).join("\n");
        assert!(text.contains("Import it to put back Token Manager and the file that was replaced. Token Manager may still pause its accounts when it next opens."), "{text}");

        // A file another program makes after the undo backup is saved is
        // written over, and isn't one the undo backup can put back (code
        // review, 2026-12-18).
        keys.put(secrets::POOL_KEY, b"key Q");
        write_atomic(&roots[0].1.join("pool.vault"), b"pool, key Q", 0o600).unwrap();
        write_atomic(&roots[0].1.join("app_server.json"), b"{\"other\":1}", 0o600).unwrap();
        let clock = roots[0].1.join("clock.json");
        std::fs::remove_file(&clock).unwrap();
        let raced = Faulty::new(vec![("terminal.json", Fault::Write)]).meanwhile(|path, _| {
            if path.is_some_and(|f| f.ends_with("app_server.json")) && !clock.exists() {
                write_atomic(&clock, b"{\"theirs\":1}", 0o600).unwrap();
            }
        });
        let mut again = on(&keys, &here("/home/x", "other"));
        again.files = &raced;
        let l = left(import(&roots, &sealed, Some("pw"), &again, &|_, _| {}, &no), "raced");
        assert_eq!((l.written, l.new_here, l.undo_files), (2, 0, 1));
        let text = l.paragraphs(&|p| p.display().to_string()).join("\n");
        assert!(text.contains("appeared after Backup saved") && text.contains("can’t restore its previous contents"), "{text}");

        // The other way round: a file the undo backup holds, taken away by
        // another program just before Backup writes it. Importing the undo
        // backup puts its earlier copy back, so it is said to be replaced,
        // never new here and staying (code review, 2026-12-18).
        keys.put(secrets::POOL_KEY, b"key Q");
        write_atomic(&roots[0].1.join("pool.vault"), b"pool, key Q", 0o600).unwrap();
        write_atomic(&roots[0].1.join("app_server.json"), b"{\"other\":1}", 0o600).unwrap();
        write_atomic(&clock, b"{\"here\":1}", 0o600).unwrap();
        let taken = Faulty::new(vec![("terminal.json", Fault::Write)]).meanwhile(|path, _| {
            if path.is_some_and(|f| f.ends_with("app_server.json")) && clock.exists() {
                std::fs::remove_file(&clock).unwrap();
            }
        });
        let mut again = on(&keys, &here("/home/x", "other"));
        again.files = &taken;
        let l = left(import(&roots, &sealed, Some("pw"), &again, &|_, _| {}, &no), "taken");
        let text = l.paragraphs(&|p| p.display().to_string()).join("\n");
        assert_eq!((l.written, l.new_here, l.undo_files), (2, 0, 2), "{text}");
        assert!(!text.contains("appeared after Backup saved"), "{text}");
        assert!(text.contains("Token Manager and the 2 files that were replaced") && !text.contains("new here"), "{text}");
        import(&roots, l.undo.as_ref().unwrap(), None, &on(&keys, &here("/home/x", "other")), &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(&clock).unwrap(), b"{\"here\":1}");
        assert_eq!(std::fs::read(roots[0].1.join("app_server.json")).unwrap(), b"{\"other\":1}");

        // A vault here and no key: the undo backup holds the vault alone.
        // Once the import has put in the backup's vault and key, importing
        // the undo backup would put the old vault back beside the backup's
        // key, which can't open it, so it isn't offered (code review,
        // 2026-12-18).
        let (_keyless_dir, keyless) = dirs("later-keyless");
        std::fs::create_dir_all(&keyless[0].1).unwrap();
        write_atomic(&keyless[0].1.join("pool.vault"), b"pool, key Q", 0o600).unwrap();
        write_atomic(&keyless[0].1.join("app_server.json"), b"{\"other\":1}", 0o600).unwrap();
        let none = Memory::default();
        let mut bare = on(&none, &here("/home/x", "other"));
        bare.files = &faulty;
        let l = left(import(&keyless, &sealed, Some("pw"), &bare, &|_, _| {}, &no), "keyless");
        let text = l.paragraphs(&|p| p.display().to_string()).join("\n");
        assert!(l.undo.is_some() && !l.undo_pool && l.undo_files == 0 && !text.contains("Import it to put back"), "{text}");
        assert_eq!(none.get(secrets::POOL_KEY).unwrap(), b"key P");
        // (What importing it would have done.)
        import(&keyless, l.undo.as_ref().unwrap(), None, &on(&none, &here("/home/x", "other")), &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(keyless[0].1.join("pool.vault")).unwrap(), b"pool, key Q");
        assert_eq!(none.get(secrets::POOL_KEY).unwrap(), b"key P");

        // The same with Token Manager's part left as it is: another program
        // puts a key in as Backup checks the key, then its vault as the
        // other files go in. Token Manager is said as it is when the import
        // stops, the backup's own key and vault as the backup's, and the
        // undo backup isn't offered either. Nothing of the pair is written
        // (code review, 2026-12-18).
        for (set, key, vault, read) in [("R", &b"key R"[..], &b"pool, key R"[..], Piece::Changed), ("P", b"key P", b"pool, key P", Piece::Backups)] {
            let (_skip_dir, skipping) = dirs(&format!("later-keyless-skip-{set}"));
            std::fs::create_dir_all(&skipping[0].1).unwrap();
            write_atomic(&skipping[0].1.join("pool.vault"), b"pool, key Q", 0o600).unwrap();
            write_atomic(&skipping[0].1.join("app_server.json"), b"{\"other\":1}", 0o600).unwrap();
            let theirs = Memory::default();
            let at = skipping[0].1.join("pool.vault");
            let meddling = Faulty::new(vec![("terminal.json", Fault::Write)]).meanwhile(|path, n| {
                if path.is_none() && n == 1 {
                    theirs.put(secrets::POOL_KEY, key);
                }
                if path.is_some_and(|f| f.ends_with("app_server.json")) {
                    write_atomic(&at, vault, 0o600).unwrap();
                }
            });
            let mut skipped = on(&theirs, &here("/home/x", "other"));
            skipped.files = &meddling;
            let l = left(import(&skipping, &sealed, Some("pw"), &skipped, &|_, _| {}, &no), set);
            let text = l.paragraphs(&|p| p.display().to_string()).join("\n");
            let pieces = l.pool.as_ref().unwrap();
            assert_eq!((pieces.vault, pieces.key), (read, read), "{set}: {text}");
            assert_eq!(text.contains("as neither this computer’s nor the backup’s"), read == Piece::Changed, "{set}: {text}");
            assert!(l.undo.is_some() && l.undo_files == 0 && !text.contains("Import it to put back"), "{set}: {text}");
            assert_eq!(std::fs::read(&at).unwrap(), vault, "{set}");
            assert!(!skipping[0].1.join("pool-later.vault").exists(), "{set}");
        }

        // An import that leaves Token Manager out: its undo backup holds the
        // vault and no key, and is offered while the vault here is still
        // that one. Once another program has put in key R and R's vault
        // as the files go in, it isn't: importing it would put vault Q
        // back beside key R.
        let (_plain_dir, plain) = dirs("later-keyless-plain");
        std::fs::create_dir_all(&plain[0].1).unwrap();
        let vault_q = plain[0].1.join("pool.vault");
        write_atomic(&vault_q, b"pool, key Q", 0o600).unwrap();
        write_atomic(&plain[0].1.join("app_server.json"), b"{\"other\":1}", 0o600).unwrap();
        let settings = Choice::selected(inspect(&sealed).unwrap().parts().into_iter().map(|p| p.0).filter(|p| p != &app_of(POOL_PAIR[0])));
        let unkeyed = Memory::default();
        let mut quiet = on(&unkeyed, &here("/home/x", "other"));
        quiet.files = &faulty;
        let l = left(import_only(&plain, &sealed, Some("pw"), &quiet, &settings, &|_, _| {}, &no), "left out");
        assert!(l.pool.is_none() && l.undo_files == 1, "{l:?}");
        // (The desktop saved its settings since, so the next import writes
        // them again. It would leave alone a file already the backup's.)
        write_atomic(&plain[0].1.join("app_server.json"), b"{\"other\":2}", 0o600).unwrap();
        let meddling = Faulty::new(vec![("terminal.json", Fault::Write)]).meanwhile(|path, _| {
            if path.is_some_and(|f| f.ends_with("app_server.json")) {
                unkeyed.put(secrets::POOL_KEY, b"key R");
                write_atomic(&vault_q, b"pool, key R", 0o600).unwrap();
            }
        });
        let mut meddled = on(&unkeyed, &here("/home/x", "other"));
        meddled.files = &meddling;
        let l = left(import_only(&plain, &sealed, Some("pw"), &meddled, &settings, &|_, _| {}, &no), "left out, then changed");
        let text = l.paragraphs(&|p| p.display().to_string()).join("\n");
        assert!(l.pool.is_none() && l.undo.is_some() && l.undo_files == 0 && !text.contains("Import it to put back"), "{text}");
        import(&plain, l.undo.as_ref().unwrap(), None, &on(&unkeyed, &here("/home/x", "other")), &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(&vault_q).unwrap(), b"pool, key Q");
        assert_eq!(unkeyed.get(secrets::POOL_KEY).unwrap(), b"key R");

        // Only Token Manager's part went in before the first other file
        // failed: the undo backup puts back its files and key, and says the
        // accounts may still pause.
        let p = pool("later-pause", false);
        let l = left(p.import(&Faulty::new(vec![("terminal.json", Fault::Write)])), "paused");
        let text = l.paragraphs(&|p| p.display().to_string()).join("\n");
        assert!(l.undo_pool && text.contains("Import it to put back Token Manager’s files and key. Token Manager may still pause its accounts when it next opens.") && !text.contains("back as it was"), "{text}");
    }

    /// Once Token Manager's part is in, its lock is let go, and a running
    /// Token Manager can use what Backup put there before a later file
    /// fails. What the import then says of Token Manager is read again,
    /// and nothing of it is put back (code review, 2026-12-18).
    #[test]
    fn a_later_failure_says_token_manager_as_it_is_then() {
        let report = |p: &Pool, faulty: &Faulty| {
            let l = left(p.import(faulty), "later");
            let text = l.paragraphs(&|p| p.display().to_string()).join("\n");
            (l.pool.unwrap(), text)
        };
        // Taken away.
        let p = pool("now-gone", false);
        let vault = p.path("pool.vault");
        let faulty = Faulty::new(vec![("terminal.json", Fault::Write)]).meanwhile(|path, _| {
            if path.is_some_and(|f| f.ends_with("terminal.json")) {
                std::fs::remove_file(&vault).unwrap();
            }
        });
        let (pieces, text) = report(&p, &faulty);
        assert_eq!((pieces.vault, pieces.key), (Piece::Gone, Piece::Backups), "{text}");
        assert!(!text.contains("accounts and its key in the login keyring here are the backup’s"), "{text}");
        assert!(!vault.exists() && p.key() == b"key P");

        // Opened, its accounts paused, and saved: the markers are used.
        let p = pool("now-saved", false);
        let at = |f: &str| p.path(f);
        let faulty = Faulty::new(vec![("terminal.json", Fault::Write)]).meanwhile(|path, _| {
            if path.is_some_and(|f| f.ends_with("terminal.json")) {
                write_atomic(&at("pool.vault"), b"pool, key P, paused", 0o600).unwrap();
                std::fs::remove_file(at("pool-restored.json")).unwrap();
                std::fs::remove_file(at("pool-arrived.json")).unwrap();
            }
        });
        let (pieces, text) = report(&p, &faulty);
        assert_eq!((pieces.vault, pieces.restored, pieces.arrived), (Piece::Changed, Piece::AsItWas, Piece::AsItWas), "{text}");
        assert!(!text.contains("here are the backup’s") && !text.contains("reload its files") && !text.contains("pause its accounts"), "{text}");
        assert_eq!(p.read("pool.vault").as_deref(), Some(&b"pool, key P, paused"[..]));

        // Its lock refused to the read: the files and markers unchecked.
        let p = pool("now-locked", false);
        let mut faulty = Faulty::new(vec![("terminal.json", Fault::Write)]);
        faulty.refuse_lock = Some(2);
        let (pieces, text) = report(&p, &faulty);
        assert_eq!((pieces.vault, pieces.restored, pieces.key), (Piece::Unchecked, Piece::Unchecked, Piece::Backups), "{text}");
        assert!(text.contains("couldn’t check whether Token Manager will pause"), "{text}");

        for skipped in [false, true] {
            let p = pool_fixture("now-saved-before-passwords", false, true);
            let vault = p.path("pool.vault");
            let faulty = Faulty::new(vec![("passwords.vault", Fault::Write)]).meanwhile(|path, n| {
                if skipped && path.is_none() && n == 1 {
                    p.keys.put(secrets::POOL_KEY, b"key R");
                }
                if path.is_some_and(|f| f.ends_with("passwords.vault")) {
                    write_atomic(&vault, b"pool saved again", 0o600).unwrap();
                }
            });
            let (pieces, text) = report(&p, &faulty);
            assert_eq!(std::fs::read(&vault).unwrap(), b"pool saved again");
            assert_eq!(p.key(), if skipped { b"key R" } else { b"key P" });
            assert!(text.contains("passwords.vault"), "{text}");
            assert_eq!(pieces.vault, Piece::Changed, "skipped={skipped}: {text}");
        }
    }

    #[test]
    fn passwords_names_a_selective_undo_when_the_pool_cannot_be_put_back() {
        let p = pool_fixture("passwords-with-keyless-pool", true, true);
        p.keys.delete(secrets::POOL_KEY.attributes).unwrap();
        p.keys.put(secrets::PASSWORDS_KEY, b"local key");
        let vault = p.path("passwords.vault");
        write_atomic(&vault, b"local vault", 0o600).unwrap();
        let faulty = Faulty::new(vec![]).meanwhile(|path, n| {
            if n == 0 && path.is_some_and(|f| f.ends_with("passwords.vault")) {
                p.keys.error_after_store.store(true, Ordering::Relaxed);
                p.keys.fail_readback.store(true, Ordering::Relaxed);
            }
        });
        let l = left(p.import(&faulty), "unconfirmed Passwords key with a keyless pool in the undo");
        let undo = l.undo.as_ref().unwrap();
        let report = l.paragraphs(&|p| p.display().to_string()).join("\n");
        assert_eq!(p.keys.get(secrets::PASSWORDS_KEY).as_deref(), Some(b"incoming key".as_slice()));
        assert_eq!(std::fs::read(&vault).unwrap(), b"local vault");
        assert!(report.contains(&format!("import “{}” with only Passwords checked", undo.display())), "{report}");
        assert!(!report.contains("Import it to put back") && !report.contains(&format!("Import “{}” to restore", undo.display())), "{report}");
        let parts = inspect(undo).unwrap().parts().into_iter().map(|(name, ..)| name).collect::<Vec<_>>();
        let choice = Choice::only(&["Passwords".into()], &parts).unwrap();
        let me = on(&p.keys, &here("/home/x", "other"));
        import_only(&p.roots, undo, None, &me, &choice, &|_, _| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(vault).unwrap(), b"local vault");
        assert_eq!(p.keys.get(secrets::PASSWORDS_KEY).as_deref(), Some(b"local key".as_slice()));
        assert_eq!(p.read("pool.vault").as_deref(), Some(b"pool, key P".as_slice()));
        assert_eq!(p.read("pool-later.vault").as_deref(), Some(b"agy, key P".as_slice()));
        assert_eq!(p.key(), b"key P");
    }

    /// A finished import that couldn't confirm a keyring write names the
    /// import of its undo backup with only that item's part checked. The
    /// whole undo backup can put an old Token Manager vault back beside the
    /// key the import brought.
    #[test]
    fn an_unconfirmed_keyring_write_names_an_undo_of_its_part_alone() {
        let cases: [(&str, &[secrets::Kept], &str, &str, bool); 4] = [
            ("github", &[secrets::GITHUB], "GitHub", "GitHub", false),
            ("github-with-pool-key", &[secrets::GITHUB], "GitHub", "GitHub", true),
            ("telegram", &[secrets::TELEGRAM_SESSION], "Telegram sign-in", "Telegram", false),
            ("diskbackup", &[secrets::DISKBACKUP_KEY, secrets::DISKBACKUP_GOOGLE], "DiskBackup", "DiskBackup", false),
        ];
        let (mut advised, mut expected) = (Vec::new(), Vec::new());
        for (tag, items, name, part, pool_key_here) in cases {
            let (base, roots) = dirs(&format!("unconfirmed-{tag}"));
            let (_src, source) = dirs(&format!("unconfirmed-{tag}-source"));
            let keys = Memory::default();
            let me = on(&keys, &here("/home/local", "local"));
            let no = AtomicBool::new(false);
            let input = base.path().join("input.olo-backup");
            keys.put(secrets::POOL_KEY, b"new key");
            write_atomic(&source[0].1.join("pool.vault"), b"new vault", 0o600).unwrap();
            for k in items {
                keys.put(*k, b"incoming");
            }
            export(&source, &input, &words("pw"), &me, &|_, _| {}, &no).unwrap();
            let vault = roots[0].1.join("pool.vault");
            write_atomic(&vault, b"old vault", 0o600).unwrap();
            if pool_key_here {
                keys.put(secrets::POOL_KEY, b"old key");
            } else {
                keys.delete(secrets::POOL_KEY.attributes).unwrap();
            }
            for k in items {
                keys.put(*k, b"local");
            }
            *keys.unconfirmed.lock().unwrap() = items.to_vec();
            let imported = import(&roots, &input, Some("pw"), &me, &|_, _| {}, &no).unwrap_or_else(|e| panic!("{tag}: {e}"));
            let undo = imported.before.expect("an undo backup");
            // (Every note that names the undo backup, its path as UNDO.)
            let named = undo.display().to_string();
            advised.push(imported.notes.iter().filter(|n| n.contains(&named)).map(|n| n.replace(&named, "UNDO")).collect::<Vec<_>>());
            expected.push(vec![format!(
                "{name}: writing to the login keyring failed, and Backup couldn’t check whether the value changed. To restore what was here before, import “UNDO” with only {part} checked."
            )]);
            assert!(items.iter().all(|k| keys.get(*k).as_deref() == Some(b"incoming".as_slice())), "{tag}");
            let parts: Vec<String> = inspect(&undo).unwrap().parts().into_iter().map(|p| p.0).collect();
            let choice = Choice::only(&[part.into()], &parts).unwrap_or_else(|e| panic!("{tag}: {e}"));
            import_only(&roots, &undo, None, &me, &choice, &|_, _| {}, &no).unwrap_or_else(|e| panic!("{tag}: {e}"));
            assert!(items.iter().all(|k| keys.get(*k).as_deref() == Some(b"local".as_slice())), "{tag}");
            assert_eq!(std::fs::read(&vault).unwrap(), b"new vault", "{tag}");
            assert_eq!(keys.get(secrets::POOL_KEY).as_deref(), Some(b"new key".as_slice()), "{tag}");
        }
        assert_eq!(advised, expected);
    }

    /// A member named another way to the same file (`config//pool.vault`)
    /// is the same member: left alone with the rest of the pool's pair by a
    /// keyless backup from another computer, never written by its parts
    /// (Astra's second review, 2026-11-28, #8).
    #[test]
    fn a_member_named_another_way_is_the_same_member() {
        assert_eq!(normal(Path::new("config//pool.vault")).as_deref(), Some("config/pool.vault"));
        assert_eq!(normal(Path::new("config/./pool.vault")).as_deref(), Some("config/pool.vault"));
        assert_eq!(normal(Path::new("config/../pool.vault")), None);
        assert_eq!(normal(Path::new("/config/pool.vault")), None);
    }

    /// The pool's key that can't be put in the keyring (the one here
    /// couldn't be saved first) leaves the pair as it is here too, never a
    /// vault put back that its key can't open (Astra's second review,
    /// 2026-11-28, #6).
    #[test]
    fn the_pools_pair_comes_only_with_its_key() {
        let (base, mac) = dirs("pair-key-mac");
        let (_target, other) = dirs("pair-key-other");
        let no = AtomicBool::new(false);
        std::fs::create_dir_all(&mac[0].1).unwrap();
        write_atomic(&mac[0].1.join("pool.vault"), b"pool, key P", 0o600).unwrap();
        let a = Memory::default();
        a.put(secrets::POOL_KEY, b"key P");
        let sealed = base.path().join("sealed.olo-backup");
        export(&mac, &sealed, &words("pw"), &on(&a, &here("/home/alice", "mac")), &|_, _| {}, &no).unwrap();
        std::fs::create_dir_all(&other[0].1).unwrap();
        write_atomic(&other[0].1.join("pool.vault"), b"pool, key Q", 0o600).unwrap();
        let b = Memory::default();
        b.put(secrets::POOL_KEY, b"key Q");
        b.refuse_pool_put.store(true, Ordering::SeqCst);
        assert!(import(&other, &sealed, Some("pw"), &on(&b, &here("/home/x", "other")), &|_, _| {}, &no).is_err());
        assert_eq!(std::fs::read(other[0].1.join("pool.vault")).unwrap(), b"pool, key Q", "the vault put back without its key");
        assert_eq!(b.get(secrets::POOL_KEY).unwrap(), b"key Q");
    }

    /// An open backup has no keys: on another computer it leaves the
    /// vaults there alone, and says so.
    #[test]
    fn open_onto_another_computer_leaves_the_vaults() {
        let (base, mac) = dirs("open-mac");
        let (_target, other) = dirs("open-other");
        let no = AtomicBool::new(false);
        std::fs::create_dir_all(&mac[0].1).unwrap();
        write_atomic(&mac[0].1.join("passwords.vault"), b"vault A", 0o600).unwrap();
        std::fs::write(mac[0].1.join("terminal.json"), b"{}").unwrap();
        let file = base.path().join("b.olo-backup");
        export(&mac, &file, &Seal::Open, &on(&Memory::default(), &here("/home/ben", "mac")), &|_, _| {}, &no).unwrap();
        std::fs::create_dir_all(&other[0].1).unwrap();
        write_atomic(&other[0].1.join("passwords.vault"), b"vault B", 0o600).unwrap();
        let i = import(&other, &file, None, &on(&Memory::default(), &here("/home/x", "other")), &|_, _| {}, &no).unwrap();
        assert_eq!(std::fs::read(other[0].1.join("passwords.vault")).unwrap(), b"vault B");
        assert!(other[0].1.join("terminal.json").exists());
        assert!(i.notes.iter().any(|n| n.starts_with("Passwords: left as it is")), "{:?}", i.notes);
    }

    /// Without a keyring, an undo backup can still save ordinary files,
    /// but an import that needs to store a key is refused.
    #[test]
    fn without_a_keyring() {
        let (base, roots) = dirs("nokeyring");
        let no = AtomicBool::new(false);
        std::fs::create_dir_all(&roots[0].1).unwrap();
        std::fs::write(roots[0].1.join("terminal.json"), b"{}").unwrap();
        let file = base.path().join("b.olo-backup");
        let me = here("/home/ben", "mac");
        export(&roots, &file, &Seal::Open, &on(&None_, &me), &|_, _| {}, &no).unwrap();
        let i = import(&roots, &file, None, &on(&None_, &me), &|_, _| {}, &no).unwrap();
        let undo = i.before.unwrap();
        let manifest = inspect(&undo).unwrap();
        assert!(manifest.sealed.is_none() && manifest.secrets.is_empty());
        assert_eq!(undo.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(undo.parent().unwrap()).unwrap().count(), 1, "only the undo archive belongs here");
        let k = Memory::default();
        k.put(secrets::PASSWORDS_KEY, b"key A");
        write_atomic(&roots[0].1.join("passwords.vault"), b"vault A", 0o600).unwrap();
        let sealed = base.path().join("s.olo-backup");
        export(&roots, &sealed, &words("pw"), &on(&k, &me), &|_, _| {}, &no).unwrap();
        write_atomic(&roots[0].1.join("passwords.vault"), b"vault here", 0o600).unwrap();
        assert!(import(&roots, &sealed, Some("pw"), &on(&None_, &here("/home/x", "other")), &|_, _| {}, &no).is_err());
        assert_eq!(std::fs::read(roots[0].1.join("passwords.vault")).unwrap(), b"vault here");
        assert!(export(&roots, &base.path().join("k.olo-backup"), &Seal::Keyring, &on(&None_, &me), &|_, _| {}, &no).is_err());
    }

    /// A sealed backup takes the saved Wi-Fi networks along, passwords and
    /// all: another computer saves those it hasn't, keeps its own, and
    /// hears which (enterprise ones) stayed behind. An open one, and the
    /// backup made before an import, read none (no password asked of
    /// NetworkManager for them).
    #[test]
    fn wifi_networks_come_along() {
        let (base, mac) = dirs("wifi-mac");
        let (_target, other) = dirs("wifi-other");
        let no = AtomicBool::new(false);
        std::fs::create_dir_all(&mac[0].1).unwrap();
        std::fs::write(mac[0].1.join("terminal.json"), b"{}").unwrap();
        let theirs = Nets(Mutex::new(vec![wifi("Home", Some("hunter22")), wifi("Cafe", None), wifi("Office", Some("old"))]), vec!["eduroam".into()]);
        let k = Memory::default();
        let from = here("/home/ben", "mac");
        let file = base.path().join("b.olo-backup");
        let m = export(&mac, &file, &words("pw"), &Here { system: &NoSystem, keyring: &k, files: &Disk, networks: &theirs, origin: from.clone() }, &|_, _| {}, &no).unwrap();
        assert!(m.secrets.iter().any(|s| s == "Wi-Fi networks"));
        let raw = std::fs::read(&file).unwrap();
        for secret in [&b"hunter22"[..], b"eduroam"] {
            assert!(!raw.windows(secret.len()).any(|w| w == secret), "sealed: {}", String::from_utf8_lossy(secret));
        }
        let open = export(&mac, &base.path().join("o.olo-backup"), &Seal::Open, &Here { system: &NoSystem, keyring: &k, files: &Disk, networks: &theirs, origin: from.clone() }, &|_, _| {}, &no).unwrap();
        assert!(open.secrets.is_empty());

        std::fs::create_dir_all(&other[0].1).unwrap();
        std::fs::write(other[0].1.join("deskcalc.json"), b"{}").unwrap();
        let ours = Nets(Mutex::new(vec![wifi("Office", Some("new"))]), Vec::new());
        let k2 = Memory::default();
        let i = import(&other, &file, Some("pw"), &Here { system: &NoSystem, keyring: &k2, files: &Disk, networks: &ours, origin: here("/home/b", "thinkpad") }, &|_, _| {}, &no).unwrap();
        let now = ours.0.lock().unwrap().clone();
        assert_eq!(now.iter().map(|n| n.name()).collect::<Vec<_>>(), ["Office", "Home", "Cafe"]);
        assert_eq!(now[0].psk.as_deref(), Some("new"), "its own kept");
        assert_eq!(now[1].psk.as_deref(), Some("hunter22"));
        assert!(i.notes.iter().any(|n| n == "Wi-Fi: 2 networks saved here, “Home” and “Cafe”."), "{:?}", i.notes);
        assert!(i.notes.iter().any(|n| n.contains("“eduroam” didn’t come along (an enterprise network")), "{:?}", i.notes);
        assert!(i.notes.iter().any(|n| n.starts_with("Bluetooth devices and Touch ID")), "{:?}", i.notes);
        // (The backup made first asked for no network's password.)
        assert!(inspect(i.before.as_ref().unwrap()).unwrap().secrets.iter().all(|s| s != "Wi-Fi networks"));
        // No NetworkManager there: said so.
        let i = import(&other, &file, Some("pw"), &on(&k2, &here("/home/b", "thinkpad")), &|_, _| {}, &no).unwrap();
        assert!(i.notes.iter().any(|n| n.contains("no NetworkManager")), "{:?}", i.notes);
    }

    #[test]
    fn a_keyring_change_during_import_keeps_the_newer_local_entry_and_explains_why() {
        crate::test_language::in_language("de", || {
            let (base, source) = dirs("changed-login");
            let (_target, roots) = dirs("changed-login-target");
            let no = AtomicBool::new(false);
            let keys = Memory::default();
            let file = base.path().join("incoming.olo-backup");
            let mut me = on(&keys, &here("/home/alice", "here"));
            keys.put(secrets::GITHUB, b"incoming");
            write_atomic(&source[0].1.join("terminal.json"), b"terminal", 0o600).unwrap();
            export(&source, &file, &words("pw"), &me, &|_, _| {}, &no).unwrap();
            keys.put(secrets::GITHUB, b"earlier");
            let update = Faulty::new(Vec::new()).meanwhile(|path, _| {
                if path.is_some_and(|p| p.ends_with("terminal.json")) {
                    keys.put(secrets::GITHUB, b"newer");
                }
            });
            me.files = &update;
            let result = import(&roots, &file, Some("pw"), &me, &|_, _| {}, &no).unwrap();
            assert_eq!(keys.get(secrets::GITHUB).unwrap(), b"newer");
            assert!(result.notes.iter().any(|n| n.contains("GitHub") && n.contains("geändert") && !n.contains("couldn")), "{:?}", result.notes);
        });
    }

    #[test]
    fn german_wifi_exports_use_the_wire_name_and_legacy_wifi_can_be_left_out() {
        crate::test_language::in_language("de", || {
            let (base, source) = dirs("wifi-german");
            let (_target, other) = dirs("wifi-english");
            let no = AtomicBool::new(false);
            let keys = Memory::default();
            let from = Nets(Mutex::new(vec![wifi("Test network", Some("fixture"))]), Vec::new());
            let mut me = on(&keys, &here("/home/local", "local"));
            me.networks = &from;
            write_atomic(&source[0].1.join("terminal.json"), b"terminal", 0o600).unwrap();
            let file = base.path().join("new.olo-backup");
            let manifest = export(&source, &file, &words("pw"), &me, &|_, _| {}, &no).unwrap();
            let mut old = manifest.clone();
            old.secrets = vec!["WLAN-Netze".into()];
            let mut archive = open_file(File::open(&file).unwrap()).unwrap();
            let encrypted = archive.entries().unwrap().nth(1).unwrap().unwrap();
            let mut fixture = tar::Builder::new(zstd::Encoder::new(File::create(base.path().join("old.olo-backup")).unwrap(), 1).unwrap());
            append(&mut fixture, MANIFEST, &serde_json::to_vec(&old).unwrap(), 0o644).unwrap();
            fixture.append(&encrypted.header().clone(), encrypted).unwrap();
            fixture.into_inner().unwrap().finish().unwrap();

            olo_kit::words::set("en");
            let file = base.path().join("old.olo-backup");
            let displayed: Vec<_> = inspect(&file).unwrap().parts().into_iter().map(|p| p.0).collect();
            let choice = Choice::only(&["Terminal".into()], &displayed).unwrap();
            let networks = Nets(Mutex::default(), Vec::new());
            me.networks = &networks;
            import_only(&other, &file, Some("pw"), &me, &choice, &|_, _| {}, &no).unwrap();
            assert_eq!(std::fs::read(other[0].1.join("terminal.json")).unwrap(), b"terminal");
            assert_eq!((manifest.secrets, displayed, networks.0.lock().unwrap().len()), (vec!["Wi-Fi networks".to_owned()], vec!["Terminal".to_owned(), WIFI_PART.to_owned()], 0));
        });
    }

    #[test]
    fn either_token_manager_name_selects_one_complete_part() {
        let (base, source) = dirs("aliases");
        let home = here("/home/sam", "source");
        let no = AtomicBool::new(false);
        let names = ["Token Manager", "Token manager", "Token Pool", "token pool"];
        let mut files = vec!["token-manager.json", "token_manager.json", "Token-Manager.json", "token_pool.json", "token-pool.json"];
        std::fs::create_dir_all(&source[0].1).unwrap();
        std::fs::write(source[0].1.join("terminal.json"), b"other").unwrap();
        let keys = Memory::default();
        for vaults in [false, true] {
            if vaults {
                files.extend(["pool.json", "pool.vault", "pool-later.vault"]);
                keys.put(secrets::POOL_KEY, b"fixture");
            }
            for name in &files {
                std::fs::write(source[0].1.join(name), name.as_bytes()).unwrap();
            }
            let parts: Vec<_> = parts_here(&source, &NoSystem).into_iter().map(|p| p.0).collect();
            let from = on(&keys, &home);
            let full = base.path().join("all.olo-backup");
            let all = export(&source, &full, &words("pw"), &from, &|_, _| {}, &no).unwrap();
            let saved: Vec<_> = all.parts().into_iter().map(|p| p.0).collect();
            assert_eq!(saved, ["Terminal", "Token Pool"]);
            for selector in names.into_iter().chain(["Terminal"]) {
                let accounts = selector != "Terminal";
                let expected = if accounts { files.as_slice() } else { &["terminal.json"] };
                let key = accounts && vaults;
                let selection = [selector.to_owned()];
                let only = Choice::only(&selection, &parts).unwrap();
                let archive = base.path().join("chosen.olo-backup");
                let m = export_only(&source, &archive, &words("pw"), &from, &only, &|_, _| {}, &no).unwrap();
                assert_eq!(m.files.len(), expected.len());
                for name in expected {
                    assert!(m.files.iter().any(|f| f.path == format!("config/{name}")));
                }
                assert_eq!(m.secrets.contains(&secrets::POOL_KEY.what.to_owned()), key);

                let (_dir, dest) = dirs("selected");
                let ring = Memory::default();
                let only = Choice::only(&selection, &saved).unwrap();
                let i = import_only(&dest, &full, Some("pw"), &on(&ring, &home), &only, &|_, _| {}, &no).unwrap();
                assert_eq!((i.files, i.secrets), (expected.len(), usize::from(key)));
                assert_eq!(ring.get(secrets::POOL_KEY), key.then(|| b"fixture".to_vec()));
                for name in expected {
                    assert!(dest[0].1.join(name).is_file());
                }
            }
        }
    }

    /// A backup of everything brings back only what's chosen (Ben: "maybe
    /// i have an export with everything but i just want to include token
    /// pooler settings/accounts for my import"), the rest left as it is;
    /// and an export holds only what's chosen.
    #[test]
    fn only_the_parts_chosen() {
        let (base, mac) = dirs("parts-mac");
        let (_target, other) = dirs("parts-other");
        let no = AtomicBool::new(false);
        std::fs::create_dir_all(&mac[0].1).unwrap();
        std::fs::write(mac[0].1.join("terminal.json"), b"{\"font\":14}").unwrap();
        std::fs::write(mac[0].1.join("pool.json"), b"{\"order\":1}").unwrap();
        write_atomic(&mac[0].1.join("pool-later.vault"), b"sidecar", 0o600).unwrap();
        write_atomic(&mac[0].1.join("pool.vault"), b"pool sealed with key P", 0o600).unwrap();
        write_atomic(&mac[0].1.join("passwords.vault"), b"vault A", 0o600).unwrap();
        let a = Memory::default();
        a.put(secrets::POOL_KEY, b"key P");
        a.put(secrets::PASSWORDS_KEY, b"key A");
        a.put(secrets::GITHUB, b"ghp_token");
        let theirs = Nets(Mutex::new(vec![wifi("Home", Some("hunter22"))]), Vec::new());
        let from = here("/home/ben", "mac");
        let file = base.path().join("all.olo-backup");
        let m = export(&mac, &file, &words("pw"), &Here { system: &NoSystem, keyring: &a, files: &Disk, networks: &theirs, origin: from.clone() }, &|_, _| {}, &no).unwrap();
        let parts: Vec<String> = m.parts().into_iter().map(|p| p.0).collect();
        assert_eq!(parts, ["GitHub", "Passwords", "Terminal", "Token Pool", WIFI_PART]);
        assert!(Choice::only(&["Nope".into()], &parts).unwrap_err().contains("“Nope”"));

        // Onto another computer: Token Manager alone.
        std::fs::create_dir_all(&other[0].1).unwrap();
        std::fs::write(other[0].1.join("terminal.json"), b"{\"font\":11}").unwrap();
        write_atomic(&other[0].1.join("passwords.vault"), b"vault B", 0o600).unwrap();
        let b = Memory::default();
        b.put(secrets::PASSWORDS_KEY, b"key B");
        let ours = Nets::default();
        let only = Choice::only(&["Token Manager".into()], &parts).unwrap();
        assert_eq!(Choice::only(&["token pool".into()], &parts).unwrap(), only);
        let there = Here { system: &NoSystem, keyring: &b, files: &Disk, networks: &ours, origin: here("/home/b", "thinkpad") };
        let i = import_only(&other, &file, Some("pw"), &there, &only, &|_, _| {}, &no).unwrap();
        assert_eq!((i.files, i.secrets), (3, 1));
        assert_eq!(std::fs::read(other[0].1.join("pool.vault")).unwrap(), b"pool sealed with key P");
        assert_eq!(std::fs::read(other[0].1.join("pool-later.vault")).unwrap(), b"sidecar");
        assert_eq!(std::fs::read(other[0].1.join("pool.json")).unwrap(), b"{\"order\":1}");
        assert_eq!(b.get(secrets::POOL_KEY).unwrap(), b"key P");
        assert!(other[0].1.join("pool-arrived.json").exists(), "its accounts come in paused");
        // The rest as it was here.
        assert_eq!(std::fs::read(other[0].1.join("terminal.json")).unwrap(), b"{\"font\":11}");
        assert_eq!(std::fs::read(other[0].1.join("passwords.vault")).unwrap(), b"vault B");
        assert_eq!(b.get(secrets::PASSWORDS_KEY).unwrap(), b"key B");
        assert_eq!(b.get(secrets::GITHUB), None);
        assert!(ours.0.lock().unwrap().is_empty(), "no Wi-Fi network");
        // What was here, all of it, saved first.
        let before: Vec<String> = inspect(i.before.as_ref().unwrap()).unwrap().parts().into_iter().map(|p| p.0).collect();
        assert!(before.contains(&"Terminal".to_string()) && before.contains(&"Passwords".to_string()), "{before:?}");

        // An export of Terminal alone: nothing else, no secret, no network.
        let t = export_only(
            &mac,
            &base.path().join("t.olo-backup"),
            &words("pw"),
            &Here { system: &NoSystem, keyring: &a, files: &Disk, networks: &theirs, origin: from },
            &Choice::only(&["Terminal".into()], &parts).unwrap(),
            &|_, _| {},
            &no,
        )
        .unwrap();
        assert_eq!(t.parts().into_iter().map(|p| p.0).collect::<Vec<_>>(), ["Terminal"]);
        let raw = std::fs::read(base.path().join("t.olo-backup")).unwrap();
        assert!(t.secrets.is_empty() && !raw.is_empty());
    }

    #[test]
    fn this_computers_parts() {
        let (_base, roots) = dirs("parts-here");
        std::fs::create_dir_all(&roots[0].1).unwrap();
        std::fs::write(roots[0].1.join("terminal.json"), b"{}").unwrap();
        std::fs::write(roots[0].1.join("pool.json"), b"{}").unwrap();
        let parts = parts_here(&roots, &NoSystem);
        let names: Vec<&str> = parts.iter().map(|p| p.0.as_str()).collect();
        // Its apps' files, and what goes only in a sealed backup
        // (DiskBackup's key and its Google sign-in among them, and the
        // Remote Desktop password, back to this computer only).
        assert_eq!(names, ["DiskBackup", "GitHub", "Passwords", "Remote Desktop", "Telegram", "Terminal", "Token Pool", WIFI_PART]);
        assert_eq!(parts.iter().find(|p| p.0 == "Terminal").map(|p| (p.1, p.2)), Some((1, 2)));
    }

    #[test]
    fn a_changed_seal_is_found() {
        let key = [7u8; 32];
        let plain: Vec<u8> = (0..(CHUNK * 2 + 100)).map(|i| i as u8).collect();
        let sealed = seal(&key, &plain);
        assert_eq!(unseal(&key, &sealed).unwrap().as_slice(), &plain[..]);
        assert!(unseal(&[8u8; 32], &sealed).is_err(), "another key");
        let mut changed = sealed.clone();
        changed[CHUNK + 100] ^= 1;
        assert!(unseal(&key, &changed).is_err(), "a byte changed");
        assert!(unseal(&key, &sealed[..21 + CHUNK + 16]).is_err(), "cut short at a piece's end");
        assert_eq!(unseal(&key, &seal(&key, b"")).unwrap().as_slice(), b"");
    }

    /// On another computer, displays known only by their port are
    /// another's: their settings stay behind; monitors' come along.
    #[test]
    fn displays_by_port_stay_behind() {
        let json = br#"{"display":{"scale":2.0,"main":"DP-1","outputs":{"eDP-1":{"scale":2.0},"Apple Computer Inc StudioDisplay 0x1D4440B7":{"scale":2.0}}},"tiling":{"modes":[{"workspace":3,"display":"eDP-1","mode":"auto_tiling"},{"workspace":2,"display":"Apple Computer Inc StudioDisplay 0x1D4440B7","mode":"auto_tiling"}]},"newer":{"kept":true}}"#;
        let v: serde_json::Value = serde_json::from_slice(&without_connectors(json).unwrap()).unwrap();
        assert!(v["display"]["main"].is_null());
        assert_eq!(v["display"]["outputs"].as_object().unwrap().keys().collect::<Vec<_>>(), ["Apple Computer Inc StudioDisplay 0x1D4440B7"]);
        assert_eq!(v["tiling"]["modes"].as_array().unwrap().len(), 1);
        assert_eq!(v["newer"]["kept"], true, "what a newer Olo saved comes along");
        assert!(serde_json::from_value::<Settings>(v).is_ok());
        assert_eq!(without_connectors(br#"{"display":{"main":"Dell Inc. DELL S2425HS 8K08534","outputs":{}}}"#), None);
    }

    #[test]
    fn a_cross_computer_import_preserves_numbers_and_escapes_home_paths() {
        for old in ["/home/sam", "/home/sam\"\\old"] {
            let new = "/home/new\"\\name";
            let (base, source) = dirs("settings-source");
            let (_target, target) = dirs("settings-target");
            let file = base.path().join("in.olo-backup");
            let keys = Memory::default();
            let no = AtomicBool::new(false);
            let number = "184467440737095516161";
            let path = serde_json::to_string(&format!("{old}/src")).unwrap();
            let settings = format!(r#"{{"display":{{"main":"DP-1","newer":{number}}},"newer":{number}}}"#);
            fixture_file(&source[0].1.join("app_server.json"), settings.as_bytes());
            fixture_file(&source[0].1.join("places.json"), format!(r#"{{"path":{path},"newer":{number}}}"#).as_bytes());
            export(&source, &file, &Seal::Open, &on(&keys, &here(old, "source")), &|_, _| {}, &no).unwrap();
            import(&target, &file, None, &on(&keys, &here(new, "other")), &|_, _| {}, &no).unwrap();
            let read = |name: &str| serde_json::from_slice::<Fields>(&std::fs::read(target[0].1.join(name)).unwrap()).unwrap();
            let places = read("places.json");
            assert_eq!(serde_json::from_str::<String>(places["path"].get()).unwrap(), format!("{new}/src"));
            assert_eq!(places["newer"].get(), number);
            let settings = read("app_server.json");
            assert_eq!(settings["newer"].get(), number);
            let display: Fields = serde_json::from_str(settings["display"].get()).unwrap();
            assert_eq!(display["newer"].get(), number);
            assert_eq!(display["main"].get(), "null");
        }
    }

    #[test]
    fn moves_paths_to_the_new_home() {
        assert_eq!(rehome("\"/home/ben\"", "/home/ben", "/home/b").as_deref(), Some("\"/home/b\""));
        assert_eq!(rehome("cd /home/ben/src && ls", "/home/ben", "/home/b").as_deref(), Some("cd /home/b/src && ls"));
        assert_eq!(rehome("/home/benjamin /x/home/ben", "/home/ben", "/home/b"), None);
        assert_eq!(rehome("nothing here", "/home/ben", "/home/b"), None);
        assert_eq!(rehome("/home/ben", "/home/ben", "/home/ben"), None);
    }

    #[test]
    fn a_stopped_import_saves_the_report_without_its_password() {
        crate::test_language::in_language("de", || {
            let (base, roots) = dirs("stopped-home");
            let (_source, source) = dirs("stopped-input");
            let state = &roots[1].1;
            let home = base.path().to_str().unwrap();
            let keys = Memory::default();
            let no = AtomicBool::new(false);
            let mut me = on(&keys, &here(home, "local"));
            for name in ["clock.json", "terminal.json", "places.json"] {
                fixture_file(&source[0].1.join(name), b"from the backup");
            }
            fixture_file(&roots[0].1.join("clock.json"), b"original");
            let file = base.path().join("settings.olo-backup");
            let password = "synthetic passphrase";
            export(&source, &file, &words(password), &me, &|_, _| {}, &no).unwrap();
            let selected = inspect_found(&file).unwrap();
            let choice = Choice::selected(["Clock".into(), "Terminal".into()]);
            let files = Faulty::new(vec![("terminal.json", Fault::PermissionDenied)]);
            me.files = &files;
            let result = import_selected(&roots, &selected, Some(password), &me, &choice, &|_, _| {}, &no);
            let Report::Stopped(_) = Report::finished(state, &selected, choice.clone(), result, None) else { panic!("expected a stopped import") };
            let saved = Remembered::read(state).expect("Backup lost the report on close");
            assert_eq!(saved.again(&selected.manifest), choice);
            let (card, undo) = saved.card.unwrap();
            assert!(card.contains(&olo_kit::tr!("You don’t have permission to change “{}”.", "~/config/terminal.json")), "{card}");
            assert!(!card.contains(home) && !card.contains("Permission denied"), "{card}");
            let undo = undo.unwrap();
            assert!(undo.is_file() && card.contains(&name_of(&undo)));
            let report = state.join(Remembered::PATH);
            assert_eq!(report.metadata().unwrap().mode() & 0o777, 0o600);
            assert!(!std::fs::read_to_string(&report).unwrap().contains(password));
            let exported = export(&roots, &base.path().join("again.olo-backup"), &Seal::Open, &me, &|_, _| {}, &no).unwrap();
            assert!(exported.files.iter().all(|f| !f.path.ends_with("import.json")));
        });
    }

    #[test]
    fn a_truncated_backup_is_damaged_and_changes_nothing() {
        let setup = Pruning::new();
        let bytes = std::fs::read(&setup.incoming).unwrap();
        for end in [bytes.len() / 2, bytes.len() - 1] {
            std::fs::write(&setup.incoming, &bytes[..end]).unwrap();
            let result = import(&setup.roots, &setup.incoming, None, &setup.here(), &|_, _| {}, &setup.cancel);
            assert_eq!(refused(result, "truncated archive"), olo_kit::words::tr("The backup is damaged."));
            assert_eq!(std::fs::read(setup.roots[0].1.join("clock.json")).unwrap(), b"before");
            assert!(std::fs::read_dir(&setup.dir).unwrap().next().is_none());
        }
    }

    #[test]
    fn inspect_and_import_refuse_a_fifo_without_waiting_for_a_writer() {
        in_own_scratch(|| {
            let setup = Pruning::new();
            let pipe = setup.base.path().join("pipe.olo-backup");
            let name = CString::new(pipe.as_os_str().as_bytes()).unwrap();
            // SAFETY: the test owns the folder and the NUL-terminated name.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            assert!(inspect(&pipe).is_err());
            refused(import(&setup.roots, &pipe, None, &setup.here(), &|_, _| {}, &setup.cancel), "pipe");
            assert_eq!(std::fs::read(setup.roots[0].1.join("clock.json")).unwrap(), b"before");
        });
    }

    #[test]
    fn refuses_what_isnt_a_backup() {
        let (base, roots) = dirs("bad");
        let junk = base.path().join("junk.olo-backup");
        std::fs::write(&junk, b"not a backup").unwrap();
        assert_eq!(inspect(&junk).unwrap_err(), olo_kit::words::tr("This isn’t an Olo backup."));
        // Names that would land outside the roots are not ours.
        assert_eq!(target(&roots, Path::new("config/../../etc/passwd")), None);
        assert_eq!(target(&roots, Path::new("/etc/passwd")), None);
        assert_eq!(target(&roots, Path::new("other/x.json")), None);
        assert_eq!(target(&roots, Path::new("config")), None);
        assert_eq!(target(&roots, Path::new("config/a/b.json")), Some(roots[0].1.join("a/b.json")));
        assert!(left_out("state/screens/agent/x") && left_out("state/backups") && !left_out("state/screensaver.json"));
        // (Token Manager's Antigravity notice is this computer's own.)
        assert!(left_out("state/pool/agy-notice.json") && !left_out("state/pool-activity.json"));
    }

    #[test]
    fn names_apps() {
        assert_eq!(app_of("config/app_server.json"), "Desktop (Preferences)");
        assert_eq!(app_of("config/terminal.json"), "Terminal");
        assert_eq!(app_of("state/notifications/history.json"), "Notifications");
        assert_eq!(app_of("config/deskcalc.json"), "DeskCalc");
        assert_eq!(app_of("config/some-thing.json"), "Some thing");
    }

    #[test]
    fn power_alone_can_be_undone_without_any_local_settings() {
        let (base, source) = dirs("power-only");
        let (_other, roots) = dirs("power-local");
        let no = AtomicBool::new(false);
        let keys = Memory::default();
        let mut incoming = Tuning::default();
        incoming.plan.chosen.insert("balanced/0000:01:00.0".into(), "cooler".into());
        let mut previous = incoming.clone();
        previous.plan.chosen.insert("balanced/0000:01:00.0".into(), "fastest".into());
        let system = Tuned::default();
        let here = Here { system: &system, keyring: &keys, files: &Disk, networks: &NoNets, origin: here("/home/ben", "thinkpad") };
        let file = base.path().join("power.olo-backup");
        *system.0.lock().unwrap() = Some(serde_json::to_vec(&incoming).unwrap());
        export(&source, &file, &Seal::Open, &here, &|_, _| {}, &no).unwrap();
        *system.0.lock().unwrap() = Some(serde_json::to_vec(&previous).unwrap());
        let changed = import(&roots, &file, None, &here, &|_, _| {}, &no).unwrap();
        assert_eq!(system.1.lock().unwrap().as_slice(), [incoming]);
        import(&roots, &changed.before.unwrap(), None, &here, &|_, _| {}, &no).unwrap();
        assert_eq!(system.1.lock().unwrap().last(), Some(&previous));
        *system.0.lock().unwrap() = Some(b"{".to_vec());
        let err = import(&roots, &file, None, &here, &|_, _| {}, &no).unwrap_err().to_string();
        assert!(err.contains(gpu_tuning::FILE));
        assert_eq!(system.0.lock().unwrap().as_deref(), Some(b"{".as_slice()));
    }

    /// The GPUs' tuning, kept by root outside the settings' folders, goes
    /// in a backup and comes back as it was; from another computer, only
    /// what each power mode puts them on, this one's clocks kept.
    #[test]
    fn the_gpus_tuning_comes_along() {
        let (base, roots) = dirs("gpus");
        let no = AtomicBool::new(false);
        std::fs::create_dir_all(&roots[0].1).unwrap();
        std::fs::write(roots[0].1.join("terminal.json"), b"{}").unwrap();
        let mut theirs = Tuning::default();
        theirs.gpus.push(gpu_tuning::GpuTune { pci: "0000:00:02.0".into(), preset: gpu_tuning::Preset::Fastest, min_mhz: Some(1600), ..Default::default() });
        theirs.plan.chosen.insert("balanced/0000:01:00.0".into(), "cooler".into());
        let tuned = Tuned::default();
        *tuned.0.lock().unwrap() = Some(serde_json::to_vec(&theirs).unwrap());
        let k = Memory::default();
        let origin = here("/home/ben", "thinkpad");
        let file = base.path().join("g.olo-backup");
        let m = export(&roots, &file, &Seal::Open, &Here { system: &tuned, keyring: &k, files: &Disk, networks: &NoNets, origin: origin.clone() }, &|_, _| {}, &no).unwrap();
        assert!(m.files.iter().any(|f| f.path == GPUS));
        assert!(m.parts().iter().any(|p| p.0 == POWER_PART), "{:?}", m.parts());
        // Here, changed since: put back as it was.
        let here_now = Tuned::default();
        let i = import(&roots, &file, None, &Here { system: &here_now, keyring: &k, files: &Disk, networks: &NoNets, origin: origin.clone() }, &|_, _| {}, &no).unwrap();
        assert_eq!(here_now.1.lock().unwrap().as_slice(), [theirs.clone()], "{:?}", i.notes);
        // The same again: nothing to set, no password asked.
        let i = import(&roots, &file, None, &Here { system: &here_now, keyring: &k, files: &Disk, networks: &NoNets, origin: origin.clone() }, &|_, _| {}, &no).unwrap();
        assert_eq!(here_now.1.lock().unwrap().len(), 1, "{:?}", i.notes);
        // Another computer: its plan, this one's clocks.
        let mut ours = Tuning::default();
        ours.gpus.push(gpu_tuning::GpuTune { pci: "0000:00:02.0".into(), preset: gpu_tuning::Preset::Cooler, max_mhz: Some(900), ..Default::default() });
        let other = Tuned::default();
        *other.0.lock().unwrap() = Some(serde_json::to_vec(&ours).unwrap());
        let i = import(&roots, &file, None, &Here { system: &other, keyring: &k, files: &Disk, networks: &NoNets, origin: here("/home/b", "mac") }, &|_, _| {}, &no).unwrap();
        let set = other.1.lock().unwrap().clone();
        assert_eq!(set.len(), 1);
        assert_eq!((&set[0].gpus, &set[0].plan), (&ours.gpus, &theirs.plan));
        assert!(i.notes.iter().any(|n| n.starts_with("Power: what each power mode")), "{:?}", i.notes);
        // Not allowed (the password dialog dismissed): said, nothing else lost.
        let i = import(&roots, &file, None, &Here { system: &NoSystem, keyring: &k, files: &Disk, networks: &NoNets, origin: origin.clone() }, &|_, _| {}, &no).unwrap();
        assert!(i.notes.iter().any(|n| n.starts_with("Power: the GPUs’ tuning is as it was here.")), "{:?}", i.notes);
        assert!(i.files > 0);
    }

    /// Deskbar's widgets from another computer: one measuring what this
    /// one hasn't measures its default, each said; what it has, kept.
    #[test]
    fn deskbar_widgets_measure_what_is_here() {
        let mut s = Settings::default();
        let w = |id, measure| olo_protocol::deskbar::Widget::new(id, measure);
        use olo_protocol::deskbar::Measure;
        s.deskbar.widgets = vec![
            w(1, Measure::Gpu { pci: Some("0000:01:00.0".into()) }),
            w(2, Measure::Network { interface: Some("wlp0s20f3".into()), down: true, up: true }),
            w(3, Measure::Space { mount: "/data".into() }),
            w(4, Measure::Cpu { cores: true }),
            w(5, Measure::Disk { device: Some("nvme0n1".into()), read: true, write: false }),
        ];
        let json = serde_json::to_string(&s).unwrap().replacen(r#""pci":"#, r#""newer":184467440737095516161,"pci":"#, 1);
        let here = meters::Sources {
            gpus: vec![("0000:00:02.0".into(), "Intel".into())],
            disks: vec![("nvme0n1".into(), "SSD".into())],
            interfaces: vec![("enp1s0".into(), "Ethernet".into())],
            ..Default::default()
        };
        let (moved, said) = widgets_here(json.as_bytes(), &here).unwrap();
        assert!(std::str::from_utf8(&moved).unwrap().contains("184467440737095516161"));
        let s: Settings = serde_json::from_slice(&moved).unwrap();
        let m: Vec<Measure> = s.deskbar.widgets.iter().map(|w| w.measure.clone()).collect();
        assert_eq!(
            m,
            [
                Measure::Gpu { pci: None },
                Measure::Network { interface: None, down: true, up: true },
                Measure::Space { mount: "/".into() },
                Measure::Cpu { cores: true },
                Measure::Disk { device: Some("nvme0n1".into()), read: true, write: false }
            ]
        );
        assert_eq!(said.len(), 3, "{said:?}");
        assert!(said[0].contains("“0000:01:00.0”") && said[0].ends_with("the GPU it started on instead."), "{said:?}");
        // All of it here: nothing to change.
        assert!(widgets_here(&serde_json::to_vec(&s).unwrap(), &here).is_none());
    }

    /// Token Manager's machine-local CA keys/certs/locks/shell helpers must never
    /// be exported into a backup (so CA private keys cannot leak into open
    /// backups or overwrite another machine's proxy trust), while pool.vault
    /// and pool.json are still backed up.
    #[test]
    fn token_pool_ca_keys_and_local_helpers_are_left_out_of_backups() {
        let (_base, roots) = dirs("pool-ca-left-out");
        std::fs::create_dir_all(&roots[0].1).unwrap();
        std::fs::write(roots[0].1.join("pool.json"), b"{}").unwrap();
        std::fs::write(roots[0].1.join("pool-ca.key"), b"PRIVATE-KEY").unwrap();
        std::fs::write(roots[0].1.join("pool-agy-ca.key"), b"AGY-PRIVATE-KEY").unwrap();
        std::fs::write(roots[0].1.join("pool-ca.pem"), b"CERT").unwrap();
        std::fs::write(roots[0].1.join("pool-agy-ca.pem"), b"AGY-CERT").unwrap();
        std::fs::write(roots[0].1.join("pool-ca-bundle.pem"), b"BUNDLE").unwrap();
        std::fs::write(roots[0].1.join("pool-ca.lock"), b"").unwrap();
        std::fs::write(roots[0].1.join("pool-clients.lock"), b"").unwrap();
        std::fs::write(roots[0].1.join("pool-agy.env"), b"HTTPS_PROXY=x\n").unwrap();
        std::fs::write(roots[0].1.join("pool-agy.sh"), b"agy() { :; }\n").unwrap();

        let collected: Vec<String> = collect(&roots, &Protected::new(&roots, &Disk).unwrap()).unwrap().into_iter().map(|(n, _)| n).collect();
        assert!(collected.iter().any(|n| n == "config/pool.json"), "pool.json should be backed up: {collected:?}");
        for forbidden in [
            "config/pool-ca.key",
            "config/pool-agy-ca.key",
            "config/pool-ca.pem",
            "config/pool-agy-ca.pem",
            "config/pool-ca-bundle.pem",
            "config/pool-ca.lock",
            "config/pool-clients.lock",
            "config/pool-agy.env",
            "config/pool-agy.sh",
        ] {
            assert!(!collected.iter().any(|n| n == forbidden), "{forbidden} must never be backed up: {collected:?}");
        }
    }

    fn private_backup_panel(language: &str) -> bool {
        let mut profile = None;
        olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
            let root = profile.insert(test_dir::new("backup-panel-")).path();
            cmd.env_clear()
                .current_dir(root)
                .env("HOME", root)
                .env("XDG_RUNTIME_DIR", root)
                .env("TMPDIR", root)
                .env("OLO_SOCKET", root.join("no-display"))
                .env("OLO_LANGUAGE", language)
                .env("OLO_DATA", Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"))
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
                .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent");
        })
        .is_some()
    }

    #[test]
    fn a_completed_import_respects_settings_changed_while_the_panel_waited() {
        use olo_kit::{WindowOptions, lint::Lint};
        if private_backup_panel("en") {
            return;
        }
        let mut lint = Lint::new();
        let (dir, source) = dirs("backup-window");
        let path = dir.path().join("settings.olo-backup");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/local", "here"));
        let cancel = AtomicBool::new(false);
        let mut saved = Settings::default();
        saved.keyboard.repeat_rate_hz = 47;
        write_atomic(&source[0].1.join("app_server.json"), &serde_json::to_vec(&saved).unwrap(), 0o600).unwrap();
        export(&source, &path, &Seal::Open, &me, &|_, _| {}, &cancel).unwrap();
        for conflict in [false, true] {
            let (_target, target) = dirs("backup-window-target");
            let selected = inspect_found(&path).unwrap();
            let result = import(&target, &path, None, &me, &|_, _| {}, &cancel);
            let report = Report::finished(&target[1].1, &selected, Choice::all(), result, Some(&Settings::default()));
            crate::set_for_tests(crate::lint::fresh_prefs());
            let nodes = lint.tree_after(
                &WindowOptions::new("Backup", 548.0, 462.0).fits_content(),
                |cx| PanelView::new(crate::panel::Panel::Backup, Default::default(), cx),
                move |v, cx| {
                    let st = state_of(v).unwrap();
                    st.tab = 1;
                    st.take(Report::Inspected(selected.path.clone(), Ok(selected)));
                    st.pressed().unwrap();
                    // The desktop tells Preferences about an edit before
                    // the completed import reaches this window.
                    {
                        let mut prefs = crate::prefs();
                        let live = prefs.settings.as_mut().unwrap();
                        live.tip_delay_ms = 777;
                        if conflict {
                            live.keyboard.repeat_rate_hz = 42;
                        }
                    }
                    let (tx, rx) = channel();
                    st.rx = Some(rx);
                    tx.send(report).unwrap();
                    cx.notify();
                },
            );
            let live = crate::prefs().settings.clone().unwrap();
            assert_eq!(live.tip_delay_ms, 777);
            assert_eq!(live.keyboard.repeat_rate_hz, if conflict { 42 } else { 47 });
            assert_eq!(nodes.iter().any(|n| n.name.as_deref().is_some_and(|name| name.contains("the running desktop may save its own settings"))), conflict);
        }
    }

    #[test]
    fn tracker_opens_the_latest_backup_after_export_or_preview_and_preserves_an_import() {
        use olo_kit::{WindowOptions, lint};
        if private_backup_panel("en") {
            return;
        }
        let (dir, source) = dirs("pending-choice");
        write_atomic(&source[0].1.join("terminal.json"), b"terminal", 0o600).unwrap();
        let first = dir.path().join("first.olo-backup");
        let latest = dir.path().join("latest.olo-backup");
        export(&source, &first, &words("fixture"), &on(&Memory::default(), &here("/home/x", "here")), &|_, _| {}, &AtomicBool::new(false)).unwrap();
        std::fs::copy(&first, &latest).unwrap();
        crate::set_for_tests(crate::lint::fresh_prefs());
        let _lint = lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Backup", 548.0, 462.0).fits_content(), |cx| PanelView::new(crate::panel::Panel::Backup, Default::default(), cx));
        let finish = || {
            lint::until_drawn(&window, "Backup to finish reading the file", |v, _| {
                let st = state_of(v).unwrap();
                st.pending_preview.is_none() && matches!(st.phase, Phase::Idle)
            });
            lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes)
        };
        for export in [true, false] {
            let (first, latest) = (first.clone(), latest.clone());
            window.update(move |v, cx| {
                let st = state_of(v).unwrap();
                st.unlock.update(cx, |field, cx| field.set_text("previous password", cx));
                if export {
                    st.work(true, true, |send, _| send(Report::Exported("draft".into(), Err("Canceled".into()))));
                } else {
                    let src = first.clone();
                    st.work(false, false, move |send, _| {
                        let result = inspect_found(&src);
                        send(Report::Inspected(src, result));
                    });
                }
                open_later(first);
                st.take_opened();
                open_later(latest);
                st.take_opened();
                cx.notify();
            });
            let nodes = finish();
            assert!(nodes.iter().any(|n| n.name.as_deref().is_some_and(|name| name.contains("latest.olo-backup"))), "export={export}: {nodes:?}");
            assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Import") && !n.enabled), "the old password unlocked Import");
        }
        window.update(move |v, cx| {
            let st = state_of(v).unwrap();
            st.work(false, true, |send, _| send(Report::Imported(Err("This import failed.".into()))));
            open_later(first);
            st.take_opened();
            cx.notify();
        });
        assert!(finish().iter().any(|n| n.name.as_deref().is_some_and(|name| name.contains("This import failed."))));
        let alerts = olo_kit::ask_windows_with(std::time::Duration::from_secs(10), |cx, reply| {
            if cx.window_title().as_ref() == "Preferences" {
                cx.flush_then(move |cx| {
                    let refused = olo_kit::agent::tree(cx).nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("Another import is already running")));
                    cx.close_window();
                    let _ = reply.send(refused);
                });
            }
        });
        window.close();
        assert_eq!(alerts, [true]);
    }

    #[test]
    fn backup_passwords_and_reports_follow_the_selected_operation() {
        use olo_kit::{WindowOptions, lint};
        if private_backup_panel("de") {
            return;
        }
        crate::set_for_tests(crate::lint::fresh_prefs());
        let _lint = lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Backup", 548.0, 462.0).fits_content(), |cx| PanelView::new(crate::panel::Panel::Backup, Default::default(), cx));
        let read = || lint::drawn(&window, |cx| {
            let nodes = olo_kit::agent::tree(cx).nodes;
            let fields: Vec<_> = nodes.iter().filter(|n| matches!(n.role.as_str(), "TextInput" | "PasswordInput")).map(|n| n.enabled).collect();
            let labels = nodes.into_iter().filter_map(|n| n.name).collect::<Vec<_>>().join("\n");
            (fields, labels)
        });
        let manifest = Manifest {
            format: FORMAT.into(),
            version: VERSION,
            created: "2026-12-17T14:30:12Z".into(),
            files: ["config/places.json", "state/todo-reminders.json"].map(|s| FileEntry { path: s.into(), size: 18 }).into(),
            from: None,
            sealed: Some(Sealing { with: "passphrase".into(), salt: String::new(), m_kib: 0, passes: 0 }),
            secrets: vec!["GitHub".into()],
            omitted_login: false,
            skipped: Vec::new(),
        };
        let enabled = read().0;
        let sent = manifest.clone();
        window.update(move |v, cx| {
            let st = state_of(v).unwrap();
            st.take(Report::Exported("Sam.olo-backup".into(), Ok(sent.clone())));
            st.parts_rx = None;
            st.parts = Some(sent.parts());
            st.sealed = false;
            cx.notify();
        });
        let (off, saved) = read();
        window.update(move |v, cx| {
            let st = state_of(v).unwrap();
            st.tab = 1;
            st.import_choice = Choice::selected(["Places".to_owned(), "GitHub".to_owned()]);
            st.take(Report::Imported(Ok(Box::new(Imported { manifest, files: 1, secrets: 1, before: None, settings: None, commands: false, notes: Vec::new() }))));
            cx.notify();
        });
        let (locked, imported) = read();
        window.close();
        assert_eq!((enabled, off, locked), (vec![true, true], vec![false, false], vec![false]), "{saved}\n{imported}");
        assert!(saved.contains("verschlüsselt") && saved.contains("18 Byte") && saved.contains("Erinnerungen"), "{saved}");
        assert!(imported.contains("1 Datei") && imported.contains("Orte") && imported.contains("Anmeldung") && !imported.contains("password"), "{imported}");
    }

    #[ignore = "live: headless Save panel"]
    #[test]
    fn export_keeps_the_parts_chosen_before_the_save_panel_opens() {
        use olo_kit::{
            WindowOptions, ask_windows,
            lint::{Lint, settle},
            point,
        };
        use std::time::{Duration, Instant};
        use std::{os::unix::fs::DirBuilderExt as _, process::Command};

        const CHILD: &str = "OLO_BACKUP_EXPORT_TEST_PROFILE";
        const TEST: &str = "backup::tests::export_keeps_the_parts_chosen_before_the_save_panel_opens";
        let invocation = crate::test_invocation::Invocation { marker: "OLO_BACKUP_EXPORT_TEST_PARENT", test: TEST, args: &[TEST, "--exact", "--ignored", "--nocapture"] };
        let Some(profile) = std::env::var_os(CHILD).filter(|_| invocation.is_child()).map(PathBuf::from) else {
            let profile = test_dir::new("olo-backup-export-panel-");
            let home = profile.path().join("home");
            let runtime = profile.path().join("runtime");
            std::fs::create_dir(&home).unwrap();
            std::fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
            let mut child = invocation
                .prepare(&mut Command::new(std::env::current_exe().unwrap()))
                .env(CHILD, profile.path())
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", profile.path().join("config"))
                .env("XDG_STATE_HOME", profile.path().join("state"))
                .env("XDG_CACHE_HOME", profile.path().join("cache"))
                .env("XDG_DATA_HOME", profile.path().join("data"))
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("OLO_SOCKET", runtime.join("no-display"))
                .env("OLO_HEADLESS", "1")
                .env("OLO_LANGUAGE", "en")
                .env("OLO_POOL_PORT", "0")
                .env("OLO_POOL_PROXY_PORT", "0")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("DISPLAY")
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
                .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
                .env_remove("OLO_ARMADA_SOCK")
                .env_remove("OLO_ARMADA_POOL_SOCK")
                .env_remove("SSH_AUTH_SOCK")
                .spawn()
                .unwrap();
            let status = test_child::wait(&mut child, Instant::now() + Duration::from_secs(90));
            assert!(status.success(), "the isolated Export panel test failed");
            return;
        };
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let roots = roots();
        assert!(profile.is_absolute() && home == profile.join("home") && roots.iter().all(|(_, root)| root.starts_with(&profile)));
        crate::set_for_tests(crate::lint::fresh_prefs());
        let _lint = Lint::new();
        write_atomic(&roots[0].1.join("terminal.json"), b"terminal", 0o600).unwrap();
        let window = olo_kit::open_window(WindowOptions::new("Backup", 548.0, 462.0).fits_content(), |cx| PanelView::new(crate::panel::Panel::Backup, Default::default(), cx));
        settle(&window);
        let until = |f: &dyn Fn() -> bool, failure: &str| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !f() {
                assert!(Instant::now() < deadline, "{failure}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let click = |title: &'static str, role: &'static str, label: &'static str| {
            !ask_windows(Duration::from_millis(500), move |cx| {
                if cx.window_title().as_ref() != title {
                    return None;
                }
                let node = olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == role && n.name.as_deref() == Some(label) && n.enabled)?;
                cx.headless_click(point(px(node.x + node.width / 2.0), px(node.y + node.height / 2.0)));
                Some(())
            })
            .is_empty()
        };
        let save_panel_open = || !ask_windows(Duration::from_millis(500), |cx| (cx.window_title().as_ref() == "Export Settings").then_some(())).is_empty();
        let write_password = |st: &State, cx: &mut Cx<PanelView>, password: &str| {
            for field in [&st.password, &st.again] {
                field.update(cx, |field, cx| field.set_text(password, cx));
            }
            cx.notify();
        };
        // Each Save panel chooses the date when it opens. The test can
        // cross midnight, and moves each finished backup out of this folder.
        let saved_archive = || {
            let mut files = std::fs::read_dir(&home).unwrap().map(|entry| entry.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == EXTENSION));
            let saved = files.next();
            assert!(files.next().is_none(), "one Save produced several backups");
            saved
        };
        let mut failures = Vec::new();
        for (sealed, cancel, importing) in [(false, false, false), (true, false, false), (true, true, false), (true, false, true)] {
            let original = if sealed { "original backup password" } else { "" };
            let later = if sealed { "password for next backup" } else { "" };
            window.update(move |v, cx| {
                let st = state_of(v).unwrap();
                st.poll();
                st.sealed = sealed;
                if sealed {
                    st.export_choice = Choice::selected(["Terminal".into()]);
                }
                write_password(st, cx, original);
            });
            until(
                &|| {
                    window.update(|_, cx| cx.notify());
                    click("Backup", "Button", "Export…")
                },
                "the Export button was not ready",
            );
            until(&save_panel_open, "the Save panel did not open");
            if !sealed {
                write_atomic(&roots[0].1.join("clock.json"), b"clock", 0o600).unwrap();
                window.update(|v, _| state_of(v).unwrap().read_parts(None));
                until(
                    &|| {
                        let (tx, rx) = channel();
                        window.update(move |v, cx| {
                            let st = state_of(v).unwrap();
                            st.poll();
                            cx.notify();
                            let _ = tx.send(st.parts.as_ref().is_some_and(|parts| parts.iter().any(|(part, ..)| part == "Clock")) && st.export_choice.has("Clock"));
                        });
                        rx.recv_timeout(Duration::from_millis(500)).unwrap_or(false)
                    },
                    "the refreshed export list did not select Clock",
                );
            }
            if sealed {
                window.update(move |v, cx| write_password(state_of(v).unwrap(), cx, later));
            }
            until(&|| click("Backup", "CheckBox", "Include passwords and sign-ins"), "the sealing checkbox was not ready");
            until(
                &|| {
                    let (tx, rx) = channel();
                    window.update(move |v, _| {
                        let _ = tx.send(state_of(v).unwrap().sealed != sealed);
                    });
                    rx.recv_timeout(Duration::from_millis(500)).unwrap_or(false)
                },
                "the sealing checkbox did not change",
            );
            // Start an import on the other tab with Save still open. Its
            // result comes back after the late answer from Save.
            let (finish, waiting) = channel();
            if importing {
                window.update(move |v, cx| {
                    let st = state_of(v).unwrap();
                    st.tab = 1;
                    st.work(false, false, move |send, _| {
                        if waiting.recv_timeout(Duration::from_secs(20)).is_ok() {
                            send(Report::Imported(Err("Disk full".into())));
                        }
                    });
                    cx.notify();
                });
            }
            let action = if cancel { "Cancel" } else { "Save" };
            until(&|| click("Export Settings", "Button", action), "the Save panel action was not ready");
            until(&|| !save_panel_open(), "the Save panel did not close");
            if importing {
                finish.send(()).unwrap();
                let (tx, rx) = channel();
                until(
                    &|| {
                        let tx = tx.clone();
                        window.update(move |v, cx| {
                            let st = state_of(v).unwrap();
                            st.poll();
                            if matches!(st.phase, Phase::Idle) {
                                let _ = tx.send((st.tab, st.imported.clone()));
                            }
                            cx.notify();
                        });
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(result) => {
                                assert_eq!(result, (1, Some((false, "Not imported: Disk full".into()))), "Save replaced the import report");
                                true
                            }
                            Err(_) => false,
                        }
                    },
                    "the import worker did not finish",
                );
                assert!(saved_archive().is_none(), "Save wrote a backup while importing");
            } else if cancel {
                assert!(saved_archive().is_none(), "Cancel saved a backup");
            } else {
                until(&|| saved_archive().is_some(), "the backup was not saved");
                let saved = saved_archive().unwrap();
                let selected = inspect_found(&saved).unwrap();
                let manifest = &selected.manifest;
                assert_eq!(manifest.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["config/terminal.json"]);
                let mut files = Vec::new();
                let opened = contents(&selected, sealed.then_some(original), &Memory::default(), |_, _, bytes| {
                    if let Some(bytes) = bytes {
                        files.push(bytes.to_vec());
                    }
                    Ok(())
                });
                if manifest.sealed.is_some() != sealed || opened.is_err() || files != [b"terminal".to_vec()] {
                    failures.push(if sealed { "the archive lost its original password" } else { "the open archive requires a password" });
                }
                std::fs::rename(&saved, profile.join(if sealed { "sealed.olo-backup" } else { "open.olo-backup" })).unwrap();
            }
            let (tx, rx) = channel();
            window.update(move |v, cx| {
                let st = state_of(v).unwrap();
                let _ = tx.send(st.password.read(cx).text() == later && st.again.read(cx).text() == later);
            });
            if !rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                failures.push(if cancel { "Cancel cleared the next password" } else { "Save cleared the next password" });
            }
        }
        window.close();
        if std::env::var_os("HOME").as_deref() != Some(home.as_os_str()) {
            failures.push("the panel test changed the child's HOME");
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// A stopped import in its window, as agents read it. The card stays
    /// through a choice that fails, the undo backup's button on it, with
    /// Import off until a backup is chosen. The same file chosen again
    /// brings back the parts as they were left, by part: a part it hadn't
    /// listed comes unchecked. Another backup at its path, even with the
    /// same time inside, comes with every part.
    #[ignore = "live: rendering, headless windows"]
    #[test]
    fn a_stopped_import_keeps_its_parts_for_the_same_file() {
        use olo_kit::{WindowOptions, commands::UiNode, lint::Lint};

        use crate::{PanelView, panel::Panel};

        crate::set_for_tests(crate::lint::fresh_prefs());
        let (base, roots) = dirs("stopped-view");
        let (_src, source) = dirs("stopped-view-source");
        for (file, words) in [("olo/palette.json", "{}"), ("terminal.json", "{}"), ("olo/desktop.json", "{}")] {
            write_atomic(&source[0].1.join(file), words.as_bytes(), 0o600).unwrap();
        }
        let a = base.path().join("Sam’s settings.olo-backup");
        let keys = Memory::default();
        let me = on(&keys, &here("/home/sam", "Blue"));
        let no = AtomicBool::new(false);
        export(&source, &a, &Seal::Open, &me, &|_, _| {}, &no).unwrap();
        let undo = backups_dir(&roots).unwrap().join("Before import 2026-12-17 14.30.olo-backup");
        write_atomic(&base.path().join("notes.txt"), b"not a backup", 0o600).unwrap();
        let options = WindowOptions::new("Backup", 548.0, 462.0).fits_content();
        let mut lint = Lint::new();

        #[derive(Clone, Copy)]
        enum Then {
            Nothing,
            Unreadable,
            Same,
            // (The same file, listing a part it didn't and without one it did.)
            MorePart,
            // (A copy of it put at its path: another file, its time the same.)
            Replaced,
        }
        let mut tree = |undo: Option<PathBuf>, then: Then| {
            let a = a.clone();
            let bad = base.path().join("notes.txt");
            let state = roots[1].1.clone();
            lint.tree_after(
                &options,
                |cx| PanelView::new(Panel::Backup, Default::default(), cx),
                move |v, cx| {
                    let crate::panel::State::Backup(st) = &mut v.state else { unreachable!() };
                    st.restoring = None;
                    st.tab = 1;
                    st.take(Report::Inspected(a.clone(), inspect_found(&a)));
                    st.import_choice.set("Terminal", false);
                    let (src, choice) = st.pressed().unwrap();
                    let failed = write_error(Path::new("/home/sam/terminal.json"), "/home/sam", &io::Error::from_raw_os_error(libc::EACCES), false);
                    let left = Left {
                        failed,
                        source: src.path.clone(),
                        retry: Retry::Write,
                        pool: None,
                        written: 1,
                        new_here: 0,
                        replaced_without_copy: 0,
                        commands_created: None,
                        settings_written: false,
                        undo,
                        undo_pool: false,
                        undo_files: 1,
                        again: true,
                    };
                    st.take(Report::finished(&state, &src, choice, Err(ImportError::Left(Box::new(left))), None));
                    // After a close or a reload, only the saved report remains.
                    st.remembered = None;
                    st.tab = 0;
                    st.take(Report::Restored(Remembered::read(&state).unwrap()));
                    match then {
                        Then::Nothing => {}
                        Then::Unreadable => {
                            st.take(Report::Inspected(bad.clone(), inspect_found(&bad)));
                        }
                        Then::Same => {
                            st.take(Report::Inspected(bad.clone(), inspect_found(&bad)));
                            st.take(Report::Inspected(a.clone(), inspect_found(&a)));
                        }
                        Then::MorePart => {
                            let mut selected = inspect_found(&a).unwrap();
                            let m = &mut selected.manifest;
                            m.files.retain(|f| !f.path.ends_with("desktop.json"));
                            let mut more = m.files[0].clone();
                            more.path = "config/olo/app_server.json".into();
                            m.files.push(more);
                            st.take(Report::Inspected(a.clone(), Ok(selected)));
                        }
                        Then::Replaced => {
                            let copy = a.with_extension("copy");
                            std::fs::copy(&a, &copy).unwrap();
                            std::fs::rename(&copy, &a).unwrap();
                            st.take(Report::Inspected(a.clone(), inspect_found(&a)));
                        }
                    }
                    cx.notify();
                },
            )
        };
        let card = |t: &[UiNode]| t.iter().find(|n| n.role == "Alert").map(|n| (n.name.clone().unwrap_or_default(), n.value.clone().unwrap_or_default()));
        let named = |t: &[UiNode], role: &str, name: &str| t.iter().find(|n| n.role == role && n.name.as_deref() == Some(name)).cloned();
        let show = olo_kit::words::tr(olo_kit::tracker::LABEL);
        let import = |t: &[UiNode]| named(t, "Button", olo_kit::words::tr("Import")).map(|n| n.enabled);
        let all = olo_kit::words::tr("Select all");
        let parts = |t: &[UiNode]| t.iter().filter(|n| n.role == "CheckBox" && n.name.as_deref() != Some(all)).filter_map(|n| Some((n.name.clone()?, n.checked?))).collect::<Vec<_>>();

        // Stopped: the card, its paragraphs, the undo backup to show;
        // nothing chosen, nothing to import.
        let t = tree(Some(undo.clone()), Then::Nothing);
        let (title, value) = card(&t).expect("the card");
        assert_eq!(title, olo_kit::words::tr("Import stopped part-way"));
        assert!(value.contains("~/terminal.json") && value.contains("\n\n") && value.contains("Before import 2026-12-17 14.30.olo-backup"), "{value}");
        assert!(value.contains(&olo_kit::tr!("Or import “{}” again once the file can be written.", "Sam’s settings.olo-backup")), "{value}");
        assert!(named(&t, "Button", show).is_some_and(|b| b.enabled));
        assert_eq!(import(&t), Some(false));
        assert_eq!(parts(&t), []);
        // (No undo backup: nothing to show.)
        let t = tree(None, Then::Nothing);
        assert!(card(&t).is_some() && named(&t, "Button", show).is_none());

        // A file that isn't a backup: the card stays, the reason beside
        // Import.
        let t = tree(Some(undo.clone()), Then::Unreadable);
        assert!(card(&t).is_some() && named(&t, "Button", show).is_some());
        assert!(t.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("notes.txt"))), "{t:?}");
        assert_eq!(import(&t), Some(false));

        // The same file: the parts as they were left; the card gone.
        let t = tree(Some(undo.clone()), Then::Same);
        assert!(card(&t).is_none());
        assert_eq!(parts(&t), [("Palette".into(), true), ("Terminal".into(), false), ("Tracker".into(), true)]);
        assert_eq!(import(&t), Some(true));
        // Listing another part, before the others: that one unchecked,
        // each other one as it was; the one it no longer lists, gone.
        let t = tree(Some(undo.clone()), Then::MorePart);
        assert_eq!(parts(&t), [(olo_kit::words::tr("Desktop (Preferences)").into(), false), ("Palette".into(), true), ("Terminal".into(), false)]);

        // Another file at that path, the same backup's time inside (a
        // copy of it): every part.
        let t = tree(Some(undo), Then::Replaced);
        assert_eq!(parts(&t), [("Palette".into(), true), ("Terminal".into(), true), ("Tracker".into(), true)]);
    }
}
