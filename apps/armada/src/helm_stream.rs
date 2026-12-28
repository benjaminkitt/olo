//! Windows on the same account and daemon share a single watch. The socket
//! threads keep the latest screen. Only visible Helm tiles wake a window.
use super::*;
use olo_armada_proto::helm_preview::{Decoder, FRAME_LIMIT, Frame, MAX_TILES, Reply, Request, Tile};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{
    Condvar, Mutex, Weak,
    atomic::{AtomicU64, Ordering},
};

static CHANNELS: Mutex<Vec<Weak<Channel>>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(1);

struct Channel {
    host: HostEntry,
    person: UserIdentity,
    epoch: String,
    state: Mutex<State>,
    write: Condvar,
}

struct Window {
    tiles: Vec<Tile>,
    to: olo_kit::Messenger<Msg>,
    queued: bool,
    // Background subscriptions keep images for the next switch.
    background: bool,
    shown: Option<Tile>,
    presence: Option<u64>,
}

#[derive(Default)]
struct State {
    windows: BTreeMap<u64, Window>,
    watch: u64,
    ready: bool,
    detailed: bool,
    priority: (Vec<u16>, Vec<u64>),
    lost: bool,
    tiles: Vec<Tile>,
    screens: HashMap<Tile, Screen>,
    receipts: Vec<Request>,
}

#[derive(Default)]
struct Screen {
    frame: Option<Arc<Frame>>,
    unavailable: bool,
    too_dense: bool,
    pending: bool,
}

impl State {
    fn notify(&mut self, tile: Option<&Tile>) {
        for (&id, window) in &mut self.windows {
            if window.background && !window.queued && tile.is_some() && window.shown.as_ref() == tile
                && tile.and_then(|key| self.screens.get(key)).is_some_and(|s| s.frame.is_some())
            {
                // One wake per visible tile and watch. The window reads
                // the latest revision only if its attach is still cold.
                window.queued = true;
                window.to.send(Msg::Preview(id, self.watch));
            }
            if !window.background && !window.queued && tile.is_none_or(|t| window.tiles.contains(t)) {
                window.queued = true;
                window.to.send(Msg::Helm(Message::Frames(id)));
            }
        }
    }

    fn arrange(&mut self, write: &Condvar) {
        let mut tiles = Vec::new();
        let windows = || self.windows.values();
        let front = windows().filter_map(|w| w.shown.as_ref()).chain(windows().filter(|w| !w.background).flat_map(|w| &w.tiles));
        for tile in front {
            if tiles.len() < MAX_TILES && !tiles.contains(tile) {
                tiles.push(tile.clone());
            }
        }
        let visible = tiles.len();
        for tile in windows().filter(|w| w.background).flat_map(|w| &w.tiles) {
            if tiles.len() == MAX_TILES {
                break;
            }
            if !tiles.contains(tile) {
                tiles.push(tile.clone());
            }
        }
        let channels: Vec<_> = windows().filter_map(|w| w.presence).take(MAX_TILES).collect();
        let same = !self.windows.is_empty() && self.tiles.len() == tiles.len() && self.tiles.iter().all(|tile| tiles.contains(tile));
        if !same {
            self.watch += 1;
            for window in self.windows.values_mut().filter(|w| w.background) {
                window.queued = false;
            }
            self.ready = false;
            self.tiles.clone_from(&tiles);
            self.screens.retain(|key, s| self.detailed && self.tiles.contains(key) && s.frame.is_some());
            self.receipts.retain(|r| matches!(r, Request::Received));
        }
        if self.detailed {
            let indices: Vec<_> = tiles[..visible].iter().map(|t| self.tiles.iter().position(|x| x == t).unwrap() as u16).collect();
            if same && self.priority == (indices.clone(), channels.clone()) {
                return;
            }
            self.priority = (indices, channels);
            self.receipts.retain(|r| !matches!(r, Request::Priority { .. }));
            if !self.tiles.is_empty() {
                self.receipts.push(Request::Priority { watch: self.watch, visible: self.priority.0.clone(), channels: self.priority.1.clone() });
            }
        } else if same {
            return;
        }
        write.notify_one();
    }

