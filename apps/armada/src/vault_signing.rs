//! Signing requests are live, separate from saved Activity and its unread cursor.
//! Each sheet keeps its own ticket. Even a reconnect with the same question ID
//! cannot redirect a click to another connection.

use super::*;
use olo_armada_proto::{SigningQuestion, VaultKeyUse};
use olo_kit::{
    WindowHandle,
    widgets::{TextView, text_view},
};
use std::{sync::Weak, time::Duration};

#[derive(Clone)]
pub(super) struct Initial {
    pub(super) offset: i64,
    pub(super) questions: Vec<(String, SigningQuestion)>,
}

#[derive(Default)]
pub(super) struct Signing {
    offsets: HashMap<String, i64>,
    entries: Vec<Pending>,
    deadline: Option<(i64, olo_kit::TimerId)>,
    #[cfg(test)]
    invalidations: usize,
}

pub(super) struct Ticket {
    host: String,
    tree: String,
    conn: Weak<ArmadaConn>,
    question: SigningQuestion,
    // Local time for display and timers. The daemon enforces its own deadline.
    expires: i64,
}

struct Pending {
    ticket: Arc<Ticket>,
    sheet: Option<WindowHandle<Review>>,
    state: State,
}

#[derive(PartialEq)]
enum State {
    Open,
    Sending,
    Withdrawn,
}

impl Pending {
    // An answer already sent may have reached the host before its deadline.
    // Hide the row, but let the reply decide what the sheet should say.
    fn withdraw(&mut self) -> bool {
        if self.state == State::Open {
            return false;
        }
        self.state = State::Withdrawn;
        true
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(sheet) = &self.sheet {
            sheet.messenger().send(Event::Ended);
        }
    }
}

#[derive(Clone)]
pub(super) enum Message {
    Open(Arc<Ticket>),
    Answer(Arc<Ticket>, bool),
    Sent(Arc<Ticket>, bool, Result<(), String>),
}

impl Signing {
    pub(super) fn start(&mut self, host: &str, conn: &Arc<ArmadaConn>, initial: Option<Initial>, cx: &mut Cx<ArmadaApp>) {
        let before = self.entries.len();
        self.entries.retain(|e| e.ticket.host != host);
        let mut changed = self.entries.len() != before;
        self.offsets.remove(host);
        if let Some(initial) = initial {
            self.offsets.insert(host.into(), initial.offset);
            for (tree, q) in initial.questions {
                if self.add(host, conn, &tree, q) {
                    changed = true;
                }
            }
        }
        self.schedule_changed(cx, changed);
    }

    pub(super) fn local_time(&self, host: &str, time: i64) -> i64 {
        time.saturating_add(self.offsets.get(host).copied().unwrap_or_default())
    }

    fn add(&mut self, host: &str, conn: &Arc<ArmadaConn>, tree: &str, question: SigningQuestion) -> bool {
        if self.entries.iter().filter(|e| e.ticket.host == host && e.state != State::Withdrawn).count() >= 32
            || self.entries.iter().any(|e| e.ticket.host == host && e.ticket.tree == tree && e.ticket.question.id == question.id)
        {
            return false;
        }
        let expires = self.local_time(host, question.expires);
        let ticket = Arc::new(Ticket { expires, host: host.into(), tree: tree.into(), conn: Arc::downgrade(conn), question });
        self.entries.push(Pending { ticket, sheet: None, state: State::Open });
        true
    }

    pub(super) fn observe(&mut self, host: &str, conn: &Arc<ArmadaConn>, push: &ServerPush, cx: &mut Cx<ArmadaApp>) {
        let changed = match push {
            ServerPush::VaultUpdated(v) if self.offsets.contains_key(host) => {
                let mut changed = false;
                self.entries.retain_mut(|e| {
                    if e.ticket.host != host || e.ticket.tree != v.tree_id || v.signing_questions.contains(&e.ticket.question) {
                        return true;
                    }
                    if e.state != State::Withdrawn {
                        changed = true;
                    }
                    e.withdraw()
                });
                for q in &v.signing_questions {
                    if self.add(host, conn, &v.tree_id, q.clone()) {
                        changed = true;
                    }
                }
                changed
            }
            ServerPush::TreesUpdated(trees) => {
                let before = self.entries.len();
                self.entries.retain(|e| e.ticket.host != host || trees.iter().any(|t| t.tree_id == e.ticket.tree));
                self.entries.len() != before
            }
            _ => return,
        };
        if changed {
            self.schedule_changed(cx, true);
        }
    }

