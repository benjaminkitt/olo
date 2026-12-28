//! Install, change, migrate and re-open independent app schemas.

use jiff::tz::TimeZone;
use otalk_store::*;
use serde_json::{Map, Value as J, json};
use std::sync::Arc;

const HOUR: i64 = 3_600_000;
/// Monday 21 December 2026 in Oslo.
const NOW: i64 = 1_797_807_600_000;

/// Third-party calendar app using its own `Appointment` schema.
const PLANNER: &str = r#"
app Planner {
    needs Appointment read, add, change because "To show your week and let you move things"
    view { for a in Appointment.all() { Button(a.name, press: () => { change a { begins += 1h } because "You dragged {a.name} to a new time" }) }
        Button("New", press: () => { add Appointment(name: "New", begins: now(), minutes: 30) }) }
}
kind Appointment {
    name: Text
    begins: Time
    minutes: Int
}
lens Appointment from Event {
    name = title
    begins = start
    minutes = minutes(from: start, to: end) writes end
    repeat shown one by one
}
"#;

struct World {
    _dir: tempfile::TempDir,
    store: Store,
}

fn world() -> World {
    let dir = tempfile::tempdir_in("/var/tmp").expect("a folder");
    let store = Store::open(dir.path()).expect("a store");
    store.set_zone(TimeZone::get("Europe/Oslo").expect("a zone"));
    World { _dir: dir, store }
}

fn parts(title: &str, code: &str) -> Parts {
    Parts { title: title.into(), code: code.into(), ..Parts::default() }
}

fn change(apps: Vec<To>) -> Change {
    Change { who: "you".into(), sort: "asked".into(), title: "A change".into(), apps, at: NOW, ..Change::default() }
}

impl World {
    fn add(&self, title: &str, code: &str) -> i64 {
        let to = To::New { origin: title.to_lowercase(), auto: false, parts: parts(title, code) };
        match self.store.switch_in(&change(vec![to])) {
            Ok(s) => s.apps[0].app,
            Err(Stop::Broken { problems, .. }) => panic!("{problems}"),
            Err(e) => panic!("{e}"),
        }
    }
    fn alter(&self, app: i64, f: impl FnOnce(&mut Parts)) -> Change {
        let a = self.store.app(app).expect("asked").expect("there");
        let mut p = (*a.version.parts).clone();
        f(&mut p);
        change(vec![To::Parts { app, from: a.version.id, parts: p }])
    }
    fn door(&self, app: i64) -> Door {
        let a = self.store.app(app).expect("asked").expect("there");
        let ready = Arc::new(self.store.ready(a.version.id).expect("it compiles"));
        for need in &ready.program.needs {
            self.store.grant(&ready, &need.access, Long::Always, NOW).unwrap();
        }
        Door::new(&self.store, ready)
    }
    fn event(&self, title: &str, start: i64, end: i64) -> Arc<str> {
        let e = otalk_store::data::adding("Event", json!({ "title": title, "start": start, "end": end, "travel": 15 }));
        self.store.edit(std::slice::from_ref(&e), &you()).expect("added");
        e.id().clone()
    }
    fn body(&self, id: &str) -> J {
        self.store.get("Event", id).expect("asked").expect("there")
    }
}

fn you() -> Who {
    Who { app: "you".into(), why: String::new(), action: 0, at: NOW }
}
fn all(kind: &str) -> Find {
    Find { kind: kind.into(), ..Find::default() }
}
fn set(kind: &str, id: &str, fields: J) -> Do {
    let J::Object(m) = fields else { panic!("fields") };
    Do::Change { kind: kind.into(), id: id.into(), fields: m.into_iter().map(|(k, v)| (k.into(), v)).collect() }
}
fn said(text: &str, form: &str) -> Said {
    Some((text.into(), form.into()))
}
#[test]
fn a_change_is_switched_in_whole_or_not_at_all() {
    let w = world();
    let sounds = w.add(
        "Sounds",
        "app Sounds {\n keep names: List<Text> = [] \"The names of your sounds\"\n offer fn sounds() -> List<Text> \"The sounds you made\" { names }\n view { Text(\"{names.count}\") } }",
    );
    let game = w.add("Game", "app Game {\n needs Sounds.sounds because \"To play the sounds you made\"\n view { for s in Sounds.sounds() ?? [] { Text(s) } } }");
    // Invalid code changes nothing in either app.
    let mut c = w.alter(sounds, |p| p.title = "Noises".into());
    c.apps.extend(w.alter(game, |p| p.code = "app Game { view { Text(5) }".into()).apps);
    assert!(matches!(w.store.switch_in(&c), Err(Stop::Broken { .. })));
    assert_eq!(w.store.app(sounds).expect("asked").expect("there").version.parts.title, "Sounds");
    // Reject removing an offer that another installed app depends on.
    let less = w.alter(sounds, |p| p.code = "app Sounds { view { Text(\"none\") } }".into());
    let Err(Stop::Needed { by, .. }) = w.store.switch_in(&less) else { panic!("it should be stopped") };
    assert_eq!(&*by, "Game");
    // Allow removing an offer when both apps update atomically together.
    let mut both = less;
    both.apps.extend(w.alter(game, |p| p.code = "app Game { view { Text(\"quiet\") } }".into()).apps);
    let done = w.store.switch_in(&both).expect("switched in");
    // Undoing the multi-app change rolls back both apps even after a later edit to one.
    let later = w.store.switch_in(&w.alter(game, |p| p.title = "My game".into())).expect("switched in");
    let plan = w.store.plan_undo(done.change).expect("a plan");
    assert_eq!((plan.with.len(), plan.with[0].id, plan.to.len()), (1, later.change, 2));
    w.store.undo(done.change, NOW).expect("undone");
    let g = w.store.app(game).expect("asked").expect("there");
    assert!(g.version.parts.code.contains("Sounds.sounds()") && g.version.parts.title == "Game");
    // Reject changes computed against a stale base version.
    let old = w.alter(game, |p| p.title = "x".into());
    w.store.switch_in(&w.alter(game, |p| p.title = "y".into())).expect("switched in");
    assert!(matches!(w.store.switch_in(&old), Err(Stop::Moved { .. })));
}

#[test]
fn going_back_puts_private_data_back_only_if_its_shape_changed() {
    let w = world();
    let code = "app Game {\n keep best = 0 \"Your best score\"\n keep name = \"\" \"Your name\"\n view { Text(\"{best} {name}\") } }";
    let app = w.add("Game", code);
    let int = Arc::<str>::from("Int");
    let text = Arc::<str>::from("Text");
    w.door(app).keep(&[("best".into(), json!(40), int.clone()), ("name".into(), json!("Ann"), text.clone())], 1, NOW).expect("kept");
    let new = code.replace("keep best = 0 \"Your best score\"", "keep best: List<Int> = [] \"Your best scores\"\n convert best(old: Int) { [old] }").replace("{best}", "{best.count}");
    let two = w.store.switch_in(&w.alter(app, |p| p.code = new)).unwrap_or_else(|e| panic!("{e:?}"));
    // App migrates private data to the new schema on upgrade.
    let mut upgraded = w.door(app);
    assert_eq!(upgraded.kept("best").unwrap().unwrap().0, json!(40));
    assert_eq!(upgraded.kept("name").unwrap().unwrap().0, json!("Ann"));
    upgraded.keep(&[("best".into(), json!([40, 60]), "List<Int>".into()), ("name".into(), json!("Bo"), text)], 2, NOW).expect("kept");
    let plan = w.store.plan_undo(two.change).expect("a plan");
    assert_eq!(plan.lose, ["Game goes back to its earlier data: Your best score."]);
    let undone = w.store.undo(two.change, NOW).expect("undone");
    let mut door = w.door(app);
    assert_eq!(door.kept("best").expect("asked"), Some((json!(40), int)));
    assert_eq!(door.kept("name").expect("asked").expect("there").0, json!("Bo"));
    // Re-applying after undo preserves all migrated data.
    w.store.undo(undone.change, NOW).expect("undone");
    assert_eq!(w.door(app).kept("best").expect("asked").expect("there").0, json!([40, 60]));
}

const KITCHEN: &str = "app Kitchen {\n needs Recipe read, add because \"To keep your recipes in one place\"\n view { for r in Recipe.all() { Text(r.name) }\n Button(\"New\", press: () => { add Recipe(name: \"x\", minutes: 5) }) } }\nkind Recipe {\n name: Text\n minutes: Int }\n";

#[test]
fn a_kind_in_a_new_shape_leaves_other_apps_working() {
    let w = world();
    let a = w.add("Kitchen", KITCHEN);
    let b = w.add("Dinner", &KITCHEN.replace("app Kitchen", "app Dinner"));
    let mut one = w.door(a);
    one.begin();
    one.edit(Do::Add { kind: "Recipe".into(), body: json!({ "name": "Soup", "minutes": 30 }) }, None).expect("added");
    one.commit(1, NOW).expect("committed");
    let mut two = w.door(b);
    two.begin();
    two.edit(Do::Add { kind: "Recipe".into(), body: json!({"name":"Stale","minutes":15}) }, None).expect("staged");
    // A migration must explain how older clients still read this field.
    let turned = KITCHEN.replace(" minutes: Int }", " minutes: Duration }").replace("minutes: 5", "minutes: 5min");
    let Err(Stop::Broken { problems, .. }) = w.store.switch_in(&w.alter(a, |p| p.code = turned.clone())) else { panic!("it needs a lens") };
    assert!(problems.contains("lens OldRecipe from Recipe"), "{problems}");
    let with = format!("{turned}kind OldRecipe {{\n name: Text\n minutes: Int }}\nlens OldRecipe from Recipe {{\n name = name\n minutes = minutes / 1min }}\n");
    let done = w.store.switch_in(&w.alter(a, |p| p.code = with)).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(two.commit(2, NOW).unwrap(), May::No);
    let soup = w.door(a).things(&all("Recipe"), NOW).expect("asked");
    assert_eq!(soup.len(), 1);
    assert_eq!(*soup[0].body, json!({ "name": "Soup", "minutes": 1_800_000 }));
    // The already-open client refreshes its mapping without a restart.
    assert_eq!(*two.things(&all("Recipe"), NOW).expect("asked")[0].body, json!({ "name": "Soup", "minutes": 30 }));
    two.begin();
    two.edit(Do::Add { kind: "Recipe".into(), body: json!({ "name": "Pie", "minutes": 90 }) }, None).expect("added");
    two.commit(2, NOW).expect("committed");
    assert_eq!(w.door(a).things(&all("Recipe"), NOW).expect("asked")[1].body["minutes"], json!(5_400_000));
    // Undoing restores the previous schema cleanly, including newly added records.
    let rollback = w.store.undo(done.change, NOW).expect("undone");
    let all_of: Vec<J> = w.door(a).things(&all("Recipe"), NOW).expect("asked").iter().map(|s| s.body["minutes"].clone()).collect();
    assert_eq!(all_of, [json!(30), json!(90)]);
    assert_eq!(two.things(&all("Recipe"), NOW).unwrap()[1].body["minutes"], json!(90));
    w.store.plan_undo(rollback.change).expect("preview the conversion again");
    w.store.undo(rollback.change, NOW).expect("restore the durations");
    let values: Vec<J> = w.door(a).things(&all("Recipe"), NOW).unwrap().iter().map(|s| s.body["minutes"].clone()).collect();
    assert_eq!(values, [json!(1_800_000), json!(5_400_000)]);
    assert_eq!(two.things(&all("Recipe"), NOW).unwrap()[1].body["minutes"], json!(90));
}

