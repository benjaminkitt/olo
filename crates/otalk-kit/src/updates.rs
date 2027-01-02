//! Review an app bundled with a newer Olo. The user can keep the
//! running revision, try individual layers and undo an accepted update.

mod assistance;
mod comparison;
mod plan;
#[cfg(test)]
mod tests;
use crate::{
    Desktop, HubEvent, TrustedHost,
    agent::{Job, Pressed, pressed},
};
pub(crate) use assistance::saved_request;
use olo_kit::{
    Child, Cx, Element, ParentElement as _, SharedString, Styled as _, View, WindowHandle, WindowOptions, agent, div, en, metrics as m, px, tr,
    widgets::{Alert, Button, MenuField, ScrollView, Segment, SegmentedControl, StringView, TextField, TextFieldEvent, TextView, alert::open_protected_alert_over, text_field, text_view},
};
use otalk_package::{Choice, Package, Registry};
pub(crate) use plan::Releases;
use plan::{Choices, Review};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

impl Desktop {
    /// The launcher supplies a package from its own release and a
    /// verifier for earlier versions. A matching app ID alone is
    /// insufficient to offer an update.
    pub fn bundled(
        mut self,
        registry: &Registry,
        package: Package,
        known: fn(&str, &Package) -> anyhow::Result<bool>,
        layers: impl IntoIterator<Item = (&'static str, &'static str)>,
    ) -> anyhow::Result<Self> {
        let releases = Releases::for_app(registry, package, known, layers.into_iter().collect())?;
        if self.options.native_base.is_some() && releases.as_ref().is_some_and(|r| r.available()) {
            self.options.document_models = true;
        }
        self.options.releases = releases;
        Ok(self)
    }
}

#[derive(Clone, Copy)]
enum Page {
    Summary,
    File(usize),
    Conflict(usize),
    Layer(usize),
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Resume {
    pub app: String,
    revision: Option<String>,
    target: u32,
    choices: Choices,
    editing: Option<(String, String)>,
    directions: Option<(String, String)>,
    unsent: Option<(String, String)>,
}

pub(crate) struct Updater {
    app_title: String,
    owner: crate::drafts::Owner,
    resume: Option<Resume>,
    hub: olo_kit::Proxy,
    completed: bool,
    releases: Arc<Releases>,
    host: Arc<dyn TrustedHost>,
    review: Option<Review>,
    choices: Choices,
    pages: Vec<(Page, SharedString)>,
    selected: usize,
    left: Child<TextView>,
    right: Child<TextView>,
    merged: Child<TextField>,
    instructions: Child<TextField>,
    instructions_scroll: olo_kit::ScrollHandle,
    code: bool,
    help: assistance::Conversation,
    scroll: olo_kit::ScrollHandle,
    editing: bool,
    show_all: bool,
    source_side: usize,
    status: String,
    error: bool,
    working: bool,
    publishing: bool,
    epoch: u64,
    cancel: Arc<AtomicBool>,
    confirmation: Option<WindowHandle<Alert>>,
    /// The press on Update, which also closes Claude Code's tab.
    accepting: Option<Pressed>,
    comparison: Option<comparison::Pair>,
}

pub(crate) enum Msg {
    Help(assistance::Action),
    Reviewed(u64, Result<Box<Review>, String>),
    Select(usize),
    ShowAll,
    SourceSide(usize),
    Decide(Choice),
    Edit,
    SaveMerge,
    Reset,
    Check,
    Defer,
    Confirm,
    Answer(u64, bool),
    Published(Result<u32, String>),
    Compare,
    Compared(Result<Box<[Desktop; 2]>, String>),
    ShowPreview(u64, usize),
    ShowSide(usize),
    Later(Result<(), String>),
    Discard(bool),
}

pub(crate) fn open(
    title: &str,
    releases: Arc<Releases>,
    host: Arc<dyn TrustedHost>,
    hub: olo_kit::Proxy,
    resume: Option<Resume>,
    owner: crate::drafts::Owner,
    parent: Option<olo_kit::WindowId>,
) -> WindowHandle<Updater> {
    let app_title = title.to_owned();
    let spec = WindowOptions::new(format!("{app_title} · {}", tr!("App Update")), 784., 500.).dialog().min_size(420., 420.).restore_key("otalk-update");
    let build = move |cx: &mut Cx<Updater>| {
        let scroll = olo_kit::ScrollHandle::new();
        let instructions_scroll = olo_kit::ScrollHandle::new();
        let well = |cx: &mut Cx<Updater>| text_view(cx, |v| v.wrap(true).clear_top(true).clear_foot(true).panel_well(true).auto_hide(true).links(false));
        let mut resume = resume.filter(|r| r.target == releases.newest.manifest.version && r.app == releases.newest.manifest.id);
        let choices = resume.as_mut().map(|r| std::mem::take(&mut r.choices)).unwrap_or_default();
        let mut view = Updater {
            app_title,
            owner,
            hub,
            resume,
            completed: false,
            releases,
            host,
            review: None,
            choices,
            pages: Vec::new(),
            selected: 0,
            left: well(cx),
            right: well(cx),
            merged: text_field(cx, |f| f.name("Combined source").max_len(otalk_package::MAX_FILE as usize).multiline(false).scrolled_by(&scroll)),
            scroll,
            editing: false,
            instructions: text_field(cx, |f| f.name("Your instructions").multiline(false).max_len(2048).scrolled_by(&instructions_scroll)),
            instructions_scroll,
            code: false,
            help: Default::default(),
            show_all: false,
            source_side: 0,
            status: String::new(),
            error: false,
            working: false,
            publishing: false,
            epoch: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            confirmation: None,
            accepting: None,
            comparison: None,
        };
        // “Ask Claude Code” is ready once the field has words.
        cx.subscribe(&view.instructions, |_: &mut Updater, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Changed) {
                cx.invalidate();
            }
        });
        view.check(false, cx);
        view
    };
    match parent {
        Some(id) => olo_kit::open_window_over(id, spec, build),
        None => olo_kit::open_window(spec, build),
    }
}

