//! A protected answer can authorize one request or remember one kind
//! of document access in this app. The window checks the selected tab
//! and revision again when it acts, even with a remembered grant.

use super::{Desktop, Foundation, Hub, HubEvent, Options, Window, native::Permit};
use olo_kit::{
    Proxy, WindowHandle, WindowId, tr,
    widgets::{Alert, alert::open_protected_alert_over},
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

type Response = Result<Value, String>;
const UNAVAILABLE: &str = "This document is unavailable.";
const EXPIRED: &str = "The document request expired or was cancelled.";

/// One local request from the desktop's private document socket. Only
/// the selected native editor receives the body, after the user agrees.
pub struct DocumentRequest {
    pub window: Option<u64>,
    pub body: Value,
    pub until: Instant,
    pub cancel: Arc<AtomicBool>,
    pub reply: mpsc::Sender<Response>,
}

impl Desktop {
    pub fn document_requests(mut self, requests: mpsc::Receiver<DocumentRequest>) -> Self {
        self.document_requests = Some(requests);
        self
    }
}

pub(super) struct Pick {
    window: Option<u64>,
    reply: mpsc::Sender<(WindowHandle<Window>, Target)>,
}

impl Options {
    pub(super) fn accepts_documents(&self) -> bool {
        let (Some((_, id)), Some(base)) = (&self.installation, &self.native_base) else { return false };
        let registered = match self.foundation {
            Foundation::VectorCanvas => "draw",
            Foundation::WaveEditor => "recorder",
            Foundation::SheetEditor => "tables",
            Foundation::ComparisonView => "compare",
            Foundation::DatabaseBrowser => "databases",
            Foundation::FontBrowser => "fontbook",
            Foundation::PaintCanvas => "paint",
            _ => return false,
        };
        !self.preview && !self.embedded && !self.private && id == registered && base.manifest.id == registered
    }
}

impl Hub {
    pub(super) fn document_request(&self, pick: Pick) {
        if !self.options.accepts_documents() || self.decision.is_some() {
            return;
        }
        for (&id, window) in &self.windows {
            if window.is_open() && pick.window.is_none_or(|requested| requested == id) {
                let reply = pick.reply.clone();
                let handle = window.clone();
                window.update(move |w, cx| {
                    if let Some(target) = w.document_target(cx) {
                        let _ = reply.send((handle, target));
                    }
                });
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct Target {
    pub(super) permit: Permit,
    pub(super) tab: u64,
    pub(super) position: usize,
    pub(super) revision: u64,
    pub(super) selection: Weak<()>,
    pub(super) worker: Weak<()>,
}

impl Target {
    fn same(&self, other: Option<Self>) -> bool {
        other.is_some_and(|next| {
            next.tab == self.tab
                && next.position == self.position
                && next.revision == self.revision
                && self.selection.ptr_eq(&next.selection)
                && self.worker.ptr_eq(&next.worker)
                && self.permit.window == next.permit.window
                && self.permit.epoch == next.permit.epoch
                && self.permit.revision == next.permit.revision
        })
    }
}

#[derive(Clone)]
struct Deadline {
    until: Instant,
    cancel: Arc<AtomicBool>,
}

impl Deadline {
    fn live(&self) -> bool {
        Instant::now() < self.until && !self.cancel.load(Ordering::Acquire)
    }

    // A disconnected socket sets the cancellation flag. While its
    // question is up, retire it promptly even if nobody clicks a button.
    fn wait<T>(&self, rx: mpsc::Receiver<T>, owner: Option<&WindowHandle<Window>>) -> Result<T, String> {
        while self.live() {
            if owner.is_some_and(|w| !w.is_open()) {
                return Err(UNAVAILABLE.into());
            }
            let left = self.until.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left.min(Duration::from_millis(200))) {
                Ok(value) if self.live() => return Ok(value),
                Ok(_) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(UNAVAILABLE.into()),
            }
        }
        Err(EXPIRED.into())
    }

    fn select(&self, to: &Proxy, window: Option<u64>) -> Result<(WindowHandle<Window>, Target), String> {
        let (reply, rx) = mpsc::channel();
        to.send(HubEvent::Document(Pick { window, reply }));
        let mut available = Vec::new();
        // The last sender is dropped after all eligible windows have
        // answered from their own loopers. Only approved IDs may be listed.
        while self.live() {
            let left = self.until.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left.min(Duration::from_millis(200))) {
                Ok((window, target)) if target.permit.check().is_ok() => available.push((window, target)),
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if !self.live() {
            return Err(EXPIRED.into());
        }
        available.retain(|(w, t)| w.is_open() && t.permit.current() && t.selection.upgrade().is_some());
        if available.len() > 1 {
            available.sort_by_key(|(_, t)| t.permit.window);
            let ids = available.iter().map(|(_, t)| t.permit.window.to_string()).collect::<Vec<_>>().join(", ");
            return Err(format!("Use --window to select one of these IDs ({ids})."));
        }
        available.pop().ok_or_else(|| UNAVAILABLE.into())
    }
}

struct Question(WindowHandle<Alert>);
impl Drop for Question {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn intent(body: &Value) -> Result<Option<&str>, String> {
    match body["action"].as_str() {
        Some("inspect") if body.get("op").is_none() => Ok(None),
        Some("edit") => body["op"]
            .as_str()
            .filter(|op| (1..=48).contains(&op.len()) && op.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')))
            .map(Some)
            .ok_or_else(|| "Choose one document edit.".into()),
        _ => Err("Choose inspect or edit.".into()),
    }
}

// Quote every argument as data. Do not let a line break, a direction
// override or an unbounded string push the requested operation off screen.
fn detail(body: &Value) -> String {
    let raw = serde_json::to_string(body).unwrap_or_default();
    let mut detail = String::new();
    let (mut quoted, mut escaped) = (false, false);
    for c in raw.chars() {
        if detail.len() >= 360 {
            return tr!("{}… ({} bytes in all)", detail, raw.len());
        }
        // Let the alert wrap between arguments without changing the
        // text of a cell, label or other quoted value.
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        }
        if !quoted && matches!(c, ',' | ':') {
            detail.push(c);
            detail.push(' ');
        } else if c.is_control() || matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}') {
            detail.extend(c.escape_unicode());
        } else {
            detail.push(c)
        }
    }
    detail
}

// The grant key uses the operation ID. Review Access translates the
// English label at display time. Never persist arguments or document data.
fn caption(foundation: Foundation, op: &str) -> Option<&'static str> {
    Some(match (foundation, op) {
        (_, "undo") => "Undo",
        (_, "redo") => "Redo",
        (Foundation::SheetEditor, "set") => "Edit Cell",
        (Foundation::SheetEditor, "set-range") => "Edit Range",
        (Foundation::SheetEditor, "format") => "Format Cells",
        (Foundation::SheetEditor, "new-sheet") => "Add Sheet",
        (Foundation::SheetEditor, "define-name") => "Define Name",
        (Foundation::SheetEditor, "clear") => "Clear",
        (Foundation::SheetEditor, "reset-style") => "Clear Formatting",
        (Foundation::DatabaseBrowser, "set-cell") => "Set Cell",
        (Foundation::ComparisonView, "resolve") => "Resolve Conflict",
        (Foundation::ComparisonView, "replace") => "Replace",
        (Foundation::ComparisonView, "copy-change") => "Copy Change",
        (Foundation::PaintCanvas, "stroke") => "Stroke",
        (Foundation::PaintCanvas, "line") => "Draw Line",
        (Foundation::PaintCanvas, "rectangle") => "Rectangle",
        (Foundation::PaintCanvas, "erase") => "Eraser",
        (Foundation::PaintCanvas, "select") => "Select",
        (Foundation::PaintCanvas, "deselect") => "Deselect",
        (Foundation::PaintCanvas, "add_layer") => "Add Layer",
        (Foundation::PaintCanvas, "duplicate_layer") => "Duplicate Layer",
        (Foundation::PaintCanvas, "remove_layer") => "Remove Layer",
        (Foundation::PaintCanvas, "reorder_layer") => "Move Layer",
        (Foundation::PaintCanvas, "rename_layer") => "Rename Layer",
        (Foundation::PaintCanvas, "opacity") => "Opacity",
        (Foundation::PaintCanvas, "visibility") => "Visibility",
        (Foundation::PaintCanvas, "blend") => "Blend Mode",
        (Foundation::PaintCanvas, "lock_alpha") => "Lock Alpha",
        (Foundation::FontBrowser, "sample") => "Edit Specimen",
        (Foundation::FontBrowser, "size") => "Change Size",
        (Foundation::FontBrowser, "axis") => "Adjust Axis",
        (Foundation::FontBrowser, "ligatures") => "Ligatures",
        (Foundation::WaveEditor, "trim") => "Trim",
        (Foundation::WaveEditor, "delete") => "Delete",
        (Foundation::WaveEditor, "split") => "Split",
        (Foundation::WaveEditor, "marker") => "Add Marker",
        (Foundation::WaveEditor, "remove-marker") => "Remove marker",
        (Foundation::WaveEditor, "mute") => "Mute",
        (Foundation::WaveEditor, "solo") => "Solo",
        (Foundation::WaveEditor, "new-track") => "Add Track",
        (Foundation::WaveEditor, "remove-track") => "Remove Track",
        (Foundation::WaveEditor, "fade-in") => "Fade In",
        (Foundation::WaveEditor, "fade-out") => "Fade Out",
        (Foundation::WaveEditor, "reset-fx") => "Remove Effects",
        (Foundation::WaveEditor, "gain") => "Apply Gain",
        (Foundation::WaveEditor, "equalizer") => "Equalizer",
        (Foundation::WaveEditor, "compress") => "Compress",
        (Foundation::WaveEditor, "reduce-noise") => "Reduce Noise",
        (Foundation::WaveEditor, "route") => "Apply Routing",
        (Foundation::WaveEditor, "mix") => "Track mix",
        (Foundation::WaveEditor, "rename-track") => "Rename track",
        (Foundation::WaveEditor, "metadata") => "Metadata",
        (Foundation::WaveEditor, "move-clip") => "Move clip",
        (Foundation::VectorCanvas, "add") => "Add Shape",
        (Foundation::VectorCanvas, "path") => "Draw Path",
        (Foundation::VectorCanvas, "select") => "Select",
        (Foundation::VectorCanvas, "label") => "Edit Label",
        (Foundation::VectorCanvas, "move") => "Move",
        (Foundation::VectorCanvas, "transform") => "Transform Selection",
        (Foundation::VectorCanvas, "style") => "Appearance",
        (Foundation::VectorCanvas, "delete") => "Delete",
        (Foundation::VectorCanvas, "duplicate") => "Duplicate",
        (Foundation::VectorCanvas, "group") => "Group",
        (Foundation::VectorCanvas, "ungroup") => "Ungroup",
        (Foundation::VectorCanvas, "align-left") => "Align Left",
        (Foundation::VectorCanvas, "align-center") => "Align Center",
        (Foundation::VectorCanvas, "align-right") => "Align Right",
        (Foundation::VectorCanvas, "align-top") => "Align Top",
        (Foundation::VectorCanvas, "align-middle") => "Align Middle",
        (Foundation::VectorCanvas, "align-bottom") => "Align Bottom",
        (Foundation::VectorCanvas, "space-x") => "Distribute Horizontally",
        (Foundation::VectorCanvas, "space-y") => "Distribute Vertically",
        (Foundation::VectorCanvas, "front") => "Bring to Front",
        (Foundation::VectorCanvas, "back") => "Send to Back",
        (Foundation::VectorCanvas, "page") => "Select Page",
        (Foundation::VectorCanvas, "page-add") => "Add Page",
        (Foundation::VectorCanvas, "page-copy") => "Duplicate Page",
        (Foundation::VectorCanvas, "layer") => "Select Layer",
        (Foundation::VectorCanvas, "layer-add") => "Add Layer",
        (Foundation::VectorCanvas, "layer-move") => "Move Layer",
        (Foundation::VectorCanvas, "layer-lock") => "Lock Layer",
        (Foundation::VectorCanvas, "layer-visible") => "Visibility",
        _ => return None,
    })
}

#[derive(Clone)]
struct Scope {
    key: String,
    label: &'static str,
    epoch: u64,
    remembered: bool,
}

impl Scope {
    fn for_action(target: &Target, op: Option<&str>) -> Result<Self, String> {
        let options = &target.permit.options;
        let (key, label) = match op {
            Some(op) => (format!("agent:edit:{op}"), caption(options.foundation, op).ok_or("Choose one document edit.")?),
            None => ("agent:inspect".to_owned(), "Read Documents"),
        };
        let epoch = options.remembered.epoch(&key);
        let remembered = options.remembered.allows(&key);
        Ok(Self { key, label, epoch, remembered })
    }

    // Revoking and regranting while a request is pending must not
    // transfer the old decision to the new grant.
    fn current(&self, target: &Target) -> bool {
        let access = &target.permit.options.remembered;
        (!self.remembered || access.allows(&self.key)) && access.epoch(&self.key) == self.epoch
    }

    // A rejected edit, closed window or cancelled request must leave
    // no lasting decision. Check the app again on the request worker.
    fn remember(&self, target: &Target, window: &WindowHandle<Window>, deadline: &Deadline) {
        if target.permit.check().is_err() || !deadline.live() || !window.is_open() || target.selection.upgrade().is_none() || target.worker.upgrade().is_none() || !self.current(target) {
            return;
        }
        let options = &target.permit.options;
        if options.remembered.remember_at(&self.key, self.label, self.epoch).is_err() {
            // A completed edit still needs its receipt so the caller
            // does not repeat it after a preference write failure.
            let _ = open_protected_alert_over(window.id(), &options.title, "warning", tr!("Couldn’t save this permission. Olo will ask again."), &["OK"], |_| {});
        }
    }
}

// The question names the action. Show its arguments with the same
// labels as the editor. Preserve the exact request for unfamiliar fields
// or a long list, so the summary never drops an argument silently.
fn arguments(foundation: Foundation, body: &Value) -> String {
    let Some(fields) = body.as_object() else { return detail(body) };
    let mut lines = Vec::new();
    for (key, value) in fields {
        let label = match key.as_str() {
            "action" | "op" | "revision" => continue,
            "range" if foundation == Foundation::SheetEditor => tr!("Cells"),
            "range" => tr!("Range"),
            "sheet" => tr!("Sheet"),
            "cell" => tr!("Cell"),
            "value" => tr!("Value"),
            "values" => tr!("Values"),
            "formats" => tr!("Formats"),
            "details" => tr!("Details"),
            "start" => tr!("Start"),
            "end" => tr!("End"),
            "count" => tr!("Count"),
            "limit" => tr!("Limit"),
            "offset" => tr!("Offset"),
            "text" => tr!("Text"),
            "track" => tr!("Track"),
            "layer" => tr!("Layer"),
            "row" => tr!("Row"),
            "column" => tr!("Column"),
            "name" => tr!("Name"),
            "tag" => tr!("Tag"),
            "role" => tr!("Specimen text"),
            "size" => tr!("Size"),
            "label" => tr!("Label"),
            "db" => "dB",
            _ => return detail(body),
        };
        lines.push(format!("{label}   {}", detail(value)));
        if lines.len() > 6 {
            return detail(body);
        }
    }
    let text = lines.join("\n");
    if text.len() > 360 { detail(body) } else { text }
}

enum Decision {
    Once,
    Always,
    Declined,
}

fn ask(parent: WindowId, target: &Target, scope: &Scope, body: &Value) -> (Question, mpsc::Receiver<Decision>) {
    let app = &target.permit.options.title;
    let where_ = tr!("{} · Window {} · Tab {}", app, target.permit.window, target.position);
    let persistent = target.permit.options.remembered.enabled();
    let (title, message, explanation) = if scope.key == "agent:inspect" {
        (
            if persistent { tr!("Allow This Read?") } else { tr!("Allow One Read?") },
            tr!("An agent wants to read this document. The reply can include its contents.").to_owned(),
            tr!("Always Allow lets any local client in this account read all documents opened in {}, now and on later launches. You can revoke access in Review Access.", app),
        )
    } else {
        let action = olo_kit::words::tr(scope.label);
        (
            if persistent { tr!("Allow This Edit?") } else { tr!("Allow One Edit?") },
            tr!("An agent wants to run “{}” on this document. No file will be saved.", action),
            tr!("Always Allow lets any local client in this account use “{}” on all documents opened in {}, now and on later launches. You can revoke access in Review Access.", action, app),
        )
    };
    let mut text = format!("{where_}\n\n{message}");
    let choices: &[&str] = if persistent {
        text.push_str("\n\n");
        text.push_str(&explanation);
        &["Allow Once", "Always Allow", "Cancel"]
    } else {
        &["Allow Once", "Cancel"]
    };
    let arguments = arguments(target.permit.options.foundation, body);
    if !arguments.is_empty() {
        text.push_str("\n\n");
        text.push_str(&arguments);
    }
    let (send, answer) = mpsc::channel();
    let question = open_protected_alert_over(parent, title, "warning", &text, choices, move |choice| {
        let _ = send.send(match choice {
            Some(0) => Decision::Once,
            Some(1) if persistent => Decision::Always,
            _ => Decision::Declined,
        });
    });
    (Question(question), answer)
}

fn process(proxy: &Proxy, request: &DocumentRequest) -> Response {
    let op = intent(&request.body)?;
    let deadline = Deadline { until: request.until, cancel: request.cancel.clone() };
    if !deadline.live() {
        return Err(EXPIRED.into());
    }
    let (window, target) = deadline.select(proxy, request.window)?;
    if !deadline.live() {
        return Err(EXPIRED.into());
    }
    if request.body.get("revision").is_some_and(|rev| rev.as_u64() != Some(target.revision)) {
        return Err(UNAVAILABLE.into());
    }
    let scope = Scope::for_action(&target, op)?;
    let remember = if scope.remembered {
        false
    } else {
        let (prompt, answer) = ask(window.id(), &target, &scope, &request.body);
        let choice = deadline.wait(answer, Some(&window))?;
        drop(prompt);
        match choice {
            Decision::Once => false,
            Decision::Always => true,
            Decision::Declined => return Err("Document access was declined.".into()),
        }
    };
    let (selected, current) = deadline.select(proxy, request.window)?;
    if selected.id() != window.id() || !target.same(Some(current)) {
        return Err(UNAVAILABLE.into());
    }
    let approved = target.clone();
    let approval = scope.clone();
    let when = deadline.clone();
    let body = request.body.clone();
    let (tx, rx) = mpsc::channel();
    window.update(move |w, cx| {
        let result = if !when.live() || !approval.current(&approved) || !approved.same(w.document_target(cx)) { Err(UNAVAILABLE.into()) } else { w.agent_document(&body, cx) };
        let _ = tx.send(result);
    });
    let result = deadline.wait(rx, Some(&window))??;

    if remember {
        scope.remember(&target, &window, &deadline);
    }
    if op.is_some() {
        // An edit does not also grant an inspection. Some editors return
        // the updated document along with the edit's revision.
        let mut receipt = json!({"edited":true});
        if let Some(n) = result.get("revision").and_then(Value::as_u64) {
            receipt["revision"] = n.into();
        }
        Ok(receipt)
    } else {
        target.permit.check().map_err(|_| UNAVAILABLE)?;
        if !deadline.live() {
            return Err(EXPIRED.into());
        }
        if scope.remembered && !scope.current(&target) {
            return Err(UNAVAILABLE.into());
        }
        Ok(result)
    }
}

pub(super) fn serve(proxy: Proxy, requests: mpsc::Receiver<DocumentRequest>) {
    // Serial questions keep a second request from covering an earlier
    // permission alert while the user is reading it.
    std::thread::spawn(move || {
        for request in requests {
            let response = process(&proxy, &request);
            let _ = request.reply.send(response);
        }
    });
}
