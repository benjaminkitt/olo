//! Display the current workspace's Preferences book in a kit window.
use super::book::{Book, Editor, Entry, Layout};
use super::*;
use olo_kit::file_panel::{self, FilePanel, PanelResult};
use olo_kit::widgets::{CheckBox, Column, ColumnListView, ListModel, MenuField, Slider};
use olo_kit::{Cx, words::of_text};
use otalk::{Kind, SETTINGS, Setting, agents};
use std::sync::Mutex;

mod navigation;
use navigation::{History, Index};
#[cfg(test)]
mod tests;

struct Slot {
    layout: Option<Arc<Layout>>,
    window: Option<WindowHandle<Panel>>,
}

static PANEL: Mutex<Slot> = Mutex::new(Slot { layout: None, window: None });

pub(super) fn install(book: Result<Book, String>) -> Result<(), String> {
    let mut slot = PANEL.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(source) = &book
        && slot.layout.as_ref().is_some_and(|layout| layout.source == *source)
    {
        return Ok(());
    }
    match book.and_then(Layout::new) {
        Ok(layout) => {
            let layout = Arc::new(layout);
            if let Some(window) = &slot.window {
                window.messenger().send(Event::Layout(layout.clone()));
            }
            slot.layout = Some(layout);
            Ok(())
        }
        Err(error) => {
            slot.layout = None;
            if let Some(window) = slot.window.take() {
                window.close();
            }
            Err(error)
        }
    }
}

fn options(layout: &Layout) -> WindowOptions {
    WindowOptions::new(of_text(&layout.source.title), 552., 464.).floating().min_size(330., 207.).keep_frame("rex-client-preferences")
}

pub(crate) fn open(focus: Option<&str>) -> Result<(), String> {
    crate::alternate::profile().ok_or("Open preferences in the alternate client.")?;
    let mut panel = PANEL.lock().unwrap_or_else(|e| e.into_inner());
    let layout = panel.layout.clone().ok_or("The workspace has no Preferences screen.")?;
    let focus = focus.map(|id| layout.position(id).ok_or("Unknown setting.")).transpose()?;
    if let Some(window) = panel.window.as_ref().filter(|w| w.is_open()) {
        if let Some(index) = focus {
            window.messenger().send(Event::Select(layout.entries[index].setting.id));
        }
        windows::raise_panel(window);
        return Ok(());
    }
    remember_opening_values()?;
    panel.window = Some(crate::ui::open_tool_window(options(&layout), move |cx| Panel::new(layout, focus, cx)));
    Ok(())
}

pub(super) fn refresh() {
    if let Some(panel) = PANEL.lock().unwrap_or_else(|e| e.into_inner()).window.as_ref() {
        panel.messenger().send(Event::Changed);
    }
}

enum Event {
    Layout(Arc<Layout>),
    Changed,
    Select(&'static str),
    Theme(Option<PathBuf>),
    Review(Result<Box<otalk::ThemeImport>, String>),
    Accept(Box<otalk::ThemeImport>),
    Imported(Result<Value, String>),
    Finished(&'static str, Option<&'static str>, Result<Value, String>),
}

#[derive(Clone, Copy)]
enum Scope {
    Setting,
    Group,
    All,
}

impl Scope {
    fn targets(self, layout: &Layout, index: usize) -> &[Entry] {
        match self {
            Self::Setting => std::slice::from_ref(&layout.entries[index]),
            Self::Group => layout.group(index),
            Self::All => &layout.entries,
        }
    }

    fn enabled(self, layout: &Layout, index: usize, model: &SettingsModel) -> (bool, bool) {
        let mut rows = self.targets(layout, index).iter().map(|e| e.setting).filter(|s| otalk::supported(s.id));
        let sockets = if rows.clone().any(|s| s.id == agents::SOCKET) && rows.clone().any(|s| s.id == agents::AGENT) { model.socket_buttons(None) } else { (false, false) };
        (sockets.0 || rows.clone().any(|s| !model.at_default(s)), sockets.1 || rows.any(|s| model.changed(s.id)))
    }

