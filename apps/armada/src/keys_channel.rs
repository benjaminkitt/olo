//! A terminal's SSH keys, from this desktop (`olo_armada_proto::keys`).
//!
//! While the app is connected to a host whose entry allows it (Manage Hosts ▸ Edit, "SSH
//! keys"), it keeps a keys channel open to that host's daemon, named by the writer id it
//! types into terminals with ([`writer_id`]). When `ssh` or `git` in a terminal this app's
//! person last typed in asks its SSH agent for keys, the daemon asks here, and this desktop
//! answers: from Olo Passwords on Olo (which asks the person first, as it does for a Rex
//! host: by the host's name and address), or from the desktop's own SSH agent elsewhere
//! (1Password's, or whatever `SSH_AUTH_SOCK` names). Only listing keys and signing are
//! answered; nothing is added, removed or locked from a host.
//!
//! (It replaced the agent forwarded over SSH to a link every terminal on the host used,
//! whoever typed there: Ben, 2026-12-06, "when ssh needs a key, ask the Olo Passwords or
//! 1Password of the Armada person using that terminal".)

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use olo_armada_proto::keys::{KeysAnswer, KeysAsk, KeysReady, MAX_AGENT_MESSAGE, MAX_KEYS_LINE};

use crate::transport::ArmadaConn;

/// This run of the app's writer id: what it types into terminals as, and what its keys
/// channel is named by, so a host asks this desktop for the terminals typed in here.
pub fn writer_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(olo_armada_proto::new_id)
}

/// The agent protocol's requests answered from a host: listing keys and signing.
const REQUEST_IDENTITIES: u8 = 11;
const SIGN_REQUEST: u8 = 13;

/// What answers an agent message from a host's terminal (`terminal`: `TREE/HANDLE#CONN`,
/// as the daemon names it): the reply, or None (nothing to answer with, or refused).
pub type Answerer = Arc<dyn Fn(&str, &[u8]) -> Option<Vec<u8>> + Send + Sync>;

/// A keys channel, open or being opened: closed when let go of (the host's terminals then
/// ask nobody here).
pub struct KeysChannel {
    /// Its stream once open; let go of first, it is never kept.
    ours: Arc<Mutex<(Option<UnixStream>, bool)>>,
}

impl Drop for KeysChannel {
    fn drop(&mut self) {
        let mut ours = self.ours.lock().unwrap_or_else(|e| e.into_inner());
        ours.1 = true;
        if let Some(stream) = ours.0.take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl KeysChannel {
    /// The channel opened on `conn` for `writer` (this run's: [`writer_id`]), on a thread
    /// of its own (a local daemon's listener full would hold the window), its asks answered
    /// by `answer` on threads of their own (Passwords may wait on the person). `ended` is
    /// called as it ends, whatever ends it, told whether to open it again: so where it
    /// couldn't be opened, or the daemon closed it, before it was open or after (as one that
    /// fails to hand itself to its next build does, its other connections kept); not where
    /// the daemon answered that it has no such channel (one from before them), nor where
    /// it was let go of.
    pub fn open(conn: Arc<ArmadaConn>, writer: &str, answer: Answerer, ended: impl FnOnce(bool) + Send + 'static) -> Result<KeysChannel, String> {
        let ours: Arc<Mutex<(Option<UnixStream>, bool)>> = Arc::new(Mutex::new((None, false)));
        let (kept, writer) = (ours.clone(), writer.to_owned());
        std::thread::Builder::new()
            .name("armada-keys".into())
            .spawn(move || {
                let streams = conn.open_keys(&writer).and_then(|stream| {
                    let reading = stream.try_clone().map_err(|e| e.to_string())?;
                    let out = stream.try_clone().map_err(|e| e.to_string())?;
                    Ok((stream, reading, out))
                });
                let (stream, reading, out) = match streams {
                    Ok(streams) => streams,
                    Err(why) => {
                        tracing::warn!("no keys channel: {why}");
                        let let_go = kept.lock().unwrap_or_else(|e| e.into_inner()).1;
                        return ended(!let_go);
                    }
                };
                {
                    let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
                    if kept.1 {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        return ended(false);
                    }
                    kept.0 = Some(stream);
                }
                let again = serve(reading, Arc::new(Mutex::new(out)), answer);
                let let_go = kept.lock().unwrap_or_else(|e| e.into_inner()).1;
                ended(again && !let_go)
            })
            .map_err(|e| e.to_string())?;
        Ok(KeysChannel { ours })
    }
}

/// The most asks of a host this desktop answers at once (each may wait on the person, or
/// on the desktop's agent): one past them is answered nothing, at once.
const MAX_ANSWERING: usize = 8;

/// A prompt can outlive the connection that opened it. Count the
/// desktop's work for the same host until its answerer returns.
pub fn for_host(host: &crate::config::HostEntry, answer: Answerer) -> Answerer {
    use std::collections::HashMap;
    use std::sync::LazyLock;

    static ACTIVE: LazyLock<Mutex<HashMap<Arc<crate::InputHost>, usize>>> = LazyLock::new(Default::default);
    struct Pending<'a>(&'a crate::InputHost);
    impl Drop for Pending<'_> {
        fn drop(&mut self) {
            let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(count) = active.get_mut(self.0) {
                *count -= 1;
                if *count == 0 {
                    active.remove(self.0);
                }
            }
        }
    }

