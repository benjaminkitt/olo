//! View ▸ Terminal ▸ Scrollback on This Host: how many lines of history every terminal on the
//! host keeps, one number for the host that its daemon keeps
//! ([`Request::DaemonScrollback`]). More takes effect at once; fewer removes the older lines
//! of every terminal for everyone, so it asks first, as Remove Agent's alert does, and so
//! does a raise the host refused as fewer (another person raised it further meanwhile). The
//! check follows the host as it says ([`ServerPush::ScrollbackChanged`]). What was asked or
//! read of the host before a push of the number leaves the pushed number as it is. This
//! window's own copies of its terminals follow each terminal's own word
//! ([`ServerPush::PtyScrollback`]), in its place among what the terminal wrote.
//!
//! [`ServerPush::ScrollbackChanged`]: olo_armada_proto::ServerPush::ScrollbackChanged
//! [`ServerPush::PtyScrollback`]: olo_armada_proto::ServerPush::PtyScrollback

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use olo_armada_proto::{DaemonStatus, Request, ResponseData};
use olo_kit::widgets::Alert;
use olo_kit::{Cx, LocalWindow, Menu, View as _, words};
use olo_kit_base::words::of_said;

use crate::transport::ArmadaConn;
use crate::{ArmadaApp, HostName, Msg};

/// The three choices the menu offers. A number set otherwise (`oa daemon scrollback`) is a
/// fourth, in its place by size.
const CHOICES: [u32; 3] = [10_000, 25_000, 50_000];

/// The menu's command for `lines`.
const COMMAND: &str = "term.scrollback:";

#[derive(Clone)]
pub(crate) enum ScrollbackMsg {
    /// A number chosen in the menu.
    Chosen(u32),
    /// The alert `.0` asked about keeping fewer lines answered: Keep (`.1`), or Cancel or
    /// closed.
    Answered(u64, bool),
    /// The host's answer to a change asked of it: its status, or why not (the refusal's
    /// code, empty where there was no answer, and its words).
    Set(Asked, Result<Box<DaemonStatus>, (String, String)>),
}

/// A change asked of the host: on which connection, with how many pushes applied
/// ([`crate::pushed::Pushed::count`]), the lines, and whether the person was asked.
#[derive(Clone)]
pub(crate) struct Asked {
    from: Weak<ArmadaConn>,
    pushed: u64,
    lines: u32,
    lower: bool,
}

/// The alert asking about keeping fewer lines, while it is open.
pub(crate) struct LowerAlert {
    serial: u64,
    /// The connection it was opened on: its Keep asks nothing of another.
    from: Weak<ArmadaConn>,
    lines: u32,
    #[cfg(test)]
    pub(crate) said: String,
    window: Option<LocalWindow<Alert>>,
}

/// "25,000 Lines", in the reader's language.
fn lines_item(lines: u32) -> String {
    words::grouped_count(lines.into(), "{n} Lines", "{n} Lines")
}

impl ArmadaApp {
    /// How many lines the connected host's terminals keep: none with no host connected, or
    /// where its daemon is too old to keep the number.
    fn host_scrollback(&self) -> Option<u32> {
        self.status.as_ref().filter(|_| self.conn.is_some()).and_then(|s| s.scrollback_lines)
    }

    /// View ▸ Terminal's Scrollback on This Host: the three choices and the host's own where
    /// it is another, its value checked. Where no host is connected, or the host's daemon is
    /// too old to keep it, every item is off, so the submenu is too (the update bar says an
    /// older daemon needs updating).
    pub(crate) fn scrollback_menu(&self) -> Menu {
        let host = self.host_scrollback();
        let mut menu = Menu::new("Scrollback on This Host");
        let mut shown = CHOICES.to_vec();
        if let Some(lines) = host.filter(|n| !CHOICES.contains(n)) {
            shown.push(lines);
            shown.sort_unstable();
        }
        for lines in shown {
            menu = menu.item(lines_item(lines), format!("{COMMAND}{lines}")).checked(host == Some(lines)).enabled(host.is_some());
        }
        menu
    }

