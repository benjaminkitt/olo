//! The link to a running Olo Rex Client: what its pane shows of the
//! hosts as they stand now (their connections, the ports, remote access,
//! diagnostics), and what its buttons ask of the app.
//!
//! The app holds the connections and says how they stand over its
//! manage socket (`olo-rex-manage`); here is what it last said, kept for
//! the pane's pages to draw from. A page says which of the app's pages
//! it draws ([`showing`], at each drawing: asked of the app only when
//! that changes), and the app says each as it stands, and again when it
//! stands otherwise: the pane is drawn again then, and at no other time.
//! Nothing is read or waited for on the window's thread.
//!
//! No Olo Rex Client running: [`there`] is false, the pages say so with
//! a button that opens it, and the runtime folder is watched for its
//! socket (no polling), so the pane fills in the moment the app is up.
//!
//! Two of the app's pages are of one host at a time, and are its own
//! records as they are: a far host's own page ([`host`]) and a host's Rex
//! server ([`server`]), drawn by the crate both programs build with
//! (`olo-rex-panels`). Which host each is of is asked here ([`show_host`],
//! [`show_server`]); the host's page is asked for again of an app that
//! comes back (its Rex server never: `gone`). An app
//! from before those pages (its `hello` says protocol 1) is asked for the
//! others alone; one of another build than this pane, whose records
//! don't read, is said to be so ([`Of::Other`]).
//!
//! Five more are the app's other windows of a host, which are windows of
//! this pane's now (`rex_account`, `rex_carry`, `rex_repos`,
//! `rex_add_host`, `rex_move`): a host's account, its agent settings
//! against this computer's, the person's repositories, a host being added
//! and set up, an account moved to another host. Each is asked of the app
//! for as long as its window is open ([`window_open`]), whatever section
//! the pane is on; an app from before them (protocol 2) is asked for none.

use std::{collections::HashMap, sync::OnceLock};

use olo_rex_manage::{Access, Ask, Client, Diagnostics, Do, Hosts, Page, Ports, Profile, Tell, open};
use olo_rex_panels::{
    account_panel::AccountDo,
    carry::{CarryAction, CarryAsk},
    host_panel::HostDo,
    move_panel::MoveDo,
    moving::Move,
    records::{BackupRestoreDo, HostBackupRestorePage, HostOp, HostPage, HostThing, Managed, PageAction, RestoreTarget, Shown},
    repos_panel::ReposAsk,
    server_panel::ServerAsk,
    setup::Setup,
    setup_panel::SetupAsk,
};
use olo_sync::Mutex;

/// One of the app's pages of a host, as it was last said.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum Of<T> {
    /// Not said yet, or of no host.
    #[default]
    Nothing,
    Said(Box<T>),
    /// Said, in words this pane doesn't read: the app is of another
    /// build (one of the two was upgraded and the other still runs).
    Other,
}

impl<T: serde::de::DeserializeOwned> Of<T> {
    fn read(said: serde_json::Value) -> Of<T> {
        if said.is_null() {
            return Of::Nothing;
        }
        serde_json::from_value(said).map_or(Of::Other, |page| Of::Said(Box::new(page)))
    }
}

/// How something asked from a page went, as far as the app has said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Said {
    /// It couldn't be done: in a few words, and what went wrong.
    Problem(String, Option<String>),
    /// A word of how it went.
    Word(String),
}

#[derive(Default)]
struct Live {
    client: Option<Client>,
    /// Which connection this is: a word from one before it is nobody's.
    epoch: u64,
    /// The app's pages the pane draws now, as last told to the app.
    shows: Vec<Page>,
    hosts: Option<Hosts>,
    ports: Option<Ports>,
    access: Option<Access>,
    diagnostics: Option<Diagnostics>,
    /// The app's protocol, as its `hello` said (0: not said yet).
    protocol: u32,
    host: Of<HostPage>,
    server: Of<Managed>,
    /// The host the app was last asked to show the page of, and the one
    /// whose Rex server (and whether straight to its update).
    host_asked: Option<String>,
    /// Rex retired the displayed instance while its saved ID stayed selected.
    host_replaced: bool,
    /// The tab of that host's page asked for by name, until an app that
    /// has the page has been asked for it.
    host_tab: Option<String>,
    /// The window that selected the server, the host and whether to update.
    server_asked: Option<(olo_kit::WindowId, String, bool)>,
    /// The app's other windows of a host that are open here, by the page
    /// each draws ([`window_open`]): asked of the app while they are. (A
    /// page as many times as windows draw from it: the repositories'
    /// window reads a host's account too.)
    windows: Vec<Page>,
    account: Of<olo_rex_panels::account::Page>,
    carry: Of<olo_rex_panels::carry::Shown>,
    repos: Of<olo_rex_panels::repos_panel::Page>,
    /// Add and Edit share one form. A Clone or an earlier Save cannot
    /// dismiss it while it waits for this reply.
    saving_repo: Option<(u64, olo_kit::Messenger<crate::rex_windows::RepoFormMsg>)>,
    setup: Of<Setup>,
    moving: Of<Move>,
    backup_restore: Of<HostBackupRestorePage>,
    /// The host whose account the app was last asked for, and whose
    /// agent settings: asked for again of an app that comes back.
    account_asked: Option<String>,
    account_request: Option<u64>,
    /// Instance IDs increase within one connection, even if the page
    /// briefly disappears during replacement. Older Rex clients send zero.
    account_instance: u64,
    /// Clone belongs to this account. Edits to the list are shared.
    clone_request: Option<u64>,
    carry_asked: Option<String>,
    carry_instance: u64,
    // While Apply runs, the displayed host can differ from the one requested.
    carry_request: Option<(u64, String)>,
    carry_refused: Option<CarryRefusal>,
    backup_restore_asked: Option<String>,
    restore_instance: u64,
    // Acknowledgment can arrive before the host clears the question.
    restore_answered: Option<RestoreTarget>,
    /// The host a move was asked to begin from before any app had said
    /// hello: asked once it has (and never again: a move is begun once).
    move_asked: Option<String>,
    /// Made-up pages of hosts, by their keys, and a made-up server
    /// ([`made_up`]).
    demo_hosts: HashMap<String, HostPage>,
    demo_server: Option<Managed>,
    demo_backup_restore: Option<HostBackupRestorePage>,
    /// Made-up pages of the other windows, each by the state it is in
    /// ([`made_up_windows`]).
    demo_windows: MadeUp,
    next: u64,
    /// The page each thing asked was asked from, and the last word of
    /// what was asked from each page.
    asks: HashMap<u64, Page>,
    said: HashMap<Page, Said>,
    /// The pages of windows whose last ask the app has taken up
    /// ([`taken`]).
    taken: Vec<Page>,
    /// The runtime folder watched for the app's socket, while no app
    /// answers and a page wants one.
    watch: Option<olo_kit::watch::Watch>,
    /// Made-up pages are shown ([`made_up`]): no app is looked for or
    /// asked; and whether one is to seem there.
    demo: Option<bool>,
}

static LIVE: OnceLock<Mutex<Live>> = OnceLock::new();
/// The names of the client that opened this window, and whether
/// [`open_the_app`] can open one that the window can ask.
static PROFILE: OnceLock<(Profile, bool)> = OnceLock::new();

pub(crate) fn set_profile(profile: Profile) {
    let opens = profile == Profile::Desktop || open::opened_by(profile, &olo_rex_manage::socket_path()).is_some();
    PROFILE.set((profile, opens)).expect("Preferences selects its Rex profile once at startup");
}

fn profile() -> Profile {
    PROFILE.get().map_or_else(Profile::default, |(profile, _)| *profile)
}

/// Where the client answers that this window asks. The person can quit one
/// client and open the other, so this is found again for each connection.
fn socket() -> std::path::PathBuf {
    open::endpoint(profile(), &olo_rex_manage::socket_path())
}

pub(crate) fn otalk() -> bool {
    profile().is_otalk()
}

/// Whether a page can offer to open the client. Only the person can open
/// an OTalk one in another profile, or a personal app.
pub(crate) fn opens() -> bool {
    PROFILE.get().is_none_or(|(_, opens)| *opens)
}

pub(crate) const REOPEN: &str = "Reopen Olo Rex Client (otalk) with the same profile to reconnect this window.";

pub(super) fn disconnected() -> String {
    olo_kit::words::tr(if opens() { "Olo Rex Client isn’t running" } else { REOPEN }).to_owned()
}

fn live() -> olo_sync::MutexGuard<'static, Live> {
    LIVE.get_or_init(|| {
        let mut live = Live::default();
        // Pictures and the lint: what an app would say, made up, and no
        // app looked for (`OLO_PREFS_DEMO_REX`: `away`, none running;
        // `signin`, `paired`, remote access at those steps; `problem`,
        // something asked that couldn't be done; anything else, as it
        // stands on an ordinary day). A test never speaks to the person's
        // own Olo Rex Client.
        let named = std::env::var("OLO_PREFS_DEMO_REX").ok().or_else(|| cfg!(test).then(String::new));
        if let Some(named) = named {
            made_up(&mut live, &named);
        }
        Mutex::new(live)
    })
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

fn redraw() {
    olo_kit::proxy().send(crate::Msg::Redraw);
    crate::rex_server::redraw();
    crate::rex_windows::redraw();
}

/// The app's pages that an app of `protocol` knows, of `pages`.
fn known(pages: &[Page], protocol: u32) -> Vec<Page> {
    pages.iter().copied().filter(|page| protocol >= page.since()).collect()
}

/// The pages asked of the app: what the pane's own page shows, and a
/// host's Rex server for as long as its window is open (it is a window
/// of its own beside the pane: left out, the app did root's work and
/// said nothing of it, and the window stood at "Asking Olo Rex Client…";
/// the made-up pages don't ask anybody, so only the pane and the app
/// together showed it: `tools/dev/rex-pane-check`).
fn asked_pages(live: &Live) -> Vec<Page> {
    let mut pages = known(&live.shows, live.protocol);
    if live.protocol >= 2 && live.server_asked.is_some() && !pages.contains(&Page::Server) {
        pages.push(Page::Server);
    }
    // (And each of the other windows of a host that is open.)
    for page in known(&live.windows, live.protocol) {
        if !pages.contains(&page) {
            pages.push(page);
        }
    }
    pages
}

/// Ask Rex to show a page. A refusal can arrive without a new page.
fn say_do(live: &mut Live, what: Do) {
    live.next += 1;
    let id = live.next;
    if let Do::ShowCarry { host: Some(key) } = &what {
        live.carry_request = Some((id, key.clone()));
        live.carry_refused = None;
    }
    if otalk() && matches!(what, Do::ShowAccount { .. }) {
        live.account_request = Some(id);
        live.said.remove(&Page::Account);
    }
    if let Some(client) = &live.client {
        let _ = client.say(&Ask::Do { id, what });
    }
}

fn heard(epoch: u64, tell: Tell) {
    {
        let mut live = live();
        if live.epoch != epoch {
            return;
        }
        if let Some((wanted, _)) = &live.saving_repo {
            let answer = match &tell {
                Tell::Done { id } if id == wanted => Some(None),
                Tell::Failed { id, title, why } if id == wanted => Some(Some(why.as_ref().unwrap_or(title).clone())),
                _ => None,
            };
            if let Some(problem) = answer
                && let Some((id, form)) = live.saving_repo.take()
            {
                form.send(crate::rex_windows::RepoFormMsg::Answered(id, problem));
                return;
            }
        }
        match tell {
            Tell::Hello { protocol, .. } => {
                // (An app that has a host's own pages: asked for them now,
                // and for the host each was of. One from before them is
                // asked for neither, and the pane says which it is.)
                live.protocol = protocol;
                if protocol >= 2 {
                    let shows = asked_pages(&live);
                    if let Some(client) = &live.client {
                        let _ = client.say(&Ask::Show(shows));
                    }
                    if let Some(host) = live.host_asked.clone() {
                        let tab = live.host_tab.take();
                        say_do(&mut live, Do::ShowHost { host: Some(host), tab });
                    }
                    if let Some((_, host, update)) = live.server_asked.clone() {
                        say_do(&mut live, Do::ShowServer { host: Some(host), update });
                    }
                }
                // (The windows of a host's account and of its agent
                // settings that are open: of that host again. Neither
                // signs anybody in: the host is asked how it stands.)
                if protocol >= 3 {
                    if let Some(host) = live.account_asked.clone().filter(|_| live.windows.contains(&Page::Account)) {
                        say_do(&mut live, Do::ShowAccount { host: Some(host) });
                    }
                    if let Some(host) = live.carry_asked.clone().filter(|_| live.windows.contains(&Page::Carry)) {
                        say_do(&mut live, Do::ShowCarry { host: Some(host) });
                    }
                    if let Some(host) = live.move_asked.take().filter(|_| live.windows.contains(&Page::Move)) {
                        say_do(&mut live, Do::ShowMove { host: Some(host) });
                    }
                }
                if protocol >= 4
                    && let Some(host) = live.backup_restore_asked.clone().filter(|_| live.windows.contains(&Page::BackupRestore))
                {
                    send_ask(&mut live, Page::BackupRestore, Do::ShowBackupRestore { host: Some(host) });
                }
            }
            Tell::Host(said) => {
                // Ask again only if a previously visible page disappeared.
                // Repeated null replies must not start a request loop.
                if matches!(&live.host, Of::Said(page) if Some(&page.shown.key) == live.host_asked.as_ref()) {
                    live.host_replaced = said.is_null();
                }
                let next = Of::<HostPage>::read(said);
                let same = matches!((&live.host, &next), (Of::Said(old), Of::Said(new)) if old.shown.key == new.shown.key && old.shown.host_instance_id == new.shown.host_instance_id);
                if !same {
                    forget_host_actions(&mut live);
                }
                live.host = next;
            }
            Tell::Server(said) => live.server = Of::read(said),
            // Several hosts can reply on the same connection. An old
            // reply must leave the requested page and its actions alone.
            Tell::Account(said) => {
                let page = Of::<olo_rex_panels::account::Page>::read(said);
                if let Of::Said(p) = &page {
                    if live.account_asked.as_ref() != Some(&p.shown.key) || p.shown.host_instance_id < live.account_instance {
                        return;
                    }
                    if p.shown.host_instance_id != live.account_instance {
                        forget_account_actions(&mut live);
                        live.account_instance = p.shown.host_instance_id;
                    }
                } else if matches!(live.account, Of::Said(_)) {
                    forget_account_actions(&mut live);
                }
                live.account = page;
            }
            Tell::Carry(said) => {
                let page = Of::<olo_rex_panels::carry::Shown>::read(said);
                if let Of::Said(p) = &page {
                    // The new page can arrive before the acknowledgment.
                    if live.carry_asked.as_ref() != Some(&p.key) && live.carry_request.as_ref().is_some_and(|(_, key)| key == &p.key) {
                        select_carry(&mut live, Some(&p.key));
                    }
                    if live.carry_asked.as_ref() != Some(&p.key) || p.host_instance_id < live.carry_instance {
                        return;
                    }
                    if p.host_instance_id != live.carry_instance {
                        forget_page_actions(&mut live, Page::Carry);
                        live.carry_instance = p.host_instance_id;
                    }
                    // A refusal can precede the first progress report.
                    if p.applying
                        && let Some(r) = &mut live.carry_refused
                        && r.why.is_some()
                        && r.key != p.key
                    {
                        r.blocked = true;
                    }
                } else if matches!(live.carry, Of::Said(_)) {
                    forget_page_actions(&mut live, Page::Carry);
                }
                live.carry = page;
            }
            Tell::Repos(said) => live.repos = Of::read(said),
            Tell::Setup(said) => live.setup = Of::read(said),
            Tell::Move(said) => live.moving = Of::read(said),
            Tell::BackupRestore(said) => {
                let page = Of::<HostBackupRestorePage>::read(said);
                if let Of::Said(p) = &page {
                    if live.backup_restore_asked.as_ref() != Some(&p.host_key) || p.host_instance_id < live.restore_instance {
                        return;
                    }
                    if p.host_instance_id != live.restore_instance || matches!(&live.backup_restore, Of::Said(old) if old.target() != p.target()) {
                        forget_page_actions(&mut live, Page::BackupRestore);
                        live.restore_instance = p.host_instance_id;
                        live.restore_answered = None;
                    }
                } else if matches!(page, Of::Nothing) && matches!(live.backup_restore, Of::Said(_)) {
                    // Rex retired this page on a live connection. A disconnect
                    // goes through gone instead and keeps the requested key.
                    select_restore(&mut live, None);
                }
                live.backup_restore = page;
            }
            Tell::Hosts(hosts) => live.hosts = Some(hosts),
            Tell::Ports(ports) => live.ports = Some(ports),
            Tell::Access(access) => live.access = Some(access),
            Tell::Diagnostics(diagnostics) => live.diagnostics = Some(diagnostics),
            // (Taken up: what it did shows on the page. A window that
            // waits on it is told: Add Host closes once its host is
            // taken.)
            Tell::Done { id } if live.carry_request.as_ref().is_some_and(|(request, _)| *request == id) => {
                if let Some((_, key)) = live.carry_request.take() {
                    select_carry(&mut live, Some(&key));
                }
            }
            Tell::Failed { id, title, why } if live.carry_request.as_ref().is_some_and(|(request, _)| *request == id) => {
                if let Some((_, key)) = live.carry_request.take() {
                    // Rex still owns the comparison we were looking at.
                    // A refused switch must not throw away its choices.
                    let blocked = why.is_some() && matches!(&live.carry, Of::Said(p) if p.key != key && p.applying);
                    live.carry_refused = Some(CarryRefusal { id, key, title, why, blocked });
                }
            }
            Tell::Done { id } if live.account_request == Some(id) => live.account_request = None,
            Tell::Failed { id, title, why } if live.account_request == Some(id) => {
                live.account_request = None;
                live.account = Of::Nothing;
                live.said.insert(Page::Account, Said::Problem(title, why));
            }
            Tell::Done { id } => {
                let Some(page) = live.asks.get(&id).copied().filter(|page| live.windows.contains(page)) else { return };
                if !live.taken.contains(&page) {
                    live.taken.push(page);
                }
            }
            Tell::Failed { id, title, why } => {
                let Some(page) = live.asks.get(&id).copied() else { return };
                live.said.insert(page, Said::Problem(title, why));
            }
            Tell::Said { id, text } => {
                let Some(page) = live.asks.get(&id).copied() else { return };
                live.said.insert(page, Said::Word(text));
            }
        }
    }
    redraw();
}