#[test]
fn two_ideas_of_a_recipe_stay_apart() {
    let w = world();
    w.add("Kitchen", KITCHEN);
    let b = w.add("Baking", &KITCHEN.replace("app Kitchen", "app Baking").replace("minutes: Int", "minutes: Text").replace("minutes: 5", "minutes: \"5\""));
    let door = w.door(b);
    assert_eq!(&*door.ready.vias["Recipe"].kind, "Baking.Recipe");
}

const SHELF: &str = r#"app Shelf {
    needs Book read, add, change because "To keep your books"
    action put(title: Text, pages: Int) { add Book(title: title, pages: pages) }
    action turn(b: Book) { change b { read += 10 } }
    view { for b in Book.all() { Row(press: () => put(b.title, b.pages), double_press: () => turn(b)) { Text(b.title) } } }
}
kind Book {
    title: Text
    pages: Int
    read: Int = 0
    must title.trim() != "" because "A book has a title"
    must read >= 0 && read <= pages because "You can't have read more pages than there are"
    unique title because "You have that book already"
}
"#;

/// Verifies store invariants are enforced regardless of which app or user writes.
#[test]
fn nothing_is_stored_that_breaks_a_rule() {
    let w = world();
    let shelf = w.add("Shelf", SHELF);
    let mut door = w.door(shelf);
    let book = |title: &str, pages: i64, read: i64| Do::Add { kind: "Book".into(), body: json!({ "title": title, "pages": pages, "read": read }) };
    door.begin();
    let id = door.edit(book("Emma", 400, 0), None).expect("a good one");
    // Reject duplicate unique values before committing.
    assert_eq!(door.edit(book(" emma", 200, 0), None).unwrap_err(), "You have that book already.");
    assert!(door.broken.is_some());
    door.commit(2, NOW).expect("stored");
    door.begin();
    assert_eq!(door.edit(book("", 10, 0), None).unwrap_err(), "A book has a title.");
    assert_eq!(door.edit(book("Emma", 10, 0), None).unwrap_err(), "You have that book already.");
    let too_far = "You can't have read more pages than there are.";
    assert_eq!(door.edit(set("Book", &id, json!({ "read": 401 })), None).unwrap_err(), too_far);
    door.edit(set("Book", &id, json!({ "read": 400 })), None).expect("the last page");
    // Validate invariants against the merged post-edit record state.
    assert_eq!(door.edit(set("Book", &id, json!({ "pages": 300 })), None).unwrap_err(), too_far);
    door.commit(4, NOW).expect("stored");

    // Enforce invariants identically on manual edits and built-in apps.
    let e = Edit::Change { kind: "Book".into(), id: id.clone(), fields: Map::from_iter([("read".into(), json!(-1))]) };
    assert_eq!(w.store.would_break(&e).expect("looked").expect("it does").to_string(), too_far);
    assert_eq!(w.store.edit(&[e], &you()).unwrap_err().to_string(), too_far);
    let lunch = w.event("Lunch", NOW, NOW + HOUR);
    let e = Edit::Change { kind: "Event".into(), id: lunch.clone(), fields: Map::from_iter([("end".into(), json!(NOW - HOUR))]) };
    assert_eq!(w.store.edit(&[e], &you()).unwrap_err().to_string(), "An event can't end before it starts.");
    assert_eq!(w.body(&lunch)["end"], json!(NOW + HOUR), "nothing of it was stored");

    // Reject invalid writes through a lens using the same plain-English reason.
    let app = w.add("Jonas's calendar", PLANNER);
    let mut theirs = w.door(app);
    theirs.things(&all("Appointment"), NOW).expect("asked");

    theirs.begin();
    let why = said("You made it shorter", "at 1");
    let e = theirs.edit(set("Appointment", &lunch, json!({ "minutes": -10 })), why).unwrap_err();
    assert_eq!(e, "An event can't end before it starts.");
}

/// Verifies an app version adding stricter invariants cannot switch in if existing data violates
/// them.
#[test]
fn a_new_rule_fits_what_is_there() {
    let w = world();
    let shelf = w.add("Shelf", SHELF);
    let e = |t: &str, n: i64| otalk_store::data::adding("Book", json!({ "title": t, "pages": n, "read": 0 }));
    w.store.edit(&[e("Emma", 400), e("Poems", 12)], &you()).expect("two books");
    let strict = SHELF.replace("    unique", "    must pages >= 50 because \"A book has fifty pages at least\"\n    unique");
    let c = w.alter(shelf, |p| p.code = strict.clone());
    let stop = w.store.switch_in(&c).err().expect("one of them is too thin");
    assert!(matches!(&stop, Stop::Stricter { many: 1, .. }), "{}", stop.diagnostics());
    assert_eq!(stop.to_string(), "Shelf has a rule for books that one book of yours breaks.");
    assert_eq!(w.store.rules("Book").expect("asked").len(), 3, "the rules are as they were");
    let loose = strict.replace(">= 50", ">= 5");
    let c = w.alter(shelf, |p| p.code = loose);
    w.store.switch_in(&c).expect("it fits");
    let rules = w.store.rules("Book").expect("asked");
    assert_eq!(rules.len(), 4);
    assert!(rules.iter().all(|(_, by)| *by == Some(shelf)));
    assert!(w.store.faults("Book").expect("asked").is_empty());
}

#[test]
fn a_direct_or_chained_upgrade_is_previewed_in_isolation() {
    let first = r#"app Ledger {
        needs Reading read because "Read the meter."
        view { for r in Reading.all() { Text(r.name) } }
    }
    kind Reading {
        name: Text
        minutes: Int
    }"#;
    let second = format!("{}\nkind Whole {{ name: Text\n minutes: Int }}\nlens Whole from Reading {{ name = name\n minutes = minutes * 1 }}", first.replace("minutes: Int", "minutes: Num"));
    let third = format!(
        "{}\nkind Whole {{ name: Text\n minutes: Int }}\nkind Fractional {{ name: Text\n minutes: Num }}\nlens Whole from Reading {{ name = name\n minutes = minutes / 1min }}\nlens Fractional from Reading {{ name = name\n minutes = minutes / 1min }}",
        first.replace("minutes: Int", "minutes: Duration")
    );
    for skip in [false, true] {
        let w = world();
        let owner = w.add("Ledger", first);
        let reader = w.add("Meter", &first.replace("app Ledger", "app Meter"));
        let mut old = w.door(reader);
        let add = Edit::Add { kind: "Reading".into(), id: "old".into(), body: json!({"name":"Old","minutes":30,"extra.attachment":"meter.png"}) };
        w.store.edit(&[add], &you()).unwrap();
        if !skip {
            w.store.switch_in(&w.alter(owner, |parts| parts.code = second.clone())).expect("second schema");
        }
        let change = w.alter(owner, |parts| parts.code = third.clone());
        let before = w.store.shared_revision().unwrap();
        let plan = w.store.preview_change(&change).expect("migration preview");
        assert_eq!(plan.converted.get("Reading"), Some(&1));
        let field = plan.fields.iter().find(|f| f.field == "minutes").unwrap();
        assert_eq!(field.before.as_deref(), Some(if skip { "Int" } else { "Num" }));
        assert_eq!(field.after.as_deref(), Some("Duration"));
        assert_eq!(before, w.store.shared_revision().unwrap());
        assert_eq!(old.things(&all("Reading"), NOW).unwrap()[0].body["minutes"], 30);
        w.store.switch_in(&change).expect("third schema");
        let stored = w.store.get("Reading", "old").unwrap().unwrap();
        assert_eq!(stored["minutes"], 1_800_000);
        assert_eq!(stored["extra.attachment"], "meter.png");
        assert_eq!(old.things(&all("Reading"), NOW).unwrap()[0].body["minutes"], 30);
    }
}

#[test]
fn recursive_and_ambiguous_lenses_never_replace_an_existing_schema() {
    let w = world();
    let app = w.add("Kitchen", KITCHEN);
    let before = w.store.app(app).unwrap().unwrap().version;
    let kinds = r#"
        kind ItemA { name: Text }
        kind ItemB { name: Text }
        lens ItemA from ItemB { name = name }"#;
    for next in ["lens ItemB from ItemA { name = name }", "lens ItemA from Recipe { name = name }"] {
        let change = w.alter(app, |p| p.code = format!("{KITCHEN}\n{kinds}\n{next}"));
        assert!(w.store.preview_change(&change).is_err());
        assert!(w.store.switch_in(&change).is_err());
        assert_eq!(w.store.app(app).unwrap().unwrap().version, before);
    }
}

#[test]
fn a_recipe_can_predate_a_defaulted_field_when_a_lens_keeps_it() {
    let old = r#"app Kitchen {
        needs Recipe read because "Show the recipes"
        view { for r in Recipe.all() { Text(r.name) } }
    }
    kind Recipe { name: Text, minutes: Int }"#;
    for extension in [false, true] {
        let w = world();
        let app = w.add("Kitchen", old);
        let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
        w.store.edit(&[tea], &you()).unwrap();
        let extended = old.replace("minutes: Int", r#"minutes: Int, instructions: Text = "No instructions""#);
        if !extension {
            w.store.switch_in(&w.alter(app, |p| p.code = extended.clone())).unwrap();
        }
        let reader = w.add("Recipes", &extended.replace("app Kitchen", "app Recipes"));
        let code = old.replace("minutes: Int", "minutes: Duration")
            + r#"
            kind OldRecipe { name: Text, minutes: Int, instructions: Text = "No instructions" }
            lens OldRecipe from Recipe {
                name = name
                minutes = minutes / 1min
                instructions = kept("No instructions")
            }"#;
        let change = w.alter(app, |p| p.code = code);
        w.store.preview_change(&change).unwrap();
        let published = w.store.switch_in(&change).unwrap();
        let instructions = || w.door(reader).things(&all("Recipe"), NOW).unwrap()[0].body["instructions"].clone();
        assert_eq!(instructions(), "No instructions");
        let undone = w.store.undo(published.change, NOW).unwrap();
        assert_eq!(instructions(), "No instructions");
        w.store.undo(undone.change, NOW).unwrap();
        assert_eq!(instructions(), "No instructions");
    }
}

