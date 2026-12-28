//! What olo-portal is sharing: a small JSON file in the runtime directory
//! (per display), rewritten on every change and gone when nothing is
//! shared, which Deskbar's tray shows with Stop (`olo-portal --stop
//! SESSION`).

use std::{
    fs::File,
    io::{self, Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::Path,
    sync::atomic::{AtomicU32, Ordering},
};

use serde::{Deserialize, Serialize};

const MAX_STATE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SharingState {
    /// The PID of the portal publishing the shares.
    pub pid: u32,
    pub shares: Vec<Share>,
}

/// The portal records its start time when it saves. Borrow the shares
/// when writing and own them when reading.
#[derive(Serialize, Deserialize)]
struct Saved<S> {
    pid: u32,
    start: Option<u64>,
    shares: S,
}

/// One app's share.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Share {
    /// The portal session (its object path), which Stop names.
    pub session: String,
    /// Who is sharing ("" when the portal couldn't tell).
    pub app: String,
    /// What is shared, as people call it ("Studio Display").
    pub screens: Vec<String>,
    /// Since when, seconds since the epoch.
    pub since: u64,
    /// The windows of it that are windows (app_server's ids).
    pub windows: Vec<u64>,
    /// What of the computer it controls ("keyboard", "pointer", "touch
    /// screen"; the RemoteDesktop portal), or nothing (a share alone).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub control: Vec<String>,
}

impl SharingState {
    pub fn path() -> std::path::PathBuf {
        crate::runtime::state_dir().join(format!("sharing-{}.json", olo_xdg::display_name()))
    }

    /// What is shared now (nothing, if the portal that wrote it is gone).
    pub fn load() -> SharingState {
        Self::load_from(&Self::path())
    }

    fn load_from(path: &Path) -> SharingState {
        Self::load_in(path, Path::new("/"))
    }

    fn load_in(path: &Path, root: &Path) -> SharingState {
        let Some(saved) = read_state(path) else { return Self::default() };
        let Ok(pid) = i32::try_from(saved.pid) else { return Self::default() };
        let running = match saved.start {
            _ if pid <= 0 => false,
            Some(0) => false,
            Some(start) => crate::program::started_in(root, pid).is_ok_and(|now| now == Some(start)),
            None => legacy_portal(root, pid),
        };
        if running { Self { pid: saved.pid, shares: saved.shares } } else { Self::default() }
    }

    /// Publish this process's shares or remove the file when the last share ends.
    pub fn save(&self) -> io::Result<()> {
        self.save_to(&Self::path())
    }

