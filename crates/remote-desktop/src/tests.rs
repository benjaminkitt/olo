//! The service end to end in a world of its own (`service::World`):
//! loopback addresses stand in for the networks, a certificate and a
//! password made here for the keyring's, a stand-in for app_server's
//! socket, and a Wayland display that isn't there. IronRDP's client
//! connects as a device would. The OTalk client tests supply their own
//! bitmap display. Before sign-in, stand-ins for `olo-login` and the
//! login screen's app_server too. Nothing of the person's session is
//! read or reached.

mod otalk;
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

use olo_greet::remote::{self as login, FromLogin};
use olo_protocol::remote_desktop::{self as rd, Ask, Network, Recent, Refusal, Said, Settings, Size, State, Status};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpStream, UnixListener},
    sync::{mpsc, watch},
};

use crate::{
    cert,
    notices::Told,
    secret,
    service::{Exit, Keys, Mode, Service, UnitRun, Wake, World},
};

/// Only ends a broken test.
const HANG_GUARD: Duration = Duration::from_secs(75);
pub(super) const PASSWORD: &str = "ABCDE-FGHJK-MNPQR-STUVW";

/// Loopback addresses of a test's own, standing in for its Ethernet and
/// Tailscale addresses (each test its own, so tests can run together).
fn addresses(test: u8) -> (IpAddr, IpAddr) {
    (IpAddr::V4(Ipv4Addr::new(127, 77, test, 2)), IpAddr::V4(Ipv4Addr::new(127, 77, test, 3)))
}

/// A port nothing listens on now.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// What the stand-in for app_server saw.
#[derive(Default)]
struct Seen {
    /// Connections to its socket.
    connections: usize,
    asks: Vec<Ask>,
    /// Connections closed by the service.
    closed: usize,
    /// It says the session is unlocked right after `Entered`, as if the
    /// person had passed the lock screen.
    unlocks: bool,
    refuse: bool,
}

/// A test's certificate, made once for all its copies of the service.
#[derive(Clone)]
struct Identity {
    tls: Arc<rustls::ServerConfig>,
    public_key: Vec<u8>,
    fingerprint: String,
}

struct Rig {
    dir: tempfile::TempDir,
    port: u16,
    ethernet: IpAddr,
    tailscale: IpAddr,
    identity: Identity,
    wake: mpsc::UnboundedSender<Wake>,
    /// How the copy the rig started ends.
    ended: Option<tokio::task::JoinHandle<Exit>>,
    state_tx: Arc<watch::Sender<State>>,
    state: watch::Receiver<State>,
    seen: Arc<Mutex<Seen>>,
    seen_changed: watch::Receiver<u64>,
    /// What the service asked of the unit: started (true) or not (false).
    units_tx: mpsc::UnboundedSender<bool>,
    units: mpsc::UnboundedReceiver<bool>,
    /// The Remote Desktop password in the keyring.
    password: Arc<Mutex<String>>,
    /// Whether the person is at the desktop, unlocked.
    at_desktop: Arc<AtomicBool>,
    /// The capture's display takes its connection and never answers, so
    /// a device stays connected ([`silent_display`]).
    holding: bool,
    /// The notices shown, and how many.
    told: Arc<Mutex<Vec<Told>>>,
    told_tx: Arc<watch::Sender<usize>>,
    told_count: watch::Receiver<usize>,
    /// Whether the keyring can be read now. (The session's copies only:
    /// the unit reads the file written for it.)
    keyring: Arc<AtomicBool>,
    /// How the unit stands, as systemd says.
    unit_run: Arc<Mutex<UnitRun>>,
    /// The account enrolled for before sign-in.
    enrolled: Arc<Mutex<Option<String>>>,
    /// How far the service's clock for wrong passwords runs ahead.
    ahead: Arc<Mutex<Duration>>,
    /// The next ask for Tailscale's name waits for the test.
    gate: Arc<Gate>,
}

/// Holds the next ask for Tailscale's name, which the service makes as it
/// applies the settings, until the test opens it: the service is busy
/// meanwhile, and what comes waits.
#[derive(Default)]
struct Gate {
    closed: AtomicBool,
    entered: Mutex<Option<mpsc::UnboundedSender<()>>>,
    open: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl Gate {
    /// Closed for the next ask: a receiver told once the service waits
    /// in it, and what opens it.
    fn close(&self) -> (mpsc::UnboundedReceiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered) = mpsc::unbounded_channel();
        let (open, open_rx) = std::sync::mpsc::channel();
        *self.entered.lock().unwrap() = Some(entered_tx);
        *self.open.lock().unwrap() = Some(open_rx);
        self.closed.store(true, SeqCst);
        (entered, open)
    }

    /// On the service's thread for blocking work.
    fn pass(&self) {
        if !self.closed.swap(false, SeqCst) {
            return;
        }
        if let Some(entered) = self.entered.lock().unwrap().take() {
            let _ = entered.send(());
        }
        if let Some(open) = self.open.lock().unwrap().take() {
            let _ = open.recv_timeout(HANG_GUARD);
        }
    }
}

impl Rig {
    /// The session's copy of the service with `settings`, its own
    /// app_server stand-in, on the current LocalSet.
    async fn start(test: u8, settings: &Settings) -> Rig {
        Self::start_as(test, settings, Mode::Session).await
    }

    /// The session's copy, with a display that keeps a device connected.
    async fn start_holding(test: u8, settings: &Settings) -> Rig {
        Self::start_with(test, settings, Mode::Session, true).await
    }

    async fn start_as(test: u8, settings: &Settings, mode: Mode) -> Rig {
        Self::start_with(test, settings, mode, false).await
    }

    async fn start_with(test: u8, settings: &Settings, mode: Mode, holding: bool) -> Rig {
        let dir = test_dir::new("olo-rd-");
        let (ethernet, tailscale) = addresses(test);
        let port = free_port();
        settings.save_to(&dir.path().join("settings.json")).unwrap();
        std::fs::create_dir(dir.path().join("run")).unwrap();
        let made = cert::load_or_make(&dir.path().join("kept")).unwrap();
        let identity = Identity { tls: made.tls, public_key: made.public_key, fingerprint: made.fingerprint };
        let (state_tx, state) = watch::channel(State::default());
        let (seen, seen_changed) = app_server(&dir.path().join("app_server"));
        let (units_tx, units) = mpsc::unbounded_channel();
        let (wake, _) = mpsc::unbounded_channel();
        let (told_tx, told_count) = watch::channel(0);
        let mut rig = Rig {
            dir,
            port,
            ethernet,
            tailscale,
            identity,
            wake,
            ended: None,
            state_tx: Arc::new(state_tx),
            state,
            seen,
            seen_changed,
            units_tx,
            units,
            password: Arc::new(Mutex::new(PASSWORD.into())),
            at_desktop: Arc::default(),
            holding,
            told: Arc::default(),
            told_tx: Arc::new(told_tx),
            told_count,
            keyring: Arc::new(AtomicBool::new(true)),
            unit_run: Arc::new(Mutex::new(UnitRun::Running(None))),
            enrolled: Arc::new(Mutex::new(Some(crate::service::user()))),
            ahead: Arc::default(),
            gate: Arc::default(),
        };
        if holding {
            silent_display(&rig.dir.path().join("display"));
        }
        let (wake, ended) = rig.run(mode);
        (rig.wake, rig.ended) = (wake, Some(ended));
        rig
    }

    /// Another copy of the service in the same world, on the current
    /// LocalSet: where it is told what changed, and its end.
    fn run(&self, mode: Mode) -> (mpsc::UnboundedSender<Wake>, tokio::task::JoinHandle<Exit>) {
        let (wake, wake_rx) = mpsc::unbounded_channel();
        let world = self.world(mode);
        let ended = tokio::task::spawn_local(Service::run(world, wake_rx));
        (wake, ended)
    }

    fn world(&self, mode: Mode) -> World {
        let dir = self.dir.path();
        let (ethernet, tailscale) = (self.ethernet, self.tailscale);
        let present = move |_: &[(String, String)]| BTreeMap::from([(Network::Ethernet, vec![ethernet]), (Network::Tailscale, vec![tailscale])]);
        let identity = self.identity.clone();
        let (state_tx, units_tx) = (Arc::clone(&self.state_tx), self.units_tx.clone());
        let (password, at_desktop, told, told_tx) = (Arc::clone(&self.password), Arc::clone(&self.at_desktop), Arc::clone(&self.told), Arc::clone(&self.told_tx));
        let (keyring, unit_run, enrolled, ahead, gate) = (Arc::clone(&self.keyring), Arc::clone(&self.unit_run), Arc::clone(&self.enrolled), Arc::clone(&self.ahead), Arc::clone(&self.gate));
        World {
            mode,
            settings: dir.join("settings.json"),
            state: dir.join("state.json"),
            recent: dir.join("recent.json"),
            app_server: dir.join("app_server"),
            wayland: Some(if self.holding { dir.join("display").to_string_lossy().into_owned() } else { "olo-remote-desktop-test-no-display".into() }),
            port: self.port,
            present: Box::new(present),
            keys: Box::new(move || {
                if mode == Mode::Session && !keyring.load(SeqCst) {
                    return Err((rd::CantStart::Password, "the keyring is locked".into()));
                }
                let credential = secret::credential(&password.lock().unwrap());
                Ok(Keys { tls: Arc::clone(&identity.tls), public_key: identity.public_key.clone(), fingerprint: identity.fingerprint.clone(), credential })
            }),
            tailscale_name: Box::new(move || {
                gate.pass();
                None
            }),
            whois: Box::new(|_| None),
            keep_awake: Box::new(|| None),
            published: Box::new(move |s| {
                state_tx.send_replace(s.clone());
            }),
            runtime: dir.join("run"),
            login: dir.join("login.sock"),
            nla: dir.join("nla"),
            enrolled: Box::new(move || enrolled.lock().unwrap().clone()),
            unit: Box::new(move |on| {
                let _ = units_tx.send(on);
                Ok(())
            }),
            refresh_unit: Box::new(|| Ok(())),
            // The stand-in for the unit runs in this test process.
            in_unit: Box::new(|pid| pid.cast_unsigned() == std::process::id()),
            unit_state: Box::new(move || *unit_run.lock().unwrap()),
            lock_wrong: dir.join("run/wrong"),
            seen: dir.join("kept/seen"),
            // (Each copy its own, as each has a pid of its own.)
            upgrade_waits: dir.join(format!("run/olo-upgrade-waits/{mode:?}")),
            at_desktop: Box::new(move || at_desktop.load(SeqCst)),
            notice: Box::new(move |t| {
                told.lock().unwrap().push(t);
                told_tx.send_modify(|n| *n += 1);
            }),
            clock: Box::new(move || Instant::now() + *ahead.lock().unwrap()),
        }
    }

