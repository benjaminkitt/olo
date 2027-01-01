//! Package catalogs bind captions to their source. A file named “Save”
//! keeps its name even when a button with that label is translated.

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{Arc, LazyLock},
};

use anyhow::{Context as _, Result, ensure};
use olo_kit::{
    style,
    widgets::month::{Day, MONTHS},
    words::{self, Form},
};
use otalk_lang::{
    Program, Span,
    ast::{Block, Expr, ExprKind, Part, StmtKind},
    bindings::Control,
    emit::{Const, Op},
    library::library,
    parse::parse_expr,
    types::Type,
};
use otalk_package::{Draft, Effective, Package, Registry};
use otalk_runtime::{Node, View};
use serde_json::Value;

mod cases;

// Sorted keys give a saved comparison a stable digest across processes.
type Words = BTreeMap<String, String>;
type Sources = BTreeMap<&'static str, &'static str>;

/// Captions for one compiled comparison pane. Keep only the desktop's
/// languages and the source ranges excluded from translation. The preview
/// has no access to the package, the profile or the original layer files.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewCatalog {
    languages: BTreeMap<String, Arc<Words>>,
    layers: Vec<Span>,
    digest: String,
}

impl PreviewCatalog {
    /// Use the publisher's layer translations only with the exact bundled base.
    pub fn new(draft: &Draft, effective: &Effective, bundled: Option<&Package>, layers: impl IntoIterator<Item = (&'static str, &'static str)>) -> Result<Self> {
        let trusted = (!draft.layers.is_empty() && bundled == Some(&draft.base)).then(|| layers.into_iter().collect());
        Self::from_effective(draft, effective, trusted.as_ref())
    }

    /// A New App preview has no layers.
    pub fn base(package: &Package, effective: &Effective, program: &Program) -> Result<Self> {
        effective.verify(program)?;
        Self::capture(package, &effective.source, Vec::new())
    }

    pub(crate) fn from_effective(draft: &Draft, effective: &Effective, sources: Option<&Sources>) -> Result<Self> {
        Self::capture(&draft.base, &effective.source, personal_layers(draft, effective, sources))
    }

    fn capture(package: &Package, source: &str, layers: Vec<Span>) -> Result<Self> {
        let languages = words::LANGUAGES
            .iter()
            .filter_map(|language| {
                let entries = read_words(&package.files, language.code)?;
                (!entries.is_empty()).then(|| (language.code.to_owned(), Arc::new(entries)))
            })
            .collect();
        let mut catalog = Self { languages, layers, digest: String::new() };
        catalog.digest = catalog.fingerprint(source)?;
        Ok(catalog)
    }

    fn fingerprint(&self, source: &str) -> Result<String> {
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &(&self.languages, &self.layers))?;
        hash.update(source.as_bytes());
        Ok(hash.finalize().to_hex().to_string())
    }

    /// Check the saved captions and byte offsets against the pane's program
    /// before using them, even if the window opens in English.
    pub fn validate(&self, program: &Program) -> Result<()> {
        let source = program.source.get(..program.ends).context("Invalid preview source boundary.")?;
        ensure!(self.languages.keys().all(|code| words::LANGUAGES.iter().any(|l| l.code == code)), "Unsupported preview language.");
        let mut end = 0;
        for span in &self.layers {
            ensure!(end <= span.start && !span.of(source).is_empty(), "Invalid preview layer range.");
            end = span.end;
        }
        ensure!(self.fingerprint(source)? == self.digest, "These captions do not match the preview. Open it again.");
        Ok(())
    }

    pub(crate) fn load(&self, language: &str) -> Catalog {
        if language == "en" {
            return Catalog::default();
        }
        let Some(local) = self.languages.get(language) else { return Catalog::default() };
        let mut catalog = Catalog::with_words(self.languages.get("en").cloned().unwrap_or_default(), local.clone(), language);
        catalog.layers.clone_from(&self.layers);
        catalog
    }
}

fn read_words(files: &BTreeMap<String, Vec<u8>>, language: &str) -> Option<Words> {
    serde_json::from_slice(files.get(&format!("catalogs/{language}.json"))?).ok()
}

