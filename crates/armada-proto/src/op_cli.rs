//! Cross-platform `op://` credential resolver using whichever `op` CLI is installed
//! (Olo Passwords' `op` on Olo Desktop, or 1Password's `op` on Linux/macOS).
//!
//! Private keys are returned strictly in memory and never written to disk.

use std::io::Read as _;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use zeroize::Zeroizing;

#[derive(Debug, thiserror::Error)]
pub enum OpError {
    #[error("invalid op:// reference `{0}` (expected op://VAULT/ITEM or op://VAULT/ITEM/FIELD)")]
    InvalidRef(String),
    #[error("`op` CLI not found in PATH or standard install locations")]
    NotInstalled,
    #[error("`op` failed: {0}")]
    CommandFailed(String),
    /// What is wrong with what the store lists or gave, as Olo finds it. `op` didn't fail.
    #[error("{0}")]
    Refused(String),
    #[error("no SSH private key found in `{0}`")]
    MissingKey(String),
}

/// Parsed `op://VAULT/ITEM[/SECTION][/FIELD]` reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpRef {
    pub raw: String,
    pub vault: String,
    pub item: String,
    pub field: Option<String>,
}

impl OpRef {
    pub fn parse(raw: &str) -> Result<Self, OpError> {
        let trimmed = raw.trim();
        let rest = trimmed.strip_prefix("op://").ok_or_else(|| OpError::InvalidRef(raw.to_owned()))?;
        let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() < 2 {
            return Err(OpError::InvalidRef(raw.to_owned()));
        }
        let vault = parts[0].to_owned();
        let item = parts[1].to_owned();
        let field = if parts.len() >= 3 { Some(parts[2..].join("/")) } else { None };
        Ok(Self { raw: trimmed.to_owned(), vault, item, field })
    }
}

/// Locate the `op` executable across PATH and standard macOS/Linux install paths.
pub fn find_op_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("OLO_ARMADA_OP_BIN")
        && !explicit.is_empty()
    {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("op");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let fallbacks = [format!("{home}/.local/bin/op"), "/opt/homebrew/bin/op".to_owned(), "/usr/local/bin/op".to_owned(), "/usr/bin/op".to_owned()];
    fallbacks.into_iter().map(PathBuf::from).find(|p| p.is_file())
}

/// The `op` a program of the system's installed (root's, in a folder of root's, that only
/// root can change): the one a daemon runs, which nothing of the account's (an agent) can
/// have put in its place.
pub fn find_system_op_binary() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;
    let roots = |p: &std::path::Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0);
    ["/usr/bin/op", "/usr/local/bin/op", "/opt/1Password/op"].into_iter().map(PathBuf::from).find(|p| {
        let Ok(real) = std::fs::canonicalize(p) else { return false };
        real.is_file() && real.ancestors().all(roots)
    })
}

/// [`read_secret`] with the system's `op` alone ([`find_system_op_binary`]).
pub fn read_secret_with_system_op(raw_ref: &str) -> Result<String, OpError> {
    let parsed = OpRef::parse(raw_ref)?;
    let op = find_system_op_binary().ok_or(OpError::NotInstalled)?;
    read_with(&op, &parsed)
}

/// Read an arbitrary secret field via `op read op://VAULT/ITEM/FIELD`.
pub fn read_secret(raw_ref: &str) -> Result<String, OpError> {
    let parsed = OpRef::parse(raw_ref)?;
    let op = find_op_binary().ok_or(OpError::NotInstalled)?;
    read_with(&op, &parsed)
}

/// `op`, to be run with nothing of the daemon's ([`crate::fds::command`]).
fn op_command(op: impl AsRef<std::path::Path>) -> Command {
    crate::fds::command(op.as_ref())
}

fn read_with(op: &std::path::Path, parsed: &OpRef) -> Result<String, OpError> {
    read_output(op_command(op).args(["read", &parsed.raw]).output(), parsed)
}

fn read_output(result: std::io::Result<std::process::Output>, parsed: &OpRef) -> Result<String, OpError> {
    let out = result.map_err(|e| OpError::CommandFailed(e.to_string()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(OpError::CommandFailed(if err.is_empty() { format!("exit {}", out.status) } else { err }));
    }
    let secret = String::from_utf8_lossy(&out.stdout).trim_end_matches(['\r', '\n']).to_owned();
    if secret.is_empty() {
        return Err(OpError::MissingKey(parsed.raw.clone()));
    }
    Ok(secret)
}

/// Read an SSH private key in memory from an `op://` reference.
///
/// Accepts either `op://VAULT/ITEM/private key` (direct `op read`) or `op://VAULT/ITEM`
/// (tries `op read "<ref>/private key"` and falls back to `op item get` JSON).
pub fn read_ssh_private_key(raw_ref: &str) -> Result<String, OpError> {
    read_ssh_private_key_with(raw_ref, |mut cmd| cmd.output())
}

/// The desktop runs both commands under the same sign-in deadline.
pub fn read_ssh_private_key_with(raw_ref: &str, mut run: impl FnMut(Command) -> std::io::Result<std::process::Output>) -> Result<String, OpError> {
    let parsed = OpRef::parse(raw_ref)?;
    let op = find_op_binary().ok_or(OpError::NotInstalled)?;
    let mut cmd = op_command(&op);
    let field = if parsed.field.is_some() { parsed.raw.clone() } else { format!("op://{}/{}/private key", parsed.vault, parsed.item) };
    cmd.args(["read", &field]);
    let read = read_output(run(cmd), &parsed);
    if parsed.field.is_some() || read.as_ref().is_ok_and(|key| key.contains("PRIVATE KEY")) {
        return read;
    }
    let mut cmd = op_command(op);
    cmd.args(["item", "get", &parsed.item, "--vault", &parsed.vault, "--format", "json"]);
    let out = run(cmd).map_err(|e| OpError::CommandFailed(e.to_string()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(OpError::CommandFailed(err));
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| OpError::CommandFailed(e.to_string()))?;
    if let Some(fields) = val.get("fields").and_then(|f| f.as_array()) {
        for f in fields {
            let id = f.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let label = f.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let value = f.get("value").and_then(|v| v.as_str()).unwrap_or("");
            if (id.eq_ignore_ascii_case("private_key") || label.eq_ignore_ascii_case("private key") || value.contains("PRIVATE KEY")) && !value.trim().is_empty() {
                return Ok(value.trim().to_owned());
            }
        }
    }
    Err(OpError::MissingKey(parsed.raw))
}

/// Full item pulled from local Olo Passwords / 1Password CLI ready to import into a project's Vault:
/// every field, empty ones too, with its section and kind, every web address (a field of
/// kind [`crate::VAULT_WEBSITE`] each), and its attachments, listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedOpItem {
    pub tags: Vec<String>,
    pub title: String,
    pub category: String,
    pub url: Option<String>,
    pub username: Option<String>,
    pub source_op_ref: String,
    pub fields: Vec<crate::VaultFieldPayload>,
    pub files: Vec<OpFile>,
}

/// An attachment of an item in the person's password store: what `op item get` lists of it.
/// Its content is read with [`read_file`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpFile {
    pub name: String,
    /// None where the store doesn't say.
    pub size: Option<u64>,
    pub section: Option<String>,
    /// The `op://` reference `op read` gives its content by: the item's vault and item by
    /// id, then its section's id where it has one, then its own id, asked for as a file's
    /// content. (A field, or another attachment, can have its name, and a field its id for a
    /// title: that one would be read in its place.) Empty where one of those can't be a part
    /// of a reference ([`is_reference_part`]).
    pub reference: String,
}

