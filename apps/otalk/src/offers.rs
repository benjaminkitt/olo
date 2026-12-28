//! Typed offers cross process boundaries by a single request with no automatic retry.

#[path = "observe.rs"]
mod observe;
pub use observe::{Client, Updates};

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use otalk_kit::Offer;
use otalk_lang::access::Access;
use otalk_lang::types::{Type, Types};
use otalk_store::{May, Scope};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{broker, profile::Profile, wire};

type Reply = Result<Answer, String>;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    value: Value,
    observing: bool,
}

fn digest(value: &Value) -> serde_json::Result<blake3::Hash> {
    serde_json::to_vec(value).map(|v| blake3::hash(&v))
}

// An ID names a row. Reading it still needs the receiving app's grant.
// A file handle or an entire shared row must stay with its owner.
fn transferable<'a>(types: &'a Types, values: impl Iterator<Item = &'a Type>) -> bool {
    let mut todo: Vec<_> = values.collect();
    let mut seen = std::collections::HashSet::new();
    while let Some(value) = todo.pop() {
        if !seen.insert(value) {
            continue;
        }
        match value {
            Type::File | Type::Picture | Type::Fn(..) | Type::View => return false,
            Type::List(t) | Type::Option(t) => todo.push(t),
            Type::Map(k, v) => {
                todo.push(k);
                todo.push(v);
            }
            Type::Record(id) => {
                let record = &types.records[*id as usize];
                if record.shared {
                    return false;
                }
                todo.extend(record.fields.iter().map(|f| &f.ty));
            }
            Type::Enum(id) => {
                for (_, fields) in &types.enums[*id as usize].cases {
                    todo.extend(fields.iter().map(|f| &f.ty));
                }
            }
            _ => {}
        }
    }
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    caller: String,
    caller_revision: String,
    version: i64,
    expires: i64,
    scope: Scope,
    target: String,
    revision: String,
    name: String,
    operation: String,
    args: Vec<Value>,
    signature: String,
    observe: bool,
    acts: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn prepare(profile: &Profile, caller: &str, version: i64, scope: &Scope, name: &str, operation: &str, args: &[Value], acts: bool) -> Result<Call> {
    let source = broker::load(profile, caller, false)?;
    let registry = profile.registry();
    let mut call = None;
    for (id, required) in &source.base.manifest.dependencies {
        let target = broker::load(profile, id, false)?;
        let program = otalk_tools::compile(&registry, &target)?;
        if program.name.as_ref() != name {
            continue;
        }
        ensure!(call.is_none(), "More than one dependency exports {name}.");
        ensure!(target.base.manifest.version >= *required, "Install {name} version {required} or later.");
        ensure!(target.base.manifest.operations.iter().any(|n| n == operation), "{name} does not publish {operation}.");
        let offer = program.offers.iter().find(|o| o.name.as_ref() == operation).context("This offer is unavailable.")?;
        ensure!(offer.acts == acts && offer.params.len() == args.len(), "{name}.{operation} changed its signature.");
        ensure!(transferable(&program.types, offer.params.iter().map(|(_, t)| t).chain([&offer.result])), "Use plain values or a record ID in {name}.{operation}.");
        let signature = program.interface().offer_signatures().remove(operation).context("Missing offer signature.")?;
        call = Some(Call {
            signature,
            observe: false,
            caller: caller.into(),
            caller_revision: source.expected.clone().context("Install the calling app first.")?,
            version,
            expires: 0,
            scope: scope.clone(),
            target: id.clone(),
            revision: target.expected.context("Install the target app.")?,
            name: name.into(),
            operation: operation.into(),
            args: args.to_vec(),
            acts,
        });
    }
    call.with_context(|| format!("The installed dependencies do not provide {name}.{operation}."))
}

fn path(profile: &Profile, id: &str) -> Result<PathBuf> {
    let hash = blake3::hash(id.as_bytes());
    Ok(profile.run()?.join(format!("offers-{}", &hash.to_hex()[..24])))
}

// Use short socket waits only while a call is in progress. An idle
// window has no timer. Keep any partial packet through a cancellation check.
const INTERVAL: Duration = Duration::from_millis(40);

fn check_wait(cancel: &AtomicBool, until: Instant) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "The offer was cancelled."));
    }
    if Instant::now() >= until {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

// A full accept queue can block before any packet reaches the supplier.
// Wait for a connection in short slices under the request's one deadline.
fn connect(address: &Path, cancel: &AtomicBool, until: Instant) -> io::Result<UnixStream> {
    loop {
        check_wait(cancel, until)?;
        let step = until.min(Instant::now() + INTERVAL);
        match olo_protocol::UnixDeadlineStream::connect_until(address, step) {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => continue,
            result => return result.map(olo_protocol::UnixDeadlineStream::into_stream),
        }
    }
}

struct Waiting<'a> {
    socket: &'a UnixStream,
    cancel: &'a AtomicBool,
    until: Instant,
}

