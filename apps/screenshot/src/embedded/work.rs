//! Work for one embedded editor. The server sees the window that owns
//! the control, even when several editors share a process.

use super::*;
use olo_kit::files::{
    Identity,
    entry::{Entry, Held, System},
};
use olo_protocol::{Client, Reply, Request, WindowInfo, notifications::FileId, recording::Going};
use std::{
    fs::{File, Permissions},
    io::{Cursor, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    process::{Command, Stdio},
    time::Instant,
};

type Result<T> = std::result::Result<T, &'static str>;
const CAPTURE: &str = "Couldn’t take the screenshot.";
const SAVE: &str = "Check the destination before saving again.";
const RECORD: &str = "Couldn’t start the recorder.";
const MAX_PIXELS: u64 = 40 * 1024 * 1024;

fn running(closed: &AtomicBool) -> Result<()> {
    if closed.load(Ordering::Acquire) { Err("Canceled") } else { Ok(()) }
}

fn connect() -> Result<Client> {
    Client::connect_until(Instant::now() + Duration::from_secs(8)).map_err(|_| "Couldn’t reach the desktop.")
}

fn mine(w: &WindowInfo, surface: u32) -> bool {
    surface != 0 && w.surface == Some(surface) && w.pid == Some(std::process::id() as i32)
}

fn active(list: &[WindowInfo]) -> Result<u64> {
    let mut focused = list.iter().filter(|w| w.focused && !w.minimized);
    match (focused.next(), focused.next()) {
        (Some(w), None) if w.pid != Some(std::process::id() as i32) => Ok(w.id),
        _ => Err("Focus the window you want to capture."),
    }
}

fn windows(client: &mut Client) -> Result<Vec<WindowInfo>> {
    let list = capture::windows(client).map_err(|_| CAPTURE)?;
    if list.iter().any(capture_prompt::visible) {
        return Err("Wait for the screenshot question to close and try again.");
    }
    Ok(list)
}

fn aside<T>(surface: u32, closed: &AtomicBool, do_it: impl FnOnce(&mut Client, &[WindowInfo]) -> Result<T>) -> Result<T> {
    // A permission alert or the record menu may still be closing.
    std::thread::sleep(Duration::from_millis(250));
    running(closed)?;
    let mut client = connect()?;
    let mut list = windows(&mut client)?;
    let mut ours = list.iter().filter(|w| mine(w, surface));
    let Some(owner) = ours.next().filter(|_| ours.next().is_none()) else { return Err("Couldn’t identify the Screenshot window.") };
    let hide = (!owner.minimized && owner.focused).then_some(owner.id);
    let result = (|| {
        if let Some(id) = hide {
            if !matches!(client.request(&Request::Minimize { id }), Ok(Reply::Ok)) {
                return Err("Couldn’t hide the Screenshot window.");
            }
            std::thread::sleep(Duration::from_millis(250));
            list = windows(&mut client)?;
            if !list.iter().any(|w| w.id == id && w.minimized && mine(w, surface)) {
                return Err("The Screenshot window is still visible.");
            }
        }
        running(closed)?;
        do_it(&mut client, &list)
    })();
    // A failed request may have exhausted the deadline on the first
    // connection. Restore only the window we hid, on a new connection.
    if let Some(id) = hide
        && !closed.load(Ordering::Acquire)
        && let Ok(mut client) = connect()
        && capture::windows(&mut client).is_ok_and(|list| list.iter().any(|w| w.id == id && w.minimized && mine(w, surface)))
    {
        let _ = client.request(&Request::Activate { id });
    }
    result
}

pub(super) struct Picture {
    pub image: image::RgbaImage,
    pub png: Vec<u8>,
}

impl Picture {
    fn read(path: &Path) -> Result<Self> {
        let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).map_err(|_| CAPTURE)?;
        let meta = file.metadata().map_err(|_| CAPTURE)?;
        if !meta.is_file() || meta.len() > 5 * MAX_PIXELS {
            return Err(CAPTURE);
        }
        let mut png = Vec::with_capacity(meta.len() as usize);
        file.take(meta.len()).read_to_end(&mut png).map_err(|_| CAPTURE)?;
        let reader = image::ImageReader::with_format(Cursor::new(&png), image::ImageFormat::Png);
        let (w, h) = reader.into_dimensions().map_err(|_| CAPTURE)?;
        if w == 0 || h == 0 || w.max(h) > 16384 || u64::from(w) * u64::from(h) > MAX_PIXELS {
            return Err("The screenshot is incomplete or too large.");
        }
        let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png).map_err(|_| CAPTURE)?.into_rgba8();
        Ok(Self { image, png })
    }
}