impl ImportedOpItem {
    /// Whether the store's item has any section (a field or an attachment in one).
    pub fn has_sections(&self) -> bool {
        self.fields.iter().any(|f| f.section.is_some()) || self.files.iter().any(|f| f.section.is_some())
    }
}

/// Why the attachments of an item couldn't be read to be imported.
#[derive(Debug, thiserror::Error)]
pub enum FilesError {
    /// More, larger or named otherwise than an item in the Vault may have them.
    #[error("{0}")]
    NotKept(&'static str),
    #[error("read attachment “{name}” from `op`: {why}")]
    Read { name: String, why: OpError },
}

/// Refuses `item` where the store lists an attachment of it with no name, no ID it can be
/// read by, or the ID of another (in any case, as `op` takes a reference): it can't be
/// imported whole, nor said to lack only what a host doesn't keep.
pub fn files_named(item: &ImportedOpItem) -> Result<(), FilesError> {
    if let Some(why) = crate::vault_file_names_refusal(item.files.iter().map(|f| f.name.as_str())) {
        return Err(FilesError::NotKept(why));
    }
    let refused = |file: &OpFile, why: &str| Err(FilesError::Read { name: file.name.clone(), why: OpError::Refused(why.into()) });
    let mut ids = std::collections::HashSet::new();
    for file in &item.files {
        if file.reference.is_empty() {
            return refused(file, /* words */ "the item lists no ID it can be read by");
        }
        // (Its ID is the last part. In whatever section the other is: for an attachment in
        // none, `op` looks in all of them.)
        if !ids.insert(file.reference.rsplit('/').next().map(str::to_lowercase)) {
            return refused(file, /* words */ "another attachment has the same ID");
        }
    }
    Ok(())
}

/// Whether `op` takes `id` for one part of a reference, and for no other thing: the letters
/// and digits of ASCII, `-`, `_`, `.` and spaces, with none at its ends. (What 1Password
/// documents of its own. Olo's takes letters of any script, but which of the two answers isn't
/// known here.)
fn is_reference_part(id: &str) -> bool {
    !id.is_empty() && id.trim() == id && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
}

/// The content of each attachment of `item`, in their order, to be sent with
/// [`whole_import`]: refused before the first is read where the store lists more than the
/// Vault keeps, or one that can't be told from another ([`files_named`]), and as soon as what
/// came is more. None once `stopped` says so, asked as each is read ([`printed`]).
///
/// The item is listed again after the last, and refused where an attachment read isn't in it
/// as it was, or isn't told from another any more. `op` looks for an attachment by its ID,
/// then by its name: one deleted since the item was first listed is given as another whose
/// name is that ID, and one added since with the ID of another may be given for that.
pub fn read_files(item: &ImportedOpItem, stopped: &dyn Fn() -> bool) -> Result<Option<Vec<Zeroizing<Vec<u8>>>>, FilesError> {
    let kept = |refusal: Option<&'static str>| refusal.map_or(Ok(()), |why| Err(FilesError::NotKept(why)));
    let not_read = |file: &OpFile, why| FilesError::Read { name: file.name.clone(), why };
    files_named(item)?;
    kept(crate::vault_files_refusal(item.files.iter().map(|f| f.size.unwrap_or(0))))?;
    let mut contents: Vec<Zeroizing<Vec<u8>>> = Vec::with_capacity(item.files.len());
    for file in &item.files {
        let Some(content) = read_file(file, stopped).map_err(|why| not_read(file, why))? else { return Ok(None) };
        contents.push(content);
        kept(crate::vault_files_refusal(contents.iter().map(|c| c.len() as u64)))?;
    }
    if let Some(first) = item.files.first() {
        // (By the item's part of the attachment's reference.)
        let Some(now) = fetch_item(&first.reference, None, stopped).map_err(|why| not_read(first, why))? else { return Ok(None) };
        if let Some(gone) = item.files.iter().find(|file| !now.files.contains(file)) {
            return Err(not_read(gone, OpError::Refused(/* words */ "the item changed while it was read".into())));
        }
        files_named(&now)?;
    }
    Ok((!stopped()).then_some(contents))
}

/// How long `op` may say nothing before Stop is looked at again.
const TICK: Duration = Duration::from_millis(100);

/// The most kept of what `op` says of an error.
const SAID_MOST: usize = 16 << 10;

/// `op` while it runs: ended, and waited for, wherever the reading of it ends first.
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        // (One that has been waited for already is sent nothing: `Child` knows.)
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What `op` printed ([`printed`]).
struct Printed {
    content: Zeroizing<Vec<u8>>,
    said: Vec<u8>,
    /// None where it had more to print than was asked for, and was ended.
    status: Option<std::process::ExitStatus>,
}

impl Printed {
    /// Its content, or why `op` failed, in its own words.
    fn whole(self) -> Result<Zeroizing<Vec<u8>>, OpError> {
        match self.status {
            Some(status) if !status.success() => {
                let said = String::from_utf8_lossy(&self.said).trim().to_owned();
                Err(OpError::CommandFailed(if said.is_empty() { format!("exit {status}") } else { said }))
            }
            _ => Ok(self.content),
        }
    }
}

/// Which of two pipes has something to read, or has ended, once one does or `wait` is over.
fn readable(pipes: [Option<BorrowedFd>; 2], wait: Duration) -> std::io::Result<[bool; 2]> {
    // (-1 is no pipe, and never ready.)
    let mut asked = pipes.map(|pipe| libc::pollfd { fd: pipe.map_or(-1, |fd| fd.as_raw_fd()), events: libc::POLLIN, revents: 0 });
    // SAFETY: two writable entries, whose descriptors stay open while they are borrowed.
    if unsafe { libc::poll(asked.as_mut_ptr(), 2, wait.as_millis() as libc::c_int) } < 0 {
        let why = std::io::Error::last_os_error();
        return if why.kind() == std::io::ErrorKind::Interrupted { Ok([false; 2]) } else { Err(why) };
    }
    Ok(asked.map(|pipe| pipe.revents != 0))
}

/// What `op` with `args` prints: `most` bytes of it, and one more to know there is more, at
/// which it is ended. Room for `expected` is made first. None once `stopped` says so, asked
/// before it runs and each [`TICK`] it says nothing, however long it says nothing: it is
/// ended then, and never outlives this.
///
/// Both its pipes are read on this thread as they fill. (One with more to say of an error
/// than a pipe holds would otherwise wait for good, its content unsent.)
fn printed(args: &[&str], expected: usize, most: usize, stopped: &dyn Fn() -> bool) -> Result<Option<Printed>, OpError> {
    use std::process::Stdio;
    let failed = |why: std::io::Error| OpError::CommandFailed(why.to_string());
    let op = find_op_binary().ok_or(OpError::NotInstalled)?;
    if stopped() {
        return Ok(None);
    }
    let mut op = Running(op_command(op).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(failed)?);
    let (mut stdout, mut stderr) = (op.0.stdout.take(), op.0.stderr.take());
    let mut content = Zeroizing::new(vec![0u8; expected.min(most) + 1]);
    let (mut got, mut said) = (0, Vec::new());
    let hear = |stderr: &mut Option<std::process::ChildStderr>, said: &mut Vec<u8>| {
        let mut some = [0u8; 4096];
        match stderr.as_mut().map(|pipe| pipe.read(&mut some)) {
            Some(Ok(n @ 1..)) => said.extend_from_slice(&some[..n.min(SAID_MOST - said.len())]),
            Some(Err(why)) if why.kind() == std::io::ErrorKind::Interrupted => {}
            _ => *stderr = None,
        }
    };
    while let Some(pipe) = &mut stdout {
        if stopped() {
            return Ok(None);
        }
        let [prints, says] = readable([Some(pipe.as_fd()), stderr.as_ref().map(|e| e.as_fd())], TICK).map_err(failed)?;
        if says {
            hear(&mut stderr, &mut said);
        }
        if !prints {
            continue;
        }
        if got == content.len() {
            // (By hand: a vector that grows by itself leaves what it held behind in memory.)
            let mut roomier = Zeroizing::new(vec![0u8; (got * 2).min(most + 1)]);
            roomier[..got].copy_from_slice(&content);
            content = roomier;
        }
        match pipe.read(&mut content[got..]) {
            Ok(0) => stdout = None,
            Ok(n) => got += n,
            Err(why) if why.kind() == std::io::ErrorKind::Interrupted => {}
            Err(why) => return Err(failed(why)),
        }
        if got > most {
            return Ok(Some(Printed { content, said, status: None }));
        }
    }
    // (It has printed all it will. It ends by itself, and soon; what it started and left
    // running may hold its error pipe for good, which isn't waited for.)
    let mut wait = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = op.0.try_wait().map_err(failed)? {
            break status;
        }
        if stopped() {
            return Ok(None);
        }
        if readable([None, stderr.as_ref().map(|e| e.as_fd())], wait).map_err(failed)?[1] {
            hear(&mut stderr, &mut said);
        }
        wait = (wait * 2).min(TICK);
    };
    while said.len() < SAID_MOST && readable([None, stderr.as_ref().map(|e| e.as_fd())], Duration::ZERO).map_err(failed)?[1] {
        hear(&mut stderr, &mut said);
    }
    // (No more room than it needs: an item's attachments are all held at once.)
    let content = if content.len() > got + 1 {
        Zeroizing::new(content[..got].to_vec())
    } else {
        content.truncate(got);
        content
    };
    Ok(Some(Printed { content, said, status: Some(status) }))
}

