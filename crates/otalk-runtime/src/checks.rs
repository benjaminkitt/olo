//! The check machine suspends at each simulated input. Inputs reach the same
//! callback table and event handlers that the window worker uses.

mod date_picker;
mod text_history;

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use otalk_lang::{Program, bindings::CheckOperation as Step, library::library, types::Type};
use serde_json::{Value as J, json};

use crate::{
    Node, Runtime, View,
    runtime::init,
    text,
    value::Value,
    view::toggle_matrix,
    vm::{Flow, Machine, Res, Vm, stop},
};

#[derive(Default)]
pub struct Record {
    pub sounds: i64,
    pub clipboard: Value,
    pub notices: Vec<String>,
    pub offers: Vec<String>,
}

#[derive(Default)]
pub struct Sandbox {
    pub files: BTreeMap<String, String>,
    pub selected: Vec<String>,
}

#[derive(Clone, Copy)]
enum Lookup {
    Key,
    Name,
    Value,
}

impl Lookup {
    fn select<I: Iterator>(self, position: usize, find: impl Fn(Lookup) -> I) -> Option<I::Item> {
        match self {
            Self::Name => named_first(find).nth(position),
            _ => find(self).nth(position),
        }
    }

    fn matches(self, node: &Node, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        match self {
            Self::Key => node.key == name,
            // Two buttons can have the same caption and different accessible names.
            Self::Name => {
                node.key == name
                    || node.label() == name
                    || match node.kind.as_str() {
                        "Button" | "Check" | "Switch" | "CommandMenu" => node.props.get("label").and_then(J::as_str) == Some(name),
                        "Text" if node.callbacks.contains_key("press") || node.callbacks.contains_key("double_press") => node.props.get("content").and_then(J::as_str) == Some(name),
                        _ => false,
                    }
            }
            Self::Value => node.text() == name,
        }
    }
}

// Older checks can refer to a control by its current value. Try that
// only if no control of the requested kind has the given name or ID.
fn named_first<I: Iterator>(find: impl Fn(Lookup) -> I) -> impl Iterator<Item = I::Item> {
    let mut named = find(Lookup::Name).peekable();
    if named.peek().is_some() { named } else { find(Lookup::Value).peekable() }
}

fn visible(vm: &Vm) -> impl Iterator<Item = &Node> {
    vm.screen.visible_nodes()
}

fn visible_with<'a, C: Copy>(view: &'a View, initial: C, descend: impl FnMut(C, &'a Node) -> C) -> impl Iterator<Item = (&'a Node, C)> {
    walk_with(view, initial, false, descend)
}

fn walk_with<'a, C: Copy>(view: &'a View, initial: C, focus_requests: bool, mut descend: impl FnMut(C, &'a Node) -> C) -> impl Iterator<Item = (&'a Node, C)> {
    let mut stack: Vec<_> = view.nodes.iter().rev().map(|n| (n, initial)).collect();
    std::iter::from_fn(move || {
        while let Some((n, parent)) = stack.pop() {
            let hidden = n.props.get("hidden") == Some(&J::Bool(true));
            if (hidden && !focus_requests) || n.props.get("away") == Some(&J::Bool(true)) {
                continue;
            }
            let context = descend(parent, n);
            stack.extend(n.children.iter().rev().map(|child| (child, context)));
            // Hidden native fields can own shortcuts. Only the focus update
            // sees their requests. Lookups and Tab still skip the whole subtree.
            if hidden && !n.is_input() {
                continue;
            }
            return Some((n, context));
        }
        None
    })
}

