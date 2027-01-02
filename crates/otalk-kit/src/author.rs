//! Source windows use the same revision checks as the command-line client.
//! An incomplete edit stays in the profile, separate from installed files.

mod changes;
mod draft;
mod layers;
mod request;
pub(crate) use changes::Actions;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use olo_kit::{
    Child, Cx, Element, Menu, MenuBar, ParentElement as _, SharedString, Styled as _, View, WindowHandle, WindowOptions, div, metrics as m, px, store, style, tr, undo,
    widgets::{Button, MenuField, StringView, TabView, open_alert},
};
use otalk_tools::{Client, Edit, Event, Operation, Request, Response, VERSION};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    editor::{Edited, Page},
    files::{Cancellation, Choices},
};
use otalk_check::Expectation;

const TABS: [&str; 4] = ["Source", "Rules", "Layers", "Results"];

fn editor_title(app_title: &str, standalone: bool) -> String {
    let suffix = if standalone { tr!("Change Request") } else { tr!("Source") };
    format!("{app_title} · {suffix}")
}

pub(crate) fn open(profile: &Path, app: &str, title: &str, command: &str, restore: Option<Work>, actions: Option<Actions>) -> WindowHandle<Author> {
    let profile = profile.to_owned();
    let app = app.to_owned();
    let tab = match command {
        "otalk-rules" => 1,
        "otalk-layers" => 2,
        _ => 0,
    };
    let ask = command == "otalk-ask" && actions.is_some();
    let standalone = ask && !restore.as_ref().is_some_and(|work| work.in_editor);
    let app_title = title.to_owned();
    let title = editor_title(&app_title, standalone);
    let spec = if standalone {
        WindowOptions::new(title, 640., 540.).floating().min_size(400., 480.).restore_key("ask")
    } else {
        WindowOptions::new(title, 680., 510.).min_size(364., 204.).restore_key("source")
    };
    olo_kit::open_window(spec, move |cx| {
        let root = profile.join(&app).join("source-draft.json");
        let client = Client::new(profile).with_window(crate::Desktop::accepts);
        let events = client.subscribe();
        let target = cx.messenger();
        std::thread::spawn(move || {
            for event in events {
                if !target.send(Msg::Progress(event)) {
                    break;
                }
            }
        });
        let source = cx.new_view(|_| Page::new(String::new(), style::MONO_SIZE, true, false));
        cx.subscribe(&source, |a: &mut Author, _: &Edited, cx| {
            a.work.files.insert(a.work.path.clone(), a.source.read(cx).text().to_owned());
            a.changed(cx);
        });
        let details = cx.new_view(|_| Page::new(String::new(), style::PLAIN_SIZE, false, false));
        let mut work = restore.unwrap_or_else(|| Work { app: app.clone(), path: "app.otalk".into(), ..Default::default() });
        work.in_editor = false;
        let completed = work.finished.take();
        if ask {
            // The window comes up with the page it is about to have.
            cx.hold_commit(changes::HOLD);
        }
        let mut editor = Author {
            app_title,
            field_language: None,
            source,
            details,
            client,
            root,
            work,
            tab,
            info: Value::Null,
            installed: None,
            published: None,
            safe_start: None,
            choose: [0; 4],
            files: vec![],
            rules: vec![],
            requested_rule: None,
            layers: vec![],
            manager: layers::Manager::new(cx),
            changes: changes::Changes::new(actions, ask, standalone, completed, cx),
            status: "Opening…".into(),
            request: None,
            generation: 0,
            save: None,
            draft: None,
            valid: false,
            results: String::new(),
            jump: None,
            failed: Vec::new(),
            exporting: None,
        };
        editor.ask(Operation::Discover, Kind::Load, cx);
        editor
    })
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct Work {
    pub(crate) app: String,
    path: String,
    base: Option<String>,
    files: BTreeMap<String, String>,
    edits: Vec<Edit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    question: Option<changes::Question>,
    // Only the desktop handoff needs to know which window to return to.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    in_editor: bool,
    /// The change that was accepted, for the page that says so. Only the
    /// desktop handoff needs this too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finished: Option<changes::Completed>,
}

/// What a window reads besides the app's source when it opens.
#[derive(Default)]
pub(crate) struct Opened {
    saved: Option<Work>,
    safe_start: Option<String>,
    icon: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Load,
    Read,
    Check,
    Reviews,
    Plan,
    Preview,
    Apply,
    Reload,
    Discard,
    Guide,
}

pub(crate) enum Msg {
    Installed(String),
    LayerDetails,
    Done(Kind, u64, Box<Response>, Opened),
    Host(changes::Finish),
    Seen(String),
    ReviewChanged(String),
    Part(usize),
    Sample(String, usize),
    Confirmed(String, bool),
    ClaudeInstalled(bool),
    Progress(Event),
    Tab(usize),
    Rule(String),
    Pick(usize),
    Command(&'static str),
    Exported(Result<bool, String>),
    Ignore,
}

pub(crate) struct Author {
    app_title: String,
    field_language: Option<&'static str>,
    source: Child<Page>,
    details: Child<Page>,
    client: Client,
    root: PathBuf,
    work: Work,
    tab: usize,
    info: Value,
    installed: Option<String>,
    published: Option<String>,
    safe_start: Option<String>,
    choose: [usize; 4],
    files: Vec<String>,
    rules: Vec<String>,
    requested_rule: Option<String>,
    layers: Vec<String>,
    manager: layers::Manager,
    changes: changes::Changes,
    // StringView translates literals when it draws. Keep errors and
    // rule names as supplied, even if they match a catalog entry.
    status: SharedString,
    request: Option<String>,
    generation: u64,
    save: Option<olo_kit::app_kit::TimerId>,
    draft: Option<String>,
    valid: bool,
    results: String,
    jump: Option<(String, usize, usize)>,
    failed: Vec<Expectation>,
    exporting: Option<Cancellation>,
}

/// The request that an app left for Claude Code. Call this on a worker.
pub(crate) fn saved_request(profile: &Path, app: &str) -> Option<crate::ChangeRequest> {
    // The window that had it can have closed a moment ago.
    store::flush();
    let work = store::load::<Work>(&profile.join(app).join("source-draft.json"))?;
    work.question.filter(|question| question.saved).map(|question| question.request)
}

fn request_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("window-{}-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos(), NEXT.fetch_add(1, Ordering::Relaxed))
}

impl Author {
    fn ask(&mut self, op: Operation, kind: Kind, cx: &mut Cx<Self>) {
        if self.request.is_some() {
            return;
        }
        let id = request_id();
        self.request = Some(id.clone());
        self.status = match kind {
            Kind::Load | Kind::Read => "Opening…".into(),
            Kind::Check => "Checking…".into(),
            Kind::Reviews => self.status.clone(),
            Kind::Plan => "Reviewing layer changes…".into(),
            Kind::Preview => "Preparing a preview…".into(),
            Kind::Apply => "Applying…".into(),
            Kind::Reload => "Loading revision…".into(),
            Kind::Discard => "Discarding…".into(),
            Kind::Guide => "Opening the guide…".into(),
        };
        let generation = self.generation;
        let base = if matches!(kind, Kind::Load | Kind::Guide) { None } else { self.work.base.clone() };
        let request = Request { version: VERSION, id, app: self.work.app.clone(), window: None, base, operation: op };
        let recover = (matches!(kind, Kind::Load) && self.work.base.is_none()).then(|| self.root.clone());
        let profile = if matches!(kind, Kind::Load) { self.root.parent().and_then(Path::parent).map(Path::to_owned) } else { None };
        let client = self.client.clone();
        cx.work(
            move || {
                let mut opened = Opened::default();
                if let Some(profile) = profile {
                    opened.safe_start = std::env::current_exe().ok().and_then(|program| layers::safe_start(&program, &profile, &request.app));
                    opened.icon = olo_xdg::icon_for_app(olo_kit::app_id());
                }
                let response = client.request(request);
                if let Some(path) = recover {
                    // A window closed moments ago may still have its draft in the writer's queue.
                    store::flush();
                    opened.saved = store::load::<Work>(&path);
                }
                (response, opened)
            },
            move |(response, opened)| Msg::Done(kind, generation, Box::new(response), opened),
        );
        cx.invalidate();
    }

    // The editor can hear about its own Apply before the reply arrives.
    // Finish that request first. Repeated notices for one revision are free.
    fn follow_installation(&mut self, cx: &mut Cx<Self>) {
        if self.request.is_some() || self.changes.active() || self.manager.naming() {
            return;
        }
        let Some(revision) = self.published.take() else { return };
        if self.installed.as_ref() == Some(&revision) {
            return;
        }
        self.valid = false;
        self.draft = None;
        self.changes.retire_preview();
        if self.dirty() {
            // Keep the text, selection and base together until Discard.
            self.status = "The app changed. Copy your edits before discarding this draft.".into();
            cx.invalidate();
            return;
        }
        if self.manager.pending() {
            self.tab = 2;
        }
        self.manager.reset();
        self.retire_edits();
        self.ask(Operation::Discover, Kind::Load, cx);
    }

    fn changed(&mut self, cx: &mut Cx<Self>) {
        self.manager.reset();
        self.generation += 1;
        self.failed.clear();
        self.jump = None;
        self.valid = false;
        self.changes.retire_preview();
        self.status = "Draft".into();
        self.schedule_save(cx);
    }

    fn schedule_save(&mut self, cx: &mut Cx<Self>) {
        if let Some(timer) = self.save.take() {
            cx.cancel(timer);
        }
        self.save = Some(cx.after_do(Duration::from_millis(250), |a, cx| {
            a.save = None;
            a.keep(cx);
        }));
        cx.invalidate();
    }

    fn keep(&mut self, cx: &mut Cx<Self>) {
        if let Some(timer) = self.save.take() {
            cx.cancel(timer);
        }
        store::save(self.root.clone(), &self.work);
    }

    fn dirty(&self) -> bool {
        !self.work.files.is_empty() || !self.work.edits.is_empty()
    }

    // Results and their actions belong to the edits that produced them.
    // A later visit to Results must not confirm a discarded comparison.
    fn retire_edits(&mut self) {
        self.work.files.clear();
        self.work.edits.clear();
        self.failed.clear();
        self.jump = None;
        self.results.clear();
    }

    fn done(&mut self, kind: Kind, generation: u64, response: Response, saved: Option<Work>, cx: &mut Cx<Self>) {
        if self.request.as_deref() != Some(&response.id) {
            return;
        }
        self.request = None;
        cx.invalidate();
        if let Some(error) = response.error {
            self.manager.reset();
            self.status = error.message.clone().into();
            self.results = error.message;
            self.tab = 3;
            self.refresh(cx);
            return;
        }
        let result = response.result;
        match kind {
            Kind::Load => {
                self.manager.reset();
                self.manager.load(&result["layers"]);
                self.installed = response.revision.clone();
                if let Some(saved) = saved
                    && saved.app == self.work.app
                    && (!saved.files.is_empty() || !saved.edits.is_empty() || saved.question.is_some())
                {
                    self.work = saved;
                }
                if self.work.base.is_some() && self.work.base != response.revision && self.dirty() {
                    self.status = "The app changed. Copy your edits before discarding this draft.".into();
                } else {
                    self.work.base = response.revision;
                    self.status = if self.dirty() { "Recovered draft" } else { "Installed source" }.into();
                }
                self.rules = result["text"].as_object().into_iter().flat_map(|map| map.keys().cloned()).collect();
                let selected = self.layers.get(self.choose[2]).cloned();
                self.layers = items(&result["layers"]).filter_map(|l| l["id"].as_str().map(str::to_owned)).collect();
                self.files = items(&result["files"]).filter_map(Value::as_str).filter(|f| f.ends_with(".otalk") || *f == "spec.md").map(str::to_owned).collect();
                self.files.extend(self.layers.iter().map(|id| format!("layers/{id}.otalk")));
                for file in self.work.files.keys() {
                    if !self.files.contains(file) {
                        self.files.push(file.clone());
                    }
                }
                self.choose[0] = self.files.iter().position(|f| f == &self.work.path).unwrap_or_default();
                self.choose[2] = selected.and_then(|id| self.layers.iter().position(|item| *item == id)).unwrap_or_default();
                self.info = result;
                self.choose_rule();
                self.read(cx);
            }
            Kind::Read => {
                if let Some(text) = result["text"].as_str() {
                    self.show_text(text, cx);
                    self.status = if self.dirty() { "Draft" } else { "Installed source" }.into();
                }
            }
            Kind::Plan if self.generation == generation => self.planned(&result),
            Kind::Plan => self.manager.reset(),
            Kind::Check => {
                self.draft = result["draft"].as_str().map(str::to_owned);
                self.valid = result["valid"].as_bool().unwrap_or(false) && generation == self.generation && self.draft.is_some();
                let summary = &result["summary"];
                let unchecked = items(&summary["unchecked_layers"]).filter_map(Value::as_str).collect::<Vec<_>>();
                self.status = if generation != self.generation {
                    "Check the latest edit.".into()
                } else if self.valid && !unchecked.is_empty() {
                    let passed = items(&result["report"]["evidence"]).filter(|test| test["status"] == "passed").count();
                    format!("{}  ·  {passed}", tr!("Passed")).into()
                } else if self.valid || result["passed"] == true {
                    "Checks passed.".into()
                } else {
                    "Review the results.".into()
                };
                if generation != self.generation {
                    return;
                }
                self.failed.clear();
                self.manager.overview = None;
                self.manager.details = false;
                if self.valid
                    && self.work.files.is_empty()
                    && let [edit] = self.work.edits.as_slice()
                    && summary["recheck_access"] != true
                    && items(&summary["new_access"]).next().is_none()
                    && items(&summary["migrations"]).next().is_none()
                    && items(&result["diagnostics"]).next().is_none()
                {
                    self.manager.overview = self.toggle_overview(edit, &summary["layers_plan"]);
                }
                if !self.valid && self.draft.is_some() && items(&result["report"]["evidence"]).all(|e| e["status"] == "passed") {
                    self.failed = items(&result["before"]["evidence"])
                        .filter(|e| e["status"] == "failed")
                        .filter_map(|e| Some(Expectation { rule: e["rule"].as_str()?.into(), name: e["name"].as_str()?.into(), assertion: e["assertion"].as_str()?.into() }))
                        .collect();
                    if !self.failed.is_empty()
                        && self.work.files.is_empty()
                        && let [Edit::Toggle { layer, enabled: true }] = self.work.edits.as_slice()
                        && result["summary"]["restore_layer"].as_str() == Some(layer)
                    {
                        let op = Operation::Batch { edits: self.work.edits.clone(), expect: std::mem::take(&mut self.failed) };
                        self.ask(op, Kind::Check, cx);
                        return;
                    }
                }
                self.results = setting_changes(&self.info, &self.work.edits);
                if !unchecked.is_empty() {
                    self.results.push_str(tr!("OTalk skipped checks for disabled layers."));
                    for id in unchecked {
                        self.results.push_str(&format!("\n{}  ·  layers/{id}.otalk", self.manager.label(id)));
                    }
                    self.results.push_str("\n\n");
                }
                self.results.push_str(&describe(&result));
                if !self.failed.is_empty() {
                    self.results.push_str("\n\nThese assertions failed on the installed version and passed on the draft.");
                    for e in &self.failed {
                        self.results.push_str(&format!("\n{}  ·  {}\n{}", e.rule, e.name, e.assertion));
                    }
                }
                self.jump = items(&result["diagnostics"]).find_map(location);
                self.tab = 3;
                if result.get("passed").is_some() {
                    self.ask(Operation::Discover, Kind::Reviews, cx);
                }
            }
            Kind::Reviews => {
                if response.revision == self.installed {
                    self.info["reviews"] = result["reviews"].clone();
                }
            }
            Kind::Preview => {
                self.manager.overview = None;
                self.results = preview(&result);
                self.status = "Preview without your records".into();
                self.tab = 3;
            }
            Kind::Apply | Kind::Reload | Kind::Discard => {
                let layer = matches!(kind, Kind::Apply) && self.work.files.is_empty() && matches!(self.work.edits.as_slice(), [Edit::Toggle { .. }]);
                self.draft = None;
                self.valid = false;
                self.changes.retire_preview();
                if generation == self.generation {
                    self.retire_edits();
                }
                self.work.base = response.revision;
                self.keep(cx);
                self.tab = if layer { 2 } else { 0 };
                self.ask(Operation::Discover, Kind::Load, cx);
                return;
            }
            Kind::Guide => {
                self.manager.overview = None;
                self.results = result["text"].as_str().unwrap_or_default().to_owned();
                self.tab = 3;
                self.status = SharedString::new("otalk guide");
            }
        }
        self.refresh(cx);
    }

    fn show_text(&mut self, text: &str, cx: &mut Cx<Self>) {
        self.source.update(cx, |page, cx| {
            page.syntax(self.work.path.ends_with(".otalk"), cx);
            page.set(text, style::MONO_SIZE, true, cx);
            if let Some((path, start, end)) = &self.jump
                && path == &self.work.path
            {
                page.select(*start..*end, None, cx);
                self.jump = None;
            } else {
                page.select(0..0, Some((0, 0.0)), cx);
            }
        });
    }

    fn read(&mut self, cx: &mut Cx<Self>) {
        let Some(path) = self.files.get(self.choose[0]).cloned() else { return };
        self.work.path = path.clone();
        if let Some(text) = self.work.files.get(&path).cloned() {
            self.show_text(&text, cx);
        } else {
            self.source.update(cx, |p, cx| p.set("", style::MONO_SIZE, false, cx));
            self.ask(Operation::Read { path, draft: None }, Kind::Read, cx);
        }
    }

    fn refresh(&mut self, cx: &mut Cx<Self>) {
        self.retire_stale_preview();
        let text = match self.tab {
            1 => self.rule(),
            2 => self.layer(),
            3 if !self.changes.active() && !self.manager.details => self.manager.overview.clone().unwrap_or_else(|| self.change_description()),
            3 => self.change_description(),
            _ => {
                cx.invalidate();
                return;
            }
        };
        self.details.update(cx, |p, cx| {
            p.set(&text, style::PLAIN_SIZE, false, cx);
            p.select(0..0, None, cx);
        });
        cx.invalidate();
    }

    fn choose_rule(&mut self) {
        if let Some(rule) = &self.requested_rule
            && let Some(index) = self.rules.iter().position(|name| name == rule)
        {
            self.choose[1] = index;
            self.tab = 1;
            self.requested_rule = None;
        }
    }

    fn link(&self, command: &str) -> Option<(String, usize, usize)> {
        if self.tab != 1 {
            return None;
        }
        let id = self.rules.get(self.choose[1])?;
        let at = match command {
            "show-spec" => &self.info["specifications"][id],
            "show-source" => self.info["implementations"][id].get(0)?,
            "show-check" => &items(&self.info["checks"]).find(|check| check["rule"] == *id)?["at"],
            _ => return None,
        };
        let (path, start, end) = target(at)?;
        // Installed offsets are not coordinates in an unfinished edit.
        if !self.files.contains(&path) || self.work.files.contains_key(&path) || self.work.base != self.installed {
            return None;
        }
        Some((path, start, end))
    }

    fn rule_at(&self, cursor: usize) -> Option<usize> {
        if self.work.files.contains_key(&self.work.path) || self.work.base != self.installed {
            return None;
        }
        let span = |at: &Value| {
            let (path, start, end) = target(at)?;
            (path == self.work.path && (start..end).contains(&cursor)).then_some(end.saturating_sub(start))
        };
        self.rules
            .iter()
            .enumerate()
            .filter_map(|(i, rule)| {
                let spec = std::iter::once(&self.info["specifications"][rule]);
                let definitions = items(&self.info["implementations"][rule]);
                let checks = items(&self.info["rules"][rule]["checks"]).filter_map(|n| Some(&self.info["checks"][n.as_u64()? as usize]["at"]));
                let length = spec.chain(definitions).chain(checks).filter_map(span).min()?;
                Some((length, i != self.choose[1], i))
            })
            .min()
            .map(|(_, _, i)| i)
    }

    fn rule(&self) -> String {
        let Some(id) = self.rules.get(self.choose[1]) else { return "This app has no rules.".into() };
        let rule = &self.info["rules"][id];
        let revision = self.installed.as_deref().unwrap_or("");
        let last = self.info["reviews"]["last_verified"][id].as_str();
        let mut lines = vec![self.info["text"][id].as_str().unwrap_or(id).to_owned(), format!("Installed revision {}", revision.chars().take(12).collect::<String>())];
        // A provider or fixture can change while the source stays the
        // same. A passing check with earlier inputs is still on record.
        if let Some(status) = self.info["reviews"]["replay"][id].as_str() {
            lines.push(format!("Latest check  ·  {}", status.replace('_', " ")));
        } else if last.is_some() {
            lines.push("No check has run with the current inputs.".into());
        }
        lines.push(last.map_or_else(|| "No passing check recorded.".into(), |id| format!("Last verified at {}", id.chars().take(12).collect::<String>())));
        let definitions = items(&rule["definitions"]).filter_map(Value::as_str).collect::<std::collections::HashSet<_>>();
        for d in items(&self.info["definitions"]).filter(|d| d["id"].as_str().is_some_and(|k| definitions.contains(k))) {
            if let Some(name) = d["name"].as_str()
                && let Some(current) = menu_setting(&self.info, name)
            {
                lines.push(format!("Revision › Change {name}  ·  {}", setting_value(current)));
            }
        }
        for review in items(&self.info["reviews"]["reports"]).filter(|review| review["rule"] == *id) {
            if let Some(note) = review["note"].as_str() {
                lines.push(note.into());
            }
        }
        lines.push("\nDefinitions".into());
        for definition in items(&rule["definitions"]).filter_map(Value::as_str) {
            if let Some(d) = items(&self.info["definitions"]).find(|d| d["id"] == definition) {
                lines.push(format!("{}   {}  ·  {}", d["name"].as_str().unwrap_or(definition), d["at"]["file"].as_str().unwrap_or(""), d["at"]["start"]["line"]));
            }
        }
        lines.push("\nChecks".into());
        for index in items(&rule["checks"]).filter_map(Value::as_u64) {
            if let Some(name) = self.info["checks"][index as usize]["name"].as_str() {
                lines.push(name.into())
            }
        }
        for access in items(&rule["accesses"]).filter_map(Value::as_str) {
            lines.push(access.into());
        }
        lines.join("\n")
    }

    fn layer(&self) -> String {
        let i = self.choose[2];
        let mut lines = vec![];
        if let Some(id) = self.layers.get(i) {
            let layer = &self.info["layers"][i];
            let enabled = if self.disabled(id) { tr!("Disabled") } else { tr!("Enabled") };
            lines.push(format!("{}  ·  {enabled}", self.manager.label(id)));
            for line in items(&self.info["layer_descriptions"][id]).filter_map(Value::as_str) {
                lines.push(format!("\n{line}"));
            }
            lines.push(String::new());
            let requires = items(&layer["requires"]).filter_map(Value::as_str).map(|id| self.manager.label(id)).collect::<Vec<_>>();
            if !requires.is_empty() {
                lines.push(tr!("Requires {}", requires.join(", ")));
            }
            let dependents =
                items(&self.info["layers"]).filter(|l| items(&l["requires"]).any(|needed| needed == id)).filter_map(|l| l["id"].as_str()).map(|id| self.manager.label(id)).collect::<Vec<_>>();
            if !dependents.is_empty() {
                lines.push(tr!("Used by {}", dependents.join(", ")));
            }
            if items(&layer["access"]).next().is_some() {
                lines.push(format!("\n{}", tr!("Requested access")));
            }
            for a in items(&layer["access"]).filter_map(Value::as_str) {
                lines.push(a.into());
            }
            if self.manager.details {
                lines.push(format!("\n{}  ·  {}  ·  {}", layer["origin"].as_str().unwrap_or_default(), tr!("Version {}", layer["version"]), id));
            }
        } else {
            lines.push(tr!("No personal layers are installed.").into());
        }
        if !self.manager.details {
            return lines.join("\n");
        }
        if let Some(command) = &self.safe_start {
            lines.push(format!("\n{}", tr!("Safe start")));
            lines.push("Choose Copy Safe Start Command from the Layer menu. Close all windows of this app, then run the command in Terminal to open it without personal layers.".into());
            lines.push(command.clone());
        }
        lines.push(format!("\n{}", tr!("Revision history")));
        for h in self.info["history"].as_array().into_iter().flatten().rev().take(100) {
            let id = h["revision"].as_str().or_else(|| h["draft"].as_str()).unwrap_or("-");
            lines.push(format!("{}  ·  {}  ·  {}", h["phase"].as_str().unwrap_or_default(), h["actor"].as_str().unwrap_or_default(), id.chars().take(12).collect::<String>()));
        }
        lines.join("\n")
    }

    fn disabled(&self, id: &str) -> bool {
        items(&self.info["disabled"]).any(|v| v == id)
    }

    fn operation(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if matches!(
            command,
            "review-access"
                | "ask-change"
                | "ask-layer"
                | "ask-claude"
                | "ask-again"
                | "edit-request"
                | "stop-request"
                | "save-request"
                | "ask-for-changes"
                | "back-to-draft"
                | "decline-draft"
                | "undo-change"
                | "finish-change"
                | "hide-request"
                | "show-terminal"
                | "open-in-rex"
                | "copy-prompt"
                | "copy-details"
                | "sign-in"
                | "install-claude"
                | "compare-windows"
                | "stop-preview"
        ) {
            return self.change_command(command, cx);
        }
        if command == "cancel" {
            self.changes.cancel();
            if let Some(cancel) = &self.exporting {
                cancel.cancel();
                return true;
            }
            let Some(request) = self.request.clone() else { return false };
            let stop = Request { version: VERSION, id: request_id(), app: self.work.app.clone(), base: None, window: None, operation: Operation::Cancel { request } };
            let client = self.client.clone();
            cx.work(move || client.request(stop), |_| Msg::Ignore);
            return true;
        }
        if self.request.is_some() || self.changes.active() {
            return false;
        }
        if matches!(command, "rename-layer" | "duplicate-layer" | "remove-layer" | "toggle" | "earlier" | "later" | "review-name" | "cancel-layer") {
            return self.layer_operation(command, cx);
        }
        if self.manager.pending() && !(command == "check" && self.manager.can_check()) {
            return false;
        }
        if let Some((name, raw)) = command.strip_prefix("setting:").and_then(|s| s.split_once(':')) {
            let Some(value) = raw.parse::<usize>().ok().and_then(|i| self.info["settings"][name]["choices"].get(i)).cloned() else { return false };
            self.work.edits.retain(|e| !matches!(e,Edit::Setting{name:n,..} if n==name));
            self.work.edits.push(Edit::Setting { name: name.into(), value });
            self.changed(cx);
            return self.operation("check", cx);
        }
        match command {
            "layer-details" if self.tab == 2 => self.message(Msg::LayerDetails, cx),
            "copy-safe-start" => {
                let Some(command) = &self.safe_start else { return false };
                olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(command.clone()));
                self.status = "Safe start command copied.".into();
                self.tab = 2;
                self.refresh(cx);
            }
            "new-layer" => {
                let index = (1usize..).find(|i| !self.files.contains(&format!("layers/change-{i}.otalk"))).unwrap();
                let id = format!("change-{index}");
                let path = format!("layers/{id}.otalk");
                let version = &self.info["manifest"]["version"];
                let header = serde_json::json!({"id":id,"name":format!("Change {index}"),"app":self.work.app,"origin":"local","version":1,"base":[version,version],"host":[1,1]});
                self.work.files.insert(path.clone(), format!("// @layer {header}\n\n"));
                self.choose[0] = self.files.len();
                self.files.push(path);
                self.tab = 0;
                self.read(cx);
                self.source.focus(cx);
                self.changed(cx);
            }
            "export-layer" => {
                let Some(layer) = self.layers.get(self.choose[2]).cloned() else { return false };
                let (app, base) = (self.work.app.clone(), self.work.base.clone());
                let dir = self.root.parent().unwrap().to_path_buf();
                let registry = otalk_package::Registry::new(dir.parent().unwrap());
                let cancel = Cancellation::default();
                self.exporting = Some(cancel.clone());
                self.request = Some(request_id());
                self.status = "Preparing layer…".into();
                cx.work(
                    move || -> anyhow::Result<bool> {
                        let draft = registry.edit(&app)?;
                        anyhow::ensure!(draft.expected == base, "The revision changed. Reopen the layer before exporting it.");
                        let item = draft.layers.into_iter().find(|l| l.info().id == layer).ok_or_else(|| anyhow::anyhow!("This layer is no longer installed."))?;
                        let temp = tempfile::tempdir_in(dir)?;
                        let name = format!("{layer}.otpack");
                        let path = temp.path().join(&name);
                        item.pack(&path)?;
                        Choices::new(cancel).export(&name, &std::fs::read(path)?).map_err(anyhow::Error::msg)
                    },
                    |out| Msg::Exported(out.map_err(|e| e.to_string())),
                );
                cx.invalidate();
            }
            "confirm-failures" if self.failed.is_empty() || self.draft.is_none() || !self.dirty() => return false,
            "check" | "confirm-failures" => {
                if let Some(edit) = self.manager.proposal.take() {
                    self.work.edits.push(edit);
                    self.changed(cx);
                }
                let mut edits = self.work.edits.clone();
                edits.extend(self.work.files.iter().map(|(path, text)| Edit::Write { path: path.clone(), text: text.clone() }));
                let expect = if command == "confirm-failures" { self.failed.clone() } else { vec![] };
                let op = if edits.is_empty() { Operation::Check { rules: vec![], draft: None } } else { Operation::Batch { edits, expect } };
                self.ask(op, Kind::Check, cx);
            }
            "preview" if !self.dirty() || self.valid => self.ask(Operation::Preview { draft: self.draft.clone(), fixture: Default::default(), steps: vec![], draft_steps: vec![] }, Kind::Preview, cx),
            "apply" if self.valid => {
                let Some(draft) = self.draft.clone() else { return false };
                self.ask(Operation::Apply { draft }, Kind::Apply, cx);
            }
            "undo-code" if !self.dirty() => self.ask(Operation::Undo, Kind::Reload, cx),
            "redo-code" if !self.dirty() => self.ask(Operation::Redo, Kind::Reload, cx),
            "discard" if self.dirty() => {
                let generation = self.generation;
                let draft = self.draft.clone();
                let response = cx.listener(move |a: &mut Author, pick: &Option<usize>, cx| {
                    if *pick == Some(1) && a.generation == generation && a.draft == draft && a.dirty() && a.request.is_none() {
                        if let Some(draft) = draft.clone() {
                            a.ask(Operation::Discard { draft }, Kind::Discard, cx);
                        } else {
                            a.retire_edits();
                            a.keep(cx);
                            a.ask(Operation::Discover, Kind::Load, cx);
                        }
                    }
                });
                open_alert(cx, "Discard Draft", "warning", "Discard your edits since the last revision?", &["Cancel", "Discard"], response);
            }
            "guide" => self.ask(Operation::Guide { topic: "start".into() }, Kind::Guide, cx),
            "show-rule" if self.tab == 0 => {
                let Some(i) = self.rule_at(self.source.read(cx).selection().start) else { return false };
                self.choose[1] = i;
                self.tab = 1;
                self.refresh(cx);
            }
            "show-source" | "show-check" | "show-spec" => {
                let jump = match (self.tab, command) {
                    (2, "show-source") => self.layers.get(self.choose[2]).map(|id| (format!("layers/{id}.otalk"), 0, 0)),
                    (3, "show-source") => self.jump.clone(),
                    _ => self.link(command),
                };
                let Some((path, start, end)) = jump else { return false };
                let Some(file) = self.files.iter().position(|name| name == &path) else { return false };
                self.jump = Some((path, start, end));
                self.choose[0] = file;
                self.tab = 0;
                self.read(cx);
                self.source.focus(cx);
                cx.invalidate();
            }
            _ => return false,
        }
        true
    }
}

impl Author {
    /// The commands for text. They go to the field or the page that shows.
    fn edit_menu(&self, cx: &Cx<Self>) -> Menu {
        let asked = self.changes.active();
        let naming = (!asked && self.manager.naming()).then(|| self.manager.field().read(cx));
        let page = self.changes.field().or((!asked && self.tab == 0).then_some(&self.source)).map(|page| page.read(cx));
        // The terminal has the keyboard, and with it these commands.
        let typed = self.changes.work.session().is_some_and(|session| session.has_focus(cx));
        let undo = page.is_some_and(|page| page.can_undo()) || naming.is_some_and(|text| text.can_undo());
        let redo = page.is_some_and(|page| page.can_redo()) || naming.is_some_and(|text| text.can_redo());
        let menu = undo::edit_items_named(Menu::new("Edit"), undo.then_some(""), redo.then_some(""))
            .separator()
            .item("Cut", "cut")
            .key("x")
            .enabled(page.is_some_and(|page| !page.selection().is_empty()) || naming.is_some_and(|text| !text.selection().is_empty()))
            .item("Copy", "copy")
            .key("c")
            .item("Paste", "paste")
            .key("v")
            .enabled(page.is_some() || naming.is_some() || typed)
            .item("Select All", "select-all")
            .key("a");
        if !asked {
            return menu;
        }
        menu.separator().item("Copy Details", "copy-details").enabled(self.offers("copy-details", cx))
    }
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn location(value: &Value) -> Option<(String, usize, usize)> {
    target(&value["at"])
}

fn target(at: &Value) -> Option<(String, usize, usize)> {
    Some((at["file"].as_str()?.into(), at["start"]["byte"].as_u64()? as usize, at["end"]["byte"].as_u64()? as usize))
}

// Describe settings with the same labels and choices as the Revision menu.
fn menu_setting<'a>(info: &'a Value, name: &str) -> Option<&'a Value> {
    let setting = &info["settings"][name];
    setting["choices"].as_array()?.contains(&setting["value"]).then_some(&setting["value"])
}

