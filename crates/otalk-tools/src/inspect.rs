//! Resolve durable IDs against one compiler snapshot. Live inspection carries
//! static control metadata only. No window text is needed for source lookup.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use otalk_check::Fixture;
use otalk_lang::{Diagnostic, Location, Position, Program, SourceIndex, SourceMap, Span, files, index::Target};
use otalk_package::{Draft, Effective, Layer, Registry};
use otalk_spec::{ParsedSpec, Spec};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::mapping::Catalog;
use crate::reviews::Reviews;
use crate::validation::{Imports, compile, options};

pub(crate) fn map<'a>(app: &str, revision: &str, source: &'a str, ends: usize, effective: &Effective) -> SourceMap<'a> {
    let mut map = SourceMap::new(app, revision, source, ends);
    // The preservation run compiles the candidate's checks alongside the
    // previous app. Only the checks share offsets, relative to their start.
    let old_end = effective.source.len();
    let same_app = source.get(..ends) == Some(effective.source.as_str());
    let same_checks = source.get(ends + 1..) == Some(effective.checks.as_str());
    let projected = |at: Span| {
        if (at.start as usize) > old_end { same_checks.then(|| Span::new(ends + at.start as usize - old_end, ends + at.end as usize - old_end)) } else { same_app.then_some(at) }
    };
    for (at, layer) in effective.origins() {
        if let Some(at) = projected(at) {
            map.set_origin(at, layer);
        }
    }
    for (at, layer, text, original) in effective.editable_origins() {
        if let Some(at) = projected(at) {
            map.set_editable(at, layer, text, original);
        }
    }
    map
}

pub(crate) fn extension_point(line: &str) -> Option<(&'static str, &str)> {
    let line = line.trim();
    if let Some(id) = line.strip_prefix("// @id ") { Some(("replace", id.trim())) } else { line.strip_prefix("// @anchor ").map(|id| ("after", id.trim())) }
}

fn index(app: &str, draft: &Draft, p: &Program, e: &Effective) -> SourceIndex {
    SourceIndex::new(p, &map(app, draft.expected.as_deref().unwrap_or(""), &p.source, p.ends, e))
}

fn spec_map<'a>(index: &SourceIndex, effective: &'a Effective) -> SourceMap<'a> {
    let mut map = SourceMap::single_file(&index.package, &index.revision, "spec.md", &effective.spec);
    for (at, layer, text, original) in effective.spec_origins() {
        map.set_editable(at, layer, text, original);
    }
    map
}

pub(crate) fn spec_diagnostics(index: &SourceIndex, effective: &Effective) -> Vec<Diagnostic> {
    index.validate_spec(&Spec::read_with_ranges(&effective.spec), &spec_map(index, effective))
}

fn specifications(parsed: &ParsedSpec, map: &SourceMap<'_>) -> BTreeMap<String, Location> {
    let mut locations = BTreeMap::new();
    for (line, range) in parsed.rules() {
        if range.id.is_some() {
            let at = map.locate(Span::new(range.bullet.start, range.bullet.end));
            locations.insert(line.id.clone(), at);
        }
    }
    locations
}