// A personal edit owns its captions, even if it uses a bundled layer's ID.
// Ranges belonging to checks follow the app source and cannot label a view.
fn personal_layers(draft: &Draft, effective: &Effective, sources: Option<&Sources>) -> Vec<Span> {
    let translated: std::collections::BTreeSet<_> =
        draft.layers.iter().filter(|layer| sources.and_then(|all| all.get(layer.info().id.as_str())).copied() == Some(layer.source())).map(|layer| layer.info().id.as_str()).collect();
    effective.origins().take_while(|(span, _)| (span.start as usize) < effective.source.len()).filter_map(|(span, id)| (!translated.contains(id)).then_some(span)).collect()
}

// Each list starts at zero. The app catalog and the desktop can use different languages.
static NUMBER_WORDS: LazyLock<HashMap<String, Vec<String>>> = LazyLock::new(|| serde_json::from_str(include_str!("../../../data/otalk/number-words.json")).unwrap_or_default());

#[derive(Default)]
pub(crate) struct Catalog {
    english: Arc<Words>,
    language: Arc<Words>,
    number_words: &'static [String],
    composed: Option<String>,
    layers: Vec<Span>,
    bindings: HashMap<(u32, u32), Vec<Binding>>,
    generated: Option<bool>,
    window_language: Option<&'static str>,
}

enum Binding {
    Cases { property: String, names: HashMap<String, String> },
    Caption { property: String, message: Message },
    Headings(BTreeMap<usize, (String, String)>),
    Labels { property: String, labels: BTreeMap<usize, (String, String)> },
}

// The runtime expands a composite before the host knows the language.
// Only copy its translated captions into the parts it generated. The
// reading of a Property or Metric can be the user's own text.
fn translate_parts(children: &mut [Node], property: &str, translated: &str) {
    for child in children {
        let Some((_, part)) = child.key.rsplit_once('/') else { continue };
        let destination = match (property, part) {
            ("question", "question") | ("detail", "detail") | ("label", "label") => "content",
            ("action", "accept") | ("cancel_label", "cancel") => "label",
            ("label", "bar" | "reading") => "name",
            (_, "actions") => {
                translate_parts(&mut child.children, property, translated);
                continue;
            }
            _ => continue,
        };
        child.props.insert(destination.into(), translated.into());
    }
}

impl Binding {
    fn apply(&self, node: &mut Node, number_words: &[String]) {
        match self {
            Self::Cases { property, names } => {
                let translate = |value: &mut Value| {
                    if let Value::String(text) = value
                        && let Some(target) = names.get(text)
                    {
                        text.clone_from(target);
                    }
                };
                match node.props.get_mut(property) {
                    Some(Value::Array(items)) => items.iter_mut().for_each(translate),
                    Some(value) => translate(value),
                    None => {}
                }
            }
            Self::Caption { property, message } => {
                if let Some(Value::String(s)) = node.props.get_mut(property)
                    && let Some(localized) = message.render(s, number_words)
                {
                    if matches!(node.kind.as_str(), "Confirmation" | "Metric" | "Property" | "Progress") {
                        translate_parts(&mut node.children, property, &localized);
                    }
                    if node.kind == "Labeled" && property == "label" {
                        for input in &mut node.children {
                            if input.props.get("inherited_name") == Some(&Value::Bool(true)) {
                                input.props.insert("name".into(), localized.clone().into());
                            }
                        }
                    }
                    *s = localized;
                }
            }
            Self::Labels { property, labels } => {
                if let Some(Value::Array(options)) = node.props.get_mut(property) {
                    for (&i, (source, translated)) in labels {
                        if let Some(Value::String(text)) = options.get_mut(i)
                            && text == source
                        {
                            text.clone_from(translated);
                        }
                    }
                }
            }
            Self::Headings(labels) => {
                // Keep column widths stable even when a translated
                // heading is outside the current horizontal viewport.
                if let Some(Value::Array(widths)) = node.props.get_mut("widest") {
                    for (&index, (_, label)) in labels {
                        if let Some(width) = widths.get_mut(index) {
                            *width = width.as_u64().unwrap_or(0).max(label.chars().count() as u64).into();
                        }
                    }
                }
                for heading in node.children.iter_mut().filter(|n| n.kind == "Column") {
                    if let Some(column) = heading.props.get("column").and_then(Value::as_u64)
                        && let Some((source, target)) = labels.get(&(column as usize))
                        && let Some(Value::String(text)) = heading.children.first_mut().and_then(|n| n.props.get_mut("content"))
                        && text == source
                    {
                        text.clone_from(target);
                    }
                }
            }
        }
    }
}

