//! Copy an approved selection into one private preview. A saved check
//! never enters this path. The draft gets neither a grant nor a live client.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, bail, ensure};
use olo_kit::words;
use otalk_check::Fixture;
use otalk_data::{Client, Provider};
use otalk_lang::{
    Program,
    access::Access,
    types::{Record, Type},
};
use otalk_package::Draft;
use otalk_store::{Find, May, Seen, Store};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    broker::{self, Broker},
    permission,
    profile::{Profile, now},
};

const UNAVAILABLE: &str = "The selection is unavailable for this draft. Check the record IDs, fields and read permissions.";
const CHANGED: &str = "The app, draft, data or permissions changed. Review the selection again.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    records: Vec<Group>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    kind: String,
    ids: Vec<String>,
    fields: Vec<String>,
}

fn identifier(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn record<'a>(p: &'a Program, kind: &str) -> Result<&'a Record> {
    let record = p.types.record(kind).map(|i| &p.types.records[i as usize]).context(UNAVAILABLE)?;
    ensure!(record.shared && !record.own && record.declared() <= 32, "{UNAVAILABLE}");
    Ok(record)
}

// This runs on the data owner. No record values cross its control socket.
pub(crate) fn verify(store: &Store, profile: &Profile, id: &str, base: &str, draft_id: &str, kinds: &[String]) -> Result<()> {
    ensure!((1..=8).contains(&kinds.len()) && kinds.iter().all(|k| identifier(k)), "{UNAVAILABLE}");
    let live = broker::load(profile, id, false)?;
    let draft = otalk_tools::candidate(&profile.registry(), id, draft_id, base)?;
    ensure!(live.expected.as_deref() == Some(base), "{CHANGED}");
    ensure!(live.base.manifest.dependencies.is_empty() && draft.base.manifest.dependencies.is_empty(), "{UNAVAILABLE}");

    let bound = store.bound(id)?;
    let before = live.effective()?;
    let after = draft.effective()?;
    let installed = &bound.version.parts;
    ensure!(installed.extra.get("otalk_revision").and_then(Value::as_str) == Some(base) && installed.code == before.source && installed.checks == before.checks, "{CHANGED}");
    let trial = store.ready_to_try(bound.app, &broker::parts(&draft, after.clone()), &[])?;
    for (program, source) in [(&bound.program, &before), (&trial.program, &after)] {
        ensure!(program.lenses.is_empty(), "{UNAVAILABLE}");
        let layer_uses = source.layer_uses(program);
        for kind in kinds {
            let access = Access::Read(kind.as_str().into());
            let need = program.needs.iter().find(|n| n.access == access).context(UNAVAILABLE)?;
            ensure!(source.layer_at(need.at.start as usize).is_none() && !layer_uses.iter().any(|(_, a)| **a == access), "{UNAVAILABLE}");
        }
    }
    for kind in kinds {
        let via = bound.vias.get(kind.as_str()).context(UNAVAILABLE)?;
        ensure!(via.kind.as_ref() == kind && via.lenses.is_empty() && Some(via) == trial.vias.get(kind.as_str()), "{UNAVAILABLE}");
        ensure!(store.owns_public_kind(bound.app, kind)?, "{UNAVAILABLE}");
        let original = record(&bound.program, kind)?;
        let proposed = record(&trial.program, kind)?;
        // Another app can extend a shared kind with an optional privacy
        // flag that the owner cannot read. Never infer that it is false.
        for field in store.fields_for(kind)? {
            ensure!(!marker(&field.name) || original.field(&field.name).is_some(), "{UNAVAILABLE}");
        }
        ensure!(original.fields.len() == proposed.fields.len(), "{UNAVAILABLE}");
        for (a, b) in original.fields.iter().zip(&proposed.fields) {
            ensure!(a.name == b.name && bound.program.types.shape(&a.ty) == trial.program.types.shape(&b.ty), "{UNAVAILABLE}");
        }
    }
    Ok(())
}

fn marker(name: &str) -> bool {
    let name = name.to_ascii_lowercase().replace('_', "");
    matches!(name.strip_prefix("is").unwrap_or(&name), "deleted" | "private" | "hidden" | "secret" | "sensitive" | "confidential")
}

