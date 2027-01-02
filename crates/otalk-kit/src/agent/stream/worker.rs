//! One connection to a tab, from the first look to the last word of its
//! program. Output and events keep coming while the server answers a key
//! or a new size.

use std::{mem, path::PathBuf, rc::Rc, sync::atomic::Ordering, time::Duration};

use anyhow::{Context, Result, bail};
use olo_kit::tr;
use olo_rex_client::{ControlClient, ControlEvent, ControlEventEnvelope, DATA_TERMINAL_SUBPROTOCOL, TerminalDataStream};
use tokio::{
    sync::{Notify, mpsc, oneshot, watch},
    time::{Instant, sleep, sleep_until, timeout},
};

use super::{
    super::{
        engine::{News, Tell},
        local::Server,
        memory::Tab,
        screen::{self, Screen},
    },
    Input, Link, Look, Shared, Terminal,
    attach::{self, Data, Display},
    disconnected,
};

/// Claude Code draws a page in parts. Read it once nothing came for this long.
const QUIET: Duration = Duration::from_millis(100);
/// At work it can draw without a pause until it is done.
const GLANCE: Duration = Duration::from_millis(500);
/// A question counts once it stood for a moment, and a stop a little later.
/// Work counts at once.
const ASKED: Duration = Duration::from_millis(300);
const STOPPED: Duration = Duration::from_secs(1);
/// A key that comes together with a new question can be lost.
const KEY: Duration = Duration::from_secs(1);
const ANSWER: Duration = Duration::from_secs(2);
const PART: Duration = Duration::from_millis(250);

pub(in crate::agent) struct Job {
    pub tab: Tab,
    /// The request as it went to Claude Code.
    pub words: String,
    /// The folder that OTalk made for it.
    pub folder: PathBuf,
    /// A window. It has the tab while no other client does.
    pub holds: bool,
    /// The person asked for the tab here. Take it from the client that has it.
    pub takes: bool,
    /// The program has only now been started.
    pub fresh: bool,
    /// The tab runs `claude auth login`. Only its end counts.
    pub signs_in: bool,
}

#[derive(Debug)]
pub(in crate::agent) enum Event {
    Connected,
    Screen(Screen),
    /// The request stands on the screen.
    Arrived,
    /// Whether another client has the tab.
    Elsewhere(bool),
    Closed(Closed),
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::agent) enum Closed {
    /// The program ended, with the last thing it said.
    Exited { code: i32, said: String },
    /// Somebody closed the tab, or the Rex server no longer has it.
    Gone,
    /// The connection is gone. The program may go on.
    Lost(String),
}

/// Follow the tab until `stop` or its end.
pub(in crate::agent) async fn follow(job: Job, tell: Tell, told: impl Fn(Event), look: watch::Receiver<Look>, take: Rc<Notify>, mut stop: oneshot::Receiver<()>) {
    let opened = tokio::select! {
        biased;
        _ = &mut stop => return,
        opened = Server::open(false) => opened,
    };
    let mut server = match opened {
        Ok(Some(server)) => server,
        Ok(None) => return told(Event::Closed(Closed::Gone)),
        Err(error) => return told(Event::Closed(Closed::Lost(error.to_string()))),
    };
    let mut data = None;
    let closed = tokio::select! {
        biased;
        _ = &mut stop => None,
        closed = watch_tab(&job, &mut server, &mut data, &tell, &told, look, &take) => Some(closed.unwrap_or_else(|error| Closed::Lost(error.to_string()))),
    };
    if let Some(closed) = closed {
        told(Event::Closed(closed));
    }
    // Let go of our own connection. The server keeps the tab, its program
    // and its scrollback.
    if let Some(data) = data {
        let _ = timeout(PART, data.close_clean()).await;
    }
    let _ = timeout(PART, server.control.session_detach(&job.tab.session_id)).await;
    server.control.close();
    let _ = timeout(PART, server.control.disconnected()).await;
}