// A binding lives as long as its source. Keep the template here and
// read each row's value from the fresh view, even for repeated IDs.
enum Message {
    Literal { source: String, target: String },
    Number { before: String, after: String, integer: bool, second: Option<(String, bool)>, target: String },
    Spelled { before: String, after: String, target: String },
    Count { one: String, other: String, forms: HashMap<Form, String> },
    Date { iso: bool, target: String },
    Weekday { short: bool, target: String },
}

fn literal(expr: &Expr) -> Option<&str> {
    let ExprKind::Text(parts) = &expr.kind else { return None };
    let [Part::Plain(text)] = parts.as_slice() else { return None };
    Some(text)
}

fn caption(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty() && !text.contains(char::is_control)).then_some(text)
}

fn template(text: &str, slots: &[&str]) -> Option<String> {
    let text = caption(text)?;
    // Each slot must occur once. Translations may change their order.
    (text.matches(['{', '}']).count() == 2 * slots.len() && slots.iter().all(|slot| text.contains(slot))).then(|| text.to_owned())
}

impl Message {
    fn bind(expr: &Expr, offset: u32, program: &Program, key: &str, english: &Words, language: &Words, layers: &[Span]) -> Option<Self> {
        let span = |e: &Expr| Span { start: offset + e.at.start, end: offset + e.at.end };
        // A helper can have the same name as a library function.
        let builtin = |expr: &Expr, name: &str| {
            let at = span(expr);
            program.funcs.iter().any(|f| f.spans.iter().zip(&f.ops).any(|(s, op)| *s == at && matches!(op, Op::Lib(id, _) if library().entries[*id as usize].key == name)))
        };
        if let ExprKind::Call(f, args, _) = &expr.kind
            && matches!(&f.kind, ExprKind::Name(n) if n.text.as_ref() == "plural")
            && let [_, one, many] = args.as_slice()
            && builtin(expr, "plural")
        {
            let one = literal(&one.value)?;
            let other = literal(&many.value)?;
            if other.is_empty() || english.get(&format!("{key}.one"))? != &format!("{{n}} {one}") || english.get(&format!("{key}.other"))? != &format!("{{n}} {other}") {
                return None;
            }
            let mut forms = HashMap::new();
            for (name, form) in [("one", Form::One), ("other", Form::Other), ("few", Form::Few), ("many", Form::Many)] {
                if let Some(text) = language.get(&format!("{key}.{name}")) {
                    forms.insert(form, template(text, &["{n}"])?);
                }
            }
            forms.get(&Form::Other)?;
            return Some(Self::Count { one: one.to_owned(), other: other.to_owned(), forms });
        }
        let source = english.get(key)?;
        let target = caption(language.get(key)?)?;
        if let Some(text) = literal(expr) {
            return (text == source).then(|| Self::Literal { source: source.clone(), target: target.to_owned() });
        }
        if let ExprKind::Text(parts) = &expr.kind {
            let (before, parts) = match parts.as_slice() {
                [Part::Plain(text), rest @ ..] => (text.as_str(), rest),
                rest => ("", rest),
            };
            let (parts, after) = match parts {
                [rest @ .., Part::Plain(text)] => (rest, text.as_str()),
                rest => (rest, ""),
            };
            let integer = |code: &Expr| match program.expression_type(span(code))? {
                Type::Int => Some(true),
                Type::Num => Some(false),
                _ => None,
            };
            let [Part::Code(first), rest @ ..] = parts else { return None };
            if rest.is_empty() && matches!(&first.kind, ExprKind::Field(_, name) if name.text.as_ref() == "words") && source == &format!("{before}{{words}}{after}") && builtin(first, "Int.words") {
                return Some(Self::Spelled { before: before.to_owned(), after: after.to_owned(), target: template(target, &["{words}"])? });
            }
            let (second, target) = match rest {
                [] if source == &format!("{before}{{n}}{after}") => (None, template(target, &["{n}"])?),
                // The separator must contain a character outside either number.
                [Part::Plain(sep), Part::Code(next)] if sep.contains(|c: char| !matches!(c, '0'..='9' | '-' | '+' | '.' | 'e' | 'E')) && source == &format!("{before}{{n}}{sep}{{m}}{after}") => {
                    (Some((sep.clone(), integer(next)?)), template(target, &["{n}", "{m}"])?)
                }
                _ => return None,
            };
            return Some(Self::Number { before: before.to_owned(), after: after.to_owned(), integer: integer(first)?, second, target });
        }
        if source == "{weekday}" {
            let format = match &expr.kind {
                ExprKind::Call(_, args, _) if builtin(expr, "Date.show") && args.len() == 1 => literal(&args[0].value)?,
                ExprKind::Call(_, args, _) if args.len() == 1 => weekday_format(program, span(expr), layers)?,
                _ => return None,
            };
            let short = match format {
                "%a" => true,
                "%A" => false,
                _ => return None,
            };
            return Some(Self::Weekday { short, target: template(target, &["{weekday}"])? });
        }
        if source != "{date}" {
            return None;
        }
        let iso = match &expr.kind {
            ExprKind::Field(_, _) if builtin(expr, "Date.iso") => true,
            ExprKind::Call(_, args, _) if builtin(expr, "Date.show") && matches!(args.as_slice(), [format] if date_format(&format.value)) => false,
            _ => return None,
        };
        Some(Self::Date { iso, target: template(target, &["{date}"])? })
    }