fn gone(epoch: u64) {
    {
        let mut live = live();
        if live.epoch != epoch {
            return;
        }
        // (The host whose page shows is asked for again of an app that
        // comes back. The host whose Rex server was looked after is not:
        // that would sign in to it as root with nobody having asked, as
        // the app's own window of it was never brought back after a
        // reload. Its window here closes instead.)
        // (The other windows that are open stay, and say the app isn't
        // running; a host's account and its agent settings are asked for
        // again of one that comes back. A move is the app's to show again:
        // its window closes with the server's.)
        if let Some((id, form)) = live.saving_repo.take() {
            form.send(crate::rex_windows::RepoFormMsg::Answered(id, Some(disconnected())));
        }
        *live = Live {
            epoch: live.epoch,
            shows: std::mem::take(&mut live.shows),
            next: live.next,
            host_asked: live.host_asked.take(),
            host_tab: live.host_tab.take(),
            windows: std::mem::take(&mut live.windows),
            account_asked: live.account_asked.take(),
            carry_asked: live.carry_asked.take(),
            backup_restore_asked: live.backup_restore_asked.take(),
            demo_windows: std::mem::take(&mut live.demo_windows),
            ..Live::default()
        };
        if !live.shows.is_empty() || !live.windows.is_empty() {
            wait_for_the_app(&mut live);
        }
    }
    crate::rex_server::app_gone();
    crate::rex_windows::app_gone();
    redraw();
}

/// The runtime folder watched for the app's socket to appear.
fn wait_for_the_app(live: &mut Live) {
    if live.watch.is_some() {
        return;
    }
    let Some(folder) = socket().parent().map(std::path::Path::to_path_buf) else { return };
    live.watch = olo_kit::watch::watch(vec![folder], move |changed| {
        // (That folder is everybody's: only the socket's own coming is news.)
        if changed.is_empty() || changed.contains(&socket()) {
            let mut live = self::live();
            if live.client.is_none() && (!live.shows.is_empty() || !live.windows.is_empty()) && connect(&mut live) {
                drop(live);
                redraw();
            }
        }
    });
    // The client may have finished starting between the first connect
    // and registration of the watch. Cover that gap without polling.
    if live.client.is_none() && live.watch.is_some() {
        connect(live);
    }
}

/// Connects, and says which pages are shown. False where no app answers.
fn connect(live: &mut Live) -> bool {
    live.epoch += 1;
    let epoch = live.epoch;
    let Some(client) = Client::connect_at(&socket(), move |tell| heard(epoch, tell), move || gone(epoch)) else { return false };
    // (The pages every app has; a host's own once its hello has said it
    // has them.)
    live.protocol = 0;
    if !client.say(&Ask::Show(known(&live.shows, 0))) {
        return false;
    }
    live.client = Some(client);
    live.watch = None;
    true
}

/// The app's pages the pane draws now (none: the pane shows a page of
/// settings only, or has closed). Asked of the app when it isn't what was
/// last asked; the first time, the app is looked for.
pub fn showing(pages: &[Page]) {
    let mut live = live();
    if live.shows == pages || live.demo.is_some() {
        return;
    }
    live.shows = pages.to_vec();
    match &live.client {
        // (Where the app has gone, its reading thread says so, and the
        // app is waited for.)
        Some(client) => {
            let _ = client.say(&Ask::Show(asked_pages(&live)));
        }
        None if pages.is_empty() && live.windows.is_empty() => live.watch = None,
        None => {
            if !connect(&mut live) {
                wait_for_the_app(&mut live);
            }
        }
    }
}

/// Whether an Olo Rex Client answers.
pub fn there() -> bool {
    let live = live();
    live.demo.unwrap_or(live.client.is_some())
}

pub fn hosts() -> Option<Hosts> {
    live().hosts.clone()
}

pub fn ports() -> Option<Ports> {
    live().ports.clone()
}

pub fn access() -> Option<Access> {
    live().access.clone()
}

pub fn diagnostics() -> Option<Diagnostics> {
    live().diagnostics.clone()
}

/// The sidebar and the host page change together when Rex sends the host.
pub fn has_page(key: &str) -> bool {
    matches!(&live().host, Of::Said(page) if page.shown.key == key)
}

/// The page of the far host `key`, as the app last said it: nothing
/// until it has, and while its page is of another host.
pub fn host(key: &str) -> Of<HostPage> {
    displayed_host(key).1
}

/// Read the refusal with the exact page and connection that own it.
pub(super) fn displayed_host(key: &str) -> (u64, Of<HostPage>, Option<Said>) {
    let live = live();
    let page = match &live.host {
        Of::Said(page) if page.shown.key != key => Of::Nothing,
        said => said.clone(),
    };
    let feedback = if matches!(&page, Of::Said(_)) && live.host_asked.as_deref() == Some(key) { live.said.get(&Page::Host).cloned() } else { None };
    (live.epoch, page, feedback)
}

fn forget_host_actions(live: &mut Live) {
    live.said.remove(&Page::Host);
    live.asks.retain(|_, page| *page != Page::Host);
}

/// Ask Rex for the selected host and, optionally, a specific tab.
/// Return true when a replacement host needs fresh controls under the same ID.
pub fn show_host(key: Option<&str>, tab: Option<&str>) -> bool {
    let mut live = live();
    let other = live.host_asked.as_deref() != key;
    // Clearing the address can leave the host absent for several frames.
    // Wait for the row to return and leave the old Tweaks page closed.
    let replaced = !other && live.host_replaced && live.hosts.as_ref().is_some_and(|hosts| hosts.rows.iter().any(|h| h.far && Some(h.key.as_str()) == key));
    if !other && !replaced && tab.is_none() {
        return false;
    }
    if other || replaced {
        forget_host_actions(&mut live);
    }
    let tab = if replaced { None } else { tab };
    live.host_replaced = false;
    live.host_asked = key.map(str::to_owned);
    if live.demo.is_some() {
        if other {
            live.host = key.and_then(|key| live.demo_hosts.get(key).cloned()).map_or(Of::Nothing, |page| Of::Said(Box::new(page)));
        }
        if let (Some(tab), Of::Said(page)) = (tab.and_then(olo_rex_panels::records::tab_named), &mut live.host) {
            page.shown.tab = tab;
        }
        return false;
    }
    if other {
        // (What was said of the one before isn't this one's.)
        live.host = Of::Nothing;
        live.host_tab = None;
    }
    if live.protocol >= 2 {
        say_do(&mut live, Do::ShowHost { host: key.map(str::to_owned), tab: tab.map(str::to_owned) });
    } else if let Some(tab) = tab {
        // (No app has answered yet: asked for with the host, once one
        // that has the page says hello.)
        live.host_tab = Some(tab.to_owned());
    }
    replaced
}

/// Older Rex used the same entry for a failed default location and
/// a failed tools update. Keep the explanation, but let the installed
/// version decide whether to offer Update. A location with an explicit
/// result still has its own retry.
pub(super) fn separate_screen_failure(bound: bool, shown: &mut Shown) -> Option<String> {
    if bound {
        return None;
    }
    let mut failure = None;
    shown.failed.retain(|(thing, op, why)| {
        if *thing == HostThing::Screens && *op == HostOp::Update {
            failure = Some(why.clone());
            false
        } else {
            true
        }
    });
    failure.filter(|why| shown.screens_default_failed.as_ref().is_none_or(|(_, said)| said != why))
}

/// Only the connection and page that supplied a control may use it.
/// An older Rex accepts only the original HostDo wire format.
pub(super) fn host_control(key: &str, instance: u64, epoch: u64, operation: u64, what: &HostDo) {
    let mut live = live();
    let Of::Said(page) = &live.host else { return };
    if live.demo.is_some() || live.epoch != epoch || page.shown.key != key || page.shown.host_instance_id != instance || live.host_asked.as_deref() != Some(key) {
        return;
    }
    // A new report may have replaced the Update button before its
    // click reached the window. Apply the same check as the panel.
    if matches!(what, HostDo::Change(HostThing::Screens, HostOp::Update)) {
        let mut shown = page.shown.clone();
        let _ = separate_screen_failure(page.bound_controls, &mut shown);
        match olo_rex_panels::host_panel::thing_stands(&page.stands, &shown, HostThing::Screens).can {
            Some((HostOp::Update, true)) => {}
            Some((HostOp::Update, false)) if page.stands.screens.as_ref().is_some_and(|s| s.running.is_empty()) => {}
            _ => return,
        }
    }
    let cancel = matches!(what, HostDo::ScreensCancel);
    if cancel && page.shown.screen_operation != operation {
        return;
    }
    let action = if page.bound_controls {
        let screen_operation = if cancel { operation } else { 0 };
        serde_json::to_value(olo_rex_panels::host_panel::HostRequest { host_key: key.to_owned(), host_instance_id: instance, screen_operation, action: what.clone() })
    } else {
        serde_json::to_value(what)
    };
    if let Ok(action) = action {
        send_ask(&mut live, Page::Host, Do::Host(action));
    }
}

/// What a button of the host's page asks, asked of the app.
pub fn host_do(what: &HostDo) {
    {
        let mut live = live();
        if live.demo.is_some() {
            if let Of::Said(page) = &mut live.host {
                match what {
                    HostDo::Tab(tab) => page.shown.tab = *tab,
                    HostDo::Backup(act) => {
                        if let Some(bp) = page.backup_page.as_mut()
                            && let Some(view) = bp.view.as_mut()
                        {
                            olo_diskbackup_ui::apply_settings_act(&mut view.settings, act);
                        }
                    }
                    _ => {}
                }
            }
            return;
        }
    }
    if let Ok(what) = serde_json::to_value(what) {
        ask(Page::Host, Do::Host(what));
    }
}

/// The Rex server looked after, as the app last said it.
pub fn server() -> Of<Managed> {
    live().server.clone()
}

pub(super) fn server_offers_passwords(owner: olo_kit::WindowId, target: &olo_rex_client::SshTarget) -> bool {
    let live = live();
    matches!(&live.server_asked, Some((window, _, _)) if *window == owner) && matches!(&live.server, Of::Said(managed) if managed.passwords_target() == Some(target))
}

/// The host whose Rex server is looked after from now, in its window
/// (`update`: straight to its update's question); none: the window has
/// closed. The app is asked to say the server's page for as long, and to
/// sign root in to that host; when the page is shown no more (by this
/// pane or anybody), the app lets go of the host and of root's
/// connection to it.
pub fn show_server(window: olo_kit::WindowId, key: Option<&str>, update: bool) {
    let mut live = live();
    // A previous window can finish closing after this one selected the same host.
    if key.is_none() && !matches!(live.server_asked, Some((owner, _, _)) if owner == window) {
        return;
    }
    live.server_asked = key.map(|key| (window, key.to_owned(), update));
    if live.demo.is_some() {
        live.server = live.demo_server.clone().filter(|_| key.is_some()).map_or(Of::Nothing, |managed| Of::Said(Box::new(managed)));
        return;
    }
    live.server = Of::Nothing;
    if live.protocol >= 2 {
        let shows = asked_pages(&live);
        if let Some(client) = &live.client {
            let _ = client.say(&Ask::Show(shows));
        }
        if let Some(key) = key {
            say_do(&mut live, Do::ShowServer { host: Some(key.to_owned()), update });
        }
    }
}

/// What the server's page asks, asked of the app.
pub fn server_ask(what: &ServerAsk) {
    {
        let mut live = live();
        if live.demo.is_some() {
            // (The made-up server: which of its pages shows is the one
            // thing of it a click changes.)
            if let (ServerAsk::Page(at), Of::Said(managed)) = (what, &mut live.server)
                && let Some(page) = olo_rex_panels::records::Page::ALL.get(*at)
            {
                managed.page = *page;
            }
            return;
        }
    }
    if let Ok(what) = serde_json::to_value(what) {
        ask(Page::Server, Do::Server(what));
    }
}

// ---- The app's other windows of a host

/// A window that draws `page` opened here: the app is asked for the page
/// from now, whatever the pane itself shows (the app is looked for where
/// none answers yet).
pub fn window_open(page: Page) {
    let mut live = live();
    let first = !live.windows.contains(&page);
    live.windows.push(page);
    if live.demo.is_some() {
        // (Made-up pages: the ones that are of no host in particular
        // are there as their window opens, at the state it is set to.)
        let made = &live.demo_windows;
        match page {
            Page::Repos => live.repos = Of::Said(Box::new(made.pages.repos.clone())),
            Page::Setup => live.setup = made.pages.setup.get(&made.setup).cloned().map_or(Of::Nothing, |page| Of::Said(Box::new(page))),
            Page::Move => live.moving = made.pages.moving.get(&made.moving).cloned().map_or(Of::Nothing, |page| Of::Said(Box::new(page))),
            _ => {}
        }
        return;
    }
    if !first {
        return;
    }
    match &live.client {
        Some(client) => {
            let _ = client.say(&Ask::Show(asked_pages(&live)));
        }
        None => {
            if !connect(&mut live) {
                wait_for_the_app(&mut live);
            }
        }
    }
}

/// [`window_open`], unless the window is open already (`open`): a
/// window asked for again is still one window.
pub fn window_open_once(page: Page, open: impl FnOnce() -> bool) {
    if !open() {
        window_open(page);
    }
}

/// Whether the app has taken up what was last asked from `page`'s
/// window (and said nothing against it).
pub fn taken(page: Page) -> bool {
    live().taken.contains(&page)
}

/// That window closed: the page is asked for no more, and the app lets
/// go of what it was of when nobody shows it.
pub fn window_closed(page: Page) {
    let mut live = live();
    if let Some(at) = live.windows.iter().position(|open| *open == page) {
        live.windows.remove(at);
    }
    if live.windows.contains(&page) {
        return;
    }
    match page {
        Page::Account => select_account(&mut live, None),
        Page::Carry => select_carry(&mut live, None),
        Page::Setup => live.setup = Of::Nothing,
        Page::Move => (live.moving, live.move_asked) = (Of::Nothing, None),
        Page::BackupRestore => select_restore(&mut live, None),
        _ => {}
    }
    live.said.remove(&page);
    live.taken.retain(|taken| *taken != page);
    if live.demo.is_none() {
        if let Some(client) = &live.client {
            let _ = client.say(&Ask::Show(asked_pages(&live)));
        } else if live.shows.is_empty() && live.windows.is_empty() {
            live.watch = None;
        }
    }
}

/// Whether the app that answers is one from before `page` was said (it
/// runs on from before an upgrade): it has nothing of it for the window.
pub fn from_before(page: Page) -> bool {
    let live = live();
    live.demo.is_none() && live.client.is_some() && live.protocol != 0 && live.protocol < page.since()
}

/// The private handoff records the target of the open account window.
/// It never carries an account report, a setup choice or an action.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SavedAccount {
    otalk_profile: u64,
    host: String,
}

