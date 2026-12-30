//! The window against a host whose agent replies: the terminal's size as replies come, the
//! messages read, answered and kept through a reload, an answer whose agent has left or that
//! wasn't sent, small windows, an older host, Activity's conversations and Fleet's lines.

use std::collections::HashSet;
use std::sync::{Mutex, mpsc};

use olo_armada_proto::activity::{ActivityDetail, ActivityItem, ActivityKind, ActivityPage, ActivityTarget, ActivityWording};
use olo_armada_proto::files::PastedFile;
use olo_armada_proto::replies::Party;
use olo_armada_proto::{AgentState, AuthLevel, DaemonStatus, DeliveryStatus, EventKind, SendReceipt, UserIdentity};
use olo_kit::{Point, WindowHandle, WindowOptions};
use olo_kit_base::commands::UiNode;
use olo_rex_vt::GhosttyTerminal;

use super::*;
use crate::activity_tab::tests::item;
use crate::attachments::{AttachFor, AttachMsg};
use crate::config::{ClientConfig, LocalUserConfig};
use crate::message_row::MessageMsg;
use crate::projects::test_host::{WAIT, ask, project, serve, status};
use crate::test_dir::TestDir;

/// What the host has, what it was told seen, how many conversations a page of its has (none:
/// all), whether it can't read them, whether it takes no message, and the code it refuses to
/// take a file away with (none: it does; an empty one: it says it did, and lists it still).
#[derive(Default)]
struct Kept {
    messages: Vec<ThreadMessage>,
    seen: HashSet<u64>,
    page: Option<usize>,
    broken: bool,
    full: bool,
    holds_files: Option<&'static str>,
}

impl Kept {
    /// The messages as zoe is told them.
    fn told(&self) -> Vec<ThreadMessage> {
        let new = |m: &ThreadMessage| !m.from.is_person() && m.to.name() == "zoe" && m.seq.is_some_and(|seq| !self.seen.contains(&seq));
        self.messages.iter().map(|m| ThreadMessage { new: new(m), ..m.clone() }).collect()
    }

    /// A page of those of agent `handle`, older than conversation `before`.
    fn page(&self, handle: &str, before: Option<&str>) -> AgentMessages {
        let mut messages: Vec<_> = self.told().into_iter().filter(|m| (m.from.name() == handle || m.to.name() == handle) && before.is_none_or(|before| m.thread.as_str() < before)).collect();
        let conversations: Vec<String> = messages.chunk_by(|a, b| a.thread == b.thread).map(|c| c[0].thread.clone()).collect();
        let over = conversations.len().saturating_sub(self.page.unwrap_or(usize::MAX));
        messages.retain(|m| !conversations[..over].contains(&m.thread));
        AgentMessages { messages, more: over > 0 }
    }

    /// The replies new to zoe, by the agent that wrote them.
    fn replies_new(&self) -> Vec<RepliesNew> {
        let mut new: Vec<RepliesNew> = Vec::new();
        for m in self.told().iter().rev().filter(|m| m.new) {
            match new.iter_mut().find(|n| n.handle == m.from.name()) {
                Some(of) => of.seqs.extend(m.seq),
                None => new.push(RepliesNew { handle: m.from.name().into(), seqs: m.seq.into_iter().collect() }),
            }
        }
        new
    }

    /// Activity's rows of them, the newest first.
    fn items(&self) -> Vec<ActivityItem> {
        let row = |m: &ThreadMessage| {
            let (seq, agent, text) = (m.seq?, !m.from.is_person(), m.text.clone());
            let (from, to) = (m.from.name().to_owned(), m.to.name().to_owned());
            let handle = if agent { from.clone() } else { to.clone() };
            let wording = if m.reply_to.is_some() { ActivityWording::Replied { to, text } } else { ActivityWording::Message { handle: to, text } };
            Some(ActivityItem {
                kind: if agent { ActivityKind::Message } else { ActivityKind::People },
                by: agent.then(|| from.clone()),
                person: (!agent).then_some(from),
                seen: !agent || self.seen.contains(&seq),
                line: m.text.clone(),
                wording: Some(Box::new(wording)),
                target: ActivityTarget::Agent { handle },
                message: Some(m.id.clone()),
                ..item(seq)
            })
        };
        self.messages.iter().rev().filter_map(row).collect()
    }
}

fn has(node: &UiNode, words: &str) -> bool {
    node.value.as_deref().is_some_and(|value| value.contains(words))
}

fn person(name: &str) -> Party {
    Party::Person { name: name.into(), known_by: None }
}

fn agent_party(handle: &str) -> Party {
    Party::Agent { tree: "site".into(), handle: handle.into() }
}

/// Message `n` to or from b-api, in conversation `thread`: a reply where `reply_to` names one.
fn message(n: u64, thread: u64, reply_to: Option<u64>, from: Party, to: Party, text: &str) -> ThreadMessage {
    let id = |n: u64| format!("m-{n}");
    let state = matches!(to, Party::Agent { .. }).then_some(ReceiptState::Delivered);
    ThreadMessage {
        id: id(n),
        thread: id(thread),
        reply_to: reply_to.map(id),
        from,
        to,
        relayed_from: None,
        text: text.into(),
        files: Vec::new(),
        at: n as i64 * 60_000,
        seq: Some(n),
        last_words: false,
        new: false,
        state,
        state_at: None,
        from_gone: false,
        to_gone: false,
    }
}

fn agent(handle: &str) -> AgentView {
    serde_json::from_value(
        serde_json::json!({ "agent_id": format!("id-{handle}"), "handle": handle, "tree_id": "site", "cli": CliKind::Claude, "cwd": "/home/zoe/src/site", "state": AgentState::Idle, "updated_at": 0 }),
    )
    .unwrap()
}

struct Desk {
    window: WindowHandle<ArmadaApp>,
    kept: Arc<Mutex<Kept>>,
    asked: mpsc::Receiver<Request>,
    seen: Vec<Request>,
    conn: Arc<ArmadaConn>,
    pushed: u64,
    _dir: TestDir,
}

/// zoe's window, `height` tall, on a host with `messages` whose agents reply, or an older one.
fn desk(name: &str, height: f32, messages: Vec<ThreadMessage>, replies: bool) -> Desk {
    desk_at(name, (1060.0, height), "b-api", messages, replies)
}

/// The same of any size, at the page of agent `handle`.
fn desk_at(name: &str, size: (f32, f32), handle: &'static str, messages: Vec<ThreadMessage>, replies: bool) -> Desk {
    let dir = TestDir::new(name);
    let sock = dir.join("d.sock");
    let kept = Arc::new(Mutex::new(Kept { messages, ..Default::default() }));
    let host = kept.clone();
    let asked = serve(&sock, move |req| {
        let mut kept = host.lock().unwrap();
        Ok(match req {
            Request::PtyAttach { .. } => {
                let mut term = GhosttyTerminal::new(140, 50).unwrap();
                term.vt_write(b"at work");
                ResponseData::PtyAttached { pty_id: "p1".into(), snapshot: term.encode_snapshot().unwrap(), cols: 140, rows: 50, seq: Some(1), ended: false }
            }
            Request::AgentMessages { .. } if kept.broken => return Err(("io".into(), "the disk is full".into())),
            Request::AgentMessages { handle, before, .. } => ResponseData::AgentMessages(kept.page(handle, before.as_deref())),
            Request::ActivityList { .. } => {
                let (items, replies_new) = (kept.items(), kept.replies_new());
                let newest = items.iter().map(|i| i.seq).max().unwrap_or_default();
                ResponseData::Activity(ActivityPage {
                    total: items.len() as u32,
                    unseen: items.iter().filter(|i| !i.seen).count() as u32,
                    items,
                    marked: true,
                    newest,
                    replies_new,
                    ..Default::default()
                })
            }
            Request::ActivityDetail { seq, .. } => {
                let mut thread = kept.told();
                let of = thread.iter().find(|m| m.seq == Some(*seq)).map(|m| m.thread.clone());
                thread.retain(|m| Some(&m.thread) == of.as_ref());
                ResponseData::ActivityDetail(ActivityDetail { body: "whole".into(), thread, ..Default::default() })
            }
            Request::ActivityMark { seqs, seen: Some(true), .. } => {
                kept.seen.extend(seqs);
                ResponseData::Ok
            }
            Request::Send { .. } if kept.full => return Err(("io".into(), "the disk is full".into())),
            Request::PastedRemove { names, .. } if kept.holds_files == Some("") => {
                ResponseData::Pasted { files: names.iter().map(|name| PastedFile { name: name.clone(), size: 3, at_ms: 0 }).collect(), retention_days: 30 }
            }
            Request::PastedRemove { .. } if let Some(code) = kept.holds_files => return Err((code.into(), "it can’t".into())),
            Request::Send { selector, .. } => ResponseData::Receipts(vec![SendReceipt::new(&selector.handles[0], DeliveryStatus::Delivered, "m-sent")]),
            _ => ResponseData::Ok,
        })
    });
    let user = UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
    let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Default::default(), wait: WAIT });
    let window = window(None, conn.clone(), size, handle, replies);
    Desk { window, kept, asked, seen: Vec::new(), conn, pushed: 1, _dir: dir }
}

fn window(saved: Option<SavedWindowState>, conn: Arc<ArmadaConn>, (width, height): (f32, f32), handle: &'static str, replies: bool) -> WindowHandle<ArmadaApp> {
    let user = LocalUserConfig { handle: "zoe".into(), email: String::new(), display_name: "zoe".into() };
    let config = ClientConfig { hosts: Vec::new(), active_host_id: None, user, ..Default::default() };
    let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", width, height), move |cx| ArmadaApp::with_config(saved, config, cx));
    ask(&window, move |app, cx| {
        (app.connecting, app.conn) = (false, Some(conn));
        app.status = Some(DaemonStatus { replies, activity: true, activity_detail: true, message_files: true, sent_about: true, ..status(true) });
        (app.active_tree, app.activity.tree_id) = (Some("site".into()), Some("site".into()));
        let mut project = project("site", "Site", 2);
        project.owner_role_handle = Some("lead".into());
        app.trees = vec![project];
        app.agents = vec![agent("lead"), agent(handle)];
        app.selected_agent = Some(handle.into());
        app.tab = MainTab::Agent;
        app.sync_terminal_for_selected(cx);
        cx.invalidate();
    });
    let told = ServerPush::DeliveriesUpdated { tree_id: "site".into(), items: Vec::new() };
    ask(&window, move |app, cx| app.message(Msg::Push(Box::new(told)), cx));
    window
}

