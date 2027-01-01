//! The link to app_server: a watcher thread that keeps our copy of the
//! settings and outputs current, and a writer thread that sends changes
//! (only the newest settings matter, so a slider drag sends a handful of
//! requests, not one per frame).

use std::{
    io::ErrorKind,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{Sender, channel},
    },
    time::{Duration, Instant},
};

use olo_kit::{Messenger, Proxy, undo::Purpose};
use olo_protocol::{Client, ClientError, Event, EventKind, ModePreview, OutputConfig, OutputEdit, Reply, Request, Settings};

use crate::{Msg, PanelMsg};

pub const OTALK_IN_USE: &str = "Close all OTalk windows before turning off OTalk.";

/// Several choices can share a question. The writer records the last
/// one accepted, including an answer received after the panel closes.
pub(super) type Preview = Arc<Mutex<Option<(OutputConfig, Option<ModePreview>)>>>;

// An upgrade waits for replies already on their way, never for the
// person to answer an open confirmation.
static ANSWERING: AtomicUsize = AtomicUsize::new(0);

struct Answer {
    target: crate::display::Decision,
    preview: Preview,
    until: Instant,
    _pending: Sender<()>,
}

enum Out {
    Settings { before: Box<Settings>, settings: Box<Settings>, purpose: Purpose, edit: u64 },
    ReadSettings,
    Output { name: String, attachment: Option<[u8; 16]>, config: OutputConfig, token: Option<(Preview, Instant)>, refresh_only: bool, source: Option<[u8; 16]> },
    Answer(Answer),
    Caffeinated(bool),
    Mode(olo_protocol::power_mode::Mode),
    Brightness(String, Option<[u8; 16]>, f32),
    KeyboardBacklight(f32),
    StartScreenSaver,
    Identify,
    RecordShortcut(bool),
    LoadKeyboardLayout,
}

type Change = (Out, Option<Messenger<PanelMsg>>);

/// Clones send through the same writer.
#[derive(Clone)]
pub struct Server {
    tx: Sender<Change>,
    pane: Option<Messenger<PanelMsg>>,
    /// The most recent edit a panel queued, including edits the writer
    /// has yet to send.
    edits: Arc<AtomicU64>,
    /// The keys app_server recorded for a shortcut (see `record_shortcut`).
    recorded: Recorded,
}

type Recorded = Arc<olo_sync::Mutex<Option<Option<String>>>>;

impl Server {
    pub fn start(proxy: Proxy) -> Server {
        olo_kit::upgrade_waits_while(|| ANSWERING.load(Ordering::Acquire) != 0);
        let server = Self::writer(proxy.clone(), Recorded::default());
        watch(proxy, server.clone());
        server
    }

    fn writer(proxy: Proxy, recorded: Recorded) -> Self {
        let (tx, rx) = channel::<Change>();
        std::thread::Builder::new()
            .name("prefs-writer".into())
            .spawn(move || {
                let mut client = None;
                let mut edit = 0;
                let mut write = |(out, pane): Change| {
                    if let Out::Settings { edit: n, .. } = &out {
                        edit = *n;
                    }
                    if let Some(refusal) = send(&mut client, out, &proxy, edit) {
                        if refusal.reason == olo_protocol::settings_edit::CHANGED {
                            let _ = send(&mut client, Out::ReadSettings, &proxy, edit);
                        }
                        let warning = Warning { refusal: Some(refusal), proxy: proxy.clone() };
                        if let Some(pane) = pane {
                            pane.send(PanelMsg::Refused(warning));
                        }
                    }
                };
                while let Ok(mut out) = rx.recv() {
                    // Collapse queued settings into the newest, but for
                    // each choice of a keyboard layout.
                    while let Ok(mut next) = rx.try_recv() {
                        if !supersedes(&next.0, &out.0) {
                            write(out);
                        } else if let (Out::Settings { before, .. }, Out::Settings { before: first, .. }) = (&mut next.0, out.0) {
                            // Compare the final slider position with the
                            // first one, even if it went all the way back.
                            *before = first;
                        }
                        out = next;
                    }
                    write(out);
                }
            })
            .expect("thread");
        Server { tx, recorded, pane: None, edits: Arc::default() }
    }