impl Selection {
    fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= 8192, "Keep the preview selection under 8 KiB.");
        let selection: Self = serde_json::from_slice(bytes).map_err(|_| anyhow!("Supply records with a kind, IDs and fields."))?;
        ensure!((1..=8).contains(&selection.records.len()), "Choose one to eight kinds.");
        let mut kinds = BTreeSet::new();
        let mut count = 0;
        let mut fields = 0;
        for group in &selection.records {
            ensure!(identifier(&group.kind) && kinds.insert(&group.kind), "Name each kind once.");
            let mut ids = BTreeSet::new();
            ensure!(!group.ids.is_empty(), "Select at least one record of each kind.");
            for id in &group.ids {
                ensure!((1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) && ids.insert(id), "Choose distinct record IDs.");
            }
            let mut names = BTreeSet::new();
            ensure!(group.fields.iter().all(|f| identifier(f) && names.insert(f)), "Name each field once per kind.");
            count += ids.len();
            fields += names.len();
        }
        ensure!(count <= 32 && (1..=32).contains(&fields), "Choose up to 32 records and one to 32 fields.");
        Ok(selection)
    }

    fn message(&self, app: &str, draft_id: &str) -> Result<String> {
        const LINKS: &str = "links only";
        const ONE: &str = "Copy fields from 1 record into a private preview of “{}”?";
        let many = words::en("Copy fields from {n} records into a private preview of “{}”?");
        let draft_label = words::en("Draft {}");
        let detail = words::en("Only this draft runs. The isolated window keeps the copy in memory until you close it. It uses local IDs and sample text. It sends nothing and saves no changes.");

        let count: usize = self.records.iter().map(|g| g.ids.len()).sum();
        let render = |question: &str, draft: &str, links: &str, note: &str| {
            let mut message = format!("{}\n{}\n", words::fill(question, &[&app]), words::fill(draft, &[&draft_id]));
            for group in &self.records {
                let names = if group.fields.is_empty() { links.to_owned() } else { group.fields.join(", ") };
                message.push_str(&format!("\n{} ({})   {names}", group.kind, group.ids.len()));
            }
            message.push_str("\n\n");
            message.push_str(note);
            message
        };

        // Keep the original review limit independent of the language of the instructions.
        let question = if count == 1 { ONE.to_owned() } else { many.replace("{n}", &count.to_string()) };
        let english = render(&question, draft_label, LINKS, detail);
        ensure!(english.len() <= 1200, "Choose fewer fields to review at once.");
        if words::current().code == "en" {
            return Ok(english);
        }
        Ok(render(&words::count(count as u64, ONE, many), words::tr(draft_label), words::tr_keyed("OTalk links only", LINKS), words::tr(detail)))
    }

    fn check(&self, client: &mut Client, p: &Program) -> Result<()> {
        for group in &self.records {
            let name = &group.kind;
            let schema = record(p, name)?;
            ensure!(client.may_observe(&Access::Read(name.as_str().into()))? == May::Yes, "{UNAVAILABLE}");
            let info = client.describe(name)?;
            ensure!(info.provider == "local" && info.mapping.is_none() && info.collection == *name && info.version == client.version.id, "{UNAVAILABLE}");
            let fields = &schema.fields[..schema.declared()];
            for field in fields {
                let key = &*field.name;
                let selected = group.fields.iter().any(|f| f == key);
                if marker(key) {
                    ensure!(!selected && field.ty == Type::Bool, "{UNAVAILABLE}");
                } else if selected {
                    ensure!(matches!(field.ty, Type::Time | Type::Duration | Type::Date | Type::Bool | Type::Id(_)), "{UNAVAILABLE}");
                    let lower = key.to_ascii_lowercase();
                    ensure!(!["secret", "password", "credential", "token", "private", "hidden"].iter().any(|s| lower.contains(s)), "{UNAVAILABLE}");
                } else {
                    ensure!(field.default.is_some() || matches!(field.ty, Type::Text | Type::Option(_)), "{UNAVAILABLE}");
                    continue;
                }
                ensure!(info.fields.iter().any(|col| col.name == key && col.shape == p.types.shape(&field.ty) && col.reads.as_slice() == std::slice::from_ref(&field.name)), "{UNAVAILABLE}");
            }
            ensure!(group.fields.iter().all(|f| fields.iter().any(|field| field.name.as_ref() == f)), "{UNAVAILABLE}");
        }
        Ok(())
    }

    fn copy(&self, client: &mut Client, p: &Program) -> Result<Fixture> {
        // Resolve links only between requested records. Neither the original
        // IDs nor text fields enter the isolated store.
        let ids: BTreeMap<_, _> = self.records.iter().flat_map(|g| g.ids.iter().map(|id| (g.kind.as_str(), id.as_str()))).enumerate().map(|(i, k)| (k, format!("sample-{}", i + 1))).collect();
        let mut fixture = Fixture::default();
        for group in &self.records {
            let schema = record(p, &group.kind)?;
            let rows = fixture.rows.entry(group.kind.clone()).or_default();
            for id in &group.ids {
                let find = Find { kind: schema.name.clone(), id: Some(id.clone()), ..Default::default() };
                let seen = client.observed(&find)?;
                let [row] = seen.as_slice() else { bail!("{UNAVAILABLE}") };
                ensure!(!row.waiting && row.id.as_ref() == id, "{UNAVAILABLE}");
                rows.push(project(group, p, schema, row, &ids)?);
            }
        }
        Ok(fixture)
    }
}