    fn render(&self, value: &str, number_words: &[String]) -> Option<String> {
        match self {
            Self::Literal { source, target } => (value == source).then(|| target.clone()),
            Self::Number { before, after, integer, second, target } => {
                let raw = value.strip_prefix(before)?.strip_suffix(after)?;
                if let Some((between, second_integer)) = second {
                    let (left, right) = raw.split_once(between)?;
                    return Some(target.replace("{n}", &number(left, *integer)?).replace("{m}", &number(right, *second_integer)?));
                }
                Some(target.replace("{n}", &number(raw, *integer)?))
            }
            Self::Spelled { before, after, target } => {
                let raw = value.strip_prefix(before)?.strip_suffix(after)?;
                let n = otalk_runtime::parse_int_words(raw)?;
                let word = usize::try_from(n).ok().and_then(|i| number_words.get(i)).and_then(|s| caption(s));
                Some(match word {
                    Some(text) => target.replace("{words}", text),
                    None => target.replace("{words}", &signed(n)),
                })
            }
            Self::Count { one, other, forms } => {
                let (raw, noun) = value.split_once(' ')?;
                let n: i64 = raw.parse().ok()?;
                if noun != if n == 1 { one } else { other } {
                    return None;
                }
                let form = words::current().counting.form(n.unsigned_abs());
                let text = forms.get(&form).or_else(|| forms.get(&Form::Other))?;
                Some(text.replace("{n}", &signed(n)))
            }
            Self::Date { iso, target } => {
                let date = if *iso { Day::parse_date(value)?.written(true, true) } else { written_date(value)? };
                Some(target.replace("{date}", &date))
            }
            Self::Weekday { short, target } => {
                let day = olo_kit::clock::WEEKDAYS.iter().position(|name| value == if *short { &name[..3] } else { *name })?;
                Some(target.replace("{weekday}", olo_kit::clock::weekday_name(day as u8, *short)))
            }
        }
    }
}

