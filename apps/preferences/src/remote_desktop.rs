//! Remote Desktop (issue #152): using this computer from another device
//! with any RDP app. Olo's own service (`olo-remote-desktop`) answers on
//! the networks ticked here. This panel turns it on and off, says how it
//! stands and which device is connected, shows what another device needs
//! to connect, and lists the connections of late.
//!
//! The panel reads what the service publishes (its state, in the runtime
//! folder), its recent connections and its certificate, and writes its
//! settings. A worker thread does all of that, and follows those files
//! (inotify), so a change shows at once and nothing waits on the disk
//! while a window draws. The password is read from the keyring on the
//! same worker, only to be shown or copied, and the panel forgets it when
//! its window closes. Agents and scripts can't turn Remote Desktop on,
//! tick a network, allow connections before sign-in or read the password
//! (the design's invariant 11): on an Agent Screen the panel offers none
//! of it.

use std::{
    io::Read as _,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use olo_kit::{
    FontWeight, InteractiveElement as _, IntoElement as _, ParentElement as _, Styled as _, WindowCx, canvas, div, metrics as m, px, style, theme,
    widgets::{Button, CheckBox, Column, ColumnListView, Light, ListModel, StringView, Tone, inline_warning, light, list::list_height, open_alert},
};
use olo_protocol::remote_desktop::{self as rd, CantListen, CantStart, Connection, Network, Recent, Refusal, Settings, State as Published, Status};
use olo_sync::Mutex;
use zeroize::Zeroizing;

use crate::{Msg, PanelView, form::Ui};

/// The right column's width (Listen On and the options).
const RIGHT: f32 = 330.0;
/// Between the two columns.
const COLUMN_GAP: f32 = 24.0;
/// A row of To Connect, and the room between two (one row's buttons
/// clear of the next's).
const ROW: f32 = 20.0;
const ROW_GAP: f32 = m::TIGHT;
/// Between two buttons of a To Connect row.
const BUTTON_GAP: f32 = 8.0;
/// A row of Listen On's list: its check box, and room to the next.
const NETWORK_ROW: f32 = m::MARK_ROW + m::TIGHT;
/// Recent Connections' columns (From has the rest; Lasted is at least
/// this, and wider where a language's words for it are), and the rows it
/// shows before it scrolls.
const WHEN: f32 = 150.0;
const LASTED: f32 = 200.0;
const RECENT_ROWS: usize = 3;
/// The device's panel: its inset (across, down) and its monitor's side.
const DEVICE_INSET: (f32, f32) = (14.0, 12.0);
const DEVICE_MARK: f32 = 32.0;

/// What the panel knows, read from the service's files on the worker.
#[derive(Default)]
struct Shared {
    /// The files have been read once. Until then the window isn't shown,
    /// briefly (`holds`).
    read: bool,
    /// The settings have been read (a missing file is the defaults).
    /// Until they are, nothing in the panel can be changed, since a change
    /// would save the defaults over what the person chose, and the status
    /// line says what the service does.
    known: bool,
    /// The settings as the panel shows them: the file's, with the changes
    /// made here that the worker hasn't written yet.
    settings: Settings,
    /// The settings as the file last had them, read or written: what is
    /// in force when a change can't be saved.
    on_disk: Settings,
    /// Changes sent to the worker and not written yet. While there are
    /// any, a reading of the file leaves `settings` as they are, or it
    /// would put back what was there before them.
    unsaved: u32,
    published: Published,
    recent: Recent,
    /// The certificate's SHA-256 (None: none made yet, so Remote Desktop
    /// was never on, or it can't be read).
    fingerprint: Option<String>,
    /// A certificate has been made (its file is there, readable or not).
    certificate: bool,
    /// Who may answer before sign-in on this computer.
    enrolled: Option<String>,
    /// Olo's login screen runs on this computer.
    login_screen: bool,
    /// The home folder can't be read until its owner signs in
    /// (systemd-homed).
    home_locked: bool,
    /// The person at the computer, by name.
    me: String,
    /// The password, while it's shown.
    password: Option<Zeroizing<String>>,
    /// Counts every Show, Hide and Turn Off, and each closing of the
    /// window: a password read for an earlier one is dropped, never
    /// shown.
    shows: u64,
    /// A new password is in the keyring, and the service couldn't be told
    /// to read it: it still takes the old one until Try Again tells it.
    untold: bool,
    /// An administrator's password is being asked for.
    enrolling: bool,
    /// What went wrong last, said under the control it was about.
    said: Option<(Said, String)>,
    /// Windows not shown until the files are read (let go as they are).
    holds: Vec<olo_kit::FirstShowHold>,
}

impl Shared {
    /// The password shown is hidden, and any reading of it on its way is
    /// dropped when it comes.
    fn hide(&mut self) {
        self.shows += 1;
        self.password = None;
    }
}

/// Which control a problem is said under.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Said {
    /// The main check box: a change that couldn't be saved.
    Settings,
    Password,
    /// Show or Copy found the keyring locked. Unlocking clears this
    /// message without repeating either request.
    LockedPassword,
    BeforeSignIn,
}

enum Job {
    /// Read the files again: the first time, and whenever one changes.
    Read,
    /// Write the settings as the panel shows them when the worker comes
    /// to it, never as they were when it was asked: two changes made at
    /// once on two threads (the enrolment's and the window's) would
    /// otherwise reach the disk in the wrong order, the older last. The
    /// program runs on until they are written, so closing the window
    /// right after a change keeps it.
    Save(olo_kit::ExpectedWindow),
    /// Read the password to show it, for the Show counted so (`shows`).
    Show(u64),
    /// Read the password and copy it, for this many seconds.
    Copy(u32),
    /// The clipboard has the password, or why it hasn't.
    Copied(Result<(), String>),
    NewPassword(olo_kit::ExpectedWindow),
    /// Tell the service again to read the new password (`untold`).
    Tell(olo_kit::ExpectedWindow),
}

/// What the worker reads and writes: the files and the keyring
/// ([`System`]), or in a test what it lets through when it chooses.
trait Io: Send + 'static {
    /// Wake `again` whenever one of the files read changes.
    fn follow(&self, again: Box<dyn Fn() + Send + Sync>);
    fn read(&self) -> Reading;
    fn save(&self, settings: &Settings) -> std::io::Result<()>;
    fn locked(&self) -> bool;
    fn password(&self) -> Result<Option<Zeroizing<String>>, String>;
    /// A new password, stored in the keyring.
    fn renew(&self) -> Result<Zeroizing<String>, String>;
    /// Tell the service a new password is in the keyring.
    fn tell(&self) -> std::io::Result<()>;
}

/// The computer's own files and keyring.
struct System;

impl Io for System {
    fn follow(&self, again: Box<dyn Fn() + Send + Sync>) {
        // The service's files, the certificate, who is enrolled, and
        // olo-login's socket (it comes and goes with the login screen).
        let followed = [Settings::path(), Published::path(), Recent::path(), cert_path(), olo_greet::remote::enrolled_path(Path::new("/")), PathBuf::from(olo_greet::remote::SOCKET), olo_xdg::runtime_dir().join("olo-secrets.json")];
        // (The app's for as long as it runs, as the link is.)
        std::mem::forget(olo_kit::watch::watch(followed, move |_| again()));
    }

    fn read(&self) -> Reading {
        Reading::now()
    }

    fn save(&self, settings: &Settings) -> std::io::Result<()> {
        settings.save()
    }

    fn locked(&self) -> bool {
        olo_system::secrets::locked()
    }

    fn password(&self) -> Result<Option<Zeroizing<String>>, String> {
        olo_system::remote_desktop::read()
    }

    fn renew(&self) -> Result<Zeroizing<String>, String> {
        olo_system::remote_desktop::renew()
    }

    fn tell(&self) -> std::io::Result<()> {
        rd::tell_new_password(&rd::new_password_path())
    }
}

struct Link {
    shared: Arc<Mutex<Shared>>,
    jobs: mpsc::Sender<Job>,
    /// A reading is on its way: changes that come before it's done need
    /// no other.
    reading: Arc<AtomicBool>,
    proxy: olo_kit::Proxy,
}

impl Link {
    /// The link and its worker, which reads and writes through `io`.
    fn start(proxy: olo_kit::Proxy, io: impl Io) -> Link {
        let (jobs, todo) = mpsc::channel();
        let reading = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (sh, out, tell, read) = (shared.clone(), proxy.clone(), jobs.clone(), reading.clone());
        if let Err(e) = std::thread::Builder::new().name("remote-desktop".into()).spawn(move || work(&sh, &out, tell, &read, &io, &todo)) {
            // Nothing can be read or saved, so nothing in the panel can be
            // changed (the settings stay unknown).
            tracing::warn!("remote desktop: the panel's worker can't be started: {e}");
            shared.lock().unwrap().read = true;
        }
        Link { shared, jobs, reading, proxy }
    }

    fn redraw(&self) {
        self.proxy.send(Msg::Redraw);
    }

    /// The files read again on the worker.
    fn read_again(&self) {
        read_again(&self.jobs, &self.reading);
    }

    /// `job` sent to the worker; where the worker isn't there to do it
    /// (it ended), `failed` says so instead.
    fn ask(&self, job: Job, failed: impl FnOnce(&mut Shared)) {
        if self.jobs.send(job).is_err() {
            failed(&mut self.shared.lock().unwrap());
            self.redraw();
        }
    }

    /// The settings changed here: shown at once, saved on the worker.
    /// Nothing changes before the settings are known.
    fn change(&self, f: impl FnOnce(&mut Settings)) {
        {
            let mut s = self.shared.lock().unwrap();
            if !s.known {
                return;
            }
            f(&mut s.settings);
            s.unsaved += 1;
            // (Turned off: Hide can't be pressed, so nothing stays shown.)
            if !s.settings.enabled {
                s.hide();
            }
        }
        self.ask(Job::Save(olo_kit::expect_window()), |s| {
            s.unsaved = s.unsaved.saturating_sub(1);
            s.said = Some((Said::Settings, olo_kit::words::tr("The change could not be saved.").into()));
            if s.unsaved == 0 {
                s.settings = s.on_disk.clone();
            }
            if !s.settings.enabled {
                s.hide();
            }
        });
        self.redraw();
    }

