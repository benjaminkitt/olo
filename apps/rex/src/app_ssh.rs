//! SSH agent forwarding for one installed OTalk app. Passwords owns the
//! approval and the keys. Rex keeps the receipt and the verified endpoint
//! on the native side of the workspace.

use olo_keychain::{
    CallError, Request, Response,
    app_login::Owner,
    app_ssh::{Query, Reply, Scope, Ticket},
    carrier::Shipped,
    rex::Proof,
};
use olo_kit::{
    app_access::{InstalledApp, RememberedAccess},
    tr,
};
use olo_rex_client::ssh::Verified;
use std::{
    fmt,
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

type Connection = [u8; 16];
type Passwords = dyn Fn(Query, &mut dyn FnMut(UnixStream)) -> Option<Response> + Send + Sync;

struct Installation {
    access: RememberedAccess,
    app_id: String,
    app: String,
    passwords: Box<Passwords>,
    retired: AtomicBool,
}

/// The OTalk launcher advances this generation only after checking the
/// new Rex package in the original installation.
#[derive(Clone)]
pub struct LoginRevision(Arc<Mutex<u64>>);

impl LoginRevision {
    pub fn new(generation: u64) -> Self {
        Self(Arc::new(Mutex::new(generation)))
    }

    pub fn generation(&self) -> u64 {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn advance(&self, generation: u64) {
        let mut active = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if generation > *active {
            // Retire pending choices before offering the new revision.
            crate::ui::sign_in::retire_logins();
            *active = generation;
        }
    }
}

// A shared tool can inherit its parent app's SSH agent. A login
// belongs only to the installation running Rex itself.
static LOGIN: OnceLock<(InstalledApp, LoginRevision)> = OnceLock::new();
static RETIRED: AtomicBool = AtomicBool::new(false);

pub fn install_login(app: InstalledApp, revision: LoginRevision) {
    if LOGIN.set((app, revision)).is_err() {
        RETIRED.store(true, Ordering::Release);
        crate::ui::sign_in::retire_logins();
        return;
    }
    let (app, _) = LOGIN.get().unwrap();
    app.add_observer(move || {
        if !app.current() {
            crate::ui::sign_in::retire_logins();
        }
    });
}

/// Review Access compares saved SSH decisions with the same revision
/// that a new sign-in would use.
pub fn login_epoch(app: &InstalledApp) -> u64 {
    LOGIN.get().filter(|(owner, _)| owner.installation() == app.installation() && owner.app_id() == app.app_id()).map_or(app.epoch(), |(_, revision)| revision.generation())
}

// Runs on the sign-in worker. Check the installation again before
// accepting a choice that may have taken time in Passwords.
pub(crate) fn login_scope(host: &str, peer: &Verified) -> Option<olo_keychain::app_login::Scope> {
    use olo_keychain::app_login::{Purpose, Scope};
    let (app, revision) = LOGIN.get()?;
    if RETIRED.load(Ordering::Acquire)
        || crate::alternate::profile().is_none()
        || crate::server::demo_mode()
        || olo_xdg::screen().is_some()
        || peer.key.len() > 64 * 1024
        || peer.key.trim().is_empty()
        || peer.key.contains(char::is_control)
        || !app.refresh()
    {
        return None;
    }
    let scope = Scope {
        owner: Owner { installation: app.installation(), epoch: revision.generation(), app_id: app.app_id().to_owned(), app: app.app().to_owned() },
        hostname: peer.hostname.clone(),
        port: peer.port,
        user: peer.user.clone(),
        purpose: Purpose::RexSsh { host_id: host.into(), host_key: *blake3::hash(peer.key.as_bytes()).as_bytes() },
    };
    (scope.valid() && app.current() && !RETIRED.load(Ordering::Acquire)).then_some(scope)
}

static INSTALLED: OnceLock<Arc<Installation>> = OnceLock::new();
static LIVE: Mutex<Vec<Weak<Route>>> = Mutex::new(Vec::new());

/// The native launcher calls this once with the verified parent app's
/// installation, before starting any hosted Rex connections.
pub fn install(access: RememberedAccess, app_id: String, app: String) {
    let passwords = Box::new(|query, keep: &mut dyn FnMut(UnixStream)| olo_keychain::call_keeping(&Request::AppSsh { query }, keep).ok());
    let owner = Arc::new(Installation { access, app_id, app, passwords, retired: AtomicBool::new(false) });
    if INSTALLED.set(owner.clone()).is_err() {
        // A process must never switch the app behind an existing permit.
        let previous = INSTALLED.get().unwrap();
        previous.retired.store(true, Ordering::Release);
        let routes: Vec<_> = LIVE.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(Weak::upgrade).filter(|r| Arc::ptr_eq(&r.target.owner, previous)).collect();
        for route in routes {
            route.stop();
        }
        return;
    }
    owner.access.watch_external();
}

fn owner() -> Option<&'static Arc<Installation>> {
    INSTALLED.get().filter(|owner| !owner.retired.load(Ordering::Acquire) && owner.access.enabled())
}

/// The lock that tells Passwords this process is Rex, until the app quits.
struct Held {
    lock: Option<Shipped>,
    quit: bool,
}

static HELD: Mutex<Held> = Mutex::new(Held { lock: None, quit: false });

fn held() -> MutexGuard<'static, Held> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// The Rex app that Olo ships speaks for hosts as the standalone client
/// does. Any other OTalk app needs a permit for each account.
pub(crate) fn shipped() -> bool {
    owner().is_some() && held().lock.is_some()
}

/// Let go of the lock if the app was disabled or replaced, or if it quits.
/// A process that quit can run on without windows for hours, while the
/// clipboard has what it copied. The person may start the app again by then.
fn release(quit: bool) {
    let over = quit || owner().is_none();
    let mut held = held();
    held.quit |= quit;
    if over {
        held.lock = None;
    }
}

/// Claim that lock, then call `claimed`. An earlier process of the app has
/// it until the app quits there, so this waits on a thread of its own.
/// A personal app and another profile are refused.
pub(crate) fn claim(claimed: impl FnOnce() + Send + 'static) {
    static ASKED: AtomicBool = AtomicBool::new(false);
    let Some((installed, folder)) = owner().zip(crate::alternate::profile().and_then(Path::parent)) else { return };
    if ASKED.swap(true, Ordering::AcqRel) {
        return;
    }
    installed.access.add_observer(|| release(false));
    olo_kit::on_looper_exit(|| release(true));
    let wait = move || {
        match Shipped::claim(folder) {
            // (The app can have quit while this waited.)
            Ok(lock) => {
                let mut held = held();
                if !held.quit {
                    held.lock = Some(lock);
                }
            }
            Err(why) => return tracing::info!("Rex: Passwords won't take this app for the shipped one: {why}"),
        }
        release(false);
        if shipped() {
            claimed();
        }
    };
    if let Err(why) = std::thread::Builder::new().name("rex-app-claim".into()).spawn(wait) {
        tracing::warn!("Rex: {why}");
    }
}

/// The name of the OTalk app that this process runs.
pub(crate) fn app() -> Option<String> {
    INSTALLED.get().map(|owner| owner.app.clone())
}

/// The app again, as Passwords tells it from the others that run OTalk's
/// program. It is the same app after an edit, so it has no revision here.
/// The standalone client is a program of its own and has none of this.
pub(crate) fn identity() -> Option<Owner> {
    let owner = owner()?;
    Some(Owner { installation: owner.access.installation()?, epoch: 0, app_id: owner.app_id.clone(), app: owner.app.clone() })
}

pub(crate) fn access() -> Option<&'static RememberedAccess> {
    Some(&owner()?.access)
}

