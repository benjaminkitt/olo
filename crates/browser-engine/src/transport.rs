use crate::{Action, Backend, Change, Command, Event, Launch, package, private::Private, wire};
use rustix::net::{self, Shutdown};
use std::{
    collections::VecDeque,
    io,
    os::fd::{AsFd as _, OwnedFd},
    process::{Command as Process, ExitStatus, Stdio},
    sync::{Arc, Condvar, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

/// Frame releases and answers to the engine must survive a burst of input.
const CAPACITY: usize = 256;
const RESERVED: usize = 32;

fn required_reply(action: &Action) -> bool {
    matches!(action, Action::VideoGrant { .. } | Action::Files { drop_at: None, .. } | Action::Passwords { .. } | Action::PasskeyChoice { .. } | Action::Pin { .. })
}

#[derive(Default)]
struct Pending {
    queue: VecDeque<Command>,
    starting: Option<OwnedFd>,
    closed: bool,
}

#[derive(Default)]
struct Outbox {
    state: Mutex<Pending>,
    available: Condvar,
}

impl Outbox {
    fn put(&self, command: Command) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        // One pending theme serves the whole engine. Even during a burst of
        // input, its next view should open with the current colours.
        if matches!(command.action, Action::Theme(_))
            && let Some(pending) = state.queue.iter_mut().find(|item| matches!(item.action, Action::Theme(_)))
        {
            *pending = command;
            return Ok(());
        }
        // If Open is still waiting on package verification, the page
        // has no renderer. Don't fetch its URL after the tab has gone.
        if matches!(command.action, Action::Destroy)
            && command.view == 0
            && command.id.is_some()
            && state.queue.iter().any(|item| item.id == command.id && matches!(item.action, Action::Open { related: None, .. }))
        {
            state.queue.retain(|item| item.id != command.id);
            return Ok(());
        }
        if let Some(last) = state.queue.back_mut()
            && last.id == command.id
            && last.view == command.view
            && match (&last.action, &command.action) {
                (Action::Pointer(a), Action::Pointer(b)) => a.kind == 2 && b.kind == 2 && a.buttons == b.buttons && a.modifiers == b.modifiers,
                (Action::Resize(_), Action::Resize(_)) => true,
                _ => false,
            }
        {
            *last = command;
            return Ok(());
        }
        let limit = match command.action {
            Action::Theme(_) => CAPACITY + RESERVED + 1,
            Action::Release { .. } => CAPACITY + RESERVED,
            ref action if required_reply(action) => CAPACITY + RESERVED,
            _ => CAPACITY,
        };
        if state.queue.len() >= limit {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        state.queue.push_back(command);
        self.available.notify_one();
        Ok(())
    }

    fn take(&self) -> Option<Command> {
        let state = self.state.lock().unwrap();
        let mut state = self.available.wait_while(state, |s| s.queue.is_empty() && !s.closed).unwrap();
        state.queue.pop_front()
    }

    // Until Ready, there is no sender thread to shut down the socket.
    // Closing Browser must also release a worker stuck in initialization.
    fn ready(&self, socket: &OwnedFd) -> io::Result<Event> {
        {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return Err(io::ErrorKind::Interrupted.into());
            }
            state.starting = Some(socket.try_clone()?);
        }
        let result = initial_event(socket);
        self.state.lock().unwrap().starting = None;
        result
    }

    fn finish(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        if let Some(socket) = state.starting.take() {
            let _ = net::shutdown(socket, Shutdown::Both);
        }
        self.available.notify_all();
    }
}

fn initial_event(socket: &OwnedFd) -> io::Result<Event> {
    // Ready fits one packet. A driver probe has a ten-second budget
    // before the Hub starts, then the Hub has its own four-second probe.
    net::sockopt::set_socket_timeout(socket, net::sockopt::Timeout::Recv, Some(Duration::from_secs(30)))?;
    let mut buffer = Zeroizing::new(vec![0; wire::LIMIT]);
    let (body, files) = wire::receive(socket, &mut buffer)?;
    net::sockopt::set_socket_timeout(socket, net::sockopt::Timeout::Recv, None)?;
    let event: Event = serde_json::from_slice(body)?;
    if !matches!(event.change, Change::Ready { .. } | Change::GpuUnsupported) || !files.is_empty() || event.id.is_some() || event.view != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(event)
}

/// One credit per accepted page frame. The compositor can reuse its storage
/// only once Stage has let it go and another frame has taken its place.
pub struct Lease {
    outbox: Weak<Outbox>,
    number: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(outbox) = self.outbox.upgrade()
            && outbox.put(Command { id: None, view: 0, request: 0, action: Action::Release { lease: self.number } }).is_err()
        {
            outbox.finish();
        }
    }
}

