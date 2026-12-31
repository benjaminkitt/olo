//! The app chooses the order and captions. Only the native dialog
//! receives the report, captured when Diagnostics opens.
use super::*;
use crate::hub::HostRuntime;
use olo_kit::{Cx, SharedString, widgets::TabView, words::tr};
use std::sync::Mutex;

#[cfg(test)]
mod tests;

#[derive(Debug)]
pub struct ReportPage {
    pub title: String,
    pub fields: Vec<(String, String)>,
}

pub struct ReportBook(Vec<ReportPage>);

static BOOK: Mutex<Option<ReportBook>> = Mutex::new(None);

const PUBLIC: &[&str] = &["client", "server", "state", "api", "server_min", "server_max", "client_min", "client_max", "routes"];
const DEVELOPER: &[&str] =
    &["managed", "restart_count", "exit_empty", "resumed", "listed_sessions", "sessions", "tabs", "panes", "warnings", "session_revision", "stream_state", "frame_rows", "frame_images"];

impl ReportBook {
    /// Validate the whole book before replacing a live workspace description.
    pub fn new(pages: Vec<ReportPage>) -> Result<Self, String> {
        let caption = |s: &str| !s.trim().is_empty() && s.len() <= 128 && !s.chars().any(char::is_control);
        let mut fields = HashSet::new();
        let mut titles = HashSet::new();
        if !(1..=4).contains(&pages.len()) {
            return Err("Use one to four report pages.".into());
        }
        for page in &pages {
            if !caption(&page.title) || !titles.insert(&page.title) || page.fields.is_empty() {
                return Err("Each report page needs its own title and at least one value.".into());
            }
            for (source, label) in &page.fields {
                let known = PUBLIC.contains(&source.as_str()) || DEVELOPER.contains(&source.as_str());
                if !known || !fields.insert(source) || !caption(label) {
                    return Err("Check the report labels and use each report source at most once.".into());
                }
            }
        }
        Ok(Self(pages))
    }

    pub fn install(book: Option<Self>) {
        *BOOK.lock().unwrap_or_else(|e| e.into_inner()) = book;
    }
}

pub(super) struct Page {
    title: SharedString,
    text: SharedString,
}

pub(super) enum Snapshot {
    Summary(String),
    Pages(Vec<Page>),
}

const TITLE: &str = "Olo Rex Client Diagnostics";

struct Stream {
    state: &'static str,
    frame: Option<(usize, usize)>,
}

impl Stream {
    // Read one pane's last frame. Never wait for output or ask the renderer to draw.
    fn selected(view: &RexWindow, state: &HubState, session: &olo_rex_client::SessionView) -> Option<Self> {
        if !view.terminals_shown.get() || view.presentation.ghost || view.pending_focus.is_some() || view.active_screen.is_some() {
            return None;
        }
        let block = match &view.presentation.pinned {
            Some(pin) => {
                if pin.location() != (view.active_host.as_str(), session.session_id.as_str()) {
                    return None;
                }
                crate::workspace::focused(session.windows.iter().find(|w| w.window_id == pin.tab())?)?
            }
            None => selected_block(session)?,
        };
        let key = BlockKey { host_key: view.active_host.clone(), session_id: session.session_id.clone(), block_id: block.to_owned() };
        let pane = state.blocks.get(&key)?.try_lock().ok()?;
        if !pane.is_terminal {
            return None;
        }
        let state = if pane.has_ended() {
            tr("Ended")
        } else if pane.stream_retry.is_some() {
            tr("Failed")
        } else if pane.data_connected && pane.input_ready {
            tr("Ready")
        } else {
            tr("Waiting")
        };
        let frame = pane.frame.header.as_ref().map(|_| (pane.frame.order.len(), pane.frame.placements.len()));
        Some(Self { state, frame })
    }
}