    /// The new version of the copy that ended, in the same world (in the
    /// service, under the same pid): started, and stopped once it has
    /// published its state.
    async fn next_version(&mut self, mode: Mode) {
        self.state.borrow_and_update();
        let (wake, ended) = self.run(mode);
        tokio::time::timeout(HANG_GUARD, self.state.changed()).await.expect("hit the hang guard waiting for the new version's state").unwrap();
        wake.send(Wake::Stop).unwrap();
        let exit = tokio::time::timeout(HANG_GUARD, ended).await.expect("hit the hang guard waiting for the new version to stop");
        assert_eq!(exit.unwrap(), Exit::Stopped);
    }

    /// Send `wake`, and wait for the state the service publishes after it.
    async fn after(&mut self, wake: Wake) -> State {
        self.state.borrow_and_update();
        self.wake.send(wake).unwrap();
        tokio::time::timeout(HANG_GUARD, self.state.changed()).await.expect("hit the hang guard waiting for the state to be published").unwrap();
        self.state.borrow().clone()
    }

    /// Wait until `n` notices have been shown, and say what they were.
    async fn told(&mut self, n: usize) -> Vec<Told> {
        tokio::time::timeout(HANG_GUARD, self.told_count.wait_for(|&c| c >= n)).await.unwrap_or_else(|_| panic!("hit the hang guard waiting for notice {n}")).unwrap();
        self.told.lock().unwrap().clone()
    }

    /// The lock screen tells of `n` wrong passwords, typed while the
    /// device connected now was there (none: no device's).
    fn wrong_at_lock_screen(&self, n: usize) {
        let id = self.state.borrow().connected.as_ref().map_or(0, |c| c.id);
        for _ in 0..n {
            rd::tell_wrong_at_lock(&self.dir.path().join("run/wrong"), id).unwrap();
        }
        let _ = self.wake.send(Wake::WrongAtLockScreen);
    }

    fn settings(&self, settings: &Settings) {
        settings.save_to(&self.dir.path().join("settings.json")).unwrap();
        self.wake.send(Wake::Settings).unwrap();
    }

    /// What the service asks of the unit next.
    async fn unit(&mut self) -> bool {
        tokio::time::timeout(HANG_GUARD, self.units.recv()).await.expect("hit the hang guard waiting for the unit to be asked").unwrap()
    }

    /// Wait until the state published satisfies `ok`.
    async fn state(&mut self, what: &str, ok: impl Fn(&State) -> bool) -> State {
        let state = tokio::time::timeout(HANG_GUARD, self.state.wait_for(|s| ok(s))).await.unwrap_or_else(|_| panic!("hit the hang guard waiting for {what}"));
        state.unwrap().clone()
    }

    /// Wait until what app_server saw satisfies `ok`.
    async fn seen(&mut self, what: &str, ok: impl Fn(&Seen) -> bool) {
        let seen = Arc::clone(&self.seen);
        tokio::time::timeout(HANG_GUARD, self.seen_changed.wait_for(|_| ok(&seen.lock().unwrap()))).await.unwrap_or_else(|_| panic!("hit the hang guard waiting for {what}")).unwrap();
    }

    fn recent(&self) -> Recent {
        Recent::load_from(&self.dir.path().join("recent.json"))
    }

    fn at(&self, ip: IpAddr) -> SocketAddr {
        SocketAddr::new(ip, self.port)
    }
}

/// A Wayland display that takes the capture's connection and never
/// answers: the capture waits, and the device stays connected. Its
/// connections close as the test ends.
fn silent_display(path: &Path) {
    let listener = UnixListener::bind(path).unwrap();
    tokio::task::spawn_local(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
}

/// A stand-in for app_server's Remote Desktop socket: answers Enter with
/// REMOTE-1 at the size asked, and closes when the service does.
fn app_server(path: &Path) -> (Arc<Mutex<Seen>>, watch::Receiver<u64>) {
    let listener = UnixListener::bind(path).unwrap();
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let (changed_tx, changed) = watch::channel(0u64);
    let changed_tx = Arc::new(changed_tx);
    let s = Arc::clone(&seen);
    tokio::task::spawn_local(async move {
        // (Never closed by the test: it lives as long as the listener.)
        let (_open, close) = watch::channel(false);
        while let Ok((stream, _)) = listener.accept().await {
            serve_remote(stream, Arc::clone(&s), Arc::clone(&changed_tx), close.clone());
        }
    });
    (seen, changed)
}

/// One connection to an app_server stand-in, until the service closes it
/// or `close` turns true (that app_server went).
fn serve_remote(stream: tokio::net::UnixStream, s: Arc<Mutex<Seen>>, changed_tx: Arc<watch::Sender<u64>>, mut close: watch::Receiver<bool>) {
    s.lock().unwrap().connections += 1;
    changed_tx.send_modify(|n| *n += 1);
    tokio::task::spawn_local(async move {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        loop {
            let line = tokio::select! {
                line = lines.next_line() => line,
                _ = close.wait_for(|c| *c) => break,
            };
            let Ok(Some(line)) = line else { break };
            let ask: Ask = serde_json::from_str(&line).unwrap();
            let mut replies = match &ask {
                Ask::Enter { .. } if s.lock().unwrap().refuse => vec![Said::Refused { message: "The display is busy.".into() }],
                Ask::Enter { size, .. } => vec![Said::Entered { size: *size }],
                _ => Vec::new(),
            };
            if !replies.is_empty() && s.lock().unwrap().unlocks {
                replies.push(Said::Locked { locked: false });
            }
            let leave = ask == Ask::Leave;
            s.lock().unwrap().asks.push(ask);
            changed_tx.send_modify(|n| *n += 1);
            for reply in replies {
                let mut out = serde_json::to_vec(&reply).unwrap();
                out.push(b'\n');
                let _ = write.write_all(&out).await;
            }
            if leave {
                break;
            }
        }
        drop(write);
        s.lock().unwrap().closed += 1;
        changed_tx.send_modify(|n| *n += 1);
    });
}

/// How the `olo-login` stand-in answers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// With a connection to a stand-in for the login screen's app_server,
    /// until [`Login::go`].
    LoginScreen,
    /// The same, and a login screen that never goes, so the device stays
    /// at it.
    HeldAtLoginScreen,
    /// No login screen, and why.
    Refused(login::Refusal),
}

/// A stand-in for `olo-login` and the login screen's app_server: what
/// each saw, and how the test speaks for `olo-login`.
struct Login {
    /// What the service asked for, and whether it closed its connection.
    asked: Arc<Mutex<Vec<login::ToLogin>>>,
    closed: watch::Receiver<bool>,
    /// The login screen's app_server.
    seen: Arc<Mutex<Seen>>,
    seen_changed: watch::Receiver<u64>,
    /// Ends the login screen ([`Login::go`]).
    gone: watch::Sender<bool>,
    /// What `olo-login` says next; SignedIn closes its connection.
    say: mpsc::UnboundedSender<FromLogin>,
}

impl Login {
    fn start(path: &Path, answer: Answer) -> Login {
        let listener = UnixListener::bind(path).unwrap();
        let asked: Arc<Mutex<Vec<login::ToLogin>>> = Arc::default();
        let (closed_tx, closed) = watch::channel(false);
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let (changed_tx, seen_changed) = watch::channel(0u64);
        let changed_tx = Arc::new(changed_tx);
        let (say, mut said) = mpsc::unbounded_channel::<FromLogin>();
        let (gone_tx, gone) = watch::channel(false);
        let (a, s) = (Arc::clone(&asked), Arc::clone(&seen));
        tokio::task::spawn_local(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let stream = stream.into_std().unwrap();
            stream.set_nonblocking(false).unwrap();
            // The ask, and the answer with what goes beside it.
            let (stream, greeter, wayland) = tokio::task::spawn_blocking(move || {
                let (line, _) = rd::read_line_with_fd(&stream, login::MOST_LINE).unwrap();
                a.lock().unwrap().push(serde_json::from_slice(&line).unwrap());
                let (greeter, display) = match answer {
                    Answer::Refused(why) => {
                        std::io::Write::write_all(&mut &stream, &login::line(&FromLogin::Refused { why })).unwrap();
                        (None, None)
                    }
                    Answer::LoginScreen | Answer::HeldAtLoginScreen => {
                        // (Its Wayland display never answers: the capture of
                        // it waits until the login screen goes, or, held, to
                        // the test's end.)
                        let (service, greeter) = std::os::unix::net::UnixStream::pair().unwrap();
                        let (wayland, display) = std::os::unix::net::UnixStream::pair().unwrap();
                        rd::send_with_fd(
                            &greeter,
                            &serde_json::to_vec(&Said::Capture)
                                .map(|mut l| {
                                    l.push(b'\n');
                                    l
                                })
                                .unwrap(),
                            &wayland,
                        )
                        .unwrap();
                        login::send_with_fd(std::os::fd::AsFd::as_fd(&stream), &login::line(&FromLogin::Attached), std::os::fd::AsFd::as_fd(&service)).unwrap();
                        greeter.set_nonblocking(true).unwrap();
                        let display = if answer == Answer::HeldAtLoginScreen {
                            std::mem::forget(display);
                            None
                        } else {
                            Some(display)
                        };
                        (Some(greeter), display)
                    }
                };
                stream.set_nonblocking(true).unwrap();
                (stream, greeter, display)
            })
            .await
            .unwrap();
            if let Some(greeter) = greeter {
                serve_remote(tokio::net::UnixStream::from_std(greeter).unwrap(), s, changed_tx, gone.clone());
            }
            // (Its display goes with it.)
            let mut going = gone;
            tokio::task::spawn_local(async move {
                let _ = going.wait_for(|g| *g).await;
                drop(wayland);
            });
            let mut stream = tokio::net::UnixStream::from_std(stream).unwrap();
            let mut buf = [0u8; 64];
            loop {
                tokio::select! {
                    word = said.recv() => {
                        let Some(word) = word else { break };
                        let signed_in = word == FromLogin::SignedIn;
                        let _ = stream.write_all(&login::line(&word)).await;
                        if signed_in {
                            // (Said once the session signed in to has
                            // started: olo-login closes.)
                            let _ = stream.shutdown().await;
                            break;
                        }
                    }
                    read = tokio::io::AsyncReadExt::read(&mut stream, &mut buf) => {
                        if !matches!(read, Ok(n) if n > 0) {
                            closed_tx.send_replace(true);
                            break;
                        }
                    }
                }
            }
            // (Kept to the test's end, so a closed watch means nothing.)
            std::mem::forget(closed_tx);
        });
        Login { asked, closed, seen, seen_changed, gone: gone_tx, say }
    }

    /// The person signed in: the login screen goes, its app_server's
    /// connection and its display closed.
    fn go(&self) {
        self.gone.send_replace(true);
    }

    async fn seen(&mut self, what: &str, ok: impl Fn(&Seen) -> bool) {
        let seen = Arc::clone(&self.seen);
        tokio::time::timeout(HANG_GUARD, self.seen_changed.wait_for(|_| ok(&seen.lock().unwrap()))).await.unwrap_or_else(|_| panic!("hit the hang guard waiting for {what}")).unwrap();
    }

    async fn closed(&mut self) {
        tokio::time::timeout(HANG_GUARD, self.closed.wait_for(|c| *c)).await.expect("hit the hang guard waiting for the service to close olo-login's connection").unwrap();
    }
}

