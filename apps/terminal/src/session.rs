//! One shell (a tab of a window): the emulator state (alacritty_terminal's
//! `Term`), fed from olo-termd (which runs the shell), and what the
//! window needs to know.

use std::{
    cell::Cell,
    os::fd::OwnedFd,
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use alacritty_terminal::{
    event::{Event, EventListener, WindowSize},
    grid::{Dimensions, Scroll},
    sync::FairMutex,
    term::{Config, Term, TermMode},
};
use olo_kit_base::Proxy;

use crate::{
    client::{Chunk, Link, Writer},
    io,
    view::{PathLookup, ResolvedPath, Smooth, WheelScroll},
    wire,
};

/// What the emulator reports to the app (via the kit's message channel).
pub enum TermEvent {
    /// New output to draw (at most one in flight per shell), of a shell
    /// whose window isn't known to be drawing it.
    Wakeup,
    /// Check titles and folders soon, even if the pane needs no redraw.
    Printed,
    Title(Option<String>),
    Bell,
    Clipboard(String),
    Searched {
        found: bool,
        selection: Option<(String, String)>,
    },
    LinkResolved(ResolvedPath),
    Exited(Option<i32>),
}

/// An event from shell `.0` (its id: tabs move between windows).
pub struct Message(pub u64, pub TermEvent);

/// The shell can attach after its tab gets the keyboard. Match changes
/// by tab so a late focus loss from another window can't clear this one.
enum TabChange {
    Focused,
    Left,
    Attached,
}

type TabEvent = (std::sync::Weak<io::Shared>, TabChange);
static SELECTION: OnceLock<mpsc::Sender<TabEvent>> = OnceLock::new();

pub(crate) fn report_selection() {
    let (tx, rx) = mpsc::channel::<TabEvent>();
    let worker = std::thread::Builder::new().name("terminal selection".into()).spawn(move || {
        let mut current = std::sync::Weak::<io::Shared>::new();
        for (tab, change) in rx {
            match change {
                TabChange::Focused => current = tab,
                _ if !current.ptr_eq(&tab) => continue,
                TabChange::Left => current = std::sync::Weak::new(),
                TabChange::Attached => {}
            }
            let shell = current.upgrade().and_then(|tab| tab.shell());
            if let Err(e) = olo_protocol::performance::TerminalTab::publish(shell) {
                tracing::warn!("Terminal couldn't report its selected shell to Supervisor: {e}");
            }
        }
    });
    if worker.is_ok() {
        let _ = SELECTION.set(tx);
    }
}

fn selected(tab: &Arc<io::Shared>, change: TabChange) {
    if let Some(tx) = SELECTION.get() {
        let _ = tx.send((Arc::downgrade(tab), change));
    }
}

/// Terminal looks at the tabs' titles again soon (`retitle_soon`): a
/// shell printing needn't ask (12 times a second for an agent's spinner,
/// each a wake of Terminal's own thread for nothing).
pub static TITLES_DUE: AtomicBool = AtomicBool::new(false);

/// A thread's wake-up call, coalesced: poked as often as anything
/// happens, it wakes once. What watches the tabs (agents, repositories)
/// sleeps on one until a shell prints, not on a timer.
#[derive(Clone, Default)]
pub struct Nudge(Arc<(olo_sync::Mutex<bool>, olo_sync::Condvar)>);

impl Nudge {
    pub fn poke(&self) {
        let (poked, woken) = &*self.0;
        let mut p = poked.lock().unwrap();
        if !*p {
            *p = true;
            woken.notify_all();
        }
    }

    /// Asleep until poked (or `timeout` has passed), the poke then taken.
    pub fn wait(&self, timeout: Option<Duration>) {
        let (poked, woken) = &*self.0;
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut p = poked.lock().unwrap();
        while !*p {
            p = match deadline {
                None => woken.wait(p).unwrap(),
                Some(d) => {
                    let left = d.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    woken.wait_timeout(p, left).unwrap().0
                }
            };
        }
        *p = false;
    }
}

/// Who's poked when any shell prints.
static ON_OUTPUT: OnceLock<olo_sync::Mutex<Vec<Nudge>>> = OnceLock::new();

/// Poke `nudge` whenever any shell prints (once per burst of output, as
/// it's coalesced) or is attached (taken back from termd after Terminal
/// starts again: where it is can be read only then).
pub fn on_output(nudge: Nudge) {
    ON_OUTPUT.get_or_init(Default::default).lock().unwrap().push(nudge);
}

/// A shell printed, or attached: wake what watches.
fn printed() {
    if let Some(all) = ON_OUTPUT.get() {
        for n in all.lock().unwrap().iter() {
            n.poke();
        }
    }
}

#[derive(Clone)]
pub struct Listener {
    shell: u64,
    proxy: Proxy,
    writer: Writer,
    shared: Arc<io::Shared>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let e = match event {
            Event::Title(t) => {
                self.shared.said_title(Some(&t));
                TermEvent::Title(Some(t))
            }
            Event::ResetTitle => {
                self.shared.said_title(None);
                TermEvent::Title(None)
            }
            Event::Bell => TermEvent::Bell,
            Event::ClipboardStore(_, text) => TermEvent::Clipboard(text),
            // Answers to the program go straight back, not via the UI.
            Event::PtyWrite(text) => {
                // Primary device attributes: say we do Sixel graphics (4)
                // as well as being a VT220-class terminal.
                let text = if text == "\x1b[?6c" { "\x1b[?62;4;22c".to_owned() } else { text };
                self.writer.send(text.into_bytes());
                return;
            }
            // "What colour is X?": light/dark detection asks for the
            // background (OSC 11).
            Event::ColorRequest(index, format) => {
                use alacritty_terminal::{
                    term::color::Colors,
                    vte::ansi::{Color, NamedColor},
                };
                let scheme = self.shared.scheme.lock().unwrap().clone();
                let none = Colors::default();
                let color = match index {
                    0..=255 => Color::Indexed(index as u8),
                    256 => Color::Named(NamedColor::Foreground),
                    257 => Color::Named(NamedColor::Background),
                    _ => Color::Named(NamedColor::Cursor),
                };
                self.writer.send(format(scheme.resolve(color, &none)).into_bytes());
                return;
            }
            Event::TextAreaSizeRequest(format) => {
                let cell = self.shared.cell.load(Ordering::Relaxed);
                let grid = self.shared.grid.load(Ordering::Relaxed);
                let ws = WindowSize { num_cols: (grid >> 16) as u16, num_lines: (grid & 0xffff) as u16, cell_width: (cell >> 16) as u16, cell_height: (cell & 0xffff) as u16 };
                self.writer.send(format(ws).into_bytes());
                return;
            }
            _ => return,
        };
        self.proxy.send(Message(self.shell, e));
    }
}

pub use crate::io::Size;

/// How a window gets its shell.
pub enum Start {
    Spawn {
        command: Option<Vec<String>>,
        cwd: Option<PathBuf>,
    },
    /// The foreground folder's name ends in the marker for an unlinked directory.
    Pinned(OwnedFd),
    /// A new shell in place of `from`, gone with the session it ran in:
    /// what it showed first (olo-termd kept it).
    Restore {
        cwd: Option<PathBuf>,
        from: u64,
    },
    /// One olo-termd already has, with its known shell PID and/or saved
    /// directory as fallback until `Chunk::Attached` arrives.
    Attach {
        id: u64,
        pid: Option<libc::pid_t>,
        cwd: Option<PathBuf>,
    },
    /// One this process ran itself, before olo-termd: hand it over.
    Adopt {
        pty: std::os::fd::OwnedFd,
        pid: i32,
        title: Option<String>,
        replay: String,
    },
}

