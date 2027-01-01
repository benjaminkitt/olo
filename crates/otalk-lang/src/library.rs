//! Standard library metadata (functions, UI elements, built-in kinds, and events) shared by the
//! compiler, runtime, and guide.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::ast::{Expr, Sort, TypeExpr, TypeKind};
use crate::bindings::{CheckOperation, Control};
use crate::parse::{parse, parse_params, parse_type};
use crate::types::{Enum, Field, Record, Type, Types};

pub const PRELUDE: &str = include_str!("prelude.otalk");
const LIBRARY: &str = include_str!("library.txt");
const ELEMENTS: &str = concat!(include_str!("elements.txt"), "\n", include_str!("document_parts.txt"));

pub const MAX_CONTEXT_ITEMS: usize = 32;
pub const MAX_CONTEXT_LABEL_BYTES: usize = 160;
pub const MAX_DRAG_BYTES: usize = 1024;
pub const REMOTE_RESOLUTIONS: [&str; 3] = ["1280x800", "1600x900", "1920x1080"];

/// A new composition and an earlier release of the same editor share
/// their document state, mode names and action permissions.
pub fn document_kind(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "draw" => "VectorCanvas",
        "recorder" => "WaveEditor",
        "tables" => "SheetEditor",
        "compare" => "ComparisonView",
        "databases" => "DatabaseBrowser",
        "fontbook" => "FontBrowser",
        "paint" => "PaintCanvas",
        _ => return None,
    })
}

/// The generator appends document_parts.txt after all standalone controls.
pub fn document_part(kind: &str) -> bool {
    Control::lookup(kind).is_some_and(|c| c as u16 >= Control::ToolStrip as u16)
}

/// The only values a native editor can report to an OTalk layer.
pub fn workspace_choice(kind: &str, choice: &str) -> bool {
    match kind {
        "VectorCanvas" => matches!(
            choice,
            "select"
                | "rectangle"
                | "ellipse"
                | "diamond"
                | "line"
                | "arrow"
                | "text"
                | "pen"
                | "nodes"
                | "elbow"
                | "pan"
                | "library"
                | "guides"
                | "square"
                | "circle"
                | "straight"
                | "horizontal-guide"
                | "direct"
        ),
        "WaveEditor" => matches!(choice, "linear" | "auto" | "quiet") || recorder_panel(choice),
        "SheetEditor" => matches!(choice, "values" | "formulas" | "format" | "data" | "charts" | "history" | "sheet" | "rules" | "find" | "pivot" | "page"),
        "ComparisonView" => matches!(choice, "files" | "folders" | "images" | "edit" | "unified" | "merge" | "overlay" | "reveal" | "blink" | "difference"),
        "DatabaseBrowser" => matches!(choice, "browse" | "schema" | "query"),
        "FontBrowser" => matches!(choice, "specimen" | "glyphs" | "info" | "compare" | "pair" | "interface"),
        "PaintCanvas" => matches!(
            choice,
            "brush" | "pixel" | "line" | "box" | "erase" | "fill" | "pick" | "select" | "move" | "ellipse" | "lasso" | "wand" | "color" | "gradient" | "airbrush" | "clone" | "smudge" | "text" | "pan"
        ),
        _ => false,
    }
}

fn recorder_panel(panel: &str) -> bool {
    matches!(panel, "tracks" | "input" | "mixer" | "effects" | "markers" | "transcript" | "library" | "history")
}

/// Draw and Paint keep the grid and stroke width in their toolbars.
/// Changing the tool on the canvas leaves those settings alone.
pub fn workspace_mode(kind: &str, mode: &str) -> bool {
    match kind {
        "VectorCanvas" => {
            let (tool, snap) = mode.split_once(':').unwrap_or((mode, "grid"));
            workspace_choice(kind, tool) && matches!(snap, "grid" | "smart" | "grid-smart")
        }
        "WaveEditor" => {
            let (scale, panel) = mode.split_once(':').unwrap_or((mode, "tracks"));
            matches!(scale, "linear" | "auto" | "quiet") && recorder_panel(panel)
        }
        "FontBrowser" => workspace_choice(kind, mode) || matches!(mode, "compare:languages" | "compare:figures" | "pair:editorial"),
        "PaintCanvas" => mode.split_once('/').is_some_and(|(tool, width)| workspace_choice(kind, tool) && matches!(width, "1" | "3" | "5" | "9" | "15" | "25" | "49")),
        _ => workspace_choice(kind, mode),
    }
}