/// The first launch can check a signed package while the kit connects to
/// the display. Only the window that requested the check can use it.
pub struct Verification {
    root: std::path::PathBuf,
    events: std::sync::mpsc::Receiver<Check>,
}

type Marker = thread::JoinHandle<io::Result<package::ProfileMarker>>;

enum Check {
    Progress(u64, u64),
    Finished(io::Result<package::Installation>, Option<Marker>),
}

impl Verification {
    /// Pass the ordinary profile for an explicit URL. Private tabs only
    /// acquire a directory after the worker has reserved their resources.
    pub fn begin(root: std::path::PathBuf, mut profile: Option<std::path::PathBuf>) -> io::Result<Self> {
        let (report, events) = std::sync::mpsc::channel();
        let path = root.clone();
        thread::Builder::new().name("Browser package".into()).spawn(move || {
            let mut reported = None;
            let mut marker = None;
            let result = package::Installation::for_browser(&path, |done, total| {
                // The first update follows signature and version checks.
                // Overlap the first file sync with reading the signed files.
                if let Some(profile) = profile.take()
                    && package::ProfileMarker::missing(&profile).unwrap_or(false)
                {
                    marker = thread::Builder::new().name("Browser profile".into()).spawn(move || package::ProfileMarker::stage(&profile)).ok();
                }
                // At most one event per percent. Closing the tab disconnects
                // the receiver and stops the read even before the first draw.
                let percent = done.saturating_mul(100) / total.max(1);
                reported.replace(percent) == Some(percent) || report.send(Check::Progress(done, total)).is_ok()
            });
            let _ = report.send(Check::Finished(result, marker));
        })?;
        Ok(Self { root, events })
    }

    fn finish(self, mut progress: impl FnMut(u64, u64) -> bool) -> io::Result<(package::Installation, Option<Marker>)> {
        loop {
            match self.events.recv() {
                Ok(Check::Finished(result, marker)) => return result.map(|set| (set, marker)),
                Ok(Check::Progress(done, total)) => {
                    if !progress(done, total) {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                }
                Err(_) => return Err(io::Error::other("Browser package check stopped")),
            }
        }
    }
}

/// Browser can offer different recovery steps for a missing adapter,
/// a damaged installation and an engine that exited after startup.
#[derive(Debug)]
pub enum Failure {
    Missing,
    Verification(io::Error),
    Exited(ExitStatus),
    Other(io::Error),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Other(error)
    }
}

/// One of these per profile. Dropping the owner closes the worker's socket,
/// including when an upgrade replaces the kit process.
pub struct Engine {
    outbox: Arc<Outbox>,
}

impl Engine {
    pub fn start(
        options: Launch,
        check: Option<Verification>,
        attach: impl FnOnce(u32) -> io::Result<u32> + Send + 'static,
        mut deliver: impl FnMut(Event) -> bool + Send + 'static,
    ) -> io::Result<Self> {
        let outbox = Arc::new(Outbox::default());
        let pending = outbox.clone();
        thread::Builder::new().name("Browser events".into()).spawn(move || {
            let result = run(options, check, attach, &pending, &mut deliver);
            pending.finish();
            if let Err(error) = result {
                deliver(Event { id: None, view: 0, change: Change::Lost(error) });
            }
        })?;
        Ok(Self { outbox })
    }

    pub fn send(&self, command: Command) -> io::Result<()> {
        let invalid = match &command.action {
            Action::Open { url, .. } | Action::Navigate { url } | Action::Print { url, .. } => url.len() > crate::MAX_ADDRESS,
            Action::ReplaceSpelling { guess } => guess.len() > crate::MAX_SPELLING_GUESS,
            Action::ClearSiteData { origin } | Action::SetShield { origin, .. } | Action::ResetPermissions { origin } => origin.is_empty() || origin.len() > 270,
            Action::RevokePermission { origin, name } | Action::BlockPermission { origin, name } => origin.is_empty() || origin.len() > 270 || name.len() > 128,
            _ => false,
        };
        if invalid {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let required = required_reply(&command.action);
        let result = self.outbox.put(command);
        if required && result.is_err() {
            // After even the reserve fills, a dropped answer can strand a
            // decoder grant, an upload or a sign-in until the worker exits.
            self.outbox.finish();
        }
        result
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.outbox.finish();
    }
}

fn download_folder() -> Option<std::path::PathBuf> {
    use std::os::unix::fs::DirBuilderExt as _;
    let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
    let folder = olo_xdg::user_dir("DOWNLOAD").unwrap_or_else(|| home.join("Downloads"));
    if !folder.is_absolute() {
        return None;
    }
    // A read-only home must still be able to browse. The engine reports an
    // inaccessible destination to the window when a save is attempted.
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&folder);
    Some(folder)
}