impl Updater {
    fn check(&mut self, retain: bool, cx: &mut Cx<Self>) {
        self.completed = false;
        self.epoch += 1;
        let epoch = self.epoch;
        self.cancel.store(true, Ordering::Release);
        self.cancel = Arc::new(AtomicBool::new(false));
        let stop = self.cancel.clone();
        let source = self.releases.clone();
        let choices = self.choices.clone();
        let expected = self.review.as_ref().filter(|_| retain).map(|r| r.revision.clone()).or_else(|| self.resume.as_ref()?.revision.clone());
        self.working = true;
        self.editing = false;
        self.error = false;
        self.status = tr!("Checking the app and your layers…").to_owned();
        cx.work(move || source.review(&choices, expected.as_deref(), &stop).map(Box::new).map_err(|e| e.to_string()), move |r| Msg::Reviewed(epoch, r));
        cx.invalidate();
    }

    fn page(&self) -> Page {
        self.pages.get(self.selected).map_or(Page::Summary, |(p, _)| *p)
    }

    fn load(&mut self, review: Review, cx: &mut Cx<Self>) {
        let selected = self.pages.get(self.selected).map(|(_, s)| s.clone());
        self.pages = vec![(Page::Summary, olo_kit::words::of("Overview"))];
        for (index, conflict) in review.conflicts.iter().enumerate() {
            let title = if review.question.is_some() { format!("{} · {}", tr!("Conflict"), conflict.key) } else { tr!("Choose a version of {}", conflict.key) };
            self.pages.push((Page::Conflict(index), title.into()));
        }
        for (index, layer) in review.layers.iter().enumerate() {
            self.pages.push((Page::Layer(index), tr!("Layer · {}", layer.name).into()));
        }
        for (index, item) in review.changes.iter().enumerate() {
            self.pages.push((Page::File(index), item.title.clone().into()));
        }
        let unresolved = review.layers.iter().position(|l| l.needs_check);
        self.selected = if review.problem.is_some() {
            0
        } else if !review.conflicts.is_empty() {
            1
        } else if let Some(index) = unresolved {
            index + 1
        } else {
            selected.and_then(|name| self.pages.iter().position(|(_, s)| s == &name)).unwrap_or(0)
        };
        self.show_all = false;
        self.source_side = 0;
        self.error = review.problem.is_some();
        self.status = if self.error {
            tr!("The app stayed on its current version. Check the details in Overview.").to_owned()
        } else if review.waits() {
            // The page says how the request stands, once that is known.
            std::mem::take(&mut self.status)
        } else if !review.conflicts.is_empty() {
            tr!("Both you and Olo changed this item. Choose which version to keep.").to_owned()
        } else if unresolved.is_some() {
            tr!("Choose how to handle the older layer.").to_owned()
        } else if review.draft.is_some() && !review.access.is_empty() {
            tr!("Checks passed.").to_owned()
        } else if review.draft.is_some() {
            tr!("{} checks passed. No permissions changed.", review.checks)
        } else {
            tr!("No update is available.").to_owned()
        };
        if !self.code || review.question.is_some() {
            self.code = false;
            self.selected = 0;
        }
        let resume = self.resume.take().filter(|r| r.revision.as_ref() == Some(&review.revision));
        self.review = Some(review);
        self.follow_request(cx);
        if let Some(resume) = resume
            && let Some(r) = &self.review
        {
            self.help.unsent = resume.unsent;
            if let Some((key, text)) = resume.editing
                && r.question.is_none()
                && let Some(i) = r.conflicts.iter().position(|c| c.key == key)
            {
                self.code = true;
                self.selected = i + 1;
                self.merged.update(cx, |f, cx| f.set_text(text, cx));
                self.editing = true;
            } else if let Some((id, text)) = resume.directions
                && r.proposal.is_some()
                && r.question.as_ref().is_some_and(|q| q.id == id)
            {
                self.revise(&text, cx);
            }
        }
        self.present(cx);
    }

