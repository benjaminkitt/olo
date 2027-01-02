//! One writer per program. A run owns the program directory until its
//! last save. Only the pool handles the contents of a managed folder.
use super::native::{Account, Failure, Record, Save, Switch, valid_id};
use crate::{gateway::Shared, model::Provider, store::write_private};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::{fs::{DirBuilderExt, MetadataExt, OpenOptionsExt}, net::UnixStream}},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

use Failure::{Busy, Invalid, Missing, Stale, Store, Temporary, Unnamed};
type Result<T> = std::result::Result<T, Failure>;
const LIMIT: u64 = 2 << 20;

#[path = "login.rs"]
mod login;
pub(crate) use login::Writers;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Run {
    pub provider: Provider,
    pub generation: u64,
    pub id: String,
    pub operation: String,
}

impl Run {
    fn account(&self) -> Account<'_> {
        Account { provider: self.provider, id: &self.id, generation: self.generation }
    }

    fn saved(&self, pool: &Shared, check: bool) -> Result<Record> {
        if check { self.account().read(pool) } else { self.account().active(pool) }
    }

    fn folder(&self, check: bool) -> String {
        if check { format!(".check-{}", self.name()) } else { self.name() }
    }

    fn name(&self) -> String {
        format!("{}-{}", self.generation, self.id)
    }
}

fn owned(m: &fs::Metadata, mode: u32) -> bool {
    // SAFETY: geteuid has no preconditions.
    m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o7777 == mode
}

// Pin each parent. Opening a path with O_NOFOLLOW protects only its
// final component. All children below are fixed names or validated IDs.
fn at(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(Store),
    }
}

// A lost socket releases the file lock but leaves .writer. The next
// daemon must reconcile that generation before changing owners.
pub(super) fn idle(provider: Provider) -> Result<Option<File>> {
    let base = olo_xdg::config_dir().join("managed");
    if !present(&base)? {
        return Ok(None);
    }
    let base = directory(&base, false)?;
    let path = at(&base).join(provider.key());
    if !present(&path)? {
        return Ok(None);
    }
    let program = directory(&path, false)?;
    program.try_lock().map_err(|_| Busy)?;
    if present(&at(&program).join(".writer"))? {
        return Err(Busy);
    }
    login::forget(&program)?;
    Ok(Some(program))
}

fn directory(path: &Path, create: bool) -> Result<File> {
    if create && let Err(e) = fs::DirBuilder::new().mode(0o700).create(path) && e.kind() != io::ErrorKind::AlreadyExists {
        return Err(Store);
    }
    let dir = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path).map_err(|_| Invalid)?;
    owned(&dir.metadata().map_err(|_| Store)?, 0o700).then_some(dir).ok_or(Invalid)
}

fn files(root: &File, provider: Provider, create: bool) -> Result<File> {
    if provider != Provider::Antigravity {
        return root.try_clone().map_err(|_| Store);
    }
    let gemini = directory(&at(root).join(".gemini"), create)?;
    directory(&at(&gemini).join("antigravity-cli"), create)
}

// `unified` names agy's unified slot, which agy reads while its marker
// exists. Other programs have one slot.
fn names(provider: Provider, unified: bool) -> (&'static str, Option<&'static str>) {
    match provider {
        Provider::Claude => (".credentials.json", Some(".claude.json")),
        Provider::Codex => ("auth.json", None),
        Provider::Antigravity if unified => ("antigravity-oauth-token-unified", None),
        Provider::Antigravity => ("antigravity-oauth-token", None),
    }
}

// agy's marker, in `.gemini`.
const MARKER: &str = "antigravity-unified-session";
const MARKER_LIMIT: u64 = 4 << 10;

fn is_false(b: &bool) -> bool {
    !*b
}

// The slot of the sign-in in this home: whether agy's marker is there.
fn unified(root: &File, provider: Provider) -> Result<bool> {
    if provider != Provider::Antigravity {
        return Ok(false);
    }
    marker(&directory(&at(root).join(".gemini"), false)?)
}

// agy only tests that its marker exists, so its bytes are never read here.
// agy makes it with a mode that could not be observed: any mode passes
// that has no special bits and no write bit for others. A link, a second
// name or a large file does not.
fn marker(gemini: &File) -> Result<bool> {
    let file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(at(gemini).join(MARKER)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(Invalid),
    };
    let m = file.metadata().map_err(|_| Store)?;
    // SAFETY: geteuid has no preconditions.
    let ours = m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o7022 == 0;
    if !m.is_file() || !ours || m.nlink() != 1 || m.len() > MARKER_LIMIT {
        return Err(Invalid);
    }
    Ok(true)
}

// The pool's own marker is empty and private. One already there must be
// one the pool wrote. Written after the token, so agy never finds the
// marker without its sign-in.
fn write_marker(root: &File) -> Result<()> {
    let gemini = directory(&at(root).join(".gemini"), false)?;
    if present(&at(&gemini).join(MARKER))? && !read(&gemini, MARKER)?.is_empty() {
        return Err(Stale);
    }
    write_private(&at(&gemini).join(MARKER), b"").and_then(|()| gemini.sync_all()).map_err(|_| Store)
}

fn remove_marker(gemini: &File) -> Result<()> {
    if marker(gemini)? {
        fs::remove_file(at(gemini).join(MARKER)).map_err(|_| Store)?;
    }
    gemini.sync_all().map_err(|_| Store)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Store),
        _ => Ok(()),
    }
}

fn write(dir: &File, name: &str, value: &impl Serialize) -> Result<()> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| Invalid)?);
    if bytes.len() as u64 > LIMIT {
        return Err(Invalid);
    }
    write_private(&at(dir).join(name), &bytes).and_then(|()| dir.sync_all()).map_err(|_| Store)
}

fn read(dir: &File, name: &str) -> Result<Zeroizing<Vec<u8>>> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(at(dir).join(name));
    let file = file.map_err(|e| if e.kind() == io::ErrorKind::NotFound { Missing } else { Invalid })?;
    let m = file.metadata().map_err(|_| Store)?;
    if !m.is_file() || !owned(&m, 0o600) || m.nlink() != 1 || m.len() > LIMIT {
        return Err(Invalid);
    }
    let mut bytes = Zeroizing::new(vec![0; m.len() as usize]);
    let mut file = file;
    file.read_exact(&mut bytes).map_err(|_| Stale)?;
    if file.metadata().map_err(|_| Store)?.len() != m.len() {
        return Err(Stale);
    }
    Ok(bytes)
}

// Claude Code opens a new folder with a theme chooser and its security
// notes, and an agent would wait at either for somebody to answer. Mark both
// as done, with the theme the chooser starts on. Trust in a working folder is
// never marked here: Armada puts that question to the person.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RunProfile<'a> {
    #[serde(flatten)]
    account: &'a serde_json::Value,
    has_completed_onboarding: bool,
    theme: &'static str,
}

impl<'a> RunProfile<'a> {
    fn of(saved: &'a Record) -> Result<Self> {
        Ok(Self { account: saved.metadata.as_ref().ok_or(Invalid)?, has_completed_onboarding: true, theme: "auto" })
    }