impl Desk {
    fn nodes(&self) -> Vec<UiNode> {
        ask(&self.window, |_, _| ());
        olo_kit::lint::nodes(&self.window)
    }

    /// The first thing drawn of which `is` holds, once there is one. (Each turn waits for the
    /// window to have drawn. The guard ends a broken test.)
    fn shows(&self, what: &str, is: impl Fn(&UiNode) -> bool) -> UiNode {
        let end = std::time::Instant::now() + WAIT;
        loop {
            let nodes = self.nodes();
            if let Some(node) = nodes.iter().find(|n| is(n)) {
                return node.clone();
            }
            assert!(std::time::Instant::now() < end, "{what} never showed: {:?}", nodes.iter().map(|n| (&n.role, &n.name, &n.value)).collect::<Vec<_>>());
        }
    }

    fn named(&self, role: &str, name: &str) -> UiNode {
        self.shows(name, |n| n.role == role && n.name.as_deref() == Some(name))
    }

    fn there(&self, role: &str, name: &str) -> bool {
        self.nodes().iter().any(|n| n.role == role && n.name.as_deref() == Some(name))
    }

    /// The line, closed, saying `words`.
    fn line(&self, words: &str) -> UiNode {
        self.shows(words, |n| n.role == "Button" && n.checked == Some(false) && n.name.as_deref() == Some(words))
    }

    fn button(&self, at: Point<Pixels>, down: bool, clicks: usize) {
        ask(&self.window, move |_, cx| cx.headless_clicks(at, MouseButton::Left, down, Default::default(), clicks)).recv_timeout(WAIT).expect("the window takes the button");
    }

    fn click(&self, on: &UiNode) {
        let at = point(px(on.x + on.width.min(200.0) / 2.0), px(on.y + on.height / 2.0));
        ask(&self.window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).expect("the window takes the move");
        self.button(at, true, 1);
        self.button(at, false, 1);
    }

    /// The message that says `text` double-clicked: Reply.
    fn reply_to(&self, text: &str) {
        let row = self.shows(text, |n| n.role == "ListItem" && !n.offscreen && n.name.as_deref() == Some(text));
        let at = point(px(row.x + 80.0), px(row.y + 8.0));
        for clicks in [1, 2] {
            self.button(at, true, clicks);
            self.button(at, false, clicks);
        }
    }

    /// `text` written in bar `from`, in place of what is there, the keyboard in its field.
    fn write(&self, from: MessageFrom, text: &'static str) {
        ask(&self.window, move |app, cx| {
            let field = &app.message_row(from).field;
            field.update(cx, |f, cx| f.set_text(text, cx));
            field.focus(cx);
            app.message(Msg::Message(MessageMsg::Typed(from)), cx);
        });
    }

    fn send(&self, from: MessageFrom) {
        ask(&self.window, move |app, cx| app.message(Msg::Message(MessageMsg::Send(from)), cx));
    }

    /// A file dropped on bar `from`.
    fn attach(&self, from: MessageFrom) {
        let file = self._dir.join("fees.csv");
        std::fs::write(&file, "2.4").unwrap();
        ask(&self.window, move |app, cx| app.message(Msg::Attach(AttachMsg::Dropped(AttachFor::Bar(from), vec![file])), cx));
    }

    /// What bar `from` holds: its words, and how many files.
    fn bar(&self, from: MessageFrom) -> (String, usize) {
        ask(&self.window, move |app, cx| (app.message_row(from).field.read(cx).text().to_owned(), app.message_attached(from).files().len()))
    }

    /// The status line.
    fn said(&self) -> String {
        ask(&self.window, |app, _| app.toast.clone().map(|(said, _)| said).unwrap_or_default())
    }

    /// To whom message `text` went, and what it answers, once the host was asked to send it.
    fn sent(&mut self, text: &str) -> (Vec<String>, Option<String>) {
        self.asked(text, |r| if let Request::Send { selector, text: sent, reply_to, .. } = r { (sent == text).then(|| (selector.handles.clone(), reply_to.clone())) } else { None })
    }

    /// fees.csv chosen in the panel opened for bar `from`'s draft of `key`.
    fn choose(&self, from: MessageFrom, key: String) {
        let file = self._dir.join("fees.csv");
        std::fs::write(&file, "2.4").unwrap();
        ask(&self.window, move |app, cx| app.message(Msg::Attach(AttachMsg::Chosen(AttachFor::Bar(from), key, vec![file])), cx));
    }

    /// Status shown, b-api's entry selected there: its bar writes to b-api.
    fn on_status(&self) {
        ask(&self.window, |app, cx| {
            let entry = serde_json::json!({ "id": "e-api", "tree_id": "site", "section": "doing", "text": "e-api", "owner": "b-api", "updated_by": "b-api", "updated_at": 1 });
            app.board = vec![serde_json::from_value(entry).unwrap()];
            (app.tab, app.board_pane.view) = (MainTab::Board, crate::board::BoardView::List);
            app.selected_board_entries = vec!["e-api".into()];
            cx.invalidate();
        });
    }

    /// Nothing selected on Status: its bar writes to the lead.
    fn to_lead(&self) {
        ask(&self.window, |app, cx| {
            app.selected_board_entries.clear();
            cx.invalidate();
        });
        assert_eq!(ask(&self.window, |app, _| app.message_row(MessageFrom::Status).named.clone().unwrap().handle), "lead");
    }

    /// Paste chosen in bar `from`, the program that copied yet to answer: what answers for it.
    fn pasting(&self, from: MessageFrom) -> impl FnOnce(Option<&'static str>) + use<> {
        let take = ask(&self.window, move |app, cx| app.text_pasting(from, cx).unwrap());
        let window = self.window.clone();
        move |text| {
            take(text.map(|text| olo_kit::ClipboardItem::new_string(text.into())));
            ask(&window, |_, _| ());
        }
    }

    /// b-api removed from the project, and the window told.
    fn removed(&self) {
        let gone = ServerPush::AgentRemoved { tree_id: "site".into(), agent_id: "id-b-api".into(), handle: "b-api".into() };
        ask(&self.window, move |app, cx| app.message(Msg::Push(Box::new(gone)), cx));
    }

    /// After [`Self::removed`], a new agent made in b-api's name, and its page opened.
    fn made_again(&self) {
        let another = AgentView { agent_id: "id-another".into(), ..agent("b-api") };
        ask(&self.window, move |app, cx| {
            app.message(Msg::Push(Box::new(ServerPush::AgentUpdated(another))), cx);
            app.selected_agent = Some("b-api".into());
            app.sync_terminal_for_selected(cx);
            cx.invalidate();
        });
        assert_eq!(ask(&self.window, |app, _| app.message_row(MessageFrom::Agent).named.clone().unwrap().agent_id), "id-another");
    }

    /// Another agent has b-api's name: the window is told of the removal and of the new one,
    /// or only finds it in the next list.
    fn another(&self, told_of_it: bool) {
        let another = || AgentView { agent_id: "id-another".into(), ..agent("b-api") };
        ask(&self.window, move |app, cx| {
            if told_of_it {
                let gone = ServerPush::AgentRemoved { tree_id: "site".into(), agent_id: "id-b-api".into(), handle: "b-api".into() };
                app.message(Msg::Push(Box::new(gone)), cx);
                app.message(Msg::Push(Box::new(ServerPush::AgentUpdated(another()))), cx);
                app.selected_agent = Some("b-api".into());
                cx.invalidate();
            } else {
                let from = Arc::downgrade(app.conn.as_ref().unwrap());
                let list = ActionRefresh::Agents { tree_id: "site".into(), project_gen: app.project_generation, asked: u64::MAX, agents: vec![agent("lead"), another()] };
                app.message(Msg::ActionRefreshed(from, Box::new(list)), cx);
            }
        });
    }

    fn key(&self, key: &'static str) {
        ask(&self.window, move |_, cx| cx.headless_key(key)).recv_timeout(WAIT).expect("the window takes the key");
        ask(&self.window, |_, _| ());
    }

    /// The agent's reply, or a person's message, reaches the host, which tells the window.
    fn comes(&self, message: ThreadMessage) {
        self.kept.lock().unwrap().messages.push(message);
        self.told();
    }

    /// The host tells the window that the agent's messages changed.
    fn told(&self) {
        for told in [ServerPush::MessagesChanged { tree_id: "site".into(), handle: "b-api".into() }, ServerPush::DeliveriesUpdated { tree_id: "site".into(), items: Vec::new() }] {
            ask(&self.window, move |app, cx| app.message(Msg::Push(Box::new(told)), cx));
        }
    }

    /// The first request of which `is` holds, once the host was asked it.
    fn asked<R>(&mut self, what: &str, is: impl Fn(&Request) -> Option<R>) -> R {
        loop {
            if let Some(found) = self.seen.iter().find_map(&is) {
                return found;
            }
            self.seen.push(self.asked.recv_timeout(WAIT).unwrap_or_else(|_| panic!("the host was never asked {what}")));
        }
    }

    /// Every size the terminal's host was asked for, once they are `n`, the last one given.
    fn sizes(&mut self, n: usize) -> Vec<(u16, u16)> {
        let sizes = |seen: &[Request]| seen.iter().filter_map(|r| if let Request::PtyResize { cols, rows, .. } = r { Some((*cols, *rows)) } else { None }).collect::<Vec<_>>();
        while sizes(&self.seen).len() < n {
            self.seen.push(self.asked.recv_timeout(WAIT).unwrap_or_else(|_| panic!("size {n} was never asked of the host")));
        }
        self.seen.extend(self.asked.try_iter());
        let all = sizes(&self.seen);
        self.pushed += 1;
        let (seq, (cols, rows)) = (self.pushed, *all.last().unwrap());
        let told = ServerPush::PtyResized { tree_id: "site".into(), handle: "b-api".into(), pty_id: "p1".into(), seq, cols, rows };
        ask(&self.window, move |app, cx| app.message(Msg::Push(Box::new(told)), cx));
        all
    }