    fn edit(self, layout: &Layout, index: usize, revert: bool) -> Edit {
        // Keep related values such as the SSH agent and its socket in
        // one reset when the book includes the entire native group.
        let scopes = match self {
            Self::Setting => vec![layout.entries[index].setting.id],
            Self::All => vec!["all"],
            Self::Group => {
                let selected = layout.group(index);
                let mut keys = Vec::new();
                for s in selected.iter().map(|e| e.setting).filter(|s| otalk::supported(s.id)) {
                    if !keys.contains(&s.group) {
                        let whole = SETTINGS.iter().filter(|t| t.group == s.group).all(|t| selected.iter().any(|e| e.setting.id == t.id));
                        keys.push(if whole { s.group } else { s.id });
                    }
                }
                keys
            }
        };
        Box::new(move |model| {
            let mut changed = false;
            for scope in scopes {
                let effects = if revert { model.revert(scope)? } else { model.defaults(scope)? };
                changed |= !effects.is_empty();
            }
            Ok((if changed { Effect::All } else { Effect::None }, Value::Null))
        })
    }
}

const DEVELOPER: &str = "client.setting.developer.mode.enabled";
const EXPERIMENTS: &str = "client.setting.developer.experimental.";
const NEEDS_DEVELOPER: &str = "Turn on Developer mode to see experimental settings.";

fn motion_paused(id: &str) -> bool {
    olo_kit::reduce_motion()
        && matches!(
            id,
            "client.setting.interface.animation.style"
                | "client.setting.interface.active_panes.active_border_animation"
                | "client.setting.terminal.cursor.shaders"
                | "client.setting.terminal.cursor.shader"
                | "client.setting.terminal.selection.play_animation_on_copy"
                | "client.setting.terminal.resizing.smooth"
        )
}

struct Panel {
    developer: bool,
    restricted: bool,
    layout: Arc<Layout>,
    section: Option<usize>,
    index: Index,
    history: History,
    search: Child<TextField>,
    field: Child<TextField>,
    list: ListModel,
    rows: Vec<usize>,
    selected: Option<usize>,
    scope: Scope,
    socket_for: Option<&'static str>,
    importing: Option<&'static str>,
    import_problem: Option<String>,
    draft: Option<String>,
    problem: Option<String>,
}

fn choice_label(token: &str) -> olo_kit::SharedString {
    if let Some(name) = agents::label(token) {
        return name.into();
    }
    of_text(&token.replace('_', " "))
}

const CHANNELS: [(&str, &str); 4] = [("tabs", "Tabs"), ("dock_badge", "Deskbar"), ("notifications", "Notifications"), ("sound", "Sound")];

// Slider steps use f32. Round away the extra digits in values such as
// 0.649999976 before showing the same reading in the list and editor.
fn number_text(n: f64) -> String {
    if n.fract() == 0. {
        return style::fixed(n, 0);
    }
    let mut text = style::fixed(n, 6);
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with(style::decimal_mark()) {
        text.pop();
    }
    text
}

fn summary(s: &Setting, value: &Value) -> String {
    if !otalk::supported(s.id) {
        return olo_kit::words::tr("Unavailable").to_owned();
    }
    match value {
        Value::Number(n) => number_text(n.as_f64().unwrap_or_default()),
        Value::Bool(b) => olo_kit::words::tr(if *b { "On" } else { "Off" }).to_owned(),
        Value::String(s) if s.is_empty() => olo_kit::words::tr("Default").to_owned(),
        Value::String(token) if matches!(s.kind, Kind::Choice(..)) => choice_label(token).to_string(),
        Value::String(text) => text.clone(),
        Value::Object(_) => CHANNELS.into_iter().filter(|(key, _)| value[*key] == true).map(|(_, label)| olo_kit::words::tr(label)).collect::<Vec<_>>().join(", "),
        _ => value.to_string(),
    }
}

fn theme_edit(import: otalk::ThemeImport) -> Edit {
    Box::new(move |model| {
        let selected = import.apply(model)?;
        Ok((Effect::Palette, json!(selected)))
    })
}

impl Panel {
    fn new(layout: Arc<Layout>, focus: Option<usize>, cx: &mut Cx<Self>) -> Self {
        let search = widgets::text_field(cx, |f| f.name("Find a setting").hint("Find a setting…").max_len(256));
        let field = widgets::text_field(cx, |f| f.name("Value").max_len(8192));
        cx.subscribe(&search, |v: &mut Self, e: &TextFieldEvent, cx: &mut Cx<Self>| match e {
            TextFieldEvent::Changed => v.filter(None, cx),
            TextFieldEvent::Entered if !v.rows.is_empty() => v.list.focus(cx),
            _ => {}
        });
        cx.subscribe(&field, |v: &mut Self, e: &TextFieldEvent, cx: &mut Cx<Self>| match e {
            TextFieldEvent::Changed => {
                v.draft = Some(v.field.read(cx).text().to_owned());
                v.problem = None;
                cx.invalidate();
            }
            TextFieldEvent::Entered => v.accept(cx),
            _ => {}
        });
        let section = layout.initial;
        let mut panel = Self {
            developer: otalk::current().developer_mode(),
            restricted: false,
            index: Index::new(&layout),
            layout,
            section,
            history: History::default(),
            search,
            field,
            list: ListModel::new(false),
            rows: Vec::new(),
            selected: None,
            scope: Scope::Setting,
            socket_for: None,
            importing: None,
            import_problem: None,
            draft: None,
            problem: None,
        };
        panel.filter(focus, cx);
        if focus.is_some() {
            panel.list.focus(cx);
        } else {
            panel.search.focus(cx);
        }
        panel
    }

