//! Exercise the task scheduler with a recording adapter and synthetic replies.

use std::sync::{Arc, Mutex};

use otalk_lang::{Inputs, Span, compile};
use otalk_runtime::{DesktopRequest, Files, Host, Runtime};
use serde_json::json;

const APP: &str = r#"app DesktopReport {
    state reply = ""
    state parsed = ""
    on open { start collect() }
    task collect() {
        reply = browse_folder("")
        reply = folder_usage("folder-token")
        reply = file_action("entry-token", "show")
        reply = activity_snapshot()
        reply = capture_screen(window: true, border: false, pointer: true, delay: 30)
        let answer: Receipt? = from_text(reply)
        parsed = answer?.operation ?? ""
    }
    view { Text(reply, name: "Reply") }
}
record Receipt { operation: Text }"#;

#[derive(Default)]
struct Log {
    active: bool,
    isolated: bool,
    refuse: bool,
    oversized: bool,
    completion: Option<i64>,
    clock: i64,
    sites: Vec<Span>,
    requests: Vec<DesktopRequest>,
}

#[derive(Clone, Default)]
struct Adapter(Arc<Mutex<Log>>);

impl Host for Adapter {
    fn isolated(&self) -> bool {
        self.0.lock().unwrap().isolated
    }
    fn clock(&mut self, at: i64) {
        self.0.lock().unwrap().clock = at;
    }
    fn begin(&mut self, _: u64) -> Result<(), String> {
        self.0.lock().unwrap().active = true;
        Ok(())
    }
    fn source(&mut self, stack: &[Span]) -> Result<(), String> {
        let mut log = self.0.lock().unwrap();
        assert!(log.active);
        log.sites.push(*stack.last().unwrap());
        Ok(())
    }
    fn commit(&mut self) -> Result<(), String> {
        let mut log = self.0.lock().unwrap();
        if log.refuse {
            return Err("Commit refused.".into());
        }
        log.active = false;
        Ok(())
    }
    fn rollback(&mut self) {
        self.0.lock().unwrap().active = false;
    }
}

impl Files for Adapter {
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
    fn desktop(&mut self, request: DesktopRequest) -> Result<String, String> {
        let mut log = self.0.lock().unwrap();
        assert!(!log.active && !log.isolated);
        let key = request.key();
        log.requests.push(request);
        if log.oversized {
            return Ok("x".repeat(DesktopRequest::MAX_REPLY_BYTES + 1));
        }
        Ok(json!({"operation":key}).to_string())
    }
    fn desktop_clock(&self) -> Option<i64> {
        let log = self.0.lock().unwrap();
        assert!(!log.isolated && !log.requests.is_empty());
        log.completion
    }
}

