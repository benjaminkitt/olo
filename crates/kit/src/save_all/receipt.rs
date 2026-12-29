//! What a Save All notification's Show in Tracker reveals: a receipt of
//! the new files a run wrote, each with what it was as it was written,
//! kept in the app's state folder under a random name. The notification
//! starts the app again with `--show-saved=RECEIPT`
//! (`olo_protocol::notifications::SHOW_SAVED`), and the app reveals only
//! files it wrote that are still as it wrote them.

use std::{
    io::{Read as _, Write as _},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};

use olo_kit_base::{files::Identity, notify::NoteId};
use serde::{Deserialize, Serialize};

/// How many receipts an app keeps: the oldest go past this.
const KEPT: usize = 200;

/// Remember the receipts this app's live notices can reveal. A service
/// that disconnects can leave notices without a close signal. Keep at
/// most as many references as the app keeps receipts.
pub fn remember(notices: &mut Vec<(NoteId, String)>, id: NoteId, receipt: String) {
    notices.drain(..notices.len().saturating_sub(KEPT - 1));
    notices.push((id, receipt));
}

/// The most a receipt is read: far more than a run of any size writes.
const MOST_BYTES: u64 = 1 << 20;

/// A run's receipt: each folder it saved into, with the files it wrote
/// there as it wrote them.
#[derive(Serialize, Deserialize, Default)]
struct Receipt {
    #[serde(default)]
    recorded: Option<std::time::SystemTime>,
    folders: Vec<Saved>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    #[serde(with = "kept_path")]
    folder: Option<PathBuf>,
    files: Vec<SavedFile>,
}

#[derive(Serialize, Deserialize)]
struct SavedFile {
    #[serde(with = "kept_path")]
    path: Option<PathBuf>,
    identity: Identity,
}

/// Where `app`'s receipts are kept (`app` is its state folder's name,
/// "viewer").
fn folder(app: &str) -> PathBuf {
    olo_xdg::state_dir().join(app).join("saved")
}

/// Writes a receipt for `new_files`, with what each is (`written`): its
/// name, 64 hex digits, or None when it couldn't be kept (the notice then
/// has no Show in Tracker). Whole and renamed into place; the oldest go
/// past [`KEPT`], never this one. A file not named whole (a path from
/// the folder a program started in) is left out: what reads a receipt
/// refuses one that names it. A file named twice (two rows that wrote
/// at one name) is kept once, where it came first. Looks at the disk.
pub fn record(app: &str, new_files: &[PathBuf], written: &[(PathBuf, Identity)]) -> Option<String> {
    let mut receipt = Receipt::default();
    let mut named = std::collections::HashSet::new();
    for path in new_files.iter().filter(|p| p.is_absolute()) {
        let Some((_, identity)) = written.iter().find(|(p, _)| p == path) else { continue };
        if !named.insert(path) {
            continue;
        }
        let folder = path.parent().map(Path::to_path_buf);
        let file = SavedFile { path: Some(path.clone()), identity: *identity };
        match receipt.folders.iter_mut().find(|s| s.folder == folder) {
            Some(saved) => saved.files.push(file),
            None => receipt.folders.push(Saved { folder, files: vec![file] }),
        }
    }
    if receipt.folders.is_empty() {
        return None;
    }
    receipt.recorded = Some(std::time::SystemTime::now());
    let json = serde_json::to_vec(&receipt).ok().filter(|json| json.len() as u64 <= MOST_BYTES)?;
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    let name: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let dir = folder(app);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).ok()?;
    // (Made new and the account's alone, then renamed whole into place;
    // removed again if it couldn't be.)
    let part = dir.join(format!(".{name}.part"));
    let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part).ok()?;
    let wrote = (&file).write_all(&json);
    // (Closed before it is put in place: a share writes a file out as it
    // closes, which would date it after its rename. See `prune`.)
    drop(file);
    if wrote.is_err() || std::fs::rename(&part, dir.join(&name)).is_err() {
        let _ = std::fs::remove_file(&part);
        return None;
    }
    #[cfg(test)]
    tests_seam::renamed();
    prune(&dir, &name);
    Some(name)
}

