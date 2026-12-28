use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use anyhow::{Result, ensure};
use otalk_store::{Do, Find, May, Said, Scope, Seen, Version, door::Kept};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::Batch;

pub const VERSION: u32 = 2;
const MAX_FRAME: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub protocol: u32,
    pub provider: String,
    pub preview: bool,
    pub transactions: bool,
    pub notifications: bool,
    pub offline: bool,
    pub export: bool,
    pub undo: bool,
    #[serde(default)]
    pub scoped_grants: bool,
    #[serde(default)]
    pub checked_delivery: bool,
    #[serde(default)]
    pub window_notifications: bool,
}

impl Capabilities {
    pub fn local() -> Self {
        Self {
            protocol: VERSION,
            provider: "local".into(),
            preview: true,
            transactions: true,
            notifications: true,
            offline: true,
            export: true,
            undo: true,
            scoped_grants: true,
            checked_delivery: true,
            window_notifications: true,
        }
    }
}

// Keep the protocol 2 greeting readable by hosts that know only the capabilities.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Welcome {
    #[serde(flatten)]
    pub capabilities: Capabilities,
    /// Restoring a database assigns a new ID even when the record revisions match.
    #[serde(default)]
    pub profile_id: Option<Arc<str>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Check {
    Access,
    Dispatch,
    Observe,
    Receipt,
    AllFields,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum Op {
    Hello { version: u32, app: String },
    Begin(Option<otalk_store::Request>),
    Scope(Scope),
    May(String, Check),
    Read(Find),
    Describe(String),
    Apply { request: otalk_store::Request, edits: Vec<crate::Mutation>, preview: bool },
    Count(Find),
    Page(otalk_store::Query),
    Edit(Do, Said),
    Commit(i64, i64, Vec<Kept>),
    Rollback,
    Kept(String),
    StrictKept(String),
    WindowReads,
    AllowWindow(Option<Value>),
    Keep(i64, i64, Vec<Kept>),
    Watch { find: Option<Find>, since: Option<i64>, first_day: Option<u8> },
    Window,
    Next,
    Received,
}

impl Op {
    pub fn protected(&self) -> bool {
        matches!(self, Self::Read(_) | Self::Page(_) | Self::Count(_) | Self::Describe(_) | Self::Kept(_) | Self::StrictKept(_) | Self::WindowReads | Self::AllowWindow(_) | Self::May(..) | Self::Next)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Delivery {
    pub valid: bool,
    pub until: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Reply {
    Hello(Welcome, Version),
    Ack,
    Error(String),
    Retry,
    May(May),
    Records(Vec<Seen>),
    Description(crate::Description),
    Outcome(crate::Outcome),
    Count(usize),
    Page(otalk_store::Page),
    Edited(Arc<str>),
    Kept(Option<(Value, Arc<str>)>),
    WindowReads(Value),
    Batch(Batch, bool),
}

impl Reply {
    pub fn ack(self) -> Result<()> {
        ensure!(matches!(self, Self::Ack), "Unexpected response from the data service.");
        Ok(())
    }
}

pub(crate) fn receive<T: DeserializeOwned>(mut socket: &UnixStream) -> Result<T> {
    let mut header = [0u8; 4];
    socket.read_exact(&mut header)?;
    let n = u32::from_be_bytes(header) as usize;
    ensure!(n > 0 && n <= MAX_FRAME, "Invalid data message size.");
    let mut data = vec![0; n];
    socket.read_exact(&mut data)?;
    serde_json::from_slice(&data).map_err(|_| anyhow::anyhow!("Invalid data message."))
}

pub(crate) fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    let data = serde_json::to_vec(value)?;
    ensure!(data.len() <= MAX_FRAME, "This result exceeds 8 MiB. Narrow the query.");
    Ok(data)
}

pub(crate) fn send(socket: &UnixStream, value: &impl Serialize) -> Result<()> {
    write(socket, &encode(value)?)
}

pub(crate) fn write(mut socket: &UnixStream, data: &[u8]) -> Result<()> {
    socket.write_all(&(data.len() as u32).to_be_bytes())?;
    socket.write_all(data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Client;
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    fn accept_hello(listener: &UnixListener) -> Result<UnixStream> {
        let timeout = Duration::from_secs(5);
        ensure!(poll(&mut [PollFd::new(listener, PollFlags::IN)], Some(&Timespec::try_from(timeout)?))? == 1, "The client did not connect.");
        let (stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(timeout))?;
        let Op::Hello { .. } = receive(&stream)? else { anyhow::bail!("Expected a greeting.") };
        Ok(stream)
    }

    fn older_greeting(stream: &UnixStream) -> Result<()> {
        let version = Version { id: 1, app: 1, name: "tasks".into(), change: 1, at: 0, parts: Default::default() };
        send(stream, &serde_json::json!({"Hello":[Capabilities::local(),version]}))
    }

    fn older_peer(listener: &UnixListener) -> Result<UnixStream> {
        let stream = accept_hello(listener)?;
        older_greeting(&stream)?;
        Ok(stream)
    }

    fn older_snapshot(stream: &UnixStream, title: &str) -> Result<()> {
        let Op::Watch { since, .. } = receive(stream)? else { anyhow::bail!("Expected a subscription.") };
        send(stream, &Reply::Ack)?;
        assert!(matches!(receive(stream)?, Op::Next));
        let row = Seen { id: "first".into(), revision: 9, waiting: false, body: Arc::new(serde_json::json!({"text":title})) };
        let change = crate::Delta { kind: "Task".into(), event: crate::Event::Added, id: row.id.clone(), revision: row.revision, row: Some(row) };
        send(stream, &Reply::Batch(Batch { initial: since.is_none(), sequence: 9, changes: vec![change] }, true))?;
        assert!(matches!(receive(stream)?, Op::Received));
        send(stream, &Delivery { valid: true, until: None })
    }

    #[test]
    fn a_watch_on_an_older_service_reconnects_with_a_snapshot() -> Result<()> {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let socket = dir.path().join("data");
        let listener = UnixListener::bind(&socket)?;
        let peer = std::thread::spawn(move || -> Result<()> {
            let _client = older_peer(&listener)?;
            let first = older_peer(&listener)?;
            older_snapshot(&first, "Paint the sign")?;
            older_snapshot(&older_peer(&listener)?, "Paint the sign")
        });
        let mut client = Client::connect(&socket, "tasks")?;
        assert!(client.reconnect().is_err());
        let mut watch = client.watch(Find { kind: "Task".into(), ..Default::default() })?;
        assert!(watch.next_batch()?.initial);
        watch.reconnect()?;
        assert!(watch.next_batch()?.initial);
        peer.join().unwrap()?;
        Ok(())
    }

    fn replaced_legacy_owner(rebind: bool) -> Result<()> {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let socket = dir.path().join("data");
        let mut listener = UnixListener::bind(&socket)?;
        let original = listener.try_clone()?;
        let owner = std::thread::spawn(move || -> Result<()> {
            let _client = older_peer(&original)?;
            older_snapshot(&older_peer(&original)?, "Build the boat")
        });
        let mut client = Client::connect(&socket, "tasks")?;
        let query = Find { kind: "Task".into(), ..Default::default() };
        assert_eq!(client.observed(&query)?[0].body["text"], "Build the boat");
        owner.join().unwrap()?;
        if rebind {
            std::fs::remove_file(&socket)?;
            listener = UnixListener::bind(&socket)?;
        }
        let replacement = std::thread::spawn(move || -> Result<()> {
            let stream = older_peer(&listener)?;
            if let Err(e) = older_snapshot(&stream, "Paint the sign") {
                ensure!(e.downcast_ref::<std::io::Error>().is_some_and(|err| err.kind() == std::io::ErrorKind::UnexpectedEof), e);
            }
            Ok(())
        });
        let rows = client.observed(&query);
        replacement.join().unwrap()?;
        assert!(rows.is_err(), "The old client received {rows:?} from the replacement service.");
        Ok(())
    }

    #[test]
    fn an_older_service_cannot_mix_records_after_a_restart() -> Result<()> {
        replaced_legacy_owner(true)?;
        replaced_legacy_owner(false)
    }

    #[test]
    fn a_listener_replaced_during_an_older_greeting_requires_reopening() -> Result<()> {
        let dir = tempfile::tempdir_in(std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into()))?;
        let socket = dir.path().join("data");
        let listener = UnixListener::bind(&socket)?;
        let path = socket.clone();
        let owner = std::thread::spawn(move || -> Result<_> {
            let stream = accept_hello(&listener)?;
            std::fs::remove_file(&path)?;
            let replacement = UnixListener::bind(&path)?;
            older_greeting(&stream)?;
            Ok((stream, replacement))
        });
        let client = Client::connect(&socket, "tasks");
        let (_original, _replacement) = owner.join().unwrap()?;
        assert!(client.is_err());
        Ok(())
    }
}
