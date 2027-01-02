//! One child per runtime. Only this parent sends commands, so two actions
//! cannot share a transaction or receive one another's replies.

use std::{
    collections::{HashMap, HashSet},
    io::{self, Read, Write},
    ops::Range,
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Child, Command as Spawn, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use otalk_lang::{Interface, Program, Span};
use otalk_runtime::{Host, Node, RowViewports, Stop, Tone, View, WindowContext};
use serde_json::Value as J;

use crate::{
    WindowBinding,
    broker::Broker,
    error,
    wire::{self, Answer, Command, Initialize, Message, Operation, Options, Output, Preparation, Start, WindowSource},
};

const TIMEOUT: Duration = Duration::from_secs(12);

/// What a person reads when a worker cannot start. The outermost words of
/// `cause` name the step and its I/O error holds the system's reason.
/// `ended` says how the worker exited if it closed the connection first.
fn startup_error(cause: &anyhow::Error, ended: Option<ExitStatus>, cancelled: &AtomicBool) -> Stop {
    if cancelled.load(Ordering::Acquire) {
        return error("The action was canceled.");
    }
    let Some(reason) = cause.downcast_ref::<io::Error>() else {
        return error(format!("The app worker did not confirm protocol {}. Reopen the app with a compatible host.", wire::VERSION));
    };
    let said = match ended {
        Some(status) => format!("The app worker stopped before it was ready ({status})."),
        None => format!("The app worker could not start. {cause} failed: {reason}."),
    };
    let short = ended.is_some() || matches!(reason.kind(), io::ErrorKind::OutOfMemory | io::ErrorKind::WouldBlock);
    error(if short { said + " Check available memory and process limits." } else { said })
}

/// Keep the bytes already read when a cancellation check interrupts a packet.
/// The parent waits here only while a worker has a request in flight.
struct Pending<'a> {
    socket: &'a UnixStream,
    end: Instant,
    cancel: &'a AtomicBool,
    binding_failed: Option<&'a AtomicBool>,
}

