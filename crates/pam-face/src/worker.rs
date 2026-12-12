//! Keep the bus and its threads out of the PAM caller's signal handling.

use std::{
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
    time::Duration,
};

const LOOK_MS: u32 = 3000;
const SERVICE: &str = "org.olo.Face1";
const PATH: &str = "/org/olo/Face1";

enum Event {
    Looking(Sender<()>),
    Done(Option<String>),
}

pub(super) struct Request {
    events: Receiver<Event>,
    worker: JoinHandle<()>,
}

pub(super) fn start(bus: Option<String>, user: String) -> std::io::Result<Request> {
    let (tx, events) = mpsc::channel();
    let worker = thread::Builder::new().spawn(move || {
        // sudo blocks SIGCHLD on its own thread while it forks and sets
        // up its event loop. A bus thread could take the signal instead.
        // Block it and the other signals here before zbus starts any pools.
        // SAFETY: sigfillset initializes the set. pthread_sigmask changes
        // only this thread's mask and we don't need its previous value.
        let blocked = unsafe {
            let mut all = std::mem::MaybeUninit::uninit();
            libc::sigfillset(all.as_mut_ptr()) == 0 && libc::pthread_sigmask(libc::SIG_BLOCK, all.as_ptr(), std::ptr::null_mut()) == 0
        };
        let reply = if blocked { ask(bus.as_deref(), &user, &tx) } else { None };
        // The connection has dropped by the time the caller hears Done.
        let _ = tx.send(Event::Done(reply));
    })?;
    Ok(Request { events, worker })
}

impl Request {
    pub(super) fn wait(self, looking: impl FnOnce()) -> Option<String> {
        // Only the caller may use PAM's conversation. If the bus stalls,
        // drop the handle and let the masked worker finish on its own.
        let mut event = self.events.recv_timeout(Duration::from_secs(2)).ok()?;
        if let Event::Looking(resume) = event {
            looking();
            resume.send(()).ok()?;
            event = self.events.recv_timeout(Duration::from_millis(u64::from(LOOK_MS) + 3000)).ok()?;
        }
        let Event::Done(reply) = event else { return None };
        self.worker.join().ok()?;
        reply
    }
}

fn ask(bus: Option<&str>, user: &str, events: &Sender<Event>) -> Option<String> {
    let conn = match bus {
        Some(a) => zbus::blocking::connection::Builder::address(a).ok()?.build(),
        None => zbus::blocking::Connection::system(),
    }
    .ok()?;
    let status = conn.call_method(Some(SERVICE), PATH, Some(SERVICE), "Status", &(user,)).ok()?.body().deserialize::<String>().ok()?;
    if !status.contains("\"camera\":true") || status.contains("\"enrolled\":0") {
        return None;
    }
    let (resume, ready) = mpsc::channel();
    events.send(Event::Looking(resume)).ok()?;
    ready.recv().ok()?;
    let reply = conn.call_method(Some(SERVICE), PATH, Some(SERVICE), "Verify", &(user, LOOK_MS)).ok()?;
    reply.body().deserialize().ok()
}