/// Reads attachment `file`'s content as it is, every byte (nothing trimmed). No more of it
/// is read than its item lists, or than the Vault keeps where that isn't said, and one byte
/// to know there is more. None once `stopped` says so.
fn read_file(file: &OpFile, stopped: &dyn Fn() -> bool) -> Result<Option<Zeroizing<Vec<u8>>>, OpError> {
    let most = file.size.unwrap_or(crate::VAULT_FILE_MOST).min(crate::VAULT_FILE_MOST) as usize;
    let expected = if file.size.is_some() { most } else { 64 << 10 };
    let Some(printed) = printed(&["read", "--no-newline", &file.reference], expected, most, stopped)? else { return Ok(None) };
    let more = printed.status.is_none();
    let content = printed.whole()?;
    match file.size {
        Some(size) if more => Err(OpError::Refused(format!(/* words */ "more came than the {size} bytes the item lists"))),
        Some(size) if size != content.len() as u64 => Err(OpError::Refused(format!(/* words */ "{} bytes came, and the item lists {size}", content.len()))),
        // (One whose size wasn't listed may be over what the Vault keeps, as its caller says.)
        _ => Ok(Some(content)),
    }
}

/// What importing `item` whole into project `tree_id` sends, in order: each attachment's
/// parts ([`crate::Request::VaultFilePart`]), then the import itself
/// ([`crate::Request::VaultImportWhole`]). `contents` are the attachments' contents, in
/// the order of `item.files`.
pub fn whole_import(tree_id: &str, item: ImportedOpItem, contents: &[zeroize::Zeroizing<Vec<u8>>], shared: bool, options: Option<crate::VaultOptions>) -> Vec<crate::Request> {
    let mut requests = Vec::new();
    let mut files = Vec::with_capacity(item.files.len());
    for (file, content) in item.files.iter().zip(contents) {
        // (Random through and through: an upload is held by its id.)
        let upload = uuid::Uuid::new_v4().to_string();
        let parts: Vec<&[u8]> = if content.is_empty() { vec![&[]] } else { content.chunks(crate::VAULT_FILE_PART).collect() };
        let count = parts.len();
        for (index, part) in parts.into_iter().enumerate() {
            requests.push(crate::Request::VaultFilePart { upload: upload.clone(), index: index as u32, last: index + 1 == count, data: crate::VaultFileData::encode(part) });
        }
        files.push(crate::VaultFileUpload { upload, name: file.name.clone(), section: file.section.clone() });
    }
    let ImportedOpItem { title, category, url, username, source_op_ref, fields, .. } = item;
    let import = crate::VaultPrivateImport { tree_id: tree_id.to_owned(), title, category, url, username, source_op_ref: Some(source_op_ref), fields };
    requests.push(crate::Request::VaultImportWhole { item: import, shared, options, files });
    requests
}

/// What lets go of the attachments `requests` ([`whole_import`]'s) send, for an import that
/// ends before its last: the host has no other word of that, and keeps them for minutes.
/// None where it has none.
pub fn uploads_drop(requests: &[crate::Request]) -> Option<crate::Request> {
    let Some(crate::Request::VaultImportWhole { files, .. }) = requests.last() else { return None };
    (!files.is_empty()).then(|| crate::Request::VaultUploadsDrop { uploads: files.iter().map(|f| f.upload.clone()).collect() })
}

/// The key a field is known by in the Vault, from what the store calls it: its purpose
/// (username, password), its kind (a one-time password), the notes, else its id (or label)
/// in lower case with white space and control characters as `_`, so that it is one word on
/// one line.
fn field_key(id: &str, label: &str, purpose: &str, kind: &str) -> String {
    if purpose.eq_ignore_ascii_case("USERNAME") || id.eq_ignore_ascii_case("username") {
        "username".to_owned()
    } else if purpose.eq_ignore_ascii_case("PASSWORD") || id.eq_ignore_ascii_case("password") {
        "password".to_owned()
    } else if kind.eq_ignore_ascii_case("OTP") || id.eq_ignore_ascii_case("one-time password") || id.eq_ignore_ascii_case("totp") {
        "totp".to_owned()
    } else if id.eq_ignore_ascii_case("notesPlain") || purpose.eq_ignore_ascii_case("NOTES") {
        "notes".to_owned()
    } else {
        let raw_key = if !id.is_empty() { id } else { label };
        raw_key.to_ascii_lowercase().replace(|c: char| c.is_whitespace() || c.is_control(), "_")
    }
}