    pub(super) fn remove_host(&mut self, host: &str, cx: &mut Cx<ArmadaApp>) {
        self.offsets.remove(host);
        let before = self.entries.len();
        self.entries.retain(|e| e.ticket.host != host);
        let changed = self.entries.len() != before;
        if changed || self.deadline.is_some() {
            self.schedule_changed(cx, changed);
        }
    }

    fn schedule(&mut self, cx: &mut Cx<ArmadaApp>) {
        self.schedule_changed(cx, false);
    }

    fn schedule_changed(&mut self, cx: &mut Cx<ArmadaApp>, membership_changed: bool) {
        if self.entries.is_empty() && self.deadline.is_none() {
            if membership_changed {
                #[cfg(test)]
                {
                    self.invalidations += 1;
                }
                cx.invalidate();
            }
            return;
        }
        let now = olo_armada_proto::now_ms();
        let mut expired = false;
        self.entries.retain_mut(|e| {
            if e.ticket.expires > now {
                return true;
            }
            if e.state != State::Withdrawn {
                expired = true;
            }
            e.withdraw()
        });
        let earliest = self.entries.iter().filter(|e| e.state != State::Withdrawn).map(|e| e.ticket.expires).min();
        let deadline_changed = earliest != self.deadline.as_ref().map(|&(end, _)| end);
        if deadline_changed {
            if let Some((_, timer)) = self.deadline.take() {
                cx.cancel(timer);
            }
            if let Some(end) = earliest {
                let timer = cx.after_do(Duration::from_millis((end - now) as u64), |app, cx| {
                    app.signing.deadline = None;
                    app.signing.schedule(cx);
                });
                self.deadline = Some((end, timer));
            }
        }
        if membership_changed || deadline_changed || expired {
            #[cfg(test)]
            {
                self.invalidations += 1;
            }
            cx.invalidate();
        }
    }

    pub(super) fn project<'a>(&'a self, host: &'a str, tree: &'a str) -> impl Iterator<Item = &'a SigningQuestion> + Clone {
        self.entries.iter().filter(move |e| e.state != State::Withdrawn && e.ticket.host == host && e.ticket.tree == tree).map(|e| &e.ticket.question)
    }
}

impl ArmadaApp {
    pub(super) fn signing_count(&self) -> u64 {
        match (&self.connected_host_id, &self.active_tree) {
            (Some(h), Some(t)) => self.signing.project(h, t).count() as u64,
            _ => 0,
        }
    }

    // Align the review button with the project picker in the sidebar,
    // including its shorter header in a horizontal third.
    pub(super) fn signing_gap(&self, cx: &Cx<Self>) -> f32 {
        let available = f32::from(cx.viewport_size().height) - olo_kit::menu::BAR_HEIGHT - if self.standalone_csd { CSD_BAR_HEIGHT } else { 0. };
        m::WINDOW_INSET / 2. - shell::picker_gap(shell::header_height(available))
    }

    pub(super) fn signing_row(&self, cx: &Cx<Self>) -> Option<Element> {
        let host = self.connected_host_id.as_ref()?;
        let tree = self.active_tree.as_ref()?;
        let tickets: Vec<_> = self.signing.entries.iter().filter(|e| e.state != State::Withdrawn && &e.ticket.host == host && &e.ticket.tree == tree).map(|e| e.ticket.clone()).collect();
        let first = tickets.first()?.clone();
        let caption = |ticket: &Arc<Ticket>| {
            let q = &ticket.question;
            olo_kit::tr!("{} wants to sign {} {}", q.handle, q.repo, q.tag)
        };
        let mut row = div().w_full().flex().items_center().gap(px(m::SPACING)).h(px(m::CONTROL_HEIGHT)).flex_shrink_0();
        if tickets.len() == 1 {
            row = row
                .child(div().flex_1().min_w_0().child(StringView::new(caption(&first)).bold(true).cut_words(true)))
                .child(Button::new("Review…").on_click(cx.msg(Msg::Signing(Message::Open(first)))));
        } else {
            let labels: Vec<SharedString> = tickets.iter().map(|t| format!("{} · {}", caption(t), t.question.item_id).into()).collect();
            row = row.child(
                div().flex_1().min_w_0().child(
                    MenuField::new("review-signing", labels, usize::MAX)
                        .empty(olo_kit::words::count(tickets.len() as u64, "1 signing request", "{n} signing requests"))
                        .label("Review signing:")
                        .on_change(cx.msg_with(move |i: &usize| Msg::Signing(Message::Open(tickets[*i].clone())))),
                ),
            );
        }
        Some(row.into_element())
    }