fn report(app: &str, checks: &str, adapter: &Adapter) -> Runtime {
    let program = compile(Inputs { app, checks, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    assert!(program.needs.is_empty());
    let mut runtime = Runtime::with_host(Arc::new(program), Box::new(adapter.clone())).unwrap();
    runtime.set_files(Box::new(adapter.clone()));
    runtime
}

#[test]
fn desktop_calls_keep_their_arguments_and_wait_for_commit() {
    let adapter = Adapter::default();
    let mut r = report(APP, "", &adapter);
    r.open().unwrap();
    assert!(adapter.0.lock().unwrap().requests.is_empty());
    r.advance(0).unwrap();
    assert_eq!(r.next_wake(), None);
    assert_eq!(r.state()["parsed"], "capture_screen");
    let log = adapter.0.lock().unwrap();
    assert_eq!(log.sites.len(), 5);
    assert_eq!(
        log.requests,
        [
            DesktopRequest::Browse("".into()),
            DesktopRequest::Usage("folder-token".into()),
            DesktopRequest::FileAction("entry-token".into(), "show".into()),
            DesktopRequest::Activity,
            DesktopRequest::Capture { window: true, border: false, pointer: true, delay: 30 },
        ]
    );
    for (request, span) in log.requests.iter().zip(&log.sites) {
        assert!(APP[span.start as usize..span.end as usize].contains(request.key()));
    }
}

#[test]
fn preview_and_saved_checks_never_request_the_desktop() {
    let adapter = Adapter::default();
    adapter.0.lock().unwrap().isolated = true;
    let mut preview = report(APP, "", &adapter);
    preview.open().unwrap();
    preview.advance(0).unwrap();
    assert_eq!(preview.state()["reply"], "{}");
    let checks = r#"check demo "Use the isolated reply" { expect screen.text("Reply").count == 2 }"#;
    let mut check = report(APP, checks, &adapter);
    check.run_check(0).unwrap();
    assert_eq!(check.state()["reply"], "{}");
    let log = adapter.0.lock().unwrap();
    assert!(log.requests.is_empty() && log.sites.is_empty());
}

#[test]
fn a_failed_commit_or_invalid_request_never_reaches_the_adapter() {
    let adapter = Adapter::default();
    let mut r = report(APP, "", &adapter);
    r.open().unwrap();
    adapter.0.lock().unwrap().refuse = true;
    assert!(r.advance(0).unwrap_err().say.contains("refused"));
    adapter.0.lock().unwrap().refuse = false;
    for invalid in [r#"browse_folder("x".repeated(4097))"#, r#"file_action("item", "x".repeated(257))"#, "capture_screen(true, true, false, -1)", "capture_screen(false, true, false, 31)"] {
        let mut r = report(&APP.replace(r#"browse_folder("")"#, invalid), "", &adapter);
        r.open().unwrap();
        assert!(r.advance(0).is_err(), "{invalid}");
        assert_eq!(r.next_wake(), None);
    }
    assert!(adapter.0.lock().unwrap().requests.is_empty());
}

#[test]
fn a_desktop_reply_must_fit_in_a_vm_text_value() {
    let adapter = Adapter::default();
    adapter.0.lock().unwrap().oversized = true;
    let mut r = report(APP, "", &adapter);
    r.open().unwrap();
    assert!(r.advance(0).unwrap_err().limit);
    assert_eq!(r.next_wake(), None);
    assert_eq!(r.state()["reply"], "");
    assert_eq!(adapter.0.lock().unwrap().requests.len(), 1);
}

const SAMPLES: &str = r#"app Samples {
    state reply = ""
    state sampled = -1
    state measured = -1
    state timers = 0
    task collect() {
        reply = activity_snapshot()
        sampled = now().second
        wait(2s)
        reply = folder_usage("")
        measured = now().second
    }
    on open { start collect() }
    on every 2s { timers += 1 }
    view { Text("{sampled}", name: "Reading") }
}"#;

#[test]
fn a_late_desktop_reply_rebases_the_continuation_and_sleeping_timers() {
    let adapter = Adapter::default();
    adapter.0.lock().unwrap().completion = Some(30_000);
    let mut r = report(SAMPLES, "", &adapter);
    r.open().unwrap();
    r.advance(0).unwrap();
    assert_eq!(r.clock(), 30_000);
    assert_eq!(adapter.0.lock().unwrap().clock, 30_000);
    assert_eq!(r.state()["sampled"], 30);
    assert_eq!(r.state()["timers"], 0);
    assert_eq!(r.next_wake(), Some(32_000));
    r.advance(1999).unwrap();
    assert_eq!(adapter.0.lock().unwrap().requests, [DesktopRequest::Activity]);
    adapter.0.lock().unwrap().completion = Some(46_000);
    r.advance_timed(1).unwrap();
    assert_eq!(r.state()["measured"], 46);
    assert_eq!(r.state()["timers"], 1);
    assert_eq!(r.clock(), 46_000);
    assert_eq!(r.next_wake(), Some(48_000));
    assert_eq!(adapter.0.lock().unwrap().requests, [DesktopRequest::Activity, DesktopRequest::Usage(String::new())]);
}

#[test]
fn synthetic_and_isolated_clocks_advance_only_with_elapsed_input() {
    let adapter = Adapter::default();
    let mut r = report(SAMPLES, "", &adapter);
    r.set_clock(1000);
    r.open().unwrap();
    r.advance(2000).unwrap();
    assert_eq!(r.clock(), 3000);
    assert_eq!(r.state()["sampled"], 1);
    assert_eq!(r.state()["measured"], 3);
    assert_eq!(r.state()["timers"], 1);

    let isolated = Adapter::default();
    isolated.0.lock().unwrap().isolated = true;
    isolated.0.lock().unwrap().completion = Some(30_000);
    let checks = r#"check samples "Use the check clock for each reading" {
        expect screen.text("Reading") == "0"
        wait(2s)
    }"#;
    let mut r = report(SAMPLES, checks, &isolated);
    r.run_check(0).unwrap();
    assert_eq!(r.state()["sampled"], 0);
    assert_eq!(r.state()["measured"], 2);
    assert_eq!(r.clock(), 2000);
    let log = isolated.0.lock().unwrap();
    assert!(log.requests.is_empty());
    // The task still reports its timer site while desktop calls stay local.
    assert_eq!(log.sites.iter().map(|site| site.of(SAMPLES)).collect::<Vec<_>>(), ["wait(2s)"]);
}