/// How the test client signs in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SignIn {
    /// NLA, with the right password.
    Right,
    /// NLA, with a wrong one.
    Wrong,
    /// NLA, with this password.
    With(&'static str),
    /// TLS alone, no NLA: the password would be asked on the desktop.
    SkipNla,
}

#[expect(deprecated, reason = "a `Config` literal must name every field, including the deprecated one")]
fn client_config(password: &str, nla: bool) -> ironrdp_connector::Config {
    use ironrdp_connector::{Config, Credentials, DesktopSize};
    use ironrdp_pdu::{
        gcc,
        rdp::capability_sets::{MajorPlatformType, RailSupportLevel},
    };
    Config {
        desktop_size: DesktopSize { width: 1600, height: 1000 },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls: true,
        enable_credssp: nla,
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword { username: crate::service::user(), password: password.into() },
        domain: None,
        client_build: 0,
        client_name: "test-device".into(),
        keyboard_type: gcc::KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        connection_type: gcc::ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: None,
        dig_product_id: String::new(),
        client_dir: String::new(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        platform: MajorPlatformType::UNIX,
        hardware_id: None,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        enable_audio_capture: false,
        redirect_multiple_audio_devices: false,
        audio_playback_mode: None,
        performance_flags: Default::default(),
        license_cache: None,
        timezone_info: Default::default(),
        dynamic_time_zone: None,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        rdp_version: gcc::RdpVersion::V5_PLUS,
    }
}

/// Connect to `addr` as a device does, through the whole connection
/// sequence. Err with what stopped it.
async fn connect(addr: SocketAddr, how: SignIn) -> Result<(), String> {
    connect_with(addr, how, async || {}).await.map(drop)
}

/// The same, doing `between` after the first exchange (before TLS and
/// the password), and handing back the connection.
async fn connect_with(addr: SocketAddr, how: SignIn, between: impl AsyncFnOnce()) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    // (The service may have sent more already: dropped here.)
    Ok(connect_framed(addr, how, between).await?.into_inner().0)
}

/// A device signed in, with what the service sent after the sign-in still
/// to be read.
async fn connect_framed(addr: SocketAddr, how: SignIn, between: impl AsyncFnOnce()) -> Result<ironrdp_tokio::TokioFramed<tokio_rustls::client::TlsStream<TcpStream>>, String> {
    let password = match how {
        SignIn::Wrong => "WRONG-WRONG-WRONG-WRONG",
        SignIn::With(password) => password,
        SignIn::Right | SignIn::SkipNla => PASSWORD,
    };
    sign_in_framed(addr, client_config(password, how != SignIn::SkipNla), between, ironrdp_tokio::reqwest::ReqwestNetworkClient::new()).await
}

pub(super) async fn graphics_peer(addr: SocketAddr) -> Result<ironrdp_tokio::TokioFramed<tokio_rustls::client::TlsStream<TcpStream>>, String> {
    struct LoopbackOnly;
    impl ironrdp_tokio::NetworkClient for LoopbackOnly {
        async fn send(&mut self, _: &ironrdp_connector::sspi::generator::NetworkRequest) -> ironrdp_connector::ConnectorResult<Vec<u8>> {
            Err(ironrdp_connector::general_err!("unexpected network request during loopback sign-in"))
        }
    }
    assert!(addr.ip().is_loopback());
    let mut config = client_config(PASSWORD, true);
    config.support_dyn_vc_gfx_protocol = true;
    config.desktop_size = ironrdp_connector::DesktopSize { width: 640, height: 480 };
    sign_in_framed(addr, config, async || {}, LoopbackOnly).await
}

async fn sign_in_framed(
    addr: SocketAddr,
    config: ironrdp_connector::Config,
    between: impl AsyncFnOnce(),
    mut network: impl ironrdp_tokio::NetworkClient,
) -> Result<ironrdp_tokio::TokioFramed<tokio_rustls::client::TlsStream<TcpStream>>, String> {
    use ironrdp_tokio::{TokioFramed, connect_begin, connect_finalize, mark_as_upgraded};
    let stream = TcpStream::connect(addr).await.map_err(|e| format!("connect: {e}"))?;
    let local = stream.local_addr().map_err(|e| e.to_string())?;
    let mut framed = TokioFramed::new(stream);
    let mut connector = ironrdp_connector::ClientConnector::new(config, local);
    if connector.config.support_dyn_vc_gfx_protocol {
        connector.attach_static_channel(ironrdp_dvc::DrdynvcClient::new());
    }
    let should_upgrade = connect_begin(&mut framed, &mut connector).await.map_err(|e| format!("negotiation: {e}"))?;
    between().await;
    let stream = framed.into_inner_no_leftover();
    let (stream, cert) = ironrdp_tls::upgrade(stream, "localhost").await.map_err(|e| format!("TLS: {e}"))?;
    let public_key = ironrdp_tls::extract_tls_server_public_key(&cert).ok_or("no public key")?.to_owned();
    let upgraded = mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed = TokioFramed::new(stream);
    connect_finalize(upgraded, connector, &mut framed, &mut network, "localhost".into(), public_key, None).await.map_err(|e| format!("sign-in: {e}"))?;
    Ok(framed)
}

/// A device signed in as [`connect_framed`] signs it in, doing
/// `after_password` once the service has taken the password (NLA's
/// exchange over, its answer read) and before the rest of the
/// connection's sequence.
async fn connect_in_steps(
    addr: SocketAddr,
    how: SignIn,
    between: impl AsyncFnOnce(),
    after_password: impl AsyncFnOnce(),
) -> Result<ironrdp_tokio::TokioFramed<tokio_rustls::client::TlsStream<TcpStream>>, String> {
    use ironrdp_connector::credssp::{CredsspAuth, CredsspSequence};
    use ironrdp_tokio::{TokioFramed, complete_multitransport, connect_begin, mark_as_upgraded, perform_credssp_with_context, reqwest::ReqwestNetworkClient, single_sequence_step};
    let password = match how {
        SignIn::Wrong => "WRONG-WRONG-WRONG-WRONG",
        SignIn::With(password) => password,
        SignIn::Right | SignIn::SkipNla => PASSWORD,
    };
    let stream = TcpStream::connect(addr).await.map_err(|e| format!("connect: {e}"))?;
    let local = stream.local_addr().map_err(|e| e.to_string())?;
    let mut framed = TokioFramed::new(stream);
    let mut connector = ironrdp_connector::ClientConnector::new(client_config(password, how != SignIn::SkipNla), local);
    let should_upgrade = connect_begin(&mut framed, &mut connector).await.map_err(|e| format!("negotiation: {e}"))?;
    between().await;
    let stream = framed.into_inner_no_leftover();
    let (stream, cert) = ironrdp_tls::upgrade(stream, "localhost").await.map_err(|e| format!("TLS: {e}"))?;
    let public_key = ironrdp_tls::extract_tls_server_public_key(&cert).ok_or("no public key")?.to_owned();
    let _ = mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed = TokioFramed::new(stream);
    let mut buf = ironrdp_core::WriteBuf::new();
    let (sequence, request) = CredsspSequence::init_for_connector(&connector, "localhost".into(), public_key, CredsspAuth::Ntlm).map_err(|e| format!("sign-in: {e}"))?;
    let sequence = perform_credssp_with_context(&mut framed, &mut ReqwestNetworkClient::new(), &mut buf, sequence, request).await.map_err(|e| format!("sign-in: {e}"))?;
    connector.complete_credssp(sequence).map_err(|e| format!("sign-in: {e}"))?;
    after_password().await;
    while connector.state.take_outcome().is_none() {
        if connector.should_perform_multitransport() {
            let refused = ironrdp_connector::MultitransportResult::Failure(ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu::E_ABORT);
            complete_multitransport(&mut connector, &mut framed, refused).await.map_err(|e| format!("sign-in: {e}"))?;
            continue;
        }
        single_sequence_step(&mut framed, &mut connector, &mut buf).await.map_err(|e| format!("sign-in: {e}"))?;
    }
    Ok(framed)
}

/// The device presses A, as a device's keys come (fast-path input).
async fn press_a(stream: &mut tokio_rustls::client::TlsStream<TcpStream>) {
    use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent, KeyboardFlags};
    let pdu = ironrdp_core::encode_vec(&FastPathInput::single(FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1e))).unwrap();
    stream.write_all(&pdu).await.unwrap();
    stream.flush().await.unwrap();
}

/// Whether app_server was given the A that [`press_a`] presses.
fn pressed_a(s: &Seen) -> bool {
    s.asks.iter().any(|a| matches!(a, Ask::Input { events } if events.contains(&rd::Input::Key { key: 30, pressed: true })))
}

/// Read until the service closes the connection.
async fn until_closed(mut stream: tokio_rustls::client::TlsStream<TcpStream>) {
    use tokio::io::AsyncReadExt as _;
    let mut buf = [0u8; 4096];
    let read = async { while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {} };
    tokio::time::timeout(HANG_GUARD, read).await.expect("hit the hang guard waiting for the service to close the connection");
}

/// Read until the service closes the connection, and say why it gave
/// (its Set Error Info PDU), if it did.
async fn why_closed(mut framed: ironrdp_tokio::TokioFramed<tokio_rustls::client::TlsStream<TcpStream>>) -> Option<ironrdp_pdu::rdp::server_error_info::ErrorInfo> {
    use ironrdp_pdu::{
        mcs::SendDataIndication,
        rdp::headers::{ShareControlHeader, ShareControlPdu, ShareDataPdu},
        x224::X224,
    };
    let read = async {
        let mut why = None;
        while let Ok((action, frame)) = framed.read_pdu().await {
            if action != ironrdp_pdu::Action::X224 {
                continue;
            }
            let Ok(X224(data)) = ironrdp_core::decode::<X224<SendDataIndication<'_>>>(&frame) else { continue };
            if let Ok(ShareControlHeader { share_control_pdu: ShareControlPdu::Data(data), .. }) = ironrdp_core::decode::<ShareControlHeader>(&data.user_data)
                && let ShareDataPdu::ServerSetErrorInfo(info) = data.share_data_pdu
            {
                why = Some(info.0);
            }
        }
        why
    };
    tokio::time::timeout(HANG_GUARD, read).await.expect("hit the hang guard waiting for the service to close the connection")
}

/// Whether anything answers at `addr`.
async fn answers(addr: SocketAddr) -> bool {
    match TcpStream::connect(addr).await {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => false,
        Err(e) => panic!("{addr}: {e}"),
    }
}