fn project(group: &Group, p: &Program, schema: &Record, row: &Seen, ids: &BTreeMap<(&str, &str), String>) -> Result<Value> {
    let local = ids.get(&(group.kind.as_str(), row.id.as_ref())).context(UNAVAILABLE)?;
    let mut copy = json!({"id":local});
    for field in &schema.fields[..schema.declared()] {
        let name = field.name.as_ref();
        if marker(name) {
            ensure!(row.body.get(name) == Some(&Value::Bool(false)), "{UNAVAILABLE}");
            copy[name] = Value::Bool(false);
        } else if group.fields.iter().any(|s| s == name) {
            let value = row.body.get(name).context(UNAVAILABLE)?;
            copy[name] = match field.ty {
                Type::Time | Type::Duration if value.is_i64() => value.clone(),
                Type::Date => Value::String(value.as_str().and_then(|s| s.parse::<jiff::civil::Date>().ok()).context(UNAVAILABLE)?.to_string()),
                Type::Bool if value.is_boolean() => value.clone(),
                Type::Id(target) => {
                    let target = &p.types.records[target as usize].name;
                    let linked = ids.get(&(target.as_ref(), value.as_str().context(UNAVAILABLE)?)).context(UNAVAILABLE)?;
                    Value::String(linked.clone())
                }
                _ => bail!("{UNAVAILABLE}"),
            };
        } else if field.default.is_none() && field.ty == Type::Text {
            copy[name] = json!(format!("Sample {}", local.trim_start_matches("sample-")));
        }
    }
    Ok(copy)
}

pub(crate) fn approved(profile: &Profile, live: &Draft, draft: &Draft, selection: &[u8]) -> Result<Fixture> {
    let selection = Selection::parse(selection)?;
    let id = &live.base.manifest.id;
    let base = live.expected.as_deref().context(CHANGED)?;
    let registry = profile.registry();
    let generation = registry.status(id)?.generation;
    let checked = otalk_tools::validate(&registry, draft)?;
    ensure!(checked.report.passed(), "Resolve the draft’s failed checks before copying any records.");
    words::choose();
    let prompt = selection.message(id, &draft.id)?;
    let kinds = selection.records.iter().map(|g| g.kind.clone()).collect::<Vec<_>>();
    let owner = Broker::acquire(profile)?;
    // Use the current binding. Opening or migrating an app here could
    // carry grants to another version before the user answers.
    let mut client = Client::connect(&owner.socket, id).map_err(|_| anyhow!("{UNAVAILABLE}"))?;
    let inputs = broker::live_inputs(&profile.root, id)?;
    let current = || -> Result<()> {
        let saved = otalk_tools::candidate(&registry, id, &draft.id, base)?;
        ensure!(saved == *draft && saved.saved_stamp() == draft.saved_stamp() && registry.status(id)?.generation == generation, "{CHANGED}");
        owner.verify_context(id, base, &draft.id, &kinds).map_err(|_| anyhow!("{UNAVAILABLE}"))?;
        ensure!(inputs == broker::live_inputs(&profile.root, id)?, "{CHANGED}");
        Ok(())
    };
    let mut fixture = review(&selection, &mut client, &checked.program, current, || permission::confirm(prompt, words::en("Open Private Preview")))?;
    if !profile.fixture()? {
        fixture.clock = now();
    }
    Ok(fixture)
}

fn review(selection: &Selection, client: &mut Client, program: &Program, current: impl Fn() -> Result<()>, confirm: impl FnOnce() -> Result<bool>) -> Result<Fixture> {
    current()?;
    selection.check(client, program).map_err(|_| anyhow!("{UNAVAILABLE}"))?;
    ensure!(confirm()?, "The private preview was canceled.");
    current()?;
    // A failed delivery withholds every selected row. Service diagnostics
    // and record contents must not appear in command output.
    let mut collect = || -> Result<Fixture> {
        selection.check(client, program)?;
        let fixture = selection.copy(client, program)?;
        selection.check(client, program)?;
        Ok(fixture)
    };
    let fixture = collect().map_err(|_| anyhow!("{UNAVAILABLE}"))?;
    current()?;
    Ok(fixture)
}

