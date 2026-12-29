//! Integrations ▸ Google: the Google accounts Olo is connected to, and
//! which of Mail, Calendar and DiskBackup use each (Ben, 2026-11-18:
//! "for each google workspace account you add you setup the "Olo"
//! google app … and that should handle DiskBackup, Email, Calendar,
//! anything else we add later … for each google workspace we should
//! have it be e.g. "Olo ([an address])" … add as many google
//! workspaces as we want in prefs -> integrations and then choose which
//! ones are enabled for mail, calendar, diskbackup in like a grid").
//!
//! `olo_google::accounts` is the list and the sign-ins; this is what
//! the person sees of it:
//!
//! - a grid: each account, a tick for each service (one that its
//!   sign-in wasn't allowed can't be ticked: Sign In Again), Remove;
//! - Add Account… offers manual setup and agent setup. Only the agent
//!   needs a login from Olo Passwords. It finishes with
//!   `olo-preferences --google-setup-done` ([`setup_done`]).
//! - Bring It Into Olo… offers the same choice for DiskBackup's older
//!   Google Drive accounts. Both paths keep the existing client so
//!   DiskBackup can still see its backups.
//!
//! Ticking DiskBackup for an account backs up to its Drive (DiskBackup
//! does it: `olo-diskbackup --set-up-drive-account`); unticking stops
//! that (what's there stays).

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use olo_google::{
    accounts::{self, Account, Service},
    setup::{self, Task},
};
use olo_keychain::Shareable;
use olo_kit::{
    Child, Cx, Element, IntoElement, ParentElement as _, SharedString, Styled as _, div, metrics as m, px,
    widgets::{Button, CheckBox, LinkButton, MenuField, StringView, TextControl, TextField},
};
use olo_protocol::PasswordManager;
use olo_sync::Mutex;

use crate::{
    Msg, PanelView,
    form::Ui,
    integrations::{
        accounts::{Row, Table, actions},
        buttons, sentence,
    },
};

/// How an account's sign-in stands.
#[derive(Clone, Debug, PartialEq)]
enum Stands {
    Checking,
    Signed,
    Failed(String),
}

/// Passwords' Google logins, for the agent to sign in with.
#[derive(Clone, Debug, Default, PartialEq)]
enum Logins {
    #[default]
    Reading,
    Read(Vec<Shareable>),
    Failed(String),
}

/// Each request owns its results. A late reply after Cancel cannot fill
/// the login menu for another account.
#[derive(Clone)]
enum Adding {
    Choose(Task),
    Agent(Task, Arc<Mutex<Logins>>),
    ByHand(Task),
}

const AGENT_UNAVAILABLE: &str = "The setup agent needs Olo Passwords. With 1Password selected, set up the account by hand.";

fn check_passwords(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("stopped".into());
    }
    if crate::prefs().settings.as_ref().is_some_and(|s| s.security.passwords.manager == PasswordManager::Olo) { Ok(()) } else { Err(olo_kit::words::tr(AGENT_UNAVAILABLE).to_owned()) }
}

/// What's under way, or how it went.
#[derive(Clone, Debug, Default, PartialEq)]
enum Doing {
    #[default]
    Nothing,
    Busy(String),
    MissingClient(String),
    Said(String),
    /// The agent at work: what's said, and what it waits for: that
    /// account to be listed (bringing DiskBackup's app in), or any not
    /// listed when it started (a new one).
    Agent {
        said: String,
        account: Option<String>,
        known: Vec<String>,
    },
    /// The agent's account came: the message goes, and the adding with it.
    Arrived,
    Failed(String),
}

pub struct State {
    table: Table,
    /// The accounts and how each stands (None: not read yet).
    accounts: Arc<Mutex<Option<Vec<(Account, Stands)>>>>,
    /// DiskBackup backs up to this account's Drive with its own app
    /// from before, and the account isn't connected: (address, client id).
    legacy: Arc<Mutex<Option<(String, String)>>>,
    /// The account DiskBackup backs up to, if Google Drive.
    drive: Arc<Mutex<Option<String>>>,
    adding: Option<Adding>,
    login: usize,
    doing: Arc<Mutex<Doing>>,
    /// Cancel any remaining steps after leaving setup or changing the manager.
    cancel: Arc<AtomicBool>,
    client_id: Child<TextField>,
    client_secret: Child<TextField>,
    proxy: olo_kit::Proxy,
    /// Followed: the list changes (an agent finished, Calendar's or Mail's
    /// box unticked one), and is read again.
    _watch: Option<olo_kit::watch::Watch>,
}