    fn receive(&mut self, reply: Reply, write: &Condvar) {
        let index = match &reply {
            Reply::Watching { watch } => {
                self.ready = self.watch == *watch;
                return;
            }
            Reply::Unavailable { watch, tile } | Reply::TooDense { watch, tile } if self.ready && *watch == self.watch => *tile,
            Reply::Frame(f) if self.ready && f.watch == self.watch => f.tile,
            _ => return,
        };
        let Some(tile) = self.tiles.get(index as usize).cloned() else { return };
        let screen = self.screens.entry(tile.clone()).or_default();
        if let Reply::Frame(frame) = reply {
            if screen.pending || screen.unavailable {
                return;
            }
            let revision = frame.revision;
            let mut current = screen.frame.take().map(Arc::unwrap_or_clone);
            let applied = frame.apply(&mut current, &tile);
            screen.frame = current.map(Arc::new);
            if !applied {
                // Keep the last good screen until the host sends a full frame.
                self.receipts.push(Request::Consumed { watch: self.watch, tile: index, revision, applied: false });
                write.notify_one();
                return;
            }
            screen.too_dense = false;
            if self.detailed {
                self.receipts.push(Request::Consumed { watch: self.watch, tile: index, revision, applied: true });
                write.notify_one();
            } else {
                screen.pending = true;
            }
        } else if matches!(reply, Reply::TooDense { .. }) {
            if screen.unavailable || !tile.whole() {
                return;
            }
            *screen = Screen { too_dense: true, ..Default::default() };
        } else {
            *screen = Screen { unavailable: true, ..Default::default() };
        }
        self.notify(Some(&tile));
    }
}

impl Channel {
    fn run(self: Arc<Self>, conn: Arc<ArmadaConn>) {
        if let Ok(socket) = conn.open_helm_preview() {
            let _ = socket.set_write_timeout(Some(std::time::Duration::from_secs(10)));
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let mut input = BufReader::with_capacity(64 << 10, &socket);
                    let mut line = Vec::new();
                    let mut decoder = Decoder::default();
                    loop {
                        line.clear();
                        if input.by_ref().take(FRAME_LIMIT as u64).read_until(b'\n', &mut line).is_err() || line.last() != Some(&b'\n') {
                            break;
                        }
                        let Ok(reply) = serde_json::from_slice(&line) else { break };
                        if matches!(reply, Reply::Frame(_) | Reply::Part { .. }) {
                            let mut state = self.state.lock().unwrap();
                            if state.detailed {
                                state.receipts.push(Request::Received);
                                self.write.notify_one();
                            }
                        }
                        match decoder.accept(reply) {
                            Ok(Some(complete)) => self.state.lock().unwrap().receive(complete, &self.write),
                            Ok(None) => (),
                            Err(_) => break,
                        }
                    }
                    self.lost();
                    let _ = socket.shutdown(Shutdown::Both);
                });
                self.send(&socket);
                let _ = socket.shutdown(Shutdown::Both);
            });
        } else {
            self.lost();
        }
    }

    fn lost(&self) {
        let mut state = self.state.lock().unwrap();
        state.lost = true;
        state.screens.clear();
        state.notify(None);
        self.write.notify_one();
    }

    fn send(&self, mut socket: &UnixStream) {
        let mut sent = 0;
        let mut out_buf: Vec<u8> = Vec::with_capacity(4096);
        loop {
            let mut state = self.write.wait_while(self.state.lock().unwrap(), |s| !s.lost && s.watch == sent && s.receipts.is_empty()).unwrap();
            if state.lost {
                return;
            }
            let done = state.windows.is_empty();
            let commands = if sent != state.watch {
                sent = state.watch;
                if state.detailed {
                    let mut batch = vec![Request::Terminals { watch: sent, terminals: state.tiles.iter().map(Into::into).collect() }];
                    batch.append(&mut state.receipts);
                    batch
                } else {
                    vec![Request::Watch { watch: sent, tiles: state.tiles.clone() }]
                }
            } else {
                std::mem::take(&mut state.receipts)
            };
            drop(state);
            out_buf.clear();
            for command in commands {
                if serde_json::to_writer(&mut out_buf, &command).is_err() {
                    return;
                }
                out_buf.push(b'\n');
            }
            if !out_buf.is_empty() && socket.write_all(&out_buf).is_err() {
                return;
            }
            if done {
                return;
            }
        }
    }
}

pub(crate) struct Lease {
    channel: Arc<Channel>,
    id: u64,
    generation: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.channel.state.lock().unwrap();
        state.windows.remove(&self.id);
        state.arrange(&self.channel.write);
    }
}

impl Lease {
    pub fn start(host: &HostEntry, conn: Arc<ArmadaConn>, epoch: &str, generation: u64, tiles: Vec<Tile>, to: olo_kit::Messenger<Msg>) -> Self {
        Self::open(host, conn, epoch, generation, Window { tiles, to, queued: false, background: false, shown: None, presence: None })
    }