    /// Show pressed, or Hide: a shown password hidden, else read to be
    /// shown.
    fn show_or_hide(&self) {
        let asked = {
            let mut s = self.shared.lock().unwrap();
            let showing = s.password.is_some();
            s.hide();
            (!showing).then_some(s.shows)
        };
        match asked {
            Some(asked) => self.ask(Job::Show(asked), |s| s.said = Some((Said::Password, unreadable()))),
            None => self.redraw(),
        }
    }

    /// Make New Password chosen.
    fn new_password(&self) {
        self.ask(Job::NewPassword(olo_kit::expect_window()), |s| s.said = Some((Said::Password, olo_kit::words::tr("A new password could not be made.").into())));
    }

    /// Try Again pressed: the service told again of the new password.
    fn tell_again(&self) {
        self.ask(Job::Tell(olo_kit::expect_window()), |_| {});
    }

    /// The panel's window closed: the password shown is hidden, and one
    /// still being read is never shown.
    fn closed(&self) {
        self.shared.lock().unwrap().hide();
    }
}

fn unreadable() -> String {
    olo_kit::words::tr("The Remote Desktop password could not be read.").to_owned()
}

fn read_again(jobs: &mpsc::Sender<Job>, reading: &AtomicBool) {
    if !reading.swap(true, Ordering::AcqRel) {
        let _ = jobs.send(Job::Read);
    }
}

/// The certificate's file (public: its key is another).
fn cert_path() -> PathBuf {
    rd::kept_dir().join("cert.pem")
}

/// The certificate's SHA-256 as `AA:BB:…`, as the service gives it. None
/// for anything that isn't a certificate's PEM, an empty one too.
fn fingerprint_of(pem: &str) -> Option<String> {
    use rustls::pki_types::{CertificateDer, pem::PemObject as _};
    use sha2::Digest as _;
    let cert = CertificateDer::from_pem_slice(pem.as_bytes()).ok()?;
    rustls::server::ParsedCertificate::try_from(&cert).ok()?;
    Some(sha2::Sha256::digest(cert.as_ref()).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"))
}

/// `user`'s home folder is one systemd-homed keeps locked until sign-in.
fn home_locked(user: &str) -> bool {
    !user.is_empty() && Path::new("/var/lib/systemd/home").join(format!("{user}.identity")).exists()
}

/// What the files say, read on the worker.
struct Reading {
    settings: Option<Settings>,
    published: Published,
    recent: Recent,
    fingerprint: Option<String>,
    certificate: bool,
    enrolled: Option<String>,
    login_screen: bool,
    home_locked: bool,
    me: String,
}

impl Reading {
    fn now() -> Reading {
        let published = Published::load();
        // (The listener's own, where the service runs: the file may be
        // newer than what it listens with, after a restore.)
        let (fingerprint, certificate) = match &published.fingerprint {
            Some(print) => (Some(print.clone()), true),
            None => match olo_system::remote_desktop::read_identity_file(&cert_path()) {
                Ok(Some(pem)) => (fingerprint_of(&pem), true),
                Ok(None) => (None, false),
                Err(_) => (None, true),
            },
        };
        let user = olo_system::auth::current_user().unwrap_or_default();
        let me = if published.user.is_empty() { user.clone() } else { published.user.clone() };
        // A look headless (`OLO_REMOTE_DESKTOP_DEMO`): Olo's login screen
        // here and the person enrolled, which a test desktop can't have.
        let demo = std::env::var_os("OLO_REMOTE_DESKTOP_DEMO").is_some();
        Reading {
            // (None when it can't be read now: the panel keeps what it
            // showed.)
            settings: Settings::read_from(&Settings::path()).inspect_err(|e| tracing::warn!("remote desktop: the settings can't be read: {e}")).ok(),
            recent: Recent::load(),
            fingerprint,
            certificate,
            enrolled: if demo { Some(me.clone()) } else { olo_greet::remote::enrolled(Path::new("/"), true) },
            login_screen: demo || Path::new(olo_greet::remote::SOCKET).exists(),
            home_locked: !demo && home_locked(&user),
            me,
            published,
        }
    }

    fn apply(self, s: &mut Shared) {
        // (None, read before: the panel keeps what it showed, and a change
        // saves it over what can't be read. Never read: nothing can be
        // changed yet.)
        if let Some(settings) = self.settings {
            if s.unsaved == 0 {
                s.settings = settings.clone();
                // Changed on disk since the failed save (another window, or
                // a person by hand): the panel shows what is there now, so
                // the old failure no longer applies.
                if settings != s.on_disk && s.said.as_ref().is_some_and(|(what, _)| *what == Said::Settings) {
                    s.said = None;
                }
            }
            s.on_disk = settings;
            s.known = true;
        }
        if !s.settings.enabled {
            s.hide();
        }
        // A service that restarted (or stopped) read the keyring afresh,
        // so an untold new password no longer waits to be told.
        if self.published.pid != s.published.pid {
            s.untold = false;
        }
        s.published = self.published;
        s.recent = self.recent;
        s.fingerprint = self.fingerprint;
        s.certificate = self.certificate;
        s.enrolled = self.enrolled;
        s.login_screen = self.login_screen;
        s.home_locked = self.home_locked;
        s.me = self.me;
        s.read = true;
    }
}

/// Test data (the layout lint): the panel at its tallest. A device
/// connected over Tailscale that asked for no sound, the password shown,
/// Tailscale, a Wi-Fi network with a long name and Ethernet all ticked and
/// here, no login screen, and connections of the week with refusals among
/// them; never the real files.
fn test_shared() -> Shared {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    // (A name as long as Wi-Fi allows: the row cuts it short.)
    let wifi = Network::Wifi { ssid: "Harbor Lane Guest Network 5 GHz".into() };
    let listening = |network: &Network, address: &str| rd::Listening { network: network.clone(), address: address.into() };
    let present = |network: &Network, address: &str| rd::Present { network: network.clone(), addresses: vec![address.into()] };
    let published = Published {
        pid: std::process::id(),
        status: Status::Listening,
        listening: vec![listening(&Network::Tailscale, "100.101.102.103"), listening(&wifi, "192.168.1.24"), listening(&Network::Ethernet, "10.0.40.17")],
        networks: vec![present(&Network::Tailscale, "100.101.102.103"), present(&wifi, "192.168.1.24"), present(&Network::Ethernet, "10.0.40.17")],
        tailscale_name: Some("studio.tail1a2b.ts.net".into()),
        user: "sam".into(),
        fingerprint: None,
        connected: Some(rd::Connected { id: 4, name: "sam-macbook".into(), address: "100.88.7.21".into(), network: Network::Tailscale, since: now - 1_800, speakers_silent: true, takes_sound: false }),
        password_unreadable: false,
        before_sign_in_failed: false,
    };
    let row = |id: u64, at: u64, from: &str, address: &str, ended: Option<u64>, refused: Option<Refusal>, failed: u32| Connection {
        id,
        at,
        from: from.into(),
        address: address.into(),
        network: Network::Tailscale,
        ended,
        refused,
        did_not_sign_in: false,
        turned_away: false,
        failed,
    };
    let recent = Recent {
        connections: vec![
            row(1, now - 400_000, "sam-phone", "100.90.3.8", Some(now - 399_640), None, 0),
            row(0, now - 100_000, "100.77.20.5", "100.77.20.5", None, None, 3),
            row(0, now - 60_000, "kim-laptop", "100.71.4.2", None, Some(Refusal::SomeoneSignedIn), 0),
            row(4, now - 1_800, "sam-macbook", "100.88.7.21", None, None, 0),
        ],
    };
    let settings = Settings { enabled: true, networks: Some(vec![Network::Tailscale, wifi, Network::Ethernet]), before_sign_in: true, ..Settings::default() };
    Shared {
        read: true,
        known: true,
        on_disk: settings.clone(),
        settings,
        published,
        recent,
        fingerprint: Some("3A:9F:12:C4:7B:E0:55:D1:08:6E:9A:2F:41:B7:CC:13:F2:60:8D:3E:A5:19:74:0B:E8:D6:21:9C:5F:B0:47:AE".into()),
        certificate: true,
        enrolled: Some("sam".into()),
        me: "sam".into(),
        password: Some(Zeroizing::new("K7QMW-9RTXA-3FHJP-VC4ND".into())),
        ..Shared::default()
    }
}

/// The panel's link to the files and the keyring (one for the app),
/// telling the windows through `proxy` when anything changes.
fn link(proxy: olo_kit::Proxy) -> &'static Link {
    static LINK: OnceLock<Link> = OnceLock::new();
    LINK.get_or_init(|| {
        if cfg!(test) {
            // (No worker: the lint draws the panel, and presses nothing.)
            let (jobs, _) = mpsc::channel();
            return Link { shared: Arc::new(Mutex::new(test_shared())), jobs, reading: Arc::new(AtomicBool::new(false)), proxy };
        }
        Link::start(proxy, System)
    })
}