    pub fn for_pane(&self, pane: Messenger<PanelMsg>) -> Self {
        Self { pane: Some(pane), ..self.clone() }
    }

    fn queue(&self, out: Out) {
        let _ = self.tx.send((out, self.pane.clone()));
    }

    /// The panel tests use the real writer on a private connection.
    #[cfg(test)]
    pub(super) fn panel_writer() -> Option<(Self, std::os::unix::net::UnixListener)> {
        let home = test_dir::new("display-");
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |command| {
            command.env("HOME", home.path()).env(olo_protocol::SOCKET_ENV, home.path().join("server"));
        })
        .is_some()
        {
            return None;
        }
        let listener = std::os::unix::net::UnixListener::bind(olo_protocol::socket_path().unwrap()).unwrap();
        Some((Self::writer(Proxy::new(|_| {}), Recorded::default()), listener))
    }

    /// A link to nowhere: what it's asked to send is dropped (for the
    /// layout lint).
    #[cfg(test)]
    pub fn detached() -> Server {
        Server { tx: channel().0, pane: None, recorded: Recorded::default(), edits: Arc::default() }
    }

    /// `keys` come from app_server for the shortcut being recorded.
    #[cfg(test)]
    pub fn records(&self, keys: Option<&str>) {
        *self.recorded.lock().unwrap() = Some(keys.map(Into::into));
    }

    /// A link to the test: `sent` gets the settings, and None for
    /// `load_keyboard_layout`.
    #[cfg(test)]
    pub fn told_to(sent: Sender<Option<Settings>>) -> Server {
        let (tx, rx) = channel::<Change>();
        std::thread::spawn(move || {
            while let Ok((out, _)) = rx.recv() {
                let _ = match out {
                    Out::Settings { settings, .. } => sent.send(Some(*settings)),
                    Out::LoadKeyboardLayout => sent.send(None),
                    _ => Ok(()),
                };
            }
        });
        Server { tx, pane: None, recorded: Recorded::default(), edits: Arc::default() }
    }

    pub fn set_settings(&self, before: Settings, settings: Settings) {
        self.set_settings_for(before, settings, Purpose::Do);
    }

    pub fn set_settings_for(&self, mut before: Settings, settings: Settings, purpose: Purpose) {
        // An import leaves the running desktop's OTalk choice alone.
        if settings.otalk_enabled.is_none() {
            before.otalk_enabled = None;
        }
        let edit = self.edits.fetch_add(1, Ordering::Relaxed) + 1;
        self.queue(Out::Settings { before: Box::new(before), settings: Box::new(settings), purpose, edit });
    }

    pub fn latest_edit(&self) -> u64 {
        self.edits.load(Ordering::Relaxed)
    }

    /// Load the keyboard's layout again, as the settings have it.
    pub fn load_keyboard_layout(&self) {
        self.queue(Out::LoadKeyboardLayout);
    }

    pub fn configure_output(&self, name: &str, attachment: Option<[u8; 16]>, config: OutputConfig) {
        self.queue(Out::Output { name: name.to_owned(), attachment, config, token: None, refresh_only: false, source: None });
    }

    pub fn mirror_output(&self, name: &str, attachment: Option<[u8; 16]>, config: OutputConfig, source: Option<[u8; 16]>) {
        self.queue(Out::Output { name: name.to_owned(), attachment, config, token: None, refresh_only: false, source });
    }

    pub fn preview_output(&self, name: &str, attachment: Option<[u8; 16]>, config: OutputConfig, preview: Preview, refresh_only: bool) {
        let until = Instant::now() + Duration::from_secs(crate::display::KEEP_SECS);
        self.queue(Out::Output { name: name.to_owned(), attachment, config, token: Some((preview, until)), refresh_only, source: None });
    }

    pub(super) fn answer_preview(&self, target: crate::display::Decision, preview: Preview) {
        // Display may be the last window. Keep the app alive while the
        // writer delivers Keep or Revert, even if another change is ahead
        // of it. A stalled writer must not keep a windowless app alive.
        let until = Instant::now() + Duration::from_secs(3);
        let running = olo_kit::expect_window();
        let (pending, done) = channel();
        ANSWERING.fetch_add(1, Ordering::AcqRel);
        let finish = || {
            if ANSWERING.fetch_sub(1, Ordering::AcqRel) == 1 {
                olo_kit::upgrade_may_be_free();
            }
        };
        self.queue(Out::Answer(Answer { target, preview, until, _pending: pending }));
        if let Err(e) = std::thread::Builder::new().name("display-answer".into()).spawn(move || {
            let _ = done.recv_timeout(until.saturating_duration_since(Instant::now()));
            finish();
            drop(running);
        }) {
            finish();
            tracing::warn!("Waiting for the display choice: {e}");
        }
    }

    pub fn set_mode(&self, mode: olo_protocol::power_mode::Mode) {
        self.queue(Out::Mode(mode));
    }

    pub fn set_caffeinated(&self, on: bool) {
        self.queue(Out::Caffeinated(on));
    }

    /// Have app_server take the next keys typed as a shortcut; they come
    /// back through `take_recorded`.
    pub fn record_shortcut(&self, on: bool) {
        self.queue(Out::RecordShortcut(on));
    }

    /// The keys recorded since asked ("" for none), or None if it was
    /// cancelled; nothing yet: None.
    pub fn take_recorded(&self) -> Option<Option<String>> {
        self.recorded.lock().ok()?.take()
    }

    /// A display's brightness, by connector.
    pub fn set_output_brightness(&self, name: &str, attachment: Option<[u8; 16]>, level: f32) {
        self.queue(Out::Brightness(name.to_owned(), attachment, level));
    }

    pub fn set_keyboard_backlight(&self, level: f32) {
        self.queue(Out::KeyboardBacklight(level));
    }

    pub fn identify_outputs(&self) {
        self.queue(Out::Identify);
    }

    /// After any settings already queued, so it runs what is chosen.
    pub fn start_screen_saver(&self) {
        self.queue(Out::StartScreenSaver);
    }
}