    // No program has run in a staged folder yet, so the profile there is as
    // it was written. An earlier build wrote the account alone.
    fn staged(dir: &File, name: &str, saved: &Record) -> Result<()> {
        let mut actual: serde_json::Value = serde_json::from_slice(&read(dir, name)?).map_err(|_| Invalid)?;
        let marks = actual.as_object_mut().map(|fields| (fields.remove("hasCompletedOnboarding"), fields.remove("theme")));
        let marked = match marks {
            Some((Some(done), Some(theme))) => done == true && theme == "auto",
            Some((None, None)) => true,
            _ => false,
        };
        let matches = marked && Some(&actual) == saved.metadata.as_ref();
        super::native::wipe(&mut actual);
        matches.then_some(()).ok_or(Stale)
    }
}

fn snapshot(root: &File, p: Provider) -> Result<Record> {
    let pair = || -> Result<_> {
        let slot = unified(root, p)?;
        let (auth, metadata) = names(p, slot);
        let dir = files(root, p, false)?;
        let auth = read(&dir, auth)?;
        // (Without its text, as a power cut can leave a file that was being written.)
        if auth.iter().all(|&byte| byte == 0) {
            return Err(Missing);
        }
        // (The profile is where Claude Code keeps the account's name.)
        let metadata = metadata.map(|name| read(&dir, name).map_err(|e| if e == Missing { Unnamed } else { e })).transpose()?;
        Ok((slot, auth, metadata))
    };
    // The slot and the bytes are read twice and must match. A change
    // between the reads that alters either invalidates the pair. One that
    // puts back the same bytes, or the same marker, does not.
    let first = pair()?;
    if first != pair()? {
        return Err(Stale);
    }
    let parse = |bytes: &Zeroizing<Vec<u8>>| serde_json::from_slice(bytes).map_err(|_| Invalid);
    Record::files(p, parse(&first.1)?, first.2.as_ref().map(parse).transpose()?, first.0)
}

// The sign-in in a run's folder, or none once its client is signed out or the file is empty.
// Claude Code empties both tokens when its provider refuses to renew them, and a log-out in
// Claude Code or Codex removes the file.
fn signed_in(root: &File, p: Provider) -> Result<Option<Record>> {
    match snapshot(root, p) {
        Err(Missing) => Ok(None),
        found => found.map(|next| (!next.signed_out()).then_some(next)),
    }
}

// Written after the sealed record. If the pool stops between writes,
// only the corresponding complete operation may advance this receipt.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    operation: String,
    revision: u64,
}

/// Puts the saved sign-in into a run's folder that has none, or an older one because the
/// person signed in to the account again since. The client's settings and conversations
/// there stay. The caller holds the program, and no program uses the folder. The receipt
/// comes last, so a crash before it leaves all of this to do again.
fn refill(path: &Path, p: Provider, saved: &Record, operation: &str) -> Result<()> {
    if !present(path)? {
        return Ok(());
    }
    let root = directory(path, false)?;
    let receipt: Receipt = serde_json::from_slice(&read(&root, ".revision")?).map_err(|_| Invalid)?;
    if !saved.signed_in_after(receipt.revision) && signed_in(&root, p)?.is_some() {
        return Ok(());
    }
    let dir = files(&root, p, false)?;
    let (auth, profile) = names(p, saved.unified);
    put(&dir, p, auth, &saved.auth, &saved.auth)?;
    if let Some(name) = profile {
        put(&dir, p, name, saved.metadata.as_ref().ok_or(Invalid)?, &RunProfile::of(saved)?)?;
    }
    if p == Provider::Antigravity {
        // (The marker moves once the file it selects is there. The other slot can only hold
        // an older sign-in.)
        if unified(&root, p)? != saved.unified {
            if saved.unified { write_marker(&root)? } else { remove_marker(&directory(&at(&root).join(".gemini"), false)?)? }
        }
        remove_if_present(&at(&dir).join(names(p, !saved.unified).0))?;
        dir.sync_all().map_err(|_| Store)?;
    }
    if !snapshot(&root, p)?.same_files(saved) {
        return Err(Stale);
    }
    write(&root, ".revision", &Receipt { operation: operation.into(), revision: saved.revision })
}

// Claude Code keeps more than the sign-in in both of its files, so `new` goes in beside it. Its
// list of accounts has to agree with the saved profile, which can be without one. Where there
// is nothing to keep, or nothing that can be read as JSON, `whole` is the file.
fn put(dir: &File, p: Provider, name: &str, new: &serde_json::Value, whole: &impl Serialize) -> Result<()> {
    let kept = match read(dir, name) {
        Ok(kept) if p == Provider::Claude => serde_json::from_slice(&kept).ok(),
        Err(why) if p == Provider::Claude && why != Missing => return Err(why),
        _ => None,
    };
    let Some(serde_json::Value::Object(mut fields)) = kept else { return write(dir, name, whole) };
    fields.remove("knownAccounts");
    fields.extend(new.as_object().ok_or(Invalid)?.clone());
    let mut file = serde_json::Value::Object(fields);
    let written = write(dir, name, &file);
    super::native::wipe(&mut file);
    written
}

// A sign-in file without its account's sign-in. Only Claude Code keeps more in there, and the
// others' files end up empty. None if the account's sign-in isn't in the file.
fn without_account(dir: &File, p: Provider, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let bytes = match read(dir, name) {
        Err(Missing) => return Ok(None),
        bytes => bytes?,
    };
    if p != Provider::Claude {
        return Ok(Some(Zeroizing::new(Vec::new())));
    }
    let mut file: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| Invalid)?;
    let fields = file.as_object_mut().ok_or(Invalid)?;
    let account = fields.remove("claudeAiOauth");
    let rest = if fields.is_empty() { Ok(Vec::new()) } else { serde_json::to_vec(fields) };
    super::native::wipe(&mut file);
    let rest = Zeroizing::new(rest.map_err(|_| Invalid)?);
    Ok(account.map(|mut account| {
        super::native::wipe(&mut account);
        rest
    }))
}

fn unmark(program: &File) -> Result<()> {
    fs::remove_file(at(program).join(".writer")).and_then(|()| program.sync_all()).map_err(|_| Store)
}

// The person's next sign-in goes over the folder's own files. So what a run left there and the
// pool could not save has a copy beside each file, with this added to its name. The copies go
// once a later run ends with the account's sign-in saved, or a change of account clears the
// folder. Until then only what another run could not save takes their place.
const UNSAVED: &str = ".unsaved";

// The files with the sign-in, in either of agy's slots, and the one that says whose it is.
fn sign_in_files(p: Provider) -> impl Iterator<Item = &'static str> {
    let ((auth, profile), (other, _)) = (names(p, false), names(p, true));
    [Some(auth), (other != auth).then_some(other), profile].into_iter().flatten()
}

fn forget_unsaved(root: &File, p: Provider) {
    let Ok(dir) = files(root, p, false) else { return };
    for name in sign_in_files(p) {
        // (One that can't be removed now goes with the next run.)
        let _ = fs::remove_file(at(&dir).join(format!("{name}{UNSAVED}")));
    }
}

// Copied as it is, also where its form or its mode is why it could not be saved. A link is not
// followed. What it leads to stays where it is.
fn keep_unsaved(dir: &File, name: &str) -> Result<()> {
    let mut file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(at(dir).join(name)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ELOOP) => return Ok(()),
        Err(_) => return Err(Store),
    };
    if !file.metadata().map_err(|_| Store)?.is_file() {
        return Ok(());
    }
    let path = at(dir).join(format!("{name}{UNSAVED}"));
    let mut copy = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path).map_err(|_| Store)?;
    io::copy(&mut file, &mut copy).and_then(|_| copy.sync_all()).map_err(|_| Store)
}

