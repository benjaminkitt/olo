//! A window owns its controls for its whole life. Only a completed VM
//! turn publishes a new description to the window looper.

#[path = "gestures.rs"]
pub(crate) mod gestures;
#[path = "model_access.rs"]
pub(crate) mod model_access;

use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::{Arc, atomic::Ordering, mpsc},
    time::Duration,
};

use olo_kit::{
    Cx, Element, ExternalPaths, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, Menu, MenuBar, ParentElement as _, Proxy, Styled as _, View, agent,
    app_kit::TimerId,
    canvas, div, menu, metrics as m, px, style, theme,
    widgets::{Button, StringView, Tone, alert_card},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Foundation, HubEvent, Offer, Options,
    access::{AccessRequest, Denied, Panel},
    agent::Job,
    controls::{
        Controls, Props as _, keypad,
        platform::{Platform, Sample},
    },
    files::Cancellation,
    inputs::SavedInput,
    request_notice::{self, Notice},
    timing::{Capture, Jobs, Staging, monotonic_us},
    worker::{Completed, Notify, Opening, Picture, Request, Starting, Task, Worker},
};

#[derive(Serialize, Deserialize)]
pub(crate) struct Snapshot {
    pub(crate) version: u32,
    pub(crate) app: String,
    pub(crate) window: u64,
    // This process uses the epoch to reject a handoff captured before
    // revocation. A fresh window checks access at its own store.
    #[serde(default)]
    pub(crate) access_epoch: u64,
    #[serde(default)]
    pub(crate) revision: Option<String>,
    pub(crate) size: (f32, f32),
    #[serde(default)]
    pub(crate) native: Value,
    pub(crate) state: Arc<Value>,
    pub(crate) inputs: HashMap<String, SavedInput>,
    pub(crate) scroll: HashMap<String, (f32, f32)>,
}

pub(crate) enum Message {
    ModelAccess(model_access::Reply),
    DeferredUpdate(Result<(), String>),
    UpdateNotice,
    Request(Option<(Job, Notice)>),
    AccessChanged,
    Documents(crate::controls::platform::DocumentReply),
    Compared(u64, Vec<std::path::PathBuf>, usize),
    About,
    NewApp(Result<(), String>),
    Done(Box<Completed>),
    Protected(Result<Option<Box<ProtectedView>>, Denied>),
    Access(u64, Result<Option<AccessRequest>, String>),
    Revoked(u64, AccessRequest),
    Refresh,
    Released(u64),
    Offer(Offer),
    OpenFiles(Vec<std::path::PathBuf>),
    Pause(u64),
    Prepare(u64),
    Restore(u64),
    Prepared(u64, Result<Option<Box<Worker>>, String>),
    Decision(u64, Result<(), String>),
    Subscribed(u64, Subscription),
    Offline(u64),
    Changed { generation: u64, initial: bool },
    Closed(Result<(), String>),
    Sight(u64, olo_kit::SightEvent),
}

// A field change reports the latest value. Keep a separate copy before
// each intervening command, up to one maximum-size text file in total.
// Beyond that, keep the newest value in its native field until dispatch.
pub(crate) const QUEUED_TEXT: usize = 16 * 1024 * 1024;
const RETRY_COMMAND: &str = "The app is still processing your edits. It skipped this command. Try it again when the edits finish.";

const SKIPPED_FOCUS: &str = "The app was processing your edits. It skipped a focus change. Check your edits before continuing.";
const PROTECTED_STOPPED: &str = "Close this protected window and reopen the app. Retrying here could repeat a change.";
const PROTECTED_UPDATE: &str = "Close the protected window before updating.";
const PROTECTED_FILES: &str = "Olo couldn’t clear this window’s files. Check profile access.";

struct Edits {
    limit: usize,
    bytes: usize,
    deferred: usize,
}

impl Default for Edits {
    fn default() -> Self {
        Self { limit: QUEUED_TEXT, bytes: 0, deferred: 0 }
    }
}

impl Edits {
    fn remove(&mut self, task: &Task) {
        match task {
            Task::Edit { text: Some(text), .. } => self.bytes -= text.len(),
            Task::Edit { text: None, .. } => self.deferred -= 1,
            _ => (),
        }
    }
}

struct Queued {
    serial: u64,
    task: Task,
    reply: Option<mpsc::Sender<bool>>,
    requires: Box<[u64]>,
}

// A shortcut and its release depend on the same field edits. A failed
// edit can cancel the shortcut before the physical key comes up.
enum KeyPress {
    Sent(Box<[u64]>),
    Cancelled,
}

struct Running {
    serial: u64,
    turn: Option<u64>,
    reply: Option<mpsc::Sender<bool>>,
    progress: TimerId,
    checking: bool,
    passive: bool,
    cleanup: bool,
}

struct Staged {
    worker: Box<Worker>,
    picture: Picture,
    serial: u64,
    initial: Option<Arc<Snapshot>>,
}

pub(crate) struct ProtectedView {
    picture: Picture,
    saved: Option<Arc<Snapshot>>,
    changed: bool,
}

struct Revision {
    turn: u64,
    stop: Cancellation,
    pause: bool,
    paused_at: Option<u64>,
    restore: bool,
    starting: Option<Starting<otalk_sandbox::PendingWindow>>,
    candidate: Option<Box<Worker>>,
    staged: Option<Staged>,
    denied: Option<Denied>,
    voted: bool,
    preparing: Option<TimerId>,
    deferred: Option<TimerId>,
    waiting: Option<&'static str>,
    timing: Option<Staging>,
}

impl Revision {
    fn new(turn: u64, pause: bool) -> Self {
        Self {
            turn,
            stop: Cancellation::default(),
            pause,
            paused_at: None,
            restore: false,
            starting: None,
            candidate: None,
            staged: None,
            denied: None,
            voted: false,
            preparing: None,
            deferred: None,
            waiting: None,
            timing: None,
        }
    }

    fn discard(self) {
        self.stop.cancel();
        if self.staged.is_some() || self.candidate.is_some() {
            olo_kit::app_kit::pool::run(move || drop((self.staged, self.candidate))).detach();
        }
    }
}

pub(crate) struct Window {
    id: u64,
    access_epoch: u64,
    options: Arc<Options>,
    hub: Proxy,
    pub(crate) controls: Controls,
    pub(crate) documents: Vec<std::path::PathBuf>,
    observing_documents: bool,
    model_access: model_access::Access,
    waiting_documents: model_access::Waiting,
    suspended: Option<Box<Platform>>,
    pub(super) session_notice: Option<olo_kit::SessionEnd>,
    keyboard: olo_kit::FocusHandle,
    sent_keys: HashMap<String, KeyPress>,
    default_after_key: Option<u64>,
    game: bool,
    player: crate::tones::Player,
    silent_through: u64,
    pub(crate) gestures: gestures::Gestures,
    access: Panel,
    picture: Option<Picture>,
    pending: Option<Arc<Snapshot>>,
    worker: Option<Box<Worker>>,
    queue: VecDeque<Queued>,
    edits: Edits,
    running: Option<Running>,
    revision: Option<Revision>,
    serial: u64,
    sample_input: u64,
    sample_problem: Option<bool>,
    stop: Cancellation,
    viewport: (f32, f32),
    sample: Option<Box<Result<Picture, String>>>,
    sample_size: Option<(f32, f32)>,
    theme: Arc<olo_kit::palette::Palette>,
    language: &'static str,
    error: Option<String>,
    fitting_alert: bool,
    draft_loss: bool,
    progress: bool,
    wake: Option<TimerId>,
    subscription: Option<Subscription>,
    reconnect: bool,
    generation: u64,
    closing: bool,
    capture: Option<Capture>,
    jobs: Option<Jobs>,
    notify: Notify,
    first_open: bool,
    sensitive: bool,
    /// What to say about a request of the person that no window shows.
    request_notice: Option<(Job, Notice)>,
}

impl Drop for Window {
    fn drop(&mut self) {
        // Replacing a child view does not close the containing window.
        if self.options.embedded {
            self.stop.cancel();
            if let Some(worker) = self.worker.take() {
                olo_kit::app_kit::pool::run(move || drop(worker)).detach();
            }
        }
    }
}

pub(crate) struct Subscription(otalk_data::Cancel);
impl Drop for Subscription {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl Window {
    pub(crate) fn new(id: u64, options: Arc<Options>, hub: Proxy, snapshot: Option<Snapshot>, cx: &mut Cx<Self>) -> Self {
        if !options.embedded {
            agent::protect(cx, options.private);
        }
        let room = if options.embedded { (0., 0.) } else { viewport(cx, options.foundation) };
        let jobs = options.timings.as_ref().filter(|_| !options.private && !options.preview).and_then(|dir| Jobs::start(dir.clone(), id));
        let to = cx.messenger();
        let mut controls = Controls::default();
        if options.preview || options.embedded {
            controls.platform.sample = Some(if options.comparison || options.embedded { Sample::Interactive } else { Sample::Illustration });
        }
        controls.platform.opening(options.foundation, id, snapshot.is_some(), olo_kit::restore::restarted());
        let mut window = Self {
            id,
            access_epoch: options.protection.epoch(id),
            options,
            hub,
            controls,
            documents: Vec::new(),
            observing_documents: false,
            model_access: Default::default(),
            waiting_documents: Default::default(),
            suspended: None,
            session_notice: None,
            keyboard: Default::default(),
            sent_keys: HashMap::new(),
            default_after_key: None,
            game: false,
            player: Default::default(),
            silent_through: 0,
            gestures: gestures::Gestures::default(),
            access: Panel::default(),
            picture: None,
            pending: snapshot.map(Arc::new),
            worker: None,
            queue: VecDeque::new(),
            edits: Edits::default(),
            running: None,
            revision: None,
            serial: 0,
            sample_input: 0,
            sample_problem: None,
            stop: Cancellation::default(),
            viewport: room,
            sample: None,
            sample_size: None,
            theme: theme::palette(),
            language: olo_kit::words::current().code,
            error: None,
            fitting_alert: false,
            draft_loss: false,
            progress: false,
            wake: None,
            subscription: None,
            reconnect: false,
            generation: 0,
            closing: false,
            capture: None,
            jobs,
            notify: Arc::new(move || {
                to.send(Message::Refresh);
            }),
            first_open: true,
            sensitive: false,
            request_notice: None,
        };
        if !window.options.embedded {
            window.enqueue(Task::Open, None, cx);
        }
        window
    }

    // An embedded preview gets its size from the native content rectangle.
    // While it opens, a resize replaces the pending render. Only the host
    // may mount its controls and start its timers.
    fn size_sample(&mut self, room: (f32, f32), cx: &mut Cx<Self>) {
        if room == self.viewport || room.0 < 1. || room.1 < 1. {
            return;
        }
        self.viewport = room;
        self.controls.resized();
        if !self.first_open {
            self.enqueue(Task::Refresh, None, cx);
        } else if self.running.is_none() {
            self.open_sample(cx);
        }
    }

    fn open_sample(&mut self, cx: &mut Cx<Self>) {
        if self.sample.take().is_some_and(|result| result.is_ok()) {
            self.enqueue(Task::Refresh, None, cx);
        } else {
            if let Some(worker) = self.worker.take() {
                olo_kit::app_kit::pool::run(move || drop(worker)).detach();
            }
            self.enqueue(Task::Open, None, cx);
        }
    }

    pub(crate) fn sample_ready(&self) -> bool {
        self.sample_size == Some(self.viewport) && (if self.first_open { self.sample.is_some() } else { self.error.is_none() })
    }

    pub(crate) fn watch_sample_problems(&mut self) {
        self.sample_problem = Some(false);
    }

    pub(crate) fn sample_valid(&self) -> bool {
        self.sample_problem == Some(false)
    }

    // Resizing and repainting a preview can replace the picture without
    // a new edit. Track the inputs a replacement must preserve separately.
    pub(crate) fn sample_input(&self, cx: &olo_kit::WindowCx) -> Option<u64> {
        (!self.controls.inputs.has_pending_edit() && !self.controls.inputs.composing(cx)).then_some(self.sample_input)
    }

    // A native answer button must not send the previous field value while
    // a change is on its way to the sandbox.
    pub(crate) fn sample_state(&self) -> Option<Arc<Value>> {
        if !self.options.embedded
            || self.first_open
            || !self.sample_ready()
            || self.sensitive
            || self.running.is_some()
            || !self.queue.is_empty()
            || self.controls.inputs.has_pending_edit()
            || self.component_view().is_none()
        {
            return None;
        }
        Some(self.picture.as_ref()?.state.clone())
    }

    pub(crate) fn show_sample(&mut self, cx: &mut Cx<Self>) -> Option<Result<(), String>> {
        if !self.sample_ready() {
            return None;
        }
        let result = *self.sample.take()?;
        Some(result.map(|picture| {
            self.show(picture, None, self.serial, None, false, cx);
            self.next(cx);
        }))
    }

    pub(crate) fn check_access(&mut self, review: bool, cx: &mut Cx<Self>) {
        self.access.check(self.options.access.as_ref(), review && !self.options.private, cx);
    }

    fn invalidated(&mut self, cx: &mut Cx<Self>) {
        if self.access.shown() {
            self.check_access(false, cx);
        } else if self.options.access.is_some() {
            self.enqueue(Task::CheckAccess, None, cx);
        } else {
            self.enqueue(Task::Refresh, None, cx);
        }
    }

