//! Only one Olo Rex Client runs at a time on a display.
//!
//! There are two: the standalone one (`olo-rex`) and the Rex app that ships
//! with OTalk. Whichever opens takes the role ([`serving`]) here, before it
//! reads or changes anything else. If the other one has it, this one ends
//! ([`Elsewhere::finish`]):
//!
//! - A link, a folder or a place on a host goes to the client that runs.
//! - A person who only opened this one is told which one is open.
//! - If Olo started it, at login or again for an upgrade, nobody asked for
//!   a second one, and its log says so. The next time it opens, it has the
//!   windows that it had, and its hosts are as the person left them.
//!
//! A second launch of one client goes to the copy that runs ([`forward`]).
//! If that copy is stuck, the person is told so.
//!
//! A personal OTalk app, another OTalk profile, a preview and a demo are
//! neither of the two, and take no part in this.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use olo_kit::{
    instance::{self, Launch},
    moving, restore, store, widgets,
};
use olo_rex_manage::{
    open::{self, Request},
    serving::{self, Client, Role},
};
use olo_sync::Mutex;
use serde_json::Value;

use crate::{
    HostedRex, SavedAppState,
    alternate::{self, HANDOFF},
    server::demo_mode,
    ui::APP_ID,
};

/// A client that is opening or quitting has done so by now.
const SETTLES_WITHIN: Duration = Duration::from_secs(10);

/// A client that runs itself again is back by now.
const RETURNS_WITHIN: Duration = Duration::from_secs(3);

/// How often this looks while another client does either.
const AGAIN: Duration = Duration::from_millis(50);

static ROLE: Mutex<Option<Arc<Role>>> = Mutex::new(None);