    /// How many sizes the window has asked for: none is on its way as it has drawn.
    fn resized(&self) -> u64 {
        ask(&self.window, |_, _| ());
        ask(&self.window, |app, _| app.resize_asks)
    }
}

/// The line has its place before a word is written, so a reply that comes leaves the
/// terminal's size alone, the messages closed or open. Opening them, letting go of their
/// divider and closing them each ask for one size. (The fault: a program that draws its
/// whole screen again, its last lines lost, at each reply.)
#[test]
fn a_reply_never_sizes_the_terminal() {
    let _lint = olo_kit::lint::Lint::new();
    let mut desk = desk("replies-size", 720.0, Vec::new(), true);
    let first = desk.sizes(1)[0];
    desk.line("b-api’s replies show here.");
    desk.comes(message(1, 1, None, person("zoe"), agent_party("b-api"), "Is the refund page done?"));
    desk.comes(message(2, 1, Some(1), agent_party("b-api"), person("zoe"), "All but its last line."));
    let line = desk.shows("the reply on the line, new", |n| n.checked == Some(false) && n.name.as_deref() == Some("All but its last line.") && has(n, "1 new"));
    assert_eq!(desk.resized(), 1, "a reply sized the terminal under the closed messages");

    desk.click(&line);
    let opened = desk.sizes(2)[1];
    assert!(opened.0 == first.0 && opened.1 < first.1 && opened.1 >= TERMINAL_ROWS, "open, the messages left a terminal of {opened:?}, from {first:?}");
    desk.comes(message(3, 1, Some(1), agent_party("b-api"), person("zoe"), "Now its last line too."));
    desk.shows("the second reply", |n| n.role == "ListItem" && n.name.as_deref() == Some("Now its last line too."));
    assert_eq!(desk.resized(), 2, "a reply sized the terminal over the open messages");

    let grip = desk.named("Splitter", "Messages");
    let (x, y) = (grip.x + grip.width / 2.0, grip.y + grip.height / 2.0);
    desk.button(point(px(x), px(y)), true, 1);
    for by in [20.0, 45.0, 70.0] {
        ask(&desk.window, move |_, cx| cx.headless_move(point(px(x), px(y - by)), Some(MouseButton::Left), Default::default())).recv_timeout(WAIT).expect("the window takes the drag");
    }
    assert_eq!(desk.resized(), 2, "the divider sized the terminal before it was let go");
    desk.button(point(px(x), px(y - 70.0)), false, 1);
    let dragged = desk.sizes(3)[2];
    assert!(dragged.1 < opened.1, "the messages made taller left the terminal's rows as they were");

    desk.click(&desk.named("Button", "Messages"));
    assert_eq!(desk.sizes(4), [first, opened, dragged, first]);
    desk.window.close();
}

/// Where the messages and eight rows of the terminal don't both fit, the messages open in the
/// terminal's place, and it has the size it had when they go. Where not even the line fits,
/// the agent's head has the count, which opens them. (The fault: in a quarter of a small
/// screen, a terminal of two rows, or replies nobody is told of.)
#[test]
fn a_small_window_gives_the_messages_the_terminals_place() {
    let _lint = olo_kit::lint::Lint::new();
    let messages = || vec![message(1, 1, None, person("zoe"), agent_party("b-api"), "Is the refund page done?"), message(2, 1, Some(1), agent_party("b-api"), person("zoe"), "It is.")];
    let mut desk_ = desk("replies-small", 400.0, messages(), true);
    desk_.sizes(1);
    desk_.click(&desk_.line("It is."));
    desk_.shows("the reply", |n| n.role == "ListItem" && n.name.as_deref() == Some("It is."));
    assert!(!desk_.nodes().iter().any(|n| n.role == "Terminal"), "the terminal is still there under the messages");
    desk_.click(&desk_.named("Button", "Messages"));
    desk_.shows("the terminal", |n| n.role == "Terminal");
    assert_eq!(desk_.resized(), 1, "the messages in its place sized the terminal");
    desk_.window.close();

    let desk = desk("replies-least", crate::MIN_HEIGHT, messages(), true);
    let count = desk.shows("the count at the head", |n| n.name.as_deref() == Some("1 new reply"));
    assert!(!desk.nodes().iter().any(|n| n.role == "Button" && n.checked == Some(false) && n.name.as_deref() == Some("It is.")), "the line is there with no room for it");
    desk.click(&count);
    desk.shows("the reply", |n| n.role == "ListItem" && n.name.as_deref() == Some("It is."));
    desk.window.close();
}

/// The count at the head of an agent with a long name takes its room from the name, in a
/// short, narrow window too. (The fault: it took it from the state, and “Idle” was cut to “…”.)
#[test]
fn the_count_at_the_head_leaves_the_state_whole() {
    let _lint = olo_kit::lint::Lint::new();
    let handle = "b-refund-emails-and-receipts";
    let idle = |width: f32| {
        let messages = vec![message(1, 1, None, person("zoe"), agent_party(handle), "Is it done?"), message(2, 1, Some(1), agent_party(handle), person("zoe"), "It is.")];
        let desk = desk_at("replies-head", (width, crate::MIN_HEIGHT), handle, messages, true);
        desk.shows("the count at the head", |n| n.name.as_deref() == Some("1 new reply"));
        let drawn = desk.named("Label", "Idle").width;
        desk.window.close();
        drawn
    };
    let whole = idle(640.0);
    for width in [420.0, 560.0] {
        let drawn = idle(width);
        assert!(drawn > whole - 0.5, "“Idle” is {drawn} of its {whole} points in a window {width} wide");
    }
}

/// A reply opened is drawn with its list, its code and its links, the rest of a long one
/// asked for. Seen, the host is told of that reply, and of no other. Answered by a double
/// click, the bar says what it answers and sends which message that is. All of it, the open
/// messages too, comes back with the window. (Faults: marks for words, a count that never
/// goes, an answer that begins a new conversation, a reply half written lost to an upgrade.)
/// Escape lets the answer go only from a bar with no words and no files. (Fault: a key pressed
/// for something else in the middle of a reply, which then went as a message of its own.)
#[test]
fn a_reply_is_read_answered_and_kept_through_a_reload() {
    let _lint = olo_kit::lint::Lint::new();
    let long = (1..=30).map(|n| format!("- step {n}")).collect::<Vec<_>>().join("\n");
    let list = "Two are left in `fees.rs`:\n\n- the *receipt*\n- the help page\n\nMore at https://example.com/fees now.";
    let mut desk = desk(
        "replies-read",
        1100.0,
        vec![
            message(1, 1, None, person("sam"), agent_party("b-api"), "What is left?"),
            message(2, 1, Some(1), agent_party("b-api"), person("sam"), &long),
            message(3, 3, None, person("zoe"), agent_party("b-api"), "Which fees are left?"),
            message(4, 3, Some(3), agent_party("b-api"), person("zoe"), list),
        ],
        true,
    );
    desk.click(&desk.line("Two are left in fees.rs: the *receipt* · the help page · More at https://example.com/fees now."));
    desk.shows("the reply, new", |n| n.role == "ListItem" && n.name.as_deref() == Some(list) && has(n, "b-api, agent, ") && has(n, ", new, reply to zoe"));
    desk.named("Link", "https://example.com/fees");
    // (Seen once its window is the one in use.)
    ask(&desk.window, |_, cx| cx.headless_active(true));
    let seen = desk.asked("to mark the reply seen", |r| if let Request::ActivityMark { seqs, seen: Some(true), .. } = r { Some(seqs.clone()) } else { None });
    assert_eq!(seen, [4], "what was marked seen isn't the one reply to zoe");

    // (Sam's is over it, its end folded away.)
    let well = desk.named("List", "Messages");
    let in_well = |n: &UiNode| n.y >= well.y && n.y + n.height <= well.y + well.height;
    let of_long = |n: &UiNode| n.role == "ListItem" && n.name.as_deref() == Some(long.as_str());
    desk.key("home");
    let folded = desk.shows("the long reply", |n| of_long(n) && in_well(n)).height;
    desk.click(&desk.shows("the rest of it", |n| n.role == "Button" && n.name.as_deref() == Some("Show 18 More Lines") && in_well(n)));
    desk.shows("the long reply, whole", |n| of_long(n) && n.height > folded + 40.0);
    desk.key("end");

    // Answered: said over the bar, and sent with the words.
    desk.shows("the reply", |n| n.role == "ListItem" && n.name.as_deref() == Some(list) && in_well(n));
    desk.reply_to(list);
    let answering = "Replying to b-api: Two are left in fees.rs: the *receipt* · the help page · More at https://example.com/fees now.";
    desk.named("Label", answering);

    // Reloaded, the messages are open still and the bar still answers.
    let saved = ask(&desk.window, |app, cx| app.save_state(cx)).expect("the window's state");
    let old = std::mem::replace(&mut desk.window, window(Some(serde_json::from_str(&saved).unwrap()), desk.conn.clone(), (1060.0, 1100.0), "b-api", true));
    old.close();
    desk.named("Label", answering);
    desk.shows("the reply", |n| n.role == "ListItem" && n.name.as_deref() == Some(list));

    let bar = MessageFrom::Agent;
    desk.write(bar, "The help page can wait.");
    desk.key("escape");
    desk.named("Label", answering);
    desk.send(bar);
    assert_eq!(desk.sent("The help page can wait."), (vec!["b-api".to_owned()], Some("m-4".to_owned())));
    assert!(!desk.there("Label", answering), "the bar answers it still, once sent");

    desk.shows("the reply", |n| n.role == "ListItem" && n.name.as_deref() == Some(list) && in_well(n));
    desk.reply_to(list);
    desk.named("Label", answering);
    desk.attach(bar);
    desk.key("escape");
    desk.named("Label", answering);
    ask(&desk.window, move |app, cx| app.message(Msg::Attach(AttachMsg::Remove(AttachFor::Bar(bar), 0)), cx));
    desk.key("escape");
    assert!(!desk.there("Label", answering), "Escape in an empty bar kept the answer");
    desk.window.close();
}

