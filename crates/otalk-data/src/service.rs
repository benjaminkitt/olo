use std::fs;
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use otalk_lang::access::Access;
use otalk_store::{Do, Door, May, Store};
use rustix::event::{PollFd, PollFlags, poll};

use crate::{
    Capabilities, VERSION,
    watch::Stream,
    wire::{self, Check, Delivery, Op, Reply, Welcome, receive, send},
};

const MAX_CLIENTS: usize = 64;

pub(crate) fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

/// The host calls shutdown on a worker. Closing a service cancels pending
/// queries and drops staged changes, including uncommitted private data.
pub struct Service {
    path: PathBuf,
    stop: UnixStream,
    accept: Mutex<Option<JoinHandle<()>>>,
}

impl Service {
    pub fn start(store: &Store, path: &Path) -> Result<Self> {
        ensure!(store.space().is_live(), "The data service needs a writable profile.");
        let welcome = Welcome { capabilities: Capabilities::local(), profile_id: store.note("profile")?.map(Into::into) };
        if let Ok(metadata) = fs::symlink_metadata(path) {
            ensure!(metadata.file_type().is_socket(), "Another file occupies the data socket path.");
            match UnixStream::connect(path) {
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => fs::remove_file(path)?,
                _ => bail!("The data socket is in use."),
            }
        }
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let (stop, closing) = UnixStream::pair()?;
        let db = store.clone();
        let accept = thread::Builder::new().name("otalk-data".into()).spawn(move || serve(db, listener, closing, welcome))?;
        Ok(Self { path: path.to_owned(), stop, accept: Mutex::new(Some(accept)) })
    }

    pub fn shutdown(&self) {
        let mut task = self.accept.lock().unwrap();
        if let Some(thread) = task.take() {
            let _ = self.stop.shutdown(Shutdown::Both);
            let _ = thread.join();
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.shutdown()
    }
}

// Watch the directory entry itself. A zone switch normally replaces the
// symlink without changing either of the zone files it points to.
fn watch_zone(store: &Store) -> Option<std::os::fd::OwnedFd> {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags as W};
    if !store.follows_system_zone() {
        return None;
    }
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).ok()?;
    inotify::add_watch(&fd, "/etc/localtime", W::DONT_FOLLOW | W::MOVE_SELF | W::DELETE_SELF | W::CLOSE_WRITE).ok()?;
    Some(fd)
}