    /// The menu command `command`, where it is one of Scrollback on This Host's.
    pub(crate) fn scrollback_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let Some(lines) = command.strip_prefix(COMMAND).and_then(|n| n.parse().ok()) else { return false };
        self.message(Msg::Scrollback(ScrollbackMsg::Chosen(lines)), cx);
        true
    }

    pub(crate) fn scrollback_message(&mut self, msg: ScrollbackMsg, cx: &mut Cx<Self>) {
        match msg {
            ScrollbackMsg::Chosen(lines) => {
                let Some(now) = self.host_scrollback() else { return };
                if lines > now {
                    self.set_scrollback(lines, false, cx);
                } else if lines < now {
                    self.ask_to_lower(lines, cx);
                }
            }
            ScrollbackMsg::Answered(serial, keep) => {
                let Some(open) = self.lowering.take_if(|open| open.serial == serial) else { return };
                if let Some(window) = open.window.filter(|window| window.is_open(cx)) {
                    window.close(cx);
                }
                if keep && self.still_connected_by(&open.from) && self.host_scrollback().is_some() {
                    self.set_scrollback(open.lines, true, cx);
                }
            }
            // (Of a connection the window has left since, to another host or back to this one.)
            ScrollbackMsg::Set(asked, _) if !self.still_connected_by(&asked.from) => {}
            ScrollbackMsg::Set(asked, Ok(status)) => {
                let Some(lines) = status.scrollback_lines else { return };
                // (A push since the change was asked is the host's newer word, its own or another
                // person's: the answer leaves it be.)
                if !self.pushed.scrollback_since(asked.pushed) {
                    self.scrollback_changed(lines, cx);
                }
                // (Said where the host keeps what was asked: not where another person's change
                // came after it.)
                if self.host_scrollback() == Some(lines) {
                    let said = match HostName::of(self.connected_host.as_ref()).in_sentence() {
                        Some(host) => words::fill(&words::grouped_count(lines.into(), "Scrollback on {} is now {n} lines.", "Scrollback on {} is now {n} lines."), &[&host]),
                        None => words::grouped_count(lines.into(), "Scrollback on this computer is now {n} lines.", "Scrollback on this computer is now {n} lines."),
                    };
                    self.say(said, false, cx);
                }
            }
            // (Refused as fewer than the host keeps, another person having raised it meanwhile:
            // asked as fewer is, unless the host is on the number asked by now.)
            ScrollbackMsg::Set(asked, Err((code, _))) if code == "scrollback_lowers" && !asked.lower => {
                if self.host_scrollback() != Some(asked.lines) {
                    self.ask_to_lower(asked.lines, cx);
                }
            }
            ScrollbackMsg::Set(_, Err((_, why))) => self.say(of_said(&why), true, cx),
        }
    }

    /// The host keeps `lines` lines now, as its push or its answer to a change says: the
    /// window's status says so, and the menu's check with it.
    pub(crate) fn scrollback_changed(&mut self, lines: u32, cx: &mut Cx<Self>) {
        if let Some(status) = &mut self.status {
            status.scrollback_lines = Some(lines);
        }
        cx.invalidate();
    }

    /// `status`, read of the host when the window had applied `asked` pushes, with the
    /// window's number of lines where one was pushed since: the push's is the newer.
    pub(crate) fn scrollback_as_pushed(&self, status: &mut DaemonStatus, asked: u64) {
        if self.pushed.scrollback_since(asked)
            && let Some(lines) = self.status.as_ref().and_then(|s| s.scrollback_lines)
        {
            status.scrollback_lines = Some(lines);
        }
    }

    /// The host asked to keep `lines` lines (`lower`: fewer than now, the person asked), on
    /// a worker.
    fn set_scrollback(&mut self, lines: u32, lower: bool, cx: &mut Cx<Self>) {
        let Some(conn) = self.conn.clone() else { return };
        let asked = Asked { from: Arc::downgrade(&conn), pushed: self.pushed.count(), lines, lower };
        cx.work(
            move || {
                let answer = match conn.call_reply(Request::DaemonScrollback { lines, lower }) {
                    Ok(reply) if reply.ok => match reply.data {
                        Some(ResponseData::DaemonStatus(status)) => Ok(Box::new(status)),
                        _ => Err((String::new(), words::tr("The host answered something else.").to_owned())),
                    },
                    Ok(reply) => Err((reply.error_code.unwrap_or_default(), reply.error.unwrap_or_default())),
                    Err(e) => Err((String::new(), e)),
                };
                (asked, answer)
            },
            |(asked, answer)| Msg::Scrollback(ScrollbackMsg::Set(asked, answer)),
        );
    }

    /// Fewer lines asked for: what that removes said, and the change made only on Keep.
    fn ask_to_lower(&mut self, lines: u32, cx: &mut Cx<Self>) {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let Some(conn) = self.conn.as_ref().map(Arc::downgrade) else { return };
        self.close_lower_alert(cx);
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let n = u64::from(lines);
        let said = match HostName::of(self.connected_host.as_ref()).in_sentence() {
            Some(host) => format!(
                "{}\n\n{}",
                olo_kit::tr!("Keep less scrollback on {}?", host),
                words::grouped_count(
                    n,
                    "Every terminal on this host will keep its newest {n} lines. Older lines are removed for everyone who uses it.",
                    "Every terminal on this host will keep its newest {n} lines. Older lines are removed for everyone who uses it."
                )
            ),
            None => format!(
                "{}\n\n{}",
                words::tr("Keep less scrollback on this computer?"),
                words::grouped_count(
                    n,
                    "Every terminal on this computer will keep its newest {n} lines. Older lines are removed for everyone who uses it.",
                    "Every terminal on this computer will keep its newest {n} lines. Older lines are removed for everyone who uses it."
                )
            ),
        };
        let keep = words::grouped_count(n, "Keep {n} Lines", "Keep {n} Lines");
        let to = cx.messenger();
        // (Cancel last: the default, Return's, and Escape's; Keep never the default.)
        let window = olo_kit::widgets::open_alert(cx, "Olo Agent Armada", "warning", &said, &[keep.as_str(), "Cancel"], move |choice, _| {
            to.send(Msg::Scrollback(ScrollbackMsg::Answered(serial, *choice == Some(0))));
        });
        self.lowering = Some(LowerAlert {
            serial,
            from: conn,
            lines,
            #[cfg(test)]
            said,
            window,
        });
    }

    /// The alert about keeping fewer lines, open, closed unanswered: as the person asks for
    /// another number, and as the window leaves its host or loses it.
    pub(crate) fn close_lower_alert(&mut self, cx: &mut Cx<Self>) {
        if let Some(window) = self.lowering.take().and_then(|open| open.window)
            && window.is_open(cx)
        {
            window.close(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Instant;

    use olo_armada_proto::{AuthLevel, ServerPush, UserIdentity};
    use olo_kit::widgets::alert::AlertMessage;
    use olo_kit::{WindowHandle, WindowOptions};

    use super::*;
    use crate::config::{ClientConfig, HostEntry};
    use crate::projects::test_host::{WAIT, alone_in, ask, drained, serve, status};
    use crate::test_dir::TestDir;
    use crate::transport::ArmadaConn;

    /// The host the window is connected to: “Cedar”, or this computer.
    #[derive(Clone, Copy, PartialEq)]
    enum On {
        Cedar,
        Here,
    }

    /// A connection to the fake daemon at `sock`.
    fn conn_to(sock: &std::path::Path) -> Arc<ArmadaConn> {
        let user = UserIdentity { handle: "zoe".into(), email: String::new(), display_name: String::new(), auth_level: AuthLevel::LocalPeer { uid: 0 } };
        Arc::new(ArmadaConn::LocalUnix { sock_path: sock.to_owned(), user, next_id: Default::default(), wait: crate::transport::ANSWER_WAIT })
    }

    /// The app connected to `on`, whose daemon keeps `keeps` (none: one older than the
    /// setting) and changes it as a daemon does (fewer refused unless the person was asked),
    /// the window showing `shown`: the window, what the host is asked, and its folder.
    fn host_on(on: On, shown: Option<u32>, keeps: Option<u32>) -> (WindowHandle<ArmadaApp>, mpsc::Receiver<Request>, TestDir) {
        let dir = TestDir::new("scrollback-test");
        let sock = dir.join("d.sock");
        let host = Arc::new(Mutex::new(keeps));
        let asked = serve(&sock, move |request| match request {
            Request::DaemonScrollback { lines, lower } => {
                let mut kept = host.lock().unwrap();
                if kept.is_some_and(|now| *lines < now) && !lower {
                    return Err(("scrollback_lowers".into(), "Every terminal on this host will keep its newest lines.".into()));
                }
                *kept = Some(*lines);
                Ok(ResponseData::DaemonStatus(DaemonStatus { scrollback_lines: Some(*lines), ..status(true) }))
            }
            _ => Ok(ResponseData::Ok),
        });
        let conn = conn_to(&sock);
        let entry = match on {
            On::Cedar => serde_json::json!({ "id": "h-cedar", "label": "Cedar", "address": "zoe@cedar.example.invalid" }),
            On::Here => serde_json::json!({ "id": "h-here", "label": crate::config::THIS_COMPUTER, "address": "local" }),
        };
        let host: HostEntry = serde_json::from_value(entry).unwrap();
        // (No host in the window's settings as it starts, which it would dial: the host is put
        // in once it is up, as connected through the fake daemon's socket.)
        let config = ClientConfig { hosts: Vec::new(), active_host_id: None, ..Default::default() };
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 680.0), move |cx| ArmadaApp::with_config(None, config, cx));
        ask(&window, move |app, cx| {
            app.config.hosts = vec![host.clone()];
            app.conn = Some(conn);
            app.connected_host_id = Some(host.id.clone());
            app.connected_host = Some(host);
            app.status = Some(DaemonStatus { scrollback_lines: shown, ..status(true) });
            cx.invalidate();
        });
        (window, asked, dir)
    }

    /// [`host_on`] Cedar, the window showing what its daemon keeps.
    fn app_on(lines: Option<u32>) -> (WindowHandle<ArmadaApp>, mpsc::Receiver<Request>, TestDir) {
        host_on(On::Cedar, lines, lines)
    }

    /// View ▸ Terminal ▸ Scrollback on This Host as the window's menu bar gives it to the
    /// command palette and to agents: each row's words, whether it is checked and whether it
    /// can be chosen.
    fn shown(window: &WindowHandle<ArmadaApp>) -> Vec<(String, bool, bool)> {
        ask(window, |app, cx| {
            let bar = app.menus(cx);
            bar.iter()
                .flat_map(|menu| menu.entries("olo.armada").entries)
                .filter(|row| row.path == ["View", "Terminal", "Scrollback on This Host"])
                .map(|row| (row.label, row.checked, row.enabled))
                .collect()
        })
    }

    /// The number the menu checks.
    fn checked(window: &WindowHandle<ArmadaApp>) -> Option<String> {
        shown(window).into_iter().find(|(_, checked, _)| *checked).map(|(words, ..)| words)
    }

    fn choose(window: &WindowHandle<ArmadaApp>, lines: u32) {
        ask(window, move |app, cx| app.message(Msg::Scrollback(ScrollbackMsg::Chosen(lines)), cx));
    }

    fn push(window: &WindowHandle<ArmadaApp>, lines: u32) {
        ask(window, move |app, cx| app.message(Msg::Push(Box::new(ServerPush::ScrollbackChanged { lines })), cx));
    }

    /// What `read` reads of the app once it reads something, in time.
    fn comes<R: Send + 'static>(window: &WindowHandle<ArmadaApp>, read: impl Fn(&ArmadaApp) -> Option<R> + Send + Sync + Clone + 'static) -> Option<R> {
        let until = Instant::now() + WAIT;
        while Instant::now() < until {
            let read = read.clone();
            if let Some(found) = ask(window, move |app, _| read(app)) {
                return Some(found);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        None
    }

    /// The alert about keeping fewer lines, open, its button `button` pressed.
    fn press(window: &WindowHandle<ArmadaApp>, button: usize) {
        let pressed = ask(window, move |app, cx| app.lowering.as_ref().and_then(|open| open.window).and_then(|alert| alert.update(cx, |alert, cx| alert.message(AlertMessage::Choose(button), cx))));
        assert!(pressed.is_some(), "no alert open to press");
    }

    /// What the alert about keeping fewer lines says, once it is open.
    fn alert_says(window: &WindowHandle<ArmadaApp>) -> Option<String> {
        comes(window, |app| app.lowering.as_ref().map(|open| open.said.clone()))
    }

    /// What the status line says once it says something of scrollback.
    fn said(window: &WindowHandle<ArmadaApp>, of: &'static str) -> Option<(String, bool)> {
        comes(window, move |app| app.toast.clone().filter(|(said, _)| said.contains(of)))
    }

    fn sets(asked: &mpsc::Receiver<Request>) -> Vec<(u32, bool)> {
        drained(asked).into_iter().filter_map(|r| if let Request::DaemonScrollback { lines, lower } = r { Some((lines, lower)) } else { None }).collect()
    }

    /// The menu checks the host's number, a fourth in its place where the host keeps
    /// another, and follows the host as it changes. Every row is off, and nothing checked,
    /// with no host connected and on a host whose daemon is older, so the submenu is off.
    #[test]
    fn the_menu_shows_what_the_host_keeps() {
        if !alone_in("en", "scrollback::tests::the_menu_shows_what_the_host_keeps") {
            return;
        }
        let item = |words: &str, checked: bool, on: bool| (words.to_owned(), checked, on);
        let off = vec![item("10,000 Lines", false, false), item("25,000 Lines", false, false), item("50,000 Lines", false, false)];
        let (window, _asked, _dir) = app_on(Some(32_000));
        assert_eq!(shown(&window), [item("10,000 Lines", false, true), item("25,000 Lines", false, true), item("32,000 Lines", true, true), item("50,000 Lines", false, true)]);
        push(&window, 50_000);
        assert_eq!(shown(&window), [item("10,000 Lines", false, true), item("25,000 Lines", false, true), item("50,000 Lines", true, true)]);
        ask(&window, |app, _| app.conn = None);
        assert_eq!(shown(&window), off);

        let (older, asked, _dir) = app_on(None);
        assert_eq!(shown(&older), off);
        choose(&older, 25_000);
        assert_eq!(sets(&asked), [], "an older host was asked to change");
    }

    /// More lines are asked for at once and said; fewer only once the person has read what
    /// goes and pressed Keep: Cancel asks the host nothing.
    #[test]
    fn fewer_lines_are_kept_only_once_the_person_says_so() {
        if !alone_in("en", "scrollback::tests::fewer_lines_are_kept_only_once_the_person_says_so") {
            return;
        }
        let (window, asked, _dir) = app_on(Some(10_000));
        choose(&window, 25_000);
        assert_eq!(said(&window, "Scrollback"), Some(("Scrollback on Cedar is now 25,000 lines.".to_owned(), false)));
        assert_eq!(sets(&asked), [(25_000, false)]);

        choose(&window, 10_000);
        assert_eq!(
            alert_says(&window).as_deref(),
            Some("Keep less scrollback on Cedar?\n\nEvery terminal on this host will keep its newest 10,000 lines. Older lines are removed for everyone who uses it.")
        );
        press(&window, 1);
        assert!(comes(&window, |app| app.lowering.is_none().then_some(())).is_some(), "Cancel left the alert open");
        assert_eq!(sets(&asked), [], "Cancel asked the host to keep less");
        assert_eq!(checked(&window).as_deref(), Some("25,000 Lines"));

        choose(&window, 10_000);
        comes(&window, |app| app.lowering.as_ref().map(|_| ()));
        press(&window, 0);
        assert_eq!(said(&window, "10,000"), Some(("Scrollback on Cedar is now 10,000 lines.".to_owned(), false)));
        assert_eq!(sets(&asked), [(10_000, true)]);
    }

    /// What the host pushed of its number stands over anything asked or read of it before
    /// the push: a change's answer, a read of its status, a listing, and an answer from a
    /// connection the window left. The menu stays on the pushed number. (A late answer for
    /// 25,000 put the menu back on 25,000 over a push of 50,000, and an answer from the last
    /// visit to the host was taken as this one's.)
    #[test]
    fn an_answer_or_a_read_from_before_a_push_leaves_the_pushed_number() {
        if !alone_in("en", "scrollback::tests::an_answer_or_a_read_from_before_a_push_leaves_the_pushed_number") {
            return;
        }
        let (window, _asked, dir) = app_on(Some(10_000));
        let (from, before) = ask(&window, |app, _| (Arc::downgrade(app.conn.as_ref().unwrap()), app.pushed.count()));
        let at = |lines| Box::new(DaemonStatus { scrollback_lines: Some(lines), ..status(true) });
        let asked = |lines, lower| Asked { from: from.clone(), pushed: before, lines, lower };
        push(&window, 50_000);
        let answer = asked(25_000, false);
        ask(&window, move |app, cx| app.message(Msg::Scrollback(ScrollbackMsg::Set(answer, Ok(at(25_000)))), cx));
        assert_eq!(checked(&window).as_deref(), Some("50,000 Lines"), "a change's answer from before the push");
        assert!(ask(&window, |app, _| app.toast.as_ref().is_none_or(|(said, _)| !said.contains("25,000"))), "said the number another person's change came after");

        ask(&window, move |app, cx| app.message(Msg::StatusLoaded(from_of(app), before, Some(Box::new((*at(25_000), Vec::new())))), cx));
        assert_eq!(checked(&window).as_deref(), Some("50,000 Lines"), "a read of the host's status from before the push");
        ask(&window, move |app, cx| {
            let mut listed = crate::FullSnapshot { status: Some(*at(25_000)), ..Default::default() };
            assert!(app.as_pushed_since(&mut listed, before));
            app.apply_snapshot(listed, false, cx);
        });
        assert_eq!(checked(&window).as_deref(), Some("50,000 Lines"), "a listing from before the push");

        // (The window leaves the host and comes back: what was asked on the first visit is
        // of that one.)
        let back = conn_to(&dir.join("d.sock"));
        ask(&window, move |app, _| app.conn = Some(back));
        let mut answer = asked(25_000, false);
        answer.pushed = ask(&window, |app, _| app.pushed.count());
        ask(&window, move |app, cx| app.message(Msg::Scrollback(ScrollbackMsg::Set(answer, Ok(at(25_000)))), cx));
        assert_eq!(checked(&window).as_deref(), Some("50,000 Lines"), "an answer from the visit before");
    }

    /// The window's connection, as its reads are asked on it.
    fn from_of(app: &ArmadaApp) -> std::sync::Weak<ArmadaConn> {
        Arc::downgrade(app.conn.as_ref().unwrap())
    }

    /// The alert about keeping fewer lines goes with the connection it was opened on: closed
    /// as the window loses its host, and its Keep asks nothing of a connection made since.
    /// (Left open, its Keep sent fewer lines over the next connection, to a host whose
    /// daemon might not keep the number at all.)
    #[test]
    fn the_alert_goes_with_its_connection() {
        if !alone_in("en", "scrollback::tests::the_alert_goes_with_its_connection") {
            return;
        }
        let (window, asked, dir) = app_on(Some(25_000));
        choose(&window, 10_000);
        alert_says(&window);
        let serial = ask(&window, |app, cx| {
            let serial = app.lowering.as_ref().unwrap().serial;
            app.connection_gone(1, None, cx);
            serial
        });
        assert!(ask(&window, |app, _| app.lowering.is_none()), "the alert stayed open with no host");
        ask(&window, move |app, cx| app.message(Msg::Scrollback(ScrollbackMsg::Answered(serial, true)), cx));

        let (sock, again) = (dir.join("d.sock"), DaemonStatus { scrollback_lines: Some(25_000), ..status(true) });
        ask(&window, move |app, cx| {
            app.conn = Some(conn_to(&sock));
            app.status = Some(again);
            app.message(Msg::Scrollback(ScrollbackMsg::Chosen(10_000)), cx);
        });
        alert_says(&window);
        // (Connected anew to the same host, as a reconnect does.)
        let sock = dir.join("d.sock");
        ask(&window, move |app, _| app.conn = Some(conn_to(&sock)));
        press(&window, 0);
        assert!(comes(&window, |app| app.lowering.is_none().then_some(())).is_some(), "Keep left the alert open");
        assert_eq!(sets(&asked), [], "the host was asked to keep less on another connection");
    }

    /// A raise the host refuses as fewer than it keeps (another person raised it further
    /// meanwhile) asks first, as fewer lines does, on this computer in its own words: Keep
    /// asks again with the person asked. Where the host is on the number by then, nothing is
    /// asked. (The daemon's own sentence was said in red, in English, with nothing to press.)
    #[test]
    fn refused_as_fewer_it_asks_first() {
        if !alone_in("en", "scrollback::tests::refused_as_fewer_it_asks_first") {
            return;
        }
        let (window, asked, _dir) = host_on(On::Here, Some(10_000), Some(50_000));
        choose(&window, 25_000);
        assert_eq!(
            alert_says(&window).as_deref(),
            Some("Keep less scrollback on this computer?\n\nEvery terminal on this computer will keep its newest 25,000 lines. Older lines are removed for everyone who uses it.")
        );
        assert!(ask(&window, |app, _| app.toast.as_ref().is_none_or(|(_, failed)| !failed)), "the refusal was said in red");
        press(&window, 0);
        assert_eq!(said(&window, "Scrollback"), Some(("Scrollback on this computer is now 25,000 lines.".to_owned(), false)));
        assert_eq!(sets(&asked), [(25_000, false), (25_000, true)]);

        // (Refused, but the host's push of the number came first.)
        let refused = ask(&window, |app, _| Asked { from: from_of(app), pushed: app.pushed.count(), lines: 32_000, lower: false });
        push(&window, 32_000);
        ask(&window, move |app, cx| app.message(Msg::Scrollback(ScrollbackMsg::Set(refused, Err(("scrollback_lowers".into(), String::new())))), cx));
        assert!(ask(&window, |app, _| app.lowering.is_none()), "asked about the number the host keeps");
        assert_eq!(sets(&asked), [], "asked the host again");
    }
}
