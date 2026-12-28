//! Package catalogs bind captions to their source. A file named “Save”
//! keeps its name even when a button with that label is translated.

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::LazyLock,
};

use anyhow::Result;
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
use otalk_package::Registry;
use otalk_runtime::{Node, View};
use serde_json::Value;

type Words = HashMap<String, String>;

// Each list starts at zero. The app catalog and the desktop can use different languages.
static NUMBER_WORDS: LazyLock<HashMap<String, Vec<String>>> = LazyLock::new(|| serde_json::from_str(include_str!("../../../data/otalk/number-words.json")).unwrap_or_default());

#[derive(Default)]
pub(crate) struct Catalog {
    english: Words,
    language: Words,
    number_words: &'static [String],
    composed: Option<String>,
    layers: Vec<Span>,
    bindings: HashMap<(u32, u32), Vec<Binding>>,
    generated: Option<bool>,
    window_language: Option<&'static str>,
}

enum Binding {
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

    pub(crate) fn load(profile: &Path, app: &str, revision: &str, language: &str) -> Result<Self> {
        if language == "en" {
            return Ok(Self::default());
        }
        let installed = Registry::new(profile).revision(app, revision)?;
        let mut catalog = Self::read(&installed.base.files, language);
        if !catalog.language.is_empty() && !installed.layers.is_empty() {
            let effective = installed.effective()?;
            catalog.layers = effective.origins().map(|(span, _)| span).collect();
            catalog.composed = Some(effective.source);
        }
        Ok(catalog)
    }

    fn read(files: &BTreeMap<String, Vec<u8>>, language: &str) -> Self {
        if language == "en" {
            return Self::default();
        }
        let words = |language: &str| files.get(&format!("catalogs/{language}.json")).and_then(|data| serde_json::from_slice::<Words>(data).ok()).unwrap_or_default();
        let number_words = NUMBER_WORDS.get(language).map(Vec::as_slice).unwrap_or_default();
        Self { english: words("en"), language: words(language), number_words, ..Self::default() }
    }

    pub(crate) fn translate(&mut self, view: &mut View, program: &Program) {
        // Each worker holds one program. Check the layer offsets once.
        if let Some(source) = self.composed.take()
            && program.source.get(..program.ends) != Some(&source)
        {
            self.language.clear();
        }
        // The kit supplies the step buttons and the default empty message
        // even in apps without a catalog. Skip the walk in other apps.
        if self.language.is_empty() {
            let generated = self.generated.get_or_insert_with(|| {
                let elements = &library().elements;
                program.tables.elements.iter().any(|e| matches!(elements[e.element as usize].control, Control::Stepper | Control::Breakdown))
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
                "label" | "short" | "title" | "content" | "hint" | "name" | "tip" | "question" | "action" | "cancel_label" | "detail" | "empty" | "unit" => &arg.value,
                _ => return None,
            };
            let key = format!("{prefix}.{property}");
            let message = Message::bind(caption, offset, program, &key, english, language, layers)?;
            Some(Binding::Caption { property: property.to_owned(), message })
        })
        .collect()
}

#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

#[cfg(test)]
mod tests {
    use super::*;
    use otalk_lang::{Inputs, compile};
    use otalk_runtime::Runtime;
    use serde_json::json;
    use std::sync::Arc;