    pub(super) fn review_from_helm(&mut self, host: &str, tree: &str, id: &str, cx: &mut Cx<Self>) {
        if let Some(e) = self.signing.entries.iter().find(|e| e.ticket.host == host && e.ticket.tree == tree && e.ticket.question.id == id) {
            self.signing_message(Message::Open(e.ticket.clone()), cx);
        }
    }

    pub(super) fn signing_message(&mut self, message: Message, cx: &mut Cx<Self>) {
        let ticket = match &message {
            Message::Open(t) | Message::Answer(t, _) | Message::Sent(t, _, _) => t.clone(),
        };
        let Some(entry) = self.signing.entries.iter_mut().find(|e| Arc::ptr_eq(&e.ticket, &ticket)) else { return };
        let Some(conn) = self.connections.route(&ticket.host).filter(|c| Weak::ptr_eq(&ticket.conn, &Arc::downgrade(c))) else { return };
        if !matches!(message, Message::Sent(..)) && ticket.expires <= olo_armada_proto::now_ms() {
            self.signing.schedule(cx);
            return;
        }
        match message {
            Message::Open(_) => {
                if let Some(sheet) = entry.sheet.as_ref().filter(|s| s.is_open()) {
                    sheet.with(|cx| cx.activate_window());
                } else if entry.state == State::Open {
                    let Some(host) = self.config.hosts.iter().find(|h| h.id == ticket.host) else { return };
                    let title = self
                        .vault
                        .items
                        .iter()
                        .find(|item| {
                            self.connected_host_id.as_ref() == Some(&ticket.host)
                                && item.tree_id == ticket.tree
                                && item.item_id == ticket.question.item_id
                                && item.key_use == Some(VaultKeyUse::Signing(ticket.question.role))
                        })
                        .map(|item| item.title.clone());
                    let trees =
                        if self.connected_host_id.as_ref() == Some(&ticket.host) { self.trees.as_slice() } else { self.connections.listing(&ticket.host).map_or(&[][..], |s| s.trees.as_slice()) };
                    let project = trees.iter().find(|t| t.tree_id == ticket.tree).map(projects::name).filter(|name| !name.is_empty()).unwrap_or(&ticket.tree).to_owned();
                    entry.sheet = Some(Review::open(ticket, host.shown_label().to_string(), project, title, cx.messenger()));
                }
            }
            Message::Answer(_, allow) => {
                if entry.state != State::Open {
                    return;
                }
                entry.state = State::Sending;
                let request = Request::VaultAnswer { tree_id: ticket.tree.clone(), question_id: ticket.question.id.clone(), allow };
                cx.work(move || conn.call(request).map(|_| ()), move |result| Msg::Signing(Message::Sent(ticket, allow, result)));
            }
            Message::Sent(_, allow, result) => {
                if let Err(err) = result {
                    if let Some(sheet) = entry.sheet.take() {
                        sheet.messenger().send(if entry.state == State::Withdrawn { Event::Ended } else { Event::Failed(err) });
                    }
                    if entry.state != State::Withdrawn {
                        entry.state = State::Open;
                        return;
                    }
                } else {
                    if let Some(sheet) = entry.sheet.take() {
                        sheet.messenger().send(Event::Close);
                    }
                    let q = &ticket.question;
                    let line = if allow {
                        olo_kit::tr!("Approved one signature for {} on {} {}.", q.handle, q.repo, q.tag)
                    } else {
                        olo_kit::tr!("Declined the signing request from {} for {} {}.", q.handle, q.repo, q.tag)
                    };
                    self.say(line, false, cx);
                }
                self.signing.entries.retain(|e| !Arc::ptr_eq(&e.ticket, &ticket));
                self.signing.schedule(cx);
            }
        }
    }
}