// Generated cells and items send their picks to the containing control.
#[derive(Clone, Copy)]
enum Hit<'a> {
    Cell { pick: u64, row: i64, column: i64 },
    Item(&'a Node),
    Stepper(&'a Node),
    Readout,
    Menu(&'a Node),
    Toggle { row: usize, column: usize },
}

fn hit<'a>(parent: Option<Hit<'a>>, n: &'a Node) -> Option<Hit<'a>> {
    if n.keyboard_list() || (n.kind == "Breakdown" && (n.callbacks.contains_key("select") || n.callbacks.contains_key("select_key"))) {
        return Some(Hit::Item(n));
    }
    if n.kind == "Stepper" {
        return Some(Hit::Stepper(n));
    }
    if n.readout_entry().is_some() {
        return Some(Hit::Readout);
    }
    if matches!(n.kind.as_str(), "Commands" | "CommandMenu" | "TabBar") {
        return Some(Hit::Menu(n));
    }
    if n.kind == "DataTable" {
        return Some(Hit::Cell { pick: *n.callbacks.get("pick")?, row: -1, column: -1 });
    }
    if let Some(Hit::Menu(menu)) = parent {
        // A tab bar can also contain ordinary buttons, such as Close.
        return n.menu_button(menu).then_some(Hit::Menu(menu));
    }
    let Some(Hit::Cell { pick, mut row, mut column }) = parent else { return parent };
    match n.kind.as_str() {
        "Row" => row = n.props.get("row")?.as_i64()?,
        "Column" => column = n.props.get("column")?.as_i64()?,
        _ => {}
    }
    Some(Hit::Cell { pick, row, column })
}

// Some controls keep their options in one property. Grouped Breakdown
// lists already publish their rows as individual controls.
fn options(n: &Node) -> &[J] {
    let key = match n.kind.as_str() {
        "ActivityBrowser" => "sections",
        "MonitorModel" if n.children.iter().any(|child| child.kind == "MonitorNavigation" && child.props.get("hidden") != Some(&J::Bool(true)) && child.props.get("away") != Some(&J::Bool(true))) => {
            "sections"
        }
        "Breakdown" if n.children.is_empty() => "labels",
        "Choices" => "options",
        _ => return &[],
    };
    n.props.get(key).and_then(J::as_array).map_or(&[], Vec::as_slice)
}

fn matching_labels<'a>(labels: &'a [J], name: &'a str) -> impl Iterator<Item = usize> + 'a {
    labels.iter().enumerate().filter_map(move |(i, label)| (label.as_str() == Some(name)).then_some(i))
}

// The kit paints this label in the well. The control can have its own
// value, such as the number of matches in a filtered table.
fn empty_label(node: &Node) -> Option<&str> {
    let text = node.props.get("empty").and_then(J::as_str).unwrap_or_default();
    match node.kind.as_str() {
        "DataTable" if node.props.get("rows").and_then(J::as_u64) == Some(0) => Some(if text.is_empty() { "No matches" } else { text }),
        "Breakdown" if node.props.contains_key("sum") && node.children.is_empty() => Some(if text.trim().is_empty() { "No items" } else { text }),
        _ => None,
    }
}

/// Read a previously rendered view, including inside a collection predicate.
pub(crate) fn observe(vm: &mut Vm, name: Step, first: &str) -> Res {
    match name {
        Step::ScreenHas => Ok(Value::bool(visible(vm).any(|n| {
            Lookup::Name.matches(n, first)
                || Lookup::Value.matches(n, first)
                || empty_label(n) == Some(first)
                || matching_labels(options(n), first).next().is_some()
                || (n.kind == "ToggleMatrix" && toggle_matrix::matches(n, first).next().is_some())
        }))),
        Step::ScreenEnabled => Ok(Value::bool(vm.screen.click_target(Lookup::Name, first, 0, "press").is_some())),
        Step::ScreenCount => Ok(Value::int(
            visible(vm)
                .map(|n| {
                    usize::from(Lookup::Name.matches(n, first) || empty_label(n) == Some(first))
                        + matching_labels(options(n), first).count()
                        + if n.kind == "ToggleMatrix" { toggle_matrix::matches(n, first).count() } else { 0 }
                })
                .sum::<usize>() as i64,
        )),
        Step::ScreenValue | Step::ScreenText | Step::ScreenNumber => {
            let hits = |by: Lookup| {
                visible(vm).filter_map(move |n| {
                    if by.matches(n, first) {
                        Some((n, n.text(), n.props.contains_key("name")))
                    } else if n.kind == "ToggleMatrix" && matches!(by, Lookup::Name) {
                        toggle_matrix::matches(n, first).next().map(|(text, _)| (n, text, true))
                    } else {
                        None
                    }
                })
            };
            let text = named_first(hits)
                .max_by_key(|(_, _, named)| *named)
                .filter(|(n, _, _)| n.props.get("secret") != Some(&J::Bool(true)))
                .map(|(_, text, _)| text)
                .or_else(|| visible(vm).filter_map(empty_label).find(|label| *label == first));
            Ok(match name {
                Step::ScreenValue => text.map_or(Value::None, Value::text),
                Step::ScreenNumber => text.and_then(text::first_num).map_or(Value::None, Value::num),
                _ => Value::text(text.unwrap_or_default()),
            })
        }
        Step::ScreenChecked => {
            let hits = |by: Lookup| {
                visible(vm).filter_map(move |node| {
                    let named = by.matches(node, first);
                    let option = matches!(by, Lookup::Name) && matching_labels(options(node), first).next().is_some();
                    let matrix = if node.kind == "ToggleMatrix" && matches!(by, Lookup::Name) { toggle_matrix::matches(node, first).map(|(_, on)| on).reduce(|a, b| a || b) } else { None };
                    (named || option || matrix.is_some()).then_some((node, named, option, matrix.unwrap_or(false)))
                })
            };
            let checked = named_first(hits).any(|(n, named, option, toggle)| {
                if toggle {
                    return true;
                }
                if matches!(n.kind.as_str(), "ActivityBrowser" | "MonitorModel") {
                    return option && n.props.get("section").and_then(J::as_str) == Some(first);
                }
                let selected = n.props.get(if n.kind == "Breakdown" { "selected" } else { "chosen" }).and_then(J::as_u64);
                (named && (n.props.get("on") == Some(&J::Bool(true)) || n.props.get("selected") == Some(&J::Bool(true))))
                    || selected.and_then(|i| options(n).get(i as usize)).and_then(J::as_str) == Some(first)
            });
            Ok(Value::bool(checked))
        }
        Step::ScreenNames => {
            let role = |kind: &str| first.is_empty() || kind.eq_ignore_ascii_case(first);
            let mut names = Vec::new();
            let view = vm.screen.clone();
            for n in view.visible_nodes() {
                if (role(&n.kind) || n.props.get("role").and_then(J::as_str) == Some(first)) && !n.label().is_empty() {
                    names.push(Value::text(n.label()));
                }
                // A resource tile normally takes its visible heading from
                // its source. Keep an explicit caption when the app gave one.
                if n.kind == "ResourceTile"
                    && role("ResourceTile")
                    && n.label().is_empty()
                    && let Some(source) = n.props.get("source").and_then(J::as_str).filter(|s| !s.is_empty())
                {
                    vm.items(names.len() + 1)?;
                    vm.charge(40 + source.len())?;
                    names.push(Value::text(source));
                }
                if n.kind == "ToggleMatrix" {
                    toggle_matrix::names(vm, n, first, &mut names)?;
                }
                // Only the app's declared options belong to the check.
                // The protected view owns the selection and any grants.
                if n.kind == "VaultLink" && role("VaultLink") {
                    let edge = n.props.get("position").and_then(J::as_str).unwrap_or("bottom");
                    vm.items(names.len() + 1)?;
                    vm.charge(40 + edge.len())?;
                    names.push(Value::text(edge));
                }
                if n.kind == "VaultAction"
                    && role("VaultAction")
                    && let Some(action) = n.props.get("action").and_then(J::as_str)
                {
                    vm.items(names.len() + 1)?;
                    vm.charge(40 + action.len())?;
                    names.push(Value::text(action));
                }
                if n.kind == "VaultNavigation" && role("VaultPage") {
                    let pages = n.props.get("pages").and_then(J::as_array).map(Vec::as_slice).unwrap_or_default();
                    vm.items(names.len() + pages.len())?;
                    vm.spend(pages.len())?;
                    for page in pages.iter().filter_map(J::as_str) {
                        vm.charge(40 + page.len())?;
                        names.push(Value::text(page));
                    }
                }
                if n.kind == "VaultLifetime" && role("VaultDuration") {
                    let minutes = n.props.get("minutes").and_then(J::as_array).map(Vec::as_slice).unwrap_or_default();
                    let options = ["custom", "always"].into_iter().filter(|&flag| n.props.get(flag) == Some(&J::Bool(true)));
                    let count = minutes.len() + options.clone().count();
                    vm.items(names.len() + count)?;
                    vm.spend(count)?;
                    vm.charge(60 * count)?;
                    names.extend(minutes.iter().filter_map(J::as_u64).map(|n| Value::text(n.to_string())));
                    names.extend(options.map(Value::text));
                }
                // Flat lists, section menus and choices expose their entries
                // as labels on a single node. Use the same order as click.
                if role(if n.kind == "Choices" { "Option" } else { "ListItem" }) {
                    let labels = options(n);
                    if !labels.is_empty() {
                        vm.items(names.len() + labels.len())?;
                        vm.spend(labels.len())?;
                        for text in labels.iter().filter_map(J::as_str).filter(|s| !s.is_empty()) {
                            vm.charge(40 + text.len())?;
                            names.push(Value::text(text));
                        }
                    }
                }
                if role("Label")
                    && let Some(label) = empty_label(n)
                {
                    names.push(Value::text(label));
                }
            }
            Ok(Value::list(names))
        }
        _ => stop("The check requested an unknown screen property."),
    }
}

impl Runtime {
    pub fn run_check(&mut self, index: usize) -> Res<()> {
        if !self.vm.host.isolated() || self.opened {
            return stop("A check needs a fresh isolated runtime.");
        }
        let Some(check) = self.vm.program.checks.get(index) else { return stop("That check does not exist.") };
        let mut m = Machine::for_check();
        self.vm.enter(&mut m, check.body, []);
        self.checking = true;
        self.vm.steps = self.vm.limits.steps;
        self.vm.made = 0;
        self.vm.record = Some(Record::default());
        let outcome = self.evaluate(&mut m);
        self.vm.record = None;
        self.focus.counts.clear();
        self.focus.steps.clear();
        self.focus.lists.clear();
        self.focus.matrices.clear();
        self.focus.dates.clear();
        self.focus.edits = text_history::History::default();
        self.checking = false;
        self.cancel_tasks();
        outcome.map_err(|mut e| {
            if e.at == Default::default() {
                e.at = m.at(&self.vm.program);
            }
            e
        })
    }

    fn refresh_check(&mut self) -> Res<()> {
        loop {
            self.render_shared(self.vm.size.0, self.vm.size.1, |_, _| Ok(()))?;
            let Some((key, rows)) = self.focus.next_slice(&self.vm.screen) else { break };
            self.set_visible(&key, rows, 0..1);
        }
        let date_bytes: usize = self.focus.dates.values().filter_map(date_picker::DateEntry::invalid).map(str::len).sum();
        if self.focus.counts.is_empty() && date_bytes == 0 {
            self.focus.update(&self.vm.screen);
        } else {
            self.vm.charge(date_bytes + self.focus.counts.values().map(|draft| draft.text.len()).sum::<usize>())?;
            self.focus.replay(std::sync::Arc::make_mut(&mut self.vm.screen));
        }
        self.vm.refresh = false;
        Ok(())
    }

    fn evaluate(&mut self, m: &mut Machine) -> Res<()> {
        loop {
            match self.turn("check", |vm| vm.run(m, 0))? {
                Flow::Refresh => {
                    self.open()?;
                    self.advance(0)?;
                    self.refresh_check()?;
                }
                Flow::Done => return Ok(()),
                Flow::Wait(id, args) => {
                    let op = &library().entries[id as usize];
                    let Some(name) = op.check else { return stop("A check cannot await that task.") };
                    self.vm.note(format!("{} at byte {}", name.name(), m.at(&self.vm.program).start))?;
                    if !matches!(name, Step::SetTime | Step::Resize | Step::Dark | Step::PutFile | Step::ChooseNext | Step::ClipboardFill | Step::Note) {
                        self.open()?;
                        self.advance(0)?;
                    }
                    if self.vm.refresh && (matches!(name, Step::Click | Step::DoubleClick | Step::Fill | Step::Type | Step::Press | Step::Hold) || name.name().starts_with("screen.")) {
                        self.refresh_check()?;
                    }
                    let result = self.operation(name, &args)?;
                    if op.result != Type::Nothing {
                        self.vm.native_result(&result)?;
                        m.stack.push(result);
                    } else {
                        self.vm.refresh = true;
                    }
                }
            }
        }
    }

    fn operation(&mut self, name: Step, args: &[Value]) -> Res {
        let first = args.first().map_or("", Value::as_str);
        let second = args.get(1).map_or("", Value::as_str);
        let paths = || args[0].as_list().iter().map(|v| v.as_str().to_string()).collect::<Vec<_>>();
        let rec = || self.vm.record.as_ref().expect("isolated check");
        match name {
            Step::SetTime => self.set_clock(args[0].as_int()),
            Step::Resize => self.vm.size = (args[0].as_num(), args[1].as_num()),
            Step::Wait => self.advance(args[0].as_int())?,
            Step::AboutApp => self.event("about", &[])?,
            Step::Leave => {
                self.focus.finish_count();
                self.event("blur", &[])?;
            }
            Step::ComeBack => self.event("focus", &[])?,
            Step::Dark => self.vm.dark = args[0].as_bool(),
            Step::Note => {}
            Step::Restart => {
                self.event("close", &[])?;
                self.cancel_tasks();
                self.timers.clear();
                self.wake = None;
                self.focus = Default::default();
                self.opened = false;
                self.vm.tables = Default::default();
                self.turn("restart", |vm| {
                    vm.preparing = true;
                    init(vm, true)
                })?;
                self.open()?;
            }
            Step::Click | Step::DoubleClick => {
                let holding = args.get(2).map_or("", Value::as_str);
                if !holding.is_empty() {
                    self.key(holding, true)?;
                }
                let action = self.vm.screen.click(Lookup::Name, first, args[1].as_int(), name == Step::DoubleClick, &mut self.focus)?;
                self.perform(action)?;
                if !holding.is_empty() {
                    self.key(holding, false)?;
                }
            }
            Step::Fill => {
                let action = self.vm.screen.fill(Lookup::Name, first, second, &mut self.focus)?;
                self.perform(action)?;
            }
            Step::Type => {
                let Some((field, result)) = self.vm.screen.focused_input(&self.focus) else { return stop("The check needs a focused field.") };
                let prefix = if result == Some(true) && first.starts_with(Node::starts_readout_number) { "" } else { self.focus.entry_text(field) };
                let action = field.input(format!("{prefix}{first}"), result, &mut self.focus)?;
                self.perform(action)?;
            }
            Step::Press => {
                let count = args[1].as_int();
                if count < 0 {
                    return stop("Expected a nonnegative key count.");
                }
                self.vm.items(count as usize)?;
                // A Tab listener can change which controls the next press reaches.
                let repeated_tab = count > 1 && first.rsplit('+').next() == Some("Tab") && self.vm.program.ons.iter().any(|on| matches!(&*on.event, "key" | "key_up"));
                let mut original = None;
                for index in 0..count {
                    let (mut action, target) = self.vm.screen.resolve_key(&self.vm.program, first, true, &mut self.focus, original.as_ref());
                    if count > 1
                        && let Some(node) = target
                    {
                        // A form can close after one press. Do not repeat the
                        // key on a new field or a different default button.
                        let (start, key) = original.get_or_insert_with(|| (node.start, node.key.clone()));
                        if node.start != *start || node.key != *key {
                            action.callback = None;
                        }
                    }
                    let refresh = index + 1 < count && (action.callback.is_some() || action.rows.is_some() || action.history.is_some() || repeated_tab);
                    if self.perform(action)?.event.is_some() {
                        self.key(first, false)?;
                    }
                    if refresh {
                        // Resolve the next press against the new value and bounds.
                        self.refresh_check()?;
                    }
                }
            }
            Step::Hold => {
                let action = self.vm.screen.key_action(&self.vm.program, first, true, &mut self.focus);
                let release = self.perform(action)?.event.is_some();
                self.advance(args[1].as_int())?;
                if release {
                    self.key(first, false)?;
                }
            }
            Step::ScreenHas | Step::ScreenEnabled | Step::ScreenCount | Step::ScreenValue | Step::ScreenText | Step::ScreenNumber | Step::ScreenNames | Step::ScreenChecked => {
                return observe(&mut self.vm, name, first);
            }
            Step::PutFile => {
                self.vm.charge(first.len() + second.len())?;
                self.sandbox.files.insert(first.into(), second.into());
            }
            Step::FilesHas => return Ok(Value::bool(self.sandbox.files.contains_key(first))),
            Step::FilesText => return Ok(self.sandbox.files.get(first).cloned().map_or(Value::None, Value::text)),
            Step::ChooseNext => self.sandbox.selected = paths(),
            Step::OpensFile => self.event("open_file", &[J::from(first)])?,
            Step::DropFiles => {
                if !second.is_empty() {
                    return stop("This host can drop files only on the window.");
                }
                self.event("drop", &[J::from(paths())])?;
            }
            Step::ClipboardFill => self.vm.record.as_mut().expect("check").clipboard = args[0].clone(),
            Step::ClipboardNow => {
                let clip = rec().clipboard.clone();
                if !clip.is_none() {
                    return Ok(clip);
                }
                let Some(i) = self.vm.program.types.record("Clip") else { return stop("Missing clipboard type.") };
                return self.vm.decode(&json!({}), &Type::Record(i), 0);
            }
            Step::NoticesCount => return Ok(Value::int(rec().notices.iter().filter(|n| first.is_empty() || n.as_str() == first).count() as i64)),
            Step::SoundsCount => return Ok(Value::int(rec().sounds)),
            Step::OffersAsked => return Ok(Value::int(rec().offers.iter().filter(|n| n.as_str() == first).count() as i64)),
            Step::OffersValue => return Ok(Value::json(&self.offer(first, &[])?, 0)),
            Step::OffersUse => {
                let params = args[1].as_list().iter().map(|v| J::from(v.as_str())).collect::<Vec<_>>();
                self.offer(first, &params)?;
            }
        }
        Ok(Value::None)
    }

    fn perform(&mut self, mut action: InputAction) -> Res<InputAction> {
        if !self.focus.counts.is_empty() {
            let mut focus = std::mem::take(&mut self.focus);
            let before = self.vm.screen.clone();
            let result = action.commit_counts(&before, &mut focus, |id, value| {
                self.invoke(id, &[value.into()])?;
                self.render(self.vm.size.0, self.vm.size.1)
            });
            self.focus = focus;
            result?;
        }
        if let Some((key, rows)) = &action.rows {
            self.set_visible(key, rows.clone(), 0..1);
        }
        if let Some(event) = action.history {
            self.event(event, &[])?;
        }
        if let Some((event, value)) = &action.event {
            self.event(event, std::slice::from_ref(value))?;
            action.after_key(|| self.render(self.vm.size.0, self.vm.size.1))?;
        }
        if let Some((id, args)) = &action.callback {
            self.invoke(*id, args)?;
            if let Some(next) = action.after_press(|| self.render(self.vm.size.0, self.vm.size.1))? {
                self.invoke(next, &[])?;
            }
        }
        Ok(action)
    }

    pub fn key(&mut self, combination: &str, down: bool) -> Res<()> {
        if down && !self.checking {
            self.focus.update(&self.vm.screen);
        }
        let action = self.vm.screen.key_action(&self.vm.program, combination, down, &mut self.focus);
        if !down
            && self.focus.target.is_some()
            && let Some((_, args)) = &action.event
            && let Some(name) = args["name"].as_str()
            && !self.vm.keys.contains(name)
        {
            return Ok(());
        }
        self.perform(action).map(drop)
    }
}

/// Checks and previews track keyboard focus independently of app state.
/// A new focus request takes effect once. A later click can move it again.
#[derive(Default)]
pub struct InputFocus {
    target: Option<FocusTarget>,
    focused_item: Option<Arc<ListTarget>>,
    menu: Option<Box<ChoiceMenu>>,
    requests: BTreeMap<FieldKey, InputRole>,
    counts: BTreeMap<FieldKey, CountDraft>,
    steps: BTreeMap<String, DraftStep>,
    lists: BTreeMap<String, ListCursor>,
    matrices: BTreeMap<String, toggle_matrix::Cursor>,
    dates: BTreeMap<FieldKey, date_picker::DateEntry>,
    edits: text_history::History,
}

// A generated position can belong to different fields in conditional branches.
type FieldKey = (String, Option<(u32, u32)>);

/// A comparison keeps unfinished text separate from the app's model.
/// A date also keeps the day where its month picker will reopen.
pub struct InputDraft {
    pub key: String,
    pub origin: Option<(u32, u32)>,
    pub text: String,
    pub date_cursor: Option<String>,
}

struct CountDraft {
    text: String,
    invalid: bool,
}

struct DraftStep {
    field: FieldKey,
    change: u64,
    next: i64,
}

// The menu keeps the choices it opened with. Confirming an old menu
// must not apply its index to a replacement list.
struct ChoiceMenu {
    key: String,
    caption: String,
    options: Vec<J>,
    chosen: usize,
    highlight: usize,
}

// The native host transfers focus when a Field changes its line count.
// Switching to a different input, even at the same ID, needs a new request.
#[derive(Clone, Copy, PartialEq)]
enum InputRole {
    Field,
    Password,
    Editor,
    Readout,
    Stepper,
}

enum FocusTarget {
    Field(FieldKey, InputRole),
    Clear(FieldKey),
    Date { key: FieldKey, month: bool },
    Control { key: String, kind: String },
    List(String),
}

impl FocusTarget {
    fn key(&self) -> &str {
        match self {
            Self::Field((key, _), _) | Self::Date { key: (key, _), .. } | Self::Clear((key, _)) | Self::Control { key, .. } | Self::List(key) => key,
        }
    }
}

// A different list expression can reuse the same ID. Check its kind
// and source before keeping focus, a cursor or a pending action.
#[derive(Clone, Copy, PartialEq)]
struct ListSource {
    span: (u32, u32),
    virtual_rows: bool,
}

impl ListSource {
    fn of(list: &Node) -> Self {
        Self { span: (list.start, list.end), virtual_rows: list.kind == "Rows" }
    }
}

// Each list keeps a keyboard cursor independent of its app selection.
#[derive(Default)]
struct ListCursor {
    source: Option<ListSource>,
    row: String,
    generated: Option<u64>,
    selected: Option<String>,
    present: bool,
    index: usize,
    moving: Option<(usize, bool)>,
    entry: Option<ListEntry>,
}

// Tab can reach a page with only disabled rows. Keep its original
// bounds so the search can turn once and restore that page if empty.
struct ListEntry {
    page: Range<usize>,
    count: usize,
}

impl ListEntry {
    fn read(list: &Node) -> Option<Self> {
        if list.kind != "Rows" {
            return None;
        }
        let first = list.children.first()?.props.get("row")?.as_u64()? as usize;
        let count = list.props.get("count")?.as_u64()? as usize;
        Some(Self { page: first..first + list.children.len(), count })
    }
}

impl ListCursor {
    fn place(&mut self, (index, item): (usize, &Node)) {
        self.index = index;
        self.row.clone_from(&item.key);
        self.generated = item.field_origin().map(|_| item.list_signature());
    }

    fn follows(&self, item: &Node) -> bool {
        self.row == item.key && self.generated == item.field_origin().map(|_| item.list_signature())
    }

    // Rows publishes a slice. Move that slice only when a key goes past
    // its end. The next render supplies the new rows and their callbacks.
    fn request(&mut self, list: &Node, command: &str, local: bool) -> Option<InputAction> {
        let ListEntry { page, count: total, .. } = ListEntry::read(list)?;
        let (first, end, length) = (page.start, page.end, page.len());
        let (index, forward) = match command {
            "Home" if first > 0 => (0, true),
            "End" if end < total => (total - 1, false),
            "Up" | "up" if !local && first > 0 => (first - 1, false),
            "Down" | "down" if !local && end < total => (end, true),
            _ => return None,
        };
        let start = if forward { index.min(total.saturating_sub(length)) } else { (index + 1).saturating_sub(length) };
        self.moving = Some((index, forward));
        Some(InputAction { rows: Some((list.key.clone(), start..start + length)), ..Default::default() })
    }

    fn enter(&mut self, list: &Node) -> Option<(String, Range<usize>)> {
        if !self.row.is_empty() {
            return None;
        }
        let action = self.request(list, "Down", false).or_else(|| self.request(list, "Up", false))?;
        self.entry = ListEntry::read(list);
        action.rows
    }

    fn sync_items(&mut self, list: &Node) {
        self.entry = None;
        self.present = true;
        let mut more = false;
        if self.row.is_empty()
            && self.moving.is_none()
            && let Some(entry) = ListEntry::read(list)
        {
            let bring = list.props.get("bring").and_then(J::as_u64).map(|i| i as usize);
            self.index = bring.filter(|i| entry.page.contains(i)).unwrap_or(entry.page.start);
            more = entry.page.end < entry.count;
        }
        let selected = list.items().find(|(_, row)| row.props.get("selected") == Some(&J::Bool(true)));
        let key = selected.map(|(_, item)| &item.key);
        let current = if let Some((index, forward)) = self.moving.take() {
            self.index = index;
            if forward { list.items().find(|(i, _)| *i >= index) } else { list.items().rfind(|(i, _)| *i <= index) }
        } else if key.is_some() && (self.selected.as_ref() != key || self.row.is_empty()) {
            selected
        } else {
            list.items().find(|(_, n)| self.follows(n))
        };
        let partial = ListEntry::read(list).filter(|entry| entry.page.len() < entry.count);
        if key.is_some() || partial.is_none() {
            self.selected = key.cloned();
        }
        // A sort can move the cursor's job outside the published page.
        // Keep the key. If the list shrinks, only the starting position
        // for the next arrow moves back to the end.
        if current.is_none()
            && !self.row.is_empty()
            && let Some(entry) = partial
        {
            self.index = self.index.min(entry.count - 1);
            return;
        }
        // On entry, search beyond a disabled bring target before turning back.
        let next = current.or_else(|| list.items().find(|(i, _)| *i >= self.index)).or_else(|| if more { None } else { list.items().next_back() });
        if let Some(item) = next {
            self.place(item);
        } else {
            self.row.clear();
        }
    }
}

fn selected_row(list: &Node) -> Option<&Node> {
    list.children.get(list.props.get("bring_row")?.as_u64()? as usize)
}

impl InputFocus {
    /// A comparison takes over unfinished edits after the last simulated
    /// action. Keyboard focus and open menus belong to the real window.
    pub fn into_drafts(self) -> Vec<InputDraft> {
        let counts = self.counts.into_iter().map(|((key, origin), draft)| InputDraft { key, origin, text: draft.text, date_cursor: None });
        let dates = self.dates.into_iter().filter_map(|((key, origin), entry)| {
            let (text, cursor) = entry.into_invalid()?;
            Some(InputDraft { key, origin, text, date_cursor: Some(cursor) })
        });
        counts.chain(dates).collect()
    }

    fn active_list(&self) -> Option<&str> {
        if let Some(FocusTarget::List(key)) = &self.target { Some(key) } else { None }
    }

    /// A whole slice can contain only headings and disabled rows. Keep
    /// looking until a row can take focus or the search reaches the end.
    pub fn next_slice(&mut self, view: &View) -> Option<(String, Range<usize>)> {
        let FocusTarget::List(key) = self.target.as_ref()? else { return None };
        let cursor = self.lists.get_mut(key)?;
        let (index, forward) = cursor.moving?;
        let list = view.visible_nodes().find(|n| n.key == *key && n.kind == "Rows" && !n.unavailable())?;
        let ListEntry { page: shown, count } = ListEntry::read(list)?;
        let length = shown.len();
        if cursor.source != Some(ListSource::of(list)) || !shown.contains(&index) || cursor.entry.as_ref().is_some_and(|entry| entry.count != count) {
            cursor.moving = None;
            return None;
        }
        // Only advance from the requested slice. Each turn checks the
        // same cancellation flag and deadline as an ordinary render.
        if list.items().any(|(i, _)| if forward { i >= index } else { i <= index }) {
            return None;
        }
        // A newly discovered control needs its own place in the Tab order.
        if !list.plain_items() {
            return None;
        }
        if let Some(action) = cursor.request(list, if forward { "Down" } else { "Up" }, false) {
            return action.rows;
        }
        if let Some(entry) = &cursor.entry {
            let before = if entry.page.contains(&cursor.index) { cursor.index } else { entry.page.start };
            if forward && before > 0 {
                cursor.moving = Some((before - 1, false));
                return Some((key.clone(), before.saturating_sub(length)..before));
            }
            cursor.moving = None;
            return (shown != entry.page).then(|| (key.clone(), entry.page.clone()));
        }
        // No available row in that direction. Restore the original cursor.
        cursor.moving = None;
        if shown.contains(&cursor.index) || cursor.index >= count {
            return None;
        }
        let start = cursor.index.min(count.saturating_sub(length));
        Some((key.clone(), start..start + length))
    }

    fn sync_list(&mut self, node: &Node) {
        let selected = selected_row(node);
        if let Some(cursor) = self.lists.get_mut(&node.key)
            && cursor.source.is_none()
            && cursor.selected.as_ref() == selected.map(|n| &n.key)
            && node.children.iter().any(|n| n.key == cursor.row)
        {
            cursor.present = true;
        } else if let Some(item) = selected.or_else(|| node.children.iter().find(|n| n.kind == "ListItem")) {
            let cursor = ListCursor { row: item.key.clone(), selected: selected.map(|n| n.key.clone()), present: true, ..ListCursor::default() };
            self.lists.insert(node.key.clone(), cursor);
        }
    }

    /// A wider range can admit a draft that the app has never received.
    /// Take the step from the visible number using this frame's handler.
    pub fn draft_step(&mut self, button: &str) -> Option<InputAction> {
        let step = self.steps.remove(button)?;
        self.menu = None;
        self.counts.remove(&step.field);
        self.target = Some(FocusTarget::Field(step.field, InputRole::Stepper));
        Some(InputAction::invoke(step.change, vec![step.next.into()]))
    }

    /// Dismiss a popup when the keyboard leaves the window. Keep invalid
    /// entries when the keyboard leaves a live count.
    pub fn finish_count(&mut self) {
        self.menu = None;
        if let Some(FocusTarget::Date { month, .. }) = &mut self.target {
            *month = false;
        }
        self.counts.retain(|_, draft| draft.invalid);
    }

    /// A direct preview command has already passed callback validation.
    pub fn command_applied(&mut self, node: &Node, action: &str, args: &[J]) {
        self.finish_count();
        if node.kind == "DatePicker" && action == "change" {
            self.dates.remove(&node.field_key());
        }
        if node.live_count() && action == "change" {
            if matches!(args, [J::Null]) {
                self.counts.insert(node.field_key(), CountDraft { text: String::new(), invalid: true });
            } else {
                self.counts.remove(&node.field_key());
            }
        }
    }

    /// Apply local edits to a fresh check or preview. Each render keeps
    /// its own callback IDs and the app owns the typed values.
    pub fn replay(&mut self, view: &mut View) {
        self.update(view);
        if self.counts.is_empty() && self.dates.values().all(|d| d.invalid().is_none()) {
            return;
        }
        self.counts.retain(|key, draft| draft.invalid || matches!(&self.target, Some(FocusTarget::Field(target, InputRole::Stepper)) if key == target));
        let mut stack: Vec<_> = view.nodes.iter_mut().collect();
        while let Some(node) = stack.pop() {
            if node.kind == "DatePicker"
                && node.props.get("away") != Some(&J::Bool(true))
                && node.props.get("hidden") != Some(&J::Bool(true))
                && let Some(text) = self.dates.get(&node.field_key()).and_then(date_picker::DateEntry::invalid)
            {
                node.props.insert("reading".into(), J::String(text.to_owned()));
            }
            if node.live_count()
                && let Some(draft) = self.counts.get(&node.field_key())
            {
                node.props.insert("reading".into(), J::String(draft.text.clone()));
                let count = node.parse_count(&draft.text);
                if count.is_none() {
                    node.callbacks.remove("enter");
                }
                let field = node.field_key();
                let change = node.callbacks["change"];
                let values = count.map(|value| {
                    let step = node.props["step"].as_i64().unwrap_or(1);
                    [value.saturating_sub(step).max(node.props["from"].as_i64().unwrap_or(0)), value.saturating_add(step).min(node.props["to"].as_i64().unwrap_or(value))]
                });
                for (index, button) in node.children.iter_mut().enumerate() {
                    let next = values.and_then(|values| values.get(index).copied());
                    if next == count {
                        button.callbacks.remove("press");
                        button.props.insert("disabled".into(), J::Bool(true));
                    } else if (draft.invalid || count != node.props["value"].as_i64())
                        && let Some(next) = next
                    {
                        button.props.remove("disabled");
                        self.steps.insert(button.key.clone(), DraftStep { field: field.clone(), change, next });
                    }
                }
            }
            stack.extend(node.children.iter_mut());
        }
    }

    /// Keep the same control across renders unless it disappeared,
    /// became unavailable or an input asked for focus.
    pub fn update(&mut self, view: &View) {
        // Button callbacks belong to one frame, even if the last step
        // cleared the final draft and the new frame needs no overlay.
        self.steps.clear();
        let mut requests = BTreeMap::new();
        let mut next = None;
        let mut found = false;
        let active = self.active_list().map(str::to_owned);
        for (node, readout) in view.focus_candidates(active.as_deref(), true) {
            if node.kind == "ToggleMatrix" {
                if let Some(cursor) = self.matrices.get_mut(&node.key) {
                    cursor.sync(node);
                } else {
                    let mut cursor = toggle_matrix::Cursor::default();
                    cursor.sync(node);
                    self.matrices.insert(node.key.clone(), cursor);
                }
                if !node.tab_stop() {
                    continue;
                }
            }
            if node.kind == "DatePicker" {
                self.sync_date(node);
                found |= matches!(&self.target, Some(FocusTarget::Date { key, .. }) if node.matches_field(key));
            } else if node.is_input() {
                let role = node.input_role(readout);
                if node.requests_focus() {
                    let key = node.field_key();
                    if self.requests.get(&key) != Some(&role) {
                        next = Some(FocusTarget::Field(key.clone(), role));
                    }
                    requests.insert(key, role);
                }
                found |= matches!(&self.target, Some(FocusTarget::Field(key, old)) if role == *old && node.matches_field(key))
                    || matches!(&self.target, Some(FocusTarget::Clear(key)) if node.matches_field(key) && node.can_clear());
            } else if matches!(node.kind.as_str(), "ItemList" | "Rows") && (node.callbacks.is_empty() || active.as_deref() == Some(&node.key)) {
                let cursor = self.lists.entry(node.key.clone()).or_default();
                let source = Some(ListSource::of(node));
                let same = cursor.source == source;
                if !same {
                    *cursor = ListCursor { source, ..Default::default() };
                }
                cursor.sync_items(node);
                let focused = same && active.as_deref() == Some(&node.key);
                found |= focused;
                // Tab and arrows can move the cursor without sending an
                // action. Remember the row once the requested page arrives.
                if focused
                    && self.focused_item.as_ref().is_none_or(|row| row.row != cursor.row)
                    && node.keyboard_list()
                    && let Some((_, item)) = node.items().find(|(_, item)| cursor.follows(item))
                {
                    self.focused_item = Some(Arc::new(ListTarget::new(node, item)));
                }
                // A sibling can change which control holds the Tab stop.
                // Transfer focus only if the original row and list remain.
                if let Some(row) = &self.focused_item
                    && let Some((index, item)) = row.find(node)
                {
                    if matches!(&self.target, Some(FocusTarget::Control { key, kind }) if *key == row.row && kind == "ListItem") && node.keyboard_list() {
                        cursor.place((index, item));
                        self.target = Some(FocusTarget::List(node.key.clone()));
                        found = true;
                    } else if focused && !node.keyboard_list() && cursor.follows(item) {
                        self.target = Some(FocusTarget::Control { key: item.key.clone(), kind: item.kind.clone() });
                    }
                }
            } else if node.kind == "Breakdown" {
                found |= active.as_deref() == Some(&node.key) && self.lists.get(&node.key).is_none_or(|cursor| cursor.source.is_none());
                if !node.children.is_empty() {
                    self.sync_list(node);
                }
            } else if let Some(FocusTarget::Control { key, kind }) = &self.target {
                found |= *key == node.key
                    && *kind == node.kind
                    && (kind != "ListItem" || self.focused_item.as_ref().is_none_or(|row| view.item_list(node).is_some_and(|parent| row.find(parent).is_some())));
            }
        }
        // Disabled fields and folded panes leave the Tab order. Only a
        // control that left the view altogether loses its cursor.
        if self.matrices.values().any(|c| !c.present) || self.dates.values().any(|d| !d.present) {
            for node in view.walk() {
                if node.kind == "DatePicker" {
                    self.sync_date(node);
                } else if node.kind == "ToggleMatrix"
                    && let Some(cursor) = self.matrices.get_mut(&node.key)
                {
                    cursor.present = true;
                }
            }
        }
        self.lists.retain(|_, cursor| std::mem::take(&mut cursor.present));
        self.matrices.retain(|_, cursor| std::mem::take(&mut cursor.present));
        self.retain_dates();
        self.edits.update(view);
        self.requests = requests;
        if !found || next.is_some() {
            self.target = next;
        }
    }
}

/// An input resolved against the same view that supplied the callback IDs.
#[derive(Default)]
pub struct InputAction {
    /// Window listeners see an unclaimed key before the default button does.
    pub event: Option<(&'static str, J)>,
    /// Undo and Redo belong to the window and take no key argument.
    pub history: Option<&'static str>,
    pub callback: Option<(u64, Vec<J>)>,
    /// A navigation key can request another slice of an on-demand list.
    pub rows: Option<(String, Range<usize>)>,
    follow_up: Option<Arc<ListTarget>>,
    default_button: Option<Box<Node>>,
    commit: Commit,
}

struct ListTarget {
    list: String,
    source: ListSource,
    explicit: bool,
    nested: bool,
    row: String,
    signature: u64,
}

impl ListTarget {
    fn new(list: &Node, item: &Node) -> Self {
        Self {
            list: list.key.clone(),
            source: ListSource::of(list),
            explicit: item.field_origin().is_none(),
            nested: item.children.iter().any(Node::nested_control),
            row: item.key.clone(),
            signature: item.list_signature(),
        }
    }

    fn find<'a>(&self, list: &'a Node) -> Option<(usize, &'a Node)> {
        if list.key != self.list || !matches!(list.kind.as_str(), "Rows" | "ItemList") || ListSource::of(list) != self.source || list.unavailable() {
            return None;
        }
        list.items().find(|(_, row)| {
            row.key == self.row && row.field_origin().is_none() == self.explicit && row.list_signature() == self.signature && self.nested == row.children.iter().any(Node::nested_control)
        })
    }

    // A sibling can move the Tab stop between this item and its list
    // after a count commits or after the first half of Return.
    fn eligible<'a>(&self, view: &'a View) -> Option<&'a Node> {
        let list = view.visible_nodes().find(|n| n.key == self.list)?;
        let (_, item) = self.find(list)?;
        view.tab_stops().any(|n| std::ptr::eq(n, item) || std::ptr::eq(n, list) && list.keyboard_list()).then_some(item)
    }
}