    fn differences(&self) -> Option<&[String; 2]> {
        let review = self.review.as_ref()?;
        let item = match self.page() {
            Page::File(i) => &review.changes[i],
            Page::Conflict(i) => {
                let conflict = &review.conflicts[i];
                let item = review.changes.iter().find(|c| c.title == conflict.key)?;
                // A rejected manual merge may leave the proposal different
                // from the original choices. Never show it as the release.
                if Some(&item.before) != conflict.local.as_ref() || Some(&item.after) != conflict.incoming.as_ref() {
                    return None;
                }
                item
            }
            _ => return None,
        };
        item.differences.as_ref()
    }

    fn present(&mut self, cx: &mut Cx<Self>) {
        let Some(review) = self.review.as_ref() else { return };
        if !self.code {
            let text = review.overview();
            self.left.update(cx, |view, cx| view.set_text(text, None, cx));
            self.right.update(cx, |view, cx| view.set_text("", None, cx));
            return;
        }
        let differences = self.differences().filter(|_| !self.show_all);
        let (mut left, right) = if let Some([left, right]) = differences {
            (left.clone(), right.clone())
        } else {
            match self.page() {
                Page::Summary => {
                    let mut text = review.description.clone();
                    if let Some(problem) = &review.problem {
                        text = format!("{problem}\n\n{text}")
                    }
                    let mut next = String::new();
                    if let Some(item) = review.changes.iter().find(|c| c.title == "spec.md") {
                        let current: std::collections::HashSet<_> = item.before.lines().collect();
                        for line in item.after.lines().filter(|l| l.starts_with("- ") && !current.contains(l)) {
                            let line = line.rsplit_once(" {").map_or(line, |(s, _)| s);
                            next.push_str(line);
                            next.push_str("\n\n");
                        }
                    }
                    if next.is_empty() {
                        next = review.changes.iter().map(|i| i.title.as_str()).collect::<Vec<_>>().join("\n")
                    }
                    (text, next)
                }
                Page::File(i) => {
                    let item = &review.changes[i];
                    (item.before.clone(), item.after.clone())
                }
                Page::Conflict(i) => {
                    let c = &review.conflicts[i];
                    let absent = || tr!("Removed in this version.").to_owned();
                    (c.local.clone().unwrap_or_else(absent), c.incoming.clone().unwrap_or_else(absent))
                }
                Page::Layer(i) => {
                    let layer = &review.layers[i];
                    let text = if layer.disabled {
                        tr!("You already turned this layer off. It will stay off.").to_owned()
                    } else if review.proposal.is_some() {
                        let state = if layer.paused { tr!("Off") } else { tr!("On") };
                        let change = tr!("To request a change to this layer, choose “{}”, then “{}”.", tr!("Hide Code"), tr!("Ask for Changes…"));
                        format!("{} · {state}\n{change}", tr!("Claude Code’s draft"))
                    } else if layer.paused {
                        tr!("This layer will be off. Its source and settings stay in your profile.").to_owned()
                    } else if layer.range[1] < review.to && !self.choices.contains_key(&format!("test/{}", layer.id)) {
                        tr!("The layer’s author has not marked it as compatible with this version. Try it with the new app or turn it off.").to_owned()
                    } else {
                        tr!("The update includes this layer. You can turn it off and check the update again.").to_owned()
                    };
                    let range = if layer.range[0] == layer.range[1] {
                        tr!("This layer was written for version {}.", layer.range[0])
                    } else {
                        tr!("This layer was written for versions {} through {}.", layer.range[0], layer.range[1])
                    };
                    (format!("{}\n\n{range}\n\n{text}\n\n{}", layer.name, layer.source), String::new())
                }
            }
        };
        if left.len() > 128 * 1024 {
            left.truncate(left.floor_char_boundary(128 * 1024));
            left.push_str("\n…")
        }
        self.left.update(cx, |view, cx| view.set_text(left, None, cx));
        self.right.update(cx, |view, cx| view.set_text(right, None, cx));
    }