const TEA: &str = r#"app Kitchen {
    needs Recipe read because "Show the recipes"
    view { for r in Recipe.all() { Text(r.name) } }
}
kind Recipe { name: Text, minutes: Int }"#;

fn recipe_conversion(prior: &str, current: &str) -> String {
    let next = TEA.replace("minutes: Int", &format!("minutes: Duration, instructions: {current}"));
    format!(
        r#"{next}
        kind OldRecipe {{ name: Text, minutes: Int, instructions: {prior} }}
        lens OldRecipe from Recipe {{
            name = name
            minutes = minutes / 1min
            instructions = instructions
        }}"#
    )
}

#[test]
fn unchanged_recipe_defaults_keep_omissions_and_explicit_values_both_ways() {
    for (definition, explicit) in [(r#"Text = "No instructions""#, json!("Stir")), (r#"Text? = "No instructions""#, J::Null)] {
        for extension in [false, true] {
            let w = world();
            let app = w.add("Kitchen", TEA);
            let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
            w.store.edit(&[tea], &you()).unwrap();
            let extended = TEA.replace("minutes: Int", &format!("minutes: Int, instructions: {definition}"));
            if !extension {
                w.store.switch_in(&w.alter(app, |p| p.code = extended.clone())).unwrap();
            }
            let reader = w.add("Recipes", &extended.replace("app Kitchen", "app Recipes"));
            let soup = Edit::Add { kind: "Recipe".into(), id: "soup".into(), body: json!({"name":"Soup","minutes":7,"instructions":explicit}) };
            w.store.edit(&[soup], &you()).unwrap();
            let check = |unit| {
                let stored = w.store.get("Recipe", "tea").unwrap().unwrap();
                assert_eq!(stored["minutes"], 5 * unit);
                assert_eq!(stored.get("instructions"), None);
                assert_eq!(w.store.get("Recipe", "soup").unwrap().unwrap().get("instructions"), Some(&explicit));
                let rows = w.door(reader).things(&all("Recipe"), NOW).unwrap();
                let tea = &rows.iter().find(|r| &*r.id == "tea").unwrap().body;
                assert_eq!(tea["minutes"], 5);
                assert_eq!(tea.get("instructions"), None);
                assert_eq!(rows.iter().find(|r| &*r.id == "soup").unwrap().body.get("instructions"), Some(&explicit));
            };
            let change = w.alter(app, |p| p.code = recipe_conversion(definition, definition));
            w.store.preview_change(&change).unwrap();
            check(1);
            let published = w.store.switch_in(&change).unwrap();
            check(60_000);
            let undone = w.store.undo(published.change, NOW).unwrap();
            check(1);
            w.store.undo(undone.change, NOW).unwrap();
            check(60_000);
        }
    }
}

#[test]
fn a_previous_reader_can_clear_an_omitted_recipe_default() {
    for migrate in [true, false] {
        let w = world();
        let app = w.add("Kitchen", TEA);
        let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
        w.store.edit(&[tea], &you()).unwrap();
        let definition = r#"Text? = "No instructions""#;
        let extended = TEA.replace("minutes: Int", &format!("minutes: Int, instructions: {definition}"));
        w.store.switch_in(&w.alter(app, |p| p.code = extended.clone())).unwrap();
        let recipes =
            extended.replace("app Kitchen", "app Recipes").replace("Recipe read", "Recipe read, change").replace("Text(r.name)", r#"Button(r.name, press:()=>{ change r { instructions=none } })"#);
        let reader = w.add("Recipes", &recipes);
        let published = migrate.then(|| w.store.switch_in(&w.alter(app, |p| p.code = recipe_conversion(definition, definition))).unwrap());
        let mut door = w.door(reader);
        let mut other = w.door(reader);
        let read = |door: &mut Door| door.things(&all("Recipe"), NOW).unwrap().remove(0);
        let history = || w.store.versions("Recipe", "tea").unwrap();
        let before = read(&mut door);
        let count = history().len();
        assert_eq!(before.body.get("instructions"), None);
        assert_eq!(read(&mut other).revision, before.revision);
        other.begin();
        other.edit(set("Recipe", "tea", json!({"instructions":"Steep"})), None).unwrap();

        let clear = || set("Recipe", "tea", json!({"instructions":null}));
        door.begin();
        door.edit(clear(), None).unwrap();
        assert_eq!(read(&mut door).body.get("instructions"), Some(&J::Null));
        assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap().get("instructions"), None);
        assert_eq!(door.commit(1, NOW).unwrap(), May::Yes);
        let after = read(&mut door);
        assert_eq!(after.body.get("instructions"), Some(&J::Null));
        assert!(after.revision > before.revision);
        let versions = history();
        assert_eq!(versions.len(), count + 1);
        assert_eq!(versions[count].body.as_ref().unwrap().get("instructions"), Some(&J::Null));
        let conflict = other.commit(2, NOW).unwrap_err();
        let conflict = conflict.downcast_ref::<Conflict>().unwrap();
        assert_eq!((conflict.expected, conflict.actual), (before.revision, after.revision));

        door.begin();
        door.edit(clear(), None).unwrap();
        assert_eq!(door.commit(3, NOW).unwrap(), May::Yes);
        assert_eq!(history().len(), versions.len());
        if let Some(change) = published {
            let undone = w.store.undo(change.change, NOW).unwrap();
            assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap().get("instructions"), Some(&J::Null));
            w.store.undo(undone.change, NOW).unwrap();
            assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap().get("instructions"), Some(&J::Null));
        }
    }
}

#[test]
fn an_explicit_null_is_a_record_edit_even_when_the_values_compare_equal() {
    let w = world();
    let app = TEA.replace("minutes: Int", r#"minutes: Int, instructions: Text? = "Steep""#);
    w.add("Kitchen", &app);
    let old = json!({"name":"Tea","minutes":5});
    w.store.edit(&[Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: old }], &you()).unwrap();
    let edit = |fields| Edit::Change { kind: "Recipe".into(), id: "tea".into(), fields };
    w.store.edit(&[edit(Map::from_iter([("name".into(), json!("Tea 2"))]))], &you()).unwrap();
    let rename = w.store.newest().unwrap();
    let old = w.store.get("Recipe", "tea").unwrap().unwrap();
    w.store.edit(&[edit(Map::from_iter([("instructions".into(), J::Null)]))], &you()).unwrap();
    let saved = w.store.get("Recipe", "tea").unwrap().unwrap();
    assert!(otalk_store::data::same(&old, &saved));
    assert_eq!(saved.get("instructions"), Some(&J::Null));
    let revision = w.store.revision("Recipe", "tea").unwrap();
    w.store.edit(&[edit(Map::from_iter([("minutes".into(), json!(5.0))]))], &you()).unwrap();
    assert_eq!(w.store.revision("Recipe", "tea").unwrap(), revision);

    let tea = || w.store.get("Recipe", "tea").unwrap().unwrap();
    let plan = w.store.plan_inverse(rename).unwrap();
    assert!(plan.changes[0].conflicts.is_empty());
    let redo = w.store.apply_inverse(&plan, NOW).unwrap();
    assert_eq!(tea()["name"], "Tea");
    assert_eq!(tea().get("instructions"), Some(&J::Null));
    assert_eq!(plan.changes[0].proposed, Some(tea()));
    w.store.apply_inverse(&w.store.plan_inverse(redo).unwrap(), NOW + 1).unwrap();
    assert_eq!(tea()["name"], "Tea 2");
    assert_eq!(tea().get("instructions"), Some(&J::Null));
    let restore = w.store.apply_inverse(&w.store.plan_inverse(revision).unwrap(), NOW + 2).unwrap();
    assert_eq!(tea(), json!({"name":"Tea 2","minutes":5}));
    w.store.apply_inverse(&w.store.plan_inverse(restore).unwrap(), NOW + 3).unwrap();
    assert_eq!(tea().get("instructions"), Some(&J::Null));
}

#[test]
fn selective_undo_preserves_removal_of_an_added_null() {
    let w = world();
    let app = TEA.replace("minutes: Int", r#"minutes: Int, instructions: Text? = "Steep""#);
    w.add("Kitchen", &app);
    let old = json!({"name":"Tea","minutes":5});
    w.store.edit(&[Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: old }], &you()).unwrap();
    let edit = |key: &str, value| Edit::Change { kind: "Recipe".into(), id: "tea".into(), fields: [(key.into(), value)].into_iter().collect() };
    w.store.edit(&[edit("instructions", J::Null)], &you()).unwrap();
    let clear = w.store.newest().unwrap();
    w.store.edit(&[edit("name", json!("Tea 2"))], &you()).unwrap();
    let rename = w.store.newest().unwrap();
    w.store.apply_inverse(&w.store.plan_inverse(clear).unwrap(), NOW).unwrap();
    let rename_plan = w.store.plan_inverse(rename).unwrap();
    assert_eq!(rename_plan.changes[0].proposed, Some(json!({"name":"Tea","minutes":5})));
    w.store.apply_inverse(&rename_plan, NOW + 1).unwrap();
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap().get("instructions"), None);
}

#[test]
fn recipe_migration_rejects_missing_required_fields_and_different_defaults() {
    let w = world();
    let app = w.add("Kitchen", TEA);
    let original = json!({"name":"Tea","minutes":5});
    w.store.edit(&[Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: original.clone() }], &you()).unwrap();
    let old = r#"Text = "No instructions""#;
    let dynamic = r#"Text = "Time {now().hour}""#;
    for (prior, current) in [(old, "Text"), ("Text", old), (old, r#"Text = "Steep""#), (old, "Int = 1"), (dynamic, dynamic), (r#"Text? = "No instructions""#, r#"Text? = "Changed""#)] {
        let change = w.alter(app, |p| p.code = recipe_conversion(prior, current));
        let version = w.store.newest().unwrap();
        let preview = w.store.preview_change(&change);
        let publish = w.store.switch_in(&change);
        assert!(preview.is_err() && publish.is_err(), "{prior} to {current}");
        assert_eq!(w.store.newest().unwrap(), version);
        assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap(), original);
    }
}