pub(crate) fn connection() -> Option<Connection> {
    owner()?;
    Some(*uuid::Uuid::new_v4().as_bytes())
}

pub(crate) fn account(host: &str, peer: &Verified) -> Option<String> {
    Some(owner()?.target(host, peer)?.display_account())
}

/// Display accounts for one snapshot of Review Access, in the original
/// row order. Leave other grants and unrecognized labels alone.
pub fn review_accounts(grants: &[(String, String)]) -> Vec<Option<String>> {
    let mut rows = Vec::new();
    for (index, (key, label)) in grants.iter().enumerate() {
        let Some(digest) = key.strip_prefix("ssh:forward:") else { continue };
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            continue;
        }
        let Some(name) = olo_keychain::app_ssh::labeled_account(label) else { continue };
        // Derive a separate display reference. Never show the permission key.
        let code = u32::from_be_bytes(blake3::hash(key.as_bytes()).as_bytes()[..4].try_into().unwrap());
        rows.push((name, code, key, index));
    }
    // Saved hosts and successive host keys can share an account. Sort
    // references within each account, using the full keys to break ties.
    rows.sort_unstable();
    let mut captions = vec![None; grants.len()];
    for group in rows.chunk_by(|a, b| a.0 == b.0) {
        if let &[(name, _, _, index)] = group {
            captions[index] = Some(name.to_owned());
            continue;
        }
        for same in group.chunk_by(|a, b| a.1 == b.1) {
            for (i, &(name, code, _, index)) in same.iter().enumerate() {
                captions[index] = Some(if same.len() == 1 { format!("{name} · {code:08x}") } else { format!("{name} · {code:08x}-{}", i + 1) });
            }
        }
    }
    captions
}

