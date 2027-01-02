//! What carries out a person’s Ask, Sign In and Stop, follows the files and
//! the tab of a request, and keeps how the request stands. A window has one
//! of these, and so does a follower. Each has a thread of its own, which
//! sleeps until something happens.

use std::{
    mem,
    path::Path,
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex, Once,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};

use anyhow::{Result, anyhow};
use olo_kit::{tr, watch::Watch, words};
use otalk_package::Registry;
use otalk_tools::requests::{self, Standing};
use serde_json::json;
use tokio::{
    sync::{
        Notify,
        mpsc::{self, UnboundedReceiver, UnboundedSender},
        oneshot, watch,
    },
    task::{JoinHandle, LocalSet, spawn_local},
    time::{Instant, sleep_until, timeout},
};

use super::{
    Request,
    course::{Course, START, Tab},
    local,
    memory::{self, Files, Kept},
    progress::{Reason, State},
    screen::Screen,
    stream::{self, Closed, Event, Link, Look, Terminal},
};

const MODEL: &str = "claude-opus-5-6";
const EFFORT: &str = "high";
/// A page waits this long for the first look at a tab from before.
const FIRST: Duration = Duration::from_secs(3);
/// Before the one attempt to connect again by itself.
const AGAIN: Duration = Duration::from_secs(1);
/// How long a program that ends waits for a start or a stop.
const ENDING: Duration = Duration::from_secs(4);

/// What the engine tells its window or its follower.
pub(super) enum News {
    /// How the person likes to see it. Read once.
    Kept {
        shown: bool,
        share: Option<f32>,
    },
    /// `order` is the last press it carries out. An answer to an earlier
    /// one is old.
    State {
        order: u64,
        ready: bool,
        state: Arc<State>,
    },
    Display(Link, Terminal),
    /// The terminal has something new to draw.
    Changed,
    /// Whether this window has the tab. Its keys go there only then.
    Held(bool),
    Closed,
    /// A command didn’t work.
    Failed(String),
}

pub(super) type Tell = Arc<dyn Fn(News) + Send + Sync>;

/// A start or a stop goes on after its window is closed. Hold this until it
/// is done, so that a program which ends with the window waits for it.
struct Busy;

static BUSY: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

impl Busy {
    fn new() -> Self {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            olo_kit::on_looper_exit(|| {
                let busy = BUSY.0.lock().unwrap_or_else(|e| e.into_inner());
                let _ended = BUSY.1.wait_timeout_while(busy, ENDING, |busy| *busy > 0);
            });
        });
        *BUSY.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        Self
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        *BUSY.0.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        BUSY.1.notify_all();
    }
}

enum Order {
    Ask(u64, Busy),
    SignIn(u64, Busy),
    Stop(u64, Busy),
    Show,
    TakeBack,
}

/// The side of the window. Dropping it ends the thread and leaves the tab
/// as it is.
pub(super) struct Engine {
    orders: UnboundedSender<Order>,
    newest: Arc<AtomicU64>,
}

impl Engine {
    pub fn start(request: Request, holds: bool, look: watch::Receiver<Look>, tell: Tell) -> Self {
        let (orders, pressed) = mpsc::unbounded_channel();
        let newest = Arc::new(AtomicU64::new(0));
        let (latest, failed) = (newest.clone(), tell.clone());
        let run = move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => return tell(News::Failed(error.to_string())),
            };
            let (heard, events) = mpsc::unbounded_channel();
            LocalSet::new().block_on(&runtime, Work::new(request, holds, look, latest, tell, heard).run(pressed, events));
        };
        if let Err(error) = thread::Builder::new().name("claude-code".into()).spawn(run) {
            failed(News::Failed(error.to_string()));
        }
        Self { orders, newest }
    }

    /// The number of the last press. States from before it are old.
    pub fn newest(&self) -> u64 {
        self.newest.load(Ordering::Acquire)
    }

    fn press(&self, order: fn(u64, Busy) -> Order) {
        let number = self.newest.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.orders.send(order(number, Busy::new()));
    }

    pub fn ask(&self) {
        self.press(Order::Ask);
    }

    pub fn sign_in(&self) {
        self.press(Order::SignIn);
    }

    pub fn stop(&self) {
        self.press(Order::Stop);
    }

    pub fn show(&self) {
        let _ = self.orders.send(Order::Show);
    }

    pub fn take_back(&self) {
        let _ = self.orders.send(Order::TakeBack);
    }
}

