//! A direct connection to one local Rex terminal. Each view has its own
//! client, one ordered input queue and one claim on the terminal's size.

mod attach;
mod prompt;
mod worker;

use super::local::{self, Choice, Target};
use anyhow::{Result, bail, ensure};
use attach::Terminal;
use olo_rex_client::KeyEvent;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use tokio::sync::{Notify, mpsc, oneshot, watch};

pub enum Event {
    Connected(Target),
    Display(Terminal),
    Changed,
    Status { message: String, ready: bool },
    Placed,
    InputError(String),
    Error(String),
    Closed(String),
}

type Emit = Arc<dyn Fn(Event) -> bool + Send + Sync>;
type Size = (u16, u16, u32, u32);
const INPUT_LIMIT: usize = 64 * 1024;
const OFFLINE: &str = "The terminal disconnected. Choose Switch… and then Resume.";

enum Input {
    Text { data: String, plain_return: bool },
    Key(KeyEvent),
    Paste(String),
    Place { text: String, revision: u64 },
}

impl Input {
    fn plain_return(&self) -> bool {
        match self {
            Self::Text { plain_return, .. } => *plain_return,
            Self::Key(key) => key.key == "enter" && key.mods.is_empty() && key.action == "press" && !key.composing,
            _ => false,
        }
    }
}

#[derive(Default)]
struct State {
    closed: AtomicBool,
    attached: AtomicBool,
    paint: AtomicBool,
    pasting: AtomicBool,
    revision: AtomicU64,
    ready: AtomicU64,
    changed: Notify,
}

impl State {
    // Insert Prompt can use one revision once. Zero means that a
    // change to the screen or pending input requires another check.
    fn invalidate(&self) {
        self.ready.store(0, Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.changed.notify_one();
    }

    fn unchanged(&self, revision: u64) -> bool {
        revision != 0 && !self.closed.load(Ordering::Acquire) && self.revision.load(Ordering::Acquire) == revision
    }

    fn take_ready(&self) -> Result<u64> {
        let revision = self.ready.swap(0, Ordering::AcqRel);
        ensure!(self.unchanged(revision), prompt::CHANGED);
        Ok(revision)
    }
}

pub struct Stream {
    state: Arc<State>,
    input: mpsc::Sender<Input>,
    size: watch::Sender<Option<Size>>,
    cancel: Option<oneshot::Sender<()>>,
}

struct Worker {
    state: Arc<State>,
    input: mpsc::Receiver<Input>,
    size: watch::Receiver<Option<Size>>,
    emit: Emit,
}

impl Stream {
    pub fn start(choice: Choice, emit: impl Fn(Event) -> bool + Send + Sync + 'static) -> Self {
        let state = Arc::new(State::default());
        let emit: Emit = Arc::new(emit);
        let (input, rx) = mpsc::channel(128);
        let (size, sizes) = watch::channel(None);
        let (cancel, stop) = oneshot::channel();
        let worker = Worker { state: state.clone(), input: rx, size: sizes, emit: emit.clone() };
        if std::thread::Builder::new().name("otalk terminal".into()).spawn(move || worker.run(choice, stop)).is_err() {
            state.closed.store(true, Ordering::Release);
            emit(Event::Closed("Couldn’t start the terminal worker.".into()));
        }
        Self { state, input, size, cancel: Some(cancel) }
    }

    pub fn painted(&self) {
        self.state.paint.store(false, Ordering::Release);
    }

    /// The person scrolled away from or back to the live prompt.
    pub fn viewport_changed(&self) {
        self.state.invalidate();
    }

    fn reserve(&self) -> Result<mpsc::Permit<'_, Input>> {
        ensure!(!self.state.closed.load(Ordering::Acquire), OFFLINE);
        ensure!(self.state.attached.load(Ordering::Acquire), "Wait for the terminal to open.");
        self.input.try_reserve().map_err(|_| anyhow::anyhow!("The terminal is catching up. Check the tab before typing again."))
    }

    fn send(&self, event: Input) -> Result<()> {
        let slot = self.reserve()?;
        self.state.invalidate();
        slot.send(event);
        Ok(())
    }

    pub fn input(&self, bytes: Vec<u8>) -> Result<()> {
        ensure!(bytes.len() <= INPUT_LIMIT, "The terminal accepts up to 64 KiB at once.");
        self.send(Input::Text { data: String::from_utf8(bytes)?, plain_return: false })
    }

    /// Only the pane's physical, unmodified Return key takes this path.
    /// The legacy terminal encoding also puts a CR on modified keys.
    pub fn enter(&self) -> Result<()> {
        self.send(Input::Text { data: "\r".into(), plain_return: true })
    }

    pub fn key(&self, key: KeyEvent) -> Result<()> {
        ensure!(key.text.len() <= INPUT_LIMIT, "The terminal accepts up to 64 KiB at once.");
        self.send(Input::Key(key))
    }

    pub fn paste(&self, text: String) -> Result<()> {
        ensure!(text.len() <= INPUT_LIMIT, "Paste up to 64 KiB at once.");
        prompt::validate(&text)?;
        self.send(Input::Paste(text))
    }

    pub fn place(&self, text: String) -> Result<()> {
        ensure!(!text.trim().is_empty() && text.len() <= prompt::MAX_PROMPT, "Enter a request of up to 24 KiB.");
        prompt::validate(&text)?;
        let slot = self.reserve()?;
        slot.send(Input::Place { text, revision: self.state.take_ready()? });
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16, cell_width: u32, cell_height: u32) -> Result<()> {
        if self.state.closed.load(Ordering::Acquire) {
            bail!(OFFLINE);
        }
        let requested = Some((cols.max(2), rows.max(1), cell_width, cell_height));
        self.size.send_if_modified(|size| {
            if *size == requested {
                return false;
            }
            self.state.invalidate();
            *size = requested;
            true
        });
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.state.closed.store(true, Ordering::Release);
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_click_can_use_a_live_prompt() {
        let state = State::default();
        state.invalidate();
        state.ready.store(1, Ordering::Release);
        let revision = state.take_ready().unwrap();
        assert!(state.take_ready().is_err());
        assert!(state.unchanged(revision));
        state.invalidate();
        assert!(!state.unchanged(revision));
        state.ready.store(revision, Ordering::Release);
        assert!(state.take_ready().is_err());
        state.closed.store(true, Ordering::Release);
        assert!(!state.unchanged(2));
    }

    #[test]
    fn a_rejected_paste_discards_the_return_waiting_behind_it() {
        let (input, rx) = mpsc::channel(3);
        let (_, size) = watch::channel(None);
        let mut worker = Worker { state: Arc::default(), input: rx, size, emit: Arc::new(|event| matches!(event, Event::Error(_))) };
        assert!(input.try_send(Input::Text { data: "\r".into(), plain_return: true }).is_ok());
        worker.refuse_paste("Unavailable".into()).unwrap();
        assert!(worker.input.is_empty());
    }
}