pub(super) fn take(surface: u32, settings: Settings, closed: &AtomicBool, remembered: &RememberedAccess, epoch: u64) -> Result<Arc<Picture>> {
    let check = || if remembered.epoch(PREVIEW) == epoch { running(closed) } else { Err("Canceled") };
    check()?;
    let dir = tempfile::Builder::new().prefix("otalk-shot-").permissions(Permissions::from_mode(0o700)).tempdir_in(olo_protocol::runtime_dir()).map_err(|_| CAPTURE)?;
    let path = dir.path().join("picture.png");
    aside(surface, closed, |client, list| {
        let window = if settings.window { Some(active(list)?) } else { None };
        check()?;
        // Hiding notifications can wait for a reply. The user may close
        // this window or revoke preview access while the service answers.
        let _hold = saved::put_away();
        check()?;
        capture::request_image(client, &settings, window, &path).map_err(|_| CAPTURE)
    })?;
    check()?;
    Picture::read(&path).map(Arc::new)
}

#[derive(Clone)]
pub(super) struct Folder {
    pub path: PathBuf,
    id: (u64, u64),
}

impl Folder {
    pub fn open(path: PathBuf) -> Result<Self> {
        let meta = path.metadata().map_err(|_| SAVE)?;
        if !path.is_absolute() || !meta.is_dir() {
            return Err(SAVE);
        }
        Ok(Self { path, id: (meta.dev(), meta.ino()) })
    }

    pub fn initial() -> (Result<Self>, save_folder::Usual) {
        let path = olo_kit::store::load::<PathBuf>(&folder_file()).unwrap_or_else(capture::default_folder);
        let folder = Self::open(path).or_else(|_| Self::open(capture::default_folder())).or_else(|_| Self::open(capture::home()));
        (folder, save_folder::Usual::read())
    }
}

