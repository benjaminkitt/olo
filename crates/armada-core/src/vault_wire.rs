//! Versioned messages between the Armada daemon and the Vault service. This module takes
//! an established connection. The service entry point decides which connections to give it.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use olo_armada_proto::{VaultFieldPayload, VaultItemDetail, VaultItemSummary, VaultShare, now_ms};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use crate::db::StoredVaultItem;
use crate::vault_store::signing::{Grant, Run, Signed};
use crate::vault_store::{FieldUse, MoveReceipt, VaultAccess, VaultError, VaultStore};

pub const CONFIG: &str = "/etc/olo-armada/vault.json";
pub const ACTIVE_CONFIG: &str = "/etc/olo-armada/vault-active.json";
pub const SOCKET: &str = "/run/olo-agent-armada-vault/vault.sock";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Installation {
    pub daemon_uid: u32,
    pub vault_uid: u32,
    pub state_dir: PathBuf,
}

impl Installation {
    pub fn read() -> io::Result<Option<Self>> {
        Self::read_at(Path::new(CONFIG))
    }

    pub fn active() -> io::Result<Option<Self>> {
        Self::read_at(Path::new(ACTIVE_CONFIG))
    }

    fn read_at(path: &Path) -> io::Result<Option<Self>> {
        let parent = path.parent().unwrap();
        match fs::symlink_metadata(parent) {
            Ok(meta) if meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0 => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            _ => return Err(io::Error::new(io::ErrorKind::PermissionDenied, "The Vault configuration directory must belong to root.")),
        }
        let file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 || meta.len() > 16384 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "The Vault configuration file must belong to root."));
        }
        let installation: Self = serde_json::from_reader(file).map_err(io::Error::other)?;
        if installation.daemon_uid == 0 || installation.vault_uid == 0 || installation.daemon_uid == installation.vault_uid || !installation.state_dir.is_absolute() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "The Vault service needs a separate account from the daemon."));
        }
        Ok(Some(installation))
    }

    pub fn connect(&self) -> io::Result<UnixStream> {
        #[cfg(test)]
        let stream = UnixStream::connect(self.state_dir.join("v.sock"))?;
        #[cfg(not(test))]
        let stream = UnixStream::connect(SOCKET)?;
        if peer_uid(&stream)? != self.vault_uid {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "The Vault socket belongs to the wrong account."));
        }
        stream.set_read_timeout(Some(Duration::from_secs(15)))?;
        stream.set_write_timeout(Some(Duration::from_secs(15)))?;
        Ok(stream)
    }
}

pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut info = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the kernel writes at most len bytes into info and updates len.
    let ret = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut info as *mut libc::ucred).cast(), &mut len) };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != size_of::<libc::ucred>() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Could not verify the Vault peer’s UID."));
    }
    Ok(info.uid)
}

const VERSION: u16 = 1;
// A legacy item includes a ciphertext encoded as a JSON byte array. Allow up to four times
// the public daemon's 4 MiB request limit, plus its envelope and metadata.
const MAX_FRAME: usize = 20 * 1024 * 1024;
const MAX_ITEMS_IN_MOVE: usize = 100_000;
const MAX_MOVE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Message {
    version: u16,
    request: Call,
}

#[derive(Serialize, Deserialize)]
pub enum Call {
    List { tree: String, #[serde(default)] agent: bool },
    Add { item: VaultItemSummary, creator: Option<String>, fields: Vec<VaultFieldPayload> },
    RemoveMany { tree: String, items: Vec<String>, creator: Option<String> },
    ShareMany { tree: String, items: Vec<String>, share: VaultShare, reported_actor: String },
    Read { tree: String, item: String, field: Option<String>, access: VaultAccess, use_for: FieldUse },
    Reserve {
        tree: String,
        item: String,
        role: olo_armada_proto::VaultReleaseRole,
        access: VaultAccess,
    },
    AllowSsh {
        fingerprint: String,
        access: VaultAccess,
    },
    SigningGrant {
        tree: String,
        item: Option<String>,
        grant: Option<Grant>,
        access: VaultAccess,
    },
    PublicKey {
        tree: String,
        item: String,
        access: VaultAccess,
    },
    Put { item: VaultItemSummary, fields: Vec<VaultFieldPayload>, options: olo_armada_proto::VaultOptions, access: VaultAccess },
    /// An item put whole: its fields with their sections and kinds, and its attachments. As
    /// `Put` where `options` are given, else as `Add`. Each attachment's content follows the
    /// call, in its order, a frame of its own ([`olo_armada_proto::VaultFileData`]). A call
    /// of its own, so that an older service refuses it unread rather than dropping anything.
    PutWhole {
        item: VaultItemSummary,
        creator: Option<String>,
        fields: Vec<VaultFieldPayload>,
        files: Vec<super::vault_store::NewFile>,
        options: Option<olo_armada_proto::VaultOptions>,
        access: VaultAccess,
    },
    Outline { tree: String, item: String, access: VaultAccess },
    ReadFile { tree: String, item: String, file: olo_armada_proto::VaultFileRef, offset: u64, access: VaultAccess },
    Edit { tree: String, items: Vec<String>, options: olo_armada_proto::VaultOptions, access: VaultAccess },
    CancelQuestion { tree: String, item: String, id: String, actor: String, denied: bool },
    // An older service must reject this operation even for an existing grant.
    RequestSignature {
        confirmation: Option<super::vault_store::signing::Confirmation>,
        tree: String,
        item: String,
        request: olo_armada_proto::ReleaseSigning,
        run: Run,
        access: VaultAccess,
    },
    SshKeys { tree: String },
    SshSign { tree: String, item: String, blob: Vec<u8>, data: Vec<u8>, flags: u32, reported_actor: String },
    Move { rows: usize },
    Expire,
    Check,
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Build(Option<String>),
    List(Vec<VaultItemSummary>),
    Added(VaultItemSummary),
    Ok,
    Read(VaultItemDetail),
    Outline(olo_armada_proto::VaultItemOutline),
    File(olo_armada_proto::VaultFileContent),
    Reserved(Option<String>),
    PublicKey(olo_armada_proto::VaultReleaseRole, String, String),
    Granted(Vec<olo_armada_proto::GrantedKey>),
    Asked(olo_armada_proto::SigningQuestion),
    Signed(Signed),
    SshKeys(Vec<(Vec<u8>, String, String)>),
    Signature(Vec<u8>),
    Moved(MoveReceipt),
    Expired { items: Vec<VaultItemSummary>, next: Option<i64> },
    Refused { code: String, message: String },
}

fn read_frame<T: DeserializeOwned>(stream: &mut impl Read) -> io::Result<T> {
    read_budgeted_frame(stream, &mut (MAX_FRAME + 4))
}

fn read_budgeted_frame<T: DeserializeOwned>(stream: &mut impl Read, remaining: &mut usize) -> io::Result<T> {
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Vault message is too large"));
    }
    *remaining = remaining.checked_sub(4 + len).ok_or_else(|| io::Error::new(io::ErrorKind::FileTooLarge, "The old Vault exceeds the byte limit for a move."))?;
    let mut body = Zeroizing::new(vec![0; len]);
    stream.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Vault message could not be decoded"))
}

fn write_frame(stream: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    write_budgeted_frame(stream, value, &mut (MAX_FRAME + 4))
}