impl SavedAccount {
    pub(crate) fn host_for(self, profile: olo_rex_manage::Profile) -> Option<String> {
        (profile == olo_rex_manage::Profile::Otalk(self.otalk_profile)
            && (1..=256).contains(&self.host.len())
            && !matches!(self.host.as_str(), "." | ".." | "local")
            && !self.host.chars().any(char::is_control))
        .then_some(self.host)
    }
}

pub(crate) fn saved_account() -> Option<SavedAccount> {
    let olo_rex_manage::Profile::Otalk(otalk_profile) = profile() else { return None };
    let live = live();
    let host = live.account_asked.as_deref()?;
    (host.len() <= 256).then(|| SavedAccount { otalk_profile, host: host.to_owned() })
}

/// A host's account, as the app last said it.
pub fn account() -> Of<olo_rex_panels::account::Page> {
    live().account.clone()
}

/// Read the page and its connection together. A restarted Rex can
/// assign the same instance number to another host.
pub(super) fn displayed_account() -> (u64, Of<olo_rex_panels::account::Page>) {
    let live = live();
    (live.epoch, live.account.clone())
}

fn matches_host(live: &Live, page: Page, key: &str, instance: u64, epoch: u64) -> bool {
    if live.epoch != epoch {
        return false;
    }
    match page {
        Page::Account | Page::Repos => matches!(&live.account, Of::Said(p) if p.shown.key == key && p.shown.host_instance_id == instance),
        Page::Carry => live.carry_request.as_ref().is_none_or(|(_, requested)| requested == key) && matches!(&live.carry, Of::Said(p) if p.key == key && p.host_instance_id == instance),
        _ => false,
    }
}

pub(super) fn showing_account(key: &str, instance: u64, epoch: u64) -> bool {
    matches_host(&live(), Page::Account, key, instance, epoch)
}

fn forget_account_actions(live: &mut Live) {
    live.said.remove(&Page::Account);
    live.asks.retain(|_, page| *page != Page::Account);
    if let Some(id) = live.clone_request.take() {
        live.asks.remove(&id);
        live.said.remove(&Page::Repos);
    }
}

// A refresh keeps the last refusal. A different account cannot
// inherit the message or any reply that is still on its way.
fn select_account(live: &mut Live, key: Option<&str>) {
    if live.account_asked.as_deref() != key || key.is_none() {
        live.account = Of::Nothing;
        live.account_asked = key.map(str::to_owned);
        live.account_request = None;
        live.account_instance = 0;
        forget_account_actions(live);
    }
}

/// The host whose account its window is of from now.
pub fn show_account(key: &str) {
    let mut live = live();
    select_account(&mut live, Some(key));
    if live.demo.is_some() {
        live.account = live.demo_windows.pages.account.get(&live.demo_windows.account).cloned().map_or(Of::Nothing, |page| Of::Said(Box::new(page)));
        return;
    }
    if live.protocol >= 3 {
        say_do(&mut live, Do::ShowAccount { host: Some(key.to_owned()) });
    }
}

/// What a button of the account's window asks, asked of the app.
pub fn account_do(what: &AccountDo, epoch: u64) {
    let host = match what {
        AccountDo::RunOn { host, host_instance_id, .. } | AccountDo::OnHost { host, host_instance_id, .. } => Some((host.as_str(), *host_instance_id, epoch)),
        _ => None,
    };
    if let Ok(what) = serde_json::to_value(what) {
        ask_on_host(Page::Account, Do::Account(what), host);
    }
}

/// A host's agent settings against this computer's, as the app last
/// said them.
pub fn carry() -> Of<olo_rex_panels::carry::Shown> {
    live().carry.clone()
}

/// The host and connection that supplied the visible comparison.
#[derive(Clone, PartialEq, Eq)]
pub struct CarryTarget {
    pub key: String,
    pub host_instance_id: u64,
    pub epoch: u64,
}

#[derive(Clone)]
pub struct CarryRefusal {
    pub id: u64,
    key: String,
    pub title: String,
    pub why: Option<String>,
    blocked: bool,
}

pub fn displayed_carry() -> (u64, Of<olo_rex_panels::carry::Shown>, Option<CarryRefusal>) {
    let live = live();
    let mut refused = live.carry_refused.clone();
    if let Some(r) = &mut refused
        && r.blocked
    {
        // The comparison already shows progress on the current host.
        // Name the destination next to Try Again, even before it is enabled.
        let name = live.hosts.as_ref().and_then(|h| h.rows.iter().find(|row| row.key == r.key)).map_or(&r.key, |row| &row.name);
        r.title = olo_kit::tr!("Compare settings on “{}”", name).into();
        r.why = None;
    }
    (live.epoch, live.carry.clone(), refused)
}

fn forget_page_actions(live: &mut Live, page: Page) {
    live.said.remove(&page);
    live.taken.retain(|p| *p != page);
    live.asks.retain(|_, p| *p != page);
}

fn select_carry(live: &mut Live, key: Option<&str>) {
    if live.carry_asked.as_deref() != key || key.is_none() {
        live.carry = Of::Nothing;
        live.carry_asked = key.map(str::to_owned);
        live.carry_instance = 0;
        live.carry_request = None;
        live.carry_refused = None;
        forget_page_actions(live, Page::Carry);
    }
}

/// The host whose agent settings their window compares from now.
pub fn show_carry(key: &str) {
    request_carry(&mut live(), key);
}

/// Retry only the comparison that produced this notice. Never replay Apply.
pub fn retry_carry(id: u64) {
    let mut live = live();
    if !matches!(&live.carry, Of::Said(p) if p.applying)
        && let Some(refused) = live.carry_refused.take_if(|r| r.id == id)
    {
        request_carry(&mut live, &refused.key);
    }
}

fn request_carry(live: &mut Live, key: &str) {
    // Apply can already be running when the first progress page is still
    // on its way. Keep the current page until Rex accepts the switch.
    if live.demo.is_some() || live.protocol < 3 || live.client.is_none() || !matches!(live.carry, Of::Said(_)) {
        select_carry(live, Some(key));
    }
    if live.demo.is_some() {
        live.carry = live.demo_windows.pages.carry.get(&live.demo_windows.carry).cloned().map_or(Of::Nothing, |page| Of::Said(Box::new(page)));
        return;
    }
    if live.protocol >= 3 {
        say_do(live, Do::ShowCarry { host: Some(key.to_owned()) });
    }
}

pub fn carry_selected(host: &CarryTarget) -> bool {
    matches_host(&live(), Page::Carry, &host.key, host.host_instance_id, host.epoch)
}

/// What the agent settings' window asks, asked of the app.
pub fn carry_ask(host: &CarryTarget, action: CarryAsk) {
    {
        let mut live = live();
        if live.demo.is_some() {
            if matches_host(&live, Page::Carry, &host.key, host.host_instance_id, host.epoch)
                && let Of::Said(shown) = &mut live.carry
            {
                match action {
                    CarryAsk::Tab(tab) => shown.tab = tab,
                    CarryAsk::SetPreviewResult(result) => shown.preview_result = result,
                    _ => {}
                }
            }
            return;
        }
    }
    if let Ok(what) = serde_json::to_value(CarryAction { target: host.key.clone(), host_instance_id: host.host_instance_id, action }) {
        ask_on_host(Page::Carry, Do::Carry(what), Some((&host.key, host.host_instance_id, host.epoch)));
    }
}

/// The person's repositories, as the app last said them.
pub fn repos() -> Of<olo_rex_panels::repos_panel::Page> {
    live().repos.clone()
}

/// What the repositories' window asks, asked of the app.
pub fn repos_ask(what: &ReposAsk, epoch: u64) {
    {
        let mut live = live();
        if live.demo.is_some() {
            if let (ReposAsk::Set(repos), Of::Said(page)) = (what, &mut live.repos) {
                page.repos = repos.clone();
            }
            return;
        }
    }
    if let Ok(value) = serde_json::to_value(what) {
        match what {
            ReposAsk::CloneOn { host, host_instance_id } => ask_on_host(Page::Repos, Do::Repos(value), Some((host, *host_instance_id, epoch))),
            _ => ask(Page::Repos, Do::Repos(value)),
        }
    }
}

/// Keep the form open until Rex accepts this exact list. The demo
/// accepts its list immediately.
pub fn save_repo(repos: Vec<olo_rex_client::repos::Repo>, form: olo_kit::Messenger<crate::rex_windows::RepoFormMsg>) -> Result<Option<u64>, String> {
    let mut live = live();
    if live.demo.is_some() {
        if let Of::Said(page) = &mut live.repos {
            page.repos = repos;
            return Ok(None);
        }
        return Err(disconnected());
    }
    let list = serde_json::to_value(ReposAsk::Set(repos)).map_err(|_| olo_kit::words::tr("Couldn’t keep the repositories").to_owned())?;
    live.next += 1;
    let id = live.next;
    if !live.client.as_ref().is_some_and(|client| client.say(&Ask::Do { id, what: Do::Repos(list) })) {
        return Err(disconnected());
    }
    live.saving_repo = Some((id, form));
    Ok(Some(id))
}

/// The host being added and set up, as the app last said it (nothing:
/// none is, and the window shows its form).
pub fn setup() -> Of<Setup> {
    live().setup.clone()
}

/// What the Add Host window asks, asked of the app.
pub fn setup_ask(what: &SetupAsk) {
    if let Ok(what) = serde_json::to_value(what) {
        ask(Page::Setup, Do::Setup(what));
    }
}

/// The move under way, as the app last said it.
pub fn moving() -> Of<Move> {
    live().moving.clone()
}

/// A move of the account on the host `key` is begun where none is under
/// way (none given: the one under way is the window's).
pub fn show_move(key: Option<&str>) {
    let mut live = live();
    if live.demo.is_some() {
        return;
    }
    let Some(key) = key else { return };
    if live.protocol >= 3 {
        drop(live);
        ask(Page::Move, Do::ShowMove { host: Some(key.to_owned()) });
    } else {
        // (No app has said hello yet: asked once one has.)
        live.move_asked = Some(key.to_owned());
    }
}

/// The demo has no Rex client to open Add Host for it.
pub(crate) fn demo_move_needs_host() -> bool {
    let live = live();
    live.demo.is_some() && matches!(&live.moving, Of::Said(mv) if matches!(&mv.stage, olo_rex_panels::moving::Stage::Choosing { choices, .. } if choices.is_empty()))
}

/// What a button of the move's window asks, asked of the app.
pub fn move_do(what: &MoveDo) {
    if let Ok(what) = serde_json::to_value(what) {
        ask(Page::Move, Do::Move(what));
    }
}

/// Live state of a far host's Restore window, as the app last said it.
pub fn backup_restore() -> Of<HostBackupRestorePage> {
    live().backup_restore.clone()
}

pub fn displayed_restore() -> (u64, Of<HostBackupRestorePage>) {
    let live = live();
    (live.epoch, live.backup_restore.clone())
}

fn select_restore(live: &mut Live, key: Option<&str>) {
    if live.backup_restore_asked.as_deref() != key || key.is_none() {
        live.backup_restore = Of::Nothing;
        live.backup_restore_asked = key.map(str::to_owned);
        live.restore_instance = 0;
        live.restore_answered = None;
        forget_page_actions(live, Page::BackupRestore);
    }
}

/// Ask the app to open/focus the Host Restore session for `key`.
pub fn show_backup_restore(key: &str) {
    let mut live = live();
    select_restore(&mut live, Some(key));
    if live.demo.is_some() {
        live.backup_restore = live.demo_backup_restore.clone().map_or(Of::Nothing, |p| Of::Said(Box::new(p)));
        return;
    }
    if live.protocol >= 4 {
        forget_page_actions(&mut live, Page::BackupRestore);
        send_ask(&mut live, Page::BackupRestore, Do::ShowBackupRestore { host: Some(key.to_owned()) });
    }
}

pub(super) fn restore_needs_host() -> bool {
    let live = live();
    live.backup_restore_asked.is_none() || matches!(live.said.get(&Page::BackupRestore), Some(Said::Problem(..)))
}

fn matches_restore(live: &Live, epoch: u64, target: &RestoreTarget) -> bool {
    live.epoch == epoch && matches!(&live.backup_restore, Of::Said(page) if &page.target() == target)
}

fn unanswered(live: &Live, target: &RestoreTarget) -> bool {
    target.question.is_some() && live.restore_answered.as_ref() != Some(target)
}

pub(super) fn restore_pending(epoch: u64, target: &RestoreTarget) -> bool {
    let live = live();
    matches_restore(&live, epoch, target) && unanswered(&live, target)
}

/// Send an action only while the window still shows the reviewed host,
/// snapshot, directory and question on the same connection.
pub fn backup_restore_do(epoch: u64, target: &RestoreTarget, what: &BackupRestoreDo) -> bool {
    let Ok(value) = serde_json::to_value(PageAction { target, action: what }) else { return false };
    let mut live = live();
    // Rex can refuse a reply while the page still shows the question.
    // Stop and navigation remain available on the same host and snapshot.
    let answering = matches!(what, BackupRestoreDo::ConfirmRestore { .. } | BackupRestoreDo::CancelConfirm);
    if !matches_restore(&live, epoch, target) || answering && !unanswered(&live, target) {
        return false;
    }
    if live.demo.is_some() {
        if let Of::Said(page) = &mut live.backup_restore {
            match what {
                BackupRestoreDo::SelectSnapshot { id } => {
                    page.selected_snapshot = Some(id.clone());
                }
                BackupRestoreDo::ListDir { path } => {
                    page.dir = path.clone();
                }
                BackupRestoreDo::Up => {
                    let parent = std::path::Path::new(&page.dir).parent().map(|p| p.display().to_string()).unwrap_or_else(|| "/".into());
                    page.dir = parent;
                }
                BackupRestoreDo::CancelConfirm => page.confirm_replace = None,
                _ => {}
            }
        }
    } else {
        if answering {
            live.restore_answered = Some(target.clone());
        }
        send_ask(&mut live, Page::BackupRestore, Do::BackupRestore(value));
    }
    true
}

/// Whether the app that answers is one from before a host's own pages
/// were said (it runs on from before an upgrade): it has nothing of them
/// for this pane, and is to be opened again.
pub fn from_before_host_pages() -> bool {
    let live = live();
    live.demo.is_none() && live.client.is_some() && live.protocol == 1
}

/// Asks the app for `what`, from `page`: what was last said of something
/// asked there goes, and how this goes is [`said`] of that page.
pub fn ask(page: Page, what: Do) {
    ask_on_host(page, what, None);
}

fn ask_on_host(page: Page, what: Do, host: Option<(&str, u64, u64)>) {
    let mut live = live();
    // The selection can change before the window handles a click.
    // Check it under the lock that assigns a reply to the visible page.
    if live.demo.is_some() || host.is_some_and(|(key, instance, epoch)| !matches_host(&live, page, key, instance, epoch)) {
        return;
    }
    let id = send_ask(&mut live, page, what);
    if page == Page::Repos {
        live.clone_request = host.map(|_| id);
    }
}

fn send_ask(live: &mut Live, page: Page, what: Do) -> u64 {
    live.next += 1;
    let id = live.next;
    live.said.remove(&page);
    live.taken.retain(|taken| *taken != page);
    if matches!(page, Page::Host | Page::Account | Page::Repos) {
        live.asks.retain(|_, previous| *previous != page);
    }
    if live.asks.len() >= 64 {
        let oldest = live.asks.keys().copied().min();
        if let Some(oldest) = oldest {
            live.asks.remove(&oldest);
        }
    }
    live.asks.insert(id, page);
    let sent = live.client.as_ref().is_some_and(|client| client.say(&Ask::Do { id, what }));
    if !sent {
        live.said.insert(page, Said::Problem(disconnected(), None));
    }
    id
}

/// The last word of what was asked from `page`, if the app said one.
pub fn said(page: Page) -> Option<Said> {
    live().said.get(&page).cloned()
}

/// What was last said of something asked from `page` is no longer
/// shown: another host or port is chosen there, and it was of the one
/// before.
pub fn forget(page: Page) {
    live().said.remove(&page);
}

/// Opens Olo Rex Client, and the pages fill in when it is up. It is the
/// one the person used last, whichever client opened this window.
pub fn open_the_app() {
    std::thread::spawn(|| {
        if let Err(why) = open::open_for(profile(), &olo_rex_manage::socket_path(), &open::Request::Client) {
            tracing::warn!("Olo Rex Client: {why}");
            olo_kit::widgets::open_app_alert("Olo Rex Client", "warning", olo_kit::words::tr(why.message()), &["OK"], |_| {});
        }
    });
}