// Ends a run that can't be saved. While its marker stands nobody can sign in, change the
// account or leave Account Pool. The folder and the saved sign-in stay as they are, so the next
// start refuses them again until the person has signed in to this account. Neither goes to the
// provider before that: an older one could make it end the newer one too.
fn give_up(program: &File, run: &Run, why: &Failure) -> Result<()> {
    // (No later write goes into a folder that can't be opened.)
    if let Ok(dir) = directory(&at(program).join(run.name()), false).and_then(|root| files(&root, run.provider, false)) {
        sign_in_files(run.provider).try_for_each(|name| keep_unsaved(&dir, name))?;
        dir.sync_all().map_err(|_| Store)?;
    }
    unmark(program)?;
    tracing::warn!(
        "pool: gave up {}’s run {} of account {} (generation {}), whose sign-in can’t be saved ({why:?}). What it left of one is in that account’s folder, with {UNSAVED} added to the name.",
        run.provider.client(),
        run.operation,
        run.id,
        run.generation
    );
    Ok(())
}

// Armada asks for this once it has seen that no process of the run is left, which the pool
// can't see. A client can have gone on writing after the save that was refused. So what can be
// saved by now is saved, and only a run that is refused again is given up. True if it was.
fn abandon(pool: &Shared, run: Run) -> Result<bool> {
    let program = program(run.provider)?;
    // (The run's own connection holds this lock until it is closed.)
    program.try_lock().map_err(|_| Busy)?;
    if !present(&at(&program).join(".writer"))? {
        return Ok(false);
    }
    let owner: String = serde_json::from_slice(&read(&program, ".writer")?).map_err(|_| Invalid)?;
    if owner != run.name() {
        return Err(Stale);
    }
    let root = match directory(&at(&program).join(run.name()), false) {
        Ok(root) => root,
        Err(why) => return give_up(&program, &run, &why).map(|()| true),
    };
    let writer = Writer { run, program, root, check: false, recovering: false };
    match writer.finish(pool) {
        Err(why) if !why.passing() => give_up(&writer.program, &writer.run, &why).map(|()| true),
        saved => saved.map(|()| false),
    }
}

pub(crate) struct Writer {
    run: Run,
    program: File,
    root: File,
    check: bool,
    recovering: bool,
}

// A check borrows a sealed record, never the run's settings or history.
// Keep the original bytes in the private staging folder until the
// receipt and the renewed sign-in agree. Only a conflict publishes a copy.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Before {
    revision: u64,
    receipt: [u8; 32],
    auth: [u8; 32],
    profile: Option<[u8; 32]>,
    // The run's Antigravity slot when the check began. Older builds wrote
    // none: the legacy slot.
    #[serde(default, skip_serializing_if = "is_false")]
    unified: bool,
    // The file in agy's other slot when the check began. Older builds
    // pinned none.
    #[serde(default, skip_serializing_if = "Pin::unpinned")]
    other: Pin,
}

// A file as it was found: its hash, or no file there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Pin {
    #[default]
    Unpinned,
    Absent,
    Present([u8; 32]),
}

impl Pin {
    fn unpinned(&self) -> bool {
        *self == Self::Unpinned
    }

    fn of(dir: &File, name: &str) -> Result<Self> {
        Ok(match hash(dir, name)? {
            Some(hash) => Self::Present(hash),
            None => Self::Absent,
        })
    }

    // Whether `now` is the file pinned. Nothing pinned is no file.
    fn holds(self, now: Seen) -> bool {
        match self {
            Self::Present(hash) => now == Seen::Is(hash),
            Self::Absent | Self::Unpinned => now == Seen::Absent,
        }
    }
}

// A file as a final save finds it. One it can't read (a link, another
// owner, open to others) counts as changed, as any other edit does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seen {
    Absent,
    Is([u8; 32]),
    Unreadable,
}

fn seen(dir: &File, name: &str) -> Result<Seen> {
    if !present(&at(dir).join(name))? {
        return Ok(Seen::Absent);
    }
    Ok(fingerprint(dir, name).map_or(Seen::Unreadable, Seen::Is))
}

// Run between the marker's move and the old file's removal in a run
// folder under the path given, to change a file there as another writer
// could.
#[cfg(test)]
pub(crate) type Meanwhile = (PathBuf, Box<dyn FnOnce() + Send>);
#[cfg(test)]
pub(crate) static MARKER_MOVED: std::sync::Mutex<Option<Meanwhile>> = std::sync::Mutex::new(None);

fn fingerprint(dir: &File, name: &str) -> Result<[u8; 32]> {
    Ok(Sha256::digest(&*read(dir, name)?).into())
}

// A file's hash, or none where there is no file.
fn hash(dir: &File, name: &str) -> Result<Option<[u8; 32]>> {
    if present(&at(dir).join(name))? { fingerprint(dir, name).map(Some) } else { Ok(None) }
}

impl Before {
    fn capture(program: &File, stage: &File, run: &Run, saved: &Record) -> Result<Option<Self>> {
        let path = at(program).join(run.name());
        if !present(&path)? {
            return Ok(None);
        }
        let root = directory(&path, false)?;
        let dir = files(&root, run.provider, false)?;
        let slot = unified(&root, run.provider)?;
        let (auth, profile) = names(run.provider, slot);
        // (agy can leave its other slot's file behind. The final save never
        // takes one it didn't find.)
        let other = if run.provider == Provider::Antigravity { Pin::of(&dir, names(run.provider, !slot).0)? } else { Pin::Unpinned };
        let before = Self {
            revision: saved.revision,
            receipt: fingerprint(&root, ".revision")?,
            auth: fingerprint(&dir, auth)?,
            profile: profile.map(|key| fingerprint(&dir, key)).transpose()?,
            unified: slot,
            other,
        };
        let receipt: Receipt = serde_json::from_slice(&read(&root, ".revision")?).map_err(|_| Invalid)?;
        let current = snapshot(&root, run.provider)?;
        // (The marker read again by the snapshot: a slot that changed
        // between the two reads holds.)
        if receipt.revision != saved.revision || !current.same_files(saved) || slot != saved.unified {
            return Err(Stale);
        }
        let keep = |dir: &File, name: &str, hash| {
            let bytes = read(dir, name)?;
            if <[u8; 32]>::from(Sha256::digest(&*bytes)) != hash {
                return Err(Stale);
            }
            write_private(&at(stage).join(format!(".original-{name}")), &bytes).map_err(|_| Store)
        };
        keep(&root, ".revision", before.receipt)?;
        keep(&dir, auth, before.auth)?;
        if let (Some(key), Some(hash)) = (profile, before.profile) {
            keep(&dir, key, hash)?;
        }
        if let Pin::Present(hash) = before.other {
            keep(&dir, names(run.provider, !slot).0, hash)?;
        }
        Ok(Some(before))
    }
}

impl Writer {
    // `unified` is the slot the copy's file is in, which names it.
    fn repair(&self, dir: &File, name: &str, expected: [u8; 32], kind: &'static str, unified: bool) -> Result<()> {
        self.copy_beside(dir, name, &format!(".original-{name}"), expected, kind, unified)
    }

