//! Saving what an agent sent, for whoever shows it (Activity; a pin's file, ARMADA-HOST-3
//! C): fetched only when asked, from the host's own copy, checked against its size and
//! SHA-256 as listed, put in Downloads ▸ Olo Agent Armada ▸ HOST under its name made safe
//! (never over a file there, never runnable); opened with the desktop's opener (never a
//! program), or shown in its folder.

use std::io::{BufReader, Read, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use olo_armada_proto::files::{self as f, Delivery, FileAnswer, FileAsk};
use olo_kit_base::files::format_size;
use olo_xdg::file::Published;
use sha2::Digest as _;

use crate::transport::ArmadaConn;

/// How far a save of several items is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub name: String,
    pub index: usize,
    pub count: usize,
    pub done: u64,
    pub total: u64,
}

/// Kinds of file that are programs or would run one: never opened from Activity (Show in
/// Folder, and the person decides).
pub fn runs_code(path: &Path) -> bool {
    let mime = olo_xdg::open::Target::Path(path.to_owned()).mime();
    let programs = [
        "application/x-executable",
        "application/x-pie-executable",
        "application/x-sharedlib",
        "application/x-shellscript",
        "text/x-shellscript",
        "application/x-desktop",
        "application/x-msdownload",
        "application/x-ms-dos-executable",
        "application/vnd.microsoft.portable-executable",
        "application/x-msi",
        "application/vnd.appimage",
        "application/x-iso9660-appimage",
        "application/x-java-archive",
        "application/x-perl",
        "text/x-perl",
        "text/x-python",
        "text/x-python3",
        "application/x-ruby",
        "application/x-flatpak",
        "application/vnd.flatpak",
        "application/x-rpm",
        "application/vnd.debian.binary-package",
    ];
    let ending = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    programs.contains(&mime.as_str()) || matches!(ending.as_str(), "sh" | "bash" | "zsh" | "desktop" | "appimage" | "run" | "bin" | "exe" | "msi" | "bat" | "cmd" | "com" | "ps1" | "jar" | "py" | "pl" | "rb")
}

/// Downloads ▸ Olo Agent Armada ▸ HOST: where what is saved from a host goes.
pub fn save_folder(host_label: &str) -> PathBuf {
    #[cfg(test)]
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME") {
        crate::picture_window::saved_io_test::reach(&PathBuf::from(config).join("user-dirs.dirs"));
    }
    let downloads = olo_xdg::user_dir("DOWNLOAD").unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Downloads"));
    crate::config::account_file(downloads.join("Olo Agent Armada").join(f::safe_name(host_label)))
}

/// An item's bytes as the host gives them after `answer` (a `get`'s first), put in
/// `folder` under the item's name made safe (or the next free one: never over a file
/// there), not runnable. Checked as they come against what the item was, as listed: its
/// size and SHA-256, the host's answer's too; what isn't is refused and nothing of it
/// kept. `stop` set: stopped, nothing kept.
#[cfg(test)]
pub fn receive(item: &Delivery, answer: &FileAnswer, bytes: &mut dyn Read, folder: &Path, stop: &AtomicBool, progress: &mut dyn FnMut(u64)) -> Result<PathBuf, String> {
    receive_cancel(item, answer, bytes, folder, crate::transfers::Cancel::user(stop), progress)
}

fn receive_cancel(
    item: &Delivery,
    answer: &FileAnswer,
    bytes: &mut dyn Read,
    folder: &Path,
    cancel: crate::transfers::Cancel<'_>,
    progress: &mut dyn FnMut(u64),
) -> Result<PathBuf, String> {
    if !answer.ok {
        return Err(answer.why());
    }
    if answer.size != item.size || answer.sha256.as_deref() != Some(item.sha256.as_str()) {
        return Err(olo_kit::tr!("the host’s copy isn’t what was sent (its size or its SHA-256 differs)").to_owned());
    }
    write_checked_cancel(&item.name, item.size, &item.sha256, bytes, folder, cancel, progress)
}

/// A picture’s original bytes and an incoming file use the same checks
/// and the same no-overwrite rename.
pub(crate) fn write_checked(name: &str, size: u64, sha256: &str, bytes: &mut dyn Read, folder: &Path, stop: &AtomicBool, progress: &mut dyn FnMut(u64)) -> Result<PathBuf, String> {
    write_checked_cancel(name, size, sha256, bytes, folder, crate::transfers::Cancel::user(stop), progress)
}

fn write_checked_cancel(name: &str, size: u64, sha256: &str, bytes: &mut dyn Read, folder: &Path, cancel: crate::transfers::Cancel<'_>, progress: &mut dyn FnMut(u64)) -> Result<PathBuf, String> {
    write_with_mode(name, size, sha256, bytes, (folder, &mut None), cancel, progress, (0o644, |from, to| olo_xdg::file::rename_new(from, to).map(|()| Published::Alone)))
}