/// A helper can supply a calendar caption only when it passes its
/// argument directly to Date.show with a constant format. A replacement
/// layer owns its wording even if it happens to return “Mon”.
fn weekday_format<'a>(program: &'a Program, at: Span, layers: &[Span]) -> Option<&'a str> {
    let called = program.funcs.iter().flat_map(|f| f.spans.iter().zip(&f.ops)).find_map(|(s, op)| match op {
        Op::Call(id) if *s == at => program.funcs.get(*id as usize),
        _ => None,
    })?;
    if layers.iter().any(|layer| layer.start < called.at.end && called.at.start < layer.end) {
        return None;
    }
    let [Op::Load(0), Op::Const(text), Op::Lib(id, 2), Op::Return] = called.ops.as_slice() else { return None };
    let Const::Text(format) = program.tables.consts.get(*text as usize)? else { return None };
    (library().entries.get(*id as usize)?.key == "Date.show").then_some(format.as_ref())
}

fn number(raw: &str, integer: bool) -> Option<String> {
    if integer {
        return Some(signed(raw.parse().ok()?));
    }
    let places = raw.split_once('.').map_or(0, |(_, tail)| tail.len());
    let n: f64 = raw.parse().ok()?;
    (n.is_finite() && places <= 6).then(|| style::fixed(n, places))
}

fn signed(n: i64) -> String {
    let digits = style::integer(n.unsigned_abs());
    if n < 0 { format!("-{digits}") } else { digits }
}

// Hours leaves out the year on narrow windows. Both branches must
// contain known formats, so a user-supplied string stays untouched.
fn date_format(expr: &Expr) -> bool {
    let known = |e: &Expr| matches!(literal(e), Some("%d %b" | "%d %b %Y"));
    let branch = |block: &Block| matches!(block.body.as_slice(), [s] if matches!(&s.kind, StmtKind::Expr(e) if known(e)));
    known(expr) || matches!(&expr.kind, ExprKind::If(i) if branch(&i.then) && i.other.as_ref().is_some_and(branch))
}

fn written_date(text: &str) -> Option<String> {
    let mut fields = text.split(' ');
    let day = fields.next()?.parse().ok()?;
    let name = fields.next()?;
    let month = MONTHS.iter().position(|m| &m[..3] == name)? + 1;
    let year = fields.next();
    // A date without a year can still be February 29.
    let date = Day::new(year.unwrap_or("2000").parse().ok()?, month as u8, day);
    (fields.next().is_none() && Day::from_number(date.number()) == date).then(|| date.written(true, year.is_some()))
}

impl Catalog {
    pub(crate) fn for_window(load: impl FnOnce(&str) -> Result<Self>) -> Result<Self> {
        let language = words::current().code;
        Ok(Self { window_language: Some(language), ..load(language)? })
    }

    pub(crate) fn refresh(&mut self, load: impl FnOnce(&str) -> Result<Self>) {
        let Some(previous) = self.window_language else { return };
        let language = words::current().code;
        if previous != language {
            // A window can outlive its published revision. Show the source
            // captions if that revision is no longer available.
            *self = Self { window_language: Some(language), ..load(language).unwrap_or_default() };
        }
    }

    pub(crate) fn load(profile: &Path, app: &str, revision: &str, language: &str, bundled: Option<&crate::updates::Releases>) -> Result<Self> {
        if language == "en" {
            return Ok(Self::default());
        }
        let installed = Registry::new(profile).revision(app, revision)?;
        let mut catalog = Self::read(&installed.base.files, language);
        if !catalog.language.is_empty() && !installed.layers.is_empty() {
            let effective = installed.effective()?;
            let sources = bundled.and_then(|release| release.catalog_sources(&installed.base));
            catalog.layers = personal_layers(&installed, &effective, sources);
            catalog.composed = Some(effective.source);
        }
        Ok(catalog)
    }

    fn read(files: &BTreeMap<String, Vec<u8>>, language: &str) -> Self {
        if language == "en" {
            return Self::default();
        }
        let words = |code| Arc::new(read_words(files, code).unwrap_or_default());
        Self::with_words(words("en"), words(language), language)
    }

    fn with_words(english: Arc<Words>, language: Arc<Words>, code: &str) -> Self {
        let number_words = NUMBER_WORDS.get(code).map(Vec::as_slice).unwrap_or_default();
        Self { english, language, number_words, ..Self::default() }
    }