fn on(networks: &[Network]) -> Settings {
    Settings { enabled: true, networks: Some(networks.to_vec()), sound: false, clipboard: false, keep_awake: false, ..Settings::default() }
}

/// On, and answering before sign-in (the person enrolled, in these tests).
fn before(networks: &[Network]) -> Settings {
    Settings { before_sign_in: true, ..on(networks) }
}

fn run(test: impl AsyncFnOnce()) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, test());
}

/// Invariant 1: nothing listens while Remote Desktop is off, and never
/// on an address that isn't ticked. (A listener on every address, or one
/// left open after turning off, fails it.)
#[test]
fn nothing_listens_while_off_or_on_an_unticked_network() {
    run(async || {
        let off = Settings { enabled: false, ..on(&[Network::Ethernet]) };
        let mut rig = Rig::start(1, &off).await;
        rig.state("off", |s| s.status == Status::Off).await;
        assert!(!answers(rig.at(rig.ethernet)).await && !answers(rig.at(rig.tailscale)).await, "something listens while off");

        rig.settings(&on(&[Network::Ethernet]));
        let s = rig.state("listening on Ethernet", |s| s.status == Status::Listening).await;
        assert_eq!(s.listening.iter().map(|l| (&l.network, l.address.as_str())).collect::<Vec<_>>(), [(&Network::Ethernet, rig.ethernet.to_string().as_str())]);
        assert!(answers(rig.at(rig.ethernet)).await);
        assert!(!answers(rig.at(rig.tailscale)).await, "Tailscale's address answers while unticked");

        rig.settings(&on(&[Network::Tailscale]));
        rig.state("listening on Tailscale alone", |s| s.listening.len() == 1 && s.listening[0].network == Network::Tailscale).await;
        assert!(answers(rig.at(rig.tailscale)).await);
        assert!(!answers(rig.at(rig.ethernet)).await, "Ethernet's address answers once unticked");

        rig.settings(&off);
        rig.state("off again", |s| s.status == Status::Off && s.listening.is_empty()).await;
        assert!(!answers(rig.at(rig.ethernet)).await && !answers(rig.at(rig.tailscale)).await, "something listens after turning off");
    });
}

/// A port another program holds is said, and tried again until it is
/// free, with nothing else changing: nothing tells the service when it
/// is (the unit of an account no longer enrolled, letting go of the
/// addresses a moment after this one wants them).
#[test]
fn a_port_another_program_held_is_listened_on_once_it_is_free() {
    run(async || {
        let off = Settings { enabled: false, ..on(&[Network::Ethernet]) };
        let mut rig = Rig::start(18, &off).await;
        // (Its first word: nothing it was told before is still to come.)
        assert_eq!(rig.after(Wake::Network).await.status, Status::Off);
        let held = std::net::TcpListener::bind(rig.at(rig.ethernet)).unwrap();
        rig.settings(&on(&[Network::Ethernet]));
        rig.state("the port taken", |s| matches!(s.status, Status::CantListen { why: rd::CantListen::PortTaken, .. })).await;
        drop(held);
        rig.state("listening once it is free", |s| s.status == Status::Listening).await;
        assert!(answers(rig.at(rig.ethernet)).await);
    });
}

