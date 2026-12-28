use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use olo_kit::search;
use otalk_store::{Edit, Kind, Proposed, Removal, Store, Who, schema::Shape};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    Catalog,
    Records(Listing),
    Open(Key),
    Mappings(Key),
    Review(Proposal),
    Apply(Review),
    Download,
    Read { token: String, offset: u64 },
    Upload,
    Write { token: String, offset: u64, bytes: Vec<u8> },
    Restore(String),
    Cancel(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    Catalog(Catalog),
    Records(Page),
    Open(Record),
    Mappings(Vec<Example>),
    Review(Review),
    Done(String),
    Restored(usize),
    Transfer { token: String, size: u64 },
    Bytes(Vec<u8>),
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Catalog {
    pub kinds: Vec<Kind>,
    pub apps: BTreeMap<i64, String>,
    pub location: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Listing {
    pub kind: String,
    pub field: String,
    pub deleted: bool,
    pub query: String,
    pub sort: Option<(usize, bool)>,
    pub offset: usize,
    pub sequence: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Page {
    pub sequence: i64,
    pub rows: Vec<Row>,
    pub total: usize,
}

pub const PAGE: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub kind: String,
    pub id: String,
    pub revision: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Row {
    pub key: Key,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub key: Key,
    pub fields: Vec<Detail>,
    pub deleted: bool,
    pub history: Vec<Revision>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Detail {
    pub name: String,
    pub shape: String,
    pub text: String,
    pub editable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Example {
    pub mapping: otalk_store::schema::Mapping,
    pub app: String,
    pub source: String,
    pub projected: String,
    pub writes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Revision {
    pub number: i64,
    pub at: String,
    pub app: String,
    pub why: String,
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Change {
    Set { field: String, text: String },
    Delete,
    Restore(i64),
    Undo(i64),
    Purge,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Proposal {
    pub key: Key,
    pub change: Change,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Review {
    pub proposal: Proposal,
    pub title: String,
    pub message: String,
    pub differences: Vec<[String; 3]>,
    pub removal: Option<Removal>,
    pub undo_stamp: Option<String>,
    pub blocked: bool,
    pub footer: String,
}

fn shared(kind: &str) -> Result<()> {
    ensure!(!kind.starts_with("keep ") && !kind.is_empty(), "Only the app can open its private data.");
    Ok(())
}

fn now() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn clipped(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_string();
    }
    format!("{}…", &s[..s.floor_char_boundary(limit)])
}

fn show(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}

fn display(v: &Value) -> String {
    clipped(&show(v), 1024).replace(['\n', '\r'], " ")
}

pub(crate) fn shape_name(shape: &Shape) -> String {
    match shape {
        Shape::List(v) => format!("List<{}>", shape_name(v)),
        Shape::Map(k, v) => format!("Map<{}, {}>", shape_name(k), shape_name(v)),
        Shape::Option(v) => format!("{}?", shape_name(v)),
        Shape::Id(k) => format!("Id<{k}>"),
        Shape::Record(k) | Shape::Enum(k) => k.clone(),
        Shape::Time => "Time (ISO 8601)".into(),
        Shape::Duration => "Duration (ms)".into(),
        _ => format!("{shape:?}"),
    }
}

fn instant(zone: &jiff::tz::TimeZone, value: &Value) -> Option<jiff::Zoned> {
    let time = jiff::Timestamp::from_millisecond(value.as_i64()?).ok()?;
    Some(time.to_zoned(zone.clone()))
}
fn label(zone: &jiff::tz::TimeZone, shape: Option<&Shape>, value: &Value) -> String {
    if let Some(Shape::Time) = shape
        && let Some(z) = instant(zone, value)
    {
        return z.strftime("%Y-%m-%d %H:%M:%S").to_string();
    }
    display(value)
}
fn input(zone: &jiff::tz::TimeZone, shape: &Shape, value: &Value) -> String {
    match shape {
        Shape::Text if value.is_null() => String::new(),
        Shape::Text | Shape::Date | Shape::Color | Shape::Id(_) => show(value),
        Shape::Time => instant(zone, value).map(|z| format!("{}{}", z.datetime(), z.offset())).unwrap_or_else(|| show(value)),
        _ => value.to_string(),
    }
}

/// Put the first changed character near the left edge of both cells,
/// even if the edit came at the end of a long field.
fn comparison(zone: &jiff::tz::TimeZone, shape: Option<&Shape>, old: Option<&Value>, new: Option<&Value>) -> [String; 2] {
    let render = |v: Option<&Value>| match v {
        None => String::new(),
        Some(v) if matches!(shape, Some(Shape::Time)) => input(zone, &Shape::Time, v),
        Some(Value::String(s)) if s.is_empty() || s.chars().any(char::is_control) => Value::String(s.clone()).to_string(),
        Some(v) => show(v),
    };
    let first = render(old);
    let second = render(new);
    let shared = first.chars().zip(second.chars()).take_while(|(a, b)| a == b).map(|(c, _)| c.len_utf8()).sum::<usize>();
    let start = first[..shared].char_indices().rev().nth(2).map_or(0, |(i, _)| i);
    let excerpt = |text: &str| {
        if shared > 8 && start > 0 { format!("…{}", clipped(&text[start..], 384)) } else { clipped(text, 384) }
    };
    [excerpt(&first), excerpt(&second)]
}

fn parse(shape: &Shape, text: &str) -> Result<Value> {
    ensure!(text.len() <= 64 * 1024, "Edit this long value in its app.");
    Ok(match shape {
        Shape::Text | Shape::Date | Shape::Color | Shape::Id(_) => Value::String(text.to_string()),
        Shape::Time => text.parse::<jiff::Timestamp>().map_err(|_| anyhow::anyhow!("Enter a date and time with its UTC offset, such as 2026-12-21T09:00:00-08:00."))?.as_millisecond().into(),
        _ => serde_json::from_str(text).map_err(|_| anyhow::anyhow!("Enter a valid JSON value for this field."))?,
    })
}

fn records(store: &Store, q: Listing) -> Result<Response> {
    shared(&q.kind)?;
    let zone = store.zone();
    let shape = store.fields_for(&q.kind)?.into_iter().find(|f| f.name == q.field).map(|f| f.shape);
    let text = |value: &Value| label(&zone, shape.as_ref(), value);
    let query = search::Query::parse(&q.query, &[]);
    let test = |id: &str, value: &Value| query.matches(|_, needle| needle.in_text(id) || needle.in_text(&show(value)) || matches!(shape, Some(Shape::Time)) && needle.in_text(&text(value)));
    let page = store.browse(
        otalk_store::query::Browse { kind: &q.kind, field: &q.field, deleted: q.deleted, sort: q.sort, offset: q.offset, limit: PAGE, sequence: q.sequence },
        if q.query.trim().is_empty() { None } else { Some(&test) },
    )?;
    let rows = page.rows.into_iter().map(|row| Row { key: Key { kind: q.kind.clone(), id: row.id, revision: row.revision }, value: text(&row.value) }).collect();
    Ok(Response::Records(Page { sequence: page.sequence, total: page.total, rows }))
}

fn schema(store: &Store, key: &Key) -> Result<Kind> {
    shared(&key.kind)?;
    store.inspect(now())?.into_iter().find(|k| k.name == key.kind).context("This kind is no longer available.")
}

fn versions(store: &Store, key: &Key) -> Result<Vec<otalk_store::data::Version>> {
    shared(&key.kind)?;
    let versions = store.versions(&key.kind, &key.id)?;
    ensure!(versions.last().is_some_and(|v| v.seq == key.revision), "Another window changed this record. Return to the list and refresh.");
    Ok(versions)
}

fn open(store: &Store, key: Key) -> Result<Response> {
    let schema = schema(store, &key)?;
    let all = versions(store, &key)?;
    let deleted = all.last().is_some_and(|v| v.body.is_none());
    let body = all.iter().rev().find_map(|v| v.body.as_ref()).context("The previous version is no longer available.")?;
    let mut fields = vec![];
    let mut remaining = 96 * 1024usize;
    let zone = store.zone();
    for f in schema.fields {
        let value = input(&zone, &f.shape, &body[&f.name]);
        let editable = !deleted && value.len() <= remaining.min(64 * 1024) && !value.contains(['\n', '\r']);
        let text = if editable {
            remaining -= value.len();
            value
        } else {
            label(&zone, Some(&f.shape), &body[&f.name])
        };
        fields.push(Detail { name: f.name, shape: shape_name(&f.shape), text, editable });
    }
    let history = all
        .iter()
        .rev()
        .take(128)
        .map(|v| Revision { number: v.seq, at: label(&zone, Some(&Shape::Time), &Value::from(v.at)), app: clipped(&v.app, 128), why: clipped(&v.why, 256), deleted: v.body.is_none() })
        .collect();
    Ok(Response::Open(Record { key, deleted, fields, history }))
}

// Only the current owner's broker can ask for examples. Use the same
// projection as a subscription, including its field mask and row filter.
fn examples(store: &Store, key: &Key) -> Result<Response> {
    let time = now();
    let zone = store.zone();
    let generation = store.gate_count();
    let schema = schema(store, key)?;
    let all = versions(store, key)?;
    let value = all.last().and_then(|v| v.body.as_ref()).context("Restore this record to see its mappings.")?;
    let mut rows = Vec::new();
    for app in store.apps()?.into_iter().filter(|a| schema.readers.contains(&a.id)) {
        let ready = store.bound(&app.origin)?;
        let door = otalk_store::Door::new(store, ready.clone());
        for (alias, via) in &ready.vias {
            if via.kind.as_ref() != key.kind || via.lenses.is_empty() || !door.may_observe(alias, time)? {
                continue;
            }
            let description = door.describe(alias.to_string(), time)?;
            let Some(mapping) = description.mapping else { continue };
            let query = otalk_store::Find { kind: alias.clone(), id: Some(key.id.clone()), ..Default::default() };
            let (_, projected) = door.snapshot(&[query], time)?;
            let Some((_, record)) = projected.first() else { continue };
            ensure!(record.revision == key.revision, "Another app changed this record. Open it again.");
            let predicates = ready.yours(alias, vec![]);
            for column in description.fields {
                ensure!(rows.len() < 128, "There are too many mappings to show together.");
                let source = column
                    .reads
                    .iter()
                    .filter(|n| !predicates.contains(n) || column.reads.len() == predicates.len())
                    .map(|n| {
                        let v = &value[&**n];
                        let shape = schema.fields.iter().find(|f| f.name == n.as_ref()).map(|f| &f.shape);
                        let text = if matches!(shape, Some(Shape::Time)) { instant(&zone, v).map_or_else(|| display(v), |z| z.strftime("%H:%M").to_string()) } else { display(v) };
                        format!("{n} = {text}")
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let writes = column.writes.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
                let target = &record.body[&column.name];
                let shown = if column.shape == "Time" { instant(&zone, target).map_or_else(|| display(target), |z| z.strftime("%H:%M").to_string()) } else { display(target) };
                rows.push(Example {
                    app: clipped(&app.version.parts.title, 64),
                    mapping: mapping.clone(),
                    source: if source.is_empty() { "Default or private field".into() } else { clipped(&source, 384) },
                    projected: clipped(&format!("{alias}.{} = {}", column.name, shown), 384),
                    writes: if writes.is_empty() { "Read only".into() } else { clipped(&writes, 128) },
                });
            }
        }
    }
    ensure!(store.gate_count() == generation, "Access changed. Open the record again.");
    rows.sort_by(|a, b| a.mapping.id.cmp(&b.mapping.id));
    Ok(Response::Mappings(rows))
}

fn mutation(key: &Key, change: &Change, kind: &Kind) -> Result<Edit> {
    let id = key.id.as_str().into();
    let name = key.kind.as_str().into();
    match change {
        Change::Set { field, text } => {
            let f = kind.fields.iter().find(|f| f.name == *field).context("This field no longer exists.")?;
            let value = parse(&f.shape, text)?;
            Ok(Edit::Change { kind: name, id, fields: [(field.clone(), value)].into_iter().collect() })
        }
        Change::Delete => Ok(Edit::Delete { kind: name, id }),
        _ => bail!("Choose a record edit."),
    }
}

fn review_undo(store: &Store, proposal: Proposal, sequence: i64) -> Result<Review> {
    let plan = store.plan_inverse(sequence)?;
    let zone = store.zone();
    let blocked = plan.changes.iter().any(|c| !c.conflicts.is_empty());
    let mut differences = Vec::new();
    let mut private = 0;
    let mut origins = Vec::new();
    let apps = store.apps()?;
    let grouped = plan.changes.iter().filter(|c| !c.kind.starts_with("keep ")).count() > 1;
    for row in &plan.changes {
        if row.kind.starts_with("keep ") {
            private += 1;
            continue;
        }
        let fields = store.fields_for(&row.kind)?;
        let actor = if row.actor == "person" { "You" } else { &row.actor };
        let author = if row.layer.is_empty() { actor.to_string() } else { format!("{actor} via {}", row.layer) };
        let app = match row.app.as_str() {
            "inspector" => "Data Inspector",
            "fixture" => "Sample records",
            name => name.strip_prefix("app ").and_then(|s| s.parse::<i64>().ok()).and_then(|id| apps.iter().find(|a| a.id == id)).map_or(name, |a| a.version.parts.title.as_str()),
        };
        let record = format!("{} / {}", row.kind, row.id);
        let origin = clipped(&format!("{record} · {author} · {app}"), 240);
        origins.push(origin);
        let field_label = |name: &str| if grouped { format!("{record} · {name}") } else { name.to_owned() };
        if blocked {
            for overlap in &row.conflicts {
                if overlap.field == "*" {
                    let status = |v: &Value| if v.is_null() { String::from("Deleted") } else { String::from("Present") };
                    differences.push([format!("Record (#{})", overlap.sequence), status(&overlap.chosen), status(&overlap.later)]);
                    continue;
                }
                let name = format!("{} (#{})", overlap.field, overlap.sequence);
                let shape = fields.iter().find(|f| f.name == overlap.field).map(|f| &f.shape);
                let [chosen, later] = comparison(&zone, shape, Some(&overlap.chosen), Some(&overlap.later));
                differences.push([clipped(&field_label(&name), 160), chosen, later]);
            }
        } else {
            for field in row.fields.iter().filter(|f| f.as_str() != "*") {
                let shape = fields.iter().find(|f| f.name == *field).map(|f| &f.shape);
                let before = row.current.as_ref().and_then(|v| v.get(field));
                let after = row.proposed.as_ref().and_then(|v| v.get(field));
                let [before, after] = comparison(&zone, shape, before, after);
                differences.push([clipped(&field_label(field), 160), before, after]);
            }
            if !row.later.is_empty() {
                let history = row.later.iter().map(|v| format!("#{v}")).collect::<Vec<_>>().join(", ");
                differences.push(["Later revisions".into(), clipped(&history, 384), "Kept".into()]);
            }
        }
        ensure!(differences.len() <= 128, "Too many changed fields for one review.");
    }
    if private > 0 {
        differences.push(["App-private values".into(), private.to_string(), "Hidden".into()]);
    }
    let (title, message) = if blocked {
        ("A newer edit conflicts".to_string(), "Compare the two values. Undo is unavailable while they conflict.")
    } else {
        (format!("Undo revision {sequence}?"), "Only local changes will be undone. Sent messages and remote edits stay as they are.")
    };
    Ok(Review { proposal, title, message: message.into(), differences, removal: None, undo_stamp: Some(plan.stamp()?), blocked, footer: origins.join(" · ") })
}

fn review(store: &Store, proposal: Proposal) -> Result<Review> {
    let key = &proposal.key;
    let kind = schema(store, key)?;
    let versions = versions(store, key)?;
    let current = versions.last().and_then(|v| v.body.clone());
    let mut removal = None;
    let (title, message, after) = match &proposal.change {
        Change::Undo(seq) => {
            ensure!(versions.iter().any(|v| v.seq == *seq), "Choose a revision of this record.");
            return review_undo(store, proposal.clone(), *seq);
        }
        Change::Purge => {
            let details = store.review_removal(&key.kind, &key.id)?;
            let mut message = format!("This removes all {} local versions. You cannot undo this action.", details.versions);
            match details.retained_backups {
                0 => (),
                1 => message.push_str(" One older backup may still contain the record."),
                n => message.push_str(&format!(" {n} older backups may still contain the record.")),
            }
            removal = Some(details);
            ("Remove permanently?".into(), message, None)
        }
        Change::Restore(sequence) => {
            let old = versions.iter().find(|v| v.seq == *sequence).and_then(|v| v.body.clone()).context("Select an earlier version with content.")?;
            (format!("Restore revision {sequence}?"), "This adds a new revision and keeps the later history.".into(), Some(old))
        }
        change => {
            ensure!(current.is_some(), "Restore this record before editing it.");
            let edit = mutation(key, change, &kind)?;
            let preview = store.preview()?;
            preview.edit(&[edit], &Who::default())?;
            let result = preview.get(&key.kind, &key.id)?;
            ensure!(current != result, "This value is already saved.");
            if result.is_none() {
                ("Delete this record?".into(), "All apps will stop seeing this record. You can restore it from Deleted.".into(), None)
            } else {
                ("Save this change?".into(), "Every app that can read this field will see the new value.".into(), result)
            }
        }
    };
    let mut differences = vec![];
    let zone = store.zone();
    for field in &kind.fields {
        let old = current.as_ref().and_then(|v| v.get(&field.name));
        let new = after.as_ref().and_then(|v| v.get(&field.name));
        if old != new {
            let [before, after] = comparison(&zone, Some(&field.shape), old, new);
            differences.push([field.name.clone(), before, after]);
        }
    }
    let footer = match &proposal.change {
        Change::Purge => "Local history will be erased",
        Change::Delete => "You can restore this record later",
        _ => "Review both columns before saving",
    };
    Ok(Review { proposal, title, message, differences, removal, undo_stamp: None, blocked: false, footer: footer.into() })
}

fn apply(store: &Store, reviewed: Review) -> Result<Response> {
    let p = &reviewed.proposal;
    let key = &p.key;
    ensure!(review(store, p.clone())? == reviewed, "Review this change again.");
    match p.change {
        Change::Purge => store.remove_history(reviewed.removal.as_ref().context("Review this removal first.")?)?,
        Change::Restore(version) => store.restore_at(&key.kind, &key.id, version, key.revision, now())?,
        Change::Undo(sequence) => {
            let plan = store.plan_inverse(sequence)?;
            ensure!(!reviewed.blocked && reviewed.undo_stamp == Some(plan.stamp()?), "Review the newer edits before undoing this change.");
            return Ok(Response::Done(crate::undo(store, &plan, now(), [])?.message));
        }
        _ => {
            let edit = mutation(key, &p.change, &schema(store, key)?)?;
            let who = Who { app: "inspector".into(), why: "Manual edit".into(), at: now(), ..Default::default() };
            store.apply(&[Proposed { expected: key.revision, edit }], &who, &otalk_store::Request::new("person"))?;
        }
    }
    Ok(Response::Done("Saved".into()))
}

pub fn handle(request: Request, store: &Store) -> Result<Response> {
    match request {
        Request::Catalog => Ok(Response::Catalog(Catalog {
            kinds: store.inspect(now())?,
            apps: store.apps()?.into_iter().map(|a| (a.id, a.version.parts.title.clone())).chain(store.removed()?.into_iter().map(|(_, v)| (v.app, format!("{} (removed)", v.parts.title)))).collect(),
            location: store.folder().join("records.sqlite3").display().to_string(),
        })),
        Request::Records(q) => records(store, q),
        Request::Open(key) => open(store, key),
        Request::Mappings(key) => examples(store, &key),
        Request::Review(what) => Ok(Response::Review(review(store, what)?)),
        Request::Apply(what) => apply(store, what),
        op => crate::transfer::handle(op, store),
    }
}