impl Drop for State {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// The Google part of the Integrations panel's state, in its view.
fn state_of(v: &mut PanelView) -> Option<&mut State> {
    crate::integrations::state_of(v).map(|i| &mut i.google)
}

/// `service` ticked or not for `address`, the list saved (Mail's and
/// Calendar's boxes untick through this too). Blocking (a small file).
pub fn tick(address: &str, service: Service, on: bool) {
    let mut all = accounts::accounts();
    accounts::tick(&mut all, address, service, on);
    if let Err(e) = accounts::save(&all) {
        tracing::warn!("google accounts: couldn’t save ({e})");
    }
}

/// The OAuth client DiskBackup signed in to Google Drive with before
/// Olo's Google accounts (`olo_system::secrets::DISKBACKUP_GOOGLE`), and
/// the account it backs up to. Blocking (the keyring).
pub fn legacy_client() -> Option<olo_google::Client> {
    // (`OLO_DISKBACKUP_GOOGLE`: a test's, as DiskBackup takes it.)
    let kept = match std::env::var("OLO_DISKBACKUP_GOOGLE") {
        Ok(t) => t.into_bytes(),
        Err(_) => olo_system::secrets::lookup(olo_system::secrets::DISKBACKUP_GOOGLE.attributes).ok()??,
    };
    let v: serde_json::Value = serde_json::from_slice(&kept).ok()?;
    serde_json::from_value(v.get("client")?.clone()).ok()
}

/// The account DiskBackup backs up to, if it's a Google Drive.
fn diskbackup_account() -> Option<String> {
    match olo_protocol::diskbackup::Settings::load().target {
        olo_protocol::diskbackup::Target::GoogleDrive { account, .. } => Some(account),
        _ => None,
    }
}

impl State {
    pub fn new(cx: &mut Cx<PanelView>) -> State {
        let field = |cx: &mut Cx<PanelView>, hint: &str, password: bool| {
            let hint = hint.to_owned();
            crate::form::text_field(cx, |f| f.hint(hint).password(password))
        };
        let client_id = field(cx, "….apps.googleusercontent.com", false);
        let client_secret = field(cx, "GOCSPX-…", true);
        let mut st = State {
            table: Table::new(),
            accounts: Arc::default(),
            legacy: Arc::default(),
            drive: Arc::default(),
            adding: None,
            login: 0,
            doing: Arc::default(),
            cancel: Arc::default(),
            client_id,
            client_secret,
            proxy: olo_kit::proxy(),
            _watch: None,
        };
        // (Tests, the layout lint, never read the keyring or the network:
        // two accounts, one used for Mail and Calendar, the other for
        // Calendar and DiskBackup, whose sign-in wasn't allowed Mail.)
        if cfg!(test) {
            let all: Vec<String> = Service::ALL.iter().map(|s| s.scope().to_owned()).collect();
            *st.accounts.lock().unwrap() = Some(vec![
                (Account { address: "ada@example.com".into(), services: vec![Service::Mail, Service::Calendar], scopes: all.clone() }, Stands::Signed),
                (
                    Account { address: "ada@example.org".into(), services: vec![Service::Calendar, Service::DiskBackup], scopes: all.into_iter().filter(|s| s != Service::Mail.scope()).collect() },
                    Stands::Signed,
                ),
            ]);
            *st.drive.lock().unwrap() = Some("ada@example.org".into());
            *st.legacy.lock().unwrap() = Some(("ada.lovelace@analytical-engines.example.net".into(), "123.apps.googleusercontent.com".into()));
        } else {
            st.check();
            let (proxy, accounts, legacy, drive, doing) = (st.proxy.clone(), st.accounts.clone(), st.legacy.clone(), st.drive.clone(), st.doing.clone());
            st._watch = olo_kit::watch::watch([accounts::path()], move |_| {
                let (accounts, legacy, drive, doing, proxy) = (accounts.clone(), legacy.clone(), drive.clone(), doing.clone(), proxy.clone());
                std::thread::spawn(move || read(&accounts, &legacy, &drive, &doing, &proxy, false));
            });
        }
        st
    }

    /// Read the accounts, and try each one's sign-in, on a worker.
    fn check(&self) {
        let (accounts, legacy, drive, doing, proxy) = (self.accounts.clone(), self.legacy.clone(), self.drive.clone(), self.doing.clone(), self.proxy.clone());
        std::thread::spawn(move || read(&accounts, &legacy, &drive, &doing, &proxy, true));
    }

    fn start(&mut self, adding: Adding) {
        self.cancel.store(true, Ordering::Relaxed);
        *self.doing.lock().unwrap() = Doing::Nothing;
        self.cancel = Arc::default();
        self.login = 0;
        self.adding = Some(adding);
    }

    /// Only “Set Up with an Agent…” can ask Olo Passwords to open or unlock.
    fn read_logins(&mut self, task: Task) {
        let logins = Arc::new(Mutex::new(Logins::Reading));
        self.start(Adding::Agent(task, logins.clone()));
        if cfg!(test) {
            *logins.lock().unwrap() = Logins::Read(Vec::new());
            return;
        }
        let (cancel, proxy) = (self.cancel.clone(), self.proxy.clone());
        std::thread::spawn(move || {
            let reply = setup::google_logins(|| check_passwords(&cancel));
            *logins.lock().unwrap() = match reply {
                Ok(found) => Logins::Read(found),
                Err(e) => Logins::Failed(e),
            };
            proxy.send(Msg::Redraw);
        });
    }