#[derive(Clone)]
enum Event {
    Shown,
    Enable,
    Tick,
    Answer(bool),
    Ended,
    Failed(String),
    Close,
}

struct Review {
    ticket: Arc<Ticket>,
    host: String,
    project: String,
    title: Option<String>,
    hashes: [Child<TextView>; 2],
    send: olo_kit::Messenger<Msg>,
    armed: bool,
    sending: bool,
    ended: Option<String>,
}

impl Review {
    fn open(ticket: Arc<Ticket>, host: String, project: String, title: Option<String>, send: olo_kit::Messenger<Msg>) -> WindowHandle<Self> {
        // (Fixed, as every short form is: HACKING, "Windows fit what they show".)
        open_window(WindowOptions { fixed: true, ..WindowOptions::new("Review Signing", 604.0, 1.0).dialog().child().fits_content() }, move |cx: &mut Cx<Self>| {
            let to = cx.messenger();
            cx.on_next_frame(move |cx| {
                cx.on_next_frame(move |_| {
                    to.send(Event::Shown);
                })
            });
            let q = &ticket.question;
            let hashes = [&q.fingerprint, &q.digest].map(|s| text_view(cx, |v| v.panel_well(true).mono(true).size(style::SMALL_SIZE).links(false).auto_hide(true).with_text(s.clone(), None)));
            Self { ticket, host, project, title, hashes, send, armed: false, sending: false, ended: None }
        })
    }

    fn remaining(&self, now: i64) -> u64 {
        self.ticket.expires.saturating_sub(now).clamp(0, 90000) as u64
    }

    fn end(&mut self, reason: String) {
        self.armed = false;
        self.ended = Some(reason);
    }
}

impl View for Review {
    type Message = Event;