// A rule's dependency list also contains helpers used by other rules.
// Source navigation starts at the declarations tagged by the author.
fn implementations(program: &Program, index: &SourceIndex, draft: &Draft, effective: &Effective) -> BTreeMap<String, Vec<Location>> {
    let mut result = BTreeMap::<String, Vec<Location>>::new();
    let mut skipped = BTreeSet::new();
    for (decl, def) in program.declarations.iter().zip(&index.definitions) {
        let rules = match decl.target {
            Target::Function(i) => &program.lines[i as usize],
            Target::Global(i) => &program.globals[i as usize].lines,
            _ => continue,
        };
        if rules.is_empty() {
            continue;
        }
        if !effective.order.is_empty() {
            skipped.insert(decl.at.start);
        }
        let mut at = def.at.clone();
        if let Some(layer) = &at.layer {
            if at.file != format!("layers/{layer}.otalk") {
                continue;
            }
        } else if !effective.order.is_empty() {
            // An insertion in an earlier declaration can move this definition
            // in the compiled file. Keep only an exact unambiguous match.
            let Some(raw) = draft.base.files.get(&at.file).and_then(|bytes| std::str::from_utf8(bytes).ok()) else { continue };
            let Some(code) = snippet(effective, &at).filter(|text| !text.is_empty()) else { continue };
            if raw.get(at.start.byte..at.end.byte) != Some(code) {
                let mut hits = raw.match_indices(code);
                let Some((byte, _)) = hits.next() else { continue };
                if hits.next().is_some() {
                    continue;
                }
                let position = |byte| {
                    let prefix = &raw[..byte];
                    Position { byte, line: 1 + prefix.matches('\n').count(), column: 1 + prefix.rsplit('\n').next().unwrap_or("").chars().count() }
                };
                at.start = position(byte);
                at.end = position(byte + code.len());
            }
        }
        skipped.remove(&decl.at.start);
        for rule in rules {
            result.entry(rule.to_string()).or_default().push(at.clone());
        }
    }
    // One rule can appear on both a function and a view. A direct link
    // for one declaration must not hide a missing link for the other.
    if !skipped.is_empty() {
        let (ast, _) = otalk_lang::parse::parse(&effective.source);
        let locations = map(&draft.base.manifest.id, draft.expected.as_deref().unwrap_or(""), &program.source, program.ends, effective);
        let mut base = None;
        for (key, group) in tags(&ast, &locations) {
            if !group.iter().any(|tag| skipped.contains(&tag.declaration)) {
                continue;
            }
            let targets = if key.0.starts_with("layers/") {
                &group
            } else {
                let original = base.get_or_insert_with(|| original_tags(draft));
                let Some(raw) = original.get(&key) else { continue };
                // An extension can rename another function with the same rule.
                // Match tag order only within this declaration.
                if raw.len() != group.len() {
                    continue;
                }
                raw
            };
            for (current, target) in group.iter().zip(targets) {
                if skipped.contains(&current.declaration) && snippet(effective, &current.at) == Some(key.1.as_str()) {
                    result.entry(key.1.clone()).or_default().push(target.at.clone());
                }
            }
        }
    }
    result
}

struct Tag {
    declaration: u32,
    at: Location,
}

type Tags = BTreeMap<(String, String, Option<Arc<str>>), Vec<Tag>>;

fn tags(ast: &otalk_lang::ast::File, map: &SourceMap<'_>) -> Tags {
    let mut result = Tags::new();
    let mut add = |start: u32, owner: Option<Arc<str>>, lines: &[otalk_lang::ast::Name]| {
        for tag in lines {
            let at = map.locate(tag.at);
            if at.layer.is_some() && !at.file.starts_with("layers/") {
                continue;
            }
            result.entry((at.file.clone(), tag.text.to_string(), owner.clone())).or_default().push(Tag { declaration: start, at });
        }
    };
    if let Some((view, lines)) = ast.app.as_ref().and_then(|a| a.view.as_ref()) {
        add(view.at.start, None, lines);
    }
    for f in &ast.fns {
        add(f.at.start, Some(f.name.text.clone()), &f.lines);
    }
    for group in result.values_mut() {
        group.sort_by_key(|tag| tag.at.start.byte);
    }
    result
}

fn original_tags(draft: &Draft) -> Tags {
    // A companion module may declare the root view. It needs the app
    // declaration from the main file to parse. Exclude checks and assets.
    let Some(main) = draft.base.files.get(files::APP).and_then(|bytes| str::from_utf8(bytes).ok()) else { return Tags::new() };
    let mut modules = vec![(files::APP, main)];
    for (name, bytes) in &draft.base.files {
        if files::is_name(name) && !files::is_checks(name) {
            let Ok(source) = str::from_utf8(bytes) else { return Tags::new() };
            modules.push((name, source));
        }
    }
    let raw = files::join(&modules);
    let (ast, errors) = otalk_lang::parse::parse(&raw);
    if !errors.is_empty() {
        return Tags::new();
    }
    let map = SourceMap::new(&draft.base.manifest.id, draft.expected.as_deref().unwrap_or(""), &raw, raw.len());
    tags(&ast, &map)
}