fn run(mut launch: Launch, check: Option<Verification>, attach: impl FnOnce(u32) -> io::Result<u32>, outbox: &Arc<Outbox>, deliver: &mut dyn FnMut(Event) -> bool) -> Result<(), Failure> {
    let mut last = Instant::now();
    let mut shown = None;
    let progress = |done: u64, total: u64| {
        if outbox.state.lock().unwrap().closed {
            return false;
        }
        let percent = (done.saturating_mul(100) / total.max(1)).min(100) as u8;
        if shown != Some(percent) && last.elapsed() >= Duration::from_millis(150) {
            last = Instant::now();
            shown = Some(percent);
            return deliver(Event { id: None, view: 0, change: Change::Checking(percent) });
        }
        true
    };
    let (set, marker) = match check {
        Some(check) if check.root == launch.root => check.finish(progress),
        _ => package::Installation::for_browser(&launch.root, progress).map(|set| (set, None)),
    }
    .map_err(Failure::Verification)?;
    set.require_backend(launch.backend).map_err(|error| match error.kind() {
        io::ErrorKind::Unsupported => Failure::Missing,
        _ => Failure::Verification(error),
    })?;
    if let Some(task) = marker
        && !launch.private
    {
        let file = task.join().map_err(|_| io::Error::other("Browser profile setup stopped"))??;
        file.publish(&launch.profile)?;
    }
    if shown.is_some_and(|p| p < 100) && !deliver(Event { id: None, view: 0, change: Change::Checking(100) }) {
        return Ok(());
    }
    launch.root.clone_from(&set.root);

    let private = Private::prepare(launch.private)?;
    if let Some(dir) = &private {
        launch.profile = dir.path().join("Profile");
    }
    let (parent, child_socket) = wire::pair()?;
    let mut process = Process::new(launch.root.join(launch.backend.worker()));
    // Keep app control sockets, agents, desktop sign-ins and build settings
    // out of the engine and its children.
    process.env_clear();
    if launch.agent {
        process.env("OLO_BROWSER_MASK_FIELDS", "1");
    }
    if launch.backend == Backend::Ladybird {
        // Every site can have a separate renderer. Bound its long-lived helper
        // threads as well as the decoder pool. Both counts include the caller.
        let cores = thread::available_parallelism().map_or(1, usize::from);
        process.env("LIBGC_MARKER_THREADS", cores.min(2).to_string());
        process.env("LIBWEB_STYLE_THREADS", (cores * 3 / 4).clamp(1, 3).to_string());
    }
    // The private test desktop can exercise Ladybird's file broker. Its
    // diagnostics include paths, so keep them out of the desktop log.
    #[cfg(debug_assertions)]
    if launch.backend == Backend::Ladybird
        && private.is_none()
        && std::env::var_os("OLO_SCREEN").is_none()
        && std::env::var("OLO_TEST_DESKTOP").as_deref() == Ok("br")
        && std::env::var_os("OLO_TEST_DESKTOP_ID").is_some_and(|id| !id.is_empty())
        && std::env::var("OLO_BROWSER_TEST_FILES").as_deref() == Ok("broker")
    {
        process.env("LADYBIRD_SANDBOX_DEBUG", "1").stderr(Stdio::null()).stdout(Stdio::null());
    }
    #[cfg(any(debug_assertions, feature = "development"))]
    if private.is_none() {
        if std::env::var("OLO_TEST_DESKTOP").as_deref() == Ok("br") && std::env::var("OLO_BROWSER_TEST_MEMORY_TIMER").as_deref() == Ok("1") {
            process.env("OLO_BROWSER_TEST_MEMORY_TIMER", "1");
        }
        for name in ["OLO_BROWSER_MEDIA_TRACE", "LIBGC_LOG_LEVEL", "OLO_BROWSER_SYNTHETIC_INPUTS"] {
            if let Some(value) = std::env::var_os(name) {
                process.env(name, value);
            }
        }
    }
    for name in [
        "PATH",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TZ",
        "HOME",
        "XDG_RUNTIME_DIR",
        "XDG_DATA_DIRS",
        "XDG_CONFIG_DIRS",
        "XDG_DATA_HOME",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "TMPDIR",
        "PULSE_SERVER",
        "PIPEWIRE_REMOTE",
        "FONTCONFIG_FILE",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
    ] {
        if let Some(value) = std::env::var_os(name) {
            process.env(name, value);
        }
    }
    // An explicit save in a private window must survive the temporary profile.
    // Resolve the user's folder before replacing HOME for the worker.
    if let Some(folder) = download_folder() {
        process.env("XDG_DOWNLOAD_DIR", folder);
    }
    if let Some(dir) = &private {
        process.env("XDG_RUNTIME_DIR", olo_xdg::runtime_dir()).stderr(Stdio::null());
        for name in ["HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "TMPDIR"] {
            process.env(name, dir.path());
        }
    }
    // Chromium puts a Unix socket under TMPDIR. Even a short runtime
    // directory plus our random private name can exceed sun_path. Keep
    // all temporary files in the leased directory, using a short spelling.
    // Chromium rejects even read-only file handles under /run and the
    // user's cache. TMPDIR can point at either. Give ordinary workers
    // a private disk directory outside those trees. Private windows
    // continue to keep all their files in the leased runtime directory.
    let scratch = (launch.backend == Backend::Chromium && private.is_none())
        .then(|| {
            let mut scratch = tempfile::Builder::new();
            scratch.prefix("olo-chromium-");
            scratch.tempdir_in("/var/tmp").or_else(|_| scratch.tempdir_in("/tmp"))
        })
        .transpose()?;
    if launch.backend == Backend::Chromium {
        if launch.gpu.is_some() && !launch.modifiers.is_empty() {
            for name in ["WAYLAND_DISPLAY", "__EGL_VENDOR_LIBRARY_FILENAMES", "__EGL_VENDOR_LIBRARY_DIRS"] {
                if let Some(value) = std::env::var_os(name) {
                    process.env(name, value);
                }
            }
        }
        let directory = private.as_ref().map(Private::path).or_else(|| scratch.as_ref().map(tempfile::TempDir::path)).unwrap();
        process.current_dir(directory).env("TMPDIR", "/proc/self/cwd");
    }
    if outbox.state.lock().unwrap().closed {
        return Ok(());
    }
    let mut child = process.stdin(Stdio::from(child_socket)).stdout(Stdio::null()).spawn()?;
    drop(process);
    let mut announced = false;
    let result = attach(child.id()).and_then(|page_limit_mib| {
        launch.memory_limit_mib = page_limit_mib;
        let lease = private.as_ref().map(Private::lease);
        wire::send(&parent, &serde_json::to_vec(&launch)?, lease.as_slice())?;
        let event = outbox.ready(&parent)?;
        announced = true;
        // Browser explains a missing GPU feature or a failed GPU startup.
        // Only an engine in the requested mode can receive page commands.
        let ready = matches!(event.change, Change::Ready { gpu, .. } if gpu != launch.modifiers.is_empty());
        if !deliver(event) {
            return Ok(());
        }
        if !ready {
            return Err(io::ErrorKind::InvalidData.into());
        }
        exchange(&parent, outbox, deliver)
    });
    let _ = net::shutdown(&parent, Shutdown::Both);
    if announced {
        outbox.finish();
    } else if outbox.state.lock().unwrap().closed || result.as_ref().is_err_and(|e| matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::InvalidData)) {
        let _ = child.kill();
    }
    let exit = child.wait()?;
    drop(scratch);
    // When the receiver stopped the run it already handled the final
    // event. Do not replace that error with the worker's exit status.
    if result.is_err() && !exit.success() {
        return Err(Failure::Exited(exit));
    }
    result.map_err(Failure::Other)
}