async fn answer<T, E: std::error::Error + Send + Sync + 'static>(call: impl Future<Output = Result<T, E>>) -> Result<T> {
    timeout(ANSWER, call).await.context(disconnected())?.context(disconnected())
}

async fn watch_tab(job: &Job, server: &mut Server, data: &mut Option<Data>, tell: &Tell, told: &impl Fn(Event), look: watch::Receiver<Look>, take: &Notify) -> Result<Closed> {
    let (session, block) = (job.tab.session_id.as_str(), job.tab.block_id.as_str());
    let opening = async {
        let Some(attached) = server.attach(&job.tab).await? else { return Ok(None) };
        let socket = server.stream().await?;
        let ticket = server.control.data_connect(session, block, "terminal", DATA_TERMINAL_SUBPROTOCOL).await.context(disconnected())?;
        let mut stream = TerminalDataStream::connect_hello(socket, "localhost", &ticket.payload.ticket).await.context(disconnected())?;
        let display = Display::first(&mut stream).await?;
        anyhow::Ok(Some((attached, stream, display)))
    };
    let opened = timeout(Duration::from_secs(12), opening).await.context(tr!("The terminal didn’t open in time."))??;
    let Some((attached, stream, mut display)) = opened else { return Ok(Closed::Gone) };
    let data = data.insert(stream);
    let terminal = display.terminal.clone();
    let process = answer(server.control.terminal_process(session, block)).await?.payload;
    let over = process.child.is_none() && process.foreground.is_none();
    if let Some(code) = display.exit.or(process.last_exit.filter(|_| over).map(|exit| exit.exit_code)) {
        return Ok(Closed::Exited { code, said: screen::last_words(&read(&terminal)) });
    }

    told(Event::Connected);
    let (link, shared, keys) = Link::new();
    tell(News::Display(link, terminal.clone()));
    let (owner, owned) = watch::channel(attached.owner);
    let Server { control, events, .. } = server;
    let control: &ControlClient = control;
    let hand = Hand {
        job,
        control,
        client: attached.client,
        tell,
        told,
        shared: &shared,
        terminal: terminal.clone(),
        look,
        owner: owned,
        ours: false,
        given: Look::default(),
        arrived: false,
        reader: Reader::new(job.fresh),
        trust: Trust::default(),
    };
    tokio::select! {
        biased;
        _ = control.disconnected() => bail!(disconnected()),
        closed = monitor(&job.tab, control, attached.seq, events, &owner) => closed,
        code = output(data, &mut display, &shared, tell) => Ok(Closed::Exited { code: code?, said: screen::last_words(&read(&terminal)) }),
        result = hand.work(keys, take) => result,
    }
}

async fn output(data: &mut Data, display: &mut Display, shared: &Shared, tell: &Tell) -> Result<i32> {
    loop {
        let bytes = match attach::next(data).await {
            Ok(bytes) => bytes,
            Err(error) => {
                // The server ends this stream too when somebody closes the
                // tab, and says so on the other one.
                sleep(Duration::from_millis(500)).await;
                return Err(error);
            }
        };
        display.write(&bytes)?;
        shared.changed.notify_one();
        if !shared.paint.swap(true, Ordering::AcqRel) {
            tell(News::Changed);
        }
        if let Some(code) = display.exit {
            return Ok(code);
        }
    }
}

