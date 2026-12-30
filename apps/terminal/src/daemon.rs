//! Terminal ▸ Terminal Daemon…: how olo-termd (which runs the shells)
//! is doing, the shells it has, and a way to restart it: in place, keeping
//! the shells, or, when it has stopped answering, from scratch.

use std::time::{Duration, Instant};

use olo_kit::{
    ClickEvent, Element, ParentElement as _, Styled as _, View, div, metrics as m, px,
    widgets::{self, Button, Column, ColumnListView, ListModel, StringView},
    words,
};
use olo_kit_base::Proxy;

use crate::{
    Terminal, Win,
    client::{self, DaemonError},
    ui::{Cx, Shell, ShellCx, WindowId, WindowOptions, on},
    wire,
};

pub const WIDTH: u32 = 470;
pub const HEIGHT: u32 = 320;
/// How often to look again while the window is open.
const EVERY: Duration = Duration::from_secs(2);

/// Answers from the worker threads.
pub enum Report {
    Status(Result<wire::Status, DaemonError>),
    /// A restart or stop has finished (or failed).
    Done(Result<(), DaemonError>),
}

impl DaemonError {
    fn message(&self) -> String {
        match self {
            Self::NotRunning => words::tr("olo-termd isn’t running.").into(),
            Self::NotResponding => words::tr("olo-termd isn’t responding.").into(),
            Self::Contact(e) => format!("olo-termd: {e}"),
            Self::Start(e) => olo_kit::tr!("Couldn’t start olo-termd. {}", e),
        }
    }
}

#[derive(Default)]
pub struct DaemonWin {
    status: Option<Result<wire::Status, DaemonError>>,
    /// When we last asked, and whether the answer is still to come.
    asked: Option<Instant>,
    waiting: bool,
    /// What we're doing ("Restarting…"), or what went wrong.
    note: String,
    busy: bool,
}

pub enum Action {
    /// Stop it and start it afresh, ending the shells (after asking).
    ConfirmStartOver,
    /// Bring this shell's window forward, or open one on it.
    Show(wire::ShellInfo),
}

fn window_options() -> WindowOptions {
    WindowOptions::new(words::tr("Terminal Daemon"), WIDTH, HEIGHT).min_size(WIDTH, 240).list()
}

pub fn open(cx: &mut Cx) -> (WindowId, DaemonWin) {
    (cx.open_window(window_options()), DaemonWin::default())
}

/// Run `work` on a thread and report back.
fn run(proxy: Proxy, work: impl FnOnce() -> Report + Send + 'static) {
    std::thread::spawn(move || proxy.send(work()));
}

fn uptime(started: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(started);
    let s = now.saturating_sub(started);
    match s {
        0..60 => words::tr("under a minute").into(),
        60..3600 => olo_kit::tr!("{} min", s / 60),
        3600..86400 => olo_kit::tr!("{} h {} min", s / 3600, s % 3600 / 60),
        _ => words::count(s / 86400, "1 day", "{n} days"),
    }
}

impl DaemonWin {
    pub fn report(&mut self, report: Report) {
        match report {
            Report::Status(s) => {
                self.status = Some(s);
                self.waiting = false;
            }
            Report::Done(r) => {
                self.busy = false;
                self.note = r.err().map(|e| e.message()).unwrap_or_default();
                // Look again now.
                self.asked = None;
            }
        }
    }

    /// Confirmed: stop it, however it is, and start it afresh.
    pub fn start_over(&mut self, proxy: Proxy) {
        self.busy = true;
        self.note = words::tr("Starting over…").into();
        let known = match &self.status {
            Some(Ok(s)) => Some(s.pid),
            _ => None,
        };
        run(proxy, move || {
            Report::Done(client::stop(known).and_then(|()| {
                client::forget_kept();
                client::start()
            }))
        });
    }