fn exchange(parent: &OwnedFd, outbox: &Arc<Outbox>, deliver: &mut dyn FnMut(Event) -> bool) -> io::Result<()> {
    let sender = parent.try_clone()?;
    let pending = outbox.clone();
    thread::Builder::new().name("Browser input".into()).spawn(move || {
        'commands: while let Some(command) = pending.take() {
            if let Action::Theme(theme) = &command.action {
                // A host is at most 270 ASCII bytes. Even escaped, 128
                // fit a packet. Only the final theme changes the engine.
                for hosts in theme.exceptions.chunks(128) {
                    let packet = serde_json::json!({"type":"theme_sites", "hosts":hosts});
                    if wire::send(&sender, &Zeroizing::new(packet.to_string().into_bytes()), &[]).is_err() {
                        break 'commands;
                    }
                }
            }
            let Ok(bytes) = serde_json::to_vec(&command) else { break };
            let descriptors = match &command.action {
                Action::Print { output, .. } => vec![output.as_fd()],
                Action::ChooseDisplay { remote, .. } => vec![remote.as_fd()],
                Action::Files { handles, .. } => handles.iter().map(|f| f.as_fd()).collect::<Vec<_>>(),
                _ => Vec::new(),
            };
            // JSON escaping can put a single request over the packet
            // limit. No bytes were sent, so the next tab can still write.
            if let Err(error) = wire::send(&sender, &Zeroizing::new(bytes), &descriptors)
                && error.kind() != io::ErrorKind::InvalidInput
            {
                break;
            }
        }
        let _ = net::shutdown(&sender, Shutdown::Write);
    })?;
    let mut buffer = Zeroizing::new(vec![0; wire::LIMIT]);
    loop {
        let (mut event, files) = wire::event(parent, &mut buffer)?;
        if let Change::Frame(frame) = &mut event.change {
            if frame.planes.len() != files.len() || files.is_empty() || frame.lease == 0 || event.id.is_none() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            frame.files = files;
            frame.credit = Some(Lease { outbox: Arc::downgrade(outbox), number: frame.lease });
        } else if !files.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if !matches!(event.change, Change::Other) && !deliver(event) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_input_burst_cannot_leave_the_site_waiting_for_a_picker_or_passwords() {
        let (local, peer) = wire::pair().unwrap();
        let engine = Engine { outbox: Arc::default() };
        let send = |action| engine.send(Command { id: None, view: 1, request: 72, action });
        for _ in 0..CAPACITY {
            send(Action::Back).unwrap();
        }
        assert_eq!(send(Action::Back).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        send(Action::Files { drop_at: None, handles: vec![], names: vec![] }).unwrap();
        send(Action::Passwords { payload: Zeroizing::default() }).unwrap();
        engine.outbox.finish();
        let worker = thread::spawn(move || exchange(&local, &engine.outbox, &mut |_| true));
        let mut data = vec![0; wire::LIMIT];
        for _ in 0..CAPACITY {
            wire::receive(&peer, &mut data).unwrap();
        }
        for answer in ["files", "passwords"] {
            let (packet, _) = wire::receive(&peer, &mut data).unwrap();
            let reply: serde_json::Value = serde_json::from_slice(packet).unwrap();
            assert_eq!(reply["type"], answer);
            assert_eq!(reply["request"], 72);
        }
        drop(peer);
        worker.join().unwrap().unwrap_err();
    }

    #[test]
    fn a_worker_can_report_missing_gpu_support_before_ready() {
        let (socket, worker) = wire::pair().unwrap();
        let outbox = Outbox::default();
        wire::send(&worker, br#"{"type":"gpu_unsupported"}"#, &[]).unwrap();
        assert!(matches!(outbox.ready(&socket).unwrap().change, Change::GpuUnsupported));
        wire::send(&worker, br#"{"type":"fallback"}"#, &[]).unwrap();
        assert!(matches!(outbox.ready(&socket), Err(error) if error.kind() == io::ErrorKind::InvalidData));
    }

    #[test]
    fn closing_browser_interrupts_an_engine_that_has_not_announced_itself() {
        let (socket, _held) = wire::pair().unwrap();
        let engine = Engine { outbox: Arc::default() };
        let pending = engine.outbox.clone();
        let (done, reply) = std::sync::mpsc::channel();
        thread::spawn(move || done.send(pending.ready(&socket).is_err()).unwrap());
        drop(engine);
        assert!(reply.recv_timeout(Duration::from_secs(3)).unwrap());
    }

    #[test]
    fn one_bad_request_leaves_the_next_tab_connected() {
        let (local, peer) = wire::pair().unwrap();
        let engine = Engine { outbox: Arc::default() };
        let send = |view, action| engine.send(Command { id: None, view, request: 1, action });
        let error = send(1, Action::Navigate { url: "x".repeat(wire::LIMIT) }).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        // Each record separator needs six bytes in JSON.
        send(1, Action::Clipboard { text: "\u{1e}".repeat(wire::LIMIT / 6) }).unwrap();
        send(2, Action::Back).unwrap();
        engine.outbox.finish();
        let worker = thread::spawn(move || exchange(&local, &engine.outbox, &mut |_| true));
        let mut data = vec![0; wire::LIMIT];
        let (packet, _) = wire::receive(&peer, &mut data).unwrap();
        let message: serde_json::Value = serde_json::from_slice(packet).unwrap();
        assert_eq!(message["view"], 2);
        assert_eq!(message["type"], "back");
        drop(peer);
        worker.join().unwrap().unwrap_err();
    }
}