    fn filter(&mut self, focus: Option<usize>, cx: &mut Cx<Self>) {
        if let Some(index) = focus
            && self.section.is_some()
        {
            self.section = Some(self.layout.entries[index].section);
        }
        self.rows = self.index.matches(&self.layout, self.section, self.search.read(cx).text());
        let developer = otalk::current().developer_mode();
        let changed = std::mem::replace(&mut self.developer, developer) != developer;
        if let Some(index) = focus
            && !self.rows.contains(&index)
            && !changed
            && !self.restricted
        {
            // A rename can remove the destination from an old search.
            // Keep the requested setting, including its current draft.
            self.search.update(cx, |field, cx| field.set_text(String::new(), cx));
            self.rows = self.index.matches(&self.layout, self.section, "");
        }
        self.restricted = false;
        if !self.developer {
            // Filter after ranking. Keep exact IDs and direct links usable even
            // when the caller deliberately opens an experiment by name.
            let query = self.search.read(cx).text().trim();
            let matches = self.rows.len();
            let entries = &self.layout.entries;
            self.rows.retain(|&i| {
                let id = entries[i].setting.id;
                !id.starts_with(EXPERIMENTS) || query.eq_ignore_ascii_case(id) || (!changed && query.is_empty() && focus == Some(i))
            });
            if matches > 0 && self.rows.is_empty() {
                self.restricted = true;
                if let Some(i) = self.layout.position(DEVELOPER)
                    && self.section.is_none_or(|s| s == entries[i].section)
                {
                    self.rows.push(i);
                }
            }
        }
        let row = focus.and_then(|index| self.rows.iter().position(|&i| i == index));
        self.list.let_go();
        self.list.state_mut().selected.clear();
        if !self.rows.is_empty() {
            self.list.select_row(row.unwrap_or(0));
        }
        self.select(cx);
    }

    fn select(&mut self, cx: &mut Cx<Self>) {
        let row = self.list.selected_row();
        let next = row.and_then(|i| self.rows.get(i).copied());
        if self.selected != next {
            self.scope = Scope::Setting;
            // An Undo or a late paste from the old setting must not reach the new one.
            self.field.update(cx, |field, cx| field.clear_secret(cx));
            self.selected = next;
            self.socket_for = None;
            self.problem = None;
            self.import_problem = None;
            self.draft = None;
        }
        if let Some(row) = row {
            self.list.reveal(cx, row);
        }
        self.sync(cx);
    }

    fn select_socket(&mut self, index: usize, cx: &mut Cx<Self>) {
        if index > agents::PROVIDERS.len() || !self.selected.is_some_and(|i| self.layout.entries[i].setting.id == agents::SOCKET) {
            return;
        }
        let next = if index == 0 { None } else { Some(agents::PROVIDERS[index - 1].0) };
        if self.socket_for != next {
            self.field.update(cx, |field, cx| field.clear_secret(cx));
            self.socket_for = next;
            self.problem = None;
            self.draft = None;
            self.sync(cx);
        }
    }

    fn sync(&mut self, cx: &mut Cx<Self>) {
        if let Some(index) = self.selected
            && matches!(self.layout.item(index).editor, Editor::Text | Editor::Palette)
        {
            let model = otalk::current();
            let id = self.layout.entries[index].setting.id;
            let text = match (id, self.socket_for) {
                (agents::SOCKET, Some(key)) => model.provider_socket(key),
                _ => model.text(id),
            };
            let label = of_text(&self.layout.item(index).label);
            let editing = self.draft.is_some();
            self.field.update(cx, |field, cx| {
                field.set_name(label, cx);
                if !editing && field.text() != text {
                    field.set_text(text.to_owned(), cx);
                }
            });
        }
        cx.invalidate();
    }