pub(crate) fn schema_of(program: &Program) -> Value {
    let mut kinds = BTreeMap::new();
    for &i in &program.brings {
        let record = &program.types.records[i as usize];
        let fields: BTreeMap<_, _> = record.fields[..record.declared()].iter().map(|f| (f.name.as_ref(), program.types.show(&f.ty))).collect();
        let descriptions: BTreeMap<_, _> = record.fields[..record.declared()].iter().filter_map(|f| f.about.as_deref().map(|text| (f.name.as_ref(), text))).collect();
        let rules: Vec<_> = record.rules.iter().map(|r| r.code.as_ref()).collect();
        kinds.insert(record.name.as_ref(), json!({"fields":fields,"descriptions":descriptions,"rules":rules}));
    }
    let offers: BTreeMap<_, _> = program
        .offers
        .iter()
        .map(|offer| {
            let params: Vec<_> = offer.params.iter().map(|(name, ty)| json!({"name":name.as_ref(),"type":program.types.show(ty)})).collect();
            (offer.name.as_ref(), json!({"params":params,"result":program.types.show(&offer.result),"about":offer.about.as_ref(),"action":offer.acts}))
        })
        .collect();
    let mappings: Vec<_> = program
        .lenses
        .iter()
        .map(|lens| {
            let fields: BTreeMap<_, _> = lens.fields.iter().map(|(name, how)| (name.as_ref(), json!({"reads":how.reads(),"writes":how.writes()}))).collect();
            json!({"from":lens.from.as_ref(),"to":lens.name.as_ref(),"fields":fields,"hidden":lens.hidden})
        })
        .collect();
    json!({"app":program.name.as_ref(),"kinds":kinds,"offers":offers,"mappings":mappings})
}

pub(crate) fn migrations(before: &Program, after: &Program) -> BTreeSet<String> {
    let mut changed = BTreeSet::new();
    let keeps = |p: &Program| {
        p.keeps
            .iter()
            .map(|keep| {
                let global = &p.globals[keep.global as usize];
                (global.name.to_string(), p.types.shape(&global.ty))
            })
            .collect::<BTreeMap<_, _>>()
    };
    let old = keeps(before);
    let new = keeps(after);
    for (name, ty) in old {
        if new.get(&name) != Some(&ty) {
            changed.insert(format!("keep {name}"));
        }
    }
    let old = schema_of(before);
    let new = schema_of(after);
    if let Some(kinds) = old["kinds"].as_object() {
        for (name, kind) in kinds {
            if &new["kinds"][name] != kind {
                changed.insert(format!("kind {name}"));
            }
        }
    }
    changed
}

pub(crate) fn list(registry: &Registry) -> Result<Value> {
    let mut apps = Vec::new();
    for receipt in registry.list()? {
        let mut row = json!({"id":receipt.id,"name":receipt.name,"version":receipt.version,"enabled":receipt.enabled,"revision":receipt.revision});
        if receipt.enabled {
            match registry.edit(&receipt.id).and_then(|d| compile(registry, &d)) {
                Ok(program) => row["schema"] = schema_of(&program),
                Err(e) => row["problem"] = Value::String(e.to_string()),
            }
        }
        apps.push(row);
    }
    Ok(json!({"version":crate::VERSION,"apps":apps,"capabilities":capabilities()}))
}

fn capabilities() -> Value {
    json!([
        "discover",
        "outline",
        "requests",
        "reply",
        "guide",
        "create",
        "read",
        "read_effective",
        "locate",
        "rule",
        "definition",
        "complete",
        "inspect_source",
        "plan_layer",
        "batch",
        "propose_mapping",
        "repair",
        "preview",
        "check",
        "report",
        "apply",
        "discard",
        "undo",
        "redo",
        "cancel",
        "progress"
    ])
}

pub(crate) struct Inspection<'a> {
    pub app: &'a str,
    pub draft: &'a Draft,
    pub program: Arc<Program>,
    pub effective: Effective,
    pub index: SourceIndex,
    pub imports: Imports,
}

impl<'a> Inspection<'a> {
    pub fn new(registry: &Registry, app: &'a str, draft: &'a Draft) -> Result<Self> {
        let imports = Imports::resolve(registry, draft)?;
        let effective = draft.effective()?;
        let program = Arc::new(effective.compile(&imports.interfaces)?);
        let index = index(app, draft, &program, &effective);
        Ok(Self { app, draft, program, effective, index, imports })
    }