#[derive(Default)]
enum Commit {
    #[default]
    Callback,
    Shortcut,
    FocusedCount,
}

impl InputAction {
    // A locked grid still accepts the keyboard. Only its editable cells
    // have a change callback.
    fn toggle(node: &Node, row: usize, column: usize) -> Self {
        let Some(&change) = node.callbacks.get("change") else { return Self::default() };
        let Some(on) = node.toggle_cell_value(row, column) else { return Self::default() };
        Self::invoke(change, vec![row.into(), column.into(), (!on).into()])
    }

    /// Resolve a direct preview command against the current callback table.
    pub fn invoke(id: u64, args: Vec<J>) -> Self {
        Self { callback: Some((id, args)), ..Self::default() }
    }

    /// The window saw Enter first. It may have closed a confirmation,
    /// disabled the action or put another button in its place.
    pub fn after_key(&mut self, render: impl FnOnce() -> Res<View>) -> Res<()> {
        if self.callback.is_some()
            && let Some(button) = self.default_button.take()
        {
            self.callback = render()?.same_default(&button).and_then(Node::press_action).map(|id| (id, vec![]));
        }
        Ok(())
    }

    /// Return can send both actions of a list item. Only the first one
    /// uses the old view. Recheck the row before sending double_press.
    pub fn after_press(&self, render: impl FnOnce() -> Res<View>) -> Res<Option<u64>> {
        let Some(target) = &self.follow_up else { return Ok(None) };
        let view = render()?;
        Ok(target.eligible(&view).filter(|n| n.callbacks.contains_key("press")).and_then(|item| item.callbacks.get("double_press").copied()))
    }

