//! The control and data streams keep running while the server answers
//! a key, a size change or the final checks for Insert Prompt.

use super::{
    Choice, Event, Input, OFFLINE, Size, State, Terminal, Worker,
    attach::{self, Data, Screen},
    local::{self, Connected, Target},
    prompt::{self, Editor},
};
use anyhow::{Context, Result, bail, ensure};
use olo_rex_client::{ConnectedClient, ControlEvent, ControlEventEnvelope, DATA_TERMINAL_SUBPROTOCOL, SessionView, TerminalDataStream};
use std::{mem, sync::atomic::Ordering, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, sleep_until, timeout},
};

const TAKEN: &str = "Another Rex client took this tab. Choose Switch… and then Resume.";
const REPLACED: &str = "The program in this tab changed. Choose an agent again.";
const EXITED: &str = "The agent exited. Choose another agent.";
const UNCONFIRMED: &str = "The terminal didn’t confirm the paste. Choose Switch… and then Resume. Check the prompt before pasting again.";
const SHARED: &str = "Check Keep It Going and Auto Approve in Rex before pasting.";
const QUIET: Duration = Duration::from_millis(100);
const ANSWER: Duration = Duration::from_secs(2);

#[derive(Default, Debug, PartialEq, Eq)]
enum Placement {
    #[default]
    Available,
    Inserted,
    Editing,
    Returned,
}

impl Placement {
    fn returned(&mut self) {
        match self {
            Self::Inserted => *self = Self::Returned,
            Self::Editing => *self = Self::Available,
            _ => {}
        }
    }

    // The server may acknowledge a paste before the agent draws it.
    // An unchanged empty field is still the one the person just used.
    fn observe(&mut self, editor: Editor) -> bool {
        match (&*self, editor) {
            (Self::Available, _) => {}
            (Self::Returned, Editor::Draft) => *self = Self::Available,
            (_, Editor::Draft) => *self = Self::Editing,
            (_, Editor::Working) | (Self::Editing, Editor::Empty) => *self = Self::Available,
            _ => {}
        }
        *self == Self::Available && editor == Editor::Empty
    }

    fn message(&self, editor: Editor) -> &'static str {
        match (self, editor) {
            (Self::Inserted | Self::Editing, Editor::Empty | Editor::Draft) => "Prompt inserted. Press Return in the terminal to send it.",
            (Self::Returned, Editor::Empty) => "Waiting for the agent’s prompt…",
            _ => editor.message(),
        }
    }
}

fn owns(view: &SessionView, session: &str, window: &str, block: &str, client: &str) -> bool {
    !client.is_empty() && view.session_id == session && view.find_block(block).is_some_and(|(w, _, b)| w.window_id == window && b.owner.as_deref() == Some(client))
}

struct Attached {
    owner: String,
    seq: u64,
    data: Data,
    screen: Screen,
}

async fn attach(conn: &Connected) -> Result<Attached> {
    let ctrl = &conn.control;
    let t = &conn.target;
    let (sid, bid) = (&t.session_id, &t.block_id);
    // local::connect attached this client before checking the foreground.
    let owner = conn.client_id.clone();
    ensure!(!owner.is_empty() && ctrl.client_id().is_none_or(|id| id == owner), OFFLINE);
    let socket = conn.stream().await?;
    let ticket = ctrl.data_connect(sid, bid, "terminal", DATA_TERMINAL_SUBPROTOCOL).await.context(OFFLINE)?;
    let mut data = TerminalDataStream::connect_hello(socket, "localhost", &ticket.payload.ticket).await.context(OFFLINE)?;
    let screen = Screen::first(&mut data).await?;
    ensure!(conn.current().await, REPLACED);
    // This is the only ownership request. If a desktop takes the pane
    // later, its dimensions stand until the person chooses Resume.
    ctrl.session_own_block(sid, bid).await.context(TAKEN)?;
    let view = ctrl.session_view(sid).await.context(OFFLINE)?;
    ensure!(owns(&view.payload, sid, &t.window_id, bid, &owner), TAKEN);
    Ok(Attached { owner, seq: view.seq, data, screen })
}