    fn reviews(&self, registry: &Registry, catalog: &Catalog) -> Result<Reviews> {
        let mut input = options(&self.effective, &self.imports, registry.observe(self.app)?.as_ref())?;
        input.revision = self.draft.expected.clone().context("The app is not installed.")?;
        input.schemas = catalog.hashes(&self.program);
        Reviews::current(registry, self.app, &otalk_check::Inputs::new(&self.program, &input))
    }

    /// A small index for an edit. Skip the record schema, history, live
    /// settings and proof reports that a full discovery request includes.
    pub fn outline(&self, query: &str) -> Result<Value> {
        ensure!(query.len() <= 160 && !query.chars().any(char::is_control), "Use up to 160 bytes of plain text to find an extension point.");
        let query = query.trim().to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        let matches = |text: &str| {
            terms.is_empty() || {
                let folded = text.to_lowercase();
                terms.iter().all(|term| folded.contains(term))
            }
        };
        let base = &self.draft.base;
        let declarations = self.index.definitions.iter().map(|def| (def.id.as_str(), def)).collect::<BTreeMap<_, _>>();
        let anchors = self.effective.source.lines().filter_map(|l| l.trim().strip_prefix("// @anchor ")).collect::<BTreeSet<_>>();
        let mut private = None;
        let mut points = Vec::new();
        let mut total = 0;
        for (path, bytes) in &base.files {
            if path != files::APP && (!files::is_name(path) || files::is_checks(path)) {
                continue;
            }
            let module = std::str::from_utf8(bytes)?;
            // Anchors often name an insertion point after the last item
            // in a menu. Make its enclosing caption searchable too.
            let mut containers: Vec<(usize, &str)> = Vec::new();
            for (i, line) in module.lines().enumerate() {
                let code = line.trim();
                if code.is_empty() {
                    continue;
                }
                let indent = line.len() - line.trim_start().len();
                while containers.last().is_some_and(|(col, _)| *col >= indent) {
                    containers.pop();
                }
                let Some((op, id)) = extension_point(code) else {
                    if code.ends_with('{') && !code.starts_with("//") {
                        containers.push((indent, code));
                    }
                    continue;
                };
                let def = declarations.get(id).copied();
                let members = if op == "after" { &[][..] } else { self.effective.layer_declarations(&self.program, id) };
                let body = match members {
                    [first, .., last] => first.at.to(last.at).of(&self.program.source),
                    _ => def.and_then(|d| snippet(&self.effective, &d.at)).unwrap_or_default(),
                };
                let context = if op == "after" { containers.last().map(|(_, code)| *code) } else { None };
                if !matches(id) && !matches(body) && !matches(path) && !context.is_some_and(matches) {
                    continue;
                }
                total += 1;
                if points.len() == 32 {
                    continue;
                }
                let mut point = json!({"target":id,"operation":op,"path":path,"line":i+1});
                // Keep the original marker hint for older clients. A new
                // layer must fit the currently enabled composition.
                let mut operations = Vec::new();
                if op == "after" {
                    if anchors.contains(id) {
                        operations.extend(["before", "after"]);
                    }
                } else {
                    let history = self.effective.history.get(id).map(Vec::as_slice).unwrap_or_default();
                    if let Some(layer) = history.last().and_then(|change| change.layer.as_deref()) {
                        point["current_layer"] = json!(layer);
                    }
                    let replaced = history.iter().any(|c| matches!(c.operation.as_str(), "replace" | "setting"));
                    let callable = |d: &otalk_lang::index::Declaration| match (d.kind, d.target) {
                        ("fn" | "view" | "action" | "task", Target::Function(f)) => {
                            ![self.program.view, self.program.menus, self.program.busy].contains(&Some(f)) && self.program.can_call_across_layers(f)
                        }
                        _ => false,
                    };
                    let private_state = members.iter().any(|d| match d.target {
                        Target::Function(f) => private.get_or_insert_with(|| self.program.functions_using_private_state()).contains(&f),
                        _ => false,
                    });
                    let mut hints = Vec::new();
                    match members {
                        [d] if d.kind == "setting" && !replaced => operations.push("setting"),
                        [first, ..] if members.iter().all(callable) => {
                            if members.len() > 1 {
                                point["declarations"] = json!(members.iter().map(|d| &d.name).collect::<Vec<_>>());
                                hints.push("Read this entire @id block and keep every declaration in order. A replacement covers them all. A base call would reach only the first.");
                            } else if let Target::Function(f) = first.target
                                && !private_state
                            {
                                operations.push("extend");
                                point["extend_requires"] = json!(if self.program.funcs[f as usize].inputs.is_empty() { "base()" } else { "base(...)" });
                            }
                            if !replaced {
                                operations.push("replace");
                            }
                        }
                        [] => hints.push("Edit the source file directly. This block has no matching layer declaration."),
                        _ => {}
                    }
                    if private_state {
                        point["private_state"] = true.into();
                        hints.push("A new layer cannot access the original private state by copying this body. Choose a narrower view with ordinary inputs.");
                    }
                    if !hints.is_empty() {
                        point["hint"] = hints.join(" ").into();
                    }
                }
                point["operations"] = json!(operations);
                if let Some(code) = context {
                    point["inside"] = json!(&code[..code.floor_char_boundary(240)]);
                }
                if let Some(d) = def {
                    point["name"] = json!(d.name);
                    if !terms.is_empty() && !body.is_empty() {
                        point["source"] = json!(&body[..body.floor_char_boundary(560)]);
                        if body.len() > 560 {
                            point["truncated"] = true.into();
                        }
                    }
                }
                points.push(point);
            }
        }
        // A button that appears only during an edit may have an inline
        // callback and no layer marker. Point back to the declaring view
        // even when a layer supplied the line inside it.
        let mut hits = Vec::new();
        if !terms.is_empty() {
            let mut locations = None;
            for decl in &self.program.declarations {
                if !matches!(decl.target, Target::Function(_)) || decl.kind == "check" {
                    continue;
                }
                let mut offset = decl.at.start as usize;
                for line in decl.at.of(&self.program.source).split_inclusive('\n') {
                    let from = offset;
                    offset += line.len();
                    let text = line.trim();
                    if text.is_empty() || text.starts_with("//") || !matches(text) {
                        continue;
                    }
                    let start = from + line.len() - line.trim_start().len();
                    let locations = locations.get_or_insert_with(|| map(self.app, &self.index.revision, &self.program.source, self.program.ends, &self.effective));
                    let at = locations.locate(Span::new(start, start + text.len()));
                    hits.push(json!({"definition":decl.id,"path":at.file,"line":at.start.line,"text":&text[..text.floor_char_boundary(320)]}));
                    break;
                }
                if hits.len() == 8 {
                    break;
                }
            }
        }
        let spec = Spec::read(&self.effective.spec);
        let rules = spec
            .lines()
            .filter(|line| matches(&line.id) || matches(&line.words()))
            .take(12)
            .map(|line| json!({"id":line.id,"text":line.words().chars().take(240).collect::<String>()}))
            .collect::<Vec<_>>();
        let layers = self
            .draft
            .layers
            .iter()
            .map(|layer| {
                let info = layer.info();
                json!({"id":info.id,"name":info.name,"base":info.base,"enabled":!self.draft.disabled.contains(&info.id)})
            })
            .collect::<Vec<_>>();
        let checks = self
            .index
            .checks
            .iter()
            .filter(|check| matches(&check.rule) || matches(&check.name))
            .take(8)
            .map(|check| json!({"rule":check.rule,"name":check.name,"path":check.at.file,"line":check.at.start.line}))
            .collect::<Vec<_>>();
        Ok(json!({"app":self.app,"version":base.manifest.version,"layers":layers,"targets":points,"total_targets":total,"matches":hits,"rules":rules,"checks":checks}))
    }