    fn accept(&mut self, cx: &mut Cx<Self>) {
        if let Some(index) = self.selected {
            let s = self.layout.entries[index].setting;
            if matches!(self.layout.item(index).editor, Editor::Text | Editor::Palette) {
                let value = self.field.read(cx).text().to_owned();
                if let (agents::SOCKET, Some(token)) = (s.id, self.socket_for) {
                    self.submit(s.id, Ok(Box::new(move |model| Ok((model.save_socket(token, &value)?, Value::String(value))))), cx);
                } else {
                    self.send(s.id, json!({"value":value}), cx);
                }
            }
        }
    }

    fn send(&mut self, source: &'static str, args: Value, cx: &mut Cx<Self>) {
        self.submit(source, request(source, args), cx);
    }

    fn submit(&mut self, source: &'static str, edit: Result<Edit, String>, cx: &mut Cx<Self>) {
        let to = cx.messenger();
        let socket_for = self.socket_for;
        self.problem = edit
            .and_then(|edit| {
                enqueue(
                    edit,
                    Box::new(move |result| {
                        to.send(Event::Finished(source, socket_for, result));
                    }),
                )
            })
            .err()
            .map(|error| olo_kit::words::of_said(&error));
        cx.invalidate();
    }

    fn choose_theme(&mut self, cx: &mut Cx<Self>) {
        let Some(index) = self.selected else { return };
        let Some(home) = crate::hub::local_home() else {
            self.import_problem = Some(olo_kit::words::tr("Rex couldn’t find your home folder.").into());
            cx.invalidate();
            return;
        };
        self.importing = Some(self.layout.entries[index].setting.id);
        let target = cx.messenger();
        let prompt = olo_kit::words::tr("Choose a Ghostty or iTerm2 theme. Rex uses its background to pick the light or dark palette.");
        file_panel::show("Import Theme…", FilePanel::open(home).message(prompt), move |answer| {
            target.send(Event::Theme(match answer.result {
                PanelResult::Chosen(path) => Some(path),
                PanelResult::Cancelled | PanelResult::Several(_) => None,
            }));
        });
        cx.invalidate();
    }