    /// Restart in place, or start it if it isn't running.
    fn restart(&mut self, proxy: Proxy) {
        self.busy = true;
        if matches!(self.status, Some(Ok(_))) {
            self.note = words::tr("Restarting…").into();
            run(proxy, || {
                let r = client::restart();
                // Give it a moment to come back.
                std::thread::sleep(Duration::from_millis(500));
                Report::Done(r)
            });
        } else {
            self.note = words::tr("Starting…").into();
            run(proxy, || Report::Done(client::start()));
        }
    }
}

impl Terminal {
    /// The Terminal Daemon window: olo-termd's state and its shells, looked
    /// at again every couple of seconds while it's open.
    pub(crate) fn render_daemon(&mut self, sh: &mut Shell, cx: &mut ShellCx) -> Element {
        let id = sh.id;
        let proxy = olo_kit::proxy();
        let Some(Win::Daemon(d)) = self.windows.get_mut(&id) else { return div() };
        let Some(model) = &sh.list else { return div() };
        if !d.waiting && !d.busy && d.asked.is_none_or(|t| t.elapsed() >= EVERY) {
            d.waiting = true;
            d.asked = Some(Instant::now());
            run(proxy, || Report::Status(client::status()));
            // (Drawn again with the answer; asked again after that.)
            Cx.later(EVERY, move |_, cx| cx.redraw(id));
        }
        d.panel(id, model, cx)
    }
}

impl DaemonWin {
    fn panel<V: View>(&self, id: WindowId, model: &ListModel, cx: &olo_kit::Cx<V>) -> Element {
        let ours = std::process::id() as i32;
        let (headline, detail) = match &self.status {
            None => (words::tr("Checking…").to_owned(), String::new()),
            Some(Err(e)) => (e.message(), words::tr("New shells can’t start until it’s running again.").to_owned()),
            Some(Ok(s)) => {
                let here = s.shells.iter().filter(|sh| sh.client == Some(ours)).count();
                let shells = words::count(s.shells.len() as u64, "1 shell", "{n} shells");
                (olo_kit::tr!("olo-termd is running (process {}, up {}).", s.pid, uptime(s.started)), olo_kit::tr!("{}, {} shown in this Terminal.", shells, here))
            }
        };
        let shells: Vec<wire::ShellInfo> = match &self.status {
            Some(Ok(s)) => s.shells.clone(),
            _ => Vec::new(),
        };
        let columns = vec![Column::new("Shell", 230.0), Column::new("Process", 70.0).right(), Column::new("Shown", 110.0)];
        let cells = shells.clone();
        let list = ColumnListView::new(cx, "termd-shells", model, columns, cells.len(), move |_: &V, cell, g| {
            let Some(sh) = cells.get(cell.row) else { return };
            let text = match cell.column {
                0 => sh.title.as_deref().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| words::tr("Shell")).to_owned(),
                1 => sh.pid.to_string(),
                _ => match sh.client {
                    Some(p) if p == ours => words::tr_keyed("Here in Terminal", "Here"),
                    Some(_) => words::tr("Elsewhere"),
                    None => words::tr("Not shown"),
                }
                .to_owned(),
            };
            cell.text(g, text);
        })
        .on_open(on(move |t, row: &usize, _| {
            if let Some(sh) = shells.get(*row).cloned() {
                t.daemon_action(&mut Cx, id, Action::Show(sh));
            }
        }));
        let running = matches!(self.status, Some(Ok(_)));
        let answering = !matches!(self.status, Some(Err(DaemonError::NotResponding)));
        // (One that isn't answering can only start over.)
        let label = if running || !answering { "Restart" } else { "Start" };
        let can_restart = !self.busy && answering && self.status.is_some();
        let can_start_over = !self.busy && (running || !answering);
        let note = self.note.clone();
        let restart = on(move |t, _: &ClickEvent, _| {
            if let Some(Win::Daemon(d)) = t.windows.get_mut(&id) {
                d.restart(olo_kit::proxy());
            }
            Cx.redraw(id);
        });
        let over = on(move |t, _: &ClickEvent, _| t.daemon_action(&mut Cx, id, Action::ConfirmStartOver));
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .child(widgets::heading(headline))
            .child(StringView::new(detail).dim(true))
            .child(div().h(px(m::SPACING - m::TIGHT)))
            .child(div().flex_1().min_h(px(60.0)).child(list))
            .child(div().h(px(m::SPACING - m::TIGHT)))
            .child(
                div().flex().flex_row().items_center().child(div().flex_1().child(StringView::new(note).dim(true))).child(
                    widgets::button_row().child(Button::new("Start Over…").enabled(can_start_over).on_click(over)).child(Button::new(label).default(true).enabled(can_restart).on_click(restart)),
                ),
            )
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

#[cfg(test)]
mod tests {
    use super::*;
    use olo_kit::lint::Lint;
    use olo_kit_base::commands::UiNode;

