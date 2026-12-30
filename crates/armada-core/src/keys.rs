//! The keys channels of the people's app runs (`olo_armada_proto::keys`): what a
//! terminal's SSH agent asks its typist's desktop, and the answers.

use std::collections::HashMap;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use olo_armada_proto::keys::{KeysAnswer, KeysAsk, KeysReady, MAX_AGENT_MESSAGE, MAX_KEYS_LINE};

use crate::endpoints::read_line_bounded;

/// The most requests one channel has waiting on its desktop at once.
const MAX_PENDING: usize = 8;

/// One app run's channel.
pub struct KeysChannel {
    pub writer: String,
    pub generation: u64,
    /// Its writes, one line at a time, each within a deadline (a desktop that stops
    /// reading fills the socket: a write held there held the lock with it).
    out: Mutex<UnixStream>,
    /// A copy of the socket for ending it, which takes no lock: a write held in `out`
    /// is cut, not waited on.
    cut: UnixStream,
    pending: Mutex<HashMap<u64, mpsc::SyncSender<Option<Vec<u8>>>>>,
    next: AtomicU64,
    closed: AtomicBool,
}

impl KeysChannel {
    /// Asks the desktop: agent message `msg` for terminal `terminal`, on SSH connection
    /// `conn` of it; its reply, or None (no answer by `deadline`, the channel gone, too
    /// many waiting, or the desktop had nothing to answer with).
    pub fn ask(&self, terminal: &str, conn: u64, msg: &[u8], deadline: Instant) -> Option<Vec<u8>> {
        if self.closed.load(Ordering::SeqCst) || msg.len() > MAX_AGENT_MESSAGE {
            return None;
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending.len() >= MAX_PENDING {
                return None;
            }
            pending.insert(id, tx);
        }
        let ask = KeysAsk { id, terminal: format!("{terminal}#{conn}"), msg: B64.encode(msg) };
        let sent = serde_json::to_vec(&ask).ok().is_some_and(|mut line| {
            line.push(b'\n');
            self.send(&line, deadline)
        });
        let answer = if sent { rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok().flatten() } else { None };
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        answer
    }

    /// `line` written whole by `deadline`, or the channel is no good (a line cut short
    /// leaves the desktop out of step): it is closed.
    fn send(&self, line: &[u8], deadline: Instant) -> bool {
        // (Another's line being written ends by its own deadline, or as the channel is cut.)
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        let whole = write_by(&mut out, line, deadline);
        drop(out);
        if !whole {
            self.close();
        }
        whole
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // (Whoever waits is answered at once: nothing.)
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let _ = self.cut.shutdown(std::net::Shutdown::Both);
    }
}

/// `line` written whole to `out` by `deadline`.
pub(crate) fn write_by(out: &mut UnixStream, line: &[u8], deadline: Instant) -> bool {
    let mut at = 0;
    while at < line.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || out.set_write_timeout(Some(left)).is_err() {
            break;
        }
        match std::io::Write::write(out, &line[at..]) {
            Ok(0) => break,
            Ok(n) => at += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    at == line.len()
}

#[derive(Default)]
pub struct KeysRegistry {
    channels: Mutex<HashMap<String, Arc<KeysChannel>>>,
    generations: AtomicU64,
}

impl KeysRegistry {
    /// The channel of app run `writer`, if it has one open now.
    pub fn channel(&self, writer: &str) -> Option<Arc<KeysChannel>> {
        self.channels.lock().unwrap_or_else(|e| e.into_inner()).get(writer).cloned()
    }

    /// Serves `writer`'s channel on `out`/`reader` till it closes: it replaces any older
    /// one of the same writer, and on closing removes itself alone (a newer one stays).
    pub fn serve(&self, writer: &str, out: UnixStream, mut reader: BufReader<UnixStream>) {
        let generation = self.generations.fetch_add(1, Ordering::SeqCst) + 1;
        let (Ok(write_half), Ok(cut)) = (out.try_clone(), out.try_clone()) else { return };
        let chan = Arc::new(KeysChannel {
            writer: writer.to_owned(),
            generation,
            out: Mutex::new(write_half),
            cut,
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        });
        let ready = serde_json::to_vec(&KeysReady { ready: generation }).unwrap_or_default();
        // (In the registry before the desktop is told it is ready, and its writes held till
        // it is: told first, a desktop's first list went to no channel, or to the one this
        // replaces; registered first with its writes free, an ask went out ahead of ready.)
        let mut out_held = chan.out.lock().unwrap_or_else(|e| e.into_inner());
        // (The one it replaces is closed after the registry's lock is let go.)
        let old = self.channels.lock().unwrap_or_else(|e| e.into_inner()).insert(writer.to_owned(), chan.clone());
        if let Some(old) = old {
            old.close();
        }
        let told = write_by(&mut out_held, &[ready.as_slice(), b"\n"].concat(), Instant::now() + Duration::from_secs(10));
        drop(out_held);
        if !told {
            chan.close();
            let mut channels = self.channels.lock().unwrap_or_else(|e| e.into_inner());
            if channels.get(writer).is_some_and(|c| c.generation == generation) {
                channels.remove(writer);
            }
            return;
        }
        while let Some(line) = read_line_bounded(&mut reader, MAX_KEYS_LINE) {
            let Ok(answer) = serde_json::from_slice::<KeysAnswer>(&line) else { break };
            let bytes = answer.answer.and_then(|a| B64.decode(a).ok()).filter(|b| !b.is_empty() && b.len() <= MAX_AGENT_MESSAGE);
            if let Some(waiting) = chan.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&answer.id) {
                let _ = waiting.try_send(bytes);
            }
        }
        chan.close();
        let mut channels = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        if channels.get(writer).is_some_and(|c| c.generation == generation) {
            channels.remove(writer);
        }
    }

    /// Ends every channel (the daemon is handing over to its next build: they are opened
    /// again to it).
    pub fn close_all(&self) {
        let all: Vec<_> = self.channels.lock().unwrap_or_else(|e| e.into_inner()).drain().collect();
        for (_, chan) in all {
            chan.close();
        }
    }
}