    /// A new range can make a rejected spelling valid. Submit that edit
    /// before Save or Enter. Every submission replaces the callback table.
    pub fn commit_counts(&mut self, before: &View, focus: &mut InputFocus, mut send: impl FnMut(u64, i64) -> Res<View>) -> Res<()> {
        if focus.counts.is_empty() || (self.callback.is_none() && matches!(self.commit, Commit::Callback)) {
            return Ok(());
        }
        let source = if let Some((callback, args)) = &self.callback {
            let Some((node, hit, name)) = visible_with(before, None, hit).find_map(|(node, hit)| node.callbacks.iter().find(|(_, id)| *id == callback).map(|(name, _)| (node, hit, name))) else {
                return Ok(());
            };
            // Check the command against the frame that supplied its indices
            // before a count edit can replace or reorder the matrix.
            if node.kind == "ToggleMatrix" && name == "change" {
                toggle_matrix::Bounds::of(node).check(args)?;
            }
            // Editing a field leaves other drafts alone. A step already
            // submits the displayed count plus the step.
            if (name == "change" && node.is_input()) || (matches!(hit, Some(Hit::Stepper(_))) && name != "enter") {
                return Ok(());
            }
            Some((node, name, hit))
        } else {
            None
        };
        let mut latest: Option<View> = None;
        // Hiding a field from screen readers takes it out of the Tab
        // order. Save still includes edits made while it was visible.
        for field in before.walk() {
            if !field.live_count() || (matches!(self.commit, Commit::FocusedCount) && !matches!(&focus.target, Some(FocusTarget::Field(key, InputRole::Stepper)) if field.matches_field(key))) {
                continue;
            }
            let key = field.field_key();
            let Some(draft) = focus.counts.get(&key).filter(|d| d.invalid) else { continue };
            let Some(value) = field.parse_count(&draft.text) else { continue };
            let current = match &latest {
                None => field,
                Some(view) => {
                    let Some(n) = view.walk().find(|n| field.same_control(n) && n.live_count() && n.parse_count(&draft.text) == Some(value)) else {
                        // A previous edit removed this field or changed its bounds.
                        // Save and both halves of a shortcut depend on every edit.
                        self.callback = None;
                        self.event = None;
                        continue;
                    };
                    n
                }
            };
            if current.props["value"].as_i64() == Some(value) {
                focus.counts.remove(&key);
            } else {
                let mut view = send(current.callbacks["change"], value)?;
                focus.counts.remove(&key);
                focus.replay(&mut view);
                latest = Some(view);
            }
        }
        if let (Some(view), Some((node, name, hit)), Some((id, args))) = (latest, source, &mut self.callback) {
            let current = match hit {
                Some(Hit::Menu(parent)) if node.kind == "Button" && matches!(name.as_str(), "press" | "double_press") => parent.menu_item(&view, node, name),
                _ if node.kind == "ListItem" && matches!(name.as_str(), "press" | "double_press") => match before.item_list(node) {
                    Some(list) => ListTarget::new(list, node).eligible(&view),
                    None => node.in_view(&view).filter(|n| view.item_list(n).is_none()),
                },
                _ => node.in_view(&view),
            };
            if let Some(current) = current.filter(|n| node.keeps_pick(n, name, args)).and_then(|n| n.callbacks.get(name)) {
                *id = *current;
            } else {
                self.callback = None;
            }
        }
        Ok(())
    }
}