    pub fn discover(&self, registry: &Registry, catalog: &Catalog) -> Result<Value> {
        let draft = self.draft;
        let effective = &self.effective;
        let reviews = self.reviews(registry, catalog)?;
        let history = registry.history(self.app)?;
        let revision = draft.expected.as_deref().context("The app is not installed.")?;
        let last_verified = reviews.last_verified(registry, self.app, revision, self.index.rules.keys().map(String::as_str), Some(&history))?;
        let layers: Vec<_> = draft.layers.iter().map(Layer::info).collect();
        let descriptions: BTreeMap<_, _> = draft
            .layers
            .iter()
            .filter_map(|layer| {
                // A layer can start with a bullet in the app's last
                // section. Supply that section when reading it alone.
                let text = layer.specification()?;
                let own = Spec::read(&format!("##\n{}", &text[..text.floor_char_boundary(8192)]));
                let lines = own.lines().take(4).map(|line| line.words().chars().take(160).collect::<String>()).collect::<Vec<_>>();
                Some((&layer.info().id, lines))
            })
            .collect();
        let fixture = Fixture { settings: effective.settings.clone(), ..Default::default() };
        let settings = otalk_check::settings(self.program.clone(), &fixture, &self.imports.programs)?;
        let files: Vec<_> = draft.base.files.keys().collect();
        let parsed = Spec::read_with_ranges(&effective.spec);
        let map = spec_map(&self.index, effective);
        let rules: BTreeMap<_, _> = parsed.spec().lines().map(|l| (&l.id, l.words())).collect();
        let access: Vec<_> = self
            .program
            .needs
            .iter()
            .map(|n| json!({"operation":n.access.to_string(),"because":n.because.as_ref(),"fields":n.fields.as_ref().map(|fields|fields.iter().map(|s|s.as_ref()).collect::<Vec<_>>())}))
            .collect();
        let dependencies: BTreeMap<_, _> = self.imports.programs.iter().map(|program| (program.name.as_ref(), schema_of(program))).collect();
        Ok(json!({
            "version":crate::VERSION,"capabilities":capabilities(),"manifest":draft.base.manifest,
            "rules":self.index.rules,"text":rules,"specifications":specifications(&parsed, &map),"implementations":implementations(&self.program,&self.index,draft,effective),
            "definitions":self.index.definitions,
            "checks":self.index.checks,"settings":settings,"layers":layers,"disabled":draft.disabled,"layer_descriptions":descriptions,
            "dependencies":draft.base.manifest.dependencies,"files":files,"access":access,
            "history":history,"reviews":{"replay":reviews.replay,"last_verified":last_verified,"reports":reviews.reports},"schema":schema_of(&self.program),"imported_schemas":dependencies,
            "diagnostics":self.index.validate_spec(&parsed, &map),
        }))
    }