    struct Panel(DaemonWin, ListModel);

    impl View for Panel {
        type Message = ();

        fn body(&mut self, cx: &mut olo_kit::Cx<Self>) -> Element {
            self.0.panel(WindowId(1), &self.1, cx)
        }
    }

    fn panel(report: impl Fn() -> Report + Send + 'static) -> Vec<UiNode> {
        let mut lint = Lint::new();
        let options = window_options().kit_options();
        let mut trees = lint.trees(&options, move |_| {
            let mut daemon = DaemonWin::default();
            daemon.report(report());
            Panel(daemon, ListModel::new(false))
        });
        trees.remove(0).1
    }

    fn running(days: u64, clients: &[Option<i32>]) -> Report {
        let shells = clients
            .iter()
            .enumerate()
            .map(|(i, &client)| wire::ShellInfo {
                id: i as u64 + 1,
                pid: 100 + i as i32,
                client,
                grid: wire::Grid { cols: 80, rows: 24, cell_w: 8, cell_h: 16 },
                title: (i == 0).then(|| "Open".into()),
            })
            .collect();
        let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - (days * 24 + 12) * 3600;
        Report::Status(Ok(wire::Status { pid: 42, started, clients: clients.iter().flatten().count(), shells }))
    }

    #[test]
    fn the_daemon_reports_one_day_and_one_shell() {
        test_language::in_language("en", || {
            let nodes = panel(|| running(1, &[Some(std::process::id() as i32)]));
            let labels: Vec<_> = nodes.iter().filter_map(|n| n.name.as_deref()).collect();
            assert!(labels.contains(&"olo-termd is running (process 42, up 1 day)."), "{labels:?}");
            assert!(labels.contains(&"1 shell, 1 shown in this Terminal."), "{labels:?}");
        });
    }

    #[test]
    fn the_daemon_translates_the_status_but_keeps_shell_titles() {
        test_language::in_language("de", || {
            let nodes = panel(|| running(2, &[Some(std::process::id() as i32), Some(-1), None]));
            let labels: Vec<_> = nodes.iter().filter_map(|n| n.name.as_deref()).collect();
            assert!(labels.contains(&"3 Shells, 1 in diesem Terminal angezeigt."), "{labels:?}");
            assert!(labels.contains(&"olo-termd läuft (Prozess 42, Laufzeit 2 Tage)."), "{labels:?}");
            assert!(labels.contains(&"Terminal-Dienst"), "{labels:?}");
            for (pid, title, location) in [("100", "Open", "Hier"), ("101", "Shell", "Anderswo"), ("102", "Shell", "Nicht sichtbar")] {
                assert!(nodes.iter().any(|n| n.role == "Row" && n.name.as_ref().is_some_and(|s| s.contains(pid) && s.contains(title) && s.contains(location))), "{labels:?}");
            }
            let failed = panel(|| Report::Status(Err(DaemonError::NotResponding)));
            assert!(failed.iter().any(|n| n.name.as_deref() == Some("olo-termd antwortet nicht.")));
            for (button, enabled) in [("Restart", false), ("Start Over…", true)] {
                assert!(failed.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(words::tr(button)) && n.enabled == enabled));
            }
            let stopped = panel(|| Report::Status(Err(DaemonError::NotRunning)));
            assert!(stopped.iter().any(|n| n.name.as_deref() == Some("olo-termd läuft nicht.")));
            assert!(stopped.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Starten") && n.enabled));
        });
    }
}