/// Whether `next` makes `out` pointless to send. Settings with another
/// keyboard layout don't: app_server hears of every layout chosen. One it
/// couldn't load, chosen again after another, looks like no choice at all
/// where it never heard of the other. Preserve an OTalk switch and its
/// Undo or Redo so a refusal can restore the right command.
fn supersedes(next: &Out, out: &Out) -> bool {
    let layout = |s: &Settings| (s.keyboard.layout.clone(), s.keyboard.variant.clone(), s.keyboard.options.clone(), s.keyboard.layout_from_computer);
    match (out, next) {
        (Out::Settings { settings: a, purpose: pa, .. }, Out::Settings { before, settings: b, purpose: pb, .. }) => {
            a == before && a.otalk_enabled == b.otalk_enabled && pa == pb && layout(a) == layout(b)
        }
        (Out::ReadSettings, Out::ReadSettings) => true,
        (Out::KeyboardBacklight(_), Out::KeyboardBacklight(_)) => true,
        (Out::Brightness(a, aa, _), Out::Brightness(b, ba, _)) => a == b && aa == ba,
        _ => false,
    }
}

/// app_server's reason stays in its own words until the window shows it.
pub struct Refusal {
    pub reason: String,
    pub purpose: Purpose,
    pub output: Option<String>,
    pub preview: Option<Preview>,
}