/// The answer to an agent's last words goes to the message they stand under, the bar quoting
/// the words themselves. (Fault: Reply there refused by the host, which has no message by that
/// id.)
#[test]
fn an_answer_to_last_words_goes_to_the_message_over_them() {
    let _lint = olo_kit::lint::Lint::new();
    let words = ThreadMessage { last_words: true, seq: None, ..message(2, 1, Some(1), agent_party("b-api"), person("zoe"), "The receipt is left.") };
    let mut desk = desk("replies-words", 1000.0, vec![message(1, 1, None, person("zoe"), agent_party("b-api"), "What is left?"), words], true);
    let line = desk.line("The receipt is left.");
    assert!(has(&line, "latest words in its terminal"), "{:?}", line.value);
    desk.click(&line);
    desk.reply_to("The receipt is left.");
    desk.named("Label", "Replying to b-api: The receipt is left.");
    desk.write(MessageFrom::Agent, "Then do it.");
    desk.send(MessageFrom::Agent);
    assert_eq!(desk.sent("Then do it.").1.as_deref(), Some("m-1"));
    desk.window.close();
}

/// An agent made in the name of one removed has none of its messages, nor the answer begun to
/// one with nothing written yet, whether the window was told of the removal or only finds the
/// other in the next list. (Fault: the old one's conversation on the new one's page, and an
/// answer sent to it.)
#[test]
fn another_agent_of_the_name_has_none_of_the_messages() {
    let _lint = olo_kit::lint::Lint::new();
    for told_of_it in [true, false] {
        let desk =
            desk("replies-another", 1000.0, vec![message(1, 1, None, person("zoe"), agent_party("b-api"), "Is it done?"), message(2, 1, Some(1), agent_party("b-api"), person("zoe"), "It is.")], true);
        desk.click(&desk.line("It is."));
        desk.reply_to("It is.");
        desk.named("Label", "Replying to b-api: It is.");
        // (The host can't say yet what the new one has, which is nothing.)
        desk.kept.lock().unwrap().broken = true;
        desk.another(told_of_it);
        desk.shows("why there are none", |n| n.name.as_deref() == Some("Couldn’t Read the Messages"));
        let old = |n: &UiNode| n.name.as_deref().is_some_and(|name| name.contains("It is.") || name.contains("Is it done?"));
        assert!(!desk.nodes().iter().any(old), "told of its removal: {told_of_it}: the old one's messages are there");
        desk.window.close();
    }
}

#[test]
fn an_ordinary_message_names_the_agent_the_person_saw() {
    let _lint = olo_kit::lint::Lint::new();
    let mut desk = desk("send-to-agent", 680.0, Vec::new(), true);
    desk.write(MessageFrom::Agent, "Check the report.");
    desk.send(MessageFrom::Agent);
    let request = desk.asked("the message", |r| matches!(r, Request::Send { .. }).then(|| serde_json::to_value(r).unwrap()));
    assert_eq!(request["params"]["selector"]["handles"], serde_json::json!(["b-api"]));
    assert_eq!(request["params"]["selector"]["agent_id"], "id-b-api");
    desk.window.close();
}

#[test]
fn a_replacement_just_before_send_does_not_get_the_previous_agents_draft() {
    let _lint = olo_kit::lint::Lint::new();
    let desk = desk("send-replaced", 680.0, Vec::new(), true);
    let bar = MessageFrom::Agent;
    desk.write(bar, "Check the old report.");
    ask(&desk.window, move |app, cx| {
        // A new listing reaches this window after Send was drawn, before
        // the next paint can display the replacement.
        let from = Arc::downgrade(app.conn.as_ref().unwrap());
        let replacement = AgentView { agent_id: "id-another".into(), ..agent("b-api") };
        let list = ActionRefresh::Agents { tree_id: "site".into(), project_gen: app.project_generation, asked: u64::MAX, agents: vec![agent("lead"), replacement] };
        app.message(Msg::ActionRefreshed(from, Box::new(list)), cx);
        app.message(Msg::Message(MessageMsg::Send(bar)), cx);
    });
    assert_eq!(desk.bar(bar), ("Check the old report.".to_owned(), 0), "the draft was sent to the new agent");
    assert!(!desk.asked.try_iter().any(|r| matches!(r, Request::Send { .. })));
    desk.window.close();
}

/// An answer whose agent has left goes to nobody, its words and files with it, however
/// another agent came to have the name: Send is off, the line over it says why, and the
/// messages there are the new one's. Let go, or in answer to one of those, the words go to the
/// new one. (Fault: words and files for one agent sent to the next of its name.)
#[test]
fn an_answer_to_an_agent_that_has_left_is_sent_to_no_other() {
    let _lint = olo_kit::lint::Lint::new();
    let bar = MessageFrom::Agent;
    for told_of_it in [true, false] {
        let mut desk =
            desk("replies-left", 1000.0, vec![message(1, 1, None, person("zoe"), agent_party("b-api"), "Is it done?"), message(2, 1, Some(1), agent_party("b-api"), person("zoe"), "It is.")], true);
        desk.click(&desk.line("It is."));
        desk.reply_to("It is.");
        desk.write(bar, "Then ship it.");
        desk.attach(bar);
        desk.kept.lock().unwrap().messages = vec![message(4, 4, None, agent_party("b-api"), person("zoe"), "Good morning.")];
        desk.another(told_of_it);
        desk.shows("why it isn't sent", |n| n.name.as_deref() == Some("This answers an earlier b-api, which has left the project. To send it to the new one, close the reply."));
        desk.named("Label", "Replying to b-api: It is.");
        assert!(!desk.named("Button", "Send").enabled && !desk.named("Button", "Attach…").enabled);
        desk.key("enter");
        desk.send(bar);
        assert_eq!(desk.bar(bar), ("Then ship it.".to_owned(), 1), "told of its removal: {told_of_it}");
        desk.shows("the new one's", |n| n.role == "ListItem" && n.name.as_deref() == Some("Good morning."));

        let answers = if told_of_it {
            desk.click(&desk.named("Button", "Don’t Reply to b-api"));
            assert_eq!(desk.said(), "What you wrote now goes to b-api.");
            None
        } else {
            desk.reply_to("Good morning.");
            desk.named("Label", "Replying to b-api: Good morning.");
            Some("m-4".to_owned())
        };
        assert_eq!(desk.bar(bar), ("Then ship it.".to_owned(), 1));
        // (Its file taken off: this host is given none.)
        ask(&desk.window, move |app, cx| app.message(Msg::Attach(AttachMsg::Remove(AttachFor::Bar(bar), 0)), cx));
        assert!(desk.named("Button", "Send").enabled);
        desk.send(bar);
        assert_eq!(desk.sent("Then ship it."), (vec!["b-api".to_owned()], answers), "told of its removal: {told_of_it}");
        desk.window.close();
    }
}

/// The app's file panel closed as its Cancel closes it, once it is open.
fn cancel_panel() {
    let end = std::time::Instant::now() + WAIT;
    while olo_kit::ask_windows(WAIT, |cx| cx.window_title().starts_with("Attach Files").then(|| cx.request_close())).is_empty() {
        assert!(std::time::Instant::now() < end, "Attach… opened no panel");
        std::thread::yield_now();
    }
}

/// An answer to b-api begun in `bar`, nothing written yet.
fn answering(name: &str, bar: MessageFrom) -> Desk {
    let messages = vec![message(1, 1, None, person("zoe"), agent_party("b-api"), "Is it done?"), message(2, 1, Some(1), agent_party("b-api"), person("zoe"), "It is.")];
    let desk = desk(name, 1000.0, messages, true);
    if bar == MessageFrom::Status {
        desk.on_status();
    }
    desk.click(&desk.line("It is."));
    desk.reply_to("It is.");
    desk.named("Label", "Replying to b-api: It is.");
    desk
}

/// A file chosen for an answer goes with it or nowhere. Its agent is removed, or another takes
/// the name, while the panel is open: the answer, empty till then, stays with its line and
/// takes the file, and Send sends nothing. With the panel cancelled it goes. Its words sent
/// meanwhile, it stays for the file, which goes to the same agent as an answer too. (Fault: a
/// file for one agent attached to a message for the lead, or for the next of its name.)
#[test]
fn a_file_chosen_for_an_answer_goes_with_it_or_nowhere() {
    let _lint = olo_kit::lint::Lint::new();
    let label = "Replying to b-api: It is.";
    // (Attach… pressed for the answer: the draft it is for.)
    let begin = |bar: MessageFrom| {
        let desk = answering("replies-chosen", bar);
        let draft = ask(&desk.window, move |app, cx| {
            app.message(Msg::Attach(AttachMsg::Choose(AttachFor::Bar(bar))), cx);
            app.message_row(bar).holds().unwrap().to_owned()
        });
        (desk, draft)
    };
    for bar in [MessageFrom::Status, MessageFrom::Agent] {
        let (desk, draft) = begin(bar);
        if bar == MessageFrom::Status {
            desk.removed()
        } else {
            desk.another(true)
        }
        desk.choose(bar, draft);
        assert_eq!(desk.bar(bar), (String::new(), 1));
        assert!(desk.there("Label", label), "{bar:?}: the file is in a message to another agent");
        assert!(!desk.named("Button", "Send").enabled);
        desk.send(bar);
        assert_eq!(desk.bar(bar), (String::new(), 1), "{bar:?}: it went");
        cancel_panel();
        desk.window.close();
    }

    let bar = MessageFrom::Status;
    let (desk, _) = begin(bar);
    desk.removed();
    cancel_panel();
    desk.shows("Attach…, on for the lead", |n| n.role == "Button" && n.enabled && n.name.as_deref() == Some("Attach…"));
    assert!(!desk.there("Label", label));
    desk.window.close();

    let bar = MessageFrom::Agent;
    let (mut desk, draft) = begin(bar);
    desk.write(bar, "Then ship it.");
    desk.send(bar);
    assert_eq!(desk.sent("Then ship it."), (vec!["b-api".to_owned()], Some("m-2".to_owned())));
    desk.choose(bar, draft);
    desk.named("Label", label);
    desk.shows("Send, on", |n| n.role == "Button" && n.enabled && n.name.as_deref() == Some("Send"));
    desk.send(bar);
    let with_file = |r: &Request| if let Request::Send { files, reply_to, .. } = r { (!files.is_empty()).then(|| (files.clone(), reply_to.clone())) } else { None };
    assert_eq!(desk.asked("to send the file", with_file), (vec!["fees.csv".to_owned()], Some("m-2".to_owned())));
    assert!(!desk.there("Label", label), "answered, and still over the bar");
    cancel_panel();
    desk.window.close();
}