/// A literal, a value computed during a saved check and a mode sent to
/// a running editor must choose from the same set of tools.
pub fn check_document_mode(provider: &str, mode: &str) -> Result<(), &'static str> {
    let Some(kind) = document_kind(provider) else {
        return Err("Choose draw, recorder, tables, compare, databases, fontbook or paint for `DocumentModel`.");
    };
    if workspace_mode(kind, mode) {
        return Ok(());
    }
    Err(match provider {
        "draw" => "Choose a drawing tool such as `select`, `pen` or `rectangle:grid`.",
        "recorder" => "Choose `linear`, `auto` or `quiet`, optionally with a panel such as `auto:mixer`.",
        "tables" => "Choose a sheet mode such as `values`, `formulas` or `charts`.",
        "compare" => "Choose a comparison mode such as `files`, `folders` or `images`.",
        "databases" => "Choose `browse`, `schema` or `query` for a database.",
        "fontbook" => "Choose a font preview such as `specimen`, `glyphs` or `info`.",
        _ => "Give the painting tool a width, for example `brush/5` or `pixel/1`.",
    })
}

/// The compiler checks literals. The kit checks values computed by a view.
pub fn valid_context_label(label: &str) -> bool {
    label.len() <= MAX_CONTEXT_LABEL_BYTES && !label.trim().is_empty() && !label.contains(char::is_control)
}

pub fn valid_drag_text(text: &str) -> bool {
    (1..=MAX_DRAG_BYTES).contains(&text.len())
}

pub struct Param {
    pub name: Arc<str>,
    pub ty: Type,
    pub default: Option<Expr>,
}

pub struct Entry {
    pub check: Option<CheckOperation>,
    /// Runtime dispatch key (such as `"List.map"` or `"check screen.has"`).
    pub key: String,
    /// Earliest host API that accepts this signature.
    pub since: u32,
    /// Declared capability checked before calling the host.
    pub permission: Option<&'static str>,
    pub sort: Sort,
    /// True if this method mutates its receiver in place.
    pub changes: bool,
    /// Receiver type for methods, or `None` for free functions.
    pub on: Option<Type>,
    pub module: Option<Arc<str>>,
    pub name: Arc<str>,
    /// True for zero-argument properties accessed without parentheses (such as `list.count`).
    pub property: bool,
    pub params: Vec<Param>,
    pub result: Type,
    pub topic: usize,
    pub signature: &'static str,
    pub doc: &'static str,
}

/// A task launched by an action starts asynchronously. Direct calls use
/// the contexts below. The checker and the operation browser share them.
pub fn contexts(sort: Sort) -> &'static [Sort] {
    match sort {
        Sort::Fn => &[Sort::Fn, Sort::View, Sort::Action, Sort::Task, Sort::Check],
        Sort::Action => &[Sort::Action, Sort::Task],
        Sort::Task => &[Sort::Task],
        Sort::View => &[Sort::View],
        Sort::Check => &[Sort::Check],
    }
}

pub struct ElementArg {
    pub name: Arc<str>,
    pub ty: Type,
    pub doc: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Children {
    None,
    View,
}

pub struct Element {
    pub control: Control,
    required: Vec<&'static str>,
    pub name: Arc<str>,
    /// Element-specific arguments first (in positional order), followed by common layout arguments.
    pub args: Vec<ElementArg>,
    pub own: usize,
    pub children: Children,
    pub signature: &'static str,
    pub doc: &'static str,
}

impl Element {
    pub fn required(&self) -> &[&'static str] {
        &self.required
    }