    pub(crate) fn translate(&mut self, view: &mut View, program: &Program) {
        // Each worker holds one program. Check the layer offsets once.
        if let Some(source) = self.composed.take()
            && program.source.get(..program.ends) != Some(&source)
        {
            self.language = Arc::default();
        }
        // The kit supplies the step buttons and the default empty message
        // even in apps without a catalog. Skip the walk in other apps.
        if self.language.is_empty() {
            let generated = self.generated.get_or_insert_with(|| {
                let elements = &library().elements;
                program.tables.elements.iter().any(|e| matches!(elements[e.element as usize].control, Control::Stepper | Control::Breakdown | Control::Readout))
            });
            if !*generated || words::current().code == "en" {
                return;
            }
        }
        for node in &mut view.nodes {
            self.visit(node, program);
        }
    }

    fn visit(&mut self, node: &mut Node, program: &Program) {
        if !self.language.is_empty() && node.props.contains_key("id") && node.start < node.end {
            let bindings = self.bindings.entry((node.start, node.end)).or_insert_with(|| {
                let at = self.layers.partition_point(|s| s.end <= node.start);
                if self.layers.get(at).is_some_and(|s| s.start <= node.start) {
                    return Vec::new();
                }
                let Some(text) = program.source.get(node.start as usize..node.end as usize) else { return Vec::new() };
                bind(text, node.start, program, &self.english, &self.language, &self.layers)
            });
            for binding in bindings {
                binding.apply(node, self.number_words);
            }
        }
        match node.kind.as_str() {
            "Readout" => {
                // Native diagnostics stay in English in app state and checks.
                // Translate only the message the app identifies as system text.
                if node.props.get("localize_problem") == Some(&Value::Bool(true))
                    && let Some(problem) = node.props.get("problem").and_then(Value::as_str).filter(|s| !s.is_empty())
                {
                    let message = words::of_said(problem);
                    if node.props.get("value").and_then(Value::as_str) == Some(problem) {
                        node.props.insert("value".into(), message.clone().into());
                    }
                    node.props.insert("problem".into(), message.into());
                }
            }
            "Stepper" => {
                let name = node.label();
                let actions = [olo_kit::tr!("Decrease {}", name), olo_kit::tr!("Increase {}", name)];
                for (part, title) in node.children.iter_mut().zip(actions) {
                    part.props.insert("name".into(), title.into());
                }
                return;
            }
            "Breakdown" => {
                if node.children.is_empty() || !self.language.is_empty() {
                    translate_amounts(node);
                }
                return;
            }
            "Confirmation" | "Metric" | "Property" | "Progress" | "DataTable" => return,
            _ => {}
        }
        for child in &mut node.children {
            self.visit(child, program);
        }
    }
}

// The worker has already computed each subtotal. Translate only its
// unit, leaving the names and the exact integer readings intact.
fn translate_amounts(node: &mut Node) {
    if node.children.is_empty() && node.props.contains_key("sum") {
        let message = node.props.get("empty").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| olo_kit::tr!("No items")).to_owned();
        if !node.props.contains_key("has_custom_value") {
            node.props.insert("value".into(), message.clone().into());
        }
        node.props.insert("empty".into(), message.into());
        return;
    }
    let Some(sum) = node.props.get("sum").and_then(Value::as_str) else { return };
    let unit = node.props.get("unit").and_then(Value::as_str).unwrap_or("B");
    let reading = |n: &str| if unit.is_empty() { n.to_owned() } else { format!("{n} {unit}") };
    for row in &mut node.children {
        if let Some(amount) = row.props.get("amount").and_then(Value::as_str) {
            let value = reading(amount);
            row.props.insert("value".into(), value.into());
        }
    }
    if !node.props.contains_key("has_custom_value") {
        let value = reading(sum);
        node.props.insert("value".into(), value.into());
    }
}