impl View {
    /// A valid top-level Commands menu takes the place of the standard Edit menu.
    pub fn command_menu(&self) -> Option<&Node> {
        self.nodes.iter().find(|n| n.kind == "Commands" && !n.unavailable() && otalk_lang::library::valid_context_label(n.menu_caption()))
    }

    /// Controls that a check or an agent can read and address.
    pub fn visible_nodes(&self) -> impl Iterator<Item = &Node> {
        visible_with(self, (), |_, _| ()).map(|(node, _)| node)
    }

    /// Read a checkbox by its exact matrix key without expanding the view.
    pub fn toggle_checked(&self, key: &str) -> Option<bool> {
        if !key.contains("/cell/") {
            return None;
        }
        self.visible_nodes().find_map(|n| {
            let (row, column) = n.toggle_cell_at_key(key)?;
            n.toggle_cell_value(row, column)
        })
    }

    /// Click a visible control by its key, even if another control has that caption.
    pub fn click_key(&self, key: &str, focus: &mut InputFocus) -> Res<InputAction> {
        self.click(Lookup::Key, key, 1, false, focus)
    }

    fn click_target(&self, lookup: Lookup, name: &str, position: usize, press: &str) -> Option<(&Node, Option<Hit<'_>>, Option<usize>)> {
        lookup.select(position, |by| {
            // A disabled group can still contain a readable page. Its
            // keyboard focus does not make it an enabled control.
            let controls = visible_with(self, (None, true), |(parent, enabled), n| (hit(parent, n), enabled && n.props.get("disabled") != Some(&J::Bool(true))));
            controls.filter_map(|(n, (hit, enabled))| enabled.then_some((n, hit))).flat_map(move |(n, hit)| {
                let clickable = match n.kind.as_str() {
                    "ActivityBrowser" | "MonitorModel" => false,
                    "DataTable" | "Breakdown" | "Choices" | "ToggleMatrix" => n.callbacks.contains_key(press),
                    _ if n.is_input() => n.callbacks.contains_key("change") || n.multiline() && !n.unavailable(),
                    "Text" if matches!(hit, Some(Hit::Cell { .. })) => true,
                    "ListItem" if matches!(hit, Some(Hit::Item(list)) if list.kind == "Breakdown") => true,
                    // A live Stepper can enable a draft step before the
                    // next render gives the button a press callback.
                    "Button" if matches!(hit, Some(Hit::Stepper(_))) => !n.unavailable(),
                    _ => !n.callbacks.is_empty(),
                };
                // Each matching option occupies a click position before
                // the next control. Disabled options occupy none.
                let select = if n.kind == "Breakdown" { "select" } else { "change" };
                let labels = if matches!(by, Lookup::Name) && n.callbacks.contains_key(select) { options(n) } else { &[] };
                let mut choices = matching_labels(labels, name).peekable();
                let control = (clickable && by.matches(n, name) && choices.peek().is_none()).then_some((n, hit, None));
                let matrix = (n.kind == "ToggleMatrix" && n.callbacks.contains_key("change") && !matches!(by, Lookup::Value)).then_some(n);
                let cells = matrix.into_iter().flat_map(move |n| toggle_matrix::cells(n, name, matches!(by, Lookup::Name))).map(move |(row, column)| (n, Some(Hit::Toggle { row, column }), None));
                choices.map(move |i| (n, hit, Some(i))).chain(control).chain(cells)
            })
        })
    }

    fn click(&self, lookup: Lookup, name: &str, at: i64, double: bool, focus: &mut InputFocus) -> Res<InputAction> {
        if at <= 0 {
            return stop("Click positions start at one.");
        }
        let press = if double { "double_press" } else { "press" };
        let Some((n, hit, choice)) = self.click_target(lookup, name, (at - 1) as usize, press) else { return stop("The check could not find an enabled control to click.") };
        focus.menu = None;
        if !double && let Some(action) = focus.draft_step(&n.key) {
            return Ok(action);
        }
        if !n.live_count() {
            focus.finish_count();
        }
        if let Some(Hit::Item(list)) = hit
            && list.kind != "Breakdown"
            && n.kind == "ListItem"
        {
            if let Some(cursor) = focus.lists.get_mut(&list.key)
                && let Some(item) = list.items().find(|(_, item)| item.key == n.key)
            {
                cursor.place(item);
                focus.focused_item = Some(Arc::new(ListTarget::new(list, n)));
                focus.target = Some(FocusTarget::List(list.key.clone()));
            }
        }
        if let Some(Hit::Item(list)) = hit
            && let Some((event, argument)) = list.breakdown_pick(n)
        {
            if let Some(cursor) = focus.lists.get_mut(&list.key) {
                cursor.row.clone_from(&n.key);
            }
            focus.target = Some(FocusTarget::List(list.key.clone()));
            return Ok(InputAction::invoke(list.callbacks[event], vec![argument]));
        }
        if n.kind == "Text"
            && let Some(Hit::Cell { pick, row, column }) = hit
        {
            return Ok(InputAction::invoke(
                pick,
                vec![json!({"phase":"end","row":row,"column":column,"from_row":row,"from_column":column,
                "shift":false,"ctrl":false,"right":false,"twice":double})],
            ));
        }
        if let Some(Hit::Toggle { row, column }) = hit {
            focus.matrices.entry(n.key.clone()).or_default().place(n, row, column);
            focus.target = Some(FocusTarget::Control { key: n.key.clone(), kind: n.kind.clone() });
            return Ok(InputAction::toggle(n, row, column));
        }
        if let Some(Hit::Stepper(parent)) = hit {
            focus.target = Some(FocusTarget::Field(parent.field_key(), InputRole::Stepper));
        }
        if n.is_input() {
            focus.target = Some(n.input_target(matches!(hit, Some(Hit::Readout))));
            return Ok(InputAction::default());
        }
        let (event, args) = if let Some(index) = choice {
            match n.kind.as_str() {
                "ActivityBrowser" | "MonitorModel" => ("change", vec![J::from(name)]),
                "Breakdown" => ("select", vec![J::from(index)]),
                "Choices" if n.props.get("chosen").and_then(J::as_u64) == Some(index as u64) => return Ok(InputAction::default()),
                _ => ("change", vec![J::from(index)]),
            }
        } else if matches!(n.kind.as_str(), "Check" | "Switch") {
            ("change", vec![J::Bool(n.props.get("on") != Some(&J::Bool(true)))])
        } else {
            (press, vec![])
        };
        let Some(id) = n.callbacks.get(event).copied() else { return stop("That control does not handle this click.") };
        Ok(InputAction::invoke(id, args))
    }

    /// Commit an input by its exact key.
    pub fn fill_key(&self, key: &str, text: &str, focus: &mut InputFocus) -> Res<InputAction> {
        self.fill(Lookup::Key, key, text, focus)
    }