fn tags(item: &serde_json::Value) -> Vec<String> {
    item.get("tags").and_then(|v| v.as_array()).into_iter().flatten()
        .filter_map(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

/// List items available in the operator's local Olo Passwords or 1Password (`op item list --format json`).
pub fn list_items(vault: Option<&str>) -> Result<Vec<crate::OpItemOverview>, OpError> {
    list_items_until(vault, &|| false).map(Option::unwrap_or_default)
}

/// Stop waiting for the password store when the import window closes.
pub fn list_items_until(vault: Option<&str>, stopped: &dyn Fn() -> bool) -> Result<Option<Vec<crate::OpItemOverview>>, OpError> {
    let mut args = vec!["item", "list", "--format", "json"];
    if let Some(v) = vault.filter(|s| !s.trim().is_empty()) {
        args.extend(["--vault", v]);
    }
    // The store lists metadata here. An overlong reply can still start
    // with valid JSON, so reject it before parsing any part of the list.
    const LIST_BYTES: usize = 64 << 20;
    let Some(out) = printed(&args, 64 << 10, LIST_BYTES, stopped)? else { return Ok(None) };
    if out.status.is_none() {
        return Err(OpError::Refused(/* words */ "The item list exceeds 64 MB. Nothing was imported.".into()));
    }
    let arr: Vec<serde_json::Value> = serde_json::from_slice(&out.whole()?).map_err(|e| OpError::CommandFailed(e.to_string()))?;
    let mut items = Vec::with_capacity(arr.len());
    for v in arr {
        if stopped() {
            return Ok(None);
        }
        let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_owned();
        let title = v.get("title").and_then(|x| x.as_str()).unwrap_or("").to_owned();
        if id.is_empty() && title.is_empty() {
            continue;
        }
        let vault_name = v.get("vault").and_then(|x| x.get("name")).and_then(|x| x.as_str()).unwrap_or("Default").to_owned();
        let category = v.get("category").and_then(|x| x.as_str()).unwrap_or("LOGIN").to_owned();
        let username = v.get("additional_information").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned);
        let url = v
            .get("urls")
            .and_then(|x| x.as_array())
            .and_then(|urls| urls.iter().find(|u| u.get("primary").and_then(|p| p.as_bool()) == Some(true)).or_else(|| urls.first()))
            .and_then(|u| u.get("href"))
            .and_then(|h| h.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        items.push(crate::OpItemOverview { tags: tags(&v), id, title, vault_name, category, username, url });
    }
    Ok(Some(items))
}

/// Fetch a full credential item from local Olo Passwords / 1Password via `op item get --format json`.
/// Accepts either an `op://VAULT/ITEM[/FIELD]` reference or an item ID/title plus optional `vault`.
/// None once `stopped` says so, however long `op` takes to answer.
pub fn fetch_item(item_or_ref: &str, vault: Option<&str>, stopped: &dyn Fn() -> bool) -> Result<Option<ImportedOpItem>, OpError> {
    let trimmed = item_or_ref.trim();
    let (item_arg, vault_arg, source_op_ref) = if trimmed.starts_with("op://") {
        let parsed = OpRef::parse(trimmed)?;
        let src = format!("op://{}/{}", parsed.vault, parsed.item);
        (parsed.item, Some(parsed.vault), src)
    } else {
        if trimmed.is_empty() {
            return Err(OpError::InvalidRef(item_or_ref.to_owned()));
        }
        let src = match vault.filter(|s| !s.trim().is_empty()) {
            Some(v) => format!("op://{v}/{trimmed}"),
            None => format!("op://Default/{trimmed}"),
        };
        (trimmed.to_owned(), vault.filter(|s| !s.trim().is_empty()).map(ToOwned::to_owned), src)
    };

    let mut args = vec!["item", "get", &item_arg, "--format", "json"];
    if let Some(v) = &vault_arg {
        args.extend(["--vault", v]);
    }
    let Some(printed) = printed(&args, 64 << 10, usize::MAX - 1, stopped)? else { return Ok(None) };
    let val: serde_json::Value = serde_json::from_slice(&printed.whole()?).map_err(|e| OpError::CommandFailed(e.to_string()))?;
    Ok(Some(imported(&val, &item_arg, vault_arg.as_deref(), source_op_ref)))
}

/// The item `op item get --format json` printed (`val`), as the Vault imports it.
/// It was asked for as `item_arg`, of the vault `vault_arg`.
fn imported(val: &serde_json::Value, item_arg: &str, vault_arg: Option<&str>, source_op_ref: String) -> ImportedOpItem {
    let text = |v: &serde_json::Value, key: &str| v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_owned();
    let title = val.get("title").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).unwrap_or(item_arg).to_owned();
    let category = val.get("category").and_then(|x| x.as_str()).unwrap_or("LOGIN").to_owned();
    // (A section by its id, its title from the item's list where the field doesn't say it.
    // One with no title is no section to show: 1Password's "add more".)
    let sections: Vec<(String, String)> = val.get("sections").and_then(|x| x.as_array()).into_iter().flatten().map(|s| (text(s, "id"), text(s, "label"))).collect();
    let section_of = |v: &serde_json::Value| -> (Option<String>, Option<String>) {
        let Some(section) = v.get("section").filter(|s| !s.is_null()) else { return (None, None) };
        let id = text(section, "id");
        let label = Some(text(section, "label")).filter(|l| !l.trim().is_empty()).or_else(|| sections.iter().find(|(sid, _)| *sid == id).map(|(_, l)| l.clone()).filter(|l| !l.trim().is_empty()));
        (Some(id), label)
    };

    let listed_as = |list: &str| val.get(list).and_then(|x| x.as_array()).into_iter().flatten();
    let label_of = |f: &serde_json::Value| Some(text(f, "label")).filter(|s| !s.is_empty()).unwrap_or_else(|| text(f, "id"));
    // Every web address, in the store's order, the primary one (else the first) the item's `url`.
    let urls: Vec<&serde_json::Value> = listed_as("urls").filter(|u| !text(u, "href").trim().is_empty()).collect();
    let url = urls.iter().find(|u| u.get("primary").and_then(|p| p.as_bool()) == Some(true)).or_else(|| urls.first()).map(|u| text(u, "href").trim().to_owned());

    let own_keys: Vec<String> = listed_as("fields").map(|f| field_key(&text(f, "id"), &label_of(f), &text(f, "purpose"), &text(f, "type"))).collect();
    let mut keys = crate::vault_fields::FieldKeys::of(own_keys.iter().map(String::as_str).chain(urls.iter().map(|_| crate::VAULT_WEBSITE)), listed_as("fields").chain(listed_as("urls")).map(label_of));
    let mut username: Option<String> = None;
    let mut fields: Vec<crate::VaultFieldPayload> = Vec::new();
    for (f, own) in listed_as("fields").zip(own_keys) {
        let value = text(f, "value");
        let id = text(f, "id");
        let label = label_of(f);
        let purpose = text(f, "purpose");
        let ftype = text(f, "type");
        let key = if own.is_empty() { keys.take(own) } else { keys.own(own) };
        let secret = !matches!(key.as_str(), "username" | "email" | "url" | "website") || ftype.eq_ignore_ascii_case("CONCEALED") || ftype.eq_ignore_ascii_case("SSHKEY");
        // (The item is listed by it, in plain text.)
        if key == "username" && !secret && !value.trim().is_empty() {
            username = Some(value.clone());
        }
        let kind = if purpose.eq_ignore_ascii_case("NOTES") || id.eq_ignore_ascii_case("notesPlain") { "notes".to_owned() } else { ftype.to_ascii_lowercase() };
        fields.push(crate::VaultFieldPayload { key, label, value, secret, section: section_of(f).1, kind: Some(kind).filter(|k| !k.is_empty()) });
    }

    for u in &urls {
        let key = keys.own(crate::VAULT_WEBSITE.to_owned());
        let label = Some(text(u, "label")).filter(|l| !l.trim().is_empty()).unwrap_or_else(|| crate::VAULT_WEBSITE.to_owned());
        fields.push(crate::VaultFieldPayload { key, label, value: text(u, "href").trim().to_owned(), secret: false, section: None, kind: Some(crate::VAULT_WEBSITE.to_owned()) });
    }

    // The attachments, read by `op read` by the vault's, the item's, their section's and their
    // own ids. (The first two as they were asked for, where the store doesn't list them.)
    let listed = |id: String, asked: &str| if id.is_empty() { asked.to_owned() } else { id };
    let vault = listed(val.get("vault").map(|v| text(v, "id")).unwrap_or_default(), vault_arg.unwrap_or_default());
    let item = listed(text(val, "id"), item_arg);
    let files = listed_as("files")
        .map(|f| {
            let (id, (section_id, section)) = (text(f, "id"), section_of(f));
            let parts: Vec<&str> = [Some(vault.as_str()), Some(item.as_str()), section_id.as_deref(), Some(id.as_str())].into_iter().flatten().collect();
            let readable = parts.iter().all(|part| is_reference_part(part));
            let reference = if readable { format!("op://{}?attribute=content", parts.join("/")) } else { String::new() };
            // (One with no name is kept in the list: the item isn't whole without it.)
            OpFile { name: text(f, "name"), size: f.get("size").and_then(serde_json::Value::as_u64), section, reference }
        })
        .collect();

    ImportedOpItem { tags: tags(val), title, category, url, username, source_op_ref, fields, files }
}

#[cfg(test)]
#[path = "../tests/scratch/mod.rs"]
mod scratch;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_op_references_with_and_without_field() {
        let r = OpRef::parse("op://Shared/Olo Agent Armada Key").unwrap();
        assert_eq!(r.vault, "Shared");
        assert_eq!(r.item, "Olo Agent Armada Key");
        assert_eq!(r.field, None);

        let r2 = OpRef::parse("op://Shared/Armada SSH/private key").unwrap();
        assert_eq!(r2.vault, "Shared");
        assert_eq!(r2.item, "Armada SSH");
        assert_eq!(r2.field.as_deref(), Some("private key"));

        assert!(OpRef::parse("not-op://foo/bar").is_err());
        assert!(OpRef::parse("op://only-vault").is_err());
    }

    /// (`OLO_ARMADA_OP_BIN` is the whole program's: one test's stand-in at a time.)
    static OP: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A stand-in `op` in `dir`, whose words are `script`.
    fn stand_in(dir: &std::path::Path, script: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let op = dir.join("op");
        std::fs::write(&op, format!("#!/bin/sh\ncd '{}' || exit 1\n{script}", dir.display())).unwrap();
        std::fs::set_permissions(&op, std::fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY: the tests that read or set it hold `OP`.
        unsafe { std::env::set_var("OLO_ARMADA_OP_BIN", &op) };
    }

    /// The item an import reads from `json`, as `op item get` prints it.
    fn read_as(json: serde_json::Value) -> ImportedOpItem {
        read_from(json, "Work", "it-1")
    }

    /// [`read_as`], of the item asked for as `item` of the vault `vault`.
    fn read_from(json: serde_json::Value, vault: &str, item: &str) -> ImportedOpItem {
        imported(&json, item, Some(vault), format!("op://{vault}/{item}"))
    }

    /// A username the store keeps as a secret is one here too: a field to be revealed, and
    /// not the name the Vault lists the item by, which is kept and shown in plain text.
    /// (Fault: a token kept in a concealed field with the id `username` was listed in the
    /// Vault's table, and stored unsealed.)
    #[test]
    fn a_concealed_username_is_not_the_name_an_item_is_listed_by() {
        for field in [
            serde_json::json!({ "id": "username", "label": "username", "type": "CONCEALED", "value": "tok-1" }),
            serde_json::json!({ "id": "x1", "label": "login", "purpose": "USERNAME", "type": "CONCEALED", "value": "tok-1" }),
        ] {
            let item = read_as(serde_json::json!({ "id": "it-1", "title": "Deploy", "fields": [field] }));
            assert_eq!((item.username, item.fields[0].secret, item.fields[0].value.as_str()), (None, true, "tok-1"));
        }
    }

    /// Each attachment is the file its item lists, at the size it lists, or the import says
    /// why not. (Faults: a field titled with an attachment's ID was read in its place; one
    /// listed as empty that wasn't, was taken as it came; one with no name was passed over,
    /// and the rest imported as if whole; one deleted before it was read had the content of
    /// another whose name is its ID, which was then imported twice; and one had the content of
    /// another that was given its ID after the item was listed.)
    #[test]
    fn an_attachment_is_the_file_listed_or_the_import_is_refused() {
        let _one = OP.lock().unwrap_or_else(|e| e.into_inner());
        let dir = super::scratch::TestDir::make("olo-op-", "", usize::MAX, None);
        // (As `op` resolves a reference: a field by its title before a file by its ID, but
        // for a file's content asked for as that.)
        stand_in(
            &dir,
            r#"case "$1 $3" in item*) exec cat now.json ;; esac
case "$3" in
  'op://v1/it-1/f1?attribute=content') printf 'a file' ;;
  'op://v1/it-1/f1') printf 'secret' ;;
  'op://v1/it-1/f2'*) printf 'x' ;;
  'op://v1/it-1/f3'*) printf 'anything' ;;
  'op://v1/it-1/f4'*|'op://v1/it-1/f5'*) printf 'b file' ;;
  *) exit 1 ;;