    pub(crate) fn revision_id(&self) -> Option<String> {
        self.picture.as_ref().map(|p| p.revision.clone()).or_else(|| self.access.revision.clone())
    }

    // A lost OTalk grant removes the toolbar and all its callbacks.
    // Keep the native document off screen so it can still vote on close.
    fn detach(&mut self, revoked: bool, cx: &mut Cx<Self>) {
        self.waiting_documents.cancel(cx);
        // A whole-window suspension must also retain the siblings that
        // stayed visible while only the primary editor was withheld.
        if self.options.foundation.workspace().is_some()
            && self.model_access.primary_blocked()
            && let Some(mut held) = self.suspended.take()
        {
            held.swap_siblings(&mut self.controls.platform);
            self.controls.platform = *held;
        }
        self.model_access = Default::default();
        if let Some(tabs) = self.controls.platform.tabs_mut() {
            tabs.pause(revoked);
        }
        if self.controls.platform.suspend(cx) {
            self.suspended = Some(Box::new(std::mem::take(&mut self.controls.platform)));
        } else {
            self.controls.platform.remove_display(cx);
        }
    }

    fn deny(&mut self, denied: Denied, cx: &mut Cx<Self>) {
        self.player.stop();
        if !self.options.embedded {
            olo_kit::app_menu::clear_about(cx);
        }
        let changed = self.revision_id().as_ref() != Some(&denied.revision);
        self.stop.cancel();
        self.stop = Cancellation::default();
        if let Some(timer) = self.wake.take() {
            cx.cancel(timer);
        }
        if let Some(worker) = self.worker.take() {
            olo_kit::app_kit::pool::run(move || drop(worker)).detach();
        }
        // Only the trusted window holds a suspended draft. A fresh VM
        // must pass restore_window's read check before seeing any field.
        if let Some(saved) = self.recovery(cx) {
            self.pending = Some(Arc::new(saved));
        }
        self.controls.inputs.close_months(cx);
        self.detach(denied.confirmed(), cx);
        self.controls = Controls::default();
        self.gestures = gestures::Gestures::default();
        self.picture = None;
        self.capture = None;
        self.error = None;
        cx.set_window_title(self.options.window_title());
        let mut again = false;
        self.edits = Edits::default();
        for queued in self.queue.drain(..) {
            again |= matches!(queued.task, Task::CheckAccess);
            if let Some(reply) = queued.reply {
                let _ = reply.send(false);
            }
            if let Task::Offer(offer) = queued.task {
                let _ = offer.reply.send(Err("The window needs access to its records.".into()));
            }
        }
        if changed {
            self.subscribe(cx);
        }
        self.access.deny(denied);
        if again {
            self.check_access(false, cx);
        }
        cx.invalidate();
    }

    fn retry(&mut self, cx: &mut Cx<Self>) {
        self.error = None;
        if self.running.is_some() || (self.picture.is_some() && self.worker.as_ref().is_some_and(|worker| !worker.stopped())) {
            if self.subscription.is_none() {
                self.subscribe(cx);
            }
            self.enqueue(Task::Refresh, None, cx);
        } else if self.sensitive {
            // A revoked grant discards both worker and picture. There
            // is no protected snapshot to resume without running open.
            self.error = Some(PROTECTED_STOPPED.into());
        } else {
            if let Some(saved) = self.recovery(cx) {
                self.pending = Some(Arc::new(saved));
            }
            self.enqueue(Task::Open, None, cx);
        }
        cx.invalidate();
    }

    fn subscribe(&mut self, cx: &Cx<Self>) {
        self.reconnect = false;
        let Some((socket, app)) = self.options.subscription.clone() else { return };
        let send = cx.messenger();
        self.generation += 1;
        let serial = self.generation;
        self.subscription = None;
        std::thread::spawn(move || {
            let result = otalk_data::Client::connect(&socket, &app).and_then(|client| client.watch_window());
            let Ok(mut watch) = result else {
                send.send(Message::Offline(serial));
                return;
            };
            if !send.send(Message::Subscribed(serial, Subscription(watch.cancel_handle()))) {
                return;
            }
            // Reconcile the first batch too. Records may have changed
            // between the first frame and the subscription.
            while let Ok(batch) = watch.next_batch() {
                if !send.send(Message::Changed { generation: serial, initial: batch.initial }) {
                    return;
                }
            }
            send.send(Message::Offline(serial));
        });
    }

    fn enqueue(&mut self, task: Task, reply: Option<mpsc::Sender<bool>>, cx: &mut Cx<Self>) {
        self.enqueue_after(task, reply, Box::default(), cx);
    }

    fn enqueue_after(&mut self, task: Task, reply: Option<mpsc::Sender<bool>>, requires: Box<[u64]>, cx: &mut Cx<Self>) {
        // A close can still be waiting for the protected view's last
        // check. A notice invalidates that check even during close.
        if self.closing && !matches!(task, Task::Event("close", _)) && !(self.cleaning() && matches!(task, Task::CheckAccess | Task::Disconnected)) {
            return;
        }
        if self.access.shown() || (self.worker.is_none() && self.running.is_none() && !matches!(task, Task::Open)) {
            if let Task::Offer(offer) = task {
                let _ = offer.reply.send(Err("This window isn’t available.".into()));
            }
            return;
        }
        // A deferred draft still lives in the field. If focus changed
        // twice before dispatch, reading it later from a blur callback
        // could see a newer edit or leave the callback ahead of typing.
        if self.edits.deferred != 0 && matches!(task, Task::Event("blur" | "focus", _)) {
            self.error = Some(SKIPPED_FOCUS.into());
            if matches!(task, Task::Event("blur", _)) && !self.sent_keys.is_empty() {
                self.enqueue(Task::ReleaseKeys, None, cx);
            }
            cx.invalidate();
            return;
        }
        if self.edits.deferred != 0 && matches!(&task, Task::Action { .. } | Task::Files { .. } | Task::Event("key", _) | Task::Offer(_)) {
            if let Some(reply) = reply {
                let _ = reply.send(false);
            }
            if let Task::Offer(offer) = task {
                let _ = offer.reply.send(Err(RETRY_COMMAND.into()));
            } else {
                self.command_blocked(cx);
            }
            return;
        }
        if let Some(last) = self.queue.back_mut()
            && last.task.coalesces(&task)
        {
            last.task = task;
            return;
        }
        if matches!(task, Task::Action { .. }) {
            self.controls.platform.pending_form(|| true, cx);
        }
        self.serial += 1;
        if self.options.embedded && !matches!(task, Task::Refresh | Task::Visible { .. } | Task::Open) {
            self.sample_input = self.serial;
        }
        self.queue.push_back(Queued { serial: self.serial, task, reply, requires });
        self.next(cx);
    }

    fn next(&mut self, cx: &mut Cx<Self>) {
        if self.running.is_some() || self.revision.as_ref().is_some_and(|r| r.voted) {
            return;
        }
        if let Some(r) = &mut self.revision
            && let Some(serial) = r.paused_at
        {
            // Reserve this serial before pausing. A later local edit must
            // stay visible until its own callback has run on the new VM.
            let Some(candidate) = r.candidate.take() else { return };
            self.queue.push_front(Queued { serial, task: Task::Stage(r.turn, candidate), reply: None, requires: Box::default() });
        } else if self.queue.is_empty() {
            if self.closing {
                self.close(cx);
                return;
            }
            self.stage(cx);
        }
        let Some(Queued { serial, mut task, reply, .. }) = self.queue.pop_front() else { return };
        self.edits.remove(&task);
        if let Task::Edit { key, secret, text, .. } = &mut task
            && text.is_none()
        {
            *text = self.controls.inputs.pending(key, serial, *secret, cx);
        }
        // Keep the scheduled wake until a successful picture replaces
        // it. A failed input must not leave a sleeping task stranded.
        self.stop.bind_window(cx);
        if !self.closing {
            self.stop.stop_desktop.store(false, Ordering::Release);
        }
        self.stop.stop.store(false, Ordering::Relaxed);
        let turn = task.turn();
        let progress = Self::progress_timer(serial, cx);
        // A key release, focus change or repaint can finish immediately
        // after a failed action. Leave its error for the user to read.
        let passive = !self.options.embedded && matches!(task, Task::Event("key_up" | "focus" | "blur", _) | Task::ReleaseKeys | Task::Refresh | Task::Visible { .. } | Task::CheckAccess);
        self.running = Some(Running { serial, turn, reply, progress, checking: matches!(task, Task::CheckAccess | Task::Disconnected | Task::Edit { deferred: true, .. }), passive, cleanup: false });
        let probe = self.jobs.as_mut().map(|jobs| jobs.dispatch(serial, task.kind()));
        let work = Request {
            worker: self.worker.take(),
            task,
            options: self.options.clone(),
            id: self.id,
            stop: self.stop.clone(),
            size: self.viewport,
            palette: self.theme.clone(),
            probe,
            notify: self.notify.clone(),
            first_open: self.first_open,
            sensitive: self.sensitive,
            pending: self.pending.clone(),
        };
        cx.work(move || work.run(), |done| Message::Done(Box::new(done)));
    }

    fn stage(&mut self, cx: &mut Cx<Self>) {
        let Some(revision) = &mut self.revision else { return };
        if (!revision.pause && revision.candidate.is_none()) || revision.deferred.is_some() {
            return;
        }
        if self.sensitive {
            let turn = revision.turn;
            self.vote(turn, Err(PROTECTED_UPDATE.into()));
            return;
        }
        let waiting = if olo_kit::widgets::control::pointer_held(cx) || self.gestures.pointing() || self.controls.selecting() || self.controls.inputs.dragging(cx) {
            Some("Release the pointer to update.")
        } else if self.gestures.carrying() {
            Some("Finish the move or press Escape.")
        } else if self.controls.inputs.composing(cx) {
            Some("Finish entering text to update.")
        } else if !menu::open_menus(cx).is_empty() {
            Some("Close the menu to update.")
        } else {
            None
        };
        if revision.waiting != waiting {
            revision.waiting = waiting;
            cx.invalidate();
        }
        if waiting.is_some() {
            revision.deferred = Some(cx.after_do(Duration::from_millis(120), |w, cx| {
                if let Some(revision) = &mut w.revision {
                    revision.deferred = None;
                }
                w.next(cx);
            }));
            return;
        }
        if let Some(timing) = &mut revision.timing {
            timing.safe_wait_us = monotonic_us().saturating_sub(timing.ready_us);
        }
        self.serial += 1;
        if revision.pause {
            revision.paused_at = Some(self.serial);
            if self.options.installation.is_some() && !self.options.private && !self.options.preview {
                let cancelled = revision.stop.stop.clone();
                revision.starting = Some(Starting::launch(move || otalk_sandbox::PendingWindow::start(&cancelled).ok()));
            }
            self.hub.send(HubEvent::Ready { window: self.id, turn: revision.turn });
            cx.invalidate();
            return;
        }
        self.queue.push_back(Queued { serial: self.serial, task: Task::Stage(revision.turn, revision.candidate.take().unwrap()), reply: None, requires: Box::default() });
    }

    fn prepare(&mut self, turn: u64, cx: &mut Cx<Self>) {
        let (options, id) = (self.options.clone(), self.id);
        if self.revision.as_ref().is_none_or(|r| r.turn != turn)
            && let Some(old) = self.revision.replace(Revision::new(turn, false))
        {
            old.discard();
        }
        let Some(revision) = self.revision.as_mut() else { return };
        if let Some(timing) = &mut revision.timing {
            timing.published_us = Some(monotonic_us());
        }
        revision.preparing = Some(cx.after_do(Duration::from_millis(250), move |w, cx| {
            if let Some(revision) = w.revision.as_mut().filter(|r| r.turn == turn) {
                revision.preparing = None;
                revision.waiting = Some("Preparing this update…");
                cx.invalidate();
            }
        }));
        let opening = if revision.pause { Opening::Coordinated(revision.starting.take()) } else { Opening::Watch };
        let restore = revision.restore;
        revision.stop.bind_window(cx);
        let stop = revision.stop.clone();
        let shown = self.revision_id();
        let notify = self.notify.clone();
        let (size, palette) = (self.viewport, self.theme.clone());
        cx.work(
            move || -> anyhow::Result<_> {
                // Recording a successful first frame also rewrites the receipt.
                let before = options.revision()?;
                if !restore && shown.is_some() && before == shown {
                    return Ok(None);
                }
                let worker = Worker::build(&options, id, opening, before, &stop, notify, Worker::display(size, &palette))?;
                if restore && shown.is_some_and(|before| before != worker.revision()) {
                    anyhow::bail!("The previous revision isn’t active. Reopen this window to try again.");
                }
                Ok(Some(worker))
            },
            move |result| Message::Prepared(turn, result.map_err(|e| format!("{e:#}"))),
        );
    }

    fn vote(&mut self, turn: u64, result: Result<String, String>) {
        if let Some(revision) = &mut self.revision
            && revision.turn == turn
        {
            revision.voted = true;
            if let Some(timing) = &mut revision.timing {
                timing.voted_us = Some(monotonic_us());
            }
            // The publisher shares a failed vote with other windows.
            // A VM error can include a field name or value from this one.
            let result = if self.options.private { result.map_err(|_| "A private window couldn’t prepare this update.".to_owned()) } else { result };
            self.hub.send(HubEvent::Staged { window: self.id, turn, revision: result });
        }
    }