/// The worker: what touches the disk or the keyring, in turn. It follows
/// the files first, then reads them, then does what it's asked.
fn work(shared: &Mutex<Shared>, proxy: &olo_kit::Proxy, tell: mpsc::Sender<Job>, reading: &Arc<AtomicBool>, io: &dyn Io, todo: &mpsc::Receiver<Job>) {
    let read = reading.clone();
    let told = tell.clone();
    io.follow(Box::new(move || read_again(&told, &read)));
    read_again(&tell, reading);
    let said = |what: Said, text: String| {
        shared.lock().unwrap().said = Some((what, text));
        proxy.send(Msg::Redraw);
    };
    // (A Show or a Copy that worked takes back what the last one said.)
    let unsaid = |s: &mut Shared, what: Said| {
        if s.said.as_ref().is_some_and(|(w, _)| *w == what || *w == Said::LockedPassword && what == Said::Password) {
            s.said = None;
        }
    };
    let password = || {
        if io.locked() {
            return Err(Said::LockedPassword);
        }
        match io.password() {
            Ok(Some(value)) => Ok(value),
            // The keyring may have locked since the first check.
            Err(_) if io.locked() => Err(Said::LockedPassword),
            _ => Err(Said::Password),
        }
    };
    // The service reads its password again; the settings are left as
    // they are. Until it has been told, the panel says so and offers to
    // tell it again.
    let tell_service = || {
        let told = io.tell();
        if let Err(e) = &told {
            tracing::warn!("remote desktop: the service can't be told of the new password: {e}");
        }
        shared.lock().unwrap().untold = told.is_err();
        proxy.send(Msg::Redraw);
    };
    while let Ok(job) = todo.recv() {
        match job {
            Job::Read => {
                reading.store(false, Ordering::Release);
                let now = io.read();
                let waiting = matches!(shared.lock().unwrap().said, Some((Said::LockedPassword, _)));
                let unlocked = waiting && !io.locked();
                let holds = {
                    let mut s = shared.lock().unwrap();
                    now.apply(&mut s);
                    if unlocked {
                        unsaid(&mut s, Said::LockedPassword);
                    }
                    std::mem::take(&mut s.holds)
                };
                proxy.send(Msg::Redraw);
                drop(holds);
            }
            Job::Save(running) => {
                let settings = shared.lock().unwrap().settings.clone();
                let saved = io.save(&settings);
                {
                    let mut s = shared.lock().unwrap();
                    s.unsaved = s.unsaved.saturating_sub(1);
                    match saved {
                        Ok(()) => {
                            if !settings.enabled {
                                s.untold = false;
                            }
                            s.on_disk = settings;
                            unsaid(&mut s, Said::Settings);
                        }
                        Err(e) => {
                            tracing::warn!("remote desktop: the settings can't be saved: {e}");
                            s.said = Some((Said::Settings, olo_kit::words::tr("The change could not be saved.").into()));
                            // (Nothing else on its way: the panel shows what
                            // is in force, and the service still does it.
                            // Back off, a Show asked for meanwhile is
                            // dropped, as Hide can't be pressed.)
                            if s.unsaved == 0 {
                                s.settings = s.on_disk.clone();
                                if !s.settings.enabled {
                                    s.hide();
                                }
                            }
                        }
                    }
                }
                proxy.send(Msg::Redraw);
                drop(running);
            }
            Job::Show(asked) => {
                let read = password();
                let mut s = shared.lock().unwrap();
                // (Hidden since, turned off, or its window closed.)
                if s.shows != asked || !s.settings.enabled {
                    continue;
                }
                match read {
                    Ok(p) => {
                        s.password = Some(p);
                        unsaid(&mut s, Said::Password);
                    }
                    Err(what) => s.said = Some((what, unreadable())),
                }
                drop(s);
                proxy.send(Msg::Redraw);
            }
            Job::Copy(seconds) => match password() {
                Ok(p) => {
                    let told = tell.clone();
                    olo_kit::copy::secret(&p, Duration::from_secs(u64::from(seconds)), move |went| _ = told.send(Job::Copied(went.map_err(|e| e.to_string()))));
                }
                Err(what) => said(what, unreadable()),
            },
            Job::Copied(Ok(())) => {
                unsaid(&mut shared.lock().unwrap(), Said::Password);
                proxy.send(Msg::Redraw);
            }
            Job::Copied(Err(e)) => said(Said::Password, olo_kit::tr!("“{}” couldn’t be copied: {}.", olo_kit::words::tr("Password"), e)),
            Job::NewPassword(running) => {
                match io.renew() {
                    Ok(p) => {
                        {
                            let mut s = shared.lock().unwrap();
                            if s.password.is_some() {
                                s.password = Some(p);
                            }
                            unsaid(&mut s, Said::Password);
                        }
                        tell_service();
                    }
                    Err(e) => {
                        tracing::warn!("remote desktop: no new password: {e}");
                        said(Said::Password, olo_kit::words::tr("A new password could not be made.").into());
                    }
                }
                drop(running);
            }
            Job::Tell(running) => {
                tell_service();
                drop(running);
            }
        }
    }
}

/// Let the person's Remote Desktop answer before sign-in: Olo Doctor
/// asks for an administrator's password and enrols them, on a thread of
/// its own (the question can stay open a while). Ticked once it has. The
/// program runs on until then, so closing the window meanwhile keeps
/// what the administrator allowed.
fn enrol(link: &'static Link) {
    {
        let mut s = link.shared.lock().unwrap();
        if s.enrolling {
            return;
        }
        s.enrolling = true;
        s.said = None;
    }
    link.redraw();
    let running = olo_kit::expect_window();
    let failed = || Some((Said::BeforeSignIn, olo_kit::words::tr("Connections before sign-in could not be allowed.").to_owned()));
    let started = std::thread::Builder::new().name("remote-desktop-enrol".into()).spawn(move || {
        let done = run_enrolment();
        {
            let mut s = link.shared.lock().unwrap();
            s.enrolling = false;
            match done {
                Enrolment::Done => {}
                // (Cancelled: it stays unticked, and nothing is said.)
                Enrolment::NotGiven => {}
                Enrolment::Failed => s.said = failed(),
            }
        }
        if done == Enrolment::Done {
            link.change(|s| s.before_sign_in = true);
        }
        link.redraw();
        // (After the change is on its way: it holds the program itself.)
        drop(running);
    });
    // (Olo Doctor was never asked: the box can be ticked again.)
    if let Err(e) = started {
        tracing::warn!("remote desktop: the enrollment can't be started: {e}");
        let mut s = link.shared.lock().unwrap();
        s.enrolling = false;
        s.said = failed();
        drop(s);
        link.redraw();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Enrolment {
    Done,
    NotGiven,
    Failed,
}

/// `olo-doctor --remote-desktop-before-sign-in`, waited for (it exits 3
/// when no administrator's password was given).
fn run_enrolment() -> Enrolment {
    let Some(doctor) = olo_xdg::find_program("olo-doctor") else { return Enrolment::Failed };
    let child =
        std::process::Command::new(doctor).arg("--remote-desktop-before-sign-in").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn();
    let Ok(mut child) = child else { return Enrolment::Failed };
    let mut told = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut told);
    }
    match child.wait().map(|s| s.code()) {
        Ok(Some(0)) => Enrolment::Done,
        Ok(Some(3)) => Enrolment::NotGiven,
        _ => {
            tracing::warn!("remote desktop: olo-doctor: {}", told.trim());
            Enrolment::Failed
        }
    }
}

pub struct State {
    recent: ListModel,
    link: &'static Link,
}

impl State {
    pub fn new() -> State {
        let link = link(olo_kit::proxy());
        // (Opened again: what may have changed unseen, such as the login
        // screen started or stopped, read again.)
        link.read_again();
        State { recent: ListModel::new(false), link }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.link.closed();
    }
}

/// Names in a sentence: “Tailscale”, “Tailscale and Wi-Fi “Harbor””,
/// “Wi-Fi “Harbor”, Wi-Fi “Dock” and Ethernet”.
fn said_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => olo_kit::tr!("{} and {}", rest.join(", "), last),
    }
}

/// Listen On's networks, in its order: Tailscale, each Wi-Fi network
/// that is here or ticked, then Ethernet.
fn listed(ticked: &[Network], published: &Published) -> Vec<Network> {
    let mut networks = vec![Network::Tailscale];
    for n in published.networks.iter().map(|p| &p.network).chain(ticked.iter()) {
        if matches!(n, Network::Wifi { .. }) && !networks.contains(n) {
            networks.push(n.clone());
        }
    }
    networks.push(Network::Ethernet);
    networks
}