// A matrix can show a message only in one state. Bind the text in
// `if locked { "Unlock to edit." } else { "" }` to its own catalog key.
fn matrix_message(expr: &Expr) -> Option<&Expr> {
    let ExprKind::If(condition) = &expr.kind else { return Some(expr) };
    fn branch(block: &Block) -> Option<&Expr> {
        let [s] = block.body.as_slice() else { return None };
        let StmtKind::Expr(expr) = &s.kind else { return None };
        Some(expr)
    }
    let yes = branch(&condition.then)?;
    let no = branch(condition.other.as_ref()?)?;
    let blank = |e: &Expr| matches!(&e.kind,ExprKind::Text(parts) if parts.is_empty()) || literal(e) == Some("");
    let text = if blank(yes) {
        no
    } else if blank(no) {
        yes
    } else {
        return None;
    };
    literal(text).map(|_| text)
}

fn bind(text: &str, offset: u32, program: &Program, english: &Words, language: &Words, layers: &[Span]) -> Vec<Binding> {
    let Ok(expression) = parse_expr(text) else { return vec![] };
    let ExprKind::Call(target, args, _) = expression.kind else { return vec![] };
    let ExprKind::Name(element) = target.kind else { return vec![] };
    let Some(definition) = library().elements.iter().find(|e| e.name == element.text) else { return vec![] };
    let Some(id) = args.iter().find(|a| a.name.as_deref() == Some("id")) else { return vec![] };
    let ExprKind::Text(parts) = &id.value.kind else { return vec![] };
    let prefix = match parts.as_slice() {
        [Part::Plain(key)] => key.as_str(),
        [Part::Plain(start), Part::Code(_), ..] if start.ends_with('-') => start.trim_end_matches('-'),
        _ => return vec![],
    };
    args.iter()
        .enumerate()
        .filter_map(|(i, arg)| {
            let property = arg.name.as_deref().or_else(|| definition.args.get(i).map(|p| p.name.as_ref()))?;
            if matches!(parts.as_slice(), [Part::Plain(_)])
                && matches!((definition.name.as_ref(), property), ("Text", "content") | ("Button" | "CommandMenu", "label") | ("Choices", "options"))
                && let Some(binding) = cases::bind(&arg.value, &format!("{prefix}.{property}"), offset, program, english, language, layers)
            {
                return Some(binding);
            }
            let matrix = definition.name.as_ref() == "ToggleMatrix";
            let axis = matrix && matches!(property, "rows" | "columns" | "short_rows" | "short_columns");
            if (axis || matches!((definition.name.as_ref(), property), ("DataTable", "headings") | ("Choices", "options")))
                && let ExprKind::List(headings) = &arg.value.kind
            {
                let labels = headings
                    .iter()
                    .enumerate()
                    .filter_map(|(column, expr)| {
                        let key = format!("{prefix}.{property}.{column}");
                        let source = literal(expr)?;
                        let target = caption(language.get(&key)?)?;
                        (english.get(&key)? == source && (!axis || target.len() <= 512)).then(|| (column, (source.into(), target.into())))
                    })
                    .collect();
                return Some(if property == "headings" { Binding::Headings(labels) } else { Binding::Labels { property: property.to_owned(), labels } });
            }
            let caption = match property {
                "mark" if definition.name.as_ref() == "DatePicker" => &arg.value,
                "empty" | "locked" | "problem" if matrix => matrix_message(&arg.value)?,
                "action" if definition.name.as_ref() == "Confirmation" => &arg.value,
                "label" | "short" | "title" | "content" | "hint" | "name" | "tip" | "question" | "cancel_label" | "detail" | "empty" | "unit" => &arg.value,
                _ => return None,
            };
            let key = format!("{prefix}.{property}");
            let message = Message::bind(caption, offset, program, &key, english, language, layers)?;
            Some(Binding::Caption { property: property.to_owned(), message })
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod test_language {
    // Let the Kit supervise the child and its pipes. OTalk forbids
    // unsafe code, including platform calls in test fixtures.
    pub fn in_language(language: &str, run: impl FnOnce()) {
        let thread = std::thread::current();
        if olo_kit::lint::own_program_with(thread.name().unwrap(), |child| {
            child.env("OLO_LANGUAGE", language).env("LC_ALL", "en_US.UTF-8").env("TZ", "UTC");
        })
        .is_none()
        {
            olo_kit::words::set(language);
            run();
        }
    }
}

#[cfg(test)]
mod tests;