struct Stream {
    stop: oneshot::Sender<()>,
    take: Rc<Notify>,
    task: JoinHandle<()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    Request {
        /// Leave the model to Claude Code’s own settings.
        own_model: bool,
    },
    SignIn,
}

struct Work {
    request: Request,
    registry: Registry,
    files: Files,
    /// A window. A follower starts nothing and closes nothing.
    holds: bool,
    look: watch::Receiver<Look>,
    newest: Arc<AtomicU64>,
    order: u64,
    tell: Tell,
    said: Option<(u64, bool, State)>,
    ready: bool,
    course: Course,
    kept: Kept,
    /// What Claude Code got on its command line.
    words: String,
    stream: Option<Stream>,
    /// Each connection has a number. What an old one still says doesn’t count.
    serial: u64,
    heard: UnboundedSender<(u64, Event)>,
    /// This engine saw the program run.
    seen: bool,
    /// This engine started it.
    ours: bool,
    /// A start may be repeated once in a new conversation.
    retry: bool,
    /// The connection broke, and no screen came since.
    broke: bool,
    first: Option<Instant>,
    start: Option<Instant>,
    again: Option<Instant>,
}

impl Work {
    fn new(request: Request, holds: bool, look: watch::Receiver<Look>, newest: Arc<AtomicU64>, tell: Tell, heard: UnboundedSender<(u64, Event)>) -> Self {
        Self {
            registry: Registry::new(&request.profile),
            files: Files::new(&request.profile, &request.id),
            words: request.handoff.prompt.clone(),
            request,
            holds,
            look,
            newest,
            order: 0,
            tell,
            said: None,
            ready: false,
            course: Course::new(Standing { current: true, ..Default::default() }),
            kept: Kept::default(),
            stream: None,
            serial: 0,
            heard,
            seen: false,
            ours: false,
            retry: false,
            broke: false,
            first: None,
            start: None,
            again: None,
        }
    }

    async fn run(mut self, mut orders: UnboundedReceiver<Order>, mut events: UnboundedReceiver<(u64, Event)>) {
        let changed = Arc::new(Notify::new());
        let _watch = self.watch(&changed);
        (self.tell)(News::Kept { shown: self.files.shown(), share: self.files.share() });
        self.course.standing = self.standing();
        self.kept = self.files.kept();
        self.connect(false, false);
        // What the files say comes before what the tab shows.
        self.ready = self.stream.is_none() || self.course.standing.drafted || self.course.standing.retired;
        self.first = (!self.ready).then(|| Instant::now() + FIRST);
        loop {
            self.publish();
            let wake = [self.first, self.start, self.again].into_iter().flatten().min();
            tokio::select! {
                order = orders.recv() => match order {
                    Some(order) => self.carry_out(order).await,
                    None => break,
                },
                Some((serial, event)) = events.recv() => if serial == self.serial {
                    self.hear(event).await;
                },
                _ = changed.notified() => self.reread().await,
                _ = sleep_until(wake.unwrap_or_else(Instant::now)), if wake.is_some() => self.woken(),
            }
        }
        self.let_go().await;
    }

    fn watch(&self, changed: &Arc<Notify>) -> Option<Watch> {
        let mut paths = vec![self.files.path()];
        if let Some(asked) = &self.request.question {
            paths.extend(requests::watched(&self.registry, &asked.app, &asked.id).unwrap_or_default());
        }
        let changed = changed.clone();
        olo_kit::watch::watch(paths, move |_| changed.notify_one())
    }

    fn standing(&self) -> Standing {
        let Some(asked) = &self.request.question else {
            // New App has a draft and no question. The draft’s folder goes
            // away with it.
            return Standing { current: true, retired: self.request.handoff.folder.symlink_metadata().is_err(), ..Default::default() };
        };
        // Keep what an unreadable file said before.
        requests::standing(&self.registry, &asked.app, &asked.id, &asked.base).unwrap_or_else(|_| self.course.standing.clone())
    }

    fn publish(&mut self) {
        let now = (self.order, self.ready, self.course.state(SystemTime::now()));
        if self.said.as_ref() != Some(&now) {
            (self.tell)(News::State { order: now.0, ready: now.1, state: Arc::new(now.2.clone()) });
            self.said = Some(now);
        }
    }