/// The status line: its light, its words, a second line under them, and
/// whether the words are a problem's.
fn status(s: &Shared, here: bool) -> (Light, String, Option<String>, bool) {
    use olo_kit::words::tr;
    let words = |t: &'static str| tr(t).to_owned();
    if !here || s.published.status == Status::Unavailable {
        return (Light::Off, words("Remote Desktop isn’t available on this screen."), None, false);
    }
    if !s.read {
        return (Light::Waiting, words("Reading…"), None, false);
    }
    // (Settings that can't be read: what the service does.)
    let enabled = if s.known { s.settings.enabled } else { s.published.status != Status::Off };
    let in_use = |c: &rd::Connected| (Light::On, olo_kit::tr!("In use by {} since {}.", c.name, olo_kit::remote_desktop::time(c.since)), None, false);
    // Turned off, and the service may not be yet: it publishes Off while
    // a device is still leaving, and listens until it has the change.
    // Until then the line says what it does.
    if !enabled {
        if let Some(c) = &s.published.connected {
            return in_use(c);
        }
        if s.published.listening.is_empty() {
            return (Light::Off, words("Off. Nothing is listening."), None, false);
        }
    }
    let cant_start = |why: &'static str| (Light::Down, words("Can’t listen"), Some(words(why)), true);
    if s.published.password_unreadable {
        return cant_start("The Remote Desktop password could not be read.");
    }
    // (A device still connected while nothing listens: a unit no longer
    // wanted waits for its device with its listeners closed, or the
    // network went from under the listener.)
    if let (Status::NoNetwork | Status::Waiting { .. }, Some(c)) = (&s.published.status, &s.published.connected) {
        return in_use(c);
    }
    match &s.published.status {
        Status::NoNetwork => (Light::Off, words("Tick a network under Listen On. Nothing is listening."), None, false),
        Status::Waiting { network } => (Light::Waiting, olo_kit::tr!("Waiting for {} to connect. Nothing is listening.", olo_kit::remote_desktop::network(network)), None, false),
        Status::CantListen { address, why } => {
            let why = match why {
                CantListen::PortTaken => olo_kit::tr!("Another program is using port {} on {}.", rd::PORT, address),
                CantListen::Refused => olo_kit::tr!("This computer refused port {} on {}.", rd::PORT, address),
            };
            (Light::Down, words("Can’t listen"), Some(why), true)
        }
        Status::CantStart { why: CantStart::Password } => cant_start("The Remote Desktop password could not be read."),
        Status::CantStart { why: CantStart::Certificate } => cant_start("The Remote Desktop certificate could not be read."),
        Status::Listening => match &s.published.connected {
            Some(c) => in_use(c),
            None => {
                let mut names: Vec<String> = Vec::new();
                for l in &s.published.listening {
                    let name = olo_kit::remote_desktop::network(&l.network);
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                (Light::On, olo_kit::tr!("Ready. Listening on {}.", said_list(&names)), None, false)
            }
        },
        // (Turned on a moment ago: the service hasn't said yet.)
        Status::Off | Status::Unavailable if enabled => (Light::Waiting, words("Starting…"), None, false),
        Status::Off | Status::Unavailable => (Light::Off, words("Off. Nothing is listening."), None, false),
    }
}

/// A settings problem shown under the status line: either the settings
/// file could not be read at all, or the last change could not be saved.
fn settings_problem(s: &Shared, here: bool) -> Option<String> {
    if !here {
        return None;
    }
    if s.read && !s.known {
        return Some(olo_kit::words::tr("The Remote Desktop settings could not be read.").to_owned());
    }
    s.said.as_ref().filter(|(w, _)| *w == Said::Settings).map(|(_, text)| text.clone())
}

/// The status line under the main check box, set in to its label, and
/// under it a change that couldn't be saved.
fn status_line(light_is: Light, words: String, more: Option<String>, problem: bool, unsaved: Option<String>) -> olo_kit::Element {
    let p = theme::palette();
    let failure = style::c(olo_theme::readable(p.failure, p.panel_background, 4.5));
    let ink = if problem { failure } else { style::secondary_text(&p) };
    let line = div().flex().flex_row().items_center().gap(px(6.0)).child(light(light_is)).child(StringView::new(words).color(ink));
    let mut block = div().pl(px(m::MARK_SIZE + m::MARK_GAP)).flex().flex_col().gap(px(m::TIGHT)).child(line);
    // The failed save is a statement of its own. Under a second status
    // line it is set apart by TIGHT more, or it reads as that line's
    // continuation (wrapped lines sit closer than the light's line).
    let apart = if more.is_some() { m::TIGHT } else { 0.0 };
    if let Some(more) = more {
        block = block.child(div().pl(px(olo_kit::widgets::LIGHT + 6.0)).child(StringView::new(more).dim(true).wrap(true)));
    }
    if let Some(unsaved) = unsaved {
        block = block.child(div().pt(px(apart)).child(StringView::new(unsaved).color(failure).wrap(true)));
    }
    block.into_element()
}

/// The device connected: who, since when and from where, and Disconnect.
/// Whether the computer's speakers are silent is the service's to say,
/// from the session as it is (the device may have asked for the sound to
/// stay here, or for none).
fn device_panel(c: &rd::Connected) -> olo_kit::Element {
    let network = olo_kit::remote_desktop::network(&c.network);
    let line = if c.speakers_silent {
        olo_kit::tr!("Since {}, from {} over {}. This computer’s own screens stay dark and its speakers silent.", olo_kit::remote_desktop::time(c.since), c.address, network)
    } else {
        olo_kit::tr!("Since {}, from {} over {}. This computer’s own screens stay dark.", olo_kit::remote_desktop::time(c.since), c.address, network)
    };
    let title = olo_kit::tr!("{} is using this computer", c.name);
    let back = canvas(move |g, b| {
        let p = theme::palette();
        style::fill_rect(g, b, style::c(Tone::Note.fill(&p)));
        style::frame_rect(g, b, style::c(p.keyboard_navigation));
    })
    .paint_key(style::key("remote-desktop-device"))
    .absolute()
    .inset_0();
    let mark = canvas(|g, b| {
        let at = style::snap_centred(g, b.center(), DEVICE_MARK, DEVICE_MARK);
        olo_kit::monitor_mark(g, at.origin, DEVICE_MARK, style::neutral_bar(&theme::palette()));
    })
    .paint_key(style::key("remote-desktop-device-mark"))
    .w(px(DEVICE_MARK))
    .h(px(DEVICE_MARK))
    .flex_shrink_0();
    let words = div().flex_1().min_w_0().flex().flex_col().gap(px(2.0)).child(StringView::new(title).bold(true).wrap(true)).child(StringView::new(line).dim(true).wrap(true));
    let disconnect = Button::new("Disconnect").on_click(|_, _| {
        let _ = olo_xdg::spawn_detached("olo-remote-desktop --disconnect");
    });
    div()
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(m::SPACING))
        .px(px(DEVICE_INSET.0))
        .py(px(DEVICE_INSET.1))
        .child(back)
        .child(mark)
        .child(words)
        .child(div().flex_shrink_0().child(disconnect))
        .into_element()
}

/// `n`'s name as its Listen On row shows it, in `room` points with its
/// check box: a Wi-Fi network's own name cut short with "…" where the
/// whole doesn't fit, and then the whole name too, for the tip.
fn network_label(n: &Network, room: f32) -> (String, Option<String>) {
    let whole = olo_kit::remote_desktop::network(n);
    let Network::Wifi { ssid } = n else { return (whole, None) };
    if olo_kit::widgets::check_box_width(&whole) <= room {
        return (whole, None);
    }
    let mut chars: Vec<char> = ssid.chars().collect();
    while chars.pop().is_some() {
        let cut = format!("{}…", chars.iter().collect::<String>().trim_end());
        let label = olo_kit::remote_desktop::network(&Network::Wifi { ssid: cut });
        if chars.is_empty() || olo_kit::widgets::check_box_width(&label) <= room {
            return (label, Some(whole));
        }
    }
    (whole, None)
}

/// One row of To Connect: its label right-aligned in a column
/// `label_w` wide, then what it says, then its buttons at the right.
fn connect_row(label: &str, label_w: f32, value: olo_kit::Element, buttons: Vec<Button>) -> olo_kit::Element {
    let label = div().w(px(label_w)).flex_shrink_0().h(px(ROW)).flex().items_center().justify_end().child(StringView::new(olo_kit::words::of_text(label)).dim(true));
    let mut row = div().flex().flex_row().items_start().gap(px(m::SPACING)).child(label).child(div().flex_1().min_w_0().child(value));
    if !buttons.is_empty() {
        row = row.child(div().flex().flex_row().flex_shrink_0().gap(px(BUTTON_GAP)).children(buttons));
    }
    row.into_element()
}

/// The password as it's shown in `room` points: on one line where it
/// fits, else on two, broken after the hyphen nearest its middle
/// (“K7QMW-9RTXA-” and “3FHJP-VC4ND”).
fn password_lines(password: &str, room: f32, width: impl Fn(&str) -> f32) -> Vec<String> {
    if width(password) <= room {
        return vec![password.to_owned()];
    }
    let middle = password.len() / 2;
    match password.match_indices('-').map(|(at, _)| at).min_by_key(|at| at.abs_diff(middle)) {
        Some(at) => vec![password[..=at].to_owned(), password[at + 1..].to_owned()],
        None => vec![password.to_owned()],
    }
}

pub fn ui(ui: &mut Ui, st: &mut State) {
    let link = st.link;
    let here = olo_xdg::screen().is_none();
    let mut s = link.shared.lock().unwrap();
    // (Not shown until the files are read, briefly: they are all it shows.)
    if !s.read
        && let Some(hold) = olo_kit::hold_first_show(ui.cx)
    {
        s.holds.push(hold);
    }
    let (light_is, words, more, problem) = status(&s, here);
    let unsaved = settings_problem(&s, here);
    let settings = s.settings.clone();
    let published = s.published.clone();
    let recent = s.recent.clone();
    let fingerprint = s.fingerprint.clone();
    let shown = s.password.as_ref().map(|p| p.to_string());
    let (certificate, enrolled, login_screen, home_locked, enrolling, said, me) = (s.certificate, s.enrolled.clone(), s.login_screen, s.home_locked, s.enrolling, s.said.clone(), s.me.clone());
    let untold = s.untold;
    // (Nothing can be changed until the settings are read.)
    let editable = here && s.known;
    drop(s);
    let clear_seconds = ui.s.security.passwords.clear_seconds;

    ui.add(StringView::new("Use this computer from another device with any Remote Desktop (RDP) app. Olo runs the server itself.").dim(true).wrap(true));

    // On and off; off with a device connected asks first.
    let connected = published.connected.clone();
    let main = CheckBox::new("Allow Remote Desktop connections to this computer", settings.enabled).enabled(editable).on_toggle(move |on: &bool, cx: &mut WindowCx| {
        if *on {
            link.change(|s| s.enabled = true);
            return;
        }
        match &connected {
            Some(c) => {
                let message = format!("{}\n\n{}", olo_kit::words::tr("Turn off Remote Desktop?"), olo_kit::tr!("{} is connected and will be disconnected. This computer stays locked.", c.name));
                let _ = open_alert(cx, "Remote Desktop", "warning", &message, &["Turn Off", "Cancel"], move |chosen, _| {
                    if *chosen == Some(0) {
                        link.change(|s| s.enabled = false);
                    }
                });
            }
            None => link.change(|s| s.enabled = false),
        }
    });
    ui.add(main);
    ui.add(div().mt(px(m::TIGHT - m::SPACING)).child(status_line(light_is, words, more, problem, unsaved)));
    // (Shown until the service says it has gone, after Turn Off too.)
    let device = published.connected.clone().filter(|_| here);
    if let Some(c) = &device {
        ui.add(device_panel(c));
    }

    // The two columns: To Connect and what a connection carries; Listen
    // On and the options of answering. (On an Agent Screen nothing of it
    // can be used: agents never read the password.)
    let on = settings.enabled && here;
    let left = ui.collect(|ui| {
        to_connect(ui, link, &settings, &published, &me, (certificate, fingerprint.as_deref()), shown.as_deref(), on, said.as_ref(), untold && on, clear_seconds);
        carried(ui, link, &settings, device.as_ref(), editable);
    });
    let right = ui.collect(|ui| listen_on(ui, link, &settings, &published, editable, &me, enrolled.as_deref(), login_screen, home_locked, enrolling, said.as_ref()));
    let column = |items: Vec<olo_kit::Element>| div().flex().flex_col().gap(px(m::SPACING)).children(items);
    ui.add(div().flex().flex_row().items_start().gap(px(COLUMN_GAP)).child(column(left).flex_1().min_w_0()).child(column(right).w(px(RIGHT)).flex_shrink_0()));

    recent_connections(ui, st, &recent, &published);
}