fn serve(store: Store, listener: UnixListener, closing: UnixStream, welcome: Welcome) {
    let mut zone = watch_zone(&store);
    let mut clients: Vec<(Weak<UnixStream>, JoinHandle<()>)> = vec![];
    loop {
        let mut fds = vec![PollFd::new(&closing, PollFlags::IN), PollFd::new(&listener, PollFlags::IN)];
        if let Some(zone) = &zone {
            fds.push(PollFd::new(zone, PollFlags::IN));
        }
        match poll(&mut fds, None) {
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => break,
            Ok(_) => (),
        }
        if !fds[0].revents().is_empty() {
            break;
        }
        if fds.get(2).is_some_and(|fd| !fd.revents().is_empty()) {
            zone = watch_zone(&store);
            let _ = store.refresh_system_zone();
        }
        let Ok((socket, _)) = listener.accept() else { continue };
        clients.retain(|(_, worker)| !worker.is_finished());
        if clients.len() >= MAX_CLIENTS || !rustix::net::sockopt::socket_peercred(&socket).is_ok_and(|c| c.uid == rustix::process::geteuid()) {
            continue;
        }
        let socket = Arc::new(socket);
        let weak = Arc::downgrade(&socket);
        let store = store.clone();
        let welcome = welcome.clone();
        let worker = thread::Builder::new().name("otalk-client".into()).spawn(move || {
            if let Err(e) = client(&store, &socket, welcome) {
                let _ = send(&socket, &Reply::Error(e.to_string()));
            }
        });
        if let Ok(worker) = worker {
            clients.push((weak, worker))
        }
    }
    for (socket, _) in &clients {
        if let Some(socket) = socket.upgrade() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
    for (_, worker) in clients {
        let _ = worker.join();
    }
}

fn client(store: &Store, socket: &UnixStream, welcome: Welcome) -> Result<()> {
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    let Op::Hello { version, app } = receive(socket)? else { bail!("Negotiate a protocol version first.") };
    ensure!(version == VERSION, "Unsupported data protocol. This service supports version {VERSION}.");
    ensure!(!app.is_empty() && app.len() <= 256, "Invalid app ID.");
    let ready = store.bound(&app).map_err(|_| anyhow::anyhow!("The app is unavailable."))?;
    send(socket, &Reply::Hello(welcome, ready.version.clone()))?;
    let mut session = Session { door: Door::new(store, ready), watch: None, open: false, staged: 0 };
    socket.set_read_timeout(None)?;
    loop {
        let op: Op = receive(socket)?;
        let protected = op.protected();
        let watch = matches!(op, Op::Next);
        let alias = match &op {
            Op::Read(find) => Some(find.kind.clone()),
            Op::Page(query) => Some(query.find.kind.clone()),
            _ => None,
        };
        let private = if let Op::Kept(name) | Op::StrictKept(name) = &op { Some(name.clone()) } else { None };
        let revision = store.access_revision();
        let started = now();
        let end = if protected && !watch { store.next_expiry(&session.door.ready, started)? } else { None };
        match session.handle(op, socket) {
            Ok(reply) if protected => {
                let watch = session.watch.as_ref();
                let until = watch.map_or(end, Stream::deadline);
                let valid = || match watch {
                    Some(stream) => !stream.invalid(&session.door),
                    None => revision == store.access_revision() && now() >= started && until.is_none_or(|end| now() < end),
                };
                // Serialization and a blocked receiver can both outlast a
                // grant. The host holds the decoded value until confirmation.
                let bytes = wire::encode(&reply)?;
                if !valid() {
                    if let Some(name) = private {
                        session.door.discard_kept_read(&name);
                    }
                    if watch.is_some() {
                        send(socket, &Reply::Retry)?;
                    } else {
                        send(socket, &Reply::Error("Access changed before delivery. Try again.".into()))?;
                    }
                    continue;
                }
                wire::write(socket, &bytes)?;
                socket.set_read_timeout(Some(Duration::from_secs(5)))?;
                ensure!(matches!(receive(socket)?, Op::Received), "Expected a delivery confirmation.");
                socket.set_read_timeout(None)?;
                let valid = valid();
                if !valid && let Some(name) = private {
                    session.door.discard_kept_read(&name);
                }
                send(socket, &Delivery { valid, until })?;
                if valid && let Some(kind) = alias {
                    match &reply {
                        Reply::Records(rows) => session.door.delivered(&kind, rows),
                        Reply::Page(page) => session.door.delivered(&kind, &page.rows),
                        _ => unreachable!(),
                    }
                }
            }
            Ok(reply) => send(socket, &reply)?,
            Err(err) => {
                session.door.rollback();
                session.open = false;
                send(socket, &Reply::Error(err.to_string()))?;
            }
        }
    }
}

struct Session {
    door: Door,
    watch: Option<Stream>,
    open: bool,
    staged: usize,
}

impl Session {
    fn handle(&mut self, op: Op, socket: &UnixStream) -> Result<Reply> {
        let door = &mut self.door;
        door.refresh_zone();
        door.refresh_binding()?;
        ensure!(self.watch.is_none() || matches!(op, Op::Next), "A watch connection only accepts batch reads.");
        match op {
            Op::Hello { .. } => bail!("The connection is already open."),
            Op::Received => bail!("There is no pending delivery."),
            Op::Scope(scope) => {
                ensure!(scope.layer.len() <= 256 && scope.caller.len() <= 256, "Invalid grant scope.");
                door.scope = scope;
            }
            Op::May(key, purpose) => {
                let access = Access::parse(&key).context("Unknown operation.")?;
                return Ok(Reply::May(match purpose {
                    Check::Access => door.may_now(&access, now())?,
                    Check::Dispatch => door.dispatch(&access, now())?,
                    Check::Observe => door.may_observe_access(&access, now())?,
                    Check::Receipt => door.receipt(&access, now())?,
                    Check::AllFields => {
                        let Access::Read(kind) = access else { bail!("Expected a read permission.") };
                        if door.may_read_all_fields(&kind, now())? { May::Yes } else { May::No }
                    }
                }));
            }
            Op::Begin(request) => {
                ensure!(!self.open, "A turn is already open.");
                if let Some(request) = request {
                    door.begin_request(request)?
                } else {
                    door.begin()
                }
                self.open = true;
                self.staged = 0;
            }
            Op::Rollback => {
                door.rollback();
                self.open = false;
            }
            Op::Describe(kind) => return Ok(Reply::Description(door.describe(kind, now())?)),
            Op::Apply { request, edits, preview } => {
                ensure!(!self.open, "Finish the open turn before applying a batch.");
                return Ok(Reply::Outcome(crate::provider::apply(door, request, edits, preview, now())?));
            }
            Op::Read(find) => return Ok(Reply::Records(door.unobserved(&find, now())?)),
            Op::Page(query) => return Ok(Reply::Page(door.unobserved_page(&query, now())?)),
            Op::Count(find) => return Ok(Reply::Count(door.count(&find, now())?)),
            Op::Edit(edit, reason) => {
                ensure!(self.open, "Begin a turn before editing.");
                let access = match &edit {
                    Do::Change { kind, .. } => Access::Change(kind.clone()),
                    Do::Add { kind, .. } => Access::Add(kind.clone()),
                    Do::Delete { kind, .. } => Access::Delete(kind.clone()),
                };
                ensure!(door.may_now(&access, now())? == May::Yes, "This app cannot edit those records.");
                self.staged += serde_json::to_vec(&(&edit, &reason))?.len();
                ensure!(self.staged <= 8 * 1024 * 1024, "The proposed writes exceed 8 MiB.");
                return Ok(Reply::Edited(door.edit(edit, reason).map_err(anyhow::Error::msg)?));
            }
            Op::Commit(action, at, values) => {
                ensure!(self.open, "Begin a turn before committing.");
                ensure!(values.is_empty() || door.scope == otalk_store::Scope::default(), "Only the owning app can change these private values.");
                self.open = false;
                return Ok(Reply::May(door.commit_at(action, at, now(), &values)?));
            }
            Op::Kept(name) => {
                ensure!(door.scope == otalk_store::Scope::default(), "Only the owning app can read these private values.");
                return Ok(Reply::Kept(door.kept(&name)?));
            }
            Op::StrictKept(name) => {
                ensure!(door.scope == otalk_store::Scope::default(), "Only the owning app can read these private values.");
                return Ok(Reply::Kept(door.strict_kept(&name)?));
            }
            Op::WindowReads => return Ok(Reply::WindowReads(door.window_reads()?)),
            Op::AllowWindow(previous) => door.allow_window(previous)?,
            Op::Keep(action, at, values) => {
                ensure!(door.scope == otalk_store::Scope::default(), "Only the owning app can change these private values.");
                ensure!(!self.open, "Commit private values with the current turn.");
                door.keep(&values, action, at)?;
            }
            Op::Watch { find, since, first_day } => {
                ensure!(!self.open, "Finish the open turn before subscribing.");
                self.watch = Some(Stream::new(door, find, since, first_day, false)?);
            }
            Op::Window => {
                ensure!(!self.open && door.scope == otalk_store::Scope::default(), "Only the window host can subscribe to its layers.");
                self.watch = Some(Stream::new(door, None, None, None, true)?);
            }
            Op::Next => {
                let watch = self.watch.as_mut().context("Subscribe to a query first.")?;
                return Ok(Reply::Batch(watch.next(door, socket)?, watch.resumable));
            }
        }
        Ok(Reply::Ack)
    }
}