    fn woken(&mut self) {
        let now = Instant::now();
        let due = |at: &mut Option<Instant>| at.take_if(|at| *at <= now).is_some();
        self.ready |= due(&mut self.first);
        // The state changes by itself after this.
        due(&mut self.start);
        if due(&mut self.again) {
            self.connect(false, false);
        }
    }

    /// Follow the tab that the file names.
    fn connect(&mut self, fresh: bool, takes: bool) {
        self.again = None;
        self.seen = false;
        self.course.asked = self.kept.asked();
        let Some(tab) = self.kept.tab.clone() else {
            self.course.tab = Tab::None;
            return;
        };
        self.course.open = self.kept.signing_in;
        // A page says that the terminal isn’t connected until it is.
        if !matches!(self.course.tab, Tab::Lost(_)) {
            self.course.tab = self.runs();
        }
        let past = SystemTime::now().duration_since(self.course.asked).unwrap_or_default();
        // (A little later, since the two clocks can run apart.)
        self.start = START.checked_sub(past).map(|left| Instant::now() + left + Duration::from_millis(100));
        self.serial += 1;
        let (serial, heard) = (self.serial, self.heard.clone());
        let (stop, stopped) = oneshot::channel();
        let take = Rc::new(Notify::new());
        let job = stream::Job { tab, words: self.words.clone(), folder: self.request.handoff.folder.clone(), holds: self.holds, takes, fresh, signs_in: self.kept.signing_in };
        let told = move |event| {
            let _ = heard.send((serial, event));
        };
        let task = spawn_local(stream::follow(job, self.tell.clone(), told, self.look.clone(), take.clone(), stopped));
        self.stream = Some(Stream { stop, take, task });
    }

    fn runs(&self) -> Tab {
        if self.kept.signing_in { Tab::SigningIn } else { Tab::Runs(Screen::Unknown) }
    }

    /// End our connection and leave the tab as it is.
    async fn let_go(&mut self) {
        self.again = None;
        self.serial += 1;
        if let Some(stream) = self.stream.take() {
            let _ = stream.stop.send(());
            let _ = timeout(Duration::from_secs(2), stream.task).await;
            (self.tell)(News::Closed);
        }
    }

    /// Another program wrote one of the files, or this one did.
    async fn reread(&mut self) {
        self.course.standing = self.standing();
        self.ready |= self.course.standing.drafted || self.course.standing.retired;
        let kept = self.files.kept();
        if kept == self.kept {
            return;
        }
        // Another window asked again, or it stopped the request.
        self.let_go().await;
        self.kept = kept;
        self.ours = false;
        self.broke = false;
        self.course = Course::new(mem::take(&mut self.course.standing));
        self.connect(false, false);
    }

    async fn hear(&mut self, event: Event) {
        match event {
            Event::Connected => {
                self.seen = true;
                if self.kept.signing_in || matches!(self.course.tab, Tab::Lost(_)) {
                    self.course.tab = self.runs();
                }
                self.ready |= self.kept.signing_in;
            }
            Event::Screen(screen) => {
                self.broke = false;
                self.course.worked |= screen == Screen::Working;
                self.course.tab = Tab::Runs(screen);
                self.ready = true;
            }
            Event::Arrived => self.course.worked = true,
            Event::Elsewhere(elsewhere) => self.course.elsewhere = elsewhere,
            Event::Closed(closed) => self.closed(closed).await,
        }
    }

    async fn closed(&mut self, closed: Closed) {
        // Its task has only to say goodbye to the server.
        self.stream = None;
        self.serial += 1;
        (self.tell)(News::Closed);
        self.ready = true;
        self.course.elsewhere = false;
        let (code, said) = match closed {
            Closed::Exited { code, said } => (Some(code), said),
            Closed::Gone => (None, String::new()),
            Closed::Lost(reason) => {
                if !mem::replace(&mut self.broke, true) {
                    self.again = Some(Instant::now() + AGAIN);
                }
                self.course.tab = Tab::Lost(Some(line(&reason)));
                return;
            }
        };
        if self.kept.signing_in {
            return self.signed_in(code).await;
        }
        let failed = self.ours && !self.course.worked && code.is_some_and(|code| code != 0);
        // Claude Code forgets a conversation that it never began to save.
        if code.is_some_and(|code| code != 0) && ["No conversation found", "is already in use"].iter().any(|words| said.contains(words)) {
            if self.holds {
                self.kept.conversation = None;
                let _ = self.files.keep(&self.kept);
            }
            if failed && mem::take(&mut self.retry) {
                return self.open(Start::Request { own_model: false }).await;
            }
        }
        self.course.tab = match code {
            Some(_) if failed && said.contains("Unable to connect to Anthropic services") => Tab::Ended(Reason::Offline, None),
            Some(code) if failed => Tab::Ended(Reason::Failed, Some(if said.is_empty() { tr!("It ended with status {}.", code) } else { said })),
            _ => Tab::Ended(Reason::Exited, None),
        };
    }