impl Pending<'_> {
    fn attempt(&mut self, mut action: impl FnMut(&mut &UnixStream) -> io::Result<usize>) -> io::Result<usize> {
        loop {
            if self.cancel.load(Ordering::Relaxed) || self.binding_failed.is_some_and(|failed| failed.load(Ordering::Acquire)) {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            if Instant::now() >= self.end {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match action(&mut self.socket) {
                Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => continue,
                result => return result,
            }
        }
    }
}

// Startup runs off the looper. Reap a child that never reached the
// broker before returning an error to its caller.
struct Starting(Option<Child>);

impl Starting {
    /// Say why this worker cannot start. One that closed its connection has
    /// already exited, so its own status is there to collect.
    fn failed(&mut self, cause: &anyhow::Error, cancelled: &AtomicBool) -> Stop {
        let closed = cause.downcast_ref::<io::Error>().is_some_and(|e| matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe));
        let ended = self.0.as_mut().filter(|_| closed).and_then(|child| {
            let _ = child.kill();
            child.wait().ok()
        });
        startup_error(cause, ended, cancelled)
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct Compiler {
    socket: UnixStream,
    child: Starting,
    peer: wire::Capabilities,
}

/// A fresh restricted child waiting for its first packet. No program,
/// settings, binding or window state has crossed the socket.
///
/// Start, consume and drop this handle on a worker thread. Dropping an
/// unused handle kills and reaps the child before returning.
pub struct PendingWindow(Compiler);

impl PendingWindow {
    pub fn start(cancel: &AtomicBool) -> Result<Self, Stop> {
        Self::start_until(cancel, None, Instant::now() + TIMEOUT)
    }

    fn start_until(cancel: &AtomicBool, failed: Option<&AtomicBool>, end: Instant) -> Result<Self, Stop> {
        if cancel.load(Ordering::Acquire) {
            return Err(error("The action was canceled."));
        }
        let compiler = Compiler::start(cancel, failed, end, true, false)?;
        if cancel.load(Ordering::Acquire) {
            return Err(error("The action was canceled."));
        }
        Ok(Self(compiler))
    }

    fn compile(mut self, source: &WindowSource, cancel: &AtomicBool, failed: &AtomicBool, end: Instant) -> Result<Compiler, Stop> {
        if self.0.peer.prepare_window {
            let mut pending = Pending { socket: &self.0.socket, cancel, binding_failed: Some(failed), end };
            let packet = wire::encode(source).map_err(crate::encoding_error)?;
            packet.send(&mut pending).context("Sending it the app").map_err(|e| self.0.child.failed(&e, cancel))?;
            let Preparation::Compiled =
                wire::receive(&mut pending).map_err(|_| if cancel.load(Ordering::Acquire) { error("The action was canceled.") } else { error("The worker could not compile this window.") })?;
        }
        Ok(self.0)
    }
}

impl Compiler {
    fn start(cancel: &AtomicBool, binding_failed: Option<&AtomicBool>, end: Instant, prepare_window: bool, defer_empty_checks: bool) -> Result<Self, Stop> {
        let (socket, mut child) = Self::spawn().map_err(|e| startup_error(&e, None, cancel))?;
        let pending = Pending { socket: &socket, cancel, binding_failed, end };
        let peer = Self::negotiate(pending, prepare_window, defer_empty_checks).map_err(|e| child.failed(&e, cancel))?;
        Ok(Self { socket, child, peer })
    }

    fn negotiate(mut pending: Pending<'_>, prepare_window: bool, defer_empty_checks: bool) -> Result<wire::Capabilities> {
        wire::announce(&mut pending, prepare_window, defer_empty_checks).context("Sending it the first message")?;
        let mut peer = wire::agree(&mut pending).context("Reading its first message")?;
        peer.prepare_window &= prepare_window;
        peer.defer_empty_checks &= defer_empty_checks;
        Ok(peer)
    }

    fn spawn() -> Result<(UnixStream, Starting)> {
        let (socket, endpoint) = UnixStream::pair().context("Opening its connection")?;
        for set in [UnixStream::set_read_timeout, UnixStream::set_write_timeout] {
            set(&socket, Some(Duration::from_millis(50))).context("Setting up its connection")?;
        }
        let mut worker = Spawn::new(std::env::current_exe().context("Finding this program's file")?);
        worker.arg("sandbox-init").env_clear().current_dir("/").stdin(Stdio::from(OwnedFd::from(endpoint))).stdout(Stdio::null()).stderr(Stdio::null());
        let child = worker.spawn().context("Running this program for it")?;
        Ok((socket, Starting(Some(child))))
    }

    fn initialize(mut self, program: Arc<Program>, code: WindowSource, binding: WindowBinding, cancel: Arc<AtomicBool>) -> Result<Process, Stop> {
        if cancel.load(Ordering::Acquire) {
            return Err(error("The action was canceled."));
        }
        let WindowBinding { mut host, clock, seed, zone } = binding;
        let isolated = host.isolated();
        let origins = host.origins();
        let settings = if self.peer.initial_settings { host.take_initial_settings() } else { Default::default() };
        let check_origins = (isolated && self.peer.check_reset).then(|| origins.clone());
        let display = if self.peer.initial_display { host.take_initial_display() } else { None };
        if let Some(display) = &display {
            WindowContext::check_size(display.size)?;
        }
        let (packet, display) = if self.peer.prepare_window {
            let init = Initialize { clock, seed, zone, origins, settings, display };
            (wire::encode(&init), init.display)
        } else {
            let WindowSource { source, ends, imports } = code;
            let start = Start { source, ends, imports, clock, seed, zone, isolated, origins, settings, display };
            (wire::encode(&start), start.display)
        };
        let packet = packet.map_err(crate::encoding_error)?;
        host.clock(clock);
        let broker = Broker::new(host, program);
        let mut process = Process::connected(broker, clock, self.socket, self.child.0.take());
        if let Some(display) = display {
            process.context.size = display.size;
            process.context.dark = display.dark;
            process.context.colors = display.colors;
        }
        process.cancel = cancel;
        process.check_origins = check_origins;
        process.defer_empty_checks = self.peer.defer_empty_checks;
        process.window_import = self.peer.window_import;
        process.task_timings = self.peer.task_timings;
        process.sends_wake_time = self.peer.wake_time && process.broker.program.calls("wake_time");
        process.desktop_clock = self.peer.desktop_clock;
        process.supports_tones = self.peer.tones && !isolated;
        process.initial_settings = self.peer.initial_settings;
        process.supports_context = self.peer.window_context;
        process.key_release = self.peer.key_release;
        process.render_window = self.peer.render_window;
        process.advance_clock = self.peer.advance_clock;
        packet.send(&mut process.pending()).map_err(|_| error("Olo could not send the app to its worker."))?;
        match process.collect(false, None)? {
            Output::Done => process.finish_start(),
            _ => Err(error("The app worker did not finish starting.")),
        }
    }
}

impl Read for Pending<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.attempt(|socket| socket.read(buffer))
    }
}

impl Write for Pending<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.attempt(|socket| socket.write(buffer))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Process {
    pub broker: Broker,
    child: Option<Child>,
    socket: UnixStream,
    pub options: Options,
    pub visible: HashMap<String, (Range<usize>, Range<usize>)>,
    rows: RowViewports,
    pub wake: Option<i64>,
    pub cancel: Arc<AtomicBool>,
    pub deadline: Option<Instant>,
    pub context: WindowContext,
    pub supports_context: bool,
    pub key_release: bool,
    pub render_window: bool,
    advance_clock: bool,
    pub trace: Vec<String>,
    pub tones: Vec<Tone>,
    callbacks: HashMap<u64, u64>,
    revision: u64,
    check_origins: Option<Vec<(Span, String)>>,
    defer_empty_checks: bool,
    window_import: bool,
    pub task_timings: bool,
    sends_wake_time: bool,
    desktop_clock: bool,
    supports_tones: bool,
    initial_settings: bool,
}

impl Process {
    pub fn launch(program: Arc<Program>, imports: Vec<Interface>, mut host: Box<dyn Host>, clock: i64, seed: u64, zone: &str, cancel: Arc<AtomicBool>) -> Result<Self, Stop> {
        if cancel.load(Ordering::Acquire) {
            return Err(error("The action was canceled."));
        }
        host.set_cancel(cancel.clone());
        host.validate(&program).map_err(error)?;
        let code = Self::source(&program, imports)?;
        let defer = host.defer_empty_checks() && host.isolated();
        let compiler = Compiler::start(&cancel, None, Instant::now() + TIMEOUT, false, defer)?;
        compiler.initialize(program, code, WindowBinding { host, clock, seed, zone: zone.into() }, cancel)
    }