    fn message(&mut self, event: Event, cx: &mut Cx<Self>) {
        let left = self.remaining(olo_armada_proto::now_ms());
        if matches!(event, Event::Close) {
            cx.close_window();
            return;
        }
        if self.ended.is_some() || (self.sending && matches!(event, Event::Tick)) {
            return;
        }
        if left == 0 {
            self.end(olo_kit::tr!("This signing request expired.").into());
        } else {
            match event {
                Event::Shown | Event::Tick => {
                    if matches!(event, Event::Shown) {
                        cx.after(Duration::from_millis(500), Event::Enable);
                    }
                    cx.after(Duration::from_millis((left - 1) % 1000 + 1), Event::Tick);
                }
                Event::Enable => self.armed = true,
                Event::Ended => self.end(olo_kit::tr!("This signing request was answered or cancelled.").into()),
                Event::Failed(why) => self.end(why),
                Event::Answer(allow) if self.armed && !self.sending => {
                    self.sending = true;
                    self.send.send(Msg::Signing(Message::Answer(self.ticket.clone(), allow)));
                }
                _ => return,
            }
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let q = &self.ticket.question;
        let seconds = self.remaining(olo_armada_proto::now_ms()).div_ceil(1000);
        let clock = chrono::DateTime::from_timestamp_millis(self.ticket.expires)
            .map(|t| olo_kit::when::clock_time(t.with_timezone(&chrono::Local).time(), olo_kit::when::twenty_four_hour(), true))
            .unwrap_or_default();
        let status = self
            .ended
            .clone()
            .unwrap_or_else(|| if self.sending { olo_kit::tr!("Sending answer…").into() } else { olo_kit::tr!("Expires in {} · {}", format!("{}:{:02}", seconds / 60, seconds % 60), clock) });
        let mut buttons = div().w_full().flex().items_center().gap(px(m::SPACING)).child(Button::new(if self.ended.is_some() { "Close" } else { "Back" }).on_click(cx.msg(Event::Close)));
        if self.ended.is_none() {
            let enabled = self.armed && !self.sending && seconds > 0;
            buttons = buttons
                .child(div().flex_1())
                .child(Button::new("Decline").enabled(enabled).on_click(cx.msg(Event::Answer(false))))
                .child(Button::new("Approve Once").enabled(enabled).on_click(cx.msg(Event::Answer(true))));
        }
        let hash = |i: usize| div().w_full().h(px(TextView::line_height_at(style::SMALL_SIZE) + 2.0 * m::TIGHT)).child(self.hashes[i].element());
        let labels = ["Repository", "Release tag", "Key"];
        let width = olo_kit::widgets::divider_for(&labels) + m::SPACING;
        let detail = |label: &'static str, value: String| {
            div()
                .w_full()
                .flex()
                .flex_row()
                .child(div().w(px(width)).flex_shrink_0().child(StringView::new(label).dim(true).wrap(true)))
                .child(div().flex_1().min_w_0().child(StringView::new(value).bold(true).wrap(true)))
        };
        let key = match &self.title {
            Some(title) => format!("{title} ({})", q.item_id),
            None => q.item_id.clone(),
        };
        let project = olo_kit::tr!("{} on {} · Run {}", self.project, self.host, q.spawn);
        let context = div()
            .w_full()
            .flex()
            .gap(px(m::SPACING))
            .child(div().flex_1().min_w_0().child(StringView::new(project).dim(true).wrap(true)))
            .child(div().max_w(px(300.)).child(StringView::new(status).dim(true).wrap(true)));
        let body = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .on_window_key_down(cx.listener(|_, e: &olo_kit::KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    cx.close_window();
                }
            }))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(m::TIGHT))
                    .child(StringView::new(olo_kit::tr!("Allow {} to sign this release?", q.handle)).size(style::PLAIN_SIZE + 3.).bold(true).wrap(true))
                    .child(context),
            )
            .child(crate::shell::rule())
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(m::TIGHT))
                    .child(detail(labels[0], q.repo.clone()))
                    .child(detail(labels[1], q.tag.clone()))
                    .child(detail(labels[2], format!("{} · {}", key, vault_key::label(VaultKeyUse::Signing(q.role))))),
            )
            .child(div().w_full().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new("Key fingerprint (SHA-256)").small(true).bold(true).dim(true)).child(hash(0)))
            .child(div().w_full().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new("Signing digest (SHA-256)").small(true).bold(true).dim(true)).child(hash(1)))
            .child(crate::shell::rule())
            .child(buttons);
        crate::dialog_csd_wrap(olo_kit::words::tr("Review Signing"), "vault-signing", body.into_element(), cx)
    }
}