impl Refusal {
    pub fn text(&self) -> String {
        let reason = self.reason.as_str();
        match reason {
            OTALK_IN_USE => return olo_kit::words::tr(OTALK_IN_USE).into(),
            olo_protocol::settings_edit::CHANGED => return olo_kit::words::tr(olo_protocol::settings_edit::CHANGED).into(),
            "This power mode is unavailable" => return olo_kit::words::tr("This power mode is unavailable.").into(),
            "The power service has stopped" => return olo_kit::words::tr("The power service has stopped.").into(),
            _ => {}
        }
        if let Some(name) = self.output.as_deref() {
            match reason {
                "not a DRM output" => return olo_kit::tr!("Olo can’t control display {} directly.", name),
                "no such screen" | "its CRTC is gone" | "its GPU is gone" => return olo_kit::tr!("Display {} is no longer available.", name),
                "this display can't vary its refresh rate" => return olo_kit::tr!("{} doesn’t support variable refresh rates.", name),
                "This display's resolution can't be changed." => return olo_kit::tr!("You can’t change the resolution of {}.", name),
                "the display doesn't offer that mode" | "the screen doesn't offer that mode" => return olo_kit::tr!("{} doesn’t support that display mode.", name),
                "this display's connector takes no HDR metadata" | "this display's connector has no BT.2020" => return olo_kit::tr!("This connection to {} doesn’t support HDR.", name),
                "no HDR metadata blob" => return olo_kit::tr!("Olo couldn’t set HDR on {}.", name),
                _ => {}
            }
            if reason.strip_suffix(" can't vary its refresh rate") == Some(name) {
                return olo_kit::tr!("{} doesn’t support variable refresh rates.", name);
            }
            if reason.strip_suffix(" is the only display on, so it can't be switched off") == Some(name) {
                return olo_kit::tr!("Turn on another display before switching off {}.", name);
            }
            if reason.strip_suffix(" couldn't be switched off, so it stays on") == Some(name) {
                return olo_kit::tr!("Olo couldn’t switch off {}. It’s still on.", name);
            }
            if reason.starts_with("could not restore display settings: ") {
                return olo_kit::tr!("Olo couldn’t restore the previous settings for {}. Check the display settings.", name);
            }
            if reason.strip_prefix("no output named ") == Some(name) {
                return olo_kit::tr!("Display {} is no longer available.", name);
            }
            if reason.strip_suffix("'s brightness can't be set from here") == Some(name) {
                return olo_kit::tr!("You can’t change the brightness of {} here.", name);
            }
            if let Some(size) = reason.strip_prefix(name).and_then(|s| s.strip_prefix(" doesn't offer ")) {
                return olo_kit::tr!("{} doesn’t support the resolution {}.", name, size);
            }
            if let Some(detail) = reason.strip_prefix("HDR metadata blob: ").or_else(|| reason.strip_prefix("the display refused its HDR signal: ")) {
                return format!("{} {detail}", olo_kit::tr!("Olo couldn’t set HDR on {}.", name));
            }
        }
        olo_kit::tr!("Olo couldn’t apply the change. {}", reason)
    }
}

/// A pane may close even after its looper took the message. If it never
/// opens the warning, the application takes over.
pub struct Warning {
    pub refusal: Option<Refusal>,
    proxy: Proxy,
}

impl Drop for Warning {
    fn drop(&mut self) {
        if let Some(refusal) = self.refusal.take() {
            self.proxy.send(Msg::Refused(refusal));
        }
    }
}