pub(crate) fn epoch(host: &str, peer: &Verified) -> Option<u64> {
    Some(owner()?.target(host, peer)?.scope.epoch)
}

struct Target {
    owner: Arc<Installation>,
    scope: Scope,
    offer: [u8; 16],
    key: String,
    label: String,
}

impl Installation {
    fn target(self: &Arc<Self>, host: &str, peer: &Verified) -> Option<Target> {
        if self.retired.load(Ordering::Acquire) || peer.key.len() > 64 * 1024 || peer.key.trim().is_empty() || peer.key.contains(char::is_control) {
            return None;
        }
        let mut scope = Scope {
            installation: self.access.installation()?,
            epoch: 0,
            app_id: self.app_id.clone(),
            app: self.app.clone(),
            host_id: host.into(),
            hostname: peer.hostname.clone(),
            port: peer.port,
            user: peer.user.clone(),
            host_key: *blake3::hash(peer.key.as_bytes()).as_bytes(),
        };
        if !scope.valid() {
            return None;
        }
        // Lengths separate the fields even when a name contains punctuation.
        // Revocation advances the epoch at this same key. A reconnect to the
        // same account must find that epoch, regardless of the new connection.
        let mut hash = blake3::Hasher::new_derive_key("Olo OTalk SSH forwarding v1");
        for field in [
            scope.installation.as_slice(),
            scope.app_id.as_bytes(),
            scope.app.as_bytes(),
            scope.host_id.as_bytes(),
            scope.user.as_bytes(),
            scope.hostname.as_bytes(),
            &scope.port.to_be_bytes(),
            &scope.host_key,
        ] {
            hash.update(&(field.len() as u64).to_be_bytes());
            hash.update(field);
        }
        let digest = hash.finalize();
        let offer = digest.as_bytes()[..16].try_into().unwrap();
        let key = format!("ssh:forward:{}", digest.to_hex());
        scope.epoch = self.access.epoch(&key);
        let label = format!("{} ({host})", scope.account());
        (scope.epoch != u64::MAX).then(|| Target { owner: self.clone(), scope, offer, key, label })
    }
}

// The hub retires this connection on disconnect, permission change or a
// change of host. A request can be between connecting and registering its
// socket when that happens, so a stopped route stays closed.
struct Route {
    target: Target,
    connection: Connection,
    sockets: Mutex<Option<Vec<Weak<UnixStream>>>>,
}

impl Route {
    fn open(target: Target, connection: Connection, asking: bool) -> Option<Arc<Self>> {
        let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        live.retain(|w| w.strong_count() != 0);
        if connection == [0; 16] || live.iter().filter_map(Weak::upgrade).any(|r| r.connection == connection || asking && r.target.key == target.key && r.active()) {
            return None;
        }
        let route = Arc::new(Self { target, connection, sockets: Mutex::new(Some(Vec::new())) });
        live.push(Arc::downgrade(&route));
        Some(route)
    }