    fn runtime(source: &str) -> Runtime {
        let program = compile(Inputs { app: source, ..Inputs::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
        let mut vm = Runtime::new(Arc::new(program)).unwrap();
        vm.open().unwrap();
        vm
    }

    fn catalog(language: &str, en: Value, translated: Value) -> Catalog {
        let files = BTreeMap::from([("catalogs/en.json".to_owned(), en.to_string().into_bytes()), (format!("catalogs/{language}.json"), translated.to_string().into_bytes())]);
        Catalog::read(&files, language)
    }

    #[test]
    fn a_window_refreshes_date_and_shift_captions_only_when_its_language_changes() {
        test_language::in_language("en", || {
            let mut vm = runtime(
                r#"app Roster {
                    view {
                        DatePicker(date(2028,2,29), id:"start", name:"Date", marks:[date(2028,2,29)], mark:"Booked")
                        ToggleMatrix(["Morning shift"],["Monday"],[[true]], id:"grid", name:"Schedule")
                    }
                }"#,
            );
            let mut loads = Vec::new();
            let mut load = |code: &str| -> Result<Catalog> {
                loads.push(code.to_owned());
                Ok(if code == "de" {
                    catalog(
                        code,
                        json!({"start.mark":"Booked","grid.rows.0":"Morning shift","grid.columns.0":"Monday"}),
                        json!({"start.mark":"Gebucht","grid.rows.0":"Frühdienst","grid.columns.0":"Montag"}),
                    )
                } else {
                    Catalog::default()
                })
            };
            let mut captions = Catalog::for_window(&mut load).unwrap();
            for code in ["en", "de", "de", "en"] {
                words::set(code);
                let mut view = vm.render(840., 560.).unwrap();
                captions.refresh(&mut load);
                captions.translate(&mut view, vm.program());
                let (mark, cell) = if code == "de" { ("Gebucht", "Frühdienst, Montag") } else { ("Booked", "Morning shift, Monday") };
                assert_eq!(view.nodes[0].props["mark"], mark);
                assert_eq!(view.nodes[1].toggle_cell_name(0, 0).as_deref(), Some(cell));
                assert_eq!(view.nodes[1].toggle_cell_value(0, 0), Some(true));
            }
            assert_eq!(loads, ["en", "de", "en"]);
        });
    }

    #[test]
    fn matrix_names_and_messages_follow_their_source_and_keys_stay_stable() {
        let mut vm = runtime(
            r#"app Rhythm {
            state name = "Tap"
            state locked = true
            view {
                ToggleMatrix(["Tap",name],["Step 1","Step 2"],[[false,true],[true,false]],
                    name:"Pattern",id:"beat",short_rows:["T","Tap"],short_columns:["A","B"],
                    row_keys:["Tap","Other"],column_keys:["A","B"],current:1,
                    locked:if locked { "Unlock to edit." } else { "" }, problem:"Try again.")
                ToggleMatrix([],["One"],[],name:"Plan",id:"plan",empty:"No tasks.")
            }
        }"#,
        );
        let mut words = catalog(
            "de",
            json!({"beat.rows.0":"Tap","beat.rows.1":"Tap","beat.columns.1":"Step 2","beat.name":"Pattern","beat.short_rows.0":"T","beat.short_columns.0":"A",
                   "beat.row_keys.0":"Tap","beat.column_keys.0":"A","beat.locked":"Unlock to edit.","beat.problem":"Try again.","plan.empty":"No tasks."}),
            json!({"beat.rows.0":"Klopf","beat.rows.1":"Klopf","beat.columns.1":"Schritt 2","beat.name":"Muster","beat.short_rows.0":"K","beat.short_columns.0":"E",
                   "beat.row_keys.0":"Klopf","beat.column_keys.0":"E","beat.locked":"Zum Bearbeiten entsperren.","beat.problem":"Erneut versuchen.","plan.empty":"Keine Aufgaben."}),
        );
        let mut view = vm.render(330., 207.).unwrap();
        words.translate(&mut view, vm.program());
        let n = &view.nodes[0];
        assert_eq!(n.label(), "Muster");
        assert_eq!(n.toggle_cell_name(0, 1).as_deref(), Some("Klopf, Schritt 2"));
        assert_eq!(n.toggle_cell_name(1, 1).as_deref(), Some("Tap, Schritt 2"));
        assert_eq!(n.toggle_cell_key(0, 0).as_deref(), Some("beat/cell/Tap/A"));
        assert!(n.toggle_column_selected(1));
        assert_eq!(n.toggle_cell_value(0, 1), Some(true));
        assert_eq!(n.props["short_rows"], json!(["K", "Tap"]));
        assert_eq!(n.props["short_columns"], json!(["E", "B"]));
        assert_eq!(n.props["locked"], "Zum Bearbeiten entsperren.");
        assert_eq!(n.props["problem"], "Erneut versuchen.");
        assert_eq!(view.nodes[1].props["empty"], "Keine Aufgaben.");
    }

