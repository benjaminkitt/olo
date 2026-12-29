use super::*;
use olo_kit::Keystroke;
use olo_protocol::{KeyboardProfile, Platform};
use olo_rex_client::{KeymapAction, KeymapMode};
use serde_json::json;

fn layer() -> KeymapLayer {
    KeymapLayer { name: "olo-user".into(), ..Default::default() }
}

#[test]
fn a_recorder_distinguishes_clear_cancel_modifier_editing_and_invalid_keys() {
    use recorder::{Capture::*, Refusal::*};
    let take = |key: &str| recorder::capture(&Keystroke::parse(key).unwrap(), false, None, false);
    assert_eq!(take("escape"), Cancel);
    assert_eq!(take("backspace"), Clear);
    assert_eq!(take("a"), Refused(NeedsModifier));
    assert_eq!(take("shift-a"), Refused(NeedsModifier));
    assert_eq!(take("left"), Refused(NeedsAnyModifier));
    assert_eq!(take("ctrl-b"), Recorded("ctrl+b".into()));
    assert_eq!(take("ctrl-shift-b"), Recorded("ctrl+shift+b".into()));
    assert_eq!(take("f8"), Recorded("f8".into()));
    let mut key = Keystroke::parse("ctrl-shift-v").unwrap();
    assert_eq!(recorder::capture(&key, true, Some(47), false), Refused(EditsText));
    assert_eq!(recorder::capture(&key, false, Some(29), false), Refused(ModifierOnly));
    key.key = "not-a-rex-key".into();
    assert_eq!(recorder::capture(&key, false, None, false), Refused(Unsupported));
}

#[test]
fn appending_a_chord_preserves_the_mode_and_first_key() {
    let finish = |key: &str| recorder::capture(&Keystroke::parse(key).unwrap(), false, None, true);
    assert_eq!(finish("enter"), recorder::Capture::Recorded("enter".into()));
    assert_eq!(finish("x"), recorder::Capture::Recorded("x".into()));
    assert_eq!(recorder::recorded("studio/ctrl+b", true, "enter"), "studio/ctrl+b>enter");
    assert_eq!(recorder::recorded("studio/ctrl+b", false, "x"), "studio/x");
    assert_eq!(recorder::recorded("ctrl+b", false, "ctrl+g"), "ctrl+g");
}

#[test]
fn desktop_and_menu_collisions_report_different_owners() {
    let profile = KeyboardProfile::builtin(Platform::Mac);
    assert!(matches!(recorder::taken("cmd+tab", &profile), Some(recorder::Taken::System(_))));
    assert!(matches!(recorder::taken("cmd+d", &profile), Some(recorder::Taken::Menu(_))));
    assert_eq!(recorder::taken("ctrl+f8", &profile), None);
}

fn binding(key: &str, action: &str, source: &str) -> KeymapBinding {
    KeymapBinding { action: action.into(), keys: key.split('>').map(str::to_owned).collect(), source: Some(source.into()), ..Default::default() }
}

#[test]
fn moving_a_shortcut_retires_exact_holders_but_keeps_siblings_and_modes() {
    let mut recorded = layer();
    let old = binding("ctrl+g", "window.new", "olo-user");
    let mut scoped = old.clone();
    scoped.mode = Some("studio".into());
    recorded.bindings = vec![old.clone(), scoped.clone()];
    let lower = binding("control+g", "pane.zoom", "init.lua:1");
    let longer = binding("ctrl+g>x", "session.new", "init.lua:2");
    let map = KeymapEngine::new(&[old, scoped, lower, longer], &[], &[]);
    let target = rows(&map, &recorded).into_iter().find(|row| row.action == "client.sidebar.toggle").unwrap();
    let change = propose(&map, recorded, &target, Edit::Save, "ctrl+g", "").unwrap();
    assert!(change.conflict.is_some());
    assert_eq!(change.layer.bindings.len(), 2);
    assert_eq!(change.layer.bindings[0].mode.as_deref(), Some("studio"));
    assert_eq!(change.layer.bindings[1].action, "client.sidebar.toggle");
    assert_eq!(change.layer.removals.len(), 1);
    assert_eq!(change.layer.removals[0].action.as_deref(), Some("pane.zoom"));
    assert_eq!(change.layer.removals[0].keys, ["control+g"]);
}

#[test]
fn a_changed_source_or_argument_needs_a_new_transfer_decision() {
    let proposal = |line, index| {
        let mut key = binding("ctrl+g", "client.tab.goto", line);
        key.args = Some(json!({"index":index}));
        let map = KeymapEngine::new(&[key], &[], &[]);
        let old = rows(&map, &layer()).into_iter().find(|row| row.action == "client.sidebar.toggle").unwrap();
        propose(&map, layer(), &old, Edit::Save, "ctrl+g", "").unwrap().owners
    };
    let original = proposal("init.lua:2", 1);
    assert_ne!(original, proposal("init.lua:3", 1));
    assert_ne!(original, proposal("init.lua:2", 2));
    assert_eq!(original, proposal("init.lua:2", 1));
}

