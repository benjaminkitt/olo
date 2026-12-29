//! An OTalk program panel belongs to the exact Rex pane and process
//! that opened it. No app, capability or file association is installed.
mod request;
mod save;
mod upload;

use super::program_source;
use anyhow::{Result, anyhow, bail, ensure};
use otalk_kit::{
    program_panel::{self, Event, Handle, Page},
    program_ui::{self, Origin},
};
use request::{Mode, Request};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Semaphore, oneshot, watch};

const EXPIRED: &str = "This panel is no longer available in this pane.";
const BUSY: &str = "Wait for the previous panel update to finish.";
const MAX_REPLIES: usize = 16;

static COMPILERS: Semaphore = Semaphore::const_new(3);
// Leave space for changes and closes even if every panel has a reader.
static READERS: Semaphore = Semaphore::const_new(16);

pub(crate) fn install() -> Result<()> {
    let desk = Arc::new(Desk::default());
    program_ui::install(move |origin, wire| {
        let desk = desk.clone();
        async move {
            desk.request(origin, &wire).await.map_err(|err| {
                // A diagnostic may be printed in the originating terminal.
                err.to_string().chars().filter(|c| !c.is_control()).take(320).collect::<String>()
            })
        }
    })
    .map_err(|e| anyhow!(e))
}

fn key() -> Result<String> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|_| anyhow!("Could not assign a panel ID."))?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Default)]
struct Desk {
    windows: Mutex<HashMap<String, Arc<Panel>>>,
    uploads: upload::Uploads,
}

struct Document {
    source: String,
    assets: BTreeMap<String, Vec<u8>>,
}

struct Panel {
    id: String,
    origin: Origin,
    mode: Mode,
    cancel: Arc<AtomicBool>,
    turn: tokio::sync::Mutex<()>,
    inner: Mutex<Inner>,
    changed: watch::Sender<u64>,
}

#[derive(Default)]
struct Inner {
    handle: Option<Handle>,
    // The renderer numbers every attempt. The program sees a new
    // revision only after the replacement reached the screen.
    sequence: u64,
    revision: u64,
    current: Option<(u64, Arc<Document>)>,
    pending: Option<Pending>,
    results: VecDeque<Value>,
    closed: bool,
}

struct Pending {
    sequence: u64,
    document: Arc<Document>,
    ready: oneshot::Sender<Result<u64>>,
}

fn result(panel: &str, revision: u64, status: &str) -> Value {
    json!({"panel":panel,"revision":revision,"status":status})
}

fn answer(body: Value) -> Value {
    json!({"ok":true,"stdout":format!("{body}\n")})
}

impl Desk {
    async fn request(self: &Arc<Self>, origin: Origin, wire: &str) -> Result<Value> {
        ensure!(origin.current(), "{EXPIRED}");
        let request = match request::parse(wire)? {
            Request::Begin { size } => return self.uploads.begin(origin, size),
            Request::Chunk { upload, index, data } => return self.uploads.chunk(&origin, &upload, index, &data),
            Request::Commit { upload } => {
                let body = self.uploads.finish(&origin, &upload)?;
                let request = request::parse(&body)?;
                ensure!(matches!(request, Request::Open { .. } | Request::Update { .. }), "Expected a panel or a replacement.");
                request
            }
            req => req,
        };
        match request {
            Request::Probe => Ok(json!({"ok":true})),
            Request::Open { source, assets, mode, saved } => {
                ensure!(origin.visible(), "Open a panel from a visible Rex terminal.");
                let id = key()?;
                let window = Arc::new(Panel {
                    id: id.clone(),
                    origin,
                    mode,
                    turn: tokio::sync::Mutex::new(()),
                    cancel: Arc::new(AtomicBool::new(false)),
                    inner: Mutex::default(),
                    changed: watch::channel(0).0,
                });
                {
                    let mut all = self.windows.lock().unwrap();
                    // A dismissed question keeps its final reply for next.
                    // Bound that backlog separately from the open windows.
                    ensure!(all.len() < 32, "Collect pending panel answers or wait for them to expire.");
                    let mut open = 0;
                    let mut mine = 0;
                    for p in all.values() {
                        if !p.inner.lock().unwrap().closed {
                            open += 1;
                            mine += usize::from(p.origin.same(&window.origin));
                        }
                    }
                    ensure!(open < 16 && mine < 4, "Close an existing panel before opening another.");
                    ensure!(!all.contains_key(&id), "Could not assign a panel ID.");
                    all.insert(id.clone(), window.clone());
                }
                self.watch(window.clone());
                match window.show(Document { source, assets }, saved, true).await {
                    Ok(revision) => Ok(answer(result(&id, revision, "opened"))),
                    Err(e) => {
                        self.remove(&window);
                        Err(e)
                    }
                }
            }
            Request::Update { panel, source, assets } => {
                let window = self.lookup(&origin, &panel)?;
                let revision = window.show(Document { source, assets }, None, false).await?;
                Ok(answer(result(&panel, revision, "updated")))
            }
            Request::Next { panel, wait } => {
                let window = self.lookup(&origin, &panel)?;
                // A cancelled CLI can leave its long wait in flight. Only
                // a separate, immediate read can consume the reply.
                if wait {
                    return Ok(json!({"ok":true,"ready":window.wait_for_reply().await?}));
                }
                let value = window.take_reply()?;
                ensure!(window.origin.current(), "{EXPIRED}");
                if matches!(value["status"].as_str(), Some("closed" | "approved" | "declined")) {
                    self.remove(&window);
                }
                Ok(answer(value))
            }
            Request::Close { panel } => {
                let window = self.lookup(&origin, &panel)?;
                let revision = window.inner.lock().unwrap().begin_close()?;
                self.remove(&window);
                Ok(answer(result(&panel, revision, "closed")))
            }
            _ => bail!("Invalid program panel transfer."),
        }
    }