    let host = Arc::new(crate::InputHost::of(host));
    Arc::new(move |terminal, msg| {
        let _pending = {
            let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
            let count = active.entry(host.clone()).or_default();
            if *count >= MAX_ANSWERING {
                return None;
            }
            *count += 1;
            Pending(&host)
        };
        answer(terminal, msg)
    })
}

/// How long the host's daemon has to say the channel is open (one from before keys
/// channels, or a bridge of one, never says: the channel is closed), and an answer to be
/// written to it.
const READY_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
const WRITE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The daemon's lines read till the channel ends: its first says it is ready, each after
/// it asks; every ask is answered. Whether to open it again: not where the daemon answered
/// with something else (one from before keys channels says it doesn't know the request),
/// but where it ended, or said nothing in time, before it was ready, as well as after (an
/// ssh connection's sessions all taken for a moment, a daemon busy: taken for one from
/// before, the desktop was asked for no key again till the app was started again; tried
/// again only a few times, so one that never answers costs a few tries).
fn serve(reading: UnixStream, out: Arc<Mutex<UnixStream>>, answer: Answerer) -> bool {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let _ = reading.set_read_timeout(Some(READY_WAIT));
    let _ = out.lock().unwrap_or_else(|e| e.into_inner()).set_write_timeout(Some(WRITE_WAIT));
    let cut = reading.try_clone().ok();
    let mut reader = BufReader::new(reading);
    let mut first = true;
    // Keep the per-channel worker limit through the reply write too.
    // A slow reader must not build up a queue of writers.
    let answering = Arc::new(AtomicUsize::new(0));
    let ended = Arc::new(AtomicBool::new(false));
    // (Whatever ends it: what is still being answered then is never written.)
    struct Ended(Arc<AtomicBool>, Option<UnixStream>);
    impl Drop for Ended {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
            if let Some(cut) = &self.1 {
                let _ = cut.shutdown(std::net::Shutdown::Both);
            }
        }
    }
    let _ended = Ended(ended.clone(), cut);
    loop {
        let mut line = Vec::new();
        match (&mut reader).take(MAX_KEYS_LINE as u64 + 1).read_until(b'\n', &mut line) {
            Ok(0) => return true,
            Err(_) if first => {
                tracing::warn!("the host's daemon didn't say the keys channel was open in time: it is tried again");
                return true;
            }
            Err(_) => return true,
            Ok(n) if n > MAX_KEYS_LINE => return !first,
            Ok(_) => {}
        }
        if first {
            first = false;
            if serde_json::from_slice::<KeysReady>(&line).is_err() {
                tracing::warn!("the host's daemon didn't open the keys channel (a build from before them): its terminals ask this desktop for no keys till it is updated");
                return false;
            }
            let _ = reader.get_ref().set_read_timeout(None);
            continue;
        }
        let Ok(ask) = serde_json::from_slice::<KeysAsk>(&line) else { return true };
        let write = {
            let (out, ended) = (out.clone(), ended.clone());
            move |said: KeysAnswer| {
                if let Ok(mut line) = serde_json::to_vec(&said)
                    && !ended.load(Ordering::SeqCst)
                {
                    line.push(b'\n');
                    let mut out = out.lock().unwrap_or_else(|e| e.into_inner());
                    // (Cut short, the channel is out of step: it is ended.)
                    if out.write_all(&line).is_err() {
                        let _ = out.shutdown(std::net::Shutdown::Both);
                    }
                }
            }
        };
        if answering.fetch_add(1, Ordering::SeqCst) >= MAX_ANSWERING {
            answering.fetch_sub(1, Ordering::SeqCst);
            write(KeysAnswer { id: ask.id, answer: None });
            continue;
        }
        let (answer, answering, ended) = (answer.clone(), answering.clone(), ended.clone());
        let started = std::thread::Builder::new().name("armada-keys-ask".into()).spawn({
            let answering = answering.clone();
            move || {
                let reply = (!ended.load(Ordering::SeqCst))
                    .then(|| B64.decode(&ask.msg).ok())
                    .flatten()
                    .filter(|m| m.len() <= MAX_AGENT_MESSAGE && matches!(m.first(), Some(&REQUEST_IDENTITIES | &SIGN_REQUEST)))
                    .and_then(|msg| answer(&ask.terminal, &msg));
                write(KeysAnswer { id: ask.id, answer: reply.map(|r| B64.encode(r)) });
                answering.fetch_sub(1, Ordering::SeqCst);
            }
        });
        if started.is_err() {
            answering.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// This desktop's answerer for host `label` (reached at `address`): Olo Passwords on Olo,
/// asked as for a host (it asks the person by the host's name and address, and says which
/// terminal); the desktop's own SSH agent elsewhere. `key` is the connection's
/// [`ArmadaConn::host_identity`]: Passwords keeps the person's answer for that machine, and
/// asks again about another one at the address.
pub fn desktop_answerer(label: String, address: String, key: Option<String>) -> Answerer {
    let on_olo = std::env::var_os("OLO_SESSION").is_some();
    Arc::new(move |terminal: &str, msg: &[u8]| {
        // (Under test, never the person's keys: `transport::test_roads`.)
        #[cfg(test)]
        crate::transport::test_roads::desktop_keys();
        if on_olo {
            // (The terminal by its agent's name: `TREE/HANDLE#CONN`. Said on its own: in the
            // host's name it read "Build Box (term-1) (you@build.example)".)
            let handle = terminal.split_once('/').map_or(terminal, |(_, h)| h).split('#').next().unwrap_or_default();
            let origin = olo_keychain::SshOrigin { host: label.clone(), address: address.clone(), terminal: (!handle.is_empty()).then(|| handle.to_owned()), key: key.clone() };
            olo_keychain::agent::answer(msg, Some(&origin), &|request| olo_keychain::call(&request).ok())
        } else {
            desktop_agent(msg)
        }
    })
}

/// The desktop's own SSH agent: `SSH_AUTH_SOCK`'s, else 1Password's.
fn desktop_agent_socket() -> Option<PathBuf> {
    let named = std::env::var_os("SSH_AUTH_SOCK").filter(|v| !v.is_empty()).map(PathBuf::from);
    let onepassword = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".1password/agent.sock"));
    named.into_iter().chain(onepassword).find(|p| p.exists())
}