    fn editor(&self, model: &SettingsModel, index: usize, value: &Value, cx: &mut Cx<Self>) -> Element {
        let s = self.layout.entries[index].setting;
        let item = self.layout.item(index);
        let label = of_text(&item.label);
        let row = div().flex().items_center().flex_shrink_0().min_w_0().gap(px(m::TIGHT));
        if !otalk::supported(s.id) {
            return row.child(StringView::new("Unavailable on this desktop.").dim(true));
        }
        let id = s.id;
        match item.editor {
            Editor::Switch => row.child(CheckBox::new(label, value == true).on_toggle(cx.listener(move |v: &mut Self, on: &bool, cx| v.send(id, json!({"value":on}), cx)))),
            Editor::Choice => {
                let options = model.choices_for(s);
                let labels = options.iter().map(|s| choice_label(s)).collect();
                let selected = options.iter().position(|o| value == *o).unwrap_or(0);
                row.child(MenuField::new(id, labels, selected).name(label).on_change(cx.listener(move |v: &mut Self, index: &usize, cx| {
                    if let Some(choice) = options.get(*index) {
                        v.send(id, json!({"value":choice}), cx);
                    }
                })))
            }
            Editor::Slider | Editor::TabIcons => {
                let Kind::Number(_, min, max, step) = s.kind else { unreachable!("validated slider") };
                let n = value.as_f64().unwrap_or_default();
                let reading = number_text(n);
                let slider = Slider::new(id, n as f32, min as f32..=max as f32)
                    .name(label)
                    .step(step as f32)
                    .external_value_text(reading.clone())
                    .on_change(cx.listener(move |v: &mut Self, n: &f32, cx| v.send(id, json!({"value":n}), cx)));
                row.child(div().flex_1().child(slider)).child(StringView::new(reading))
            }
            Editor::Text | Editor::Palette => {
                let mut row = row;
                if id == agents::SOCKET {
                    let mut names = vec![of_text("Custom")];
                    names.extend(agents::PROVIDERS.iter().map(|&(_, name)| olo_kit::SharedString::from(name)));
                    let selected = agents::PROVIDERS.iter().position(|&(token, _)| Some(token) == self.socket_for).map_or(0, |i| i + 1);
                    let picker = MenuField::new("socket-for", names, selected).name("Socket for").on_change(cx.listener(|v: &mut Self, i: &usize, cx| v.select_socket(*i, cx)));
                    row = row.child(picker);
                }
                row = row
                    .child(div().min_w_0().flex_1().child(TextControl::new(cx, &self.field).error(self.problem.is_some())))
                    .child(Button::new("Apply").enabled(self.draft.is_some()).on_click(cx.listener(|v: &mut Self, _, cx| v.accept(cx))));
                if item.editor == Editor::Palette {
                    row = row.child(Button::new("Import Theme…").enabled(self.importing.is_none()).on_click(cx.listener(|v: &mut Self, _, cx| v.choose_theme(cx))));
                }
                row
            }
            Editor::Channels => {
                let mut row = row.flex_wrap();
                for (key, title) in CHANNELS {
                    row = row.child(CheckBox::new(title, value[key] == true).id(format!("{id}-{key}")).on_toggle(cx.listener(move |v: &mut Self, on: &bool, cx| v.send(id, json!({(key):on}), cx))));
                }
                let sounds = otalk::SOUNDS;
                let labels = sounds.iter().map(|s| choice_label(s)).collect();
                let selected = sounds.iter().position(|sound| value["sound_name"] == *sound).unwrap_or(0);
                row.child(MenuField::new(format!("{id}.sound"), labels, selected).name("Alert sound").on_change(cx.listener(move |v: &mut Self, index: &usize, cx| {
                    if let Some(sound) = sounds.get(*index) {
                        v.send(id, json!({"sound_name":sound}), cx);
                    }
                })))
                .child(Button::new("Play").on_click(move |_, _| {
                    let model = otalk::current();
                    let (name, volume) = model.preview_cue(model.value(id)["sound_name"].as_str());
                    if let Some(app) = APP.get() {
                        app.lock().unwrap_or_else(|e| e.into_inner()).attention.preview_sound(name, volume);
                    } else {
                        olo_kit::notify::Notifier::with_events("Olo Rex Client", "olo-rex", |_| {}).play_cue(name, volume);
                    }
                }))
            }
        }
    }
}

impl View for Panel {
    type Message = Event;