/// Settings that can't be read for a moment (written halfway, a read that
/// fails) change nothing: the session's copy goes on answering, and the
/// unit neither ends nor takes away what it needs before sign-in.
#[test]
fn settings_that_cant_be_read_for_a_moment_change_nothing() {
    run(async || {
        let mut rig = Rig::start(19, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        std::fs::write(rig.dir.path().join("settings.json"), "{").unwrap();
        rig.wake.send(Wake::Settings).unwrap();
        assert_eq!(rig.after(Wake::Network).await.status, Status::Listening, "turned off by settings it couldn't read");
        assert!(answers(rig.at(rig.ethernet)).await);

        let mut unit = Rig::start_as(20, &before(&[Network::Ethernet]), Mode::Unit).await;
        unit.state("the unit listening", |s| s.status == Status::Listening).await;
        let nla = unit.dir.path().join("nla");
        std::fs::write(&nla, "kept").unwrap();
        std::fs::write(unit.dir.path().join("settings.json"), "{").unwrap();
        unit.wake.send(Wake::Settings).unwrap();
        assert_eq!(unit.after(Wake::Network).await.status, Status::Listening, "the unit stopped on settings it couldn't read");
        assert!(nla.exists(), "the password's file for before sign-in went");
        assert!(unit.units.try_recv().is_err(), "the unit asked not to start again");

        // The watcher has already announced the edit. A temporary read
        // error mustn't leave the old listener up until another edit.
        Settings { enabled: false, ..on(&[Network::Ethernet]) }.save_to(&rig.dir.path().join("settings.json")).unwrap();
        tokio::time::timeout(Duration::from_secs(6), rig.state("turned off", |s| s.status == Status::Off)).await.expect("the service never read the settings again");
        assert!(!answers(rig.at(rig.ethernet)).await);
    });
}

/// Invariant 2: nothing reaches the desktop before NLA passes. A wrong
/// password, or a client that skips NLA (which would see the desktop
/// and type the password there), never gets app_server asked; the right
/// password does, naming the device by its address and network.
#[test]
fn the_desktop_is_asked_for_only_after_the_password() {
    run(async || {
        let mut rig = Rig::start(2, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);

        assert!(connect(addr, SignIn::Wrong).await.is_err(), "a wrong password signed in");
        assert!(connect(addr, SignIn::SkipNla).await.is_err(), "a client without NLA got in");
        assert_eq!(rig.seen.lock().unwrap().connections, 0, "app_server was asked before the password passed");

        connect(addr, SignIn::Right).await.expect("the right password");
        rig.seen("Enter", |s| !s.asks.is_empty()).await;
        let Ask::Enter { device, size } = rig.seen.lock().unwrap().asks[0].clone() else { panic!("not Enter first") };
        assert_eq!((device.name.as_str(), device.network.as_str()), ("127.0.0.1", "Ethernet"));
        assert_eq!(size, Size { width: 1600, height: 1000, scale: 1.0 }.fitted());
        // (Here the capture finds no display, so the session ends: the
        // service lets app_server go, and says no device is connected.)
        rig.seen("the socket closed", |s| s.closed == 1).await;
        rig.state("no device", |s| s.connected.is_none()).await;
        let recent = rig.recent();
        assert!(recent.connections.iter().any(|c| c.address == "127.0.0.1" && c.ended.is_some() && c.refused.is_none()), "the connection isn't in Recent Connections");
    });
}

/// A device that was at the password when Remote Desktop was turned off
/// never gets the desktop, though its password was right.
#[test]
fn turning_off_stops_a_device_still_at_the_password() {
    run(async || {
        let mut rig = Rig::start(4, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);
        let off = Settings { enabled: false, ..on(&[Network::Ethernet]) };
        let between = async || {
            rig.settings(&off);
            rig.state("off", |s| s.status == Status::Off).await;
        };
        // (Signed in or not, as the service lets it go at once or
        // after the handshake: either way, app_server is never asked.)
        if let Ok(stream) = connect_with(addr, SignIn::Right, between).await {
            until_closed(stream).await;
        }
        assert_eq!(rig.seen.lock().unwrap().connections, 0, "the desktop was asked for after turning off");
    });
}

/// A connected device can pause after its password, before RDP starts
/// the desktop. Disconnect must work without another packet from it.
#[test]
fn disconnect_during_finalization_never_enters_the_desktop() {
    run(async || {
        let mut rig = Rig::start(38, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);
        let after_password = async || {
            rig.state("a device before the desktop opens", |s| s.connected.is_some()).await;
            rig.wake.send(Wake::Disconnect).unwrap();
            tokio::time::timeout(Duration::from_secs(5), rig.state("no device", |s| s.connected.is_none())).await.expect("Disconnect waited for the client's next packet");
        };
        assert!(connect_in_steps(addr, SignIn::Right, async || {}, after_password).await.is_err());
        assert_eq!(rig.seen.lock().unwrap().connections, 0, "asked for the desktop after Disconnect");
        assert!(rig.recent().connections.iter().any(|row| row.id != 0 && row.ended.is_some() && !row.turned_away));
    });
}

/// Five wrong passwords from an address turn it away for ten minutes:
/// the sixth connection, right password or not, is closed before TLS,
/// and Recent Connections says why.
#[test]
fn five_wrong_passwords_turn_the_address_away() {
    run(async || {
        let mut rig = Rig::start(3, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);
        for _ in 0..crate::limits::WRONG {
            assert!(connect(addr, SignIn::Wrong).await.is_err());
        }
        let dir = rig.dir.path().to_path_buf();
        rig.state("the refusal recorded", move |_| Recent::load_from(&dir.join("recent.json")).connections.iter().any(|c| c.refused == Some(Refusal::WrongPasswords))).await;
        let refused = connect(addr, SignIn::Right).await.expect_err("signed in after five wrong passwords");
        assert!(refused.starts_with("negotiation"), "turned away later than it should be: {refused}");
        assert_eq!(rig.seen.lock().unwrap().connections, 0);
        // One row: the refusal took the place of the wrong passwords' row.
        let rows: Vec<_> = rig.recent().connections.iter().map(|c| (c.refused, c.failed)).collect();
        assert_eq!(rows, [(Some(Refusal::WrongPasswords), 5)]);
    });
}

/// New Password in Preferences stores a new password and saves the
/// settings again: from then on devices sign in with the new one and the
/// old one is refused, and a device connected meanwhile stays connected.
#[test]
fn a_new_password_replaces_the_old_one_and_the_device_stays() {
    const NEW: &str = "XYZ23-45678-ABCDE-FGHJK";
    run(async || {
        let mut rig = Rig::start_holding(14, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);
        let stream = connect_with(addr, SignIn::Right, async || {}).await.expect("the password");
        rig.state("a device", |s| s.connected.is_some()).await;

        *rig.password.lock().unwrap() = NEW.into();
        let state = rig.after(Wake::NewPassword).await;
        assert!(state.connected.is_some(), "the device was let go");
        assert!(connect(addr, SignIn::Right).await.is_err(), "the old password still signs in");
        assert!(connect(addr, SignIn::With(NEW)).await.is_ok(), "the new password doesn't sign in");
        drop(stream);
    });
}

/// New Password while the keyring can't be read: the old password signs
/// in until it can, and from then on only the new one does.
#[test]
fn a_new_password_made_while_the_keyring_is_locked_is_used_once_it_opens() {
    const NEW: &str = "XYZ23-45678-ABCDE-FGHJK";
    run(async || {
        let mut rig = Rig::start(26, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);
        rig.keyring.store(false, SeqCst);
        *rig.password.lock().unwrap() = NEW.into();
        rig.after(Wake::NewPassword).await;
        assert!(connect(addr, SignIn::Right).await.is_ok(), "the old password stopped signing in before the new one could be read");

        rig.keyring.store(true, SeqCst);
        rig.wake.send(Wake::Keyring).unwrap();
        rig.after(Wake::Network).await;
        assert!(connect(addr, SignIn::With(NEW)).await.is_ok(), "the new password doesn't sign in");
        assert!(connect(addr, SignIn::Right).await.is_err(), "the old password still signs in");
    });
}

/// Wrong passwords at the lock screen, typed by the device connected,
/// count toward the limit as its wrong Remote Desktop passwords do: the
/// fifth ends its connection and turns its address away. Those told of
/// before it connected don't count.
#[test]
fn wrong_passwords_at_the_lock_screen_count_toward_the_limit() {
    run(async || {
        let mut rig = Rig::start_holding(15, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        rig.wrong_at_lock_screen(3);
        let addr = rig.at(rig.ethernet);
        let stream = connect_with(addr, SignIn::Right, async || {}).await.expect("the password");
        rig.state("a device", |s| s.connected.is_some()).await;
        rig.seen("REMOTE-1 asked for", |s| !s.asks.is_empty()).await;

        rig.wrong_at_lock_screen(2);
        // (Answered after the wrong passwords: they have been counted.)
        rig.wake.send(Wake::Network).unwrap();
        let dir = rig.dir.path().to_path_buf();
        let two = move |_: &State| Recent::load_from(&dir.join("recent.json")).connections.iter().any(|c| c.failed == 2 && c.refused.is_none());
        rig.state("two wrong passwords on their row", two).await;
        assert!(rig.recent().connections.iter().all(|c| c.refused.is_none()), "turned away after two");

        rig.wrong_at_lock_screen(3);
        until_closed(stream).await;
        let dir = rig.dir.path().to_path_buf();
        rig.state("the refusal recorded", move |_| Recent::load_from(&dir.join("recent.json")).connections.iter().any(|c| c.refused == Some(Refusal::WrongPasswords))).await;
        let refusal = rig.recent().connections.into_iter().find(|c| c.refused.is_some()).unwrap();
        assert_eq!((refusal.from.as_str(), refusal.failed), ("127.0.0.1", 5));
        let refused = connect(addr, SignIn::Right).await.expect_err("signed in after five wrong passwords");
        assert!(refused.starts_with("negotiation"), "turned away later than it should be: {refused}");
    });
}

/// The row of an address's wrong passwords holds exactly those that
/// still count toward turning it away (ten minutes): three at the lock
/// screen at minutes 0, 6 and 11 leave the first on a row of its own and
/// the two that count on another.
#[test]
fn wrong_passwords_that_age_out_keep_a_row_of_their_own() {
    run(async || {
        let mut rig = Rig::start_holding(28, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        let stream = connect_with(rig.at(rig.ethernet), SignIn::Right, async || {}).await.expect("the password");
        rig.state("a device", |s| s.connected.is_some()).await;
        rig.seen("REMOTE-1 asked for", |s| !s.asks.is_empty()).await;
        for minutes in [0, 6, 11] {
            *rig.ahead.lock().unwrap() = Duration::from_secs(minutes * 60);
            rig.wrong_at_lock_screen(1);
            // (Answered after the wrong password: it has been counted.)
            rig.after(Wake::Network).await;
        }
        let rows: Vec<_> = rig.recent().connections.iter().map(|c| (c.id != 0, c.failed)).collect();
        assert_eq!(rows, [(true, 0), (false, 1), (false, 2)]);
        drop(stream);
    });
}

/// Each connection keeps its own row in Recent Connections, by its
/// number. A wrong password from the same address while it is connected
/// (in the same second, as like as not) doesn't take the connection's
/// end, and doesn't join the wrong passwords from before the connection,
/// which keep a row of their own.
#[test]
fn a_connection_keeps_its_own_row_beside_wrong_passwords_from_its_address() {
    run(async || {
        let mut rig = Rig::start_holding(17, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);
        assert!(connect(addr, SignIn::Wrong).await.is_err());
        let stream = connect_with(addr, SignIn::Right, async || {}).await.expect("the password");
        rig.state("a device", |s| s.connected.is_some()).await;
        assert!(connect(addr, SignIn::Wrong).await.is_err());
        rig.wake.send(Wake::Disconnect).unwrap();
        until_closed(stream).await;
        // (Its end comes after both wrong passwords: all three are in.)
        rig.state("no device", |s| s.connected.is_none()).await;
        let rows: Vec<_> = rig.recent().connections.iter().map(|c| (c.id != 0, c.failed, c.ended.is_some())).collect();
        assert_eq!(rows, [(false, 1, false), (true, 0, true), (false, 1, false)]);
    });
}

/// The desktop can refuse a device after the remote password passed.
#[test]
fn a_device_refused_by_the_desktop_is_marked_turned_away() {
    run(async || {
        let mut rig = Rig::start(36, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        rig.seen.lock().unwrap().refuse = true;
        let _device = connect_with(rig.at(rig.ethernet), SignIn::Right, async || {}).await;
        rig.seen("Enter", |s| !s.asks.is_empty()).await;
        rig.state("no device", |s| s.connected.is_none()).await;
        let row = rig.recent().connections.pop().expect("the device");
        assert!(row.ended.is_some() && row.turned_away && row.did_not_sign_in, "{row:?}");
    });
}

#[test]
fn damaged_recent_connections_are_kept_beside_the_next_connection() {
    async fn visit(rig: &mut Rig) {
        let stream = connect_with(rig.at(rig.ethernet), SignIn::Right, async || {}).await.expect("the password");
        rig.state("a device", |s| s.connected.is_some()).await;
        rig.wake.send(Wake::Disconnect).unwrap();
        until_closed(stream).await;
        rig.state("no device", |s| s.connected.is_none()).await;
    }
    run(async || {
        let mut rig = Rig::start_holding(29, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        let recent = rig.dir.path().join("recent.json");
        let future = r#"{"version":42,"connections":[]}"#;
        std::fs::write(&recent, future).unwrap();
        visit(&mut rig).await;
        assert_eq!(std::fs::read_to_string(&recent).unwrap(), future);

        let damaged = rig.dir.path().join("recent.json.damaged");
        let partial = "{\"connections\": [";
        std::fs::write(&recent, partial).unwrap();
        visit(&mut rig).await;
        assert_eq!(std::fs::read_to_string(&damaged).unwrap(), partial);
        assert!(rig.recent().connections[0].ended.is_some());
        std::fs::write(&recent, "{").unwrap();
        visit(&mut rig).await;
        assert_eq!(std::fs::read_to_string(&damaged).unwrap(), partial);
        assert_eq!(std::fs::read_to_string(rig.dir.path().join("recent.json.damaged.1")).unwrap(), "{");
    });
}

/// The notices: one when a device passes the lock screen; and when the
/// person comes back to the computer (the lock screen moves the mark),
/// one for the sessions while they were away and one for each address
/// turned away, each told once.
#[test]
fn the_person_is_told_of_connections_and_refusals_once() {
    run(async || {
        let mut rig = Rig::start(16, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        // (The person was last here a minute ago.)
        let seen = rig.dir.path().join("kept/seen");
        rd::mark_seen(&seen, crate::service::now() - 60).unwrap();
        rig.wake.send(Wake::Seen).unwrap();
        rig.seen.lock().unwrap().unlocks = true;
        let addr = rig.at(rig.ethernet);
        let stream = connect_with(addr, SignIn::Right, async || {}).await.expect("the password");
        let told = rig.told(1).await;
        assert_eq!(told[0].title, "127.0.0.1 connected");
        assert!(told[0].body.contains("over Ethernet") && !told[0].sticky, "{:?}", told[0]);
        until_closed(stream).await;
        rig.state("no device", |s| s.connected.is_none()).await;
        for _ in 0..crate::limits::WRONG {
            assert!(connect(addr, SignIn::Wrong).await.is_err());
        }
        let dir = rig.dir.path().to_path_buf();
        rig.state("the refusal recorded", move |_| Recent::load_from(&dir.join("recent.json")).connections.iter().any(|c| c.refused.is_some())).await;
        assert_eq!(rig.told.lock().unwrap().len(), 1, "told before the person came back");

        rd::mark_seen(&seen, crate::service::now()).unwrap();
        rig.wake.send(Wake::Seen).unwrap();
        let told = rig.told(3).await;
        let titles: Vec<_> = told[1..].iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["127.0.0.1 was connected", "5 failed sign-ins"]);
        assert!(told[1..].iter().all(|t| t.sticky));
        assert!(told[2].body.ends_with(", from 127.0.0.1. It was refused for 10 minutes."), "{:?}", told[2]);

        // The mark again, nothing new: nothing more is said.
        rig.wake.send(Wake::Seen).unwrap();
        rig.after(Wake::Network).await;
        assert_eq!(rig.told.lock().unwrap().len(), 3);
    });
}

/// Before sign-in, a device that passed the password gets the login
/// screen from `olo-login`, named as the curtain names it. When the person
/// signs in there, the same connection goes on in the session that
/// starts: its app_server is asked for REMOTE-1 for the same device at the
/// same size, and Recent Connections keeps one connection, signed in.
#[test]
fn a_device_that_signs_in_at_the_login_screen_follows_into_the_session() {
    run(async || {
        let mut rig = Rig::start_as(10, &before(&[Network::Ethernet]), Mode::Unit).await;
        let mut login = Login::start(&rig.dir.path().join("login.sock"), Answer::LoginScreen);
        rig.state("listening", |s| s.status == Status::Listening).await;
        let stream = connect_with(rig.at(rig.ethernet), SignIn::Right, async || {}).await.expect("the right password");
        login.seen("the login screen asked for REMOTE-1", |s| !s.asks.is_empty()).await;
        let Ask::Enter { device, size } = login.seen.lock().unwrap().asks[0].clone() else { panic!("not Enter first") };
        assert_eq!((device.name.as_str(), device.network.as_str()), ("127.0.0.1", "Ethernet"));
        let asked = login::ToLogin::LoginScreen { device: login::RemoteDevice { name: device.name.clone(), network: device.network.clone() } };
        assert_eq!(login.asked.lock().unwrap().as_slice(), [asked]);

        // As olo-login does it: the login screen goes, and once the
        // session signed in to has started, olo-login says so and closes.
        login.go();
        login.seen("the login screen gone", |s| s.closed == 1).await;
        login.say.send(FromLogin::SignedIn).unwrap();
        // The session signed in to offers its socket.
        let (session, mut session_changed) = app_server(&rd::socket(&rig.dir.path().join("run"), "olo-rd-test-carried"));
        let entered = session_changed.wait_for(|_| !session.lock().unwrap().asks.is_empty());
        tokio::time::timeout(HANG_GUARD, entered).await.expect("hit the hang guard waiting for the session's Enter").unwrap();
        assert_eq!(session.lock().unwrap().asks[0], Ask::Enter { device, size });
        // (Its capture finds no display here: the connection ends.)
        until_closed(stream).await;
        rig.state("no device", |s| s.connected.is_none()).await;
        let recent = rig.recent();
        assert_eq!(recent.connections.len(), 1);
        let c = &recent.connections[0];
        assert!(c.ended.is_some() && !c.did_not_sign_in && c.refused.is_none(), "{c:?}");
    });
}

/// Before sign-in, while someone else holds the seat (`olo-login` says
/// so), a device that passed the password is turned away: no login
/// screen, no session, and Recent Connections says why.
#[test]
fn a_device_is_turned_away_while_someone_else_is_signed_in() {
    run(async || {
        let mut rig = Rig::start_as(11, &before(&[Network::Ethernet]), Mode::Unit).await;
        let login = Login::start(&rig.dir.path().join("login.sock"), Answer::Refused(login::Refusal::SomeoneSignedIn));
        rig.state("listening", |s| s.status == Status::Listening).await;
        let framed = connect_framed(rig.at(rig.ethernet), SignIn::Right, async || {}).await.expect("the right password");
        use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
        // (The device says why: “The server denied the connection.”)
        assert_eq!(why_closed(framed).await, Some(ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerDeniedConnection)));
        assert_eq!(login.asked.lock().unwrap().len(), 1);
        assert_eq!(login.seen.lock().unwrap().connections, 0);
        rig.state("no device", |s| s.connected.is_none()).await;
        assert_eq!(rig.recent().connections.iter().map(|c| c.refused).collect::<Vec<_>>(), [Some(Refusal::SomeoneSignedIn)]);
    });
}

/// Before sign-in, a device turned away after the password for any other
/// reason (here, no Olo session to sign in to) is told so, its row says it
/// never signed in, and the person isn't told it was connected.
#[test]
fn a_device_turned_away_at_the_login_screen_never_reached_a_session() {
    run(async || {
        let mut rig = Rig::start_as(21, &before(&[Network::Ethernet]), Mode::Unit).await;
        let _login = Login::start(&rig.dir.path().join("login.sock"), Answer::Refused(login::Refusal::NoOloSession));
        rig.state("listening", |s| s.status == Status::Listening).await;
        let framed = connect_framed(rig.at(rig.ethernet), SignIn::Right, async || {}).await.expect("the right password");
        use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
        assert_eq!(why_closed(framed).await, Some(ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerDeniedConnection)));
        let dir = rig.dir.path().to_path_buf();
        rig.state("its row ended", move |_| Recent::load_from(&dir.join("recent.json")).connections.iter().all(|c| c.ended.is_some())).await;
        let recent = rig.recent();
        let rows: Vec<_> = recent.connections.iter().map(|c| (c.id != 0, c.refused, c.turned_away, c.did_not_sign_in)).collect();
        assert_eq!(rows, [(true, None, true, true)]);
        let (at, now) = (recent.connections[0].at, crate::service::now());
        let told = crate::notices::away(&recent, at - 1, now + 1, now);
        assert!(told.is_empty(), "{:?}", told.iter().map(|t| &t.title).collect::<Vec<_>>());
    });
}

/// Wrong passwords at the login screen count toward the limit as wrong
/// Remote Desktop passwords do: the fifth ends the connection and turns
/// its address away. The connection, which never signed in, says so, and
/// `olo-login`'s connection is closed, so the login screen is everyone's
/// again.
#[test]
fn wrong_passwords_at_the_login_screen_count_toward_the_limit() {
    run(async || {
        let mut rig = Rig::start_as(12, &before(&[Network::Ethernet]), Mode::Unit).await;
        let mut login = Login::start(&rig.dir.path().join("login.sock"), Answer::LoginScreen);
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);
        let stream = connect_with(addr, SignIn::Right, async || {}).await.expect("the right password");
        login.seen("the login screen asked for REMOTE-1", |s| !s.asks.is_empty()).await;
        for _ in 0..crate::limits::WRONG {
            login.say.send(FromLogin::WrongPassword).unwrap();
        }
        until_closed(stream).await;
        login.closed().await;
        login.seen("the login screen let go", |s| s.closed == 1).await;
        rig.state("no device", |s| s.connected.is_none()).await;
        let recent = rig.recent();
        assert!(recent.connections.iter().any(|c| c.refused == Some(Refusal::WrongPasswords)), "{recent:?}");
        assert!(recent.connections.iter().any(|c| c.did_not_sign_in && c.ended.is_some()), "{recent:?}");
        let refused = connect(addr, SignIn::Right).await.expect_err("signed in after five wrong passwords");
        assert!(refused.starts_with("negotiation"), "turned away later than it should be: {refused}");
    });
}

/// With “Allow connections before sign-in” ticked, the session's copy
/// writes what NLA needs (the password's NT hash, the person's alone),
/// stops listening and starts the unit, so the two never answer at once.
/// Unticked, the unit removes that file, asks not to start again and
/// ends, and the session's copy listens again.
#[test]
fn the_unit_serves_before_sign_in_and_hands_back() {
    use std::os::unix::fs::PermissionsExt as _;
    run(async || {
        let mut rig = Rig::start(13, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);

        rig.settings(&before(&[Network::Ethernet]));
        assert!(rig.unit().await, "the unit wasn't started");
        let nla = rig.dir.path().join("nla");
        let text = std::fs::read_to_string(&nla).unwrap();
        assert_eq!(text, *secret::credential(PASSWORD));
        assert!(!text.contains(PASSWORD));
        assert_eq!(std::fs::metadata(&nla).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!answers(addr).await, "the session's copy still listens");

        rig.state_tx.send_replace(State::default());
        let (unit, unit_ended) = rig.run(Mode::Unit);
        rig.state("the unit listening", |s| s.status == Status::Listening).await;
        assert!(answers(addr).await);

        rig.settings(&on(&[Network::Ethernet]));
        unit.send(Wake::Settings).unwrap();
        assert!(!rig.unit().await, "the unit wasn't told not to start again");
        tokio::time::timeout(HANG_GUARD, unit_ended).await.expect("hit the hang guard waiting for the unit to end").unwrap();
        assert!(!nla.exists(), "the password's file outlived the unit");
        rig.state_tx.send_replace(State::default());
        rig.wake.send(Wake::Unit).unwrap();
        rig.state("the session's copy listening", |s| s.status == Status::Listening).await;
        assert!(answers(addr).await);
    });
}

/// “Allow connections before sign-in” ticked while the password's file
/// for it can't be written: the session's copy goes on answering and says
/// that nothing answers before sign-in, until the box is unticked or the
/// file can be written.
#[test]
fn a_password_file_that_cant_be_written_is_said() {
    run(async || {
        let mut rig = Rig::start(23, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        // (A folder where the file goes: it can't be put there.)
        let nla = rig.dir.path().join("nla");
        std::fs::create_dir(&nla).unwrap();
        rig.settings(&before(&[Network::Ethernet]));
        let s = rig.state("said", |s| s.before_sign_in_failed).await;
        assert_eq!(s.status, Status::Listening);
        assert!(answers(rig.at(rig.ethernet)).await, "the session's copy stopped answering");

        std::fs::remove_dir(&nla).unwrap();
        rig.settings(&on(&[Network::Ethernet]));
        rig.state("unsaid once unticked", |s| !s.before_sign_in_failed).await;
        rig.settings(&before(&[Network::Ethernet]));
        assert!(rig.unit().await, "the unit wasn't started once the file could be written");
        assert_eq!(std::fs::read_to_string(&nla).unwrap(), *secret::credential(PASSWORD));
    });
}

/// The unit started and ended before it said anything (it couldn't start
/// at all): the session's copy hears its process end, as systemd names
/// it, and answers again, saying that nothing answers before sign-in.
#[test]
fn the_session_copy_answers_again_when_the_unit_ends_before_it_serves() {
    run(async || {
        let mut rig = Rig::start(22, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        // (The unit's process, as systemd names it: it ends once its input
        // closes.)
        let mut unit = std::process::Command::new("cat").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
        *rig.unit_run.lock().unwrap() = UnitRun::Running(Some(unit.id().cast_signed()));
        rig.settings(&before(&[Network::Ethernet]));
        assert!(rig.unit().await, "the unit wasn't started");
        assert!(!answers(rig.at(rig.ethernet)).await, "the session's copy still listens");

        *rig.unit_run.lock().unwrap() = UnitRun::Stopped;
        drop(unit.stdin.take());
        rig.state("answering again", |s| s.status == Status::Listening && s.before_sign_in_failed).await;
        assert!(answers(rig.at(rig.ethernet)).await);
        unit.wait().unwrap();
    });
}

/// The session's copy starting again while the unit serves (after an
/// upgrade, or signing in again), with the keyring locked: it stands by,
/// leaving the unit's state alone and the unit answering.
#[test]
fn a_session_copy_that_starts_while_the_unit_serves_stands_by() {
    run(async || {
        let mut rig = Rig::start_as(24, &before(&[Network::Ethernet]), Mode::Unit).await;
        rig.state("the unit listening", |s| s.status == Status::Listening).await;
        rig.keyring.store(false, SeqCst);
        let refreshed = Arc::new(AtomicBool::new(false));
        let updated = Arc::clone(&refreshed);
        let mut world = rig.world(Mode::Session);
        world.refresh_unit = Box::new(move || {
            updated.store(true, SeqCst);
            Ok(())
        });
        let (session, rx) = mpsc::unbounded_channel();
        let ended = tokio::task::spawn_local(Service::run(world, rx));
        // (It has done what it does as it starts by the time it stops.)
        session.send(Wake::Stop).unwrap();
        tokio::time::timeout(HANG_GUARD, ended).await.expect("hit the hang guard waiting for the session's copy to end").unwrap();
        let state = State::load_from(&rig.dir.path().join("state.json"));
        assert_eq!(state.status, Status::Listening, "the unit's state was written over or taken away");
        assert!(answers(rig.at(rig.ethernet)).await, "the unit stopped answering");
        assert!(rig.units.try_recv().is_err(), "the unit was started again");
        assert!(refreshed.load(SeqCst), "the unit still names the previous version");
    });
}

#[test]
fn a_live_pid_outside_the_unit_cannot_keep_the_session_on_standby() {
    run(async || {
        let mut rig = Rig::start(37, &Settings::default()).await;
        rig.wake.send(Wake::Stop).unwrap();
        tokio::time::timeout(HANG_GUARD, rig.ended.take().unwrap()).await.expect("stopping the first copy").unwrap();
        before(&[Network::Ethernet]).save_to(&rig.dir.path().join("settings.json")).unwrap();
        let stale = State { pid: std::process::id(), status: Status::Listening, ..State::default() };
        stale.save_to(&rig.dir.path().join("state.json")).unwrap();
        let mut world = rig.world(Mode::Session);
        world.in_unit = Box::new(|_| false);
        world.unit_state = Box::new(|| UnitRun::Stopped);
        let (wake, rx) = mpsc::unbounded_channel();
        wake.send(Wake::Stop).unwrap();
        tokio::time::timeout(HANG_GUARD, Service::run(world, rx)).await.expect("the second copy did not stop");
        assert!(matches!(rig.units.try_recv(), Ok(true)), "the real unit was never started");
    });
}

#[test]
fn a_session_starting_after_switch_off_leaves_the_unit_to_finish() {
    run(async || {
        let mut rig = Rig::start_as(35, &before(&[Network::Ethernet]), Mode::Unit).await;
        rig.state("the unit listening", |s| s.status == Status::Listening).await;
        // The unit has yet to hear that it should stop. The session
        // mustn't remove its files or claim that nothing is listening.
        let nla = rig.dir.path().join("nla");
        std::fs::write(&nla, "kept").unwrap();
        Settings::default().save_to(&rig.dir.path().join("settings.json")).unwrap();
        let (session, ended) = rig.run(Mode::Session);
        session.send(Wake::Stop).unwrap();
        tokio::time::timeout(HANG_GUARD, ended).await.expect("the session's copy did not exit").unwrap();
        assert_eq!(State::load_from(&rig.dir.path().join("state.json")).status, Status::Listening);
        assert!(nla.exists());
        assert!(rig.units.try_recv().is_err());

        // A queued start has no published PID yet. The first network
        // change must leave its files alone too.
        std::fs::remove_file(rig.dir.path().join("state.json")).unwrap();
        *rig.unit_run.lock().unwrap() = UnitRun::Running(None);
        let (session, ended) = rig.run(Mode::Session);
        session.send(Wake::Network).unwrap();
        session.send(Wake::Stop).unwrap();
        tokio::time::timeout(HANG_GUARD, ended).await.expect("the session's copy did not exit").unwrap();
        assert!(nla.exists(), "the unit lost its file before it published a PID");
        assert!(rig.units.try_recv().is_err());

        // Once the unit has stopped, the stale file can go.
        rig.wake.send(Wake::Stop).unwrap();
        tokio::time::timeout(HANG_GUARD, rig.ended.take().unwrap()).await.expect("the unit did not stop").unwrap();
        *rig.unit_run.lock().unwrap() = UnitRun::Stopped;
        rig.next_version(Mode::Session).await;
        assert!(!nla.exists());
    });
}

/// Someone else enrolled for before sign-in while this unit has a device:
/// it keeps the device but stops answering, so the other account's copy
/// can listen on the same addresses, and it ends once the device goes.
#[test]
fn a_unit_no_longer_enrolled_lets_the_addresses_go() {
    run(async || {
        let mut rig = Rig::start_as(25, &before(&[Network::Ethernet]), Mode::Unit).await;
        let mut login = Login::start(&rig.dir.path().join("login.sock"), Answer::HeldAtLoginScreen);
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);
        let stream = connect_with(addr, SignIn::Right, async || {}).await.expect("the right password");
        login.seen("the login screen asked for REMOTE-1", |s| !s.asks.is_empty()).await;
        rig.state("a device", |s| s.connected.is_some()).await;

        *rig.enrolled.lock().unwrap() = Some("someone-else".into());
        let s = rig.after(Wake::Enrolled).await;
        assert!(s.connected.is_some(), "the device was let go");
        assert!(s.listening.is_empty(), "{s:?}");
        assert!(!answers(addr).await, "still answering for an account no longer enrolled");

        rig.wake.send(Wake::Disconnect).unwrap();
        until_closed(stream).await;
        tokio::time::timeout(HANG_GUARD, rig.wake.closed()).await.expect("hit the hang guard waiting for the unit to end");
        assert!(!rig.unit().await, "the unit didn't ask not to start again");
    });
}

/// “Allow connections before sign-in” unticked while the unit has a
/// device: the device stays until it goes, but the unit stops answering,
/// so no one new reaches the login screen, and it ends once the device
/// has gone.
#[test]
fn an_unticked_unit_takes_no_one_new_while_its_device_finishes() {
    run(async || {
        let mut rig = Rig::start_as(31, &before(&[Network::Ethernet]), Mode::Unit).await;
        let mut login = Login::start(&rig.dir.path().join("login.sock"), Answer::HeldAtLoginScreen);
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);
        let stream = connect_with(addr, SignIn::Right, async || {}).await.expect("the right password");
        login.seen("the login screen asked for REMOTE-1", |s| !s.asks.is_empty()).await;
        rig.state("a device", |s| s.connected.is_some()).await;

        rig.settings(&on(&[Network::Ethernet]));
        let s = rig.state("no longer listening", |s| s.listening.is_empty()).await;
        assert!(s.connected.is_some(), "the device was let go");
        assert!(!answers(addr).await, "still answering with before sign-in unticked");

        rig.wake.send(Wake::Disconnect).unwrap();
        until_closed(stream).await;
        tokio::time::timeout(HANG_GUARD, rig.wake.closed()).await.expect("hit the hang guard waiting for the unit to end");
        assert!(!rig.unit().await, "the unit didn't ask not to start again");
    });
}

/// New Password while the unit has a device and before sign-in has been
/// unticked: once the device has gone and the session's copy answers
/// again, it answers to the new password alone.
#[test]
fn a_new_password_made_while_the_unit_serves_is_used_when_the_session_answers_again() {
    const NEW: &str = "XYZ23-45678-ABCDE-FGHJK";
    run(async || {
        let mut rig = Rig::start(27, &on(&[Network::Ethernet])).await;
        let mut login = Login::start(&rig.dir.path().join("login.sock"), Answer::HeldAtLoginScreen);
        rig.state("listening", |s| s.status == Status::Listening).await;
        let addr = rig.at(rig.ethernet);
        rig.settings(&before(&[Network::Ethernet]));
        assert!(rig.unit().await, "the unit wasn't started");
        rig.state_tx.send_replace(State::default());
        let (unit, unit_ended) = rig.run(Mode::Unit);
        rig.state("the unit listening", |s| s.status == Status::Listening).await;
        let stream = connect_with(addr, SignIn::Right, async || {}).await.expect("the password");
        login.seen("the login screen asked for REMOTE-1", |s| !s.asks.is_empty()).await;

        rig.settings(&on(&[Network::Ethernet]));
        unit.send(Wake::Settings).unwrap();
        *rig.password.lock().unwrap() = NEW.into();
        rig.wake.send(Wake::NewPassword).unwrap();
        unit.send(Wake::Disconnect).unwrap();
        until_closed(stream).await;
        assert!(!rig.unit().await, "the unit wasn't told not to start again");
        tokio::time::timeout(HANG_GUARD, unit_ended).await.expect("hit the hang guard waiting for the unit to end").unwrap();
        rig.state_tx.send_replace(State::default());
        rig.wake.send(Wake::Unit).unwrap();
        rig.state("the session's copy listening", |s| s.status == Status::Listening).await;
        assert!(connect(addr, SignIn::With(NEW)).await.is_ok(), "the new password doesn't sign in");
        assert!(connect(addr, SignIn::Right).await.is_err(), "the old password still signs in");
    });
}

/// An upgrade heard while a device is at the password: the unit starts
/// again as the new program only once that device has had its answer,
/// also when the answer is ready the moment the upgrade is heard. (No
/// login screen here: the device is turned away, as it should be.)
#[test]
fn an_upgrade_waits_for_a_device_that_passed_the_password() {
    run(async || {
        let mut rig = Rig::start_as(30, &before(&[Network::Ethernet, Network::Tailscale]), Mode::Unit).await;
        rig.state("listening", |s| s.status == Status::Listening && s.listening.len() == 2).await;
        let (mut busy, free) = rig.gate.close();
        let wake = rig.wake.clone();
        let between = async || {
            // The upgrade, then the service busy until the test lets it go.
            wake.send(Wake::Upgrade).unwrap();
            wake.send(Wake::Network).unwrap();
            tokio::time::timeout(HANG_GUARD, busy.recv()).await.expect("hit the hang guard waiting for the service to be busy");
        };
        // (Let go once the password has passed: its answer waits.)
        let after_password = async || free.send(()).unwrap();
        let framed = connect_in_steps(rig.at(rig.ethernet), SignIn::Right, between, after_password).await.expect("the device was dropped for the upgrade");
        use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
        assert_eq!(why_closed(framed).await, Some(ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerDeniedConnection)));
        tokio::time::timeout(HANG_GUARD, rig.wake.closed()).await.expect("hit the hang guard waiting for the unit to start again as the new program");
        assert!(rig.recent().connections.iter().any(|c| c.id != 0 && c.turned_away), "{:?}", rig.recent());
    });
}

/// An upgrade while a device is connected, to either copy (olo-session's
/// SIGURG, or the unit's own file): the device stays, and its keys still
/// reach the desktop. Each copy tells olo-session that the upgrade waits
/// for the device (`olo-upgrade-waits/PID`), so olo-session doesn't stop
/// it 90 s later. That includes the unit, which olo-session finds when
/// the unit was started from the desktop. A marker that can't be written
/// is tried again shortly, with nothing else waking the service, and one
/// that has gone since it was written is written again at olo-session's
/// next SIGURG. Nothing is written or removed through a link, where the
/// markers' folder goes or where a marker goes. Once the device has gone,
/// the service removes the marker and starts again as the new program,
/// and the new version starts with no marker of the old one's.
#[test]
fn an_upgrade_waits_for_the_device_connected() {
    run(async || {
        // The session's copy. Where its markers' folder goes, a link to a
        // folder elsewhere, which holds a file under the copy's name.
        let mut rig = Rig::start_holding(32, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        let mut stream = connect_with(rig.at(rig.ethernet), SignIn::Right, async || {}).await.expect("the password");
        rig.state("a device", |s| s.connected.is_some()).await;
        let markers = rig.dir.path().join("run/olo-upgrade-waits");
        let marker = markers.join("Session");
        let elsewhere = rig.dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("Session"), "kept").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &markers).unwrap();

        rig.wake.send(Wake::Upgrade).unwrap();
        // (Answered after the upgrade: it has been heard.)
        let state = rig.after(Wake::Network).await;
        assert!(state.connected.is_some(), "the device was let go for the upgrade");
        // (Refused there, the marker is tried again: in a folder of its own
        // once the link has gone.)
        std::fs::remove_file(&markers).unwrap();
        let (written_tx, mut written) = mpsc::unbounded_channel();
        let _watch = olo_watch::watch([marker.clone()], move |_| {
            let _ = written_tx.send(());
        })
        .expect("inotify");
        while !marker.exists() {
            tokio::time::timeout(HANG_GUARD, written.recv()).await.expect("hit the hang guard waiting for the marker to be tried again").unwrap();
        }
        std::fs::remove_file(&marker).unwrap();
        rig.wake.send(Wake::Upgrade).unwrap();
        rig.after(Wake::Network).await;
        assert!(marker.exists(), "a marker gone since it was written wasn't written again at the next SIGURG");
        press_a(&mut stream).await;
        rig.seen("the device's key after the upgrade", pressed_a).await;

        // A replacement service may have created its own marker by the
        // time the old device disconnects.
        let previous = rig.dir.path().join("previous");
        std::fs::rename(&markers, &previous).unwrap();
        std::fs::create_dir(&markers).unwrap();
        std::fs::write(&marker, "").unwrap();
        rig.wake.send(Wake::Disconnect).unwrap();
        until_closed(stream).await;
        let exit = tokio::time::timeout(HANG_GUARD, rig.ended.take().unwrap()).await.expect("hit the hang guard waiting for the copy to start again as the new program");
        assert_eq!(exit.unwrap(), Exit::Upgrade);
        assert!(!previous.join("Session").exists(), "the marker outlived the old version");
        assert!(marker.exists(), "the new version lost its marker");
        // The new version, in the same process: a marker found under its
        // pid isn't its own. Through a link where the folder goes, nothing
        // is removed.
        std::fs::write(&marker, "").unwrap();
        rig.next_version(Mode::Session).await;
        assert!(!marker.exists(), "the new version kept the old one's marker");
        std::fs::remove_dir(&markers).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &markers).unwrap();
        rig.next_version(Mode::Session).await;
        assert_eq!(std::fs::read_to_string(elsewhere.join("Session")).ok().as_deref(), Some("kept"), "a file elsewhere was written or removed through the link");

        // The unit, its device at the login screen.
        let mut unit = Rig::start_as(33, &before(&[Network::Ethernet]), Mode::Unit).await;
        let mut login = Login::start(&unit.dir.path().join("login.sock"), Answer::HeldAtLoginScreen);
        unit.state("listening", |s| s.status == Status::Listening).await;
        let mut stream = connect_with(unit.at(unit.ethernet), SignIn::Right, async || {}).await.expect("the password");
        login.seen("the login screen asked for REMOTE-1", |s| !s.asks.is_empty()).await;
        unit.state("a device", |s| s.connected.is_some()).await;
        // (A link where the marker goes, to a file of someone else's.)
        let marker = unit.dir.path().join("run/olo-upgrade-waits/Unit");
        let elsewhere = unit.dir.path().join("elsewhere");
        std::fs::write(&elsewhere, "kept").unwrap();
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &marker).unwrap();

        unit.wake.send(Wake::Upgrade).unwrap();
        let state = unit.after(Wake::Network).await;
        assert!(state.connected.is_some(), "the unit let the device go for the upgrade");
        assert!(std::fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file()), "the unit didn't tell olo-session that the upgrade waits for the device");
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "kept", "the marker was written through the link");
        press_a(&mut stream).await;
        login.seen("the device's key after the upgrade", pressed_a).await;

        unit.wake.send(Wake::Disconnect).unwrap();
        until_closed(stream).await;
        let exit = tokio::time::timeout(HANG_GUARD, unit.ended.take().unwrap()).await.expect("hit the hang guard waiting for the unit to start again as the new program");
        assert_eq!(exit.unwrap(), Exit::Upgrade);
        assert!(!marker.exists(), "the marker outlived the unit's old version");
    });
}