    /// The agent started on its task, with the login chosen, on a worker.
    fn start_agent(&mut self, claude: olo_protocol::ClaudeCode) {
        let Some(Adding::Agent(task, logins)) = self.adding.clone() else { return };
        let Logins::Read(found) = logins.lock().unwrap().clone() else { return };
        let Some(login) = found.get(self.login).cloned() else { return };
        *self.doing.lock().unwrap() = Doing::Busy(olo_kit::words::tr("Starting the agent…").into());
        let account = match &task {
            Task::Extend { address, .. } => Some(address.clone()),
            Task::Make => None,
        };
        let known: Vec<String> = self.accounts.lock().unwrap().iter().flatten().map(|(a, _)| a.address.clone()).collect();
        let (doing, proxy, cancel) = (self.doing.clone(), self.proxy.clone(), self.cancel.clone());
        std::thread::spawn(move || {
            let result = match setup::start(&login, &task, &claude, || check_passwords(&cancel)) {
                Ok(screen) => Doing::Agent {
                    said: olo_kit::tr!("Claude Code is working on the “{}” agent screen. You can follow along in Terminal. The account will appear here when setup finishes.", screen),
                    account,
                    known,
                },
                Err(e) => Doing::Failed(sentence(&olo_kit::tr!("the agent didn’t start: {}", e))),
            };
            let mut state = doing.lock().unwrap();
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            *state = result;
            drop(state);
            proxy.send(Msg::Redraw);
        });
    }

    /// Get any saved client on the worker before opening the browser.
    fn sign_in(&mut self, address: Option<String>, client: impl FnOnce() -> Result<olo_google::Client, Doing> + Send + 'static) {
        *self.doing.lock().unwrap() = Doing::Busy(olo_kit::words::tr("Waiting for you to sign in to Google in the browser…").into());
        self.cancel = Arc::default();
        let (doing, proxy, cancel, accounts_, legacy, drive) = (self.doing.clone(), self.proxy.clone(), self.cancel.clone(), self.accounts.clone(), self.legacy.clone(), self.drive.clone());
        std::thread::spawn(move || {
            let now = client().and_then(|client| {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Doing::Nothing);
                }
                let signed = accounts::sign_in(&client, address.as_deref(), &cancel, accounts::open_consent).map_err(|e| Doing::Failed(sentence(&e)))?;
                if cancel.load(Ordering::Relaxed) {
                    return Err(Doing::Nothing);
                }
                if let Some(address) = address
                    && !signed.email.eq_ignore_ascii_case(&address)
                {
                    return Err(Doing::Failed(olo_kit::tr!("Sign in as {} to use this Google Cloud project.", address)));
                }
                connect(&client, &signed).map_err(|e| Doing::Failed(sentence(&e)))
            });
            {
                let mut state = doing.lock().unwrap();
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                *state = now.map_or_else(|error| error, Doing::Said);
            }
            read(&accounts_, &legacy, &drive, &doing, &proxy, true);
        });
    }

    /// The client typed (by hand).
    fn typed_client(&self, cx: &Cx<PanelView>) -> olo_google::Client {
        olo_google::Client { id: self.client_id.read(cx).text().trim().to_owned(), secret: self.client_secret.read(cx).text().trim().to_owned() }
    }

    /// `service` for `address` ticked or not: DiskBackup is moved there
    /// (or stopped) by DiskBackup itself, first.
    fn set(&mut self, address: String, service: Service, on: bool) {
        // (At once on screen; the file follows.)
        if let Some(list) = self.accounts.lock().unwrap().as_mut() {
            let mut plain: Vec<Account> = list.iter().map(|(a, _)| a.clone()).collect();
            accounts::tick(&mut plain, &address, service, on);
            for ((a, _), b) in list.iter_mut().zip(plain) {
                *a = b;
            }
        }
        let (doing, proxy, drive) = (self.doing.clone(), self.proxy.clone(), self.drive.clone());
        if service != Service::DiskBackup {
            std::thread::spawn(move || tick(&address, service, on));
            return;
        }
        *doing.lock().unwrap() = Doing::Busy(if on {
            olo_kit::tr!("DiskBackup is setting up its backups in {}’s Google Drive…", address)
        } else {
            olo_kit::words::tr("DiskBackup is stopping its backups to Google Drive…").to_owned()
        });
        std::thread::spawn(move || {
            let args: Vec<&str> = if on { vec!["--set-up-drive-account", &address] } else { vec!["--disconnect-drive"] };
            let now = match crate::ask_program("olo-diskbackup", &args) {
                Ok(out) => {
                    tick(&address, Service::DiskBackup, on);
                    *drive.lock().unwrap() = on.then(|| address.clone());
                    Doing::Said(sentence(out.lines().last().unwrap_or(if on { "DiskBackup backs up there now" } else { "DiskBackup no longer backs up to Google Drive" })))
                }
                Err(why) => {
                    // (As it was: the file was never changed.)
                    Doing::Failed(sentence(&olo_kit::tr!("DiskBackup couldn’t: {}", why)))
                }
            };
            *doing.lock().unwrap() = now;
            proxy.send(Msg::Redraw);
        });
    }

    /// An account disconnected from Olo: what signs it in forgotten, off
    /// the list (Mail and Calendar let go of it; DiskBackup stops backing
    /// up to its Drive first, if it does).
    fn remove(&mut self, address: String) {
        let (accounts_, doing, proxy, drive) = (self.accounts.clone(), self.doing.clone(), self.proxy.clone(), self.drive.clone());
        let backs_up = drive.lock().unwrap().as_deref().is_some_and(|d| d.eq_ignore_ascii_case(&address));
        std::thread::spawn(move || {
            if backs_up && let Err(why) = crate::ask_program("olo-diskbackup", &["--disconnect-drive"]) {
                *doing.lock().unwrap() = Doing::Failed(sentence(&olo_kit::tr!("DiskBackup backs up to its Drive and couldn’t stop: {}", why)));
                proxy.send(Msg::Redraw);
                return;
            }
            let now = match accounts::remove(&address) {
                Ok(()) => Doing::Said(olo_kit::tr!("{} is disconnected from Olo. Its app stays in its Google Cloud project, to connect it again with.", address)),
                Err(e) => Doing::Failed(olo_kit::tr!("The list of Google accounts couldn’t be saved ({}).", e)),
            };
            if let Some(list) = accounts_.lock().unwrap().as_mut() {
                list.retain(|(a, _)| !a.address.eq_ignore_ascii_case(&address));
            }
            *doing.lock().unwrap() = now;
            proxy.send(Msg::Redraw);
        });
    }

    fn stop_adding(&mut self, cx: &mut Cx<PanelView>) {
        self.cancel.store(true, Ordering::Relaxed);
        let mut doing = self.doing.lock().unwrap();
        if matches!(*doing, Doing::Busy(_)) {
            *doing = Doing::Nothing;
        }
        drop(doing);
        self.adding = None;
        self.client_secret.update(cx, |f, cx| f.clear_secret(cx));
        self.client_id.update(cx, |f, cx| f.set_text("", cx));
    }
}