fn write_budgeted_frame(stream: &mut impl Write, value: &impl Serialize, remaining: &mut usize) -> io::Result<()> {
    let mut body = Zeroizing::new(Vec::new());
    serde_json::to_writer(&mut *body, value).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Vault message could not be encoded"))?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Vault message is too large"));
    }
    *remaining = remaining.checked_sub(4 + body.len()).ok_or_else(|| io::Error::new(io::ErrorKind::FileTooLarge, "The old Vault exceeds the byte limit for a move."))?;
    stream.write_all(&(body.len() as u32).to_be_bytes())?;
    stream.write_all(&body)
}

pub fn ask(mut stream: impl Read + Write, request: Call) -> io::Result<Reply> {
    write_frame(&mut stream, &Message { version: VERSION, request })?;
    read_frame(&mut stream)
}

/// [`Call::PutWhole`] asked, its attachments' contents (`files`, in the call's order) sent
/// after it.
pub fn ask_with_files(mut stream: impl Read + Write, request: Call, files: &[Zeroizing<Vec<u8>>]) -> io::Result<Reply> {
    write_frame(&mut stream, &Message { version: VERSION, request })?;
    for content in files {
        write_frame(&mut stream, &olo_armada_proto::VaultFileData::encode(content))?;
    }
    read_frame(&mut stream)
}

/// Attachments with their contents, as an item imported whole brings them.
type FilesRead = Vec<(crate::vault_store::NewFile, Zeroizing<Vec<u8>>)>;

/// The contents of attachments `files`, read from `stream` where they follow a
/// [`Call::PutWhole`]: each a frame no larger than its size says.
fn read_files(stream: &mut impl Read, files: &[crate::vault_store::NewFile]) -> Result<FilesRead, VaultError> {
    if let Some(why) = crate::vault_store::NewFile::refusal(files) {
        return Err(VaultError::Invalid(why));
    }
    let unread = || VaultError::Invalid("An attachment’s content could not be read.");
    files
        .iter()
        .map(|file| {
            // (Its base64, quoted, and the frame's length.)
            let mut remaining = 4 + 2 + (file.size as usize).div_ceil(3) * 4;
            let data: olo_armada_proto::VaultFileData = read_budgeted_frame(stream, &mut remaining).map_err(|_| unread())?;
            let content = data.decode().filter(|content| content.len() as u64 == file.size).ok_or_else(unread)?;
            Ok((file.clone(), content))
        })
        .collect()
}

pub fn move_legacy(mut stream: impl Read + Write, key: Zeroizing<[u8; 32]>, rows: &[StoredVaultItem]) -> Result<MoveReceipt, VaultError> {
    if rows.len() > MAX_ITEMS_IN_MOVE {
        return Err(VaultError::Invalid("The old Vault has too many items to move in one request."));
    }
    write_frame(&mut stream, &Message { version: VERSION, request: Call::Move { rows: rows.len() } })?;
    let mut remaining = MAX_MOVE_BYTES - key.len();
    stream.write_all(&*key)?;
    drop(key);
    for row in rows {
        write_budgeted_frame(&mut stream, row, &mut remaining).map_err(move_frame_error)?;
    }
    match read_frame(&mut stream)? {
        Reply::Moved(receipt) => Ok(receipt),
        Reply::Refused { message, .. } => Err(VaultError::Move(message)),
        _ => Err(VaultError::Invalid("The Vault service did not confirm the move. The old Vault is intact.")),
    }
}

pub fn serve_one(store: &VaultStore, mut stream: impl Read + Write) -> io::Result<()> {
    serve_with_move_limit(store, &mut stream, MAX_MOVE_BYTES, now_ms)
}

pub(crate) fn serve_with_move_limit(store: &VaultStore, mut stream: impl Read + Write, move_limit: usize, clock: impl FnOnce() -> i64) -> io::Result<()> {
    let Message { version, request } = read_frame(&mut stream)?;
    let answer =
        if version == VERSION { answer(store, &mut stream, request, move_limit, clock()) } else { Err(VaultError::Invalid("The Vault service and the Armada daemon use different protocol versions.")) };
    let reply = answer.unwrap_or_else(|error| {
        let code = match error {
            VaultError::Missing => "not_found",
            VaultError::Unshared => "vault_unshared",
            VaultError::NotCreator => "vault_forbidden",
            VaultError::Field => "vault_field_forbidden",
            VaultError::File => "vault_file_missing",
            VaultError::SshKey => "vault_key_missing",
            _ => "vault_service_error",
        };
        Reply::Refused { code: code.to_owned(), message: error.to_string() }
    });
    write_frame(&mut stream, &reply)
}

fn answer(store: &VaultStore, stream: &mut impl Read, request: Call, move_limit: usize, at: i64) -> Result<Reply, VaultError> {
    Ok(match request {
        Call::List { tree, agent } => Reply::List(store.list(&tree, agent, at)?),
        Call::Add { item, creator, fields } => Reply::Added(store.add(item, creator.as_deref(), &fields)?),
        Call::RemoveMany { tree, mut items, creator } => {
            items.sort_unstable();
            items.dedup();
            store.remove_many(&tree, &items, creator.as_deref())?;
            Reply::Ok
        }
        Call::ShareMany { tree, mut items, share, reported_actor } => {
            items.sort_unstable();
            items.dedup();
            store.share_many(&tree, &items, share, &reported_actor, at)?;
            Reply::Ok
        }
        Call::Read { tree, item, field, access, use_for } => Reply::Read(store.read(&tree, &item, field.as_deref(), &access, use_for, at)?),
        Call::Reserve { tree, item, role, access } => Reply::Reserved(store.reserve(&tree, &item, role, &access, at)?),
        Call::AllowSsh { fingerprint, access } => {
            store.allow_ssh(&fingerprint, &access)?;
            Reply::Ok
        }
        Call::SigningGrant { tree, item, grant, access } => Reply::Granted(store.grant_signing(&tree, item.as_deref(), grant, &access, at)?),
        Call::PublicKey { tree, item, access } => {
            let (role, fingerprint, spki) = store.public_key(&tree, &item, &access)?;
            Reply::PublicKey(role, fingerprint, spki)
        }
        Call::Put { mut item, fields, options, access } => {
            if access.agent {
                return Err(VaultError::Invalid("Only a person can choose Key Use."));
            }
            item.created_by = access.reported_actor;
            item.share = VaultShare::Off;
            Reply::Added(store.put(item, None, &fields, &[], options, at)?)
        }
        Call::PutWhole { mut item, creator, fields, files, options, access } => {
            let files = read_files(stream, &files)?;
            match options {
                Some(options) => {
                    if access.agent {
                        return Err(VaultError::Invalid("Only a person can choose Key Use."));
                    }
                    item.created_by = access.reported_actor;
                    item.share = VaultShare::Off;
                    Reply::Added(store.put(item, None, &fields, &files, options, at)?)
                }
                None => Reply::Added(store.put(item, creator.as_deref(), &fields, &files, Default::default(), at)?),
            }
        }
        Call::Outline { tree, item, access } => Reply::Outline(store.outline(&tree, &item, &access, at)?),
        Call::ReadFile { tree, item, file, offset, access } => Reply::File(store.read_file(&tree, &item, &file, offset, &access, at)?),
        Call::Edit { tree, mut items, options, access } => {
            items.sort_unstable();
            items.dedup();
            store.edit(&tree, &items, &options, &access, at)?;
            Reply::Ok
        }
        Call::CancelQuestion { tree, item, id, actor, denied } => {
            store.cancel_question(&tree, &item, &id, &actor, denied)?;
            Reply::Ok
        }
        Call::RequestSignature { tree, item, request, run, access, confirmation } => store.sign_release((&tree, &item), &request, &run, &access, confirmation, at)?,

        Call::SshKeys { tree } => Reply::SshKeys(store.ssh_keys(&tree, at)?),
        Call::SshSign { tree, item, blob, data, flags, reported_actor } => Reply::Signature(store.ssh_sign((&tree, &item), &blob, &data, flags, &reported_actor, at)?),
        Call::Check => Reply::Build(crate::engine::own_build_sha256()),
        Call::Expire => {
            let (items, next) = store.expire(at)?;
            Reply::Expired { items, next }
        }
        Call::Move { rows } => {
            if rows > MAX_ITEMS_IN_MOVE {
                return Err(VaultError::Invalid("The old Vault has too many items to move in one request."));
            }
            let mut key = Zeroizing::new([0; 32]);
            let mut remaining = move_limit.checked_sub(key.len()).ok_or(VaultError::Invalid("The old Vault exceeds the byte limit for a move."))?;
            stream.read_exact(&mut *key)?;
            let mut items: Vec<StoredVaultItem> = Vec::new();
            for _ in 0..rows {
                items.push(read_budgeted_frame(stream, &mut remaining).map_err(move_frame_error)?);
            }
            Reply::Moved(store.move_legacy(key, &items)?)
        }
    })
}