pub(super) fn folder_file() -> PathBuf {
    olo_xdg::config_dir().join("otalk-screenshot-folder.json")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum NameIssue {
    Empty,
    Invalid,
    Control,
    Long,
}

pub(super) fn leaf(name: &str, format: Format) -> std::result::Result<String, NameIssue> {
    // Check both the form's input and the name after replacing its extension.
    if name.len() > 255 {
        return Err(NameIssue::Long);
    }
    let name = name.trim();
    if name.is_empty() {
        return Err(NameIssue::Empty);
    }
    if name.starts_with('.') || name.contains('/') {
        return Err(NameIssue::Invalid);
    }
    if name.contains(char::is_control) {
        return Err(NameIssue::Control);
    }
    let result = capture::file_name(name, format);
    if result.len() > 255 {
        return Err(NameIssue::Long);
    }
    Ok(result)
}

pub(super) struct Destination {
    entry: Entry,
    replacing: Option<Identity>,
    format: Format,
}

impl Destination {
    pub fn open(folder: Folder, name: &str, format: Format) -> Result<Self> {
        let name = leaf(name, format).map_err(|_| "Enter a file name without a folder.")?;
        let entry = Entry::leaf(&folder.path, name.as_ref()).map_err(|_| SAVE)?;
        if Self::folder_changed(&entry, &folder)? {
            return Err("Choose the folder again. It has changed.");
        }
        let replacing = match entry.look().map_err(|_| SAVE)? {
            Held::Nothing => None,
            Held::File(id) => Some(id),
            Held::Other => return Err("A folder or link already uses this name."),
        };
        let destination = Self { entry, replacing, format };
        destination.check_writable()?;
        Ok(destination)
    }

    fn check_writable(&self) -> Result<()> {
        // A writable folder also permits renaming a read-only file. Check
        // the file itself before asking and after the encoder finishes.
        if self.replacing.is_some() && (!self.entry.writable() || self.entry.mode().map_err(|_| SAVE)?.is_some_and(|mode| mode & 0o222 == 0)) {
            return Err(SAVE);
        }
        Ok(())
    }

    fn folder_changed(entry: &Entry, folder: &Folder) -> Result<bool> {
        entry.in_its_folder().map_err(|_| SAVE)?;
        Ok(Folder::open(entry.folder().to_owned())?.id != folder.id)
    }

    pub fn question(&self) -> Option<impl Fn() -> String + Send + 'static> {
        self.replacing?;
        let name = self.entry.name().to_string_lossy().into_owned();
        let folder = self.entry.folder().display().to_string();
        Some(move || {
            let title = olo_kit::tr!("Replace “{}”?", name);
            let location = olo_kit::tr!("Folder: {}", folder);
            let consequence = olo_kit::tr!("The existing picture will be lost.");
            format!("{title}\n\n{location}\n{consequence}")
        })
    }

    fn write(&self, picture: &Picture, closed: &AtomicBool) -> Result<FileId> {
        running(closed)?;
        self.check_writable()?;
        let mut draft = self.entry.draft(0o600).map_err(|_| SAVE)?;
        capture::encode(&picture.image, || Ok(picture.png.as_slice()), self.format, draft.file()).map_err(|_| SAVE)?;
        running(closed)?;
        draft.seal(None).map_err(|_| SAVE)?;
        let id = FileId::of_file(draft.file()).ok_or(SAVE)?;
        running(closed)?;
        self.check_writable()?;
        match self.replacing {
            Some(old) => self.entry.replace(draft, &old, &System),
            None => self.entry.put_new(draft, &System),
        }
        .map_err(|_| SAVE)?;
        Ok(id)
    }

    pub fn save(self, picture: &Picture, closed: &AtomicBool) -> Result<bool> {
        let id = self.write(picture, closed)?;
        let path = self.entry.path();
        let copied = match held_clipboard::hold_on_while(None, saved::just_saved(&path, id), || !closed.load(Ordering::Acquire)) {
            Ok(Some(held)) => {
                held.keep();
                true
            }
            _ => false,
        };
        let notes = saved::tell(&path, saved::Identity::Written(id), saved::Kind::Picture, None);
        saved::sent(notes.as_ref());
        Ok(copied)
    }
}

pub(super) fn recorder_settings(options: olo_protocol::ScreenRecordingSettings) -> Result<()> {
    let mut client = connect()?;
    if matches!(client.request(&Request::SetRecordingOptions { options }), Ok(Reply::Ok)) { Ok(()) } else { Err("Couldn’t save recording settings.") }
}

fn recorder() -> Result<Command> {
    let exe = std::env::current_exe().map_err(|_| RECORD)?.with_file_name("olo-screenshot");
    let mut command = Command::new(exe);
    command.stdin(Stdio::null()).stdout(Stdio::null());
    Ok(command)
}

pub(super) struct Recorder {
    pub shown: Going,
    process: olo_system::process::Held,
}

fn same_recording(shown: &Going, current: Option<&Going>) -> bool {
    current.is_some_and(|g| g.pid == shown.pid && g.start == shown.start && g.started == shown.started && g.path == shown.path && g.paused == shown.paused)
}