/// The accounts read (each one's sign-in tried, with `check`), and
/// whether DiskBackup has an app of its own from before.
fn read(
    accounts_: &Arc<Mutex<Option<Vec<(Account, Stands)>>>>,
    legacy: &Arc<Mutex<Option<(String, String)>>>,
    drive: &Arc<Mutex<Option<String>>>,
    doing: &Arc<Mutex<Doing>>,
    proxy: &olo_kit::Proxy,
    check: bool,
) {
    let listed = accounts::accounts();
    // (The account the agent was making, or bringing in, is here: its
    // message goes.)
    {
        let mut d = doing.lock().unwrap();
        if let Doing::Agent { account, known, .. } = &*d {
            let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
            let came = listed.iter().any(|l| match account {
                Some(wanted) => same(&l.address, wanted),
                None => !known.iter().any(|k| same(k, &l.address)),
            });
            if came {
                *d = Doing::Arrived;
            }
        }
    }
    {
        let mut held = accounts_.lock().unwrap();
        let before = held.take().unwrap_or_default();
        *held = Some(
            listed
                .iter()
                .map(|a| {
                    let was = before.iter().find(|(b, _)| b.address == a.address).map(|(_, s)| s.clone());
                    (a.clone(), if check { Stands::Checking } else { was.unwrap_or(Stands::Checking) })
                })
                .collect(),
        );
    }
    let backs_up = diskbackup_account();
    *drive.lock().unwrap() = backs_up.clone();
    *legacy.lock().unwrap() = backs_up.filter(|a| !listed.iter().any(|l| l.address.eq_ignore_ascii_case(a))).and_then(|a| legacy_client().map(|c| (a, c.id)));
    proxy.send(Msg::Redraw);
    let unchecked: Vec<Account> = accounts_.lock().unwrap().iter().flatten().filter(|(_, s)| *s == Stands::Checking).map(|(a, _)| a.clone()).collect();
    // (Pictures and the lint: `OLO_PREFS_DEMO_GOOGLE=signed` takes every
    // account listed (`OLO_GOOGLE_ACCOUNTS`, made-up ones) for signed in
    // and asks Google and the keyring nothing.)
    let demo = std::env::var("OLO_PREFS_DEMO_GOOGLE").ok().as_deref() == Some("signed");
    for a in unchecked {
        let now = match if demo { Ok(String::new()) } else { accounts::token(&a.address, true, "Olo Preferences") } {
            Ok(_) => Stands::Signed,
            Err(accounts::NoToken::NotConnected) => Stands::Failed(olo_kit::words::tr("Its sign-in isn’t in the keyring: sign in again.").into()),
            Err(accounts::NoToken::Network(e)) => Stands::Failed(sentence(&e)),
            Err(accounts::NoToken::Refused(_)) => Stands::Failed(olo_kit::words::tr("Google no longer takes its sign-in: sign in again.").into()),
        };
        if let Some(list) = accounts_.lock().unwrap().as_mut()
            && let Some(entry) = list.iter_mut().find(|(b, _)| b.address == a.address)
        {
            entry.1 = now;
        }
        proxy.send(Msg::Redraw);
    }
}

/// Signed in with `client`: the account listed (DiskBackup's column
/// ticked where DiskBackup backs up to its Drive already), and what it
/// may be used for said. Blocking.
fn connect(client: &olo_google::Client, signed: &olo_google::SignedIn) -> Result<String, String> {
    let account = accounts::connected(client, signed)?;
    if diskbackup_account().is_some_and(|d| d.eq_ignore_ascii_case(&account.address)) {
        tick(&account.address, Service::DiskBackup, true);
    }
    let missing: Vec<&str> = Service::ALL.iter().filter(|s| !account.allowed(**s)).map(|s| s.name()).collect();
    Ok(match missing.as_slice() {
        [] => format!("Connected {}.", account.address),
        some => olo_kit::tr!("Connected {}, but its sign-in wasn’t allowed {}: Sign In Again and allow everything it asks.", account.address, some.join(" or ")),
    })
}