    fn german_demo(id: &str) -> Result<(Runtime, Catalog)> {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps");
        let package = otalk_package::Package::open(folder.join(id))?;
        let mut vm = Runtime::new(Arc::new(package.effective(&[])?.compile(&[])?))?;
        vm.open()?;
        Ok((vm, Catalog::read(&package.files, "de")))
    }

    #[test]
    fn mixer_translates_the_preset_choices_and_keeps_their_order() -> Result<()> {
        let (mut vm, mut words) = german_demo("mixer")?;
        let mut view = vm.render(840., 560.)?;
        words.translate(&mut view, vm.program());
        let preset = view.walk().find(|n| n.key == "preset").unwrap();
        assert_eq!(preset.props["options"], json!(["Sprache", "Musik", "Film"]));
        assert_eq!(preset.kind, "Choices");
        let voice = view.walk().find(|n| n.key == "voice").unwrap();
        assert_eq!(voice.kind, "Slider");
        assert_eq!(voice.label(), "Stimme");
        assert_eq!(view.walk().find(|n| n.key == "voice-level").unwrap().label(), "Stimmpegel");
        vm.invoke(preset.callbacks["change"], &[json!(1)])?;
        let mut view = vm.render(840., 560.)?;
        words.translate(&mut view, vm.program());
        assert_eq!(view.walk().find(|n| n.key == "preset").unwrap().props["chosen"], 1);
        assert_eq!(view.walk().find(|n| n.key == "music-level").unwrap().text(), "90%");
        Ok(())
    }

    #[test]
    fn quiz_translates_the_running_count_and_preserves_both_sides_of_the_card() -> Result<()> {
        let (mut vm, mut words) = german_demo("quiz")?;
        for (progress, command) in [("0 von 6 gewusst", "reveal"), ("0 von 6 gewusst", "remembered"), ("1 von 6 gewusst", "restart")] {
            let mut view = vm.render(840., 560.)?;
            words.translate(&mut view, vm.program());
            let item = |id: &str| view.walk().find(|n| n.key == id).unwrap();
            assert_eq!(item("progress").text(), progress);
            if command == "remembered" {
                assert_eq!(item("prompt").text(), "Good morning");
                assert_eq!(item("answer").text(), "Buenos días");
            }
            vm.invoke(item(command).callbacks["press"], &[])?;
        }
        let mut reset = vm.render(840., 560.)?;
        words.translate(&mut reset, vm.program());
        assert_eq!(reset.walk().find(|n| n.key == "progress").unwrap().text(), "0 von 6 gewusst");
        Ok(())
    }

    #[test]
    fn quiz_translates_the_number_of_cards_remembered() -> Result<()> {
        use otalk_package::{Layer, Package};

        let base = Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/otalk/apps/quiz"))?;
        let original = str::from_utf8(&base.files["app.otalk"])?;
        let deck = original.split_once("// @id phrases\n").unwrap().1.split_once("\n// @end").unwrap().0;
        let extra = deck.replacen('[', "[\n        Card(prompt: \"All six remembered\", answer: \"Hasta luego\"),", 1);
        let layer = Layer::parse(
            &[
                r#"// @layer {"app":"quiz","id":"extra","name":"Extra card","origin":"local","version":1,"host":[1,1],"base":[1,3]}
// @replace phrases
"#,
                &extra,
                "\n",
            ]
            .concat(),
        )?;
        for (layers, count, english, german) in [(&[][..], 6, "All six remembered", "Alle sechs gewusst"), (std::slice::from_ref(&layer), 7, "All seven remembered", "Alle sieben gewusst")] {
            let effective = base.effective(layers)?;
            let mut vm = Runtime::new(Arc::new(effective.compile(&[])?))?;
            vm.open()?;
            let mut words = Catalog::read(&base.files, "de");
            words.layers = effective.origins().map(|(span, _)| span).collect();
            words.composed = Some(effective.source);
            for card in 0..count {
                for command in ["reveal", "remembered"] {
                    let mut view = vm.render(840., 560.)?;
                    words.translate(&mut view, vm.program());
                    if card == 0 && !layers.is_empty() {
                        assert_eq!(view.walk().find(|n| n.key == "prompt").unwrap().text(), "All six remembered");
                    }
                    vm.invoke(view.walk().find(|n| n.key == command).unwrap().callbacks["press"], &[])?;
                }
            }
            let mut view = vm.render(840., 560.)?;
            assert_eq!(view.walk().find(|n| n.key == "complete").unwrap().text(), english);
            words.translate(&mut view, vm.program());
            assert_eq!(view.walk().find(|n| n.key == "complete").unwrap().text(), german);
        }
        Ok(())
    }