    fn decide(&mut self, turn: u64, result: Result<(), String>, cx: &mut Cx<Self>) {
        if !self.revision.as_ref().is_some_and(|r| r.turn == turn) {
            return;
        }
        let Some(revision) = self.revision.take() else { return };
        for timer in [revision.deferred, revision.preparing].into_iter().flatten() {
            cx.cancel(timer);
        }
        match result {
            Ok(()) => {
                if let Some(denied) = revision.denied {
                    // Only this decision retires the old window. Keep its
                    // authorized draft in memory while clearing the files.
                    if let Some(saved) = self.recovery(cx) {
                        self.pending = Some(Arc::new(saved));
                    }
                    self.start_cleanup(self.serial, cx);
                    let (options, id) = (self.options.clone(), self.id);
                    let erase = options.invalidate_denied(id, self.first_open, &denied);
                    cx.work(
                        move || {
                            options.clear_files(id, erase);
                            Err(denied)
                        },
                        Message::Protected,
                    );
                } else if let Some(Staged { worker, picture, serial, initial }) = revision.staged {
                    self.stop.cancel();
                    self.stop = revision.stop;
                    if let Some(old) = self.worker.replace(worker) {
                        // A restricted VM may have to wait for a child process.
                        olo_kit::app_kit::pool::run(move || drop(old)).detach();
                    }
                    self.show(picture, initial, serial, revision.timing, false, cx);
                    if revision.restore {
                        self.subscribe(cx);
                    }
                    if self.options.inspection.is_some() {
                        self.enqueue(Task::Refresh, None, cx);
                    }
                }
            }
            Err(why) => {
                revision.discard();
                if self.error.as_deref() != Some(PROTECTED_FILES) {
                    self.error = Some(why);
                }
            }
        }
        if self.reconnect {
            self.subscribe(cx);
        }
        cx.invalidate();
        self.next(cx);
    }

    fn progress_timer(serial: u64, cx: &mut Cx<Self>) -> TimerId {
        cx.after_do(Duration::from_millis(250), move |w, cx| {
            if w.running.as_ref().is_some_and(|r| r.serial == serial) {
                w.progress = true;
                cx.invalidate();
            }
        })
    }

    fn finished(&mut self, cx: &mut Cx<Self>) -> Option<Running> {
        let running = self.running.take()?;
        cx.cancel(running.progress);
        if self.progress {
            self.progress = false;
            cx.invalidate();
        }
        Some(running)
    }

    fn allows_sound(&self, serial: u64) -> bool {
        serial > self.silent_through && !self.stop.stop.load(Ordering::Relaxed) && !self.closing && !self.options.preview && !self.options.embedded && !self.cleaning()
    }

    fn done(&mut self, done: Completed, cx: &mut Cx<Self>) {
        let Some(running) = self.finished(cx) else { return };
        self.worker = done.worker;
        if done.activate && !self.options.embedded {
            cx.activate_window();
        }
        if self.options.embedded {
            let previous = self.sample_size.replace(done.size);
            if self.first_open {
                let result = done.result.as_ref().map(|_| ()).map_err(Clone::clone);
                self.sample = Some(Box::new(done.result));
                if done.size != self.viewport {
                    self.open_sample(cx);
                } else {
                    cx.emit(result);
                }
                return;
            }
            // The parent draws the menu button. Choices inside it come
            // from the latest picture when the button opens.
            let commands_changed =
                done.result.as_ref().is_ok_and(|next| self.picture.as_ref().is_none_or(|old| old.revision != next.revision || keypad::sample_heading(&old.view) != keypad::sample_heading(&next.view)));
            if commands_changed || previous != self.sample_size || done.result.is_err() || self.error.is_some() {
                cx.emit(done.result.as_ref().map(|_| ()).map_err(Clone::clone));
            }
        }
        if let Some(reply) = running.reply {
            let _ = reply.send(done.result.is_ok());
        }
        if let Some(denied) = done.denied {
            match running.turn {
                Some(turn) => {
                    if let Some(next) = self.revision.as_mut().filter(|r| r.turn == turn) {
                        let revision = denied.revision.clone();
                        next.denied = Some(denied);
                        self.vote(turn, Ok(revision));
                    }
                }
                None => self.deny(denied, cx),
            }
            self.next(cx);
            return;
        }
        if let Some(snapshot) = &done.initial {
            self.pending = Some(snapshot.clone());
        }
        match running.turn {
            Some(turn) => {
                if let Some(next) = &mut self.revision
                    && turn == next.turn
                {
                    match (done.result, done.candidate) {
                        (Ok(picture), Some(worker)) => {
                            let revision = picture.revision.clone();
                            next.staged = Some(Staged { worker, picture, serial: running.serial, initial: done.initial });
                            self.vote(turn, Ok(revision));
                        }
                        (Err(why), candidate) => {
                            if let Some(worker) = candidate {
                                if !next.pause && !next.stop.stop.load(Ordering::Relaxed) {
                                    self.rendered(worker.revision().to_owned(), false, cx);
                                }
                                olo_kit::app_kit::pool::run(move || drop(worker)).detach();
                            }
                            self.vote(turn, Err(why));
                        }
                        _ => self.vote(turn, Err("The candidate window could not open.".into())),
                    }
                } else if let Some(candidate) = done.candidate {
                    olo_kit::app_kit::pool::run(move || drop(candidate)).detach();
                }
            }
            None => match done.result {
                Ok(picture) => {
                    self.show(picture, done.initial, running.serial, None, running.passive, cx);
                    // Rejected frames, staged edits and sample runs never
                    // reach a speaker. Each live turn can play only once.
                    if self.allows_sound(running.serial) && cx.is_window_active() {
                        for batch in done.sounds {
                            if !batch.is_empty() {
                                self.player.play(batch);
                            }
                        }
                    }
                }
                Err(e) => {
                    if self.fitting_alert && !running.passive {
                        // The user may have scrolled down to try again.
                        olo_kit::reveal_content_top(cx);
                    }
                    self.controls.inputs.failed(running.serial);
                    for press in self.sent_keys.values_mut() {
                        if matches!(press, KeyPress::Sent(edits) if edits.contains(&running.serial)) {
                            *press = KeyPress::Cancelled;
                        }
                    }
                    // Return can queue two actions behind an edit. If the
                    // edit or the first action fails, drop its dependants.
                    let mut rejected = vec![running.serial];
                    self.queue.retain_mut(|queued| {
                        let follows = matches!(&queued.task, Task::Action { guard: gestures::Guard::Item(item), .. }
                            if item.after_press.is_some_and(|serial| rejected.contains(&serial)));
                        if !follows && !queued.requires.iter().any(|serial| rejected.contains(serial)) {
                            return true;
                        }
                        rejected.push(queued.serial);
                        if let Some(reply) = queued.reply.take() {
                            let _ = reply.send(false);
                        }
                        false
                    });
                    self.error = Some(if self.picture.is_some() && self.worker.as_ref().is_none_or(|worker| worker.stopped()) {
                        if self.sensitive { PROTECTED_STOPPED.into() } else { "The app worker stopped. Choose Retry to recover this window.".into() }
                    } else {
                        e
                    });
                    self.closing = false;
                    cx.cancel_deferred_close();
                    if self.picture.is_none()
                        && !self.stop.stop.load(Ordering::Relaxed)
                        && let Some(worker) = &self.worker
                    {
                        self.rendered(worker.revision().to_owned(), false, cx);
                    }
                    // A rejected restoration must not render defaults on
                    // the next theme change or receive queued launch files.
                    if self.picture.is_none() || done.initial.is_some() {
                        if let Some(worker) = self.worker.take() {
                            olo_kit::app_kit::pool::run(move || drop(worker)).detach();
                        }
                        self.edits = Edits::default();
                        for queued in self.queue.drain(..) {
                            if let Some(reply) = queued.reply {
                                let _ = reply.send(false);
                            }
                            if let Task::Offer(offer) = queued.task {
                                let _ = offer.reply.send(Err("This window couldn’t open.".into()));
                            }
                        }
                        if let Some(revision) = self.pending.as_ref().and_then(|s| s.revision.as_deref()) {
                            let revision = revision.chars().take(12).collect::<String>();
                            self.error = Some(format!("{} The draft from {revision} is still available.", self.error.as_deref().unwrap_or_default()));
                        }
                    }
                    self.sync_capture_edits(cx);
                    cx.invalidate();
                }
            },
        }
        self.next(cx);
    }

    fn rendered(&self, revision: String, success: bool, cx: &mut Cx<Self>) {
        let Some(done) = self.options.rendered.clone() else { return };
        let report = move || {
            olo_kit::app_kit::pool::run(move || done(&revision, success)).detach();
        };
        if success {
            cx.after_flush(move |_| report());
        } else {
            report();
        }
    }

    pub(crate) fn submitted(&mut self, serial: u64, at: u64) {
        if let Some(capture) = &mut self.capture {
            capture.submitted(serial, at);
        }
    }

    fn cleaning(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.cleanup)
    }

    fn start_cleanup(&mut self, serial: u64, cx: &mut Cx<Self>) {
        // The worker may already have changed. Retire the old controls
        // before they can dispatch an action to the new worker.
        self.controls.inputs.close_months(cx);
        self.detach(true, cx);
        self.picture = None;
        self.capture = None;
        self.error = None;
        self.access.clear();
        self.gestures = gestures::Gestures::default();
        cx.set_window_title(self.options.window_title());
        self.running = Some(Running { serial, turn: None, reply: None, progress: Self::progress_timer(serial, cx), checking: true, passive: false, cleanup: true });
        cx.invalidate();
    }

    fn protect(&mut self, next: Box<ProtectedView>, remove: bool, cx: &mut Cx<Self>) {
        let (options, id) = (self.options.clone(), self.id);
        cx.work(
            move || {
                if remove && options.protect(id).is_err() {
                    return Ok(None);
                }
                if let Some(denied) = Denied::check(options.access.as_deref(), &next.picture.revision) {
                    return Err(denied);
                }
                Ok(Some(next))
            },
            Message::Protected,
        );
    }

    fn show(&mut self, picture: Picture, saved: Option<Arc<Snapshot>>, serial: u64, timing: Option<Staging>, passive: bool, cx: &mut Cx<Self>) {
        // An access panel can precede the first successful open. Only
        // an app picture consumes startup recovery and reports success.
        self.first_open = false;
        self.pending = None;
        let changed = self.picture.as_ref().is_none_or(|old| old.revision != picture.revision);
        if (changed || !passive) && !matches!(self.error.as_deref(), Some(RETRY_COMMAND | SKIPPED_FOCUS)) {
            self.error = None;
        }
        if self.picture.as_ref().is_some_and(|old| !Arc::ptr_eq(&old.owner, &picture.owner)) {
            self.controls.inputs.close_months(cx);
        }
        // A callback can copy secret input into an ordinary state slot.
        // Keep this window protected even after the field disappears.
        if picture.sensitive && !self.sensitive {
            self.sensitive = true;
            agent::protect(cx, true);
            cx.set_window_title(self.options.window_title());
            self.jobs = None;
            self.capture = None;
            self.options.protection.mark(self.id);
            // Only an accepted revision reaches show. Staging a candidate
            // must leave the original window's draft available on rejection.
            if !self.options.private && (self.options.drafts.is_some() || self.options.inspection.is_some()) {
                self.start_cleanup(serial, cx);
                self.protect(Box::new(ProtectedView { picture, saved, changed }), true, cx);
                return;
            }
        }
        self.present(picture, saved, serial, timing, changed, cx);
    }