    // A copy of the renewal a slot's move writes at `name`. Put in place,
    // the next final save goes on from there.
    fn renewal(&self, dir: &File, name: &str, renewed: &[u8], unified: bool) -> Result<()> {
        let source = format!(".renewal-{name}");
        if !present(&at(dir).join(format!("{name}.before-check")))? && !present(&at(&self.root).join(&source))? {
            write_private(&at(&self.root).join(&source), renewed).map_err(|_| Store)?;
        }
        self.copy_beside(dir, name, &source, Sha256::digest(renewed).into(), "auth", unified)
    }

    // Once the marker has moved: the new file as written, the old one as
    // it was or gone.
    fn moved(&self, dir: &File, (old, new): (&str, &str), original: [u8; 32], renewed: &[u8], unified: bool) -> Result<()> {
        if seen(dir, new)? != Seen::Is(Sha256::digest(renewed).into()) {
            return self.renewal(dir, new, renewed, unified);
        }
        let now = seen(dir, old)?;
        if now != Seen::Absent && now != Seen::Is(original) {
            return self.repair(dir, old, original, "auth", !unified);
        }
        Ok(())
    }

    fn copy_beside(&self, dir: &File, name: &str, source: &str, expected: [u8; 32], kind: &'static str, unified: bool) -> Result<()> {
        let copy = format!("{name}.before-check");
        let destination = at(dir).join(&copy);
        // The owner can put the repair back and edit the file again
        // before the next retry. Keep the original in the private folder
        // until the entire save finishes. An older writer may already
        // have moved its only copy into place.
        if !present(&destination)? {
            let bytes = read(&self.root, source)?;
            if <[u8; 32]>::from(Sha256::digest(&*bytes)) != expected {
                return Err(Stale);
            }
            match crate::store::write_private_new(&destination, &bytes) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(Store),
            }
        }
        if fingerprint(dir, &copy)? != expected {
            return Err(Stale);
        }
        dir.sync_all().and_then(|()| self.root.sync_all()).map_err(|_| Store)?;
        Err(Failure::Repair(if kind == "auth" && unified { "auth_unified" } else { kind }))
    }

    fn reconcile(&self, pool: &Shared) -> Result<()> {
        let before: Option<Before> = serde_json::from_slice(&read(&self.root, ".before")?).map_err(|_| Invalid)?;
        let path = at(&self.program).join(self.run.name());
        let Some(before) = before else {
            return if present(&path)? { Err(Stale) } else { Ok(()) };
        };
        let saved = self.run.account().read(pool)?;
        let p = self.run.provider;
        let root = directory(&path, false)?;
        let dir = files(&root, p, false)?;
        let (auth, profile) = names(p, before.unified);
        let next = read(&self.root, ".revision")?;
        let renewed = Zeroizing::new(serde_json::to_vec(&saved.auth).map_err(|_| Invalid)?);
        if let Some(name) = profile {
            let hash = before.profile.ok_or(Invalid)?;
            if fingerprint(&dir, name) != Ok(hash) {
                return self.repair(&dir, name, hash, "profile", before.unified);
            }
        }
        let receipt = match read(&root, ".revision") {
            Ok(bytes) if bytes == next || <[u8; 32]>::from(Sha256::digest(&*bytes)) == before.receipt => bytes,
            _ => return self.repair(&root, ".revision", before.receipt, "revision", before.unified),
        };
        // (The check can move an Antigravity sign-in to agy's other slot,
        // saved with it. The run's folder follows: the new slot's file,
        // then the marker, then the old slot's file goes. Each step goes on
        // only from what the one before it left, whatever stopped between
        // them. An invalid marker holds.)
        let slot = unified(&root, p)?;
        let renewal: [u8; 32] = Sha256::digest(&*renewed).into();
        let current = seen(&dir, auth)?;
        let moving = saved.unified != before.unified;
        let new = names(p, saved.unified).0;
        let fresh = if moving { seen(&dir, new)? } else { Seen::Absent };
        if !moving {
            // agy in the folder moved its own sign-in, or a file came where
            // there was none: none of it is the check's to change.
            if slot != before.unified {
                return Err(Stale);
            }
            if p == Provider::Antigravity && !before.other.unpinned() {
                let other = names(p, !before.unified).0;
                if !before.other.holds(seen(&dir, other)?) {
                    let Pin::Present(original) = before.other else { return Err(Stale) };
                    return self.repair(&dir, other, original, "auth", !before.unified);
                }
            }
            if current != Seen::Is(before.auth) && current != Seen::Is(renewal) {
                return self.repair(&dir, auth, before.auth, "auth", before.unified);
            }
        } else if slot == before.unified {
            // Before the marker moves: the old file as it was, the new one
            // as pinned or as written.
            if current != Seen::Is(before.auth) {
                return self.repair(&dir, auth, before.auth, "auth", before.unified);
            }
            if fresh != Seen::Is(renewal) && !before.other.holds(fresh) {
                if let Pin::Present(original) = before.other {
                    return self.repair(&dir, new, original, "auth", saved.unified);
                }
                return self.renewal(&dir, new, &renewed, saved.unified);
            }
        } else {
            // After: the new file as written, the old one as it was or gone.
            self.moved(&dir, (auth, new), before.auth, &renewed, saved.unified)?;
        }
        // Never replace a run's Claude profile with the reduced profile
        // in the vault. If the account itself changed, keep both copies.
        if profile.is_some() && snapshot(&root, self.run.provider)?.metadata != saved.metadata {
            return Err(Stale);
        }
        if before.revision != saved.revision {
            let updated: Receipt = serde_json::from_slice(&next).map_err(|_| Invalid)?;
            if updated.revision != saved.revision || !valid_id(&updated.operation) {
                return Err(Stale);
            }
            if moving {
                if slot == before.unified {
                    if fresh != Seen::Is(renewal) {
                        write(&dir, new, &saved.auth)?;
                    }
                    // (On disk before the marker sends agy to it, also where
                    // an earlier save wrote it and stopped before its sync.)
                    dir.sync_all().map_err(|_| Store)?;
                    if saved.unified {
                        write_marker(&root)?;
                    } else {
                        remove_marker(&directory(&at(&root).join(".gemini"), false)?)?;
                    }
                }
                // (The marker's move on disk before the old file goes, also
                // where an earlier save moved it and stopped before its sync.)
                directory(&at(&root).join(".gemini"), false)?.sync_all().map_err(|_| Store)?;
                #[cfg(test)]
                {
                    let mut hook = MARKER_MOVED.lock().unwrap();
                    if hook.as_ref().is_some_and(|(under, _)| fs::read_link(at(&root)).is_ok_and(|p| p.starts_with(under))) {
                        let (_, meanwhile) = hook.take().unwrap();
                        drop(hook);
                        meanwhile();
                    }
                }
                // (The marker and both files again just before the old
                // file goes. A marker that no longer selects the new file,
                // or can't be read, holds with nothing touched; a file
                // changed during the syncs stays, as after a stop there.)
                if unified(&root, p)? != saved.unified {
                    return Err(Stale);
                }
                self.moved(&dir, (auth, new), before.auth, &renewed, saved.unified)?;
                remove_if_present(&at(&dir).join(auth))?;
                dir.sync_all().map_err(|_| Store)?;
            } else if current != Seen::Is(renewal) {
                write(&dir, auth, &saved.auth)?;
            } else {
                dir.sync_all().map_err(|_| Store)?;
            }
            if receipt != next {
                write(&root, ".revision", &updated)?;
            } else {
                root.sync_all().map_err(|_| Store)?;
            }
        }
        Ok(())
    }
}