fn act(ui: &Ui, f: impl Fn(&mut State, &mut Cx<PanelView>) + 'static) -> impl Fn(&olo_kit::ClickEvent, &mut olo_kit::WindowCx) + 'static {
    ui.on_click_view(move |v, cx| {
        if let Some(st) = state_of(v) {
            f(st, cx);
        }
        cx.notify();
    })
}

pub fn ui(ui: &mut Ui, st: &mut State) {
    {
        let mut d = st.doing.lock().unwrap();
        if let Doing::MissingClient(address) = &*d {
            st.adding = Some(Adding::ByHand(Task::Make));
            *d = Doing::Failed(olo_kit::tr!("Enter the client ID and secret from the Google Cloud project for {}.", address));
        } else if *d == Doing::Arrived {
            *d = Doing::Nothing;
            if matches!(st.adding, Some(Adding::Agent(..))) {
                st.adding = None;
            }
        }
    }
    let listed = st.accounts.lock().unwrap().clone();
    let doing = st.doing.lock().unwrap().clone();
    let busy = matches!(doing, Doing::Busy(_));
    let started = matches!(doing, Doing::Agent { .. });
    let agent_available = ui.s.security.passwords.manager == PasswordManager::Olo;
    if !agent_available
        && !busy
        && !started
        && let Some(Adding::Agent(task, _)) = &st.adding
    {
        st.start(Adding::Choose(task.clone()));
    }
    let mut items = Vec::new();
    let list = listed.as_deref().unwrap_or_default();
    let checking = list.iter().any(|(_, s)| *s == Stands::Checking);
    let mut controls = Vec::new();
    if st.adding.is_none() {
        items.push(StringView::new("Olo uses a separate Google Cloud project for each account.").dim(true).wrap(true).into_element());
        let mut rows: Vec<_> = list
            .iter()
            .map(|(account, stands)| {
                let used = Service::ALL.into_iter().filter(|s| account.ticked(*s) && account.allowed(*s)).map(|s| olo_kit::words::tr(s.name())).collect::<Vec<_>>().join(", ");
                let (status, detail) = match stands {
                    Stands::Checking => (olo_kit::words::tr("Checking…").to_owned(), String::new()),
                    Stands::Failed(why) => (olo_kit::words::tr("Can’t sign in").to_owned(), why.clone()),
                    Stands::Signed => (olo_kit::words::tr("Connected.").to_owned(), String::new()),
                };
                Row { id: account.address.clone(), name: account.address.clone(), used, status, detail, problem: matches!(stands, Stands::Failed(_)) }
            })
            .collect();
        let legacy = st.legacy.lock().unwrap().clone();
        if let Some((address, _)) = &legacy {
            rows.push(Row {
                id: format!("legacy:{address}"),
                name: address.clone(),
                used: "DiskBackup".into(),
                status: olo_kit::words::tr("Connected.").to_owned(),
                detail: olo_kit::words::tr("DiskBackup’s own app, from before. Bring it in for Mail and Calendar too; the backups stay put.").to_owned(),
                problem: false,
            });
        }
        let picked = st.table.show(ui, &mut items, "Google", rows, listed.is_none(), None);
        let chosen = list.iter().find(|(a, _)| Some(&a.address) == picked.as_ref());
        if let Some((account, stands)) = chosen {
            let mut uses = div().flex().flex_row().flex_wrap().gap(px(m::SPACING));
            for s in Service::ALL {
                let address = account.address.clone();
                let tick = CheckBox::new(s.name(), account.ticked(s) && account.allowed(s)).id(format!("google-{}-{}", s.name(), account.address)).enabled(!busy && account.allowed(s)).on_toggle(
                    ui.on_view(move |v: &mut PanelView, on: &bool, cx| {
                        if let Some(st) = state_of(v) {
                            st.set(address.clone(), s, *on);
                        }
                        cx.notify();
                    }),
                );
                uses = uses.child(tick);
            }
            items.push(uses.into_element());
            let not_allowed: Vec<_> = Service::ALL.into_iter().filter(|s| !account.allowed(*s)).map(Service::name).collect();
            if !not_allowed.is_empty() && *stands == Stands::Signed {
                items.push(StringView::new(olo_kit::tr!("{}; not allowed {} (sign in again)", olo_kit::words::tr("signed in"), not_allowed.join(", "))).wrap(true).into_element());
            }
            if *stands != Stands::Signed && *stands != Stands::Checking || !not_allowed.is_empty() {
                let address = account.address.clone();
                controls.push(
                    Button::new("Sign In Again")
                        .id(format!("google-again-{address}"))
                        .enabled(!busy)
                        .on_click(act(ui, move |st, _| {
                            let address = address.clone();
                            st.sign_in(Some(address.clone()), move || accounts::secret(&address).map(|s| s.client).ok_or(Doing::MissingClient(address)));
                        }))
                        .into_element(),
                );
            }
        } else if let Some((a, c)) = legacy.filter(|(a, _)| picked == Some(format!("legacy:{a}"))) {
            controls.push(
                Button::new("Bring It Into Olo…")
                    .id("google-bring-in")
                    .enabled(!busy)
                    .on_click(act(ui, move |st, _| st.start(Adding::Choose(Task::Extend { address: a.clone(), client_id: c.clone() }))))
                    .into_element(),
            );
        }
        let address = chosen.map(|(a, _)| a.address.clone());
        controls.push(
            Button::new("Remove")
                .id("google-remove")
                .enabled(!busy && address.is_some())
                .on_click(act(ui, move |st, _| {
                    if let Some(address) = &address {
                        st.remove(address.clone());
                    }
                }))
                .into_element(),
        );
    }
    match st.adding.clone() {
        Some(Adding::Choose(task)) => {
            if let Task::Extend { address, .. } = &task {
                items.push(
                    StringView::new(olo_kit::tr!("Use DiskBackup’s Google Cloud project for {}. Keep the same client so DiskBackup can still see its backups.", address)).wrap(true).into_element(),
                );
            }
            let explanation = if agent_available {
                "Claude Code sets up Google Cloud on its own screen. Olo Passwords fills in the login you choose without showing the agent your password."
            } else {
                AGENT_UNAVAILABLE
            };
            items.push(StringView::new(explanation).wrap(true).into_element());
            let manual = task.clone();
            items.push(
                buttons(vec![
                    Button::new("Set Up by Hand…").id("google-by-hand").default(!agent_available).on_click(act(ui, move |st, _| st.start(Adding::ByHand(manual.clone())))).into_element(),
                    Button::new("Set Up with an Agent…").id("google-agent").enabled(agent_available).on_click(act(ui, move |st, _| st.read_logins(task.clone()))).into_element(),
                    Button::new("Cancel").on_click(act(ui, |st, cx| st.stop_adding(cx))).into_element(),
                ])
                .into_element(),
            );
        }
        Some(Adding::Agent(_, _)) if started => {
            say(&mut items, &doing);
            items.push(buttons(vec![Button::new("Done").on_click(act(ui, |st, cx| st.stop_adding(cx))).into_element()]).into_element());
        }
        Some(Adding::Agent(task, logins)) => {
            let logins = logins.lock().unwrap().clone();
            match &logins {
                Logins::Reading => items.push(StringView::new("Reading logins from Olo Passwords…").wrap(true).into_element()),
                Logins::Failed(e) => items.push(StringView::new(sentence(&olo_kit::tr!("Olo Passwords couldn’t list your logins. {}", e))).wrap(true).into_element()),
                Logins::Read(found) if found.is_empty() => {
                    items.push(StringView::new("Olo Passwords has no logins. Add a Google login there or set up the account by hand.").wrap(true).into_element())
                }
                Logins::Read(found) => {
                    let names: Vec<SharedString> = found.iter().map(|l| SharedString::from(setup::label(l))).collect();
                    let pick = ui.on_view(|v: &mut PanelView, i: &usize, cx| {
                        if let Some(st) = state_of(v) {
                            st.login = *i;
                        }
                        cx.notify();
                    });
                    items.push(div().flex().child(MenuField::new("google-login", names, st.login.min(found.len() - 1)).label("Google account’s login:").enabled(!busy).on_change(pick)).into_element());
                }
            }
            say(&mut items, &doing);
            let ready = matches!(&logins, Logins::Read(l) if !l.is_empty()) && agent_available && !busy;
            let claude = ui.s.ai.claude_code.clone();
            items.push(
                buttons(vec![
                    Button::new("Start the Agent").default(true).enabled(ready).on_click(act(ui, move |st, _| st.start_agent(claude.clone()))).into_element(),
                    Button::new("Set Up by Hand…").id("google-by-hand").enabled(!busy).on_click(act(ui, move |st, _| st.start(Adding::ByHand(task.clone())))).into_element(),
                    Button::new("Cancel").on_click(act(ui, |st, cx| st.stop_adding(cx))).into_element(),
                ])
                .into_element(),
            );
        }
        Some(Adding::ByHand(task)) => {
            let console = match &task {
                Task::Extend { address, client_id } => {
                    items.push(
                        StringView::new(olo_kit::tr!("Use DiskBackup’s Google Cloud project for {}. Keep the same client so DiskBackup can still see its backups.", address)).wrap(true).into_element(),
                    );
                    items.push(StringView::new(format!("{} {client_id}", olo_kit::words::tr("Client ID:"))).wrap(true).into_element());
                    items.push(StringView::new("Enable the Gmail and CalDAV APIs. In Data Access, keep the Drive scope and add these two scopes.").wrap(true).into_element());
                    for service in [Service::Mail, Service::Calendar] {
                        items.push(StringView::new(service.scope()).into_element());
                    }
                    setup::CLIENTS
                }
                Task::Make => {
                    items.push(StringView::new("In Google Cloud, signed in as the account, make its app, “Olo (its address)”:").dim(true).wrap(true).into_element());
                    let steps = setup::steps("Olo (its address)")
                        .into_iter()
                        .enumerate()
                        .map(|(i, (title, _, _))| StringView::new(format!("{}. {}", i + 1, olo_kit::words::tr(title))).dim(true).wrap(true).into_element());
                    items.push(div().pl(px(m::SPACING)).flex().flex_col().children(steps).into_element());
                    items.push(
                        StringView::new(
                            "Then its client’s ID and secret here, and sign in: Google asks in your browser whether Olo may read your mail, use your calendars and keep DiskBackup’s files in your Drive.",
                        )
                        .dim(true)
                        .wrap(true)
                        .into_element(),
                    );
                    setup::NEW_PROJECT
                }
            };
            items.push(
                div()
                    .flex()
                    .child(LinkButton::new("Google Cloud Console…").id("google-console").on_click(move |_, _| {
                        let _ = olo_xdg::open::open(&olo_xdg::open::Target::Url(console.into()));
                    }))
                    .into_element(),
            );
            let ready = if matches!(task, Task::Make) {
                let divider = crate::form::divider_for(&["Client ID:", "Client secret:"]);
                items.push(TextControl::new(ui.cx, &st.client_id).label("Client ID:").divider(divider).into_element());
                items.push(TextControl::new(ui.cx, &st.client_secret).label("Client secret:").divider(divider).into_element());
                st.typed_client(ui.cx).check().is_ok()
            } else {
                true
            };
            say(&mut items, &doing);
            items.push(
                buttons(vec![
                    Button::new("Sign In with Google")
                        .default(true)
                        .enabled(ready && !busy)
                        .on_click(act(ui, move |st, cx| match task.clone() {
                            Task::Make => {
                                let client = st.typed_client(cx);
                                st.sign_in(None, move || Ok(client));
                            }
                            Task::Extend { address, client_id } => {
                                st.sign_in(Some(address.clone()), move || {
                                    legacy_client()
                                        .filter(|client| client.id == client_id && diskbackup_account().as_ref() == Some(&address))
                                        .ok_or_else(|| Doing::Failed(olo_kit::words::tr("Olo couldn’t load DiskBackup’s Google Drive client. Cancel and check the account again.").to_owned()))
                                });
                            }
                        }))
                        .into_element(),
                    Button::new("Cancel").on_click(act(ui, |st, cx| st.stop_adding(cx))).into_element(),
                ])
                .into_element(),
            );
        }
        None => {
            say(&mut items, &doing);
            let check = Button::new("Check Again").id("google-check").enabled(!checking && !busy && !list.is_empty()).on_click(act(ui, |st, _| st.check()));
            controls.insert(0, Button::new("Add Account…").id("google-add").enabled(!busy).on_click(act(ui, |st, _| st.start(Adding::Choose(Task::Make)))).into_element());
            items.push(actions(controls, check));
        }
    }
    crate::windows::section(ui, "Google", items);
}

/// What's under way, or how it went, under the rest.
fn say(items: &mut Vec<Element>, doing: &Doing) {
    match doing {
        Doing::Nothing | Doing::Arrived | Doing::MissingClient(_) => {}
        Doing::Busy(what) | Doing::Said(what) | Doing::Agent { said: what, .. } => items.push(StringView::new(what.clone()).wrap(true).into_element()),
        Doing::Failed(why) => items.push(StringView::new(why.clone()).wrap(true).color(olo_kit::style::c(olo_kit::theme::palette().failure)).into_element()),
    }
}

/// `olo-preferences --google-setup-done [CLIENT_FILE] [--account ADDRESS]
/// [--screen NAME]`: what the agent runs when the account's app is
/// made (`olo_google::setup`): Olo signed in with its client (Google's
/// consent page opened on the agent's screen, for it to allow; with no
/// screen, in the person's browser), the account listed, and each of
/// Mail, Calendar and DiskBackup tried with it, said on standard
/// output. `--account`: an account whose app is there already (one
/// connected before, or DiskBackup's own from before), signed in again
/// with that app's client. The exit status says whether it's connected.
pub fn setup_done(args: &[String]) -> i32 {
    match setup_done_with(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("olo-preferences: {e}");
            1
        }
    }
}