/// Whether `name` is a receipt's: 64 lowercase hex digits.
fn is_receipt(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// The oldest receipts removed, past [`KEPT`]: `new`, the one just
/// written, is kept whatever times the others say.
fn prune(dir: &Path, new: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut others: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|name| is_receipt(name) && name != new) && e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    let room = KEPT.saturating_sub(1);
    if others.len() <= room {
        return;
    }
    // (One dated later than now, by a clock set back since or a copy
    // from elsewhere, goes before any written up to now: a run's own
    // receipts outlast it. Now is the disk's, as its clock may run ahead
    // of this computer's (a share's server): the latest of the folder's
    // time and `new`'s, read after the folder. Every receipt is renamed
    // into the folder once written and closed, which dates the folder, so
    // one another run put in place meanwhile is never later than now.
    // This computer's clock only where the disk says nothing.)
    let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let now = modified(dir).max(modified(&dir.join(new))).unwrap_or_else(std::time::SystemTime::now);
    others.sort_by(|a, b| (a.0 <= now, a).cmp(&(b.0 <= now, b)));
    // On a disk with coarse times several runs can tie at the cutoff.
    // Read the time the app recorded only for those receipts. Older
    // versions saved no time, so those go first within the tie.
    let trim = others.len() - room;
    let cutoff = others[trim].0;
    if others[trim - 1].0 == cutoff {
        let start = others[..trim].iter().rposition(|(time, _)| *time != cutoff).map_or(0, |p| p + 1);
        let end = trim + others[trim..].iter().take_while(|(time, _)| *time == cutoff).count();
        others[start..end].sort_by_cached_key(|(_, path)| read_at(path).and_then(|r| r.recorded));
    }
    for (_, path) in &others[..trim] {
        let _ = std::fs::remove_file(path);
    }
}

impl Receipt {
    /// As [`record`] writes one: each folder named whole, with a file or
    /// more, each named whole in that folder by a name of its own (not
    /// `.` or `..`). No name has a NUL in it.
    fn as_written(&self) -> bool {
        use std::os::unix::ffi::OsStrExt as _;
        let whole = |p: &Path| p.is_absolute() && !p.as_os_str().as_bytes().contains(&0);
        // (The last part as written: `Path` reads “Plan.md/.” as “Plan.md”.)
        let named = |p: &Path| p.file_name().is_some_and(|name| p.as_os_str().as_bytes().rsplit(|&b| b == b'/').next() == Some(name.as_bytes()));
        !self.folders.is_empty()
            && self.folders.iter().all(|saved| {
                let folder = saved.folder.as_deref().filter(|f| whole(f));
                folder.is_some() && !saved.files.is_empty() && saved.files.iter().all(|f| f.path.as_deref().is_some_and(|p| whole(p) && named(p) && p.parent() == folder))
            })
    }
}

/// `app`'s receipt `receipt`, if the name is a receipt's and the file is
/// a plain file of a receipt's size, as [`record`] writes one. Never read
/// through a link, nor waited on: a pipe at its name is no receipt.
fn read(app: &str, receipt: &str) -> Option<Receipt> {
    if !is_receipt(receipt) {
        return None;
    }
    read_at(&folder(app).join(receipt))
}

fn read_at(path: &Path) -> Option<Receipt> {
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MOST_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    (&file).take(MOST_BYTES).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice::<Receipt>(&bytes).ok().filter(Receipt::as_written)
}

/// What `app`'s receipt `receipt` still shows, as Tracker can be sent it
/// ([`olo_kit_base::tracker::to_show`]): each file it names that is still
/// a plain file (no link) and still the one written, and a folder still
/// there with none of those to show. Folders that have gone are left out.
/// Looks at the disk.
pub fn still_there(app: &str, receipt: &str) -> Vec<PathBuf> {
    let Some(receipt) = read(app, receipt) else { return Vec::new() };
    let mut shown = Vec::new();
    for saved in receipt.folders {
        let files: Vec<PathBuf> = saved
            .files
            .into_iter()
            .filter_map(|f| {
                let path = f.path?;
                let meta = std::fs::symlink_metadata(&path).ok()?;
                (meta.file_type().is_file() && Identity::of(&meta) == f.identity).then_some(path)
            })
            .collect();
        shown.extend(olo_kit_base::tracker::to_show(saved.folder.as_deref(), files));
    }
    shown
}