    /// The sign-in is over. One that ended while nobody looked leaves the
    /// request as it was before.
    async fn signed_in(&mut self, code: Option<i32>) {
        let (worked, seen) = (code == Some(0), mem::take(&mut self.seen));
        if self.holds && worked && seen {
            return self.open(Start::Request { own_model: false }).await;
        }
        self.course.tab = if worked || (code.is_none() && !seen) { Tab::None } else { Tab::Ended(Reason::SignedOut, None) };
        if self.holds {
            let ended = mem::take(&mut self.kept);
            self.kept = ended.clone().closed();
            let _ = self.files.keep(&self.kept);
            let _ = local::close(ended.tab.as_slice()).await;
        }
    }

    async fn carry_out(&mut self, order: Order) {
        match order {
            Order::Ask(number, _busy) => {
                self.order = number;
                self.retry = true;
                let own_model = matches!(self.course.tab, Tab::Runs(Screen::Stopped { reason: Reason::Model, .. }));
                self.open(Start::Request { own_model }).await;
            }
            Order::SignIn(number, _busy) => {
                self.order = number;
                self.retry = true;
                self.open(Start::SignIn).await;
            }
            Order::Stop(number, _busy) => {
                self.order = number;
                self.stop().await;
            }
            Order::Show => self.show(),
            Order::TakeBack => match &self.stream {
                Some(stream) => stream.take.notify_one(),
                None => self.connect(false, true),
            },
        }
    }

    /// Open a tab for Claude Code in place of the one this request has.
    async fn open(&mut self, start: Start) {
        self.let_go().await;
        self.ready = true;
        self.start = None;
        self.broke = false;
        self.course = Course { asked: SystemTime::now(), tab: if start == Start::SignIn { Tab::SigningIn } else { Tab::Opening }, ..Course::new(self.standing()) };
        self.publish();
        let Some(program) = local::program() else {
            self.course.tab = Tab::Ended(Reason::NotInstalled, None);
            return;
        };
        if let Err(error) = self.open_with(&program, start).await {
            self.course.tab = Tab::Ended(Reason::Failed, Some(line(&error.to_string())));
        }
    }

    async fn open_with(&mut self, program: &Path, start: Start) -> Result<()> {
        // Another window can have asked since.
        let Kept { tab, mut conversation, .. } = self.files.kept();
        let mut old: Vec<memory::Tab> = tab.into_iter().collect();
        let mut command = vec![program.to_string_lossy().into_owned()];
        let mut replaced = Vec::new();
        if let Start::Request { own_model } = start {
            if let Some(asked) = &self.request.question {
                requests::asking(&self.registry, &asked.app, &asked.id)?;
                self.course.standing = self.standing();
            }
            conversation = conversation.filter(|_| !own_model);
            let goes_on = conversation.is_some();
            replaced = self.replaced();
            for files in &replaced {
                let kept = files.kept();
                old.extend(kept.tab);
                conversation = conversation.or(kept.conversation).filter(|_| !own_model);
            }
            self.words = if goes_on { self.request.again.clone() } else { self.request.handoff.prompt.clone() };
            let (arguments, id) = arguments(conversation.take(), own_model, &self.request.allow, &self.words)?;
            command.extend(arguments);
            conversation = Some(id);
        } else {
            command.extend(["auth", "login"].map(str::to_owned));
        }
        if self.newest.load(Ordering::Acquire) != self.order {
            // The person pressed something else meanwhile. That comes next.
            return Ok(());
        }
        let look = self.look.borrow().clone();
        let tab = local::create(&self.request.handoff.title, &command, &look, &self.request.launch, &old).await?;
        let kept = Kept::new(tab, conversation, start == Start::SignIn);
        if let Err(error) = self.files.keep(&kept) {
            // Without its file nobody could find this tab again.
            let _ = local::close(kept.tab.as_slice()).await;
            return Err(error);
        }
        // The conversation belongs to this request now.
        for files in &replaced {
            files.forget();
        }
        self.kept = kept;
        self.ours = true;
        self.connect(true, false);
        Ok(())
    }

