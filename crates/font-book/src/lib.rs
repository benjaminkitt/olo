//! A font model shared by the controls in an OTalk view. Search and
//! specimen text stay in native fields. Layers never receive a font path.

mod collections;
mod composition;
mod controls;
mod inspector;
mod library;
mod manage;
mod preview;
mod proof;
mod samples;
mod studio;
#[cfg(test)]
mod tests;
pub mod text;

use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    Bounds, Child, Cx, Element, InteractiveElement as _, KeyDownEvent, Menu, ParentElement as _, Pixels, ScrollHandle, Size, Styled as _, View, WindowCx, div,
    file_panel::{self, FilePanel, PanelResult},
    search::{SearchEvent, SearchField, search_field},
    theme, tr, undo, watch,
    widgets::{ListModel, TextField, TextFieldEvent, open_alert},
    words,
};
use serde_json::{Value, json};

use library::{Batch, Family, Font, Source};
use manage::Change;
use preview::{Mode, Request, Sheet};

type Stop = Arc<AtomicBool>;

fn cancel(job: &mut Option<Stop>) {
    if let Some(stop) = job.take() {
        stop.store(true, Ordering::Relaxed);
    }
}

fn begin(job: &mut Option<Stop>) -> Stop {
    cancel(job);
    job.insert(Arc::new(AtomicBool::new(false))).clone()
}

pub struct Message(Event);

enum Event {
    Idle,
    Proof(Box<proof::Output>),
    NeedSamples,
    Samples(Vec<(samples::Key, Option<samples::Art>)>),
    Fonts(Stop, Batch),
    Filtered(Stop, Vec<Family>),
    Found(Stop, Option<(char, usize)>),
    Preview(Stop, io::Result<Sheet>),
    Panel(Box<FilePanel>, bool),
    Opened(Stop, io::Result<Vec<Font>>, bool),
    CheckOpened,
    CheckedOpened(Font, Option<watch::Watch>, bool),
    Picked(PanelResult, bool),
    Inspected(Stop, io::Result<Vec<Change>>),
    Approved(bool),
    Progress(Stop, usize, usize),
    Changed(io::Result<PathBuf>, Option<Font>),
    Refresh,
    ReloadGroups,
    Groups(io::Result<Arc<collections::Groups>>),
}

struct FaceState {
    face: String,
    location: Option<blake3::Hash>,
    query: String,
    marked: Option<char>,
}

// The content ID includes the index in a collection, but two copies can
// share it. Use the location only to choose among catalog entries. The
// read-only preview has its own checked path and stamp.
fn location(font: &Font) -> blake3::Hash {
    blake3::hash(font.path.as_os_str().as_encoded_bytes())
}

enum Wanted {
    Saved { family: String, style: String, weight: u16, page: usize, opened: Option<library::Opened>, position: Option<Box<FaceState>> },
    File(PathBuf),
    Identity(String, u16),
}

pub struct Workspace {
    composition: Option<Arc<olo_kit::parts::Part>>,
    room: Size<Pixels>,
    mode: Mode,
    filter: usize,
    query: collections::Query,
    groups: Arc<collections::Groups>,
    groups_watch: Option<watch::Watch>,
    groups_busy: bool,
    reload_groups: bool,
    group_name: Child<TextField>,
    search: Child<SearchField>,
    sample: Child<TextField>,
    jump: Child<TextField>,
    list: ListModel,
    samples: samples::Samples,
    scroll: ScrollHandle,
    fonts: Vec<Font>,
    opened: Vec<Font>,
    opened_watch: Option<watch::Watch>,
    opened_changed: bool,
    incoming: Vec<Font>,
    families: Vec<Family>,
    selected: Option<Font>,
    // Keep the specimen when a filter hides every row. Only selected
    // can supply a target for printing, editing or managing a font.
    hidden: Option<Font>,
    wanted: Option<Wanted>,
    studio: studio::Studio,
    page: usize,
    marked: Option<char>,
    reveal: Option<usize>,
    request: Option<Request>,
    sheet: Option<Arc<Sheet>>,
    preview_error: Option<String>,
    notice: Option<String>,
    skipped: usize,
    generation: u64,
    finding: Option<Stop>,
    scanning: Option<Stop>,
    filtering: Option<Stop>,
    rendering: Option<Stop>,
    inspecting: Option<Stop>,
    proofing: Option<Stop>,
    changing: Option<Stop>,
    picking: bool,
    progress: Option<(usize, usize)>,
    confirming: Option<Vec<Change>>,
    monitor: Arc<Mutex<Option<library::Monitor>>>,
    closing: bool,
    refresh_pending: bool,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        cancel(&mut self.scanning);
        cancel(&mut self.finding);
        cancel(&mut self.filtering);
        cancel(&mut self.rendering);
        cancel(&mut self.inspecting);
        cancel(&mut self.changing);
        cancel(&mut self.proofing);
    }
}

impl Workspace {
    pub fn new(cx: &mut Cx<Self>) -> Self {
        let mut v = Self::empty(cx);
        v.update_groups(None, cx);
        v.scan(cx);
        v
    }