fn program(provider: Provider) -> Result<File> {
    open_program(provider, true)
}

fn open_program(provider: Provider, create: bool) -> Result<File> {
    let config = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(olo_xdg::config_dir()).map_err(|_| Invalid)?;
    let m = config.metadata().map_err(|_| Store)?;
    // SAFETY: geteuid has no preconditions.
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o022 != 0 {
        return Err(Invalid);
    }
    let base = directory(&at(&config).join("managed"), create)?;
    directory(&at(&base).join(provider.key()), create)
}

impl Writer {
    #[cfg(test)]
    pub fn open(pool: &Shared, run: Run) -> Result<Self> {
        Self::start(pool, run, false, false)
    }

    fn start(pool: &Shared, mut run: Run, mut check: bool, redirect: bool) -> Result<Self> {
        if !valid_id(&run.id) || !valid_id(&run.operation) {
            return Err(Invalid);
        }
        let program = program(run.provider)?;
        program.try_lock().map_err(|_| Busy)?;
        let pending = at(&program).join(".writer");
        let resume = present(&pending)?;
        if resume {
            let owner: String = serde_json::from_slice(&read(&program, ".writer")?).map_err(|_| Invalid)?;
            if owner != run.folder(check) {
                let (generation, id) = owner.strip_prefix(".check-").and_then(|s| s.split_once('-')).ok_or(Stale)?;
                if !redirect || !valid_id(id) || generation != run.generation.to_string() {
                    return Err(Stale);
                }
                run.id = id.to_owned();
                check = true;
            }
        }
        let saved = run.saved(pool, check)?;
        let name = run.folder(check);
        let path = at(&program).join(&name);
        if !check {
            let selected = super::LOCAL.get().ok_or(Stale)?.entries.lock().unwrap()[&run.provider].program.as_ref().map_err(|_| Stale)?.selection.clone();
            // (A folder that was deleted, or put back from a backup, has another inode. What is
            // in it decides, as it does before the first change of account.)
            if selected.is_some_and(|active| !active.ready() || active.change.to.id != run.id) {
                return Err(Stale);
            }
        }
        if check && !resume {
            // A crash before the lease or after its release can leave
            // a scratch home. No process may use it without the marker.
            for scratch in [&path, &at(&program).join(".check-new")] {
                if present(scratch)? {
                    directory(scratch, false)?;
                    fs::remove_dir_all(scratch).map_err(|_| Store)?;
                }
            }
        }
        if !resume {
            refill(&at(&program).join(run.name()), run.provider, &saved, &run.operation)?;
        }
        if !present(&path)? {
            if resume {
                return Err(Invalid);
            }
            let stage = at(&program).join(if check { ".check-new".into() } else { format!(".new-{}", run.operation) });
            fs::DirBuilder::new().mode(0o700).create(&stage).map_err(|_| Store)?;
            let root = directory(&stage, false)?;
            if check {
                write(&root, ".before", &Before::capture(&program, &root, &run, &saved)?)?;
                directory(&at(&root).join("tmp"), true)?;
            }
            let dir = files(&root, run.provider, true)?;
            let (auth, metadata) = names(run.provider, saved.unified);
            write(&dir, auth, &saved.auth)?;
            if let Some(name) = metadata {
                write(&dir, name, &RunProfile::of(&saved)?)?;
            }
            if saved.unified {
                write_marker(&root)?;
            }
            write(&root, ".revision", &Receipt { operation: run.operation.clone(), revision: saved.revision })?;
            fs::rename(stage, &path).and_then(|()| program.sync_all()).map_err(|_| Store)?;
        }
        drop(saved);
        let root = directory(&path, false)?;
        if !resume {
            write(&program, ".writer", &name)?;
        }
        let writer = Self { run, program, root, check, recovering: check && resume };
        // Recovery waits for any surviving process before its final save.
        if !writer.recovering
            && let Err(why) = writer.sync(pool)
        {
            // (No program has started there yet. Once the files have been compared and refused,
            // nothing is left to finish, and the person can sign in to the account again.)
            if !check && !resume && !why.passing() {
                give_up(&writer.program, &writer.run, &why)?;
            }
            return Err(why);
        }
        Ok(writer)
    }

    pub fn finish(&self, pool: &Shared) -> Result<()> {
        finish(|| self.sync(pool))?;
        if self.check {
            self.reconcile(pool)?;
        } else if matches!(signed_in(&self.root, self.run.provider), Ok(Some(_))) {
            forget_unsaved(&self.root, self.run.provider);
        }
        unmark(&self.program)?;
        if self.check {
            fs::remove_dir_all(at(&self.program).join(self.run.folder(true))).and_then(|()| self.program.sync_all()).map_err(|_| Store)?;
        }
        Ok(())
    }

    pub fn path(&self) -> PathBuf {
        olo_xdg::config_dir().join("managed").join(self.run.provider.key()).join(self.run.folder(self.check))
    }

    pub fn sync(&self, pool: &Shared) -> Result<()> {
        let run = &self.run;
        let root = directory(&at(&self.program).join(run.folder(self.check)), false)?;
        let same = |file: &File| file.metadata().map(|m| (m.dev(), m.ino())).map_err(|_| Store);
        if same(&root)? != same(&self.root)? || same(&directory(&self.path(), false)?)? != same(&root)? {
            return Err(Stale);
        }
        let receipt: Receipt = serde_json::from_slice(&read(&root, ".revision")?).map_err(|_| Invalid)?;
        if !valid_id(&receipt.operation) {
            return Err(Invalid);
        }
        let operation = format!("{}-{}-{}", run.id, receipt.operation, receipt.revision);
        let account = run.account();
        let saved = run.saved(pool, self.check)?;
        // (Signed out, the run has nothing to save and can end. The saved sign-in stays for
        // the person to replace, and `refill` puts it back for the next program.)
        let Some(next) = signed_in(&root, run.provider)? else { return Ok(()) };
        let unchanged = saved.same_files(&next);
        let revision = if saved.revision == receipt.revision {
            if unchanged {
                return Ok(());
            }
            account.commit(pool, &operation, Save::Renew(&saved), next)?
        } else if saved.saved_by(&operation) && receipt.revision.checked_add(1) == Some(saved.revision) && unchanged {
            File::open(olo_xdg::config_dir()).and_then(|dir| dir.sync_all()).map_err(|_| Store)?;
            saved.revision
        } else {
            return Err(Stale);
        };
        write(&root, ".revision", &Receipt { operation: run.operation.clone(), revision })
    }
}

// A conflict gets one complete reread after the writers have left.
// Contention on the store lock is a separate, retryable outcome.
pub(super) fn finish(mut sync: impl FnMut() -> Result<()>) -> Result<()> {
    let mut result = sync();
    if result.as_ref().is_err_and(|e| *e == Stale || e.unusable()) {
        result = sync();
    }
    if result == Err(Temporary) {
        result = sync();
    }
    result
}