#[test]
fn both_unit_commands_keep_the_literal_program_path() {
    let dir = test_dir::new("remote-unit-");
    let folder = dir.path().join("Olo $5 $$ ${HOME} 100% 東京");
    std::fs::create_dir(&folder).unwrap();
    let exe = folder.join(rd::PROGRAM);
    let file = dir.path().join(rd::UNIT);
    assert!(crate::service::write_unit_in(dir.path(), &exe).unwrap());
    let unit = std::fs::read_to_string(&file).unwrap();
    let commands: Vec<_> = unit.lines().filter(|line| line.starts_with("Exec")).collect();
    let quoted = dir.path().join("Olo $5 $$ ${HOME} 100%% 東京").join(rd::PROGRAM);
    assert_eq!(commands, [format!("ExecStart=\"{}\" --before-sign-in", quoted.display()), format!("ExecStopPost=\"{}\" --restore-sound", quoted.display())]);
    assert!(!crate::service::write_unit_in(dir.path(), &exe).unwrap());

    // systemd checks the decoded executable name, even inside quotes.
    // Keep the last working unit when an upgrade moved to such a path.
    for name in [r"Olo\tools", "Olo's", "Olo \"work\"", "Olo\ttools", "Olo\nbuild", "Olo\rbuild", "Olo\x01", "Olo\x7f"] {
        let bad = dir.path().join(name).join(rd::PROGRAM);
        assert!(crate::service::write_unit_in(dir.path(), &bad).is_err(), "installed an unusable unit for {name:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), unit);
    }
}

/// An upgrade and a stop heard together while nothing is connected
/// (olo-session's SIGURG, then its SIGTERM): the service stops, and
/// doesn't carry on as the new version after olo-session has let it go.
#[test]
fn a_stop_heard_with_an_upgrade_stops() {
    run(async || {
        let mut rig = Rig::start(34, &on(&[Network::Ethernet])).await;
        rig.state("listening", |s| s.status == Status::Listening).await;
        rig.wake.send(Wake::Upgrade).unwrap();
        rig.wake.send(Wake::Stop).unwrap();
        let exit = tokio::time::timeout(HANG_GUARD, rig.ended.take().unwrap()).await.expect("hit the hang guard waiting for the service to end");
        assert_eq!(exit.unwrap(), Exit::Stopped);
    });
}

/// app_server busy for a moment (its socket there, `KeepAwake` not
/// taken): asked again soon, with nothing changing where its socket is to
/// say so, and held from then on until let go.
#[test]
fn keeping_awake_is_asked_again_when_app_server_didnt_take_it() {
    use std::io::{BufRead as _, Read as _, Write as _};
    let dir = test_dir::new("olo-rd-");
    let path = dir.path().join("app_server");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let (asked_tx, asked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for reply in [olo_protocol::Reply::Error { message: "busy".into() }, olo_protocol::Reply::Ok] {
            let Ok((stream, _)) = listener.accept() else { return };
            let mut line = String::new();
            std::io::BufReader::new(&stream).read_line(&mut line).unwrap();
            let mut out = serde_json::to_vec(&reply).unwrap();
            out.push(b'\n');
            (&stream).write_all(&out).unwrap();
            let _ = asked_tx.send((serde_json::from_str::<olo_protocol::Request>(&line).unwrap(), stream));
        }
    });
    // (Following the socket itself, as the session's copy does.)
    let at = path.clone();
    let awake = crate::service::app_server_awake(move || Some(at.clone()), path.clone());
    let (first, _) = asked.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for KeepAwake");
    let (again, mut held) = asked.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for KeepAwake to be asked again");
    let keep_awake = olo_protocol::Request::KeepAwake { why: "Remote Desktop".into(), sleep_only: true };
    assert_eq!((first, again), (keep_awake.clone(), keep_awake));
    // Let go: the connection held closes.
    drop(awake);
    held.set_read_timeout(Some(HANG_GUARD)).unwrap();
    assert_eq!(held.read(&mut [0u8; 16]).expect("hit the hang guard waiting for KeepAwake to be let go"), 0);
}