    fn decide(&mut self, choice: Choice, cx: &mut Cx<Self>) {
        let Some(review) = &self.review else { return };
        match self.page() {
            Page::Conflict(i) => {
                self.choices.insert(review.conflicts[i].key.clone(), choice);
            }
            Page::Layer(i) => {
                let layer = &review.layers[i];
                if layer.disabled {
                    return;
                }
                let test = format!("test/{}", layer.id);
                let hide = format!("disable/{}", layer.id);
                self.choices.remove(&hide);
                self.choices.remove(&test);
                match choice {
                    Choice::Take => {
                        self.choices.insert(test, Choice::Take);
                    }
                    Choice::Skip => {
                        self.choices.insert(hide, Choice::Take);
                    }
                    _ => return,
                }
            }
            _ => return,
        }
        self.check(true, cx)
    }

    fn confirm(&mut self, cx: &mut Cx<Self>) {
        let Some(review) = self.review.as_ref().filter(|r| r.draft.is_some()) else { return };
        if self.comparison.is_some() {
            return;
        }
        let Some(press) = pressed(cx) else { return };
        self.accepting = Some(press);
        let epoch = self.epoch;
        let sender = cx.messenger();
        let (title, button) = if review.undo { ("Restore Previous Version?", "Restore") } else { ("Update App?", "Update") };
        let detail = if review.undo {
            tr!("Restore version {} and its layers in every window? Your documents stay in place.", review.to)
        } else {
            tr!("Update all open windows from version {} to {}? To go back later, right-click the app’s title tab and choose “{}”.", review.from, review.to, tr!("App Versions…"))
        };
        self.confirmation = Some(open_protected_alert_over(cx.window_id(), olo_kit::words::tr(title), "warning", &detail, &[button, "Cancel"], move |answer| {
            sender.send(Msg::Answer(epoch, answer == Some(0)));
        }));
    }