/// A message that wasn't sent, its files put on the host first: where they may still be there
/// the line over the bar names them, or the row of one kept apart. They may be on an older
/// host, which could only take them from whoever has the agent's name now, and where today's
/// couldn't take them away. An agent that has left took its folder with it. With another
/// project's agent of the name shown meanwhile, it is said once its own is again. (Faults: a
/// file left on the host and nothing said of it; another agent's file taken away; the person
/// sent to remove the files of another project's.)
#[test]
fn files_that_stay_of_a_message_not_sent_are_named() {
    let _lint = olo_kit::lint::Lint::new();
    let bar = MessageFrom::Agent;
    let menu = olo_kit::words::menu_path(&["Agent", "Remove Pasted Files…"]);
    let stays = format!("“fees.csv” may still be in b-api’s folder. To remove all files pasted there, open b-api and choose {menu}.");
    let messages = || vec![message(1, 1, None, person("zoe"), agent_party("b-api"), "Is it done?"), message(2, 1, Some(1), agent_party("b-api"), person("zoe"), "It is.")];
    let back = "what you wrote is back in its draft.";
    for (replies, refuses, stay) in [(false, None, true), (true, None, false), (true, Some("io"), true), (true, Some(""), true), (true, Some("agent_left"), false)] {
        let mut desk = desk("replies-stay", 1000.0, messages(), replies);
        (desk.kept.lock().unwrap().full, desk.kept.lock().unwrap().holds_files) = (true, refuses);
        for partly in [false, true] {
            desk.write(bar, "The fees are here.");
            desk.attach(bar);
            if partly {
                let second = desk._dir.join("refused.csv");
                std::fs::write(&second, "1").unwrap();
                ask(&desk.window, move |app, cx| app.message(Msg::Attach(AttachMsg::Dropped(AttachFor::Bar(bar), vec![second])), cx));
            }
            desk.send(bar);
            let end = std::time::Instant::now() + WAIT;
            while !desk.said().ends_with(back) {
                assert!(std::time::Instant::now() < end, "never given back: {}", desk.said());
                std::thread::yield_now();
            }
            assert_eq!(desk.bar(bar), ("The fees are here.".to_owned(), 1 + usize::from(partly)));
            assert_eq!(desk.nodes().iter().any(|n| n.name.as_deref() == Some(stays.as_str())), stay, "replies: {replies}, removal refused with {refuses:?}, one of two: {partly}");
            if partly && refuses == Some("io") {
                desk.another(false);
                assert!(!desk.nodes().iter().any(|n| n.name.as_deref() == Some(stays.as_str())), "the replacement was told to remove the old agent's files");
            }
            // (Typed on: said no longer.)
            ask(&desk.window, move |app, cx| {
                app.toast = None;
                app.message(Msg::Message(MessageMsg::Typed(bar)), cx);
            });
        }
        desk.seen.extend(desk.asked.try_iter());
        let removals = desk.seen.iter().filter(|r| matches!(r, Request::PastedRemove { .. })).count();
        assert_eq!(removals, if replies { 2 } else { 0 }, "taken away by the name alone");
        desk.window.close();
    }

    let mut messages = messages();
    messages.push(message(3, 3, None, agent_party("b-api"), person("zoe"), "Two pages are left."));
    let desk = desk("replies-stay-apart", 1100.0, messages, true);
    desk.click(&desk.line("Two pages are left."));
    desk.reply_to("It is.");
    desk.write(bar, "Then ship it.");
    desk.attach(bar);
    let kept = desk.kept.clone();
    let mut host = kept.lock().unwrap();
    (host.full, host.holds_files) = (true, Some("io"));
    desk.send(bar);
    desk.reply_to("Two pages are left.");
    desk.write(bar, "Which two?");
    drop(host);
    desk.named("Alert", &format!("The message to b-api wasn’t sent (the disk is full). {stays}"));
    assert!(!desk.nodes().iter().any(|n| n.name.as_deref() == Some(stays.as_str())), "said over the bar of another");
    desk.window.close();

    // (The person turns to the lead, or to another project's b-api, before the host answers.)
    for (tree, handle) in [("site", "lead"), ("shop", "b-api")] {
        let desk = desk_at("replies-stay-project", (1060.0, 1000.0), "b-api", Vec::new(), true);
        let show = |tree: &'static str, handle: &'static str| {
            ask(&desk.window, move |app, cx| {
                app.trees = vec![project("site", "Site", 2), project("shop", "Shop", 2)];
                app.active_tree = Some(tree.into());
                app.agents = ["b-api", "lead"].map(|h| AgentView { tree_id: tree.into(), agent_id: format!("id-{h}-{tree}"), ..agent(h) }).into();
                app.selected_agent = Some(handle.into());
                app.sync_terminal_for_selected(cx);
                cx.invalidate();
            });
        };
        let there = || desk.nodes().iter().any(|n| n.name.as_deref().is_some_and(|name| name.contains(&stays)));
        show("site", "b-api");
        desk.write(bar, "The fees are here.");
        desk.attach(bar);
        let kept = desk.kept.clone();
        let mut host = kept.lock().unwrap();
        (host.full, host.holds_files) = (true, Some("io"));
        desk.send(bar);
        show(tree, handle);
        assert_eq!(desk.bar(bar), (String::new(), 0));
        drop(host);
        let end = std::time::Instant::now() + WAIT;
        while !desk.said().starts_with("The message to b-api wasn’t sent") {
            assert!(std::time::Instant::now() < end, "never said: {}", desk.said());
            std::thread::yield_now();
        }
        // (Another project's agents aren't listed: kept apart, as if b-api had left.)
        let (apart, not_sent) = (tree == "shop", "The message to b-api wasn’t sent (the disk is full)");
        assert_eq!(desk.said(), if apart { format!("{not_sent}.") } else { format!("{not_sent}: {back}") });
        assert!(!there(), "said of {tree}'s {handle}");
        desk.write(bar, "Is it up?");
        show("site", "b-api");
        assert!(there(), "gone as the person wrote to {tree}'s {handle}");
        if apart {
            desk.named("Alert", &format!("{not_sent}. {stays}"));
            assert_eq!(desk.bar(bar), (String::new(), 0));
            desk.click(&desk.named("Button", "Edit Message"));
        }
        assert_eq!(desk.bar(bar), ("The fees are here.".to_owned(), 1));
        ask(&desk.window, move |app, cx| app.message(Msg::Message(MessageMsg::Typed(bar)), cx));
        assert!(!there());
        desk.window.close();
    }
}

/// An answer kept through a reload isn't sent to a host of a build from before replies: Send,
/// Return, Attach… and a drop of a file do nothing, and the line over the bar says why. It
/// goes as the answer it is once the host takes replies, or as a message with the reply
/// closed. (Fault: an answer sent as a message that answers nothing, to whoever has its
/// agent's name.)
#[test]
fn an_answer_waits_on_a_host_from_before_replies() {
    let _lint = olo_kit::lint::Lint::new();
    let bar = MessageFrom::Agent;
    let menu = olo_kit::words::menu_path(&["Armada", "Set Up This Host Again…"]);
    let older = format!("This host’s Olo Agent Armada is older: to send this as a reply, update it with {menu}. To send it as a message, close the reply.");
    for closed in [false, true] {
        let messages = vec![message(1, 1, None, person("zoe"), agent_party("b-api"), "Is it done?"), message(2, 1, Some(1), agent_party("b-api"), person("zoe"), "It is.")];
        let mut desk = desk("replies-waits", 1000.0, messages, true);
        desk.click(&desk.line("It is."));
        desk.reply_to("It is.");
        desk.write(bar, "Then ship it.");
        let saved = ask(&desk.window, |app, cx| app.save_state(cx)).expect("the window's state");
        let old = std::mem::replace(&mut desk.window, window(Some(serde_json::from_str(&saved).unwrap()), desk.conn.clone(), (1060.0, 1000.0), "b-api", false));
        old.close();
        desk.shows("why it isn't sent", |n| n.name.as_deref() == Some(older.as_str()));
        desk.named("Label", "Replying to b-api: It is.");
        assert!(!desk.named("Button", "Send").enabled && !desk.named("Button", "Attach…").enabled);
        ask(&desk.window, move |app, cx| app.message_row(bar).field.focus(cx));
        desk.attach(bar);
        desk.key("enter");
        desk.send(bar);
        assert_eq!(desk.bar(bar), ("Then ship it.".to_owned(), 0), "closed after: {closed}");

        let answers = if closed {
            desk.click(&desk.named("Button", "Don’t Reply to b-api"));
            None
        } else {
            ask(&desk.window, |app, cx| {
                app.status.as_mut().unwrap().replies = true;
                cx.invalidate();
            });
            Some("m-2".to_owned())
        };
        assert!(desk.named("Button", "Send").enabled);
        desk.send(bar);
        assert_eq!(desk.sent("Then ship it."), (vec!["b-api".to_owned()], answers));
        desk.window.close();
    }
}

#[test]
fn return_on_a_short_status_page_explains_why_the_draft_stays() {
    let _lint = olo_kit::lint::Lint::new();
    let desk = desk("short-status", 275.0, Vec::new(), true);
    let bar = MessageFrom::Status;
    ask(&desk.window, |app, cx| {
        app.tab = MainTab::Board;
        app.board_pane.view = crate::board::BoardView::List;
        app.trees[0].owner_role_handle = None;
        app.agents.retain(|a| a.handle != "lead");
        app.toast = None;
        cx.invalidate();
    });
    let launch = olo_kit::words::menu_path(&["Project", "Launch Lead Agent…"]);
    let reason = format!("No lead to message in this project: {launch} starts one.");
    desk.write(bar, "Anyone here?");
    assert!(!desk.named("Button", "Send").enabled);
    assert!(!desk.there("Label", &reason));
    desk.key("enter");
    assert_eq!(desk.bar(bar), ("Anyone here?".into(), 0));
    assert_eq!(desk.said(), reason);
    assert!(!desk.asked.try_iter().any(|r| matches!(r, Request::Send { .. })));
    desk.write(bar, "Still waiting");
    assert!(desk.said().is_empty());
    desk.window.close();
}