    pub fn arg(&self, name: &str) -> Option<usize> {
        self.args.iter().position(|a| &*a.name == name)
    }
}

pub struct EventInfo {
    pub reads_kind: bool,
    pub name: &'static str,
    pub params: Vec<Type>,
    pub signature: &'static str,
    pub doc: &'static str,
}

use crate::bindings::QUERIES;
pub use crate::bindings::{ProviderMethod, Query};

pub struct Library {
    pub queries: &'static [ProviderMethod],
    pub types: Types,
    /// Default field expressions for built-in records.
    pub defaults: Vec<(u16, u16, Expr)>,
    pub topics: Vec<&'static str>,
    pub entries: Vec<Entry>,
    pub free: HashMap<Arc<str>, Vec<usize>>,
    pub modules: HashMap<Arc<str>, HashMap<Arc<str>, Vec<usize>>>,
    pub methods: HashMap<Arc<str>, Vec<usize>>,
    pub elements: Vec<Element>,
    pub every: Vec<(&'static str, &'static str, &'static str)>,
    pub stack: Vec<(&'static str, &'static str, &'static str)>,
    pub events: Vec<EventInfo>,
}

const EVENTS: &[(&str, &str, &str)] = &[
    ("open", "", "The app was just opened, or was opened again while it had no window"),
    ("close", "", "The app is about to be closed"),
    ("about", "", "The user chose About in the window’s first menu"),
    ("updated", "", "A new version of the app replaced the running one, for example after a value in its spec was picked"),
    ("frame", "Num", "Before every frame, with the seconds since the last one. Add `when …` so it stops while nothing moves"),
    ("every", "", "At a regular interval, as in `on every 5s { … }`"),
    ("key", "Key", "A key was pressed and no element handled it"),
    ("key_up", "Key", "A key was released"),
    ("copy", "", "The user copied, with Ctrl+C or from a menu, and no field has a selection. Respond with `clipboard.put(…)`"),
    ("cut", "", "The same for Ctrl+X. Remove what you put on the clipboard"),
    ("paste", "Clip", "The user pasted, and no field has the focus. Provides the clipboard contents"),
    ("undo", "", "The user chose Undo outside a text field. Checks can press Ctrl+Z"),
    ("redo", "", "The user chose Redo outside a text field. Checks can press Ctrl+Shift+Z or Ctrl+Y"),
    ("focus", "", "The window became active"),
    ("blur", "", "Another window became active, or this one was turned over"),
    ("changed", "Thing", "Another app or the user added or changed an item of this kind, as in `on changed Event(e)`"),
    ("deleted", "Thing", "Another app or the user deleted an item of this kind, as in `on deleted Event(e)`"),
    ("drop", "List<File>", "The user dropped files on the window, or chose them"),
    (
        "open_file",
        "File",
        "A file of a type listed in `opens` should be opened, as in `opens \"txt\"`. The app may read it \
         and save changes to it",
    ),
];

/// Canonical key names recognized by `on key` and checks.
pub const KEYS: &[&str] = &[
    "Left",
    "Right",
    "Up",
    "Down",
    "Space",
    "Enter",
    "Escape",
    "Tab",
    "Backspace",
    "Delete",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "Insert",
    "Shift",
    "Ctrl",
    "Alt",
    "F1",
    "F2",
    "F3",
    "F4",
    "F5",
    "F6",
    "F7",
    "F8",
    "F9",
    "F10",
    "F11",
    "F12",
    "Print",
    "VolumeUp",
    "VolumeDown",
    "VolumeMute",
    "BrightnessUp",
    "BrightnessDown",
    "Play",
    "Next",
    "Previous",
];

pub fn key_name(name: &str) -> Option<&'static str> {
    KEYS.iter().find(|k| **k == name).copied()
}

/// Maps common key-name aliases from other platforms to canonical Olo key names.
pub fn meant_key(name: &str) -> Option<&'static str> {
    Some(match name {
        "ArrowLeft" | "left" => "Left",
        "ArrowRight" | "right" => "Right",
        "ArrowUp" | "up" => "Up",
        "ArrowDown" | "down" => "Down",
        " " | "space" | "Spacebar" => "Space",
        "Return" | "enter" => "Enter",
        "Esc" | "escape" | "esc" => "Escape",
        _ => return None,
    })
}

pub fn library() -> &'static Library {
    static LIB: OnceLock<Library> = OnceLock::new();
    LIB.get_or_init(build)
}