#[test]
fn recipe_rollback_cannot_turn_a_different_default_into_null() {
    let w = world();
    let prior = r#"Text? = "No instructions""#;
    let old = TEA.replace("minutes: Int", &format!("minutes: Int, instructions: {prior}"));
    let app = w.add("Kitchen", &old);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5,"instructions":null}) };
    w.store.edit(&[tea], &you()).unwrap();
    let change = w.alter(app, |p| p.code = recipe_conversion(prior, r#"Text? = "Steep""#));
    let published = w.store.switch_in(&change).unwrap();
    let original = json!({"name":"Mint","minutes":60_000});
    w.store.edit(&[Edit::Add { kind: "Recipe".into(), id: "mint".into(), body: original.clone() }], &you()).unwrap();
    let version = w.store.newest().unwrap();
    assert!(w.store.undo(published.change, NOW).is_err());
    assert_eq!(w.store.newest().unwrap(), version);
    assert_eq!(w.store.get("Recipe", "mint").unwrap().unwrap(), original);
}

fn require_original_recipe_default(prior: &str, extension: bool, unavailable: bool) {
    let w = world();
    let app = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let extended = TEA.replace("minutes: Int", &format!("minutes: Int, instructions: {prior}"));
    let source = if extension {
        w.add("Recipes", &extended.replace("app Kitchen", "app Recipes"))
    } else {
        w.store.switch_in(&w.alter(app, |p| p.code = extended)).unwrap();
        app
    };
    let edit = |name: &str, value: &str| Edit::Change { kind: "Recipe".into(), id: "tea".into(), fields: [(name.to_owned(), json!(value))].into_iter().collect() };
    w.store.edit(&[edit("name", "Black tea")], &you()).unwrap();
    let claimed = r#"Text = "Steep""#;
    let change = w.alter(app, |p| p.code = recipe_conversion(claimed, claimed));
    if unavailable {
        let id = w.store.app(source).unwrap().unwrap().version.id;
        let c = rusqlite::Connection::open(w._dir.path().join("records.sqlite3")).unwrap();
        c.execute("update versions set code=replace(code,'Text(r.name)','Text(r.unavailable)') where id=?", [id]).unwrap();
    }

    let before = w.store.newest().unwrap();
    let preview = w.store.preview_change(&change);
    let publish = w.store.switch_in(&change);
    assert!(preview.is_err() && publish.is_err(), "unverified default from app {source}. Preview accepted = {}, publication accepted = {}", preview.is_ok(), publish.is_ok());
    assert_eq!(w.store.newest().unwrap(), before);
    let tea = || w.store.get("Recipe", "tea").unwrap().unwrap();
    assert_eq!(tea(), json!({"name":"Black tea","minutes":5}));

    w.store.edit(&[edit("instructions", "Pour hot water")], &you()).unwrap();
    w.store.preview_change(&change).unwrap();
    let updated = w.store.switch_in(&change).unwrap();
    assert_eq!(tea(), json!({"name":"Black tea","minutes":300_000,"instructions":"Pour hot water"}));
    if !unavailable {
        let undone = w.store.undo(updated.change, NOW).unwrap();
        assert_eq!(tea()["instructions"], "Pour hot water");
        w.store.undo(undone.change, NOW).unwrap();
        assert_eq!(tea()["instructions"], "Pour hot water");
    }
}

#[test]
fn recipe_defaults_must_match_the_installed_app() {
    require_original_recipe_default(r#"Text = "No instructions""#, false, false);
}

#[test]
fn recipe_defaults_must_match_the_installed_extension() {
    require_original_recipe_default(r#"Text = "No instructions""#, true, false);
}

#[derive(Clone, Copy)]
enum RecipeField {
    Direct,
    Rename,
    Flag,
}

fn optional_recipe_field(extension: bool, prior: &str, field: RecipeField) {
    let w = world();
    let app = w.add("Kitchen", TEA);
    let before = json!({"name":"Tea","minutes":5});
    w.store.edit(&[Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: before.clone() }], &you()).unwrap();
    let extended = TEA.replace("minutes: Int", &format!("minutes: Int, instructions: {prior}"));
    if extension {
        w.add("Recipes", &extended.replace("app Kitchen", "app Recipes"));
    } else {
        w.store.switch_in(&w.alter(app, |p| p.code = extended)).unwrap();
    }

    let defaulted = prior == TEXT_DEFAULT;
    let expected = if defaulted { json!("No instructions") } else { J::Null };
    let (name, ty, expression, converted) = match field {
        RecipeField::Direct => ("instructions", "Text?", "instructions", expected.clone()),
        RecipeField::Rename => ("steps", "Text?", "steps", expected.clone()),
        RecipeField::Flag => ("written", "Int", r#"match written { 1 => "No instructions", 0 => none }"#, json!(i32::from(defaulted))),
    };
    let change = w.alter(app, |p| {
        p.code = recipe_conversion("Text?", "Text?").replacen("instructions: Text?", &format!("{name}: {ty}"), 1).replace("instructions = instructions", &format!("instructions = {expression}"))
    });
    let tea = || w.store.get("Recipe", "tea").unwrap().unwrap();
    assert_eq!(tea(), before);
    if defaulted {
        let version = w.store.newest().unwrap();
        let preview = w.store.preview_change(&change);
        let published = w.store.switch_in(&change);
        assert!(preview.is_err() && published.is_err(), "preview accepted = {}, publication accepted = {}, saved {}", preview.is_ok(), published.is_ok(), tea());
        assert_eq!(w.store.newest().unwrap(), version);
        assert_eq!(tea(), before);
        let edit = Edit::Change { kind: "Recipe".into(), id: "tea".into(), fields: [("instructions".into(), expected.clone())].into_iter().collect() };
        w.store.edit(&[edit], &you()).unwrap();
    }

    w.store.preview_change(&change).unwrap();
    let published = w.store.switch_in(&change).unwrap();
    assert_eq!(tea()["minutes"], 300_000);
    assert_eq!(tea()[name], converted);
    w.store.undo(published.change, NOW).unwrap();
    assert_eq!(tea()["minutes"], 5);
    assert_eq!(tea()["instructions"], expected);
}

const TEXT_DEFAULT: &str = r#"Text? = "No instructions""#;

#[test]
fn optional_recipe_fields_cannot_drop_an_owner_default() {
    optional_recipe_field(false, TEXT_DEFAULT, RecipeField::Direct);
}

#[test]
fn optional_recipe_fields_cannot_drop_an_extension_default() {
    optional_recipe_field(true, TEXT_DEFAULT, RecipeField::Direct);
}

#[test]
fn optional_recipe_fields_cannot_drop_a_default_when_renamed() {
    for extension in [false, true] {
        optional_recipe_field(extension, TEXT_DEFAULT, RecipeField::Rename);
    }
}

#[test]
fn optional_recipe_fields_cannot_drop_a_default_when_converted() {
    for extension in [false, true] {
        optional_recipe_field(extension, TEXT_DEFAULT, RecipeField::Flag);
    }
}

#[test]
fn optional_recipe_fields_without_defaults_can_migrate() {
    for extension in [false, true] {
        for field in [RecipeField::Direct, RecipeField::Rename, RecipeField::Flag] {
            for prior in ["Text?", "Text? = none"] {
                optional_recipe_field(extension, prior, field);
            }
        }
    }
}

#[test]
fn a_clock_read_cannot_prove_a_recipe_default() {
    require_original_recipe_default(r#"Text = "Time {now().hour}""#, false, false);
}

#[test]
fn an_unavailable_app_cannot_prove_a_recipe_default() {
    for extension in [false, true] {
        require_original_recipe_default(r#"Text = "Steep""#, extension, true);
    }
}

#[test]
fn unrelated_recipes_do_not_supply_defaults() {
    let w = world();
    let app = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let same = r#"Text = "Steep""#;
    let extended = TEA.replace("minutes: Int", &format!("minutes: Int, instructions: {same}"));
    let other = extended.replace("app Kitchen", "app Baking").replace("minutes: Int", "minutes: Text").replace("Steep", "Bake");
    let baking = w.add("Baking", &other);
    assert_eq!(&*w.door(baking).ready.vias["Recipe"].kind, "Baking.Recipe");
    let reader = extended.replace("app Kitchen", "app Recipes").replace("Text(r.name)", r#"Text("Lunch"); Text(r.name)"#);
    w.add("Recipes", &reader);
    let change = w.alter(app, |p| p.code = recipe_conversion(same, same));
    w.store.preview_change(&change).unwrap();
    w.store.switch_in(&change).unwrap();
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap(), json!({"name":"Tea","minutes":300_000}));
}

#[test]
fn a_separate_collection_cannot_stand_in_for_a_removed_extension() {
    let w = world();
    let app = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let same = r#"Text = "Steep""#;
    let extended = TEA.replace("minutes: Int", &format!("minutes: Int, instructions: {same}"));
    let reader = w.add("Recipes", &extended.replace("app Kitchen", "app Recipes"));
    let baking = w.add("Baking", &extended.replace("app Kitchen", "app Baking").replace("minutes: Int", "minutes: Text"));
    assert_eq!(&*w.door(baking).ready.vias["Recipe"].kind, "Baking.Recipe");
    w.store.switch_in(&change(vec![To::Remove { app: reader }])).unwrap();
    let update = w.alter(app, |p| p.code = recipe_conversion(same, same));
    assert!(w.store.preview_change(&update).is_err());
    assert!(w.store.switch_in(&update).is_err());
    let edit = Edit::Change { kind: "Recipe".into(), id: "tea".into(), fields: [("instructions".into(), json!("Steep"))].into_iter().collect() };
    w.store.edit(&[edit], &you()).unwrap();
    w.store.switch_in(&update).unwrap();
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap()["instructions"], "Steep");
}

#[test]
fn recipe_defaults_match_enum_cases_across_reordered_declarations() {
    let w = world();
    let app = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let brewing = "enum Brewing { hot, cold }";
    let original = "Brewing = .hot";
    let old = TEA.replace("kind Recipe", &format!("enum Day {{ monday, tuesday }}\n{brewing}\nkind Recipe")).replace("minutes: Int", &format!("minutes: Int, instructions: {original}"));
    w.store.switch_in(&w.alter(app, |p| p.code = old)).unwrap();
    let update = |value| w.alter(app, |p| p.code = recipe_conversion(value, value).replace("kind Recipe", &format!("{brewing}\nkind Recipe")));
    assert!(w.store.preview_change(&update("Brewing = .cold")).is_err());
    w.store.switch_in(&update(original)).unwrap();
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap(), json!({"name":"Tea","minutes":300_000}));
}

#[test]
fn keeping_a_recipe_field_checks_an_older_readers_own_default() {
    let w = world();
    let first = TEA.replace("minutes: Int", r#"minutes: Int, steep: Int, instructions: Text = "Steep""#);
    let owner = w.add("Kitchen", &first);
    let reader = w.add("Recipes", &first.replace("app Kitchen", "app Recipes").replace("Steep", "Pour"));
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5,"steep":2}) };
    w.store.edit(&[tea], &you()).unwrap();
    let next = first.replace("minutes: Int", "minutes: Duration")
        + r#"
        kind EarlyRecipe { name: Text, minutes: Int, steep: Int, instructions: Text = "Steep" }
        lens EarlyRecipe from Recipe {
            name = name
            minutes = minutes / 1min
            steep = steep
            instructions = instructions
        }"#;
    w.store.switch_in(&w.alter(owner, |p| p.code = next)).unwrap();
    let read = || w.door(reader).things(&all("Recipe"), NOW).unwrap()[0].body.as_ref().clone();
    assert!(read().get("instructions").is_none());
    let last = TEA.replace("minutes: Int", "minutes: Duration, steep: Duration")
        + r#"
        kind LastRecipe { name: Text, minutes: Duration, steep: Int, instructions: Text = "Steep" }
        lens LastRecipe from Recipe {
            name = name
            minutes = minutes
            steep = steep / 1min
            instructions = kept("Steep")
        }"#;
    let change = w.alter(owner, |p| p.code = last);
    let before = w.store.newest().unwrap();
    let version = w.store.app(owner).unwrap().unwrap().version.id;
    let versions = w.store.versions("Recipe", "tea").unwrap().len();
    let stored = w.store.get("Recipe", "tea").unwrap().unwrap();
    let preview = w.store.preview_change(&change);
    let published = w.store.switch_in(&change);
    assert!(preview.is_err() && published.is_err(), "preview accepted = {}, publication accepted = {}, old reader sees {}", preview.is_ok(), published.is_ok(), read());
    assert_eq!(w.store.newest().unwrap(), before);
    assert_eq!(w.store.app(owner).unwrap().unwrap().version.id, version);
    assert_eq!(w.store.versions("Recipe", "tea").unwrap().len(), versions);
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap(), stored);
    assert_eq!(read(), json!({"name":"Tea","minutes":5,"steep":2}));
    let write = Edit::Change { kind: "Recipe".into(), id: "tea".into(), fields: [("instructions".into(), json!("Pour"))].into_iter().collect() };
    w.store.edit(&[write], &you()).unwrap();
    w.store.preview_change(&change).unwrap();
    let published = w.store.switch_in(&change).unwrap();
    assert_eq!(read(), json!({"name":"Tea","minutes":5,"steep":2,"instructions":"Pour"}));
    let rolled = w.store.undo(published.change, NOW).unwrap();
    assert_eq!(read()["instructions"], "Pour");
    let redone = w.store.undo(rolled.change, NOW).unwrap();
    assert_eq!(read()["instructions"], "Pour");
    w.store.undo(redone.change, NOW).unwrap();
    assert_eq!(read()["instructions"], "Pour");
}