    fn source(program: &Program, imports: Vec<Interface>) -> Result<WindowSource, Stop> {
        if program.validate().is_err() || imports.len() > 128 || imports.iter().any(|i| i.validate().is_err()) {
            return Err(error("Invalid app or dependency. Recompile this revision."));
        }
        Ok(WindowSource { source: program.source.to_string(), ends: program.ends, imports })
    }

    pub fn window(pending: Option<PendingWindow>, program: Arc<Program>, imports: Vec<Interface>, cancel: Arc<AtomicBool>, bind: impl FnOnce(&[Interface]) -> Result<WindowBinding>) -> Result<Self> {
        ensure!(!cancel.load(Ordering::Acquire), "The action was canceled.");
        let code = Self::source(&program, imports)?;
        ensure!(program.dependencies.iter().eq(code.imports.iter().map(|i| &i.app)), "The window imports changed. Recompile this revision.");
        let required = program.import_signatures();
        for import in &code.imports {
            if let Some(used) = required.get(import.app.as_ref()) {
                let provided = import.offer_signatures();
                ensure!(used.iter().all(|(name, signature)| provided.get(name) == Some(signature)), "The window imports changed. Recompile this revision.");
            }
        }
        let failed = AtomicBool::new(false);
        let (mut binding, compiler) = std::thread::scope(|scope| -> Result<_> {
            let worker = std::thread::Builder::new().name("otalk compiler".into()).spawn_scoped(scope, || {
                let end = Instant::now() + TIMEOUT;
                let window = match pending {
                    Some(window) => window,
                    None => PendingWindow::start_until(&cancel, Some(&failed), end)?,
                };
                window.compile(&code, &cancel, &failed, end)
            })?;
            let ready = bind(&code.imports);
            if ready.is_err() {
                failed.store(true, Ordering::Release);
            }
            let prepared = worker.join().map_err(|_| error("The window compiler stopped."))?;
            Ok((ready?, prepared?))
        })?;
        ensure!(!cancel.load(Ordering::Acquire), "The action was canceled.");
        ensure!(!binding.host.isolated(), "A check needs a separate isolated runtime.");
        binding.host.set_cancel(cancel.clone());
        binding.host.validate(&program).map_err(error)?;
        Ok(compiler.initialize(program, code, binding, cancel)?)
    }