    fn fill(&self, lookup: Lookup, name: &str, text: &str, focus: &mut InputFocus) -> Res<InputAction> {
        let node = lookup.select(0, |by| self.input_candidates().filter(move |(n, _)| (n.is_input() || n.kind == "ColorPicker") && by.matches(n, name)));
        let Some((n, display)) = node else { return stop("The check could not find the field.") };
        if n.kind == "ColorPicker" {
            let Some(&id) = n.callbacks.get("change").filter(|_| !n.unavailable()) else { return stop("That color is read-only.") };
            let Some(rgb) = text.strip_prefix('#').filter(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_hexdigit())).and_then(|s| u32::from_str_radix(s, 16).ok()) else {
                return stop("Use six hex digits after #.");
            };
            let Some(current) = text::read_color(n.text()) else { return stop("The control has no color.") };
            // Changing one of the kit's RGB channels keeps the original opacity.
            focus.finish_count();
            focus.target = None;
            return Ok(InputAction::invoke(id, vec![text::hex(rgb << 8 | (current & 255)).into()]));
        }
        let action = n.input(text.to_owned(), display, focus)?;
        focus.menu = None;
        focus.target = Some(n.input_target(display.is_some()));
        Ok(action)
    }

    // A calculator owns its entry even when its result isn't selected.
    fn input_candidates(&self) -> impl Iterator<Item = (&Node, Option<bool>)> {
        visible_with(self, None, |display, n| display.or_else(|| n.readout_entry().map(|(_, selected)| selected)))
    }

    fn inputs(&self) -> impl Iterator<Item = (&Node, Option<bool>)> {
        self.input_candidates().filter(|(n, _)| n.is_input())
    }

    fn focused_input(&self, focus: &InputFocus) -> Option<(&Node, Option<bool>)> {
        let (FocusTarget::Field(key, _) | FocusTarget::Date { key, month: false }) = focus.target.as_ref()? else { return None };
        self.inputs().find(|(n, _)| n.matches_field(key) && n.callbacks.contains_key("change"))
    }

    fn tab_stops(&self) -> impl Iterator<Item = &Node> {
        self.tab_stops_from(None).map(|(n, _)| n)
    }

    fn tab_stops_from(&self, active: Option<&str>) -> impl Iterator<Item = (&Node, bool)> {
        self.focus_candidates(active, false).filter(|(n, _)| n.kind != "ToggleMatrix" || n.tab_stop())
    }

    fn focus_candidates(&self, active: Option<&str>, focus_requests: bool) -> impl Iterator<Item = (&Node, bool)> {
        // A count owns its step buttons. A menu and a simple list each
        // have one stop. Keep an empty list in the order until Tab leaves it.
        walk_with(self, (None, false), focus_requests, |(owner, readout), node| {
            let owner = owner.or_else(|| {
                let list = node.keyboard_list();
                let disabled = node.props.get("disabled") == Some(&J::Bool(true));
                (disabled || list || matches!(node.kind.as_str(), "Stepper" | "Commands" | "CommandMenu" | "Breakdown")).then_some((node, list))
            });
            // Readout owns the single Field inside it.
            (owner, readout || node.readout_entry().is_some())
        })
        .filter_map(move |(n, (owner, readout))| {
            // A read-only Page can take focus even inside a disabled group.
            // Remember each matrix cursor while the grid is disabled or empty.
            if n.multiline() || n.kind == "ToggleMatrix" {
                return Some((n, readout));
            }
            // Keep the list's place if its own action disabled the group.
            // Tab can still leave it for the next enabled control.
            if matches!(n.kind.as_str(), "ItemList" | "Rows") && active == Some(&n.key) {
                return Some((n, readout));
            }
            if let Some((parent, list)) = owner {
                if parent.key != n.key {
                    return None;
                }
                if list {
                    return Some((n, readout));
                }
            }
            n.tab_stop().then_some((n, readout))
        })
    }

    fn tab(&self, focus: &mut InputFocus, back: bool) -> Option<(String, Range<usize>)> {
        // Clear belongs to the field but has its own place in the Tab order.
        let stops: Vec<_> = self.tab_stops_from(focus.active_list()).flat_map(|stop| std::iter::once((stop, false)).chain(stop.0.can_clear().then_some((stop, true)))).collect();
        if stops.is_empty() {
            return None;
        }
        let current = focus.target.as_ref().and_then(|target| stops.iter().position(|((n, _), clear)| n.key == target.key() && *clear == matches!(target, FocusTarget::Clear(_))));
        let ((next, readout), clear) = stops[match (current, back) {
            (Some(i), false) => (i + 1) % stops.len(),
            (Some(i), true) => (i + stops.len() - 1) % stops.len(),
            (None, false) => 0,
            (None, true) => stops.len() - 1,
        }];
        if current.is_some() && stops.len() == 1 {
            return None;
        }
        focus.finish_count();
        focus.target = Some(match next.kind.as_str() {
            "Field" if clear => FocusTarget::Clear(next.field_key()),
            _ if next.is_input() => next.input_target(readout),
            "Breakdown" => FocusTarget::List(next.key.clone()),
            "ItemList" | "Rows" if next.keyboard_list() => FocusTarget::List(next.key.clone()),
            _ => FocusTarget::Control { key: next.key.clone(), kind: next.kind.clone() },
        });
        focus.focused_item = if next.kind == "ListItem" { self.item_list(next).map(|list| Arc::new(ListTarget::new(list, next))) } else { None };
        focus.lists.get_mut(&next.key)?.enter(next)
    }

    // An open menu takes the keyboard before the window and its default
    // button. Up and Down wrap. Only Enter or Space confirms a choice.
    fn menu_key(&self, focus: &mut InputFocus, key: &str) -> Option<(InputAction, Option<&Node>)> {
        let menu = focus.menu.as_mut()?;
        let mut action = InputAction::default();
        let mut target = None;
        let count = menu.options.len();
        match key {
            "Up" | "up" => menu.highlight = (menu.highlight + count - 1) % count,
            "Down" | "down" => menu.highlight = (menu.highlight + 1) % count,
            "Escape" | "Left" | "left" => focus.menu = None,
            "Enter" | "Space" => {
                target = self.tab_stops().find(|n| n.kind == "Choices" && n.key == menu.key);
                if let Some(n) = target
                    && n.label() == menu.caption
                    && n.chosen() == menu.chosen
                    && options(n) == menu.options
                    && menu.highlight != menu.chosen
                {
                    action = InputAction::invoke(n.callbacks["change"], vec![menu.highlight.into()]);
                }
                focus.menu = None;
            }
            _ => {}
        }
        Some((action, target))
    }

    fn control_key(&self, focus: &mut InputFocus, key: &str, modifiers: &[&str]) -> Option<(InputAction, &Node)> {
        let plain = modifiers.is_empty();
        let target = focus.target.as_ref()?;
        if plain
            && key == "Space"
            && let FocusTarget::Clear(id) = target
        {
            let (n, display) = self.inputs().find(|(n, _)| n.matches_field(id) && n.can_clear())?;
            focus.target = Some(n.input_target(display.is_some()));
            return Some((n.input(String::new(), display, focus).ok()?, n));
        }
        let FocusTarget::Control { key: id, kind } = target else { return None };
        if !matches!(kind.as_str(), "Slider" | "Choices" | "ToggleMatrix") {
            return None;
        }
        let n = self.tab_stops().find(|n| n.key == *id && n.kind == *kind)?;
        if n.kind == "ToggleMatrix" {
            let cursor = focus.matrices.get_mut(id)?;
            if plain && key == "Space" {
                let (row, column) = cursor.cell();
                return Some((InputAction::toggle(n, row, column), n));
            }
            if modifiers.iter().all(|m| m.eq_ignore_ascii_case("ctrl") || m.eq_ignore_ascii_case("super")) && cursor.navigate(n, key, !plain) {
                return Some((InputAction::default(), n));
            }
            return None;
        }
        if plain && key == "Space" && n.kind == "Choices" && n.uses_menu() {
            let chosen = n.chosen();
            let options = options(n);
            focus.menu = Some(Box::new(ChoiceMenu { key: n.key.clone(), caption: n.label().into(), options: options.to_vec(), chosen, highlight: chosen.min(options.len() - 1) }));
            return Some((InputAction::default(), n));
        }
        Some((n.arrow(key)?, n))
    }

    fn item_list(&self, item: &Node) -> Option<&Node> {
        self.visible_nodes().find(|list| matches!(list.kind.as_str(), "ItemList" | "Rows") && list.items().any(|(_, row)| std::ptr::eq(item, row)))
    }

    fn list_key(&self, focus: &mut InputFocus, command: &str, modifiers: &[&str]) -> Option<(InputAction, &Node)> {
        let FocusTarget::List(key) = focus.target.as_ref()? else { return None };
        let list = self.visible_nodes().find(|n| n.key == *key)?;
        if matches!(list.kind.as_str(), "ItemList" | "Rows") {
            if !modifiers.is_empty() {
                return None;
            }
            let (action, item) = list.item_key(focus.lists.get_mut(key)?, command)?;
            focus.focused_item = action.follow_up.clone().or_else(|| (item.kind == "ListItem").then(|| Arc::new(ListTarget::new(list, item))));
            return Some((action, item));
        }
        if list.kind != "Breakdown" {
            return None;
        }
        let compact = !list.props.contains_key("sum");
        if !modifiers.iter().all(|m| m.eq_ignore_ascii_case("shift") || (compact && m.eq_ignore_ascii_case("ctrl"))) {
            return None;
        }
        // Compact byte lists submit on every arrow, even at a limit.
        if compact {
            let last = options(list).len().checked_sub(1)?;
            let index = list.props.get("selected").and_then(J::as_u64).map_or(0, |n| (n as usize).min(last));
            let next = match command {
                "up" | "Up" => index.saturating_sub(1),
                "down" | "Down" => (index + 1).min(last),
                "Home" => 0,
                "End" => last,
                _ => return None,
            };
            return Some((InputAction::invoke(*list.callbacks.get("select")?, vec![next.into()]), list));
        }
        if !list.callbacks.contains_key("select") && !list.callbacks.contains_key("select_key") {
            // A read-only list scrolls without making a selection.
            return matches!(command, "up" | "Up" | "down" | "Down" | "Home" | "End" | "PageUp" | "PageDown").then_some((InputAction::default(), list));
        }
        let row = &mut focus.lists.get_mut(key)?.row;
        let i = list.children.iter().position(|n| n.key == *row)?;
        let items = || list.children.iter().enumerate().filter(|(_, n)| n.kind == "ListItem");
        let destination = match command {
            "up" | "Up" => items().rfind(|(index, _)| *index < i),
            "down" | "Down" => items().find(|(index, _)| *index > i),
            "Home" => items().next(),
            "End" => items().next_back(),
            "Enter" | "Space" => {
                let (event, arg) = list.breakdown_pick(&list.children[i])?;
                return Some((InputAction::invoke(list.callbacks[event], vec![arg]), &list.children[i]));
            }
            _ => return None,
        };
        if let Some((_, item)) = destination {
            row.clone_from(&item.key);
        }
        Some((InputAction::default(), list))
    }

    fn history_key(modifiers: &[&str], key: &str) -> Option<&'static str> {
        let has = |name: &str| modifiers.iter().any(|m| m.eq_ignore_ascii_case(name));
        match (key, modifiers.len()) {
            ("z", 1) if has("ctrl") => Some("undo"),
            ("y", 1) if has("ctrl") => Some("redo"),
            ("z", 2) if has("ctrl") && has("shift") => Some("redo"),
            _ => None,
        }
    }

    /// Resolve the field's shortcut before handing the key to the window.
    pub fn key_action(&self, program: &Program, combination: &str, down: bool, focus: &mut InputFocus) -> InputAction {
        self.resolve_key(program, combination, down, focus, None).0
    }

    fn resolve_key(&self, program: &Program, combination: &str, down: bool, focus: &mut InputFocus, original: Option<&(u32, String)>) -> (InputAction, Option<&Node>) {
        let mut parts = combination.split('+').collect::<Vec<_>>();
        let key = parts.pop().unwrap_or_default();
        let name = if key.len() == 1 { key.to_ascii_lowercase() } else { key.into() };
        if down && let Some((action, node)) = self.date_key(focus, key, &parts) {
            return (action, Some(node));
        }
        if down && let Some(result) = self.menu_key(focus, key) {
            return result;
        }
        let editing = matches!(focus.target, Some(FocusTarget::Field(..) | FocusTarget::Date { .. }));
        // A repeated press on a different field loses its callback. Guard
        // the local history too, before moving its cursor or recording text.
        let changed = |n: &Node| original.is_some_and(|(start, id)| n.start != *start || n.key != *id);
        if let Some(event) = Self::history_key(&parts, &name) {
            // Neither half of a reserved shortcut reaches the raw key handlers.
            if !down {
                return (InputAction::default(), None);
            }
            if let Some((field, None)) = self.focused_input(focus) {
                if changed(field) {
                    return (InputAction::default(), Some(field));
                }
                return (focus.edits.shortcut(field, event).unwrap_or_default(), Some(field));
            }
            let enabled = !editing && !self.history_disabled(event) && program.ons.iter().any(|on| &*on.event == event) && self.command_menu().is_none();
            let history = enabled.then_some(event);
            return (InputAction { history, ..Default::default() }, None);
        }
        let mut target = None;
        let mods = |name: &str| parts.iter().any(|p| p.eq_ignore_ascii_case(name));
        let listens = || program.ons.iter().any(|on| &*on.event == "key") || program.calls("keys.down");
        let shortcut = down && (mods("ctrl") || mods("super")) && !matches!(key, "Ctrl" | "Shift" | "Alt" | "Super") && listens();
        if shortcut {
            focus.finish_count();
        }
        // A game captures these keys before any control except a text input.
        let captured = down
            && parts.is_empty()
            && matches!(key, "Space" | "Enter" | "Up" | "Down" | "Left" | "Right")
            && !editing
            && listens()
            && visible_with(self, (), |_, _| ()).any(|(n, _)| n.kind == "Playfield");
        if down
            && !captured
            && let Some((action, node)) = self.control_key(focus, key, &parts)
        {
            return (action, Some(node));
        }
        if down
            && !captured
            && let Some((action, item)) = self.list_key(focus, key, &parts)
        {
            return (action, Some(item));
        }
        let mut rows = None;
        if down && !captured && parts.iter().all(|part| part.eq_ignore_ascii_case("shift")) {
            if key == "Tab" {
                // Leaving a month returns to its field even if Tab finds no other stop.
                if let Some(FocusTarget::Date { month, .. }) = &mut focus.target
                    && std::mem::take(month)
                {
                    return (InputAction { rows: self.tab(focus, !parts.is_empty()), ..InputAction::default() }, None);
                }
                // The window also receives Tab before the kit moves focus.
                rows = self.tab(focus, !parts.is_empty());
            }
            if parts.is_empty()
                && matches!(key, "Enter" | "Space")
                && let Some(FocusTarget::Control { key: id, kind }) = &focus.target
                && let Some(node) = self.tab_stops().find(|n| n.key == *id && n.kind == *kind)
                && let Some(action) = node.activation(key, self)
            {
                return (action, Some(node));
            }
            let input = self.focused_input(focus);
            if let Some((field, None)) = input
                && matches!(field.kind.as_str(), "Field" | "Editor")
                && (key == "Space" || key == "Enter" && field.multiline())
                && changed(field)
            {
                return (InputAction::default(), Some(field));
            }
            if key == "Space"
                && let Some((field, display)) = input
            {
                // A preview has already removed the contents of secret fields.
                if field.props.get("secret") == Some(&J::Bool(true)) {
                    return (InputAction::default(), Some(field));
                }
                if let Ok(action) = field.input(format!("{} ", focus.entry_text(field)), display, focus) {
                    return (action, Some(field));
                }
            }
            if key == "Enter"
                && let Some((field, display)) = input
                && field.multiline()
            {
                let previous = field.props.get("text").and_then(J::as_str).unwrap_or_default();
                let action = field.input(format!("{previous}\n"), display, focus).unwrap_or_default();
                return (action, Some(field));
            }
            if parts.is_empty()
                && let Some((field, _)) = input
            {
                if field.live_count() && matches!(key, "Enter" | "up" | "down" | "Up" | "Down") {
                    focus.finish_count();
                }
                if field.kind == "Stepper" && matches!(key, "up" | "down" | "Up" | "Down") {
                    let index = usize::from(key.eq_ignore_ascii_case("up"));
                    if let Some(action) = field.children.get(index).and_then(|button| focus.draft_step(&button.key)) {
                        return (action, Some(field));
                    }
                    let button = field.children.get(index).and_then(|button| button.callbacks.get("press"));
                    // At the limit the button is disabled. The arrow
                    // still finishes a newly valid edit in this field.
                    let action = button.map_or_else(|| InputAction { commit: Commit::FocusedCount, ..InputAction::default() }, |&id| InputAction::invoke(id, vec![]));
                    return (action, Some(field));
                }
                if matches!(key, "Enter" | "Escape")
                    && let Some(id) = field.callbacks.get(if key == "Enter" { "enter" } else { "escape" })
                {
                    return (InputAction::invoke(*id, vec![]), Some(field));
                }
                if key == "Enter" && field.kind == "Stepper" {
                    return (InputAction { commit: Commit::FocusedCount, ..InputAction::default() }, Some(field));
                }
            }
            if parts.is_empty() && key == "Enter" {
                target = self.default_button();
            }
        }
        let args = json!({"name":name,"shift":mods("shift"),"ctrl":mods("ctrl"),"alt":mods("alt"),
            "super":mods("super"),"again":false,"text":if key.len()==1 {key} else {""}});
        let callback = target.and_then(Node::press_action).map(|id| (id, vec![]));
        // An entry suppresses releases for presses the window never saw.
        let event = if down && editing && !listens() { None } else { Some((if down { "key" } else { "key_up" }, args)) };
        let commit = if shortcut { Commit::Shortcut } else { Commit::Callback };
        let default_button = target.filter(|_| listens()).map(|node| Box::new(node.clone()));
        (InputAction { event, callback, commit, rows, default_button, ..InputAction::default() }, target)
    }

    fn default_button(&self) -> Option<&Node> {
        self.tab_stops().find(|n| n.kind == "Button" && n.props.get("kind").and_then(J::as_str) == Some("main"))
    }

    /// A replacement must wait for a fresh press, even when it reuses
    /// the same ID. Callback numbers themselves can change on each render.
    pub fn same_default(&self, pressed: &Node) -> Option<&Node> {
        self.default_button().filter(|current| {
            current.same_control(pressed)
                && current.text() == pressed.text()
                && current.label() == pressed.label()
                && current.callbacks.contains_key("press") == pressed.callbacks.contains_key("press")
        })
    }
}