/// Resolves a parsed `TypeExpr` into a concrete `Type`.
pub fn resolve(types: &Types, t: &TypeExpr) -> Result<Type, String> {
    match &t.kind {
        TypeKind::Option(t) => Ok(Type::option(resolve(types, t)?)),
        TypeKind::Pair(all) => {
            let all: Vec<Type> = all.iter().map(|t| resolve(types, t)).collect::<Result<_, _>>()?;
            let name = types.pair_name(&all);
            types.record(&name).map(Type::Record).ok_or_else(|| format!("There is no type {name} here."))
        }
        TypeKind::Fn(p, r) => {
            let p: Result<Vec<_>, _> = p.iter().map(|t| resolve(types, t)).collect();
            Ok(Type::Fn(p?.into(), Arc::new(resolve(types, r)?)))
        }
        TypeKind::Named(n, args) => {
            let count = |want: usize| {
                if args.len() == want {
                    Ok(())
                } else {
                    Err(match want {
                        0 => format!("`{}` takes no type in `<…>`.", &**n),
                        1 => format!("Say what `{0}` holds, as in `{0}<Text>`.", &**n),
                        _ => "A map needs two types, as in `Map<Text, Int>`.".to_string(),
                    })
                }
            };
            let plain = |t: Type| count(0).map(|()| t);
            match &**n {
                "Int" => plain(Type::Int),
                "Num" => plain(Type::Num),
                "Text" => plain(Type::Text),
                "Bool" => plain(Type::Bool),
                "Time" => plain(Type::Time),
                "Date" => plain(Type::Date),
                "Duration" => plain(Type::Duration),
                "Color" => plain(Type::Color),
                "Picture" => plain(Type::Picture),
                "File" => plain(Type::File),
                "Json" => plain(Type::Json),
                "Nothing" => plain(Type::Nothing),
                "View" => plain(Type::View),
                "List" => {
                    count(1)?;
                    Ok(Type::list(resolve(types, &args[0])?))
                }
                "Option" => {
                    count(1)?;
                    Ok(Type::option(resolve(types, &args[0])?))
                }
                "Map" => {
                    count(2)?;
                    Ok(Type::Map(Arc::new(resolve(types, &args[0])?), Arc::new(resolve(types, &args[1])?)))
                }
                "Id" => {
                    count(1)?;
                    match resolve(types, &args[0])? {
                        Type::Record(i) if types.records[i as usize].shared => Ok(Type::Id(i)),
                        _ => Err("`Id<…>` is for a kind in your data, such as `Id<Event>`.".into()),
                    }
                }
                name => {
                    if let Some(i) = types.record(name) {
                        return plain(Type::Record(i));
                    }
                    if let Some(i) = types.enumeration(name) {
                        return plain(Type::Enum(i));
                    }
                    let mut c = name.chars();
                    match (c.next(), c.next()) {
                        (Some(v @ ('T' | 'U' | 'K' | 'V' | 'N')), None) => Ok(Type::Var(v)),
                        _ => Err(format!("There is no type called `{name}`.")),
                    }
                }
            }
        }
    }
}

pub const TYPE_NAMES: &[&str] = &["Int", "Num", "Text", "Bool", "Time", "Date", "Duration", "Color", "Picture", "File", "Json", "List", "Map", "Id"];