    fn empty(cx: &mut Cx<Self>) -> Self {
        let search = search_field(cx, "Find a font");
        let sample = cx.new_view(|_| TextField::new().name("Sample text").hint(preview::SAMPLE).max_len(studio::MAX_TEXT).no_controls());
        let jump = cx.new_view(|_| TextField::new().name("Find character").hint("Name, character or U+0041").compact_hint("A or U+0041").max_len(128).no_controls().keeps_enter());
        cx.subscribe(&search, |v: &mut Self, event: &SearchEvent, cx| match event {
            SearchEvent::Changed => {
                v.wanted = None;
                v.filter(cx);
            }
            SearchEvent::Entered => {
                if v.selected.is_some() {
                    v.studio.pane.show_rest();
                    v.list.focus(cx);
                    cx.invalidate();
                }
            }
        });
        cx.subscribe(&sample, |v: &mut Self, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Changed) {
                let role = v.studio.draft.role;
                let text = v.sample.read(cx).text().to_owned();
                v.studio.edit("Edit Specimen", Some(studio::ROLES[role]), |d| d.samples[role] = text);
                v.scroll = ScrollHandle::new();
                cx.invalidate();
            }
        });
        cx.subscribe(&jump, |v: &mut Self, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Entered) {
                v.find_character(cx);
            }
        });
        Self {
            composition: None,
            room: Size::default(),
            mode: Mode::Specimen,
            filter: 0,
            query: collections::Query::default(),
            groups: Arc::default(),
            groups_watch: None,
            groups_busy: false,
            reload_groups: false,
            group_name: cx.new_view(|_| TextField::new().name("Collection or tag").hint("Collection or tag").max_len(48).no_controls()),
            search,
            sample,
            jump,
            list: ListModel::new(true),
            samples: samples::Samples::default(),
            scroll: ScrollHandle::new(),
            fonts: Vec::new(),
            opened: Vec::new(),
            opened_watch: None,
            opened_changed: false,
            incoming: Vec::new(),
            families: Vec::new(),
            selected: None,
            hidden: None,
            wanted: Some(Wanted::Saved { family: "Noto Sans".into(), style: "Regular".into(), weight: 400, page: 0, opened: None, position: None }),
            studio: studio::Studio::default(),
            page: 0,
            marked: None,
            reveal: None,
            request: None,
            sheet: None,
            preview_error: None,
            notice: None,
            skipped: 0,
            generation: 0,
            finding: None,
            scanning: None,
            filtering: None,
            rendering: None,
            inspecting: None,
            proofing: None,
            changing: None,
            picking: false,
            progress: None,
            confirming: None,
            monitor: Arc::default(),
            closing: false,
            refresh_pending: false,
        }
    }

    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        let preset = studio::Preset::parse(mode);
        let mode = preset.map_or_else(|| Mode::parse(mode), studio::Preset::mode);
        if mode != self.mode || preset != self.studio.preset.map(|(p, _)| p) {
            let previous = self.studio.preset.map_or(self.mode, |(_, page)| page);
            self.studio.preset = preset.map(|p| (p, previous));
            self.mode = mode;
            if mode == Mode::Interface && self.studio.draft.role == 0 {
                self.studio.draft.role = 2;
                self.sync_sample(cx);
            } else if preset.is_none() && mode == Mode::Pair && self.studio.draft.role > 1 {
                self.studio.draft.role = 0;
                self.sync_sample(cx);
            }
            self.scroll = ScrollHandle::new();
            self.notice = None;
            self.studio.pane.show_rest();
            cx.invalidate();
        }
    }

    /// The desktop sends one file to each new window. These entries
    /// stay read-only even if the same file is in a managed folder.
    pub fn open_files(&mut self, files: Vec<PathBuf>, cx: &mut Cx<Self>) {
        let Some(path) = files.into_iter().next().filter(|p| p.is_absolute()) else { return };
        let stop = begin(&mut self.inspecting);
        cx.work(
            move || {
                let (stamp, data) = library::read(&path, None)?;
                library::inspect(&path, stamp, &data, Source::Opened)
            },
            move |result| Message(Event::Opened(stop, result, false)),
        );
        cx.invalidate();
    }

    fn outdated_preview(&self) -> bool {
        self.opened_changed && self.selected.as_ref().is_some_and(|f| f.source == Source::Opened)
    }

    // A file opened from Tracker can be outside every catalog directory.
    // Watch before checking its stamp. Only another Open may read new
    // contents at the same path.
    fn check_opened(&self, cx: &mut Cx<Self>) {
        let Some(font) = self.opened.first().filter(|_| !self.opened_changed).cloned() else { return };
        let subscribe = self.opened_watch.is_none();
        let me = cx.messenger();
        cx.work(
            move || {
                let watch = if subscribe {
                    watch::watch([font.path.clone()], move |_| {
                        me.send(Message(Event::CheckOpened));
                    })
                } else {
                    None
                };
                let current = font.path.symlink_metadata().is_ok_and(|meta| meta.is_file() && library::Stamp::from(&meta) == font.stamp);
                (font, watch, current)
            },
            |(font, watch, current)| Message(Event::CheckedOpened(font, watch, current)),
        );
    }

    pub fn snapshot(&self, cx: &WindowCx) -> Value {
        let mut saved = json!({
            "openFile":self.opened.first().and_then(library::Opened::snapshot),
            "search": self.search.read(cx).text(cx).chars().take(160).collect::<String>(),
            "sample": self.sample.read(cx).text(),
            "draft": self.studio.draft,
            "panel": self.studio.panel,
            "paneWidth": self.studio.pane.width(),
            "collapsed": self.studio.pane.collapsed(),
            "dirty": self.recovery_revision(cx).is_some(),
            "filter": self.filter,
            "query":self.query,
            "groupName":self.group_name.read(cx).text(),
            "size": self.studio.draft.size,
            "weight": self.studio.draft.weight,
            "page": self.page,
        });
        if let Some(font) = self.selected.as_ref().or(self.hidden.as_ref()) {
            saved["family"] = json!(font.family);
            saved["style"] = json!(font.style);
            saved["face"] = json!(font.key);
            saved["location"] = json!(location(font).to_hex().as_str());
            let query = self.jump.read(cx).text();
            if !query.is_empty() || self.marked.is_some() {
                saved["glyphFace"] = json!(font.key);
                saved["glyphQuery"] = json!(query);
                saved["marked"] = json!(self.marked);
            }
            if let Some(opened) = library::Opened::snapshot(font) {
                saved["preview"] = opened;
            }
        } else if let Some(Wanted::Saved { family, style, weight, page, position: Some(position), opened }) = &self.wanted {
            // A second handoff can arrive before the inventory or a
            // shared collection has made the saved face visible.
            saved["family"] = json!(family);
            saved["style"] = json!(style);
            saved["face"] = json!(position.face);
            saved["location"] = json!(position.location.map(|id| id.to_hex().to_string()));
            saved["weight"] = json!(weight);
            saved["page"] = json!(page);
            saved["glyphQuery"] = json!(position.query);
            saved["marked"] = json!(position.marked);
            if let Some(preview) = opened {
                saved["preview"] = preview.saved();
            }
        }
        saved
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        let text = |key: &str, count: usize| state[key].as_str().filter(|s| s.len() <= count * 4).unwrap_or_default().chars().filter(|c| !c.is_control()).take(count).collect::<String>();
        let number = |key: &str| state[key].as_u64().unwrap_or_default();
        self.filter = (number("filter") as usize).min(library::FILTERS.len() - 1);
        self.studio.draft.size = preview::SIZES.iter().copied().find(|s| u64::from(*s) == number("size")).unwrap_or(28);
        self.query = serde_json::from_value(state["query"].clone()).unwrap_or_default();
        self.query.class = self.query.class.min(collections::CLASSES.len() - 1);
        self.query.weight = self.query.weight.min(collections::WEIGHTS.len() - 1);
        self.query.language = self.query.language.min(collections::LANGUAGES.len() - 1);
        let opened = library::Opened::restore(&state["preview"]);
        if let Some(preview) = opened.clone().or_else(|| library::Opened::restore(&state["openFile"])) {
            let stop = begin(&mut self.inspecting);
            cx.work(move || preview.read(), move |result| Message(Event::Opened(stop, result, true)));
        }
        let face = text(if state["face"].is_string() { "face" } else { "glyphFace" }, 72);
        let position = (!face.is_empty()).then(|| {
            Box::new(FaceState {
                face,
                location: state["location"].as_str().and_then(|s| blake3::Hash::from_hex(s).ok()),
                query: text("glyphQuery", 128),
                marked: state["marked"].as_str().and_then(|s| s.parse::<char>().ok()),
            })
        });
        self.wanted = Some(Wanted::Saved {
            family: text("family", 160),
            style: text("style", 160),
            weight: number("weight") as u16,
            page: number("page").min(0x110000 / preview::PAGE as u64) as usize,
            opened,
            position,
        });
        self.search.update(cx, |f, cx| f.set_text(text("search", 160), cx));
        self.group_name.update(cx, |f, cx| f.set_text(text("groupName", 48), cx));
        if let Some(draft) = studio::Draft::decode(&state["draft"]) {
            self.studio.draft = draft;
        } else {
            self.studio.draft.samples[0] = text("sample", 240);
        }
        self.restore_layout_preferences(state, cx);
        self.studio.recovered = state["dirty"].as_bool().unwrap_or(false);
        self.sync_sample(cx);
        self.filter(cx);
    }

    fn scan(&mut self, cx: &mut Cx<Self>) {
        self.incoming.clear();
        self.refresh_pending = false;
        let stop = begin(&mut self.scanning);
        let previous = self.fonts.clone();
        let monitor = self.monitor.clone();
        let changes = cx.messenger();
        let me = cx.messenger();
        cx.work(
            move || {
                // Only workers acquire this lock. A superseded scan must
                // finish before the next one can retire its watches.
                let mut monitor = monitor.lock().unwrap_or_else(|e| e.into_inner());
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                if monitor.is_none() {
                    *monitor = library::Monitor::new(move || {
                        changes.send(Message(Event::Refresh));
                    });
                }
                library::scan(library::roots(), previous, &stop, monitor.as_mut(), |batch| {
                    me.send(Message(Event::Fonts(stop.clone(), batch)));
                })
            },
            |_| Message(Event::Idle),
        );
        cx.invalidate();
    }

    fn receive(&mut self, batch: Batch, cx: &mut Cx<Self>) {
        self.incoming.extend(batch.entries);
        self.skipped = batch.skipped;
        if batch.complete {
            self.scanning = None;
            self.fonts = std::mem::take(&mut self.incoming);
            self.generation = self.generation.wrapping_add(1);
            self.filter(cx);
            if self.refresh_pending {
                self.scan(cx);
            }
        } else if self.fonts.is_empty() {
            self.filter(cx);
        } else {
            cx.invalidate();
        }
    }

    fn filter(&mut self, cx: &mut Cx<Self>) {
        let stop = begin(&mut self.filtering);
        let mut entries = if self.fonts.is_empty() { self.incoming.clone() } else { self.fonts.clone() };
        if let Some(first) = self.opened.first() {
            entries.retain(|f| f.path != first.path);
            entries.extend_from_slice(&self.opened);
        }
        let filter = self.filter;
        let query = self.query.clone();
        let groups = self.groups.clone();
        let search: String = self.search.read(cx).text(cx).chars().take(160).collect();
        cx.work(
            move || {
                if stop.load(Ordering::Relaxed) {
                    return (stop, Vec::new());
                }
                (stop, query.filtered(entries, &groups, filter, &search))
            },
            |(stop, groups)| Message(Event::Filtered(stop, groups)),
        );
        cx.invalidate();
    }

    fn filtered(&mut self, groups: Vec<Family>, cx: &mut Cx<Self>) {
        self.filtering = None;
        self.families = groups;
        // Suggested comparisons follow the filtered families, including
        // the last batch of a scan finishing after a restored preview.
        if matches!(self.mode, Mode::Compare | Mode::Pair) {
            self.generation = self.generation.wrapping_add(1);
        }
        let locate = |test: &dyn Fn(&Font) -> bool| self.families.iter().enumerate().find_map(|(i, f)| f.styles.iter().find(|font| test(font)).map(|font| (i, font.clone())));
        // A favorites or tag query can return no matches while its
        // collections are still loading. A duplicate can also arrive in
        // an earlier batch than the file that the user chose.
        let complete = self.scanning.is_none() && !self.groups_busy;
        let wanted = self.wanted.as_ref().and_then(|w| match w {
            Wanted::Saved { opened: Some(preview), .. } => locate(&|f| preview.matches(f)),
            Wanted::Saved { position: Some(position), .. } => {
                let exact = locate(&|f| f.key == position.face && position.location.is_none_or(|p| p == location(f)));
                if complete && exact.is_none() { locate(&|f| f.key == position.face) } else { exact }
            }
            Wanted::Saved { family, style, .. } => locate(&|f| f.family == *family && f.style == *style),
            Wanted::File(path) => self.selected.as_ref().and_then(|old| locate(&|f| f.path == *path && f.key == old.key)).or_else(|| locate(&|f| f.path == *path)),
            Wanted::Identity(key, _) => locate(&|f| f.key == *key),
        });
        let current = self.selected.as_ref().or(self.hidden.as_ref()).and_then(|old| locate(&|f| old.path == f.path && old.index == f.index).or_else(|| locate(&|f| old.key == f.key)));
        let found = wanted.is_some();
        let restoring = matches!(self.wanted, Some(Wanted::Saved { opened: Some(_), .. }));
        let pending = !complete && matches!(self.wanted, Some(Wanted::Saved { position: Some(_), .. } | Wanted::Identity(..)));
        let choice = if restoring || pending { wanted } else { wanted.or(current).or_else(|| locate(&|_| true)) };
        if let Some((row, font)) = choice {
            self.list.state_mut().select(row);
            self.reveal_family(cx, f32::from(self.list.scroll().bounds().size.height));
            self.select(font.clone(), cx);
            if found && let Some(Wanted::Saved { weight, page, position, .. }) = &self.wanted {
                if font.supports_weight(*weight) {
                    self.studio.draft.weight = *weight;
                }
                self.page = *page;
                if let Some(position) = position
                    && position.face == font.key
                {
                    self.jump.update(cx, |field, cx| field.set_text(position.query.clone(), cx));
                    self.marked = position.marked.filter(|&ch| font.covers(ch));
                }
            } else if found
                && let Some(Wanted::Identity(_, weight)) = &self.wanted
                && font.supports_weight(*weight)
            {
                self.studio.draft.weight = *weight;
            }
        } else {
            self.list.state_mut().selected.clear();
            if let Some(previous) = self.selected.take() {
                self.hidden = Some(previous);
                self.studio.revision = self.studio.revision.wrapping_add(1);
                cancel(&mut self.finding);
            }
            self.sheet = None;
            self.request = None;
            cancel(&mut self.rendering);
        }
        if found || (!restoring && complete && self.selected.is_some()) {
            self.wanted = None;
        }
        cx.invalidate();
    }

    fn select(&mut self, font: Font, cx: &mut Cx<Self>) {
        if self.selected.as_ref() != Some(&font) {
            cancel(&mut self.finding);
            if self.selected.is_some() {
                self.studio.revision = self.studio.revision.wrapping_add(1);
            }
            let hidden = self.hidden.take();
            if self.selected.as_ref().or(hidden.as_ref()).is_none_or(|old| old.key != font.key) {
                self.studio.draft.weight = font.weight;
                self.page = 0;
                self.marked = None;
                self.reveal = None;
                self.scroll = ScrollHandle::new();
                self.jump.update(cx, |f, cx| f.set_text("", cx));
            }
            self.selected = Some(font);
            self.notice = None;
            cx.invalidate();
        }
    }

    fn show_family(&mut self, cx: &mut Cx<Self>) {
        let row = self.list.state().single();
        if let Some(i) = row
            && let Some(font) = self.families.get(i).and_then(|f| f.styles.first()).cloned()
        {
            self.wanted = None;
            self.select(font, cx);
        }
    }

    fn preview(&mut self, cx: &mut Cx<Self>) {
        let Some(font) = self.selected.clone() else { return };
        let p = theme::palette();
        let mut request = Request {
            font,
            mode: self.mode,
            draft: self.studio.draft.clone(),
            others: Vec::new(),
            generation: self.generation,
            inks: [p.tab_text_focused, p.menu_item_text, p.control_text, p.terminal.foreground],
            page: self.page,
            scale: cx.scale_factor(),
            ink: p.document_text,
        };
        if let Some((preset, _)) = self.studio.preset {
            preset.apply(&mut request.draft);
        }
        if matches!(self.mode, Mode::Compare | Mode::Pair) {
            if let Some(last) = &self.request
                && last.generation == self.generation
                && last.font == request.font
                && last.draft == request.draft
                && last.mode == request.mode
            {
                request.others = last.others.clone();
            } else {
                let current = request.draft.pin(&request.font);
                for pin in &request.draft.pins {
                    if *pin != current
                        && let Some(f) = self.opened.iter().chain(&self.fonts).find(|f| f.key == pin.key && f.source != Source::Removed)
                    {
                        request.others.push((f.clone(), pin.clone()));
                    }
                }
                if request.others.is_empty() {
                    let preferred = if request.font.class == "Serif" { "Sans serif" } else { "Serif" };
                    let languages = self.mode == Mode::Compare && request.draft.text(request.draft.role) == studio::LANGUAGE_SAMPLE;
                    for class in [preferred, "Sans serif", "Fixed width", ""] {
                        if request.others.len() >= 2 {
                            break;
                        }
                        let mut choices = self.families.iter().filter_map(|f| f.styles.first()).filter(|f| {
                            f.family != request.font.family
                                && !request.others.iter().any(|(seen, _)| seen.family == f.family)
                                && (languages || class.is_empty() || class == f.class || (class == "Fixed width" && f.mono))
                                && f.covers('a')
                                && f.covers('A')
                        });
                        let pick = if languages {
                            // Prefer a face that supplies the scripts still
                            // missing, then use type class to break ties.
                            let letters = ['é', 'ή', 'М', '東'];
                            let shown = letters.map(|ch| request.font.covers(ch) || request.others.iter().any(|(face, _)| face.covers(ch)));
                            choices.min_by_key(|face| {
                                let mut gaps = 0;
                                let mut missing = 0;
                                for (ch, covered) in letters.into_iter().zip(shown) {
                                    if !face.covers(ch) {
                                        missing += 1;
                                        if !covered {
                                            gaps += 1;
                                        }
                                    }
                                }
                                (gaps, missing, face.class != class)
                            })
                        } else {
                            choices.next()
                        };
                        if let Some(f) = pick {
                            let mut pin = request.draft.pin(f);
                            pin.weight = if f.supports_weight(400) { 400 } else { f.weight };
                            pin.options = Default::default();
                            if self.mode == Mode::Compare {
                                pin.options.numerals.clone_from(&request.draft.options.numerals);
                            }
                            request.others.push((f.clone(), pin));
                        }
                    }
                }
            }
        }
        if self.request.as_ref() == Some(&request) {
            return;
        }
        let cached = self.sheet.as_ref().map(|s| s.data.clone());
        if self.request.as_ref().is_none_or(|old| old.mode != request.mode || old.page != request.page || old.font != request.font || old.scale != request.scale || old.ink != request.ink) {
            self.sheet = None;
        }
        self.preview_error = None;
        self.request = Some(request.clone());
        let stop = begin(&mut self.rendering);
        let fonts = self.fonts.clone();
        cx.work(
            move || {
                let result = request.render(cached, &stop).map(|mut sheet| {
                    sheet.check_coverage(&fonts, &request.draft, &stop);
                    sheet
                });
                (stop, result)
            },
            |(stop, result)| Message(Event::Preview(stop, result)),
        );
    }

    fn find_character(&mut self, cx: &mut Cx<Self>) {
        let Some(sheet) = &self.sheet else { return };
        let query = self.jump.read(cx).text().to_owned();
        let data = sheet.data.clone();
        let stop = begin(&mut self.finding);
        let after = self.marked;
        cx.work(
            move || {
                let matched = data.find(&query, after, &stop);
                (stop, matched)
            },
            |(stop, matched)| Message(Event::Found(stop, matched)),
        );
        cx.invalidate();
    }

    fn found_character(&mut self, found: Option<(char, usize)>, cx: &mut Cx<Self>) {
        self.finding = None;
        if let Some((ch, index)) = found {
            self.page = index / preview::PAGE;
            self.marked = Some(ch);
            self.reveal = Some(index);
            self.notice = Some(preview::unicode(ch));
            self.scroll = ScrollHandle::new();
        } else {
            self.notice = Some(tr!("This face has no matching character.").into());
        }
        cx.invalidate();
    }

    fn editing<'a>(&'a self, cx: &'a WindowCx) -> Option<&'a Child<TextField>> {
        [("FontSearch", self.search.read(cx).field()), ("SpecimenEditor", &self.sample), ("GlyphSearch", &self.jump), ("FontCollections", &self.group_name)]
            .into_iter()
            .find_map(|(kind, f)| (f.is_focused(cx) && self.has_part(kind)).then_some(f))
    }

    pub fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let can_manage = self.can_manage();
        let field = self.editing(cx).map(|f| f.read(cx)).filter(|f| !f.is_composing());
        let selection = field.is_some_and(|f| !f.selection().is_empty());
        let can_output = self.selected.is_some() && !self.outdated_preview() && !self.busy();
        let copy_proof = field.is_none() && can_output;
        let paste_proof = !self.busy() && olo_kit::clipboard::types().iter().any(|t| t == proof::MIME);
        let file = Menu::new("File")
            .app_items(None)
            .item("New Window", "new-window")
            .keyed_as("new")
            .item("Open…", "open")
            .key("o")
            .enabled(!self.busy())
            .separator()
            .item("Install Font…", "install")
            .enabled(!self.busy())
            .item(self.manage_label(), "manage")
            .enabled(!self.busy() && can_manage)
            .item(if self.selected.as_ref().is_some_and(|f| f.source == Source::Session) { "Deactivate Font…" } else { "Activate for This Session…" }, "font-activate")
            .enabled(can_output && self.selected.as_ref().is_some_and(|f| matches!(f.source, Source::Opened | Source::Session)))
            .separator()
            .item("Export PDF…", "export-pdf")
            .shift_key("e")
            .enabled(can_output)
            .item("Print…", "print")
            .key("p")
            .enabled(can_output)
            .close_quit();
        let edit = if field.is_some() && !self.sample.is_focused(cx) {
            undo::edit_items_named(Menu::new("Edit"), field.filter(|f| f.can_undo()).map(|_| ""), field.filter(|f| f.can_redo()).map(|_| ""))
        } else {
            self.studio.history.edit_items(Menu::new("Edit"))
        }
        .separator()
        .item("Cut", "cut")
        .key("x")
        .enabled(selection)
        .item("Copy", "copy")
        .key("c")
        .enabled(selection || copy_proof)
        .item("Paste", "paste")
        .key("v")
        .enabled(if field.is_some() { olo_kit::clipboard::has_text() } else { paste_proof })
        .item("Copy Specimen", "copy-specimen")
        .enabled(can_output)
        .item("Paste Specimen", "paste-specimen")
        .enabled(paste_proof)
        .separator()
        .item("Select All", "select-all")
        .key("a")
        .enabled(field.is_some_and(|f| !f.text().is_empty()) || (field.is_none() && self.has_part("FontList") && !self.families.is_empty()))
        .separator()
        .item("Find…", "find")
        .key("f")
        .enabled(self.has_part("FontSearch"));
        let view = Menu::new("View")
            .item("Specimen", "specimen")
            .checked(self.mode == Mode::Specimen)
            .item("Compare", "compare")
            .shift_key("c")
            .checked(self.mode == Mode::Compare)
            .item("Pair", "pair")
            .checked(self.mode == Mode::Pair)
            .item("Interface", "interface")
            .checked(self.mode == Mode::Interface)
            .item("Glyphs", "glyphs")
            .key("g")
            .checked(self.mode == Mode::Glyphs)
            .item("Font Info", "info")
            .checked(self.mode == Mode::Info)
            .separator()
            .item(if self.studio.pane.showing() { "Hide Inspector" } else { "Show Inspector" }, "font-inspector")
            .key("i")
            .enabled(self.has_part("FontPanel"))
            .item("History", "font-history")
            .shift_key("h")
            .enabled(self.has_panel(4))
            .checked(self.studio.panel == 4 && self.studio.pane.showing())
            .separator()
            .item("Refresh", "refresh")
            .key("r")
            .enabled(self.scanning.is_none())
            .item("Stop", "stop")
            .enabled(self.can_stop());
        olo_kit::menu::with_command_profile(vec![file, edit, self.font_menu(), view], "olo.font-book")
    }

    fn font_menu(&self) -> Menu {
        let favorite = self.selected.as_ref().is_some_and(|f| self.groups.favorites.contains(&f.family));
        let pinned = self.selected.as_ref().is_some_and(|f| self.studio.draft.pins.contains(&self.studio.draft.pin(f)));
        let active = |i| self.studio.pane.showing() && self.studio.panel == i;
        Menu::new("Font")
            .item("Families", "font-families")
            .checked(active(0))
            .enabled(self.has_panel(0))
            .item("Typography", "font-typeset")
            .shift_key("t")
            .checked(active(1))
            .enabled(self.has_panel(1))
            .item("Collections", "font-collections")
            .checked(active(2))
            .enabled(self.has_panel(2))
            .item("Pinned Faces", "font-pins")
            .checked(active(3))
            .enabled(self.has_panel(3))
            .item("Filters", "font-filters")
            .shift_key("f")
            .checked(active(5))
            .enabled(self.has_panel(5))
            .separator()
            .item(if favorite { "Remove from Favorites" } else { "Add to Favorites" }, "font-favorite")
            .key("d")
            .enabled(!self.groups_busy && self.selected.is_some())
            .item(if pinned { "Unpin Face" } else { "Pin Face" }, "font-pin")
            .shift_key("p")
            .enabled(self.selected.is_some() && (pinned || self.studio.draft.pins.len() < 3))
            .item("Reset Typography", "font-reset")
            .enabled(self.selected.is_some())
    }

    fn show_panel(&mut self, panel: usize, cx: &mut Cx<Self>) {
        if !self.has_panel(panel) {
            return;
        }
        self.studio.panel = panel;
        self.studio.scroll = ScrollHandle::new();
        self.studio.pane.show_pane();
        cx.invalidate();
    }

    fn manage_label(&self) -> &'static str {
        match (self.filter == 4, self.list.state().selected.len() > 1) {
            (true, true) => "Restore Fonts…",
            (true, false) => "Restore Font…",
            (false, true) => "Remove Fonts…",
            (false, false) => "Remove Font…",
        }
    }

    fn can_manage(&self) -> bool {
        if self.list.state().selected.len() <= 1 {
            return self.selected.as_ref().and_then(Change::for_font).is_some();
        }
        self.list.state().selected.iter().any(|&i| self.families.get(i).is_some_and(|f| f.styles.iter().any(|font| Change::for_font(font).is_some())))
    }

    fn manage_selection(&mut self, cx: &mut Cx<Self>) {
        let mut selected = Vec::new();
        if self.list.state().selected.len() > 1 {
            let mut seen = std::collections::HashSet::new();
            for i in self.list.selected_rows() {
                if let Some(family) = self.families.get(i) {
                    for font in &family.styles {
                        if let Some(change) = Change::for_font(font)
                            && seen.insert(font.path.clone())
                        {
                            selected.push(change);
                        }
                    }
                }
                if selected.len() > manage::MAX_FILES {
                    self.problem(cx, tr!("Choose up to {} font files at a time.", manage::MAX_FILES));
                    return;
                }
            }
        } else if let Some(change) = self.selected.as_ref().and_then(Change::for_font) {
            selected.push(change);
        }
        if !selected.is_empty() {
            self.confirm(selected, cx);
        }
    }

    fn busy(&self) -> bool {
        self.proofing.is_some() || self.groups_busy || self.picking || self.inspecting.is_some() || self.changing.is_some() || self.confirming.is_some()
    }

    pub fn session_blocked(&self, _cx: &WindowCx) -> bool {
        self.busy()
    }

    fn can_stop(&self) -> bool {
        self.proofing.is_some() || self.scanning.is_some() || self.inspecting.is_some() || self.changing.is_some()
    }

    fn stop(&mut self, cx: &mut Cx<Self>) {
        cancel(&mut self.inspecting);
        self.progress = None;
        if let Some(stop) = &self.proofing {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(stop) = &self.changing {
            stop.store(true, Ordering::Relaxed);
        }
        if self.scanning.is_some() {
            cancel(&mut self.scanning);
            if self.fonts.is_empty() {
                self.fonts = std::mem::take(&mut self.incoming);
                self.generation = self.generation.wrapping_add(1);
            }
            self.filter(cx);
        }
        self.notice = Some(tr!("Stopped").into());
        cx.invalidate();
    }

    fn pick(&mut self, install: bool, cx: &mut Cx<Self>) {
        if self.busy() {
            return;
        }
        self.picking = true;
        cx.work(
            move || {
                let folder = olo_xdg::user_dir("DOWNLOAD").or_else(olo_xdg::home_dir).unwrap_or_else(|| PathBuf::from("/"));
                let prompt = if install { "Choose a TrueType or OpenType font for this account." } else { "Choose a font to preview without installing it." };
                let panel = FilePanel::open(folder).types(library::EXTENSIONS).message(words::tr(prompt));
                Box::new(if install { panel.multiple() } else { panel })
            },
            move |panel| Message(Event::Panel(panel, install)),
        );
        cx.invalidate();
    }

    fn problem(&mut self, cx: &mut Cx<Self>, reason: impl Into<String>) {
        if std::mem::take(&mut self.closing) {
            cx.cancel_deferred_close();
        }
        let why = reason.into();
        if open_alert(cx, "Font Book", "stop", &why, &["OK"], |_, _| {}).is_none() {
            self.notice = Some(why);
        }
        cx.invalidate();
    }

    fn prepare(&mut self, paths: Vec<PathBuf>, temporary: Option<library::Stamp>, cx: &mut Cx<Self>) {
        let stop = begin(&mut self.inspecting);
        self.progress = Some((0, paths.len()));
        let me = cx.messenger();
        cx.work(
            move || {
                let result = manage::prepare(paths, temporary, &stop, |done, total| {
                    me.send(Message(Event::Progress(stop.clone(), done, total)));
                });
                (stop, result)
            },
            |(stop, result)| Message(Event::Inspected(stop, result)),
        );
        cx.invalidate();
    }

    fn confirm(&mut self, changes: Vec<Change>, cx: &mut Cx<Self>) {
        let Some(change) = changes.first() else {
            return;
        };
        let font = change.font();
        let file = library::safe_name(&font.path.file_name().unwrap_or_default().to_string_lossy());
        let action = if changes.len() > 1 {
            match change {
                Change::Install(..) => "Install Fonts",
                Change::Remove(_) => "Remove Fonts",
                _ => "Restore Fonts",
            }
        } else {
            change.action()
        };
        let (title, details) = match change {
            Change::Install(..) => {
                (tr!("Install “{} {}” for your account?", font.family, font.style), tr!("Font Book will copy this file into your account’s fonts folder. The original stays where it is."))
            }
            Change::Activate(..) => (tr!("Activate “{} {}” for this session?", font.family, font.style), tr!("Paint and Font Book can use a temporary copy until you deactivate it or sign out.")),
            Change::Deactivate(_) => (tr!("Deactivate “{} {}”?", font.family, font.style), tr!("Font Book will delete the temporary copy. The original stays where it is.")),
            Change::Remove(_) => (tr!("Remove “{} {}” from your account?", font.family, font.style), tr!("Apps will lose access to this copy. You can restore the file from Removed in Font Book.")),
            Change::Restore(_) => (tr!("Restore “{} {}” to your account?", font.family, font.style), tr!("Font Book will move this file back into your account’s fonts folder.")),
        };
        let mut question = format!("{title}\n\n{details}\n\n{file}");
        if font.faces > 1 {
            question.push('\n');
            question.push_str(&tr!("This affects all {} faces in the collection.", font.faces));
        }
        if changes.len() > 1 {
            let title = match change {
                Change::Install(..) => tr!("Install {} font files for your account? The originals stay where they are.", changes.len()),
                Change::Remove(_) => tr!("Remove {} files from your account? You can restore them from Removed.", changes.len()),
                _ => tr!("Restore {} font files to your account?", changes.len()),
            };
            question = title;
            question.push('\n');
            for change in &changes {
                let font = change.font();
                let file = library::safe_name(&font.path.file_name().unwrap_or_default().to_string_lossy());
                question.push_str(&format!("\n{file} · {} {}", font.family, font.style));
                if font.faces > 1 {
                    question.push_str(&format!(" ({})", font.faces));
                }
            }
        }
        if matches!(change, Change::Install(..) | Change::Activate(..)) && changes.iter().any(|c| self.fonts.iter().any(|f| f.key == c.font().key && f.source != Source::Removed)) {
            question.push_str("\n\n");
            question.push_str(tr!("The library already contains a copy of this font data."));
        }
        let answer = cx.msg_with(|choice: &Option<usize>| Message(Event::Approved(*choice == Some(0))));
        if open_alert(cx, "Font Book", "warning", &question, &[action, "Cancel"], answer).is_some() {
            self.confirming = Some(changes);
        } else {
            self.notice = Some(tr!("Font Book couldn’t open the confirmation window.").into());
        }
        cx.invalidate();
    }

    fn approve(&mut self, approved: bool, cx: &mut Cx<Self>) {
        let Some(change) = self.confirming.take().filter(|_| approved) else { return };
        let temporary = matches!(change.first(), Some(Change::Activate(..) | Change::Deactivate(_)));
        let deactivated = match change.first() {
            Some(Change::Deactivate(font)) => Some(font.clone()),
            _ => None,
        };
        let stop = begin(&mut self.changing);
        let me = cx.messenger();
        self.progress = Some((0, change.len()));
        cx.work(
            move || {
                let root = if temporary { library::session_root() } else { olo_xdg::user_data_home() };
                let root = root.ok_or_else(|| io::Error::other(tr!("Font Book couldn’t locate a private folder for these fonts.")))?;
                manage::apply(change, &root, &stop, |done, total| {
                    me.send(Message(Event::Progress(stop.clone(), done, total)));
                })
            },
            move |result| Message(Event::Changed(result, deactivated)),
        );
    }
}