/// On Status an answer keeps its agent, whatever is selected and when the entry it was begun
/// at goes: the messages and Send stay that agent's, and what another's entry says doesn't go
/// along. Let go, the words are for whom the selection says, and that is said; Send pressed
/// before that is drawn sends nothing. An ordinary message that wasn't sent isn't put with
/// words begun since for another agent, and brought back, it is said whom it is for now.
/// (Faults: an answer to one agent sent to the lead, as no answer; words for the lead sent to
/// the agent answered before; a message to two agents at once, or to another unsaid.)
#[test]
fn an_answer_on_status_keeps_its_agent_whatever_is_selected() {
    let _lint = olo_kit::lint::Lint::new();
    let bar = MessageFrom::Status;
    let mut desk =
        desk("replies-status", 1000.0, vec![message(1, 1, None, person("zoe"), agent_party("b-api"), "Is it done?"), message(2, 1, Some(1), agent_party("b-api"), person("zoe"), "It is.")], true);
    let select = |desk: &Desk, id: &'static str| {
        ask(&desk.window, move |app, cx| {
            app.selected_board_entries = vec![id.into()];
            cx.invalidate();
        });
    };
    let named = |desk: &Desk| ask(&desk.window, move |app, _| app.message_row(bar).named.clone().map(|to| (to.handle, to.about.is_some())).unwrap());
    ask(&desk.window, |app, cx| {
        let entry = |id: &str, owner: &str| {
            serde_json::from_value(serde_json::json!({ "id": id, "tree_id": "site", "section": "doing", "text": id, "owner": owner, "updated_by": owner, "updated_at": 1 })).unwrap()
        };
        app.board = vec![entry("e-api", "b-api"), entry("e-lead", "lead")];
        app.tab = MainTab::Board;
        app.board_pane.view = crate::board::BoardView::List;
        cx.invalidate();
    });
    select(&desk, "e-api");
    desk.click(&desk.line("It is."));
    desk.reply_to("It is.");
    desk.write(bar, "Then ship it.");
    assert_eq!(named(&desk), ("b-api".to_owned(), true), "its own entry doesn't go with it");
    select(&desk, "e-lead");
    assert_eq!(named(&desk), ("b-api".to_owned(), false));
    ask(&desk.window, |app, cx| {
        app.board.clear();
        app.selected_board_entries.clear();
        cx.invalidate();
    });
    assert_eq!(named(&desk), ("b-api".to_owned(), false));
    desk.shows("its messages", |n| n.role == "ListItem" && n.name.as_deref() == Some("It is."));
    desk.send(bar);
    assert_eq!(desk.sent("Then ship it."), (vec!["b-api".to_owned()], Some("m-2".to_owned())));
    assert_eq!(named(&desk).0, "lead");

    let entry = serde_json::json!({ "id": "e-api", "tree_id": "site", "section": "doing", "text": "e-api", "owner": "b-api", "updated_by": "b-api", "updated_at": 1 });
    let again = |desk: &Desk| {
        let entry = serde_json::from_value(entry.clone()).unwrap();
        ask(&desk.window, move |app, _| app.board = vec![entry]);
        select(desk, "e-api");
    };
    again(&desk);
    desk.reply_to("It is.");
    desk.write(bar, "The tax too.");
    select(&desk, "none");
    desk.click(&desk.named("Button", "Don’t Reply to b-api"));
    assert_eq!((desk.said().as_str(), named(&desk).0.as_str()), ("What you wrote now goes to lead.", "lead"));

    again(&desk);
    desk.reply_to("It is.");
    desk.write(bar, "And the fee.");
    select(&desk, "none");
    ask(&desk.window, move |app, cx| {
        app.message(Msg::Messages(MessagesMsg::LetGo(bar)), cx);
        app.message(Msg::Message(MessageMsg::Send(bar)), cx);
    });
    assert_eq!(desk.bar(bar).0, "And the fee.");
    desk.send(bar);
    assert_eq!(desk.sent("And the fee."), (vec!["lead".to_owned()], None));

    again(&desk);
    desk.write(bar, "Is the page up?");
    desk.kept.lock().unwrap().full = true;
    let kept = desk.kept.clone();
    let answers = kept.lock().unwrap();
    desk.send(bar);
    select(&desk, "none");
    desk.write(bar, "Hold the release.");
    drop(answers);
    desk.named("Alert", "The message to b-api wasn’t sent (the disk is full).");
    assert_eq!(desk.bar(bar).0, "Hold the release.");
    desk.write(bar, "");
    desk.click(&desk.shows("Edit Message, on", |n| n.role == "Button" && n.enabled && n.name.as_deref() == Some("Edit Message")));
    assert_eq!((desk.bar(bar).0.as_str(), desk.said().as_str()), ("Is the page up?", "What you wrote now goes to lead."));
    desk.window.close();
}

/// Text pasted for an answer goes with it or nowhere, however long the program that copied it
/// takes. b-api leaves, or another takes its name, before the text comes: the answer, empty
/// till then, stays with its line and takes the text, and Send sends nothing. Where no text
/// comes it goes. Text for a message goes in the draft Paste was chosen in, if that goes to
/// the same agent: never in the bar of the agent shown by then, nor in Status's once that
/// writes to the lead. (Fault: text for one agent in a message for another.)
#[test]
fn text_pasted_goes_to_whom_it_was_pasted_for_or_nowhere() {
    let _lint = olo_kit::lint::Lint::new();
    let (label, status, agents) = ("Replying to b-api: It is.", MessageFrom::Status, MessageFrom::Agent);
    for bar in [status, agents] {
        let mut desk = answering("replies-pasted", bar);
        let text = desk.pasting(bar);
        if bar == status {
            desk.removed()
        } else {
            desk.another(true)
        }
        assert!(desk.there("Label", label), "{bar:?}: the answer went before its text came");
        text(Some("Then ship it."));
        assert_eq!(desk.bar(bar).0, "Then ship it.");
        assert!(desk.there("Label", label), "{bar:?}: the text is in a message to another agent");
        if bar == status {
            desk.shows("why it isn't sent", |n| n.name.as_deref() == Some("b-api has left the project. To send this to lead instead, close the reply."));
        }
        assert!(!desk.named("Button", "Send").enabled);
        desk.send(bar);
        assert_eq!(desk.bar(bar).0, "Then ship it.");
        desk.seen.extend(desk.asked.try_iter());
        assert!(!desk.seen.iter().any(|r| matches!(r, Request::Send { .. })), "{bar:?}: it went");
        desk.window.close();
    }

    let left = answering("replies-pasted-none", status);
    let texts = [left.pasting(status), left.pasting(status)];
    left.removed();
    for (text, there) in texts.into_iter().zip([true, false]) {
        text(None);
        assert_eq!(left.there("Label", label), there, "one of two pastes had no text, or both");
    }
    assert!(left.named("Button", "Attach…").enabled, "the bar isn't the lead's");
    left.window.close();

    let desk = desk("replies-pasted-message", 1000.0, Vec::new(), true);
    let show = |handle: &'static str| {
        ask(&desk.window, move |app, cx| {
            app.selected_agent = Some(handle.into());
            app.sync_terminal_for_selected(cx);
            cx.invalidate();
        });
        ask(&desk.window, |_, _| ());
    };
    desk.write(agents, "The fees: ");
    let text = desk.pasting(agents);
    show("lead");
    text(Some("2.4\r\n3.1"));
    assert_eq!(desk.bar(agents).0, "", "b-api's text is in the lead's bar");
    show("b-api");
    assert_eq!(desk.bar(agents).0, "The fees: 2.4\n3.1");

    for edited in [false, true] {
        desk.write(agents, "Frais : à vérifier ici.");
        ask(&desk.window, move |app, cx| {
            app.message_row(agents).field.update(cx, |field, cx| field.set_selection("Frais : ".len().."Frais : à vérifier".len(), cx));
        });
        let text = desk.pasting(agents);
        if edited {
            desk.write(agents, "Revised fees ");
        }
        show("lead");
        text(Some("2.4\r\n3.1"));
        assert_eq!(desk.bar(agents).0, "");
        show("b-api");
        assert_eq!(desk.bar(agents).0, if edited { "Revised fees 2.4\n3.1" } else { "Frais : 2.4\n3.1 ici." });
    }

    desk.on_status();
    let text = desk.pasting(status);
    desk.to_lead();
    text(Some("For b-api alone."));
    assert_eq!(desk.bar(status).0, "", "b-api's text is in a message to the lead");
    desk.pasting(status)(Some("For the lead."));
    assert_eq!(desk.bar(status).0, "For the lead.");
    desk.window.close();
}

/// Text pasted for b-api that comes once b-api has left is put nowhere, so an agent made in its
/// name later finds nothing in its bar. (Fault: it waited under the name, for the new one.)
#[test]
fn text_pasted_for_an_agent_that_left_isnt_there_for_the_next_of_its_name() {
    let _lint = olo_kit::lint::Lint::new();
    let bar = MessageFrom::Agent;
    let desk = desk("replies-pasted-left", 1000.0, Vec::new(), true);
    let text = desk.pasting(bar);
    desk.removed();
    assert_eq!(ask(&desk.window, move |app, _| app.message_row(bar).named.clone().unwrap().handle), "lead");
    text(Some("For the old agent alone."));
    assert_eq!(desk.bar(bar).0, "", "it is in the lead's bar");
    desk.made_again();
    assert_eq!(desk.bar(bar).0, "", "it is in the new agent's bar");
    desk.window.close();
}