    fn stop(&self) {
        let held = self.sockets.lock().unwrap_or_else(|e| e.into_inner()).take();
        for socket in held.into_iter().flatten().filter_map(|w| w.upgrade()) {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    fn active(&self) -> bool {
        self.sockets.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    fn current(&self) -> bool {
        let Target { owner, scope, key, .. } = &self.target;
        !owner.retired.load(Ordering::Acquire) && owner.access.installation() == Some(scope.installation) && owner.access.epoch(key) == scope.epoch && self.active()
    }

    fn send(&self, query: Query) -> Option<Response> {
        if !query.valid() || !self.current() {
            return None;
        }
        let mut held = None;
        let result = (self.target.owner.passwords)(query, &mut |socket| {
            let mut streams = self.sockets.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(streams) = streams.as_mut() {
                streams.retain(|w| w.strong_count() != 0);
                let socket = Arc::new(socket);
                streams.push(Arc::downgrade(&socket));
                held = Some(socket);
            } else {
                drop(streams);
                let _ = socket.shutdown(Shutdown::Both);
            }
        });
        drop(held);
        result
    }
}

pub(crate) fn cancel(connection: Connection) {
    let route = LIVE.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(Weak::upgrade).find(|r| r.connection == connection);
    if let Some(route) = route {
        route.stop();
    }
}

#[derive(Clone)]
pub(crate) struct Permit {
    route: Arc<Route>,
    proof: Proof,
    remember: bool,
}

impl fmt::Debug for Permit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Permit")
    }
}

fn changed() -> String {
    tr!("This permission changed. Review it again.").to_owned()
}

fn failure(reply: Option<&Response>) -> String {
    match reply {
        Some(Response::AppSsh { reply: Reply::Cancelled }) => tr!("The request was canceled."),
        Some(Response::Locked) => tr!("Unlock Passwords and try again."),
        Some(Response::Error { .. }) => tr!("Open Olo Passwords and choose it for SSH and Git in Preferences ▸ Security ▸ Password Manager."),
        Some(Response::Declined) => return changed(),
        _ => tr!("Passwords isn’t connected. Reopen Passwords and try again."),
    }
    .to_owned()
}

impl Permit {
    pub(crate) fn offer(&self) -> [u8; 16] {
        self.route.target.offer
    }

    pub(crate) fn account(&self) -> String {
        self.route.target.scope.account()
    }

    pub(crate) fn remembered(&self) -> bool {
        self.remember
    }

    fn ticket(&self) -> Ticket {
        Ticket { scope: self.route.target.scope.clone(), connection: self.route.connection, remember: self.remember, proof: self.proof.clone() }
    }

    fn matches_choice(&self) -> bool {
        let Target { owner, scope, key, label, .. } = &self.route.target;
        if self.remember { owner.access.matches_receipt(key, label, scope.epoch, &self.proof.0) } else { !owner.access.allows(key) }
    }

    /// Safe under the hub lock. The worker also checks the installation on disk.
    pub(crate) fn current(&self) -> bool {
        self.route.current() && self.matches_choice()
    }

    fn refresh(&self) -> bool {
        self.route.target.owner.access.refresh() && self.current()
    }

    /// Cancel immediately, then retire only the remembered choice we observed.
    pub(crate) fn revoke(&self) -> Result<(), String> {
        self.route.stop();
        if self.remember {
            let Target { owner, scope, key, .. } = &self.route.target;
            if !owner.access.refresh() || owner.access.installation() != Some(scope.installation) || !self.matches_choice() {
                return Err(changed());
            }
            owner.access.revoke_at(key, scope.epoch)?;
        }
        Ok(())
    }

    fn exchange(&self, query: Query) -> Option<Response> {
        if !self.refresh() {
            return None;
        }
        let reply = self.route.send(query);
        self.refresh().then_some(reply).flatten()
    }

    pub(crate) fn check(&self) -> bool {
        matches!(self.exchange(Query::Check { ticket: self.ticket() }), Some(Response::AppSsh { reply: Reply::Valid }))
    }

    /// Only the native SSH forwarding callback can make these two requests.
    /// Never pass through a different keychain operation or an unexpected reply.
    pub(crate) fn relay(&self, request: &Request) -> Option<Response> {
        let (Request::SshKeysFor { origin } | Request::SshSignFor { origin, .. }) = request else { return None };
        let expected = origin.host == self.route.target.scope.host_id && origin.address == self.account() && origin.terminal.is_none();
        expected.then(|| self.answer(request)).flatten().filter(|reply| fits(request, reply))
    }

