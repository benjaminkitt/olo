//! The compiler numbers view-local state with the app's other globals.
//! A live edit can change those numbers without changing any fields.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use otalk_lang::{
    Program, Span,
    ast::{ExprKind, Part},
    emit::Op,
    facts::fingerprint,
    library::library,
    parse::parse_expr,
};
use serde_json::Value as J;

use super::{Res, Runtime, stop};
use crate::value::{Key, Map, Value};

#[derive(Clone)]
pub(super) struct Local {
    pub key: String,
    pub scope: Option<u64>,
    movable: bool,
}

// A literal ID on a field bound directly to this local distinguishes
// otherwise identical declarations in two branches of the same view.
fn field_ids(program: &Program) -> HashMap<usize, Option<String>> {
    let mut ids = HashMap::new();
    let mut reads = HashMap::new();
    for f in &program.funcs {
        for (&op, &at) in f.ops.iter().zip(&f.spans) {
            if let Op::Global(i) = op
                && program.globals[i as usize].own
            {
                reads.insert(at, i as usize);
            }
            let Op::Element(n) = op else { continue };
            let element = &library().elements[program.tables.elements[n as usize].element as usize];
            if reads.is_empty() || !matches!(element.name.as_ref(), "Field" | "Editor" | "Stepper") {
                continue;
            }
            let Ok(expr) = parse_expr(at.of(&program.source)) else { continue };
            let ExprKind::Call(_, args, _) = expr.kind else { continue };
            let Some(value) = args.iter().find(|a| a.name.as_deref().is_none_or(|n| n == "text" || n == "value")) else { continue };
            let span = Span { start: at.start + value.value.at.start, end: at.start + value.value.at.end };
            let Some(&global) = reads.get(&span) else { continue };
            let Some(id) = args.iter().find(|a| a.name.as_deref() == Some("id")) else { continue };
            let ExprKind::Text(parts) = &id.value.kind else { continue };
            let [Part::Plain(id)] = parts.as_slice() else { continue };
            if !id.is_empty() {
                ids.entry(global).and_modify(|other| *other = None).or_insert_with(|| Some(id.clone()));
            }
        }
    }
    ids
}

pub(super) fn names(program: &Program) -> HashMap<usize, Local> {
    if !program.globals.iter().any(|g| g.own) {
        return HashMap::new();
    }
    let controls = field_ids(program);
    let mut groups = HashMap::new();
    let mut counts = HashMap::new();
    for (i, global) in program.globals.iter().enumerate().filter(|(_, g)| g.own) {
        let before = program.declarations.partition_point(|d| d.at.start <= global.at.start);
        let view = before.checked_sub(1).filter(|&n| {
            let view = &program.declarations[n];
            view.kind == "view" && global.at.end <= view.at.end
        });
        let name = global.name.split_once(" of a part, ").map_or(global.name.as_ref(), |(name, _)| name);
        let id = controls.get(&i).and_then(Option::as_deref).unwrap_or_default();
        *counts.entry((view, name)).or_insert(0) += 1;
        groups.entry((view, name, id)).or_insert_with(Vec::new).push(i);
    }
    let mut names = HashMap::new();
    let mut scopes = HashMap::new();
    for ((view, name, id), members) in groups {
        let declaration = view.map(|i| &program.declarations[i]);
        let owner = declaration.map_or("", |v| v.id.as_str());
        // Only an unchanged view can safely use declaration order as a tie breaker.
        let ambiguous = view.is_none() || members.len() > 1 || id.is_empty() && counts[&(view, name)] > 1;
        let scope = ambiguous.then(|| *scopes.entry(view).or_insert_with(|| fingerprint([declaration.map_or(program.source.as_ref(), |v| v.at.of(&program.source))])));
        for (count, i) in members.into_iter().enumerate() {
            let key = format!("$part:{count}:{name}:{}:{id}:{owner}", id.len());
            names.insert(i, Local { key, scope, movable: !ambiguous && !id.is_empty() });
        }
    }
    names
}

// A local's map holds one entry per parent and occurrence. During the
// first frame after a transfer the parent can have a new generated ID.
#[derive(Default)]
pub(crate) struct Instances {
    seen: HashSet<(u16, i64)>,
    saved: HashMap<u16, Match>,
}

enum Match {
    Single,
    Exact,
    Moved,
    Added,
}

impl Instances {
    pub(super) fn reset(&mut self, globals: &[Value], imported: Option<&HashMap<usize, Local>>) {
        self.seen.clear();
        self.saved.clear();
        let Some(names) = imported else { return };
        for (&i, local) in names {
            if let Value::Map(_, all) = &globals[i]
                && !all.is_empty()
            {
                self.saved.insert(i as u16, if local.movable && all.len() == 1 { Match::Single } else { Match::Exact });
            }
        }
    }

    pub(crate) fn begin(&mut self, own: u16, part: i64, global: &mut Value, first: Value) {
        self.seen.insert((own, part));
        let Value::Map(_, all) = global else { return };
        let key = Key(Value::int(part));
        if all.contains_key(&key) {
            if let Some(state @ Match::Single) = self.saved.get_mut(&own) {
                *state = Match::Exact;
            }
            return;
        }
        let all = Arc::make_mut(all);
        let value = match self.saved.get_mut(&own) {
            Some(state @ Match::Single) => {
                *state = Match::Moved;
                all.shift_remove_index(0).expect("one saved field").1
            }
            Some(state @ Match::Exact) => {
                *state = Match::Added;
                first
            }
            _ => first,
        };
        all.insert(key, value);
    }

