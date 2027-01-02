//! Auto Approve and Keep It Going from a pane to its host. The agent in
//! the pane draws a screen that Claude Code or Codex drew once
//! (`crates/agent-screen/tests/fixtures`), the pane's timers run, and the
//! test answers as the host.
use super::*;
use crate::agent::{Unseen, Watch};

/// More than anything here takes.
const WAIT: Duration = Duration::from_secs(5);
/// More than the pause before a Return, where none may come.
const PAUSE: Duration = Duration::from_millis(400);

pub(super) fn recorded(name: &str) -> String {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/agent-screen/tests/fixtures").join(format!("{name}.txt"));
    std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()))
}

struct Pane {
    hub: Arc<RexHub>,
    key: BlockKey,
    block: Arc<Mutex<BlockRuntime>>,
    host: tokio::sync::mpsc::UnboundedReceiver<Exchange>,
}

impl Drop for Pane {
    fn drop(&mut self) {
        HELP.lock().unwrap().remove(&self.key);
    }
}

impl Pane {
    async fn new(hub: &Arc<RexHub>, name: &str, program: &str, rows: u16, help: Help) -> Self {
        let (ctrl, host) = hub.test_requests().await;
        let key = approval_pane(hub, name, ctrl.clone());
        hub.test_action_queue_on(name, &ctrl);
        HELP.lock().unwrap().insert(key.clone(), help);
        let block = hub.state.lock().unwrap().blocks[&key].clone();
        {
            let mut pane = block.lock().unwrap();
            pane.process = Some(demo_process(program));
            pane.terminal.resize(160, rows, 8, 16).unwrap();
        }
        Self { hub: hub.clone(), key, block, host }
    }

    async fn auto_approve(hub: &Arc<RexHub>, name: &str, program: &str, rows: u16) -> Self {
        Self::new(hub, name, program, rows, Help { auto_approve: true, ..Help::default() }).await
    }

    /// With Keep It Going on, and its agent's `screen` unchanged for as
    /// long as that waits.
    async fn keep_going(hub: &Arc<RexHub>, name: &str, program: &str, screen: &str) -> Self {
        let help = Help { keep_going: true, ..Help::default() };
        let pane = Self::new(hub, name, program, 40, help.clone()).await;
        pane.write(screen);
        {
            let past = Instant::now() - going().quiet - Duration::from_secs(1);
            let mut g = pane.block.lock().unwrap();
            let (agent, shown) = g.agent_screen();
            g.watch = Watch::new(past);
            g.watch.looked(agent, &shown, &help, auto_approve_after(), past);
        }
        hub.inner.agent_look(&pane.key);
        pane
    }

    /// (Rows that don't fit go to the scrollback, as they do for an agent.)
    fn write(&self, screen: &str) {
        let rows = screen.trim_end().replace('\n', "\r\n");
        self.block.lock().unwrap().terminal.vt_write(format!("\x1b[2J\x1b[H{rows}").as_bytes());
    }

    fn draw(&self, screen: &str) {
        self.write(screen);
        self.hub.inner.agent_look(&self.key);
    }

    fn counting(&self) -> bool {
        self.block.lock().unwrap().watch.counting(Instant::now()).is_some()
    }

    fn cannot_see(&self) -> Option<Unseen> {
        self.block.lock().unwrap().watch.cannot_see()
    }

    fn time_is_up(&self) {
        self.block.lock().unwrap().watch.pending.as_mut().expect("a countdown").due = Instant::now();
        self.hub.inner.agent_look(&self.key);
    }

    /// What its host is asked next, if anything within `wait`.
    async fn asked(&mut self, wait: Duration) -> Option<Exchange> {
        tokio::time::timeout(wait, self.host.recv()).await.ok().flatten()
    }

    /// The host is asked what the pane shows, and says so after `change`.
    async fn host_shows(&mut self, change: impl FnOnce(String) -> String) {
        let (request, answer) = self.asked(WAIT).await.expect("the host is asked before its question is answered");
        assert_eq!(request["method"], "com.superlogical.terminal.format");
        // (With the scrollback, as an older host sends it.)
        let all = self.block.lock().unwrap().terminal.format(olo_rex_vt::FormatKind::Plain, false, true).unwrap();
        answer.send(json!({"content": change(all)})).unwrap();
    }