async fn monitor(tab: &Tab, control: &ControlClient, known: u64, events: &mut mpsc::UnboundedReceiver<ControlEventEnvelope>, owner: &watch::Sender<Option<String>>) -> Result<Closed> {
    let (session, block) = (&tab.session_id, &tab.block_id);
    while let Some(envelope) = events.recv().await {
        if envelope.seq != 0 && envelope.seq <= known {
            continue;
        }
        match envelope.event {
            ControlEvent::SessionDestroyed { session_id } if session_id == *session => return Ok(Closed::Gone),
            ControlEvent::BlockClosed { session_id, block_id, .. } if session_id == *session && block_id == *block => return Ok(Closed::Gone),
            // The person can have moved the pane to another tab before.
            ControlEvent::WindowClosed { session_id, .. } if session_id == *session => {
                if answer(control.session_view(session)).await?.payload.find_block(block).is_none() {
                    return Ok(Closed::Gone);
                }
            }
            ControlEvent::BlockOwnerChanged { session_id, block_id, owner: now } if session_id == *session && block_id == *block => {
                owner.send_replace(now.filter(|client| !client.is_empty()));
            }
            ControlEvent::EventDropped { session_id, block_id, .. } if session_id.as_ref().is_none_or(|id| id == session) && block_id.as_ref().is_none_or(|id| id == block) => break,
            _ => {}
        }
    }
    bail!(disconnected())
}

/// The whole screen. Claude Code’s diff panel is known by its first row, so
/// the last rows alone could pass for more of what Claude Code says.
fn read(terminal: &Terminal) -> String {
    terminal.lock().unwrap_or_else(|e| e.into_inner()).active_bottom_text(u16::MAX, |_| true)
}

/// A program can hold its screen back until it is complete.
fn drawing(terminal: &Terminal) -> bool {
    terminal.lock().unwrap_or_else(|e| e.into_inner()).dec_mode(2026)
}

/// What types into the tab, gives it its size and reads its screen.
struct Hand<'a, T: Fn(Event)> {
    job: &'a Job,
    control: &'a ControlClient,
    client: String,
    tell: &'a Tell,
    told: &'a T,
    shared: &'a Shared,
    terminal: Terminal,
    look: watch::Receiver<Look>,
    owner: watch::Receiver<Option<String>>,
    ours: bool,
    /// What the tab has of the window’s look.
    given: Look,
    arrived: bool,
    reader: Reader,
    trust: Trust,
}

impl<T: Fn(Event)> Hand<'_, T> {
    async fn work(mut self, mut keys: mpsc::Receiver<Input>, take: &Notify) -> Result<Closed> {
        self.hold(self.job.takes).await?;
        loop {
            let wake = self.reader.wake().into_iter().chain(self.trust.at).min();
            tokio::select! {
                Some(input) = keys.recv() => self.send(input).await?,
                Ok(()) = self.look.changed() => self.fit().await?,
                Ok(()) = self.owner.changed() => self.hold(false).await?,
                _ = take.notified() => self.hold(true).await?,
                _ = self.shared.changed.notified() => self.reader.changed(Instant::now()),
                _ = sleep_until(wake.unwrap_or_else(Instant::now)), if wake.is_some() && !self.job.signs_in => self.look_at().await?,
            }
        }
    }

    /// A window has the tab while nobody else does. It takes the tab from
    /// another client only if the person asks for that here.
    async fn hold(&mut self, takes: bool) -> Result<()> {
        let owner = self.owner.borrow_and_update().clone();
        let mut ours = owner.as_deref() == Some(self.client.as_str());
        if self.job.holds && !ours && (takes || owner.is_none()) {
            answer(self.control.session_own_block(&self.job.tab.session_id, &self.job.tab.block_id)).await?;
            ours = true;
        }
        if mem::replace(&mut self.ours, ours) != ours {
            self.given = Look::default();
            (self.tell)(News::Held(ours));
        }
        (self.told)(Event::Elsewhere(!ours && owner.is_some()));
        self.fit().await
    }

    async fn fit(&mut self) -> Result<()> {
        let look = self.look.borrow_and_update().clone();
        if !self.ours {
            return Ok(());
        }
        let (session, block) = (self.job.tab.session_id.as_str(), self.job.tab.block_id.as_str());
        if let Some((columns, rows, width, height)) = look.size.filter(|_| look.size != self.given.size) {
            answer(self.control.terminal_resize(session, block, columns, rows, u16::try_from(width).ok(), u16::try_from(height).ok())).await?;
        }
        if let Some(c) = look.colors.as_ref().filter(|_| look.colors != self.given.colors) {
            answer(self.control.terminal_set_theme(session, block, &c.foreground, &c.background, c.cursor.as_deref(), &c.palette, c.scheme)).await?;
        }
        self.given = look;
        Ok(())
    }

    async fn send(&mut self, input: Input) -> Result<()> {
        if !self.ours {
            return Ok(());
        }
        match input {
            Input::Text(text) => self.write(&text).await,
            Input::Key(key) => answer(self.control.client_key(&self.job.tab.session_id, Some(&self.job.tab.block_id), &key, None)).await.map(drop),
        }
    }

    async fn write(&self, text: &str) -> Result<()> {
        answer(self.control.terminal_write(&self.job.tab.session_id, &self.job.tab.block_id, text)).await.map(drop)
    }

    async fn look_at(&mut self) -> Result<()> {
        let now = Instant::now();
        if self.reader.due(now) || self.trust.at.is_some_and(|at| at <= now) {
            if drawing(&self.terminal) {
                self.reader.changed(now);
            } else {
                self.consider(&read(&self.terminal), now).await?;
            }
        }
        if let Some(screen) = self.reader.settled(now) {
            (self.told)(Event::Screen(screen));
        }
        Ok(())
    }

    async fn consider(&mut self, text: &str, now: Instant) -> Result<()> {
        if !self.arrived && screen::shows(text, &self.job.words) {
            self.arrived = true;
            (self.told)(Event::Arrived);
        }
        // One client answers: the one that has the tab, or a follower if
        // nobody has it.
        let free = if self.job.holds { self.ours } else { self.owner.borrow().is_none() };
        match screen::trusts(text, &self.job.folder).filter(|_| free && self.job.otalks()) {
            Some(below) if !self.trust.left => {
                if let Some(key) = self.trust.key(below, now) {
                    self.write(key).await?;
                }
                if !self.trust.left {
                    return Ok(());
                }
            }
            _ => self.trust.at = None,
        }
        self.reader.see(Screen::read(text), now);
        Ok(())
    }
}