fn move_frame_error(why: io::Error) -> VaultError {
    if why.kind() == io::ErrorKind::FileTooLarge { VaultError::Invalid("The old Vault exceeds the byte limit for a move.") } else { why.into() }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use olo_armada_proto::VaultFieldPayload;

    use super::*;
    use crate::engine::tests::TestDir;
    use crate::{Db, VaultCrypto, vault::KEY_FILE};

    fn scratch() -> TestDir {
        TestDir(std::env::temp_dir().join(format!("armada-vault-test-{}", olo_armada_proto::new_id())))
    }

    fn with_service<T>(store: &VaultStore, ask: impl FnOnce(UnixStream) -> T) -> T {
        let (client, server) = UnixStream::pair().unwrap();
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);
        for stream in [&client, &server] {
            stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
            stream.set_write_timeout(Some(HANG_GUARD)).unwrap();
        }
        std::thread::scope(|scope| {
            let request = scope.spawn(|| serve_one(store, server).unwrap());
            let answer = ask(client);
            request.join().unwrap();
            answer
        })
    }

    fn field(key: &str, value: &str) -> VaultFieldPayload {
        VaultFieldPayload { key: key.to_owned(), label: key.to_owned(), value: value.to_owned(), secret: true, section: None, kind: None }
    }

    fn old_item(db: &Db, crypto: &VaultCrypto, tree: &str, id: &str, title: &str, field: VaultFieldPayload) {
        let name = field.key.clone();
        let sealed = crypto.seal_fields(tree, id, &[field]).unwrap();
        db.upsert_vault_item(id, tree, title, "LOGIN", None, None, None, &[name], &sealed, ("dana", None)).unwrap();
    }

    fn ssh_pem() -> Zeroizing<String> {
        let mut der = Zeroizing::new([0; 48]);
        der[..16].copy_from_slice(&[0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20]);
        getrandom::fill(&mut der[16..]).unwrap();
        let body = Zeroizing::new(STANDARD.encode(der.as_slice()));
        Zeroizing::new(format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", body.as_str()))
    }

    /// A release key for `role`, as PEM: RSA for a CRX, Ed25519, ML-DSA-87.
    fn release_pem(role: olo_armada_proto::VaultReleaseRole) -> Zeroizing<String> {
        use aws_lc_rs::encoding::{AsDer, Pkcs8V1Der};
        use aws_lc_rs::rsa::KeySize;
        use aws_lc_rs::signature::{ML_DSA_87_SIGNING, PqdsaKeyPair, RsaKeyPair};
        use olo_armada_proto::VaultReleaseRole::{Crx, Ed25519, MlDsa87};
        let der = match role {
            Crx => Zeroizing::new(AsDer::<Pkcs8V1Der<'_>>::as_der(&RsaKeyPair::generate(KeySize::Rsa4096).unwrap()).unwrap().as_ref().to_vec()),
            Ed25519 => return ssh_pem(),
            MlDsa87 => Zeroizing::new(PqdsaKeyPair::generate(&ML_DSA_87_SIGNING).unwrap().to_pkcs8v1().unwrap().as_ref().to_vec()),
        };
        let body = Zeroizing::new(STANDARD.encode(der.as_slice()));
        Zeroizing::new(format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", body.as_str()))
    }

    /// A private key that SSH can't use: it looks like one and doesn't read as one.
    const UNUSABLE_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\nbm90IGEga2V5\n-----END OPENSSH PRIVATE KEY-----\n";

    /// Item `title` of project `tree` as it is listed when it is added, shared.
    fn new_item(tree: &str, title: &str) -> olo_armada_proto::VaultItemSummary {
        olo_armada_proto::VaultItemSummary {
            item_id: olo_armada_proto::short_id("vi"),
            tree_id: tree.into(),
            title: title.into(),
            category: "SSH_KEY".into(),
            url: None,
            username: None,
            source_op_ref: None,
            field_keys: Vec::new(),
            created_by: "Dana".into(),
            created_at: 1,
            updated_at: 1,
            added_by_agent: false,
            share: VaultShare::On,
            tags: Vec::new(),
            key_use: None,
            ask_before_signing: None,
        }
    }

    /// Item `title` as a person adds it to project `tree`, shared, holding `fields`.
    fn added(store: &VaultStore, tree: &str, title: &str, fields: &[VaultFieldPayload]) -> String {
        store.add(new_item(tree, title), None, fields).unwrap().item_id
    }

    /// Item `id` of project `tree` given `options` by a person, unshared while its Key Use
    /// changes, then shared again with the same Ask (a change of sharing sets Ask on unless
    /// it names Ask).
    fn chosen(store: &VaultStore, tree: &str, id: &str, options: olo_armada_proto::VaultOptions) {
        use olo_armada_proto::{VaultOptions, VaultSharing};
        let person = VaultAccess { reported_actor: "Dana".into(), agent: false };
        let ids = [id.to_owned()];
        let ask = options.ask_before_signing;
        store.edit(tree, &ids, &VaultOptions { sharing: Some(VaultSharing::Off), ..options }, &person, now_ms()).unwrap();
        store.edit(tree, &ids, &VaultOptions { sharing: Some(VaultSharing::On), ask_before_signing: ask, ..Default::default() }, &person, now_ms()).unwrap();
    }

    /// Whether a v2026.12.17 service gives an agent item `item`'s key for SSH and signs with
    /// it, from the store in `dir`. These are the checks its `ssh_keys` and `ssh_sign` make
    /// (v2026.12.17, crates/armada-core/src/vault_store.rs:286 and :328), copied as they
    /// were: the item is shared, it has no `release_keys` row whatever the role (:279), and
    /// its key's fingerprint isn't in `release_ssh` (:283). A key SSH can't read is never
    /// given (:300).
    fn v2026_12_17_gives(dir: &std::path::Path, tree: &str, item: &str, key: &str) -> bool {
        use rusqlite::OptionalExtension;
        use sha2::{Digest, Sha256};
        let Some(blob) = olo_ssh_sign::private_key(key).ok().as_ref().and_then(olo_ssh_sign::public_blob) else { return false };
        let db = rusqlite::Connection::open(dir.join("vault.db")).unwrap();
        let summary: String = db.query_row("SELECT summary FROM items WHERE tree = ?1 AND id = ?2", [tree, item], |r| r.get(0)).unwrap();
        let shared = serde_json::from_str::<olo_armada_proto::VaultItemSummary>(&summary).unwrap().share.allows(now_ms());
        let role: Option<String> = db.query_row("SELECT role FROM release_keys WHERE tree = ?1 AND item = ?2", [tree, item], |r| r.get(0)).optional().unwrap();
        let fingerprint = format!("SHA256:{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(&blob)));
        let blocked: bool = db.query_row("SELECT EXISTS (SELECT 1 FROM release_ssh WHERE fingerprint = ?1)", [fingerprint], |r| r.get(0)).unwrap();
        shared && role.is_none() && !blocked
    }

    /// What a v2026.12.17 service leaves of every summary it rewrites (when an item's
    /// sharing changes or ends): its own summary has no tags, Key Use or Ask.
    const OLDER_SERVICE_REWRITES: &str = "UPDATE items SET summary = json_remove(summary, '$.tags', '$.key_use', '$.ask_before_signing')";

    /// Every Key Use a person can give a key, and the one a key SSH can't read gets: only
    /// a key for SSH is given to agents by this release and by v2026.12.17's service
    /// alike. Inactive lived only in the summary, which that service doesn't read, so it
    /// gave and signed with an inactive key.
    #[test]
    fn only_a_key_for_ssh_is_given_by_this_release_and_by_v2026_12_17() {
        use olo_armada_proto::VaultKeyUse::{Inactive, Signing, Ssh};
        use olo_armada_proto::VaultOptions;
        use olo_armada_proto::VaultReleaseRole::{Crx, Ed25519, MlDsa87};
        let test = scratch();
        let dir = test.join("vault");
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        let store = VaultStore::open(&dir).unwrap();
        let mut cases = Vec::new();
        for (name, key, choice, key_use) in [
            ("ssh", ssh_pem(), None, Some(Ssh)),
            ("inactive", ssh_pem(), Some(Inactive), Some(Inactive)),
            ("crx", release_pem(Crx), Some(Signing(Crx)), Some(Signing(Crx))),
            ("ed25519", release_pem(Ed25519), Some(Signing(Ed25519)), Some(Signing(Ed25519))),
            ("ml-dsa-87", release_pem(MlDsa87), Some(Signing(MlDsa87)), Some(Signing(MlDsa87))),
            ("unusable", Zeroizing::new(UNUSABLE_KEY.to_owned()), None, Some(Inactive)),
        ] {
            let id = added(&store, "site", name, &[field("private_key", &key)]);
            if choice.is_some() {
                chosen(&store, "site", &id, VaultOptions { key_use: choice, ..Default::default() });
            }
            cases.push((name, id, key, key_use));
        }
        let login = added(&store, "site", "login", &[field("password", "fixture-password")]);
        let listed = store.list("site", false, now_ms()).unwrap();
        assert_eq!(listed.iter().find(|i| i.item_id == login).unwrap().key_use, None);
        for (name, id, key, key_use) in &cases {
            assert_eq!(listed.iter().find(|i| i.item_id == *id).unwrap().key_use, *key_use, "{name}");
            assert_eq!(v2026_12_17_gives(&dir, "site", id, key), *name == "ssh", "{name}: v2026.12.17's service");
        }
        let given: Vec<String> = store.ssh_keys("site", now_ms()).unwrap().into_iter().map(|(_, _, id)| id).collect();
        assert_eq!(given, [cases[0].1.clone()], "this release");
    }

    /// A store a v2026.12.17 service has had is made whole when this release opens it
    /// again. That service rewrote summaries without tags, Key Use or Ask, so a key for
    /// SSH was then refused here and its Key Use couldn't be changed. What it can do is
    /// done as it does it: it rewrites summaries, adds an item, reserves a key, removes an
    /// item and sets new sharing terms (For 1 Hour to On, and On to Off and back to On).
    /// A signing key in a new term has Ask on again, as a new term set here would, and one
    /// whose term didn't change keeps Ask off. Two items' fields are changed and one
    /// item's reservation is lifted, which it can't do, so that a store changed by other
    /// means still fails closed.
    #[test]
    fn a_store_an_older_service_had_is_made_whole_when_it_opens() {
        use olo_armada_proto::VaultKeyUse::{Inactive, Signing, Ssh};
        use olo_armada_proto::VaultOptions;
        use olo_armada_proto::VaultReleaseRole::Ed25519;
        use rusqlite::OptionalExtension;
        let test = scratch();
        let dir = test.join("vault");
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        let store = VaultStore::open(&dir).unwrap();
        let tagged = |tags: &[&str], key_use, ask| VaultOptions { tags: Some(tags.iter().map(|t| (*t).to_owned()).collect()), key_use, ask_before_signing: ask, ..Default::default() };
        let key = |name: &str| (name.to_owned(), ssh_pem());
        let [ssh, inactive, signing, unreserved, emptied, changed, removed, hour, toggled] = ["ssh", "inactive", "signing", "unreserved", "emptied", "changed", "removed", "hour", "toggled"].map(key);
        let mut ids = std::collections::BTreeMap::new();
        for ((name, pem), options) in [
            (&ssh, tagged(&["deploy"], None, None)),
            (&inactive, tagged(&["old"], Some(Inactive), None)),
            (&signing, tagged(&["release"], Some(Signing(Ed25519)), Some(false))),
            (&unreserved, tagged(&[], Some(Signing(Ed25519)), None)),
            (&emptied, tagged(&[], None, None)),
            (&changed, tagged(&[], None, None)),
            (&removed, tagged(&["gone"], None, None)),
            (&hour, tagged(&[], Some(Signing(Ed25519)), None)),
            (&toggled, tagged(&[], Some(Signing(Ed25519)), Some(false))),
        ] {
            let id = added(&store, "site", name, &[field("private_key", pem)]);
            chosen(&store, "site", &id, options);
            ids.insert(name.clone(), id);
        }
        ids.insert("reserved there".into(), added(&store, "site", "reserved there", &[field("private_key", &ssh_pem())]));
        let dana = VaultAccess { reported_actor: "Dana".into(), agent: false };
        store.edit("site", &[ids["hour"].clone()], &VaultOptions { sharing: Some(olo_armada_proto::VaultSharing::Hour), ..Default::default() }, &dana, now_ms()).unwrap();
        let asked = ["hour", "toggled", "signing"].map(|name| ids[name].clone());
        let ask_of = |listed: &[olo_armada_proto::VaultItemSummary]| asked.clone().map(|id| listed.iter().find(|i| i.item_id == id).unwrap().ask_before_signing);
        assert_eq!(ask_of(&store.list("site", false, now_ms()).unwrap()), [Some(false); 3], "Ask before the older service");
        drop(store);

        // (What that service does: rewrite every summary, add an item, reserve a key for
        // releases, remove an item. And what it can't: change an item's fields, lift a
        // reservation.)
        let db = rusqlite::Connection::open(dir.join("vault.db")).unwrap();
        let crypto = VaultCrypto::from_key(VaultCrypto::load_key(&dir).unwrap());
        let there = new_item("site", "added there");
        let sealed = crypto.seal_fields("site", &there.item_id, &[field("private_key", &ssh_pem())]).unwrap();
        let summary = serde_json::to_string(&there).unwrap();
        db.execute("INSERT INTO items (tree, id, summary, creator, sealed) VALUES ('site', ?1, ?2, NULL, ?3)", rusqlite::params![there.item_id, summary, sealed]).unwrap();
        ids.insert("added there".into(), there.item_id);
        db.execute_batch(OLDER_SERVICE_REWRITES).unwrap();
        // (Its share_many saves the share, then audits the change, v2026.12.17
        // vault_store.rs:199-200.)
        let share = |name: &str, to: VaultShare| {
            db.execute("UPDATE items SET summary = json_set(summary, '$.share', json(?1)) WHERE id = ?2", rusqlite::params![serde_json::to_string(&to).unwrap(), &ids[name]]).unwrap();
            db.execute("INSERT INTO audit (at, operation, tree, reported_actor, item, field) VALUES (?1, 'share_changed', 'site', 'Dana', ?2, '')", rusqlite::params![now_ms(), &ids[name]]).unwrap();
        };
        share("hour", VaultShare::On);
        share("toggled", VaultShare::Off);
        share("toggled", VaultShare::On);
        db.execute("INSERT INTO release_keys (tree, item, role, fingerprint) VALUES ('site', ?1, 'ed25519', NULL)", [&ids["reserved there"]]).unwrap();
        db.execute("DELETE FROM items WHERE id = ?1", [&ids["removed"]]).unwrap();
        db.execute("DELETE FROM release_keys WHERE item = ?1", [&ids["unreserved"]]).unwrap();
        for (name, fields) in [("emptied", vec![field("password", "fixture-password")]), ("changed", vec![field("private_key", UNUSABLE_KEY)])] {
            let sealed = crypto.seal_fields("site", &ids[name], &fields).unwrap();
            db.execute("UPDATE items SET sealed = ?1 WHERE id = ?2", rusqlite::params![sealed, &ids[name]]).unwrap();
        }
        let shown = |id: &str| -> serde_json::Value { serde_json::from_str(&db.query_row("SELECT summary FROM items WHERE id = ?1", [id], |r| r.get::<_, String>(0)).unwrap()).unwrap() };
        assert!(shown(&ids["inactive"]).get("key_use").is_none(), "the older service's summary");
        let repaired = || db.query_row("SELECT count(*) FROM audit WHERE operation = 'key_use_repaired'", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(repaired(), 0);

        let store = VaultStore::open(&dir).unwrap();
        let listed = store.list("site", false, now_ms()).unwrap();
        assert_eq!(ask_of(&listed), [Some(true), Some(true), Some(false)], "Ask after the older service set new sharing terms (hour, toggled) and kept one (signing)");
        let item = |id: &str| listed.iter().find(|i| i.item_id == id).unwrap().clone();
        let policy =
            |id: &str| -> (String, String, Option<bool>) { db.query_row("SELECT key_use, tags, ask FROM item_policy WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap() };
        let role = |id: &str| db.query_row("SELECT role FROM release_keys WHERE item = ?1", [id], |r| r.get::<_, String>(0)).optional().unwrap();
        let expected = [
            ("ssh", Some(Ssh), vec!["deploy"], None, None),
            ("inactive", Some(Inactive), vec!["old"], None, Some("inactive")),
            ("signing", Some(Signing(Ed25519)), vec!["release"], Some(false), Some("ed25519")),
            ("unreserved", Some(Inactive), vec![], None, Some("inactive")),
            ("emptied", None, vec![], None, None),
            ("changed", Some(Inactive), vec![], None, Some("inactive")),
            ("added there", Some(Ssh), vec![], None, None),
            ("reserved there", Some(Signing(Ed25519)), vec![], Some(true), Some("ed25519")),
            ("hour", Some(Signing(Ed25519)), vec![], Some(true), Some("ed25519")),
            ("toggled", Some(Signing(Ed25519)), vec![], Some(true), Some("ed25519")),
        ];
        for (name, key_use, tags, ask, row) in expected {
            let id = ids[name].as_str();
            let got = item(id);
            assert_eq!((got.key_use, got.tags.clone(), got.ask_before_signing), (key_use, tags.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>(), ask), "{}", got.title);
            assert_eq!(policy(id), (serde_json::to_string(&key_use).unwrap(), serde_json::to_string(&got.tags).unwrap(), ask), "{}: its policy row", got.title);
            assert_eq!(role(id).as_deref(), row, "{}: its release_keys row", got.title);
        }
        let mut given: Vec<String> = store.ssh_keys("site", now_ms()).unwrap().into_iter().map(|(_, _, id)| id).collect();
        given.sort();
        let mut ssh_ids = vec![ids["ssh"].clone(), ids["added there"].clone()];
        ssh_ids.sort();
        assert_eq!(given, ssh_ids);
        for (name, pem) in [&ssh, &inactive, &unreserved, &changed] {
            assert_eq!(v2026_12_17_gives(&dir, "site", &ids[name.as_str()], pem), name == "ssh", "{name}: v2026.12.17's service, after");
        }
        assert_eq!(db.query_row("SELECT count(*) FROM item_policy WHERE id = ?1", [&ids["removed"]], |r| r.get::<_, i64>(0)).unwrap(), 0);
        let person = VaultAccess { reported_actor: "Dana".into(), agent: false };
        let inactive_now = VaultOptions { key_use: Some(Inactive), sharing: Some(olo_armada_proto::VaultSharing::Off), ..Default::default() };
        store.edit("site", &[ids["ssh"].clone()], &inactive_now, &person, now_ms()).unwrap();
        assert_eq!(store.list("site", false, now_ms()).unwrap().into_iter().find(|i| i.item_id == ids["ssh"]).unwrap().key_use, Some(Inactive));
        assert_eq!(repaired(), 5, "added there, reserved there, unreserved, emptied and changed; the rest lost only what the older service leaves out of a summary");
        let asks: i64 = db.query_row("SELECT count(*) FROM audit WHERE operation = 'ask_before_signing' AND reported_actor = 'Vault service'", [], |r| r.get(0)).unwrap();
        assert_eq!(asks, 3, "Ask turned on for hour, toggled and reserved there");
        drop(store);

        let before = db.query_row("SELECT count(*) FROM audit", [], |r| r.get::<_, i64>(0)).unwrap();
        let summaries = || db.prepare("SELECT summary FROM items ORDER BY id").unwrap().query_map([], |r| r.get::<_, String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        let held = summaries();
        drop(VaultStore::open(&dir).unwrap());
        assert_eq!((db.query_row("SELECT count(*) FROM audit", [], |r| r.get::<_, i64>(0)).unwrap(), summaries()), (before, held), "an open after this release's own changed something");
    }

    #[test]
    fn a_move_without_a_receipt_can_resume_and_a_rollback_cannot_replace_an_item() {
        let test = scratch();
        let old = test.join("old");
        let new = test.join("new");
        let db = Db::open(old.join("armada.db")).unwrap();
        let pem = ssh_pem();
        let crypto = VaultCrypto::open(&old).unwrap();
        old_item(&db, &crypto, "docs", "login", "Test login", field("password", "fixture-password"));
        old_item(&db, &crypto, "site", "deploy", "Test SSH key", field("private_key", &pem));
        drop(crypto);

        let store = VaultStore::open(&new).unwrap();
        assert!(
            db.move_legacy_vault(|key, rows| {
                with_service(&store, |client| move_legacy(client, key, rows))?;
                Err(VaultError::Invalid("test lost the receipt after commit"))
            })
            .is_err()
        );
        assert!(old.join(KEY_FILE).is_file());
        assert!(db.get_vault_item("site", "deploy").is_ok());
        drop(store);

        let store = VaultStore::open(&new).unwrap();
        let migrate = |key, rows: &[StoredVaultItem]| with_service(&store, |client| move_legacy(client, key, rows));
        db.move_legacy_vault(migrate).unwrap();
        assert!(!old.join(KEY_FILE).exists());
        assert!(db.list_vault_items("site").unwrap().is_empty());
        assert!(db.list_vault_items("docs").unwrap().is_empty());
        assert_eq!(store.list("site", false, now_ms()).unwrap().len(), 1);
        assert_ne!(db.create_project("Site", "/workspace", None).unwrap(), "site", "a new project inherited an orphaned Vault");

        let rolled_back = VaultCrypto::open(&old).unwrap();
        old_item(&db, &rolled_back, "docs", "login", "Rollback login", field("password", "another-fixture-password"));
        drop(rolled_back);
        db.move_legacy_vault(migrate).unwrap();
        assert_eq!(store.list("docs", false, now_ms()).unwrap().len(), 2);
        let response = with_service(&store, |client| {
            ask(client, Call::Read { tree: "docs".into(), item: "login".into(), field: Some("password".into()), access: VaultAccess { reported_actor: "kim".into(), agent: false }, use_for: FieldUse::Fill }).unwrap()
        });
        assert!(matches!(response, Reply::Read(item) if item.fields[0].value == "fixture-password"));
    }

    /// A username that is one of its item's secrets, kept in plain text by an import before
    /// this one, is taken out of what the store lists when it opens, and out of what a move
    /// brings: also of an item that can't be opened to see. One that is no secret stays, and
    /// a second open changes nothing; and one that an earlier release adds after that, its
    /// service put back for a while, is taken out too, whichever release it was. (Faults: a
    /// token kept in a concealed `username` field was on the disk unsealed and in every list
    /// of the Vault, for good; and so was one the release before this one added after the
    /// first open, whose item had all else this one looked at.)
    #[test]
    fn a_secret_username_kept_in_plain_text_is_taken_out_when_the_store_opens() {
        let test = scratch();
        std::fs::create_dir_all(&test.0).unwrap();
        let (old, dir) = (test.join("old"), test.join("new"));
        let named = |title: &str, username: &str| olo_armada_proto::VaultItemSummary { username: Some(username.into()), ..new_item("site", title) };
        let plain = |key: &str, value: &str| {
            let mut plain = field(key, value);
            plain.secret = false;
            plain
        };
        let store = VaultStore::open(&dir).unwrap();
        for (title, fields) in [("secret", vec![field("username", "tok-1")]), ("plain", vec![plain("username", "sam"), field("password", "p")]), ("damaged", vec![plain("username", "sam")])] {
            store.add(new_item("site", title), None, &fields).unwrap();
        }
        drop(store);
        // (As the release before this one, and any before it, kept them.)
        let db = rusqlite::Connection::open(dir.join("vault.db")).unwrap();
        for (title, username) in [("secret", "tok-1"), ("plain", "sam"), ("damaged", "tok-2")] {
            db.execute("UPDATE items SET summary = json_set(summary, '$.username', ?1) WHERE json_extract(summary, '$.title') = ?2", [username, title]).unwrap();
        }
        db.execute_batch("UPDATE items SET sealed = x'00' WHERE json_extract(summary, '$.title') = 'damaged'; PRAGMA user_version = 2;").unwrap();
        let _ = db.execute("ALTER TABLE items DROP COLUMN username_checked", []);

        let store = VaultStore::open(&dir).unwrap();
        let listed = |store: &VaultStore| {
            let mut items: Vec<_> = store.list("site", false, now_ms()).unwrap().into_iter().map(|i| (i.title, i.username)).collect();
            items.sort();
            items
        };
        let expected = [("damaged".to_owned(), None), ("plain".to_owned(), Some("sam".to_owned())), ("secret".to_owned(), None)];
        assert_eq!(listed(&store), expected);
        drop(store);
        let kept = || {
            let rows: Vec<String> = db.prepare("SELECT summary FROM items ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
            (rows, db.query_row("SELECT count(*) FROM audit", [], |r| r.get::<_, i64>(0)).unwrap())
        };
        let before = kept();
        assert!(!before.0.concat().contains("tok-"), "a secret username is still in the store in plain text");
        let store = VaultStore::open(&dir).unwrap();
        assert_eq!((listed(&store).as_slice(), kept()), (&expected[..], before), "a second open changed something");
        // (Each release's own insert: v2026.12.20 keeps an item's policy too, v2026.12.17
        // knows of none.)
        let late = ["v2026.12.20", "v2026.12.17"].map(|release| (release, store.add(new_item("site", release), None, &[field("username", "tok-5")]).unwrap().item_id));
        drop(store);
        for (release, id) in &late {
            type Row = (String, String, String, Option<String>, Vec<u8>);
            let row: Row = db
                .query_row("DELETE FROM items WHERE id = ?1 RETURNING tree, id, json_set(summary, '$.username', 'tok-5'), creator, sealed", [id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .unwrap();
            db.execute("INSERT INTO items (tree, id, summary, creator, sealed) VALUES (?1, ?2, ?3, ?4, ?5)", rusqlite::params![row.0, row.1, row.2, row.3, row.4]).unwrap();
            if *release == "v2026.12.17" {
                db.execute("DELETE FROM item_policy WHERE id = ?1", [id]).unwrap();
            }
        }
        let store = VaultStore::open(&dir).unwrap();
        for (release, _) in late {
            assert!(listed(&store).contains(&(release.into(), None)), "added by {release}: {:?}", listed(&store));
        }
        // (Added by this release, which has looked at them, then written by one before it: what
        // the first is listed by, and what the second holds. Neither knows it was looked at.)
        for title in ["renamed", "refilled"] {
            store.add(named(title, "sam"), None, &[plain("username", "sam"), field("password", "tok-6")]).unwrap();
        }
        drop(store);
        let store = VaultStore::open(&dir).unwrap();
        assert!(["renamed", "refilled"].iter().all(|title| listed(&store).contains(&((*title).into(), Some("sam".into())))), "{:?}", listed(&store));
        assert_eq!(store.opened(), 0, "what was looked at is opened again at each start");
        drop(store);
        assert_eq!(db.execute("UPDATE items SET summary = json_set(summary, '$.username', 'tok-6') WHERE json_extract(summary, '$.title') = 'renamed'", []).unwrap(), 1);
        assert_eq!(db.execute("UPDATE items SET sealed = x'00' WHERE json_extract(summary, '$.title') = 'refilled'", []).unwrap(), 1);
        let store = VaultStore::open(&dir).unwrap();
        assert!(["renamed", "refilled"].iter().all(|title| listed(&store).contains(&((*title).into(), None))), "written again by an earlier release: {:?}", listed(&store));

        // Moved from a Vault not set up, whose rows stay as they are until the move is done.
        let source = Db::open(old.join("armada.db")).unwrap();
        let crypto = VaultCrypto::open(&old).unwrap();
        let item = named("moved", "tok-3");
        let sealed = crypto.seal_fields("site", &item.item_id, &[field("username", "tok-3")]).unwrap();
        source.upsert_vault_item(&item.item_id, "site", "moved", "LOGIN", None, Some("tok-3"), None, &["username".into()], &sealed, ("dana", None)).unwrap();
        source.move_legacy_vault(|key, rows| with_service(&store, |client| move_legacy(client, key, rows))).unwrap();
        assert!(listed(&store).contains(&("moved".into(), None)), "{:?}", listed(&store));
        // An older daemon's import, straight to the service.
        assert_eq!(store.add(named("added", "tok-4"), None, &[field("username", "tok-4")]).unwrap().username, None);
    }

    /// An item that keeps a private key and, beside it, a field of the name its public key
    /// is given by, has both, each under a key of its own. (Fault: both were
    /// `private_key_public`, and the second could be neither read nor pointed at.)
    #[test]
    fn a_field_with_a_public_keys_name_is_still_read_as_itself() {
        let test = scratch();
        std::fs::create_dir_all(&test.0).unwrap();
        let store = VaultStore::open(&test.join("vault")).unwrap();
        let id = added(&store, "site", "Deploy", &[field("private_key", &ssh_pem()), field("Private_Key_Public", "a note")]);
        let person = VaultAccess { reported_actor: "Dana".into(), agent: false };
        let outline = store.outline("site", &id, &person, now_ms()).unwrap();
        let keys: Vec<String> = outline.fields.iter().map(|f| f.key.clone()).collect();
        assert_eq!(keys.len(), 2);
        assert!(!keys[0].eq_ignore_ascii_case(&keys[1]), "{keys:?}");
        let read = |key: &str| store.read("site", &id, Some(key), &person, FieldUse::Read, now_ms()).unwrap().fields.remove(0);
        for (field, starts) in [(&outline.fields[0], "ssh-ed25519 "), (&outline.fields[1], "a note")] {
            let got = read(&field.key);
            assert_eq!(got.key, field.key);
            assert!(got.value.starts_with(starts), "{} gives something else", field.key);
        }
        assert_eq!(keys[1], "Private_Key_Public", "the item's own field lost its name");
    }

    /// Fields an item was given under one key, as an import by an earlier release did, are each
    /// outlined and read under a key of their own, the first under the one it has. No name that
    /// found a field finds another for it. (Faults: an item's second one-time password was
    /// outlined under the first's key, so its row in the app and every command gave the
    /// first's; and a field found by its label, `TOTP_2`, no longer was, as the second
    /// one-time password had been given that for its key.)
    #[test]
    fn fields_kept_under_one_key_are_each_read_by_a_key_of_their_own() {
        let test = scratch();
        std::fs::create_dir_all(&test.0).unwrap();
        let store = VaultStore::open(&test.join("vault")).unwrap();
        let values = ["one", "two", "three", "four"];
        let kept: Vec<_> = ["totp", "totp", "totp_2", "TOTP"].iter().zip(values).map(|(key, value)| field(key, value)).collect();
        let id = added(&store, "site", "Stripe", &kept);
        let person = VaultAccess { reported_actor: "Dana".into(), agent: false };
        let read = |key: Option<&str>| store.read("site", &id, key, &person, FieldUse::Read, now_ms()).unwrap().fields;
        let keys: Vec<String> = store.outline("site", &id, &person, now_ms()).unwrap().fields.into_iter().map(|f| f.key).collect();
        let got: Vec<_> = keys.iter().map(|key| read(Some(key)).remove(0)).map(|f| (f.key.clone(), f.value.clone())).collect();
        assert_eq!(got, keys.iter().cloned().zip(values.map(str::to_owned)).collect::<Vec<_>>(), "each field by the key its outline gives");
        assert_eq!((keys[0].as_str(), keys[2].as_str()), ("totp", "totp_2"), "a key that was its field's alone went to another");
        assert_eq!(read(None).into_iter().map(|f| f.key.clone()).collect::<Vec<_>>(), keys, "the whole item's keys");

        // Beside a field that commands, and what fills it in on a screen, find by its label.
        let mut kept: Vec<_> = ["totp", "totp", "recovery"].iter().zip(values).map(|(key, value)| field(key, value)).collect();
        kept[2].label = "TOTP_2".into();
        let id = added(&store, "site", "Registry", &kept);
        let read = |key: &str| store.read("site", &id, Some(key), &person, FieldUse::Read, now_ms()).unwrap().fields.remove(0).value.clone();
        assert_eq!([read("TOTP_2"), read("totp_2")], ["three", "three"], "the label found another field");
        let got: Vec<_> = store.outline("site", &id, &person, now_ms()).unwrap().fields.iter().map(|f| read(&f.key)).collect();
        assert_eq!(got, values[..3], "each field by the key its outline gives");
    }

    #[test]
    fn a_corrupt_row_leaves_the_old_store_intact_and_the_service_publishes_nothing() {
        let test = scratch();
        let old = test.join("old");
        let db = Db::open(old.join("armada.db")).unwrap();
        let crypto = VaultCrypto::open(&old).unwrap();
        old_item(&db, &crypto, "a", "valid", "Test login", field("password", "fixture-password"));
        db.upsert_vault_item("invalid", "z", "Broken row", "LOGIN", None, None, None, &[], b"bad ciphertext", ("dana", None)).unwrap();
        let store = VaultStore::open(&test.join("new")).unwrap();
        assert!(db.move_legacy_vault(|key, rows| with_service(&store, |client| move_legacy(client, key, rows))).is_err());
        assert!(db.get_vault_item("a", "valid").is_ok());
        assert!(db.get_vault_item("z", "invalid").is_ok());
        assert!(old.join(KEY_FILE).is_file());
        assert!(store.list("a", false, now_ms()).unwrap().is_empty());
        assert!(store.list("z", false, now_ms()).unwrap().is_empty());
    }

    #[test]
    fn the_vault_refuses_a_move_that_exceeds_its_byte_budget_before_reading_the_body() {
        let test = scratch();
        let old = test.join("old");
        let db = Db::open(old.join("armada.db")).unwrap();
        old_item(&db, &VaultCrypto::open(&old).unwrap(), "docs", "fixture", "Test login", field("password", "fixture-password"));
        let row = db.get_vault_item("docs", "fixture").unwrap();
        let store = VaultStore::open(&test.join("new")).unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(15);
        client.set_read_timeout(Some(HANG_GUARD)).unwrap();
        server.set_read_timeout(Some(HANG_GUARD)).unwrap();
        let limit = 32 + 4 + serde_json::to_vec(&row).unwrap().len() + 4;
        std::thread::scope(|scope| {
            let server = scope.spawn(|| serve_with_move_limit(&store, server, limit, now_ms));
            write_frame(&mut client, &Message { version: VERSION, request: Call::Move { rows: 2 } }).unwrap();
            client.write_all(&*VaultCrypto::load_key(&old).unwrap()).unwrap();
            write_frame(&mut client, &row).unwrap();
            // The header exceeds the remaining budget by one byte. Keep its body so that a
            // reply proves the server checked the length before trying to read that byte.
            client.write_all(&1u32.to_be_bytes()).unwrap();
            let answer: Reply = read_frame(&mut client).unwrap();
            assert!(matches!(answer, Reply::Refused { message, .. } if message == "The old Vault exceeds the byte limit for a move."));
            server.join().unwrap().unwrap();
        });
        assert!(store.list("docs", false, now_ms()).unwrap().is_empty());
    }

    #[test]
    fn a_reader_that_prevents_wal_cleanup_keeps_the_old_key_until_the_next_start() {
        let test = scratch();
        let old = test.join("old");
        let db_path = old.join("armada.db");
        let db = Db::open(&db_path).unwrap();
        old_item(&db, &VaultCrypto::open(&old).unwrap(), "docs", "login", "Test login", field("password", "fixture-password"));
        let store = VaultStore::open(&test.join("new")).unwrap();

        let mut reader = rusqlite::Connection::open(&db_path).unwrap();
        let reading = reader.transaction().unwrap();
        let before: i64 = reading.query_row("SELECT COUNT(*) FROM vault_items", [], |r| r.get(0)).unwrap();
        assert_eq!(before, 1);
        assert!(db.move_legacy_vault(|key, rows| with_service(&store, |client| move_legacy(client, key, rows))).is_err());
        assert!(db.list_vault_items("docs").unwrap().is_empty());
        assert!(old.join(KEY_FILE).is_file());
        assert_eq!(store.list("docs", false, now_ms()).unwrap().len(), 1);

        drop(reading);
        drop(reader);
        drop(db);
        Db::open(db_path).unwrap().move_legacy_vault(|_, _| panic!("a source with a committed receipt must resume cleanup without sending the key again")).unwrap();
        assert!(!old.join(KEY_FILE).exists());
    }

    #[test]
    fn an_ssh_key_signs_after_a_move_and_no_read_returns_the_key() {
        let test = scratch();
        let old = test.join("old");
        let new = test.join("new");
        let db = Db::open(old.join("armada.db")).unwrap();
        let pem = ssh_pem();
        old_item(&db, &VaultCrypto::open(&old).unwrap(), "site", "deploy", "Test SSH key", field("private_key", &pem));
        let store = VaultStore::open(&new).unwrap();
        db.move_legacy_vault(|key, rows| with_service(&store, |client| move_legacy(client, key, rows))).unwrap();

        // Reopen a store from before release reservations. Its ordinary SSH key still works.
        drop(store);
        rusqlite::Connection::open(new.join("vault.db")).unwrap().execute_batch("DROP TABLE release_keys; DROP TABLE release_ssh;").unwrap();
        let store = VaultStore::open(&new).unwrap();
        assert_eq!(store.ssh_keys("site", now_ms()).unwrap().len(), 1);
        let key = olo_ssh_sign::private_key(&pem).unwrap();
        let blob = olo_ssh_sign::public_blob(&key).unwrap();
        let data = b"test SSH request";
        let expect = olo_ssh_sign::sign(&key, data, 0).unwrap();
        let sign = Call::SshSign { tree: "site".into(), item: "deploy".into(), blob, data: data.to_vec(), flags: 0, reported_actor: "kim".into() };
        assert!(matches!(with_service(&store, |client| ask(client, sign).unwrap()), Reply::Signature(s) if s == expect));
        let read = Call::Read { tree: "site".into(), item: "deploy".into(), field: None, access: VaultAccess { reported_actor: "kim".into(), agent: false }, use_for: FieldUse::Read };
        let result = with_service(&store, |client| ask(client, read).unwrap());
        assert!(matches!(result, Reply::Read(item) if item.fields.len() == 1 && item.fields[0].key == "private_key_public" && item.fields[0].value.starts_with("ssh-ed25519 ")));

        let audit = rusqlite::Connection::open(new.join("vault.db")).unwrap();
        let mut rows = audit.prepare("SELECT operation, tree, reported_actor, item, field FROM audit ORDER BY seq").unwrap();
        let events = rows.query_map([], |r| Ok([r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?])).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(events, [["ssh_sign", "site", "kim", "deploy", "private_key"], ["read", "site", "kim", "deploy", "private_key_public"]]);
    }

    #[test]
    fn an_expiring_share_stops_agent_reads_fills_and_cached_ssh_keys_at_the_deadline() {
        let test = scratch();
        let old = test.join("old");
        let db = Db::open(old.join("armada.db")).unwrap();
        let pem = ssh_pem();
        let crypto = VaultCrypto::open(&old).unwrap();
        old_item(&db, &crypto, "site", "deploy", "Deploy key", field("private_key", &pem));
        old_item(&db, &crypto, "site", "login", "Staging login", field("password", "fixture-password"));
        let store = VaultStore::open(&test.join("new")).unwrap();
        db.move_legacy_vault(|key, rows| with_service(&store, |client| move_legacy(client, key, rows))).unwrap();
        let deadline = 200;
        let before = deadline - 1;
        let ids = vec!["deploy".into(), "login".into()];
        let agent = VaultAccess { agent: true, reported_actor: "kim".into() };
        let person = VaultAccess { agent: false, reported_actor: "Dana".into() };
        let turn_off = Call::ShareMany { tree: "site".into(), items: ids.clone(), share: VaultShare::Off, reported_actor: "Dana".into() };
        assert!(matches!(with_service(&store, |client| ask(client, turn_off).unwrap()), Reply::Ok));
        assert!(store.list("site", true, 100).unwrap().is_empty());
        store.share_many("site", &ids, VaultShare::On, "Dana", 100).unwrap();
        assert!(matches!(store.share_many("site", &["login".into(), "missing".into()], VaultShare::Off, "Dana", 100), Err(VaultError::Missing)));
        assert_eq!(store.list("site", true, 100).unwrap().len(), 2, "a failed batch left the first item unshared");
        store.share_many("site", &ids, VaultShare::Until(deadline), "Dana", 100).unwrap();
        assert_eq!(store.expire(before).unwrap(), (Vec::new(), Some(deadline)));
        let (blob, _, _) = store.ssh_keys("site", before).unwrap().pop().unwrap();
        let sign = |at| store.ssh_sign(("site", "deploy"), &blob, b"fixture challenge", 0, "kim", at);
        assert!(sign(before).is_ok());
        assert!(matches!(sign(deadline), Err(VaultError::Unshared)));
        assert!(store.ssh_keys("site", deadline).unwrap().is_empty());
        assert!(store.list("site", true, deadline).unwrap().is_empty());
        for purpose in [FieldUse::Read, FieldUse::Fill] {
            let read = |who, at| store.read("site", "login", Some("password"), who, purpose, at);
            assert_eq!(read(&agent, before).unwrap().fields[0].value, "fixture-password");
            assert!(matches!(read(&agent, deadline), Err(VaultError::Unshared)));
            assert_eq!(read(&person, deadline).unwrap().fields[0].value, "fixture-password");
        }
        assert!(matches!(store.read("docs", "login", None, &agent, FieldUse::Read, before), Err(VaultError::Missing)));
        let (expired, next) = store.expire(deadline).unwrap();
        assert_eq!(expired.len(), 2);
        assert_eq!(next, None);
        assert_eq!(store.expire(deadline).unwrap(), (Vec::new(), None));
        assert!(matches!(store.remove_many("site", &["login".into(), "missing".into()], None), Err(VaultError::Missing)));
        assert_eq!(store.list("site", false, deadline).unwrap().len(), 2, "a failed batch deleted the first item");
        store.remove_many("site", &ids, None).unwrap();
        assert!(store.list("site", false, deadline).unwrap().is_empty());
    }
}