    fn compare(&mut self, cx: &mut Cx<Self>) {
        if self.comparison.take().is_some() {
            self.epoch += 1;
            if !self.error {
                self.status = tr!("Comparison closed.").to_owned();
            }
            return;
        }
        let Some(draft) = self.review.as_ref().and_then(|r| r.draft.clone()) else { return };
        self.epoch += 1;
        let release = self.releases.clone();
        let host = self.host.clone();
        self.status = tr!("Preparing both versions…").to_owned();
        self.working = true;
        let cancel = self.cancel.clone();
        let answer = self.review.as_ref().and_then(Review::answer);
        cx.work(move || release.compare(|| host.review_example(), &draft, answer, &cancel).map_err(|e| e.to_string()), Msg::Compared);
    }
}

impl View for Updater {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Help(action) => {
                self.help_action(action, cx);
                return;
            }
            Msg::Reviewed(epoch, result) if epoch == self.epoch => {
                self.working = false;
                match result {
                    Ok(review) => self.load(*review, cx),
                    Err(error) => {
                        self.status = error;
                        self.error = true;
                        self.review = None;
                        self.pages.clear();
                        self.selected = 0;
                    }
                }
            }
            Msg::Published(result) => {
                self.publishing = false;
                self.working = false;
                let press = self.accepting.take();
                match result {
                    Ok(version) => {
                        self.choices.clear();
                        self.completed = true;
                        self.code = false;
                        if let Some(press) = press {
                            self.help.work.stop(press, cx);
                        }
                        self.help = Default::default();
                        self.source_side = 0;
                        self.selected = 0;
                        self.error = false;
                        if let Some(review) = self.review.as_mut() {
                            review.description = if review.undo {
                                tr!("Olo restored version {} and its layers. To update again, right-click the app’s title tab and choose “{}”.", version, tr!("Review Update…"))
                            } else {
                                tr!("All windows now use version {}. To restore version {}, right-click the app’s title tab and choose “{}”.", version, review.from, tr!("App Versions…"))
                            };
                        }
                        self.status = tr!("Your documents stayed open.").to_owned();
                        self.hub.send(HubEvent::UpdateNotice);
                    }
                    Err(error) => {
                        self.status = error;
                        self.error = true;
                        self.review = None;
                        self.pages.clear();
                        self.selected = 0;
                    }
                }
            }
            Msg::Later(result) => {
                self.working = false;
                if let Err(e) = result {
                    self.status = e;
                    self.error = true;
                } else {
                    self.hub.send(HubEvent::UpdateNotice);
                    cx.request_close();
                }
            }
            Msg::Discard(yes) => {
                self.confirmation = None;
                if yes {
                    self.editing = false;
                    cx.request_close();
                }
            }
            Msg::Compared(result) => {
                self.working = false;
                match result {
                    Ok(desktops) => {
                        self.comparison = Some(comparison::Pair::new(*desktops, self.epoch, cx));
                        self.status.clear();
                        self.error = false;
                    }
                    Err(error) => {
                        self.status = error;
                        self.error = true;
                    }
                }
            }
            Msg::ShowPreview(epoch, index) if epoch == self.epoch => {
                if let Some(pair) = self.comparison.as_mut()
                    && let Err(error) = pair.present(index, cx)
                {
                    self.error = true;
                    self.status = error;
                    self.comparison = None;
                }
            }
            Msg::ShowSide(index) => {
                if let Some(pair) = self.comparison.as_mut() {
                    pair.select(index)
                }
            }
            Msg::Answer(epoch, yes) if epoch == self.epoch && self.confirmation.is_some() => {
                self.confirmation = None;
                if !yes {
                    self.accepting = None;
                }
                if yes
                    && let Some(r) = self.review.as_mut()
                    && let Some(draft) = r.draft.take()
                {
                    self.working = true;
                    self.publishing = true;
                    self.status = if r.undo { tr!("Restoring the previous version…").to_owned() } else { tr!("Updating the open windows…").to_owned() };
                    let release = self.releases.clone();
                    let undo = r.undo;
                    let answer = r.answer();
                    cx.work(move || release.apply_reviewed(&draft, undo, answer).map_err(|e| e.to_string()), Msg::Published);
                }
            }
            _ if self.working || self.confirmation.is_some() => return,
            Msg::Compare => self.compare(cx),
            _ if self.comparison.is_some() => return,
            Msg::Select(index) if index < self.pages.len() && !self.editing => {
                self.selected = index;
                self.show_all = false;
                self.source_side = 0;
                self.present(cx);
            }
            Msg::SourceSide(side) if side < 2 => {
                self.source_side = side;
                if self.editing && side == 0 {
                    self.merged.focus(cx);
                }
            }
            Msg::ShowAll if self.differences().is_some() => {
                self.show_all = !self.show_all;
                self.present(cx);
            }
            Msg::Decide(choice) if !self.completed => self.decide(choice, cx),
            Msg::Edit => {
                if !self.editing {
                    if let Page::Conflict(i) = self.page()
                        && let Some(c) = self.review.as_ref().and_then(|r| r.conflicts.get(i))
                    {
                        let text = match self.choices.get(&c.key) {
                            Some(Choice::Merge(previous)) => previous.as_str(),
                            _ => c.local.as_deref().unwrap_or_default(),
                        };
                        let start = text.split_inclusive('\n').zip(c.incoming.as_deref().unwrap_or_default().split_inclusive('\n')).take_while(|(a, b)| a == b).map(|(a, _)| a.len()).sum();
                        self.merged.update(cx, |f, cx| {
                            f.set_text(text, cx);
                            f.set_selection(start..start, cx);
                        });
                        self.merged.focus(cx);
                    } else {
                        return;
                    }
                }
                self.source_side = 0;
                self.editing = !self.editing;
            }
            Msg::SaveMerge if self.editing => self.decide(Choice::Merge(self.merged.read(cx).text().to_string()), cx),
            Msg::Reset | Msg::Check => {
                self.resume = None;
                self.choices.clear();
                self.pages.clear();
                self.selected = 0;
                self.check(false, cx);
            }
            Msg::Defer if !agent::invoking() => {
                if !self.completed && self.releases.available() {
                    self.working = true;
                    let source = self.releases.clone();
                    cx.work(move || source.later().map_err(|e| e.to_string()), Msg::Later);
                } else {
                    cx.request_close();
                }
            }
            Msg::Confirm if !self.editing => self.confirm(cx),
            _ => return,
        }
        cx.invalidate();
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.publishing || self.confirmation.is_some() {
            return false;
        }
        if self.editing {
            let sender = cx.messenger();
            self.confirmation = Some(open_protected_alert_over(
                cx.window_id(),
                olo_kit::words::tr("Discard Combined Source?"),
                "warning",
                tr!("Closing the review discards your combined text. Your running app stays unchanged."),
                &["Discard", "Keep Editing"],
                move |answer| {
                    sender.send(Msg::Discard(answer == Some(0)));
                },
            ));
            return false;
        }
        !self.close_later(cx)
    }

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        if active {
            self.help_activated(cx);
        }
    }

    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        let review = self.review.as_ref();
        let editing = match self.page() {
            Page::Conflict(i) if self.editing => Some((review?.conflicts[i].key.clone(), self.merged.read(cx).text().to_owned())),
            _ => None,
        };
        let directions = self.directions(cx);
        let saved = Resume {
            app: self.releases.newest.manifest.id.clone(),
            target: self.releases.newest.manifest.version,
            revision: review.filter(|_| !self.completed && !self.publishing).map(|r| r.revision.clone()),
            choices: if self.completed || self.publishing { Choices::new() } else { self.choices.clone() },
            editing,
            directions,
            unsent: self.help.unsent.clone(),
        };
        serde_json::to_string(&crate::drafts::Panel::Update(self.owner, saved)).ok()
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.cancel.store(true, Ordering::Release);
        if let Some(alert) = self.confirmation.take() {
            alert.close();
        }
        self.comparison = None;
        // The app follows the request now.
        self.hub.send(HubEvent::RequestShown(Job::Update, false));
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(format!("{} · {}", self.app_title, tr!("App Update")));
        if let Some(pair) = &self.comparison {
            let example = self.review.as_ref().and_then(|r| r.proposal.as_ref()?.example.as_ref());
            return pair.body(example, cx);
        }
        let ready = !self.working && self.confirmation.is_none();
        let can_edit = ready;
        let width = f32::from(cx.viewport_size().width);
        let narrow = width < 580.;
        let room = width - 2. * m::WINDOW_INSET;
        let gap = if narrow { m::TIGHT } else { m::SPACING };
        let mut root = div().size_full().flex().flex_col().gap(px(gap)).p(px(m::WINDOW_INSET));
        let row = || div().flex().flex_row().flex_shrink_0().items_center().gap(px(gap));
        let bar = || row().justify_end();
        let check = Button::new("Refresh").enabled(can_edit && !self.editing).on_click(cx.msg_with(|_| Msg::Check));
        let close = Button::new(if !self.completed && self.releases.available() { "Later" } else { "Done" }).enabled(can_edit && !self.editing).on_click(cx.msg_with(|_| Msg::Defer));
        // It takes a moment to find out how a request stands.
        let Some(review) = self.review.as_ref().filter(|review| !review.waits() || self.help.work.ready(cx)) else {
            root = root.child(StringView::new("App Update").bold(true)).child(StringView::new(self.status.clone()).wrap(true));
            return root.child(div().flex_1()).child(row().child(check).child(div().flex_1()).child(close));
        };
        let heading = if self.completed {
            tr!("Version {} is active.", review.to)
        } else if review.from == review.to {
            tr!("Version {}", review.from)
        } else if review.undo {
            tr!("Restore version {}", review.to)
        } else {
            tr!("Update to version {}", review.to)
        };
        if self.completed || review.undo && review.from == review.to && !self.error && !self.working {
            let result = olo_kit::widgets::EmptyState::new(heading).icon("software-update").detail(review.description.clone());
            let status = div().flex_1().min_w_0().child(StringView::new(self.status.clone()).dim(true).wrap(true));
            return root.child(div().flex_1().min_h_0().child(result)).child(row().child(status).child(close.default(true)));
        }
        if !self.code {
            return self.overview_body(review, heading, cx);
        }
        let can_edit = can_edit && review.question.is_none();
        let check = Button::new("Hide Code").enabled(ready && !self.editing).on_click(cx.msg_with(|_| Msg::Help(assistance::Action::Details)));
        let field = MenuField::new("update-list", self.pages.iter().map(|(_, label)| label.clone()).collect::<Vec<_>>(), self.selected)
            .name("Changes")
            .enabled(ready && !self.editing)
            .on_change(cx.msg_with(|i: &usize| Msg::Select(*i)));
        let title = StringView::new(heading).bold(true).wrap(narrow);
        let mut actions = row();
        if self.differences().is_some() {
            actions = actions.child(Button::new(if self.show_all { "Changes" } else { "Show All" }).enabled(ready).on_click(cx.msg_with(|_| Msg::ShowAll)));
        }
        actions = actions.child(check);
        if narrow {
            root = root.child(row().child(div().flex_1().min_w_0().child(title)).child(actions)).child(field);
        } else {
            root = root.child(row().child(title).child(div().flex_1().min_w_0().child(field)).child(actions));
        }
        let summary = matches!(self.page(), Page::Summary);
        let conflict = matches!(self.page(), Page::Conflict(_));
        let left = if self.editing {
            "Combined source"
        } else if summary {
            "Your app"
        } else if matches!(self.page(), Page::Layer(_)) {
            "Personal layer"
        } else {
            en!("Now")
        };
        let right = if summary {
            "What changed"
        } else if conflict {
            "Included with Olo"
        } else {
            en!("With the Update")
        };
        let both = !self.right.read(cx).text().is_empty();
        let switch = narrow && both;
        if switch {
            let segments = [Segment::new(left), Segment::new(right)];
            let side = cx.msg_with(|i: &usize| Msg::SourceSide(*i));
            if olo_kit::widgets::segmented_width(&segments) <= f32::from(cx.viewport_size().width) - 2. * m::WINDOW_INSET {
                root = root.child(SegmentedControl::new("review-side", segments, self.source_side).on_choose(side));
            } else {
                root = root.child(MenuField::new("review-side", [left, right].into_iter().map(olo_kit::words::of).collect(), self.source_side).name("Version").on_change(side));
            }
        }
        let mut area = div().flex_1().min_h_0().min_w_0().flex().gap(px(m::WINDOW_INSET));
        let column = |label: &'static str| {
            let slot = div().flex_1().min_h_0().min_w_0().flex().flex_col().gap(px(m::TIGHT));
            if switch { slot } else { slot.child(StringView::new(label).bold(true).height(m::LABEL_ROW)) }
        };
        if !switch || self.source_side == 0 {
            if self.editing {
                area = area.child(column(left).child(ScrollView::new(&self.scroll).focused(self.merged.is_focused(cx)).child(div().flex_1().p(px(m::TEXT_INSET)).child(&self.merged))));
            } else {
                area = area.child(column(left).child(&self.left));
            }
        }
        if both && (!switch || self.source_side == 1) {
            area = area.child(column(right).child(&self.right));
        }
        root = root.child(area);
        if let Page::Layer(i) = self.page() {
            let l = &review.layers[i];
            if !l.disabled && !review.undo {
                root = root.child(
                    bar()
                        .child(Button::new("Turn Off").enabled(can_edit && !l.paused).on_click(cx.msg_with(|_| Msg::Decide(Choice::Skip))))
                        .child(Button::new("Try Layer").enabled(can_edit).on_click(cx.msg_with(|_| Msg::Decide(Choice::Take)))),
                );
            }
        } else if conflict && review.question.is_none() {
            let buttons = if self.editing {
                bar().child(Button::new("Cancel Edit").on_click(cx.msg_with(|_| Msg::Edit))).child(Button::new("Use Combined").on_click(cx.msg_with(|_| Msg::SaveMerge)))
            } else {
                bar()
                    .child(Button::new("Edit…").enabled(can_edit).on_click(cx.msg_with(|_| Msg::Edit)))
                    .child(Button::new("Keep Mine").enabled(can_edit).on_click(cx.msg_with(|_| Msg::Decide(Choice::Skip))))
                    .child(Button::new("Use Update").enabled(can_edit).on_click(cx.msg_with(|_| Msg::Decide(Choice::Take))))
            };
            root = root.child(buttons);
        }
        let mut message = StringView::new(self.status.clone()).wrap(true).lines(if narrow { 2 } else { 3 });
        if self.error {
            message = message.color(olo_kit::style::c(olo_kit::theme::palette().failure))
        }
        root = root.child(message);
        let mut footer = row();
        let label = if review.undo { "Restore…" } else { "Update…" };
        let can_apply = review.draft.is_some() && ready && !self.editing;
        let mut close = close;
        let mut apply = Button::new(label).enabled(can_apply).on_click(cx.msg_with(|_| Msg::Confirm));
        if conflict && !self.editing && review.question.is_none() {
            // Align the two choices with the actions below them.
            close = close.min_width(Button::new("Keep Mine").natural_width());
            apply = apply.min_width(Button::new("Use Update").natural_width());
        }
        let offer = review.from != review.to;
        let mut used = close.natural_width() + if offer { apply.natural_width() + gap } else { 0. };
        if !self.choices.is_empty() {
            let reset = Button::new("Start Over").enabled(can_edit && !self.editing).on_click(cx.msg_with(|_| Msg::Reset));
            used += reset.natural_width() + gap;
            footer = footer.child(reset);
        }
        if review.draft.is_some() {
            let compare = Button::new("Compare").enabled(ready && !self.editing).on_click(cx.msg_with(|_| Msg::Compare));
            used += compare.natural_width() + gap;
            footer = footer.child(compare);
        }
        if used + gap > room {
            root = root.child(footer);
            footer = row();
        }
        footer = footer.child(div().flex_1()).child(close);
        if offer {
            footer = footer.child(apply);
        }
        root.child(footer)
    }
}
