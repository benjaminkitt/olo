//! Simulated sidebar clicks use the same text argument as the native browser.

use std::sync::Arc;

use otalk_lang::{Inputs, compile};
use otalk_runtime::{DesktopRequest, Files, Runtime};

struct NoDesktop;

impl Files for NoDesktop {
    fn choose_files(&mut self) -> Result<Vec<String>, String> {
        unreachable!()
    }
    fn choose_place(&mut self, _: &str) -> Result<Option<String>, String> {
        unreachable!()
    }
    fn read_text(&mut self, _: &str) -> Result<Option<String>, String> {
        unreachable!()
    }
    fn save_text(&mut self, _: &str, _: &str) -> Result<Option<String>, String> {
        unreachable!()
    }
    fn desktop(&mut self, _: DesktopRequest) -> Result<String, String> {
        panic!("An isolated ActivityBrowser check requested the desktop.");
    }
}

fn runtime(app: &str, checks: &str) -> Runtime {
    let p = compile(Inputs { app, checks, ..Default::default() }).unwrap_or_else(|error| panic!("{}", error.show()));
    let mut r = Runtime::new(Arc::new(p)).unwrap();
    r.set_files(Box::new(NoDesktop));
    r
}

#[test]
fn activity_uses_the_selected_section_for_checks_and_history() {
    let path = "../../data/otalk/apps/activity/app.otalk";
    let app = std::fs::read_to_string(path).expect(path);
    let checks = r#"check sidebar "Visit a section and follow the window history" {
        expect screen.has("Network")
        expect !screen.has("network")
        expect screen.checked("Overview")
        expect !screen.checked("Network")
        click("Network")
        expect screen.checked("Network")
        expect !screen.checked("Overview")
        click("Processes")
        click("Graphs")
        expect screen.text("Activity") == "Graphs"
        press("Alt+Left")
        expect screen.checked("Processes")
        press("Alt+Right")
        expect screen.checked("Graphs")
    }"#;
    runtime(&app, checks).run_check(0).unwrap();
}

const APP: &str = r#"app Sidebar {
    state page = "Map"
    state changes = 0
    state reply = ""
    task readSample() { reply = activity_snapshot() }
    action visit(section: Text) {
        page = section
        changes += 1
        start readSample()
    }
    view {
        ActivityBrowser(page, ["Map", "Routes"], name: "Sidebar", change: s => visit(s), press: () => changes += 100)
        Text("{changes}", name: "Calls")
        Text(reply, name: "Reply")
    }
}"#;

#[test]
fn a_section_click_only_delivers_change_with_the_exact_label() {
    let checks = r#"check destination "Select the route list" {
        click("Routes")
        expect screen.checked("Routes")
        expect screen.text("Calls") == "1"
        expect screen.text("Reply").count == 2
    }"#;
    let mut r = runtime(APP, checks);
    r.run_check(0).unwrap();
    assert_eq!(r.state()["page"], "Routes");
    assert_eq!(r.state()["reply"], "{}");
}

#[test]
fn disabled_hidden_or_unlisted_sections_cannot_invoke_a_callback() {
    for (option, target) in [("disabled: true, ", "Routes"), ("hidden: true, ", "Routes"), ("away: true, ", "Routes"), ("", "Missing"), ("", "Sidebar")] {
        let app = APP.replace("change: s", &format!("{option}change: s"));
        let checks = format!(r#"check unavailable "No selection" {{ click("{target}"); expect screen.text("Calls") == "0" }}"#);
        let mut r = runtime(&app, &checks);
        let error = r.run_check(0).unwrap_err();
        assert!(!error.expected, "{target} unexpectedly received a click");
        assert_eq!(r.state()["changes"], 0);
    }
}