/// `olo remote-desktop status` says whether anything answers before
/// sign-in as it is, not as it is ticked: the unit, listening, answers;
/// the session's copy answering instead says why nothing does. And the
/// unit that can't read the password written for it says so in its own
/// words. (Which copy serves, the command reads from systemd, which a test
/// can't make say it.)
#[test]
fn status_says_whether_anything_answers_before_sign_in() {
    let settings = before(&[Network::Ethernet]);
    let listening = State { status: Status::Listening, ..State::default() };
    let say = |state: &State, by_unit| crate::report(&settings, state, &Recent::default(), by_unit, false).unwrap();
    assert!(say(&listening, true).contains("\nBefore sign-in: answers\n"), "{}", say(&listening, true));
    let instead = State { before_sign_in_failed: true, ..listening.clone() };
    assert!(say(&instead, false).contains("\nBefore sign-in: doesn't answer, because its service isn't running (olo-remote-desktop.service)\n"), "{}", say(&instead, false));
    let unreadable = State { status: Status::CantStart { why: rd::CantStart::Password }, ..State::default() };
    let said = say(&unreadable, true);
    assert!(said.starts_with("Remote Desktop: On, but its password for before sign-in can't be read.\n") && said.contains("\nBefore sign-in: doesn't answer\n"), "{said}");
    let json: serde_json::Value = serde_json::from_str(&crate::report(&settings, &listening, &Recent::default(), true, true).unwrap()).unwrap();
    assert_eq!((json["before_sign_in"].as_bool(), json["answers_before_sign_in"].as_bool()), (Some(true), Some(true)));
}