pub struct Session {
    pub id: u64,
    pub term: Arc<FairMutex<Term<Listener>>>,
    link: Link,
    /// User input only. A focus report or a reply from the emulator
    /// must not cancel Keep It Going’s pending Return.
    input_serial: AtomicU64,
    pending: Arc<AtomicBool>,
    /// The window drawing it, as its screens were last drawn (its id
    /// and one; 0: none): its output tells that window itself, not
    /// Terminal's thread to tell it.
    drawn_in: Arc<AtomicU64>,
    proxy: Proxy,
    reflow: Arc<Reflow>,
    pub shared: Arc<io::Shared>,
    pub size: Size,
    cell: (u16, u16),
    /// Title set by the program (OSC 0/2), if any.
    pub title: Option<String>,
    pub exited: Option<Option<i32>>,
    /// Working directory requested when spawning/restoring this shell, kept as
    /// a fallback until `olo-termd` attaches and supplies a live PID/PTY.
    spawn_cwd: Option<PathBuf>,
    /// A second Cmd+T can arrive before the new shell has a PID.
    spawn_dir: std::sync::Weak<OwnedFd>,
}

/// A new size for the screen, made on a worker: a new width reflows the
/// whole scrollback (15 ms for 10,000 lines 400 wide), so while a window
/// is resized live the screen draws its last frame until it's done.
#[derive(Default)]
struct Reflow {
    work: olo_sync::Mutex<ReflowWork>,
    smooth: olo_sync::Mutex<Smooth>,
    busy: AtomicBool,
    /// Copy stays a menu command while the grid is busy. Otherwise its
    /// shortcut can reach the running program as Ctrl+C.
    selected: AtomicBool,
}

#[derive(Default)]
struct ReflowWork {
    size: Option<(Size, wire::Grid)>,
    edits: Vec<GridEdit>,
}

enum GridEdit {
    Typed,
    Scroll(Scroll),
    Wheel(WheelScroll),
    FinishSelection,
    SelectAll,
    Copy(u64, Proxy),
    Find { id: u64, proxy: Proxy, search: crate::find::Search, selected: bool },
    ClearHistory,
    Focus(bool),
}

impl Reflow {
    fn selection(&self, term: &Term<Listener>) -> bool {
        let selected = term.selection.as_ref().is_some_and(|s| !s.is_empty());
        self.selected.store(selected, Ordering::Release);
        selected
    }

    /// The caller holds the grid. A wheel edit uses its current viewport.
    fn smooth(&self, _term: &Term<Listener>) -> olo_sync::MutexGuard<'_, Smooth> {
        self.smooth.lock().unwrap()
    }

    fn wheel(&self, term: &mut Term<Listener>, shared: &io::Shared, wheel: WheelScroll) -> bool {
        self.smooth(term).wheel(term, shared, wheel)
    }

    fn apply(&self, edit: GridEdit, term: &mut Term<Listener>, shared: &io::Shared) {
        match edit {
            GridEdit::Typed => {
                term.selection = None;
                shared.scroll_display(term, Scroll::Bottom);
            }
            GridEdit::Scroll(scroll) => {
                shared.scroll_display(term, scroll);
                *self.smooth(term) = Smooth::default();
            }
            GridEdit::Wheel(wheel) => {
                self.wheel(term, shared, wheel);
            }
            GridEdit::FinishSelection => {
                if term.selection.as_ref().is_some_and(|sel| sel.is_empty()) {
                    term.selection = None;
                }
            }
            GridEdit::SelectAll => {
                use alacritty_terminal::{
                    index::{Column, Line, Point, Side},
                    selection::{Selection, SelectionType},
                };
                let top = Point::new(Line(-(term.history_size() as i32)), Column(0));
                let bottom = Point::new(Line(term.screen_lines() as i32 - 1), term.last_column());
                let mut sel = Selection::new(SelectionType::Simple, top, Side::Left);
                sel.update(bottom, Side::Right);
                term.selection = Some(sel);
            }
            GridEdit::Copy(id, proxy) => {
                if let Some(text) = term.selection_to_string() {
                    proxy.send(Message(id, TermEvent::Clipboard(text)));
                }
            }
            GridEdit::Find { id, proxy, mut search, selected } => {
                let selection = if selected {
                    let Some(text) = term.selection_to_string() else { return };
                    let previous = std::mem::replace(&mut search.text, text.lines().next().unwrap_or_default().to_owned());
                    Some((previous, search.text.clone()))
                } else {
                    None
                };
                let offset = term.grid().display_offset();
                let found = crate::find::find(term, &search);
                if offset != term.grid().display_offset() {
                    shared.link_generation.fetch_add(1, Ordering::Relaxed);
                }
                proxy.send(Message(id, TermEvent::Searched { found, selection }));
            }
            GridEdit::ClearHistory => {
                term.grid_mut().clear_history();
                term.selection = None;
                shared.link_generation.fetch_add(1, Ordering::Relaxed);
            }
            GridEdit::Focus(focused) => term.is_focused = focused,
        }
    }

    /// Take pending edits with the grid held. The work lock is never
    /// held while waiting for the grid.
    fn drain(&self, term: &mut Term<Listener>, shared: &io::Shared) {
        let edits = std::mem::take(&mut self.work.lock().unwrap().edits);
        for edit in edits {
            self.apply(edit, term, shared);
        }
    }
}

fn grid(size: Size, cell: (u16, u16)) -> wire::Grid {
    wire::Grid { cols: size.cols as u16, rows: size.rows as u16, cell_w: cell.0, cell_h: cell.1 }
}

impl Session {
    /// Start a shell (or attach to one). Whether it worked arrives
    /// later: output, or `Exited`.
    pub fn start(proxy: Proxy, link: &Link, size: Size, cell: (u16, u16), scheme: crate::colors::Scheme, start: Start) -> Session {
        let id = match &start {
            Start::Spawn { .. } | Start::Pinned(_) | Start::Restore { .. } | Start::Adopt { .. } => link.new_id(),
            Start::Attach { id, .. } => *id,
        };
        let shared = Arc::new(io::Shared::new(cell, size, scheme));
        let writer = link.writer(id);
        let listener = Listener { shell: id, proxy: proxy.clone(), writer: writer.clone(), shared: shared.clone() };
        let config = Config { scrolling_history: wire::SCROLLBACK, kitty_keyboard: true, ..Config::default() };
        let term = Term::new(config, &size, listener);
        shared.publish_mode(*term.mode());
        let term = Arc::new(FairMutex::new(term));
        let reflow = Arc::new(Reflow::default());
        let pending = Arc::new(AtomicBool::new(false));
        let drawn_in = Arc::new(AtomicU64::new(0));
        let wake = {
            let (pending, proxy, drawn_in) = (pending.clone(), proxy.clone(), drawn_in.clone());
            // When this shell last asked for a look at the names. Terminal's
            // thread sets `TITLES_DUE` only once it takes that message, so
            // without this a flood would send a busy one a message for every
            // chunk.
            let asked = Cell::new(None::<Instant>);
            move |draw| {
                // A folder report draws nothing and can still change the saved
                // layout. It leaves the flag free for the next change to the
                // screen.
                if draw && !pending.swap(true, Ordering::AcqRel) {
                    // Tell the window directly when we know which one draws this shell.
                    let w = drawn_in.load(Ordering::Acquire);
                    if w == 0 || !crate::ui::screens_changed(crate::ui::WindowId(w - 1)) {
                        proxy.send(Message(id, TermEvent::Wakeup));
                        return;
                    }
                }
                // The names and folders are looked at whether or not anything
                // draws this shell. A tab whose program sets no title is named
                // after the program in front, and only a look shows that it
                // ended. People leave a build in a tab behind another, or in a
                // minimized window, and read its name to see if it is done.
                // That is worth waking Terminal's thread for one look every
                // 400 ms while a shell prints. A quiet shell asks for none.
                if !TITLES_DUE.load(Ordering::Acquire) && asked.get().is_none_or(|at| at.elapsed() >= crate::RETITLE_AFTER) {
                    asked.set(Some(Instant::now()));
                    proxy.send(Message(id, TermEvent::Printed));
                }
            }
        };
        let exited = {
            let proxy = proxy.clone();
            move |code| proxy.send(Message(id, TermEvent::Exited(code)))
        };
        let (tx, rx) = mpsc::channel();
        let pinned = match &start {
            Start::Pinned(fd) => fd.try_clone().ok().map(Arc::new),
            _ => None,
        };
        let spawn_dir = pinned.as_ref().map(Arc::downgrade).unwrap_or_default();
        spawn_feeder(rx, Source { term: term.clone(), shared: shared.clone(), reflow: reflow.clone() }, wake, writer, exited, pinned);
        let spawn_cwd = match &start {
            Start::Spawn { cwd, .. } | Start::Restore { cwd, .. } | Start::Attach { cwd, .. } => cwd.clone(),
            Start::Pinned(_) | Start::Adopt { .. } => None,
        };
        if let Start::Attach { pid: Some(pid), .. } = &start
            && *pid > 0
        {
            shared.pid.store(*pid, Ordering::Relaxed);
        }
        match start {
            Start::Spawn { command, cwd } => link.spawn(id, tx, wire::Spawn { command, cwd, grid: grid(size, cell), restore: None }, None),
            Start::Pinned(dir) => link.spawn(id, tx, wire::Spawn { command: None, cwd: None, grid: grid(size, cell), restore: None }, Some(dir)),
            Start::Restore { cwd, from } => link.spawn(id, tx, wire::Spawn { command: None, cwd, grid: grid(size, cell), restore: Some(from) }, None),
            Start::Attach { id, .. } => link.attach(id, tx, grid(size, cell)),
            Start::Adopt { pty, pid, title, replay } => {
                link.adopt(id, tx, wire::Adopt { pid, grid: grid(size, cell), title, replay }, pty);
                // It's still our child: collect it when it exits.
                std::thread::spawn(move || {
                    let mut status = 0;
                    // SAFETY: waiting for our own child.
                    unsafe { libc::waitpid(pid, &mut status, 0) };
                });
            }
        }
        Session { id, term, link: link.clone(), input_serial: AtomicU64::new(0), pending, drawn_in, proxy, reflow, shared, size, cell, title: None, exited: None, spawn_cwd, spawn_dir }
    }