    pub fn rule(&self, registry: &Registry, catalog: &Catalog, id: &str) -> Result<Value> {
        let reviews = self.reviews(registry, catalog)?;
        let reports: Vec<_> = reviews.reports.iter().filter(|r| r.rule == id).collect();
        let rule = self.index.rules.get(id).context("There is no rule with that ID.")?;
        let revision = self.draft.expected.as_deref().context("The app is not installed.")?;
        let last_verified = reviews.last_verified(registry, self.app, revision, std::iter::once(id), None)?;
        let parsed = Spec::read_with_ranges(&self.effective.spec);
        let text = parsed.spec().line(id).map(|line| line.words());
        let map = spec_map(&self.index, &self.effective);
        let checks: Vec<_> = rule.checks.iter().map(|&i| &self.index.checks[i]).collect();
        let example = rule.checks.iter().map(|&i| self.program.checks[i].at.of(&self.program.source)).min_by_key(|c| c.len());
        Ok(json!({"rule":id,"text":text,"specification":specifications(&parsed, &map).get(id),"definitions":rule.definitions,"checks":checks,"accesses":rule.accesses,"example":example,
            "replay":reviews.replay.get(id),"last_verified":last_verified.get(id),"reports":reports}))
    }

    pub fn definition(&self, registry: &Registry, id: &str) -> Result<Value> {
        let definition = self.index.definition(id).context("No definition has that name or ID. For a control, send outline with its label or key and use the definition in result.matches.")?;
        let id = definition.id.as_str();
        let base = registry.base(self.app)?;
        let published = base.effective()?;
        let original = published.compile(&self.imports.interfaces)?;
        let shipped = index(self.app, &base, &original, &published);
        let rules: Vec<_> = self.index.rules.iter().filter_map(|(key, rule)| rule.definitions.iter().any(|name| name == id).then_some(key)).collect();
        let mut seen = BTreeSet::new();
        let mut pending = definition.dependencies.clone();
        while let Some(id) = pending.pop() {
            if seen.insert(id.clone())
                && let Some(d) = self.index.definition(&id)
            {
                pending.extend(d.dependencies.iter().cloned());
            }
        }
        Ok(json!({
            "definition":definition,"rules":rules,"dependencies":seen,
            "effective":snippet(&self.effective,&definition.at),
            "shipped":shipped.definitions.iter().find(|d| d.id == id).and_then(|d|snippet(&published,&d.at)),
            "history":self.effective.history.get(id)
        }))
    }