    #[test]
    fn number_words_require_an_int_and_the_original_template() {
        let mut vm = runtime(
            r#"app Scores {
                state card = Card(words: "six")
                state score = 6
                view {
                    for n in [-1, 0, 7, 12, 13] { Text("Score {n.words}", id: "points-{n}") }
                    Text("Score {card.words}", id: "card")
                    Text("New score {score.words}", id: "changed")
                    Text("Score {score.words}", id: "invalid")
                }
            }
            record Card { words: Text }"#,
        );
        let mut words = catalog(
            "de",
            json!({"points.content":"Score {words}", "card.content":"Score {words}", "changed.content":"Score {words}", "invalid.content":"Score {words}"}),
            json!({"points.content":"Stand {words}", "card.content":"Stand {words}", "changed.content":"Stand {words}", "invalid.content":"{words} {words}"}),
        );
        let mut view = vm.render(500., 500.).unwrap();
        words.translate(&mut view, vm.program());
        let rows: Vec<_> = view.walk().map(Node::text).collect();
        assert_eq!(rows, ["Stand -1", "Stand null", "Stand sieben", "Stand zwölf", "Stand 13", "Score six", "New score six", "Score six"]);

        for (language, translation, expected) in [("zz", "Total {words}", "Total 7"), ("en", "Score {words}", "Score seven")] {
            let mut words = catalog(language, json!({"points.content":"Score {words}"}), json!({"points.content":translation}));
            let mut view = vm.render(500., 500.).unwrap();
            words.translate(&mut view, vm.program());
            assert_eq!(view.walk().find(|n| n.key == "points-7").unwrap().text(), expected);
        }
    }