#[cfg(test)]
mod tests {
    use super::*;
    use otalk_store::{Long, Scope};

    const SELECTED: &[u8] = br#"{"records":[
        {"kind":"Entry","ids":["thursday"],"fields":["project","start","end"]},
        {"kind":"Project","ids":["ferry"],"fields":[]}
    ]}"#;

    fn with_hours(test: impl FnOnce(&Store, &Profile, &Draft, &mut Client) -> Result<()>) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = Profile::new(Some(&dir.path().join("preview")))?;
        let store = Store::open(&profile.records()?)?;
        let registry = profile.registry();
        let install = registry.propose(otalk_examples::hours_release(3)?)?;
        registry.activate(&install, "test", |source| Ok(otalk_package::Proof::new(&source.compile(&[])?)))?;
        let live = registry.edit("hours")?;
        let ready = store.bind("hours", broker::parts(&live, live.effective()?), now())?;
        for kind in ["Entry", "Project"] {
            store.grant(&ready, &Access::Read(kind.into()), Long::Always, now())?;
        }
        otalk_examples::seed(&store, otalk_examples::Profile::Atlas)?;
        registry.save(&live, "test")?;
        let draft = registry.load("hours", &live.id)?;
        let socket = dir.path().join("data");
        let _service = otalk_data::Service::start(&store, &socket)?;
        test(&store, &profile, &draft, &mut Client::connect(&socket, "hours")?)
    }

    #[test]
    fn changing_language_keeps_the_same_private_preview_limit() -> Result<()> {
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"));
        })
        .is_some()
        {
            return Ok(());
        }
        let draft = "00000000-0000-4000-8000-000000000000";
        let mut data: Value = serde_json::from_slice(SELECTED)?;
        let mut prompt = |language: &str, fields: &[String]| {
            words::set(language);
            data["records"][0]["fields"] = json!(fields);
            Selection::parse(&serde_json::to_vec(&data)?)?.message("hours", draft)
        };
        let mut fields = (0..13).map(|i| format!("field{i:02}{}", "x".repeat(57))).collect::<Vec<_>>();
        let room = 1200 - prompt("en", &fields)?.len() - ", ".len();
        fields.push("y".repeat(room));
        assert_eq!(prompt("en", &fields)?.len(), 1200);
        let translated = prompt("hi", &fields)?;
        assert!(translated.len() > 1200 && translated.contains(&fields.join(", ")) && translated.contains(draft));
        fields.last_mut().unwrap().push('y');
        assert!(prompt("hi", &fields).is_err());
        assert!(prompt("en", &fields).is_err());
        Ok(())
    }

    #[test]
    fn selected_times_survive_but_text_ids_and_unselected_rows_do_not() -> Result<()> {
        with_hours(|store, profile, draft, client| {
            let selection = Selection::parse(SELECTED)?;
            let prompt = selection.message("hours", &draft.id)?;
            for shown in ["hours", &draft.id, "2 records", "project, start, end", "memory"] {
                assert!(prompt.contains(shown));
            }
            let ready = store.bound("hours")?;
            store.grant_read(&ready, "Entry", &Scope::default(), Long::Always, now(), &["project", "start", "end", "deleted"])?;
            let inputs = store.activation_inputs("hours", now())?;
            let current = || verify(store, profile, "hours", draft.expected.as_deref().unwrap(), &draft.id, &["Entry".into(), "Project".into()]);
            let fixture = review(&selection, client, &ready.program, current, || Ok(true))?;
            assert_eq!(fixture.rows["Entry"].len(), 1);
            assert_eq!(fixture.rows["Project"].len(), 1);
            assert_eq!(fixture.rows["Entry"][0]["project"], fixture.rows["Project"][0]["id"]);
            assert!(fixture.settings.is_empty() && fixture.files.is_empty() && fixture.answers.is_empty());
            let data = serde_json::to_string(&fixture)?;
            for hidden in ["thursday", "ferry", "Ferry", "Atlas", "Review the tide chart", "Pier plan"] {
                assert!(!data.contains(hidden) && !prompt.contains(hidden));
            }
            let preview = otalk_check::preview(ready.program.clone(), &fixture, &[])?;
            assert!(preview.view.walk().any(|node| node.label() == "Week total" && node.text() == "2 h 00"));
            assert_eq!(store.activation_inputs("hours", now())?, inputs);
            Ok(())
        })
    }

    #[test]
    fn cancellation_revocation_and_a_one_use_grant_all_withhold_the_selection() -> Result<()> {
        with_hours(|store, _, _, client| {
            let selection = Selection::parse(SELECTED)?;
            let ready = store.bound("hours")?;
            let app = &ready.program;
            let access = Access::Read("Entry".into());
            let current = || Ok(());
            assert!(review(&selection, client, app, current, || Ok(false)).unwrap_err().to_string().contains("canceled"));
            store.grant(&ready, &access, Long::Once, now())?;
            assert!(review(&selection, client, app, current, || panic!("A one-use grant cannot authorize a preview.")).is_err());
            assert_eq!(client.may(&access)?, May::Yes);
            store.grant_read(&ready, "Entry", &Scope::default(), Long::Always, now(), &["project", "start", "end"])?;
            assert!(review(&selection, client, app, current, || panic!("The app cannot tell whether this entry was deleted.")).is_err());
            store.grant(&ready, &access, Long::Always, now())?;
            let revoke = || {
                store.revoke(&ready, &access)?;
                Ok(true)
            };
            assert_eq!(review(&selection, client, app, current, revoke).unwrap_err().to_string(), UNAVAILABLE);
            assert_eq!(client.may(&access)?, May::No);
            Ok(())
        })
    }

    #[test]
    fn unknown_links_and_changed_mappings_cannot_reach_the_preview() -> Result<()> {
        with_hours(|store, profile, draft, client| {
            let app = &store.bound("hours")?.program;
            let mut selection = Selection::parse(SELECTED)?;
            selection.records[1].ids = vec!["atlas".into()];
            assert_eq!(review(&selection, client, app, || Ok(()), || Ok(true)).unwrap_err().to_string(), UNAVAILABLE);
            selection.records[0].fields.push("note".into());
            assert!(review(&selection, client, app, || Ok(()), || panic!("Free text must stay out of the preview.")).is_err());
            let mut changed = draft.clone();
            let source = changed.base.files.get_mut("app.otalk").unwrap();
            *source = std::str::from_utf8(source)?.replace("kind Entry {", "kind Entry {\n    hidden: Bool = false").into_bytes();
            profile.registry().save(&changed, "test")?;
            assert!(verify(store, profile, "hours", draft.expected.as_deref().unwrap(), &draft.id, &["Entry".into()]).is_err());
            Ok(())
        })
    }

    #[test]
    fn deleted_entries_and_undisclosed_privacy_flags_withhold_all_rows() -> Result<()> {
        with_hours(|store, profile, draft, client| {
            let app = &store.bound("hours")?.program;
            let mut selection = Selection::parse(SELECTED)?;
            selection.records[0].ids.insert(0, "tuesday".into());
            let deletion = otalk_store::Edit::Change { kind: "Entry".into(), id: "thursday".into(), fields: [("deleted".into(), json!(true))].into_iter().collect() };
            store.edit(&[deletion], &otalk_store::Who::default())?;
            assert_eq!(review(&selection, client, app, || Ok(()), || Ok(true)).unwrap_err().to_string(), UNAVAILABLE);

            let current = || verify(store, profile, "hours", draft.expected.as_deref().unwrap(), &draft.id, &["Entry".into()]);
            current()?;
            let code = r#"app Flags {
                needs Entry read because "Mark private entries."
                view { Text("{Entry.all().count}") }
            }
            kind Entry { isPrivate: Bool = false }"#;
            store.bind("flags", otalk_store::Parts { title: "Flags".into(), code: code.into(), ..Default::default() }, now())?;
            assert!(store.fields_for("Entry")?.iter().any(|f| f.name == "isPrivate"));
            assert_eq!(current().unwrap_err().to_string(), UNAVAILABLE);
            Ok(())
        })
    }

    #[test]
    fn selection_never_accepts_window_state_wildcards_or_duplicate_ids() {
        let text = std::str::from_utf8(SELECTED).unwrap();
        for invalid in [
            text.replace("thursday", "*"),
            text.replace("\"thursday\"", "\"a\",\"a\""),
            text.replace("\"Entry\"", "\"keep 1\""),
            text.replace("\"records\"", "\"window\":1,\"records\""),
            text.replace("[\"thursday\"]", &serde_json::to_string(&(0..33).map(|i| i.to_string()).collect::<Vec<_>>()).unwrap()),
            format!("{text}{}", " ".repeat(8192)),
        ] {
            assert!(Selection::parse(invalid.as_bytes()).is_err());
        }
    }
}