#[test]
fn invalid_script_arguments_are_rejected_before_running_or_saving() {
    let mut engine = KeymapEngine::default();
    let spec = json!({
        "type":"object", "required":["count","kind"], "additionalProperties":false,
        "properties":{"count":{"type":"integer","minimum":1,"maximum":5},
            "kind":{"type":"string","enum":["left","right"]},
            "labels":{"type":"array","items":{"type":"string"}}}
    });
    let command = KeymapAction { name: "layout".into(), title: Some("Layout".into()), kind: Some("lua".into()), args: Some(spec), ..Default::default() };
    engine.rebuild_with_actions(&[], &[], &[], &[command]);
    let row = rows(&engine, &layer()).into_iter().find(|r| r.action == "layout").unwrap();
    for bad in [
        "",
        r#"{"count":"1","kind":"left"}"#,
        r#"{"count":0,"kind":"left"}"#,
        r#"{"count":6,"kind":"left"}"#,
        r#"{"count":1,"kind":"unknown"}"#,
        r#"{"count":1,"kind":"left","labels":[null]}"#,
        r#"{"count":1,"kind":"left","extra":true}"#,
    ] {
        assert!(arguments(&engine, "layout", bad).is_err());
        assert!(propose(&engine, layer(), &row, Edit::Save, "ctrl+g", bad).is_err());
    }
    assert!(arguments(&engine, "layout", r#"{"count":3,"kind":"right","labels":["a"]}"#).is_ok());
}

#[test]
fn a_shortcut_explains_its_mode_and_the_other_keys_blocked_there() {
    let mut key = binding("ctrl+g", "client.tab.goto", "init.lua:5");
    key.args = Some(json!({"index":1}));
    key.mode = Some("studio".into());
    let mode = KeymapMode { name: "studio".into(), exclusive: true, blocked: Some(vec![vec!["ctrl+b".into()]]) };
    let engine = KeymapEngine::new(&[key], &[mode], &[]);
    let row = rows(&engine, &layer()).into_iter().find(|row| row.action == "client.tab.goto").unwrap();
    let text = recorder::detail(&row, &engine, &layer());
    for expected in ["studio", "Exclusive", "⌃b", "init.lua:5", "index"] {
        assert!(text.contains(expected), "{expected} missing in {text}");
    }
}

#[test]
fn a_second_editor_cannot_overwrite_a_different_shortcut_document() {
    let dir = crate::test_dir::new("rex-keys-");
    let opened = overrides::load(dir.path()).unwrap();
    assert!(overrides::unchanged(dir.path(), &opened));
    let mut edited = layer();
    edited.bindings.push(KeymapBinding { action: "window.new".into(), keys: vec!["ctrl+g".into()], ..Default::default() });
    let saved = overrides::save(dir.path(), &opened, edited).unwrap();
    assert!(!overrides::unchanged(dir.path(), &opened));
    assert!(overrides::unchanged(dir.path(), &saved));
    assert!(overrides::save(dir.path(), &opened, layer()).is_err());
    assert!(overrides::unchanged(dir.path(), &saved));
}

#[test]
fn exporting_lua_preserves_scoped_removals_and_quotes_every_argument() {
    let mut store = layer();
    store.removals.push(KeymapRemoval { action: Some("window.new".to_owned()), keys: vec!["ctrl+b".into()], mode: None });
    let mut key = binding("ctrl+g>enter", "layout", "olo-user");
    key.mode = Some("studio".into());
    key.args = Some(json!({"index":2, "parts":[true,"é", "x\"\n-->\u{0}7\\"]}));
    store.bindings.push(key);
    assert_eq!(
        lua::export(&store).unwrap(),
        concat!("rex.unbind(\"ctrl+b\", \"window.new\")\n", r#"rex.bind("studio/ctrl+g>enter", "layout", {["index"] = 2, ["parts"] = {true, "é", "x\"\n-->\0007\\"}})"#, "\n")
    );
    store.bindings[0].args = Some(json!({"gone":null}));
    assert!(lua::export(&store).is_err());
}

#[test]
fn an_aliased_key_cannot_replace_the_shortcut_an_addition_would_keep() {
    assert!(conflicts::same_path("studio/ctrl+g>x", "studio/control+g>x"));
    assert!(!conflicts::same_path("studio/ctrl+g>x", "ctrl+g>x"));
    assert!(!conflicts::same_path("studio/ctrl+g>x", "studio/ctrl+g"));
    assert!(!conflicts::same_path("", ""));
}

#[test]
fn a_matching_inherited_command_needs_its_own_removal() {
    let mut keys = layer();
    let old = binding("ctrl+g", "window.new", "olo-user-2");
    keys.bindings = vec![old.clone()];
    let inherited = binding("ctrl+g", "window.new", "init.lua:7");
    let engine = KeymapEngine::new(&[old, inherited], &[], &[]);
    let rows = rows(&engine, &keys);
    for row in rows.iter().filter(|r| r.action == "window.new") {
        assert_eq!(conflicts::recorded(&keys, row), row.source == "olo-user-2");
    }
    let target = rows.iter().find(|row| row.action == "client.sidebar.toggle").unwrap();
    let moved = propose(&engine, keys, target, Edit::Save, "ctrl+g", "").unwrap();
    assert_eq!(moved.owners.len(), 2);
    assert_eq!(moved.layer.removals.len(), 1);
    assert_eq!(moved.layer.removals[0].action.as_deref(), Some("window.new"));
}

#[test]
fn shortcut_tools_are_opt_in_and_never_replace_a_palette_action() {
    let make = |id: &str| (id.to_owned(), id.to_owned());
    let browser = CommandBrowser { tools: vec![make("shortcut.record"), make("run"), make("shortcut.record"), make("shortcut.start"), make("shortcut.reset_all")], ..Default::default() }.clean();
    assert_eq!(browser.tools, [make("shortcut.record"), make("run"), make("shortcut.reset_all")]);
    assert_eq!(browser.buttons().collect::<Vec<_>>(), [(Tool::Run, "run")]);
    assert!(!browser.offers(Tool::Reset));
}