fn send(client: &mut Option<Client>, out: Out, proxy: &Proxy, edit: u64) -> Option<Refusal> {
    let mut preview = None;
    let mut decision = None;
    let mut deadline = None;
    let mut purpose = Purpose::Do;
    let req = match out {
        Out::ReadSettings => Request::GetSettings,
        Out::Settings { before, settings, purpose: action, .. } => {
            purpose = action;
            Request::EditSettings { before, settings }
        }
        Out::Output { name, attachment, config, token, refresh_only, source } => {
            // A queued preview cannot outlive the question. Closing an
            // unresponsive writer also releases its trial at the server.
            let token = token.map(|(token, until)| {
                deadline = attachment.map(|_| until);
                token
            });
            let mode_preview = if let Some(question) = &token
                && (config.mode.is_some() || (attachment.is_some() && config.hdr == Some(true)))
            {
                let previous = question.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|(_, mode)| *mode);
                match previous {
                    Some(mode) => Some(mode),
                    None => {
                        let mut id = [0; 16];
                        if let Err(e) = getrandom::fill(&mut id) {
                            return Some(Refusal { reason: format!("Starting a display preview: {e}"), purpose, output: Some(name), preview: token });
                        }
                        Some(ModePreview { id, revert: false })
                    }
                }
            } else {
                None
            };
            preview = token;
            OutputEdit::Configure { config, preview: mode_preview, refresh_only, source }.request(name, attachment)
        }
        Out::Answer(change) => {
            let applied = change.preview.lock().unwrap_or_else(|e| e.into_inner()).take()?;
            let request = change.target.request(applied.1)?;
            deadline = Some(change.until);
            decision = Some((change, applied));
            request
        }
        Out::Mode(mode) => Request::SetPowerMode { mode },
        Out::Caffeinated(on) => Request::SetCaffeinated { on, minutes: None, lid: false },
        Out::Brightness(name, attachment, level) => OutputEdit::Brightness { level }.request(name, attachment),
        Out::KeyboardBacklight(level) => Request::SetKeyboardBacklight { level },
        Out::StartScreenSaver => Request::StartScreenSaver,
        Out::Identify => Request::IdentifyOutputs,
        Out::RecordShortcut(on) => Request::RecordShortcut { on },
        Out::LoadKeyboardLayout => Request::LoadKeyboardLayout,
    };
    for attempt in 0..2 {
        if client.is_none() {
            let connection = match deadline {
                Some(until) => Client::connect_until(until),
                None => Client::connect(),
            };
            *client = Some(connection.inspect_err(|e| tracing::warn!("Connecting to app_server: {e}")).ok()?);
        }
        let connection = client.as_mut()?;
        if let Some(until) = deadline {
            connection.set_deadline(until);
        }
        let mut answer = connection.request(&req);
        let mut response = None;
        if let (Some((change, (applied, mode_preview))), Ok(Reply::Outputs { outputs })) = (&decision, &answer)
            && let Some(request) = change.target.legacy_revert(outputs, applied, *mode_preview)
        {
            answer = connection.request(&request);
            response = Some(request);
        }
        if deadline.is_some() && connection.clear_deadline().is_err() {
            *client = None;
        }
        match answer {
            Ok(Reply::Settings { settings }) => {
                proxy.send(Msg::Settings(Box::new(settings), edit));
                return None;
            }
            Ok(Reply::Ok) => {
                if let Some(preview) = preview
                    && let Request::ConfigureOutput { config, mode_preview, .. } | Request::EditOutput { edit: OutputEdit::Configure { config, preview: mode_preview, .. }, .. } = &req
                {
                    *preview.lock().unwrap_or_else(|e| e.into_inner()) = Some((config.clone(), *mode_preview));
                }
                return None;
            }
            Ok(_) => return None,
            Err(ClientError::Server(reason)) => {
                let output = match response.unwrap_or(req) {
                    Request::ConfigureOutput { name, .. } | Request::SetOutputBrightness { name, .. } | Request::EditOutput { name, .. } | Request::KeepOutputPreview { name, .. } => Some(name),
                    _ => None,
                };
                return Some(Refusal { reason, purpose, output, preview });
            }
            Err(e) => {
                *client = None;
                // app_server may have reloaded. Only replay a change on a lost connection.
                let closed = match &e {
                    ClientError::Closed => true,
                    ClientError::Io(e) => matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::NotConnected),
                    _ => false,
                };
                // A replacement socket cannot own the old question.
                let guarded = matches!(&req, Request::EditOutput { edit: OutputEdit::Configure { preview: Some(_), .. }, .. } | Request::KeepOutputPreview { .. });
                if !closed || attempt != 0 || guarded {
                    tracing::warn!("Sending a change to app_server: {e}");
                    break;
                }
            }
        }
    }
    None
}

fn watch(proxy: Proxy, server: Server) {
    std::thread::Builder::new()
        .name("prefs-watch".into())
        .spawn(move || {
            loop {
                let _ = listen(&proxy, &server);
                std::thread::sleep(Duration::from_secs(1));
            }
        })
        .expect("thread");
}