impl Job {
    /// Claude Code asks about a folder because files in it can change what
    /// it does. OTalk puts no such file there.
    fn otalks(&self) -> bool {
        [".claude/settings.json", ".claude/settings.local.json", ".mcp.json"].iter().all(|name| self.folder.join(name).symlink_metadata().is_err())
    }
}

/// OTalk made the folder that Claude Code asks about, so it answers for the
/// person. If that doesn’t work, the person has the question.
#[derive(Default)]
struct Trust {
    at: Option<Instant>,
    moves: u8,
    answered: bool,
    left: bool,
}

impl Trust {
    /// The key to press now. “Yes, I trust this folder” is `below` the marked
    /// answer by so many.
    fn key(&mut self, below: isize, now: Instant) -> Option<&'static str> {
        let Some(at) = self.at else {
            self.at = Some(now + KEY);
            return None;
        };
        if now < at {
            return None;
        }
        self.at = Some(now + KEY);
        match below {
            0 if !self.answered => {
                self.answered = true;
                self.at = Some(now + 2 * KEY);
                Some("\r")
            }
            1.. if self.moves < 3 => {
                self.moves += 1;
                Some("\x1b[B")
            }
            ..=-1 if self.moves < 3 => {
                self.moves += 1;
                Some("\x1b[A")
            }
            _ => {
                self.left = true;
                self.at = None;
                None
            }
        }
    }
}

/// When to read the screen again, and which reading counts.
struct Reader {
    dirty: bool,
    quiet: Instant,
    glance: Instant,
    /// A program that ran before has its whole page on the screen.
    settled: bool,
    told: Option<Screen>,
    next: Option<(Screen, Instant)>,
}

impl Reader {
    fn new(fresh: bool) -> Self {
        let now = Instant::now();
        Self { dirty: true, quiet: now, glance: now, settled: !fresh, told: None, next: None }
    }