/// `msg` put to the desktop's SSH agent; its reply.
fn desktop_agent(msg: &[u8]) -> Option<Vec<u8>> {
    agent_at(&desktop_agent_socket()?, msg)
}

/// `msg` put to the SSH agent listening at `socket`; its reply.
pub(crate) fn agent_at(socket: &std::path::Path, msg: &[u8]) -> Option<Vec<u8>> {
    agent_at_until(socket, msg, std::time::Instant::now() + WRITE_WAIT)
}

fn agent_at_until(socket: &std::path::Path, msg: &[u8], deadline: std::time::Instant) -> Option<Vec<u8>> {
    let mut framed = (msg.len() as u32).to_be_bytes().to_vec();
    framed.extend_from_slice(msg);
    let mut agent = crate::transport::local_request(socket, &framed, deadline).ok()?;
    // The person may need a minute to answer after the request arrives.
    agent.set_read_timeout(Some(std::time::Duration::from_secs(60))).ok()?;
    let mut len = [0u8; 4];
    agent.read_exact(&mut len).ok()?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_AGENT_MESSAGE {
        return None;
    }
    let mut reply = vec![0u8; len];
    agent.read_exact(&mut reply).ok()?;
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reconnected_host_keeps_its_pending_requests_without_blocking_another_host() {
        use std::sync::mpsc;
        use std::time::Duration;

        const LIMIT: Duration = Duration::from_secs(10);
        let (entered, waiting) = mpsc::channel();
        let (returned, finished) = mpsc::channel();
        let blocked: Answerer = Arc::new(move |_, _| {
            let (release, resume) = mpsc::channel();
            entered.send(release).ok()?;
            resume.recv_timeout(LIMIT).ok()?;
            Some(Vec::new())
        });
        let immediate: Answerer = Arc::new(|_, _| Some(Vec::new()));
        let dir = crate::test_dir::TestDir::new("desktop-slots");
        let host = crate::heard_while_listed::local("work", &dir.join("first.sock"));
        std::thread::scope(|scope| {
            let first = for_host(&host, blocked);
            for _ in 0..8 {
                let (request, returned) = (first.clone(), returned.clone());
                scope.spawn(move || {
                    let _ = request("pending", &[]);
                    let _ = returned.send(());
                });
            }
            let mut pending: Vec<_> = (0..8).map(|_| waiting.recv_timeout(LIMIT).unwrap()).collect();
            drop(first);

            let other = crate::heard_while_listed::local("work", &dir.join("second.sock"));
            let other = for_host(&other, immediate.clone());
            assert!(other("independent", &[]).is_some());
            for _ in 0..2 {
                let again = for_host(&host, immediate.clone());
                assert!(again("reconnected", &[]).is_none());
            }

            pending.pop().unwrap().send(()).unwrap();
            finished.recv_timeout(LIMIT).unwrap();
            let again = for_host(&host, immediate);
            assert!(again("one slot open", &[]).is_some());
            for release in pending {
                release.send(()).unwrap();
            }
        });
    }

    /// A host that asks more at once than this desktop answers is told nothing for the
    /// rest, at once: each ask started a thread, and a prompt of Passwords', with no end.
    #[test]
    fn a_host_asking_too_much_at_once_is_answered_nothing() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting = asked.clone();
        let answer: Answerer = Arc::new(move |_terminal: &str, _msg: &[u8]| {
            counting.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = held.lock().unwrap().recv();
            Some(vec![12, 0, 0, 0, 0])
        });
        let (daemon, ours) = UnixStream::pair().unwrap();
        let out = Arc::new(Mutex::new(ours.try_clone().unwrap()));
        std::thread::spawn(move || serve(ours, out, answer));
        let mut daemon_out = daemon.try_clone().unwrap();
        let mut lines = BufReader::new(daemon);
        daemon_out.write_all(b"{\"ready\":1}\n").unwrap();
        for id in 1..=12u64 {
            let ask = KeysAsk { id, terminal: "t/build#1".into(), msg: B64.encode([REQUEST_IDENTITIES]) };
            daemon_out.write_all(format!("{}\n", serde_json::to_string(&ask).unwrap()).as_bytes()).unwrap();
        }
        let mut refused = Vec::new();
        for _ in 0..4 {
            let mut line = String::new();
            lines.read_line(&mut line).unwrap();
            let said: KeysAnswer = serde_json::from_str(&line).unwrap();
            assert_eq!(said.answer, None);
            refused.push(said.id);
        }
        assert_eq!(refused, vec![9, 10, 11, 12]);
        drop(release);
        for _ in 0..8 {
            let mut line = String::new();
            lines.read_line(&mut line).unwrap();
            assert!(serde_json::from_str::<KeysAnswer>(&line).unwrap().answer.is_some());
        }
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 8);
    }

    #[test]
    fn a_full_local_listener_does_not_hold_a_desktop_reply() {
        use std::os::fd::AsRawFd as _;
        use std::time::{Duration, Instant};

        let dir = crate::test_dir::TestDir::new("busy-desktop");
        let socket = dir.join("busy.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        // SAFETY: this test owns the listener. One pending connection fills its queue.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _queued = UnixStream::connect(&socket).unwrap();
        let (done, answer) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = done.send(agent_at_until(&socket, &[], Instant::now() + Duration::from_millis(120)));
        });
        let result = answer.recv_timeout(Duration::from_secs(3));
        drop(listener);
        worker.join().unwrap();
        assert_eq!(result, Ok(None), "the desktop waited for a local service to accept the connection");
    }

    /// An SSH agent of the desktop's (as 1Password's would be) answers what a host's
    /// terminal asks through the channel, and a message other than listing or signing
    /// never reaches it.
    #[test]
    fn the_desktop_agent_answers_a_terminals_ask_and_nothing_else_reaches_it() {
        let dir = crate::test_dir::TestDir::new("keys-test");
        let sock = dir.join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let seen = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let heard = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut len = [0u8; 4];
                if stream.read_exact(&mut len).is_err() {
                    continue;
                }
                let mut msg = vec![0u8; u32::from_be_bytes(len) as usize];
                stream.read_exact(&mut msg).unwrap();
                heard.lock().unwrap().push(msg);
                // (One key's worth of answer: none, in the agent's own form.)
                stream.write_all(&[0, 0, 0, 5, 12, 0, 0, 0, 0]).unwrap();
            }
        });
        let answer: Answerer = Arc::new(move |_terminal: &str, msg: &[u8]| agent_at(&sock, msg));
        let (daemon, ours) = UnixStream::pair().unwrap();
        let out = Arc::new(Mutex::new(ours.try_clone().unwrap()));
        std::thread::spawn(move || serve(ours, out, answer));
        let mut daemon_out = daemon.try_clone().unwrap();
        let mut lines = BufReader::new(daemon);
        daemon_out.write_all(b"{\"ready\":1}\n").unwrap();
        for (id, msg) in [(1u64, vec![REQUEST_IDENTITIES]), (2, vec![17, 0, 0, 0, 0])] {
            let ask = KeysAsk { id, terminal: "t/build#1".into(), msg: B64.encode(&msg) };
            daemon_out.write_all(format!("{}\n", serde_json::to_string(&ask).unwrap()).as_bytes()).unwrap();
            let mut line = String::new();
            lines.read_line(&mut line).unwrap();
            let said: KeysAnswer = serde_json::from_str(&line).unwrap();
            assert_eq!(said.id, id);
            match id {
                1 => assert_eq!(B64.decode(said.answer.unwrap()).unwrap(), vec![12, 0, 0, 0, 0]),
                _ => assert_eq!(said.answer, None, "adding a key (17) is never put to the desktop"),
            }
        }
        assert_eq!(*seen.lock().unwrap(), vec![vec![REQUEST_IDENTITIES]]);
    }
}