#[test]
fn an_earlier_reader_still_supplies_its_recipe_default_on_rollback() {
    let w = world();
    let owner = w.add("Kitchen", TEA);
    let tea = json!({"name":"Tea","minutes":5});
    w.store.edit(&[Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: tea.clone() }], &you()).unwrap();
    let definition = r#"Text = "No instructions""#;
    let extended = TEA.replace("minutes: Int", &format!("minutes: Int, instructions: {definition}"));
    let reader = w.add("Recipes", &extended.replace("app Kitchen", "app Recipes"));
    let read = || w.door(reader).things(&all("Recipe"), NOW).unwrap()[0].body.as_ref().clone();
    let update = w.alter(owner, |p| p.code = recipe_conversion(definition, definition));
    let published = w.store.switch_in(&update).unwrap();
    w.store.switch_in(&w.alter(owner, |p| p.code = TEA.replace("minutes: Int", "minutes: Duration"))).unwrap();
    assert_eq!(read(), tea);
    w.store.undo(published.change, NOW).unwrap();
    assert_eq!(read(), tea);
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap(), tea);
    let unrelated = w.alter(owner, |p| p.code = TEA.replace("Text(r.name)", r#"Text("Recipe {r.name}")"#));
    w.store.preview_change(&unrelated).unwrap();
    w.store.switch_in(&unrelated).unwrap();
    assert_eq!(read(), tea);
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap(), tea);

    let reapply = w.alter(owner, |p| p.code = recipe_conversion(definition, definition));
    w.store.preview_change(&reapply).unwrap();
    let again = w.store.switch_in(&reapply).unwrap();
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap(), json!({"name":"Tea","minutes":300_000}));
    assert_eq!(read(), tea);
    let rolled = w.store.undo(again.change, NOW).unwrap();
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap(), tea);
    assert_eq!(read(), tea);
    w.store.undo(rolled.change, NOW).unwrap();
    assert_eq!(read(), tea);
}

fn rolled_recipe() -> (World, i64, i64, i64, i64, Parts) {
    let w = world();
    let owner = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let definition = r#"Text = "No instructions""#;
    let extended = TEA.replace("minutes: Int", &format!("minutes: Int, instructions: {definition}"));
    let reader = w.add("Recipes", &extended.replace("app Kitchen", "app Recipes"));
    let published = w.store.switch_in(&w.alter(owner, |p| p.code = recipe_conversion(definition, definition))).unwrap();
    let conversion = w.store.app(owner).unwrap().unwrap().version.id;
    let trim = w.alter(owner, |p| {
        p.code = TEA.replace("minutes: Int", "minutes: Duration");
        p.title = "Preparation time".into();
    });
    w.store.switch_in(&trim).unwrap();
    let target = (*w.store.app(owner).unwrap().unwrap().version.parts).clone();
    let rolled = w.store.undo(published.change, NOW).unwrap();
    (w, owner, reader, conversion, rolled.change, target)
}

#[test]
fn redo_uses_the_recorded_conversion_after_the_owner_removed_its_lens() {
    let (World { _dir, store }, owner, reader, _, mut rollback, target) = rolled_recipe();
    drop(store);
    let store = Store::open(_dir.path()).unwrap();
    let w = World { _dir, store };
    let edit = Edit::Change { kind: "Recipe".into(), id: "tea".into(), fields: [("minutes".into(), json!(7))].into_iter().collect() };
    w.store.edit(&[edit], &you()).unwrap();
    let old = json!({"name":"Tea","minutes":7});
    let tea = || w.store.get("Recipe", "tea").unwrap().unwrap();
    let read = || w.door(reader).things(&all("Recipe"), NOW).unwrap()[0].body.as_ref().clone();
    let mut plain = w.alter(owner, |p| *p = target.clone());
    for restore in [false, true] {
        plain.restore = restore;
        plain.sort = "undo".into();
        assert!(w.store.preview_change(&plain).is_err());
        assert!(w.store.switch_in(&plain).is_err());
        assert_eq!(tea(), old);
    }
    for _ in 0..2 {
        let redo = w.store.undo(rollback, NOW).unwrap();
        assert_eq!(*w.store.app(owner).unwrap().unwrap().version.parts, target);
        assert_eq!(tea(), json!({"name":"Tea","minutes":420_000}));
        assert_eq!(read(), old);
        rollback = w.store.undo(redo.change, NOW).unwrap().change;
        assert_eq!(tea(), old);
        assert_eq!(read(), old);
    }
}

#[test]
fn redo_requires_the_recorded_conversion_and_its_original_binding() {
    for invalid in [false, true] {
        let (w, owner, _, conversion, rollback, _) = rolled_recipe();
        let sql = if invalid {
            "update versions set code=replace(code,'Text(r.name)','Text(r.invalid)') where id=?"
        } else {
            "update versions set extra=json_set(extra,'$.kinds.Recipe','Other.Recipe') where id=?"
        };
        let c = rusqlite::Connection::open(w._dir.path().join("records.sqlite3")).unwrap();
        c.execute(sql, [conversion]).unwrap();
        drop(c);
        let version = w.store.app(owner).unwrap().unwrap().version;
        let before = w.store.newest().unwrap();
        assert!(w.store.undo(rollback, NOW).is_err());
        assert_eq!(w.store.app(owner).unwrap().unwrap().version, version);
        assert_eq!(w.store.newest().unwrap(), before);
        assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap(), json!({"name":"Tea","minutes":5}));
    }
}

fn minutes_in(unit: &str) -> String {
    TEA.replace("minutes: Int", "minutes: Duration")
        + &format!(
            r#"
        kind OldRecipe {{ name: Text, minutes: Int }}
        lens OldRecipe from Recipe {{
           name = name
           minutes = minutes / {unit}
        }}"#
        )
}

#[test]
fn redo_never_picks_a_different_conversion_with_the_same_target_type() {
    let w = world();
    let owner = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let convert = |unit: &str| w.alter(owner, |p| p.code = minutes_in(unit));
    let first = w.store.switch_in(&convert("1min")).unwrap();
    w.store.switch_in(&w.alter(owner, |p| p.code = TEA.into())).unwrap();
    w.store.switch_in(&convert("1s")).unwrap();
    w.store.switch_in(&w.alter(owner, |p| p.code = TEA.replace("minutes: Int", "minutes: Duration"))).unwrap();
    let tea = || w.store.get("Recipe", "tea").unwrap().unwrap();
    assert_eq!(tea()["minutes"], 5000);
    let rolled = w.store.undo(first.change, NOW).unwrap();
    assert_eq!(tea()["minutes"], 5);
    let before = w.store.newest().unwrap();
    assert!(w.store.undo(rolled.change, NOW).is_err(), "unexpectedly saved {}", tea());
    assert_eq!(w.store.newest().unwrap(), before);
    assert_eq!(tea()["minutes"], 5);
}

#[test]
fn redo_cannot_borrow_a_lens_that_did_not_convert_the_records() {
    let w = world();
    let owner = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":60}) };
    w.store.edit(&[tea], &you()).unwrap();
    let install = |code| w.store.switch_in(&w.alter(owner, |p| p.code = code)).unwrap();
    install(minutes_in("1s"));
    let unused = install(minutes_in("1min"));
    install(TEA.replace("minutes: Int", "minutes: Duration"));
    let rolled = w.store.undo(unused.change, NOW).unwrap();
    install(TEA.into());
    let tea = || w.store.get("Recipe", "tea").unwrap().unwrap();
    assert_eq!(tea()["minutes"], 60);
    assert!(w.store.undo(rolled.change, NOW).is_err(), "unexpectedly saved {}", tea());
    assert_eq!(tea()["minutes"], 60);
}

#[test]
fn redo_checks_edits_made_after_the_rollback() {
    let (w, owner, _, _, rollback, _) = rolled_recipe();
    let long = Edit::Add { kind: "Recipe".into(), id: "soup".into(), body: json!({"name":"Soup","minutes":i64::MAX}) };
    w.store.edit(&[long], &you()).unwrap();
    let before = w.store.newest().unwrap();
    let version = w.store.app(owner).unwrap().unwrap().version;
    assert!(w.store.undo(rollback, NOW).is_err());
    assert_eq!(w.store.newest().unwrap(), before);
    assert_eq!(w.store.app(owner).unwrap().unwrap().version, version);
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap()["minutes"], 5);
    assert_eq!(w.store.get("Recipe", "soup").unwrap().unwrap()["minutes"], i64::MAX);
}