    fn answer(&self, request: &Request) -> Option<Response> {
        let ticket = self.ticket();
        self.exchange(match request {
            Request::SshKeysFor { .. } => Query::Keys { ticket },
            Request::SshSignFor { key, data, flags, .. } => Query::Sign { ticket, key: key.clone(), data: data.clone(), flags: *flags },
            _ => return None,
        })
    }
}

fn fits(request: &Request, reply: &Response) -> bool {
    matches!((request, reply), (Request::SshKeysFor { .. }, Response::SshKeys { .. }) | (Request::SshSignFor { .. }, Response::SshSignature { .. }))
}

/// Ask Passwords for the saved host `host`, which proved to be `peer`.
/// The standalone client and the shipped app send the same request, and
/// Passwords asks the person about that host. An earlier release let the
/// person choose Always Allow for the app on one account. That choice
/// still answers for the account with no question.
pub(crate) fn ask(host: &str, peer: Option<&Verified>, request: &Request) -> Result<Response, CallError> {
    if shipped()
        && let Some(reply) = peer.and_then(|peer| remembered(host, peer, request))
    {
        return Ok(reply);
    }
    olo_keychain::call(request)
}

fn remembered(host: &str, peer: &Verified, request: &Request) -> Option<Response> {
    let permit = restore(host, peer, connection()?)?;
    let mut reply = permit.answer(request)?;
    if matches!(reply, Response::Locked) && matches!(olo_keychain::call(&Request::Unlock), Ok(Response::Unlocked)) {
        reply = permit.answer(request)?;
    }
    (fits(request, &reply) || matches!(reply, Response::Locked)).then_some(reply)
}

/// Whether the person chose Always Allow for this account.
pub(crate) fn remembers(host: &str, peer: &Verified) -> bool {
    owner().and_then(|app| app.target(host, peer)).is_some_and(|target| target.owner.access.receipt(&target.key).is_some())
}

/// Recover a candidate without I/O. The hub must call check on a worker
/// before offering the agent to the new connection.
pub(crate) fn restore(host: &str, peer: &Verified, connection: Connection) -> Option<Permit> {
    owner()?.target(host, peer)?.restore(connection)
}

/// Called on a worker after a person requests access for the selected host.
pub(crate) fn authorize(host: &str, peer: &Verified, connection: Connection, current: impl Fn() -> bool) -> Result<Permit, String> {
    owner().and_then(|app| app.target(host, peer)).ok_or_else(changed)?.authorize(connection, current)
}

impl Target {
    fn display_account(&self) -> String {
        if self.owner.access.allows(&self.key) {
            let grants = self.owner.access.list();
            if let Some(index) = grants.iter().position(|(key, label)| key == &self.key && label == &self.label)
                && let Some(name) = review_accounts(&grants).swap_remove(index)
            {
                return name;
            }
        }
        self.scope.account()
    }

    fn restore(self, connection: Connection) -> Option<Permit> {
        let proof = Proof(self.owner.access.receipt(&self.key)?);
        let permit = Permit { route: Route::open(self, connection, false)?, proof, remember: true };
        permit.current().then_some(permit)
    }

    fn authorize(self, connection: Connection, current: impl Fn() -> bool) -> Result<Permit, String> {
        let route = Route::open(self, connection, true).ok_or_else(changed)?;
        let Target { owner, scope, key, label, .. } = &route.target;
        let pending = || owner.access.refresh() && route.current() && !owner.access.allows(key) && current();
        if !pending() {
            return Err(changed());
        }
        let response = route.send(Query::Authorize { scope: scope.clone(), connection });
        if !pending() {
            return Err(changed());
        }
        let Some(Response::AppSsh { reply: Reply::Granted { proof, remember } }) = response.as_ref() else {
            return Err(failure(response.as_ref()));
        };
        let permit = Permit { route: route.clone(), proof: proof.clone(), remember: *remember };
        // Check the returned receipt before publishing it. No question is
        // shown for this check, including if Passwords has since locked.
        let checked = route.send(Query::Check { ticket: permit.ticket() });
        if !pending() {
            return Err(changed());
        }
        if !matches!(checked, Some(Response::AppSsh { reply: Reply::Valid })) {
            return Err(failure(checked.as_ref()));
        }
        if permit.remember {
            owner.access.remember_with_receipt_at(key, label, scope.epoch, &permit.proof.0)?;
        }
        if !permit.refresh() || !current() {
            let _ = permit.revoke();
            return Err(changed());
        }
        Ok(permit)
    }
}

#[cfg(test)]
pub(crate) fn test_install(access: RememberedAccess, passwords: impl Fn(Query) -> Option<Response> + Send + Sync + 'static) {
    assert!(INSTALLED.set(tests::fixture(access, move |q, _| passwords(q))).is_ok());
}

#[cfg(test)]
mod tests;