    /// What reaches the agent next, if anything within `wait`.
    async fn sent(&mut self, wait: Duration) -> Option<String> {
        let (request, answer) = self.asked(wait).await?;
        assert_eq!(request["method"], "com.superlogical.terminal.write", "{request}");
        answer.send(json!({})).unwrap();
        request["payload"]["args"]["data"].as_str().map(str::to_owned)
    }
}

/// None of these got a countdown or an answer (Ben, 2027-01-01: "i didn't
/// see any auto approve timer appear"). Rex read the last 30 rows of the
/// pane. The top of a longer box was missing, and at the start of a session
/// those rows can all be blank. It also didn't know the answers that Codex
/// gives for a tool.
#[test]
fn a_question_that_is_all_there_to_read_is_counted_down_and_answered() {
    let hub = RexHub::test_offline(|_| {});
    hub.rt.block_on(async {
        for (program, name, rows) in [
            ("claude", "claude-2.1.358-command-28-rows", 50),
            ("claude", "claude-2.1.358-new-file-30-rows", 50),
            // (The top of its box is in the scrollback.)
            ("claude", "claude-2.1.358-command-main-screen", 40),
            // (Under its box the pane is still blank.)
            ("claude", "claude-2.1.358-command-tall-pane", 70),
            // (A helper's command, with Claude Code's own warning under it.)
            ("claude", "claude-2.1.358-command-with-a-warning", 59),
            ("codex", "codex-0.180.0-mcp", 40),
        ] {
            let mut pane = Pane::auto_approve(&hub, name, program, rows).await;
            pane.draw(&recorded(name));
            assert!(pane.counting(), "{name} has no countdown");
            assert_eq!(pane.block.lock().unwrap().recompute_activity(), AgentActivity::Blocked, "{name}");
            pane.time_is_up();
            pane.host_shows(|all| all).await;
            assert_eq!(pane.sent(WAIT).await.as_deref(), Some("\r"), "{name}");
        }

        // The rows in the scrollback are checked with the others. This one
        // names another file on the host by the time the answer is due.
        let mut pane = Pane::auto_approve(&hub, "another command", "claude", 40).await;
        pane.draw(&recorded("claude-2.1.358-command-main-screen"));
        pane.time_is_up();
        pane.host_shows(|all| all.replace("cat > notes-copy.txt", "cat > orchard.txt")).await;
        assert_eq!(pane.sent(PAUSE).await, None, "the host shows another command");
    });
}