    fn lookup(&self, origin: &Origin, id: &str) -> Result<Arc<Panel>> {
        let window = self.windows.lock().unwrap().get(id).cloned().ok_or_else(|| anyhow!(EXPIRED))?;
        ensure!(window.origin.same(origin) && window.origin.current(), "{EXPIRED}");
        Ok(window)
    }

    fn remove(&self, window: &Panel) {
        let mut table = self.windows.lock().unwrap();
        if table.get(&window.id).is_some_and(|p| std::ptr::eq(p.as_ref(), window)) {
            table.remove(&window.id);
        }
        drop(table);
        window.retire();
    }

    fn watch(self: &Arc<Self>, window: Arc<Panel>) {
        let desk = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut change = window.changed.subscribe();
            let finished = async {
                loop {
                    if window.cancel.load(Ordering::Acquire) {
                        return;
                    }
                    if window.inner.lock().unwrap().closed {
                        break;
                    }
                    if change.changed().await.is_err() {
                        return;
                    }
                }
                // Give the program time to collect a final answer without
                // holding on to a window or VM after the user closes it.
                let drain = async {
                    while !window.cancel.load(Ordering::Acquire) {
                        if change.changed().await.is_err() {
                            break;
                        }
                    }
                };
                let _ = tokio::time::timeout(Duration::from_secs(120), drain).await;
            };
            tokio::select! { _=window.origin.ended()=>(), _=finished=>() }
            if let Some(manager) = desk.upgrade() {
                manager.remove(&window);
            }
        });
    }
}

impl Inner {
    fn begin_close(&mut self) -> Result<u64> {
        ensure!(!self.closed, "The panel has closed. Use next to collect the final reply.");
        let revision = self.revision;
        ensure!(revision > 0, "The panel is still opening.");
        self.closed = true;
        Ok(revision)
    }

    fn stop(&mut self) -> Option<Handle> {
        self.closed = true;
        self.current = None;
        self.pending = None;
        self.handle.take()
    }
}

impl Panel {
    fn retire(&self) {
        if self.cancel.swap(true, Ordering::AcqRel) {
            return;
        }
        let handle = {
            let mut inner = self.inner.lock().unwrap();
            inner.results.clear();
            inner.stop()
        };
        if let Some(handle) = handle {
            handle.close();
        }
        self.changed.send_modify(|n| *n += 1);
    }