    pub(super) fn finish(&self, own: u16, all: &mut Arc<Map>) -> Res<()> {
        let before = all.len();
        Arc::make_mut(all).retain(|k, _| self.seen.contains(&(own, k.0.as_int())));
        // A move needs exactly one instance on both sides. With multiple
        // instances, adding or deleting rows is safe while the rest match.
        let ambiguous = match self.saved.get(&own) {
            Some(Match::Moved) => all.len() != 1,
            Some(Match::Added) => all.len() < before,
            _ => false,
        };
        if ambiguous {
            return stop("Olo cannot tell which field should keep your draft. Save a copy before changing this view.");
        }
        Ok(())
    }
}

fn numbered(fields: &serde_json::Map<String, J>) -> bool {
    fields.keys().any(|name| !name.starts_with('$') && name.contains(" of a part, "))
}

impl Runtime {
    /// Older windows used a numbered global name for each view-local value.
    pub fn has_numbered_parts(state: &J) -> bool {
        state.as_object().is_some_and(numbered) || state["$otalk"]["removed"].as_object().is_some_and(numbered)
    }

    /// Use this when one program accounts for all saved fields.
    pub fn migrate_window_parts(original: &Program, state: &J) -> Res<J> {
        WindowMigration::new(original, state, vec![])?.finish()
    }
}

/// A closed window can skip several published revisions. Its active
/// fields belong to the revision that saved it. Removed fields can
/// belong to any earlier revision the window displayed.
pub struct WindowMigration {
    app: Arc<str>,
    mapped: J,
    candidates: HashMap<Arc<str>, Local>,
}

impl WindowMigration {
    pub fn new(original: &Program, state: &J, origins: Vec<(Span, String)>) -> Res<Self> {
        if original.validate().is_err() {
            return stop("Invalid bytecode. Recompile this app.");
        }
        let mut migration = Self { app: original.name.clone(), mapped: state.clone(), candidates: HashMap::new() };
        let parts = names(original);
        if migration.needs_history() {
            migration.match_removed(original, origins, &parts)?;
        }
        let Some(fields) = migration.mapped.as_object_mut() else { return stop("Missing saved window values.") };
        for (index, part) in parts {
            let name = original.globals[index].name.as_ref();
            let Some(value) = fields.remove(name) else { continue };
            if fields.insert(part.key.clone(), value).is_some() {
                return stop("This window has two saved values for the same field.");
            }
            if let Some(meta) = fields.get_mut("$otalk") {
                if meta["removed"].get(&part.key).is_some() || meta["removed"].get(name).is_some() {
                    return stop("This window has two saved values for the same field.");
                }
                let Some(slots) = meta.get_mut("slots").and_then(J::as_object_mut) else { return stop("Missing saved window types.") };
                let Some(mut info) = slots.remove(name).filter(J::is_object) else { return stop("A saved declaration has no type information.") };
                if let Some(scope) = part.scope {
                    info["scope"] = scope.into();
                }
                if slots.insert(part.key, info).is_some() {
                    return stop("This window has two saved types for the same field.");
                }
            } else if part.scope.is_some() {
                return stop("This saved window has no types for its repeated field names.");
            }
        }
        if numbered(fields) {
            return stop("The original app revision does not match this saved window.");
        }
        Ok(migration)
    }

    pub fn needs_history(&self) -> bool {
        self.mapped["$otalk"]["removed"].as_object().is_some_and(numbered)
    }

    /// Consider every predecessor even after a match. Another source
    /// might have used the same slot for a different field.
    pub fn consider(&mut self, program: &Program, origins: Vec<(Span, String)>) -> Res<()> {
        if program.name != self.app || program.validate().is_err() {
            return stop("This app revision cannot identify the saved fields.");
        }
        self.match_removed(program, origins, &names(program))
    }

    fn match_removed(&mut self, program: &Program, origins: Vec<(Span, String)>, parts: &HashMap<usize, Local>) -> Res<()> {
        let removed = &self.mapped["$otalk"]["removed"];
        let layers = crate::layers::Layers::new(origins, program)?;
        for (&index, part) in parts {
            let global = &program.globals[index];
            let Some(entry) = removed.get(&*global.name) else { continue };
            if entry.as_array().is_none_or(|pair| pair.len() != 2 || !pair[0].is_object()) {
                return stop("This snapshot has invalid saved declarations.");
            }
            let info = &entry[0];
            if info["storage"] != "state" || info["shape"] != program.types.shape(&global.ty) || info["owner"] != serde_json::json!(layers.owner(global.at)) {
                continue;
            }
            if let Some(previous) = self.candidates.get(&global.name) {
                if previous.key != part.key || previous.scope != part.scope {
                    return stop("Different fields used the same saved number. Open the draft with the version that last displayed it.");
                }
            } else {
                self.candidates.insert(global.name.clone(), part.clone());
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> Res<J> {
        for (name, part) in self.candidates {
            if self.mapped.get(&part.key).is_some() {
                return stop("This window has two saved values for the same field.");
            }
            let removed = self.mapped["$otalk"]["removed"].as_object_mut().expect("matched declarations");
            let mut entry = removed.remove(&*name).expect("matched draft");
            if let Some(scope) = part.scope {
                entry[0]["scope"] = scope.into();
            }
            if removed.insert(part.key, entry).is_some() {
                return stop("This window has two saved values for the same field.");
            }
        }
        if Runtime::has_numbered_parts(&self.mapped) {
            return stop("The app history is missing the fields that held these drafts.");
        }
        Ok(self.mapped)
    }
}