/// The box of what another device needs: the address, the user name,
/// the password and the certificate's fingerprint (`certificate`: one
/// has been made, and its fingerprint if it can be read). `untold`: the
/// service still takes the old password.
#[allow(clippy::too_many_arguments)]
fn to_connect(
    ui: &mut Ui,
    link: &'static Link,
    settings: &Settings,
    published: &Published,
    me: &str,
    certificate: (bool, Option<&str>),
    shown: Option<&str>,
    on: bool,
    said: Option<&(Said, String)>,
    untold: bool,
    clear_seconds: u32,
) {
    use olo_kit::words::tr;
    let p = theme::palette();
    // (Off, it is what a device will need: in the disabled ink.)
    let ink = if on { style::c(p.panel_text) } else { style::disabled_text(&p) };
    let (made, fingerprint) = certificate;
    let never = fingerprint.is_none() && !made;
    let labels = ["Address:", "User name:", "Password:", "Fingerprint:"];
    let font = style::ui_font(FontWeight::NORMAL);
    let label_w = labels.iter().map(|l| f32::from(style::text_width(olo_kit::words::of_text(l).to_string(), style::PLAIN_SIZE, font.clone()))).fold(0.0, f32::max).ceil();
    let mono = |t: &str| f32::from(style::text_width(t.to_owned(), style::PLAIN_SIZE, style::mono_font(FontWeight::NORMAL)));
    // The room a row's words have left of its buttons: the left column,
    // less the box's insets, the label and the row's two gaps.
    let left = ui.width() - 2.0 * m::WINDOW_INSET - COLUMN_GAP - RIGHT;
    let room_beside = |buttons: &[&'static str]| {
        let buttons_w: f32 = buttons.iter().map(|b| olo_kit::widgets::button_width_of(tr(b), true)).sum::<f32>() + BUTTON_GAP * buttons.len().saturating_sub(1) as f32;
        left - 2.0 * m::BOX_INSET - label_w - 2.0 * m::SPACING - buttons_w
    };
    ui.bbox("To Connect", |ui| {
        let mut rows = Vec::new();
        // The address: the Tailscale name while Tailscale is ticked (its
        // address and the port under it), else the address of the first
        // network ticked and here, in Listen On's order. (Off or waiting,
        // the service still says the networks here.)
        let ticked = settings.ticked();
        let here_at = |n: &Network| published.networks.iter().find(|p| p.network == *n).and_then(|p| p.addresses.first().cloned());
        let (address, under) = match &published.tailscale_name {
            Some(name) if ticked.contains(&Network::Tailscale) => {
                let under = match here_at(&Network::Tailscale) {
                    Some(a) => olo_kit::tr!("{}, port {}", a, rd::PORT),
                    None => olo_kit::tr!("Port {}", rd::PORT),
                };
                (Some(name.clone()), under)
            }
            _ => (listed(&ticked, published).iter().filter(|n| ticked.contains(n)).find_map(here_at), olo_kit::tr!("Port {}", rd::PORT)),
        };
        let name = address.clone().unwrap_or_else(|| "—".into());
        let value = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(div().h(px(ROW)).flex().items_center().child(StringView::new(name).bold(true).color(ink)))
            .child(StringView::new(under).size(style::SMALL_SIZE).dim(true));
        let copy_address = Button::new("Copy").small().enabled(on && address.is_some()).on_click(move |_, _| {
            if let Some(a) = &address {
                olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(a.clone()));
            }
        });
        rows.push(connect_row("Address:", label_w, value.into_element(), vec![copy_address]));
        let user = div().h(px(ROW)).flex().items_center().child(StringView::new(me.to_owned()).color(ink));
        rows.push(connect_row("User name:", label_w, user.into_element(), Vec::new()));
        if never {
            let made = |t: &'static str| div().min_h(px(ROW)).flex().items_center().child(StringView::new(t).color(style::disabled_text(&p)).wrap(true)).into_element();
            rows.push(connect_row("Password:", label_w, made("Made when Remote Desktop is first turned on"), Vec::new()));
            rows.push(connect_row("Fingerprint:", label_w, made("Made with the password"), Vec::new()));
        } else {
            // (Agents read it as “hidden” until the person shows it.)
            let show_label = if shown.is_some() { "Hide" } else { "Show" };
            let password = match shown {
                Some(pw) => {
                    // Two lines where the buttons leave too little room for
                    // one (Copy stays on one line beside it).
                    let lines = password_lines(pw, room_beside(&[show_label, "Copy", "New Password…"]), mono);
                    div()
                        .agent("Label", tr("Password"))
                        .agent_value(pw.to_owned())
                        .flex()
                        .flex_col()
                        .children(lines.into_iter().map(|l| div().h(px(ROW)).flex().items_center().child(StringView::new(l).mono(true).color(ink).unlabelled())))
                }
                None => div().h(px(ROW)).flex().items_center().agent("Label", tr("Password")).agent_value("hidden").child(StringView::new("••••••••").color(ink).unlabelled()),
            };
            let show = Button::new(show_label).small().enabled(on).on_click(move |_, _| link.show_or_hide());
            let copy = Button::new("Copy").small().enabled(on).on_click(move |_, _| {
                link.ask(Job::Copy(clear_seconds), |s| s.said = Some((Said::Password, unreadable())));
            });
            let renew = Button::new("New Password…").small().enabled(on).on_click(move |_, cx| {
                let message = format!("{}\n\n{}", tr("Make a new Remote Desktop password?"), tr("Devices that saved the old one will need the new one. A device connected now stays connected."));
                let _ = open_alert(cx, "Remote Desktop", "warning", &message, &["Make New Password", "Cancel"], move |chosen, _| {
                    if *chosen == Some(0) {
                        link.new_password();
                    }
                });
            });
            rows.push(connect_row("Password:", label_w, password.into_element(), vec![show, copy, renew]));
            // As few lines as fit beside Copy: two of sixteen pairs, else
            // three of eleven (a longer label or word for Copy: German's
            // were a line too tall for the smallest screen at four), else
            // four of eight (a narrow tile).
            let text = match fingerprint {
                Some(print) => {
                    let pairs: Vec<&str> = print.split(':').collect();
                    let room = room_beside(&["Copy"]);
                    let fits = |lines: usize| {
                        let per_line = pairs.len().div_ceil(lines).max(1);
                        mono(&pairs[..per_line.min(pairs.len())].join(":")) <= room
                    };
                    let lines = [2, 3].into_iter().find(|&lines| fits(lines)).unwrap_or(4);
                    let per_line = pairs.len().div_ceil(lines).max(1);
                    let lines: Vec<String> = pairs.chunks(per_line).map(|c| c.join(":")).collect();
                    div().flex().flex_col().children(lines.into_iter().map(|l| div().h(px(ROW)).flex().items_center().child(StringView::new(l).mono(true).color(ink))))
                }
                // (Made, and unreadable now: the service says why.)
                None => div().h(px(ROW)).flex().items_center().child(StringView::new("—").color(style::disabled_text(&p))),
            };
            let all = fingerprint.map(str::to_owned);
            let copy_print = Button::new("Copy").small().enabled(on && all.is_some()).on_click(move |_, _| {
                if let Some(all) = &all {
                    olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(all.clone()));
                }
            });
            rows.push(connect_row("Fingerprint:", label_w, text.into_element(), vec![copy_print]));
        }
        ui.add(div().flex().flex_col().gap(px(ROW_GAP)).children(rows));
        if untold {
            // (Where a problem's note goes, with its button at the right as
            // the rows have theirs, the words beside it on its line.)
            let again = Button::new("Try Again").small().on_click(move |_, _| link.tell_again());
            let words = StringView::new("The new password is saved, but Remote Desktop still accepts only the old one.").color(crate::form::problem_ink()).wrap(true);
            let words = div().flex_1().min_w_0().min_h(px(ROW)).flex().items_center().child(words);
            ui.add(div().mt(px(m::TIGHT - m::STACK)).flex().flex_row().items_start().gap(px(m::SPACING)).child(words).child(div().flex_shrink_0().child(again)));
        }
        if let Some((Said::Password | Said::LockedPassword, text)) = said {
            ui.problem_note(text.clone());
        }
        ui.note("The app on the other device shows a fingerprint the first time it connects. Check that it matches this one.");
    });
}

/// A check box of the settings', changed on the worker.
fn option(link: &'static Link, label: &'static str, on: bool, editable: bool, set: fn(&mut Settings, bool)) -> CheckBox {
    CheckBox::new(label, on).wrap().enabled(editable).on_toggle(move |now: &bool, _| {
        let now = *now;
        link.change(move |s| set(s, now));
    })
}