impl Node {
    fn can_clear(&self) -> bool {
        self.kind == "Field" && self.props.get("search") == Some(&J::Bool(true)) && !self.multiline() && !self.text().is_empty() && self.callbacks.contains_key("change")
    }

    fn chosen(&self) -> usize {
        self.props.get("chosen").and_then(J::as_u64).unwrap_or_default() as usize
    }

    // Checks know the preferred presentation. Only the kit can measure
    // the labels and fold segments into a menu when the window narrows.
    fn uses_menu(&self) -> bool {
        match self.props.get("presentation").and_then(J::as_str) {
            Some("menu") => true,
            Some("segments") => false,
            _ => options(self).len() > 4,
        }
    }

    // The kit consumes these keys even at a limit. It calls change only
    // when the value moves, using the current frame's range and step.
    fn arrow(&self, key: &str) -> Option<InputAction> {
        let next = match self.kind.as_str() {
            "Slider" => {
                let parameter = |key: &str| self.props.get(key)?.as_f64().map(|n| (n as f32).clamp(f32::MIN / 2., f32::MAX / 2.));
                let lo = parameter("from").unwrap_or(0.);
                let hi = parameter("to").unwrap_or(1.).max(lo);
                let value = parameter("value").unwrap_or(lo);
                let step = parameter("step").filter(|s| *s > 0.).unwrap_or((hi - lo) / 100.);
                let to = match key {
                    "Left" | "left" | "Down" | "down" => value - step,
                    "Right" | "right" | "Up" | "up" => value + step,
                    "Home" | "home" => lo,
                    "End" | "end" => hi,
                    _ => return None,
                }
                .clamp(lo, hi);
                (to != value).then(|| J::from(to))
            }
            "Choices" if !self.uses_menu() => {
                let chosen = self.chosen();
                let last = options(self).len() - 1;
                let to = match key {
                    "Left" | "left" | "Up" | "up" => chosen.saturating_sub(1).min(last),
                    "Right" | "right" | "Down" | "down" => chosen + usize::from(chosen < last),
                    "Home" | "home" => 0,
                    "End" | "end" => last,
                    _ => return None,
                };
                (to != chosen).then(|| J::from(to))
            }
            _ => return None,
        };
        Some(next.map_or_else(InputAction::default, |value| InputAction::invoke(self.callbacks["change"], vec![value])))
    }

    pub fn menu_caption(&self) -> &str {
        self.props.get("label").and_then(J::as_str).filter(|s| !s.is_empty()).unwrap_or_else(|| self.label())
    }

    fn menu_button(&self, parent: &Node) -> bool {
        self.kind == "Button" && (parent.kind != "TabBar" || self.props.contains_key("selected"))
    }

    fn active_tab(&self) -> Option<&str> {
        if self.kind != "TabBar" {
            return None;
        }
        self.children.iter().find(|n| n.kind == "Button" && n.props.get("away") != Some(&J::Bool(true)) && n.props.get("selected") == Some(&J::Bool(true))).map(|n| n.key.as_str())
    }