    /// What drawing the screen takes, to keep in a frame's paint.
    pub fn source(&self) -> Source {
        Source { term: self.term.clone(), shared: self.shared.clone(), reflow: self.reflow.clone() }
    }

    /// Call when handling a Wakeup, before drawing.
    pub fn woke(&self) {
        self.pending.store(false, Ordering::Release);
    }

    /// Which window draws its screen now (None: none does, a tab not
    /// shown), as that window's screens are drawn.
    pub fn drawn_in(&self, window: Option<crate::ui::WindowId>) {
        self.drawn_in.store(window.map_or(0, |w| w.0 + 1), Ordering::Release);
    }

    pub fn write(&self, bytes: impl Into<Vec<u8>>) {
        if self.exited.is_some() {
            return;
        }
        self.link.input(self.id, bytes.into());
    }

    /// Typing goes to the live screen: drop the selection and stop
    /// looking at the scrollback.
    pub fn typed(&self) {
        self.input_serial.fetch_add(1, Ordering::Relaxed);
        self.edit_grid(GridEdit::Typed);
    }

    pub fn input_serial(&self) -> u64 {
        self.input_serial.load(Ordering::Relaxed)
    }

    pub fn scroll(&self, scroll: Scroll) {
        self.edit_grid(GridEdit::Scroll(scroll));
    }

    pub fn scroll_wheel(&self, term: Option<&mut Term<Listener>>, wheel: WheelScroll) -> bool {
        if let Some(term) = term {
            self.drain_grid_edits(term);
            self.reflow.wheel(term, &self.shared, wheel)
        } else {
            self.edit_grid(GridEdit::Wheel(wheel));
            true
        }
    }

    pub fn finish_selection(&self) {
        self.edit_grid(GridEdit::FinishSelection);
    }

    pub fn input_mode(&self) -> TermMode {
        if self.reflowing() { self.shared.mode() } else { *self.term.lock().mode() }
    }

    pub fn report_focus(&self, focused: bool) {
        selected(&self.shared, if focused { TabChange::Focused } else { TabChange::Left });
        self.edit_grid(GridEdit::Focus(focused));
        if self.input_mode().contains(TermMode::FOCUS_IN_OUT) {
            self.write(if focused { b"\x1b[I".to_vec() } else { b"\x1b[O".to_vec() });
        }
    }

    fn edit_grid(&self, edit: GridEdit) {
        {
            let mut work = self.reflow.work.lock().unwrap();
            if self.reflowing() {
                match edit {
                    GridEdit::SelectAll => self.reflow.selected.store(true, Ordering::Release),
                    GridEdit::Typed | GridEdit::ClearHistory => self.reflow.selected.store(false, Ordering::Release),
                    _ => {}
                }
                work.edits.push(edit);
                return;
            }
        }
        let mut term = self.term.lock();
        self.drain_grid_edits(&mut term);
        self.reflow.apply(edit, &mut term, &self.shared);
        self.reflow.selection(&term);
    }

    pub fn drain_grid_edits(&self, term: &mut Term<Listener>) {
        if self.reflowing() {
            self.reflow.drain(term, &self.shared);
        }
    }

    pub fn resize(&mut self, size: Size, cell: (u16, u16)) {
        if size == self.size && cell == self.cell {
            return;
        }
        self.shared.set_sizes(size, cell);
        let changed = size != self.size;
        self.size = size;
        self.cell = cell;
        let mut work = self.reflow.work.lock().unwrap();
        // A cell-only change must follow any grid size the worker has
        // already taken. Otherwise its older pixels can reach termd last.
        if !changed && !self.reflowing() {
            drop(work);
            return self.link.resize(self.id, grid(size, cell));
        }
        // On the worker, which tells olo-termd once the screen has it, so
        // what the shell writes for the new size meets a screen of it.
        work.size = Some((size, grid(size, cell)));
        if self.reflow.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        drop(work);
        let (term, link, reflow, pending, proxy, id) = (self.term.clone(), self.link.clone(), self.reflow.clone(), self.pending.clone(), self.proxy.clone(), self.id);
        let shared = self.shared.clone();
        std::thread::Builder::new()
            .name("reflow".into())
            .spawn(move || {
                loop {
                    let mut term = term.lock();
                    let next = loop {
                        let mut work = reflow.work.lock().unwrap();
                        if let Some(next) = work.size.take() {
                            break Some(next);
                        }
                        if work.edits.is_empty() {
                            reflow.selection(&term);
                            reflow.busy.store(false, Ordering::Release);
                            break None;
                        }
                        drop(work);
                        reflow.drain(&mut term, &shared);
                    };
                    let Some((size, grid)) = next else { break };
                    term.resize(size);
                    shared.publish_mode(*term.mode());
                    shared.link_generation.fetch_add(1, Ordering::Relaxed);
                    reflow.drain(&mut term, &shared);
                    drop(term);
                    if reflow.work.lock().unwrap().size.is_none() {
                        link.resize(id, grid);
                    }
                }
                // Draw it.
                if !pending.swap(true, Ordering::AcqRel) {
                    proxy.send(Message(id, TermEvent::Wakeup));
                }
            })
            .expect("thread");
    }

    /// Whether the screen is being reflowed to a new size on the worker:
    /// its lock may be held for milliseconds.
    pub fn reflowing(&self) -> bool {
        self.reflow.busy.load(Ordering::Acquire)
    }

    pub(crate) fn selection_changed(&self, term: &Term<Listener>) {
        self.reflow.selection(term);
    }

    /// The current selection when available, otherwise the last known
    /// state with Select All and typing taken into account.
    pub fn has_selection(&self) -> bool {
        let Some(mut term) = self.term.try_lock_unfair() else { return self.reflow.selected.load(Ordering::Acquire) };
        self.drain_grid_edits(&mut term);
        self.reflow.selection(&term)
    }