/// What a connection carries, under To Connect: sound and the
/// clipboard's text, each followed at once by the device connected (the
/// service changes both in its session). Sound turned on reaches a device
/// that asked for it to stay at the computer, or for none, only when it
/// connects again: then the box says the device didn't ask for it.
fn carried(ui: &mut Ui, link: &'static Link, settings: &Settings, device: Option<&rd::Connected>, editable: bool) {
    let options = ui.collect(|ui| {
        ui.add_mark(option(link, "Play sound on the other device", settings.sound, editable, |s, on| s.sound = on));
        if settings.sound && device.is_some_and(|d| !d.takes_sound) {
            ui.note("The connected device didn’t ask for sound when it connected.");
        }
        ui.add_mark(option(link, "Share the clipboard’s text", settings.clipboard, editable, |s, on| s.clipboard = on));
    });
    ui.add(div().flex().flex_col().gap(px(m::STACK)).children(options));
}

/// The networks to answer on, and the options of answering under them.
#[allow(clippy::too_many_arguments)]
fn listen_on(
    ui: &mut Ui,
    link: &'static Link,
    settings: &Settings,
    published: &Published,
    editable: bool,
    me: &str,
    enrolled: Option<&str>,
    login_screen: bool,
    home_locked: bool,
    enrolling: bool,
    said: Option<&(Said, String)>,
) {
    let ticked = settings.ticked();
    let networks = listed(&ticked, published);
    ui.bbox("Listen On", |ui| {
        let rows: Vec<olo_kit::Element> = networks
            .iter()
            .map(|n| {
                let on = ticked.contains(n);
                let address = published.networks.iter().find(|p| p.network == *n).and_then(|p| p.addresses.first().cloned());
                let toggled = n.clone();
                // (A long Wi-Fi name cut short to the room beside its
                // address, its whole in the tip.)
                let where_w = match &address {
                    Some(a) => style::text_width(a.clone(), style::PLAIN_SIZE, style::mono_font(FontWeight::NORMAL)),
                    None => style::text_width(olo_kit::words::tr("Not connected"), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)),
                };
                let room = RIGHT - 2.0 * m::BOX_INSET - 2.0 * m::CELL_INSET - m::SPACING - f32::from(where_w).ceil();
                let (label, cut) = network_label(n, room);
                let mut check = CheckBox::new(label, on);
                if let Some(whole) = cut {
                    check = check.tip(whole);
                }
                let check = check.enabled(editable).on_toggle(move |now: &bool, _| {
                    let toggled = toggled.clone();
                    let now = *now;
                    link.change(move |s| {
                        let mut list = s.ticked();
                        list.retain(|t| *t != toggled);
                        if now {
                            list.push(toggled);
                        }
                        s.networks = Some(list);
                    });
                });
                let where_ = match address {
                    Some(a) => StringView::new(a).mono(true),
                    None => StringView::new("Not connected").dim(true),
                }
                .height(m::MARK_ROW);
                div()
                    .h(px(NETWORK_ROW))
                    .px(px(m::CELL_INSET))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(m::SPACING))
                    .child(div().flex_1().min_w_0().child(check))
                    .child(div().flex_shrink_0().child(where_))
                    .into_element()
            })
            .collect();
        let well = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.document_background));
            style::sunken(g, b, &p, false);
        })
        .paint_key(style::key("remote-desktop-networks"))
        .absolute()
        .inset_0();
        ui.add(div().relative().py(px(2.0)).flex().flex_col().child(well).children(rows));
        // (One warning for every ticked network anyone on it can use, in
        // Listen On's order.)
        let open: Vec<String> = networks.iter().filter(|n| **n != Network::Tailscale && ticked.contains(n)).map(olo_kit::remote_desktop::network).collect();
        if open.is_empty() {
            ui.note("Remote Desktop answers only on the networks ticked here.");
        } else {
            ui.add(inline_warning(olo_kit::tr!("Anyone on {} can reach Remote Desktop’s sign-in.", said_list(&open))));
        }
    });

    // Before sign-in: Olo's login screen, and a home folder readable
    // before sign-in. (Ticked, it can always be unticked.)
    let possible = login_screen && !home_locked;
    let before = settings.before_sign_in && enrolled == Some(me);
    let other = enrolled.filter(|e| *e != me).map(str::to_owned);
    let me_owned = me.to_owned();
    let before_box = CheckBox::new("Allow connections before sign-in", before).wrap().enabled(editable && !enrolling && (before || possible)).on_toggle(move |on: &bool, cx: &mut WindowCx| {
        if !*on {
            link.change(|s| s.before_sign_in = false);
            return;
        }
        match &other {
            Some(other) if other != &me_owned => {
                let message = format!(
                    "{}\n\n{}",
                    olo_kit::tr!("Answer before sign-in for {} instead of {}?", me_owned, other),
                    olo_kit::tr!("Only one person’s Remote Desktop can answer before sign-in on this computer. {}’s will stop.", other)
                );
                let _ = open_alert(cx, "Remote Desktop", "warning", &message, &["Switch", "Cancel"], move |chosen, _| {
                    if *chosen == Some(0) {
                        enrol(link);
                    }
                });
            }
            _ if enrolled_is_me(link, &me_owned) => link.change(|s| s.before_sign_in = true),
            _ => enrol(link),
        }
    });
    // (Stacked as a box stacks its controls, each note under its own.)
    let options = ui.collect(|ui| {
        ui.add_mark(before_box);
        if !login_screen {
            ui.note("Needs Olo’s login screen on this computer.");
        } else if home_locked {
            ui.note("Your home folder is locked until you sign in.");
        } else if let Some((Said::BeforeSignIn, text)) = said {
            ui.problem_note(text.clone());
        } else if before && published.before_sign_in_failed {
            // (Its service couldn't start or has stopped, and the
            // session's copy answers instead: the box stays ticked, and
            // the line goes once the service answers again.)
            ui.problem_note("Connections before sign-in could not be allowed.");
        }
        ui.add_mark(option(link, "Keep this computer awake while Remote Desktop is on", settings.keep_awake, editable, |s, on| s.keep_awake = on));
    });
    ui.add(div().flex().flex_col().gap(px(m::STACK)).children(options));
    // (About every connection, not the last box: under them all.)
    ui.add(StringView::new("Every connection also needs your account password, at the lock screen or the login screen.").dim(true).wrap(true));
}

/// The person is enrolled already: ticking needs no administrator.
fn enrolled_is_me(link: &'static Link, me: &str) -> bool {
    link.shared.lock().unwrap().enrolled.as_deref() == Some(me)
}

/// How long a connection lasted, or why it didn't, and whether that is a
/// problem's (in the failure ink).
fn lasted(c: &Connection, published: &Published) -> (String, bool) {
    use olo_kit::words::{count, tr};
    let failed = |n: u32| count(u64::from(n), "1 failed sign-in", "{n} failed sign-ins");
    // (By its number where both have one; a row from before numbers, by
    // when and from where.)
    let now = published.connected.as_ref().is_some_and(|d| if d.id != 0 && c.id != 0 { d.id == c.id } else { d.since == c.at && d.address == c.address });
    match (&c.refused, c.ended) {
        (Some(Refusal::WrongPasswords), _) => (failed(c.failed.max(WRONG)), true),
        (Some(Refusal::SomeoneSignedIn), _) => (tr("Refused: someone else is signed in").into(), true),
        (None, _) if c.failed > 0 => (failed(c.failed), true),
        (None, Some(_)) if c.did_not_sign_in => (tr("Did not sign in").into(), false),
        (None, Some(ended)) => (duration(ended.saturating_sub(c.at)), false),
        (None, None) if now => (tr("Connected now").into(), false),
        (None, None) => (tr("Interrupted").into(), false),
    }
}

/// How long a connection lasted, `secs` seconds.
fn duration(secs: u64) -> String {
    match secs {
        0..60 => olo_kit::words::tr("Less than a minute").into(),
        60..3600 => olo_kit::tr!("{} min", secs / 60),
        _ => olo_kit::tr!("{} h {} min", secs / 3600, secs % 3600 / 60),
    }
}

/// Lasted's width: its widest words in this language, with the cell's
/// insets, and never less than [`LASTED`].
fn lasted_width() -> f32 {
    use olo_kit::words::{count, tr};
    let font = style::ui_font(FontWeight::NORMAL);
    let words = [
        tr("Refused: someone else is signed in").to_owned(),
        tr("Did not sign in").into(),
        tr("Connected now").into(),
        tr("Interrupted").into(),
        tr("Lasted").into(),
        count(u64::from(WRONG), "1 failed sign-in", "{n} failed sign-ins"),
        duration(30),
        duration(59 * 60),
        duration(100 * 3600 + 59 * 60),
    ];
    let widest = words.into_iter().map(|w| f32::from(style::text_width(w, style::PLAIN_SIZE, font.clone()))).fold(0.0, f32::max);
    (widest + 2.0 * m::CELL_INSET + 1.0).ceil().max(LASTED)
}

/// Five wrong passwords turn an address away (the service's limit).
const WRONG: u32 = 5;