/// The copies of what the app's demo says of its far hosts' pages, by
/// their keys, and of one's Rex server (`tools/dev/rex-pages` writes
/// them).
fn made_up_pages() -> (serde_json::Result<HashMap<String, HostPage>>, serde_json::Result<Managed>) {
    let read = |copy: &str| serde_json::from_str::<serde_json::Value>(copy).map(as_of_now);
    (read(include_str!("../fixtures/rex-hosts.json")).and_then(serde_json::from_value), read(include_str!("../fixtures/rex-server.json")).and_then(serde_json::from_value))
}

/// Made-up pages of the app's other windows of a host, each by the state
/// it is in (`fixtures/rex-windows.json`: what the app's demo says at
/// each of its made-up states, written by `tools/dev/rex-pages`), and the
/// state each window shows: the pictures' (`OLO_PREFS_DEMO_REX_ACCOUNT`
/// and its like, a state's name) and the lint's ([`made_up_state`]).
#[derive(Default)]
struct MadeUp {
    pages: MadeUpPages,
    account: String,
    carry: String,
    setup: String,
    moving: String,
}

#[derive(Default, serde::Deserialize)]
struct MadeUpPages {
    account: HashMap<String, olo_rex_panels::account::Page>,
    carry: HashMap<String, olo_rex_panels::carry::Shown>,
    repos: olo_rex_panels::repos_panel::Page,
    setup: HashMap<String, Setup>,
    #[serde(rename = "move")]
    moving: HashMap<String, Move>,
}

fn made_up_windows() -> serde_json::Result<MadeUpPages> {
    serde_json::from_str::<serde_json::Value>(include_str!("../fixtures/rex-windows.json")).map(as_of_now).and_then(serde_json::from_value)
}

/// The state the made-up page of `page`'s window is in from now (the
/// layout lint's, which draws each window at each of its states): the
/// name of one of the app's demo states; one there is no page of shows
/// what the window shows with nothing said (Add Host's form).
#[cfg(test)]
pub(crate) fn made_up_state(page: Page, state: &str) {
    let mut live = live();
    let made = &mut live.demo_windows;
    match page {
        Page::Account => made.account = state.to_owned(),
        Page::Carry => made.carry = state.to_owned(),
        Page::Setup => made.setup = state.to_owned(),
        Page::Move => made.moving = state.to_owned(),
        _ => {}
    }
}

/// The states there is a made-up page of, for `page`'s window.
#[cfg(test)]
pub(crate) fn made_up_states(page: Page) -> Vec<String> {
    let live = live();
    let pages = &live.demo_windows.pages;
    let mut states: Vec<String> = match page {
        Page::Account => pages.account.keys().cloned().collect(),
        Page::Carry => pages.carry.keys().cloned().collect(),
        Page::Setup => pages.setup.keys().cloned().collect(),
        Page::Move => pages.moving.keys().cloned().collect(),
        _ => Vec::new(),
    };
    states.sort();
    states
}

/// The moment the copies say they were made at: `tools/dev/rex-pages`
/// writes every time in them as if it had asked the app then (so the
/// files are the same from one run to the next), and they are read here
/// as if it were now: a folder in step 90 seconds ago stays so, and a
/// server stays up for as long as the demo says, whenever the page is
/// drawn. Folder and backup times use seconds. The root probe uses
/// milliseconds for `read`.
const MADE_UP_AT: u64 = 1_790_000_000;