    /// Ask can include only a selection it can read right now.
    pub fn selected_text(&self) -> Option<String> {
        let mut term = self.term.try_lock_unfair()?;
        self.drain_grid_edits(&mut term);
        term.selection_to_string()
    }

    pub fn select_all(&self) {
        self.edit_grid(GridEdit::SelectAll);
    }

    pub fn copy(&self) {
        self.edit_grid(GridEdit::Copy(self.id, self.proxy.clone()));
    }

    pub fn find(&self, search: &crate::find::Search, selected: bool) {
        self.edit_grid(GridEdit::Find { id: self.id, proxy: self.proxy.clone(), search: search.clone(), selected });
    }

    /// Forget the scrollback, here and in olo-termd.
    pub fn clear_history(&self) {
        self.edit_grid(GridEdit::ClearHistory);
        self.link.clear(self.id);
    }

    /// The window is closing: hang up the shell, as closing a terminal
    /// window does.
    pub fn hang_up(&self) {
        if self.exited.is_none() {
            self.link.close(self.id);
        }
    }

    /// The shell's directory for the saved layout and Undo Close Tab.
    /// Only an unattached tab falls back to its requested directory.
    pub fn cwd(&self) -> Option<PathBuf> {
        let shell = self.shared.shell().filter(|&p| p > 0);
        // (Its process's folder read once, for both: a window of shells
        // is walked twice a burst of output, for its agents and its
        // layout.)
        let now = shell.and_then(|_| self.shared.shell_cwd());
        // (Only a folder that can be handed on and kept: `representable`.)
        let reported = self.exited.is_none().then(|| reported_cwd(&self.shared, now.as_deref(), external_brush)).flatten();
        let now = now.filter(|p| is_live_proc_cwd(p));
        reported.or_else(|| resolve_shell_cwd(shell, self.exited.is_some(), self.spawn_cwd.as_deref(), |_| now.clone())).filter(|p| crate::said::representable(p))
    }

    /// The tab's active working directory (where Cmd+T and Cmd+N open):
    /// at the shell's prompt, where it says it is, where its process
    /// doesn't follow it (`said`: brush's stays where it started); else
    /// its foreground process group's `/proc/{fg}/cwd` when readable,
    /// falling back to its shell's `/proc/{shell}/cwd` (and to the
    /// requested spawn directory while waiting for `olo-termd` to
    /// attach). Never calls `stat(2)` on user mounts.
    pub fn foreground_cwd(&self) -> Option<PathBuf> {
        Self::active_cwd(&self.shared, self.shared.foreground(), self.exited.is_some(), self.spawn_cwd.as_deref(), external_brush)
    }

    pub fn new_shell_here(&self) -> Start {
        if let Some(dir) = self.spawn_dir.upgrade().and_then(|d| d.try_clone().ok()) {
            return Start::Pinned(dir);
        }
        let fg = self.shared.foreground();
        let cwd = Self::active_cwd(&self.shared, fg, self.exited.is_some(), self.spawn_cwd.as_deref(), external_brush);
        if self.exited.is_none()
            && (cwd.is_none() || fg != self.shared.shell())
            && let Some(dir) = fg.and_then(|pid| self.shared.pin_ambiguous_cwd(pid))
        {
            return Start::Pinned(dir);
        }
        Start::Spawn { command: None, cwd }
    }

    fn active_cwd(shared: &io::Shared, fg: Option<libc::pid_t>, exited: bool, spawn: Option<&std::path::Path>, external: fn(&io::Shared) -> bool) -> Option<PathBuf> {
        let shell = shared.shell();
        // (Read once each: the shell's folder is wanted by both.)
        let now = shell.and_then(|_| shared.shell_cwd());
        if !exited
            && shell.is_some()
            && fg == shell
            && let Some(dir) = reported_cwd(shared, now.as_deref(), external)
        {
            return Some(dir);
        }
        let now = now.filter(|p| is_live_proc_cwd(p));
        resolve_foreground_cwd(fg, shell, exited, spawn, |pid| if Some(pid) == shell { now.clone() } else { proc_cwd(pid) }).filter(|p| crate::said::representable(p))
    }

    /// Resolve a bare path away from the window and emulator loopers.
    pub(crate) fn resolve_link(&self, lookup: PathLookup) {
        self.resolve_link_with(lookup, io::Shared::foreground, external_brush);
    }

    pub(crate) fn resolve_link_with(&self, lookup: PathLookup, foreground: fn(&io::Shared) -> Option<libc::pid_t>, external: fn(&io::Shared) -> bool) {
        let shared = self.shared.clone();
        let spawn_cwd = self.spawn_cwd.clone();
        let exited = self.exited.is_some();
        let id = self.id;
        let proxy = self.proxy.clone();
        let unavailable = lookup.unavailable();
        if std::thread::Builder::new()
            .name("terminal link".into())
            .spawn(move || {
                let cwd = || Self::active_cwd(&shared, foreground(&shared), exited, spawn_cwd.as_deref(), external);
                proxy.send(Message(id, TermEvent::LinkResolved(lookup.resolve(cwd, std::path::Path::exists))));
            })
            .is_err()
        {
            self.proxy.send(Message(id, TermEvent::LinkResolved(unavailable)));
        }
    }

    /// The foreground program's name, when it isn't the shell.
    pub fn foreground(&self) -> Option<String> {
        let pgrp = self.shared.foreground()?;
        if Some(pgrp) == self.shared.shell() {
            return None;
        }
        std::fs::read_to_string(format!("/proc/{pgrp}/comm")).ok().map(|s| s.trim().to_owned())
    }

    /// Whether closing the window would kill something the user is running.
    pub fn busy(&self) -> bool {
        self.exited.is_none() && self.foreground().is_some()
    }
}

/// A screen to draw: the emulator and what goes with it (a frame's paint
/// has it, not the session).
#[derive(Clone)]
pub struct Source {
    pub term: Arc<FairMutex<Term<Listener>>>,
    pub shared: Arc<io::Shared>,
    reflow: Arc<Reflow>,
}

impl Source {
    /// See [`Session::reflowing`].
    pub fn reflowing(&self) -> bool {
        self.reflow.busy.load(Ordering::Acquire)
    }

    pub fn drain_grid_edits(&self, term: &mut Term<Listener>) {
        if self.reflowing() {
            self.reflow.drain(term, &self.shared);
        }
    }

    pub fn smooth(&self, term: &Term<Listener>) -> olo_sync::MutexGuard<'_, Smooth> {
        self.reflow.smooth(term)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        selected(&self.shared, TabChange::Left);
        // The shell stays with olo-termd unless `hang_up` said otherwise.
        self.link.forget(self.id);
    }
}