    fn save_to(&self, path: &Path) -> io::Result<()> {
        if self.shares.is_empty() {
            return match std::fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        if self.pid != std::process::id() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the sharing PID differs from the writer's PID"));
        }
        let start = crate::program::started(self.pid as i32)?.filter(|&t| t != 0).ok_or_else(|| io::Error::other("the portal's start time is unavailable"))?;
        let json = serde_json::to_vec(&Saved { pid: self.pid, start: Some(start), shares: &self.shares })?;
        // Never open a leftover file. It could be a FIFO with no reader.
        static NEXT: AtomicU32 = AtomicU32::new(0);
        for _ in 0..100 {
            let tmp = path.with_file_name(format!(".olo-sharing.{}.{}", self.pid, NEXT.fetch_add(1, Ordering::Relaxed)));
            let mut file = match File::options().write(true).create_new(true).mode(0o600).open(&tmp) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                result => result?,
            };
            let result = file.write_all(&json).and_then(|()| std::fs::rename(&tmp, path));
            if result.is_err() {
                let _ = std::fs::remove_file(tmp);
            }
            return result;
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    /// "Studio Display with Google Chrome": what a share is, said ("Studio
    /// Display and control with Chrome Remote Desktop", "control of your
    /// keyboard and pointer with Deskflow").
    pub fn describe(share: &Share) -> String {
        let screens = match share.screens.as_slice() {
            [] => None,
            [one] => Some(one.clone()),
            many => Some(format!("{} screens", many.len())),
        };
        let what = match (screens, share.control.is_empty()) {
            (Some(s), true) => s,
            (None, true) => "your screen".to_owned(),
            (Some(s), false) => format!("{s} and control"),
            (None, false) => format!("control of your {}", and_list(&share.control)),
        };
        if share.app.is_empty() { what } else { format!("{what} with {}", share.app) }
    }
}

// Older portals recorded only a PID. Check the account and service arguments
// so a client such as `olo-portal --stop` cannot keep a stale share alive.
fn legacy_portal(root: &Path, pid: i32) -> bool {
    let dir = root.join(format!("proc/{pid}"));
    if !dir.metadata().is_ok_and(|m| m.uid() == rustix::process::getuid().as_raw()) {
        return false;
    }
    let Ok(command) = std::fs::read(dir.join("cmdline")) else { return false };
    let mut args = command.split(|&b| b == 0);
    let name = args.next().and_then(|path| path.rsplit(|&b| b == b'/').next());
    if name != Some(b"olo-portal") {
        return false;
    }
    match args.next() {
        Some(b"--service") => true,
        Some(b"--bus") => args.next().is_some_and(|address| !address.is_empty()),
        _ => false,
    }
}

// Notifications reads this file for every incoming note. A FIFO must
// never make it wait for a writer. Limit the read even if the file grows.
fn read_state(path: &Path) -> Option<Saved<Vec<Share>>> {
    let file = File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_STATE_BYTES {
        return None;
    }
    let mut json = String::with_capacity(meta.len() as usize);
    file.take(MAX_STATE_BYTES + 1).read_to_string(&mut json).ok()?;
    if json.len() as u64 > MAX_STATE_BYTES {
        return None;
    }
    serde_json::from_str(&json).ok()
}

impl SharingState {
    /// What a share is, as a sentence for Deskbar ("Sharing Studio Display
    /// with Google Chrome", "Deskflow is controlling your keyboard and
    /// pointer", "Zoom sees Studio Display and controls your pointer").
    pub fn said(share: &Share) -> String {
        if share.control.is_empty() {
            return format!("Sharing {}", Self::describe(share));
        }
        let who = if share.app.is_empty() { "An app" } else { share.app.as_str() };
        let control = and_list(&share.control);
        match share.screens.as_slice() {
            [] => format!("{who} is controlling your {control}"),
            [one] => format!("{who} sees {one} and controls your {control}"),
            many => format!("{who} sees {} screens and controls your {control}", many.len()),
        }
    }
}

/// "a, b and c".
pub fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharing_publishes_a_private_file_past_a_leftover_fifo() {
        use std::{
            ffi::CString,
            os::unix::fs::{FileTypeExt as _, PermissionsExt as _},
            sync::mpsc,
            time::Duration,
        };

        const HANG_GUARD: Duration = Duration::from_secs(10);
        let dir = crate::test_dir::new("sharing-");
        let path = dir.path().join("sharing.json");
        let fifo = path.with_extension("json.part");
        let name = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: The name is NUL-terminated and points inside this test's directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let state = SharingState { pid: std::process::id(), shares: vec![Share::default()] };
        let (send, saved) = mpsc::channel();
        let (write, to) = (state.clone(), path.clone());
        let writer = std::thread::spawn(move || {
            let _ = send.send(write.save_to(&to));
        });
        saved
            .recv_timeout(HANG_GUARD)
            .unwrap_or_else(|e| {
                // Release a writer blocked on the old temporary name.
                let _reader = std::fs::File::options().read(true).write(true).open(&fifo);
                panic!("waiting for a reader on the sharing FIFO: {e}");
            })
            .unwrap();
        writer.join().unwrap();
        assert!(fifo.symlink_metadata().unwrap().file_type().is_fifo());
        let meta = path.symlink_metadata().unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(SharingState::load_from(&path), state);
        SharingState::default().save_to(&path).unwrap();
        assert!(!path.exists());
        std::fs::create_dir(&path).unwrap();
        assert!(state.save_to(&path).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_reused_pid_does_not_keep_a_share_alive() {
        let dir = crate::test_dir::new("sharing-");
        let path = dir.path().join("sharing.json");
        let pid = std::process::id();
        let start = crate::program::started(pid as i32).unwrap().unwrap();
        std::fs::write(&path, format!(r#"{{"pid":{pid},"start":{},"shares":[{{}}]}}"#, start + 1)).unwrap();
        assert_eq!(SharingState::load_from(&path), SharingState::default());
    }

    #[test]
    fn legacy_shares_require_a_running_portal_service() {
        let root = crate::test_dir::new("sharing-");
        let path = root.path().join("sharing.json");
        let process = root.path().join("proc/4242");
        std::fs::create_dir_all(&process).unwrap();
        let shared = |command: &str| {
            std::fs::write(process.join("cmdline"), command).unwrap();
            !SharingState::load_in(&path, root.path()).shares.is_empty()
        };
        std::fs::write(&path, r#"{"pid":4242,"shares":[{}]}"#).unwrap();
        assert!(shared("/bin/olo-portal\0--service\0"));
        assert!(shared("olo-portal\0--bus\0address\0"));
        assert!(!shared("/bin/olo-portal\0--stop\0session\0"));
        assert!(!shared("other\0--service\0"));
    }

    #[test]
    fn shares_without_a_pid_are_ignored() {
        let dir = crate::test_dir::new("sharing-");
        let path = dir.path().join("sharing.json");
        for json in [r#"{"shares":[{}]}"#, r#"{"pid":0,"shares":[{}]}"#] {
            std::fs::write(&path, json).unwrap();
            assert_eq!(SharingState::load_from(&path), SharingState::default());
        }
    }

    #[test]
    fn a_fifo_cannot_hold_up_notifications() {
        use std::{ffi::CString, sync::mpsc, time::Duration};

        const HANG_GUARD: Duration = Duration::from_secs(10);
        let dir = crate::test_dir::new("sharing-");
        let path = dir.path().join("sharing.json");
        let name = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: The name is NUL-terminated and points inside this test's directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (send, result) = mpsc::channel();
        let fifo = path.clone();
        let reader = std::thread::spawn(move || {
            let _ = send.send(SharingState::load_from(&fifo));
        });
        let state = result.recv_timeout(HANG_GUARD).unwrap_or_else(|e| {
            // Let a blocked reader finish before the test removes the FIFO.
            let _writer = std::fs::File::options().read(true).write(true).open(&path);
            panic!("waiting for a writer on the sharing FIFO: {e}");
        });
        reader.join().unwrap();
        assert_eq!(state, SharingState::default());
    }

    #[test]
    fn only_a_regular_file_from_a_live_portal_reports_shares() {
        let dir = crate::test_dir::new("sharing-");
        let path = dir.path().join("sharing.json");
        let state = SharingState { pid: std::process::id(), shares: vec![Share { app: "Studio".into(), ..Share::default() }] };
        state.save_to(&path).unwrap();
        let mut padded = std::fs::read(&path).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&padded).unwrap();
        assert_eq!(saved["start"].as_u64(), crate::program::started(state.pid as i32).unwrap());
        assert_eq!(SharingState::load_from(&path), state);

        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(SharingState::load_from(&link), SharingState::default());
        // The extra space makes a valid JSON document too large for a state file.
        padded.resize(MAX_STATE_BYTES as usize + 1, b' ');
        std::fs::write(&path, padded).unwrap();
        assert_eq!(SharingState::load_from(&path), SharingState::default());
        std::fs::write(&path, serde_json::to_vec(&SharingState { pid: u32::MAX, ..state }).unwrap()).unwrap();
        assert_eq!(SharingState::load_from(&path), SharingState::default());
    }

    #[test]
    fn a_share_said() {
        let s = Share { session: "/s".into(), app: "Google Chrome".into(), screens: vec!["Studio Display".into()], since: 0, windows: Vec::new(), control: Vec::new() };
        assert_eq!(SharingState::describe(&s), "Studio Display with Google Chrome");
        let s = Share { app: String::new(), screens: vec!["A".into(), "B".into()], ..s };
        assert_eq!(SharingState::describe(&s), "2 screens");
        // Control too, or alone.
        let s = Share { app: "Deskflow".into(), screens: vec!["Studio Display".into()], control: vec!["keyboard".into(), "pointer".into()], ..s };
        assert_eq!(SharingState::describe(&s), "Studio Display and control with Deskflow");
        let s = Share { screens: Vec::new(), ..s };
        assert_eq!(SharingState::describe(&s), "control of your keyboard and pointer with Deskflow");
        assert_eq!(SharingState::said(&s), "Deskflow is controlling your keyboard and pointer");
        let s = Share { screens: vec!["Studio Display".into()], ..s };
        assert_eq!(SharingState::said(&s), "Deskflow sees Studio Display and controls your keyboard and pointer");
    }
}