    #[test]
    fn translated_labels_name_only_the_inputs_that_inherited_them() {
        let mut vm = runtime(
            r#"app Route {
            view {
                Labeled("Destination", id: "to") { Field("", id: "city") }
                Labeled("Destination", id: "also") { Field("", name: "Destination", id: "other-city") }
                Labeled("Notes", id: "details") { Editor("", id: "memo") }
            }
        }"#,
        );
        let mut words = catalog("de", json!({"to.label":"Destination","also.label":"Destination","details.label":"Notes"}), json!({"to.label":"Ziel","also.label":"Ziel","details.label":"Notizen"}));
        let mut view = vm.render(640., 480.).unwrap();
        words.translate(&mut view, vm.program());
        assert_eq!(view.nodes[0].label(), "");
        assert_eq!(view.nodes[0].children[0].label(), "Ziel");
        assert_eq!(view.nodes[1].children[0].label(), "Destination");
        assert_eq!(view.nodes[2].children[0].label(), "Notizen");
    }

    #[test]
    fn a_date_mark_translates_only_its_declared_caption() {
        let mut vm = runtime(
            r#"app Visits {
            state note = "Saved outing"
            view {
                Labeled("Date", id: "when") {
                    DatePicker(none, id: "visit", marks: [date(2028, 2, 29)], mark: "Saved outing")
                }
                DatePicker(date(2028, 2, 29), name: "Archive", id: "record", mark: note)
            }
        }"#,
        );
        let mut words = catalog(
            "de",
            json!({"when.label":"Date","visit.mark":"Saved outing","record.mark":"Saved outing"}),
            json!({"when.label":"Datum","visit.mark":"Gespeicherte Exkursion","record.mark":"Gespeicherte Exkursion"}),
        );
        let mut view = vm.render(840., 560.).unwrap();
        words.translate(&mut view, vm.program());
        let date = &view.nodes[0].children[0];
        assert_eq!(date.label(), "Datum");
        assert_eq!(date.props["mark"], "Gespeicherte Exkursion");
        assert_eq!(date.props["marks"], json!(["2028-02-29"]));
        assert_eq!(view.nodes[1].props["mark"], "Saved outing");
        assert_eq!(view.nodes[1].text(), "2028-02-29");
    }

    #[test]
    fn a_composite_translates_generated_captions_but_leaves_records_alone() {
        let mut vm = runtime(
            r#"app Captions {
            state record = "Close"
            view {
                Confirmation("Close now?", "Close", id: "ask", detail: "You have edits.", cancel_label: "Keep",
                    cancel: () => record = "Kept", accept: () => record = "Closed")
                Metric("Close", record, id: "metric")
                Choices(["Close", record], 0, id: "mode", change: i => record = "{i}")
                DataTable(["Close", record], [[record, record]], id: "table", empty: "No records")
                Breakdown([record], [4], id: "stock", unit: "crates", empty: "No shipments", name: "Stock")
            }
        }"#,
        );
        let mut words = catalog(
            "de",
            json!({"ask.question":"Close now?", "ask.action":"Close", "ask.detail":"You have edits.", "ask.cancel_label":"Keep",
                   "mode.options.0":"Close", "mode.options.1":"Close", "metric.label":"Close", "table.headings.0":"Close", "table.headings.1":"Close", "table.empty":"No records",
                   "stock.unit":"crates", "stock.empty":"No shipments"}),
            json!({"ask.question":"Jetzt schließen?", "ask.action":"Schließen", "ask.detail":"Sie haben Änderungen.", "ask.cancel_label":"Behalten",
                   "mode.options.0":"Schließen", "mode.options.1":"Schließen", "metric.label":"Schließen", "table.headings.0":"Schließen", "table.headings.1":"Schließen", "table.empty":"Keine Einträge",
                   "stock.unit":"Kisten", "stock.empty":"Keine Lieferungen"}),
        );
        let mut view = vm.render(640., 480.).unwrap();
        words.translate(&mut view, vm.program());
        let part = |key| view.walk().find(|n| n.key == key).unwrap();
        assert_eq!(part("ask/question").text(), "Jetzt schließen?");
        assert_eq!(part("ask/accept").label(), "Schließen");
        assert_eq!(part("ask/cancel").label(), "Behalten");
        assert_eq!(part("ask/detail").text(), "Sie haben Änderungen.");
        assert_eq!(part("metric/reading").label(), "Schließen");
        assert_eq!(part("metric/reading").text(), "Close");
        assert_eq!(part("mode").props["options"], json!(["Schließen", "Close"]));
        assert_eq!(part("table/heading:0").children[0].text(), "Schließen");
        assert_eq!(part("table/heading:1").children[0].text(), "Close");
        assert_eq!(part("table/cell:0:0").children[0].text(), "Close");
        assert_eq!(part("table").props["empty"], "Keine Einträge");
        assert_eq!(part("table").props["widest"][0], 9);
        assert_eq!(part("stock").props["unit"], "Kisten");
        assert_eq!(part("stock").props["empty"], "Keine Lieferungen");
        assert_eq!(part("stock").props["labels"], json!(["Close"]));
        assert_eq!(part("stock").text(), "4 Kisten");
        assert_eq!(part("stock").children[0].text(), "4 Kisten");
        vm.invoke(part("ask/cancel").callbacks["press"], &[]).unwrap();
        assert_eq!(vm.state()["record"], "Kept");
    }

    #[test]
    fn generated_captions_use_the_desktop_language_without_an_app_catalog() {
        test_language::in_language("de", || {
            let mut vm = runtime(
                r#"app Stock {
                    view {
                        Stepper(1, name: "Pins", to: 10)
                        Breakdown([], [], unit: "", name: "Quantity")
                        Breakdown([], [], unit: "", name: "Notes", empty: "No notes today", value: "0 of 6")
                    }
                }"#,
            );
            let mut view = vm.render(640., 480.).unwrap();
            Catalog::default().translate(&mut view, vm.program());
            assert_eq!(view.nodes[0].label(), "Pins");
            assert_eq!(view.nodes[0].children[0].label(), "Pins verringern");
            assert_eq!(view.nodes[0].children[1].label(), "Pins erhöhen");
            assert_eq!(view.nodes[1].text(), "Keine Objekte");
            assert_eq!(view.nodes[1].props["empty"], "Keine Objekte");
            assert_eq!(view.nodes[2].text(), "0 of 6");
            assert_eq!(view.nodes[2].props["empty"], "No notes today");
        });
    }

    #[test]
    fn a_translated_stepper_uses_the_same_name_on_the_field_and_its_buttons() {
        test_language::in_language("de", || {
            let mut vm = runtime(
                r#"app Birds {
                state count = 1
                view { Labeled("Count", id: "caption") { Stepper(count, to: 99, change: n => count = n) } }
            }"#,
            );
            let mut words = catalog("de", json!({"caption.label":"Count"}), json!({"caption.label":"Anzahl"}));
            let mut view = vm.render(640., 480.).unwrap();
            words.translate(&mut view, vm.program());
            let field = &view.nodes[0].children[0];
            assert_eq!(field.label(), "Anzahl");
            assert_eq!(field.children[0].label(), "Anzahl verringern");
            assert_eq!(field.children[1].label(), "Anzahl erhöhen");
        });
    }

    #[test]
    fn a_project_named_monday_is_never_a_calendar_caption() {
        test_language::in_language("de", || {
            let mut vm = runtime(
                r#"app Days {
                state project = "Monday"
                state day = date(2026, 12, 21)
                fn weekday(d: Date) -> Text { d.show("%a") }
                view {
                    Text(day.show("%A"), id: "name")
                    Text(weekday(day), id: "short")
                    Text(project, id: "project")
                }
            }"#,
            );
            let labels = json!({"name.content":"{weekday}","short.content":"{weekday}","project.content":"{weekday}"});
            let mut words = catalog("de", labels.clone(), labels.clone());
            let mut view = vm.render(400., 300.).unwrap();
            words.translate(&mut view, vm.program());
            let rows: Vec<_> = view.walk().map(Node::text).collect();
            assert_eq!(rows, ["Montag", olo_kit::clock::weekday_name(0, true), "Monday"]);
            let mut personal = catalog("de", labels.clone(), labels);
            personal.layers.push(vm.program().funcs.iter().find(|f| f.name.as_ref() == "weekday").unwrap().at);
            let mut view = vm.render(400., 300.).unwrap();
            personal.translate(&mut view, vm.program());
            assert_eq!(view.walk().nth(1).unwrap().text(), "Mon");
        });
    }

    #[test]
    fn repeated_rows_format_their_own_numbers_and_resize_the_date() {
        test_language::in_language("de", || {
            let mut vm = runtime(
                r#"app Count {
                state monday = date(2026, 12, 21)
                view {
                    for n in [1, 1234] {
                        Text("{n} min", id: "minutes-{n}")
                        Text(plural(n, "match", "matches"), id: "matches-{n}")
                    }
                    Text("Cost {-1234.5}", id: "cost")
                    Text(monday.show(if window.width < 380 { "%d %b" } else { "%d %b %Y" }), id: "week")
                    Text(monday.iso, id: "date")
                }
            }"#,
            );
            let mut words = catalog(
                "de",
                json!({
                    "minutes.content":"{n} min", "matches.content.one":"{n} match", "matches.content.other":"{n} matches",
                    "cost.content":"Cost {n}", "week.content":"{date}", "date.content":"{date}"
                }),
                json!({
                    "minutes.content":"{n} Min.", "matches.content.one":"Eintrag {n}", "matches.content.other":"{n} Einträge",
                    "cost.content":"{n} EUR", "week.content":"{date}", "date.content":"Am {date}"
                }),
            );
            let monday = Day::new(2026, 12, 21);
            for width in [500., 350., 500.] {
                let mut view = vm.render(width, 400.).unwrap();
                words.translate(&mut view, vm.program());
                let rows: Vec<_> = view.walk().map(Node::text).collect();
                assert_eq!(&rows[..5], ["1 Min.", "Eintrag 1", "1.234 Min.", "1.234 Einträge", "-1.234,5 EUR"]);
                assert_eq!(rows[5], monday.written(true, width >= 380.));
                assert_eq!(rows[6], format!("Am {}", monday.written(true, true)));
            }
            assert_eq!(words.bindings.len(), 5);
        });
    }

    #[test]
    fn two_numbers_keep_their_types_and_can_change_places() {
        test_language::in_language("de", || {
            for invalid in ["{n}", "{n} {n}", "{m} {n} {m}", "{n} {m} {other}", "{{n}} {m}"] {
                assert!(template(invalid, &["{n}", "{m}"]).is_none());
            }
            let mut vm = runtime(
                r#"app Counts {
                    state note = "1234"
                    view {
                        for n in [1, 18] { Text("{n} of {18} checked", id: "progress-{n}") }
                        Text("Packed {-1234} of {2345.5} g", id: "mass")
                        Text("{note} of {18} checked", id: "left")
                        Text("{1} of {note} checked", id: "right")
                        Text("{1} of {18} checked", id: "old")
                        Text("{2}.{3}", id: "ambiguous")
                    }
                }"#,
            );
            let mut words = catalog(
                "de",
                json!({
                    "progress.content":"{n} of {m} checked", "mass.content":"Packed {n} of {m} g",
                    "left.content":"{n} of {m} checked", "right.content":"{n} of {m} checked",
                    "old.content":"{n} of {m}", "ambiguous.content":"{n}.{m}"
                }),
                json!({
                    "progress.content":"{n} von {m}", "mass.content":"Von {m} g sind {n} verpackt",
                    "left.content":"{n} von {m}", "right.content":"{n} von {m}",
                    "old.content":"{n} von {m}", "ambiguous.content":"{n} von {m}"
                }),
            );
            let mut view = vm.render(330., 207.).unwrap();
            words.translate(&mut view, vm.program());
            let rows: Vec<_> = view.walk().map(Node::text).collect();
            assert_eq!(rows, ["1 von 18", "18 von 18", "Von 2.345,5 g sind -1.234 verpackt", "1234 of 18 checked", "1 of 1234 checked", "1 of 18 checked", "2.3"]);
        });
    }

    #[test]
    fn counts_follow_the_catalog_languages_plural_rules() {
        test_language::in_language("ru", || {
            let mut vm = runtime(
                r#"app ListView {
                view {
                    for n in [0, 1, 2, 5, 11, 21, 24] {
                        Text(plural(n, "file", "files"), id: "count-{n}")
                    }
                }
            }"#,
            );
            let mut words = catalog(
                "ru",
                json!({"count.content.one":"{n} file", "count.content.other":"{n} files"}),
                json!({
                    "count.content.one":"{n} файл", "count.content.few":"{n} файла", "count.content.many":"{n} файлов", "count.content.other":"{n} файлов"
                }),
            );
            let mut view = vm.render(500., 400.).unwrap();
            words.translate(&mut view, vm.program());
            let rows: Vec<_> = view.walk().map(Node::text).collect();
            assert_eq!(rows, ["0 файлов", "1 файл", "2 файла", "5 файлов", "11 файлов", "21 файл", "24 файла"]);
        });
    }

    #[test]
    fn private_text_malformed_slots_and_stale_sources_keep_the_original_caption() {
        let mut vm = runtime(
            r#"app People {
            state name = "1234"
            state title = "2026-12-21"
            view {
                Text("{name} min", id: "name")
                Text(title, id: "title")
                Text(date(2026, 12, 21).show(title), id: "day")
                Text("{1234} min", id: "missing")
                Text("{1234} min", id: "extra")
                Text("{1234} min", id: "changed")
                Text(plural(2, "file", "files"), id: "plural")
            }
        }"#,
        );
        let mut words = catalog(
            "de",
            json!({
                "name.content":"{n} min", "title.content":"{date}", "day.content":"{date}",
                "missing.content":"{n} min", "extra.content":"{n} min", "changed.content":"{n} hours",
                "plural.content.one":"{n} file", "plural.content.other":"{n} entries"
            }),
            json!({
                "name.content":"{n} Min.", "title.content":"Am {date}", "day.content":"Am {date}",
                "missing.content":"Min.", "extra.content":"{n} {n} Min.", "changed.content":"{n} Std.",
                "plural.content.one":"{n} Datei", "plural.content.other":"{n} Dateien"
            }),
        );
        let mut view = vm.render(500., 400.).unwrap();
        let original = view.clone();
        words.translate(&mut view, vm.program());
        assert_eq!(view, original);
    }

    #[test]
    fn a_publisher_does_not_translate_a_layer_using_the_same_pattern() -> Result<()> {
        use otalk_package::{Layer, Package, Proof};
        let dir = tempfile::tempdir()?;
        let registry = Registry::new(dir.path());
        let mut base = Package::create("counter", "Counter", "workshop")?;
        let app = str::from_utf8(&base.files["app.otalk"])?.replace("// @anchor buttons", "Text(\"{1} min\", id: \"time-{1}\")\n            // @anchor buttons");
        base.files.insert("app.otalk".into(), app.into_bytes());
        base.files.insert("catalogs/en.json".into(), br#"{"time.content":"{n} min"}"#.to_vec());
        base.files.insert("catalogs/de.json".into(), br#"{"time.content":"{n} Min."}"#.to_vec());
        let mut draft = registry.propose(base)?;
        draft.put(Layer::parse(
            r#"// @layer {"app":"counter","id":"extra","name":"Extra row","origin":"local","version":1,"host":[1,1],"base":[1,1]}
// @after buttons
Text("{2} min", id: "time-{2}")
"#,
        )?)?;
        let live = registry.activate(&draft, "person", |e| Ok(Proof::new(&e.compile(&[])?)))?;
        let mut words = Catalog::load(dir.path(), "counter", &live.revision, "de")?;
        let mut vm = Runtime::new(Arc::new(draft.effective()?.compile(&[])?)).unwrap();
        vm.open().unwrap();
        let mut view = vm.render(500., 400.).unwrap();
        words.translate(&mut view, vm.program());
        assert_eq!(view.walk().find(|n| n.key == "time-1").unwrap().text(), "1 Min.");
        assert_eq!(view.walk().find(|n| n.key == "time-2").unwrap().text(), "2 min");
        Ok(())
    }

    #[test]
    fn translated_captions_never_change_record_text_or_handlers() {
        let source = r#"app Caption {
            state project = "Save"
            view {
                Button("Save", id: "save", press: () => project = "Closed")
                Text(project, id: "dynamic")
                Field(project, name: "Project", hint: "Add a name", id: "project-{1}", change: t => project = t)
                Text("Notes", id: "notes")
            }
        }"#;
        let mut vm = runtime(source);
        let mut view = vm.render(500., 400.).unwrap();
        let catalogs = BTreeMap::from([
            ("catalogs/en.json".to_owned(), json!({"save.label":"Save","dynamic.content":"Save","project.name":"Project","project.hint":"Old name","notes.content":"Notes"}).to_string().into_bytes()),
            (
                "catalogs/de.json".to_owned(),
                json!({"save.label":"Speichern","dynamic.content":"Speichern","project.name":"Projekt","project.hint":"Name","project.text":"Invalid"}).to_string().into_bytes(),
            ),
        ]);
        let mut fallback = view.clone();
        Catalog::read(&catalogs, "fr").translate(&mut fallback, vm.program());
        assert_eq!(fallback, view);
        Catalog::read(&catalogs, "de").translate(&mut view, vm.program());
        assert_eq!(view.nodes[0].label(), "Speichern");
        assert_eq!(view.nodes[1].text(), "Save");
        assert_eq!(view.nodes[2].label(), "Projekt");
        assert_eq!(view.nodes[2].props["hint"], "Add a name");
        assert_eq!(view.nodes[2].text(), "Save");
        assert_eq!(view.nodes[2].key, "project-1");
        assert_eq!(view.nodes[3].text(), "Notes");
        vm.invoke(view.nodes[0].callbacks["press"], &[]).unwrap();
        assert_eq!(vm.state()["project"], "Closed");
    }
}