impl Recorder {
    // Keep the pidfd from the moment the menu opens. A later status
    // check can refuse the action, but it can never select a new target.
    pub fn current() -> std::result::Result<Option<Self>, ()> {
        let Some((shown, process)) = recording::current(None).map_err(|_| ())? else { return Ok(None) };
        let pid = i32::try_from(shown.pid).map_err(|_| ())?;
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).map_err(|_| ())?;
        if !matches!(exe.file_name().and_then(|s| s.to_str()), Some("olo-screenshot" | "olo-screenshot (deleted)"))
            || !recording::has_lock_open(pid).map_err(|_| ())?
            || !same_recording(&shown, olo_protocol::recording::going().as_ref())
            || !process.has_its_number().unwrap_or(false)
        {
            return Err(());
        }
        Ok(Some(Self { shown, process }))
    }
}

fn send_control(command: &str, shown: &Going, current: Option<&Going>, send: impl FnOnce(i32) -> std::io::Result<bool>) -> Result<()> {
    if !same_recording(shown, current) {
        return Err("The recording has changed. Open Record again.");
    }
    let signal = match command {
        "pause" if !shown.paused => libc::SIGUSR1,
        "resume" if shown.paused => libc::SIGUSR2,
        "stop" => libc::SIGTERM,
        _ => return Err("That recording command is unavailable."),
    };
    match send(signal) {
        Ok(true) => Ok(()),
        Ok(false) => Err("The recording has ended."),
        Err(_) => Err("Couldn’t change the recording."),
    }
}

pub(super) fn control(command: &str, expected: Option<Recorder>, closed: &AtomicBool) -> Result<()> {
    running(closed)?;
    if command == "library" {
        let child = recorder()?.arg("--library").spawn().map_err(|_| "Couldn’t open Recordings.")?;
        olo_xdg::reap_child(child);
        return Ok(());
    }
    let Some(target) = expected else { return Err("The recording has ended.") };
    let current = olo_protocol::recording::going();
    running(closed)?;
    send_control(command, &target.shown, current.as_ref(), |signal| target.process.signal(signal))
}

fn request_recording(mut reply: impl Read, mut request: impl Write, args: &[String], closed: &AtomicBool) -> Result<()> {
    let mut ready = [0; recording::MENU_READY.len()];
    if reply.read_exact(&mut ready).is_err() || ready != *recording::MENU_READY {
        return Err("Update Screenshot before starting a recording.");
    }
    running(closed)?;
    serde_json::to_writer(&mut request, args).map_err(|_| RECORD)?;
    request.flush().map_err(|_| RECORD)
}