fn base_types() -> (Types, Vec<(u16, u16, Expr)>) {
    let source = PRELUDE;
    let (file, problems) = parse(source);
    assert!(problems.is_empty(), "{}", crate::problem::show_all(&problems, source));
    let mut types = Types::default();
    for r in file.kinds.iter().chain(&file.records) {
        types.records.push(Record { name: r.name.text.clone(), own: true, ..Default::default() });
    }
    for (i, _) in file.kinds.iter().enumerate() {
        types.records[i].shared = true;
    }
    for e in &file.enums {
        types.enums.push(Enum { name: e.name.text.clone(), cases: Vec::new(), own: true });
    }
    let mut defaults = Vec::new();
    for (i, r) in file.kinds.iter().chain(&file.records).enumerate() {
        let mut fields = Vec::new();
        for (j, f) in r.fields.iter().enumerate() {
            let ty = resolve(&types, &f.ty).unwrap_or_else(|e| panic!("{}: {e}", &*r.name));
            if let Some(d) = &f.default {
                defaults.push((i as u16, j as u16, d.clone()));
            }
            fields.push(Field { name: f.name.text.clone(), ty, default: f.default.as_ref().map(|_| u32::MAX), about: f.about.clone(), extra: false });
        }
        if types.records[i].shared {
            fields.extend(hidden_fields(i as u16));
        }
        types.records[i].fields = fields;
    }
    for (i, e) in file.enums.iter().enumerate() {
        types.enums[i].cases = e.cases.iter().map(|(n, _)| (n.text.clone(), Vec::new())).collect();
    }
    for (i, r) in file.kinds.iter().enumerate() {
        let rules = r.rules.iter().map(|r| {
            let kind = &types.records[i];
            crate::rules::check(r, &types, kind, source).unwrap_or_else(|p| panic!("{}: {p:?}", &*kind.name))
        });
        types.records[i].rules = rules.collect();
    }
    (types, defaults)
}

pub fn hidden_fields(kind: u16) -> [Field; 2] {
    [
        Field { name: "id".into(), ty: Type::Id(kind), default: Some(u32::MAX), about: None, extra: false },
        Field { name: "waiting".into(), ty: Type::Bool, default: Some(u32::MAX), about: None, extra: false },
    ]
}

fn split_doc(line: &'static str) -> (&'static str, &'static str) {
    line.split_once(" | ").unwrap_or_else(|| panic!("no description: {line}"))
}