/// A yes to what Auto Approve can't see could be a yes to anything. Such a
/// question waits for the person, and its pane says what is missing until
/// they type. Codex never shows the edit that it asks about.
#[test]
fn a_question_that_is_not_all_there_to_read_waits_for_the_person() {
    let hub = RexHub::test_offline(|_| {});
    let tall = recorded("claude-2.1.358-command-main-screen");
    let row = tall.lines().find(|row| row.starts_with(" │ ")).expect("a row of the command");
    let cases = [
        ("longer than Rex reads", "claude", 40, tall.replacen(row, &[row; QUESTION_LOOK].join("\n"), 1), Unseen::Part),
        ("its top on no screen", "claude", 40, format!("\x1b[?1049h{}", recorded("claude-2.1.358-command-34-rows-above")), Unseen::Part),
        ("a part left out", "claude", 50, recorded("claude-2.1.358-command-not-shown"), Unseen::Part),
        ("cut by Codex", "codex", 40, recorded("codex-0.180.0-command-cut"), Unseen::Part),
        ("an edit", "codex", 40, recorded("codex-0.180.0-edit-behind-a-link"), Unseen::Edit),
    ];
    hub.rt.block_on(async {
        let mut panes = Vec::new();
        for (what, program, rows, screen, unseen) in &cases {
            let pane = Pane::auto_approve(&hub, what, program, *rows).await;
            pane.draw(screen);
            panes.push((what, pane, *unseen));
        }
        let start = Instant::now();
        while start.elapsed() < WAIT && panes.iter().any(|(_, pane, _)| pane.cannot_see().is_none()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for (what, pane, unseen) in &mut panes {
            assert_eq!((pane.cannot_see(), pane.counting()), (Some(*unseen), false), "{what}");
            assert!(pane.host.try_recv().is_err(), "{what}: its host was asked or sent something");
            hub.typed(&pane.key);
            assert_eq!(pane.cannot_see(), None, "{what}: the person has taken it up");
        }
    });
}

/// Codex 0.180.0 drops its key hints once there is text in its field. Rex
/// then took the rest of that row for more of the text, and the message
/// stayed in the field (Ben, 2027-01-01: it "isn't hitting
/// enter/submitting when it types it"). One look 150 ms after the message
/// was all there was, too soon for a slow pane.
#[test]
fn keep_it_going_sends_the_message_it_typed_to_codex() {
    let hub = RexHub::test_offline(|_| {});
    let says = going().says;
    let [idle, typed, narrow_idle, narrow_typed] = ["idle", "typed", "narrow-idle", "narrow-typed"].map(|name| recorded(&format!("codex-0.180.0-{name}")));
    let first_half = typed.replace(&says[says.len() / 2..], "");
    hub.rt.block_on(async {
        for (name, idle, late, typed) in [("wide", &idle, &first_half, &typed), ("narrow", &narrow_idle, &narrow_idle, &narrow_typed)] {
            let mut pane = Pane::keep_going(&hub, name, "codex", idle).await;
            assert_eq!(pane.sent(WAIT).await.as_ref(), Some(&says), "{name}");
            pane.draw(late);
            assert_eq!(pane.sent(PAUSE).await, None, "{name}: the message isn't all there");
            pane.draw(typed);
            assert_eq!(pane.sent(WAIT).await.as_deref(), Some("\r"), "{name}");
            // That Return was lost: the message is still there.
            assert_eq!(pane.sent(WAIT).await.as_deref(), Some("\r"), "{name}");
        }

        // Another client, or an older one, left it there.
        let mut pane = Pane::keep_going(&hub, "left there", "codex", &typed).await;
        assert_eq!(pane.sent(WAIT).await.as_deref(), Some("\r"), "the message must not be typed twice");
    });
}

/// Something else can have the keyboard by the time the message shows. Its
/// Return waits until the message stands alone in the field. The person's
/// own key ends that wait, and a click in the pane doesn't.
#[test]
fn keep_it_going_presses_return_on_nothing_but_its_message() {
    let hub = RexHub::test_offline(|_| {});
    let says = going().says;
    let rule = "─".repeat(120);
    let field = |text: &str| format!("{rule}\n❯ {text}\n{rule}\n  ? for shortcuts");
    hub.rt.block_on(async {
        for (meanwhile, screen) in [
            ("feedback", format!("  1 to review · 2 to send · 0 to dismiss\n{}", field(&says))),
            ("a question", "Do you want to proceed?\n ❯ 1. Yes\n   2. No\n Esc to cancel".to_owned()),
            ("another draft", field("my new draft")),
            ("nothing yet", field("")),
            ("a click", field("")),
            ("a key", field("")),
        ] {
            let mut pane = Pane::keep_going(&hub, meanwhile, "claude", &field("")).await;
            assert_eq!(pane.sent(WAIT).await.as_ref(), Some(&says), "{meanwhile}");
            pane.draw(&screen);
            match meanwhile {
                "a click" => hub.inner.agent_touched(&pane.key),
                "a key" => hub.typed(&pane.key),
                _ => {}
            }
            assert_eq!(pane.sent(PAUSE).await, None, "{meanwhile}");
            pane.draw(&field(&says));
            if meanwhile == "a key" {
                assert_eq!(pane.sent(PAUSE).await, None, "the person is typing");
            } else {
                assert_eq!(pane.sent(WAIT).await.as_deref(), Some("\r"), "after {meanwhile}");
            }
        }
    });
}