#[test]
fn redo_cannot_reuse_a_conversion_after_more_owner_versions() {
    let w = world();
    let owner = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let install = |code| w.store.switch_in(&w.alter(owner, |p| p.code = code)).unwrap();
    let first = install(minutes_in("1min"));
    install(TEA.replace("minutes: Int", "minutes: Duration"));
    let rolled = w.store.undo(first.change, NOW).unwrap();
    let tea = || w.store.get("Recipe", "tea").unwrap().unwrap();
    assert_eq!(tea()["minutes"], 5);
    install(
        TEA.replace("minutes: Int", "minutes: Num")
            + r#"
        kind OldInt { name: Text, minutes: Int }
        lens OldInt from Recipe {
            name = name
            minutes = minutes / 10
        }"#,
    );
    install(
        TEA.to_owned()
            + r#"
        kind OldNum { name: Text, minutes: Num }
        lens OldNum from Recipe {
            name = name
            minutes = minutes * 1
        }"#,
    );
    assert_eq!(tea()["minutes"], 50);
    let current = w.store.app(owner).unwrap().unwrap().version;
    let before = w.store.newest().unwrap();
    assert!(w.store.undo(rolled.change, NOW).is_err(), "unexpectedly saved {}", tea());
    assert_eq!(tea()["minutes"], 50);
    assert_eq!(w.store.app(owner).unwrap().unwrap().version, current);
    assert_eq!(w.store.newest().unwrap(), before);
}

#[test]
fn redo_checks_each_version_after_prior_undo_cycles() {
    enum Changed {
        Target,
        Earlier,
        Installed,
        Owner,
    }
    for changed in [Changed::Target, Changed::Earlier, Changed::Installed, Changed::Owner] {
        let (w, owner, reader, _, rollback, _) = rolled_recipe();
        let earlier = w.store.app(owner).unwrap().unwrap().version.id;
        let redone = w.store.undo(rollback, NOW).unwrap();
        let target = w.store.app(owner).unwrap().unwrap().version.id;
        let rolled = w.store.undo(redone.change, NOW).unwrap();
        let current = w.store.app(owner).unwrap().unwrap().version.id;
        let before = w.store.newest().unwrap();
        let c = rusqlite::Connection::open(w._dir.path().join("records.sqlite3")).unwrap();
        let alias = "update versions set extra=json_set(extra,'$.kinds.Recipe','Other.Recipe') where id=?";
        match changed {
            Changed::Target => c.execute(alias, [target]),
            Changed::Earlier => c.execute(alias, [earlier]),
            Changed::Installed => c.execute(alias, [current]),
            Changed::Owner => c.execute("update versions set app=? where id=?", [reader, earlier]),
        }
        .unwrap();
        drop(c);
        let tea = || w.store.get("Recipe", "tea").unwrap().unwrap();
        assert!(w.store.undo(rolled.change, NOW).is_err(), "unexpectedly saved {}", tea());
        assert_eq!(tea()["minutes"], 5);
        assert_eq!(w.store.app(owner).unwrap().unwrap().version.id, current);
        assert_eq!(w.store.newest().unwrap(), before);
    }
}

#[test]
fn redo_allows_later_record_edits_and_other_app_versions() {
    let (w, owner, reader, _, rollback, target) = rolled_recipe();
    let update = w.alter(reader, |p| p.title = "Tea recipes".into());
    w.store.switch_in(&update).unwrap();
    let other = w.store.app(reader).unwrap().unwrap().version;
    let edit = Edit::Change { kind: "Recipe".into(), id: "tea".into(), fields: [("minutes".into(), json!(9))].into_iter().collect() };
    w.store.edit(&[edit], &you()).unwrap();
    w.store.undo(rollback, NOW).unwrap();
    assert_eq!(*w.store.app(owner).unwrap().unwrap().version.parts, target);
    assert_eq!(w.store.app(reader).unwrap().unwrap().version, other);
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap()["minutes"], 540_000);
    assert_eq!(w.door(reader).things(&all("Recipe"), NOW).unwrap()[0].body["minutes"], 9);
}

fn recipe_as_num(scale: i64) -> String {
    TEA.replace("minutes: Int", "minutes: Num")
        + &format!(
            r#"
        kind OldInt {{ name: Text, minutes: Int }}
        lens OldInt from Recipe {{
            name = name
            minutes = minutes / {scale}
        }}"#
        )
}

fn recipe_as_int() -> String {
    TEA.to_owned()
        + r#"
        kind OldNum { name: Text, minutes: Num }
        lens OldNum from Recipe {
            name = name
            minutes = minutes * 1
        }"#
}

fn older_numeric_recipe() -> (World, i64, i64, i64) {
    let w = world();
    let num = TEA.replace("minutes: Int", "minutes: Num");
    let owner = w.add("Kitchen", &num);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let install = |code| w.store.switch_in(&w.alter(owner, |p| p.code = code)).unwrap();
    let older = install(recipe_as_int());
    install(TEA.into());
    let converted = install(recipe_as_num(10));
    install(num);
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap()["minutes"], 50.0);
    let rolled = w.store.undo(converted.change, NOW).unwrap();
    (w, owner, older.change, rolled.change)
}

#[test]
fn redo_direction_prefers_the_recorded_conversion_over_an_older_type_match() {
    let (w, _, older, mut rolled) = older_numeric_recipe();
    let value = || w.store.get("Recipe", "tea").unwrap().unwrap()["minutes"].as_f64().unwrap();
    assert_eq!(value(), 5.0);
    for _ in 0..2 {
        let redone = w.store.undo(rolled, NOW).unwrap();
        assert_eq!(value(), 50.0);
        rolled = w.store.undo(redone.change, NOW).unwrap().change;
        assert_eq!(value(), 5.0);
    }
    w.store.undo(older, NOW).unwrap();
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap()["minutes"], 5.0);
}

#[test]
fn undoing_a_title_change_reverses_the_later_conversion_only_once() {
    let w = world();
    let owner = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    w.store.switch_in(&w.alter(owner, |p| p.code = recipe_as_num(10))).unwrap();
    let source = w.store.app(owner).unwrap().unwrap().version.parts;
    let title = w.store.switch_in(&w.alter(owner, |p| p.title = "Brew time".into())).unwrap();
    w.store.switch_in(&w.alter(owner, |p| p.code = recipe_as_int())).unwrap();
    let read = || w.store.get("Recipe", "tea").unwrap().unwrap();
    assert_eq!(read()["minutes"], 50);
    w.store.undo(title.change, NOW).unwrap();
    assert_eq!(w.store.app(owner).unwrap().unwrap().version.parts, source);
    assert_eq!(read()["minutes"], 50.0);
}

fn refuse_partial_undo(steps: &[String], expected: J) {
    let w = world();
    let owner = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let title = w.store.switch_in(&w.alter(owner, |p| p.title = "Brew time".into())).unwrap();
    for code in steps {
        w.store.switch_in(&w.alter(owner, |p| p.code = code.clone())).unwrap();
    }
    let read = || w.store.get("Recipe", "tea").unwrap().unwrap();
    assert_eq!(read()["minutes"], expected);
    let version = w.store.app(owner).unwrap().unwrap().version;
    let before = w.store.newest().unwrap();
    assert!(w.store.undo(title.change, NOW).is_err(), "partial rollback left {}", read());
    assert_eq!(read()["minutes"], expected);
    assert_eq!(w.store.app(owner).unwrap().unwrap().version, version);
    assert_eq!(w.store.newest().unwrap(), before);
}

#[test]
fn undoing_a_title_cannot_skip_a_chain_of_numeric_conversions() {
    refuse_partial_undo(&[recipe_as_num(10), recipe_as_int(), recipe_as_num(2)], json!(100.0));
}

#[test]
fn undoing_a_title_cannot_treat_changed_units_as_the_original_integer() {
    refuse_partial_undo(&[recipe_as_num(10), recipe_as_int()], json!(50));
}

#[test]
fn redo_direction_cannot_consume_an_unrelated_later_conversion() {
    for same_shape in [true, false] {
        let w = world();
        let num = TEA.replace("minutes: Int", "minutes: Num");
        let owner = w.add("Kitchen", TEA);
        let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
        w.store.edit(&[tea], &you()).unwrap();
        let install = |code| w.store.switch_in(&w.alter(owner, |p| p.code = code)).unwrap();
        let converted = install(recipe_as_num(60));
        install(num);
        let rolled = w.store.undo(converted.change, NOW).unwrap();
        assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap()["minutes"], 5);
        install(recipe_as_num(10));
        if !same_shape {
            install(recipe_as_int());
        }
        let before = w.store.newest().unwrap();
        let version = w.store.app(owner).unwrap().unwrap().version;
        let result = w.store.undo(rolled.change, NOW);
        assert!(result.is_err(), "redo accepted a different migration");
        assert_eq!(w.store.app(owner).unwrap().unwrap().version, version);
        assert_eq!(w.store.newest().unwrap(), before);
        assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap()["minutes"], if same_shape { json!(50.0) } else { json!(50) });
    }
}

#[test]
fn redo_cannot_treat_an_earlier_numeric_schema_as_the_one_it_installed() {
    let (w, owner, _, rolled) = older_numeric_recipe();
    let num = TEA.replace("minutes: Int", "minutes: Num");
    w.store.switch_in(&w.alter(owner, |p| p.code = num)).unwrap();
    let read = || w.store.get("Recipe", "tea").unwrap().unwrap();
    assert_eq!(read()["minutes"], 5.0);
    let before = w.store.newest().unwrap();
    let version = w.store.app(owner).unwrap().unwrap().version;
    assert!(w.store.undo(rolled, NOW).is_err());
    assert_eq!(w.store.newest().unwrap(), before);
    assert_eq!(w.store.app(owner).unwrap().unwrap().version, version);
    assert_eq!(read()["minutes"], 5.0);
}

#[test]
fn redo_direction_does_not_fall_back_to_an_older_lens_after_a_binding_change() {
    let (w, owner, _, rolled) = older_numeric_recipe();
    let target = w.store.entry(rolled).unwrap().apps[0].from.unwrap();
    let c = rusqlite::Connection::open(w._dir.path().join("records.sqlite3")).unwrap();
    c.execute("update versions set extra=json_set(extra,'$.kinds.Recipe','Other.Recipe') where id=?", [target]).unwrap();
    drop(c);
    let version = w.store.app(owner).unwrap().unwrap().version;
    let before = w.store.newest().unwrap();
    assert!(w.store.undo(rolled, NOW).is_err());
    assert_eq!(w.store.newest().unwrap(), before);
    assert_eq!(w.store.app(owner).unwrap().unwrap().version, version);
}

#[test]
fn redo_direction_requires_every_current_input_of_the_recorded_lens() {
    let (w, owner, _, rolled) = older_numeric_recipe();
    let code = TEA.replace("app Kitchen", "app Recipes").replace("minutes: Int", "minutes: Int, note: Text? = none");
    let visitor = w.add("Recipes", &code);
    assert_eq!(&*w.door(visitor).ready.vias["Recipe"].kind, "Recipe");
    let before = w.store.newest().unwrap();
    let version = w.store.app(owner).unwrap().unwrap().version;
    assert!(w.store.undo(rolled, NOW).is_err());
    assert_eq!(w.store.newest().unwrap(), before);
    assert_eq!(w.store.app(owner).unwrap().unwrap().version, version);
}