impl Waiting<'_> {
    fn perform(&mut self, mut operation: impl FnMut(&mut &UnixStream) -> io::Result<usize>) -> io::Result<usize> {
        loop {
            check_wait(self.cancel, self.until)?;
            match operation(&mut self.socket) {
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
                result => return result,
            }
        }
    }
}

impl Read for Waiting<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.perform(|s| s.read(bytes))
    }
}

impl Write for Waiting<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.perform(|s| s.write(bytes))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn waiting<'a>(socket: &'a UnixStream, cancel: &'a AtomicBool, until: Instant) -> Result<Waiting<'a>> {
    socket.set_read_timeout(Some(INTERVAL))?;
    socket.set_write_timeout(Some(INTERVAL))?;
    Ok(Waiting { socket, cancel, until })
}

fn request(profile: &Profile, mut call: Call, cancel: &AtomicBool, launch: bool) -> Result<(Answer, UnixStream)> {
    let until = Instant::now() + Duration::from_secs(8);
    let address = path(profile, &call.target)?;
    let socket = match connect(&address, cancel, until) {
        Ok(socket) => socket,
        Err(e) if launch && matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            // Wait for readiness on a separate pipe. No record values go in argv.
            let (ready, writer) = UnixStream::pair()?;
            check_wait(cancel, until)?;
            let mut child = Command::new(std::env::current_exe()?)
                .env_remove("OLO_RESTORE")
                .env_remove("OLO_RESTARTED")
                .arg("--profile")
                .arg(&profile.root)
                .arg("_requested")
                .arg(&call.target)
                .stdin(Stdio::null())
                .stdout(Stdio::from(OwnedFd::from(writer)))
                .stderr(Stdio::null())
                .spawn()?;
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            let started: bool = wire::read_packet(&mut waiting(&ready, cancel, until)?).context("The requested app could not start.")?;
            ensure!(started, "The requested app could not start.");
            connect(&address, cancel, until).with_context(|| format!("{} closed before answering.", call.name))?
        }
        Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::TimedOut) => return Err(e.into()),
        Err(e) => return Err(e).with_context(|| format!("Open {} first.", call.name)),
    };
    let mut stream = waiting(&socket, cancel, until)?;
    call.expires = crate::profile::now().saturating_add(5000);
    wire::write_packet(&mut stream, &call)?;
    let response = wire::read_packet::<Reply>(&mut stream).context("The other app stopped responding. Check the result before trying again.")?.map_err(anyhow::Error::msg)?;
    ensure!(!response.observing || (call.observe && !call.acts), "Unexpected offer subscription.");
    Ok((response, socket))
}

pub fn listen(profile: &Profile, id: &str, updates: Updates) -> Result<Option<mpsc::Receiver<Offer>>> {
    let guard = profile.lock(&format!("offers-{id}"))?;
    if let Err(e) = guard.try_lock() {
        return match e {
            std::fs::TryLockError::WouldBlock => Ok(None),
            std::fs::TryLockError::Error(e) => Err(e.into()),
        };
    }
    let address = path(profile, id)?;
    crate::profile::remove_socket(&address)?;
    let listener = UnixListener::bind(address)?;
    crate::activation::until_quit(&listener, guard)?;
    let closing = updates.clone();
    olo_kit::on_looper_exit(move || closing.close());
    let (tx, rx) = mpsc::channel();
    let profile = profile.clone();
    let id = id.to_owned();
    std::thread::spawn(move || {
        let active = Arc::new(AtomicUsize::new(0));
        for socket in listener.incoming() {
            let Ok(socket) = socket else { break };
            // Leave room for commands even when all observation slots are in use.
            if active.load(Ordering::Acquire) >= observe::MAX_CLIENTS {
                continue;
            }
            let (profile, id, tx, updates, count) = (profile.clone(), id.clone(), tx.clone(), updates.clone(), active.clone());
            active.fetch_add(1, Ordering::AcqRel);
            if std::thread::Builder::new()
                .name("otalk-offer".into())
                .spawn(move || {
                    serve(&profile, &id, &tx, socket, &updates);
                    count.fetch_sub(1, Ordering::AcqRel);
                })
                .is_err()
            {
                active.fetch_sub(1, Ordering::AcqRel);
            }
        }
    });
    Ok(Some(rx))
}

fn connected(socket: &UnixStream) -> bool {
    let mut fd = libc::pollfd { fd: socket.as_raw_fd(), events: libc::POLLIN | libc::POLLRDHUP, revents: 0 };
    // SAFETY: poll receives a writable one-element array. The borrowed
    // socket stays open for this nonblocking check.
    unsafe { libc::poll(&mut fd, 1, 0) == 0 }
}