    fn menu_item<'a>(&self, view: &'a View, item: &Node, action: &str) -> Option<&'a Node> {
        let menu = self.in_view(view)?;
        if menu.menu_caption() != self.menu_caption() || menu.active_tab() != self.active_tab() || menu.props.get("disabled") == Some(&J::Bool(true)) {
            return None;
        }
        let selected = |n: &Node| n.props.get("selected") == Some(&J::Bool(true));
        menu.children.iter().find(|n| {
            item.same_control(n)
                && n.menu_button(menu)
                && !["disabled", "away", "hidden"].iter().any(|&key| n.props.get(key) == Some(&J::Bool(true)))
                && item.menu_caption() == n.menu_caption()
                && selected(item) == selected(n)
                && ["press", "double_press"].into_iter().find(|name| n.callbacks.contains_key(*name)) == Some(action)
        })
    }

    // Committing a count can replace the options or reorder the rows
    // while keeping the control and its callback at the same source span.
    fn keeps_pick(&self, current: &Node, event: &str, args: &mut [J]) -> bool {
        let index = || usize::try_from(args.first()?.as_u64()?).ok();
        let at = |name: &str, i: usize| self.props.get(name)?.get(i);
        let unchanged = |name: &str, i: usize| at(name, i) == current.props.get(name).and_then(|values| values.get(i));
        match (self.kind.as_str(), event) {
            ("ToggleMatrix", "change") => toggle_matrix::rebind(self, current, args),
            ("Choices", "change") => index().is_some_and(|i| i < options(self).len()) && self.label() == current.label() && self.chosen() == current.chosen() && options(self) == options(current),
            ("Breakdown", "select_key") => {
                args.first().is_some_and(|key| key.is_string() && [self, current].iter().all(|node| node.props.get("keys").and_then(J::as_array).is_some_and(|keys| keys.contains(key))))
            }
            ("Breakdown", "select") => index().is_some_and(|i| at("labels", i).is_some() && ["labels", "amounts", "groups", "keys"].iter().all(|name| unchanged(name, i))),
            ("ListItem", "press" | "double_press") => self.list_signature() == current.list_signature(),
            ("DataTable", "pick") => self.props.get("order_revision").is_some_and(|revision| revision.is_u64() && current.props.get("order_revision") == Some(revision)),
            (_, "choose") => index().is_some_and(|i| at("context", i).is_some_and(J::is_string) && unchanged("context", i)),
            _ => true,
        }
    }

    fn in_view<'a>(&self, view: &'a View) -> Option<&'a Node> {
        view.visible_nodes().find(|n| self.same_control(n))
    }

    fn same_control(&self, n: &Node) -> bool {
        n.key == self.key && n.kind == self.kind && n.start == self.start && n.end == self.end
    }

    fn item_key(&self, cursor: &mut ListCursor, command: &str) -> Option<(InputAction, &Node)> {
        let i = cursor.index;
        let destination = match command {
            "up" | "Up" => self.items().rfind(|(index, _)| *index < i),
            "down" | "Down" => self.items().find(|(index, _)| *index > i),
            "Home" => self.items().next(),
            "End" => self.items().next_back(),
            "Enter" | "Space" => {
                let Some((_, item)) = self.items().find(|(_, row)| cursor.follows(row)) else {
                    return Some((InputAction::default(), self));
                };
                if !self.keyboard_list() {
                    return Some((InputAction::default(), self));
                }
                return Some((item.item_action(self, command)?, item));
            }
            _ => return None,
        };
        // A new slice can reveal an embedded control. Leave it in view
        // until Tab moves focus into that control.
        if !self.keyboard_list() {
            return Some((InputAction::default(), self));
        }
        if let Some(action) = cursor.request(self, command, destination.is_some()) {
            return Some((action, self));
        }
        if let Some(item) = destination {
            cursor.place(item);
        }
        Some((InputAction::default(), self))
    }

    fn item_row<'a>(&self, child: &'a Node) -> &'a Node {
        if self.kind == "Rows"
            && let [row] = child.children.as_slice()
        {
            row
        } else {
            child
        }
    }

    fn items(&self) -> impl DoubleEndedIterator<Item = (usize, &Node)> {
        self.children.iter().enumerate().filter_map(move |(i, child)| {
            let row = self.item_row(child);
            let i = if self.kind == "Rows" { child.props.get("row")?.as_u64()? as usize } else { i };
            (row.kind == "ListItem" && row.press_action().is_some() && !row.unavailable()).then_some((i, row))
        })
    }

    pub(crate) fn unavailable(&self) -> bool {
        ["hidden", "away", "disabled", "secret"].iter().any(|&key| self.props.get(key) == Some(&J::Bool(true)))
    }

    fn nested_control(&self) -> bool {
        self.props.get("away") != Some(&J::Bool(true))
            && self.props.get("hidden") != Some(&J::Bool(true))
            && !matches!(self.kind.as_str(), "Title" | "Commands")
            && (!self.callbacks.is_empty() || self.props.contains_key("drag") || self.needs_row_tab_order() || self.children.iter().any(Self::nested_control))
    }

    fn keyboard_list(&self) -> bool {
        if !matches!(self.kind.as_str(), "ItemList" | "Rows") || self.unavailable() || !self.callbacks.is_empty() {
            return false;
        }
        // Disabled rows have no callback, but inactive_row records that
        // they would have one. A read-only list should not capture Tab.
        let unloaded = || {
            ListEntry::read(self).is_some_and(|entry| entry.count > entry.page.len())
                && self.children.iter().any(|child| {
                    let row = self.item_row(child);
                    row.kind == "ListItem" && row.props.get("inactive_row") == Some(&J::Bool(true)) && !["away", "hidden", "secret"].iter().any(|&k| row.props.get(k) == Some(&J::Bool(true)))
                })
        };
        (self.items().next().is_some() || unloaded()) && self.plain_items()
    }

    fn plain_items(&self) -> bool {
        self.children.iter().all(|child| {
            let row = self.item_row(child);
            if row.props.get("away") == Some(&J::Bool(true)) || row.props.get("hidden") == Some(&J::Bool(true)) {
                true
            } else if row.kind == "ListItem" {
                !row.children.iter().any(Self::nested_control) && (row.press_action().is_some() || !row.nested_control())
            } else {
                !row.nested_control()
            }
        })
    }

    // A generated key can name a different row after a press. Match the
    // source and visible caption as well as the key.
    fn list_signature(&self) -> u64 {
        fn describe(n: &Node, hash: &mut DefaultHasher) {
            (n.start, n.end, &n.kind, n.label(), n.text(), n.props.get("identity").and_then(J::as_str)).hash(hash);
            for child in &n.children {
                if !child.unavailable() {
                    describe(child, hash);
                }
            }
        }
        let mut hash = DefaultHasher::new();
        if self.field_origin().is_none() && !self.label().is_empty() {
            (self.start, self.end, self.label(), self.props.get("identity").and_then(J::as_str)).hash(&mut hash);
        } else {
            describe(self, &mut hash);
        }
        hash.finish()
    }

    fn requests_focus(&self) -> bool {
        self.props.get("focus") == Some(&J::Bool(true)) && self.callbacks.contains_key("change")
    }

    fn tab_stop(&self) -> bool {
        let handles = |event: &str| self.callbacks.contains_key(event);
        match self.kind.as_str() {
            "Field" | "Editor" | "Stepper" | "DatePicker" | "Check" | "Switch" | "Slider" => handles("change"),
            "Choices" => handles("change") && !options(self).is_empty(),
            "ToggleMatrix" => self.props.get("disabled") != Some(&J::Bool(true)) && self.toggle_cell_value(0, 0).is_some(),
            "CommandMenu" => self.children.iter().any(|n| n.kind == "Button" && n.props.get("hidden") != Some(&J::Bool(true)) && n.tab_stop()),
            "Breakdown" if self.props.contains_key("sum") => !self.children.is_empty() && self.props.get("disabled") != Some(&J::Bool(true)),
            "Breakdown" => handles("select") && !options(self).is_empty(),
            _ => self.press_action().is_some(),
        }
    }

    fn press_action(&self) -> Option<u64> {
        self.callbacks.get("press").or_else(|| self.callbacks.get("double_press")).copied()
    }

    fn item_action(&self, list: &Node, key: &str) -> Option<InputAction> {
        let mut action = InputAction::invoke(self.press_action()?, vec![]);
        if key == "Enter" && self.callbacks.contains_key("press") && self.callbacks.contains_key("double_press") {
            action.follow_up = Some(Arc::new(ListTarget::new(list, self)));
        }
        Some(action)
    }

    fn activation(&self, key: &str, view: &View) -> Option<InputAction> {
        // Space clicks the focused kit control. Enter reaches the window
        // default unless a row or another custom control takes it first.
        match self.kind.as_str() {
            "Button" | "Check" | "Switch" | "CommandMenu" if key == "Enter" => return None,
            "Check" | "Switch" => return Some(InputAction::invoke(self.callbacks["change"], vec![J::Bool(self.props.get("on") != Some(&J::Bool(true)))])),
            "CommandMenu" => return Some(InputAction::default()),
            "ListItem" if key == "Enter" && self.callbacks.contains_key("press") && self.callbacks.contains_key("double_press") => {
                if let Some(list) = view.item_list(self) {
                    return self.item_action(list, key);
                }
            }
            _ => {}
        }
        let action = if key == "Enter" { self.callbacks.get("double_press").copied().or_else(|| self.press_action()) } else { self.press_action() };
        action.map(|id| InputAction::invoke(id, vec![]))
    }

    fn live_count(&self) -> bool {
        self.kind == "Stepper" && self.props.get("live") == Some(&J::Bool(true)) && self.callbacks.contains_key("change")
    }

    fn field_origin(&self) -> Option<(u32, u32)> {
        let named = self.props.get("id").or_else(|| self.props.get("key")).and_then(J::as_str).is_some_and(|s| !s.is_empty());
        (!named).then_some((self.start, self.end))
    }

    fn input_role(&self, readout: bool) -> InputRole {
        match self.kind.as_str() {
            "Stepper" => InputRole::Stepper,
            "Editor" => InputRole::Editor,
            _ if readout => InputRole::Readout,
            _ if self.props.get("secret") == Some(&J::Bool(true)) => InputRole::Password,
            _ => InputRole::Field,
        }
    }

    fn input_target(&self, readout: bool) -> FocusTarget {
        if self.kind == "DatePicker" { FocusTarget::Date { key: self.field_key(), month: false } } else { FocusTarget::Field(self.field_key(), self.input_role(readout)) }
    }

    fn field_key(&self) -> FieldKey {
        (self.key.clone(), self.field_origin())
    }

    fn matches_field(&self, key: &FieldKey) -> bool {
        self.key == key.0 && self.field_origin() == key.1
    }

    fn parse_count(&self, text: &str) -> Option<i64> {
        let integer = |key: &str| self.props.get(key)?.as_i64();
        let value = text.trim().parse().ok()?;
        (integer("from")?..=integer("to")?).contains(&value).then_some(value)
    }

    fn input(&self, text: String, display: Option<bool>, focus: &mut InputFocus) -> Res<InputAction> {
        let Some(&id) = self.callbacks.get("change") else { return stop("That field is read-only.") };
        if self.kind == "DatePicker" {
            return focus.edit_date(self, text);
        }
        if self.kind == "Stepper" {
            let integer = |key: &str| self.props.get(key).and_then(J::as_i64);
            let count = self.parse_count(&text);
            if self.live_count() {
                let key = self.field_key();
                let previous = if focus.counts.get(&key).is_some_and(|draft| draft.invalid) { None } else { self.parse_count(self.text()) };
                if count.is_some_and(|value| value.to_string() == text) {
                    focus.counts.remove(&key);
                } else {
                    focus.counts.insert(key, CountDraft { text, invalid: count.is_none() });
                }
                // Correcting an invalid entry can restore the previous number.
                // Compare the two spellings by their value and validity.
                if count == previous {
                    return Ok(InputAction::default());
                }
            } else if count.is_none() || count == integer("value") {
                return Ok(InputAction::default());
            }
            return Ok(InputAction::invoke(id, vec![count.map_or(J::Null, J::from)]));
        }
        if display.is_none() {
            focus.edits.record(self, &text);
        }
        Ok(InputAction::invoke(id, vec![J::String(text)]))
    }
}