fn setup_done_with(args: &[String]) -> Result<(), String> {
    let (mut file, mut account, mut screen) = (None::<String>, None::<String>, None::<String>);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--account" => account = it.next().cloned(),
            // (An empty name is none: the person's browser.)
            "--screen" => screen = it.next().cloned().filter(|s| !s.trim().is_empty()),
            f if !f.starts_with('-') && file.is_none() => file = Some(f.to_owned()),
            other => return Err(format!("{other}? --google-setup-done [CLIENT_FILE] [--account ADDRESS] [--screen NAME]")),
        }
    }
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let client = match (&file, &account) {
        (Some(f), _) => {
            let path = f.strip_prefix("~/").map_or_else(|| std::path::PathBuf::from(f), |rest| home.join(rest));
            olo_google::Client::from_json(&std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?)?
        }
        (None, Some(a)) => accounts::secret(a).map(|s| s.client).or_else(legacy_client).ok_or_else(|| format!("no app is known for {a} here: give its client's file (Download JSON)"))?,
        (None, None) => return Err("give the client's file (Download JSON), or --account ADDRESS for one whose app Olo knows".into()),
    };
    client.check()?;
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(20 * 60));
            cancel.store(true, Ordering::Relaxed);
        });
    }
    let signed = accounts::sign_in(&client, account.as_deref(), &cancel, |url| match &screen {
        Some(s) => {
            println!("Google's consent page is open on screen “{s}”: choose the account (sign in if asked), allow everything it asks, then Continue. Olo waits for it.\n\n  {url}\n");
            if !setup::open_on_screen(s, url) {
                println!("(It didn't open there: open the address above on the screen.)");
            }
        }
        None => {
            println!("Sign in to Google in the browser (Olo opened it), or open this:\n\n  {url}\n");
            accounts::open_consent(url);
        }
    })?;
    if let Some(a) = &account
        && !signed.email.eq_ignore_ascii_case(a)
    {
        return Err(format!("that signed in as {}, not {a}: run it again and choose {a}", signed.email));
    }
    let said = connect(&client, &signed)?;
    println!("{said}");
    let address = signed.email.to_lowercase();
    let listed = accounts::accounts();
    let Some(now) = listed.iter().find(|a| a.address == address) else { return Err("it isn't listed: the list couldn't be read back".into()) };
    // Each service tried.
    let mail = olo_mail::Account { provider: olo_mail::Provider::Gmail, address: address.clone() };
    let mail_said = if !now.allowed(Service::Mail) {
        "not allowed (sign in again, and allow it)".to_owned()
    } else {
        match accounts::token(&address, true, "Olo").map_err(|e| e.to_string()).and_then(|t| olo_mail::check(&mail, &olo_mail::Auth::Token(t))) {
            Ok(()) => format!("its inbox opened{}", if now.ticked(Service::Mail) { "" } else { " (not ticked)" }),
            Err(e) => e,
        }
    };
    println!("Mail: {mail_said}.");
    let calendar_said = if !now.allowed(Service::Calendar) {
        "not allowed (sign in again, and allow it)".to_owned()
    } else {
        let cal = olo_calendar::account::Account { provider: olo_calendar::account::Provider::Google, address: address.clone(), server: String::new() };
        let secret = olo_calendar::account::Secret::Google { client: client.clone(), refresh_token: signed.refresh_token.clone() };
        match olo_calendar::account::check(&cal, &secret) {
            Ok(found) => format!("{} calendar{} found{}", found.len(), if found.len() == 1 { "" } else { "s" }, if now.ticked(Service::Calendar) { "" } else { " (not ticked)" }),
            Err(olo_calendar::dav::Error::SignIn) => "Google wouldn't give its calendars: turn the CalDAV API on in the app's project, then run this again".to_owned(),
            Err(e) => e.to_string(),
        }
    };
    println!("Calendar: {calendar_said}.");
    let drive_said = match olo_protocol::diskbackup::Settings::load().target {
        olo_protocol::diskbackup::Target::GoogleDrive { account: backs_up, folder } if backs_up.eq_ignore_ascii_case(&address) => match accounts::sees_drive_file(&address, &folder) {
            Ok(true) => "its backups in Drive are seen by this app: DiskBackup goes on as it was".to_owned(),
            Ok(false) => {
                "this app doesn't see the backups DiskBackup wrote to Drive: they were made by another project's app. Use that project's client (its app brought up to date), not a new one".to_owned()
            }
            Err(e) => e,
        },
        _ if now.allowed(Service::DiskBackup) => "allowed (tick it in Preferences ▸ Integrations ▸ Google to back up to this Drive)".to_owned(),
        _ => "not allowed (sign in again, and allow it)".to_owned(),
    };
    println!("DiskBackup: {drive_said}.");
    println!("Connected {address}: Preferences ▸ Integrations ▸ Google lists it.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lint::click, panel::Panel};
    use olo_kit::{WindowOptions, commands::UiNode, lint, open_window, words::tr};

    #[test]
    fn google_setup_waits_for_the_agent_choice_and_follows_the_password_manager() {
        let _lint = lint::Lint::new();
        crate::set_for_tests(crate::lint::fresh_prefs());
        let panel = Panel::Integrations;
        let (w, h) = PanelView::design(panel);
        let window = open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::new(panel, Default::default(), cx));
        let button = |nodes: &[UiNode], label: &'static str| nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(tr(label))).map(|n| n.enabled);
        // A click queues input. Each setup page can also change the window's size.
        let press = |label| {
            click(&window, "Button", label);
            lint::settle(&window);
            lint::nodes(&window)
        };
        lint::settle(&window);
        let choose = press("Add Account…");
        assert_eq!(button(&choose, "Set Up with an Agent…"), Some(true), "{choose:?}");
        assert_eq!(button(&choose, "Start the Agent"), None);
        assert_eq!(button(&press("Set Up by Hand…"), "Sign In with Google"), Some(false));
        press("Cancel");
        press("Add Account…");
        let no_logins = press("Set Up with an Agent…");
        assert_eq!(button(&no_logins, "Start the Agent"), Some(false));

        crate::prefs().edit(|s| s.security.passwords.manager = PasswordManager::OnePassword);
        window.messenger().send(crate::PanelMsg::Redraw);
        lint::settle(&window);
        assert_eq!(button(&lint::nodes(&window), "Set Up with an Agent…"), Some(false));
        press("Cancel");
        for action in ["Add Account…", "Bring It Into Olo…"] {
            if action == "Bring It Into Olo…" {
                click(&window, "Row", "ada.lovelace@analytical-engines.example.net");
                lint::settle(&window);
            }
            let choose = press(action);
            assert_eq!(button(&choose, "Set Up with an Agent…"), Some(false));
            assert_eq!(button(&choose, "Start the Agent"), None);
            let manual = press("Set Up by Hand…");
            // DiskBackup already has its client. Only a new account needs the fields.
            assert_eq!(button(&manual, "Sign In with Google"), Some(action == "Bring It Into Olo…"));
            press("Cancel");
        }
        window.close();
    }
}