/// Feed what olo-termd sends for one shell into its emulator, until
/// the shell has gone.
fn spawn_feeder(rx: mpsc::Receiver<Chunk>, source: Source, wake: impl Fn(bool) + Send + 'static, reply: Writer, exited: impl FnOnce(Option<i32>) + Send + 'static, mut pinned: Option<Arc<OwnedFd>>) {
    std::thread::Builder::new()
        .name("shell output".into())
        .spawn(move || {
            // (What the shell prints is read into the screen here before
            // any of it is drawn: on every key's way back.)
            crate::client::echo_path();
            let term = &source.term;
            let shared = source.shared.as_ref();
            let mut feeder = io::Feeder::default();
            let mut brush = BrushCheck::default();
            let mut program = None;
            let code = loop {
                let chunk = match feeder.deadline() {
                    Some(d) => match rx.recv_timeout(d.saturating_duration_since(std::time::Instant::now())) {
                        Ok(c) => c,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            {
                                let mut term = term.lock();
                                source.drain_grid_edits(&mut term);
                                feeder.flush(&mut term, shared);
                                shared.publish_mode(*term.mode());
                                shared.link_generation.fetch_add(1, Ordering::Relaxed);
                            }
                            // (What was held is on the screen only now:
                            // what reads it looks again.)
                            brush.finish(shared);
                            printed();
                            wake(true);
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                    },
                    None => match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break None,
                    },
                };
                match chunk {
                    Chunk::Program(pid) => program = Some(pid),
                    Chunk::Attached { pid, pty, replay } => {
                        brush = BrushCheck { program: program.take() == Some(pid), ..Default::default() };
                        *shared.external_brush.lock().unwrap() = None;
                        shared.pid.store(pid, Ordering::Relaxed);
                        selected(&source.shared, TabChange::Attached);
                        *shared.pty.lock().unwrap() = pty;
                        drop(pinned.take());
                        *shared.images.lock().unwrap() = Default::default();
                        // (What it says of where it is, said again by
                        // the replay's title and its next prompt.)
                        *shared.said.lock().unwrap() = Default::default();
                        feeder = io::Feeder::default();
                        // Rebuilding the screen asks nothing of the program.
                        {
                            let mut term = term.lock();
                            source.drain_grid_edits(&mut term);
                            feeder.feed_replay(&mut term, shared, &replay, &mut Vec::new());
                            shared.publish_mode(*term.mode());
                            shared.link_generation.fetch_add(1, Ordering::Relaxed);
                        }
                        brush.finish(shared);
                        printed();
                        wake(true);
                    }
                    Chunk::Output(bytes) => {
                        let mut out = Vec::new();
                        let update = {
                            let mut term = term.lock();
                            source.drain_grid_edits(&mut term);
                            let update = feeder.feed(&mut term, shared, &bytes, &mut out);
                            shared.publish_mode(*term.mode());
                            shared.link_generation.fetch_add(1, Ordering::Relaxed);
                            match update {
                                io::Update::Metadata if source.reflowing() || shared.link_underlined.load(Ordering::Relaxed) => io::Update::Screen,
                                _ => update,
                            }
                        };
                        if !out.is_empty() {
                            reply.send(out);
                        }
                        brush.finish(shared);
                        printed();
                        if update != io::Update::Buffered {
                            wake(update == io::Update::Screen);
                        }
                    }
                    Chunk::Exited(code) => break code,
                    Chunk::Detached => break None,
                }
            };
            // The window can still ask where to open another tab or
            // record a folder for Undo. Another process can own this
            // number as soon as the old shell has been reaped.
            shared.pid.store(0, Ordering::Relaxed);
            *shared.pty.lock().unwrap() = None;
            exited(code);
        })
        .expect("shell output thread");
}

/// Doctor can install olo-brush as brush. Read the shell's own image
/// once per executable, only for a report at odds with its directory.
#[derive(Default)]
struct BrushCheck {
    program: bool,
    image: Option<(libc::pid_t, u64, u64)>,
    external: bool,
}

impl BrushCheck {
    fn finish(&mut self, shared: &io::Shared) {
        if !shared.check_brush.load(Ordering::Acquire) {
            return;
        }
        // A program started with -e can be named brush too. Its output
        // cannot establish the login shell's working folder.
        let checked = if self.program { None } else { self.identify(shared) };
        *shared.external_brush.lock().unwrap() = checked;
        shared.check_brush.store(false, Ordering::Release);
    }

    fn identify(&mut self, shared: &io::Shared) -> Option<(libc::pid_t, PathBuf)> {
        use std::{io::Read, os::unix::fs::MetadataExt};
        let cwd = shared.shell_cwd()?;
        if shared.said.lock().unwrap().followed(Some(&cwd))? == cwd {
            return None;
        }
        let pid = shared.shell()?;
        let link = format!("/proc/{pid}/exe");
        let path = crate::said::brush_executable(pid)?;
        const LIMIT: u64 = 64 << 20;
        let program = std::fs::File::open(&link).ok()?;
        let meta = program.metadata().ok()?;
        if !meta.is_file() || meta.len() > LIMIT {
            return None;
        }
        let image = (pid, meta.dev(), meta.ino());
        if self.image != Some(image) {
            self.external = !olo_complete::protocol::asks_for_hints_in(program.take(LIMIT)).ok()?;
            self.image = Some(image);
        }
        let now = std::fs::metadata(&link).ok()?;
        (self.external && shared.shell() == Some(pid) && image == (pid, now.dev(), now.ino()) && std::fs::read_link(link).ok()? == path).then_some((pid, path))
    }
}

fn external_brush(shared: &io::Shared) -> bool {
    !shared.check_brush.load(Ordering::Acquire)
        && shared.external_brush.lock().unwrap().as_ref().is_some_and(|(pid, path)| shared.shell() == Some(*pid) && std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|now| now == *path))
}

/// A background job can print a folder, exit and leave its output in
/// the PTY. Only external brush needs a report that differs from its
/// process directory. Olo's own brush changes directory at the prompt.
fn reported_cwd(shared: &io::Shared, now: Option<&std::path::Path>, external: fn(&io::Shared) -> bool) -> Option<PathBuf> {
    let dir = {
        let mut said = shared.said.lock().unwrap();
        if !said.has_word() {
            return None;
        }
        said.followed(now)?
    };
    (Some(dir.as_path()) == now || external(shared)).then_some(dir)
}

fn is_live_proc_cwd(path: &std::path::Path) -> bool {
    !path.as_os_str().is_empty() && !path.as_os_str().as_encoded_bytes().ends_with(b" (deleted)")
}

fn proc_cwd(pid: libc::pid_t) -> Option<PathBuf> {
    // Pure procfs lookup (never `stat(2)` on user mounts, which can stall the
    // UI thread on hung NFS/FUSE/SSHFS mounts). `olo-termd` validates `is_dir`
    // off the UI thread when spawning a shell.
    let path = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    is_live_proc_cwd(&path).then_some(path)
}

fn resolve_shell_cwd<F>(shell: Option<libc::pid_t>, exited: bool, spawn_cwd: Option<&std::path::Path>, mut read_dir: F) -> Option<PathBuf>
where
    F: FnMut(libc::pid_t) -> Option<PathBuf>,
{
    match shell.filter(|&p| p > 0) {
        Some(pid) => read_dir(pid),
        None if !exited => spawn_cwd.map(PathBuf::from),
        None => None,
    }
}