    fn wake(&self) -> Option<Instant> {
        let read = self.dirty.then(|| self.quiet.min(self.glance));
        read.into_iter().chain(self.next.as_ref().map(|(_, at)| *at)).min()
    }

    fn changed(&mut self, now: Instant) {
        self.quiet = now + QUIET;
        if !mem::replace(&mut self.dirty, true) {
            self.glance = self.quiet + GLANCE;
        }
    }

    /// Whether to read now. A screen that still changes is read again later.
    fn due(&mut self, now: Instant) -> bool {
        let due = self.dirty && now >= self.quiet.min(self.glance);
        if due {
            self.dirty = now < self.quiet;
            self.glance = now + GLANCE;
        }
        due
    }

    fn see(&mut self, screen: Screen, now: Instant) {
        if self.told.as_ref() == Some(&screen) {
            self.next = None;
        } else if self.next.as_ref().is_none_or(|(next, _)| *next != screen) {
            let stands = match screen {
                _ if mem::take(&mut self.settled) => Duration::ZERO,
                Screen::Working => Duration::ZERO,
                Screen::Asking { .. } => ASKED,
                _ => STOPPED,
            };
            self.next = Some((screen, now + stands));
        }
    }

    fn settled(&mut self, now: Instant) -> Option<Screen> {
        let (screen, _) = self.next.take_if(|(_, at)| *at <= now)?;
        self.told = Some(screen.clone());
        Some(screen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_in_parts_is_no_stop() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut reader = Reader::new(true);
        // Work counts at once. Between two turns the prompt shows for a moment.
        reader.see(Screen::Working, at(0));
        assert_eq!(reader.settled(at(0)), Some(Screen::Working));
        reader.see(Screen::Ready, at(100));
        assert_eq!(reader.settled(at(400)), None);
        reader.see(Screen::Working, at(500));
        assert_eq!((reader.settled(at(5000)), reader.wake().is_some()), (None, true));
        assert!(reader.due(at(5000)));
        assert_eq!(reader.wake(), None, "a screen at rest wakes nobody");
        // The same reading counts once it stood, even if the clock in it ran on.
        reader.see(Screen::Ready, at(6000));
        reader.changed(at(6500));
        reader.see(Screen::Ready, at(6600));
        assert_eq!(reader.settled(at(7000)), Some(Screen::Ready));
        // A tab from before has its page already.
        let mut reader = Reader::new(false);
        reader.see(Screen::Ready, at(0));
        assert_eq!(reader.settled(at(0)), Some(Screen::Ready));
        reader.see(Screen::Unknown, at(10));
        assert_eq!(reader.settled(at(900)), None);
    }

    #[test]
    fn a_screen_that_never_rests_is_read_twice_a_second() {
        let start = Instant::now();
        let mut reader = Reader::new(true);
        assert!(reader.due(start + Duration::from_millis(1)));
        let reads = (1..=200u64).filter(|step| {
            let now = start + Duration::from_millis(10 * *step);
            reader.changed(now);
            reader.due(now)
        });
        assert!((2..=5).contains(&reads.count()));
    }

    #[test]
    fn a_folder_is_trusted_once_and_only_on_the_right_answer() {
        let start = Instant::now();
        let at = |seconds: u64| start + KEY * u32::try_from(seconds).unwrap();
        let mut trust = Trust::default();
        assert_eq!(trust.key(1, at(0)), None, "a key that comes with the question can be lost");
        assert_eq!(trust.key(1, at(1)), Some("\x1b[B"));
        assert_eq!(trust.key(0, at(1)), None);
        assert_eq!(trust.key(0, at(2)), Some("\r"));
        assert_eq!(trust.key(0, at(3)), None);
        // It still asks. The person answers now.
        assert_eq!((trust.key(0, at(4)), trust.left), (None, true));
        let mut trust = Trust::default();
        let keys: Vec<_> = (0..9).filter_map(|second| trust.key(-1, at(second))).collect();
        assert_eq!((keys.len(), trust.left), (3, true));
    }
}