fn build() -> Library {
    let (types, defaults) = base_types();
    let mut lib = Library {
        queries: QUERIES,
        types,
        defaults,
        topics: Vec::new(),
        entries: Vec::new(),
        free: HashMap::new(),
        modules: HashMap::new(),
        methods: HashMap::new(),
        elements: Vec::new(),
        every: Vec::new(),
        stack: Vec::new(),
        events: Vec::new(),
    };
    for line in LIBRARY.lines().filter(|l| !l.is_empty()) {
        if let Some(t) = line.strip_prefix("# ") {
            lib.topics.push(t);
            continue;
        }
        let (signature, doc) = split_doc(line);
        let (mut sort, mut changes, mut rest) = (Sort::Fn, false, signature);
        if let Some((word, r)) = signature.split_once(' ') {
            let known = match word {
                "fn" => Some(Sort::Fn),
                "action" => Some(Sort::Action),
                "task" => Some(Sort::Task),
                "check" => Some(Sort::Check),
                "mut" => {
                    changes = true;
                    Some(Sort::Fn)
                }
                _ => None,
            };
            if let Some(s) = known {
                (sort, rest) = (s, r);
            }
        }
        let paren = rest.find('(');
        let head = &rest[..paren.unwrap_or(rest.len()).min(rest.find(" ->").unwrap_or(rest.len()))];
        let property = paren.is_none_or(|p| p > head.len());
        let tail = &rest[head.len()..];
        let (on, name) = match head.rsplit_once('.') {
            Some((a, b)) => (Some(a), b),
            None => (None, head),
        };
        let (params, result) = if property {
            let ty = parse_type(tail.trim_start_matches(" -> ")).unwrap_or_else(|p| panic!("{line}: {}", p.say));
            (Vec::new(), Some(ty))
        } else {
            parse_params(tail).unwrap_or_else(|p| panic!("{line}: {}", p.say))
        };
        let real = |t: &TypeExpr| resolve(&lib.types, t).unwrap_or_else(|e| panic!("{line}: {e}"));
        let result = result.as_ref().map_or(Type::Nothing, real);
        let params = params.iter().map(|p| Param { name: p.name.text.clone(), ty: real(&p.ty), default: p.default.clone() });
        let params: Vec<Param> = params.collect();
        let id = lib.entries.len();
        let name: Arc<str> = name.into();
        let (mut module, mut receiver, mut key) = (None, None, name.to_string());
        match on {
            Some(m) if m.starts_with(|c: char| c.is_lowercase()) => {
                let m: Arc<str> = m.into();
                lib.modules.entry(m.clone()).or_default().entry(name.clone()).or_default().push(id);
                key = format!("{m}.{name}");
                module = Some(m);
            }
            Some(t) => {
                let t = parse_type(t).unwrap_or_else(|p| panic!("{line}: {}", p.say));
                receiver = Some(real(&t));
                let TypeKind::Named(n, _) = &t.kind else { panic!("{line}") };
                key = format!("{}.{name}", &**n);
                lib.methods.entry(name.clone()).or_default().push(id);
            }
            None => lib.free.entry(name.clone()).or_default().push(id),
        }
        // Allow overloaded signatures with the same name on one type (such as `sorted` and
        // `sorted(by:)`).
        if sort == Sort::Check {
            key = format!("check {key}");
        }
        if lib.entries.iter().any(|e: &Entry| e.key == key) {
            key = format!("{key} {}", params.first().map_or("", |p| &p.name));
        }
        assert!(!lib.entries.iter().any(|e| e.key == key), "{key} is in the library twice");
        let (permission, doc) = match doc.strip_prefix("needs ") {
            Some(s) => {
                let (grant, text) = split_doc(s);
                assert!(crate::access::PLAIN.iter().any(|(name, _)| *name == grant), "Invalid permission {grant}");
                (Some(grant), text)
            }
            None => (None, doc),
        };
        let check = CheckOperation::from_index(id as u16);
        assert_eq!(check.map(CheckOperation::name), key.strip_prefix("check "));
        lib.entries.push(Entry { check, permission, since: 1, key, sort, changes, on: receiver, module, name, property, params, result, topic: lib.topics.len() - 1, signature, doc });
    }
    let mut part = "";
    for line in ELEMENTS.lines().filter(|l| !l.is_empty()) {
        if let Some(t) = line.strip_prefix("# ") {
            part = t;
            continue;
        }
        let (signature, doc) = split_doc(line);
        if part != "elements" {
            let (name, ty) = signature.split_once(": ").expect("name: type");
            if part == "every" { &mut lib.every } else { &mut lib.stack }.push((name, ty, doc));
            continue;
        }
        let (name, rest) = signature.split_once('(').expect("(");
        let (args, after) = rest.rsplit_once(')').expect(")");
        let children = match after.trim() {
            "" => Children::None,
            "{ }" => Children::View,
            _ => panic!("{line}"),
        };
        let mut list: Vec<ElementArg> = Vec::new();
        let mut put = |name: &str, ty: &str, doc: &'static str, own: bool| {
            let t = parse_type(ty).unwrap_or_else(|p| panic!("{line}: {}", p.say));
            let ty = resolve(&lib.types, &t).unwrap_or_else(|e| panic!("{line}: {e}"));
            // Element-specific argument definitions override shared common element arguments.
            if own || !list.iter().any(|a| &*a.name == name) {
                list.push(ElementArg { name: name.into(), ty, doc });
            }
        };
        let mut own = 0;
        let plain = args.replace("..stack", "");
        for a in split_args(&plain) {
            let (name, ty) = a.split_once(": ").expect("name: type");
            put(name, ty, "", true);
            own += 1;
        }
        if args.contains("..stack") {
            for (n, t, d) in &lib.stack {
                put(n, t, d, false);
            }
        }
        for (n, t, d) in &lib.every {
            // A check may locate the native chooser. Only its owner
            // can supply its label, handle a press or use a login.
            if name != "SavedLogin" || *n == "id" {
                put(n, t, d, false);
            }
        }
        let (required, doc) = match doc.strip_prefix("requires ") {
            Some(s) => {
                let (names, text) = split_doc(s);
                (names.split_whitespace().collect(), text)
            }
            None => (Vec::new(), doc),
        };
        let control = Control::from_index(lib.elements.len() as u16).expect("generated control");
        assert_eq!(control.name(), name);
        lib.elements.push(Element { control, required, name: name.into(), args: list, own, children, signature, doc });
    }
    for (name, params, doc) in EVENTS {
        let reads_kind = *params == "Thing";
        let params = match *params {
            "" | "Thing" => Vec::new(),
            t => vec![resolve(&lib.types, &parse_type(t).expect("a type")).expect("a type")],
        };
        lib.events.push(EventInfo { reads_kind, name, params, signature: name, doc });
    }
    lib
}