esac
"#,
        );
        // (What the store lists as the item is imported, and by the time its files are read.)
        let read_once = |files: serde_json::Value, now: serde_json::Value| {
            let listed = |files| serde_json::json!({ "id": "it-1", "title": "Deploy", "vault": { "id": "v1" }, "files": files });
            std::fs::write(dir.join("now.json"), listed(now).to_string()).unwrap();
            let item = read_as(listed(files));
            read_files(&item, &|| false).map(|contents| contents.unwrap().iter().map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>()).map_err(|why| why.to_string())
        };
        let read = |files: serde_json::Value| read_once(files.clone(), files);
        assert_eq!(read(serde_json::json!([{ "id": "f1", "name": "a.key", "size": 6 }])), Ok(vec!["a file".to_owned()]));
        assert!(read(serde_json::json!([{ "id": "f2", "name": "empty", "size": 0 }])).is_err(), "a byte of a file listed as empty");
        assert_eq!(read(serde_json::json!([{ "id": "f3", "name": "unlisted" }])), Ok(vec!["anything".to_owned()]), "a file listed with no size");
        assert!(read(serde_json::json!([{ "id": "f1", "name": "a.key", "size": 6 }, { "id": "f2", "name": "", "size": 1 }])).is_err_and(|why| why.contains("needs a name")));
        // (`f4` is gone, and `op` finds the other by its name.)
        let namesake = serde_json::json!({ "id": "f5", "name": "f4", "size": 6 });
        let gone = read_once(serde_json::json!([{ "id": "f4", "name": "one.key", "size": 6 }, namesake]), serde_json::json!([namesake]));
        assert!(gone.is_err_and(|why| why.contains("one.key")), "another's content was taken for a deleted attachment's");
        // (`op` gives the first that has the ID: by then, perhaps another than was listed.)
        let first = serde_json::json!({ "id": "f1", "name": "a.key", "size": 6 });
        let mut now = vec![serde_json::json!([{ "id": "f1", "name": "b.key", "size": 6 }, first]), serde_json::json!([first, { "id": "F1", "name": "b.key", "size": 6 }])];
        now.retain(|now| !read_once(serde_json::json!([first]), now.clone()).is_err_and(|why| why.contains(".key”")));
        assert!(now.is_empty(), "taken, though another had its ID by then: {now:#?}");
        unsafe { std::env::remove_var("OLO_ARMADA_OP_BIN") };
    }

    /// An attachment whose ID, or its section's, its item's or its vault's, can't name it alone
    /// to `op`, or that has another's ID, is refused before any is read. (Faults: an ID with a
    /// `/` in it named something else, as an item's an attachment of another item, and that was
    /// read; one in a section that lists no ID was asked for as if in none; and of two
    /// attachments with one ID both were imported with the first one's bytes.)
    #[test]
    fn an_attachment_its_id_does_not_tell_apart_is_refused() {
        let named = |files: &[serde_json::Value]| files_named(&read_as(serde_json::json!({ "id": "it-1", "title": "Deploy", "vault": { "id": "v1" }, "files": files }))).map_err(|why| why.to_string());
        let file = |id: &str, name: &str, section: Option<&str>| serde_json::json!({ "id": id, "name": name, "size": 3, "section": section.map(|id| serde_json::json!({ "id": id })) });
        let mut taken = Vec::new();
        let mut refused = |files: &[serde_json::Value]| {
            if !named(files).is_err_and(|why| why.contains("b.key")) {
                taken.push(serde_json::json!(files).to_string());
            }
        };
        for id in ["", " ", "/", "s1/f1", "f1?attribute=value", " f1", "f\n1", "clé"] {
            refused(&[file("f0", "a.key", None), file(id, "b.key", None)]);
        }
        for section in [" ", "s/1"] {
            refused(&[file("f1", "b.key", Some(section))]);
        }
        for section in [serde_json::json!({ "id": "", "label": "Production" }), serde_json::json!({ "label": "Production" }), serde_json::json!({})] {
            refused(&[serde_json::json!({ "id": "f1", "name": "b.key", "size": 3, "section": section })]);
        }
        // (`op` takes a reference in any case.)
        refused(&[file("f1", "a.key", None), file("F1", "b.key", None)]);
        // (Asked for with no section, `op` looks in every one.)
        for (one, other) in [(None, None), (Some("s1"), Some("s1")), (None, Some("s1")), (Some("s1"), None)] {
            refused(&[file("f1", "a.key", one), file("f1", "b.key", other)]);
        }
        // Its item and its vault: as the store lists them, or as they were asked for where it doesn't.
        let of = |listed: serde_json::Value, vault: &str, item: &str| {
            let mut json = serde_json::json!({ "title": "Deploy", "files": [file("f1", "b.key", None)] });
            json.as_object_mut().unwrap().extend(listed.as_object().unwrap().clone());
            files_named(&read_from(json, vault, item)).map_err(|why| why.to_string())
        };
        for (listed, vault, item) in [
            (serde_json::json!({ "id": "db/prod", "vault": { "id": "v1" } }), "Work", "it-1"),
            (serde_json::json!({ "id": "it-1", "vault": { "id": "v1/db" } }), "Work", "it-1"),
            (serde_json::json!({ "vault": { "id": "v1" } }), "Work", "db/prod"),
            (serde_json::json!({ "id": "it-1" }), "Work/Prod", "it-1"),
            (serde_json::json!({ "id": "it-1", "vault": { "name": "Work?" } }), "Work?", "it-1"),
            // (Olo's own `op` reads this one. 1Password documents only the letters of ASCII.)
            (serde_json::json!({ "id": "it-1", "vault": { "name": "Café" } }), "Café", "it-1"),
        ] {
            if !of(listed.clone(), vault, item).is_err_and(|why| why.contains("b.key")) {
                taken.push(format!("{item} of {vault}, listed as {listed}"));
            }
        }
        assert!(taken.is_empty(), "taken: {taken:#?}");
        assert_eq!(named(&[file("f1", "a.key", None), file("f2-A.b_c", "a.key", Some("add more"))]), Ok(()));
        assert_eq!(of(serde_json::json!({}), "My Work", "Deploy key"), Ok(()));
    }

    /// An attachment that turns out larger than its item lists is let go of as soon as it is,
    /// and its reader ended and reaped; one whose reader has much to say beside it comes
    /// whole. (Faults: all of it was read into memory first, however large; and a reader
    /// that filled its error pipe would wait for good.)
    #[test]
    fn an_attachment_larger_than_listed_is_not_read_to_its_end() {
        let _one = OP.lock().unwrap_or_else(|e| e.into_inner());
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(60);
        let dir = super::scratch::TestDir::make("olo-op-", "", usize::MAX, None);
        stand_in(
            &dir,
            r#"case "$1" in item) exec cat now.json ;; esac
echo $$ > pid
case "$3" in
  *f1*) head -c 33554432 /dev/zero && : > whole ;;
  *f2*) head -c 1048576 /dev/zero >&2; printf abc ;;