    fn message(&mut self, msg: Event, cx: &mut Cx<Self>) {
        match msg {
            Event::Layout(layout) => {
                let focused = self.selected.and_then(|i| layout.position(self.layout.entries[i].setting.id));
                self.section = self.section.and_then(|old| layout.source.sections.iter().position(|s| s.id == self.layout.source.sections[old].id));
                self.selected = focused;
                self.scope = Scope::Setting;
                self.index = Index::new(&layout);
                self.layout = layout;
                cx.set_window_title(of_text(&self.layout.source.title));
                self.filter(focused, cx);
            }
            Event::Theme(None) => {
                self.importing = None;
                cx.invalidate();
            }
            Event::Theme(Some(path)) => {
                cx.work(move || otalk::current().review_import(&path).map(Box::new), Event::Review);
            }
            Event::Review(Err(error)) => self.message(Event::Imported(Err(error)), cx),
            Event::Review(Ok(import)) => {
                if let Some(question) = import.confirmation() {
                    let target = cx.messenger();
                    widgets::alert::open_protected_alert_over(cx.window_id(), "Import Theme…", "warning", &question, &["Keep Both", "Cancel"], move |choice| {
                        target.send(if choice == Some(0) { Event::Accept(import.clone()) } else { Event::Theme(None) });
                    });
                } else {
                    self.message(Event::Accept(import), cx);
                }
            }
            Event::Accept(import) => {
                let target = cx.messenger();
                if let Err(error) = enqueue(
                    theme_edit(*import),
                    Box::new(move |result| {
                        target.send(Event::Imported(result));
                    }),
                ) {
                    self.message(Event::Imported(Err(error)), cx);
                }
            }
            Event::Imported(result) => {
                let source = self.importing.take();
                // The file may finish loading after a new edit or a change of row.
                if self.selected.is_some_and(|i| source == Some(self.layout.entries[i].setting.id)) {
                    self.import_problem = result.as_ref().err().map(|error| olo_kit::words::of_said(error));
                    if self.draft.is_none()
                        && self.problem.is_none()
                        && let Ok(Value::String(id)) = result
                        && let Some(index) = self.layout.position(&id)
                    {
                        self.message(Event::Select(self.layout.entries[index].setting.id), cx);
                        return;
                    }
                }
                self.sync(cx);
            }
            Event::Select(id) => {
                let Some(index) = self.layout.position(id) else { return };
                self.visit(self.section, Some(index), cx);
            }
            Event::Finished(id, socket_for, result) if self.socket_for == socket_for && self.selected.is_some_and(|i| self.layout.entries[i].setting.id == id) => {
                match result {
                    Ok(value) if value.is_null() || value.as_str() == self.draft.as_deref() => self.draft = None,
                    Ok(_) => {}
                    Err(error) => self.problem = Some(olo_kit::words::of_said(&error)),
                }
                self.sync(cx);
            }
            // The new editor can already contain text before its Changed
            // event arrives. A reply for the old editor must leave it alone.
            Event::Finished(..) => {}
            Event::Changed if self.developer != otalk::current().developer_mode() => self.filter(self.selected, cx),
            _ => self.sync(cx),
        }
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "close" => cx.request_close(),
            "find" => self.search.focus(cx),
            "back" => self.step(true, cx),
            "forward" => self.step(false, cx),
            _ => return false,
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        if self.index.stale() {
            self.index = Index::new(&self.layout);
            cx.set_window_title(of_text(&self.layout.source.title));
            self.filter(self.selected, cx);
        }
        const DETAILS: f32 = 320.;
        let height = f32::from(cx.viewport_size().height);
        let compact = height < DETAILS;
        let pad = if compact { m::TIGHT } else { m::WINDOW_INSET };
        let inside = f32::from(cx.viewport_size().width) - 2. * pad;
        let width = (inside - widgets::SCROLL_BAR - m::TIGHT).max(1.);
        let model = otalk::current();
        if let Some(row) = self.list.selected_row() {
            self.list.keep_in_sight(row);
        }
        let values = model.clone();
        let columns = if self.section.is_none() && !self.search.read(cx).text().is_empty() && width >= 480. {
            vec![Column::new("Setting", width * 0.5).no_sort(), Column::new("Value", width * 0.3).no_sort(), Column::new("Section", width * 0.2).no_sort()]
        } else {
            vec![Column::new("Setting", width * 0.6).no_sort(), Column::new("Value", width * 0.4).no_sort()]
        };
        let list = ColumnListView::new(cx, "rex-preferences", &self.list, columns, self.rows.len(), move |v: &Self, cell, g| {
            if let Some(&i) = v.rows.get(cell.row) {
                let setting = v.layout.entries[i].setting;
                match cell.column {
                    0 => cell.text(g, of_text(&v.layout.item(i).label)),
                    1 => cell.text(g, summary(setting, &values.read(setting.id).unwrap())),
                    _ => cell.text(g, of_text(&v.layout.section(i).title)),
                }
            }
        })
        .empty_text(if self.restricted { NEEDS_DEVELOPER } else { "No matching settings." })
        .on_select(cx.listener(|v: &mut Self, _, cx| v.select(cx)))
        .on_open(cx.listener(|v: &mut Self, _, cx| {
            if let Some(index) = v.selected {
                if !v.search.read(cx).text().is_empty() {
                    // Opening a result shows its page without changing a value.
                    v.visit(Some(v.layout.entries[index].section), Some(index), cx);
                    return;
                }
                let s = v.layout.entries[index].setting;
                if otalk::supported(s.id) {
                    match v.layout.item(index).editor {
                        Editor::Switch | Editor::Choice => v.send(s.id, json!({}), cx),
                        Editor::Text | Editor::Palette => v.field.focus(cx),
                        _ => {}
                    }
                }
            }
        }));
        let list = if compact { list.no_header() } else { list };
        let gap = if compact { m::TIGHT } else { m::STACK };
        let mut panel =
            div().size_full().flex().flex_col().p(px(pad)).gap(px(gap)).capture_key_down(cx.listener(Self::navigation_key)).child(self.toolbar(cx)).child(div().flex_1().min_h_0().child(list));
        if let Some(index) = self.selected {
            let s = self.layout.entries[index].setting;
            let group = of_text(&self.layout.section(index).title);
            let value = model.read(s.id).unwrap();
            let paused = !self.restricted && motion_paused(s.id);
            if !compact {
                let item = self.layout.item(index);
                let path = if self.layout.section(index).category.is_empty() { group.to_string() } else { format!("{} / {}", of_text(&self.layout.section(index).category), group) };
                panel = panel.child(StringView::new(format!("{} / {}", path, of_text(&item.label))).bold(true).cut(true));
                if self.restricted || !item.detail.is_empty() && !paused {
                    let hint = if self.restricted { StringView::new(NEEDS_DEVELOPER) } else { StringView::new(of_text(&item.detail)) }.dim(true);
                    // Keep short hints on their usual baseline. A tall panel
                    // can spare another line without crowding the list.
                    let wrap = height >= DETAILS + m::CONTROL_HEIGHT && hint.lines_at(inside) > 1;
                    panel = panel.child(if wrap { hint.lines(2) } else { hint.cut(true) });
                }
            }
            if paused {
                let hint = StringView::new("Reduce motion is on in Appearance.").dim(true);
                panel = panel.child(if hint.lines_at(inside) > 1 { hint.lines(2) } else { hint.cut(true) });
            }
            panel = panel.child(self.editor(&model, index, &value, cx));
            if self.layout.item(index).editor == Editor::TabIcons {
                panel = panel.child(appearance::tab_preview(&model));
            }
            if let Some(problem) = self.problem.as_ref().or(self.import_problem.as_ref()) {
                panel = panel.child(widgets::inline_error(problem.clone()));
            }
            let scope = MenuField::new("reset-scope", vec!["Setting".into(), group, "All".into()], self.scope as usize).name("Scope").on_change(cx.listener(|v: &mut Self, index: &usize, cx| {
                v.scope = [Scope::Setting, Scope::Group, Scope::All][*index];
                cx.invalidate();
            }));
            let mut buttons = div().flex().flex_wrap().flex_shrink_0().items_center().gap(px(m::TIGHT)).child(scope);
            // Apply finishes the draft. Keep the reset controls in a separate section.
            if matches!(self.layout.item(index).editor, Editor::Text | Editor::Palette) {
                buttons = buttons.mt(px(m::SECTION - gap));
            }
            let socket_for = self.socket_for.filter(|_| matches!(self.scope, Scope::Setting) && s.id == agents::SOCKET);
            let (defaults, revert) = match socket_for {
                Some(_) => model.socket_buttons(socket_for),
                None => self.scope.enabled(&self.layout, index, &model),
            };
            for (label, reset, enabled) in [("Defaults", false, defaults), ("Revert", true, revert)] {
                buttons = buttons.child(Button::new(label).enabled(enabled).on_click(cx.listener(move |v: &mut Self, _, cx| {
                    if let Some(i) = v.selected
                        && v.layout.entries[i].setting.id == s.id
                    {
                        let edit: Edit = match socket_for {
                            Some(token) => Box::new(move |model| Ok((model.reset_socket(token, reset)?, Value::Null))),
                            None => v.scope.edit(&v.layout, i, reset),
                        };
                        v.submit(s.id, Ok(edit), cx);
                    }
                })));
            }
            let destination = match s.id {
                "client.setting.interface.launch.show_window" => Some(("Quick Terminal…", "quick-open")),
                "client.setting.themes.light.palette" => Some(("Edit Colors…", "theme-editor:light")),
                "client.setting.themes.dark.palette" => Some(("Edit Colors…", "theme-editor:dark")),
                _ => None,
            };
            if let Some((caption, request)) = destination {
                buttons = buttons.child(Button::new(caption).enabled(self.draft.is_none() && workspace().is_some()).on_click(cx.listener(move |v: &mut Self, _, cx| {
                    if v.draft.is_none()
                        && v.selected == Some(index)
                        && v.layout.entries[index].setting.id == s.id
                        && let Some(window) = workspace()
                    {
                        window.update(move |_, cx| {
                            cx.activate_window();
                            cx.emit(request.to_owned());
                        });
                        cx.request_close();
                    }
                })));
            }
            if model.developer_mode() && s.id == DEVELOPER {
                buttons = buttons.child(Button::new("Diagnostics…").enabled(workspace().is_some()).on_click(|_, _| {
                    if let Some(window) = workspace() {
                        window.messenger().send(WinMsg::Command("client.diagnostics".into()));
                    }
                }));
            }
            panel = panel.child(buttons);
        }
        panel
    }
}