/// A message to b-api that wasn't sent, b-api gone by the time the host says so: that is said
/// though b-api has no page, and a new agent of its name has the row over its bar, and nothing
/// in it. (Faults: words for the old agent in the new one's bar; or nobody told.)
#[test]
fn a_message_not_sent_to_an_agent_that_left_is_said_and_isnt_in_the_bar_of_the_next() {
    let _lint = olo_kit::lint::Lint::new();
    let bar = MessageFrom::Agent;
    let desk = desk("replies-left", 1000.0, Vec::new(), true);
    let not_sent = "The message to b-api wasn’t sent (the disk is full).";
    desk.write(bar, "For the old agent alone.");
    let key = ask(&desk.window, move |app, _| app.draft_key(bar).unwrap());
    let kept = desk.kept.clone();
    let mut host = kept.lock().unwrap();
    host.full = true;
    desk.send(bar);
    desk.removed();
    drop(host);
    let end = std::time::Instant::now() + WAIT;
    // (Kept apart, or back in its draft.)
    loop {
        let key = key.clone();
        if ask(&desk.window, move |app, cx| app.unsent(bar, &key).is_some() || app.draft_written(bar, &key, cx)) {
            break;
        }
        assert!(std::time::Instant::now() < end, "the host's answer never came");
        std::thread::yield_now();
    }
    let said = desk.said();
    assert!(!desk.there("Alert", not_sent), "the lead's bar has the row");
    desk.made_again();
    assert_eq!(desk.bar(bar).0, "", "it is in the new agent's bar");
    desk.named("Alert", not_sent);
    assert_eq!(said, not_sent);
    desk.window.close();
}

/// What is begun for the lead as a message to b-api comes back.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Begun {
    Nothing,
    File,
    Paste,
}

/// On Status what wasn't sent to b-api stands apart where the bar writes to the lead by then: a
/// file is being chosen for the lead, or text is on its way from the clipboard, whether it was
/// an answer or a message; or nothing is begun, and it was a message. An answer goes back with
/// what it answers. The file and the text go to the lead alone, and a message brought back is
/// said to be for the lead now. (Faults: what was chosen or pasted for the lead sent to the
/// agent answered before; words for one agent sent to another, unsaid.)
#[test]
fn what_was_not_sent_is_put_with_nothing_for_another_agent() {
    let _lint = olo_kit::lint::Lint::new();
    let bar = MessageFrom::Status;
    let (row, label) = ("The message to b-api wasn’t sent (the disk is full).", "Replying to b-api: It is.");
    for (answers, begun) in [(true, Begun::File), (false, Begun::File), (true, Begun::Paste), (false, Begun::Paste), (false, Begun::Nothing), (true, Begun::Nothing)] {
        let messages = vec![message(1, 1, None, person("zoe"), agent_party("b-api"), "Is it done?"), message(2, 1, Some(1), agent_party("b-api"), person("zoe"), "It is.")];
        let mut desk = desk("replies-other", 1000.0, messages, true);
        desk.on_status();
        if answers {
            desk.click(&desk.line("It is."));
            desk.reply_to("It is.");
        }
        desk.write(bar, "Then ship it.");
        // (The host's answer waits till the bar writes to the lead.)
        let kept = desk.kept.clone();
        let mut host = kept.lock().unwrap();
        host.full = true;
        desk.send(bar);
        desk.to_lead();
        let text = (begun == Begun::Paste).then(|| desk.pasting(bar));
        let draft = (begun == Begun::File).then(|| {
            ask(&desk.window, move |app, cx| {
                app.message(Msg::Attach(AttachMsg::Choose(AttachFor::Bar(bar))), cx);
                app.message_row(bar).holds().unwrap().to_owned()
            })
        });
        drop(host);
        if answers && begun == Begun::Nothing {
            desk.named("Label", label);
            assert_eq!(desk.bar(bar).0, "Then ship it.");
            desk.window.close();
            continue;
        }
        desk.named("Alert", row);
        assert_eq!(desk.bar(bar), (String::new(), 0), "answers: {answers}, begun: {begun:?}");
        let edit = |desk: &Desk| desk.shows("Edit Message, on", |n| n.role == "Button" && n.enabled && n.name.as_deref() == Some("Edit Message"));
        if begun != Begun::Nothing {
            assert!(!desk.named("Button", "Edit Message").enabled, "it can be put with what is begun: {begun:?}");
        }
        // Let the receipt for the paste arrive after Edit Message has restored the
        // other draft. It belongs in history without covering the new recipient.
        let receipt = if let Some(text) = text {
            text(Some("Hold the release."));
            assert!(!desk.there("Label", label));
            assert_eq!(desk.bar(bar).0, "Hold the release.");
            let mut host = kept.lock().unwrap();
            host.full = false;
            desk.send(bar);
            Some(host)
        } else {
            None
        };
        if let Some(draft) = draft {
            desk.choose(bar, draft);
            assert!(!desk.there("Label", label));
            desk.kept.lock().unwrap().full = false;
            desk.shows("Send, on", |n| n.role == "Button" && n.enabled && n.name.as_deref() == Some("Send"));
            desk.send(bar);
            let with_file = |r: &Request| {
                if let Request::Send { selector, text, files, reply_to, .. } = r { (!files.is_empty()).then(|| (selector.handles.clone(), text.clone(), reply_to.clone())) } else { None }
            };
            assert_eq!(desk.asked("to send the file", with_file), (vec!["lead".to_owned()], String::new(), None));
            cancel_panel();
            // Edit Message moves down when the upload line goes away.
            desk.shows("Attach… after the upload", |n| n.role == "Button" && n.enabled && n.name.as_deref() == Some("Attach…"));
        }
        desk.click(&edit(&desk));
        assert_eq!(desk.bar(bar), ("Then ship it.".to_owned(), 0), "answers: {answers}, begun: {begun:?}");
        if let Some(host) = receipt {
            drop(host);
            assert_eq!(desk.sent("Hold the release."), (vec!["lead".to_owned()], None));
            desk.shows("the accepted message in history", |n| n.role == "Button" && n.enabled && n.name.as_deref() == Some("Earlier message"));
        }
        if answers {
            desk.named("Label", label);
        } else {
            assert_eq!(desk.said(), "What you wrote now goes to lead.");
        }
        desk.window.close();
    }
}

/// A message to b-api that wasn't sent stands apart where Status's bar would write to the lead
/// by then, also as another tab is shown: b-api's entry has left the board meanwhile. (Fault:
/// b-api's words in the bar as the person comes back to it, to be sent to the lead, unsaid.)
#[test]
fn a_message_not_sent_goes_to_no_bar_that_was_left_with_its_agents_name() {
    let _lint = olo_kit::lint::Lint::new();
    let bar = MessageFrom::Status;
    let desk = desk("replies-hidden", 1000.0, Vec::new(), true);
    desk.on_status();
    desk.write(bar, "Then ship it.");
    let kept = desk.kept.clone();
    let mut host = kept.lock().unwrap();
    host.full = true;
    desk.send(bar);
    ask(&desk.window, |app, cx| {
        app.tab = MainTab::Activity;
        cx.invalidate();
    });
    ask(&desk.window, |app, cx| app.message(Msg::Push(Box::new(ServerPush::BoardUpdated { tree_id: "site".into(), entries: Vec::new() })), cx));
    drop(host);
    let end = std::time::Instant::now() + WAIT;
    // (Kept apart, or back in the bar.)
    while !ask(&desk.window, move |app, cx| app.draft_key(bar).is_some_and(|key| app.unsent(bar, &key).is_some() || app.draft_written(bar, &key, cx))) {
        assert!(std::time::Instant::now() < end, "the host's answer never came");
        std::thread::yield_now();
    }
    ask(&desk.window, |app, cx| {
        app.tab = MainTab::Board;
        cx.invalidate();
    });
    desk.named("Alert", "The message to b-api wasn’t sent (the disk is full).");
    assert_eq!(desk.bar(bar).0, "");
    desk.window.close();
}

/// An answer that wasn't sent stands apart from another begun since, through a reload too,
/// said in a row over the bar till Edit Message brings it back as it was, which waits for the
/// bar to be empty. (Faults: the words of two answers in one message, to one of them; an
/// answer that failed gone from every place.)
#[test]
fn an_answer_that_was_not_sent_stands_apart_from_one_begun_since() {
    let _lint = olo_kit::lint::Lint::new();
    let (bar, zoe, api) = (MessageFrom::Agent, || person("zoe"), || agent_party("b-api"));
    let messages = vec![
        message(1, 1, None, zoe(), api(), "Is it done?"),
        message(2, 1, Some(1), api(), zoe(), "It is."),
        message(3, 3, None, zoe(), api(), "What is left?"),
        message(4, 3, Some(3), api(), zoe(), "Two pages."),
    ];
    let mut desk = desk("replies-unsent", 1100.0, messages, true);
    desk.click(&desk.line("Two pages."));
    desk.reply_to("It is.");
    desk.write(bar, "Then ship it.");
    desk.kept.lock().unwrap().full = true;
    // (The host's answer waits till another is begun.)
    let kept = desk.kept.clone();
    let host = kept.lock().unwrap();
    desk.send(bar);
    desk.reply_to("Two pages.");
    desk.write(bar, "Which two?");
    drop(host);
    let (row, edit) = ("The message to b-api wasn’t sent (the disk is full).", "Edit Message");
    let as_it_was = |desk: &Desk| {
        desk.named("Alert", row);
        desk.named("Label", "Replying to b-api: Two pages.");
        assert_eq!(desk.bar(bar).0, "Which two?");
        assert!(!desk.named("Button", edit).enabled, "it can be put on top of the other");
    };
    as_it_was(&desk);
    assert_eq!(desk.said(), "", "said twice");
    let saved = ask(&desk.window, |app, cx| app.save_state(cx)).expect("the window's state");
    let old = std::mem::replace(&mut desk.window, window(Some(serde_json::from_str(&saved).unwrap()), desk.conn.clone(), (1060.0, 1100.0), "b-api", true));
    old.close();
    as_it_was(&desk);

    desk.kept.lock().unwrap().full = false;
    desk.send(bar);
    assert_eq!(desk.sent("Which two?").1.as_deref(), Some("m-4"));
    desk.click(&desk.shows("Edit Message, on", |n| n.role == "Button" && n.enabled && n.name.as_deref() == Some(edit)));
    desk.named("Label", "Replying to b-api: It is.");
    assert_eq!(desk.bar(bar).0, "Then ship it.");
    assert!(!desk.there("Alert", row) && ask(&desk.window, move |app, cx| app.message_row(bar).field.is_focused(cx)));
    desk.window.close();
}