    /// The requests that this one came after, newest first. Their
    /// conversation goes on, and nobody needs their tabs.
    fn replaced(&self) -> Vec<Files> {
        let Some(asked) = &self.request.question else { return Vec::new() };
        let earlier = requests::earlier(&self.registry, &asked.app, &asked.id).unwrap_or_default();
        earlier.iter().map(|one| Files::new(&self.request.profile, &super::request_id(&asked.app, &one.id))).collect()
    }

    async fn stop(&mut self) {
        self.let_go().await;
        self.start = None;
        self.ready = true;
        self.course = Course::new(self.standing());
        self.publish();
        let mut all = self.replaced();
        all.push(self.files.clone());
        let tabs: Vec<_> = all.iter().filter_map(|files| files.kept().tab).collect();
        if let Err(error) = local::close(&tabs).await {
            return (self.tell)(News::Failed(line(&error.to_string())));
        }
        // The person can ask for an open request again, in the same words.
        let over = self.course.standing.retired;
        for files in &all {
            let kept = files.kept().closed();
            if over || kept.conversation.is_none() || files.keep(&kept).is_err() {
                files.forget();
            }
        }
        self.kept = self.files.kept();
    }

    /// Ask Rex to show the tab. It can have to start first.
    fn show(&self) {
        let Some(tab) = self.kept.tab.clone() else { return };
        let tell = self.tell.clone();
        spawn_local(async move {
            if let Err(error) = local::show(&tab).await {
                tell(News::Failed(line(&error.to_string())));
            }
        });
    }
}

/// An error as one line in the person’s language.
fn line(reason: &str) -> String {
    words::of_said(reason).replace(['\r', '\n'], " ")
}

/// How to start Claude Code with `words`, and the ID of its conversation.
/// None of this changes the person’s settings.
fn arguments(conversation: Option<String>, own_model: bool, allow: &[String], words: &str) -> Result<(Vec<String>, String)> {
    let mut all = Vec::new();
    // A conversation keeps its model, also one the person chose with /model.
    // It doesn’t keep the effort.
    if conversation.is_none() && !own_model {
        all.extend(["--model", MODEL].map(str::to_owned));
    }
    all.extend(["--effort", EFFORT].map(str::to_owned));
    if !allow.is_empty() {
        all.extend(["--settings".to_owned(), json!({"permissions": {"allow": allow}}).to_string()]);
    }
    let (option, id) = match conversation {
        Some(id) => ("--resume", id),
        None => ("--session-id", new_id()?),
    };
    all.extend([option, &id, "--", words].map(str::to_owned));
    Ok((all, id))
}

/// Claude Code takes only a UUID for a conversation.
fn new_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow!("{error}"))?;
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex = |part: &[u8]| part.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    Ok([&bytes[..4], &bytes[4..6], &bytes[6..8], &bytes[8..10], &bytes[10..]].map(hex).join("-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_starts_on_our_model_and_a_conversation_keeps_its_own() {
        let allow = ["Bash(/bin/otalk --profile /p client hours window-1)".to_owned()];
        let words = "-- Say “hi”; don't run `rm`\nin $HOME";
        let (first, id) = arguments(None, false, &allow, words).unwrap();
        let settings = r#"{"permissions":{"allow":["Bash(/bin/otalk --profile /p client hours window-1)"]}}"#;
        assert_eq!(first, ["--model", "claude-opus-5-6", "--effort", "high", "--settings", settings, "--session-id", &id, "--", words]);
        let parts: Vec<_> = id.split('-').map(str::len).collect();
        assert_eq!((parts, &id[14..15]), (vec![8, 4, 4, 4, 12], "4"));
        // The effort isn’t part of a conversation, so it goes along again.
        let (again, same) = arguments(Some(id.clone()), false, &[], "Go on.").unwrap();
        assert_eq!((again, &same), (["--effort", "high", "--resume", &id, "--", "Go on."].map(str::to_owned).to_vec(), &id));
        // The account can’t use our model.
        let (own, _) = arguments(None, true, &[], words).unwrap();
        assert!(!own.iter().any(|word| word == "--model"));
    }
}