/// The connections of late, newest first.
fn recent_connections(ui: &mut Ui, st: &mut State, recent: &Recent, published: &Published) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let rows: Vec<Connection> = recent.connections.iter().rev().cloned().collect();
    let week = rows.iter().filter(|c| now.saturating_sub(c.at) < 7 * 86_400).count();
    let mut heading = div().flex().flex_row().items_center().child(div().flex_1().child(olo_kit::widgets::heading("Recent Connections")));
    if week > 0 {
        // (On the heading's line, as tall as the heading: the list stays
        // where it is when the first connection comes.)
        heading = heading.child(StringView::new(olo_kit::words::count(week as u64, "1 this week", "{n} this week")).small(true).beside(style::PLAIN_SIZE).dim(true).height(m::LABEL_ROW));
    }
    ui.add(heading);
    let cells: Vec<(String, String, String, bool)> = rows
        .iter()
        .map(|c| {
            let from = if c.from == c.address { c.address.clone() } else { format!("{} · {}", c.from, c.address) };
            let (lasted, problem) = lasted(c, published);
            (olo_kit::remote_desktop::day_and_time(c.at, now), from, lasted, problem)
        })
        .collect();
    // (From has what the list holds inside its rims and its scroll bar.)
    let scale = ui.cx.scale_factor();
    let rims = 2.0 * (2.0 * style::line_pixels(scale) / scale);
    let inside = ui.width() - 2.0 * m::WINDOW_INSET - olo_kit::widgets::SCROLL_BAR - rims - 2.0;
    let lasted_w = lasted_width();
    let columns = vec![Column::new("When", WHEN).no_sort(), Column::new("From", (inside - WHEN - lasted_w).floor().max(120.0)).no_sort(), Column::new("Lasted", lasted_w).no_sort()];
    let list = ColumnListView::new(ui.cx, "remote-desktop-recent", &st.recent, columns, cells.len(), move |_: &PanelView, cell, g| {
        let (when, from, lasted, problem) = &cells[cell.row];
        match cell.column {
            0 => cell.text(g, when.clone()),
            1 => cell.text(g, from.clone()),
            _ if *problem && !cell.selected => {
                let p = theme::palette();
                cell.text_with(g, lasted.clone(), style::ui_font(FontWeight::NORMAL), style::c(olo_theme::readable(p.failure, p.document_background, 4.5)));
            }
            _ => cell.text(g, lasted.clone()),
        }
    })
    .empty_text("No device has connected yet.");
    ui.add(div().h(px(list_height(RECENT_ROWS, m::LIST_ROW, true))).flex_shrink_0().child(list));
}

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    use super::*;

    /// The longest a test waits for the worker: a hang guard, which only a
    /// broken test reaches.
    const HANG: Duration = Duration::from_secs(75);

    #[test]
    fn translated_layout_aligns_disconnected_networks_at_fractional_scales() {
        crate::test_language::in_language("fr", || {
            use olo_kit::lint::{Lint, drawn, settle};
            let _lint = Lint::new();
            crate::set_for_tests(crate::lint::fresh_prefs());
            {
                let mut s = link(olo_kit::Proxy::new(|_| {})).shared.lock().unwrap();
                s.settings = Settings::default();
                s.published = Published::default();
            }
            let panel = crate::Panel::RemoteDesktop;
            let (w, h) = panel.design();
            let options = olo_kit::WindowOptions::new(panel.window_title(), w, h).fits_content();
            let window = olo_kit::open_window(options, move |cx| PanelView::new(panel, olo_protocol::Settings::default(), cx));
            for scale in [1.25, 1.75] {
                window.with(move |cx| cx.set_headless_scale(scale));
                settle(&window);
                let lines = drawn(&window, olo_kit::review::drawn_lines);
                let unavailable = olo_kit::words::tr("Not connected");
                let positions = lines.iter().filter_map(|(label, y, _)| (label == unavailable).then_some(*y)).collect::<Vec<_>>();
                for network in ["Tailscale", olo_kit::words::tr("Ethernet")] {
                    let row = lines.iter().find(|(name, ..)| name == network).unwrap();
                    assert!(positions.iter().any(|y| (*y - row.1).abs() < 0.01), "{network} at {scale}× has baseline {}, status baselines {positions:?}", row.1);
                }
            }
            window.close();
        });
    }

    #[test]
    fn a_new_remote_desktop_explains_the_password_and_fingerprint_in_german() {
        crate::test_language::in_language("de", || {
            let mut lint = olo_kit::lint::Lint::new();
            crate::set_for_tests(crate::lint::fresh_prefs());
            {
                let mut s = link(olo_kit::Proxy::new(|_| {})).shared.lock().unwrap();
                s.certificate = false;
                s.fingerprint = None;
                s.password = None;
                s.settings.enabled = false;
                s.published = Published::default();
            }
            let panel = crate::Panel::RemoteDesktop;
            let (w, h) = panel.design();
            let options = olo_kit::WindowOptions::new(panel.window_title(), w, h).fits_content();
            let nodes = lint.tree_after(&options, move |cx| PanelView::new(panel, olo_protocol::Settings::default(), cx), |_, _| {});
            for hint in ["Made when Remote Desktop is first turned on", "Made with the password"] {
                let translated = olo_kit::words::tr(hint);
                assert_ne!(translated, hint);
                assert!(nodes.iter().any(|n| n.name.as_deref() == Some(translated)), "missing {translated}");
            }
        });
    }

    /// The disk and the keyring for the worker in a test: the settings in
    /// a file of the test's own, and each answer held until the test lets
    /// it through or has it fail.
    struct Held {
        settings: PathBuf,
        told: PathBuf,
        at: mpsc::Sender<&'static str>,
        go: mpsc::Receiver<bool>,
    }

    impl Held {
        /// Whether the test lets `what` through.
        fn hold(&self, what: &'static str) -> bool {
            let _ = self.at.send(what);
            self.go.recv_timeout(HANG).unwrap_or(false)
        }
    }

    impl Io for Held {
        fn follow(&self, _: Box<dyn Fn() + Send + Sync>) {}

        fn read(&self) -> Reading {
            let through = self.hold("read");
            Reading {
                settings: if through { Settings::read_from(&self.settings).ok() } else { None },
                // (The service is on, waiting for Ethernet.)
                published: Published { status: Status::Waiting { network: Network::Ethernet }, ..Published::default() },
                recent: Recent::default(),
                fingerprint: Some("AE:4B:32:80".into()),
                certificate: true,
                enrolled: None,
                login_screen: false,
                home_locked: false,
                me: "sam".into(),
            }
        }

        fn save(&self, settings: &Settings) -> std::io::Result<()> {
            if self.hold("save") { settings.save_to(&self.settings) } else { Err(std::io::Error::other("the disk is full")) }
        }

        fn password(&self) -> Result<Option<Zeroizing<String>>, String> {
            if self.hold("password") { Ok(Some(Zeroizing::new("K7QMW-9RTXA-3FHJP-VC4ND".into()))) } else { Err("the keyring is locked".into()) }
        }

        fn locked(&self) -> bool {
            self.settings.with_extension("locked").is_file()
        }

        fn renew(&self) -> Result<Zeroizing<String>, String> {
            if self.hold("renew") { Ok(Zeroizing::new("JAB8M-8SU7H-HYRCT-4QTXV".into())) } else { Err("the keyring is locked".into()) }
        }

        fn tell(&self) -> std::io::Result<()> {
            if self.hold("tell") { rd::tell_new_password(&self.told) } else { Err(std::io::Error::other("the runtime folder is full")) }
        }
    }

    /// The panel's link, its worker on [`Held`], and the test's side.
    struct Panel {
        link: &'static Link,
        asked: mpsc::Receiver<&'static str>,
        answers: mpsc::Sender<bool>,
        drawn: mpsc::Receiver<()>,
        settings: PathBuf,
        told: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Panel {
        /// The panel opened on a computer whose settings' file holds
        /// `settings` (None: there is none).
        fn open(settings: Option<&Settings>) -> Panel {
            let dir = tempfile::tempdir().unwrap();
            let (path, told) = (dir.path().join("remote-desktop.json"), dir.path().join("olo-remote-desktop-password"));
            if let Some(s) = settings {
                s.save_to(&path).unwrap();
            }
            let (at, asked) = mpsc::channel();
            let (answers, go) = mpsc::channel();
            let (draw, drawn) = mpsc::channel();
            let proxy = olo_kit::Proxy::new(move |_| {
                let _ = draw.send(());
            });
            let link = Box::leak(Box::new(Link::start(proxy, Held { settings: path.clone(), told: told.clone(), at, go })));
            Panel { link, asked, answers, drawn, settings: path, told, _dir: dir }
        }

        /// The worker has come to `what`, and waits.
        fn reached(&self, what: &str) {
            let asked = self.asked.recv_timeout(HANG).unwrap_or_else(|_| panic!("the worker never came to {what}"));
            assert_eq!(asked, what, "the worker came to {asked}, not to {what}");
        }

        /// What the worker waits for let through, or failed.
        fn go(&self, through: bool) {
            while self.drawn.try_recv().is_ok() {}
            self.answers.send(through).unwrap();
        }

        fn answer(&self, what: &str, through: bool) {
            self.reached(what);
            self.go(through);
        }

        /// As [`Panel::answer`], and the panel drawn again once the
        /// worker has done with it.
        fn answered(&self, what: &str, through: bool) {
            self.answer(what, through);
            self.drawn.recv_timeout(HANG).unwrap_or_else(|_| panic!("the panel wasn't drawn again after {what}"));
        }

        fn with<T>(&self, f: impl FnOnce(&Shared) -> T) -> T {
            f(&self.link.shared.lock().unwrap())
        }

        fn on_disk(&self) -> Settings {
            Settings::read_from(&self.settings).unwrap()
        }
    }

    #[test]
    fn unlocking_clears_only_the_password_read_error_without_showing_the_password() {
        let p = Panel::open(Some(&Settings { enabled: true, ..Settings::default() }));
        let locked = p.settings.with_extension("locked");
        std::fs::write(&locked, b"").unwrap();
        p.answered("read", true);
        p.link.show_or_hide();
        // The worker must skip the password request while locked.
        p.link.read_again();
        p.answered("read", true);
        let failed = || p.with(|s| s.said.as_ref().map(|(_, text)| text.clone()));
        assert_eq!(failed(), Some(unreadable()));
        std::fs::remove_file(&locked).unwrap();
        p.link.read_again();
        p.answered("read", true);
        assert_eq!(failed(), None);
        assert!(p.with(|s| s.password.is_none()));

        // The keyring can lock while the read itself is under way.
        p.link.show_or_hide();
        p.reached("password");
        std::fs::write(&locked, b"").unwrap();
        p.go(false);
        p.link.read_again();
        p.answered("read", true);
        assert_eq!(failed(), Some(unreadable()));
        std::fs::remove_file(&locked).unwrap();
        p.link.read_again();
        p.answered("read", true);
        assert_eq!(failed(), None, "the warning survived the unlock");
        assert!(p.with(|s| s.password.is_none()));

        std::fs::write(&locked, b"").unwrap();
        p.link.jobs.send(Job::Copied(Err("clipboard unavailable".into()))).unwrap();
        p.link.read_again();
        p.answered("read", true);
        std::fs::remove_file(&locked).unwrap();
        p.link.read_again();
        p.answered("read", true);
        assert!(failed().unwrap().contains("clipboard unavailable"));
    }

    /// Nothing can be changed before the settings are read, and a change
    /// after is saved over the person's other choices. A box ticked before
    /// the first reading came in, or after one that failed, saved the
    /// defaults (Remote Desktop off, Tailscale alone) over what the file
    /// held, and a reading that failed showed Remote Desktop as off.
    #[test]
    fn nothing_is_changed_before_the_settings_are_read() {
        let theirs = Settings { enabled: true, networks: Some(vec![Network::Ethernet]), ..Settings::default() };
        let p = Panel::open(Some(&theirs));
        // (The window shows before the first reading is in.)
        p.link.change(|s| s.sound = false);
        p.answered("read", false);
        assert_eq!(p.with(|s| status(s, true).0), Light::Waiting, "a reading that failed shows what the service does, not Off from the defaults");
        assert_eq!(p.with(|s| settings_problem(s, true)).as_deref(), Some("The Remote Desktop settings could not be read."));
        p.link.change(|s| s.sound = false);
        // The file is read again: nothing was saved meanwhile.
        p.link.read_again();
        p.answered("read", true);
        assert!(p.with(|s| settings_problem(s, true).is_none()));
        assert!(p.with(|s| s.settings == theirs));
        p.link.change(|s| s.sound = false);
        p.answered("save", true);
        assert_eq!(p.on_disk(), Settings { sound: false, ..theirs });
    }

    /// A device still connected while nothing listens is using the
    /// computer. A unit letting go of before sign-in (the box unticked,
    /// or another account enrolled) waits for its device with its
    /// listeners closed, and the panel said “Waiting for Ethernet to
    /// connect” while the device was there.
    #[test]
    fn a_device_connected_while_nothing_listens_is_in_use() {
        let device = rd::Connected { id: 4, name: "sam-macbook".into(), address: "192.168.1.20".into(), network: Network::Ethernet, since: 0, speakers_silent: false, takes_sound: true };
        let s = Shared {
            read: true,
            known: true,
            settings: Settings { enabled: true, networks: Some(vec![Network::Ethernet]), ..Settings::default() },
            published: Published { status: Status::Waiting { network: Network::Ethernet }, connected: Some(device), ..Published::default() },
            ..Shared::default()
        };
        let (light, words, ..) = status(&s, true);
        assert_eq!(light, Light::On);
        assert!(words.contains("sam-macbook"), "{words}");
    }

    /// Turning Remote Desktop off while a device is still leaving keeps
    /// showing who is connected; once the device has gone, it says Off.
    #[test]
    fn turning_off_with_published_off_reflects_connected_device() {
        let device = rd::Connected { id: 4, name: "sam-macbook".into(), address: "192.168.1.20".into(), network: Network::Ethernet, since: 0, speakers_silent: false, takes_sound: true };
        let mut s = Shared {
            read: true,
            known: true,
            settings: Settings { enabled: false, ..Settings::default() },
            published: Published { status: Status::Off, connected: Some(device), ..Published::default() },
            ..Shared::default()
        };
        let (light, words, more, problem) = status(&s, true);
        assert_eq!((light, more, problem), (Light::On, None, false));
        assert!(words.starts_with("In use by sam-macbook"), "{words}");

        s.published.connected = None;
        assert_eq!(status(&s, true), (Light::Off, "Off. Nothing is listening.".to_owned(), None, false));
    }

    /// A password on its way is never shown once it couldn't be hidden:
    /// Remote Desktop turned on, Show pressed, and the save failing put
    /// back Off, where Hide can't be pressed (it showed, with Hide
    /// greyed); or the window closed while it was read.
    #[test]
    fn a_password_on_its_way_is_dropped_once_it_couldnt_be_hidden() {
        let p = Panel::open(None);
        p.answered("read", true);
        p.link.change(|s| s.enabled = true);
        p.link.show_or_hide();
        p.answered("save", false);
        assert!(p.with(|s| !s.settings.enabled), "the failed save put back what is in force");
        p.answer("password", true);
        // (A file changes: the worker is past the Show when it comes to it.)
        p.link.read_again();
        p.reached("read");
        assert!(p.with(|s| s.password.is_none()), "the password was shown with the panel off");
        p.go(true);

        p.link.change(|s| s.enabled = true);
        p.answered("save", true);
        p.link.show_or_hide();
        p.link.closed();
        p.answer("password", true);
        p.link.read_again();
        p.reached("read");
        assert!(p.with(|s| s.password.is_none()), "the password was shown after its window closed");
        p.go(true);
    }

    /// A new password the service couldn't be told of is said, and Try
    /// Again tells it without making another. The failure was only
    /// logged, and the service went on taking the old password.
    #[test]
    fn the_service_is_told_of_a_new_password_until_it_hears() {
        let p = Panel::open(Some(&Settings { enabled: true, ..Settings::default() }));
        p.answered("read", true);
        p.link.new_password();
        p.answer("renew", true);
        p.answered("tell", false);
        assert!(p.with(|s| s.untold), "the panel says the service still takes the old password");
        assert!(!p.told.exists());
        // (Tells it again, and makes no other password: the worker comes
        // to "tell", not "renew".)
        p.link.tell_again();
        p.answered("tell", true);
        assert!(p.with(|s| !s.untold));
        assert!(p.told.exists(), "the service's file is written");

        // Turning Remote Desktop off and back on clears `untold` too, since
        // starting the service again reads the keyring afresh.
        p.link.new_password();
        p.answer("renew", true);
        p.answered("tell", false);
        assert!(p.with(|s| s.untold));
        p.link.change(|s| s.enabled = false);
        p.answered("save", true);
        assert!(p.with(|s| !s.untold), "turning off clears untold");
        p.link.change(|s| s.enabled = true);
        p.answered("save", true);
        assert!(p.with(|s| !s.untold), "turning back on stays clear");

        // A service restart (published pid changes) also clears `untold`.
        let mut s = Shared { untold: true, published: Published { pid: 100, ..Published::default() }, ..Shared::default() };
        Reading {
            settings: None,
            published: Published { pid: 200, ..Published::default() },
            recent: Recent::default(),
            fingerprint: None,
            certificate: false,
            enrolled: None,
            login_screen: false,
            home_locked: false,
            me: "sam".into(),
        }
        .apply(&mut s);
        assert!(!s.untold, "service restart clears untold");
    }

    #[test]
    fn the_fingerprint_is_the_certificates_sha256() {
        use base64::Engine as _;
        let home = test_dir::new("remote-fingerprint-");
        if olo_kit::lint::own_program_with("remote_desktop::tests::the_fingerprint_is_the_certificates_sha256", |child| {
            child.env_clear().env("OLO_REMOTE_DESKTOP_DEMO", "1");
            for key in ["HOME", "TMPDIR", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
                child.env(key, home.path());
            }
        })
        .is_some()
        {
            return;
        }
        let path = cert_path();
        assert!(path.starts_with(std::env::var_os("HOME").unwrap()));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let made = olo_pqc::tls::generate_mldsa87_self_signed("desktop.test").unwrap();
        let expected = made.sha256_hex.as_bytes().chunks_exact(2).map(|pair| std::str::from_utf8(pair).unwrap().to_ascii_uppercase()).collect::<Vec<_>>().join(":");
        let body = base64::engine::general_purpose::STANDARD.encode(made.cert.as_ref());
        let start = format!("-----BEGIN CERTIFICATE-----\n{body}\n");
        let target = path.with_extension("kept");
        std::fs::write(&target, format!("{start}-----END CERTIFICATE-----\n")).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(Reading::now().fingerprint.as_deref(), Some(expected.as_str()));
        let mut failures = Vec::new();
        for (problem, bad) in [
            ("missing header", "no certificate here"),
            ("empty", "-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----\n"),
            ("invalid certificate", "-----BEGIN CERTIFICATE-----\nAAEC\n-----END CERTIFICATE-----\n"),
            ("missing end", start.as_str()),
        ] {
            std::fs::write(&target, bad).unwrap();
            let reading = Reading::now();
            if !reading.certificate || reading.fingerprint.is_some() {
                failures.push(problem);
            }
        }
        // A restored file may start with a complete certificate but
        // have far more data than the identity reader can accept.
        std::fs::write(&target, format!("{start}-----END CERTIFICATE-----\n")).unwrap();
        std::fs::File::options().write(true).open(&target).unwrap().set_len(olo_system::remote_desktop::MAX_IDENTITY_BYTES + 1).unwrap();
        let reading = Reading::now();
        if !reading.certificate || reading.fingerprint.is_some() {
            failures.push("oversized file");
        }
        std::fs::remove_file(target).unwrap();
        let reading = Reading::now();
        if !reading.certificate || reading.fingerprint.is_some() {
            failures.push("dangling link");
        }
        assert!(failures.is_empty(), "the panel failed to recognize a damaged certificate: {failures:?}");
        // The listener may still be using the valid certificate it loaded earlier.
        Published { pid: std::process::id(), fingerprint: Some(expected.clone()), ..Default::default() }.save_to(&Published::path()).unwrap();
        assert_eq!(Reading::now().fingerprint, Some(expected));
    }
}
