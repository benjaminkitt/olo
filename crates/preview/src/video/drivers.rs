//! A window can drop its video while the worker is still opening a driver.
//! Stop those workers together at quit, before the loader frees the drivers.

use super::Shared;
use olo_sync::{Condvar, Mutex};
use std::sync::{Arc, Once, Weak};
use std::time::{Duration, Instant};

type Player = (Mutex<Shared>, Condvar);

struct Workers {
    closing: bool,
    players: Vec<Weak<Player>>,
}

static WORKERS: Mutex<Workers> = Mutex::new(Workers { closing: false, players: Vec::new() });
static IDLE: Condvar = Condvar::new();

/// The dynamic loader can start releasing a driver's globals before an
/// atexit handler runs. Stop at the end of the app or headless test.
pub(super) fn prepare(player: &Arc<Player>) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| olo_kit::on_looper_exit(shutdown));
    let stop = Arc::downgrade(player);
    let done = stop.clone();
    olo_kit::on_lint_end(move || request_stop(&stop), move |start| wait(start, Some(&done)));
}

pub(super) struct Playing(Weak<Player>);

impl Playing {
    /// An input can take arbitrarily long to open. Only a worker past
    /// that point can enter a driver, and none may start after quit.
    pub(super) fn begin(player: &Arc<Player>) -> Option<Self> {
        let mut workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        if workers.closing {
            return None;
        }
        if olo_kit::is_quitting() {
            return None;
        }
        let player = Arc::downgrade(player);
        workers.players.push(player.clone());
        Some(Self(player))
    }
}

impl Drop for Playing {
    fn drop(&mut self) {
        let mut workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        workers.players.retain(|p| !p.ptr_eq(&self.0));
        IDLE.notify_all();
    }
}

fn request_stop(player: &Weak<Player>) {
    if let Some(player) = player.upgrade() {
        player.0.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        player.1.notify_all();
    }
}

fn shutdown() {
    let start = Instant::now();
    let players = {
        let mut workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        workers.closing = true;
        workers.players.clone()
    };
    for player in &players {
        request_stop(player);
    }
    wait(start, None);
}

fn wait(start: Instant, player: Option<&Weak<Player>>) {
    let busy = |w: &Workers| match player {
        Some(player) => w.players.iter().any(|p| p.ptr_eq(player)),
        None => !w.players.is_empty(),
    };
    let workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    let remaining = Duration::from_secs(10).saturating_sub(start.elapsed());
    let (workers, _) = IDLE.wait_timeout_while(workers, remaining, |w| busy(w)).unwrap_or_else(|e| e.into_inner());
    if busy(&workers) {
        // Like the display thread, a stuck decoder must never race the
        // driver's process destructors.
        eprintln!("video decoder did not stop in 10 seconds");
        // SAFETY: _exit runs no further exit handlers.
        unsafe { libc::_exit(libc::EXIT_FAILURE) };
    }
}