/// The role, in the process that is the desktop's Rex client. Each socket
/// that it answers under an ordinary name keeps a share, so the other
/// client can't start while one is still open.
pub(crate) fn role() -> Option<Arc<Role>> {
    ROLE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The app has quit, or it never started. The role ends with its last
/// share.
pub(crate) fn let_go() {
    *ROLE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// This process may run as a Rex client. Keep this until the app has ended.
/// One that couldn't start can still show why, and the other client may
/// open meanwhile.
pub struct Only(());

impl Drop for Only {
    fn drop(&mut self) {
        let_go();
    }
}

/// Another client runs, so this process can't be one.
#[must_use]
pub struct Elsewhere {
    client: Client,
    running: Client,
    asked: Asked,
}

enum Asked {
    /// The copy of this client that runs has done it already.
    Done,
    /// Olo started this one.
    Nothing,
    /// A person did.
    Open,
    Places(Vec<Request>),
}

/// Hands a launch to the copy of this client that runs, as
/// [`instance::forward`] does. A login item has nothing to hand over: its
/// launch would open another window there. It ends all the same.
pub fn forward(id: &str, args: &[String]) -> bool {
    if !at_login() {
        return instance::forward(id, args);
    }
    let runs = instance::running(id);
    if runs {
        olo_kit::log_to_stderr();
        tracing::info!("Olo Rex Client runs already, so this login item ends.");
    }
    runs
}

/// Let the standalone client start, or say why it can't. `args` are its
/// own, and `place` is what they ask it to show.
pub(crate) fn standalone(args: &[String], place: Option<Request>) -> Result<Only, Elsewhere> {
    if demo_mode() {
        return Ok(Only(()));
    }
    start(Client::Standalone, args, place.into_iter().collect())
}

/// Let the OTalk client start in the profile at `root`, or say why it
/// can't. `args` are what a running copy of it would be handed. Call this
/// before anything of the app is opened.
pub fn otalk(root: &Path, args: &[String]) -> Result<Only, Elsewhere> {
    let desktop = olo_xdg::data_dir().join("otalk").canonicalize().is_ok_and(|desktop| desktop == root);
    if !desktop || demo_mode() {
        return Ok(Only(()));
    }
    let only = start(Client::Otalk, args, args.iter().map(|arg| request(arg)).collect())?;
    *LAUNCH.lock().unwrap_or_else(|e| e.into_inner()) = args.to_vec();
    Ok(only)
}

/// A person's first click on OTalk's Rex app installs it. This is for
/// before that: while the standalone client runs, nothing is to be
/// installed. `place` is what `open rex` takes.
pub fn look(place: Option<&str>) -> Result<(), Elsewhere> {
    if demo_mode() || !runs(Client::Standalone) {
        return Ok(());
    }
    Err(Elsewhere::new(Client::Otalk, Client::Standalone, place.into_iter().map(request).collect()))
}

/// What one of the OTalk client's arguments asks it for.
fn request(arg: &str) -> Request {
    if arg == "--quick-terminal" {
        return Request::QuickTerminal;
    }
    instance::argument_path(arg).map_or_else(|| HostedRex::request(arg), Request::Folder)
}

fn start(client: Client, args: &[String], places: Vec<Request>) -> Result<Only, Elsewhere> {
    let other = match client {
        Client::Standalone => Client::Otalk,
        Client::Otalk => Client::Standalone,
    };
    let (again, gives_up) = (again(), Instant::now() + SETTLES_WITHIN);
    let running = loop {
        // Both can have been open before an upgrade from a release without
        // this rule. There the standalone one served the desktop, so it is
        // the one that stays.
        let stays = if again { client == Client::Otalk && returns() } else { runs(other) };
        if stays {
            break other;
        }
        match Role::take(client) {
            Ok(Ok(role)) => {
                *ROLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(role));
                return Ok(Only(()));
            }
            Ok(Err(holder)) => {
                let holder = holder.map_or(other, |now| now.client);
                if again || at_login() || moving::claim() || Instant::now() >= gives_up {
                    break holder;
                }
                if holder == client && launch_id(client).is_some_and(|id| instance::forward(&id, args)) {
                    return Err(Elsewhere { client, running: client, asked: Asked::Done });
                }
            }
            Err(why) => {
                olo_kit::log_to_stderr();
                tracing::warn!("This client can’t serve the desktop: {why}");
                return Ok(Only(()));
            }
        }
        thread::sleep(AGAIN);
    };
    Err(Elsewhere::new(client, running, places))
}

/// Whether Olo ran this client again, for an upgrade or a new app_server.
/// It takes one to another display the same way, but there a person asked
/// for that. (For before the kit runs, which claims what says so.)
pub(crate) fn again() -> bool {
    !moving::claim() && [restore::RESTARTED_ENV, restore::ENV].iter().any(|set| std::env::var_os(set).is_some())
}

/// Whether the session starts this client now, as a login item. (One that
/// runs itself again still has the session's mark.)
fn at_login() -> bool {
    olo_xdg::started_at_login() && !again() && !moving::claim()
}

/// What `client` takes launches as. None: OTalk has no profile on this
/// desktop, so its client can't be running.
fn launch_id(client: Client) -> Option<String> {
    match client {
        Client::Standalone => Some(APP_ID.to_owned()),
        Client::Otalk => open::entry(client),
    }
}

/// Whether `client` runs. An older release's has no role, but takes
/// launches all the same. One with the role that takes none is opening or
/// quitting, and this waits until it has.
fn runs(client: Client) -> bool {
    let gives_up = Instant::now() + SETTLES_WITHIN;
    loop {
        if launch_id(client).is_some_and(|id| instance::running(&id)) {
            return true;
        }
        if serving::current().is_none_or(|now| now.client != client) {
            return false;
        }
        if Instant::now() >= gives_up {
            return true;
        }
        thread::sleep(AGAIN);
    }
}

/// Whether the standalone client runs, or is about to again. One that
/// quits removes its launch socket. One that runs itself again leaves it,
/// with nobody there for a moment.
fn returns() -> bool {
    let gives_up = Instant::now() + RETURNS_WITHIN;
    loop {
        if instance::running(APP_ID) || serving::current().is_some_and(|now| now.client == Client::Standalone) {
            return true;
        }
        if !instance::socket_path(APP_ID).exists() || Instant::now() >= gives_up {
            return false;
        }
        thread::sleep(AGAIN);
    }
}

impl Elsewhere {
    fn new(client: Client, running: Client, places: Vec<Request>) -> Self {
        // (An app that moves to another display has the arguments it was
        // first started with. A stuck copy of this client was asked for the
        // places already.)
        let asked = if again() || at_login() {
            Asked::Nothing
        } else if moving::claim() || places.is_empty() || running == client {
            Asked::Open
        } else {
            Asked::Places(places)
        };
        Self { client, running, asked }
    }

    /// Does all that is left for this process to do. An alert stays until
    /// the person has closed it, so let go of every lock first. An error is
    /// for the program that started this one: the place didn't open.
    pub fn finish(self) -> Result<(), open::Error> {
        match self.asked {
            Asked::Done => {}
            Asked::Nothing => {
                olo_kit::log_to_stderr();
                let kept = keep_windows(self.client);
                tracing::info!("Only one Olo Rex Client can be open at a time. The {:?} one is, so this one ends. Windows kept for the next time it opens: {kept}.", self.running);
            }
            Asked::Open => {
                keep_windows(self.client);
                alert(self.client, self.running);
            }
            Asked::Places(places) => {
                let id = launch_id(self.running).ok_or(open::Error::Missing)?;
                for place in places {
                    // (The standalone client takes few links. It comes to the
                    // front for the others, and the launch still fails.)
                    let (args, taken) = match place.args(self.running) {
                        Ok(args) => (args, Ok(())),
                        Err(why) => (Request::Client.args(self.running)?, Err(why)),
                    };
                    if !instance::forward(&id, &args) {
                        return Err(open::Error::Failed);
                    }
                    taken?;
                }
            }
        }
        Ok(())
    }
}

fn alert(client: Client, running: Client) {
    let id = match client {
        Client::Standalone => APP_ID,
        Client::Otalk => "olo.otalk.launch",
    };
    olo_kit::run(id, |_| {
        // (One that moves here from another display isn't handed to the copy
        // that runs here, so that one can be well.)
        let message = if client == running && !moving::claim() {
            let why = olo_kit::tr!("{} isn’t answering.", "Olo Rex Client");
            let then = olo_kit::tr!("It’s open already. If it doesn’t come back, use Force Quit in Activity Monitor, then open it again. Your sessions keep running.");
            format!("{why}\n\n{then}")
        } else {
            let why = olo_kit::tr!("Only one Olo Rex Client can be open at a time");
            // (Each goes by where Deskbar's menu has it. Both have one name.)
            let then = match running {
                Client::Standalone => olo_kit::tr!("The one from Applications is open. Quit it first, then open this one."),
                Client::Otalk => olo_kit::tr!("The one from OTalk Apps is open. Quit it first, then open this one."),
            };
            format!("{why}\n\n{then}")
        };
        widgets::open_app_alert("Olo Rex Client", "stop", &message, &["OK"], |_| {});
    });
}

fn windows_path(client: Client) -> PathBuf {
    olo_xdg::session_state_dir().join("rex").join(match client {
        Client::Standalone => "standalone-windows.json",
        Client::Otalk => "otalk-windows.json",
    })
}

fn kept_windows(client: Client) -> Vec<String> {
    fs::read(windows_path(client)).ok().and_then(|rows| serde_json::from_slice(&rows).ok()).unwrap_or_default()
}

/// Keeps what Olo handed over when it ran this client again: its windows,
/// each as it described itself, and which hosts were connected and which
/// the person had disconnected. Says how many windows there were.
fn keep_windows(client: Client) -> usize {
    let Some(state) = olo_kit::restored_state() else { return 0 };
    let (windows, record): (Vec<String>, _) = match client {
        Client::Standalone => {
            let app = serde_json::from_str::<SavedAppState>(&state).unwrap_or_default();
            (app.workspaces.iter().filter_map(|window| serde_json::to_string(window).ok()).collect(), Some(app))
        }
        Client::Otalk => {
            let mut rows: Vec<String> = serde_json::from_str(&state).unwrap_or_default();
            let record = alternate::take_record(&mut rows);
            (rows, record)
        }
    };
    let count = windows.len();
    let mut rows = kept_windows(client);
    // (Only the last record says how the hosts are.)
    alternate::take_record(&mut rows);
    rows.extend(windows);
    // (Its forwards and the rest end here, as when it quits.)
    let hosts = record.map(|app| SavedAppState { let_go: app.let_go, connected: app.connected, ..SavedAppState::default() });
    rows.extend(hosts.and_then(|hosts| serde_json::to_string(&hosts).ok()).map(|hosts| format!("{HANDOFF}{hosts}")));
    if rows.is_empty() {
        return 0;
    }
    let kept = serde_json::to_vec(&rows).map_err(io::Error::from).and_then(|rows| store::write_private(&windows_path(client), &rows));
    if let Err(why) = kept {
        tracing::warn!("Olo Rex Client couldn’t keep its windows: {why}");
    }
    count
}

/// The windows that this client had when it last ended for the other one,
/// and the record of its hosts ([`alternate::take_record`]). Once they are
/// open again, [`windows_are_open`] drops them.
pub(crate) fn windows() -> Vec<String> {
    alternate::client().map(kept_windows).unwrap_or_default()
}

pub(crate) fn windows_are_open() {
    if let Some(client) = alternate::client() {
        let _ = fs::remove_file(windows_path(client));
    }
}

/// What the OTalk client was asked for as it started.
static LAUNCH: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The app has opened all that [`reopen`] gave it.
pub(crate) struct Reopened;

/// Adds [`windows`] to those that OTalk opens as it starts.
pub(crate) fn reopen(saved: &mut Vec<String>) {
    let windows = windows();
    if windows.is_empty() {
        return;
    }
    // OTalk looks at what it was started for only if no window comes back.
    // (A row without a number is its source editor's.)
    let launch = std::mem::take(&mut *LAUNCH.lock().unwrap_or_else(|e| e.into_inner()));
    let comes_back = |row: &String| serde_json::from_str::<Value>(row).is_ok_and(|row| row["window"].is_u64());
    if !launch.is_empty() && windows.iter().any(comes_back) {
        olo_kit::proxy().send(Launch::new(launch, None));
    }
    saved.extend(windows);
    olo_kit::proxy().send(Reopened);
}