    pub fn background(host: &HostEntry, conn: Arc<ArmadaConn>, epoch: &str, generation: u64, to: olo_kit::Messenger<Msg>) -> Self {
        Self::open(host, conn, epoch, generation, Window { tiles: vec![], to, queued: false, background: true, shown: None, presence: None })
    }

    pub fn hide(&self) {
        let mut state = self.channel.state.lock().unwrap();
        if state.windows.get_mut(&self.id).unwrap().shown.take().is_some() {
            state.arrange(&self.channel.write);
        }
    }

    #[cfg(test)]
    pub fn shown(&self) -> Option<Tile> {
        self.channel.state.lock().unwrap().windows.get(&self.id).and_then(|w| w.shown.clone())
    }

    pub fn watch(&self, tiles: Vec<Tile>, shown: Option<Tile>, presence: Option<u64>) {
        let mut state = self.channel.state.lock().unwrap();
        let window = state.windows.get_mut(&self.id).unwrap();
        if window.tiles != tiles || window.shown != shown || window.presence != presence {
            window.tiles = tiles;
            if window.shown != shown {
                window.queued = false;
            }
            window.shown = shown;
            window.presence = presence;
            state.arrange(&self.channel.write);
        }
    }

    fn open(host: &HostEntry, conn: Arc<ArmadaConn>, epoch: &str, generation: u64, window: Window) -> Self {
        let mut pool = CHANNELS.lock().unwrap();
        pool.retain(|w| w.strong_count() > 0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let detailed = window.background || window.tiles.first().is_some_and(Tile::valid_terminal);
        for channel in pool.iter().filter_map(Weak::upgrade) {
            if channel.host == *host && channel.epoch == epoch && &channel.person == conn.user() {
                let mut state = channel.state.lock().unwrap();
                if state.detailed == detailed && !state.lost && !state.windows.is_empty() {
                    state.windows.insert(id, window);
                    state.arrange(&channel.write);
                    drop(state);
                    return Self { channel, id, generation };
                }
            }
        }
        let channel = Arc::new(Channel { host: host.clone(), epoch: epoch.to_owned(), person: conn.user().clone(), state: Mutex::new(State { detailed, ..Default::default() }), write: Condvar::new() });
        {
            let mut state = channel.state.lock().unwrap();
            state.windows.insert(id, window);
            state.arrange(&channel.write);
        }
        pool.push(Arc::downgrade(&channel));
        drop(pool);
        let reader = channel.clone();
        std::thread::spawn(move || reader.run(conn));
        Self { channel, id, generation }
    }

    pub fn matches(&self, epoch: &str, generation: u64) -> bool {
        self.generation == generation && self.channel.epoch == epoch && !self.channel.state.lock().unwrap().lost
    }

    pub fn replace(&self, tiles: &[Tile]) {
        let mut state = self.channel.state.lock().unwrap();
        let window = state.windows.get_mut(&self.id).unwrap();
        if window.tiles != tiles {
            window.tiles = tiles.to_vec();
            state.arrange(&self.channel.write);
        }
    }

    pub fn arrived(&self, id: u64, watch: u64, tile: &Tile) -> Option<Arc<Frame>> {
        let state = self.channel.state.lock().unwrap();
        if self.id != id || !state.ready || state.lost || state.watch != watch
            || state.windows.get(&id)?.shown.as_ref() != Some(tile)
        {
            return None;
        }
        state.screens.get(tile)?.frame.clone().filter(|f| f.watch == watch)
    }

    pub fn received(&self, id: u64) -> bool {
        if self.id != id {
            return false;
        }
        self.channel.state.lock().unwrap().windows.get_mut(&id).unwrap().queued = false;
        true
    }

    // The first visible window to take this revision releases the sender.
    // A slower window has one pending wake and takes the latest full screen.
    pub fn screen(&self, tile: &Tile) -> Result<Option<Arc<Frame>>, ()> {
        let mut state = self.channel.state.lock().unwrap();
        if state.lost || !state.tiles.contains(tile) {
            return Err(());
        }
        let Some(screen) = state.screens.get_mut(tile) else { return Ok(None) };
        if screen.unavailable || screen.too_dense {
            return Err(());
        }
        let frame = screen.frame.clone();
        if let Some(f) = &frame
            && std::mem::take(&mut screen.pending)
        {
            state.receipts.push(Request::Consumed { watch: f.watch, tile: f.tile, revision: f.revision, applied: true });
            self.channel.write.notify_one();
        }
        Ok(frame)
    }
}