esac
"#,
        );
        let read = |id: &str, size: Option<u64>| {
            let listed = serde_json::json!({ "id": "it-1", "title": "Deploy", "vault": { "id": "v1" }, "files": [{ "id": id, "name": "a.bin", "size": size }] });
            std::fs::write(dir.join("now.json"), listed.to_string()).unwrap();
            let item = read_as(listed);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(read_files(&item, &|| false).map(|c| c.unwrap().iter().map(|c| c.len()).sum::<usize>()).map_err(|why| why.to_string())));
            rx.recv_timeout(HANG_GUARD).expect("the read ends")
        };
        for size in [Some(3), None] {
            assert!(read("f1", size).is_err(), "listed as {size:?}");
            let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
            assert!(!std::path::Path::new("/proc").join(pid.trim()).exists(), "listed as {size:?}: its reader is still there");
            assert!(!dir.join("whole").exists(), "listed as {size:?}: all 32 MB of it were read");
        }
        assert_eq!(read("f2", Some(3)), Ok(3));
        unsafe { std::env::remove_var("OLO_ARMADA_OP_BIN") };
    }

    /// Attachments whose sizes the store doesn't list take the room their bytes need, however
    /// many an item has, and a long one of them comes whole. (Fault: each held 8 MB until the
    /// item was imported, so an item with a hundred small ones held 800 MB.)
    #[test]
    fn attachments_of_no_listed_size_hold_only_what_came() {
        let _one = OP.lock().unwrap_or_else(|e| e.into_inner());
        let dir = super::scratch::TestDir::make("olo-op-", "", usize::MAX, None);
        stand_in(&dir, "case \"$1 $3\" in item*) exec cat now.json ;; *long*) exec seq 1 40000 ;; *) printf abc ;; esac\n");
        let mut files: Vec<_> = (0..40).map(|n| serde_json::json!({ "id": format!("f{n}"), "name": format!("{n}.txt") })).collect();
        files.push(serde_json::json!({ "id": "long", "name": "long.txt" }));
        let listed = serde_json::json!({ "id": "it-1", "title": "Deploy", "vault": { "id": "v1" }, "files": files });
        std::fs::write(dir.join("now.json"), listed.to_string()).unwrap();
        let mut contents = read_files(&read_as(listed), &|| false).unwrap().unwrap();
        let long: String = (1..=40000).map(|n| format!("{n}\n")).collect();
        assert!(*contents.pop().unwrap() == long.as_bytes(), "the long one isn't what `op` gave");
        assert!(contents.iter().all(|c| ***c == *b"abc"));
        let held: usize = contents.iter().map(|c| c.capacity()).sum();
        assert!(held < 1 << 20, "40 attachments of 3 bytes hold {held} bytes");
        unsafe { std::env::remove_var("OLO_ARMADA_OP_BIN") };
    }

    /// Stop ends a read whose `op` has stopped answering, whatever it had said by then, and
    /// `op` with it. (Fault: the import waited for `op` for good, its Stop pressed and off,
    /// and only closing the app ended it.)
    #[test]
    fn a_read_of_an_op_that_never_ends_ends_when_stopped() {
        let _one = OP.lock().unwrap_or_else(|e| e.into_inner());
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(60);
        let dir = super::scratch::TestDir::make("olo-op-", "", usize::MAX, None);
        // (`stalled` once it has said its last. It ends by itself after the guard.)
        stand_in(
            &dir,
            r#"echo $$ > pid
case "$1 $3" in
  item*) printf '{"id":' ;;
  *f1*) printf a ;;
  *f2*) printf abc; exec >&- 2>&- ;;