impl Worker {
    pub(super) fn run(mut self, choice: Choice, mut stop: oneshot::Receiver<()>) {
        let result = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt.block_on(self.serve(choice, &mut stop)),
            Err(_) => Err(anyhow::anyhow!("Couldn’t start the terminal worker.")),
        };
        self.state.attached.store(false, Ordering::Release);
        if !self.state.closed.swap(true, Ordering::AcqRel)
            && let Err(error) = result
        {
            let reason = if self.state.pasting.load(Ordering::Acquire) { UNCONFIRMED.into() } else { error.to_string() };
            (self.emit)(Event::Closed(reason));
        }
    }

    fn tell(&self, event: Event) -> Result<()> {
        ensure!(!self.state.closed.load(Ordering::Acquire) && (self.emit)(event), OFFLINE);
        Ok(())
    }

    async fn serve(&mut self, choice: Choice, stop: &mut oneshot::Receiver<()>) -> Result<()> {
        let mut conn = tokio::select! {
            biased;
            _ = &mut *stop => return Ok(()),
            connection = local::connect(choice) => connection?,
        };
        let mut events = mem::replace(&mut conn.events, mpsc::unbounded_channel().1);
        let mut active = None;
        let result = tokio::select! {
            biased;
            _ = &mut *stop => Ok(()),
            result = async {
                // Remember the exact running tab for Resume even if its
                // data stream disconnects before the first screen arrives.
                self.tell(Event::Connected(conn.target.clone()))?;
                let attached = active.insert(timeout(Duration::from_secs(12), attach(&conn)).await.context("The terminal didn’t open in time. Choose Switch… and then Resume.")??);
                let terminal = attached.screen.terminal.clone();
                self.state.attached.store(true, Ordering::Release);
                self.state.invalidate();
                self.tell(Event::Display(terminal.clone()))?;
                let state = self.state.clone();
                let emit = self.emit.clone();
                tokio::select! {
                    biased;
                    _ = conn.control.disconnected() => Err(anyhow::anyhow!(OFFLINE)),
                    result = monitor(&conn.target, &attached.owner, attached.seq, &mut events, &state) => result,
                    result = output(&mut attached.data, &mut attached.screen, &state, &emit) => result,
                    result = self.commands(&conn, &attached.owner, &terminal) => result,
                }
            } => result,
        };
        self.state.attached.store(false, Ordering::Release);
        // Detach our client only. The server keeps the tab, process and
        // scrollback. A newer owner must retain its own size claim.
        if let Some(attached) = active {
            let _ = timeout(Duration::from_millis(250), attached.data.close_clean()).await;
        }
        let _ = timeout(Duration::from_millis(250), conn.control.session_detach(&conn.target.session_id)).await;
        conn.control.close();
        let _ = timeout(Duration::from_millis(250), conn.control.disconnected()).await;
        result
    }

    async fn commands(&mut self, conn: &Connected, owner: &str, term: &Terminal) -> Result<()> {
        let mut due = Instant::now() + QUIET;
        let mut dirty = true;
        let mut last = None;
        let mut placement = Placement::Available;
        loop {
            tokio::select! {
                next = self.input.recv() => {
                    let Some(command) = next else { return Ok(()) };
                    match command {
                        Input::Place { text, revision } => {
                            // A different owner or foreground ends this stream.
                            // A busy or edited prompt can be tried again by hand.
                            let encoded = prompt::bracketed(&text)?;
                            let available = check(conn, owner).await?;
                            let editor = prompt::inspect(term, conn.target.harness);
                            if available == Insert::CopyOnly {
                                self.refuse_paste(SHARED.into())?;
                                last = None;
                            } else if available != Insert::Ready || !self.state.unchanged(revision) {
                                self.refuse_paste(prompt::CHANGED.into())?;
                            } else if editor != Editor::Empty {
                                self.refuse_paste(editor.message().into())?;
                            } else {
                                self.write_paste(conn, &encoded).await?;
                                placement = Placement::Inserted;
                                last = None;
                                self.tell(Event::Placed)?;
                            }
                        }
                        other => {
                            verify_target(conn, owner).await?;
                            let plain_return = other.plain_return();
                            self.type_input(conn, term, other).await?;
                            if plain_return && matches!(placement, Placement::Inserted | Placement::Editing) {
                                placement.returned();
                                self.status(&mut last, "Checking the agent’s prompt.", false)?;
                            }
                        }
                    }
                    self.state.invalidate();
                }
                changed = self.size.changed() => {
                    changed.context(OFFLINE)?;
                    let requested = *self.size.borrow_and_update();
                    if let Some(size) = requested {
                        resize(conn, size).await?;
                        self.state.invalidate();
                    }
                }
                _ = self.state.changed.notified() => {
                    dirty = true;
                    due = Instant::now() + QUIET;
                    if last.is_some_and(|(_, ready)| ready) {
                        self.status(&mut last, "Checking the agent’s prompt.", false)?;
                    }
                }
                _ = sleep_until(due), if dirty => {
                    dirty = false;
                    let revision = self.state.revision.load(Ordering::Acquire);
                    let editor = prompt::inspect(term, conn.target.harness);
                    let (message, ready) = if placement.observe(editor) {
                        match check(conn, owner).await? {
                            Insert::Ready => (editor.message(), true),
                            Insert::CopyOnly => (SHARED, false),
                            Insert::Busy => (Editor::Unknown.message(), false),
                        }
                    } else {
                        verify_target(conn, owner).await?;
                        (placement.message(editor), false)
                    };
                    if self.state.unchanged(revision) && self.input.is_empty() {
                        self.state.ready.store(if ready { revision } else { 0 }, Ordering::Release);
                        self.status(&mut last, message, ready)?;
                    }
                }
            }
        }
    }

    fn status(&self, last: &mut Option<(&'static str, bool)>, message: &'static str, ready: bool) -> Result<()> {
        if last.replace((message, ready)) != Some((message, ready)) {
            self.tell(Event::Status { message: message.into(), ready })?;
        }
        Ok(())
    }

    pub(super) fn refuse_paste(&mut self, reason: String) -> Result<()> {
        // A Return typed behind a refused paste could submit a different draft.
        for _ in 0..self.input.len() {
            let _ = self.input.try_recv();
        }
        self.tell(Event::Error(reason))
    }

    async fn type_input(&mut self, conn: &Connected, term: &Terminal, command: Input) -> Result<()> {
        let t = &conn.target;
        let (sid, bid) = (&t.session_id, &t.block_id);
        let send = async {
            ensure!(!self.state.closed.load(Ordering::Acquire), OFFLINE);
            match command {
                Input::Text { data, .. } => {
                    conn.control.terminal_write(sid, bid, &data).await.context(OFFLINE)?;
                }
                Input::Key(key) => {
                    conn.control.client_key(sid, Some(bid), &key, None).await.context(OFFLINE)?;
                }
                Input::Paste(text) => {
                    let encoded = prompt::bracketed(&text);
                    let enabled = term.lock().unwrap_or_else(|e| e.into_inner()).bracketed_paste_mode();
                    let (Ok(encoded), true) = (encoded, enabled) else {
                        return self.refuse_paste("This terminal can’t accept that paste.".into());
                    };
                    self.write_paste(conn, &encoded).await?;
                }
                Input::Place { .. } => unreachable!(),
            }
            Ok(())
        };
        timeout(ANSWER, send).await.context(OFFLINE)?
    }

    async fn write_paste(&self, conn: &Connected, encoded: &str) -> Result<()> {
        let t = &conn.target;
        ensure!(!self.state.closed.load(Ordering::Acquire), OFFLINE);
        let answer = conn.control.send_terminal_write(&t.session_id, &t.block_id, encoded).context(OFFLINE)?;
        self.state.pasting.store(true, Ordering::Release);
        timeout(ANSWER, answer).await.context(UNCONFIRMED)?.context(UNCONFIRMED)?;
        self.state.pasting.store(false, Ordering::Release);
        Ok(())
    }
}