/// [`write_checked`] for a Vault item's attachment, which may be a key or a certificate:
/// readable by the person alone (mode 0600) from the moment it is made, and given its name
/// only in a way that can't replace a file of that name.
/// Report any hidden name left behind, even when the user pressed Stop.
pub(crate) fn write_private(
    name: &str,
    size: u64,
    sha256: &str,
    bytes: &mut dyn Read,
    destination: (&Path, &mut Option<PathBuf>),
    stop: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<PathBuf, String> {
    write_with_mode(name, size, sha256, bytes, destination, crate::transfers::Cancel::user(stop), progress, (0o600, olo_xdg::file::publish_new))
}

/// How a file, once whole, is given its name in the folder.
type Publish = fn(&Path, &Path) -> std::io::Result<Published>;

#[allow(clippy::too_many_arguments)]
fn write_with_mode(
    name: &str,
    size: u64,
    sha256: &str,
    bytes: &mut dyn Read,
    (folder, hidden): (&Path, &mut Option<PathBuf>),
    cancel: crate::transfers::Cancel<'_>,
    progress: &mut dyn FnMut(u64),
    (mode, publish): (u32, Publish),
) -> Result<PathBuf, String> {
    *hidden = None;
    #[cfg(test)]
    crate::picture_window::saved_io_test::reach(folder);
    let name = f::safe_name(name);
    let file_error = |error| olo_kit::widgets::alert::save_all::FailureWords::file_error(&folder.join(&name), folder, &error);
    if let Err(error) = std::fs::create_dir_all(folder) {
        // A file can block an earlier part of the path. Name it only
        // while we can still see which component isn't a directory.
        if matches!(error.kind(), std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotADirectory)
            && let Some(at) = folder.ancestors().find(|path| path.metadata().is_ok_and(|m| !m.is_dir()))
        {
            return Err(olo_kit::tr!("“{}” isn’t a folder.", at.display()));
        }
        return Err(file_error(error));
    }
    let part = folder.join(format!(".{}.olo-part-{}", name.chars().take(40).collect::<String>(), olo_armada_proto::new_id()));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode_of(mode).open(&part).map_err(file_error)?;
    let kept = (|| -> Result<PathBuf, String> {
        let mut hash = sha2::Sha256::new();
        let mut buf = vec![0u8; crate::transfers::COPY_BUF_BYTES];
        let (mut got, mut heard) = (0u64, Instant::now());
        while got < size {
            if cancel.is_cancelled() {
                return Err(String::new());
            }
            let want = usize::try_from((size - got).min(buf.len() as u64)).unwrap_or(buf.len());
            // (Read a little at a time where the stream says so: a host that sends nothing
            // mustn't keep Stop from being heard.)
            let n = match bytes.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    heard = Instant::now();
                    n
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    if heard.elapsed() >= crate::transfers::HOST_SILENT {
                        return Err(olo_kit::tr!("the host sent nothing for {} seconds", crate::transfers::HOST_SILENT.as_secs()));
                    }
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            };
            hash.update(&buf[..n]);
            file.write_all(&buf[..n]).map_err(file_error)?;
            got += n as u64;
            progress(got);
        }
        if got != size {
            return Err(olo_kit::tr!("the host stopped sending it ({} of {})", format_size(got), format_size(size)));
        }
        let digest: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if digest != sha256 {
            return Err(olo_kit::tr!("what came isn’t what was sent (its SHA-256 differs)").to_owned());
        }
        file.sync_all().map_err(file_error)?;
        drop(file);
        // (Stop or abort set during the last read, the check or the sync: nothing is put
        // in the folder, as where it is set between reads.)
        olo_xdg::trash::move_into_free(folder, &name, &part, |from, to| {
            // A name collision can make this a long sequence of renames.
            if cancel.is_cancelled() {
                return Err(olo_xdg::trash::Moved::Nowhere(std::io::ErrorKind::Interrupted.into()));
            }
            // The final name is already in place. Retrying would create a
            // second numbered file, even though only cleanup failed.
            if let Published::Twice(why) = publish(from, to).map_err(olo_xdg::trash::Moved::Nowhere)? {
                *hidden = Some(from.to_owned());
                tracing::warn!("saved {}, which is also still {}: {why}", to.display(), from.display());
            }
            Ok(())
        })
        .map_err(|e| if cancel.is_cancelled() { String::new() } else { file_error(e) })
    })();
    if kept.is_err()
        && let Err(why) = std::fs::remove_file(&part)
        && why.kind() != std::io::ErrorKind::NotFound
    {
        *hidden = Some(part.clone());
        tracing::warn!("{name} was not saved, and some or all of it may still be in {}, which could not be removed: {why}", part.display());
    }
    kept
}

