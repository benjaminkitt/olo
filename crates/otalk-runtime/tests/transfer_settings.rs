use std::collections::BTreeMap;
use std::sync::Arc;

use otalk_lang::{Inputs, Program, compile};
use otalk_runtime::{Host, Runtime};
use serde_json::{Value, json};

struct Profile {
    settings: BTreeMap<String, Value>,
    saved: Option<Value>,
}

impl Host for Profile {
    fn take_initial_settings(&mut self) -> BTreeMap<String, Value> {
        std::mem::take(&mut self.settings)
    }

    fn kept(&mut self, name: &str, _: &str) -> Result<Option<Value>, String> {
        assert_eq!(name, "usual");
        Ok(self.saved.take())
    }
}

fn project() -> Arc<Program> {
    let app = r#"app Hours {
        setting step: Int in 5...30 = 15 { for line step
            step 5
        }
        keep usual = step "Usual entry length"
        state starts = 0
        action first() -> Int { starts += 1; usual + step }
        state draft = first()
        action edit() { draft = 75 }
        view { Text("{draft}") }
    }"#;
    Arc::new(compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
}

#[test]
fn initializers_see_the_saved_setting_once_and_live_edits_keep_the_draft() {
    let program = project();
    let start = |step, saved| {
        let profile = Profile { settings: [("step".into(), step)].into(), saved };
        Runtime::with_host(program.clone(), Box::new(profile)).unwrap()
    };
    let mut first = start(json!(5), None);
    first.open().unwrap();
    assert_eq!(first.state(), json!({"step":5, "usual":5, "starts":1, "draft":10}));
    first.call("edit", &[]).unwrap();

    let mut next = start(json!(20), Some(json!(10)));
    assert_eq!(next.state(), json!({"step":20, "usual":10, "starts":1, "draft":30}));
    next.transfer_window(&first).unwrap();
    assert_eq!(next.render(420., 300.).unwrap().nodes[0].text(), "75");
    assert_eq!(next.state(), json!({"step":20, "usual":10, "starts":1, "draft":75}));
}

#[test]
fn startup_checks_the_setting_name_type_range_and_step() {
    let program = project();
    for (name, value) in [("missing", json!(10)), ("draft", json!(10)), ("step", json!("10")), ("step", json!(50)), ("step", json!(6))] {
        let profile = Profile { settings: [(name.into(), value)].into(), saved: None };
        assert!(Runtime::with_host(program.clone(), Box::new(profile)).is_err());
    }
}

#[test]
fn a_bad_rate_is_rejected_before_the_window_uses_it_as_a_divisor() {
    let app = r#"app Timer {
        setting rate: Int in 1...60 = 30 { for line timer.rate }
        state delay = 1000 / rate
        view { Text("{delay} ms") }
    }"#;
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let profile = Profile { settings: [("rate".into(), json!(0))].into(), saved: None };
    let Err(error) = Runtime::with_host(Arc::new(program), Box::new(profile)) else { panic!("Accepted an invalid rate") };
    assert!(error.say.contains("rate"), "{error}");
}

#[test]
fn a_choice_function_can_read_a_later_declaration() {
    let app = r#"app Layout {
        setting mode: Text in modes() = "list" { for line view }
        state enabled = true
        state current = mode
        fn modes() -> List<Text> { if enabled { ["list", "icons"] } else { ["list"] } }
        view { Text(current) }
    }"#;
    let program = Arc::new(compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
    let start = |mode| {
        let profile = Profile { settings: [("mode".into(), mode)].into(), saved: None };
        Runtime::with_host(program.clone(), Box::new(profile))
    };
    assert_eq!(start(json!("icons")).unwrap().state()["current"], "icons");
    assert!(start(json!("columns")).is_err());
}

fn counter(setting: &str, extra: &str) -> Arc<Program> {
    let app = format!(
        r#"app Counter {{
        {setting}
        state count = 0
        {extra}
        view {{ Button("Add", press: () => count += 1) }}
    }}"#
    );
    Arc::new(compile(Inputs { app: &app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())))
}

const SIZE: &str = "setting size: Int in 1...5 = 1 { for line size }";

fn saved_counter() -> Runtime {
    let profile = Profile { settings: [("size".into(), json!(4))].into(), saved: None };
    let mut runtime = Runtime::with_host(counter(SIZE, ""), Box::new(profile)).unwrap();
    runtime.open().unwrap();
    runtime
}

#[test]
fn replacement_initializes_new_fields_with_the_saved_setting() {
    for removed in [false, true] {
        let mut runtime = saved_counter();
        if removed {
            runtime.replace(counter("", "")).unwrap();
        }
        runtime.replace(counter(SIZE, "state initial = size")).unwrap();
        assert_eq!(runtime.state(), json!({"size":4, "count":0, "initial":4}));
    }
}

#[test]
fn replacement_checks_a_tighter_range_before_running_dependent_initializers() {
    let mut runtime = saved_counter();
    let old = runtime.render(640., 400.).unwrap();
    let before = runtime.window_state();
    let bad = counter("setting size: Int in 1...3 = 1 { for line size }", "state initial = 10 / (size - 1)");
    let error = runtime.replace(bad).unwrap_err();
    assert!(error.say.contains("size"), "{error}");
    assert_eq!(runtime.window_state(), before);
    runtime.invoke(old.nodes[0].callbacks["press"], &[]).unwrap();
    assert_eq!(runtime.state()["count"], 1);
}