/// The messages reach back to the oldest new reply, past a conversation whose first message
/// the host no longer has, and what was read stays as more comes. Which replies are new is
/// each host's to say: one seen at another, of the same number, hides none here. (Faults:
/// messages that end at such a conversation for good; those over the page gone at the next
/// reply; a reply never said to be new.)
#[test]
fn the_messages_reach_back_past_a_conversation_with_no_beginning() {
    let _lint = olo_kit::lint::Lint::new();
    let (zoe, api) = (|| person("zoe"), || agent_party("b-api"));
    let messages = vec![
        message(1, 1, None, zoe(), api(), "The fee?"),
        message(2, 1, Some(1), api(), zoe(), "2.4 %."),
        message(4, 3, Some(3), api(), zoe(), "19 %."),
        message(5, 5, None, zoe(), api(), "The card?"),
        message(6, 5, Some(5), api(), zoe(), "The test card."),
    ];
    let desk = desk("replies-back", 1000.0, Vec::new(), true);
    desk.line("b-api’s replies show here.");
    {
        let mut kept = desk.kept.lock().unwrap();
        (kept.messages, kept.page) = (messages, Some(1));
    }
    desk.told();
    let new = |desk: &Desk, n: &str| desk.shows(n, |node| node.checked == Some(false) && node.name.as_deref() == Some("The test card.") && has(node, n));
    new(&desk, "3 new");
    // (Seen at another host, and not heard there yet: that host's own 6.)
    ask(&desk.window, |app, cx| {
        app.messages.told.push(Told { of: ("another".into(), "site".into(), app.connect_generation), seqs: vec![6], heard: None });
        cx.invalidate();
    });
    desk.click(&new(&desk, "3 new"));
    let reply = |desk: &Desk, text: &str| desk.shows(text, |n| n.role == "ListItem" && n.name.as_deref() == Some(text));
    for text in ["2.4 %.", "19 %.", "The test card."] {
        reply(&desk, text);
    }
    desk.comes(message(7, 5, Some(5), api(), zoe(), "The one ending 3155."));
    for text in ["The one ending 3155.", "2.4 %.", "19 %."] {
        reply(&desk, text);
    }
    desk.window.close();
}

/// A host from before replies has no line over the bar, and isn't asked for messages it can't
/// give. (The fault: a line that says replies show there, on a host whose agents have none.)
#[test]
fn an_older_host_shows_no_messages() {
    let _lint = olo_kit::lint::Lint::new();
    let mut desk = desk("replies-older", 720.0, Vec::new(), false);
    desk.sizes(1);
    desk.named("TextInput", "Message");
    assert!(!desk.there("Button", "b-api’s replies show here."), "an older host has the line");
    // (The same window on one that has replies: asked, and it has the line.)
    let asks = |seen: &[Request]| seen.iter().filter(|r| matches!(r, Request::AgentMessages { .. })).count();
    assert_eq!(asks(&desk.seen), 0, "an older host was asked for messages");
    ask(&desk.window, |app, cx| {
        app.status.as_mut().unwrap().replies = true;
        cx.invalidate();
    });
    desk.line("b-api’s replies show here.");
    desk.asked("for the messages", |r| matches!(r, Request::AgentMessages { .. }).then_some(()));
    desk.window.close();
}

/// A message in Activity shows its conversation. Another of its lines pressed is chosen in
/// the list, says where it stands and follows it, whatever was asked for before it changed,
/// and the link at its head opens the agent's messages at the one chosen, though the page had
/// another agent's. (Faults: a reply with no way to what it answers, or to the agent to answer
/// it; a message that never reached its agent, and nothing that says so; one said to be on its
/// way for good, by an answer that came late.)
#[test]
fn activity_shows_a_conversation_and_leads_to_its_agent() {
    let _lint = olo_kit::lint::Lint::new();
    let desk = desk(
        "replies-activity",
        720.0,
        vec![
            message(1, 1, None, person("zoe"), agent_party("b-api"), "Is the refund page done?"),
            message(2, 1, Some(1), agent_party("b-api"), person("zoe"), "Not `refund_days`."),
            ThreadMessage { state: Some(ReceiptState::Waiting), ..message(3, 1, Some(2), person("zoe"), agent_party("b-api"), "And its email?") },
            message(4, 4, None, person("zoe"), agent_party("lead"), "Hold the release."),
            message(5, 4, Some(4), agent_party("lead"), person("zoe"), "Held."),
        ],
        true,
    );
    ask(&desk.window, |app, cx| {
        app.selected_agent = Some("lead".into());
        app.sync_terminal_for_selected(cx);
        cx.invalidate();
    });
    desk.click(&desk.line("Held."));
    desk.shows("the lead's messages", |n| n.role == "ListItem" && n.name.as_deref() == Some("Held."));
    ask(&desk.window, |app, cx| app.activity_messages(Some(2), cx));
    desk.shows("the list's row", |n| n.role == "Row" && n.name.as_deref().is_some_and(|name| name.contains("b-api replied to zoe: Not refund_days.")));
    let chosen = |desk: &Desk, text: &str| desk.shows(text, |n| n.role == "ListItem" && n.checked == Some(true) && n.name.as_deref() == Some(text));
    chosen(&desk, "Not `refund_days`.");
    desk.shows("how many it has", |n| n.name.as_deref().is_some_and(|name| name.contains("b-api to zoe") && name.ends_with("3 messages in this thread")));
    desk.click(&desk.named("Link", "And its email?"));
    let stands = |words: &str| desk.shows(words, |n| n.checked == Some(true) && n.name.as_deref() == Some("And its email?") && has(n, words));
    stands("b-api is in the middle of a step.");
    let before = desk.kept.lock().unwrap().told()[..3].to_vec();
    desk.kept.lock().unwrap().messages[2].state = Some(ReceiptState::Delivered);
    desk.told();
    stands("Delivered to b-api");
    // (An answer from before that, come only now.)
    let from = Arc::downgrade(&desk.conn);
    ask(&desk.window, move |app, cx| {
        let detail = ActivityDetail { body: "whole".into(), thread: before, ..Default::default() };
        let late = crate::activity_preview::PreviewMsg::Detail(from, "site".into(), (3, 0), 0, Ok(Box::new(detail)));
        app.message(Msg::Activity(crate::activity_tab::ActivityMsg::Preview(late)), cx);
    });
    stands("Delivered to b-api");
    // (It never came to it after all, the agent removed and another made in its name: its line
    // says so too, another message chosen, and nothing leads to that other agent.)
    {
        let lost = &mut desk.kept.lock().unwrap().messages[2];
        (lost.state, lost.to_gone) = (Some(ReceiptState::NotDelivered), true);
    }
    desk.told();
    stands("Not delivered: b-api has left the project");
    assert!(!desk.there("Button", "Show in b-api"), "a removed agent's message leads to another of its name");
    desk.click(&desk.named("Link", "Is the refund page done?"));
    chosen(&desk, "Is the refund page done?");
    desk.shows("the lost message's line", |n| n.role == "Link" && n.name.as_deref() == Some("And its email?") && has(n, "Not delivered"));
    assert_eq!(ask(&desk.window, |app, _| app.activity.selected.iter().copied().collect::<Vec<u64>>()), [1], "the message pressed isn't the one chosen in the list");
    desk.click(&desk.named("Button", "Show in b-api"));
    let there = desk.shows("the agent's messages", |n| n.role == "ListItem" && n.focused && n.name.as_deref() == Some("Is the refund page done?"));
    assert!(ask(&desk.window, |app, _| app.tab == MainTab::Agent) && there.width > 0.0, "the link didn't go to the agent's page");
    desk.window.close();
}

/// Status ▸ Fleet names who wrote each message that passed, and each leads to its
/// conversation; a press on a pin and a reminder have none. (Faults: another person's message,
/// and an agent's of another kind, said to be “You”; a link that shows nothing.)
#[test]
fn fleet_names_who_wrote_what_passed() {
    let _lint = olo_kit::lint::Lint::new();
    let desk = desk("replies-fleet", 720.0, Vec::new(), true);
    let human = |name: &str| {
        let user = UserIdentity { handle: name.into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        serde_json::json!({ "envelope": olo_armada_proto::MessageEnvelope::Human { user, place: None }, "msg_id": "m-1" })
    };
    let passed = [
        (EventKind::PeerMessage, human("zoe"), "You → b-api: message"),
        (EventKind::PeerMessage, human("sam"), "sam → b-api: message"),
        (EventKind::MessageReplied, serde_json::json!({ "to_person": "sam" }), "b-api → sam: message"),
        (EventKind::MessageReplied, serde_json::json!({ "to_person": "zoe" }), "b-api → you: message"),
    ];
    ask(&desk.window, |app, cx| {
        app.board_pane.view = crate::board::BoardView::Fleet;
        app.message(Msg::SelectTab(MainTab::Board.index()), cx);
    });
    let passes = |seq: u64, kind: EventKind, payload: serde_json::Value| {
        let event = olo_armada_proto::ArmadaEvent { seq, ts: 0, tree_id: "site".into(), agent_id: None, handle: Some("b-api".into()), kind, summary: String::new(), payload, last_message: None };
        ask(&desk.window, move |app, cx| app.message(Msg::Push(Box::new(ServerPush::Event(event))), cx));
    };
    for (seq, (kind, payload, line)) in (10..).zip(passed) {
        passes(seq, kind, payload);
        desk.named("Button", line);
    }
    for (seq, name, (what, value)) in [(20, "ana", ("pin", serde_json::json!("release"))), (21, "kim", ("reminder", serde_json::json!(true)))] {
        let mut payload = human(name);
        payload[what] = value;
        passes(seq, EventKind::PeerMessage, payload);
        let line = format!("{name} → b-api: message");
        assert_ne!(desk.shows(&line, |n| n.name.as_deref() == Some(line.as_str())).role, "Button", "a {what} leads to a conversation");
    }
    desk.window.close();
}