/// Made with mode 0644 (0600 for a Vault attachment) whatever the umask asks of runnable
/// bits: a file saved from Activity or the Vault never runs by being opened.
trait SavedMode {
    fn mode_of(&mut self, mode: u32) -> &mut Self;
}

impl SavedMode for std::fs::OpenOptions {
    fn mode_of(&mut self, mode: u32) -> &mut Self {
        std::os::unix::fs::OpenOptionsExt::mode(self, mode)
    }
}

fn save_one(conn: &ArmadaConn, item: &Delivery, folder: &Path, cancel: crate::transfers::Cancel<'_>, mut on_delta: impl FnMut(u64)) -> Result<Option<PathBuf>, String> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let ask = FileAsk::Get { tree_id: item.tree_id.clone(), item_id: item.item_id.clone() };
    let (stream, quic_cancel) = match conn.open_files_until(ask, Some(cancel)) {
        Err(_) if cancel.is_cancelled() => return Ok(None),
        other => other?,
    };
    // (The host's answer waited for a quarter second at a time, Stop looked at between:
    // in one read of all the silence a host is allowed, Stop waited that long too.)
    let _ = stream.set_read_timeout(Some(crate::transfers::STOP_HEARD));
    let mut from = BufReader::with_capacity(64 * 1024, stream);
    // Declared AFTER `from` so early returns drop `quic_guard` first and reset the QUIC
    // stream before closing the local socketpair signals EOF.
    let mut quic_guard = crate::transport::CancelOnDrop::arm(quic_cancel);
    let line = match crate::transfers::read_line_cancel(&mut from, cancel, f::MAX_FILES_HEADER)? {
        Some(line) => line,
        None => return Ok(None),
    };
    let answer: FileAnswer = serde_json::from_slice(&line).map_err(|_| olo_kit::tr!("the host ended it").to_owned())?;
    let mut prev_got = 0u64;
    let mut tell = |got: u64| {
        let delta = got.saturating_sub(prev_got);
        if delta > 0 {
            prev_got = got;
            on_delta(delta);
        }
    };
    match receive_cancel(item, &answer, &mut from, folder, cancel, &mut tell) {
        Ok(path) => {
            quic_guard.disarm();
            Ok(Some(path))
        }
        Err(_) if cancel.is_cancelled() => Ok(None),
        Err(why) => Err(why),
    }
}