/// Invariant 16: a crash that left sound with Remote Desktop's own
/// output (its marker written, the output the default) gets it back
/// from `--restore-sound`: the speakers the default again, Remote
/// Desktop's output gone, their volume untouched.
#[test]
#[ignore = "live: a private sound server (tools/dev/pw-sandbox DIR start, then the test binary run under its env)"]
fn sound_comes_back_after_a_crash() {
    use crate::sound::OUTPUT;
    use olo_system::audio;
    // Only in a pw-sandbox (the sound server it reaches and the files it
    // writes are the sandbox's, never the person's), one sound test at a
    // time.
    let _sandbox = crate::sound::tests::sandboxed();
    /// Wait for the sound server to get there (WirePlumber makes a new
    /// default the default a moment after it's asked).
    fn until(what: &str, ok: impl Fn(&mut audio::Streams) -> bool + Send + 'static) {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut streams = audio::Streams::open().unwrap();
            while !ok(&mut streams) {
                streams.wait().unwrap();
            }
            let _ = done.send(());
        });
        finished.recv_timeout(HANG_GUARD).unwrap_or_else(|_| panic!("hit the hang guard waiting for {what}"));
    }
    let mut streams = audio::Streams::open().unwrap();
    let speakers = streams.default_output().unwrap();
    let volume = streams.default_volume().unwrap();
    // What a crash in the middle of a connection leaves.
    let marker = olo_protocol::remote_desktop::kept_dir().join("sound.json");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, format!("{{\"default\":\"{speakers}\"}}")).unwrap();
    audio::add_output(OUTPUT, "Remote Desktop").unwrap();
    audio::make_default_output_for_now(OUTPUT).unwrap();
    until("Remote Desktop's output the default", |s| s.default_output().unwrap() == OUTPUT);

    crate::sound::restore().unwrap();
    // (Read once the speakers are the default again: for a moment between,
    // there is none.)
    let back = speakers.clone();
    until("the speakers the default again, at their volume", move |s| s.default_output().unwrap() == back && s.output(OUTPUT).unwrap().is_none() && s.default_volume().ok() == Some(volume));
    assert!(!marker.exists());
}