#[test]
fn redo_direction_preserves_an_explicit_lens_and_an_ordinary_go_back() {
    let w = world();
    let num = TEA.replace("minutes: Int", "minutes: Num");
    let owner = w.add("Kitchen", &num);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let install = |code| w.store.switch_in(&w.alter(owner, |p| p.code = code)).unwrap();
    let old = install(recipe_as_int());
    let converted = install(recipe_as_num(10));
    let value = || w.store.get("Recipe", "tea").unwrap().unwrap()["minutes"].as_f64().unwrap();
    assert_eq!(value(), 50.0);
    let rolled = w.store.undo(converted.change, NOW).unwrap();
    assert_eq!(value(), 5.0);
    let redo = w.store.undo(rolled.change, NOW).unwrap();
    assert_eq!(value(), 50.0);
    w.store.undo(redo.change, NOW).unwrap();
    assert_eq!(value(), 5.0);
    let plan = w.store.plan_undo(old.change).unwrap();
    w.store.go_back(&plan, "back", "Restore the original recipe".into(), NOW).unwrap();
    assert_eq!(value(), 5.0);
}

#[test]
fn redo_direction_rejects_missing_history_with_an_older_matching_type() {
    let (w, owner, _, rolled) = older_numeric_recipe();
    let c = rusqlite::Connection::open(w._dir.path().join("records.sqlite3")).unwrap();
    c.execute("update changes set undone=null where undone=?", [rolled]).unwrap();
    drop(c);
    let version = w.store.app(owner).unwrap().unwrap().version;
    let before = w.store.newest().unwrap();
    assert!(w.store.undo(rolled, NOW).is_err());
    assert_eq!(w.store.newest().unwrap(), before);
    assert_eq!(w.store.app(owner).unwrap().unwrap().version, version);
}

fn explicit_recipe_case(note: bool) {
    let w = world();
    let owner = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let first = w.store.switch_in(&w.alter(owner, |p| p.code = minutes_in("1min"))).unwrap();
    if note {
        let update = w.alter(owner, |p| p.code = p.code.replacen("minutes: Duration", "minutes: Duration, note: Text? = none", 1));
        w.store.switch_in(&update).unwrap();
    } else {
        for title in ["Preparation time", "Brew time"] {
            w.store.switch_in(&w.alter(owner, |p| p.title = title.into())).unwrap();
        }
    }
    let latest = w.store.app(owner).unwrap().unwrap().version.parts;
    let read = || w.store.get("Recipe", "tea").unwrap().unwrap();
    assert_eq!(read()["minutes"], 300_000);
    let rolled = w.store.undo(first.change, NOW).unwrap();
    assert_eq!(read()["minutes"], 5);
    let redo = w.store.undo(rolled.change, NOW).unwrap();
    assert_eq!(read()["minutes"], 300_000);
    assert_eq!(w.store.app(owner).unwrap().unwrap().version.parts, latest);
    w.store.undo(redo.change, NOW).unwrap();
    assert_eq!(read()["minutes"], 5);
}

#[test]
fn title_updates_keep_a_complete_explicit_lens_usable_on_redo() {
    explicit_recipe_case(false);
}

#[test]
fn an_added_optional_field_keeps_a_complete_explicit_lens_usable_on_redo() {
    explicit_recipe_case(true);
}

fn changed_recipe_lens(extra: bool) {
    let w = world();
    let owner = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let first = w.store.switch_in(&w.alter(owner, |p| p.code = minutes_in("1min"))).unwrap();
    w.store.switch_in(&w.alter(owner, |p| p.code = minutes_in("1s"))).unwrap();
    if extra {
        w.store.switch_in(&w.alter(owner, |p| p.title = "Preparation time".into())).unwrap();
    }
    let read = || w.store.get("Recipe", "tea").unwrap().unwrap();
    assert_eq!(read()["minutes"], 300_000);
    let rollback = w.store.undo(first.change, NOW).unwrap();
    assert_eq!(read()["minutes"], 5);
    let version = w.store.app(owner).unwrap().unwrap().version;
    let before = w.store.newest().unwrap();
    assert!(w.store.undo(rollback.change, NOW).is_err(), "redo saved {}", read());
    assert_eq!(read()["minutes"], 5);
    assert_eq!(w.store.app(owner).unwrap().unwrap().version, version);
    assert_eq!(w.store.newest().unwrap(), before);
}

#[test]
fn redo_cannot_substitute_seconds_for_the_original_minutes() {
    changed_recipe_lens(false);
}

#[test]
fn redo_checks_the_original_units_after_another_title_change() {
    changed_recipe_lens(true);
}

#[test]
fn redo_checks_the_binding_of_an_explicit_lens_after_title_changes() {
    let w = world();
    let owner = w.add("Kitchen", TEA);
    let first = w.store.switch_in(&w.alter(owner, |p| p.code = minutes_in("1min"))).unwrap();
    let update = w.store.switch_in(&w.alter(owner, |p| p.title = "Brew time".into())).unwrap();
    w.store.switch_in(&w.alter(owner, |p| p.title = "Tea time".into())).unwrap();
    let rolled = w.store.undo(first.change, NOW).unwrap();
    let c = rusqlite::Connection::open(w._dir.path().join("records.sqlite3")).unwrap();
    c.execute("update versions set extra=json_set(extra,'$.kinds.Recipe','Other.Recipe') where id=?", [update.apps[0].to.unwrap()]).unwrap();
    drop(c);
    let version = w.store.app(owner).unwrap().unwrap().version;
    let before = w.store.newest().unwrap();
    assert!(w.store.undo(rolled.change, NOW).is_err());
    assert_eq!(w.store.app(owner).unwrap().unwrap().version, version);
    assert_eq!(w.store.newest().unwrap(), before);
}

#[test]
fn a_renamed_recipe_field_preserves_what_an_earlier_reader_saw() {
    let w = world();
    let first = TEA.replace("minutes: Int", r#"minutes: Int, steep: Int, instructions: Text? = "Steep""#);
    let owner = w.add("Kitchen", &first);
    let reader = w.add("Recipes", &first.replace("app Kitchen", "app Recipes"));
    let next = first.replace("minutes: Int", "minutes: Duration").replace("instructions:", "steps:")
        + r#"
        kind EarlyRecipe { name: Text, minutes: Int, steep: Int, instructions: Text? = "Steep" }
        lens EarlyRecipe from Recipe {
            name = name
            minutes = minutes / 1min
            steep = steep
            instructions = steps
        }"#;
    w.store.switch_in(&w.alter(owner, |p| p.code = next)).unwrap();
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":300_000,"steep":2}) };
    w.store.edit(&[tea], &you()).unwrap();
    let read = || w.door(reader).things(&all("Recipe"), NOW).unwrap()[0].body.clone();
    assert_eq!(read().get("instructions"), Some(&J::Null));
    let last = TEA.replace("minutes: Int", "minutes: Duration, steep: Duration")
        + r#"
        kind LastRecipe { name: Text, minutes: Duration, steep: Int, steps: Text? = "Steep" }
        lens LastRecipe from Recipe {
            name = name
            minutes = minutes
            steep = steep / 1min
            steps = kept("Steep")
        }"#;
    let change = w.alter(owner, |p| p.code = last);
    let preview = w.store.preview_change(&change);
    let published = w.store.switch_in(&change);
    assert!(preview.is_err() && published.is_err(), "old reader now sees {}", read());
    assert_eq!(read().get("instructions"), Some(&J::Null));
}

#[test]
fn a_reader_of_an_older_recipe_schema_cannot_define_a_current_default() {
    let w = world();
    let first = TEA.replace("minutes: Int", "minutes: Int, steep: Int");
    let app = w.add("Kitchen", &first);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5,"steep":2}) };
    w.store.edit(&[tea], &you()).unwrap();
    let earlier = first.replace("app Kitchen", "app Earlier").replace("steep: Int", r#"steep: Int, instructions: Text = "Earlier""#);
    w.add("Earlier", &earlier);
    let second = first.replace("minutes: Int", "minutes: Duration");
    let next = second.clone()
        + r#"
      kind EarlyRecipe { name: Text, minutes: Int, steep: Int, instructions: Text = "Earlier" }
      lens EarlyRecipe from Recipe {
        name = name
        minutes = minutes / 1min
        steep = steep
        instructions = kept("Earlier")
      }"#;
    w.store.switch_in(&w.alter(app, |p| p.code = next)).unwrap();
    let current = second.replace("steep: Int", r#"steep: Int, instructions: Text = "Steep""#);
    let reader = w.add("Current", &current.replace("app Kitchen", "app Current"));
    assert_eq!(&*w.door(reader).ready.vias["Recipe"].kind, "Recipe");
    let third = current.replace("steep: Int", "steep: Duration")
        + r#"
      kind LastRecipe { name: Text, minutes: Duration, steep: Int, instructions: Text = "Steep" }
      lens LastRecipe from Recipe {
        name = name
        minutes = minutes
        steep = steep / 1min
        instructions = instructions
      }"#;
    let update = w.alter(app, |p| p.code = third);
    w.store.preview_change(&update).unwrap();
    w.store.switch_in(&update).unwrap();
    assert_eq!(w.store.get("Recipe", "tea").unwrap().unwrap().get("instructions"), None);
}

#[test]
fn kept_recipe_defaults_must_match_the_installed_value() {
    let original_text = r#""No instructions""#;
    for extension in [false, true] {
        for (ty, prior) in [("Text", original_text), ("Text?", original_text), ("Text", r#""Time {now().hour}""#)] {
            let w = world();
            let app = w.add("Kitchen", TEA);
            let original = json!({"name":"Tea","minutes":5});
            w.store.edit(&[Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: original.clone() }], &you()).unwrap();
            let extended = TEA.replace("minutes: Int", &format!("minutes: Int, instructions: {ty} = {prior}"));
            if !extension {
                w.store.switch_in(&w.alter(app, |p| p.code = extended.clone())).unwrap();
            }
            let reader = w.add("Recipes", &extended.replace("app Kitchen", "app Recipes"));
            let next = |declared, fallback| {
                w.alter(app, |p| {
                    p.code = TEA.replace("minutes: Int", "minutes: Duration")
                        + &format!(
                            r#"
                    kind OldRecipe {{ name: Text, minutes: Int, instructions: {ty} = {declared} }}
                    lens OldRecipe from Recipe {{
                        name = name
                        minutes = minutes / 1min
                        instructions = kept({fallback})
                    }}"#
                        );
                })
            };
            let changed = r#""Steep""#;
            let tea = || w.store.get("Recipe", "tea").unwrap().unwrap();
            let before = w.store.newest().unwrap();
            for declared in [changed, prior] {
                let change = next(declared, changed);
                let preview = w.store.preview_change(&change);
                let published = w.store.switch_in(&change);
                assert!(preview.is_err() && published.is_err(), "unexpectedly saved {}", tea());
                assert_eq!(w.store.newest().unwrap(), before);
                assert_eq!(tea(), original);
            }
            if prior == original_text {
                w.store.preview_change(&next(changed, prior)).unwrap();
            }
            let edit = Edit::Change { kind: "Recipe".into(), id: "tea".into(), fields: [("instructions".into(), json!("Pour hot water"))].into_iter().collect() };
            w.store.edit(&[edit], &you()).unwrap();
            let published = w.store.switch_in(&next(changed, changed)).unwrap();
            assert_eq!(tea()["OldRecipe.instructions"], "Pour hot water");
            assert_eq!(w.door(reader).things(&all("Recipe"), NOW).unwrap()[0].body["instructions"], "Pour hot water");
            w.store.undo(published.change, NOW).unwrap();
            assert_eq!(tea()["instructions"], "Pour hot water");
        }
    }
}

#[test]
fn kept_recipe_defaults_use_the_typed_values() {
    let w = world();
    let app = w.add("Kitchen", TEA);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
    w.store.edit(&[tea], &you()).unwrap();
    let fields = "milk: Bool = true, cups: Int = 2, batch: Int = 4000000000, amount: Num = 1.5, serial: Num = 9007199254740992.0, wait: Duration = 1min, mode: Brewing = .hot";
    let brewing = "\nenum Brewing { hot, cold }";
    let extended = TEA.replace("minutes: Int", &format!("minutes: Int, {fields}")) + brewing;
    w.store.switch_in(&w.alter(app, |p| p.code = extended)).unwrap();
    let code = TEA.replace("minutes: Int", "minutes: Duration")
        + brewing
        + &format!(
            r#"
        kind OldRecipe {{ name: Text, minutes: Int, {fields} }}
        lens OldRecipe from Recipe {{
            name = name
            minutes = minutes / 1min
            milk = kept(true)
            cups = kept(2)
            batch = kept(4000000000)
            amount = kept(1.5)
            serial = kept(9007199254740992)
            wait = kept(1min)
            mode = kept(.hot)
        }}"#
        );
    let update = w.alter(app, |p| p.code = code.clone());
    w.store.preview_change(&update).unwrap();
    for (from, to) in [("true", "false"), ("2", "3"), ("4000000000", "4000000001"), ("1.5", "1.6"), ("9007199254740992", "9007199254740993"), ("1min", "2min"), (".hot", ".cold")] {
        let changed = w.alter(app, |p| p.code = code.replace(&format!("kept({from})"), &format!("kept({to})")));
        assert!(w.store.preview_change(&changed).is_err(), "{from} to {to}");
    }
    let published = w.store.switch_in(&update).unwrap();
    w.store.undo(published.change, NOW).unwrap();
    assert_eq!(
        w.store.get("Recipe", "tea").unwrap().unwrap(),
        json!({"name":"Tea","minutes":5,"milk":true,"cups":2,"batch":4000000000_i64,"amount":1.5,"serial":9007199254740992_i64,"wait":60000,"mode":"hot"})
    );
}

#[test]
fn recipe_defaults_preserve_the_lens_text_used_for_access() {
    let source = r#"app Cards {
        needs Card read because "Show recipe instructions"
        view { for c in Card.all() { Text(c.instructions) } }
    }
    kind Recipe { instructions: Text = "No instructions" }
    kind Card { instructions: Text = "No instructions" }
    lens Card from Recipe { instructions = instructions }"#;
    let w = world();
    let app = w.add("Cards", source);
    let ready = w.store.ready(w.store.app(app).unwrap().unwrap().version.id).unwrap();
    let need = &ready.program.needs[0];
    let before = r#"[Lens { name: "Card", from: "Recipe", fields: [("instructions", Same("instructions"))], only: [], hidden: [], one_by_one: false }] None"#;
    let parts = [ready.program.facts.accesses[0].fingerprint.to_string(), before.to_owned()];
    assert_eq!(ready.code_of(need), format!("{:016x}", otalk_lang::facts::fingerprint(parts)));
}