esac
: > stalled
exec sleep 90
"#,
        );
        for what in ["f1", "f2", "item"] {
            let _ = std::fs::remove_file(dir.join("stalled"));
            let stalled = dir.join("stalled");
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let stopped = || stalled.exists();
                let none = if what == "item" {
                    fetch_item("op://v1/it-1", None, &stopped).map(|got| got.is_none()).map_err(|why| why.to_string())
                } else {
                    let item = read_as(serde_json::json!({ "id": "it-1", "title": "Deploy", "vault": { "id": "v1" }, "files": [{ "id": what, "name": "a.bin", "size": 3 }] }));
                    read_files(&item, &stopped).map(|got| got.is_none()).map_err(|why| why.to_string())
                };
                tx.send(none)
            });
            assert_eq!(rx.recv_timeout(HANG_GUARD), Ok(Ok(true)), "{what}: Stop didn't end the read");
            let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
            assert!(!std::path::Path::new("/proc").join(pid.trim()).exists(), "{what}: `op` is still there");
        }
        unsafe { std::env::remove_var("OLO_ARMADA_OP_BIN") };
    }

    /// A field the store gives no ID takes its key from its label, on one line however many
    /// the label has, and two that come to the same key are kept apart. (Fault: the label's
    /// line break was in the key, so the reference to the field was two lines, and a shell
    /// ran the second.)
    #[test]
    fn a_key_made_from_a_label_is_one_word() {
        let field = |label: &str| serde_json::json!({ "label": label, "type": "STRING", "value": "v" });
        let item = read_as(serde_json::json!({ "id": "it-1", "title": "Deploy", "fields": [field("API\nkey"), field("API key"), field("api\u{1b}\tkey\r")] }));
        assert_eq!(item.fields.iter().map(|f| (f.key.as_str(), f.label.as_str())).collect::<Vec<_>>(), [("api_key", "API\nkey"), ("api_key_2", "API key"), ("api__key_", "api\u{1b}\tkey\r")]);
    }

    /// A field that has a key of its own is imported with it, though fields before it repeat a
    /// key and one of them could have been given that for its number: as the same fields are
    /// read where an earlier release imported them. (Fault: of two one-time passwords and then
    /// a field with the ID `totp_2`, the second password was imported as `totp_2`, and the
    /// field as `totp_2_2`.)
    #[test]
    fn a_repeated_key_never_takes_the_one_a_later_field_has() {
        let otp = |id: &str| (id.to_owned(), "one-time password", "OTP", "", "totp");
        let login = |id: &str| (id.to_owned(), "login", "STRING", "USERNAME", "username");
        let text = |id: &str, label: &'static str, own: &'static str| (id.to_owned(), label, "STRING", "", own);
        let mut wrong = Vec::new();
        for (fields, want) in [
            (vec![otp("o1"), otp("o2"), text("totp_2", "Recovery", "totp_2")], vec!["totp", "totp_3", "totp_2"]),
            (vec![otp("o1"), otp("o2"), otp("o3"), text("TOTP 3", "Backup codes", "totp_3")], vec!["totp", "totp_2", "totp_4", "totp_3"]),
            (vec![login("u1"), login("u2"), text("x9", "Username_2", "x9"), text("username_3", "Old login", "username_3")], vec!["username", "username_4", "x9", "username_3"]),
        ] {
            let listed: Vec<_> = fields.iter().map(|(id, label, kind, purpose, _)| serde_json::json!({ "id": id, "label": label, "type": kind, "purpose": purpose, "value": id })).collect();
            let mut item = read_as(serde_json::json!({ "id": "it-1", "title": "Deploy", "fields": listed }));
            let imported: Vec<String> = item.fields.iter_mut().zip(&fields).map(|(field, (.., own))| std::mem::replace(&mut field.key, (*own).to_owned())).collect();
            let read = crate::vault_read_keys(&item.fields, &vec![false; fields.len()]);
            for (keys, how) in [(imported, "imported"), (read, "read where they are kept under their own keys")] {
                if keys != want {
                    wrong.push(format!("{how}: {keys:?}, not {want:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn resolves_ssh_key_and_vault_items_through_op_command() {
        let _one = OP.lock().unwrap_or_else(|e| e.into_inner());
        let dir = super::scratch::TestDir::make("olo-op-", "", usize::MAX, None);
        let fake_op = dir.join("op");
        std::fs::write(
            &fake_op,
            r#"#!/bin/sh
if [ "$1" = "read" ] && [ "$2" = "--no-newline" ]; then
  case "$3" in
    "op://v1/it-1/sec-cert/f1?attribute=content") printf 'DER\000\001\n\n' ;;
    "op://v1/it-1/f2?attribute=content") printf '' ;;
    "op://v1/it-1/sec-cert/f3?attribute=content"|"op://v1/it-1/sec-cert/report.pdf") printf 'first' ;;
    "op://v1/it-1/sec-cert/f4?attribute=content") printf 'other' ;;
    "op://v1/it-1/sec-prod/f5?attribute=content") printf 'a file' ;;
    "op://v1/it-1/sec-prod/region") printf 'eu-1!!' ;;
    "op://v1/it-1/f6?attribute=content") printf 'cut' ;;
    *) exit 1 ;;
  esac
  exit 0