    fn event(&self, event: Event) {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return;
        }
        match event {
            Event::Presented(rev) | Event::Failed(rev, _) => {
                if inner.pending.as_ref().is_none_or(|pending| pending.sequence != rev) {
                    return;
                }
                let pending = inner.pending.take().unwrap();
                if let Event::Failed(_, message) = event {
                    let _ = pending.ready.send(Err(anyhow!(message)));
                } else {
                    inner.current = Some((rev, pending.document));
                    inner.revision += 1;
                    let _ = pending.ready.send(Ok(inner.revision));
                }
                return;
            }
            _ => {}
        }
        let current = inner.current.as_ref().map_or(0, |(sequence, _)| *sequence);
        let (status, values, close) = match event {
            Event::Send(rev, v) if rev == current && self.mode != Mode::Approval => ("sent", Some(v), false),
            Event::Approve(rev, v) if rev == current && self.mode == Mode::Approval => ("approved", Some(v), true),
            Event::Decline(rev) if rev == current && self.mode == Mode::Approval => ("declined", None, true),
            Event::Dismissed => ("closed", None, true),
            _ => return,
        };
        if !close && inner.results.len() >= MAX_REPLIES {
            if let Some(handle) = &inner.handle {
                handle.notice("The program hasn’t collected your earlier replies. Try again shortly.".into());
            }
            return;
        }
        let mut reply = result(&self.id, inner.revision, status);
        if let Some(values) = values {
            reply["values"] = values;
        }
        inner.results.push_back(reply);
        let handle = if close { inner.stop() } else { None };
        drop(inner);
        if let Some(handle) = handle {
            handle.close();
        }
        self.changed.send_modify(|n| *n += 1);
    }

    fn take_reply(&self) -> Result<Value> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(reply) = inner.results.pop_front() {
            return Ok(reply);
        }
        ensure!(!inner.closed && inner.revision > 0, "{EXPIRED}");
        Ok(result(&self.id, inner.revision, "empty"))
    }

    async fn wait_for_reply(&self) -> Result<bool> {
        let mut signal = self.changed.subscribe();
        let _reader = READERS.try_acquire().map_err(|_| anyhow!("Too many programs are waiting for replies."))?;
        let until = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            ensure!(self.origin.current(), "{EXPIRED}");
            {
                let inner = self.inner.lock().unwrap();
                if !inner.results.is_empty() {
                    return Ok(true);
                }
                ensure!(!inner.closed, "{EXPIRED}");
            }
            if tokio::time::timeout_at(until, signal.changed()).await.is_err() {
                return Ok(false);
            }
        }
    }

    async fn show(self: &Arc<Self>, document: Document, saved: Option<Value>, first: bool) -> Result<u64> {
        let _turn = self.turn.try_lock().map_err(|_| anyhow!(BUSY))?;
        let _permit = COMPILERS.try_acquire().map_err(|_| anyhow!("Rex is already preparing several panels. Try again shortly."))?;
        ensure!(!self.inner.lock().unwrap().closed, "{EXPIRED}");
        let saved = if first {
            saved
        } else {
            let handle = self.inner.lock().unwrap().handle.clone().ok_or_else(|| anyhow!(EXPIRED))?;
            let snapshot = tokio::time::timeout(Duration::from_secs(3), handle.snapshot()).await.ok().flatten().ok_or_else(|| anyhow!("Wait for the current edit and retry the update."))?;
            Some(snapshot)
        };
        let document = Arc::new(document);
        let source = document.clone();
        let cancelled = self.cancel.clone();
        let desktop = tokio::task::spawn_blocking(move || program_source::build(&source.source, &source.assets, cancelled, saved)).await??;
        ensure!(self.origin.current() && (!first || self.origin.visible()), "{EXPIRED}");
        let (ready, wait) = oneshot::channel();
        let (page, handle) = {
            let mut inner = self.inner.lock().unwrap();
            ensure!(!inner.closed, "{EXPIRED}");
            ensure!(first == inner.handle.is_none() && inner.pending.is_none(), "{BUSY}");
            inner.sequence += 1;
            let revision = inner.sequence;
            inner.pending = Some(Pending { sequence: revision, document, ready });
            (Page { revision, desktop }, inner.handle.clone())
        };
        if let Some(handle) = handle {
            if !handle.update(page) {
                self.retire();
                bail!(EXPIRED)
            }
        } else {
            let notify = Arc::downgrade(self);
            let save = notify.clone();
            let mode = match self.mode {
                Mode::Panel => program_panel::Mode::Panel,
                Mode::Form => program_panel::Mode::Form,
                Mode::Approval => program_panel::Mode::Approval,
            };
            let handle = program_panel::open(
                self.origin.label(),
                mode,
                page,
                move |event| {
                    if let Some(p) = notify.upgrade() {
                        p.event(event)
                    }
                },
                move |revision, state, cx| save::choose(&save, revision, state, cx),
            );
            let mut inner = self.inner.lock().unwrap();
            if inner.closed {
                handle.close();
                bail!(EXPIRED)
            }
            inner.handle = Some(handle);
        }
        match tokio::time::timeout(Duration::from_secs(12), wait).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => bail!(EXPIRED),
            Err(_) => {
                self.retire();
                bail!("Rex couldn’t display the panel in time.")
            }
        }
    }
}