    pub fn inspect_source(&self, path: &str, byte: usize, prefix: &str) -> Result<Value> {
        let text = source_text(&self.effective, path).context("Choose a module or an enabled layer in this revision.")?;
        ensure!(text.is_char_boundary(byte), "Choose a byte offset at a character boundary in {path}.");
        Ok(json!({
            "path":path,"byte":byte,"type":self.index.type_at(path, byte),
            "definition":self.index.definition_at(path,byte),
            "completions":self.index.complete_at(path,byte,prefix)
        }))
    }

    pub fn locate(&self, root: &Path, window: Option<&str>, id: &str) -> Result<Value> {
        let revision = self.draft.expected.as_deref().context("The app is not installed.")?;
        let map = map(self.app, revision, &self.program.source, self.program.ends, &self.effective);
        let control = if let Some(window) = window {
            let n = window.parse::<u64>().context("Choose a numbered window.")?;
            let dir = root.join(self.app).join("windows");
            ensure!(dir.symlink_metadata()?.is_dir(), "Window inspection is unavailable.");
            let path = dir.join(format!("window-{n}.json"));
            let snapshot: Window = serde_json::from_slice(&crate::client::read(&path)?)?;
            ensure!(snapshot.version == 1 && snapshot.app == self.app && snapshot.window == window && snapshot.revision == revision, "This window does not show the requested revision.");
            snapshot.controls.into_iter().find(|node| node.id == id)
        } else {
            let fixture = Fixture { settings: self.effective.settings.clone(), ..Default::default() };
            let preview = otalk_check::preview_with(self.program.clone(), &fixture, &[], &self.imports.programs, Default::default())?;
            preview.view.walk().find(|node| node.key == id).map(|node| Control {
                id: node.key.clone(),
                kind: node.kind.clone(),
                start: node.start,
                end: node.end,
                rules: node.rules.clone(),
                actions: node.callbacks.keys().cloned().collect(),
            })
        }
        .context("This control is unavailable in the selected window.")?;
        let at = map.locate(Span { start: control.start, end: control.end });
        // An inserted control and its containing view can belong to two
        // different source files. Match the original compiled spans first.
        let definition =
            self.program.declarations.iter().filter(|d| d.at.start <= control.start && d.at.end >= control.end).min_by_key(|d| d.at.end - d.at.start).and_then(|d| self.index.definition(&d.id));
        Ok(json!({"id":id,"kind":control.kind,"at":at,"rules":control.rules,"actions":control.actions,"definition":definition}))
    }
}

#[derive(Deserialize)]
struct Window {
    version: u32,
    app: String,
    window: String,
    revision: String,
    controls: Vec<Control>,
}

#[derive(Deserialize)]
struct Control {
    id: String,
    kind: String,
    start: u32,
    end: u32,
    rules: Vec<String>,
    actions: Vec<String>,
}

fn snippet<'a>(effective: &'a Effective, at: &Location) -> Option<&'a str> {
    source_text(effective, &at.file)?.get(at.start.byte..at.end.byte)
}

pub(crate) fn source_text<'a>(effective: &'a Effective, path: &str) -> Option<&'a str> {
    if let Some(layer) = path.strip_prefix("layers/").and_then(|s| s.strip_suffix(".otalk")) {
        return effective.layer_source(layer);
    }
    let (joined, main) = if files::is_checks(path) { (&effective.checks, files::CHECKS) } else { (&effective.source, files::APP) };
    files::get(joined, main, path)
}