/// How long a desktop has to list its keys, and to sign (a person may be asked).
pub const LIST_WAIT: Duration = Duration::from_secs(10);
pub const SIGN_WAIT: Duration = Duration::from_secs(60);

#[cfg(test)]
mod tests {
    use super::*;

    /// A desktop that stops reading its channel holds no terminal's ssh past its deadline,
    /// and no reload: a write held in a full socket kept the channel's lock, which closing
    /// it waited for.
    #[test]
    fn a_desktop_that_stops_reading_holds_nothing() {
        let registry = Arc::new(KeysRegistry::default());
        let (daemon_end, desktop) = UnixStream::pair().unwrap();
        let reader = BufReader::new(daemon_end.try_clone().unwrap());
        let serving = registry.clone();
        std::thread::spawn(move || serving.serve("app-1", daemon_end, reader));
        // (Its ready line read, then nothing more.)
        read_line_bounded(&mut BufReader::new(desktop.try_clone().unwrap()), 1024).unwrap();
        let chan = registry.channel("app-1").unwrap();
        let big = vec![7u8; MAX_AGENT_MESSAGE];
        let started = Instant::now();
        let asking: Vec<_> = (0..4)
            .map(|n| {
                let (chan, big) = (chan.clone(), big.clone());
                std::thread::spawn(move || chan.ask("term-1", n, &big, Instant::now() + Duration::from_secs(2)))
            })
            .collect();
        for asked in asking {
            assert_eq!(asked.join().unwrap(), None);
        }
        assert!(started.elapsed() < Duration::from_secs(6), "asks waited {:?}", started.elapsed());
        drop(desktop);

        // (And closed, as a reload closes every channel, while a write to it is held: its
        // asker is let go at once, and the reload isn't held till the ask's deadline.)
        let (daemon_end, desktop) = UnixStream::pair().unwrap();
        let reader = BufReader::new(daemon_end.try_clone().unwrap());
        let serving = registry.clone();
        std::thread::spawn(move || serving.serve("app-2", daemon_end, reader));
        read_line_bounded(&mut BufReader::new(desktop.try_clone().unwrap()), 1024).unwrap();
        let chan = registry.channel("app-2").unwrap();
        let asking = {
            let chan = chan.clone();
            std::thread::spawn(move || chan.ask("term-1", 9, &big, Instant::now() + Duration::from_secs(30)))
        };
        let by = Instant::now() + Duration::from_secs(5);
        while chan.out.try_lock().is_ok() && Instant::now() < by {
            std::thread::yield_now();
        }
        assert!(chan.out.try_lock().is_err(), "no write was held when the channel was closed");
        let closing = Instant::now();
        registry.close_all();
        assert_eq!(asking.join().unwrap(), None);
        // (Held, it waits for the ask's deadline, 30 s: 10 s leaves a busy computer room.)
        assert!(closing.elapsed() < Duration::from_secs(10), "closing waited {:?}", closing.elapsed());
        drop(desktop);
    }
}