    fn present(&mut self, picture: Picture, saved: Option<Arc<Snapshot>>, serial: u64, timing: Option<Staging>, changed: bool, cx: &mut Cx<Self>) {
        if self.access.revision.is_some() {
            self.access_epoch = self.options.protection.epoch(self.id);
            self.access.clear();
        }
        if changed {
            self.waiting_documents.cancel(cx);
            self.player.stop();
            let icon = &picture.app_icon;
            self.controls.app_icon = if !icon.is_empty() && icon.len() <= 80 && icon.as_ref() != "app-window" && icon.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) {
                icon.clone()
            } else {
                Arc::from("application")
            };
            if !self.options.embedded {
                if picture.events.contains("about") {
                    let target = cx.messenger();
                    olo_kit::app_menu::on_about(cx, move |_| {
                        target.send(Message::About);
                    });
                } else if self.options.preview {
                    // The desktop's About alert can launch Preferences.
                    let title = self.options.title.clone();
                    olo_kit::app_menu::on_about(cx, move |cx| {
                        let message = olo_kit::tr!("Olo Desktop, version {}", env!("CARGO_PKG_VERSION"));
                        olo_kit::widgets::open_alert(cx, &title, "application", &message, &["OK"], |_, _| {});
                    });
                } else {
                    olo_kit::app_menu::clear_about(cx);
                }
            }
            if let Some(dir) = &self.options.timings
                && !self.options.private
                && !self.sensitive
            {
                let build = self.worker.as_ref().and_then(|vm| vm.build_span);
                self.capture = Some(Capture::mark(dir.join(format!("window-{}.json", self.id)), self.id, picture.revision.clone(), serial, timing, build, cx));
            }
            self.subscribe(cx);
        }
        // A field correction can change the host's answer buttons without
        // changing the preview's size. Notify only on a transition.
        if let Some(previous) = &mut self.sample_problem {
            let problem = picture.view.visible_nodes().any(|n| n.kind == "Problem");
            if std::mem::replace(previous, problem) != problem && self.picture.is_some() {
                cx.emit(Ok::<(), String>(()));
            }
        }
        let primary_was_blocked = self.options.foundation.workspace().is_some() && self.model_access.primary_blocked();
        let mut models = self.approved_models(&picture, saved.as_deref());
        let released = self.release_documents(&mut models, cx);
        let blocked = self.options.foundation.workspace().is_some() && self.model_access.primary_blocked();
        let foundation = if self.options.private || self.options.preview || self.sensitive || blocked { Foundation::None } else { self.options.foundation };
        if let Some(mut held) = self.suspended.take() {
            // After a data denial the whole window is suspended. While
            // the tab group awaits permission, other editors stay live.
            if primary_was_blocked != blocked {
                held.swap_siblings(&mut self.controls.platform);
            }
            if !blocked && !self.sensitive && !self.options.private && !self.options.preview && (foundation.workspace().is_some() || self.options.models_ready()) {
                self.controls.platform = *held;
                self.controls.platform.shown(cx.is_window_shown(), cx);
                self.controls.platform.active(cx.is_window_active(), cx);
            } else {
                self.suspended = Some(held);
            }
        } else if blocked && let Some(tabs) = self.controls.platform.tabs_mut() {
            tabs.pause(false);
            let mut held = Box::new(std::mem::take(&mut self.controls.platform));
            held.swap_siblings(&mut self.controls.platform);
            held.suspend(cx);
            self.suspended = Some(held);
        }
        let presentation = crate::controls::platform::Presentation {
            host: foundation,
            serial,
            changed,
            saved: released.as_ref().or_else(|| saved.as_deref().map(|s| &s.native)),
            files: &self.options.document_files,
            options: &self.options,
            logins: &self.model_access.logins,
            models: &models,
        };
        self.controls.platform.sync(&picture.view, presentation, cx);
        if let Some(tabs) = self.controls.platform.tabs_mut() {
            tabs.begin(crate::native::Permit { options: self.options.clone(), window: self.id, epoch: self.access_epoch, revision: picture.revision.clone() }, cx);
            if !self.observing_documents {
                self.observing_documents = true;
                Self::observe_documents(cx);
            }
        }
        if foundation.workspace().is_some() && !self.documents.is_empty() && !self.closing {
            self.controls.platform.open_files(std::mem::take(&mut self.documents), cx);
        }
        let game = !self.options.foundation.native_keyboard() && models.is_empty() && picture.view.walk().any(|n| n.kind == "Playfield" && !n.flag("away"));
        // The frame can take focus before the first VM turn finishes.
        // Key releases travel through the focused view's ancestors.
        if game && !self.game && !self.options.embedded && !self.keyboard.contains_focused(cx) && !self.controls.inputs.editing(cx) {
            self.keyboard.focus(cx);
        }
        self.game = game;
        if foundation == Foundation::Calculator
            && let Some(rows) = keypad::rows(&picture.view)
        {
            let last = self.picture.as_ref().and_then(|p| keypad::rows(&p.view));
            if last != Some(rows) && (last.is_some() || saved.is_none() && rows != 4) {
                let height = match rows {
                    0 => 84.,
                    4 => 254.,
                    8 => 414.,
                    _ => (94. + 40. * rows as f32).min(740.),
                };
                // The viewport includes the fractional pixel at the end of
                // the surface. Carry only the logical width to the next mode.
                let width = px(f32::from(cx.viewport_size().width).round());
                cx.resize_window(olo_kit::size(width, px(height)));
            }
        }
        if !self.options.embedded {
            let style = (!self.sensitive && !self.options.private).then(|| picture.view.nodes.iter().find(|node| node.kind == "WindowStyle" && !node.flag("away") && !node.flag("hidden"))).flatten();
            let color = |name: &str| {
                let [r, g, b, a] = olo_kit::palette::parse_hex(style?.string(name))?;
                (a != 0).then_some([r, g, b])
            };
            let accent = color("accent");
            cx.set_control_colors(olo_kit::ControlColors { menu_highlight: color("menu_highlight").or(accent), focus_ring: color("focus_ring").or(accent) });
            cx.set_active_border(color("active_border").or(accent));
        }
        self.controls.previews = picture.previews.clone();
        if self.options.preview
            && self.picture.is_none()
            && saved.is_none()
            && let Some(worker) = &mut self.worker
        {
            self.controls.inputs.seed_example(std::mem::take(&mut worker.preview_inputs));
        }
        self.controls.sync(&picture.view, &picture.owner, saved.as_deref(), serial, cx);
        self.draft_loss |= self.controls.inputs.take_draft_loss();
        self.sync_capture_edits(cx);
        self.gestures.sync(&picture.view);
        self.sync_title(Some(&picture), cx);
        self.schedule_wake(picture.next_wake, cx);
        if changed {
            self.rendered(picture.revision.clone(), true, cx);
        }
        self.picture = Some(picture);
        cx.invalidate();
    }

    fn sync_title(&self, picture: Option<&Picture>, cx: &mut Cx<Self>) {
        if self.options.embedded || self.controls.platform.owns_title() {
            return;
        }
        // The compositor publishes window titles even when the agent
        // tree is protected. A private window keeps its manifest title.
        let title = picture
            .filter(|_| !self.options.private && !self.sensitive)
            .and_then(|p| p.view.nodes.iter().find(|n| n.kind == "Title"))
            .map_or_else(|| self.options.manifest_title(), |node| node.string("text"));
        let current = cx.window_title();
        let unchanged = match self.options.preview_label() {
            Some(label) => current.strip_prefix(label).and_then(|s| s.strip_prefix(" · ")) == Some(title),
            None => current.as_ref() == title,
        };
        if !unchanged {
            cx.set_window_title(self.options.labeled_title(title));
        }
    }

    fn schedule_wake(&mut self, next: Option<i64>, cx: &mut Cx<Self>) {
        if let Some(timer) = self.wake.take() {
            cx.cancel(timer);
        }
        if let Some(at) = next {
            let wait = at.saturating_sub(self.options.now()).max(0) as u64;
            self.wake = Some(cx.after_do(Duration::from_millis(wait), |w, cx| {
                w.wake = None;
                w.enqueue(Task::Refresh, None, cx);
            }));
        }
    }

    fn sync_capture_edits(&self, cx: &mut Cx<Self>) {
        self.controls.platform.pending_form(|| self.controls.inputs.has_pending_edit() || self.queue.iter().any(|q| matches!(q.task, Task::Action { .. } | Task::Edit { .. })), cx);
    }

    pub(crate) fn edited(&mut self, key: &str, cx: &mut Cx<Self>) {
        if self.closing || self.access.shown() {
            return;
        }
        let Some(n) = self.picture.as_ref().and_then(|p| p.view.walk().find(|n| n.key == key && n.callbacks.contains_key("change"))) else { return };
        let secret = n.flag("secret");
        let kind = n.kind.clone();
        let origin = crate::worker::input_origin(n);
        let serial = self.serial + 1;
        let Some(bytes) = self.controls.inputs.changed(key, serial, cx) else { return };
        self.controls.platform.pending_form(|| true, cx);
        self.serial = serial;
        self.sample_input = serial;
        if self.worker.is_none() && self.running.is_none() {
            self.controls.inputs.failed(serial);
            self.sync_capture_edits(cx);
            return;
        }
        let reply = agent::defer_invocation(cx);
        // An accepted command or an agent awaiting a reply is a boundary.
        let same = |q: &Queued| {
            q.reply.is_none()
                && matches!(&q.task, Task::Edit { key: old, kind: role, origin: source, secret: private, .. }
            if old == key && *role == kind && *source == origin && *private == secret)
        };
        let replace = if self.queue.back().is_some_and(same) {
            Some(self.queue.len() - 1)
        } else if self.edits.deferred != 0 {
            // No new command can cross a deferred change. Access checks
            // and refreshes still run in their original order.
            self.queue.iter().rposition(|q| same(q) && matches!(&q.task, Task::Edit { text: None, .. }))
        } else {
            None
        };
        if let Some(old) = replace.and_then(|i| self.queue.remove(i)) {
            self.edits.remove(&old.task);
        }
        let text = if self.edits.deferred == 0 && bytes <= self.edits.limit - self.edits.bytes { self.controls.inputs.pending(key, serial, secret, cx) } else { None };
        if let Some(text) = &text {
            self.edits.bytes += text.len();
        } else {
            self.edits.deferred += 1;
        }
        let task = Task::Edit { key: key.to_owned(), kind, origin, secret, deferred: text.is_none(), text };
        self.queue.push_back(Queued { serial, task, reply, requires: Box::default() });
        self.next(cx);
    }

    fn command_blocked(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.edits.deferred == 0 {
            return false;
        }
        self.error = Some(RETRY_COMMAND.to_owned());
        cx.invalidate();
        true
    }

    // Child views can change without invalidating the OTalk toolbar.
    // Observe those edits after drawing, without polling the editors.
    fn observe_documents(cx: &mut olo_kit::WindowCx) {
        cx.after_flush(|cx| {
            let again = cx.update_main_view(|w: &mut Window, cx| {
                if let Some(tabs) = w.controls.platform.tabs_mut() {
                    if !w.closing {
                        tabs.monitor(cx);
                    }
                } else if let Some(tabs) = w.suspended.as_deref_mut().and_then(Platform::tabs_mut) {
                    // Suspended tabs still vote on close. Forget their
                    // answers on cancellation without resuming autosave.
                    tabs.forget_cancelled_close(cx);
                } else {
                    w.observing_documents = false;
                }
                w.observing_documents
            });
            if again == Some(true) {
                Self::observe_documents(cx);
            }
        });
    }

    pub(crate) fn document_identity(&self) -> Option<u64> {
        if self.options.private
            || self.options.preview
            || self.options.embedded
            || self.sensitive
            || self.closing
            || self.options.foundation.workspace().is_none()
            || self.component_view().is_none()
            || !self.options.protection.permits(self.id, self.access_epoch)
        {
            return None;
        }
        self.controls.platform.tabs()?.identity()
    }

    pub(crate) fn agent_document(&mut self, request: &Value, cx: &mut Cx<Self>) -> Result<Value, String> {
        if self.document_target(cx).is_none() || !matches!(request.get("action").and_then(Value::as_str), Some("inspect" | "edit")) {
            return Err("This document is unavailable.".into());
        }
        self.controls.platform.tabs().unwrap().agent_document(request, cx)
    }

    pub(super) fn document_target(&self, cx: &olo_kit::WindowCx) -> Option<crate::document_requests::Target> {
        if !self.options.accepts_documents()
            || !cx.is_window_shown()
            || self.error.is_some()
            || self.pending.is_some()
            || self.running.as_ref().is_some_and(|r| r.checking)
            || self.queue.iter().any(|q| matches!(q.task, Task::CheckAccess | Task::Disconnected))
        {
            return None;
        }
        let tab = self.document_identity()?;
        let (position, revision, selection) = self.controls.platform.tabs()?.target(cx)?;
        let permit = crate::native::Permit { options: self.options.clone(), window: self.id, revision: self.revision_id()?, epoch: self.access_epoch };
        Some(crate::document_requests::Target { permit, tab, position, revision, selection, worker: self.component_owner()? })
    }

    fn open_dropped_documents(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Cx<Self>) {
        let Some(id) = self.document_identity() else { return };
        if paths.is_empty() || paths.len() > 32 || paths.iter().any(|p| !p.is_absolute()) {
            return;
        }
        let compare = self.options.foundation == Foundation::ComparisonView;
        if compare && paths.len() == 3 {
            cx.work(
                move || {
                    let n = crate::comparison_count(&paths);
                    (paths, n)
                },
                move |(files, n)| Message::Compared(id, files, n),
            );
        } else {
            self.open_document_groups(paths, if compare { 2 } else { 1 }, cx);
        }
    }

    fn open_document_groups(&mut self, paths: Vec<std::path::PathBuf>, count: usize, cx: &mut Cx<Self>) {
        if let Some(tabs) = self.controls.platform.tabs_mut()
            && !tabs.dropped(&paths, count, cx)
        {
            self.hub.send(HubEvent::OpenDocuments(paths));
        }
    }

    /// A popup may outlive its view. A choice must still be available
    /// on the same public control when the user releases the pointer.
    pub(crate) fn component_view(&self) -> Option<&otalk_runtime::View> {
        if self.access.shown() || self.cleaning() || self.edits.deferred != 0 || self.revision.is_some() {
            return None;
        }
        Some(&self.picture.as_ref()?.view)
    }

    pub(crate) fn app_permissions(&self) -> (olo_kit::app_access::RememberedAccess, String) {
        (self.options.remembered.clone(), model_access::requester(&self.options))
    }

    pub(crate) fn rex_tools(&self) -> Option<&crate::RexToolsLaunch> {
        if self.options.private
            || self.options.preview
            || self.options.embedded
            || self.options.installation.is_none()
            || self.sensitive
            || self.closing
            || self.component_view().is_none()
            || !self.options.protection.permits(self.id, self.access_epoch)
        {
            return None;
        }
        self.options.rex_tools.as_ref()
    }

    pub(crate) fn native_folder(&self, event: HubEvent) {
        self.hub.send(event)
    }

    pub(crate) fn native_event(&mut self, event: &str, binding: std::sync::Weak<()>, cx: &mut Cx<Self>) {
        if let Some(p) = &self.picture {
            let host = self.options.foundation;
            let target = if host.workspace().is_some() {
                let Some(n) = self.component_view().and_then(|view| crate::controls::platform::slot(view, host)) else { return };
                Some((n.key.clone(), n.start, n.end))
            } else {
                None
            };
            let previous = self.serial;
            self.enqueue(Task::Native { host, owner: p.owner.clone(), binding, target, event: event.into() }, None, cx);
            if let Some(tabs) = self.controls.platform.tabs_mut() {
                tabs.sent_choice(self.serial);
            } else if self.serial != previous && host == Foundation::Rex {
                self.controls.platform.navigation_sent(event, self.serial, cx);
            }
        }
    }

    pub(crate) fn component_owner(&self) -> Option<std::sync::Weak<()>> {
        self.picture.as_ref().map(|p| Arc::downgrade(&p.owner))
    }

    pub(crate) fn component_node(&self, key: &str) -> Option<&otalk_runtime::Node> {
        self.component_view()?.walk().find(|n| n.key == key && !n.flag("away") && !n.flag("disabled"))
    }

    pub(crate) fn invoke(&mut self, key: &str, name: &'static str, args: Vec<Value>, cx: &mut Cx<Self>) {
        self.invoke_control(key, name, args, None, cx);
    }

    pub(crate) fn edit_order(&mut self) -> u64 {
        self.serial += 1;
        self.sample_input = self.serial;
        self.serial
    }

    pub(crate) fn submit_change(&mut self, key: &str, value: impl Into<Value>, cx: &mut Cx<Self>) -> Option<u64> {
        let before = self.serial;
        self.invoke(key, "change", vec![value.into()], cx);
        (self.serial != before).then_some(self.serial)
    }

    pub(crate) fn invoke_guarded(&mut self, key: &str, name: &'static str, args: Vec<Value>, guard: gestures::Guard, cx: &mut Cx<Self>) {
        self.invoke_control(key, name, args, Some(guard), cx);
    }

    pub(crate) fn invoke_item(&mut self, key: &str, action: &'static str, guard: gestures::Guard, cx: &mut Cx<Self>) -> Option<u64> {
        self.invoke_control(key, action, vec![], Some(guard), cx)
    }

    fn invoke_control(&mut self, key: &str, name: &'static str, mut args: Vec<Value>, expected: Option<gestures::Guard>, cx: &mut Cx<Self>) -> Option<u64> {
        if self.gestures.moved() && matches!(name, "press" | "double_press") {
            return None;
        }
        let picture = self.picture.as_ref()?;
        let guarded = expected.is_some();
        let target = picture.view.walk().find(|n| n.key == key && n.callbacks.contains_key(name));
        if let Some(n) = target
            && let Some(guard) = expected.or_else(|| self.gestures.guard(n, name, &args))
            && guard.resolve(n, &mut args, &picture.view)
        {
            let owner = (guarded || n.kind == "DatePicker" || matches!(guard, gestures::Guard::Table(_) | gestures::Guard::Breakdown(..))).then(|| picture.owner.clone());
            let task = Task::Action { key: key.to_owned(), kind: n.kind.clone(), name, args, guard, owner };
            let reply = agent::defer_invocation(cx);
            let after_edits = if (matches!(n.kind.as_str(), "Stepper" | "DatePicker") && name == "change") || !self.controls.inputs.has_field_edit(cx) {
                Box::default()
            } else {
                match self.commit_fields_for_action(&picture.view.clone(), cx) {
                    Ok(serials) => serials,
                    Err(()) => {
                        if let Some(reply) = reply {
                            let _ = reply.send(false);
                        }
                        return None;
                    }
                }
            };
            let requires = if matches!(task, Task::Action { guard: gestures::Guard::DefaultButton(_), .. })
                && let Some(serial) = self.default_after_key.take()
            {
                [after_edits.as_ref(), &[serial]].concat().into_boxed_slice()
            } else {
                after_edits
            };
            let before = self.serial;
            self.enqueue_after(task, reply, requires, cx);
            return (self.serial != before).then_some(self.serial);
        }
        None
    }

    pub(crate) fn visible(&mut self, key: &str, rows: Range<usize>, columns: Range<usize>, cx: &mut Cx<Self>) {
        if self.controls.set_visible(key, &rows, &columns) {
            self.enqueue(Task::Visible { key: key.to_owned(), rows, columns }, None, cx);
        }
    }

    fn handles(&self, name: &str) -> bool {
        self.picture.as_ref().is_some_and(|p| p.events.contains(name))
    }

    fn key(&mut self, event: &KeyDownEvent, cx: &mut Cx<Self>) {
        let key = &event.keystroke;
        if key.composing {
            return;
        }
        // Give barless apps the same path from the keyboard as a
        // right-click. A focused control gets the first chance.
        if !key.modifiers.control
            && !key.modifiers.alt
            && !key.modifiers.platform
            && (key.key == "menu" || key.key == "f10" && key.modifiers.shift)
            && self.options.foundation != Foundation::Rex
            && let Some(commands) = self.component_view().and_then(otalk_runtime::View::command_menu)
        {
            let menu = commands.key.clone();
            if !event.is_held {
                keypad::context(self, &menu, cx.listener_bounds().center(), cx);
            }
            cx.stop_propagation();
            return;
        }
        if key.key == "escape" && self.gestures.clear(cx) {
            cx.stop_propagation();
            return;
        }
        if key.key == "escape" && (self.progress || self.revision.as_ref().is_some_and(|r| r.waiting.is_some())) {
            self.cancel();
            return;
        }
        // A window shortcut can reach us from outside this subtree.
        // Keep the matching release on the same path as the press.
        if self.handles("key_up") && !self.keyboard.contains_focused(cx) && !self.controls.inputs.editing(cx) {
            self.keyboard.focus(cx);
        }
        let before = self.serial;
        self.send_key("key", key, event.is_held, cx);
        self.default_after_key = None;
        if key.key == "enter" && !key.modifiers.modified() && cx.has_default_button() {
            // The kit clicks the default immediately after the window
            // listener. A failed handler must cancel that click too.
            self.default_after_key = (self.serial != before).then_some(self.serial);
            // Holding Enter must not accept a new question.
            if event.is_held {
                cx.stop_propagation();
            }
        }
    }

    fn send_key(&mut self, event: &'static str, key: &olo_kit::Keystroke, again: bool, cx: &mut Cx<Self>) {
        let release = event == "key_up";
        let handled = self.handles(event);
        let wants_release = !release && self.handles("key_up");
        if !handled && !wants_release && self.sent_keys.is_empty() {
            return;
        }
        let name = otalk_lang::library::KEYS.iter().find(|name| name.eq_ignore_ascii_case(&key.key)).map_or(key.key.as_str(), |s| *s);
        // A shortcut can wait on an edit even if the app only handles
        // key down. A release or a fresh press ends the previous hold.
        let previous = if release || !again { self.sent_keys.remove(name) } else { None };
        let press = if release { previous } else { None };
        // A slider, menu or editor may have taken the press. Only
        // forward releases for keys that reached the window.
        if release && press.is_none() {
            return;
        }
        if !release && (key.composing || !self.controls.platform.accepts_key(key)) {
            return;
        }
        if !handled {
            if wants_release && !again && !self.controls.inputs.editing(cx) {
                self.sent_keys.insert(name.to_owned(), KeyPress::Sent(Box::default()));
            }
            return;
        }
        let mods = key.modifiers;
        let shortcut = !release && (mods.control || mods.platform) && !matches!(name, "Ctrl" | "Shift" | "Alt" | "Super");
        let after_edits = match press {
            Some(KeyPress::Cancelled) => return,
            Some(KeyPress::Sent(edits)) => edits,
            None if shortcut && again => {
                let Some(edits) = self.controls.inputs.edits_for_repeat(cx) else { return };
                edits
            }
            None if shortcut && self.controls.inputs.has_field_edit(cx) => {
                let Some(view) = self.picture.as_ref().map(|p| p.view.clone()) else { return };
                let Ok(edits) = self.commit_fields_for_action(&view, cx) else { return };
                edits
            }
            None => Box::default(),
        };
        // A repeat depends on the original press and any newer edits.
        // Only the original press determines whether to send the release.
        let repeat = if again && !release { self.sent_keys.get(name) } else { None };
        let after_edits = match repeat {
            Some(KeyPress::Cancelled) => return,
            Some(KeyPress::Sent(first)) if !first.is_empty() && first != &after_edits => [first.as_ref(), &after_edits].concat().into_boxed_slice(),
            _ => after_edits,
        };
        let track = (!release && repeat.is_none() && (!after_edits.is_empty() || wants_release)).then(|| KeyPress::Sent(after_edits.clone()));
        let editing = release && self.controls.inputs.editing(cx);
        let text = key.key_char.as_deref().filter(|_| !editing && !key.composing && !mods.control && !mods.platform).unwrap_or_default();
        let serial = self.serial;
        let args = json!({"name":name,"ctrl":mods.control,"shift":mods.shift,"alt":mods.alt,"super":mods.platform,"again":again,"text":text});
        self.enqueue_after(Task::Event(event, vec![args]), None, after_edits, cx);
        if self.serial != serial
            && let Some(press) = track
        {
            self.sent_keys.insert(name.to_owned(), press);
        }
    }

    fn compact_move(&self) -> bool {
        // Keep a short tile's drop targets in reach. The Move menu
        // still offers Drop Here and Cancel Move.
        self.gestures.carrying() && self.viewport.1 < 240.
    }

    fn history_event(&self, command: &str) -> Option<&'static str> {
        let event = match command {
            "undo" => "undo",
            "redo" => "redo",
            _ => return None,
        };
        let view = self.component_view()?;
        if !self.handles(event)
            || view.history_disabled(event)
            || self.closing
            || self.options.embedded
            || self.options.foundation != Foundation::None
            || self.model_access.has_models()
            || view.command_menu().is_some()
        {
            return None;
        }
        Some(event)
    }

    fn menus(&self, cx: &mut Cx<Self>) -> Vec<Menu> {
        let mut menus = self.app_menus(cx);
        // A private window does not export commands to the tab menu.
        // Offer the trusted host's fixed choices inside the window.
        if self.controls.platform.has_vault()
            && !self.access.shown()
            && !self.cleaning()
            && self.options.trusted.is_some()
            && let Some(mut source) = self.authoring_menus().into_iter().find(|m| m.find_action("otalk-access").is_some())
        {
            let title = olo_kit::tr!("Change App");
            if !menus.iter().any(|menu| menu.title == title) {
                source.items.retain(|item| matches!(item, menu::MenuItem::Action(action) if !menus.iter().any(|m| m.find_action(&action.command).is_some())));
                if !source.items.is_empty() {
                    source.title = title.into();
                    menus.push(source);
                }
            }
        }
        menus
    }

    pub(crate) fn review_vault(&mut self, cx: &mut Cx<Self>) {
        if !agent::invoking() && self.controls.platform.has_vault() && self.options.trusted.is_some() && !self.cleaning() && !self.closing && cx.is_window_shown() {
            self.command("otalk-access", cx);
        }
    }

    pub(crate) fn review_rex_vault(&self, origin: &olo_rex::vault_controls::ReviewOrigin) {
        // The terminal may be minimized. Only the vault that received
        // the click can supply a live review window.
        if self.options.foundation == Foundation::Rex && self.options.trusted.is_some() && !self.cleaning() && !self.closing && origin.parent().is_some() {
            self.hub.send(HubEvent::VaultAccess(self.id, origin.clone()));
        }
    }

    fn file_menu(&self) -> Menu {
        let mut file = Menu::new("File").app_items(None);
        if !self.options.preview {
            return file.item("New Window", "new-window");
        }
        // The shortcuts sheet launches the desktop palette. Only enable
        // About once the preview has installed its own handler.
        for item in &mut file.items {
            if let menu::MenuItem::Action(action) = item {
                action.enabled = action.command == olo_kit::app_menu::ABOUT && self.picture.is_some();
            }
        }
        file
    }

    fn app_menus(&self, cx: &mut Cx<Self>) -> Vec<Menu> {
        if !self.access.shown() && !self.cleaning() {
            let mut host_file = false;
            let mut native = self.controls.platform.menus(cx, &mut |cx| {
                if barless(self.options.foundation) {
                    return Vec::new();
                }
                host_file = true;
                vec![self.file_menu(), self.controls.inputs.menu(cx)]
            });
            // A preview or pending service has no native menus. Only
            // DeskCalc and Screenshot use the popup as their entire menu.
            if native.is_empty()
                && let Some(picture) = &self.picture
                && let Some(commands) = picture.view.command_menu()
            {
                if barless(self.options.foundation) {
                    return vec![keypad::menu(commands, &self.controls.inputs, cx)];
                }
                let mut bar = vec![self.file_menu(), self.controls.inputs.menu(cx)];
                keypad::extend_menus(&mut bar, commands, picture.command_title.as_deref());
                // An app can also add commands to File. Keep Quit last.
                bar[0] = std::mem::take(&mut bar[0]).close_quit();
                return bar;
            }
            if !native.is_empty() {
                // A mixed editor can offer New for its own document.
                // Keep the host's New Window available alongside it.
                if self.options.models_ready()
                    && self.options.native_base.is_none()
                    && self.options.installation.is_some()
                    && !native.iter().any(|menu| menu.find_action("new-window").is_some())
                    && let Some(file) = native.iter_mut().find(|menu| menu.title == olo_kit::tr!("File"))
                {
                    let at = file
                        .items
                        .iter()
                        .position(|item| matches!(item, menu::MenuItem::Action(action) if matches!(action.command.as_str(), "new" | "open" | "close" | "quit")))
                        .unwrap_or(file.items.len());
                    file.items.splice(at..at, Menu::new("").item("New Window", "new-window").items);
                }
                // A script field can sit beside an editor. Its Edit menu
                // follows the insertion point while File and View still
                // belong to the selected native document.
                if self.options.models_ready() && self.controls.inputs.editing(cx) {
                    let edit = self.controls.inputs.menu(cx);
                    if let Some(slot) = native.iter_mut().find(|m| m.title == edit.title) {
                        *slot = edit;
                    } else {
                        native.insert(1, edit);
                    }
                }
                if let Some(picture) = &self.picture
                    && let Some(commands) = picture.view.command_menu()
                {
                    keypad::extend_menus(&mut native, commands, picture.command_title.as_deref());
                }
                if host_file {
                    native[0] = std::mem::take(&mut native[0]).close_quit();
                }
                return native;
            }
        }
        let mut menus = vec![self.file_menu().close_quit()];
        if !self.access.shown() && !self.cleaning() {
            let undo = self.history_event("undo").is_some();
            let redo = self.history_event("redo").is_some();
            menus.push(self.controls.platform.edit_menu(cx).unwrap_or_else(|| self.controls.inputs.menu_with_history(cx, undo, redo)));
        }
        if !self.access.shown()
            && let Some(picture) = &self.picture
        {
            let mut actions = Menu::new(if self.compact_move() { "Move" } else { "Actions" });
            let mut present = false;
            for node in picture.view.walk().filter(|n| n.kind == "Button" && !n.flag("away") && !n.flag("hidden") && (button_action(n).is_some() || !gestures::enabled(n))).take(64) {
                let enabled = self.controls.inputs.step_command(&node.key, cx).map_or_else(|| button_action(node).is_some(), |(_, _, enabled)| enabled);
                actions = actions.item(node.label().to_owned(), format!("otalk:{}", node.key)).enabled(enabled).checked(node.flag("selected"));
                present = true;
            }
            for menu in picture.view.walk().filter_map(|node| self.gestures.menu(node, self.options.private || self.sensitive)).take(128) {
                actions = actions.submenu(menu);
                present = true;
            }
            if self.gestures.carrying() {
                actions = actions.item("Cancel Move", "otalk-cancel-move");
                present = true;
            }
            if present {
                menus.push(actions);
            }
        }
        menus
    }

    pub(crate) fn popup_changes(&self, cx: &olo_kit::WindowCx) -> Option<olo_kit::window_actions::Authoring> {
        let surface = cx.surface_id()?;
        let entries = self.authoring_menus().into_iter().flat_map(|menu| menu.entries("").entries).collect::<Vec<_>>();
        olo_kit::window_actions::Authoring::from_entries(std::process::id(), surface, &self.options.app_id, &entries)
    }

    /// What the bar above the document offers: the person's own request for a
    /// change first, then a newer version of the app.
    fn notice_bar(&self, cx: &mut Cx<Self>) -> Option<Element> {
        if self.sensitive || self.options.preview || self.options.private || self.picture.is_none() || self.closing {
            return None;
        }
        let open = |label: &'static str, command: &'static str| {
            Button::new(label).on_click(cx.listener(move |w: &mut Window, _, _| w.hub.send(HubEvent::Author(crate::drafts::Owner::Document(w.id), command.into(), None))))
        };
        let (said, action, later) = if let Some((job, notice)) = self.request_notice {
            let later = Button::new("Later").on_click(cx.listener(move |w: &mut Window, _, _| {
                if !agent::invoking() {
                    w.hub.send(HubEvent::RequestLater(job));
                }
            }));
            (notice.words().to_owned(), open(notice.action(), request_notice::command(job)), later)
        } else {
            let source = self.options.releases.as_ref()?;
            let version = source.announcement()?;
            let source = source.clone();
            let later = Button::new("Later").on_click(cx.listener(move |_: &mut Window, _, cx| {
                if agent::invoking() {
                    return;
                }
                let source = source.clone();
                cx.work(move || source.later().map_err(|e| e.to_string()), Message::DeferredUpdate);
            }));
            (olo_kit::tr!("Version {} is available from Olo.", version), open(olo_kit::en!("Review Update…"), "otalk-update"), later)
        };
        let inset = if self.options.foundation.workspace().is_some() { m::SPACING } else { m::WINDOW_INSET };
        let room = f32::from(cx.viewport_size().width) - 2. * inset;
        let actions = action.natural_width() + m::SPACING + later.natural_width();
        let can_defer = room >= actions;
        let label = StringView::new(said);
        let beside = room > actions + m::SPACING && label.lines_at(room - actions - m::SPACING) == 1;
        // A tool bar's band. Without the rule it reads as a part of the app.
        let ground = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.panel_background));
            style::hline_above(g, b.left(), b.right(), b.bottom(), style::shade(&p, p.panel_background, 1.3));
        })
        .paint_key(style::key("notice-bar"))
        .absolute()
        .inset_0();
        let bar = div().relative().w_full().flex_shrink_0().flex().px(px(inset)).pt(px(if barless(self.options.foundation) { m::WINDOW_INSET } else { m::TIGHT })).pb(px(m::TIGHT)).child(ground);
        // The words say what the buttons are for, so a narrow window has them
        // above the buttons.
        Some(if beside {
            bar.items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(label)).children(can_defer.then_some(later)).child(action)
        } else {
            let buttons = div().w_full().flex().items_center().justify_end().gap(px(m::SPACING)).children(can_defer.then_some(later)).child(action);
            bar.flex_col().gap(px(m::TIGHT)).child(label.lines(2)).child(buttons)
        })
    }

    fn authoring_menus(&self) -> Vec<Menu> {
        let mut menus = Vec::new();
        if !self.options.private && !self.sensitive && self.options.authoring.is_some() && !self.options.preview {
            if self.options.trusted.is_some() {
                menus.push(Menu::new("File").item("New App…", "otalk-new-app"));
            }
            let mut source = Menu::new(if self.game { "Game" } else { "Source" }).item("Edit Source…", "otalk-source").item("Show Rules…", "otalk-rules").item("Manage Layers…", "otalk-layers");
            if self.options.trusted.is_some() {
                source = source.item("Ask for a Change…", "otalk-ask").item("Review Access…", "otalk-access");
                if let Some(releases) = &self.options.releases {
                    source = source.item(if releases.available() { "Review Update…" } else { "App Versions…" }, "otalk-update");
                }
            }
            if !self.access.shown()
                && let Some(p) = &self.picture
            {
                let mut choices = Menu::new("Rule for Control");
                let mut seen = std::collections::HashSet::new();
                for n in p.view.walk().filter(|n| !n.callbacks.is_empty() && !n.flag("secret")).take(128) {
                    let name = if n.string("name").is_empty() { n.string("label") } else { n.string("name") };
                    if name.is_empty() {
                        continue;
                    }
                    for rule in &n.rules {
                        if seen.insert((name, rule)) {
                            choices = choices.item(format!("{name}  ·  {rule}"), format!("otalk-rule:{rule}"));
                        }
                    }
                }
                if !seen.is_empty() {
                    source = source.submenu(choices);
                }
            }
            menus.push(source);
        }
        menus
    }

    pub(super) fn session_blocked(&self, cx: &olo_kit::WindowCx) -> bool {
        self.waiting_documents.unsaved()
            || self.controls.platform.session_blocked(cx)
            || self.suspended.as_deref().is_some_and(|held| held.session_blocked(cx))
            || self.suspended.is_none() && self.pending.as_ref().is_some_and(|s| !s.native.is_null())
    }

    fn menu_row(&mut self, cx: &mut Cx<Self>) -> Element {
        // Only the host's own ID can put its menus in terminal mode.
        let raw = self.options.foundation == Foundation::Rex && olo_rex::HostedRex::terminal_keys();
        let menus = self.menus(cx);
        let bar = MenuBar::said(cx, menus, |w: &mut Window, cx| w.menus(cx), menu::on_command, raw);
        olo_kit::menu::offer_context(self, cx, |w, _| w.authoring_menus());
        let waiting = self.revision.as_ref().and_then(|r| r.waiting);
        let busy = (self.progress || waiting.is_some()) && !self.access.shown();
        let notice = self.session_notice.filter(|_| !busy);
        if (!busy && notice.is_none()) || self.gestures.carrying() {
            return bar.into_element();
        }
        // Leave the controls under the pointer in place. The menu bar
        // folds its last titles into » when the message needs their room.
        let label = match notice {
            Some(olo_kit::SessionEnd::LogOut) => olo_kit::tr!("Log out canceled"),
            Some(olo_kit::SessionEnd::Restart) => olo_kit::tr!("Restart canceled"),
            Some(olo_kit::SessionEnd::ShutDown) => olo_kit::tr!("Shut down canceled"),
            None => waiting.unwrap_or(if self.revision.is_some() { "Updating this window…" } else { "Working…" }),
        };
        let cancel = if notice.is_some() {
            Some(Button::new("Dismiss").small().beside(style::SMALL_SIZE).on_click(cx.listener(|w: &mut Window, _, cx| {
                w.session_notice = None;
                cx.invalidate();
            })))
        } else {
            (!self.cleaning() && self.revision.as_ref().is_none_or(|r| r.paused_at.is_none()))
                .then(|| Button::new("Cancel").small().beside(style::SMALL_SIZE).on_click(cx.listener(|w: &mut Window, _, _| w.cancel())))
        };
        let button = cancel.as_ref().map_or(0., |b| b.natural_width() + m::SPACING);
        let room = (self.viewport.0 - m::BUTTON_MIN_WIDTH - 2. * m::SPACING - button).max(0.);
        let width = f32::from(style::text_width(olo_kit::words::of(label), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil().min(room);
        let status = StringView::new(label).small(true).height(m::SMALL_BUTTON_HEIGHT).right(true).cut(true).color(style::c(self.theme.menu_item_text));
        let bevel = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.menu_background));
            style::hline(g, b.left(), b.right(), b.top(), style::c(p.shine));
            style::hline_above(g, b.left(), b.right(), b.bottom(), style::tint(p.menu_background, 1.4));
        })
        .absolute()
        .inset_0();
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(px(menu::BAR_HEIGHT))
            .pr(px(m::SPACING))
            .gap(px(m::SPACING))
            .child(bevel)
            .child(div().flex_1().min_w_0().child(bar))
            .child(div().w(px(width)).child(status))
            .children(cancel)
    }

    fn cancel(&mut self) {
        if self.cleaning() {
            return;
        }
        if let Some(revision) = &self.revision {
            if !revision.pause || revision.paused_at.is_none() {
                revision.stop.cancel();
            }
            self.hub.send(HubEvent::Cancel(revision.turn));
        } else {
            self.stop.cancel();
        }
    }

    fn snapshot(&self, cx: &mut Cx<Self>, upgrade: bool) -> Option<Snapshot> {
        let withheld = self.options.preview
            || self.options.private
            || self.pending.is_some()
            || self.running.as_ref().is_some_and(|running| running.checking)
            || self.queue.iter().any(|queued| matches!(queued.task, Task::CheckAccess | Task::Disconnected))
            || self.revision.as_ref().is_some_and(|r| r.denied.is_some());
        // A recorder may prepare an audio handoff only when the replacement
        // can claim it. Rex still needs to release its session on every exec.
        if upgrade && (self.options.foundation == Foundation::Rex || !withheld && !self.closing && !self.sensitive && !self.access.shown()) {
            self.controls.platform.prepare_upgrade(cx);
            if let Some(held) = self.suspended.as_ref().filter(|_| self.model_access.primary_blocked()) {
                held.prepare_upgrade(cx);
            }
        }
        if withheld {
            return None;
        }
        self.window_state(cx, upgrade)
    }

    // A replacement worker in this window can restore a private draft
    // in memory. Only snapshot() can hand the state to another process.
    fn recovery(&self, cx: &mut Cx<Self>) -> Option<Snapshot> {
        self.window_state(cx, false)
    }

    fn window_state(&self, cx: &mut Cx<Self>, upgrade: bool) -> Option<Snapshot> {
        if self.access.shown() || self.sensitive {
            return None;
        }
        // A replacement worker must ask again. Never put directory
        // handles, previews or process data into a retry or a disk draft.
        let picture = self.picture.as_ref().filter(|p| !p.transient)?;
        let size = cx.viewport_size();
        Some(Snapshot {
            version: 1,
            app: self.options.app_id.clone(),
            window: self.id,
            access_epoch: self.access_epoch,
            revision: Some(picture.revision.clone()),
            size: (f32::from(size.width), f32::from(size.height)),
            // A retry retains the same child. Only a restart needs a copy.
            native: self.native_snapshot(upgrade, cx),
            state: picture.state.clone(),
            inputs: self.controls.inputs.save(cx),
            scroll: self.controls.offsets(),
        })
    }

    fn close(&mut self, cx: &mut Cx<Self>) {
        let Some((path, saved)) = self.options.draft_path(self.id).zip(self.snapshot(cx, false)) else {
            cx.close_window();
            return;
        };
        let options = self.options.clone();
        let id = self.id;
        let revision = self.revision_id().unwrap_or_default();
        let retire = self.suspended.as_deref().unwrap_or(&self.controls.platform).tabs().map(|tabs| tabs.retire()).unwrap_or_default();
        let discard = self.waiting_documents.unsaved().then(|| crate::native::Permit { options: options.clone(), window: id, epoch: self.access_epoch, revision: revision.clone() });
        cx.work(
            move || -> anyhow::Result<()> {
                if let Some(denial) = Denied::check(options.access.as_deref(), &revision) {
                    anyhow::ensure!(denial.confirmed(), "Couldn’t check access. Reconnect before closing this window.");
                    options.forget_if_current(id, saved.access_epoch);
                    return Ok(());
                }
                let _guard = options.draft_writer(id);
                if options.protection.permits(id, saved.access_epoch) {
                    crate::drafts::replace(&path, &serde_json::to_vec(&saved)?)?;
                }
                drop(_guard);
                for copy in retire {
                    copy.run();
                }
                if let Some(permit) = discard {
                    permit.discard_waiting();
                }
                Ok(())
            },
            |result| Message::Closed(result.map_err(|e| e.to_string())),
        );
    }
}