fn as_of_now(mut said: serde_json::Value) -> serde_json::Value {
    fn moved(said: &mut serde_json::Value, since: u64) {
        match said {
            serde_json::Value::Object(all) => {
                for (key, value) in all.iter_mut() {
                    match (key.as_str(), value.as_u64()) {
                        ("secs_since_epoch" | "last_ok", Some(at)) => *value = (at + since).into(),
                        ("read", Some(at)) => *value = (at + since * 1000).into(),
                        _ => moved(value, since),
                    }
                }
            }
            serde_json::Value::Array(all) => all.iter_mut().for_each(|value| moved(value, since)),
            _ => {}
        }
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    moved(&mut said, now.saturating_sub(MADE_UP_AT));
    said
}

/// Made-up pages (`OLO_PREFS_DEMO_REX`): what an app would say of a few
/// hosts and ports. Nothing is asked of anybody.
fn made_up(live: &mut Live, named: &str) {
    use olo_kit::words::of_said;
    use olo_rex_manage::{HostRow, Light, PortKind, PortRow, Step};
    let host = |key: &str, name: &str, address: &str, light: Light, state: &str, line: &str, trouble: Option<&str>| HostRow {
        sessions: (key == "dev-box").then_some(3),
        forwards: matches!(key, "dev-box" | "build").then_some(1),
        key: key.into(),
        name: name.into(),
        address: address.into(),
        light,
        state: of_said(state),
        trouble: trouble.map(str::to_owned),
        local: key == "local",
        connects: matches!(light, Light::Off | Light::Down),
        disconnects: matches!(light, Light::On | Light::Waiting),
        far: key != "local",
        managed: key != "local",
        line: if key == "dev-box" {
            format!("{} {}", olo_kit::words::count(3, "1 session there.", "{n} sessions there."), olo_kit::words::count(1, "1 port forwarded here.", "{n} ports forwarded here."))
        } else {
            of_said(line)
        },
    };
    let port = |kind: PortKind, port: &str, here: &str, program: &str, host: &str, made: &str, kept: bool, light: Light, state: &str, line: &str| PortRow {
        kind,
        port: port.into(),
        here: here.into(),
        program: program.into(),
        host: if host == "This computer" { of_said(host) } else { host.into() },
        made: of_said(made),
        kept,
        light,
        state: of_said(state),
        line: of_said(line),
        trouble: None,
    };
    if named == "away" {
        live.demo = Some(false);
        return;
    }
    // (A far host's own page and a Rex server: what Olo Rex Client's own
    // demo says of its made-up hosts, copied by `tools/dev/rex-pages`,
    // which asks it as this pane does. Never written by hand; the rows
    // here are those hosts, so the list and the pages agree.)
    let (hosts, server) = made_up_pages();
    live.demo_hosts = hosts.unwrap_or_default();
    enrich_demo_backups(&mut live.demo_hosts, &mut live.demo_backup_restore);
    live.demo_server = server.ok();
    let state = |var: &str, plain: &str| std::env::var(var).ok().filter(|state| !state.is_empty()).unwrap_or_else(|| plain.to_owned());
    live.demo_windows = MadeUp {
        pages: made_up_windows().unwrap_or_default(),
        account: state("OLO_PREFS_DEMO_REX_ACCOUNT", "plain"),
        carry: state("OLO_PREFS_DEMO_REX_CARRY", "plain"),
        // (No state: Add Host's form, and no move.)
        setup: state("OLO_PREFS_DEMO_REX_SETUP", ""),
        moving: state("OLO_PREFS_DEMO_REX_MOVE", "confirm"),
    };
    live.hosts = Some(Hosts {
        rows: vec![
            host("local", "This computer", "Local", Light::On, "Connected", "Rex’s own server. It can’t be disconnected or removed.", None),
            host("dev-box", "dev-box", "you@dev-box.example", Light::On, "Connected", "", None),
            host("build", "build", "you@build.example", Light::Waiting, "Connecting…", "1 forwarded port is waiting.", None),
            host("nas", "nas", "nas.ts.net", Light::Off, "Disconnected", "Sessions there keep running.", None),
            host("staging", "staging", "deploy@staging.example:2222", Light::Down, "Failed", "", Some("Permission denied: the host rejected all the keys your SSH agent offered.")),
        ],
    });
    live.ports = Some(Ports {
        rows: vec![
            port(
                PortKind::Forwarded { id: "f1".into(), local_port: 49152, failed: false },
                "5432",
                "49152",
                "",
                "dev-box",
                "You",
                true,
                Light::On,
                "Forwarded",
                "Forwarded by you. Rex sets it up again when it restarts; Stop removes it.",
            ),
            port(
                PortKind::Forwarded { id: "f2".into(), local_port: 8080, failed: false },
                "8080",
                "8080",
                "",
                "build",
                "Agent",
                true,
                Light::Waiting,
                "Waiting for host",
                "Made with olo forward. Rex sets it up again when it restarts; Stop removes it.",
            ),
            port(
                PortKind::Listening { host_key: "dev-box".into(), session_id: "s1".into(), port: 3000, here: false },
                "3000",
                "",
                "node",
                "dev-box",
                "",
                false,
                Light::On,
                "Listening",
                "A program in a pane listens on it there. Forward and Open brings it here.",
            ),
            port(
                PortKind::Listening { host_key: "local".into(), session_id: "s0".into(), port: 5173, here: true },
                "5173",
                "5173",
                "vite",
                "This computer",
                "",
                false,
                Light::On,
                "Listening",
                "A program in a pane listens on it on this computer.",
            ),
        ],
        from: vec![("dev-box".into(), "dev-box".into())],
    });
    let access = |on: bool, light: Light, stands: &str, step: Step| Access { known: true, on, light, stands: of_said(stands), step };
    live.access = Some(match named {
        "signin" => access(true, Light::Waiting, "Waiting for you to sign in…", Step::SignIn(Some("https://login.tailscale.example/a/1f2e3d4c5b6a".into()))),
        "paired" => access(true, Light::On, "Your other devices on Tailscale can reach these sessions.", Step::Pair("https://this-computer.tail1234.ts.example".into())),
        _ => access(false, Light::Off, "Only this computer can reach these sessions.", Step::Off),
    });
    live.diagnostics = Some(Diagnostics {
        rows: [
            ("Server:", "0.1.0-preview.23 (commit 1a2b3c4, API rev 7)"),
            ("Process:", "PID 3535"),
            ("Instance:", "5192690f-3d26-4d58-b9a8-08d26162f950"),
            ("Sessions:", "4 on this server"),
            ("Hosts:", "5 configured"),
            ("Listeners:", "unix:///run/user/1000/rex/server.sock"),
            ("SSH agent:", "3 keys, at /run/user/1000/olo-keys/agent.sock"),
            ("VT engine:", "libghostty-vt (12 live panes)"),
            ("Memory:", "18.4 MiB of resident grid pages"),
            ("Kitty images:", "None"),
        ]
        .into_iter()
        .map(|(label, value)| (label.to_owned(), value.to_owned()))
        .collect(),
        version_info: "Olo Rex Client 0.1.0\nRex server 0.1.0-preview.23 (commit 1a2b3c4, API rev 7)".into(),
        debug_info: "Olo Rex Client 0.1.0".into(),
    });
    if named == "problem" {
        live.said.insert(Page::Ports, Said::Problem("Couldn’t forward the port".into(), Some("Port 8080 is taken on this computer by another program.".into())));
    }
    live.demo = Some(true);
}

/// Populate demo `BackupStands`, `HostBackupPage`, and `HostBackupRestorePage`
/// on made-up hosts (`OLO_PREFS_DEMO_REX_BACKUP`: `active` (default), `welcome`,
/// `welcome_none`, `stopped`, `backing_up`, `error`) so `ui-lint` and headless
/// screenshots verify every Backups tab and Host Restore state cleanly.
fn enrich_demo_backups(hosts: &mut HashMap<String, HostPage>, restore: &mut Option<HostBackupRestorePage>) {
    use olo_diskbackup::{
        drive::About,
        host::{ProbeStatus, RestoreEntry, VERSION, View, Where},
    };
    use olo_diskbackup_ui::DriveChoices;
    use olo_protocol::diskbackup::{Check, Doing, Last, Progress, Settings, SnapshotInfo, Stage, State, Target, Tidied};
    use olo_rex_panels::records::{BackupStands, HostBackupPage};

    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1_796_250_000, |d| d.as_secs() as i64);
    let mode = std::env::var("OLO_PREFS_DEMO_REX_BACKUP").unwrap_or_default();
    let choices =
        if mode == "welcome_none" { DriveChoices { accounts: Vec::new(), others: 1 } } else { DriveChoices { accounts: vec!["ben@example.com".into(), "work@example.com".into()], others: 0 } };

    let ok_check =
        Check { time: now - 18 * 60, full: false, problems: Vec::new(), files: Vec::new(), files_affected: 0, bytes_read: 64 * 1024 * 1024, by_checksum: 280, sampled: 8, seconds: 4.2, error: None };
    let snapshots = vec![
        SnapshotInfo {
            id: "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2".into(),
            time: now - 18 * 60,
            files: 12_480,
            bytes: 3_420_000_000,
            new_files: 14,
            changed_files: 27,
            new_bytes: 28_400_000,
            stored_bytes: 11_900_000,
            seconds: 14.3,
            unreadable: 0,
            check: Some(ok_check.clone()),
        },
        SnapshotInfo {
            id: "b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3".into(),
            time: now - 78 * 60,
            files: 12_456,
            bytes: 3_401_000_000,
            new_files: 8,
            changed_files: 19,
            new_bytes: 11_200_000,
            stored_bytes: 4_800_000,
            seconds: 9.8,
            unreadable: 0,
            check: Some(Check { time: now - 78 * 60, ..ok_check.clone() }),
        },
        SnapshotInfo {
            id: "c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4".into(),
            time: now - 26 * 3600,
            files: 12_210,
            bytes: 3_310_000_000,
            new_files: 42,
            changed_files: 61,
            new_bytes: 94_500_000,
            stored_bytes: 38_200_000,
            seconds: 28.4,
            unreadable: 0,
            check: Some(Check { time: now - 26 * 3600, full: true, ..ok_check.clone() }),
        },
    ];

    let drive_target = Target::GoogleDrive { account: "ben@example.com".into(), folder: "1demoFolderIdOloBackup".into() };
    let base_settings = Settings {
        enabled: true,
        target: drive_target.clone(),
        paths: vec!["~".into(), "/etc/nginx".into()],
        excludes: vec!["~/scratch".into(), "*.iso".into()],
        key_in_passwords: true,
        on_battery: true,
        wired_only: false,
        in_deskbar: false,
        ..Settings::default()
    };

    if let Some(dev) = hosts.get_mut("dev-box") {
        dev.stands.carries.backup = true;
        match mode.as_str() {
            "welcome" | "welcome_none" => {
                dev.stands.backup = Some(Ok(BackupStands::default()));
                dev.backup_page = Some(HostBackupPage { view: None, where_: None, drive_choices: choices.clone(), busy: false, note: None });
            }
            "stopped" => {
                dev.stands.backup = Some(Ok(BackupStands { installed: true, running: false, current: true, speaks: true, status: None }));
                dev.backup_page = Some(HostBackupPage { view: None, where_: None, drive_choices: choices.clone(), busy: false, note: None });
            }
            "backing_up" => {
                let state = State {
                    pid: 4120,
                    doing: Doing::BackingUp,
                    progress: Some(Progress {
                        started: now - 42,
                        files: 6_140,
                        bytes: 1_640_000_000,
                        new_bytes: 84_200_000,
                        uploaded: 41_800_000,
                        current: "/home/dev/src/olo/crates/diskbackup/src/repo.rs".into(),
                        total_files: 12_480,
                        total_bytes: 3_420_000_000,
                        estimated: true,
                        stage: Stage::Reading,
                        ..Default::default()
                    }),
                    last_ok: Some(now - 78 * 60),
                    snapshots: snapshots.len() as u32,
                    size: Some(4_180_000_000),
                    target: drive_target.describe(),
                    ..Default::default()
                };
                dev.stands.backup = Some(Ok(BackupStands {
                    installed: true,
                    running: true,
                    current: true,
                    speaks: true,
                    status: Some(ProbeStatus {
                        version: VERSION,
                        pid: 4120,
                        enabled: true,
                        target: drive_target.clone(),
                        doing: Doing::BackingUp,
                        last_ok: Some(now - 78 * 60),
                        last_error: None,
                        snapshots: snapshots.len() as u32,
                        progress_pct: Some(48),
                        ..Default::default()
                    }),
                }));
                dev.backup_page = Some(HostBackupPage {
                    view: Some(View {
                        version: VERSION,
                        host: "dev-box".into(),
                        home: "/home/dev".into(),
                        settings: base_settings.clone(),
                        state,
                        snapshots: snapshots.clone(),
                        snapshots_read: true,
                        restore: None,
                    }),
                    where_: Some(Ok(Where::Drive(About { email: "ben@example.com".into(), used: 312_000_000_000, limit: Some(2_000_000_000_000) }))),
                    drive_choices: choices.clone(),
                    busy: false,
                    note: None,
                });
            }
            "error" => {
                let state = State {
                    pid: 4120,
                    doing: Doing::Idle,
                    last: Some(Last { time: now - 5 * 60, error: Some("Google Drive returned 503 Service Unavailable".into()), ..Default::default() }),
                    last_ok: Some(now - 78 * 60),
                    next: Some(now + 55 * 60),
                    snapshots: snapshots.len() as u32,
                    size: Some(4_180_000_000),
                    target: drive_target.describe(),
                    ..Default::default()
                };
                dev.stands.backup = Some(Ok(BackupStands {
                    installed: true,
                    running: true,
                    current: true,
                    speaks: true,
                    status: Some(ProbeStatus {
                        version: VERSION,
                        pid: 4120,
                        enabled: true,
                        target: drive_target.clone(),
                        doing: Doing::Idle,
                        last_ok: Some(now - 78 * 60),
                        last_error: Some("Google Drive returned 503 Service Unavailable".into()),
                        snapshots: snapshots.len() as u32,
                        progress_pct: None,
                        ..Default::default()
                    }),
                }));
                dev.backup_page = Some(HostBackupPage {
                    view: Some(View {
                        version: VERSION,
                        host: "dev-box".into(),
                        home: "/home/dev".into(),
                        settings: base_settings.clone(),
                        state,
                        snapshots: snapshots.clone(),
                        snapshots_read: true,
                        restore: None,
                    }),
                    where_: Some(Err("Google Drive returned 503 Service Unavailable".into())),
                    drive_choices: choices.clone(),
                    busy: false,
                    note: None,
                });
            }
            _ => {
                let state = State {
                    pid: 4120,
                    doing: Doing::Idle,
                    last: Some(Last {
                        time: now - 18 * 60,
                        error: None,
                        files: 12_480,
                        bytes: 3_420_000_000,
                        new_files: 14,
                        changed_files: 27,
                        new_bytes: 28_400_000,
                        uploaded: 11_900_000,
                        seconds: 14.3,
                        unreadable: 0,
                        check: Some(ok_check.clone()),
                    }),
                    last_ok: Some(now - 18 * 60),
                    next: Some(now + 42 * 60),
                    tidied: Some(Tidied { time: now - 4 * 3600, error: None, forgotten: 2, freed: 46_000_000 }),
                    snapshots: snapshots.len() as u32,
                    size: Some(4_180_000_000),
                    target: drive_target.describe(),
                    ..Default::default()
                };
                dev.stands.backup = Some(Ok(BackupStands {
                    installed: true,
                    running: true,
                    current: true,
                    speaks: true,
                    status: Some(ProbeStatus {
                        version: VERSION,
                        pid: 4120,
                        enabled: true,
                        target: drive_target.clone(),
                        doing: Doing::Idle,
                        last_ok: Some(now - 18 * 60),
                        last_error: None,
                        snapshots: snapshots.len() as u32,
                        progress_pct: None,
                        ..Default::default()
                    }),
                }));
                dev.backup_page = Some(HostBackupPage {
                    view: Some(View {
                        version: VERSION,
                        host: "dev-box".into(),
                        home: "/home/dev".into(),
                        settings: base_settings,
                        state,
                        snapshots: snapshots.clone(),
                        snapshots_read: true,
                        restore: None,
                    }),
                    where_: Some(Ok(Where::Drive(About { email: "ben@example.com".into(), used: 312_000_000_000, limit: Some(2_000_000_000_000) }))),
                    drive_choices: choices,
                    busy: false,
                    note: None,
                });
            }
        }
    }

    *restore = Some(HostBackupRestorePage {
        host_key: "dev-box".into(),
        host_instance_id: 0,
        host_name: "dev-box".into(),
        home: "/home/dev".into(),
        selected_snapshot: snapshots.first().map(|s| s.id.clone()),
        snapshots,
        dir: "/home/dev/src".into(),
        entries: vec![
            RestoreEntry { name: "olo".into(), is_dir: true, size: 0, mtime: (now - 20 * 60) * 1_000_000_000 },
            RestoreEntry { name: "jato".into(), is_dir: true, size: 0, mtime: (now - 3 * 3600) * 1_000_000_000 },
            RestoreEntry { name: "notes.md".into(), is_dir: false, size: 18_420, mtime: (now - 24 * 60) * 1_000_000_000 },
            RestoreEntry { name: "deploy.toml".into(), is_dir: false, size: 2_890, mtime: (now - 2 * 3600) * 1_000_000_000 },
        ],
        loading: false,
        status: (String::new(), false),
        restoring: false,
        confirm_replace: None,
    });
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../../crates/rex-manage/src/open/stand_in.rs"]
mod stand_in;
#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

#[cfg(test)]
mod tests {
    #[test]
    fn otalk_account_and_setup_reconnect_only_to_the_originating_profile() {
        use super::*;
        use olo_rex_manage::Profile;
        use std::{
            io::{BufRead as _, BufReader, Write as _},
            os::unix::net::{UnixListener, UnixStream},
            time::{Duration, Instant},
        };

        let root = tempfile::Builder::new().prefix("rex-prefs-").tempdir_in("/var/tmp").unwrap();
        let test = "rex_live::tests::otalk_account_and_setup_reconnect_only_to_the_originating_profile";
        let ran = olo_kit::lint::own_program_with(test, |command| {
            command.env_clear().env("OLO_HEADLESS", "1");
            if let Some(lib) = std::env::var_os("LD_LIBRARY_PATH") {
                command.env("LD_LIBRARY_PATH", lib);
            }
            for key in ["HOME", "TMPDIR", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME", "XDG_DATA_HOME"] {
                command.env(key, root.path());
            }
            command.env("OLO_REX_MANAGE_SOCK", root.path().join("desktop.sock"));
        });
        if ran.is_some() {
            return;
        }
        let base = olo_rex_manage::socket_path();
        assert_eq!(base, std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join("desktop.sock"));
        assert!(base.starts_with("/var/tmp") && std::env::var_os("WAYLAND_DISPLAY").is_none());
        let standalone = UnixListener::bind(&base).unwrap();
        standalone.set_nonblocking(true).unwrap();
        let target = Profile::for_endpoint(Some(&root.path().join("terminal")), &base);
        let launch = target.preferences_args("rex", Some(&olo_rex_manage::host_tab("work:lab", Some("account"))));
        let (profile, args) = Profile::preferences_request(&launch).unwrap();
        assert_eq!(args[2], "host:work:lab:account");
        set_profile(profile);
        // Headless Preferences ordinarily uses the demo instead of any socket.
        // In this child both endpoints belong to this test's temporary folder.
        assert!(LIVE.set(Mutex::new(Live::default())).is_ok());
        let private = UnixListener::bind(target.endpoint(&base)).unwrap();
        private.set_nonblocking(true).unwrap();
        window_open(Page::Account);
        window_open(Page::Setup);
        window_open(Page::BackupRestore);
        show_account("work:lab");
        show_backup_restore("work:lab");

        let next = |peer: &mut BufReader<UnixStream>| {
            let mut line = String::new();
            peer.read_line(&mut line).expect("the private client should get the next subscription");
            serde_json::from_str::<Ask>(&line).unwrap()
        };
        for attempt in 0..2 {
            let until = Instant::now() + Duration::from_secs(3);
            let mut peer = loop {
                match private.accept() {
                    Ok((peer, _)) => break peer,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("waiting for Preferences to connect to the OTalk Rex profile: {e}"),
                }
            };
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            peer.write_all(b"{\"hello\":{\"version\":\"fixture\",\"protocol\":5}}\n").unwrap();
            let mut peer = BufReader::new(peer);
            loop {
                let Ask::Show(pages) = next(&mut peer) else { panic!("expected page subscription") };
                if !pages.is_empty() {
                    assert_eq!(pages, [Page::Account, Page::Setup, Page::BackupRestore]);
                    break;
                }
            }
            assert!(matches!(next(&mut peer),Ask::Do{what:Do::ShowAccount{host:Some(host)},..} if host=="work:lab"));
            let Ask::Do { id: restore_id, what: Do::ShowBackupRestore { host: Some(host) } } = next(&mut peer) else { panic!("missing Restore request") };
            assert_eq!(host, "work:lab");
            assert_eq!(standalone.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            if attempt == 1 {
                let failure = Tell::Failed { id: restore_id, title: "No such host".into(), why: None };
                writeln!(peer.get_mut(), "{}", serde_json::to_string(&failure).unwrap()).unwrap();
                show_account("missing");
                let Ask::Do { id, what: Do::ShowAccount { host: Some(host) } } = next(&mut peer) else { panic!("expected an account request") };
                assert_eq!(host, "missing");
                let failure = Tell::Failed { id, title: "No such host".into(), why: None };
                writeln!(peer.get_mut(), "{}", serde_json::to_string(&failure).unwrap()).unwrap();
                let until = Instant::now() + Duration::from_secs(2);
                while said(Page::Account).is_none() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(matches!(said(Page::Account), Some(Said::Problem(title, _)) if title == "No such host"));
                assert!(matches!(account(), Of::Nothing));
                assert!(matches!(said(Page::BackupRestore), Some(Said::Problem(title, _)) if title == "No such host"));

                // The same saved ID can now refer to a different machine.
                // Drive the inspector through the private connection above.
                let mut panel = crate::rex::State::default();
                let mut saved = [olo_protocol::RexHost { id: "dev-box".into(), label: "Build".into(), endpoint: "ssh://build".into(), ..Default::default() }];
                let mut page = made_up_pages().0.unwrap().remove("dev-box").unwrap();
                page.tweak_confirmation = Some(7);
                let publish = |peer: &mut BufReader<UnixStream>, value, row: Option<olo_rex_manage::HostRow>| {
                    let rows = Hosts { rows: row.into_iter().collect() };
                    writeln!(peer.get_mut(), "{}", serde_json::to_string(&Tell::Host(value)).unwrap()).unwrap();
                    writeln!(peer.get_mut(), "{}", serde_json::to_string(&Tell::Hosts(rows.clone())).unwrap()).unwrap();
                    let until = Instant::now() + Duration::from_secs(2);
                    while hosts().as_ref() != Some(&rows) {
                        assert!(Instant::now() < until, "waiting for the private host list");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                };
                let mut row = olo_rex_manage::HostRow { key: "dev-box".into(), name: "Build".into(), address: "build".into(), far: true, ..Default::default() };
                showing(&[Page::Hosts, Page::Host]);
                assert!(matches!(next(&mut peer), Ask::Show(pages) if pages.contains(&Page::Host)));
                crate::rex::show(&mut panel, "host:dev-box:tweaks").unwrap();
                panel.inspector(&saved).unwrap();
                assert!(matches!(next(&mut peer), Ask::Do { what: Do::ShowHost { host: Some(id), tab: Some(tab) }, .. } if id == "dev-box" && tab == "Tweaks"));
                publish(&mut peer, serde_json::json!(page), Some(row.clone()));
                assert_eq!(panel.inspector(&saved).unwrap().0, 6);
                saved[0].label = "Renamed".into();
                row.name.clone_from(&saved[0].label);
                page.stands.conn = olo_rex_panels::records::HostConnState::Disconnected;
                publish(&mut peer, serde_json::json!(page), Some(row.clone()));
                assert_eq!(panel.inspector(&saved).unwrap().0, 6);
                saved[0].endpoint.clear();
                publish(&mut peer, serde_json::Value::Null, None);
                assert_eq!(panel.inspector(&saved).unwrap().2, 2);
                saved[0].endpoint = "https://other.example".into();
                row.address.clone_from(&saved[0].endpoint);
                publish(&mut peer, serde_json::Value::Null, Some(row.clone()));
                assert_eq!(panel.inspector(&saved).unwrap().2, 2);
                assert!(matches!(next(&mut peer), Ask::Do { what: Do::ShowHost { host: Some(id), tab: None }, .. } if id == "dev-box"));
                row.state = "Disconnected".into();
                publish(&mut peer, serde_json::Value::Null, Some(row.clone()));
                panel.inspector(&saved).unwrap();
                page.shown.host_instance_id += 1;
                page.tweaks = None;
                page.tweak_confirmation = None;
                row.state = "Connecting".into();
                publish(&mut peer, serde_json::json!(page), Some(row));
                assert_eq!(panel.inspector(&saved), Some((0, "Renamed".into(), crate::rex::SECTIONS.len())));
                show_host(None, None);
                assert!(matches!(next(&mut peer), Ask::Do { what: Do::ShowHost { host: None, .. }, .. }), "a duplicate request was queued");
                window_closed(Page::BackupRestore);
                window_closed(Page::Setup);
                window_closed(Page::Account);
                assert!(saved_account().is_none());
            }
        }
    }

    /// With no client running, the person chooses Open Olo Rex Client. One
    /// starts, and the page fills in once it answers. `otalks`: OTalk's
    /// client opened this window, and the person has used the other since.
    fn a_stopped_page_opens_a_client(otalks: bool) {
        use super::*;
        use crate::{PanelMsg, PanelView, panel::Panel};
        use olo_kit::{WindowOptions, lint};
        use olo_rex_manage::serving;
        use std::{
            io::{BufRead as _, BufReader, Write as _},
            sync::mpsc,
        };

        let mut home = None;
        if lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
            let home = home.insert(test_dir::with_limit("rex-stopped-", 107 - "/rex-0123456789abcdef".len())).path();
            cmd.env_clear()
                .current_dir(home)
                .env("HOME", home)
                .env("TMPDIR", home)
                .env("XDG_RUNTIME_DIR", home)
                .env("PATH", home.join("bin"))
                .env("OLO_SOCKET", home.join("no-display"))
                .env("OLO_LANGUAGE", "en")
                .env("OLO_DATA", std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"));
        })
        .is_some()
        {
            return;
        }
        stand_in::otalk_client();
        let base = olo_rex_manage::socket_path();
        let (starts, client, at) = if otalks {
            stand_in::program("olo-rex", "");
            serving::note_start(serving::Client::Standalone, false).unwrap();
            let folder = olo_xdg::data_dir().join("otalk").canonicalize().unwrap().join("rex/terminal");
            set_profile(Profile::for_endpoint(Some(&folder), &base));
            ("olo-rex|--show", serving::Client::Standalone, Profile::for_endpoint(Some(Profile::standalone()), &base).endpoint(&base))
        } else {
            ("otalk|open|rex|rex://show", serving::Client::Otalk, base)
        };
        // (Tests have made-up pages otherwise, and look for no client.)
        assert!(LIVE.set(Mutex::new(Live::default())).is_ok());

        let (opened, window) = mpsc::channel();
        let _ended = lint::program_that_ends(move |app| {
            crate::set_for_tests(crate::lint::fresh_prefs());
            let panel = Panel::Rex;
            let section = panel.section_called("Ports").unwrap();
            let (w, h) = PanelView::design(panel);
            let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::at(panel, section, Default::default(), cx));
            let messenger = window.messenger();
            olo_kit::message_handler(app, move |_, _| {
                messenger.send(PanelMsg::Redraw);
            });
            opened.send(window).unwrap();
        });
        let window = window.recv_timeout(lint::HANG_GUARD).unwrap();
        fn stopped(cx: &olo_kit::WindowCx) -> bool {
            cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|name| *name == "Olo Rex Client isn’t running"))
        }
        assert!(lint::drawn(&window, |cx| stopped(cx)));
        crate::lint::click(&window, "Button", "Open Olo Rex Client");
        assert_eq!(stand_in::starts(), starts);

        // The client takes the role and then its socket, as both of them do.
        let _role = serving::Role::take(client).unwrap().unwrap();
        let (listener, _name) = serving::listen(&at, false).unwrap().unwrap();
        let (answers, client) = mpsc::channel();
        std::thread::spawn(move || answers.send(listener.accept().unwrap().0));
        let mut client = client.recv_timeout(lint::HANG_GUARD).expect("the page never found the client");
        client.set_read_timeout(Some(lint::HANG_GUARD)).unwrap();
        client.write_all(b"{\"hello\":{\"version\":\"fixture\",\"protocol\":5}}\n").unwrap();
        // (Kept to the end: the page would be stopped again without it.)
        let mut asks = BufReader::new(client).lines().map(|line| serde_json::from_str::<Ask>(&line.unwrap()).unwrap());
        let asked = asks.find(|ask| *ask != Ask::Show(Vec::new()));
        assert_eq!(asked, Some(Ask::Show(vec![Page::Ports])));
        lint::until_drawn(&window, "the page of a client that answers", |_, cx| !stopped(cx));
        window.close();
    }

    #[test]
    fn a_stopped_page_opens_the_persons_client_and_fills_in_once_it_answers() {
        a_stopped_page_opens_a_client(false);
    }

    #[test]
    fn a_window_of_the_otalk_client_goes_on_with_the_client_used_since() {
        a_stopped_page_opens_a_client(true);
    }

    #[test]
    fn an_old_rex_host_reply_cannot_replace_the_requested_account() {
        use super::*;
        let mut profile = None;
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
            let root = profile.insert(test_dir::new("rex-account-")).path();
            cmd.env_clear().current_dir(root).env("OLO_HEADLESS", "1").env("OLO_PREFS_DEMO_REX", "ordinary");
            for var in ["HOME", "TMPDIR", "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
                cmd.env(var, root);
            }
            if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
                cmd.env("LD_LIBRARY_PATH", path);
            }
        })
        .is_some()
        {
            return;
        }
        let windows = made_up_windows().unwrap();
        let restore = live().demo_backup_restore.clone().unwrap();
        // Simulate replies on one connection. No client or watcher is
        // installed, and no window, socket or host operation is opened.
        *live() = Live { epoch: 7, protocol: 4, windows: vec![Page::Account, Page::Carry, Page::BackupRestore], ..Live::default() };
        let select = |host: &str| {
            show_account(host);
            show_carry(host);
            show_backup_restore(host);
        };
        // Two saved connections can use the same display name.
        let reply = |host: &str, name: &str| {
            let mut a = windows.account["plain"].clone();
            a.shown.key = host.into();
            a.shown.name = name.into();
            a.stands.name = name.into();
            a.stands.address = format!("{host}@build.example");
            let mut c = windows.carry["plain"].clone();
            c.key = host.into();
            c.name = name.into();
            let mut r = restore.clone();
            r.host_key = host.into();
            r.host_name = name.into();
            heard(7, Tell::Account(serde_json::to_value(a).unwrap()));
            heard(7, Tell::Carry(serde_json::to_value(c).unwrap()));
            heard(7, Tell::BackupRestore(serde_json::to_value(r).unwrap()));
        };
        let pages = || {
            [
                match account() {
                    Of::Said(a) => a.shown.key,
                    _ => String::new(),
                },
                match carry() {
                    Of::Said(c) => c.key,
                    _ => String::new(),
                },
                match backup_restore() {
                    Of::Said(r) => r.host_key,
                    _ => String::new(),
                },
            ]
        };
        select("alpha");
        reply("alpha", "Build");
        assert_eq!(pages(), ["alpha", "alpha", "alpha"]);
        select("beta");
        assert_eq!(pages(), ["", "", ""]);
        reply("alpha", "Build");
        let waiting = pages();
        reply("beta", "Build");
        assert_eq!(pages(), ["beta", "beta", "beta"]);
        reply("alpha", "Build");
        assert_eq!([waiting, pages()], [["", "", ""], ["beta", "beta", "beta"]], "Account, Agent Settings and Restore must still refer to the requested host");
        reply("beta", "Updated");
        assert!(matches!(account(), Of::Said(a) if a.shown.name == "Updated"));
        assert!(matches!(carry(), Of::Said(c) if c.name == "Updated"));
        assert!(matches!(backup_restore(), Of::Said(r) if r.host_name == "Updated"));
    }

    fn window_in_demo() -> Option<olo_kit::lint::Lint> {
        let mut profile = None;
        olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
            let root = profile.insert(super::test_dir::new("rex-stale-")).path();
            cmd.env_clear()
                .current_dir(root)
                .env("OLO_SOCKET", root.join("no-display"))
                .env("OLO_PREFS_DEMO_REX", "ordinary")
                .env("OLO_LANGUAGE", "en")
                .env("OLO_DATA", std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"));
            for var in ["HOME", "TMPDIR", "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
                cmd.env(var, root);
            }
        })
        .is_none()
        .then(|| {
            let lint = olo_kit::lint::Lint::new();
            crate::set_for_tests(crate::lint::fresh_prefs());
            assert_eq!(super::live().demo, Some(true));
            assert!(super::live().client.is_none());
            lint
        })
    }

    #[test]
    fn tweaks_names_the_root_login_while_waiting_for_an_ssh_key() {
        use crate::{PanelMsg, PanelView, panel::Panel};
        use olo_kit::{View, WindowOptions};

        let Some(mut lint) = window_in_demo() else { return };
        let settings = {
            let mut prefs = crate::prefs();
            let settings = prefs.settings.as_mut().unwrap();
            settings.rex.hosts.push(olo_protocol::RexHost { id: "dev-box".into(), label: "dev-box".into(), endpoint: "ssh://you@dev-box.example".into(), ..Default::default() });
            settings.clone()
        };
        {
            let mut state = super::live();
            let tweaks = state.demo_hosts.get_mut("dev-box").unwrap().tweaks.as_mut().unwrap();
            tweaks.server = None;
            tweaks.stage = olo_rex_panels::records::Stage::Looking;
        }
        let panel = Panel::Rex;
        let (w, h) = PanelView::design(panel);
        let options = WindowOptions::new(panel.window_title(), w, h).fits_content();
        let nodes = lint.tree_after(
            &options,
            move |cx| PanelView::new(panel, settings.clone(), cx),
            |view, cx| {
                View::message(view, PanelMsg::Show { tab: Some("host:dev-box:tweaks".into()), group: None, name: None }, cx);
            },
        );
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Signing in as root@dev-box.example… Nothing is changed until you choose something to do.") && !n.offscreen), "{nodes:?}");
    }

    #[test]
    fn only_an_olo_agent_offers_to_open_passwords_for_a_missing_root_key() {
        use super::*;
        use crate::{rex_server, rex_windows};
        use olo_kit::lint;

        let Some(_lint) = window_in_demo() else { return };
        // Earlier Rex replies omitted the agent. When both prompts are
        // open, the agent for one login needn't be the other's.
        let stage = |olo: Option<bool>| {
            let mut stage = serde_json::json!({"root_key":{"keys":[], "steps":[], "chosen":0}});
            if let Some(olo) = olo {
                stage["root_key"]["olo_agent"] = olo.into();
            }
            stage
        };
        for (adding, managing) in [(None, None), (Some(false), Some(true)), (Some(true), Some(false))] {
            {
                let mut state = live();
                state.demo_windows.pages.setup.get_mut("nokeys").unwrap().stage = serde_json::from_value(stage(adding)).unwrap();
                state.demo_server.as_mut().unwrap().stage = serde_json::from_value(stage(managing)).unwrap();
            }
            made_up_state(Page::Setup, "nokeys");
            let setup = olo_kit::open_window(rex_windows::add_host_options(), rex_windows::AddHostWindow::made_up);
            let server = olo_kit::open_window(rex_server::options(), |cx| rex_server::ServerWindow::of("dev-box", cx));
            lint::settle(&setup);
            lint::settle(&server);
            let Of::Said(managed) = super::server() else { panic!("missing server page") };
            assert_eq!(server_offers_passwords(server.id(), &managed.target), managing == Some(true));
            assert!(!server_offers_passwords(setup.id(), &managed.target));
            for (nodes, olo) in [(lint::nodes(&setup), adding), (lint::nodes(&server), managing)] {
                let button = |label: &str| nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(label) && n.enabled && !n.offscreen);
                assert!(button("Try Again"), "{nodes:?}");
                assert_eq!(button("Open Passwords"), olo == Some(true), "{nodes:?}");
                assert_eq!(nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("Olo Passwords"))), olo == Some(true), "{nodes:?}");
            }
            setup.close();
            server.close();
        }
    }

    #[test]
    fn a_stale_window_click_cannot_change_another_hosts_agent_settings() {
        use super::*;
        use crate::rex_windows::{CarryMsg, CarryWindow, carry_options};
        use olo_kit::{lint, point, px};

        let Some(_lint) = window_in_demo() else { return };
        let window = olo_kit::open_window(carry_options(), |cx| CarryWindow::of("dev-box", cx));
        let click = |switch| {
            lint::drawn(&window, move |cx| {
                let nodes = olo_kit::agent::tree(cx).nodes;
                let tab = nodes.iter().find(|n| n.role == "Tab" && n.name.as_deref().is_some_and(|name| name.starts_with("Remembered"))).expect("the Remembered tab");
                if switch {
                    // The page changed after the last draw, before this
                    // click on the previous host's tab reached the view.
                    live().demo_windows.pages.carry.get_mut("plain").unwrap().key = "build".into();
                    show_carry("build");
                }
                cx.click_at(point(px(tab.x + tab.width / 2.0), px(tab.y + tab.height / 2.0)));
            });
            lint::settle(&window);
            let Of::Said(shown) = carry() else { panic!("missing Agent Settings") };
            assert_eq!(shown.key, "build");
            shown.tab
        };
        let stale = click(true);
        window.messenger().send(CarryMsg::Changed);
        lint::settle(&window);
        let fresh = click(false);
        assert_eq!([stale, fresh], [0, 1], "the previous host's click changed the new host's tab");
    }

    #[test]
    fn applying_agent_settings_stays_with_the_host_that_was_compared() {
        use super::*;
        use crate::rex_windows::{CarryMsg, CarryWindow, carry_options};
        use olo_kit::{lint, point, px};

        let Some((_lint, client, mut next)) = private_rex_window() else { return };
        made_up_state(Page::Carry, "plain");
        let window = olo_kit::open_window(carry_options(), |cx| CarryWindow::of("dev-box", cx));
        lint::settle(&window);
        let Of::Said(page) = carry() else { panic!("expected Agent Settings") };
        let epoch = {
            let mut live = live();
            assert_eq!(live.demo.take(), Some(true));
            live.client = Some(client);
            live.epoch
        };
        let snapshot = |instance| {
            let mut shown = page.clone();
            shown.host_instance_id = instance;
            Tell::Carry(serde_json::to_value(shown).unwrap())
        };
        let press = |label: &'static str, replacement: Option<(u64, Tell)>| {
            window.messenger().send(CarryMsg::Changed);
            let nodes = settled_nodes(&window);
            let button = nodes.iter().find(|n| n.role == "Button" && n.enabled && !n.offscreen && n.name.as_deref() == Some(label)).expect(label);
            let at = point(px(button.x + button.width / 2.), px(button.y + button.height / 2.));
            lint::drawn(&window, move |cx| {
                cx.click_at(at);
                // The click waits for this turn of the window's looper to end.
                if let Some((epoch, page)) = replacement {
                    live().epoch = epoch;
                    heard(epoch, page);
                }
            });
            lint::settle(&window);
        };
        let mut expect = |instance, action| {
            let Ask::Do { id, what: Do::Carry(value) } = next() else { panic!("expected a Carry action") };
            assert_eq!(serde_json::from_value::<CarryAction>(value).unwrap(), CarryAction { target: "dev-box".into(), host_instance_id: instance, action });
            id
        };

        heard(epoch, snapshot(41));
        press("Apply", None);
        let previous = expect(41, CarryAsk::Apply);
        press("Apply", Some((epoch, snapshot(42))));
        heard(epoch, Tell::Failed { id: previous, title: "Old comparison".into(), why: None });
        assert_eq!(said(Page::Carry), None);
        heard(epoch, snapshot(41));
        // A stale Apply would reach the private peer before Check Again.
        press("Check Again", None);
        expect(42, CarryAsk::Check);
        press("Apply", None);
        expect(42, CarryAsk::Apply);

        // A new Rex process can reuse both the saved key and instance.
        press("Apply", Some((epoch + 1, snapshot(42))));
        press("Check Again", None);
        expect(42, CarryAsk::Check);
        window.close();
    }

    #[test]
    fn a_refused_switch_keeps_the_active_write_and_retries_only_the_comparison() {
        use super::*;
        use crate::rex_windows::{CarryMsg, CarryWindow, carry_options};
        use olo_kit::{lint, point, px};

        let Some((_lint, client, mut next)) = private_rex_window() else { return };
        made_up_state(Page::Carry, "plain");
        let window = olo_kit::open_window(carry_options(), |cx| CarryWindow::of("dev-box", cx));
        lint::settle(&window);
        let Of::Said(page) = carry() else { panic!("expected Agent Settings") };
        let epoch = {
            let mut live = live();
            assert_eq!(live.demo.take(), Some(true));
            live.client = Some(client);
            live.protocol = 4;
            live.epoch
        };
        let controls = || {
            window.messenger().send(CarryMsg::Changed);
            settled_nodes(&window)
        };
        let publish = |key: &str, applying| {
            let mut shown = page.clone();
            shown.host_instance_id = if key == "dev-box" { 41 } else { 42 };
            shown.key = key.into();
            shown.name = key.into();
            shown.applying = applying;
            heard(epoch, Tell::Carry(serde_json::to_value(shown).unwrap()));
        };
        // Click Apply and switch immediately, before Rex acknowledges
        // either command or reports that it started writing.
        publish("dev-box", false);
        let nodes = controls();
        let apply = nodes.iter().find(|n| n.role == "Button" && n.enabled && !n.offscreen && n.name.as_deref() == Some("Apply")).expect("Apply");
        let at = point(px(apply.x + apply.width / 2.), px(apply.y + apply.height / 2.));
        lint::drawn(&window, move |cx| cx.click_at(at));
        lint::settle(&window);
        show_carry("build");
        let Ask::Do { id: write, what: Do::Carry(value) } = next() else { panic!("expected Apply") };
        assert_eq!(serde_json::from_value::<CarryAction>(value).unwrap(), CarryAction { target: "dev-box".into(), host_instance_id: 41, action: CarryAsk::Apply });
        let mut comparison = |key: &str| {
            let Ask::Do { id, what: Do::ShowCarry { host } } = next() else { panic!("expected a comparison, never another Apply") };
            assert_eq!(host.as_deref(), Some(key));
            id
        };
        let request = comparison("build");
        // A queued click from the old page cannot send a second Apply.
        carry_ask(&CarryTarget { key: "dev-box".into(), host_instance_id: 41, epoch }, CarryAsk::Apply);
        heard(epoch, Tell::Done { id: write });
        let wait = "Applying… Wait for it to finish, then try again.";
        heard(epoch, Tell::Failed { id: request, title: "Agent Settings on “dev-box”".into(), why: Some(wait.into()) });
        publish("dev-box", true);
        let nodes = controls();
        assert_eq!(nodes.iter().filter(|n| !n.offscreen && n.name.as_deref() == Some("Applying settings…")).count(), 1);
        assert!(nodes.iter().any(|n| !n.offscreen && n.name.as_deref().is_some_and(|name| name.starts_with("Compare settings on “"))));
        assert!(nodes.iter().any(|n| n.role == "Button" && !n.enabled && !n.offscreen && n.name.as_deref() == Some("Try Again")));

        publish("dev-box", false);
        let nodes = controls();
        assert!(!nodes.iter().any(|n| n.name.as_deref() == Some(wait)));
        let retry = nodes.iter().find(|n| n.role == "Button" && n.enabled && !n.offscreen && n.name.as_deref() == Some("Try Again")).expect("retry after Apply");
        let at = point(px(retry.x + retry.width / 2.), px(retry.y + retry.height / 2.));
        lint::drawn(&window, move |cx| cx.click_at(at));
        lint::settle(&window);
        let retry = comparison("build");
        publish("build", false);
        heard(epoch, Tell::Done { id: retry });
        assert!(matches!(carry(), Of::Said(p) if p.key == "build"));
        assert!(!controls().iter().any(|n| n.name.as_deref() == Some("Try Again")));

        // A write can finish before Rex receives the request. Accept
        // either reply order without leaving the old settings on screen.
        for (key, next_host, page_first) in [("build", "dev-box", false), ("dev-box", "build", true)] {
            publish(key, true);
            show_carry(next_host);
            let id = comparison(next_host);
            if page_first {
                publish(next_host, false);
            }
            heard(epoch, Tell::Done { id });
            if !page_first {
                publish(next_host, false);
            }
            assert!(matches!(carry(), Of::Said(p) if p.key == next_host));
        }

        // Another client can already be applying when this window opens.
        show_carry("first");
        let superseded = comparison("first");
        show_carry("second");
        let current = comparison("second");
        heard(epoch, Tell::Failed { id: current, title: "Server busy".into(), why: None });
        heard(epoch, Tell::Failed { id: superseded, title: "Earlier request".into(), why: None });
        let nodes = controls();
        assert!(nodes.iter().any(|n| !n.offscreen && n.name.as_deref() == Some("Server busy")));
        assert!(nodes.iter().any(|n| n.role == "Button" && n.enabled && !n.offscreen && n.name.as_deref() == Some("Try Again")));
        let button = nodes.iter().find(|n| n.role == "Button" && n.enabled && n.name.as_deref() == Some("Check Again")).expect("the previous comparison remains usable");
        let at = point(px(button.x + button.width / 2.), px(button.y + button.height / 2.));
        lint::drawn(&window, move |cx| cx.click_at(at));
        lint::settle(&window);
        let Ask::Do { what: Do::Carry(value), .. } = next() else { panic!("expected Check Again") };
        assert_eq!(serde_json::from_value::<CarryAction>(value).unwrap(), CarryAction { target: "build".into(), host_instance_id: 42, action: CarryAsk::Check });
        window.close();
    }

    fn answer_restore(window: &olo_kit::WindowHandle<crate::rex_windows::BackupRestoreWindow>, label: &'static str) {
        use olo_kit::{lint, point, px};

        let pressed = olo_kit::ask_windows_with(std::time::Duration::from_secs(5), move |cx, tx| {
            cx.flush_then(move |cx| {
                let nodes = olo_kit::agent::tree(cx).nodes;
                if nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Keep Both"))
                    && let Some(b) = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(label))
                {
                    cx.click_at(point(px(b.x + b.width / 2.0), px(b.y + b.height / 2.0)));
                    let _ = tx.send(());
                }
            });
        });
        assert_eq!(pressed.len(), 1, "expected one Restore alert");
        lint::settle(window);
    }

    #[test]
    fn a_stale_window_answer_cannot_dismiss_another_hosts_restore_question() {
        use super::*;
        use crate::rex_windows::{BackupRestoreMsg, BackupRestoreWindow, backup_restore_options};
        use olo_kit::lint;
        use olo_rex_panels::records::RestoreConfirm;

        let Some(_lint) = window_in_demo() else { return };
        {
            let mut l = live();
            let page = l.demo_backup_restore.as_mut().unwrap();
            page.confirm_replace = Some(RestoreConfirm { question: "first".into(), snapshot_id: page.selected_snapshot.clone().unwrap(), existing: vec!["notes.md".into()], ..Default::default() });
        }
        let window = olo_kit::open_window(backup_restore_options(), |cx| BackupRestoreWindow::of("dev-box", cx));
        lint::settle(&window);
        let cancel = || {
            answer_restore(&window, "Cancel");
            let Of::Said(page) = backup_restore() else { panic!("missing Restore page") };
            assert_eq!(page.host_key, "build");
            page.confirm_replace.is_some()
        };
        // Both hosts have a file with this name and the same display name.
        // Only their keys differ. The old alert still belongs to dev-box.
        live().demo_backup_restore.as_mut().unwrap().host_key = "build".into();
        show_backup_restore("build");
        assert!(cancel(), "the old alert answered the new host's question");
        window.messenger().send(BackupRestoreMsg::Changed);
        lint::settle(&window);
        live().demo_backup_restore.as_mut().unwrap().confirm_replace.as_mut().unwrap().question = "second".into();
        show_backup_restore("build");
        assert!(cancel(), "the old alert answered a later question on the same host");
        window.messenger().send(BackupRestoreMsg::Changed);
        lint::settle(&window);
        assert!(!cancel(), "Cancel ignored the current host's question");
    }

    #[test]
    fn restore_answers_stay_with_the_reviewed_host_even_when_the_question_repeats() {
        use super::*;
        use crate::rex_windows::{BackupRestoreMsg, BackupRestoreWindow, backup_restore_options};
        use olo_kit::lint;
        use olo_rex_panels::records::RestoreConfirm;

        let Some((_lint, client, mut next)) = private_rex_window() else { return };
        {
            let mut live = live();
            let page = live.demo_backup_restore.as_mut().unwrap();
            page.confirm_replace = Some(RestoreConfirm { question: "1".into(), snapshot_id: page.selected_snapshot.clone().unwrap(), existing: vec!["notes.md".into()], ..Default::default() });
        }
        let window = olo_kit::open_window(backup_restore_options(), |cx| BackupRestoreWindow::of("dev-box", cx));
        let changed = || {
            window.messenger().send(BackupRestoreMsg::Changed);
            lint::settle(&window);
        };
        changed();
        let Of::Said(page) = backup_restore() else { panic!("expected Restore") };
        let epoch = {
            let mut live = live();
            assert_eq!(live.demo.take(), Some(true));
            live.client = Some(client);
            live.epoch
        };
        let snapshot = |instance| {
            let mut shown = page.clone();
            shown.host_instance_id = instance;
            Tell::BackupRestore(serde_json::to_value(shown).unwrap())
        };
        let mut expect = |instance, action| {
            let Ask::Do { id, what: Do::BackupRestore(value) } = next() else { panic!("expected Restore") };
            assert_eq!(value["target"].get("host_instance_id").is_some(), instance != 0);
            let reply: PageAction<RestoreTarget, BackupRestoreDo> = serde_json::from_value(value).unwrap();
            assert_eq!(reply.target, RestoreTarget { host_instance_id: instance, ..page.target() });
            assert_eq!(reply.action, action);
            id
        };
        let answered = |epoch, feedback| {
            // A redraw before the new page arrives must not repeat the alert.
            heard(epoch, feedback);
            changed();
            let prompts = olo_kit::ask_windows_with(std::time::Duration::from_secs(5), |cx, tx| {
                cx.flush_then(move |cx| {
                    if olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Keep Both")) {
                        let _ = tx.send(());
                    }
                });
            });
            assert!(prompts.is_empty(), "the answered question reopened before Rex cleared it");
        };

        // A peer that omits the instance still gets its original target.
        heard(epoch, snapshot(0));
        answer_restore(&window, "Cancel");
        answered(epoch, Tell::Done { id: expect(0, BackupRestoreDo::CancelConfirm) });
        assert!(backup_restore_do(epoch, &page.target(), &BackupRestoreDo::Up));
        expect(0, BackupRestoreDo::Up);

        // Only the server behind the key changes. Even the question ID
        // and the names of the files being replaced are identical.
        heard(epoch, snapshot(41));
        changed();
        heard(epoch, snapshot(42));
        answer_restore(&window, "Cancel");
        heard(epoch, snapshot(41));
        changed();

        // Rex can restart and reuse the host instance and question ID.
        live().epoch = epoch + 1;
        heard(epoch + 1, snapshot(42));
        answer_restore(&window, "Cancel");
        changed();
        // The host began another restore while the question was open.
        // Rex rejects this answer but the watch still shows the same target.
        let mut busy = page.clone();
        busy.host_instance_id = 42;
        busy.restoring = true;
        heard(epoch + 1, Tell::BackupRestore(serde_json::to_value(&busy).unwrap()));
        answer_restore(&window, "Keep Both");
        let id = expect(42, BackupRestoreDo::ConfirmRestore { keep_both: true });
        answered(epoch + 1, Tell::Failed { id, title: "Busy".into(), why: None });
        assert!(!backup_restore_do(epoch + 1, &busy.target(), &BackupRestoreDo::ConfirmRestore { keep_both: false }));
        assert!(backup_restore_do(epoch + 1, &busy.target(), &BackupRestoreDo::Stop));
        expect(42, BackupRestoreDo::Stop);

        // Removing the host retires this window's selection. Even a
        // replacement using the same key requires an explicit choice.
        heard(epoch + 1, Tell::BackupRestore(serde_json::Value::Null));
        heard(epoch + 1, snapshot(43));
        changed();
        assert!(settled_nodes(&window).iter().any(|n| !n.offscreen && n.name.as_deref() == Some("The host or its connection changed. Choose the host again.")));
        live().protocol = 4;
        show_backup_restore(&page.host_key);
        assert!(matches!(next(), Ask::Do { what: Do::ShowBackupRestore { host: Some(host) }, .. } if host == page.host_key));
        heard(epoch + 1, snapshot(43));
        changed();
        answer_restore(&window, "Cancel");
        let Ask::Do { what: Do::BackupRestore(value), .. } = next() else { panic!("expected a fresh Cancel") };
        let reply: PageAction<RestoreTarget, BackupRestoreDo> = serde_json::from_value(value).unwrap();
        assert_eq!(reply.target.host_instance_id, 43);
        assert_eq!(reply.action, BackupRestoreDo::CancelConfirm);
        window.close();
    }

    fn private_rex_window() -> Option<(olo_kit::lint::Lint, super::Client, impl FnMut() -> super::Ask)> {
        use super::*;
        use olo_kit::lint;
        use std::{io::BufRead, os::unix::net::UnixListener};

        let mut profile = None;
        if lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
            let root = profile.insert(test_dir::with_limit("rex-form-", 107 - "/save.sock".len())).path();
            cmd.env_clear()
                .current_dir(root)
                .env("HOME", root)
                .env("TMPDIR", root)
                .env("XDG_RUNTIME_DIR", root)
                .env("OLO_SOCKET", root.join("no-display"))
                .env("OLO_REX_MANAGE_SOCK", root.join("no-rex"))
                .env("OLO_PREFS_DEMO_REX", "ordinary")
                .env("OLO_LANGUAGE", "en")
                .env("OLO_DATA", std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"));
        })
        .is_some()
        {
            return None;
        }
        let lint = lint::Lint::new();
        crate::set_for_tests(crate::lint::fresh_prefs());
        let path = std::env::current_dir().unwrap().join("save.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let client = Client::connect_at(&path, |_| {}, || {}).unwrap();
        let (peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let mut asks = std::io::BufReader::new(peer).lines();
        Some((lint, client, move || serde_json::from_str(&asks.next().unwrap().unwrap()).unwrap()))
    }

    // A wrapped refusal can make the dialog taller. Read its controls
    // after the headless display has applied that size.
    fn settled_nodes<V: olo_kit::View>(window: &olo_kit::WindowHandle<V>) -> Vec<olo_kit_base::commands::UiNode> {
        olo_kit::lint::settle(window);
        olo_kit::lint::nodes(window)
    }

    #[test]
    fn a_screen_retry_belongs_to_the_page_and_connection_that_drew_it() {
        use super::*;
        use olo_rex_panels::host_panel::HostRequest;

        let Some((_lint, client, mut next)) = private_rex_window() else { return };
        let mut page = made_up_pages().0.unwrap().remove("dev-box").unwrap();
        let key = "host.screens:desk%2Fbuild:team";
        page.shown.key = key.into();
        page.shown.host_instance_id = 18;
        page.bound_controls = true;
        page.shown.screen_operation = 42;
        let epoch = {
            let mut live = live();
            live.demo = None;
            live.client = Some(client);
            live.host_asked = Some(key.into());
            live.host = Of::Said(Box::new(page.clone()));
            live.epoch += 1;
            live.epoch
        };
        for (host, instance, connection) in [("other", 18, epoch), (key, 17, epoch), (key, 18, epoch - 1)] {
            host_control(host, instance, connection, 42, &HostDo::ScreensCancel);
        }
        host_control(key, 18, epoch, 41, &HostDo::ScreensCancel);
        host_control(key, 18, epoch, 42, &HostDo::ScreensDefault(true));
        let Ask::Do { what: Do::Host(request), .. } = next() else { panic!("expected a screen setting") };
        let request: HostRequest = serde_json::from_value(request).unwrap();
        assert_eq!((request.host_key.as_str(), request.host_instance_id, request.action), (key, 18, HostDo::ScreensDefault(true)));

        // An older Rex still understands the original setting.
        page.bound_controls = false;
        live().host = Of::Said(Box::new(page));
        host_control(key, 18, epoch, 0, &HostDo::ScreensDefault(false));
        let Ask::Do { what: Do::Host(request), .. } = next() else { panic!("expected the older setting") };
        assert_eq!(serde_json::from_value::<HostDo>(request).unwrap(), HostDo::ScreensDefault(false));
    }

    fn screen_window(client: super::Client) -> (u64, super::HostPage, olo_kit::WindowHandle<crate::PanelView>) {
        use super::*;
        use crate::{PanelView, panel::Panel};
        use olo_kit::WindowOptions;

        let key = "dev-box";
        let mut page = made_up_pages().0.unwrap().remove(key).unwrap();
        page.shown.host_instance_id = 18;
        page.bound_controls = true;
        let mut prefs = crate::lint::fresh_prefs();
        let settings = prefs.settings.as_mut().unwrap();
        settings.rex.hosts.push(olo_protocol::RexHost { id: key.into(), label: "Desk".into(), endpoint: "ssh://desk.example".into(), ..Default::default() });
        let settings = settings.clone();
        crate::set_for_tests(prefs);
        let epoch = {
            let mut live = live();
            live.demo = None;
            live.client = Some(client);
            live.shows = vec![Page::Hosts, Page::Host];
            live.host_asked = Some(key.into());
            live.host = Of::Said(Box::new(page.clone()));
            live.epoch
        };
        let panel = Panel::Rex;
        let section = panel.section_called("Hosts").unwrap();
        let (w, h) = PanelView::design(panel);
        let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| {
            let mut view = PanelView::at(panel, section, settings, cx);
            let crate::panel::State::Rex(st) = &mut view.state else { unreachable!() };
            st.selected = crate::rex::Selection::Host(key.into());
            st.open(5);
            view
        });
        (epoch, page, window)
    }

    #[test]
    fn an_older_screen_location_failure_cannot_start_a_tools_update() {
        use super::*;
        use olo_kit::{lint, point, px};

        let Some((_lint, client, mut next)) = private_rex_window() else { return };
        let (epoch, mut page, window) = screen_window(client);
        let show = |page: &HostPage| {
            heard(epoch, Tell::Host(serde_json::to_value(page).unwrap()));
            window.update(|_, cx| cx.notify());
            settled_nodes(&window)
        };
        let click = |label: &str, late: Option<HostPage>| {
            let nodes = settled_nodes(&window);
            let button = nodes.iter().find(|n| n.role == "Button" && n.enabled && !n.offscreen && n.name.as_deref() == Some(label)).unwrap_or_else(|| panic!("missing {label}"));
            let at = point(px(button.x + button.width / 2.), px(button.y + button.height / 2.));
            let queued = lint::drawn(&window, move |cx| {
                let queued = cx.headless_click(at);
                if let Some(page) = late {
                    heard(epoch, Tell::Host(serde_json::to_value(page).unwrap()));
                }
                queued
            });
            queued.recv_timeout(lint::DRAWN_GUARD).unwrap();
        };
        let mut action = || {
            let Ask::Do { what: Do::Host(value), .. } = next() else { panic!("expected a host action") };
            value
        };

        const WHY: &str = "This host isn’t reached over SSH.";
        let update = HostDo::Change(HostThing::Screens, HostOp::Update);
        page.shown.failed.push((HostThing::Screens, HostOp::Update, WHY.into()));
        page.stands.screens.as_mut().unwrap().committed = None;
        // A current Rex distinguishes the update from a location retry.
        show(&page);
        click("Try Again", None);
        assert_eq!(serde_json::from_value::<olo_rex_panels::host_panel::HostRequest>(action()).unwrap().action, update);

        // A report with the old ambiguous entry arrives before the queued
        // click runs. Leave the reason visible without guessing a retry.
        page.bound_controls = false;
        click("Try Again", Some(page.clone()));
        let nodes = show(&page);
        assert!(nodes.iter().any(|node| !node.offscreen && node.name.as_deref() == Some(WHY)));
        assert!(!nodes.iter().any(|node| matches!(node.name.as_deref(), Some("Try Again" | "Couldn’t update" | "Update"))));

        // A release with a separate location result still accepts the
        // original button command. This must be the first request received.
        page.shown.screens_default_failed = Some((true, WHY.into()));
        show(&page);
        click("Try Again", None);
        assert_eq!(serde_json::from_value::<HostDo>(action()).unwrap(), HostDo::ScreensDefault(true));

        // A newer bundle is available. It can be requested explicitly.
        page.shown.screens_default_failed = None;
        page.stands.this_olo = Some((2, "new".into()));
        page.stands.screens.as_mut().unwrap().committed = Some(1);
        show(&page);
        click("Update", None);
        assert_eq!(serde_json::from_value::<HostDo>(action()).unwrap(), update);
        window.close();
    }

    #[test]
    fn a_refused_host_control_stays_with_the_host_that_sent_it() {
        use super::*;

        let Some((_lint, client, mut next)) = private_rex_window() else { return };
        let (epoch, mut page, window) = screen_window(client);
        let key = "dev-box";
        const REFUSAL: &str = "The host or its connection changed. Choose the host again.";
        let visible = || {
            window.update(|_, cx| cx.notify());
            settled_nodes(&window).iter().filter(|n| !n.offscreen && n.name.as_deref() == Some(REFUSAL)).count()
        };
        let mut submit = || {
            host_control(key, 18, epoch, 0, &HostDo::ScreensDefault(true));
            let Ask::Do { id, what: Do::Host(_) } = next() else { panic!("expected a host setting") };
            id
        };
        let refuse = |id| heard(epoch, Tell::Failed { id, title: REFUSAL.into(), why: None });
        let refresh = |page: &HostPage| heard(epoch, Tell::Host(serde_json::to_value(page).unwrap()));
        assert_eq!(visible(), 0);
        let first = submit();
        refuse(first);
        refresh(&page);
        assert_eq!(visible(), 1, "a status update hid the refusal");

        let retry = submit();
        heard(epoch, Tell::Done { id: retry });
        refuse(first);
        assert_eq!(visible(), 0, "a late reply displaced the retry");

        let old = submit();
        refuse(old);
        assert_eq!(visible(), 1);
        page.shown.host_instance_id += 1;
        refresh(&page);
        refuse(old);
        assert_eq!(visible(), 0, "the replacement inherited the old reply");
        window.close();
    }

    #[test]
    fn a_setup_refusal_stays_with_the_requested_account() {
        use super::*;
        use crate::rex_windows::{AccountMsg, AccountWindow, account_options};
        use olo_kit::{lint, point, px};

        let Some((_lint, client, mut next)) = private_rex_window() else { return };
        made_up_state(Page::Account, "new");
        let window = olo_kit::open_window(account_options(), |cx| AccountWindow::of("dev-box", cx));
        let setup = || {
            let nodes = settled_nodes(&window);
            let button = nodes.iter().find(|n| n.role == "Button" && n.enabled && !n.offscreen && n.name.as_deref().is_some_and(|s| s.starts_with("Set Up "))).expect("Set Up");
            point(px(button.x + button.width / 2.), px(button.y + button.height / 2.))
        };
        let at = setup();
        let Of::Said(mut page) = account() else { panic!("expected the demo account") };
        let epoch = {
            let mut live = live();
            assert_eq!(live.demo.take(), Some(true));
            live.client = Some(client);
            live.epoch
        };
        let mut submit = || {
            lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            let Ask::Do { id, what: Do::Account(value) } = next() else { panic!("expected Account") };
            assert!(matches!(serde_json::from_value(value), Ok(AccountDo::RunOn { host, host_instance_id: 0, items }) if host == "dev-box" && !items.is_empty()));
            id
        };
        let visible = |message: &'static str| {
            window.messenger().send(AccountMsg::Changed);
            settled_nodes(&window).iter().any(|n| !n.offscreen && n.name.as_deref() == Some(message))
        };
        const CHANGED: &str = "The host or its connection changed. Choose the host again.";
        let first = submit();
        heard(epoch, Tell::Failed { id: first, title: CHANGED.into(), why: None });
        heard(epoch, Tell::Account(serde_json::to_value(&page).unwrap()));
        assert!(visible(CHANGED));
        assert_eq!(setup(), at, "a refusal moved Set Up under the pointer");
        let retry = submit();
        assert!(!visible(CHANGED));
        heard(epoch, Tell::Failed { id: retry, title: "not understood".into(), why: Some("unknown variant".into()) });
        heard(epoch, Tell::Failed { id: first, title: CHANGED.into(), why: None });
        const OTHER_RELEASE: &str = "Olo Rex Client and Preferences are of different releases. Quit both and open them again.";
        assert!(visible(OTHER_RELEASE));

        let pending = submit();
        let nodes = settled_nodes(&window);
        let check = nodes.iter().find(|n| n.role == "Button" && n.enabled && n.name.as_deref() == Some("Check Again")).unwrap();
        let point = point(px(check.x + check.width / 2.), px(check.y + check.height / 2.));
        // The old buttons are still on screen when a second account
        // with the same display name arrives. Queue Check before redraw.
        let queued = lint::drawn(&window, move |cx| {
            let queued = cx.headless_click(point);
            show_account("other");
            page.shown.key = "other".into();
            heard(epoch, Tell::Account(serde_json::to_value(page).unwrap()));
            queued
        });
        queued.recv_timeout(lint::DRAWN_GUARD).unwrap();
        heard(epoch, Tell::Failed { id: pending, title: CHANGED.into(), why: None });
        assert!(!visible(CHANGED) && !visible(OTHER_RELEASE));

        // Neither the old Check nor a Clone from the old page may
        // consume the new account's next reply.
        repos_ask(&ReposAsk::CloneOn { host: "dev-box".into(), host_instance_id: 0 }, epoch);
        let at = setup();
        lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        let Ask::Do { id, what: Do::Account(value) } = next() else { panic!("expected Set Up on the second host") };
        assert!(matches!(serde_json::from_value(value), Ok(AccountDo::RunOn { host, .. }) if host == "other"));
        heard(epoch, Tell::Failed { id, title: CHANGED.into(), why: None });
        assert!(visible(CHANGED));
        window.close();
    }

    #[test]
    fn a_replaced_account_keeps_its_own_stop_and_clone_replies() {
        use super::*;
        use crate::rex_windows::{AccountMsg, AccountWindow, account_options};
        use olo_kit::{lint, point, px};
        use olo_rex_panels::account_panel::AccountAction;

        let Some((_lint, client, mut next)) = private_rex_window() else { return };
        set_profile(olo_rex_manage::Profile::Otalk(71));
        made_up_state(Page::Account, "doing");
        let window = olo_kit::open_window(account_options(), |cx| AccountWindow::of("dev-box", cx));
        lint::settle(&window);
        let Of::Said(page) = account() else { panic!("expected the demo account") };
        let epoch = {
            let mut live = live();
            assert_eq!(live.demo.take(), Some(true));
            live.client = Some(client);
            live.epoch
        };
        let snapshot = |instance| {
            let mut shown = page.clone();
            shown.shown.host_instance_id = instance;
            Tell::Account(serde_json::to_value(shown).unwrap())
        };
        let controls = || {
            window.messenger().send(AccountMsg::Changed);
            settled_nodes(&window)
        };
        let stop = || {
            let nodes = controls();
            let button = nodes.iter().find(|n| n.role == "Button" && n.enabled && !n.offscreen && n.name.as_deref() == Some("Stop")).expect("Stop");
            point(px(button.x + button.width / 2.), px(button.y + button.height / 2.))
        };
        let mut submit = |instance, epoch| {
            let at = stop();
            lint::drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            let Ask::Do { id, what: Do::Account(value) } = next() else { panic!("expected Stop") };
            let action = AccountDo::OnHost { host: "dev-box".into(), host_instance_id: instance, action: AccountAction::Stop };
            assert_eq!(serde_json::from_value::<AccountDo>(value).unwrap(), action);
            repos_ask(&ReposAsk::CloneOn { host: "dev-box".into(), host_instance_id: instance }, epoch);
            let Ask::Do { id: clone, what: Do::Repos(value) } = next() else { panic!("expected Clone") };
            assert_eq!(serde_json::from_value::<ReposAsk>(value).unwrap(), ReposAsk::CloneOn { host: "dev-box".into(), host_instance_id: instance });
            (id, clone)
        };

        heard(epoch, snapshot(41));
        let (old_stop, old_clone) = submit(41, epoch);
        // The same saved key now points to a replacement. Deliver its
        // page while a click on the old Stop is still queued.
        let at = stop();
        let replacement = snapshot(42);
        let queued = lint::drawn(&window, move |cx| {
            let queued = cx.headless_click(at);
            heard(epoch, replacement);
            queued
        });
        queued.recv_timeout(lint::DRAWN_GUARD).unwrap();
        repos_ask(&ReposAsk::CloneOn { host: "dev-box".into(), host_instance_id: 41 }, epoch);
        let refuse = |id, message: &str| heard(epoch, Tell::Failed { id, title: message.into(), why: None });
        refuse(old_stop, "Old stop");
        refuse(old_clone, "Old clone");
        assert!(!controls().iter().any(|n| n.name.as_deref() == Some("Old stop")));
        assert_eq!(said(Page::Repos), None);

        // The first requests to reach Rex since replacement must both
        // name the new instance. A late page cannot erase its feedback.
        let (current, clone) = submit(42, epoch);
        refuse(current, "Current stop");
        refuse(clone, "Current clone");
        heard(epoch, snapshot(42));
        heard(epoch, snapshot(41));
        assert!(controls().iter().any(|n| !n.offscreen && n.name.as_deref() == Some("Current stop")));
        assert_eq!(said(Page::Repos), Some(Said::Problem("Current clone".into(), None)));

        // A fast restart can reuse the same saved key and instance.
        // Keep the private peer and simulate the new connection's first page.
        let at = stop();
        let reopened = snapshot(42);
        let queued = lint::drawn(&window, move |cx| {
            let queued = cx.headless_click(at);
            live().epoch += 1;
            heard(epoch + 1, reopened);
            queued
        });
        queued.recv_timeout(lint::DRAWN_GUARD).unwrap();
        repos_ask(&ReposAsk::CloneOn { host: "dev-box".into(), host_instance_id: 42 }, epoch);
        // A stale Stop or Clone would be ahead of this fresh Check.
        let check = AccountDo::OnHost { host: "dev-box".into(), host_instance_id: 42, action: AccountAction::Check };
        account_do(&check, epoch + 1);
        let Ask::Do { what: Do::Account(value), .. } = next() else { panic!("expected a fresh Check") };
        assert_eq!(serde_json::from_value::<AccountDo>(value).unwrap(), check);
        window.close();
    }

    #[test]
    fn a_refused_repository_stays_in_the_form_until_rex_accepts_the_retry() {
        use super::*;
        use crate::rex_windows::{RepoForm, RepoFormMsg, repo_form_options};
        use olo_kit::{KeyDownEvent, Keystroke, lint};
        use std::{sync::mpsc, time::Duration};

        let Some((_lint, client, mut next)) = private_rex_window() else { return };
        set_profile(olo_rex_manage::Profile::Otalk(71));
        let window = olo_kit::open_window(repo_form_options(), |cx| RepoForm::made_up(None, cx));
        const URL: &str = "git@example.invalid:personal/work.git";
        const WAIT: Duration = Duration::from_secs(5);
        let key = Keystroke { key: "g".into(), key_char: Some(URL.into()), ..Default::default() };
        lint::drawn(&window, move |cx| cx.headless_key_event(KeyDownEvent { keystroke: key, is_held: false })).recv_timeout(WAIT).unwrap();
        let typed = |cx: &mut olo_kit::WindowCx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some(URL));
        assert!(lint::drawn(&window, typed));
        let epoch = {
            let mut live = live();
            assert_eq!(live.demo.take(), Some(true));
            live.client = Some(client);
            live.epoch
        };
        let mut submit = || {
            window.messenger().send(RepoFormMsg::Done(true));
            let Ask::Do { id, what: Do::Repos(value) } = next() else { panic!("expected Set") };
            let ReposAsk::Set(repos) = serde_json::from_value(value).unwrap() else { panic!("expected a repository list") };
            assert_eq!(repos.last().unwrap().url, URL);
            id
        };
        let still_typed = || {
            let (tx, rx) = mpsc::channel();
            window.with(move |cx| tx.send(typed(cx)).unwrap());
            assert_eq!(rx.recv_timeout(WAIT), Ok(true), "the form closed or discarded the repository");
        };
        let buttons = || {
            let nodes = settled_nodes(&window);
            let positions = ["Cancel", "Add"].map(|name| {
                let button = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name)).unwrap();
                (button.x, button.y)
            });
            let saving = nodes.iter().any(|n| n.name.as_deref() == Some("Saving…"));
            (positions, saving)
        };
        let before = buttons();
        // If this profile goes away, opening the desktop client would
        // leave the form disconnected.
        let client = live().client.take();
        window.messenger().send(RepoFormMsg::Done(true));
        assert!(settled_nodes(&window).iter().any(|n| !n.offscreen && n.name.as_deref() == Some(REOPEN)));
        still_typed();
        live().client = client;
        let first = submit();
        let waiting = buttons();
        heard(epoch, Tell::Failed { id: first, title: "Couldn’t keep the repositories".into(), why: Some("Choose another folder".into()) });
        still_typed();
        let refused = buttons();
        assert_eq!([waiting.0, refused.0], [before.0; 2], "the buttons moved under the pointer");
        assert_eq!([before.1, waiting.1, refused.1], [false, true, false]);
        let retry = submit();
        heard(epoch, Tell::Done { id: first });
        still_typed();
        heard(epoch, Tell::Done { id: retry });
        let end = std::time::Instant::now() + WAIT;
        while window.is_open() {
            assert!(std::time::Instant::now() < end, "the accepted form stayed open");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_port_field_requires_a_host_with_a_session() {
        use crate::{PanelView, panel::Panel};
        use olo_kit::{WindowOptions, lint};

        let mut profile = None;
        if lint::own_program_with(std::thread::current().name().unwrap(), |cmd| {
            let root = profile.insert(super::test_dir::new("rex-ports-")).path();
            cmd.env_clear()
                .current_dir(root)
                .env("HOME", root)
                .env("TMPDIR", root)
                .env("XDG_RUNTIME_DIR", root)
                .env("OLO_SOCKET", root.join("no-display"))
                .env("OLO_PREFS_DEMO_REX", "ordinary")
                .env("OLO_LANGUAGE", "en")
                .env("OLO_DATA", std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data"));
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        crate::set_for_tests(crate::lint::fresh_prefs());
        assert_eq!(super::live().demo, Some(true));
        let panel = Panel::Rex;
        let section = panel.section_called("Ports").unwrap();
        let (w, h) = PanelView::design(panel);
        let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), w, h).fits_content(), move |cx| PanelView::at(panel, section, Default::default(), cx));
        let enabled = || lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "TextInput" && n.name.as_deref() == Some("Port")).expect("Port field").enabled);
        assert!(enabled());
        let hosts = std::mem::take(&mut super::live().ports.as_mut().unwrap().from);
        window.update(|_, cx| cx.notify());
        assert!(!enabled(), "Port still accepts input after the last session closes");
        super::live().ports.as_mut().unwrap().from = hosts;
        window.update(|_, cx| cx.notify());
        assert!(enabled());
        window.close();
    }

    /// The pane's lint and its pictures draw a far host's page from
    /// copies of what the app's demo says (`fixtures/`). A record that
    /// changes shape without the copies written again would leave them
    /// drawing no far host's page at all, and passing: this says so, and
    /// how to write them again.
    #[test]
    fn the_made_up_pages_of_a_host_are_read() {
        let (hosts, server) = super::made_up_pages();
        let hosts = hosts.expect("fixtures/rex-hosts.json isn't a far host's pages as crates/rex-panels has them now: tools/dev/rex-pages writes it again");
        for key in ["dev-box", "build", "nas", "staging"] {
            assert_eq!(hosts.get(key).map(|page| page.shown.key.as_str()), Some(key), "no page of the made-up host {key}: tools/dev/rex-pages writes them again");
        }
        // (Its Tweaks tab is drawn from what root found of the machine.)
        assert!(hosts["dev-box"].tweaks.as_ref().is_some_and(|tweaks| tweaks.server.is_some()), "dev-box's page has nothing of its settings as root found them");
        let server = server.expect("fixtures/rex-server.json isn't a Rex server as crates/rex-panels has it now: tools/dev/rex-pages writes it again");
        assert!(server.server.is_some(), "the made-up Rex server hasn't been looked at");
        // And as of now, whenever they were written: a folder the demo
        // says was in step minutes ago is so here (not "3 weeks ago" in
        // every picture after), and the moment root looked is one this
        // program's clock has (how long a service has run is counted on
        // from it: without it the server's page says less, and is laid
        // out otherwise than the page the lint is for).
        let last = hosts["dev-box"].stands.kept.iter().filter_map(|kept| kept.last).map(|(at, ..)| at).max().expect("dev-box keeps folders in step");
        let ago = std::time::SystemTime::now().duration_since(last).expect("a time gone by");
        assert!(ago < std::time::Duration::from_secs(3600), "a folder in step {ago:?} ago: the copies' times aren't read as of now");
        let backup = hosts["dev-box"].stands.backup.as_ref().unwrap().as_ref().unwrap();
        let last_ok = backup.status.as_ref().unwrap().last_ok.unwrap();
        // Both timestamps came from the same host snapshot.
        let folder = last.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        assert_eq!(folder - last_ok, 18 * 60 - 90);
        assert!(server.read.is_some(), "when root last looked isn't a moment of this clock's");
        // The other windows of a host, each at the states their lint and
        // their pictures draw: read as this build's records, and none
        // missing (an empty copy would lint nothing, and pass).
        let windows = super::made_up_windows().expect("fixtures/rex-windows.json isn't the windows' pages as crates/rex-panels has them now: tools/dev/rex-pages writes it again");
        for state in ["plain", "new", "ready", "asking", "doing", "failed", "cloning", "clonefailed", "copying", "copyfailed"] {
            assert_eq!(windows.account.get(state).map(|page| page.shown.key.as_str()), Some("dev-box"), "no account page at {state}");
        }
        for state in ["plain", "multi", "merged", "remembered", "empty"] {
            assert!(windows.carry.contains_key(state), "no agent settings at {state}");
        }
        for state in ["looking", "confirm", "root", "key", "working", "failed", "unsupported"] {
            assert!(windows.setup.contains_key(state), "no host being set up at {state}");
        }
        for state in ["choosing", "looking", "confirm", "refused", "copying", "switching", "done", "failed", "went-back"] {
            assert!(windows.moving.contains_key(state), "no move at {state}");
        }
        assert!(!windows.repos.repos.is_empty(), "no repositories");
    }
}