/// A path kept as text where it is UTF-8, else as its bytes.
mod kept_path {
    use std::{
        ffi::OsString,
        os::unix::ffi::{OsStrExt as _, OsStringExt as _},
        path::PathBuf,
    };

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(path: &Option<PathBuf>, s: S) -> Result<S::Ok, S::Error> {
        match path.as_deref() {
            None => s.serialize_none(),
            Some(path) => match path.to_str() {
                Some(text) => s.serialize_some(text),
                None => s.serialize_some(path.as_os_str().as_bytes()),
            },
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Kept {
        Text(String),
        Bytes(Vec<u8>),
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PathBuf>, D::Error> {
        Ok(Option::<Kept>::deserialize(d)?.map(|kept| match kept {
            Kept::Text(text) => PathBuf::from(text),
            Kept::Bytes(bytes) => PathBuf::from(OsString::from_vec(bytes)),
        }))
    }
}

/// What a test sees of a receipt being kept.
#[cfg(test)]
mod tests_seam {
    use std::sync::{Mutex, mpsc};

    static RENAMED: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> = Mutex::new(None);

    /// A receipt is in place, its prune still to come: held there while
    /// a test holds it ([`hold_renamed`]).
    pub fn renamed() {
        let held = RENAMED.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((reached, go)) = held {
            let _ = reached.send(());
            let _ = go.recv();
        }
    }

    /// The next receipt held once it is in place, before its prune: the
    /// first receiver hears it is there, and it goes on when the
    /// sender says so, or is dropped.
    pub fn hold_renamed() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (reached_tx, reached) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        *RENAMED.lock().unwrap_or_else(|e| e.into_inner()) = Some((reached_tx, go_rx));
        (reached, go)
    }
}

#[cfg(all(test, feature = "lint"))]
mod tests {
    use super::*;
    use crate::lint::HANG_GUARD;

    /// An app made up for the test, whose receipts are its own.
    const APP: &str = "made-up-app";

    #[test]
    fn a_new_receipt_survives_a_tie_with_older_receipts() {
        if !crate::lint::own_program_in_own_state("save_all::receipt::tests::a_new_receipt_survives_a_tie_with_older_receipts", |_| {}) {
            return;
        }
        let scratch = crate::test_dir::new("receipt-tie-");
        let path = scratch.path().join("Latest.md");
        std::fs::write(&path, "saved").unwrap();
        let files = [path.clone()];
        let written = [(path.clone(), Identity::of(&path.metadata().unwrap()))];
        let first = record(APP, &files, &written).unwrap();
        let dir = crate::lint::own_state_dir().join(APP).join("saved");
        // Reproduce a new receipt whose random name sorts before the old ones.
        let early_name = "0".repeat(64);
        std::fs::rename(dir.join(first), dir.join(&early_name)).unwrap();
        let same = dir.join(&early_name).metadata().unwrap().modified().unwrap();
        let mut old: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join(&early_name)).unwrap()).unwrap();
        old.as_object_mut().unwrap().remove("recorded");
        let old = serde_json::to_vec(&old).unwrap();
        for n in 1..KEPT {
            let at = dir.join(format!("{n:064x}"));
            std::fs::write(&at, &old).unwrap();
            std::fs::File::open(&at).unwrap().set_modified(same).unwrap();
        }
        let second = record(APP, &files, &written).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), KEPT);
        for receipt in [early_name, second] {
            assert_eq!(still_there(APP, &receipt), files);
        }
    }

    /// Two receipts kept as two notices go, beside as many receipts as an
    /// app keeps, all dated later by the clock's reckoning (it was set
    /// back since they were written): both stay, whether the other's prune
    /// comes after one or while it is still being put in place. Before, a
    /// receipt dated now was the oldest there, and the next notice's prune
    /// removed it, so its Show in Tracker showed nothing.
    #[test]
    fn receipts_written_now_outlast_those_dated_later() {
        if !crate::lint::own_program_in_own_state("save_all::receipt::tests::receipts_written_now_outlast_those_dated_later", |_| {}) {
            return;
        }
        let receipts = crate::lint::own_state_dir().join(APP).join("saved");
        std::fs::create_dir_all(&receipts).unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(86_400);
        for n in 0..KEPT {
            std::fs::File::create(receipts.join(format!("{n:064x}"))).unwrap().set_modified(later).unwrap();
        }
        let files = crate::test_dir::new("receipts-");
        let written = |name: &str| {
            let path = files.path().join(name);
            std::fs::write(&path, name).unwrap();
            let identity = Identity::of(&std::fs::metadata(&path).unwrap());
            (path, identity)
        };
        let (ideas, plans) = (written("Ideas.md"), written("Plans.md"));
        let (reached, go) = tests_seam::hold_renamed();
        let first = std::thread::spawn(move || record(APP, std::slice::from_ref(&ideas.0), std::slice::from_ref(&ideas)));
        reached.recv_timeout(HANG_GUARD).expect("the first receipt was never put in place");
        let second = record(APP, std::slice::from_ref(&plans.0), std::slice::from_ref(&plans)).expect("the second receipt wasn't kept");
        go.send(()).unwrap();
        let first = first.join().unwrap().expect("the first receipt wasn't kept");
        for name in [&first, &second] {
            assert!(receipts.join(name).is_file(), "a receipt written now was pruned as older than those dated later");
        }
        assert_eq!(std::fs::read_dir(&receipts).unwrap().count(), KEPT, "more or fewer receipts kept than an app keeps");
    }

    /// A receipt dated by a disk whose clock runs ahead of this
    /// computer's (a share's server) outlasts receipts older than it when
    /// the next notice's prune comes. Before, the prune took it for one
    /// dated later than now, by this computer's clock, and removed it
    /// before any of yesterday's, so its Show in Tracker showed nothing.
    #[test]
    fn a_receipt_dated_by_a_disk_clock_ahead_of_this_computer_outlasts_older_ones() {
        if !crate::lint::own_program_in_own_state("save_all::receipt::tests::a_receipt_dated_by_a_disk_clock_ahead_of_this_computer_outlasts_older_ones", |_| {}) {
            return;
        }
        let receipts = crate::lint::own_state_dir().join(APP).join("saved");
        std::fs::create_dir_all(&receipts).unwrap();
        let now = std::time::SystemTime::now();
        let yesterday = now - std::time::Duration::from_secs(86_400);
        let mut known: Vec<String> = (0..KEPT).map(|n| format!("{n:064x}")).collect();
        for name in &known {
            std::fs::File::create(receipts.join(name)).unwrap().set_modified(yesterday).unwrap();
        }
        let files = crate::test_dir::new("receipts-");
        let written = |name: &str| {
            let path = files.path().join(name);
            std::fs::write(&path, name).unwrap();
            let identity = Identity::of(&std::fs::metadata(&path).unwrap());
            (path, identity)
        };
        let (ideas, plans) = (written("Ideas.md"), written("Plans.md"));
        // (The disk an hour ahead: what it wrote, it dated so.)
        let ahead = now + std::time::Duration::from_secs(3_600);
        let first = record(APP, std::slice::from_ref(&ideas.0), std::slice::from_ref(&ideas)).expect("the first receipt wasn't kept");
        std::fs::File::open(receipts.join(&first)).unwrap().set_modified(ahead).unwrap();
        known.push(first.clone());
        let (reached, go) = tests_seam::hold_renamed();
        let second = std::thread::spawn(move || record(APP, std::slice::from_ref(&plans.0), std::slice::from_ref(&plans)));
        reached.recv_timeout(HANG_GUARD).expect("the second receipt was never put in place");
        // (The second, and the folder it was renamed into, dated by the
        // disk's clock a moment on.)
        let later = ahead + std::time::Duration::from_secs(1);
        for entry in std::fs::read_dir(&receipts).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if !known.contains(&name) {
                std::fs::File::open(receipts.join(name)).unwrap().set_modified(later).unwrap();
            }
        }
        std::fs::File::open(&receipts).unwrap().set_modified(later).unwrap();
        go.send(()).unwrap();
        let second = second.join().unwrap().expect("the second receipt wasn't kept");
        for name in [&first, &second] {
            assert!(receipts.join(name).is_file(), "a receipt the disk dated now was pruned as one dated later, before yesterday's");
        }
        assert_eq!(std::fs::read_dir(&receipts).unwrap().count(), KEPT, "more or fewer receipts kept than an app keeps");
    }
}