impl View for Workspace {
    type Message = Message;

    fn message(&mut self, message: Message, cx: &mut Cx<Self>) {
        match message.0 {
            Event::Idle => return,
            Event::Proof(output) => self.output(*output, cx),
            Event::NeedSamples => {
                self.samples.load(cx);
                return;
            }
            Event::Samples(images) => {
                self.samples.received(images);
                self.samples.load(cx);
            }
            Event::Fonts(stop, batch) if !stop.load(Ordering::Relaxed) => self.receive(batch, cx),
            Event::Filtered(stop, groups) if !stop.load(Ordering::Relaxed) => self.filtered(groups, cx),
            Event::Found(stop, result) if !stop.load(Ordering::Relaxed) => self.found_character(result, cx),
            Event::Preview(stop, result) if !stop.load(Ordering::Relaxed) => {
                self.rendering = None;
                match result {
                    Ok(sheet) => {
                        self.page = self.page.min(sheet.data.chars.len().saturating_sub(1) / preview::PAGE);
                        // The file's character map decides where a restored
                        // selection belongs on this page.
                        if self.mode == Mode::Glyphs
                            && self.notice.is_none()
                            && let Some(marked) = self.marked
                            && let Some(index) = sheet.glyphs.iter().position(|(ch, _)| *ch == marked)
                        {
                            self.notice = Some(preview::unicode(marked));
                            self.reveal = Some(index);
                        }
                        if self.mode == Mode::Specimen
                            && self.studio.draft.role == 0
                            && self.sample.read(cx).text().is_empty()
                            && let Some(first) = sheet.lines.first()
                        {
                            let hint = if first.text == words::tr(preview::SAMPLE) { preview::SAMPLE } else { "Sample text" };
                            self.sample.update(cx, |field, cx| field.set_hint(hint, cx));
                        }
                        self.sheet = Some(Arc::new(sheet));
                    }
                    Err(e) => {
                        self.sheet = None;
                        self.preview_error = Some(e.to_string());
                    }
                }
            }
            Event::Panel(panel, install) => {
                let me = cx.messenger();
                let title = if install { "Install Font" } else { "Open Font" };
                if file_panel::show_here(cx, title, *panel, move |answer| {
                    me.send(Message(Event::Picked(answer.result, install)));
                })
                .is_none()
                {
                    self.picking = false;
                    self.problem(cx, "Font Book couldn’t open a file panel.");
                }
            }
            Event::Picked(result, install) => {
                self.picking = false;
                match result {
                    PanelResult::Several(paths) if install => self.prepare(paths, None, cx),
                    PanelResult::Chosen(path) if install => self.prepare(vec![path], None, cx),
                    PanelResult::Chosen(path) => self.open_files(vec![path], cx),
                    _ => {}
                }
            }
            Event::Progress(stop, done, total) if !stop.load(Ordering::Relaxed) => self.progress = Some((done, total)),
            Event::Opened(stop, result, restoring) if !stop.load(Ordering::Relaxed) => {
                self.inspecting = None;
                self.progress = None;
                match result {
                    Ok(fonts) => {
                        if !restoring {
                            // A changed stamp blocks automatic restore. An explicit
                            // Open can still recover the same face and specimen.
                            let resumed = match &mut self.wanted {
                                Some(Wanted::Saved { opened: Some(preview), position: Some(position), .. }) => preview.reopen_same_face(&fonts, &position.face),
                                _ => false,
                            };
                            if !resumed {
                                self.wanted = fonts.first().map(|f| Wanted::File(f.path.clone()));
                            }
                            self.filter = 0;
                            self.query = Default::default();
                            self.search.update(cx, |field, cx| field.set_text("", cx));
                        }
                        self.opened = fonts;
                        self.opened_changed = false;
                        self.opened_watch = None;
                        self.check_opened(cx);
                        self.generation = self.generation.wrapping_add(1);
                        self.filter(cx);
                    }
                    Err(e) => self.problem(cx, e.to_string()),
                }
            }
            Event::CheckOpened => self.check_opened(cx),
            Event::CheckedOpened(font, watch, current) => {
                // A delayed check cannot mark a later Open of this path.
                if self.opened_changed || !self.opened.first().is_some_and(|f| Arc::ptr_eq(f, &font)) {
                    return;
                }
                if !current {
                    self.opened_changed = true;
                    self.opened_watch = None;
                    self.studio.revision = self.studio.revision.wrapping_add(1);
                } else if watch.is_some() {
                    self.opened_watch = watch;
                }
            }
            Event::Inspected(stop, result) if !stop.load(Ordering::Relaxed) => {
                self.inspecting = None;
                self.progress = None;
                match result {
                    Ok(change) => self.confirm(change, cx),
                    Err(e) => self.problem(cx, e.to_string()),
                }
            }
            Event::Approved(approved) => self.approve(approved, cx),
            Event::Changed(result, deactivated) => {
                self.changing = None;
                self.progress = None;
                match result {
                    Ok(path) => {
                        self.query = Default::default();
                        if let Some(font) = deactivated {
                            // The temporary path is gone. Prefer the exact
                            // source preview over an installed duplicate.
                            self.filter = 0;
                            let weight = self.studio.draft.weight;
                            self.wanted = Some(self.opened.iter().find(|f| f.key == font.key).map_or_else(|| Wanted::Identity(font.key.clone(), weight), |f| Wanted::File(f.path.clone())));
                        } else {
                            self.filter = if path.parent().is_some_and(|p| p.ends_with(library::REMOVED)) {
                                4
                            } else if path.parent().is_some_and(|p| p.ends_with(library::TEMPORARY)) {
                                8
                            } else {
                                1
                            };
                            self.wanted = Some(Wanted::File(path));
                        }
                        self.search.update(cx, |field, cx| field.set_text("", cx));
                        self.scan(cx);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => self.problem(cx, "The destination already has a file with that name. Font Book left both files in place."),
                    Err(e) => {
                        self.problem(cx, format!("{}\n{e}", tr!("Font Book couldn’t change this font.")));
                        self.scan(cx);
                    }
                }
                if self.refresh_pending {
                    self.scan(cx);
                }
            }
            Event::ReloadGroups => self.update_groups(None, cx),
            Event::Groups(result) => {
                self.groups_busy = false;
                let mut refilter = self.wanted.is_some();
                match result {
                    Ok(groups) => {
                        refilter |= self.groups != groups;
                        self.groups = groups;
                        if !self.groups.tags.contains_key(&self.query.tag) {
                            self.query.tag.clear();
                        }
                        if !self.groups.collections.contains_key(&self.query.collection) {
                            self.query.collection.clear();
                        }
                    }
                    Err(e) => self.problem(cx, e.to_string()),
                }
                if refilter {
                    self.filter(cx);
                }
                if self.reload_groups {
                    self.reload_groups = false;
                    self.update_groups(None, cx);
                }
            }
            Event::Refresh => {
                if self.scanning.is_some() || self.changing.is_some() {
                    self.refresh_pending = true;
                } else {
                    self.scan(cx);
                }
            }
            _ => return,
        }
        if self.closing && self.changing.is_none() && self.proofing.is_none() && !self.groups_busy {
            self.closing = false;
            cx.request_close();
        }
        cx.invalidate();
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.picking || self.confirming.is_some() {
            return false;
        }
        if self.changing.is_some() || self.proofing.is_some() || self.groups_busy {
            self.closing = true;
            cx.defer_close();
            return false;
        }
        true
    }

    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        Some(self.snapshot(cx).to_string())
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "copy" if self.editing(cx).is_none() => self.proof("copy-specimen", cx),
            "paste" if self.editing(cx).is_none() => self.proof("paste-specimen", cx),
            "select-all" if self.editing(cx).is_none() && self.has_part("FontList") => {
                self.show_panel(0, cx);
                self.list.state_mut().select_all(self.families.len());
                self.list.focus(cx);
                cx.invalidate();
            }
            "copy-specimen" | "paste-specimen" | "print" | "export-pdf" => self.proof(command, cx),
            "open" | "install" => self.pick(command == "install", cx),
            "manage" if !self.busy() => self.manage_selection(cx),
            "font-activate" if !self.busy() && !self.outdated_preview() => {
                let Some(font) = self.selected.clone() else {
                    return false;
                };
                match font.source {
                    Source::Opened => self.prepare(vec![font.path.clone()], Some(font.stamp), cx),
                    Source::Session => self.confirm(vec![Change::Deactivate(font)], cx),
                    _ => return false,
                }
            }
            "font-inspector" if self.has_part("FontPanel") => {
                self.studio.pane.toggle();
                cx.invalidate();
            }
            "font-families" => self.show_panel(0, cx),
            "font-typeset" => self.show_panel(1, cx),
            "font-collections" => self.show_panel(2, cx),
            "font-pins" => self.show_panel(3, cx),
            "font-history" => self.show_panel(4, cx),
            "font-filters" => self.show_panel(5, cx),
            "font-pin" => self.toggle_pin(cx),
            "font-favorite" => {
                if let Some(font) = &self.selected {
                    self.update_groups(Some(collections::Edit::Favorite(!self.groups.favorites.contains(&font.family))), cx);
                }
            }
            "font-reset" => {
                let weight = self.selected.as_ref().map_or(400, |f| f.weight);
                self.studio.edit("Reset Typography", None, |d| {
                    d.weight = weight;
                    d.options = Default::default();
                });
                cx.invalidate();
            }
            "find" if self.has_part("FontSearch") => {
                self.show_panel(0, cx);
                self.search.focus(cx);
                cx.invalidate();
            }
            "refresh" => {
                self.check_opened(cx);
                self.scan(cx);
            }
            "stop" if self.can_stop() => self.stop(cx),
            "specimen" | "glyphs" | "info" | "compare" | "pair" | "interface" => {
                self.configure(command, cx);
                cx.emit(self.mode.id().to_owned());
            }
            "undo" | "redo" if self.editing(cx).is_none() || self.sample.is_focused(cx) => self.history_steps(command == "redo", 1, cx),
            "undo" | "redo" | "cut" | "copy" | "paste" | "select-all" => {
                let Some(field) = self.editing(cx).map(Child::downgrade) else { return false };
                let command = command.to_owned();
                field.update(cx, move |f, cx| {
                    if f.is_composing() {
                        return;
                    }
                    match command.as_str() {
                        "undo" => f.undo_step(cx),
                        "redo" => f.redo_step(cx),
                        "copy" | "cut" if !f.selection().is_empty() => {
                            f.copy_to_clipboard();
                            if command == "cut" {
                                f.insert("", cx);
                            }
                        }
                        "paste" => f.paste_from_clipboard(cx),
                        "select-all" => f.select_all_text(cx),
                        _ => (),
                    }
                });
            }
            _ => return false,
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.preview(cx);
        if self.mode == Mode::Glyphs && self.rendering.is_none() {
            self.reveal_character(cx);
        }
        div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|v, e: &KeyDownEvent, cx| {
                let k = &e.keystroke;
                if k.modifiers.alt && !k.modifiers.control && !k.modifiers.platform && !k.modifiers.shift && !k.composing && matches!(k.key.as_str(), "left" | "right") {
                    let modes = [Mode::Specimen, Mode::Compare, Mode::Pair, Mode::Interface, Mode::Glyphs, Mode::Info];
                    let current = modes.iter().position(|m| *m == v.mode).unwrap_or(0);
                    let by = if k.key == "left" { modes.len() - 1 } else { 1 };
                    v.command(modes[(current + by) % modes.len()].id(), cx);
                    cx.stop_propagation();
                } else if e.keystroke.key == "escape" && v.can_stop() {
                    v.stop(cx);
                    cx.stop_propagation();
                }
            }))
            .on_bounds_changed(cx.listener(|v, b: &Bounds<Pixels>, cx| {
                if v.room != b.size {
                    v.room = b.size;
                    cx.invalidate();
                }
            }))
            .child(self.controls(cx))
    }
}