impl Snapshot {
    pub(super) fn new(view: &RexWindow, state: &HubState, host: &HostRuntime, developer: bool) -> Self {
        let book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(book) = &*book else { return Self::Summary(windows::diagnostics(host, developer)) };
        let connected = host.conn_state == HostConnState::Connected && host.control.as_ref().is_none_or(|c| !c.is_closed());
        let control = host.control.as_ref().filter(|_| connected);
        let api = control.map(|c| c.capabilities());
        let version = host.server_version.as_ref().filter(|_| connected);
        let status = host.server_status.as_ref().filter(|_| connected && developer);
        let policy = status.and_then(|s| s.device_policy.as_ref());
        let session = view.active_session.as_ref().filter(|_| connected && developer).and_then(|sid| host.sessions.get(sid));
        let stream = session.and_then(|s| Stream::selected(view, state, s));
        let frame = stream.as_ref().and_then(|s| s.frame);
        let number = |n: Option<u32>| n.filter(|n| *n != 0).map_or_else(|| tr("Unknown").to_owned(), |n| n.to_string());
        let flag = |value| match value {
            Some(true) => tr("Yes").to_owned(),
            Some(false) => tr("No").to_owned(),
            None => tr("Not reported").to_owned(),
        };
        let mut pages = Vec::new();
        for page in &book.0 {
            let mut rows = Vec::new();
            for (source, label) in &page.fields {
                if !developer && !PUBLIC.contains(&source.as_str()) {
                    continue;
                }
                let value = match source.as_str() {
                    "state" => tr(match host.conn_state {
                        HostConnState::Connected if connected => "Connected",
                        HostConnState::Connected | HostConnState::Disconnected => "Disconnected",
                        HostConnState::Connecting => "Connecting…",
                        HostConnState::Reconnecting { .. } => "Reconnecting…",
                        HostConnState::Error(_) => "Error",
                    })
                    .to_owned(),
                    "client" => env!("CARGO_PKG_VERSION").to_owned(),
                    "server" => windows::server_number(host).filter(|_| connected).unwrap_or_else(|| tr("Unknown")).to_owned(),
                    "api" => number(api.as_ref().map(|a| a.api_revision)),
                    "client_min" => number(api.as_ref().map(|a| a.offered.min)),
                    "client_max" => number(api.as_ref().map(|a| a.offered.max)),
                    "server_min" => number(version.map(|v| v.api_min_revision).filter(|n| *n != 0).or_else(|| api.as_ref().map(|a| a.api_min_revision))),
                    "server_max" => number(version.map(|v| v.api_revision).filter(|n| *n != 0).or_else(|| api.as_ref().map(|a| a.api_server_revision))),
                    _ if !connected && DEVELOPER.contains(&source.as_str()) => tr("Unavailable").to_owned(),
                    "managed" => flag(policy.map(|p| p.managed)),
                    "restart_count" => policy.map_or_else(|| tr("Not reported").to_owned(), |p| p.restart_required.len().to_string()),
                    "exit_empty" => flag(status.map(|s| s.exit_empty)),
                    "resumed" => flag(control.and_then(|c| c.welcome.client.as_ref()).map(|c| c.resumed)),
                    "listed_sessions" => host.session_summaries.len().to_string(),
                    "session_revision" => session.map_or_else(|| tr("Unavailable").to_owned(), |s| s.revision.to_string()),
                    "stream_state" => stream.as_ref().map_or_else(|| tr("Unavailable").to_owned(), |s| s.state.to_owned()),
                    "frame_rows" => frame.map_or_else(|| tr("Unavailable").to_owned(), |(rows, _)| rows.to_string()),
                    "frame_images" => frame.map_or_else(|| tr("Unavailable").to_owned(), |(_, images)| images.to_string()),
                    "sessions" => host.sessions.len().to_string(),
                    "tabs" => host.sessions.values().map(|s| s.windows.len()).sum::<usize>().to_string(),
                    "panes" => host.sessions.values().flat_map(|s| &s.windows).map(|w| w.all_blocks().count()).sum::<usize>().to_string(),
                    "warnings" => host.keymap_diagnostics.len().to_string(),
                    "routes" => {
                        let mut routes = String::new();
                        if connected {
                            host.describe_streams(&mut routes, developer);
                        }
                        if routes.is_empty() { tr("None").to_owned() } else { routes }
                    }
                    _ => continue,
                };
                rows.push(if value.starts_with('\n') { format!("{label}{value}") } else { format!("{label} · {value}") });
            }
            if !rows.is_empty() {
                pages.push(Page { title: page.title.clone().into(), text: rows.join("\n").into() });
            }
        }
        if pages.is_empty() { Self::Summary(windows::diagnostics(host, developer)) } else { Self::Pages(pages) }
    }

    pub(super) fn open(self, parent: olo_kit::WindowId) {
        match self {
            Self::Summary(text) => {
                widgets::alert::open_protected_alert_over(parent, TITLE, "info", &text, &["OK"], |_| {});
            }
            Self::Pages(pages) => {
                let options = WindowOptions::new(olo_kit::words::of_text(TITLE), 460., 244.).floating().min_size(330., 207.);
                crate::ui::open_tool_window(options, move |cx| {
                    olo_kit::agent::protect(cx, true);
                    cx.activate_window();
                    let focus = FocusHandle::new();
                    focus.focus(cx);
                    let body = widgets::text_view(cx, |t| t.with_text(pages[0].text.clone(), None).auto_hide(true));
                    Inspector { pages, selected: 0, body, focus }
                });
            }
        }
    }
}

struct Inspector {
    pages: Vec<Page>,
    selected: usize,
    body: Child<widgets::TextView>,
    focus: FocusHandle,
}

impl View for Inspector {
    type Message = usize;

    fn message(&mut self, i: usize, cx: &mut Cx<Self>) {
        let Some(page) = self.pages.get(i) else { return };
        self.selected = i;
        self.body.update(cx, |v, cx| v.set_text(page.text.clone(), None, cx));
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let titles = self.pages.iter().map(|p| p.title.clone()).collect::<Vec<_>>();
        let tabs = TabView::new("report-pages", titles, self.selected).fit_names().on_select(cx.msg_with(|i: &usize| *i));
        div()
            .size_full()
            .flex()
            .flex_col()
            .p(px(m::WINDOW_INSET))
            .gap(px(m::SPACING))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    cx.request_close();
                }
            }))
            .child(div().flex_1().min_h_0().child(tabs.child(&self.body)))
            .child(div().w_full().flex().justify_end().child(Button::new("Done").default(true).on_click(|_, cx| cx.request_close())))
    }
}