// Each generation has its own directory. Only the sealed program row
// publishes one. No symlink or second pointer needs a coordinated rename.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Building,
    Staged,
    Reverted,
    Published,
    Retiring,
    Ready,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Publication {
    pub(super) change: Switch,
    phase: Phase,
    source: (u64, u64),
    root: (u64, u64),
    settings: [Option<[u8; 32]>; 2],
    // The outgoing Antigravity folder as `verify` found it, which is all
    // that `retire` removes. It goes when the switch is done. An older
    // build can't read a switch in between, and holds Antigravity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outgoing: Option<Outgoing>,
}

// agy's slot then (its marker), the selected file and the other slot's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Outgoing {
    unified: bool,
    auth: [u8; 32],
    other: Option<[u8; 32]>,
}

// An Antigravity folder's marker and files.
fn pin(root: &File, p: Provider) -> Result<Outgoing> {
    let unified = unified(root, p)?;
    let dir = files(root, p, false)?;
    Ok(Outgoing { unified, auth: hash(&dir, names(p, unified).0)?.ok_or(Stale)?, other: hash(&dir, names(p, !unified).0)? })
}

impl Publication {
    pub(super) fn published(&self) -> bool {
        matches!(self.phase, Phase::Published | Phase::Retiring | Phase::Ready)
    }

    pub(super) fn ready(&self) -> bool {
        self.phase == Phase::Ready
    }

    pub(super) fn valid(&self, provider: Provider, generation: u64, accounts: &super::native::Accounts) -> bool {
        let change = &self.change;
        let Ok(next) = change.next() else { return false };
        let (expected, id) = if self.published() { (next, &change.to.id) } else { (change.generation, &change.from.id) };
        change.provider == provider && generation == expected && accounts.active == *id
    }
}

fn node(dir: &File) -> Result<(u64, u64)> {
    let m = dir.metadata().map_err(|_| Store)?;
    Ok((m.dev(), m.ino()))
}

fn check_copy(root: &File, provider: Provider, saved: &Record, operation: Option<&str>) -> Result<()> {
    let receipt: Receipt = serde_json::from_slice(&read(root, ".revision")?).map_err(|_| Invalid)?;
    if receipt.revision != saved.revision || !valid_id(&receipt.operation) || operation.is_some_and(|op| op != receipt.operation) {
        return Err(Stale);
    }
    // Claude Code can keep more beside its sign-in, such as the person's sign-ins to MCP
    // servers. Those stay in the folder that they are in, so a staged one has none.
    if provider == Provider::Claude && operation.is_some() {
        let mut actual: serde_json::Value = serde_json::from_slice(&read(root, ".credentials.json")?).map_err(|_| Invalid)?;
        let matches = actual == saved.auth;
        super::native::wipe(&mut actual);
        if !matches {
            return Err(Stale);
        }
        RunProfile::staged(root, ".claude.json", saved)?;
    }
    let observed = snapshot(root, provider)?;
    if !observed.same_files(saved) {
        return Err(Stale);
    }
    Ok(())
}

fn settings_file(provider: Provider) -> &'static str {
    if provider == Provider::Codex { "config.toml" } else { "settings.json" }
}

// The daemon checks launch flags and settings before sending P. Pin
// those settings across the pointer write. Never import another home.
// `unified` is the incoming sign-in's slot, whose marker may be there.
fn staged_settings(root: &File, provider: Provider, unified: bool) -> Result<[Option<[u8; 32]>; 2]> {
    let dir = files(root, provider, false)?;
    let config = settings_file(provider);
    let (auth, profile) = names(provider, unified);
    let only = |dir: &File, allowed: &[&str]| {
        for entry in fs::read_dir(at(dir)).map_err(|_| Store)? {
            let name = entry.map_err(|_| Store)?.file_name();
            if !allowed.iter().any(|&key| key == name) {
                return Err(Invalid);
            }
        }
        Ok(())
    };
    let mut allowed = vec![config, ".armada-status", auth];
    if let Some(name) = profile {
        allowed.push(name);
    }
    if provider == Provider::Antigravity {
        only(root, &[".gemini", ".revision"])?;
        let gemini = directory(&at(root).join(".gemini"), false)?;
        only(&gemini, if unified { &["antigravity-cli", MARKER][..] } else { &["antigravity-cli"][..] })?;
        gemini.sync_all().map_err(|_| Store)?;
    } else {
        allowed.push(".revision");
    }
    only(&dir, &allowed)?;
    let digest = |name| if present(&at(&dir).join(name))? { fingerprint(&dir, name).map(Some) } else { Ok(None) };
    let hashes = [digest(config)?, digest(".armada-status")?];
    dir.sync_all().and_then(|()| root.sync_all()).map_err(|_| Store)?;
    Ok(hashes)
}

pub(crate) struct Installation {
    program: File,
    change: Switch,
}

impl Installation {
    pub(crate) fn open(change: Switch) -> Result<Self> {
        change.next()?;
        let program = open_program(change.provider, false)?;
        program.try_lock().map_err(|_| Busy)?;
        if present(&at(&program).join(".writer"))? {
            return Err(Busy);
        }
        login::forget(&program)?;
        Ok(Self { program, change })
    }

    fn path(&self, incoming: bool) -> Result<PathBuf> {
        let c = &self.change;
        let (generation, id) = if incoming { (c.next()?, &c.to.id) } else { (c.generation, &c.from.id) };
        Ok(at(&self.program).join(format!("{generation}-{id}")))
    }

    // The final writer must have verified the outgoing directory, even
    // on a host where the person changes accounts before the first run.
    fn original(&self, saved: &Record) -> Result<(u64, u64)> {
        node(&self.outgoing(saved)?)
    }

    fn outgoing(&self, saved: &Record) -> Result<File> {
        let dir = directory(&self.path(false)?, false)?;
        check_copy(&dir, self.change.provider, saved, None)?;
        Ok(dir)
    }

    fn root(&self, selection: &Publication) -> Result<File> {
        let dir = directory(&self.path(true)?, false)?;
        if node(&dir)? != selection.root || node(&open_program(self.change.provider, false)?)? != node(&self.program)? {
            return Err(Stale);
        }
        Ok(dir)
    }