    fn connected(broker: Broker, clock: i64, socket: UnixStream, child: Option<Child>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            callbacks: HashMap::new(),
            check_origins: None,
            defer_empty_checks: false,
            window_import: false,
            task_timings: false,
            sends_wake_time: false,
            desktop_clock: false,
            supports_tones: false,
            initial_settings: false,
            revision: NEXT.fetch_add(1, Ordering::Relaxed),
            broker,
            child,
            socket,
            options: Options::default(),
            visible: HashMap::new(),
            rows: RowViewports::default(),
            cancel: Arc::default(),
            deadline: None,
            context: WindowContext { clock, opened: false, size: (800., 600.), dark: false, colors: Default::default() },
            supports_context: false,
            key_release: false,
            render_window: false,
            advance_clock: false,
            trace: Vec::new(),
            tones: Vec::new(),
            wake: None,
        }
    }

    pub fn can_reset_check(&self) -> bool {
        self.check_origins.is_some() && self.broker.idle() && !self.stopped() && !self.cancel.load(Ordering::Acquire)
    }

    fn finish_start(mut self) -> Result<Self, Stop> {
        // Older workers only accept settings after acknowledging startup.
        if !self.initial_settings {
            for (name, value) in self.broker.host.take_initial_settings() {
                crate::done(&mut self, Operation::Setting(name, value))?;
            }
        }
        Ok(self)
    }

    pub fn reset_check(mut self, mut host: Box<dyn Host>, clock: i64, seed: u64, zone: &str, cancel: Arc<AtomicBool>) -> Result<Self, Stop> {
        let Some(origins) = self.check_origins.take() else { return Err(error("This worker cannot start another check.")) };
        host.set_cancel(cancel.clone());
        host.validate(&self.broker.program).map_err(error)?;
        if host.origins() != origins {
            return Err(error("The source owners changed. Start a fresh check worker."));
        }
        if self.defer_empty_checks && !host.defer_empty_checks() {
            return Err(error("This host needs a fresh worker to observe every check transaction."));
        }
        // Give the next case a new broker and command buffers. In particular
        // no file permission, pending write, callback or trace crosses over.
        let socket = self.socket.try_clone().map_err(|_| error("Olo could not reconnect to the check worker."))?;
        let settings = if self.initial_settings { host.take_initial_settings() } else { Default::default() };
        let broker = self.broker.next_check(host);
        let mut next = Self::connected(broker, clock, socket, self.child.take());
        next.window_import = self.window_import;
        next.task_timings = self.task_timings;
        next.sends_wake_time = self.sends_wake_time;
        next.desktop_clock = self.desktop_clock;
        next.defer_empty_checks = self.defer_empty_checks;
        next.initial_settings = self.initial_settings;
        next.supports_context = self.supports_context;
        next.key_release = self.key_release;
        next.render_window = self.render_window;
        next.advance_clock = self.advance_clock;
        drop(self);
        next.cancel = cancel;
        next.check_origins = Some(origins);
        match next.command(Operation::ResetCheck { clock, seed, zone: zone.to_owned(), settings })? {
            Output::Done => next.finish_start(),
            _ => Err(error("The worker did not finish starting the next check.")),
        }
    }

    pub fn callback(&self, id: u64) -> Result<u64, Stop> {
        self.callbacks.get(&id).copied().ok_or_else(|| error("This control has changed. Read the current view and try again."))
    }

    /// A child can number its callbacks from one. Reassign IDs before publishing
    /// the view so a reply intended for a retired worker cannot reach this one.
    pub fn publish(&mut self, mut view: View, mut state: J) -> Result<(View, J), Stop> {
        if self.broker.startup.pending() && view.nodes.is_empty() {
            return Err(error("This revision produced an empty window."));
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        fn visit(nodes: &mut [Node], keys: &mut HashSet<String>, calls: &mut HashMap<u64, u64>, source: &str, depth: usize, rows: &mut RowViewports) -> Result<(), Stop> {
            for n in nodes {
                if depth >= View::MAX_DEPTH || n.key.len() > 2048 || n.key.is_empty() || !keys.insert(n.key.clone()) || keys.len() > 12_000 || source.get(n.start as usize..n.end as usize).is_none() {
                    return Err(error("The worker returned an invalid control."));
                }
                let Some(kind) = otalk_lang::library::library().elements.iter().find(|e| e.name.as_ref() == n.kind) else {
                    return Err(error("The worker requested an unknown control."));
                };
                for (name, id) in &mut n.callbacks {
                    // The worker translates a grid pick to the source
                    // record. Only the grid callback crosses the wire.
                    let control = if kind.control == otalk_lang::bindings::Control::DataTable && name == "pick" { otalk_lang::bindings::Control::Table.element() } else { kind };
                    if !control.args.iter().any(|a| a.name.as_ref() == name && matches!(a.ty, otalk_lang::types::Type::Fn(..))) {
                        return Err(error("The worker returned an invalid control action."));
                    }
                    let public = NEXT.fetch_add(1, Ordering::Relaxed);
                    calls.insert(public, *id);
                    *id = public;
                }
                rows.capture(n);
                visit(&mut n.children, keys, calls, source, depth + 1, rows)?;
            }
            Ok(())
        }
        let mut calls = HashMap::new();
        let p = &self.broker.program;
        let mut rows = RowViewports::default();
        visit(&mut view.nodes, &mut HashSet::new(), &mut calls, &p.source[..p.ends], 0, &mut rows)?;
        view.revision = self.revision;
        let Some(meta) = state.get_mut("$otalk").and_then(J::as_object_mut) else { return Err(error("The worker returned incomplete window state.")) };
        self.broker.reads.stamp(self.broker.host.as_ref(), meta);
        rows.publish(&self.rows, &mut self.visible, &view);
        self.rows = rows;
        self.callbacks = calls;
        Ok((view, state))
    }

    fn budget(&self) -> Duration {
        self.deadline.map_or(TIMEOUT, |end| end.saturating_duration_since(Instant::now()).min(TIMEOUT))
    }

    fn pending(&self) -> Pending<'_> {
        Pending { socket: &self.socket, cancel: &self.cancel, binding_failed: None, end: Instant::now() + self.budget() }
    }

    fn read_answer(&mut self, mut advance_from: Option<i64>) -> Result<Answer> {
        let mut remaining = self.budget();
        for _ in 0..32768 {
            ensure!(!self.cancel.load(Ordering::Relaxed), "Canceled.");
            remaining = remaining.min(self.budget());
            ensure!(!remaining.is_zero(), "The worker timed out.");
            let from = Instant::now();
            let msg = wire::worker_message(&mut Pending { socket: &self.socket, cancel: &self.cancel, binding_failed: None, end: from + remaining })?;
            remaining = remaining.saturating_sub(from.elapsed());
            match msg {
                Message::Answer(out) => {
                    ensure!(self.broker.idle(), "The worker left a transaction open.");
                    match (advance_from.filter(|_| out.result.is_err()), out.stopped_at) {
                        (Some(start), Some(at)) if (start..=self.context.clock).contains(&at) => {}
                        (None, None) => {}
                        _ => anyhow::bail!("Unexpected time in a worker reply."),
                    }
                    return Ok(out);
                }
                Message::Call(req) => {
                    ensure!(!self.cancel.load(Ordering::Relaxed) && !self.budget().is_zero(), "Canceled.");
                    let desktop = self.desktop_clock && matches!(req, wire::Request::Desktop(_));
                    let reply = match self.broker.route(req) {
                        Ok(wire::Response::Text(text)) if desktop => {
                            if let Some(at) = self.broker.files.as_ref().and_then(|files| files.desktop_clock()) {
                                self.context.clock = self.context.clock.max(at);
                                self.broker.host.clock(self.context.clock);
                                Ok(wire::Response::Desktop(text, self.context.clock))
                            } else {
                                Ok(wire::Response::Text(text))
                            }
                        }
                        reply => reply,
                    };
                    let packet = match wire::encode(&reply) {
                        Ok(packet) => {
                            // A desktop reply moves the task clock before it resumes.
                            if let (Some(start), Ok(wire::Response::Desktop(_, at))) = (&mut advance_from, &reply) {
                                *start = *at;
                            }
                            packet
                        }
                        Err(e) if e.is::<wire::TooLarge>() => wire::encode(&wire::Reply::Err(wire::TooLarge.to_string()))?,
                        Err(e) => return Err(e),
                    };
                    let mut pending = self.pending();
                    let from = Instant::now();
                    pending.end = pending.end.min(from + remaining);
                    packet.send(&mut pending)?;
                    remaining = remaining.saturating_sub(from.elapsed());
                }
            }
        }
        anyhow::bail!("The worker sent too many requests.");
    }
    fn failed(&mut self) -> Stop {
        self.stop();
        if self.cancel.load(Ordering::Relaxed) {
            error("The action was canceled.")
        } else if self.budget().is_zero() {
            Stop { limit: true, ..error("The action exceeded its deadline.") }
        } else {
            error("The app worker stopped responding. Reopen the app before trying again.")
        }
    }

    fn collect(&mut self, sound: bool, advance_from: Option<i64>) -> Result<Output, Stop> {
        let answer = match self.read_answer(advance_from) {
            Ok(a) => a,
            Err(_) => return Err(self.failed()),
        };
        if !answer.tones.is_empty() && (!sound || !self.supports_tones || self.broker.host.isolated() || answer.result.is_err()) {
            self.stop();
            return Err(error("Unexpected sound cues from the app worker."));
        }
        if let Some(at) = answer.stopped_at {
            self.context.clock = at;
            self.broker.host.clock(at);
        }
        self.tones = answer.tones;
        self.trace = answer.trace;
        self.wake = answer.wake;
        answer.result
    }

    /// Older workers apply options before checking the snapshot. Timers
    /// must see the source clock and palette when Restore evaluates them.
    pub fn with_legacy_context(&mut self, context: WindowContext, restore: impl FnOnce(&mut Self) -> Result<(), Stop>) -> Result<(), Stop> {
        let before = self.context.clone();
        let wake = self.wake;
        let clock = self.options.clock;
        let theme = self.options.theme.replace((context.dark, context.colors));
        // The old worker can still be at a previously rejected clock.
        // Keep both clocks within the calendar range so even consecutive
        // shifts fit. A fresh worker has no deadlines to move.
        let set_clock_first = wake.is_none_or(|at| {
            let calendar = jiff::Timestamp::MIN.as_millisecond()..=jiff::Timestamp::MAX.as_millisecond();
            calendar.contains(&before.clock) && calendar.contains(&context.clock) && at.checked_add(context.clock - before.clock).is_some()
        });
        if set_clock_first {
            self.options.clock = Some(context.clock);
        }
        restore(self).inspect_err(|_| {
            self.context = before;
            self.wake = wake;
            self.broker.host.clock(self.context.clock);
            // The worker never runs app code between commands.
            self.options.clock = clock.or(Some(self.context.clock));
            self.options.theme = theme.or_else(|| Some((self.context.dark, self.context.colors.clone())));
        })?;
        if !set_clock_first {
            let delta = context.clock.saturating_sub(self.context.clock);
            self.wake = self.wake.map(|at| at.saturating_add(delta));
            self.options.clock = Some(context.clock);
        }
        Ok(())
    }

    pub fn command(&mut self, op: Operation) -> Result<Output, Stop> {
        self.command_at(op, None)
    }

    pub fn command_at(&mut self, op: Operation, wake_time: Option<i64>) -> Result<Output, Stop> {
        if !self.broker.startup.allows(matches!(op, Operation::Open), matches!(op, Operation::Render(..) | Operation::RenderWindow(..))) {
            return Err(error("Finish opening the window before starting another action."));
        }
        if matches!(op, Operation::ImportWindow(_)) && !self.window_import {
            return Err(error("Reopen the app with a worker that can import saved window values."));
        }
        if self.child.is_none() {
            return Err(error("The app worker stopped. Reopen the app."));
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(error("The action was canceled."));
        }
        if self.budget().is_zero() {
            return Err(Stop { limit: true, ..error("The action exceeded its deadline.") });
        }
        self.broker.checking = matches!(op, Operation::Check(_));
        if self.broker.checking && !self.broker.host.isolated() {
            return Err(error("A check needs an isolated host."));
        }
        let mut clock = self.options.clock.unwrap_or(self.context.clock);
        let mut advance_from = None;
        if let Operation::Advance(delta) | Operation::AdvanceTimed(delta) = op {
            if delta < 0 {
                return Err(error("A time interval cannot be negative."));
            }
            advance_from = self.advance_clock.then_some(clock);
            clock = clock.saturating_add(delta);
        }
        let sound = op.may_sound();
        let command = Command {
            op,
            wake_time: if self.sends_wake_time { wake_time } else { None },
            options: std::mem::take(&mut self.options),
            budget_ms: self.deadline.map_or(300_000, |end| end.saturating_duration_since(Instant::now()).as_millis().min(300_000) as u64),
        };
        let packet = match wire::encode(&command) {
            Ok(packet) => packet,
            Err(e) => {
                self.options = command.options;
                return Err(crate::encoding_error(e));
            }
        };
        if let Some((dark, colors)) = command.options.theme {
            self.context.dark = dark;
            self.context.colors = colors;
        }
        if let Some(size) = command.options.viewport {
            self.context.size = size;
        }
        self.context.clock = clock;
        let opens = matches!(command.op, Operation::Open | Operation::Restore(..)) || matches!(&command.op, Operation::Event(name, _) if name == "open");
        let transfer = match command.op {
            Operation::Transfer(_, context) => Some(context),
            _ => None,
        };
        self.broker.host.clock(transfer.as_ref().map_or(clock, |c| c.clock));
        let result = if packet.send(&mut self.pending()).is_err() { Err(self.failed()) } else { self.collect(sound, advance_from) };
        if let Some(context) = transfer {
            if matches!(result, Ok(Output::Done)) {
                self.context = context;
            } else {
                self.broker.host.clock(clock);
            }
        } else if opens && result.is_ok() {
            self.context.opened = true;
        }
        result
    }

    pub fn stopped(&self) -> bool {
        self.child.is_none()
    }

    pub fn abort_window(&mut self) {
        if self.broker.startup.pending() {
            self.stop();
            self.callbacks.clear();
            self.context.opened = false;
            self.wake = None;
        }
    }

    pub fn commit_window(&mut self, rendered: bool) -> Result<(), Stop> {
        if !self.broker.startup.pending() {
            return Ok(());
        }
        if !rendered {
            self.abort_window();
            return Err(error("The first window picture is incomplete."));
        }
        if self.cancel.load(Ordering::Acquire) || self.budget().is_zero() || !self.child.as_mut().is_some_and(|child| matches!(child.try_wait(), Ok(None))) {
            let failure = self.failed();
            self.abort_window();
            return Err(failure);
        }
        self.broker.startup.commit(self.broker.host.as_mut()).inspect_err(|_| self.abort_window())
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            // Drop can run on a window looper when a revision retires.
            // The reaper owns the process handle until wait completes.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        self.broker.abort();
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_start_names_what_failed() {
        use std::os::unix::process::ExitStatusExt;

        let cancelled = AtomicBool::new(false);
        let at = |step: &'static str, e: io::Error| anyhow::Error::new(e).context(step);
        let said = |cause: &anyhow::Error, ended| startup_error(cause, ended, &cancelled).say;
        let gone = said(&at("Running this program for it", io::Error::from_raw_os_error(libc::ENOENT)), None);
        assert!(gone.contains("Running this program for it failed: No such file or directory") && !gone.contains("memory"), "{gone}");
        let full = said(&at("Running this program for it", io::Error::from_raw_os_error(libc::EAGAIN)), None);
        assert!(full.contains("process limits"), "{full}");
        // A worker that exits before its greeting did not answer with
        // another protocol version.
        let lost = at("Reading its first message", io::ErrorKind::UnexpectedEof.into());
        let killed = said(&lost, Some(ExitStatus::from_raw(libc::SIGKILL)));
        assert!(killed.contains("SIGKILL") && killed.contains("memory") && !killed.contains("protocol"), "{killed}");
        assert!(said(&anyhow::anyhow!("Incompatible worker protocol.").context("Reading its first message"), None).contains("protocol"));
        cancelled.store(true, Ordering::Release);
        assert!(startup_error(&lost, None, &cancelled).say.contains("canceled"));
    }

    #[test]
    fn only_a_failed_advance_can_report_a_time_in_its_interval() {
        struct Clock;
        impl Host for Clock {}
        let app = r#"app Clock { view { Text("Ready") } }"#;
        let program = Arc::new(otalk_lang::compile(otalk_lang::Inputs { app, ..Default::default() }).unwrap());
        for (from, failed, stopped_at, valid) in [
            (Some(10), true, Some(10), true),
            (Some(10), true, Some(20), true),
            (Some(10), true, Some(9), false),
            (Some(10), true, Some(21), false),
            (Some(10), true, None, false),
            (Some(10), false, Some(15), false),
            (None, true, Some(15), false),
            (None, true, None, true),
        ] {
            let (socket, mut peer) = UnixStream::pair().unwrap();
            let mut host = Process::connected(Broker::new(Box::new(Clock), program.clone()), 20, socket, None);
            let result = if failed { Err(error("Stopped.")) } else { Ok(Output::Done) };
            wire::send(&mut peer, &Message::Answer(Answer { result, stopped_at, wake: None, trace: vec![], tones: vec![] })).unwrap();
            assert_eq!(host.read_answer(from).is_ok(), valid, "from={from:?} failed={failed} stopped_at={stopped_at:?}");
        }
    }

    #[test]
    fn only_a_negotiated_live_action_can_return_sound() {
        struct Adapter(bool);
        impl Host for Adapter {
            fn isolated(&self) -> bool {
                self.0
            }
        }
        let app = r#"app Timer { view { Text("Remaining") } }"#;
        let program = Arc::new(otalk_lang::compile(otalk_lang::Inputs { app, ..Default::default() }).unwrap());
        for (negotiated, isolated, action, failed) in [(true, false, true, false), (false, false, true, false), (true, true, true, false), (true, false, false, false), (true, false, true, true)] {
            let broker = Broker::new(Box::new(Adapter(isolated)), program.clone());
            let (socket, mut worker) = UnixStream::pair().unwrap();
            let mut host = Process::connected(broker, 0, socket, None);
            host.supports_tones = negotiated;
            let quiet = Tone { wave: "quiet".into(), from: 0., to: 0., length_ms: 0, volume: 0., delay_ms: 0 };
            let result = if failed { Err(error("Aborted.")) } else { Ok(Output::Done) };
            wire::send(&mut worker, &Message::Answer(Answer { result, wake: None, stopped_at: None, trace: vec![], tones: vec![quiet.clone()] })).unwrap();
            if negotiated && !isolated && action && !failed {
                assert!(host.collect(action, None).is_ok());
                assert_eq!(host.tones, [quiet]);
            } else {
                let Some(reason) = host.collect(action, None).err() else { panic!("Unexpected sound from a worker") };
                assert!(reason.say.contains("Unexpected sound"), "{reason}");
                assert!(host.tones.is_empty());
            }
        }
    }

    #[test]
    fn a_lost_worker_rolls_back_only_uncommitted_work() {
        #[derive(Default)]
        struct Writes {
            commits: u32,
            rollbacks: u32,
        }
        struct Recorder(Arc<std::sync::Mutex<Writes>>);
        impl Host for Recorder {
            fn commit(&mut self) -> Result<(), String> {
                self.0.lock().unwrap().commits += 1;
                Ok(())
            }
            fn rollback(&mut self) {
                self.0.lock().unwrap().rollbacks += 1;
            }
        }

        let app = r#"app Log { view { Text("Saved") } }"#;
        let p = Arc::new(otalk_lang::compile(otalk_lang::Inputs { app, ..Default::default() }).unwrap());
        for committed in [false, true] {
            let writes = Arc::new(std::sync::Mutex::new(Writes::default()));
            let broker = Broker::new(Box::new(Recorder(writes.clone())), p.clone());
            let (socket, mut worker) = UnixStream::pair().unwrap();
            let mut host = Process::connected(broker, 0, socket, None);
            wire::send(&mut worker, &Message::Call(wire::Request::Begin(1))).unwrap();
            if committed {
                wire::send(&mut worker, &Message::Call(wire::Request::Commit)).unwrap();
            }
            worker.shutdown(std::net::Shutdown::Write).unwrap();
            assert!(host.collect(false, None).is_err());
            host.stop();
            assert_eq!(writes.lock().unwrap().commits, u32::from(committed));
            assert_eq!(writes.lock().unwrap().rollbacks, u32::from(!committed));
        }
    }

    #[test]
    fn a_pending_window_exchanges_only_the_greeting() {
        let cancel = AtomicBool::new(false);
        let (socket, mut worker) = UnixStream::pair().unwrap();
        let pending = Pending { socket: &socket, end: Instant::now() + TIMEOUT, cancel: &cancel, binding_failed: None };
        wire::announce(&mut worker, true, true).unwrap();
        let peer = Compiler::negotiate(pending, true, false).unwrap();
        assert!(peer.prepare_window && !peer.defer_empty_checks);
        let request = wire::agree(&mut worker).unwrap();
        assert!(request.prepare_window && !request.defer_empty_checks);
        let window = PendingWindow(Compiler { socket, child: Starting(None), peer });
        worker.set_nonblocking(true).unwrap();
        assert_eq!(worker.read(&mut [0]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        let code = WindowSource { source: "app Example {}".into(), ends: 14, imports: vec![] };
        wire::send(&mut worker, &Preparation::Compiled).unwrap();
        let compiler = window.compile(&code, &cancel, &AtomicBool::new(false), Instant::now() + TIMEOUT).unwrap();
        assert_eq!(wire::receive::<WindowSource>(&mut worker).unwrap().source, code.source);
        assert_eq!(worker.read(&mut [0]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(compiler);
    }

    #[test]
    fn an_older_worker_evaluates_the_timer_at_the_source_clock() -> Result<()> {
        struct Live;
        impl Host for Live {}

        let app = r#"app Clock {
            state ticks = 0
            fn period() -> Duration { if now().hour == 0 { 1s } else { 2s } }
            on every period() { ticks += 1 }
            view { Text("{ticks}") }
        }"#;
        let program = Arc::new(otalk_lang::compile(otalk_lang::Inputs { app, ..Default::default() }).unwrap());
        let mut source = otalk_runtime::Runtime::new(program.clone())?;
        source.open()?;
        source.advance(990)?;
        let mut worker = otalk_runtime::Runtime::new(program.clone())?;
        worker.set_clock(3_600_000);
        worker.open()?;
        let (socket, _peer) = UnixStream::pair()?;
        let mut parent = Process::connected(Broker::new(Box::new(Live), program), worker.clock(), socket, None);
        parent.wake = worker.next_wake();
        let restore = |p: &mut Process, worker: &mut otalk_runtime::Runtime, state: &J| {
            if let Some(clock) = p.options.clock.take() {
                worker.set_clock(clock);
            }
            let result = worker.restore_window(state);
            p.context = worker.window_context();
            p.wake = worker.next_wake();
            result
        };
        assert!(parent.with_legacy_context(source.window_context(), |p| restore(p, &mut worker, &J::Null)).is_err());
        assert_eq!(parent.context.clock, 3_600_000);
        assert_eq!(parent.options.clock, Some(3_600_000));
        assert_eq!(parent.wake, Some(3_602_000));

        parent.with_legacy_context(source.window_context(), |p| restore(p, &mut worker, &source.window_state()))?;
        assert_eq!(parent.context.clock, 990);
        assert_eq!(parent.wake, Some(1000));
        worker.advance(10)?;
        assert_eq!(worker.state()["ticks"], 1);

        // Two failed transfers can arrive before any command applies the
        // queued rollback. Their clock difference exceeds i64::MAX.
        const FAR: i64 = 5_000_000_000_000_000_000;
        worker.set_clock(0);
        parent.context = worker.window_context();
        parent.wake = worker.next_wake();
        for pair in [[FAR, -FAR], [-FAR, FAR]] {
            for clock in pair {
                let context = WindowContext { clock, ..source.window_context() };
                assert!(parent.with_legacy_context(context, |p| restore(p, &mut worker, &J::Null)).is_err());
            }
            worker.set_clock(parent.options.clock.take().unwrap());
            worker.advance(0)?;
            assert_eq!(worker.next_wake(), Some(1000));
        }
        Ok(())
    }

    #[test]
    fn an_older_window_worker_waits_for_the_original_start() {
        struct Live;
        impl Host for Live {
            fn take_initial_display(&mut self) -> Option<otalk_runtime::WindowDisplay> {
                Some(otalk_runtime::WindowDisplay { size: (320., 200.), dark: true, colors: Default::default() })
            }
        }
        let app = r#"app Legacy { view { Text("Ready") } }"#;
        let program = Arc::new(otalk_lang::compile(otalk_lang::Inputs { app, ..Default::default() }).unwrap());
        let code = Process::source(&program, vec![]).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (socket, mut worker) = UnixStream::pair().unwrap();
        let pending = Pending { socket: &socket, end: Instant::now() + TIMEOUT, cancel: &cancel, binding_failed: None };
        let prior = [*b"OTWK", wire::VERSION.to_be_bytes(), wire::VERSION.to_be_bytes(), 7_u32.to_be_bytes()].concat();
        worker.write_all(&prior).unwrap();
        let peer = Compiler::negotiate(pending, true, false).unwrap();
        assert!(!peer.prepare_window && !peer.initial_display && wire::agree(&mut worker).unwrap().prepare_window);
        let window = PendingWindow(Compiler { socket, child: Starting(None), peer });
        let compiler = window.compile(&code, &cancel, &AtomicBool::new(false), Instant::now() + TIMEOUT).unwrap();
        worker.set_nonblocking(true).unwrap();
        assert_eq!(worker.read(&mut [0]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        worker.set_nonblocking(false).unwrap();
        let binding = WindowBinding { host: Box::new(Live), clock: 25, seed: 91, zone: "UTC".into() };
        wire::send(&mut worker, &Message::Answer(Answer { result: Ok(Output::Done), wake: None, stopped_at: None, trace: vec![], tones: vec![] })).unwrap();
        let vm = compiler.initialize(program, code, binding, cancel).unwrap();
        let start: Start = wire::receive(&mut worker).unwrap();
        assert_eq!(start.source, app);
        assert!(start.display.is_none());
        assert_eq!((start.clock, start.seed, start.isolated), (25, 91, false));
        assert!(!vm.sends_wake_time);
        drop(vm);
    }

    #[test]
    fn only_a_program_using_the_wake_time_needs_the_extra_timestamp() -> Result<()> {
        struct Silent;
        impl Host for Silent {}

        for (current, uses_time) in [(false, true), (true, false), (true, true)] {
            let app = if uses_time { r#"app Watch { view { Text(wake_time().clock) } }"# } else { r#"app Watch { view { Text(now().clock) } }"# };
            let program = Arc::new(otalk_lang::compile(otalk_lang::Inputs { app, ..Default::default() }).unwrap());
            let code = Process::source(&program, vec![])?;
            let mut greeting = Vec::new();
            wire::announce(&mut greeting, false, false)?;
            if !current {
                greeting[12..].copy_from_slice(&7_u32.to_be_bytes());
            }
            let peer = wire::agree(&mut greeting.as_slice())?;
            let (socket, mut worker) = UnixStream::pair()?;
            let compiler = Compiler { socket, child: Starting(None), peer };
            let binding = WindowBinding { host: Box::new(Silent), clock: 0, seed: 1, zone: "UTC".into() };
            wire::send(&mut worker, &Message::Answer(Answer { result: Ok(Output::Done), wake: None, stopped_at: None, trace: vec![], tones: vec![] }))?;
            let vm = compiler.initialize(program, code, binding, Arc::default())?;
            assert_eq!(vm.sends_wake_time, current && uses_time);
        }
        Ok(())
    }

    #[test]
    fn cancellation_does_not_need_another_worker_reply() {
        let (socket, _peer) = UnixStream::pair().unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let cancelled = AtomicBool::new(false);
        let mut input = Pending { socket: &socket, end: Instant::now() + TIMEOUT, cancel: &cancelled, binding_failed: None };
        std::thread::scope(|s| {
            s.spawn(|| cancelled.store(true, Ordering::Release));
            assert_eq!(input.read(&mut [0u8; 1]).unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        });
        let failed = AtomicBool::new(false);
        cancelled.store(false, Ordering::Release);
        input.binding_failed = Some(&failed);
        std::thread::scope(|s| {
            s.spawn(|| failed.store(true, Ordering::Release));
            assert_eq!(input.read(&mut [0u8; 1]).unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        });
    }
}