#[test]
fn a_short_recipe_view_cannot_replace_the_old_record_during_migration() {
    let old = r#"app Kitchen {
        needs Recipe read because "Show the recipes"
        view { for r in Recipe.all() { Text(r.name) } }
    }
    kind Recipe { name: Text, minutes: Int }"#;
    let short = r#"
    kind Card { name: Text, minutes: Int }
    lens Card from Recipe {
        name = name
        minutes = minutes / 1min
    }"#;
    for (field, extension) in [("Text", false), ("Text? = none", false), ("Text? = none", true)] {
        let w = world();
        let declared = old.replace("minutes: Int", &format!("minutes: Int, instructions: {field}"));
        let app = w.add("Kitchen", if extension { old } else { &declared });
        let reader = w.add("Recipes", &declared.replace("app Kitchen", "app Recipes"));
        let mut visitor = w.door(reader);
        let original = json!({"name":"Soup","minutes":30,"instructions":"Simmer until thick","extra.photo":"soup.png"});
        let soup = Edit::Add { kind: "Recipe".into(), id: "soup".into(), body: original.clone() };
        w.store.edit(&[soup], &you()).unwrap();
        if field != "Text" {
            let empty = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5}) };
            w.store.edit(&[empty], &you()).unwrap();
        }
        let brief = old.replace("minutes: Int", "minutes: Duration") + short;
        let bad = w.alter(app, |p| p.code = brief.clone());
        let before = w.store.newest().unwrap();
        let preview = w.store.preview_change(&bad);
        let commit = w.store.switch_in(&bad);
        assert!(preview.is_err() && commit.is_err(), "{field}, extension {extension}");
        assert_eq!(w.store.newest().unwrap(), before);
        assert_eq!(w.store.get("Recipe", "soup").unwrap().unwrap(), original);
        assert_eq!(visitor.things(&all("Recipe"), NOW).unwrap()[0].body["instructions"], "Simmer until thick");
        let default = if field == "Text" { r#""No instructions""# } else { "none" };
        let complete = format!(
            r#"{brief}
        kind OldRecipe {{ name: Text, minutes: Int, instructions: {field} }}
        lens OldRecipe from Recipe {{
            name = name
            minutes = minutes / 1min
            instructions = kept({default})
        }}"#
        );
        let good = w.alter(app, |p| p.code = complete);
        w.store.preview_change(&good).expect("the complete lens");
        let published = w.store.switch_in(&good).unwrap();
        let saved = w.store.get("Recipe", "soup").unwrap().unwrap();
        assert_eq!(saved["minutes"], 1_800_000);
        assert_eq!(saved["OldRecipe.instructions"], "Simmer until thick");
        assert_eq!(saved["extra.photo"], "soup.png");
        if field != "Text" {
            let tea = w.store.get("Recipe", "tea").unwrap().unwrap();
            assert_eq!(tea["minutes"], 300_000);
            assert!(tea["OldRecipe.instructions"].is_null());
        }
        let rollback = w.store.undo(published.change, NOW).expect("restore the previous fields");
        assert_eq!(w.store.get("Recipe", "soup").unwrap().unwrap()["instructions"], "Simmer until thick");
        assert!(w.store.fields_for("Recipe").unwrap().iter().any(|field| field.name == "instructions"));
        let republished = w.store.undo(rollback.change, NOW).expect("redo the complete migration");
        assert_eq!(w.store.get("Recipe", "soup").unwrap().unwrap()["OldRecipe.instructions"], "Simmer until thick");
        if extension {
            let remove = ["soup", "tea"].map(|id| Edit::Delete { kind: "Recipe".into(), id: id.into() });
            w.store.edit(&remove, &you()).unwrap();
            let empty = w.store.undo(republished.change, NOW).expect("restore the empty kind");
            assert!(w.store.fields_for("Recipe").unwrap().iter().any(|field| field.name == "instructions"));
            w.store.undo(empty.change, NOW).expect("migrate the empty kind again");
        }
    }
}

#[test]
fn undo_of_a_rename_cannot_replace_a_default_with_null() {
    let w = world();
    let prior = r#"Text? = "No instructions""#;
    let old = TEA.replace("minutes: Int", &format!("minutes: Int, instructions: {prior}"));
    let app = w.add("Kitchen", &old);
    let tea = Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: json!({"name":"Tea","minutes":5,"instructions":null}) };
    w.store.edit(&[tea], &you()).unwrap();
    let change = w.alter(app, |p| p.code = recipe_conversion(prior, r#"Text? = "Steep""#).replacen("instructions:", "steps:", 1).replace("instructions = instructions", "instructions = steps"));
    let published = w.store.switch_in(&change).unwrap();
    let original = json!({"name":"Mint","minutes":60_000});
    w.store.edit(&[Edit::Add { kind: "Recipe".into(), id: "mint".into(), body: original.clone() }], &you()).unwrap();
    let version = w.store.newest().unwrap();
    let mint = || w.store.get("Recipe", "mint").unwrap().unwrap();
    assert!(w.store.undo(published.change, NOW).is_err(), "undo saved {}", mint());
    assert_eq!(w.store.newest().unwrap(), version);
    assert_eq!(mint(), original);
    w.store.edit(&[Edit::Change { kind: "Recipe".into(), id: "mint".into(), fields: [("steps".into(), json!("Steep"))].into_iter().collect() }], &you()).unwrap();
    w.store.undo(published.change, NOW).unwrap();
    assert_eq!(mint(), json!({"name":"Mint","minutes":1,"instructions":"Steep"}));
}

#[test]
fn writing_an_omitted_default_requires_the_owner_and_the_reader_to_agree() {
    let w = world();
    let app = w.add("Kitchen", TEA);
    let original = json!({"name":"Tea","minutes":5});
    w.store.edit(&[Edit::Add { kind: "Recipe".into(), id: "tea".into(), body: original.clone() }], &you()).unwrap();
    let owner = TEA.replace("minutes: Int", r#"minutes: Int, instructions: Text = "No instructions""#);
    w.store.switch_in(&w.alter(app, |p| p.code = owner.clone())).unwrap();
    let reader = w.add("Recipes", &owner.replace("app Kitchen", "app Recipes").replace("No instructions", "Steep"));
    let change = w.alter(app, |p| {
        p.code = TEA.replace("minutes: Int", "minutes: Duration")
            + r#"
              kind OldRecipe { name: Text, minutes: Int, instructions: Text = "No instructions" }
              lens OldRecipe from Recipe {
                  name = name
                  minutes = minutes / 1min
                  instructions = kept("No instructions")
              }"#
    });
    let preview = w.store.preview_change(&change);
    let publication = w.store.switch_in(&change);
    let tea = || w.store.get("Recipe", "tea").unwrap().unwrap();
    assert!(preview.is_err() && publication.is_err(), "conversion saved {}", tea());
    assert_eq!(tea(), original);
    w.store.edit(&[Edit::Change { kind: "Recipe".into(), id: "tea".into(), fields: [("instructions".into(), json!("Rinse"))].into_iter().collect() }], &you()).unwrap();
    w.store.switch_in(&change).unwrap();
    assert_eq!(w.door(reader).things(&all("Recipe"), NOW).unwrap()[0].body["instructions"], "Rinse");
}