fn serve(profile: &Profile, id: &str, tx: &mpsc::Sender<Offer>, mut socket: UnixStream, updates: &Updates) {
    let initial = || -> Result<_> {
        wire::configure(&socket)?;
        let call: Call = wire::receive(&socket)?;
        ensure!(call.target == id && call.caller != id && call.scope.caller.is_empty(), "Invalid offer recipient.");
        ensure!(!call.observe || !call.acts, "A command cannot be observed.");
        let current = prepare(profile, &call.caller, call.version, &call.scope, &call.name, &call.operation, &call.args, call.acts)?;
        ensure!(current.target == id && current.revision == call.revision && current.signature == call.signature, "The recipient changed. Request the offer again.");
        ensure!(current.caller_revision == call.caller_revision, "The calling app changed.");
        // Subscribe before the first evaluation to close the gap between
        // reading the result and waiting for a change.
        let interest = call.observe.then(|| updates.subscribe(&socket)).transpose()?;
        let value = deliver(profile, tx, &call, &socket, false)?;
        let observe = if call.acts {
            false
        } else {
            let mut source = call.source(profile)?;
            ensure!(source.receipt(&call.access())? == May::Yes, "Permission for the answer expired.");
            call.observe && source.may_observe(&call.access())? == May::Yes
        };
        Ok((call, Answer { value, observing: observe }, interest))
    };
    let (call, answer, interest) = match initial() {
        Ok(result) => result,
        Err(e) => {
            let _ = wire::send(&socket, &Reply::Err(e.to_string()));
            return;
        }
    };
    let observing = answer.observing;
    let before = digest(&answer.value);
    if wire::send(&socket, &Reply::Ok(answer)).is_err() || !observing {
        return;
    }
    let (Some(mut interest), Ok(before)) = (interest, before) else { return };
    while matches!(interest.changed(), Ok(true)) {
        let new = deliver(profile, tx, &call, &socket, true);
        if new.as_ref().is_ok_and(|v| digest(v).ok() == Some(before)) {
            continue;
        }
        // No record or result crosses the subscription socket. The
        // caller needs a fresh grant check to obtain the changed value.
        let _ = socket.write_all(&[1]);
        return;
    }
}

impl Call {
    fn access(&self) -> Access {
        Access::App(self.name.clone().into(), self.operation.clone().into())
    }

    fn source(&self, profile: &Profile) -> Result<otalk_data::Client> {
        let caller = profile.registry().status(&self.caller)?;
        ensure!(caller.installed && caller.enabled && caller.revision == self.caller_revision, "The calling app changed.");
        let target = profile.registry().status(&self.target)?;
        ensure!(target.installed && target.enabled && target.revision == self.revision, "The receiving app changed.");
        let mut source = otalk_data::Client::connect(&profile.run()?.join("data"), &self.caller)?;
        ensure!(source.version.id == self.version, "The caller has a different data version.");
        source.set_scope(&self.scope)?;
        Ok(source)
    }
}

fn deliver(profile: &Profile, tx: &mpsc::Sender<Offer>, call: &Call, socket: &UnixStream, passive: bool) -> Result<Value> {
    let remaining = if passive { 5000 } else { call.expires.saturating_sub(crate::profile::now()).clamp(0, 5000) };
    ensure!(remaining > 0, "The offer expired before delivery.");
    let deadline = Instant::now() + Duration::from_millis(remaining as u64);
    let origin = broker::caller_key(&call.caller, &call.caller_revision);
    let peer = socket.try_clone()?;
    let profile = profile.clone();
    let mut metadata = call.clone();
    metadata.args.clear();
    let authorize = Box::new(move || {
        let check = || -> Result<()> {
            ensure!(Instant::now() < deadline && connected(&peer), "The caller stopped waiting.");
            let mut source = metadata.source(&profile)?;
            ensure!(Instant::now() < deadline && connected(&peer), "The caller stopped waiting.");
            let access = metadata.access();
            let granted = if passive { source.may_observe(&access)? } else { source.dispatch(&access)? };
            if granted != May::Yes {
                bail!("This app does not have permission to use the offer.");
            }
            ensure!(Instant::now() < deadline && connected(&peer), "The caller stopped waiting.");
            Ok(())
        };
        check().map_err(|error| error.to_string())
    });
    let (reply, rx) = mpsc::channel();
    tx.send(Offer { caller: origin, window: None, revision: call.revision.clone(), acts: call.acts, action: call.operation.clone(), args: call.args.clone(), authorize, reply })
        .map_err(|_| anyhow::anyhow!("The recipient window closed."))?;
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).context("The recipient did not answer. Check its window before trying again.")?.map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_inside_collections_do_not_cross_apps() {
        let mut types = Types::default();
        types.records.push(otalk_lang::types::Record { shared: true, ..Default::default() });
        assert!(transferable(&types, [Type::Id(0), Type::Int].iter()));
        assert!(!transferable(&types, [Type::list(Type::option(Type::File))].iter()));
        assert!(!transferable(&types, [Type::option(Type::Record(0))].iter()));
    }
    #[test]
    fn a_closed_caller_cannot_authorize_a_deferred_offer() -> Result<()> {
        let (a, b) = UnixStream::pair()?;
        assert!(connected(&a));
        drop(b);
        assert!(!connected(&a));
        Ok(())
    }
}