pub(super) fn record(surface: u32, what: Record, pointer: bool, options: olo_protocol::ScreenRecordingSettings, closed: &AtomicBool) -> Result<bool> {
    let mut args = recording::menu_args(&options)?;
    aside(surface, closed, |_, list| {
        if !pointer {
            args.push("--no-pointer".into());
        }
        match what {
            Record::Screen => {}
            Record::Window => args.extend(["--window".into(), active(list)?.to_string()]),
            Record::Region => args.push("--region".into()),
        }
        running(closed)?;
        // An older sibling only reports status. No capture request is sent
        // until this exact process has acknowledged the menu protocol.
        let mut child = recorder()?.args(recording::MENU).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().map_err(|_| RECORD)?;
        let sent = request_recording(child.stdout.as_mut().unwrap(), child.stdin.take().unwrap(), &args, closed);
        let result = child.wait_with_output().map_err(|_| RECORD)?;
        sent?;
        if result.status.code() == Some(recording::SETTINGS_CHANGED) {
            return Err(recording::CHANGED);
        }
        if !result.status.success() {
            return Err("Recording failed.");
        }
        // Cancelling the region picker produces no receipt.
        Ok(!result.stdout.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn sample(folder: &Path) -> Picture {
        let path = folder.join("sample.png");
        let image = image::RgbaImage::from_pixel(8, 6, image::Rgba([30, 40, 50, 255]));
        image.save(&path).unwrap();
        Picture::read(&path).unwrap()
    }

    #[test]
    fn menu_recording_waits_for_the_matching_sibling() {
        let mut request = Vec::new();
        let args = recording::menu_args(&Default::default()).unwrap();
        let open = AtomicBool::new(false);
        for status in ["null\n", "{\"pid\":123,\"started\":999}", "Olo Screenshot menu 2\n"] {
            assert!(request_recording(status.as_bytes(), &mut request, &args, &open).is_err());
            assert!(request.is_empty());
        }
        assert!(request_recording(recording::MENU_READY.as_slice(), &mut request, &args, &AtomicBool::new(true)).is_err());
        assert!(request.is_empty());
        request_recording(recording::MENU_READY.as_slice(), &mut request, &args, &open).unwrap();
        assert_eq!(serde_json::from_slice::<Vec<String>>(&request).unwrap(), args);
    }

    #[test]
    fn menu_recording_controls_never_retarget_a_later_recording() {
        let shown = Going {
            pid: 1245,
            start: 1200,
            path: "sample.mp4".into(),
            started: 120,
            paused: false,
            recording: true,
            what: "display".into(),
            recorded_ms: 12,
            as_of: 125,
            args: Vec::new(),
            output: None,
        };
        for (command, signal, paused) in [("pause", libc::SIGUSR1, false), ("resume", libc::SIGUSR2, true), ("stop", libc::SIGTERM, false)] {
            let old = Going { paused, ..shown.clone() };
            let advanced = Going { recorded_ms: 1500, ..old.clone() };
            let mut sent = Vec::new();
            send_control(command, &old, Some(&advanced), |s| {
                sent.push(s);
                Ok(true)
            })
            .unwrap();
            assert_eq!(sent, [signal]);
            for current in [
                None,
                Some(Going { pid: 7777, ..old.clone() }),
                Some(Going { start: 1300, ..old.clone() }),
                Some(Going { path: "later.mp4".into(), ..old.clone() }),
                Some(Going { started: 500, ..old.clone() }),
                Some(Going { paused: !paused, ..old.clone() }),
            ] {
                assert!(send_control(command, &old, current.as_ref(), |_| panic!("a different recording received the command")).is_err());
            }
            // The original process exited after the status check. There is
            // no second lookup or attempt on its successor.
            assert!(send_control(command, &old, Some(&old), |_| Ok(false)).is_err());
        }
    }

    #[test]
    fn revoking_preview_while_notifications_wait_stops_the_capture_request() {
        use std::{
            io::{BufRead, BufReader},
            os::unix::net::{UnixListener, UnixStream},
        };

        let mut scratch = None;
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::with_limit("capture-", 107 - "/desktop".len())).path();
            child
                .env_clear()
                .env("HOME", home)
                .env("TMPDIR", home)
                .env("XDG_RUNTIME_DIR", home)
                .env("OLO_SOCKET", home.join("desktop"))
                .env("OLO_POOL_PORT", "0")
                .env("OLO_POOL_PROXY_PORT", "0")
                .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", home.join("bus").display()));
        })
        .is_some()
        {
            return;
        }

        fn accept(listener: &UnixListener) -> UnixStream {
            let until = Instant::now() + Duration::from_secs(10);
            listener.set_nonblocking(true).unwrap();
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                        return stream;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < until, "no connection to {:?}", listener.local_addr());
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(e) => panic!("{e}"),
                }
            }
        }

        let home = olo_protocol::runtime_dir();
        let desktop = UnixListener::bind(home.join("desktop")).unwrap();
        let notifications = UnixListener::bind(home.join("bus")).unwrap();
        let access = RememberedAccess::open(&home, "test", "capture", "example");
        access.remember(PREVIEW, PREVIEW_LABEL).unwrap();
        let picture = sample(&home);

        for revoke in [false, true] {
            let current = access.clone();
            let epoch = current.epoch(PREVIEW);
            let worker = std::thread::spawn(move || take(36, Settings::default(), &AtomicBool::new(false), &current, epoch).map(|p| p.image.dimensions()));
            let mut client = BufReader::new(accept(&desktop));
            let mut line = String::new();
            client.read_line(&mut line).unwrap();
            assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), Request::ListWindows);
            let owner = serde_json::json!({
                "id": 9, "surface": 36, "app_id": "test", "title": "Capture", "pid": std::process::id(),
                "workspace": 0, "minimized": false, "focused": false
            });
            let reply = Reply::Windows { windows: vec![serde_json::from_value(owner).unwrap()] };
            writeln!(client.get_mut(), "{}", serde_json::to_string(&reply).unwrap()).unwrap();

            // Hold the bus handshake until the permission changes. A missing
            // notification service alone should still let the user take a picture.
            let mut bus = accept(&notifications);
            let mut greeting = [0; 5];
            bus.read_exact(&mut greeting).unwrap();
            assert_eq!(&greeting, b"\0AUTH");
            if revoke {
                access.revoke(PREVIEW).unwrap();
            }
            drop(bus);

            line.clear();
            client.read_line(&mut line).unwrap();
            if revoke {
                assert!(line.is_empty(), "app_server got a request after revocation: {line}");
                assert_eq!(worker.join().unwrap(), Err("Canceled"));
            } else {
                let Request::Screenshot { path, .. } = serde_json::from_str(&line).unwrap() else { panic!("expected a screenshot request") };
                assert!(Path::new(&path).starts_with(&home));
                fs::write(path, &picture.png).unwrap();
                writeln!(client.get_mut(), "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
                assert_eq!(worker.join().unwrap(), Ok(picture.image.dimensions()));
            }
        }
    }

    #[test]
    fn only_the_exact_window_steps_aside_and_a_window_request_never_falls_back_to_the_screen() {
        let me = std::process::id() as i32;
        let mut owner: WindowInfo = serde_json::from_value(serde_json::json!({
            "id": 9, "surface": 36, "app_id": "test", "title": "Capture", "pid": me,
            "workspace": 0, "minimized": false, "focused": true
        }))
        .unwrap();
        assert!(mine(&owner, 36));
        assert!(!mine(&owner, 0));
        assert!(!mine(&owner, 37));
        assert!(active(std::slice::from_ref(&owner)).is_err());
        owner.pid = Some(me ^ 1);
        assert!(!mine(&owner, 36));
        assert_eq!(active(std::slice::from_ref(&owner)), Ok(9));
        assert!(active(&[owner.clone(), owner.clone()]).is_err());
        owner.minimized = true;
        assert!(active(&[owner]).is_err());
        assert!(active(&[]).is_err());
    }

    #[test]
    fn all_five_formats_write_the_approved_leaf_and_keep_the_native_receipt() {
        let dir = crate::test_dir::new("otalk-capture-");
        let folder = Folder::open(dir.path().to_owned()).unwrap();
        let picture = sample(dir.path());
        let closed = AtomicBool::new(false);
        for format in Format::ALL {
            let dest = Destination::open(folder.clone(), "First.png", format).unwrap();
            assert!(dest.question().is_none());
            let id = dest.write(&picture, &closed).unwrap();
            let path = dir.path().join(format!("First.{}", format.extension()));
            assert!(id.still_at(&path));
            assert_eq!(image::image_dimensions(&path).unwrap(), picture.image.dimensions());
            assert!(dest.write(&picture, &closed).is_err(), "A proposed new name was taken.");
            let replace = Destination::open(folder.clone(), "First", format).unwrap();
            assert!(replace.question().is_some());
            assert!(replace.write(&picture, &closed).unwrap().still_at(&path));
            assert!(!id.still_at(&path));
        }
    }

    #[test]
    fn changed_folders_stale_files_and_links_refuse_the_save() {
        let dir = crate::test_dir::new("otalk-destination-");
        let picture = sample(dir.path());
        let path = dir.path().join("Pictures");
        fs::create_dir(&path).unwrap();
        let folder = Folder::open(path.clone()).unwrap();
        let file = path.join("Picture.png");
        let closed = AtomicBool::new(false);
        fs::write(&file, b"old").unwrap();
        let approved = Destination::open(folder.clone(), "Picture", Format::Png).unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o444)).unwrap();
        assert!(Destination::open(folder.clone(), "Picture", Format::Png).is_err());
        assert!(approved.write(&picture, &closed).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"old");
        fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
        let dest = Destination::open(folder.clone(), "Picture", Format::Png).unwrap();
        fs::write(&file, b"changed by someone else").unwrap();
        assert!(dest.write(&picture, &closed).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"changed by someone else");
        symlink(&file, path.join("Link.png")).unwrap();
        assert!(Destination::open(folder.clone(), "Link", Format::Png).is_err());
        let dest = Destination::open(folder.clone(), "New", Format::Png).unwrap();
        fs::rename(&path, dir.path().join("Moved")).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(Destination::open(folder, "New", Format::Png).is_err());
        assert!(dest.write(&picture, &closed).is_err());
        assert!(!path.join("New.png").exists());
        assert!(!dir.path().join("Moved/New.png").exists());
    }

    #[test]
    fn the_filename_limit_counts_utf8_and_the_actual_image_extension() {
        for format in Format::ALL {
            let count = 255 - 1 - format.extension().len();
            let stem = "x".repeat(count);
            assert_eq!(leaf(&stem, format).unwrap(), format!("{stem}.{}", format.extension()));
            assert_eq!(leaf(&format!("{stem}x"), format), Err(NameIssue::Long));
        }
        let name = format!("{}ab", "鳥".repeat(83));
        assert_eq!(leaf(&name, Format::Png).unwrap().len(), 255);
        assert_eq!(leaf(&"鳥".repeat(84), Format::Png), Err(NameIssue::Long));
        assert_eq!(leaf(&"🦆".repeat(63), Format::Png), Err(NameIssue::Long));
    }

    #[test]
    fn switching_format_replaces_the_extension_before_checking_the_limit() {
        let stem = "x".repeat(251);
        let input = format!("{stem}.JPG");
        assert_eq!(leaf(&input, Format::Png).unwrap(), format!("{stem}.png"));
        assert_eq!(leaf(&input, Format::WebP), Err(NameIssue::Long));
        assert_eq!(leaf(&input, Format::Tiff), Err(NameIssue::Long));
        assert_eq!(leaf(&input, Format::Jpeg).unwrap(), format!("{stem}.jpg"));
        assert_eq!(leaf(&format!("{stem}.jpeg"), Format::Png), Err(NameIssue::Long));
        assert_eq!(leaf("  Snow.jpeg  ", Format::WebP).unwrap(), "Snow.webp");
        assert_eq!(leaf("Snow.notes", Format::Bmp).unwrap(), "Snow.notes.bmp");
    }

    #[test]
    fn filename_errors_distinguish_empty_names_paths_and_control_characters() {
        for input in ["", " ", "\t\n"] {
            assert_eq!(leaf(input, Format::Png), Err(NameIssue::Empty));
        }
        for input in [".", " .. ", ".draft", "north/south"] {
            assert_eq!(leaf(input, Format::Png), Err(NameIssue::Invalid));
        }
        for input in ["A\0B", "A\nB", "A\tB", "A\u{7f}B"] {
            assert_eq!(leaf(input, Format::Png), Err(NameIssue::Control));
        }
    }

    #[test]
    fn a_filename_cannot_pick_another_folder_and_close_aborts_an_unstarted_save() {
        for name in ["", " ", ".", "..", "/", "../here", "/absolute", "a/b", "a\0b", "a\nb", ".hidden", &"x".repeat(252)] {
            assert!(leaf(name, Format::Png).is_err(), "{name:?}");
        }
        assert_eq!(leaf("café123.JPG", Format::WebP).unwrap(), "café123.webp");
        let dir = crate::test_dir::new("otalk-closed-");
        let picture = sample(dir.path());
        let folder = Folder::open(dir.path().to_owned()).unwrap();
        let dest = Destination::open(folder, "New", Format::Png).unwrap();
        assert!(dest.write(&picture, &AtomicBool::new(true)).is_err());
        assert!(!dir.path().join("New.png").exists());
    }
}