    // Pin an empty directory before writing any files. Only this exact
    // intent may finish building it after an interruption.
    pub(crate) fn prepare(&self, pool: &Shared) -> Result<bool> {
        let c = &self.change;
        let phase = c.step(pool, |slot, old, _| {
            if let Some(previous) = slot.as_ref().filter(|s| s.change == *c) {
                return Ok(previous.phase);
            }
            refill(&self.path(false)?, c.provider, old, &c.operation)?;
            let source = self.original(old)?;
            let dir = directory(&self.path(true)?, true)?;
            if fs::read_dir(at(&dir)).map_err(|_| Store)?.next().is_some() {
                return Err(Stale);
            }
            self.program.sync_all().map_err(|_| Store)?;
            directory(&olo_xdg::config_dir().join("managed"), false)?.sync_all().map_err(|_| Store)?;
            *slot = Some(Publication { change: c.clone(), phase: Phase::Building, source, root: node(&dir)?, settings: [None; 2], outgoing: None });
            Ok(Phase::Building)
        })?;
        if matches!(phase, Phase::Published | Phase::Retiring | Phase::Ready) {
            self.complete(pool)?;
            return Ok(false);
        }
        c.step(pool, |slot, old, incoming| {
            let state = slot.as_mut().filter(|s| s.change == *c && !s.published()).ok_or(Stale)?;
            let root = self.root(state)?;
            if self.original(old)? != state.source {
                return Err(Stale);
            }
            let dir = files(&root, c.provider, state.phase == Phase::Building)?;
            let settings = staged_settings(&root, c.provider, incoming.unified)?;
            if state.phase != Phase::Building {
                check_copy(&root, c.provider, incoming, Some(&c.operation))?;
                if state.phase == Phase::Reverted {
                    if state.settings != settings {
                        return Err(Stale);
                    }
                    // The caller must check the repaired files again.
                    state.phase = Phase::Staged;
                    return Ok(true);
                }
            }
            // Rebuild only the unpublished files in this pinned directory.
            // A different sign-in, link or unknown file needs repair.
            let (auth, metadata) = names(c.provider, incoming.unified);
            let stage = |dir: &File, name, value: &serde_json::Value| {
                if present(&at(dir).join(name))? && read(dir, name)? != Zeroizing::new(serde_json::to_vec(value).map_err(|_| Invalid)?) {
                    return Err(Stale);
                }
                write(dir, name, value)
            };
            stage(&dir, auth, &incoming.auth)?;
            if let Some(name) = metadata {
                if present(&at(&dir).join(name))? {
                    RunProfile::staged(&dir, name, incoming)?;
                }
                write(&dir, name, &RunProfile::of(incoming)?)?;
            }
            if incoming.unified {
                write_marker(&root)?;
            }
            stage(&root, ".revision", &serde_json::json!({"operation":c.operation,"revision":incoming.revision}))?;
            for (name, hash) in [settings_file(c.provider), ".armada-status"].into_iter().zip(settings) {
                if hash.is_some() {
                    fs::remove_file(at(&dir).join(name)).map_err(|_| Store)?;
                }
            }
            state.phase = Phase::Staged;
            state.settings = [None; 2];
            check_copy(&root, c.provider, incoming, Some(&c.operation))?;
            staged_settings(&root, c.provider, incoming.unified)?;
            Ok(true)
        })
    }

    pub(crate) fn publish(&self, pool: &Shared) -> Result<()> {
        let c = &self.change;
        c.step(pool, |slot, old, incoming| {
            let state = slot.as_mut().filter(|s| s.change == *c && s.phase == Phase::Staged).ok_or(Stale)?;
            if self.original(old)? != state.source {
                return Err(Stale);
            }
            let root = self.root(state)?;
            check_copy(&root, c.provider, incoming, Some(&c.operation))?;
            state.settings = staged_settings(&root, c.provider, incoming.unified)?;
            state.phase = Phase::Published;
            Ok(())
        })
    }

    fn complete(&self, pool: &Shared) -> Result<()> {
        self.verify(pool)?;
        self.retire(pool)?;
        if let Ok(old) = directory(&self.path(false)?, false) {
            forget_unsaved(&old, self.change.provider);
        }
        Ok(())
    }

    pub(crate) fn verify(&self, pool: &Shared) -> Result<()> {
        let c = &self.change;
        // First reopen both the sealed pointer and its directory. Roll
        // back only the pointer while the old files are still intact.
        c.step(pool, |slot, old, incoming| {
            let state = slot.as_mut().filter(|s| s.change == *c && s.published()).ok_or(Stale)?;
            let verify = || {
                let root = self.root(state)?;
                check_copy(&root, c.provider, incoming, Some(&c.operation))?;
                if !state.ready() && staged_settings(&root, c.provider, incoming.unified)? != state.settings {
                    return Err(Stale);
                }
                if state.phase != Phase::Published {
                    return Ok(None);
                }
                let prior = self.outgoing(old)?;
                if node(&prior)? != state.source {
                    return Err(Stale);
                }
                // (What `retire` may remove of agy's: the files as checked here,
                // in the slot checked.)
                let pin = (c.provider == Provider::Antigravity).then(|| pin(&prior, c.provider)).transpose()?;
                if pin.is_some_and(|pin| pin.unified != old.unified) {
                    return Err(Stale);
                }
                Ok(pin)
            };
            let verified = verify();
            if state.phase == Phase::Published {
                state.phase = if verified.is_ok() { Phase::Retiring } else { Phase::Reverted };
                if let Ok(pin) = &verified {
                    state.outgoing = *pin;
                }
            }
            Ok(verified.map(|_| ()))
        })?
    }

    pub(crate) fn retire(&self, pool: &Shared) -> Result<()> {
        let c = &self.change;
        c.step(pool, |slot, old, incoming| {
            let state = slot.as_mut().filter(|s| s.change == *c && s.published()).ok_or(Stale)?;
            if state.ready() {
                return Ok(());
            }
            if state.phase != Phase::Retiring {
                return Err(Stale);
            }
            let root = self.root(state)?;
            check_copy(&root, c.provider, incoming, Some(&c.operation))?;
            if staged_settings(&root, c.provider, incoming.unified)? != state.settings {
                return Err(Stale);
            }
            // Leave settings, the Claude profile, all transcripts and the person's sign-ins to
            // MCP servers in place.
            let prior = directory(&self.path(false)?, false)?;
            if node(&prior)? != state.source {
                return Err(Stale);
            }
            let dir = files(&prior, c.provider, false)?;
            let Some(pin) = state.outgoing.filter(|_| c.provider == Provider::Antigravity) else {
                let name = names(c.provider, old.unified).0;
                // (None if an earlier try took it out and stopped before the record was saved.)
                if let Some(rest) = without_account(&dir, c.provider, name)? {
                    check_copy(&prior, c.provider, old, None)?;
                    if node(&files(&prior, c.provider, false)?)? != node(&dir)? {
                        return Err(Stale);
                    }
                    let file = at(&dir).join(name);
                    let done = if rest.is_empty() { fs::remove_file(file) } else { write_private(&file, &rest) };
                    done.map_err(|_| Store)?;
                }
                dir.sync_all().map_err(|_| Store)?;
                state.phase = Phase::Ready;
                return Ok(());
            };
            // (agy can leave its other slot's file behind when it moves a
            // sign-in. That is a sign-in too, and goes with the account.
            // Only the files `verify` pinned go, whatever stopped a retire
            // before: each one still here must be as pinned. The marker
            // goes last, so it gone with a file left, or one where none
            // was, holds the switch.)
            let (selected, other) = (names(c.provider, pin.unified).0, names(c.provider, !pin.unified).0);
            let (auth, leftover) = (hash(&dir, selected)?, hash(&dir, other)?);
            let marker = unified(&prior, c.provider)?;
            let left = auth.is_some() || leftover.is_some();
            if auth.is_some_and(|hash| hash != pin.auth) || leftover.is_some_and(|hash| Some(hash) != pin.other) || (marker && !pin.unified) || (left && marker != pin.unified) {
                return Err(Stale);
            }
            if auth.is_some() {
                check_copy(&prior, c.provider, old, None)?;
            }
            if node(&files(&prior, c.provider, false)?)? != node(&dir)? {
                return Err(Stale);
            }
            for (name, there) in [(selected, auth), (other, leftover)] {
                if there.is_some() {
                    fs::remove_file(at(&dir).join(name)).map_err(|_| Store)?;
                }
            }
            dir.sync_all().map_err(|_| Store)?;
            if pin.unified {
                remove_marker(&directory(&at(&prior).join(".gemini"), false)?)?;
            }
            state.phase = Phase::Ready;
            state.outgoing = None;
            Ok(())
        })
    }
}