fn listen(proxy: &Proxy, server: &Server) -> Result<(), ClientError> {
    let mut c = Client::connect()?;
    match c.subscribe_to(&[EventKind::Settings, EventKind::Outputs, EventKind::Power, EventKind::ShortcutRecorded]) {
        Ok(()) => {}
        Err(ClientError::Server(_)) => c.subscribe()?,
        Err(e) => return Err(e),
    }
    // An event can arrive between any two replies. Client::request
    // discards those events, so read both in the order app_server sent them.
    for request in [Request::GetSettings, Request::Outputs, Request::PowerStatus] {
        c.send(&request)?;
    }
    loop {
        match c.read()? {
            Reply::Settings { settings } | Reply::Event { event: Event::SettingsChanged { settings } } => {
                // The watcher and writer use different sockets. Once a
                // panel edits settings, even a newly read event could be
                // older than the last write. Read back on the writer's
                // socket, in order with the edits.
                if server.latest_edit() == 0 {
                    proxy.send(Msg::Settings(Box::new(settings), 0));
                } else {
                    server.queue(Out::ReadSettings);
                }
            }
            Reply::Outputs { outputs } | Reply::Event { event: Event::OutputsChanged { outputs } } => proxy.send(Msg::Outputs(outputs)),
            Reply::Power { status } | Reply::Event { event: Event::PowerChanged { status } } => proxy.send(Msg::Power(status)),
            Reply::Event { event: Event::ShortcutRecorded { keys } } => {
                if let Ok(mut r) = server.recorded.lock() {
                    *r = Some(keys);
                }
                proxy.send(Msg::Redraw);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
#[test]
fn a_settings_import_cannot_replace_a_queued_otalk_choice() {
    let request = |otalk_enabled| {
        let settings = Box::new(Settings { otalk_enabled, ..Settings::default() });
        Out::Settings { before: settings.clone(), settings, purpose: Purpose::Do, edit: 1 }
    };
    let import = request(None);
    for enabled in [true, false] {
        assert!(!supersedes(&import, &request(Some(enabled))));
    }
    assert!(supersedes(&import, &request(None)));
}

#[cfg(test)]
#[test]
fn only_a_closed_connection_repeats_a_change() {
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
        thread,
    };
    let thread = thread::current();
    let name = thread.name().unwrap();
    let invocation = crate::test_invocation::Invocation { marker: "OLO_TEST_PREFS_WRITER", test: name, args: &["--exact", name] };
    if !invocation.is_child() {
        let home = test_dir::new("writer-");
        let output = invocation
            .prepare(std::process::Command::new(std::env::current_exe().unwrap()).env_clear())
            .env("HOME", home.path())
            .env("TMPDIR", home.path())
            .env("XDG_RUNTIME_DIR", home.path())
            .env("OLO_SOCKET", home.path().join("server"))
            .env("OLO_DATA", std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"))
            .envs(["OLO_DATA", "CARGO_MANIFEST_DIR"].into_iter().filter_map(|key| Some((key, std::env::var_os(key)?))))
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && report.contains("test result: ok. 1 passed;"), "{report}{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(75));
        eprintln!("Preferences did not finish sending changes");
        std::process::exit(2);
    });
    olo_kit::words::set("de");
    let path = olo_protocol::socket_path().unwrap();
    assert_eq!(path, std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join("server"));
    let listener = UnixListener::bind(path).unwrap();
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for (connection, stream) in listener.incoming().enumerate() {
            let stream = stream.unwrap();
            for line in BufReader::new(&stream).lines() {
                let req: Request = serde_json::from_str(&line.unwrap()).unwrap();
                let (what, reply) = match req {
                    Request::ConfigureOutput { config, .. } if config.enabled == Some(false) => ("off", Reply::Error { message: "DP-1 couldn't be switched off, so it stays on".into() }),
                    Request::ConfigureOutput { .. } => ("display", Reply::Error { message: "no output named DP-1".into() }),
                    Request::SetPowerMode { .. } => ("power", Reply::Error { message: "This power mode is unavailable".into() }),
                    Request::EditSettings { settings, .. } if !settings.otalk_enabled() => ("otalk", Reply::Error { message: OTALK_IN_USE.into() }),
                    Request::IdentifyOutputs if !seen.iter().any(|(_, s)| *s == "identify") => {
                        seen.push((connection, "identify"));
                        break;
                    }
                    Request::IdentifyOutputs => ("identify", Reply::Ok),
                    Request::StartScreenSaver => {
                        seen.push((connection, "saver"));
                        writeln!(&stream, "bad reply").unwrap();
                        break;
                    }
                    Request::SetCaffeinated { .. } => ("done", Reply::Ok),
                    _ => panic!("unexpected request"),
                };
                seen.push((connection, what));
                writeln!(&stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                if what == "done" {
                    return seen;
                }
            }
        }
        unreachable!()
    });
    let (tx, warnings) = channel();
    let proxy = Proxy::new(move |message| {
        let Msg::Refused(refusal) = *message.downcast::<Msg>().unwrap() else { panic!("expected a warning") };
        if refusal.reason == OTALK_IN_USE {
            assert_eq!(refusal.purpose, Purpose::Undo);
        }
        tx.send((refusal.text(), refusal.reason)).unwrap();
    });
    // With no pane left, the application must receive each warning once.
    let writer = Server::writer(proxy, Recorded::default());
    writer.configure_output("DP-1", None, OutputConfig::default());
    writer.configure_output("DP-1", None, OutputConfig { enabled: Some(false), ..Default::default() });
    writer.set_mode(olo_protocol::power_mode::Mode::Performance);
    writer.set_settings_for(Settings { otalk_enabled: Some(true), ..Settings::default() }, Settings::default(), Purpose::Undo);
    writer.identify_outputs();
    writer.start_screen_saver();
    writer.set_caffeinated(true);
    drop(writer);
    assert_eq!(server.join().unwrap(), [(0, "display"), (0, "off"), (0, "power"), (0, "otalk"), (0, "identify"), (1, "identify"), (1, "saver"), (2, "done")]);
    assert_eq!(
        warnings.iter().collect::<Vec<_>>(),
        [
            ("Bildschirm DP-1 ist nicht mehr verfügbar.".into(), "no output named DP-1".into()),
            ("Olo konnte DP-1 nicht ausschalten. Der Bildschirm ist noch an.".into(), "DP-1 couldn't be switched off, so it stays on".into()),
            ("Dieser Energiemodus ist nicht verfügbar.".into(), "This power mode is unavailable".into()),
            ("Schließen Sie alle OTalk-Fenster, bevor Sie OTalk deaktivieren.".into(), OTALK_IN_USE.into()),
        ]
    );
}

/// A layout that couldn't be loaded is chosen again after another one, before
/// app_server has answered for either. Of the last alone it saw no choice, and
/// didn't try it again. What a slider passes on its way is still one change.
#[cfg(test)]
#[test]
fn every_layout_chosen_is_sent() {
    use olo_kit::lint::{HANG_GUARD, own_program_with};
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
    };
    let home = test_dir::new("writer-");
    let ran = own_program_with("server::every_layout_chosen_is_sent", |command| {
        command.env("HOME", home.path()).env(olo_protocol::SOCKET_ENV, home.path().join("server"));
    });
    if ran.is_some() {
        return;
    }
    let listener = UnixListener::bind(olo_protocol::socket_path().unwrap()).unwrap();
    let (tx, heard) = channel();
    let (answer, answers) = channel::<()>();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        for line in BufReader::new(&stream).lines() {
            match serde_json::from_str(&line.unwrap()).unwrap() {
                Request::IdentifyOutputs => {
                    tx.send(None).unwrap();
                    answers.recv().unwrap();
                }
                Request::EditSettings { before, settings } => tx.send(Some((before.keyboard.layout, before.keyboard.repeat_rate_hz, settings.keyboard.layout, settings.keyboard.repeat_rate_hz))).unwrap(),
                _ => panic!("unexpected request"),
            }
            writeln!(&stream, "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
        }
    });
    let writer = Server::writer(Proxy::new(|_| {}), Recorded::default());
    writer.identify_outputs();
    assert_eq!(heard.recv_timeout(HANG_GUARD), Ok(None));
    let mut before = Settings::default();
    let initial = (before.keyboard.layout.clone(), before.keyboard.repeat_rate_hz);
    for (layout, rate) in [("de", 30), ("fr", 30), ("fr", 40), ("fr", 50)] {
        let keyboard = olo_protocol::KeyboardSettings { layout: layout.into(), repeat_rate_hz: rate, ..Default::default() };
        let next = Settings { keyboard, ..Default::default() };
        writer.set_settings(before, next.clone());
        before = next;
    }
    answer.send(()).unwrap();
    drop(writer);
    assert_eq!(heard.iter().collect::<Vec<_>>(), [Some((initial.0, initial.1, "de".into(), 30)), Some(("de".into(), 30, "fr".into(), 50))]);
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    use olo_kit::lint::{HANG_GUARD, own_program_with};
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::{UnixListener, UnixStream},
        sync::mpsc::Receiver,
    };

    fn settings(rate: i32) -> Settings {
        let mut s = Settings::default();
        s.keyboard.repeat_rate_hz = rate;
        s
    }

    fn request(stream: &mut BufReader<UnixStream>) -> Request {
        let mut line = String::new();
        stream.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn reply(stream: &BufReader<UnixStream>, answer: Reply) {
        writeln!(stream.get_ref(), "{}", serde_json::to_string(&answer).unwrap()).unwrap();
    }

    fn connected() -> Option<(crate::Prefs, Receiver<Msg>, UnixListener, BufReader<UnixStream>)> {
        let home = test_dir::new("prefs-sync-");
        if own_program_with(std::thread::current().name().unwrap(), |command| {
            command.env("HOME", home.path()).env(olo_protocol::SOCKET_ENV, home.path().join("server"));
        })
        .is_some()
        {
            return None;
        }
        let listener = UnixListener::bind(olo_protocol::socket_path().unwrap()).unwrap();
        let (tx, rx) = channel();
        let mut prefs = crate::lint::fresh_prefs();
        prefs.server = Server::start(Proxy::new(move |message| {
            let _ = tx.send(*message.downcast::<Msg>().unwrap());
        }));
        let mut stream = BufReader::new(listener.accept().unwrap().0);
        let mut watching = false;
        for _ in 0..4 {
            let result = match request(&mut stream) {
                Request::SubscribeTo { .. } => {
                    watching = true;
                    Reply::Ok
                }
                Request::GetSettings => Reply::Settings { settings: settings(30) },
                Request::Outputs => {
                    // Another panel changes the keyboard after the initial
                    // settings reply and before the displays arrive.
                    if watching {
                        reply(&stream, Reply::Event { event: Event::SettingsChanged { settings: settings(40) } });
                        reply(&stream, Reply::Event { event: Event::ShortcutRecorded { keys: Some("Cmd+J".into()) } });
                    }
                    Reply::Outputs { outputs: Vec::new() }
                }
                Request::PowerStatus => Reply::Power { status: Default::default() },
                other => panic!("unexpected startup request {other:?}"),
            };
            reply(&stream, result);
        }
        loop {
            let message = rx.recv_timeout(HANG_GUARD).unwrap();
            let done = matches!(message, Msg::Power(_));
            prefs.message(message);
            if done {
                break;
            }
        }
        Some((prefs, rx, listener, stream))
    }

    #[test]
    fn preferences_keeps_changes_during_the_initial_display_read() {
        let Some((p, ..)) = connected() else { return };
        assert_eq!(p.settings.unwrap().keyboard.repeat_rate_hz, 40);
        assert_eq!(p.server.take_recorded(), Some(Some("Cmd+J".into())));
    }

    #[test]
    fn an_old_settings_echo_cannot_undo_a_newer_edit() {
        let Some((mut p, messages, listener, watch)) = connected() else { return };
        let echo = |rate| reply(&watch, Reply::Event { event: Event::SettingsChanged { settings: settings(rate) } });
        echo(35);
        let delayed = messages.recv_timeout(HANG_GUARD).unwrap();
        p.edit(|s| s.keyboard.repeat_rate_hz = 50);
        p.message(delayed);
        assert_eq!(p.settings.as_ref().unwrap().keyboard.repeat_rate_hz, 50);
        let mut writer = BufReader::new(listener.accept().unwrap().0);
        assert!(matches!(request(&mut writer), Request::EditSettings { before, settings } if before.keyboard.repeat_rate_hz == 40 && settings.keyboard.repeat_rate_hz == 50));
        reply(&writer, Reply::Ok);
        // A delayed echo can also be on the socket. A later change made
        // by a different program still has to reach Preferences.
        for (signal, current) in [(35, 50), (45, 45)] {
            echo(signal);
            assert!(matches!(request(&mut writer), Request::GetSettings));
            reply(&writer, Reply::Settings { settings: settings(current) });
            p.message(messages.recv_timeout(HANG_GUARD).unwrap());
            assert_eq!(p.settings.as_ref().unwrap().keyboard.repeat_rate_hz, current);
        }
    }
}