/// Splits a comma-separated signature list at top-level commas outside parentheses/brackets.
fn split_args(s: &str) -> Vec<&str> {
    let (mut out, mut depth, mut from) = (Vec::new(), 0, 0);
    for (i, c) in s.char_indices() {
        match c {
            '(' | '<' => depth += 1,
            ')' => depth -= 1,
            // Ignore `>` when part of a `->` return-type arrow.
            '>' if !s[..i].ends_with('-') => depth -= 1,
            ',' if depth == 0 => {
                out.push(s[from..i].trim());
                from = i + 1;
            }
            _ => {}
        }
    }
    out.push(s[from..].trim());
    out.retain(|a| !a.is_empty());
    out
}

/// Maps familiar method/function names from other languages to their Olo equivalents for fix
/// suggestions.
pub fn alias(name: &str) -> Option<&'static str> {
    Some(match name {
        "length" | "len" | "size" | "isize" => "count",
        "append" | "push" | "push_back" => "add",
        "extend" | "append_all" => "add_all",
        "isEmpty" | "empty" => "is_empty",
        "where" | "filtered" | "select" | "keep" => "filter",
        "first_where" | "firstWhere" => "find",
        "find_index" | "findIndex" | "first_index" | "firstIndex" => "position",
        "includes" | "has" | "contains_key" | "containsKey" | "has_key" => "contains",
        "indexOf" | "index" => "index_of",
        "sort" | "sort_by" | "sorted_by" | "sortBy" | "order_by" => "sorted",
        "reverse" | "rev" => "reversed",
        "joined" => "join",
        "flatMap" | "flatten" => "flat_map",
        "fold" | "foldl" | "inject" => "reduce",
        "group_by" | "groupBy" | "grouped" => "group",
        "distinct" | "deduplicated" | "uniq" => "unique",
        "toInt" | "to_int" | "as_int" | "parse_int" | "int_value" => "int",
        "toNum" | "to_num" | "to_float" | "toDouble" | "parse_float" => "num",
        "to_lower" | "lowercase" | "lowercased" | "toLowerCase" | "to_lowercase" => "lower",
        "to_upper" | "uppercase" | "uppercased" | "toUpperCase" | "to_uppercase" => "upper",
        "capitalize" | "title_case" => "capitalized",
        "trimmed" | "strip" => "trim",
        "startsWith" | "hasPrefix" | "has_prefix" => "starts_with",
        "endsWith" | "hasSuffix" | "has_suffix" => "ends_with",
        "substring" | "sub" | "substr" => "slice",
        "repeat" | "times" => "repeated",
        "pad_start" | "pad_left" | "padStart" => "pad",
        "format" | "formatted" | "strftime" | "toString" | "to_text" => "show",
        "toISOString" | "to_iso" | "isoformat" | "iso8601" => "iso",
        "to_fixed" | "toFixed" | "decimals" => "fixed",
        "remove_at" | "removeAt" | "delete_at" => "remove",
        "remove_where" | "removeAll" | "retain" => "remove_all",
        "remove_last" | "removeLast" | "pop_back" => "pop",
        "characters" | "chars_list" => "chars",
        "day_of_week" | "dayOfWeek" => "weekday",
        "add_days" | "adding" => "plus",
        "opacity" | "with_alpha" => "alpha",
        "lerp" => "mix",
        "max_by" | "maxBy" => "max",
        "min_by" | "minBy" => "min",
        "sum_by" | "sumBy" | "sum_of" => "sum",
        "prefix" | "limit" => "take",
        "suffix" | "skip" | "dropping" => "drop",
        "every" => "all",
        "some" | "exists" => "any",
        _ => return None,
    })
}

#[cfg(test)]
mod tests;