fn switch(pool: &Shared, mut stream: UnixStream, change: Switch) -> io::Result<()> {
    let install = match Installation::open(change) {
        Ok(install) => install,
        Err(error) => return reply(&mut stream, Err(error)),
    };
    let result = match install.prepare(pool) {
        Ok(true) => {
            writeln!(stream, r#"{{"managed":"staged"}}"#)?;
            stream.set_read_timeout(None)?;
            let mut command = [0];
            stream.read_exact(&mut command)?;
            if command != *b"P" {
                return reply(&mut stream, Err(Invalid));
            }
            install.publish(pool).and_then(|()| install.complete(pool))
        }
        Ok(false) => Ok(()),
        Err(error) => Err(error),
    };
    drop(install);
    reply(&mut stream, result)
}

// This request never goes through answer(), which also serves forwarded
// requests. The kernel must name the process listening for this account.
#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Ownership { revision: u32, provider: Provider, step: super::Step, generation: u64, operation: String, target: super::Mode },
    Manage { run: Run },
    Check { run: Run },
    Abandon { run: Run },
    Login { provider: Provider, operation: String },
    NativeRoster { provider: Provider },
    NativeDirectory { revision: u32, provider: Provider },
    NativeAvailability { revision: u32, provider: Provider, generation: u64, account: super::native::Version, enabled: bool },
    NativeSwitch { change: Switch },
}

fn peer(stream: &UnixStream) -> Option<i32> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut size = std::mem::size_of_val(&cred) as libc::socklen_t;
    // SAFETY: cred and its size are writable for the duration of getsockopt.
    let result = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut size) };
    // SAFETY: geteuid has no preconditions.
    (result == 0 && cred.pid > 0 && cred.uid == unsafe { libc::geteuid() }).then_some(cred.pid)
}

fn verified(stream: &UnixStream) -> bool {
    let Some(pid) = peer(stream) else { return false };
    // Use the host's own settings in armadad's default_socket_path order.
    let setting = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let path = setting("OLO_ARMADA_SOCK").or_else(|| {
        let state = setting("OLO_ARMADA_STATE_DIR").or_else(|| Some(setting("HOME")?.join(".local/state/olo-armada")))?;
        Some(state.join("armadad.sock"))
    });
    path.filter(|p| p.is_absolute()).and_then(|p| UnixStream::connect(p).ok()).as_ref().and_then(peer) == Some(pid)
}

fn reply(socket: &mut UnixStream, result: Result<()>) -> io::Result<()> {
    let state = match result {
        Ok(()) => "ok",
        Err(Busy) => "busy",
        Err(Temporary | Store) => "retry",
        Err(e) if e.unusable() => "incomplete",
        Err(_) => "conflict",
    };
    writeln!(socket, "{{\"managed\":\"{state}\"}}")
}

pub(crate) fn serve(pool: &Shared, mut stream: UnixStream, request: Request) -> io::Result<()> {
    if !verified(&stream) { return reply(&mut stream, Err(Invalid)) }
    let provider = match &request {
        Request::Ownership { revision, provider, step, generation, operation, target } => {
            if *revision != super::REVISION || !valid_id(operation) {
                return reply(&mut stream, Err(Invalid));
            }
            let change = super::Change { provider: *provider, generation: *generation, id: operation.clone(), target: *target };
            return match change.step(pool, *step) {
                Ok(view) => writeln!(stream, "{view}"),
                Err(why) => {
                    // The daemon learns only whether to try again. (It asks
                    // for the state often, so that is not worth a line.)
                    if !matches!(step, super::Step::Inspect) {
                        tracing::warn!("pool: {}’s change to {target:?} stopped: {why}", provider.client());
                    }
                    reply(&mut stream, Err(if why == super::BUSY { Busy } else { Stale }))
                }
            };
        }
        Request::NativeSwitch { change } => change.provider,
        Request::Manage { run } | Request::Check { run } | Request::Abandon { run } => run.provider,
        Request::Login { provider, .. } | Request::NativeRoster { provider }
        | Request::NativeDirectory { provider, .. } | Request::NativeAvailability { provider, .. } => *provider,
    };
    if !super::holds().contains(&(provider, super::Hold::Managed)) {
        return reply(&mut stream, Err(Invalid));
    }
    let (run, check) = match request {
        Request::Ownership { .. } => unreachable!(),
        Request::NativeSwitch { change } => return switch(pool, stream, change),
        Request::Manage { run } => (run, false),
        Request::Check { run } => (run, true),
        Request::Abandon { run } => {
            return match abandon(pool, run) {
                Ok(true) => writeln!(stream, r#"{{"managed":"ok","unsaved":true}}"#),
                saved => reply(&mut stream, saved.map(|_| ())),
            };
        }
        Request::Login { provider, operation } => return login::serve(pool, stream, provider, operation),
        Request::NativeDirectory { revision, provider } => {
            if revision != super::REVISION { return reply(&mut stream, Err(Invalid)) }
            return match Account::directory(pool, provider) {
                Ok(rows) => writeln!(stream, "{rows}"),
                Err(error) => reply(&mut stream, Err(error)),
            };
        }
        Request::NativeAvailability { revision, provider, generation, account, enabled } => {
            if revision != super::REVISION { return reply(&mut stream, Err(Invalid)) }
            let target = Account { provider, generation, id: &account.id };
            return reply(&mut stream, target.availability(pool, &account, enabled));
        }
        Request::NativeRoster { provider } => {
            return match Account::roster(pool, provider) {
                Ok(roster) => writeln!(stream, "{roster}"),
                Err(error) => reply(&mut stream, Err(error)),
            };
        }
    };
    let requested = run.id.clone();
    let writer = match Writer::start(pool, run, check, true) {
        Ok(writer) if writer.check => {
            // Sign-in may share an ordinary run, never a private check.
            std::sync::Arc::new(std::sync::Mutex::new(writer))
        }
        Ok(writer) => pool.writers.register(writer),
        Err(e) => return reply(&mut stream, Err(e)),
    };
    let recovering = {
        let w = writer.lock().unwrap();
        if w.recovering && (!check || w.run.id != requested) {
            writeln!(stream, "{}", serde_json::json!({"managed":"conflict","recover":true,"id":w.run.id,"generation":w.run.generation}))?;
        } else if w.recovering {
            writeln!(stream, r#"{{"managed":"recover"}}"#)?;
        } else {
            reply(&mut stream, Ok(()))?;
        }
        w.recovering
    };
    // The connection owns one run. No idle deadline or polling.
    stream.set_read_timeout(None)?;
    let mut command = [0];
    while stream.read_exact(&mut command).is_ok() {
        match command[0] {
            b'S' if !recovering => reply(&mut stream, writer.lock().unwrap().sync(pool))?,
            b'F' => {
                let result = writer.lock().unwrap().finish(pool);
                if result.is_ok() {
                    drop(writer);
                    return reply(&mut stream, Ok(()));
                }
                if let Err(Failure::Repair(file)) = result {
                    let w = writer.lock().unwrap();
                    return writeln!(stream, "{}", serde_json::json!({"managed":"conflict","id":w.run.id,"generation":w.run.generation,"repair":file}));
                }
                reply(&mut stream, result)?;
            }
            _ => break,
        }
    }
    Ok(())
}