// A program can give another process the foreground without printing
// anything. Check on input even if the screen and event stream are quiet.
async fn verify_target(conn: &Connected, owner: &str) -> Result<()> {
    let ctrl = &conn.control;
    let t = &conn.target;
    let (sid, bid) = (&t.session_id, &t.block_id);
    let read = async { tokio::try_join!(ctrl.session_view(sid), ctrl.terminal_process(sid, bid)) };
    let (view, process) = timeout(Duration::from_secs(1), read).await.context(OFFLINE)?.context(OFFLINE)?;
    ensure!(owns(&view.payload, sid, &t.window_id, bid, owner), TAKEN);
    ensure!(process.payload.foreground.as_ref().is_some_and(|fg| t.matches(fg)) && t.unmanaged(), REPLACED);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Insert {
    Ready,
    Busy,
    CopyOnly,
}

// Owning the grid only controls its size. A desktop following this
// session can still send Return through Keep It Going or Auto Approve.
// Rex keeps those settings in the desktop process.
fn can_insert(clients: &[ConnectedClient], session: &str, owner: &str) -> bool {
    let mut found = false;
    for client in clients {
        let sessions = client.session_ids.as_deref();
        if client.client_id == owner {
            if found || owner.is_empty() || !sessions.is_some_and(|ids| ids.iter().any(|id| id == session)) {
                return false;
            }
            found = true;
            continue;
        }
        if sessions.is_some_and(|ids| ids.iter().all(|id| !id.is_empty() && id != session)) {
            continue;
        }
        let Some(info) = &client.info else { return false };
        let name = info.name.as_deref().unwrap_or_default().trim();
        if client.client_id.is_empty() || !matches!(info.kind.as_deref(), Some("cli" | "other" | "service" | "test")) || name.is_empty() || name.eq_ignore_ascii_case("Olo Rex") {
            return false;
        }
    }
    found
}

async fn check(conn: &Connected, owner: &str) -> Result<Insert> {
    let ctrl = &conn.control;
    let (sid, bid) = (&conn.target.session_id, &conn.target.block_id);
    let read = async {
        let (_, mode, status) =
            tokio::try_join!(verify_target(conn, owner), async { ctrl.terminal_input_mode(sid, bid).await.context(OFFLINE) }, async { ctrl.terminal_program_status(sid, bid).await.context(OFFLINE) })?;
        Ok::<_, anyhow::Error>((mode, status))
    };
    let (mode, status) = timeout(Duration::from_secs(1), read).await.context(OFFLINE)??;
    if !prompt::responsive(&mode.payload, &status.payload) {
        return Ok(Insert::Busy);
    }
    // Read the list again on the click. An older server may omit a
    // client's sessions or decline the request. Typing still works.
    let clients = timeout(Duration::from_millis(500), ctrl.client_list()).await;
    Ok(match clients {
        Ok(Ok(list)) if can_insert(&list.payload, sid, owner) => Insert::Ready,
        _ => Insert::CopyOnly,
    })
}

async fn resize(conn: &Connected, (cols, rows, cw, ch): Size) -> Result<()> {
    let t = &conn.target;
    let change = conn.control.terminal_resize(&t.session_id, &t.block_id, cols, rows, u16::try_from(cw).ok(), u16::try_from(ch).ok());
    timeout(ANSWER, change).await.context(OFFLINE)?.context(OFFLINE)?;
    Ok(())
}

async fn output(data: &mut Data, screen: &mut Screen, state: &State, emit: &super::Emit) -> Result<()> {
    loop {
        let bytes = attach::next(data).await?;
        state.invalidate();
        screen.write(&bytes)?;
        if !state.paint.swap(true, Ordering::AcqRel) {
            ensure!(emit(Event::Changed), OFFLINE);
        }
    }
}

async fn monitor(t: &Target, owner: &str, initial_seq: u64, events: &mut mpsc::UnboundedReceiver<ControlEventEnvelope>, state: &State) -> Result<()> {
    while let Some(envelope) = events.recv().await {
        if envelope.seq != 0 && envelope.seq <= initial_seq {
            continue;
        }
        match envelope.event {
            ControlEvent::SessionDestroyed { session_id } if session_id == t.session_id => bail!(EXITED),
            ControlEvent::SessionClientConnected { session_id, client_id } | ControlEvent::SessionClientDisconnected { session_id, client_id } if session_id == t.session_id && client_id != owner => {
                state.invalidate();
            }
            ControlEvent::WindowClosed { session_id, window_id } if session_id == t.session_id && window_id == t.window_id => bail!(EXITED),
            ControlEvent::BlockClosed { session_id, block_id, .. } if session_id == t.session_id && block_id == t.block_id => bail!(EXITED),
            ControlEvent::BlockOwnerChanged { session_id, block_id, owner: now } if session_id == t.session_id && block_id == t.block_id => {
                ensure!(now.as_deref() == Some(owner), TAKEN);
            }
            ControlEvent::BlockEvent { session_id, block_id, name, payload, .. } if session_id == t.session_id && block_id == t.block_id => {
                if name == "process_changed"
                    && let Some(fg) = payload.get("foreground")
                {
                    ensure!(fg.get("pid").and_then(|pid| pid.as_u64()) == Some(u64::from(t.pid)), REPLACED);
                }
                if matches!(name.as_str(), "process_changed" | "program_status_changed" | "program_status_removed" | "input_mode_changed") {
                    state.invalidate();
                }
            }
            ControlEvent::EventDropped { session_id, block_id, .. } if session_id.as_ref().is_none_or(|s| s == &t.session_id) && block_id.as_ref().is_none_or(|b| b == &t.block_id) => bail!(OFFLINE),
            _ => {}
        }
    }
    bail!(OFFLINE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_rex_client::{BlockInfo, ClientIdentity, LayerView, WindowView};

    fn our_client() -> ConnectedClient {
        ConnectedClient {
            client_id: "ours".into(),
            info: Some(ClientIdentity { kind: Some("other".into()), name: Some("otalk".into()), ..Default::default() }),
            session_ids: Some(vec!["s".into()]),
            ..Default::default()
        }
    }

    #[test]
    fn a_desktop_following_the_session_can_submit_an_unsent_draft() {
        let mut clients = vec![our_client()];
        assert!(can_insert(&clients, "s", "ours"));
        clients.push(ConnectedClient { client_id: "desktop".into(), info: Some(ClientIdentity::olo_rex(None)), session_ids: Some(vec!["another".into(), "s".into()]), ..Default::default() });
        assert!(!can_insert(&clients, "s", "ours"));
        clients[1].session_ids = None;
        assert!(!can_insert(&clients, "s", "ours"));
        clients[1].session_ids = Some(vec!["another".into()]);
        assert!(can_insert(&clients, "s", "ours"));
        clients[1].session_ids = Some(vec!["s".into()]);
        clients[1].info = Some(ClientIdentity::a_test());
        assert!(can_insert(&clients, "s", "ours"));
    }

    #[test]
    fn incomplete_client_lists_keep_insert_prompt_disabled() {
        assert!(!can_insert(&[], "s", "ours"));
        let mut clients = [our_client(), ConnectedClient { client_id: "peer".into(), ..Default::default() }];
        assert!(!can_insert(&clients, "s", "ours"));
        clients[1].session_ids = Some(vec!["s".into()]);
        assert!(!can_insert(&clients, "s", "ours"));
        clients[1].info = Some(ClientIdentity { name: Some("Olo Rex".into()), ..Default::default() });
        assert!(!can_insert(&clients, "s", "ours"));
        clients[1].info = Some(ClientIdentity { kind: Some("other".into()), ..Default::default() });
        assert!(!can_insert(&clients, "s", "ours"));
        clients[1].info = Some(ClientIdentity::a_test());
        clients[0].session_ids = None;
        assert!(!can_insert(&clients, "s", "ours"));
        assert!(!can_insert(&clients, "s", "missing"));
    }

    #[test]
    fn the_original_empty_screen_cannot_receive_a_second_paste() {
        let mut turn = Placement::Inserted;
        assert!(!turn.observe(Editor::Empty));
        assert!(!turn.observe(Editor::Unknown));
        assert!(!turn.observe(Editor::Draft));
        assert!(!turn.observe(Editor::Draft));
        assert!(turn.observe(Editor::Empty));
        turn = Placement::Inserted;
        assert!(!turn.observe(Editor::Working));
        assert!(!turn.observe(Editor::Question));
        assert!(turn.observe(Editor::Empty));
    }

    #[test]
    fn return_retires_the_instruction_without_treating_a_draft_as_sent() {
        for shown in [false, true] {
            let mut turn = Placement::Inserted;
            if shown {
                assert!(!turn.observe(Editor::Draft));
            }
            assert!(turn.message(Editor::Draft).contains("Press Return"));
            turn.returned();
            if !shown {
                assert!(!turn.observe(Editor::Empty));
                assert!(!turn.message(Editor::Empty).contains("Press Return"));
            }
            assert!(!turn.observe(Editor::Draft));
            assert_eq!(turn.message(Editor::Draft), Editor::Draft.message());
            assert!(turn.observe(Editor::Empty));
        }
        assert!(!Input::Text { data: "\r".into(), plain_return: false }.plain_return());
        assert!(Input::Text { data: "\r".into(), plain_return: true }.plain_return());
        let mut key =
            olo_rex_client::KeyEvent { key: "enter".into(), mods: String::new(), consumed_mods: String::new(), text: String::new(), unshifted_codepoint: 0, composing: false, action: "press".into() };
        assert!(Input::Key(key.clone()).plain_return());
        key.mods = "shift".into();
        assert!(!Input::Key(key).plain_return());
    }

    #[test]
    fn only_our_claim_on_the_selected_tab_can_enable_placement() {
        let block = BlockInfo { block_id: "b".into(), owner: Some("otalk".into()), ..Default::default() };
        let layer = LayerView { blocks: vec![block], ..Default::default() };
        let window = WindowView { window_id: "w".into(), layers: vec![layer], ..Default::default() };
        let mut view = SessionView { session_id: "s".into(), windows: vec![window], ..Default::default() };
        assert!(owns(&view, "s", "w", "b", "otalk"));
        assert!(!owns(&view, "s", "w2", "b", "otalk"));
        assert!(!owns(&view, "other", "w", "b", "otalk"));
        assert!(!owns(&view, "s", "w", "sibling", "otalk"));
        view.windows[0].layers[0].blocks[0].owner = Some("rex".into());
        assert!(!owns(&view, "s", "w", "b", "otalk"));
        view.windows[0].layers[0].blocks[0].owner = None;
        assert!(!owns(&view, "s", "w", "b", "otalk"));
    }

    fn target() -> Target {
        serde_json::from_value(serde_json::json!({
            "session_id": "s", "window_id": "w", "block_id": "b", "harness": "Codex",
            "pid": 17, "start_ticks": 8, "image": vec![0u8;32], "server": vec![0u8;32],
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn session_membership_changes_retire_only_the_affected_prompt() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for session in ["another", "s"] {
            let connected = ControlEvent::SessionClientConnected { session_id: session.into(), client_id: "desktop".into() };
            let disconnected = ControlEvent::SessionClientDisconnected { session_id: session.into(), client_id: "desktop".into() };
            for event in [connected, disconnected] {
                tx.send(ControlEventEnvelope { seq: 0, event }).unwrap();
            }
        }
        drop(tx);
        let state = State::default();
        state.invalidate();
        state.ready.store(1, Ordering::Release);
        let result = monitor(&target(), "ours", 0, &mut rx, &state).await;
        assert_eq!(result.unwrap_err().to_string(), OFFLINE);
        assert_eq!(state.revision.load(Ordering::Acquire), 3);
        assert!(state.take_ready().is_err());
    }

    #[tokio::test]
    async fn a_new_owner_or_replacement_process_stops_input() {
        let target = target();
        let changed = || ControlEvent::BlockOwnerChanged { session_id: "s".into(), block_id: "b".into(), owner: Some("desktop".into()) };
        let process = ControlEvent::BlockEvent {
            session_id: "s".into(),
            block_id: "b".into(),
            creator_name: "com.superlogical.terminal".into(),
            name: "process_changed".into(),
            payload: serde_json::json!({"foreground":{"pid":34}}),
        };
        for (event, reason) in [(changed(), TAKEN), (process, REPLACED)] {
            let (tx, mut rx) = mpsc::unbounded_channel();
            tx.send(ControlEventEnvelope { seq: 4, event: changed() }).unwrap();
            tx.send(ControlEventEnvelope { seq: 6, event }).unwrap();
            drop(tx);
            let result = monitor(&target, "ours", 5, &mut rx, &State::default()).await;
            assert_eq!(result.unwrap_err().to_string(), reason);
            assert!(rx.is_empty());
        }
    }
}