#[cfg(test)]
#[test]
fn a_replaced_request_keeps_its_sheet_but_cannot_answer_the_next_one() {
    use crate::projects::test_host::{WAIT, ask, comes_to_show, project, serve, status};
    let Some(csd) = crate::projects::test_host::both_desktops("vault_signing::a_replaced_request_keeps_its_sheet_but_cannot_answer_the_next_one") else { return };
    let _lint = olo_kit::lint::Lint::new();
    let wait_closed = |sheet: &WindowHandle<Review>| {
        let deadline = std::time::Instant::now() + WAIT;
        while sheet.is_open() {
            assert!(std::time::Instant::now() < deadline, "the review did not close");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    for skew in [-120_000, 120_000] {
        let dir = crate::test_dir::TestDir::new("signing");
        let sock = dir.join("host.sock");
        let host_now = olo_armada_proto::now_ms() + skew;
        let question = SigningQuestion {
            requested_at: host_now,
            id: "first".into(),
            spawn: 3,
            item_id: "release".into(),
            handle: "publish".into(),
            role: olo_armada_proto::VaultReleaseRole::Ed25519,
            fingerprint: "SHA256:fixture".into(),
            repo: "sam/site".into(),
            tag: "v1".into(),
            digest: "de".repeat(32),
            expires: host_now + 90_000,
        };
        let first = question.clone();
        let asked = serve(&sock, move |req| {
            let mut status = status(true);
            status.vault_pending = true;
            let trees = vec![project("site", "Site", 0)];
            Ok(match req {
                Request::Hello { .. } => ResponseData::Hello { status, profile: Default::default(), trees, presence: Vec::new(), queued_notifications: Vec::new() },
                Request::DaemonStatus => ResponseData::DaemonStatus(status),
                Request::TreeList => ResponseData::Trees(trees),
                Request::VaultPending => {
                    let expired = SigningQuestion { id: "expired".into(), expires: host_now - 1, ..first.clone() };
                    ResponseData::VaultPending { now_ms: host_now, questions: vec![("site".into(), first.clone()), ("site".into(), expired)] }
                }
                Request::AgentList { .. } => ResponseData::Agents(vec![]),
                _ => ResponseData::Ok,
            })
        });
        let entry: HostEntry = serde_json::from_value(serde_json::json!({"id":"A","label":"Studio","address":"local","socket_path":sock})).unwrap();
        let mut config = ClientConfig { active_host_id: Some(entry.id.clone()), hosts: vec![entry], ..Default::default() };
        config.user.handle = "dana".into();
        let window = open_window(WindowOptions::new("Olo Agent Armada", 1060., 680.), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, |app, cx| app.message(Msg::SelectTab(MainTab::Vault.index()), cx));
        assert!(comes_to_show(&window, "publish wants to sign sam/site v1"));
        let open = || {
            ask(&window, |app, cx| {
                app.review_from_helm("A", "site", "first", cx);
                let e = &app.signing.entries[0];
                (e.ticket.clone(), e.sheet.clone().unwrap())
            })
        };
        let (_, dismissed) = open();
        assert!(comes_to_show(&dismissed, "Approve Once"));
        assert!(comes_to_show(&dismissed, "Site on Studio · Run 3"));
        // The host sent one expired question and one with its full 90 seconds.
        // Use the instant of receipt, independent of how long drawing took.
        let receipt = ask(&window, move |app, _| app.signing.local_time("A", host_now));
        assert_eq!(ask(&dismissed, move |view, _| view.remaining(receipt)), 90_000);
        // Escape closes the sheet, and a closed window never draws again, so
        // `ask` would wait for a draw that never comes. Send it with `update`,
        // wait until it is on the sheet's queue, then until the sheet closes.
        let (sent, queued) = std::sync::mpsc::channel();
        dismissed.update(move |_, cx| {
            let _ = sent.send(cx.headless_key("escape"));
        });
        queued.recv_timeout(WAIT).expect("the sheet runs the update").recv_timeout(WAIT).expect("Escape reaches the sheet's queue");
        wait_closed(&dismissed);
        let (first, sheet) = open();
        assert!(comes_to_show(&sheet, "Approve Once"));
        let next = ask(&window, move |app, cx| {
            let conn = app.connections.route("A").unwrap();
            let mut second = question;
            second.id = "second".into();
            let vault = VaultSnapshot { tree_id: "site".into(), signing_questions: vec![second], ..Default::default() };
            app.signing.observe("A", &conn, &ServerPush::VaultUpdated(vault), cx);
            app.signing_message(Message::Answer(first, true), cx);
            app.signing.entries[0].ticket.clone()
        });
        assert!(comes_to_show(&sheet, "This signing request was answered or cancelled."));
        assert_eq!(crate::projects::test_host::dialog_buttons(&sheet, csd), ["Close"]);
        sheet.close();
        let answered = ask(&window, |app, cx| {
            app.review_from_helm("A", "site", "second", cx);
            app.signing.entries[0].sheet.clone().unwrap()
        });
        assert!(comes_to_show(&answered, "Decline"));
        ask(&window, move |app, cx| {
            app.signing_message(Message::Answer(next, false), cx);
            // Deliver the daemon's removal before the answer callback.
            let conn = app.connections.route("A").unwrap();
            let empty = VaultSnapshot { tree_id: "site".into(), ..Default::default() };
            app.signing.observe("A", &conn, &ServerPush::VaultUpdated(empty), cx);
            assert_eq!(app.signing_count(), 0);
        });
        loop {
            if let Request::VaultAnswer { tree_id, question_id, allow } = asked.recv_timeout(WAIT).unwrap() {
                assert_eq!((tree_id.as_str(), question_id.as_str(), allow), ("site", "second", false));
                break;
            }
        }
        wait_closed(&answered);
        assert!(ask(&window, |app, _| app.toast.as_ref().is_some_and(|(line, failed)| !failed && line.contains("sam/site"))));
        window.close();
    }
}

#[cfg(test)]
#[test]
fn observe_invalidates_on_second_host_later_deadline_and_same_count_replacement() {
    use crate::projects::test_host::WAIT;
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("signing-multi-replace");
    let sock = dir.join("unused.sock");
    let user = olo_armada_proto::UserIdentity { handle: "dana".into(), email: String::new(), display_name: String::new(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
    let conn_a = Arc::new(ArmadaConn::LocalUnix { sock_path: sock.clone(), user: user.clone(), next_id: Arc::default(), wait: crate::transport::ANSWER_WAIT });
    let conn_b = Arc::new(ArmadaConn::LocalUnix { sock_path: sock, user, next_id: Arc::default(), wait: crate::transport::ANSWER_WAIT });
    let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
    let window = open_window(WindowOptions::new("Signing Multi", 800., 600.), move |cx| ArmadaApp::with_config(None, config, cx));
    let (tx, rx) = std::sync::mpsc::channel();
    window.update(move |app, cx| {
        let now = olo_armada_proto::now_ms();
        app.signing.offsets.insert("A".into(), 0);
        app.signing.offsets.insert("B".into(), 0);
        let mk = |id: &str, exp: i64| SigningQuestion {
            requested_at: now,
            id: id.into(),
            spawn: 1,
            item_id: "rel".into(),
            handle: "pub".into(),
            role: olo_armada_proto::VaultReleaseRole::Ed25519,
            fingerprint: "SHA256:x".into(),
            repo: "r/a".into(),
            tag: "v1".into(),
            digest: "ab".repeat(32),
            expires: exp,
        };
        let t1_exp = now + 60_000;
        let t1b_exp = now + 180_000;
        let t2_exp = now + 120_000;
        // Host A adds ticket 1 (expires at +60s).
        app.signing.observe("A", &conn_a, &ServerPush::VaultUpdated(VaultSnapshot { tree_id: "site".into(), signing_questions: vec![mk("q1", t1_exp)], ..Default::default() }), cx);
        let d_after_1 = app.signing.deadline.map(|(end, _)| end);
        let inv_after_1 = app.signing.invalidations;
        // Host B adds ticket 2 with a LATER deadline (+120s): must invalidate even though earliest deadline is unchanged.
        app.signing.observe("B", &conn_b, &ServerPush::VaultUpdated(VaultSnapshot { tree_id: "site".into(), signing_questions: vec![mk("q2", t2_exp)], ..Default::default() }), cx);
        let open_after_b = app.signing.entries.iter().filter(|e| e.state != State::Withdrawn).count();
        let inv_after_b = app.signing.invalidations;
        // Host A replaces ticket 1 (+60s) with ticket 1b (+180s) in one VaultUpdated (same open count!).
        app.signing.observe("A", &conn_a, &ServerPush::VaultUpdated(VaultSnapshot { tree_id: "site".into(), signing_questions: vec![mk("q1b", t1b_exp)], ..Default::default() }), cx);
        // Earliest open deadline must now move from +60s to +120s (Host B's q2) and invalidate again.
        let d_after_replace = app.signing.deadline.map(|(end, _)| end);
        let inv_after_replace = app.signing.invalidations;
        let _ = tx.send((d_after_1, open_after_b, d_after_replace, t1_exp, t2_exp, inv_after_1, inv_after_b, inv_after_replace));
    });
    let (d1, open_b, d_rep, t1_exp, t2_exp, inv1, inv_b, inv_rep) = rx.recv_timeout(WAIT).unwrap();
    window.close();
    assert_eq!(d1, Some(t1_exp));
    assert_eq!(open_b, 2);
    assert!(inv_b > inv1, "adding a second host's ticket with a later deadline must invalidate ({inv1} -> {inv_b})");
    assert_eq!(d_rep, Some(t2_exp), "same-count ticket replacement must reschedule deadline from {t1_exp} to {t2_exp}");
    assert!(inv_rep > inv_b, "same-count ticket replacement must invalidate ({inv_b} -> {inv_rep})");
}