/// `items` saved from `conn`'s host into `folder`: parallel over QUIC (bounded), serial
/// over SSH stdio and local Unix. Each is told as it is saved; returns why the rest
/// weren't, if any failed.
pub fn save_items(conn: &ArmadaConn, items: &[Delivery], folder: &Path, stop: &AtomicBool, saved: &mut dyn FnMut(&Delivery, PathBuf), progress: &mut dyn FnMut(Progress)) -> Option<String> {
    let total: u64 = items.iter().map(|i| i.size).sum();
    let concurrency = conn.file_upload_concurrency().min(items.len().max(1));
    if concurrency <= 1 {
        let mut done = 0u64;
        let mut told = Instant::now() - Duration::from_secs(1);
        for (index, item) in items.iter().enumerate() {
            let failed = |why: String| Some(olo_kit::tr!("Couldn’t save {}: {}.", item.name, olo_kit_base::words::of_said(why.trim_end_matches('.'))));
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let mut file_got = 0u64;
            if told.elapsed() >= Duration::from_millis(100) {
                told = Instant::now();
                progress(Progress { name: item.name.clone(), index: index + 1, count: items.len(), done, total });
            }
            match save_one(conn, item, folder, crate::transfers::Cancel::user(stop), |delta| {
                file_got += delta;
                if told.elapsed() >= Duration::from_millis(100) {
                    told = Instant::now();
                    progress(Progress { name: item.name.clone(), index: index + 1, count: items.len(), done: done + file_got, total });
                }
            }) {
                Ok(Some(path)) => saved(item, path),
                Ok(None) => return None,
                Err(why) => return failed(why),
            }
            done += item.size;
        }
        return None;
    }

    // Bounded parallel QUIC downloads: workers coalesce byte deltas in a shared atomic
    // and send throttled index ticks (zero String clones) plus completions over a bounded
    // channel so the caller's `&mut` callbacks stay single-threaded without heap churn.
    enum Ev {
        Tick(usize),
        Saved(usize, PathBuf),
        Failed(usize, String),
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done_bytes = std::sync::atomic::AtomicU64::new(0);
    let last_tick = std::sync::Mutex::new(Instant::now() - Duration::from_secs(1));
    let abort = AtomicBool::new(false);
    let (tx, rx) = std::sync::mpsc::sync_channel::<Ev>((concurrency * 4).max(8));
    let mut first_err: Option<(usize, String)> = None;
    std::thread::scope(|scope| {
        let next_ref = &next;
        let done_ref = &done_bytes;
        let tick_ref = &last_tick;
        let abort_ref = &abort;
        let cancel = crate::transfers::Cancel::with_abort(stop, abort_ref);
        for _ in 0..concurrency {
            let tx = tx.clone();
            scope.spawn(move || {
                loop {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(idx) else { break };
                    match save_one(conn, item, folder, cancel, |delta| {
                        done_ref.fetch_add(delta, Ordering::Relaxed);
                        if let Ok(mut guard) = tick_ref.try_lock()
                            && guard.elapsed() >= Duration::from_millis(100)
                        {
                            *guard = Instant::now();
                            let _ = tx.try_send(Ev::Tick(idx));
                        }
                    }) {
                        Ok(Some(path)) => {
                            let _ = tx.send(Ev::Saved(idx, path));
                        }
                        Ok(None) => {
                            if cancel.is_stopped() {
                                abort_ref.store(true, Ordering::Relaxed);
                            }
                            break;
                        }
                        Err(why) => {
                            abort_ref.store(true, Ordering::Relaxed);
                            let _ = tx.send(Ev::Failed(idx, why));
                            break;
                        }
                    }
                }
            });
        }
        drop(tx);
        let mut completed = 0usize;
        for ev in rx {
            match ev {
                Ev::Tick(idx) => {
                    let done = done_bytes.load(Ordering::Relaxed).min(total);
                    progress(Progress { name: items[idx].name.clone(), index: (completed + 1).min(items.len()), count: items.len(), done, total });
                }
                Ev::Saved(idx, path) => {
                    completed += 1;
                    saved(&items[idx], path);
                }
                Ev::Failed(idx, why) => {
                    if first_err.as_ref().is_none_or(|(prev, _)| idx < *prev) {
                        first_err = Some((idx, why));
                    }
                }
            }
        }
    });
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    first_err.map(|(idx, why)| olo_kit::tr!("Couldn’t save {}: {}.", items[idx].name, olo_kit_base::words::of_said(why.trim_end_matches('.'))))
}

/// `path` (a file saved from the host) opened with this computer's app for its kind; a
/// program, or what would run one, never: said why, for the person to decide in its
/// folder.
pub fn open_saved(path: &Path, name: &str) -> Result<(), String> {
    if runs_code(path) {
        return Err(olo_kit::tr!("{} is a program, and Olo Agent Armada doesn’t open programs: Show in Folder, and open it yourself if you trust it.", name));
    }
    #[cfg(test)]
    if test_open::record(path, false) {
        return Ok(());
    }
    olo_xdg::open::open(&olo_xdg::open::Target::Path(path.to_owned())).map_err(|e| olo_kit::tr!("Couldn’t open {}: {}.", name, e))
}

/// `path` shown in its folder: in Tracker, selected, on Olo; its folder opened elsewhere.
pub fn show_in_folder(path: &Path) -> Result<(), String> {
    #[cfg(test)]
    if test_open::record(path, true) {
        return Ok(());
    }
    let shown = if olo_kit::theme::is_standalone() { path.parent().map_or(Ok(()), |dir| olo_xdg::open::open(&olo_xdg::open::Target::Path(dir.to_owned()))) } else { olo_kit::tracker::open(path) };
    shown.map_err(|e| olo_kit::tr!("Couldn’t show it: {}.", e))
}

#[cfg(test)]
pub(crate) mod test_open {
    use std::{
        collections::HashMap,
        path::{Path, PathBuf},
        sync::{LazyLock, Mutex, mpsc},
    };

    static WATCHES: LazyLock<Mutex<HashMap<PathBuf, mpsc::Sender<bool>>>> = LazyLock::new(Mutex::default);
    static THREADS: LazyLock<Mutex<HashMap<PathBuf, mpsc::Sender<std::thread::ThreadId>>>> = LazyLock::new(Mutex::default);

    /// Which thread opens or shows `path`, each time, until [`unwatch`].
    pub(crate) fn watch_thread(path: PathBuf) -> mpsc::Receiver<std::thread::ThreadId> {
        let (sent, received) = mpsc::channel();
        assert!(THREADS.lock().unwrap().insert(path, sent).is_none());
        received
    }

    pub(crate) fn unwatch(path: &Path) {
        THREADS.lock().unwrap().remove(path);
        WATCHES.lock().unwrap().remove(path);
    }

    pub(crate) fn watch(path: PathBuf) -> mpsc::Receiver<bool> {
        let (sent, received) = mpsc::channel();
        assert!(WATCHES.lock().unwrap().insert(path, sent).is_none());
        received
    }

    /// Whatever opens or shows a file waits till this is let go.
    pub(crate) fn hold() -> std::sync::MutexGuard<'static, HashMap<PathBuf, mpsc::Sender<std::thread::ThreadId>>> {
        THREADS.lock().unwrap()
    }

    pub(super) fn record(path: &Path, reveal: bool) -> bool {
        if let Some(by) = THREADS.lock().unwrap().get(path) {
            let _ = by.send(std::thread::current().id());
        }
        let Some(watch) = WATCHES.lock().unwrap().remove(path) else { return false };
        let _ = watch.send(reveal);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_armada_proto::files::DeliveryKind;

    fn item(bytes: &[u8]) -> Delivery {
        let sha256 = sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
        Delivery {
            item_id: "i1".into(),
            tree_id: "t".into(),
            kind: DeliveryKind::File,
            from_handle: "b".into(),
            from_agent_id: None,
            at_ms: 1,
            name: "../report.sh".into(),
            size: bytes.len() as u64,
            sha256,
            note: String::new(),
            owner: Default::default(),
            pixels: None,
        }
    }

    #[test]
    fn a_local_save_failure_names_the_blocking_path_in_the_windows_language() {
        let Some(home) = crate::pins::pin_files::tests::in_a_home_of_its_own(std::thread::current().name().unwrap()) else { return };
        olo_kit::words::set("de");
        let obstacle = home.join("Reports");
        std::fs::write(&obstacle, b"keep").unwrap();
        let bytes = b"sample";
        let it = item(bytes);
        let stop = AtomicBool::new(false);
        let failure = |folder: &Path| write_checked("Report", it.size, &it.sha256, &mut &bytes[..], folder, &stop, &mut |_| {}).unwrap_err();
        let direct = failure(&obstacle);
        let nested = failure(&obstacle.join("Monday/Drafts"));
        let full = write_with_mode(
            "Report",
            it.size,
            &it.sha256,
            &mut &bytes[..],
            (&home, &mut None),
            crate::transfers::Cancel::user(&stop),
            &mut |_| {},
            (0o600, |_, _| Err(std::io::ErrorKind::StorageFull.into())),
        )
        .unwrap_err();
        let expected = format!("„{}“ ist kein Ordner.", obstacle.display());
        assert_eq!((direct, nested, full), (expected.clone(), expected, "Auf dem Laufwerk ist nicht genug Platz für „Report“.".into()));
        assert_eq!(std::fs::read(&obstacle).unwrap(), b"keep");
        let reason = "Host busy (os error 51)";
        let refused = FileAnswer { error: Some(reason.into()), ..Default::default() };
        assert_eq!(receive(&it, &refused, &mut &bytes[..], &home, &stop, &mut |_| {}).unwrap_err(), reason);
    }

    /// An attachment that couldn't be saved, whose hidden file couldn't be removed either, is
    /// not saved for the reason it wasn't, and the log names the file, for its owner to remove.
    /// (Fault: nothing said that a key or a password was still in the folder.)
    #[test]
    fn a_hidden_file_a_failed_save_leaves_is_named_in_the_log() {
        /// The bytes of an attachment, whose folder nothing can be added to or removed from by
        /// the time they come.
        struct Shutting<'a>(&'a Path, &'a [u8]);
        impl Read for Shutting<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                std::fs::set_permissions(self.0, std::os::unix::fs::PermissionsExt::from_mode(0o500))?;
                self.1.read(buf)
            }
        }
        static LOGGED: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
        struct Log;
        impl tracing::field::Visit for Log {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                LOGGED.lock().unwrap().push_str(&format!("{value:?}\n"));
            }
        }
        impl tracing::Subscriber for Log {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                event.record(&mut Log);
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        // (A process of its own: the log is the whole program's.)
        let Some(home) = crate::pins::pin_files::tests::in_a_home_of_its_own("saving::tests::a_hidden_file_a_failed_save_leaves_is_named_in_the_log") else { return };
        // SAFETY: geteuid has no preconditions.
        assert_ne!(unsafe { libc::geteuid() }, 0, "root removes from any folder: run this as another user");
        tracing::subscriber::set_global_default(Log).unwrap();
        let sent = b"-----BEGIN PRIVATE KEY-----";
        let digest: String = sha2::Sha256::digest(sent).iter().map(|b| format!("{b:02x}")).collect();
        // Both the failed and stopped saves can leave a partial file.
        for (stopped, sum) in [(false, digest.as_str()), (true, digest.as_str())] {
            let folder = home.join(format!("saved-{stopped}"));
            let stop = AtomicBool::new(false);
            let mut hidden = None;
            let why = write_private("a.key", sent.len() as u64, sum, &mut Shutting(&folder, sent), (&folder, &mut hidden), &stop, &mut |_| stop.store(stopped, Ordering::Relaxed)).unwrap_err();
            std::fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
            let expected = if stopped { String::new() } else { olo_kit::tr!("You don’t have permission to save in “{}”.", "saved-false") };
            assert_eq!(why, expected, "stopped: {stopped}");
            let left: Vec<_> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().path()).collect();
            assert_eq!(left.len(), 1, "stopped: {stopped}: {left:?}");
            assert_eq!(hidden.as_ref(), Some(&left[0]), "the Vault did not learn the hidden file's name");
            let logged = std::mem::take(&mut *LOGGED.lock().unwrap());
            assert!(logged.contains(&left[0].display().to_string()) && logged.contains("Permission denied") && !logged.contains("BEGIN"), "stopped: {stopped}: {logged:?}");
        }
        // (One whose hidden file couldn't be made has none to name: here nothing can be done in
        // the folder, nor any file there looked for.)
        let folder = home.join("shut");
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let mut hidden = None;
        let made = write_private("a.key", sent.len() as u64, &digest, &mut &sent[..], (&folder, &mut hidden), &AtomicBool::new(false), &mut |_| {});
        assert_eq!(hidden, None);
        std::fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        assert_eq!(made.unwrap_err(), olo_kit::tr!("You don’t have permission to save in “{}”.", "shut"));
        assert_eq!((std::fs::read_dir(&folder).unwrap().count(), LOGGED.lock().unwrap().as_str()), (0, ""));
        // (One that leaves nothing says nothing.)
        let folder = home.join("cut");
        assert!(write_private("a.key", 9, &digest, &mut &sent[..5], (&folder, &mut hidden), &AtomicBool::new(false), &mut |_| {}).is_err());
        assert_eq!(hidden, None);
        assert_eq!((std::fs::read_dir(&folder).unwrap().count(), LOGGED.lock().unwrap().as_str()), (0, ""));
    }

    /// What arrives whole is saved under a safe, free name, never runnable, never over a
    /// file there; what arrives other than it was sent (a byte changed, cut short, or a
    /// host's answer that differs) is refused and nothing of it is left.
    #[test]
    fn a_saved_item_is_kept_only_when_it_is_what_was_sent() {
        let dir = crate::test_dir::TestDir::new("saving-test");
        let sent = b"#!/bin/sh\necho hello\n".to_vec();
        let it = item(&sent);
        let answer = FileAnswer { ok: true, size: it.size, sha256: Some(it.sha256.clone()), ..FileAnswer::default() };
        let stop = AtomicBool::new(false);
        std::fs::write(dir.join("report.sh"), "mine").unwrap();

        let saved = receive(&it, &answer, &mut &sent[..], &dir, &stop, &mut |_| {}).unwrap();
        assert_eq!(saved, dir.join("report 2.sh"));
        assert_eq!(std::fs::read(&saved).unwrap(), sent);
        assert_eq!(std::fs::read_to_string(dir.join("report.sh")).unwrap(), "mine", "a file there was replaced");
        let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&saved).unwrap().permissions());
        assert_eq!(mode & 0o111, 0, "a saved file can be run: {mode:o}");

        let mut changed = sent.clone();
        changed[3] ^= 1;
        assert!(receive(&it, &answer, &mut &changed[..], &dir, &stop, &mut |_| {}).is_err(), "a changed byte was kept");
        assert!(receive(&it, &answer, &mut &sent[..5], &dir, &stop, &mut |_| {}).is_err(), "what was cut short was kept");
        let other = FileAnswer { sha256: Some("00".repeat(32)), ..answer.clone() };
        assert!(receive(&it, &other, &mut &sent[..], &dir, &stop, &mut |_| {}).is_err(), "a host's copy unlike what was sent was taken");
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["report 2.sh", "report.sh"], "something was left of what was refused");
    }

    /// Stop set as the last bytes come is still heard: nothing is put in the folder, and
    /// nothing is left of what came. (Fault: Stop was looked at before each read alone, so
    /// one pressed during the last read, the check or the sync still published the file.)
    #[test]
    fn stop_after_the_last_bytes_publishes_nothing() {
        struct StopsAtItsEnd<'a>(&'a [u8], &'a AtomicBool);
        impl Read for StopsAtItsEnd<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.len().min(buf.len());
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                if self.0.is_empty() {
                    self.1.store(true, Ordering::Relaxed);
                }
                Ok(n)
            }
        }
        let dir = crate::test_dir::TestDir::new("saving-stop-test");
        let sent = b"the week's report\n".to_vec();
        let it = item(&sent);
        let stop = AtomicBool::new(false);
        let kept = write_checked(&it.name, it.size, &it.sha256, &mut StopsAtItsEnd(&sent, &stop), &dir, &stop, &mut |_| {});
        let left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!((kept.ok(), left), (None, Vec::new()), "a stopped save was published, or left something");
    }

    #[test]
    fn an_attachment_with_a_second_name_is_saved_once_and_reports_both_names() {
        let dir = crate::test_dir::TestDir::new("hidden-name");
        let bytes = b"sample";
        let it = item(bytes);
        let mut hidden = None;
        let saved = write_with_mode(
            "report",
            it.size,
            &it.sha256,
            &mut &bytes[..],
            (&dir, &mut hidden),
            crate::transfers::Cancel::user(&AtomicBool::new(false)),
            &mut |_| {},
            (0o600, |from, to| {
                std::fs::hard_link(from, to)?;
                Ok(Published::Twice(std::io::ErrorKind::PermissionDenied.into()))
            }),
        )
        .unwrap();
        assert_eq!(saved, dir.join("report"));
        let hidden = hidden.expect("the other name");
        assert_ne!(saved, hidden);
        assert_eq!(std::fs::read(&hidden).unwrap(), bytes);
        assert_eq!(std::fs::read(&saved).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn stop_during_a_name_collision_does_not_publish_the_next_copy() {
        static STOP: AtomicBool = AtomicBool::new(false);
        let dir = crate::test_dir::TestDir::new("stop-at-collision");
        let bytes = b"new report";
        let it = item(bytes);
        let first = dir.join("report");
        std::fs::write(&first, b"earlier report").unwrap();
        let saved = write_with_mode(
            "report",
            it.size,
            &it.sha256,
            &mut &bytes[..],
            (&dir, &mut None),
            crate::transfers::Cancel::user(&STOP),
            &mut |_| {},
            (0o644, |from, to| {
                let result = olo_xdg::file::rename_new(from, to);
                if result.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) {
                    STOP.store(true, Ordering::Relaxed);
                }
                result.map(|()| Published::Alone)
            }),
        );
        assert!(STOP.load(Ordering::Relaxed));
        assert!(saved.is_err(), "Stop left a second report at {saved:?}");
        assert_eq!(std::fs::read(&first).unwrap(), b"earlier report");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn stop_while_the_host_cannot_accept_the_save_ends_the_get() {
        use std::{
            os::{
                fd::AsRawFd,
                unix::net::{UnixListener, UnixStream},
            },
            sync::{Arc, mpsc},
        };
        let dir = crate::test_dir::TestDir::new("stop-before-get");
        let socket = dir.join("busy.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        // SAFETY: this is the listening socket opened above.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _filler = UnixStream::connect(&socket).unwrap();
        let user = olo_armada_proto::UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        let conn = ArmadaConn::LocalUnix { sock_path: socket, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT };
        let (began, waiting) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let folder = dir.join("saved");
        let into = folder.clone();
        let worker = std::thread::spawn(move || {
            crate::transport::BACKLOG.set(Some(began));
            let mut saved = 0;
            let failure = save_items(&conn, &[item(b"report")], &into, &stopping, &mut |_, _| saved += 1, &mut |_| {});
            done.send((failure, saved)).unwrap();
        });
        let wait = Duration::from_secs(3);
        waiting.recv_timeout(wait).expect("the save did not reach the full listener");
        stop.store(true, Ordering::Relaxed);
        let result = finished.recv_timeout(wait);
        drop(listener);
        worker.join().unwrap();
        assert_eq!(result, Ok((None, 0)), "Stop waited for the host to accept the save");
        assert!(!folder.exists());
    }

    /// Stop is heard while the host has taken a Get and not answered it: the save ends
    /// with nothing saved, the host still silent. (Fault: the answer was waited for in one
    /// read of up to 90 seconds, and Stop was looked at only after it.)
    #[test]
    fn stop_is_heard_while_the_host_has_not_answered_a_get() {
        use crate::projects::test_host::WAIT;
        use std::io::BufRead as _;
        use std::sync::{Arc, mpsc};
        let dir = crate::test_dir::TestDir::new("saving-silent-host");
        let sock = dir.join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let (asked, got) = mpsc::channel();
        let (done, until) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else { return };
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            let _ = asked.send(line);
            // (The Get taken and nothing said, until the test is over.)
            let _ = until.recv();
        });
        let user = olo_armada_proto::UserIdentity { handle: "sam".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
        let conn = ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT };
        let stop = Arc::new(AtomicBool::new(false));
        let folder = dir.join("saved");
        let (ended, end) = mpsc::channel();
        let (stopping, into) = (stop.clone(), folder.clone());
        std::thread::spawn(move || {
            let mut saved = 0;
            let failed = save_items(&conn, &[item(b"report")], &into, &stopping, &mut |_, _| saved += 1, &mut |_| {});
            let _ = ended.send((failed, saved));
        });
        assert!(got.recv_timeout(WAIT).expect("the host is asked for the file").contains("i1"));
        stop.store(true, Ordering::Relaxed);
        let end = end.recv_timeout(WAIT).expect("Stop is heard while the host has not answered");
        drop(done);
        assert_eq!((end, folder.exists()), ((None, 0), false), "a stopped save failed, saved something, or made its folder");
    }

    #[test]
    fn quic_parallel_save_failure_cancels_stalled_sibling_and_leaves_no_part_file() {
        use tokio::io::AsyncBufReadExt as _;
        let dir = crate::test_dir::TestDir::new("saving-quic-abort");
        let folder = dir.join("saved");
        let (rel_tx, rel_rx) = tokio::sync::watch::channel(false);
        let (part_ready_tx, part_ready_rx) = tokio::sync::watch::channel(false);
        let (refuse_tx, refuse_rx) = tokio::sync::watch::channel(false);
        let big = vec![0x55u8; 64 * 1024];
        let big_sha: String = sha2::Sha256::digest(&big).iter().map(|b| format!("{b:02x}")).collect();
        let big_sha_s = big_sha.clone();
        let qconn = crate::transport::test_rpc::quic_files_conn(move |mut send, recv| {
            let mut rel_rx = rel_rx.clone();
            let part_ready_tx = part_ready_tx.clone();
            let mut refuse_rx = refuse_rx.clone();
            let big_sha_s = big_sha_s.clone();
            async move {
                let mut reader = tokio::io::BufReader::new(recv);
                let mut auth = String::new();
                let mut hdr_line = String::new();
                if reader.read_line(&mut auth).await.unwrap_or(0) > 0 && reader.read_line(&mut hdr_line).await.unwrap_or(0) > 0 {
                    let hdr: olo_armada_proto::files::FileHeader = serde_json::from_str(hdr_line.trim()).unwrap();
                    if let FileAsk::Get { item_id, .. } = hdr.ask {
                        if item_id == "fail-0" {
                            // Refuse only after stall-1 has created its `.olo-part-*` file on disk.
                            let _ = tokio::time::timeout(Duration::from_secs(5), refuse_rx.wait_for(|v| *v)).await;
                            let ans = FileAnswer::refused("missing", "gone on host");
                            let _ = send.write_all(format!("{}\n", serde_json::to_string(&ans).unwrap()).as_bytes()).await;
                            let _ = send.finish();
                            return;
                        }
                        // Send header + 100 partial bytes so `.olo-part-*` is created, then stall.
                        let ans = FileAnswer { ok: true, size: 64 * 1024, sha256: Some(big_sha_s), ..Default::default() };
                        let _ = send.write_all(format!("{}\n", serde_json::to_string(&ans).unwrap()).as_bytes()).await;
                        let _ = send.write_all(&[0x55u8; 100]).await;
                        let _ = part_ready_tx.send(true);
                        let _ = tokio::time::timeout(Duration::from_secs(10), rel_rx.changed()).await;
                    }
                }
                let _ = send.finish();
            }
        });
        let mut d0 = item(b"short");
        d0.item_id = "fail-0".into();
        d0.name = "missing.txt".into();
        let mut d1 = item(&big);
        d1.item_id = "stall-1".into();
        d1.name = "huge.bin".into();
        let items = vec![d0, d1];
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_t = stop.clone();
        let folder_t = folder.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut saved = 0usize;
            let err = save_items(&qconn, &items, &folder_t, &stop_t, &mut |_, _| saved += 1, &mut |_| {});
            let _ = done_tx.send((err, saved));
        });
        // Wait until stall-1 has actually created its `.olo-part-*` file on disk before
        // letting fail-0 refuse and starting the cancellation timer.
        let part_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let has_part = *part_ready_rx.borrow()
                && std::fs::read_dir(&folder).into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().contains(".olo-part-"));
            if has_part {
                break;
            }
            assert!(Instant::now() < part_deadline, "sibling save never created .olo-part-* file");
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = refuse_tx.send(true);
        let res = done_rx.recv_timeout(Duration::from_secs(2));
        let _ = rel_tx.send(true);
        let _ = worker.join();
        let (err, saved) = res.expect("stalled sibling save must cancel promptly when item 0 fails");
        assert!(err.as_deref().is_some_and(|w| w.contains("gone on host")), "{err:?}");
        assert_eq!(saved, 0);
        let leftover: Vec<String> = std::fs::read_dir(&folder).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(leftover.is_empty(), "aborted sibling left partial files behind: {leftover:?}");
    }
}