fn resolve_foreground_cwd<F>(foreground: Option<libc::pid_t>, shell: Option<libc::pid_t>, exited: bool, spawn_cwd: Option<&std::path::Path>, mut read_dir: F) -> Option<PathBuf>
where
    F: FnMut(libc::pid_t) -> Option<PathBuf>,
{
    let fg = foreground.filter(|&p| p > 0);
    let sh = shell.filter(|&p| p > 0);
    if fg.is_none() && sh.is_none() {
        return (!exited).then(|| spawn_cwd.map(PathBuf::from)).flatten();
    }
    if let Some(pid) = fg
        && let Some(dir) = read_dir(pid)
    {
        return Some(dir);
    }
    if let Some(pid) = sh
        && Some(pid) != fg
    {
        return read_dir(pid);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::grid::Dimensions;

    const WAKE_GUARD: Duration = Duration::from_secs(60);
    type Wakeups = mpsc::Receiver<mpsc::Sender<()>>;

    // A second wakeup is coalesced until the first has been handled. Let
    // the test process that first frame before the feeder can flush.
    fn on_wakeup(session: &Session, drawn: &Wakeups, handle: impl FnOnce()) {
        let resume = drawn.recv_timeout(WAKE_GUARD).expect("the terminal did not wake");
        session.woke();
        handle();
        resume.send(()).unwrap();
    }

    fn session_with_history() -> (Session, Link, Wakeups) {
        let (wake, drawn) = mpsc::channel();
        let proxy = Proxy::new(move |message| {
            if matches!(message.downcast::<Message>().as_deref(), Ok(Message(_, TermEvent::Wakeup))) {
                let (resume, wait) = mpsc::channel();
                if wake.send(resume).is_ok() {
                    wait.recv_timeout(WAKE_GUARD).expect("the test did not finish handling a wakeup");
                }
            }
        });
        let link = Link::test_offline();
        let session = Session::start(proxy, &link, Size { cols: 80, rows: 2 }, (8, 16), crate::colors::Scheme::light(), Start::Spawn { command: None, cwd: None });
        link.test_output(session.id, "one\r\ntwo\r\nthree");
        on_wakeup(&session, &drawn, || {});
        assert_eq!(session.term.lock().grid().history_size(), 1);
        (session, link, drawn)
    }

    #[test]
    fn title_and_folder_reports_leave_the_next_pane_wakeup_for_visible_output() {
        use alacritty_terminal::index::{Column, Line};

        let (send, events) = mpsc::channel();
        let proxy = Proxy::new(move |message| {
            if let Ok(message) = message.downcast::<Message>() {
                let _ = send.send(message.1);
            }
        });
        let (link, replies) = Link::test_recording();
        let session = Session::start(proxy, &link, Size { cols: 80, rows: 2 }, (8, 16), crate::colors::Scheme::light(), Start::Spawn { command: None, cwd: None });
        let output = |text| link.test_output(session.id, text);
        let next = || loop {
            match events.recv_timeout(WAKE_GUARD).expect("missing terminal event") {
                TermEvent::Printed => continue,
                event => break event,
            }
        };
        // Each title arrives after all notifications for earlier chunks.
        let title = |expected: &str| assert!(matches!(next(), TermEvent::Title(Some(t)) if t == expected), "expected title {expected} before the next pane wakeup");
        output(">\x1b]2;Build\x07");
        title("Build");
        assert!(matches!(next(), TermEvent::Wakeup));
        session.woke();

        output("\x1b]2;Build\x07");
        output("\x1b]0;⠋ Build\x1b\\");
        for part in ["\x1b", "]", "2", ";⠙", " Build", "\x1b", "\\", "\x1b]7;file://", "/work\x07"] {
            output(part);
        }
        output("\x1b]2;Done\x07");
        title("Build");
        title("⠋ Build");
        title("⠙ Build");
        title("Done");

        output("\x1b]2;Tests\x07X\x1b[?996n");
        output("\x1b]2;Finished\x07");
        title("Tests");
        assert!(matches!(next(), TermEvent::Wakeup));
        title("Finished");
        assert_eq!(session.term.lock().grid()[Line(0)][Column(1)].c, 'X');
        assert_eq!(replies.drain(), io::light_or_dark(false));
    }

    // A tab whose program sets no title is named after the program in front.
    // Its name has to follow while nothing draws it: behind another tab, or in
    // a window out of sight. It stayed "make" long after the build had ended.
    #[test]
    fn a_shell_nothing_draws_still_says_it_printed_but_never_floods_terminal() {
        // The first is a tab behind another. No window has the other ID, so
        // that shell's first output sends its wakeup here too.
        for window in [None, Some(crate::ui::WindowId(u64::MAX - 1))] {
            let (send, events) = mpsc::channel();
            let proxy = Proxy::new(move |message| {
                if let Ok(message) = message.downcast::<Message>() {
                    let _ = send.send(message.1);
                }
            });
            let link = Link::test_offline();
            let session = Session::start(proxy, &link, Size { cols: 80, rows: 2 }, (8, 16), crate::colors::Scheme::light(), Start::Spawn { command: None, cwd: None });
            session.drawn_in(window);
            link.test_output(session.id, "Compiling");
            assert!(matches!(events.recv_timeout(WAKE_GUARD), Ok(TermEvent::Wakeup)));

            // Nothing draws it, so `woke()` is never called. Another test in
            // this process can have a look due already. Clear that each time.
            let print = |text| {
                TITLES_DUE.store(false, Ordering::Release);
                link.test_output(session.id, text);
            };
            let began = Instant::now();
            loop {
                print("Finished");
                match events.recv_timeout(Duration::from_millis(200)) {
                    Ok(TermEvent::Printed) => break,
                    Ok(_) => panic!("the shell asked to be drawn again before its first drawing"),
                    Err(_) => assert!(began.elapsed() < WAKE_GUARD, "Terminal never heard that the shell printed"),
                }
            }

            // Nothing takes these messages, as when Terminal is busy. The
            // title arrives after every message the flood sent.
            (0..1000).for_each(|_| print("Finished\r\n"));
            print("\x1b]2;Done\x07");
            let next = || events.recv_timeout(WAKE_GUARD).expect("the title never arrived");
            let more = std::iter::repeat_with(next).take_while(|event| !matches!(event, TermEvent::Title(_))).count();
            let took = began.elapsed();
            assert!(more as u128 <= took.as_millis() / crate::RETITLE_AFTER.as_millis(), "{more} more messages for Terminal in {took:?}");
        }
    }

    #[test]
    fn scrollbar_scroll_runs_after_an_older_deferred_keyboard_scroll() {
        let (session, _, _) = session_with_history();
        // The looper can acquire the grid after a resize is reserved
        // but before the worker acquires it.
        session.reflow.busy.store(true, Ordering::Release);
        session.scroll(Scroll::Top);
        assert!(crate::view::scrollbar_scroll(&session.source(), 1.0));
        let mut term = session.term.lock();
        session.reflow.drain(&mut term, &session.shared);
        assert_eq!(term.grid().display_offset(), 0);
    }

    #[test]
    fn terminal_fix1_selection_reads_observe_older_typing_during_reflow() {
        use alacritty_terminal::{
            index::{Column, Line, Point, Side},
            selection::{Selection, SelectionType},
        };

        let (session, _, _) = session_with_history();
        let mut selection = Selection::new(SelectionType::Simple, Point::new(Line(0), Column(0)), Side::Left);
        selection.update(Point::new(Line(0), Column(2)), Side::Right);
        session.term.lock().selection = Some(selection.clone());
        assert_eq!(session.selected_text().as_deref(), Some("two"));
        session.reflow.busy.store(true, Ordering::Release);
        session.typed();
        let has_selection = session.has_selection();
        session.term.lock().selection = Some(selection);
        session.typed();
        let selected = session.selected_text();
        assert_eq!((has_selection, selected), (false, None), "typing left stale text available to Copy or Find Selection");
    }

    #[test]
    fn terminal_fix1_shell_output_observes_deferred_keyboard_edits() {
        let (session, link, drawn) = session_with_history();
        session.reflow.busy.store(true, Ordering::Release);
        session.scroll(Scroll::Top);
        link.test_output(session.id, "\x1b[?1049h\x1b[?1049l");
        on_wakeup(&session, &drawn, || {});
        let term = session.term.lock();
        assert_eq!(term.grid().display_offset(), 1, "alternate screen ran ahead of the earlier keyboard scroll");
    }

    #[test]
    fn terminal_fix1_synchronized_output_flush_observes_deferred_keyboard_edits() {
        let (session, link, drawn) = session_with_history();
        session.reflow.busy.store(true, Ordering::Release);
        // The visible prefix wakes the test after the feeder buffered the
        // alternate-screen switch. Its timeout flushes the switch later.
        link.test_output(session.id, "!\x1b[?2026h\x1b[?1049h\x1b[?1049l");
        on_wakeup(&session, &drawn, || session.scroll(Scroll::Top));
        on_wakeup(&session, &drawn, || {});
        let term = session.term.lock();
        assert_eq!(term.grid().display_offset(), 1, "synchronized output ran ahead of the earlier keyboard scroll");
    }

    #[test]
    fn a_finished_background_job_cannot_choose_the_next_tabs_folder() {
        check_shell_folder(FixtureShell::Ordinary);
    }

    #[test]
    fn a_copy_of_olo_brush_ignores_a_background_folder_before_its_first_cd() {
        // Another test forking during the copy can inherit a writable
        // descriptor and prevent Linux from executing the new image.
        if olo_kit::lint::own_program(std::thread::current().name().unwrap()).is_some() {
            return;
        }
        check_shell_folder(FixtureShell::ExternalBrush);
        check_shell_folder(FixtureShell::OloBrush);
    }

    enum FixtureShell {
        Ordinary,
        ExternalBrush,
        OloBrush,
    }

    fn check_shell_folder(shell: FixtureShell) {
        use std::{
            fs::File,
            io::{Read, Write},
            os::fd::AsRawFd,
            path::Path,
        };

        struct Reap(libc::pid_t);
        impl Drop for Reap {
            fn drop(&mut self) {
                // SAFETY: only the child we started, never reaped elsewhere.
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                    libc::waitpid(self.0, std::ptr::null_mut(), 0);
                }
            }
        }

        let root = crate::test_dir::create(Path::new("/var/tmp"), "terminal-writer-", 8);
        std::fs::create_dir(root.path().join("job")).unwrap();
        let mut program = PathBuf::from("/bin/sh");
        if !matches!(shell, FixtureShell::Ordinary) {
            // Doctor installs Olo's shell under the same name as external brush.
            let copy = root.path().join("brush");
            std::fs::copy(&program, &copy).unwrap();
            if matches!(shell, FixtureShell::OloBrush) {
                File::options().append(true).open(&copy).unwrap().write_all(olo_complete::protocol::HINTER_MARK).unwrap();
            }
            program = copy;
        }
        let launch_dir = if matches!(shell, FixtureShell::ExternalBrush) {
            let dir = root.path().join("launch");
            std::fs::create_dir(&dir).unwrap();
            dir
        } else {
            root.path().to_owned()
        };
        let (script, expected) = if matches!(shell, FixtureShell::ExternalBrush) {
            // Its own prompt reports the new folder without changing the process directory.
            let prompt = r#"printf '\033]7;file://%s/job\007!' "$HOME"; read -r line"#;
            (format!("{prompt}; cd \"$HOME\" && {prompt}"), root.path().join("job"))
        } else {
            (r#"(cd job && printf '\033]7;file://%s\007' "$PWD") & wait; printf '!'; read -r line"#.to_owned(), root.path().to_owned())
        };
        let command = [program.to_str().unwrap().to_owned(), "-c".to_owned(), script];
        let size = WindowSize { num_cols: 80, num_lines: 24, cell_width: 8, cell_height: 16 };
        let env = [("HOME".into(), root.path().to_str().unwrap().to_owned())];
        let prompt = |master: &mut File, pid: libc::pid_t| {
            let mut output = Vec::new();
            // The parent prints ! after reaping the writer. Delay feeding
            // the emulator until the writer has gone and the parent is idle.
            let deadline = Instant::now() + WAKE_GUARD;
            while !output.ends_with(b"\x07!") {
                let left = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
                let mut fd = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: the PTY master stays open for this call.
                assert_eq!(unsafe { libc::poll(&mut fd, 1, left) }, 1, "the test shell did not finish the job");
                let mut buf = [0; 256];
                let n = master.read(&mut buf).unwrap_or_else(|error| {
                    // SAFETY: Inspect only our child's status. Reap still owns the wait.
                    let status = unsafe {
                        let mut info: libc::siginfo_t = std::mem::zeroed();
                        libc::waitid(libc::P_PID, pid as _, &mut info, libc::WEXITED | libc::WNOWAIT | libc::WNOHANG);
                        info.si_status()
                    };
                    panic!("{} failed before its prompt ({error}, child status {status})", program.display());
                });
                assert!(n > 0 && output.len() + n <= 4096);
                output.extend_from_slice(&buf[..n]);
            }
            output
        };
        let launch = || {
            let pty = crate::pty::Pty::spawn(Some(&command), Some(&launch_dir), None, size, &env).unwrap();
            let child = Reap(pty.pid);
            let mut master = File::from(pty.master);
            let output = prompt(&mut master, pty.pid);
            (child, master, output)
        };
        let (child, mut master, output) = launch();
        let start = Start::Attach { id: 1, pid: Some(child.0), cwd: None };
        let link = Link::test_offline();
        let (wake, drawn) = mpsc::channel();
        let proxy = Proxy::new(move |message| {
            if matches!(message.downcast::<Message>().as_deref(), Ok(Message(_, TermEvent::Wakeup))) {
                let _ = wake.send(());
            }
        });
        let session = Session::start(proxy, &link, Size { cols: 80, rows: 24 }, (8, 16), crate::colors::Scheme::light(), start);
        *session.shared.pty.lock().unwrap() = Some(master.try_clone().unwrap().into());
        assert!(session.shared.shell_in_front());
        link.test_output(session.id, std::str::from_utf8(&output).unwrap());
        drawn.recv_timeout(WAKE_GUARD).expect("the folder report reached the terminal");
        let Start::Spawn { cwd, .. } = session.new_shell_here() else { panic!("expected a new shell") };
        assert_eq!(cwd.as_deref(), Some(expected.as_path()), "{}", program.display());
        assert_eq!(session.cwd(), cwd);

        // A replay has to identify its own shell too. Replace an external
        // brush at the same path with the copy Doctor would have installed.
        if matches!(shell, FixtureShell::ExternalBrush) {
            // An explicit command with the same executable and the same
            // report cannot redirect New Tab, on reattach or on later output.
            session.woke();
            link.test_program(session.id, child.0);
            link.test_attached(session.id, child.0, master.try_clone().unwrap().into(), output.clone());
            drawn.recv_timeout(WAKE_GUARD).expect("attached to a command");
            assert_eq!(session.cwd().as_deref(), Some(launch_dir.as_path()));
            session.woke();
            link.test_output(session.id, std::str::from_utf8(&output).unwrap());
            drawn.recv_timeout(WAKE_GUARD).expect("command output");
            assert!(matches!(session.new_shell_here(), Start::Spawn { cwd: here, .. } if here.as_deref() == Some(launch_dir.as_path())));

            // A fresh shell attachment must not inherit the command marker.
            session.woke();
            link.test_attached(session.id, child.0, master.try_clone().unwrap().into(), output.clone());
            drawn.recv_timeout(WAKE_GUARD).expect("attached to the shell");
            assert_eq!(session.foreground_cwd(), cwd);

            // A rename leaves the process in the same folder. The new tab
            // follows the command folder, even after someone reuses the name.
            let moved = root.path().join("moved");
            std::fs::rename(&launch_dir, &moved).unwrap();
            std::fs::create_dir(&launch_dir).unwrap();
            assert!(matches!(session.new_shell_here(), Start::Spawn { cwd: here, .. } if here == cwd));
            session.woke();
            link.test_output(session.id, &format!("\x1b]7;file://{}\x07!", launch_dir.display()));
            drawn.recv_timeout(WAKE_GUARD).expect("stale folder report");
            assert_eq!(session.foreground_cwd(), Some(moved.clone()));
            session.woke();
            link.test_output(session.id, std::str::from_utf8(&output).unwrap());
            drawn.recv_timeout(WAKE_GUARD).expect("fresh folder report");
            assert_eq!(session.cwd(), cwd);
            std::fs::remove_dir(&launch_dir).unwrap();
            std::fs::rename(&moved, &launch_dir).unwrap();
            assert_eq!(session.foreground_cwd(), cwd);
            // External brush keeps its process in the launch folder. Removing
            // that folder and resetting the title must not lose its OSC 7.
            std::fs::remove_dir(&launch_dir).unwrap();
            std::fs::create_dir(&launch_dir).unwrap();
            session.woke();
            link.test_output(session.id, "\x1b]2;\x07!");
            drawn.recv_timeout(WAKE_GUARD).expect("title reset");
            assert!(matches!(session.new_shell_here(), Start::Spawn { cwd: here, .. } if here == cwd));
            session.woke();
            link.test_attached(session.id, child.0, master.try_clone().unwrap().into(), output.clone());
            drawn.recv_timeout(WAKE_GUARD).expect("external brush replay");
            assert_eq!(session.cwd(), cwd);
            // A real cd changes the directory object. The very same report
            // must now give way to the shell's process directory.
            master.write_all(b"\n").unwrap();
            let next = prompt(&mut master, child.0);
            session.woke();
            link.test_output(session.id, std::str::from_utf8(&next).unwrap());
            drawn.recv_timeout(WAKE_GUARD).expect("prompt after cd");
            assert_eq!(session.foreground_cwd().as_deref(), Some(root.path()));
            session.woke();
            std::fs::remove_file(&program).unwrap();
            std::fs::copy("/bin/sh", &program).unwrap();
            File::options().append(true).open(&program).unwrap().write_all(olo_complete::protocol::HINTER_MARK).unwrap();
            // Pty::spawn returns at fork. Wait for the replacement image
            // to run before replaying the previous folder.
            let (replacement, master, _) = launch();
            link.test_attached(session.id, replacement.0, master.into(), output);
            drawn.recv_timeout(WAKE_GUARD).expect("Olo brush replay");
            assert_eq!(session.cwd().as_deref(), Some(launch_dir.as_path()));
            assert_eq!(session.foreground_cwd().as_deref(), Some(launch_dir.as_path()));
        }
    }

    #[test]
    fn closing_a_shell_cannot_save_a_reused_process_directory_for_undo() {
        let (closed, notice) = mpsc::channel();
        let proxy = olo_kit_base::Proxy::new(move |message| {
            if let Ok(event) = message.downcast::<Message>()
                && let TermEvent::Exited(code) = event.1
            {
                let _ = closed.send(code);
            }
        });
        let link = Link::test_offline();
        // Keep the number valid even after the shell goes away, as it
        // would be if another program got the same PID.
        let attach = Start::Attach { id: 17, pid: Some(std::process::id() as libc::pid_t), cwd: None };
        let mut session = Session::start(proxy, &link, Size { cols: 80, rows: 4 }, (8, 16), crate::colors::Scheme::light(), attach);
        assert_eq!(session.cwd(), Some(std::env::current_dir().unwrap()));
        link.forget(session.id);
        let status = notice.recv_timeout(WAKE_GUARD).expect("no shell exit");
        // The window may still be handling a New Tab when it hears
        // about the exit. Then it asks for the old folder for Undo.
        let next = session.new_shell_here();
        session.exited = Some(status);
        assert!(session.cwd().is_none());
        assert!(session.foreground_cwd().is_none());
        assert!(matches!(next, Start::Spawn { cwd: None, .. }));
    }

    #[test]
    fn foreground_cwd_prefers_foreground_and_falls_back_to_shell() {
        let mut probed = Vec::new();
        let dir = resolve_foreground_cwd(Some(200), Some(100), false, None, |pid| {
            probed.push(pid);
            match pid {
                200 => Some(PathBuf::from("/work/subshell")),
                100 => Some(PathBuf::from("/work")),
                _ => None,
            }
        });
        assert_eq!(dir, Some(PathBuf::from("/work/subshell")));
        assert_eq!(probed, [200]);

        // Unreadable or deleted foreground cwd falls back to shell cwd.
        let mut probed = Vec::new();
        let dir = resolve_foreground_cwd(Some(200), Some(100), false, None, |pid| {
            probed.push(pid);
            match pid {
                100 => Some(PathBuf::from("/work")),
                _ => None,
            }
        });
        assert_eq!(dir, Some(PathBuf::from("/work")));
        assert_eq!(probed, [200, 100]);

        // Same pid as foreground and shell is only probed once.
        let mut probed = Vec::new();
        let dir = resolve_foreground_cwd(Some(100), Some(100), false, None, |pid| {
            probed.push(pid);
            None
        });
        assert_eq!(dir, None);
        assert_eq!(probed, [100]);

        // Missing or non-positive pids with no spawn_cwd return None cleanly.
        assert_eq!(resolve_foreground_cwd(None, None, false, None, |_| Some(PathBuf::from("/x"))), None);
        assert_eq!(resolve_foreground_cwd(Some(0), Some(-1), false, None, |_| Some(PathBuf::from("/x"))), None);
    }

    #[test]
    fn shell_cwd_stays_on_shell_while_foreground_cwd_tracks_foreground() {
        let read = |pid: libc::pid_t| match pid {
            200 => Some(PathBuf::from("/scratch")),
            100 => Some(PathBuf::from("/work")),
            _ => None,
        };
        // Persistence / Undo uses shell cwd; Cmd+T / folder UI uses foreground-first cwd.
        assert_eq!(resolve_shell_cwd(Some(100), false, None, read), Some(PathBuf::from("/work")));
        assert_eq!(resolve_foreground_cwd(Some(200), Some(100), false, None, read), Some(PathBuf::from("/scratch")));
    }

    #[test]
    fn rapid_double_cmd_t_keeps_spawn_cwd_until_termd_attaches() {
        let shared = io::Shared::new((8, 16), Size { cols: 80, rows: 24 }, crate::colors::Scheme::light());
        let spawn = PathBuf::from("/work/project");
        // Before Chunk::Attached arrives, pid == 0 and pty == None: both accessors
        // return the requested spawn_cwd so a second rapid Cmd+T inherits it.
        assert_eq!(shared.shell(), None);
        assert_eq!(shared.foreground(), None);
        assert_eq!(resolve_foreground_cwd(shared.foreground(), shared.shell(), false, Some(&spawn), proc_cwd), Some(spawn.clone()));
        assert_eq!(resolve_shell_cwd(shared.shell(), false, Some(&spawn), proc_cwd), Some(spawn.clone()));
        // If the session already exited before attach, don't return stale spawn_cwd.
        assert_eq!(resolve_foreground_cwd(shared.foreground(), shared.shell(), true, Some(&spawn), proc_cwd), None);

        // Once termd attaches and supplies a live shell PID, live /proc wins
        // (and spawn_cwd is no longer used even if the live lookup later returns None).
        let me = std::process::id() as libc::pid_t;
        shared.pid.store(me, Ordering::Relaxed);
        let expected = std::env::current_dir().ok();
        assert_eq!(resolve_foreground_cwd(shared.foreground(), shared.shell(), false, Some(&spawn), proc_cwd), expected);
        assert_eq!(resolve_shell_cwd(shared.shell(), false, Some(&spawn), proc_cwd), expected);
        assert_eq!(resolve_foreground_cwd(shared.foreground(), shared.shell(), false, Some(&spawn), |_| None), None);
    }

    #[test]
    fn reattached_tab_preserves_saved_cwd_or_known_pid_before_chunk_attached() {
        let saved = PathBuf::from("/work/restored");
        // Case 1: reattached tab knows its saved cwd before Chunk::Attached (pid not yet stored).
        let shared = io::Shared::new((8, 16), Size { cols: 80, rows: 24 }, crate::colors::Scheme::light());
        assert_eq!(resolve_foreground_cwd(shared.foreground(), shared.shell(), false, Some(&saved), proc_cwd), Some(saved.clone()));
        assert_eq!(resolve_shell_cwd(shared.shell(), false, Some(&saved), proc_cwd), Some(saved.clone()));

        // Case 2: reattached tab was seeded with ShellInfo::pid before Chunk::Attached arrives.
        let me = std::process::id() as libc::pid_t;
        shared.pid.store(me, Ordering::Relaxed);
        let live = std::env::current_dir().ok();
        assert_eq!(resolve_foreground_cwd(shared.foreground(), shared.shell(), false, Some(&saved), proc_cwd), live);
        assert_eq!(resolve_shell_cwd(shared.shell(), false, Some(&saved), proc_cwd), live);
    }

    #[test]
    fn proc_cwd_reads_live_process_and_rejects_deleted_without_stat() {
        let me = std::process::id() as libc::pid_t;
        let expected = std::env::current_dir().ok();
        assert_eq!(proc_cwd(me), expected);
        // Missing /proc entry returns None without failing.
        assert_eq!(proc_cwd(i32::MAX), None);
        // Kernel-marked unlinked directories are rejected without calling stat(2).
        assert!(is_live_proc_cwd(std::path::Path::new("/var/tmp/nonexistent-without-stat")));
        assert!(!is_live_proc_cwd(std::path::Path::new("/var/tmp/gone (deleted)")));
        assert!(!is_live_proc_cwd(std::path::Path::new("")));
    }
}
