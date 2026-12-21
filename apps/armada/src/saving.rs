//! Saving what an agent sent, for whoever shows it (Activity; a pin's file, ARMADA-HOST-3
//! C): fetched only when asked, from the host's own copy, checked against its size and
//! SHA-256 as listed, put in Downloads ▸ Olo Agent Armada ▸ HOST under its name made safe
//! (never over a file there, never runnable); opened with the desktop's opener (never a
//! program), or shown in its folder.

use std::io::{BufReader, Read, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use olo_armada_proto::files::{self as f, Delivery, FileAnswer, FileAsk, size_said};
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
pub fn receive(item: &Delivery, answer: &FileAnswer, bytes: &mut dyn Read, folder: &Path, stop: &AtomicBool, progress: &mut dyn FnMut(u64)) -> Result<PathBuf, String> {
    if !answer.ok {
        return Err(answer.why());
    }
    if answer.size != item.size || answer.sha256.as_deref() != Some(item.sha256.as_str()) {
        return Err(olo_kit::tr!("the host’s copy isn’t what was sent (its size or its SHA-256 differs)").to_owned());
    }
    write_checked(&item.name, item.size, &item.sha256, bytes, folder, stop, progress)
}

/// A picture’s original bytes and an incoming file use the same checks
/// and the same no-overwrite rename.
pub(crate) fn write_checked(name: &str, size: u64, sha256: &str, bytes: &mut dyn Read, folder: &Path, stop: &AtomicBool, progress: &mut dyn FnMut(u64)) -> Result<PathBuf, String> {
    #[cfg(test)]
    crate::picture_window::saved_io_test::reach(folder);
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let name = f::safe_name(name);
    let part = folder.join(format!(".{}.olo-part-{}", name.chars().take(40).collect::<String>(), olo_armada_proto::new_id()));
    let kept = (|| -> Result<PathBuf, String> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode_0644().open(&part).map_err(|e| e.to_string())?;
        let mut hash = sha2::Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let (mut got, mut heard) = (0u64, Instant::now());
        while got < size {
            if stop.load(Ordering::Relaxed) {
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
            file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            got += n as u64;
            progress(got);
        }
        if got != size {
            return Err(olo_kit::tr!("the host stopped sending it ({} of {})", size_said(got), size_said(size)));
        }
        let digest: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if digest != sha256 {
            return Err(olo_kit::tr!("what came isn’t what was sent (its SHA-256 differs)").to_owned());
        }
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        // (Stop set during the last read, the check or the sync: nothing is put in the
        // folder, as where it is set between reads.)
        if stop.load(Ordering::Relaxed) {
            return Err(String::new());
        }
        olo_xdg::trash::move_into_free(folder, &name, &part, |from, to| olo_xdg::file::rename_new(from, to).map_err(olo_xdg::trash::Moved::Nowhere)).map_err(|e| e.to_string())
    })();
    if kept.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    kept
}

/// Made with mode 0644 whatever the umask asks of runnable bits: a file saved from
/// Activity never runs by being opened.
trait Mode0644 {
    fn mode_0644(&mut self) -> &mut Self;
}

impl Mode0644 for std::fs::OpenOptions {
    fn mode_0644(&mut self) -> &mut Self {
        std::os::unix::fs::OpenOptionsExt::mode(self, 0o644)
    }
}

/// `items` saved from `conn`'s host into `folder`, one after another: each told as it is
/// saved; why the rest weren't, if they weren't.
pub fn save_items(conn: &ArmadaConn, items: &[Delivery], folder: &Path, stop: &AtomicBool, saved: &mut dyn FnMut(&Delivery, PathBuf), progress: &mut dyn FnMut(Progress)) -> Option<String> {
    let total: u64 = items.iter().map(|i| i.size).sum();
    let mut done = 0u64;
    let mut told = Instant::now() - Duration::from_secs(1);
    for (index, item) in items.iter().enumerate() {
        let failed = |why: String| Some(olo_kit::tr!("Couldn’t save {}: {}.", item.name, olo_kit_base::words::of_said(why.trim_end_matches('.'))));
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let stream = match conn.open_files(FileAsk::Get { tree_id: item.tree_id.clone(), item_id: item.item_id.clone() }) {
            Ok(stream) => stream,
            Err(e) => return failed(e),
        };
        // (The host's answer waited for a quarter second at a time, Stop looked at between:
        // in one read of all the silence a host is allowed, Stop waited that long too.)
        let _ = stream.set_read_timeout(Some(crate::transfers::STOP_HEARD));
        let mut from = BufReader::new(stream);
        let line = match crate::transfers::read_line(&mut from, stop, f::MAX_FILES_HEADER) {
            Ok(Some(line)) => line,
            Ok(None) => return None,
            Err(e) => return failed(e),
        };
        let answer: FileAnswer = match serde_json::from_slice(&line) {
            Ok(answer) => answer,
            Err(_) => return failed(olo_kit::tr!("the host ended it").to_owned()),
        };
        let mut tell = |got: u64| {
            if told.elapsed() >= Duration::from_millis(100) {
                told = Instant::now();
                progress(Progress { name: item.name.clone(), index: index + 1, count: items.len(), done: done + got, total });
            }
        };
        tell(0);
        match receive(item, &answer, &mut from, folder, stop, &mut tell) {
            Ok(path) => saved(item, path),
            Err(_) if stop.load(Ordering::Relaxed) => return None,
            Err(why) => return failed(why),
        }
        done += item.size;
    }
    None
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
}