fn barless(foundation: Foundation) -> bool {
    matches!(foundation, Foundation::Calculator | Foundation::Capture)
}

fn viewport(cx: &Cx<Window>, foundation: Foundation) -> (f32, f32) {
    let bar = if barless(foundation) { 0. } else { menu::BAR_HEIGHT };
    let size = cx.viewport_size();
    (f32::from(size.width), (f32::from(size.height) - bar).max(1.0))
}

fn button_action(node: &otalk_runtime::Node) -> Option<&'static str> {
    ["press", "double_press"].into_iter().find(|name| node.callbacks.contains_key(*name))
}

impl View for Window {
    type Message = Message;

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        if let Some(capture) = &mut self.capture {
            capture.body();
        }
        let room = if self.options.embedded { self.viewport } else { viewport(cx, self.options.foundation) };
        let palette = theme::palette();
        let language = olo_kit::words::current().code;
        if room != self.viewport || !Arc::ptr_eq(&self.theme, &palette) || self.language != language {
            if self.viewport != room {
                self.controls.resized();
            }
            self.viewport = room;
            self.theme = palette;
            if self.language != language {
                self.language = language;
                // A window waiting for access may have no worker to refresh it.
                self.sync_title(self.picture.as_ref(), cx);
            }
            if !(self.options.embedded && self.first_open) && (self.running.is_some() || self.worker.is_some()) {
                self.enqueue(Task::Refresh, None, cx);
            }
        }
        if !self.options.embedded {
            // The kit can paint the new frame before the worker has
            // chosen the panes and navigation commands for that size.
            cx.window_state::<olo_kit::review::LayoutPending>().0 = (self.running.is_some() || !self.queue.is_empty()) && self.picture.as_ref().is_some_and(|p| p.viewport != room);
        }
        let root = div().relative().size_full().flex().flex_col();
        let closing = self.closing && (self.options.foundation.workspace().is_some() || self.options.models_ready());
        let alert = !self.options.embedded && !closing && !self.access.shown() && (self.error.is_some() || self.draft_loss && self.picture.is_some());
        if std::mem::replace(&mut self.fitting_alert, alert) && !alert {
            olo_kit::set_content_height(cx, None);
        }
        if closing {
            // The close vote has finished. Keep further edits out while the
            // worker writes the toolbar draft. A failed write brings it back.
            return root.child(div().p(px(m::WINDOW_INSET)).child(StringView::new("Closing…")));
        }
        let root = if self.options.embedded {
            let sample = root.overflow_hidden().on_bounds_changed(cx.listener(|w: &mut Window, b: &olo_kit::Bounds<olo_kit::Pixels>, cx| {
                w.size_sample((f32::from(b.size.width), f32::from(b.size.height)), cx);
            }));
            if self.first_open {
                return sample;
            }
            sample
        } else if self.options.foundation.native_keyboard() || self.model_access.has_models() {
            // The native form and desktop own the keyboard. A live layer
            // cannot capture a press or its release through window events.
            let root = root.child(self.menu_row(cx));
            if let Some(tabs) = self.controls.platform.tabs() { root.children(tabs.notice(cx)).children(tabs.strip(cx)) } else { root }
        } else {
            let mut root = if barless(self.options.foundation) {
                menu::offer(self, cx, |w, cx| w.menus(cx));
                menu::offer_context(self, cx, |w, _| w.authoring_menus());
                root
            } else {
                root.child(self.menu_row(cx))
            };
            if self.options.foundation != Foundation::Rex
                && let Some(commands) = self.component_view().and_then(otalk_runtime::View::command_menu)
            {
                let key = commands.key.clone();
                root = root.on_mouse_down(olo_kit::MouseButton::Right, cx.listener(move |w: &mut Window, e: &olo_kit::MouseDownEvent, cx| keypad::context(w, &key, e.position, cx))).capture_key_down(
                    cx.listener(|w: &mut Window, e: &KeyDownEvent, cx| {
                        if keypad::shortcut(w, e, cx) {
                            cx.stop_propagation()
                        }
                    }),
                );
            }
            if self.game || self.handles("key_up") {
                self.keyboard.focus_if_none(cx);
                root = root.track_focus(&self.keyboard);
            }
            if self.game || self.handles("key_up") || self.handles("key") {
                root = root.on_key_up(cx.listener(|w: &mut Window, e: &olo_kit::KeyUpEvent, cx| w.send_key("key_up", &e.keystroke, false, cx)));
            }
            if self.game {
                root = root.capture_key_down(cx.listener(|w: &mut Window, e: &KeyDownEvent, cx| {
                    if !e.keystroke.composing
                        && !e.keystroke.modifiers.modified()
                        && matches!(e.keystroke.key.as_str(), "space" | "enter" | "left" | "right" | "up" | "down")
                        && w.handles("key")
                        && !w.controls.inputs.editing(cx)
                    {
                        w.key(e, cx);
                        cx.stop_propagation();
                    }
                }));
            }
            root.on_window_key_down(cx.listener(|w: &mut Window, e: &KeyDownEvent, cx| w.key(e, cx)))
        };
        if let Some(card) = self.access.card(!self.options.private && self.options.access.as_ref().is_some_and(|h| h.review.is_some()), cx) {
            // An unavailable collection cannot be described as empty.
            return root.child(card);
        }
        let root = root.children(self.notice_bar(cx));
        let mut root = self.gestures.watch(root, cx);
        // Document drops carry the active tab's ID through View::drop_over.
        // A second receiver here would accept files while that tab is paused.
        if !self.options.preview && self.options.foundation.workspace().is_none() && (self.handles("drop") || self.handles("open_file")) {
            root = root.on_drop(cx.listener(|w: &mut Window, files: &ExternalPaths, cx| {
                w.enqueue(Task::Files { paths: files.paths().to_vec(), dropped: true }, None, cx);
            }));
        }
        let card = if let Some(error) = &self.error {
            let title = if matches!(error.as_str(), PROTECTED_STOPPED | PROTECTED_FILES) {
                "This window can’t resume"
            } else if self.picture.is_none() {
                "Couldn’t open this revision"
            } else {
                "Couldn’t finish this change"
            };
            let mut buttons = div().flex().gap(px(m::TIGHT)).justify_end();
            if self.picture.is_some() {
                // Dismissing an error must leave the insertion point in the draft.
                let dismiss = Button::new("Dismiss").on_click(cx.listener(|w: &mut Window, _, cx| {
                    w.error = None;
                    // A failed timer consumed its wake without publishing
                    // a new picture. Resume from the worker's next deadline.
                    if w.wake.is_none()
                        && let Some(at) = w.worker.as_deref().and_then(Worker::next_wake)
                    {
                        w.schedule_wake(Some(at), cx);
                    }
                    cx.invalidate();
                }));
                buttons = buttons.child(dismiss.into_element().keeps_focus());
            }
            if matches!(error.as_str(), PROTECTED_STOPPED | PROTECTED_UPDATE | PROTECTED_FILES) {
                if self.picture.is_none() {
                    buttons = buttons.child(Button::new("Close Window").on_click(cx.listener(|_: &mut Window, _, cx| cx.request_close())));
                }
            } else if !matches!(error.as_str(), RETRY_COMMAND | SKIPPED_FOCUS) {
                let retry = Button::new("Retry").on_click(cx.listener(|w: &mut Window, _, cx| w.retry(cx)));
                buttons = buttons.child(retry.into_element().keeps_focus());
            }
            Some(alert_card(Tone::Failure, title, error.clone(), buttons))
        } else if self.draft_loss && self.picture.is_some() {
            // Retry can clear a turn error. Only a separate press should
            // dismiss the draft warning that follows it.
            let dismiss = Button::new("Dismiss").on_click(cx.listener(|w: &mut Window, event: &olo_kit::ClickEvent, cx| {
                if event.click_count() == 1 && w.error.is_none() {
                    w.draft_loss = false;
                    cx.invalidate();
                }
            }));
            let buttons = div().flex().justify_end().child(dismiss.into_element().keeps_focus());
            let title = olo_kit::tr!("Some unsaved text was lost");
            let detail = olo_kit::tr!("OTalk couldn’t keep every draft while the app was changing.");
            Some(alert_card(Tone::Failure, title, detail, buttons))
        } else {
            None
        };
        let tabs = self.controls.platform.tabs().filter(|t| t.focused());
        if let Some(card) = card {
            let mut row = div().p(px(m::SPACING)).flex_shrink_0().child(card);
            if self.fitting_alert && (tabs.is_some() || self.picture.is_none()) {
                // Ordinary pictures measure their own content below the alert.
                let draft = if tabs.is_some() { Controls::SHALLOW_HEIGHT } else { 0. };
                row = row.on_layout_bounds_changed(move |b, cx| olo_kit::set_content_height(cx, Some(f32::from(b.bottom()) + draft)));
            }
            root = root.child(row);
        }
        if let Some(tabs) = tabs {
            root = root.child(div().flex().flex_col().flex_1().min_h_0().min_w_0().p(px(m::WINDOW_INSET)).overflow_hidden().child(tabs.element()));
        } else if let Some(picture) = &self.picture {
            root = root.child(self.controls.draw(&picture.view, &self.gestures, self.viewport, self.fitting_alert, cx));
        } else if self.error.is_none() && !self.progress {
            root = root.child(div().p(px(m::WINDOW_INSET)).child(StringView::new("Opening…")));
        }
        if self.compact_move() {
            return root;
        }
        let waiting = self.revision.as_ref().and_then(|r| r.waiting);
        if self.gestures.carrying() {
            let cancel = Button::new("Cancel Move").on_click(cx.listener(|w: &mut Window, _, cx| {
                w.gestures.clear(cx);
            }));
            let label = StringView::new(waiting.unwrap_or("Choose a drop target.")).cut(true);
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(m::SPACING))
                    .px(px(m::WINDOW_INSET))
                    .pt(px(m::TIGHT))
                    .pb(px(m::WINDOW_INSET))
                    .flex_shrink_0()
                    .child(div().flex_1().min_w_0().child(label))
                    .child(cancel),
            );
        }
        root
    }

    fn message(&mut self, message: Message, cx: &mut Cx<Self>) {
        match message {
            Message::DeferredUpdate(result) => {
                if let Err(error) = result {
                    self.error = Some(error);
                } else {
                    self.hub.send(HubEvent::UpdateNotice);
                }
                cx.invalidate();
            }
            Message::UpdateNotice => cx.invalidate(),
            Message::Request(notice) => {
                self.request_notice = notice;
                cx.invalidate();
            }
            Message::AccessChanged => {
                self.stop.activity_access_changed(&self.options.remembered);
                if let Some(revision) = &self.revision {
                    revision.stop.activity_access_changed(&self.options.remembered);
                }
                // Stop retired services immediately, including any hidden
                // alongside a document with unsaved work. Refresh the VM's
                // layout so all instances use the same access decision.
                self.controls.platform.access_changed(cx);
                if let Some(platform) = self.suspended.as_mut() {
                    platform.access_changed(cx);
                }
                if !self.closing && !self.access.shown() && !self.sensitive {
                    self.enqueue(Task::Refresh, None, cx);
                }
            }
            Message::ModelAccess(reply) => self.model_answer(reply, cx),
            Message::Documents(reply) => {
                if !self.closing
                    && let Some(tabs) = self.controls.platform.tabs_mut()
                {
                    tabs.reply(reply, cx);
                }
            }
            Message::Compared(id, paths, count) => {
                if self.document_identity() == Some(id) {
                    self.open_document_groups(paths, count, cx);
                }
            }
            Message::Sight(serial, event) => {
                if let Some(capture) = &mut self.capture {
                    capture.sight(serial, event);
                }
            }
            Message::About => {
                if self.handles("about") && !self.command_blocked(cx) {
                    self.enqueue(Task::Event("about", vec![]), None, cx);
                }
            }
            Message::Done(done) => self.done(*done, cx),
            Message::Protected(result) => {
                if !self.cleaning() {
                    return;
                }
                // A grant change during the check needs another answer.
                // Preserve the refresh that reads the changed records.
                let result = match result {
                    Ok(Some(next)) if self.queue.iter().any(|q| matches!(q.task, Task::Disconnected)) => Err(Denied::disconnected(&next.picture.revision)),
                    Ok(Some(next)) if self.queue.iter().any(|q| matches!(q.task, Task::CheckAccess)) => {
                        for q in &mut self.queue {
                            if matches!(q.task, Task::CheckAccess) {
                                q.task = Task::Refresh;
                            }
                        }
                        self.protect(next, false, cx);
                        return;
                    }
                    other => other,
                };
                let Some(running) = self.finished(cx) else { return };
                match result {
                    Err(denied) => self.deny(denied, cx),
                    Ok(Some(next)) => self.present(next.picture, next.saved, running.serial, None, next.changed, cx),
                    Ok(None) => {
                        self.stop.cancel();
                        if let Some(timer) = self.wake.take() {
                            cx.cancel(timer);
                        }
                        self.generation += 1;
                        self.subscription = None;
                        let worker = self.worker.take();
                        let queue = std::mem::take(&mut self.queue);
                        olo_kit::app_kit::pool::run(move || {
                            for queued in queue {
                                if let Some(reply) = queued.reply {
                                    let _ = reply.send(false);
                                }
                                if let Task::Offer(offer) = queued.task {
                                    let _ = offer.reply.send(Err("This protected window can’t accept requests.".into()));
                                }
                            }
                            drop(worker);
                        })
                        .detach();
                        self.picture = None;
                        self.controls = Controls::default();
                        self.gestures = gestures::Gestures::default();
                        self.edits = Edits::default();
                        self.error = Some(PROTECTED_FILES.into());
                        cx.invalidate();
                    }
                }
                self.next(cx);
            }
            Message::Access(epoch, Ok(Some(request))) if !self.first_open && self.access.waiting(epoch) => {
                // A disconnect left the prior draft intact. A later check
                // can confirm revocation while the worker is still gone.
                // Finish removing it before allowing a fresh review.
                cx.work(self.options.after_disconnect(self.id), move |()| Message::Revoked(epoch, request));
            }
            Message::Revoked(epoch, request) => {
                self.access.completed(epoch, Ok(Some(request)), self.options.access.as_ref(), cx);
            }
            Message::Access(epoch, reply) => {
                if self.access.completed(epoch, reply, self.options.access.as_ref(), cx) {
                    self.retry(cx);
                }
            }
            Message::Refresh => self.invalidated(cx),
            Message::Released(serial) => self.gestures.release(serial, cx),
            Message::OpenFiles(paths) if !self.options.preview && self.options.foundation.workspace().is_none() => self.enqueue(Task::Files { paths, dropped: false }, None, cx),
            Message::OpenFiles(_) => {}
            Message::Offer(request) => self.enqueue(Task::Offer(request), None, cx),
            Message::Pause(turn) => {
                if let Some(old) = self.revision.take() {
                    for timer in [old.deferred, old.preparing].into_iter().flatten() {
                        cx.cancel(timer);
                    }
                    old.discard();
                }
                let mut revision = Revision::new(turn, true);
                if self.options.timings.is_some() && !self.options.private && !self.sensitive {
                    revision.timing = Some(Staging { ready_us: monotonic_us(), ..Staging::default() });
                }
                self.revision = Some(revision);
                self.next(cx);
            }
            Message::Prepare(turn) => self.prepare(turn, cx),
            Message::Restore(turn) => {
                let mut revision = Revision::new(turn, true);
                revision.paused_at = self.revision.as_ref().and_then(|r| r.paused_at);
                revision.restore = true;
                if let Some(old) = self.revision.replace(revision) {
                    old.discard();
                }
                self.prepare(turn, cx);
            }
            Message::Prepared(turn, result) => {
                if let Some(r) = &mut self.revision
                    && r.turn == turn
                {
                    if let Some(timer) = r.preparing.take() {
                        cx.cancel(timer);
                    }
                    if r.waiting.take().is_some() {
                        cx.invalidate();
                    }
                    match result {
                        Ok(None) => self.vote(turn, self.revision_id().ok_or_else(|| "The window changed during preparation.".to_owned())),
                        Ok(Some(worker)) if !r.restore && self.picture.as_ref().is_some_and(|p| p.revision == worker.revision()) => {
                            self.vote(turn, Ok(worker.revision().to_owned()));
                            olo_kit::app_kit::pool::run(move || drop(worker)).detach();
                        }
                        Ok(Some(worker)) => {
                            if self.options.timings.is_some() && !self.options.private && !self.sensitive {
                                let at = monotonic_us();
                                let timing = r.timing.get_or_insert_with(|| Staging { ready_us: at, ..Staging::default() });
                                timing.prepared_us = Some(at);
                                timing.used_pending = worker.used_pending;
                            }
                            r.candidate = Some(worker);
                            self.next(cx);
                        }
                        Err(why) => self.vote(turn, Err(why)),
                    }
                } else if let Ok(Some(worker)) = result {
                    olo_kit::app_kit::pool::run(move || drop(worker)).detach();
                }
            }
            Message::Decision(turn, result) => self.decide(turn, result, cx),
            Message::Subscribed(serial, s) if serial == self.generation => self.subscription = Some(s),
            Message::Changed { generation, initial } if generation == self.generation => {
                // The service resets the subscription after a permission
                // decision. Focus can return before that decision commits.
                if initial {
                    self.hub.send(HubEvent::RecordAccessChanged(self.id));
                }
                self.invalidated(cx);
            }
            Message::Offline(serial) if serial == self.generation => {
                self.subscription = None;
                if self.revision.is_some() && !self.cleaning() {
                    // Publication retires the old subscription. Reconnect
                    // after the decision, even if the revision rolls back.
                    self.reconnect = true;
                } else if self.options.access.is_some() {
                    self.enqueue(Task::Disconnected, None, cx);
                } else {
                    self.error = Some("The data service disconnected. Your text is still in this window.".into());
                    cx.invalidate();
                }
            }
            Message::Subscribed(..) | Message::Changed { .. } | Message::Offline(_) => {}
            Message::Closed(Ok(())) => cx.close_window(),
            Message::NewApp(result) => {
                if let Err(reason) = result {
                    self.error = Some(format!("Couldn’t open New App. {reason}"));
                    cx.invalidate();
                }
            }
            Message::Closed(Err(e)) => {
                self.error = Some(format!("Couldn’t save this window’s draft. {e}"));
                self.closing = false;
                cx.cancel_deferred_close();
                cx.invalidate();
            }
        }
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if self.options.embedded {
            return self.controls.inputs.command(command, cx);
        }
        if self.controls.platform.has_vault() && command.starts_with("otalk-") && agent::invoking() {
            return false;
        }
        if !self.closing
            && self.component_view().is_some()
            && let Some(tabs) = self.controls.platform.tabs_mut()
            && let Some(handled) = tabs.command(command, cx)
        {
            return handled;
        }
        match command {
            "quit" => olo_kit::close_all_and_quit(),
            "close" => cx.request_close(),
            "new-window" if self.options.preview => return false,
            "new-window" => self.hub.send(HubEvent::New),
            "otalk-new-app" if !self.options.private && !self.sensitive && !self.options.preview && self.options.authoring.is_some() => {
                let Some(host) = self.options.trusted.clone() else { return false };
                cx.work(move || host.new_app().map_err(|e| e.to_string()), Message::NewApp);
            }
            "otalk-source" | "otalk-rules" | "otalk-layers" | "otalk-access" | "otalk-update" | "otalk-ask"
                if !self.options.private && !self.sensitive && !self.options.preview && self.options.authoring.is_some() =>
            {
                self.hub.send(HubEvent::Author(crate::drafts::Owner::Document(self.id), command.into(), agent::take_invocation_activation(cx)));
            }
            _ if self.access.shown() || self.cleaning() => return false,
            "undo" | "redo" | "cut" | "copy" | "paste" | "select-all" if self.options.models_ready() && self.controls.inputs.editing(cx) => {
                return !self.closing && self.controls.inputs.command(command, cx);
            }
            _ if (command.starts_with("otalk:") || command.starts_with("otalk-item:")) && self.command_blocked(cx) => return false,
            _ if command.starts_with("otalk-item:") || command == "otalk-cancel-move" => return self.item_command(command, cx),
            _ => {
                if command.starts_with("otalk-rule:") {
                    if !self.authoring_menus().iter().any(|menu| menu.entries("").entries.iter().any(|e| e.command == command && e.enabled)) {
                        return false;
                    }
                    self.hub.send(HubEvent::Author(crate::drafts::Owner::Document(self.id), command.into(), agent::take_invocation_activation(cx)));
                } else if let Some(key) = command.strip_prefix("otalk:") {
                    let Some(button) = self.picture.as_ref().and_then(|p| p.view.walk().find(|n| n.kind == "Button" && n.key == key && !n.flag("away") && !n.flag("hidden"))) else {
                        return false;
                    };
                    if let Some((parent, increase, enabled)) = self.controls.inputs.step_command(key, cx) {
                        return enabled && self.step_entry(parent, increase, cx);
                    }
                    let Some(action) = button_action(button) else { return false };
                    self.invoke(key, action, vec![], cx);
                } else if let Some(event) = self.history_event(command)
                    && !self.controls.inputs.editing(cx)
                    && !self.controls.inputs.composing(cx)
                {
                    self.enqueue(Task::Event(event, vec![]), None, cx);
                } else {
                    if self.options.foundation.workspace().is_some() {
                        return !self.closing && self.component_view().is_some() && self.controls.platform.command(command, cx);
                    }
                    return self.controls.platform.command(command, cx) || self.controls.inputs.command(command, cx);
                }
            }
        }
        true
    }

    // The native pane chooses the destination and drag action.
    fn takes_drops(&self) -> bool {
        self.document_identity().is_some() || !self.closing && self.controls.platform.takes_drops() && self.component_view().is_some()
    }

    fn drop_over(&mut self, offer: Option<&olo_kit::DropOffer>, at: olo_kit::Point<olo_kit::Pixels>, cx: &mut Cx<Self>) -> Option<olo_kit::DropAccept> {
        if let Some(id) = self.document_identity() {
            let offer = offer?;
            return (offer.copy && offer.has("text/uri-list") && offer.paths.len() <= 32).then(|| olo_kit::DropAccept {
                target: format!("document:{id}"),
                mime: "text/uri-list".into(),
                action: olo_kit::DragAction::Copy,
                allow_copy: false,
            });
        }
        self.controls.platform.drop_over(offer, at, cx)
    }

    fn dropped(&mut self, files: olo_kit::Dropped, cx: &mut Cx<Self>) {
        if let Some(id) = self.document_identity() {
            if files.action == olo_kit::DragAction::Copy
                && files.target == format!("document:{id}")
                && files.mime == "text/uri-list"
                && files.data.len() <= 512 * 1024
                && let Ok(lines) = std::str::from_utf8(&files.data)
                && let Some(paths) = lines.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).take(33).map(olo_kit::file_uri_path).collect::<Option<Vec<_>>>()
                && paths.len() <= 32
            {
                self.open_dropped_documents(paths, cx);
            }
        } else if self.takes_drops() {
            self.controls.platform.dropped(files, cx);
        }
    }

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        self.controls.platform.active(active, cx);
        // A slow turn may return after focus has left and come back.
        // Discard any outstanding cues from the previous focus.
        self.silent_through = self.serial;
        if active && self.game && !self.options.embedded && !self.keyboard.contains_focused(cx) && !self.controls.inputs.editing(cx) && !self.access.shown() {
            self.keyboard.focus(cx);
        }
        if !active {
            self.player.stop();
            // Deactivation can take the release event to another window.
            olo_kit::widgets::control::cancel_pointer(cx);
            self.controls.inputs.deactivate(cx);
            self.controls.end_selection();
            if self.gestures.pointing() {
                self.gestures.clear(cx);
            }
        }
        let event = if active { "focus" } else { "blur" };
        if self.handles(event) {
            self.enqueue(Task::Event(event, vec![]), None, cx);
        }
        if !active {
            self.sent_keys.clear();
        }
    }

    fn window_shown(&mut self, shown: bool, cx: &mut Cx<Self>) {
        self.controls.platform.shown(shown, cx);
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if !self.closing && !self.dismiss_waiting(cx) {
            return false;
        }
        if !self.closing && (!self.controls.platform.close_requested(true, cx) || self.suspended.as_deref_mut().is_some_and(|held| !held.close_requested(false, cx))) {
            return false;
        }
        if !self.closing && self.worker.is_none() && self.running.is_none() && self.picture.is_none() {
            return true;
        }
        cx.defer_close();
        if self.closing {
            return false;
        }
        self.closing = true;
        if self.options.foundation.workspace().is_some() {
            cx.invalidate();
        }
        self.player.stop();
        self.stop.close_desktop();
        if self.handles("close") {
            self.enqueue(Task::Event("close", vec![]), None, cx);
        }
        if let Some(revision) = &self.revision {
            self.hub.send(HubEvent::Cancel(revision.turn));
        }
        self.next(cx);
        false
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.options.document_files.release_window(self.id);
        if let Some(mut suspended) = self.suspended.take() {
            suspended.close(cx);
        }
        self.controls.platform.close(cx);
        self.stop.cancel();
        if let Some(worker) = self.worker.take() {
            olo_kit::app_kit::pool::run(move || drop(worker)).detach();
        }
        if let Some(revision) = self.revision.take() {
            revision.discard();
        }
        self.subscription = None;
        self.hub.send(HubEvent::Closed(self.id));
        if let Some(path) = self.options.inspection_path(self.id) {
            olo_kit::app_kit::pool::run(move || {
                let _ = std::fs::remove_file(path);
            })
            .detach();
        }
    }

    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        serde_json::to_string(&self.snapshot(cx, true)?).ok()
    }
}

#[cfg(test)]
#[path = "tests.rs"]
pub(crate) mod tests;