fn setting_value(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}

fn setting_changes(info: &Value, edits: &[Edit]) -> String {
    let mut text = String::new();
    for edit in edits {
        if let Edit::Setting { name, value } = edit
            && let Some(current) = menu_setting(info, name)
            && items(&info["settings"][name]["choices"]).any(|v| v == value)
        {
            text.push_str(&format!("Draft setting  ·  {name}    {} → {}\n", setting_value(current), setting_value(value)));
        }
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

fn describe(result: &Value) -> String {
    let mut lines = vec![];
    for diagnostic in items(&result["diagnostics"]) {
        if let Some(path) = diagnostic["at"]["file"].as_str() {
            lines.push(format!("{path}  ·  Line {}", diagnostic["at"]["start"]["line"]));
        }
        if let Some(reason) = diagnostic["message"].as_str() {
            lines.push(reason.into())
        }
        if let Some(help) = diagnostic["help"].as_str() {
            lines.push(help.into())
        }
    }
    for issue in items(&result["issues"]) {
        lines.push(issue.as_str().map_or_else(|| issue.to_string(), str::to_owned));
    }
    if let Some(issue) = result["report"]["issue"].as_str() {
        lines.push(issue.into());
    }
    let rules = items(&result["summary"]["affected"]["rules"]).filter_map(Value::as_str).collect::<Vec<_>>();
    if !rules.is_empty() {
        lines.push(format!("Affected rules  ·  {}", rules.join(", ")));
    }
    if let Some(apps) = result["summary"]["affected_apps"].as_object() {
        for (app, names) in apps {
            let offers = items(names).filter_map(Value::as_str).collect::<Vec<_>>();
            lines.push(format!("{app} uses {}.", offers.join(", ")));
        }
    }
    for (key, label) in [("new_access", "New access"), ("migrations", "Data changes"), ("modified", "Changed definitions"), ("removed", "Removed definitions")] {
        let names = items(&result["summary"][key]).filter_map(Value::as_str).collect::<Vec<_>>();
        if !names.is_empty() {
            lines.push(format!("{label}  ·  {}", names.join(", ")));
        }
    }
    let plan = &result["summary"]["layers_plan"];
    if plan["old_order"] != plan["new_order"] || plan["before"] != plan["after"] || items(&plan["conflicts"]).next().is_some() {
        lines.push(layers::describe(plan));
    }
    for test in items(&result["report"]["evidence"]) {
        let status = match test["status"].as_str().unwrap_or_default() {
            "passed" => tr!("Passed"),
            "failed" => tr!("Failed"),
            "inconclusive" => tr!("Inconclusive"),
            "cancelled" => tr!("Canceled"),
            "timed_out" => tr!("Timed out"),
            other => other,
        };
        lines.push(format!("{status}  ·  {}", test["name"].as_str().unwrap_or_default()));
        if let Some(assertion) = test["assertion"].as_str() {
            lines.push(format!("Expected {assertion}"));
        }
        if let Some(actual) = test["actual"].as_str() {
            lines.push(actual.into());
        }
    }
    if lines.is_empty() {
        lines.push("There are no checks for this change.".into());
    }
    lines.join("\n")
}

/// Return each control's kind, name and displayed words for the two
/// sample previews. The accessibility name can differ from the label on screen.
pub fn preview_controls(view: &otalk_runtime::View) -> impl Iterator<Item = (&str, &str, String)> {
    preview_nodes(view).map(|(node, name, words)| (node.kind.as_str(), name, words))
}

fn preview_nodes(view: &otalk_runtime::View) -> impl Iterator<Item = (&otalk_runtime::Node, &str, String)> {
    use crate::controls::Props;
    let mut stack: Vec<_> = view.nodes.iter().rev().collect();
    std::iter::from_fn(move || {
        loop {
            let n = stack.pop()?;
            if n.flag("away") || n.flag("hidden") || n.flag("secret") || n.flag("private") {
                continue;
            }
            if matches!(n.kind.as_str(), "VaultModel" | "RexVault") {
                // The sidebar link stays visible on the terminal page. Only
                // describe its public position, never a private field.
                if n.kind == "RexVault" {
                    let link = n.children.iter().find(|c| c.kind == "VaultLink" && !c.flag("away") && !c.flag("hidden") && !c.flag("secret"));
                    if let Some(link) = link {
                        let edge = if link.string("position") == "top" { tr!("Top") } else { tr!("Bottom") };
                        return Some((if n.flag("preview") { n } else { link }, tr!("Secrets Vault"), edge.to_owned()));
                    }
                    if !n.flag("preview") {
                        continue;
                    }
                }
                return Some((n, tr!("Secrets Vault"), String::new()));
            }
            stack.extend(n.children.iter().rev());
            let name = n.string("name");
            let mut words = match n.kind.as_str() {
                "Check" | "Switch" => {
                    let state = if n.flag("on") { "checked" } else { "unchecked" };
                    match n.string("label") {
                        label if label.is_empty() || label == name => state.to_owned(),
                        label => format!("{label}    {state}"),
                    }
                }
                "Choices" => {
                    let chosen = n.usize("chosen");
                    n.props
                        .get("options")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .enumerate()
                        .map(|(i, option)| if i == chosen { format!("{option} (selected)") } else { option.to_owned() })
                        .collect::<Vec<_>>()
                        .join("    ")
                }
                "Field" | "Editor" if n.string("text").is_empty() => n.string("hint").to_owned(),
                "Field" | "Editor" => n.string("text").to_owned(),
                "Text" | "Span" => n.string("content").to_owned(),
                "Button" if !n.string("label").is_empty() => n.string("label").to_owned(),
                "Button" => n.label().to_owned(),
                _ => n.text().to_owned(),
            };
            if !name.is_empty() || !words.is_empty() {
                if n.flag("disabled") {
                    let state = tr!("Disabled");
                    let marked = |s: &str| s.trim_end_matches(')').strip_suffix(state).is_some_and(|prefix| prefix.is_empty() || prefix.ends_with([' ', '(', '·']));
                    if !marked(name) && !marked(&words) {
                        // The review already prints the accessible name.
                        if words == name || words.is_empty() {
                            words = state.to_owned();
                        } else {
                            words.push_str("    ");
                            words.push_str(state);
                        }
                    }
                }
                return Some((n, name, words));
            }
        }
    })
}

#[derive(Clone, Debug, Default)]
struct PreviewPage {
    lines: Vec<String>,
    choices: Vec<(&'static str, Vec<String>)>,
}

impl PreviewPage {
    fn text(&self) -> String {
        let choices = self.choices.iter().filter(|(_, options)| !options.is_empty()).map(|(name, options)| format!("{name}    {}", options.join(" · ")));
        self.lines.iter().cloned().chain(choices).collect::<Vec<_>>().join("\n")
    }
}

type PreviewLines = [Option<PreviewPage>; 2];

fn preview_lines(result: &Value) -> PreviewLines {
    use crate::controls::Props;
    ["before", "after"].map(|key| {
        let view = serde_json::from_value::<otalk_runtime::View>(result[key]["view"].clone()).ok()?;
        let mut controls = preview_nodes(&view).peekable();
        let mut page = PreviewPage::default();
        while let Some((node, name, words)) = controls.next() {
            let mut line = if name.is_empty() || name == words {
                words.clone()
            } else if words.is_empty() {
                name.to_owned()
            } else {
                format!("{name}    {words}")
            };
            // A field chooses its hint when it is drawn, so this has both.
            if node.kind == "Field" && !node.multiline() && node.string("text").is_empty() {
                let compact = node.string("compact_hint");
                if !compact.is_empty() && !node.string("hint").is_empty() && compact != node.string("hint") {
                    line.push_str(&format!("    {}    {}", tr!("Short"), draft::short(compact)));
                }
            }
            // A trail of matching rings needs one line in the review.
            // The live tree still gives each sprite its own position.
            if node.kind == "Sprite" {
                let mut count = 1;
                while controls.next_if(|(item, n, w)| item.kind == "Sprite" && *n == name && *w == words).is_some() {
                    count += 1;
                }
                if count > 1 {
                    line.push_str(&format!(" × {count}"));
                }
            }
            if matches!(node.kind.as_str(), "VaultModel" | "RexVault") {
                page.choices.extend(crate::controls::platform::vault_choices(node));
            }
            page.lines.push(line);
        }
        Some(page)
    })
}

fn preview_text(lines: &PreviewLines, headings: [&str; 2]) -> String {
    headings.into_iter().zip(lines).filter_map(|(heading, page)| Some(format!("{heading}\n{}", page.as_ref()?.text()))).collect::<Vec<_>>().join("\n\n")
}

fn preview(result: &Value) -> String {
    preview_text(&preview_lines(result), ["Installed view", "Proposed view"])
}

impl View for Author {
    type Message = Msg;

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "close" => cx.request_close(),
            "quit" => olo_kit::close_all_and_quit(),
            "undo" | "redo" | "cut" | "copy" | "paste" | "select-all" => {
                let page = match self.changes.field() {
                    Some(page) => page,
                    None if self.changes.active() => return self.changes.work.session().is_some_and(|session| session.edit(command, cx)),
                    None if self.manager.naming() => return self.manager.field_command(command, cx),
                    None if self.tab == 0 => &self.source,
                    None => &self.details,
                };
                return page.update(cx, |p, cx| p.command(command, cx));
            }
            _ => return self.operation(command, cx),
        }
        true
    }

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            Msg::Installed(revision) => self.published = Some(revision),
            Msg::LayerDetails => {
                self.manager.details = !self.manager.details;
                self.refresh(cx);
            }
            Msg::Host(finish) => self.finished(finish, cx),
            Msg::Seen(id) => self.seen(&id, cx),
            Msg::ReviewChanged(id) => self.review_changed(&id, cx),
            Msg::Part(part) => {
                self.changes.part = part;
                cx.invalidate();
            }
            Msg::Sample(id, index) => self.show_sample(&id, index, cx),
            Msg::Confirmed(id, yes) => self.confirmed(&id, yes, cx),
            Msg::ClaudeInstalled(installed) => self.claude_installed(installed, cx),
            Msg::Exported(outcome) => {
                self.request = None;
                self.exporting = None;
                self.status = match outcome {
                    Ok(true) => "Layer exported.".into(),
                    Ok(false) => "Export canceled.".into(),
                    Err(s) => s.into(),
                };
                cx.invalidate();
            }
            Msg::Progress(event) if self.request.as_deref() == Some(&event.request) && event.total > 1 => {
                let rule = event.rule.as_deref().unwrap_or_else(|| tr!("Checking…"));
                self.status = format!("{rule}  ·  {}", tr!("{} of {}", event.done, event.total)).into();
                cx.invalidate();
            }
            Msg::Done(kind, n, response, opened) => {
                let loaded = matches!(kind, Kind::Load) && self.request.as_deref() == Some(&response.id);
                if loaded {
                    self.safe_start = opened.safe_start;
                }
                self.done(kind, n, *response, opened.saved, cx);
                if loaded {
                    // An app without an entry of its own can name an icon
                    // that comes with Olo.
                    let named = || self.info["manifest"]["icon"].as_str().filter(|name| !name.is_empty() && !name.contains('/')).map(str::to_owned);
                    self.changes.icon = opened.icon.or_else(named).map_or(SharedString::new_static("application"), SharedString::from);
                }
                if self.request.is_none() && std::mem::take(&mut self.changes.open_after_load) {
                    self.opened(cx);
                }
            }
            Msg::Rule(rule) => {
                if self.request.is_some() && self.changes.active() {
                    return;
                }
                self.leave_request(cx);
                self.requested_rule = Some(rule);
                self.choose_rule();
                self.refresh(cx);
            }
            Msg::Tab(index) => {
                if self.request.is_some() && self.changes.active() {
                    return;
                }
                if self.changes.active() {
                    self.leave_request(cx);
                    self.status = "Installed source".into();
                }
                if index != self.tab && self.manager.pending() {
                    self.manager.reset();
                    self.status = "Installed source".into();
                    self.results.clear();
                }
                self.tab = index;
                self.refresh(cx);
            }
            Msg::Pick(index) => {
                self.choose[self.tab] = index;
                self.manager.details = false;
                if self.tab == 0 {
                    self.read(cx);
                }
                self.refresh(cx);
            }
            Msg::Command(name) => {
                self.command(name, cx);
            }
            _ => {}
        }
        if self.published.is_some() {
            self.follow_installation(cx);
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(editor_title(&self.app_title, self.changes.standalone));
        if self.field_language != Some(olo_kit::words::current().code) {
            let (language, [source, details, request, change, revision, smaller]) = olo_kit::words::tr_together([
                "Source",
                "Details",
                "Requested change",
                "For example: Show each button’s keyboard shortcut.",
                "What should be different?",
                "For example: Use smaller letters.",
            ]);
            self.source.update(cx, |page, cx| page.labels(source, "", cx));
            self.details.update(cx, |page, cx| page.labels(details, "", cx));
            self.changes.page.update(cx, |page, cx| page.labels(request, change, cx));
            self.changes.revision.update(cx, |page, cx| page.labels(revision, smaller, cx));
            self.field_language = Some(language.code);
        }
        let bar = MenuBar::of(self, cx, |a, cx| {
            if a.changes.standalone {
                let request = a.request_items(Menu::new("Request").app_items(None), cx).close_quit();
                return vec![request, a.edit_menu(cx), a.claude_menu(cx)];
            }
            let ready = a.request.is_none() && !a.manager.pending() && !a.changes.active();
            let checking = a.request.is_none() && a.manager.can_check() && !a.changes.active();
            let page = a.source.read(cx);
            let mut menus = vec![
                Menu::new("File")
                    .app_items(None)
                    .item("New Layer", "new-layer")
                    .keyed_as("new")
                    .key("n")
                    .enabled(ready && !a.info.is_null())
                    .item("Export Layer…", "export-layer")
                    .enabled(ready && a.tab == 2 && a.choose[2] < a.layers.len())
                    .separator()
                    .item("Check", "check")
                    .enabled(checking)
                    .item("Preview", "preview")
                    .enabled(ready && (!a.dirty() || a.valid))
                    .item("Apply", "apply")
                    .enabled(ready && a.valid)
                    .item("Discard Draft…", "discard")
                    .enabled(ready && a.dirty())
                    .close_quit(),
                a.edit_menu(cx),
            ];
            if !a.layers.is_empty() || a.safe_start.is_some() {
                menus.push(a.layer_menu());
            }
            if let Some(menu) = a.change_menu(cx) {
                menus.push(menu);
            }
            if a.changes.active() {
                menus.push(a.claude_menu(cx));
            }
            let mut revision = Menu::new("Revision")
                .item("Show Rule for Selection", "show-rule")
                .enabled(ready && a.tab == 0 && a.rule_at(page.selection().start).is_some())
                .item("Show Specification", "show-spec")
                .enabled(ready && a.link("show-spec").is_some())
                .item("Show Check", "show-check")
                .enabled(ready && a.tab == 1 && a.link("show-check").is_some())
                .separator();
            if let Some(all) = a.info["settings"].as_object() {
                let mut any = false;
                for (name, setting) in all {
                    if setting["choices"].as_array().is_none_or(Vec::is_empty) {
                        continue;
                    }
                    let mut choices = Menu::new(format!("Change {name}"));
                    for (i, value) in items(&setting["choices"]).enumerate() {
                        choices = choices.item(setting_value(value), format!("setting:{name}:{i}")).checked(&setting["value"] == value).enabled(ready);
                    }
                    revision = revision.submenu(choices);
                    any = true;
                }
                if any {
                    revision = revision.separator();
                }
            }
            menus.push(
                revision
                    .item("Undo Code Change", "undo-code")
                    .enabled(ready && !a.dirty())
                    .item("Redo Code Change", "redo-code")
                    .enabled(ready && !a.dirty())
                    .separator()
                    .item("otalk Guide", "guide")
                    .enabled(ready),
            );
            menus
        });
        if self.changes.active() {
            return div().size_full().flex().flex_col().child(bar).child(self.request_page(cx));
        }
        let width = f32::from(cx.viewport_size().width);
        let ready = self.request.is_none();
        let room = width - 2. * (m::SPACING + m::WINDOW_INSET);
        let mut body = div().flex().flex_col().gap(px(m::TIGHT)).flex_1().min_h_0();
        if self.tab == 2 && self.manager.naming() {
            body = body.child(self.manager.name_row(cx));
        } else if self.tab < 3 {
            let (name, items) = match self.tab {
                0 => ("File", &self.files),
                1 => ("Rule", &self.rules),
                _ => ("Layer", &self.layers),
            };
            let choices = items.iter().map(|id| SharedString::from(if self.tab == 2 { self.manager.label(id).to_owned() } else { id.clone() })).collect();
            let menu = MenuField::new("source-item", choices, self.choose[self.tab])
                .name(name)
                .enabled(ready && !self.manager.pending() && !items.is_empty())
                .empty("None")
                .on_change(cx.msg_with(|n: &usize| Msg::Pick(*n)));
            if self.tab == 2 {
                body = body.child(self.layer_picker(menu, room, cx));
            } else {
                let mut row = div().flex().items_center().gap(px(m::TIGHT)).child(div().flex_1().min_w_0().child(menu));
                if self.tab == 1 {
                    let linked = self.link("show-source").is_some();
                    row = row.child(Button::new("Show Source").enabled(ready && !self.manager.pending() && linked).on_click(cx.msg_with(|_| Msg::Command("show-source"))));
                }
                body = body.child(row);
            }
        } else if self.manager.proposal.is_some() {
            let back = Button::new("Back to Layers").enabled(ready).on_click(cx.msg_with(|_| Msg::Command("cancel-layer")));
            let space = room - back.natural_width() - m::TIGHT;
            let mut actions = div().flex().gap(px(m::TIGHT)).child(back);
            if self.manager.overview.is_some() {
                actions = actions.child(self.details_action(space, cx));
            }
            body = body.child(actions);
        } else if self.manager.overview.is_some() {
            body = body.child(div().flex().child(self.details_action(room, cx)));
        } else if !self.failed.is_empty() {
            body = body.child(div().flex().child(Button::new("Confirm Expected Failures").enabled(ready).on_click(cx.msg_with(|_| Msg::Command("confirm-failures")))));
        } else if self.jump.is_some() {
            body = body.child(div().flex().child(Button::new("Show Problem").enabled(ready).on_click(cx.msg_with(|_| Msg::Command("show-source")))));
        }
        let page = if self.tab == 0 { &self.source } else { &self.details };
        body = body.child(div().flex_1().min_h_0().child(page));
        let tabs = TabView::new("source-tabs", TABS.map(SharedString::from), self.tab).fit_names().on_select(cx.msg_with(|i: &usize| Msg::Tab(*i))).child(body);
        let status = match self.status.as_static().filter(|_| width < 520.) {
            Some("Choose Check to test this change.") => "Check first.".into(),
            Some("Installed source") => "Installed".into(),
            Some("Checks passed.") => "Passed".into(),
            Some("Review the results.") => "Results".into(),
            _ => self.status.clone(),
        };
        let mut footer = div().flex().flex_shrink_0().items_center().gap(px(m::TIGHT)).child(div().flex_1().min_w_0().child(StringView::new(status).cut(true)));
        if ready && self.manager.naming() {
            footer = footer.child(Button::new("Cancel").on_click(cx.msg_with(|_| Msg::Command("cancel-layer")))).child(Button::new("Review").on_click(cx.msg_with(|_| Msg::Command("review-name"))));
        } else if let Some(label) = self.layer_request_label() {
            footer = footer.child(Button::new(label).on_click(cx.msg_with(|_| Msg::Command("ask-layer"))));
        } else if ready {
            footer = footer.child(Button::new("Check").enabled(self.manager.can_check()).on_click(cx.msg_with(|_| Msg::Command("check"))));
            if width >= 445.0 {
                footer = footer.child(Button::new("Preview").enabled(!self.manager.pending() && (!self.dirty() || self.valid)).on_click(cx.msg_with(|_| Msg::Command("preview"))));
            }
            footer = footer.child(Button::new("Apply").enabled(self.valid).on_click(cx.msg_with(|_| Msg::Command("apply"))));
        } else {
            footer = footer.child(Button::new("Cancel").on_click(cx.msg_with(|_| Msg::Command("cancel"))));
        }
        div().size_full().flex().flex_col().child(bar).child(div().flex().flex_col().flex_1().min_h_0().gap(px(m::SPACING)).p(px(m::SPACING)).child(div().flex_1().min_h_0().child(tabs)).child(footer))
    }

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        if active {
            self.activated(cx);
        }
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.close_later(cx) {
            return false;
        }
        if self.request.is_some() {
            self.operation("cancel", cx);
        }
        if self.changes.active() {
            self.let_go(cx);
        } else if self.dirty() || self.work.question.is_some() {
            self.keep(cx);
        }
        true
    }

    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        if self.changes.active() || self.changes.open_after_load {
            let mut work = self.work.clone();
            work.in_editor = !self.changes.standalone;
            work.finished = self.changes.completed.clone();
            serde_json::to_string(&crate::drafts::Panel::Ask(work)).ok()
        } else {
            serde_json::to_string(&self.work).ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otalk_package::{Package, Proof, Registry};

    #[test]
    fn a_setting_draft_names_both_menu_choices() {
        let info = serde_json::json!({"settings":{"grouping":{"value":"Project","choices":["Day","Project"]}}});
        let draft = |choice: &str| setting_changes(&info, &[Edit::Setting { name: "grouping".into(), value: choice.into() }]);
        assert_eq!(draft("Day").trim(), "Draft setting  ·  grouping    Project → Day");
        assert!(draft("unknown").is_empty());
    }

    #[test]
    fn a_review_counts_matching_sprites_without_collapsing_other_labels() {
        use otalk_runtime::{Node, View};
        let item = |kind: &str| Node { kind: kind.into(), props: [("name".into(), Value::from("Ring"))].into(), ..Default::default() };
        let view = View { nodes: vec![item("Sprite"), item("Sprite"), item("Text"), item("Text"), item("Sprite")], revision: 1, ..Default::default() };
        assert_eq!(preview_controls(&view).count(), 5);
        let [before, after] = preview_lines(&serde_json::json!({"before":{"view":view}}));
        assert_eq!(before.unwrap().lines, ["Ring × 2", "Ring", "Ring", "Ring"]);
        assert!(after.is_none());
    }

    #[test]
    fn preview_distinguishes_a_missing_proposal_from_an_empty_screen() {
        let blank = serde_json::json!({"view":otalk_runtime::View::default()});
        assert!(!preview(&serde_json::json!({"before":blank,"after":null})).contains("Proposed view"));
        assert!(preview(&serde_json::json!({"before":blank,"after":blank})).contains("Proposed view"));
    }

    #[test]
    fn an_update_refreshes_the_open_layer_list_without_rebasing_an_edit() -> anyhow::Result<()> {
        use olo_kit::lint::{self, Lint};

        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        let mut package = Package::create("counter", "Counter", "local")?;
        let mut draft = registry.propose(package.clone())?;
        let guide = otalk_tools::guide("start");
        let layer = guide.split_once("```otalk\n").unwrap().1.split_once("```").unwrap().0.replace("$app", "counter");
        draft.put(otalk_package::Layer::parse(&layer)?)?;
        otalk_tools::activate(&registry, &draft, "install")?;
        let editor = open(root.path(), "counter", "Counter", "otalk-layers", None, None);
        let command = |key: &'static str| lint::drawn(&editor, move |cx| cx.update_main_view(|a: &mut Author, cx| a.command(key, cx)).unwrap());
        let wait = || lint::until_drawn(&editor, "the layer list", |a, _| a.request.is_none());
        wait();
        package.manifest.version = 2;
        let mut update = registry.propose(package)?;
        update.toggle("hint", false)?;
        let second = otalk_tools::activate(&registry, &update, "update")?;
        editor.messenger().send(Msg::Installed(second.revision.clone()));
        lint::until_drawn(&editor, "the disabled layer", |a, _| a.request.is_none() && a.disabled("hint"));
        assert!(command("toggle"));
        wait();
        assert!(!command("check") && !command("apply"));
        assert!(command("cancel-layer"));

        // The next installation arrives while a new layer is open.
        assert!(command("new-layer"));
        let original = lint::drawn(&editor, |cx| cx.update_main_view(|a: &mut Author, cx| a.source.read(cx).text().to_owned()).unwrap());
        let restored = otalk_tools::activate(&registry, &registry.rollback("counter")?, "restore")?;
        editor.messenger().send(Msg::Installed(restored.revision.clone()));
        lint::drawn(&editor, move |cx| {
            cx.update_main_view(|a: &mut Author, cx| {
                assert!(a.dirty());
                assert_eq!(a.source.read(cx).text(), original);
                assert_eq!(a.work.base.as_deref(), Some(second.revision.as_str()));
                assert!(!a.command("apply", cx));
            })
            .unwrap();
        });
        assert_eq!(registry.status("counter")?.revision, restored.revision);
        editor.close();
        Ok(())
    }

    #[test]
    fn a_personal_rule_opens_its_own_bullet_check_and_source() -> anyhow::Result<()> {
        use olo_kit::lint::{self, Lint};
        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        let mut draft = registry.propose(Package::create("counter", "Counter", "local")?)?;
        let guide = otalk_tools::guide("start");
        let layer = guide.split_once("```otalk\n").unwrap().1.split_once("```").unwrap().0.replace("$app", "counter");
        draft.put(otalk_package::Layer::parse(&layer)?)?;
        otalk_tools::activate(&registry, &draft, "install")?;
        let editor = open(root.path(), "counter", "Counter", "otalk-rules", None, None);
        let wait = || lint::until_drawn(&editor, "the rule location", |a, _| a.request.is_none());
        let command = |key: &'static str| lint::drawn(&editor, move |cx| cx.update_main_view(|a: &mut Author, cx| a.command(key, cx)).unwrap());
        wait();
        editor.messenger().send(Msg::Rule("countHint".into()));
        lint::until_drawn(&editor, "the hint", |a, _| a.tab == 1 && a.rules[a.choose[1]] == "countHint");
        for (key, expected) in [("show-spec", "Show a hint below the button."), ("show-check", "check countHint"), ("show-source", "countHint")] {
            assert!(command(key));
            wait();
            lint::drawn(&editor, move |cx| {
                cx.update_main_view(|a: &mut Author, cx| {
                    assert_eq!(a.work.path, "layers/hint.otalk");
                    let page = a.source.read(cx);
                    let selected = &page.text()[page.selection()];
                    assert!(selected.contains(expected), "{selected}");
                    assert_eq!(a.rule_at(page.selection().start), Some(a.choose[1]));
                })
                .unwrap()
            });
            assert!(command("show-rule"));
        }
        lint::drawn(&editor, |cx| {
            cx.update_main_view(|a: &mut Author, cx| {
                a.files.retain(|s| s != "layers/hint.otalk");
                for command in ["show-source", "show-check", "show-spec"] {
                    assert!(!a.operation(command, cx));
                    assert_eq!(a.tab, 1);
                    assert_eq!(a.work.path, "layers/hint.otalk");
                }
            })
            .unwrap()
        });
        editor.close();
        Ok(())
    }

    #[test]
    fn rules_show_the_verified_revision_separately_from_a_recovered_draft() -> anyhow::Result<()> {
        use olo_kit::lint::{self, Lint};

        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        let receipt = registry.activate(&registry.propose(Package::create("counter", "Counter", "local")?)?, "test", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
        let editor = open(root.path(), "counter", "Counter", "otalk-rules", None, None);
        let wait = || lint::until_drawn(&editor, "the revision of the last passing check", |a, _| a.request.is_none());
        wait();
        lint::drawn(&editor, |cx| {
            cx.update_main_view(|a: &mut Author, cx| {
                assert!(a.rule().contains("No passing check recorded."));
                a.message(Msg::Tab(2), cx);
                assert!(!a.layer().contains("--safe"));
                a.message(Msg::LayerDetails, cx);
                assert!(a.layer().contains("open 'counter' --safe"));
                assert!(a.operation("check", cx));
            })
            .unwrap()
        });
        wait();
        lint::drawn(&editor, move |cx| {
            cx.update_main_view(|a: &mut Author, _| {
                let base = a.work.base.replace("old draft".into());
                let text = a.rule();
                assert!(text.contains(&format!("Installed revision {}", &receipt.revision[..12])), "{text}");
                assert!(text.contains(&format!("Last verified at {}", &receipt.revision[..12])), "{text}");
                assert!(!text.contains("old draft"));
                a.info["reviews"]["replay"] = Value::Null;
                let text = a.rule();
                assert!(text.contains("current inputs") && text.contains("Last verified at") && !text.contains("unchecked"));
                a.work.base = base;
            })
            .unwrap()
        });
        editor.close();
        Ok(())
    }

    #[test]
    fn discarding_a_layer_comparison_retires_its_confirmation_and_keeps_the_installed_edit() -> anyhow::Result<()> {
        use olo_kit::{
            lint::{self, Lint},
            widgets::{Alert, alert::AlertMessage},
        };
        let _lint = Lint::new();
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        let mut draft = registry.propose(Package::create("counter", "Counter", "local")?)?;
        let guide = otalk_tools::guide("start");
        let layer = guide.split_once("```otalk\n").unwrap().1.split_once("```").unwrap().0.replace("$app", "counter");
        draft.put(otalk_package::Layer::parse(&layer)?)?;
        draft.toggle("hint", false)?;
        let installed = otalk_tools::activate(&registry, &draft, "install")?;
        let path = "layers/hint.otalk";
        let edited = layer.replace("Read the hint", "Find the hint");
        let work = Work { app: "counter".into(), base: Some(installed.revision), path: path.into(), files: [(path.into(), edited.clone())].into(), ..Default::default() };
        let editor = open(root.path(), "counter", "Counter", "otalk-source", Some(work), None);
        let wait = || lint::until_drawn(&editor, "the source revision", |a, _| a.request.is_none());
        let command = |key: &'static str| lint::drawn(&editor, move |cx| cx.update_main_view(|a: &mut Author, cx| a.command(key, cx)).unwrap());
        let report = || lint::drawn(&editor, |cx| cx.update_main_view(|a: &mut Author, cx| a.details.read(cx).text().to_owned()).unwrap());
        let confirm = || lint::drawn(&editor, |cx| cx.agent_nodes().iter().any(|n| n.role == "Button" && n.name.as_ref().is_some_and(|s| s.as_ref() == tr!("Confirm Expected Failures"))));
        wait();
        assert!(command("check"));
        wait();
        assert!(report().contains(path) && report().contains(tr!("OTalk skipped checks for disabled layers.")));
        assert!(command("apply"));
        wait();
        editor.messenger().send(Msg::Tab(2));
        lint::until_drawn(&editor, "the edited layer", |a, _| a.tab == 2);
        assert!(command("toggle"));
        wait();
        assert!(command("check"));
        wait();
        assert!(confirm() && report().contains("Find the hint"));
        assert!(command("discard"));
        let answered = olo_kit::ask_windows(lint::HANG_GUARD, |cx| {
            if cx.window_title().as_ref() != tr!("Discard Draft") {
                return None;
            }
            cx.update_main_view(|a: &mut Alert, cx| a.message(AlertMessage::Choose(1), cx))
        });
        assert_eq!(answered.len(), 1);
        lint::until_drawn(&editor, "the installed source", |a, _| !a.dirty() && a.request.is_none());
        editor.messenger().send(Msg::Tab(3));
        lint::until_drawn(&editor, "results after discard", |a, _| a.tab == 3);
        assert!(!confirm() && !report().contains("Find the hint"));
        assert!(!command("confirm-failures"));
        let saved = registry.edit("counter")?;
        assert!(saved.disabled.contains("hint"));
        assert_eq!(saved.layers[0].source(), edited);
        editor.close();
        Ok(())
    }

    #[test]
    fn show_problem_selects_the_original_character_in_the_edited_layer() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = Registry::new(root.path());
        let receipt = registry.activate(&registry.propose(Package::create("counter", "Counter", "workshop")?)?, "test", |effective| Ok(Proof::new(&effective.compile(&[])?)))?;
        let source = r#"// @layer {"app":"counter","id":"extra","origin":"local","version":1,"host":[1,1],"base":[1,3],"name":"A new rule"}
// Thursday, 木曜日
// @add extra
fn extra() -> Int {"#;
        let path = "layers/extra.otalk";
        let client = Client::new(root.path());
        let response = client.request(Request {
            version: VERSION,
            id: "show-problem".into(),
            app: "counter".into(),
            window: None,
            base: Some(receipt.revision),
            operation: Operation::Batch { edits: vec![Edit::Write { path: path.into(), text: source.into() }], expect: vec![] },
        });
        assert!(response.error.is_none(), "{:?}", response.error);
        let diagnostic = &response.result["diagnostics"][0];
        let (file, start, end) = location(diagnostic).unwrap_or_else(|| panic!("Expected a diagnostic location in {diagnostic}"));
        assert_eq!(file, path);
        assert_eq!(&source[start..end], "{");
        assert_eq!(diagnostic["at"]["start"]["line"], 4);
        Ok(())
    }
}