fi
if [ "$1" = "read" ]; then
  echo '-----BEGIN OPENSSH PRIVATE KEY-----
TESTKEY
-----END OPENSSH PRIVATE KEY-----'
  exit 0
fi
if [ "$1" = "item" ] && [ "$2" = "list" ]; then
  printf '[{"id":"it-1","title":"Staging Stripe","tags":["release","work"],"vault":{"id":"v1","name":"Work"},"category":"LOGIN","additional_information":"qa@example.com","urls":[{"primary":true,"href":"https://staging.example.com"}]}]\n'
  exit 0
fi
if [ "$1" = "item" ] && [ "$2" = "get" ]; then
  printf '%s\n' '{"id":"it-1","title":"Staging Stripe","tags":["release","work"],"vault":{"id":"v1","name":"Work"},"category":"LOGIN",
    "urls":[{"label":"dashboard","href":"https://dashboard.example.com"},{"primary":true,"href":"https://staging.example.com"},{"label":"api","href":"https://api.example.com"}],
    "sections":[{"id":"add more"},{"id":"sec-prod","label":"Production"},{"id":"sec-cert","label":"Certificates"}],
    "fields":[{"id":"username","label":"username","purpose":"USERNAME","type":"STRING","value":"qa@example.com"},
      {"id":"password","label":"password","purpose":"PASSWORD","type":"CONCEALED","value":"s3cr3t-pass"},
      {"id":"Recovery Code","label":"recovery code","type":"CONCEALED","value":"","section":{"id":"add more"}},
      {"id":"recovery_code","label":"recovery code (old)","type":"CONCEALED","value":"r-1","section":{"id":"sec-prod"}},
      {"id":"region","label":"region","type":"STRING","value":"","section":{"id":"sec-prod","label":"Production"}},
      {"id":"notesPlain","label":"notesPlain","purpose":"NOTES","type":"STRING","value":""}],
    "files":[{"id":"f1","name":"cert.der","size":7,"section":{"id":"sec-cert"}},{"id":"f2","name":"notes.txt","size":0},
      {"id":"f3","name":"report.pdf","size":5,"section":{"id":"sec-cert"}},{"id":"f4","name":"report.pdf","size":5,"section":{"id":"sec-cert"}},
      {"id":"f5","name":"region","size":6,"section":{"id":"sec-prod"}},{"id":"f6","name":"a/b.txt","size":9}]}'
  exit 0
fi
exit 1
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_op, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // SAFETY: isolated unit test setting test-only env var.
        unsafe { std::env::set_var("OLO_ARMADA_OP_BIN", &fake_op) };
        let key = read_ssh_private_key("op://Team/AgentArmada").unwrap();
        assert!(key.contains("BEGIN OPENSSH PRIVATE KEY"));

        let list = list_items(Some("Work")).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "Staging Stripe");
        assert_eq!(list[0].username.as_deref(), Some("qa@example.com"));

        // The item whole (#187): every field, the empty ones too, each in its section; every
        // web address in order, the primary one its `url`; two ids that read as one key kept
        // apart; and its attachments, their bytes exactly as stored. (Fault: empty fields,
        // sections, all but one address and every attachment were dropped, and a second
        // `recovery_code` could not be read by its key.)
        let item = fetch_item("op://Work/Staging Stripe", None, &|| false).unwrap().unwrap();
        assert_eq!(item.title, "Staging Stripe");
        assert_eq!(list[0].tags, ["release", "work"]);
        assert_eq!(item.tags, list[0].tags);
        assert_eq!(item.url.as_deref(), Some("https://staging.example.com"));
        assert_eq!(item.username.as_deref(), Some("qa@example.com"));
        type Said<'a> = (&'a str, &'a str, &'a str, Option<&'a str>, Option<&'a str>, bool);
        let fields: Vec<Said> = item.fields.iter().map(|f| (f.key.as_str(), f.label.as_str(), f.value.as_str(), f.section.as_deref(), f.kind.as_deref(), f.secret)).collect();
        assert_eq!(
            fields,
            [
                ("username", "username", "qa@example.com", None, Some("string"), false),
                ("password", "password", "s3cr3t-pass", None, Some("concealed"), true),
                ("recovery_code", "recovery code", "", None, Some("concealed"), true),
                ("recovery_code_2", "recovery code (old)", "r-1", Some("Production"), Some("concealed"), true),
                ("region", "region", "", Some("Production"), Some("string"), true),
                ("notes", "notesPlain", "", None, Some("notes"), true),
                ("website", "dashboard", "https://dashboard.example.com", None, Some("website"), false),
                ("website_2", "website", "https://staging.example.com", None, Some("website"), false),
                ("website_3", "api", "https://api.example.com", None, Some("website"), false),
            ]
        );
        let files: Vec<(&str, Option<u64>, Option<&str>)> = item.files.iter().map(|f| (f.name.as_str(), f.size, f.section.as_deref())).collect();
        assert_eq!(files[..2], [("cert.der", Some(7), Some("Certificates")), ("notes.txt", Some(0), None)]);
        // Each attachment's own bytes: two of one name and size in one section, and one named
        // as a text field of its section is. (Fault: read by name, the second was the first's
        // copy, and the third the text field's value.) One that isn't the size listed is refused.
        let read: Vec<_> = item.files.iter().map(|f| read_file(f, &|| false).ok().flatten().map(|content| content.to_vec())).collect();
        let bytes = |b: &[u8]| Some(b.to_vec());
        assert_eq!(read, [bytes(b"DER\0\x01\n\n"), bytes(b""), bytes(b"first"), bytes(b"other"), bytes(b"a file"), None]);

        // More than an item in the Vault may have is refused from the list, before anything is
        // read. (Fault: every attachment was read into memory, and the host refused the item.)
        let asked = std::cell::Cell::new(0);
        let read = |files: Vec<OpFile>| {
            let item = ImportedOpItem { files, ..item.clone() };
            read_files(&item, &|| asked.replace(asked.get() + 1) > 200).map_err(|why| why.to_string())
        };
        let many = |n: usize, size: u64| (0..n).map(|n| OpFile { size: Some(size), reference: format!("op://v1/it-1/n{n}?attribute=content"), ..item.files[2].clone() }).collect::<Vec<_>>();
        assert!(read(many(101, 5)).unwrap_err().contains("100 attachments"));
        assert!(read(many(9, crate::VAULT_FILE_MOST)).unwrap_err().contains("64 MB"));
        assert_eq!(asked.get(), 0, "an attachment was asked for");
        assert_eq!(read(item.files[2..4].to_vec()).unwrap().map(|c| c.len()), Some(2));

        unsafe { std::env::remove_var("OLO_ARMADA_OP_BIN") };
    }
}
