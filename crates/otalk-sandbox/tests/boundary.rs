fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("sandbox-init") {
        return otalk_sandbox::worker();
    }
    if std::env::args().nth(1).as_deref() == Some("limited-parent") {
        return constrained_worker();
    }
    prepared_windows()?;
    prepared_revision()?;
    worker_handshake()?;
    inherited_limit()?;
    task_timings()?;
    observed_wakes()?;
    timer_context()?;
    failed_advance_clock()?;
    published_window()?;
    visible_window()?;
    deep_window()?;
    physical_key_release()?;
    sound_cues()?;
    opening_actions()?;
    host_observers()?;
    cancel_initial_offer()?;
    process_boundary()?;
    import_window()?;
    authorize_window()?;
    fresh_checks()?;
    tracker_settings()?;
    large_frame_and_failed_task()?;
    scrolled_window()?;
    reordered_list()?;
    transferred_table()?;
    transferred_table_size()?;
    sortable_records()?;
    desktop_requests()?;
    selected_files()
}

use anyhow::{Context, Result, ensure};
use otalk_lang::{Inputs, Span};
use otalk_runtime::{Cause, Effect, Host, Limits};
use otalk_sandbox::{PendingWindow, Runtime, WindowBinding};
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Command, Stdio},
    time::Duration,
};

fn prepared_windows() -> Result<()> {
    let app = r#"app Report {
        needs Hours.minutes because "Read the current total."
        keep title = "default" "The saved report heading."
        state minutes = Hours.minutes() ?? 0
        state local = now().hour
        state roll = 0
        state initial = size
        state width = window.width
        state height = window.height
        state dark = theme.dark
        state accent = theme.accent
        setting size: Int in 1...5 = 1 { for line size
            effect "Add {size}"
        }
        on open { roll = random.int(1, 10000) }
        view { Text("{minutes} {local} {size} {roll}") }
    }"#;
    let provider = otalk_lang::interface_of(r#"app Hours { offer fn minutes() -> Int "Time logged" { 45 } view {} }"#);
    let imports = vec![provider];
    let program = Arc::new(otalk_lang::compile(Inputs { app, others: &imports, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let slot = program.globals[program.keeps[0].global as usize].at;
    let reads = Arc::new(Mutex::new(Vec::new()));
    struct Live(Arc<Mutex<Vec<&'static str>>>, Span);
    impl Host for Live {
        fn take_initial_display(&mut self) -> Option<otalk_runtime::WindowDisplay> {
            Some(otalk_runtime::WindowDisplay { size: (320., 200.), dark: true, colors: [("accent".into(), 0x234567ff)].into() })
        }

        fn take_initial_settings(&mut self) -> std::collections::BTreeMap<String, serde_json::Value> {
            [("size".into(), json!(4))].into()
        }

        fn origins(&self) -> Vec<(Span, String)> {
            vec![(self.1, "personal".into())]
        }
        fn clock(&mut self, ms: i64) {
            assert_eq!(ms, 3_600_000);
        }
        fn kept(&mut self, name: &str, _: &str) -> Result<Option<serde_json::Value>, String> {
            assert_eq!(name, "title");
            self.0.lock().unwrap().push("keep");
            Ok(Some(json!("Saved")))
        }
        fn ask(&mut self, app: &str, name: &str, _: &[serde_json::Value]) -> Result<serde_json::Value, String> {
            assert_eq!((app, name), ("Hours", "minutes"));
            self.0.lock().unwrap().push("offer");
            Ok(json!(45))
        }
    }
    let bind = || WindowBinding { host: Box::new(Live(reads.clone(), slot)), clock: 3_600_000, seed: 123, zone: "America/Los_Angeles".into() };
    let changed = otalk_lang::interface_of(r#"app Hours { offer fn minutes() -> Text "Time logged" { "45" } view {} }"#);
    ensure!(Runtime::launch_window(program.clone(), vec![changed.clone()], Arc::default(), |_| panic!("A stale interface reached the owner.")).is_err());
    // This test runs first in a standalone process. Each failed preparation
    // must reap its child before returning, including a failed compilation.
    let has_children = || -> io::Result<bool> {
        // A joined compiler thread can vanish between listing /proc/self/task
        // and reading its children. Ask about every thread's children at once.
        let mut info = std::mem::MaybeUninit::uninit();
        // SAFETY: waitid has space for one siginfo_t. WNOWAIT leaves an
        // exited child for its owner to reap. A live child also returns 0.
        if unsafe { libc::waitid(libc::P_ALL, 0, info.as_mut_ptr(), libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ECHILD) { Ok(false) } else { Err(error) }
    };
    let start = || PendingWindow::start(&AtomicBool::new(false));
    ensure!(PendingWindow::start(&AtomicBool::new(true)).is_err());
    let pending = start()?;
    ensure!(has_children()?);
    drop(pending);
    ensure!(!has_children()?);
    let cancelled = Arc::new(AtomicBool::new(true));
    ensure!(Runtime::launch_prepared_window(start()?, program.clone(), imports.clone(), cancelled, |_| panic!("Cancelled before binding.")).is_err());
    ensure!(!has_children()?);
    ensure!(Runtime::launch_prepared_window(start()?, program.clone(), vec![changed], Arc::default(), |_| panic!("A stale interface reached the owner.")).is_err());
    ensure!(!has_children()?);
    let error = Runtime::launch_prepared_window(start()?, program.clone(), imports.clone(), Arc::default(), |_| anyhow::bail!("Binding failed.")).err().unwrap();
    ensure!(error.to_string().contains("Binding failed"));
    ensure!(!has_children()?);
    let error = Runtime::launch_window(program.clone(), imports.clone(), Arc::default(), |_| anyhow::bail!("Owner refused the revision.")).err().unwrap();
    ensure!(error.to_string().contains("Owner refused"));
    ensure!(!has_children()?);
    let cancel = Arc::new(AtomicBool::new(false));
    let error = Runtime::launch_window(program.clone(), imports.clone(), cancel.clone(), |_| {
        cancel.store(true, Ordering::Release);
        Ok(bind())
    })
    .err()
    .unwrap();
    ensure!(error.to_string().contains("cancelled"));
    ensure!(!has_children()?);
    let mut invalid = (*program).clone();
    invalid.source = app.replace("Text(", "Oops(").into();
    let error = Runtime::launch_window(Arc::new(invalid), imports.clone(), Arc::default(), |_| Ok(bind())).err().unwrap();
    ensure!(error.to_string().contains("compile"), "{error}");
    ensure!(!has_children()?);
    ensure!(reads.lock().unwrap().is_empty());
    let mut prepared = Runtime::launch_window(program.clone(), imports.clone(), Arc::default(), |checked| {
        ensure!(checked == imports && reads.lock().unwrap().is_empty());
        Ok(bind())
    })?;
    ensure!(reads.lock().unwrap().len() == 2);
    let mut early = Runtime::launch_prepared_window(start()?, program.clone(), imports.clone(), Arc::default(), |checked| {
        ensure!(checked == imports && reads.lock().unwrap().len() == 2);
        Ok(bind())
    })?;
    ensure!(reads.lock().unwrap().len() == 4);
    let WindowBinding { host, clock, seed, zone } = bind();
    let mut ordinary = Runtime::launch(program, imports, host, clock, seed, &zone)?;
    for vm in [&mut ordinary, &mut prepared, &mut early] {
        vm.open_window()?;
        vm.render(320., 180.)?;
        vm.commit_window()?;
        let state = vm.state();
        ensure!(state["width"].as_f64() == Some(320.) && state["height"].as_f64() == Some(200.));
        ensure!(state["dark"] == true && state["accent"] == "#234567");
        ensure!(state["title"] == "Saved" && state["$otalk"]["slots"]["title"]["owner"] == "personal");
        ensure!(state["minutes"] == 45 && state["local"] == 17 && state["size"] == 4 && state["initial"] == 4 && state["roll"] != 0, "{state}");
        vm.setting("size", json!(2))?;
        vm.render(320., 180.)?;
        ensure!(vm.state()["size"] == 2 && vm.state()["initial"] == 4);
    }
    ensure!(reads.lock().unwrap().len() == 6);
    ensure!(ordinary.state() == prepared.state() && ordinary.state() == early.state());
    Ok(())
}

fn prepared_revision() -> Result<()> {
    struct Display(Option<otalk_runtime::WindowDisplay>);
    impl Host for Display {
        fn take_initial_display(&mut self) -> Option<otalk_runtime::WindowDisplay> {
            self.0.take()
        }
    }
    let notes = |extra: &str| -> Result<_> {
        let app = format!(
            r#"app Notes {{
            state draft = ""
            state opens = 0
            {extra}
            on open {{ opens += 1; draft = "Groceries" }}
            view {{ Text(draft) }}
        }}"#
        );
        Ok(Arc::new(otalk_lang::compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?))
    };
    let next = notes("state width = window.width\nstate dark = theme.dark")?;
    let mut old = Runtime::local(otalk_runtime::Runtime::new(notes("")?)?);
    old.open()?;
    for local in [true, false] {
        old.set_theme(true, Default::default());
        old.render(320., 200.)?;
        let display = otalk_runtime::WindowDisplay { size: (320., 200.), dark: true, colors: Default::default() };
        let host = Box::new(Display(Some(display)));
        let mut vm = if local {
            Runtime::local(otalk_runtime::Runtime::with_host(next.clone(), host)?)
        } else {
            Runtime::launch_window(next.clone(), vec![], Arc::default(), |_| Ok(WindowBinding { host, clock: 0, seed: 1, zone: "UTC".into() }))?
        };
        old.set_theme(false, Default::default());
        old.render(740., 430.)?;
        vm.transfer_window(&old)?;
        vm.render(740., 430.)?;
        let state = vm.state();
        ensure!(state["draft"] == "Groceries" && state["opens"] == 1);
        ensure!(state["width"].as_f64() == Some(320.) && state["dark"] == true);
        let host = Box::new(Display(None));
        let mut preview = if local { Runtime::local(otalk_runtime::Runtime::with_host(next.clone(), host)?) } else { Runtime::launch(next.clone(), vec![], host, 0, 1, "UTC")? };
        preview.render(320., 200.)?;
        ensure!(preview.state()["width"].as_f64() == Some(800.) && preview.state()["dark"] == false);
    }
    Ok(())
}

fn inherited_limit() -> Result<()> {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("limited-parent").env_clear().stdin(Stdio::null());
    // SAFETY: only the disposable test process receives this ceiling.
    // getrlimit and setrlimit take pointers to the stack allocation here.
    unsafe {
        command.pre_exec(|| {
            let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            if libc::getrlimit(libc::RLIMIT_AS, &mut limit) != 0 {
                return Err(io::Error::last_os_error());
            }
            limit.rlim_max = limit.rlim_max.min(384 << 20);
            limit.rlim_cur = limit.rlim_cur.min(limit.rlim_max);
            if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    ensure!(command.status()?.success(), "A smaller inherited address-space limit prevented worker startup.");
    Ok(())
}

fn constrained_worker() -> Result<()> {
    let app = r#"app Tiny { view { Text("Ready") } }"#;
    let program = otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
    let mut vm = Runtime::launch(Arc::new(program), vec![], Box::new(Authority(Default::default())), 0, 1, "UTC")?;
    vm.open_window()?;
    ensure!(vm.render(320.0, 180.0)?.nodes[0].text() == "Ready");
    vm.commit_window()?;
    Ok(())
}

#[derive(Default)]
struct Opening {
    action: Option<u64>,
    staged: Vec<String>,
    released: Vec<String>,
    committed: usize,
    cancelled: usize,
    fail: bool,
}

struct Recording(Arc<Mutex<Opening>>);
impl Host for Recording {
    fn begin(&mut self, action: u64) -> Result<(), String> {
        assert!(self.0.lock().unwrap().action.replace(action).is_none());
        Ok(())
    }
    fn commit(&mut self) -> Result<(), String> {
        let mut log = self.0.lock().unwrap();
        log.action.take().unwrap();
        let staged = std::mem::take(&mut log.staged);
        log.released.extend(staged);
        Ok(())
    }
    fn commit_window(&mut self) -> Result<(), String> {
        if self.0.lock().unwrap().fail {
            return Err("The write failed.".into());
        }
        self.0.lock().unwrap().committed += 1;
        self.commit()
    }
    fn rollback(&mut self) {
        let mut log = self.0.lock().unwrap();
        log.action.take().unwrap();
        log.cancelled += 1;
        log.staged.clear();
    }
    fn effect(&mut self, effect: Effect, by: &Cause) -> Result<(), String> {
        let Effect::Notice(message) = effect else { panic!("Unexpected effect") };
        let mut log = self.0.lock().unwrap();
        assert_eq!(log.action, Some(by.action));
        log.staged.push(message);
        Ok(())
    }
    fn edit(&mut self, edit: otalk_runtime::Edit, by: &Cause) -> Result<String, String> {
        let otalk_runtime::Edit::Add { kind, body } = edit else { panic!("Unexpected edit") };
        let mut log = self.0.lock().unwrap();
        assert_eq!(log.action, Some(by.action));
        assert_eq!(&*kind, "Memo");
        assert_eq!(body, json!({"body":"imported"}));
        log.staged.push("Memo".into());
        Ok("first".into())
    }
    fn keep(&mut self, name: &str, shape: &str, value: serde_json::Value) -> Result<(), String> {
        assert_eq!((name, shape, value), ("count", "Int", json!(1)));
        self.0.lock().unwrap().staged.push("count".into());
        Ok(())
    }
}

fn opening_actions() -> Result<()> {
    let notice = r#"app Start {
        needs notices because "Tell me when this opens."
        state divisor = 0
        on open { notify("Test opening") }
        view { Text("{1 / divisor}") }
    }"#;
    let typed = r#"app Start {
        needs Memo add because "Keep the opening memo."
        state label = ""
        keep count = 0 "The number of openings"
        on open { count += 1; add Memo(body: label) }
        view { Text("{label} {count}") }
    }
    kind Memo { body: Text }"#;
    let imported = json!({"label":"imported","$otalk":{"version":1,"app":"Start","slots":{"label":{"owner":null,"storage":"keep","shape":"Text"}}}});
    for local in [true, false] {
        let launch = |app: &str| -> Result<_> {
            let p = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
            let log = Arc::new(Mutex::new(Opening::default()));
            let host = Box::new(Recording(log.clone()));
            let vm = if local { Runtime::local(otalk_runtime::Runtime::with_host(p, host)?) } else { Runtime::launch(p, vec![], host, 0, 1, "UTC")? };
            Ok((vm, log))
        };
        for source in [notice.to_owned(), notice.replace(r#"Text("{1 / divisor}")"#, "")] {
            let (mut vm, log) = launch(&source)?;
            vm.open_window()?;
            ensure!(log.lock().unwrap().released.is_empty());
            ensure!(vm.render(400.0, 200.0).is_err());
            ensure!(vm.commit_window().is_err());
            drop(vm);
            let all = log.lock().unwrap();
            ensure!(all.released.is_empty() && all.staged.is_empty() && all.cancelled == 1);
        }
        let (mut vm, log) = launch(&notice.replace("divisor = 0", "divisor = 1"))?;
        vm.open_window()?;
        vm.render(400.0, 200.0)?;
        ensure!(log.lock().unwrap().released.is_empty());
        vm.commit_window()?;
        vm.commit_window()?;
        ensure!(log.lock().unwrap().released == ["Test opening"]);
        for case in ["success", "cancel", "write_error", "drop", "stop", "no_view"] {
            let (mut vm, log) = launch(typed)?;
            let cancel = Arc::new(AtomicBool::new(false));
            vm.set_cancel(cancel.clone());
            vm.import_window(&imported)?;
            vm.open_window()?;
            ensure!(vm.advance(0).is_err());
            if case != "no_view" {
                ensure!(vm.render(400.0, 200.0)?.nodes[0].text() == "imported 1");
            }
            ensure!(log.lock().unwrap().released.is_empty());
            ensure!(vm.state().is_null(), "The opening transaction has not committed.");
            match case {
                "cancel" => cancel.store(true, Ordering::Release),
                "write_error" => log.lock().unwrap().fail = true,
                "stop" => vm.stop(),
                _ => {}
            }
            if case != "drop" {
                ensure!(vm.commit_window().is_ok() == (case == "success"), "{case}");
                ensure!(vm.state().is_null() == (case != "success"), "{case}");
            }
            drop(vm);
            let all = log.lock().unwrap();
            ensure!(all.staged.is_empty() && all.action.is_none());
            if case == "success" {
                ensure!(all.committed == 1 && all.released == ["Memo", "count"]);
            } else {
                ensure!(all.cancelled == 1 && all.released.is_empty(), "{case}");
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct Ledger {
    notices: Vec<String>,
    sources: Vec<Vec<Span>>,
    staged: Vec<String>,
    deny: bool,
    full: bool,
    time: i64,
    interrupt: Option<Arc<AtomicBool>>,
    cancel: Option<Arc<AtomicBool>>,
    refresh: Option<Arc<dyn Fn() + Send + Sync>>,
    rendering: Vec<Option<bool>>,
    defer_empty_checks: bool,
    begins: usize,
    commits: usize,
}
struct Authority(Arc<Mutex<Ledger>>);
impl Host for Authority {
    fn set_cancel(&mut self, cancel: Arc<AtomicBool>) {
        self.0.lock().unwrap().cancel = Some(cancel);
    }
    fn on_refresh(&mut self, notify: Arc<dyn Fn() + Send + Sync>) {
        self.0.lock().unwrap().refresh = Some(notify);
    }
    fn rendering(&mut self, active: bool) {
        self.0.lock().unwrap().rendering.push(Some(active));
    }
    fn render_aborted(&mut self) {
        self.0.lock().unwrap().rendering.push(None);
    }
    fn isolated(&self) -> bool {
        true
    }
    fn defer_empty_checks(&self) -> bool {
        self.0.lock().unwrap().defer_empty_checks
    }
    fn begin(&mut self, _: u64) -> Result<(), String> {
        self.0.lock().unwrap().begins += 1;
        Ok(())
    }
    fn clock(&mut self, ms: i64) {
        self.0.lock().unwrap().time = ms;
    }
    fn source(&mut self, stack: &[Span]) -> Result<(), String> {
        self.0.lock().unwrap().sources.push(stack.to_vec());
        Ok(())
    }
    fn effect(&mut self, e: Effect, _: &Cause) -> Result<(), String> {
        let mut state = self.0.lock().unwrap();
        if state.deny {
            return Err("Not permitted.".into());
        }
        if let Effect::Notice(text) = e {
            state.staged.push(text);
            if let Some(cancel) = state.interrupt.take() {
                cancel.store(true, Ordering::Release);
            }
        }
        Ok(())
    }
    fn commit(&mut self) -> Result<(), String> {
        let mut state = self.0.lock().unwrap();
        if state.full {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC).to_string());
        }
        state.commits += 1;
        let notices = std::mem::take(&mut state.staged);
        state.notices.extend(notices);
        Ok(())
    }
    fn rollback(&mut self) {
        self.0.lock().unwrap().staged.clear();
    }
}

fn host_observers() -> Result<()> {
    let program = Arc::new(otalk_lang::compile(Inputs { app: r#"app Observed { view { Text("Report") } }"#, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    for local in [true, false] {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let host = Box::new(Authority(ledger.clone()));
        let mut app = if local { Runtime::local(otalk_runtime::Runtime::with_host(program.clone(), host)?) } else { Runtime::launch(program.clone(), vec![], host, 0, 1, "UTC")? };
        let cancel = Arc::new(AtomicBool::new(false));
        let dirty = Arc::new(AtomicBool::new(false));
        let signal = dirty.clone();
        app.set_cancel(cancel.clone());
        app.on_refresh(Arc::new(move || signal.store(true, Ordering::Release)));
        app.render(400.0, 240.0)?;
        ensure!(app.render(-1.0, 240.0).is_err());
        let owner = ledger.lock().unwrap();
        ensure!(owner.rendering == [Some(true), Some(false), Some(true), None]);
        ensure!(Arc::ptr_eq(owner.cancel.as_ref().unwrap(), &cancel));
        (owner.refresh.as_ref().unwrap())();
        ensure!(dirty.load(Ordering::Acquire));
    }
    Ok(())
}

fn task_timings() -> Result<()> {
    let app = r#"app Timed {
        state count = 0
        task scan() { wait(2ms); count += 1; wait(2ms); count += 1 }
        task mark() { count += 2 }
        on open { start scan(); start mark() }
        view { Text("{count}") }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let scan = otalk_lang::facts::fingerprint(["scan"]);
    let mark = otalk_lang::facts::fingerprint(["mark"]);
    for local in [true, false] {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let host = Box::new(Authority(ledger.clone()));
        let mut vm = if local { Runtime::local(otalk_runtime::Runtime::configured(program.clone(), host, 0, 1, "UTC")?) } else { Runtime::launch(program.clone(), vec![], host, 0, 1, "UTC")? };
        vm.open()?;
        let first = vm.advance_timed(0)?.unwrap();
        ensure!(first.len() == 2 && first[&scan].slices == 1 && first[&mark].slices == 1);
        ensure!(vm.next_wake() == Some(2));
        ensure!(vm.advance_timed(1)?.unwrap().is_empty());
        let next = vm.advance_timed(3)?.unwrap();
        ensure!(next.len() == 1 && next[&scan].slices == 2);
        ensure!(vm.next_wake().is_none() && ledger.lock().unwrap().time == 4);
        ensure!(vm.advance_timed(-1).is_err());
        vm.advance(1)?;
        ensure!(vm.render(400., 200.)?.nodes[0].text() == "4");
    }
    Ok(())
}

fn physical_key_release() -> Result<()> {
    struct Keyboard;
    impl Host for Keyboard {}
    let app = r#"app Piano {
        state calls = 0
        on key_up(k) { calls += 1 }
        on blur { calls += 1 }
        view { Text("{keys.down("Left")}/{keys.down("Right")}/{calls}") }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    for mut vm in [Runtime::local(otalk_runtime::Runtime::new(program.clone())?), Runtime::launch(program, vec![], Box::new(Keyboard), 0, 1, "UTC")?] {
        vm.open()?;
        vm.key("Left", true)?;
        vm.key("Right", true)?;
        vm.release_keys(Some("Left"))?;
        ensure!(vm.render(480., 320.)?.nodes[0].text() == "no/yes/0");
        vm.release_keys(None)?;
        ensure!(vm.render(480., 320.)?.nodes[0].text() == "no/no/0");
    }
    Ok(())
}

fn deep_window() -> Result<()> {
    struct Orders;
    impl Host for Orders {}
    let mut body = r#"Button("Next", press: () => page += 1)"#.to_owned();
    let mut sections = String::new();
    for level in 0..62 {
        sections.push_str(&format!("view part{level}() {{ Section {{ {body} }} }}\n"));
        body = format!("part{level}()");
    }
    let app = format!(
        r#"app Orders {{ state page = 1
view {{ Panel {{ {body} }} }} }}
{sections}"#
    );
    let program = otalk_lang::compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
    let mut vm = Runtime::launch(Arc::new(program), vec![], Box::new(Orders), 0, 0, "UTC")?;
    vm.open_window()?;
    let view = vm.render_window(840., 560.)?;
    vm.commit_window()?;
    ensure!(view.walk().count() == 64);
    let last = view.walk().last().unwrap();
    ensure!(last.kind == "Button");
    vm.invoke(last.callbacks["press"], &[])?;
    vm.render_window(840., 560.)?;
    ensure!(vm.frame().unwrap().state["page"] == 2);
    Ok(())
}

fn visible_window() -> Result<()> {
    struct Notes;
    impl Host for Notes {}
    let launch = |local, blank, content| -> Result<Runtime> {
        let app = format!(
            r#"app Notebook {{
            state blank = {blank}
            view {{
                if blank {{ {content} }}
                else {{ Button("Toggle", press: () => blank = !blank) }}
            }}
        }}"#
        );
        let p = Arc::new(otalk_lang::compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
        Ok(if local { Runtime::local(otalk_runtime::Runtime::new(p)?) } else { Runtime::launch(p, vec![], Box::new(Notes), 0, 0, "UTC")? })
    };
    for local in [true, false] {
        for content in ["", r#"Title("Notes")"#, r#"Text("Hidden", away: true)"#] {
            let mut old = launch(local, false, content)?;
            old.open_window()?;
            let shown = old.render_window(330., 207.)?;
            old.commit_window()?;
            let published = old.frame().unwrap().state.clone();
            let button = shown.nodes[0].callbacks["press"];
            old.invoke(button, &[])?;
            ensure!(old.render_window(330., 207.).is_err());
            ensure!(Arc::ptr_eq(&published, &old.frame().unwrap().state), "The empty window replaced the published state.");
            let mut next = launch(!local, false, content)?;
            next.transfer_window(&old)?;
            ensure!(next.render_window(330., 207.)?.nodes[0].kind == "Button");
            old.invoke(button, &[])?;
            ensure!(old.render_window(330., 207.)?.nodes[0].kind == "Button");
            let mut opening = launch(local, true, content)?;
            opening.open_window()?;
            ensure!(opening.render_window(330., 207.).is_err());
            ensure!(opening.commit_window().is_err());
            ensure!(opening.state().is_null());
            // A check or a preview can still describe an empty view.
            let mut preview = launch(local, true, content)?;
            preview.open()?;
            preview.render(330., 207.)?;
            ensure!(preview.state()["blank"] == true);
        }
    }
    Ok(())
}

fn published_window() -> Result<()> {
    struct Notes;
    impl Host for Notes {
        fn isolated(&self) -> bool {
            true
        }
    }
    let app = r#"app Notebook {
        state target = "Bay"
        state invalid = false
        state ticks = 0
        on every 1s { ticks += 1 }
        view {
            Field(target, name: "Site", change: t => target = t)
            Button("Toggle", press: () => invalid = !invalid)
            ItemList(name: "Sites") {
                ListItem(id: "site") { Text(target) }
                if invalid { ListItem(id: "site") { Text("Other") } }
            }
        }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let launch =
        |local| -> Result<Runtime> { Ok(if local { Runtime::local(otalk_runtime::Runtime::new(program.clone())?) } else { Runtime::launch(program.clone(), vec![], Box::new(Notes), 0, 0, "UTC")? }) };
    for from in [true, false] {
        let mut old = launch(from)?;
        old.open()?;
        old.advance(200)?;
        let before = old.render(330., 207.)?;
        let published = old.state();
        let edit = before.nodes[0].callbacks["change"];
        let toggle = before.nodes[1].callbacks["press"];
        old.advance(300)?;
        old.invoke(edit, &[json!("Marsh")])?;
        for to in [true, false] {
            let mut pending = launch(to)?;
            pending.transfer_window(&old)?;
            let displayed = pending.render(330., 207.)?;
            ensure!(displayed.nodes[0].text() == "Bay", "An edit transferred before rendering.");
            ensure!(pending.clock() == 200 && pending.next_wake() == Some(1000));
        }
        old.invoke(toggle, &[])?;
        ensure!(old.render(330., 207.).unwrap_err().say.contains("same ID"));
        ensure!(old.state() == published, "The failed frame replaced the published state.");
        ensure!(old.clock() == 500 && old.next_wake() == Some(1000));
        for to in [true, false] {
            let mut next = launch(to)?;
            let context = otalk_runtime::WindowContext { clock: old.clock(), opened: true, size: (740., 430.), dark: true, colors: Default::default() };
            next.transfer_window_in(&old, context)?;
            ensure!(next.clock() == 200 && next.next_wake() == Some(1000), "The saved timer moved on transfer.");
            ensure!(next.render(740., 430.)?.nodes[0].text() == "Bay");
            ensure!(next.state()["invalid"] == false);
            next.advance(799)?;
            next.render(740., 430.)?;
            ensure!(next.state()["ticks"] == 0);
            next.advance(1)?;
            next.render(740., 430.)?;
            ensure!(next.state()["ticks"] == 1);
        }
        // The previous buttons still reach the live draft.
        old.invoke(toggle, &[])?;
        old.advance(490)?;
        ensure!(old.render(330., 207.)?.nodes[0].text() == "Marsh");
        old.advance(10)?;
        ensure!(old.state()["ticks"] == 0);
        old.set_clock(60_000);
        for to in [true, false] {
            let mut next = launch(to)?;
            next.transfer_window(&old)?;
            ensure!(next.clock() == 60_000 && next.next_wake() == Some(60_010));
            ensure!(next.render(330., 207.)?.nodes[0].text() == "Marsh");
        }
    }
    Ok(())
}

fn failed_advance_clock() -> Result<()> {
    use std::sync::atomic::AtomicI64;
    struct Clock(Arc<AtomicI64>);
    impl Host for Clock {
        fn clock(&mut self, ms: i64) {
            self.0.store(ms, Ordering::Relaxed);
        }
    }
    for (body, failed, next) in [
        ("on every 1s { zero = 1 / zero }", 1000, Some(2000)),
        ("state ticks = 0\non every 1s { if ticks == 1 { zero = 1 / zero }; ticks += 1 }", 2000, Some(3000)),
        ("task later() { wait(1370ms); zero = 1 / zero }\non open { start later() }", 1370, None),
        ("state report = \"\"\ntask sample() { report = activity_snapshot(); zero = 1 / zero }\non open { start sample() }", 30_000, None),
    ] {
        let app = format!("app Clock {{\nstate zero = 0\n{body}\nview {{ Text(\"{{zero}}\") }}\n}}");
        let program = Arc::new(otalk_lang::compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
        let launch = |local| -> Result<_> {
            let at = Arc::new(AtomicI64::new(-1));
            let host = Box::new(Clock(at.clone()));
            let vm = if local { Runtime::local(otalk_runtime::Runtime::with_host(program.clone(), host)?) } else { Runtime::launch(program.clone(), vec![], host, 0, 1, "UTC")? };
            Ok((vm, at))
        };
        for local in [true, false] {
            for timed in [false, true] {
                let (mut old, host) = launch(local)?;
                old.set_files(Box::new(Documents(Default::default())));
                old.open()?;
                old.render_window(330., 207.)?;
                if timed {
                    ensure!(old.advance_timed(2500).is_err());
                } else {
                    ensure!(old.advance(2500).is_err());
                }
                ensure!(old.clock() == failed, "The advance stopped at {failed} but the window clock is {}.", old.clock());
                ensure!(host.load(Ordering::Relaxed) == failed && old.next_wake() == next);
                ensure!(old.frame().unwrap().clock == 0);
                old.render_window(330., 207.)?;
                ensure!(old.frame().unwrap().clock == failed);
                for to in [true, false] {
                    let (mut candidate, _) = launch(to)?;
                    candidate.transfer_window(&old)?;
                    ensure!(candidate.clock() == failed && candidate.next_wake() == next);
                    ensure!(candidate.render_window(330., 207.)?.nodes[0].text() == "0");
                }
            }
        }
    }
    Ok(())
}

fn observed_wakes() -> Result<()> {
    let app = r#"app Music {
        state began = now()
        state late = false
        state input = false
        state next = false
        state ticks = 0
        state zero = 0
        offer fn sawLastWake() -> Bool "Did the timer observe the last wake?" { wake_time() == began + 1270ms }
        on open { start beat() }
        on focus { input = wake_time() == began + 270ms }
        on every 300ms {
            if ticks == 1 { zero = 1 / zero }
            ticks += 1
        }
        task beat() {
            wait(240ms)
            late = wake_time() == began + 270ms && now() == began + 240ms
            wait(40ms)
            next = wake_time() == now() && now() == began + 280ms
        }
        view { Text("{ticks}") }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    for (local, timed) in [(true, false), (true, true), (false, false), (false, true)] {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let host = Box::new(Authority(ledger.clone()));
        let mut vm = if local { Runtime::local(otalk_runtime::Runtime::configured(program.clone(), host, 0, 1, "UTC")?) } else { Runtime::launch(program.clone(), vec![], host, 0, 1, "UTC")? };
        vm.open()?;
        vm.advance(0)?;
        ensure!(vm.next_wake() == Some(240));
        let timings = vm.advance_with(240, Some(270), timed)?;
        ensure!(timings.is_some() == timed && vm.clock() == 240 && vm.next_wake() == Some(280));
        ensure!(ledger.lock().unwrap().time == 240);
        vm.event("focus", &[])?;
        vm.advance(40)?;
        vm.render(400., 200.)?;
        let state = vm.state();
        ensure!(state["late"] == true && state["next"] == true && state["input"] == true, "{state}");
        ensure!(vm.next_wake() == Some(300));
        vm.advance_with(20, Some(1_000), timed)?;
        vm.render(400., 200.)?;
        ensure!(vm.state()["ticks"] == 1 && vm.clock() == 300 && vm.next_wake() == Some(600));
        ensure!(vm.advance_with(300, Some(1270), timed).is_err());
        ensure!(vm.clock() == 600 && vm.next_wake() == Some(900));
        ensure!(vm.offer_from("observer", "sawLastWake", &[])? == true, "lost observation after timer error, local {local}, timed {timed}");
    }
    Ok(())
}

fn timer_context() -> Result<()> {
    struct Clock;
    impl Host for Clock {
        fn isolated(&self) -> bool {
            true
        }
    }
    let clock = |local, condition: &str, incompatible| -> Result<Runtime> {
        let counter = if incompatible { r#"state ticks = "" "# } else { "state ticks = 0" };
        let open = if incompatible { "on open { start later() }" } else { "" };
        let tick = if incompatible { r#"ticks += "!""# } else { "ticks += 1" };
        let app = format!(
            r#"app Clock {{
            {counter}
            state finished = false
            state held = false
            state width = 0.0
            state dark = false
            state accent = #000000
            state stagedOnTime = false
            offer fn late() -> Bool "Did the last wake run late?" {{ wake_time() > now() }}
            on updated {{ stagedOnTime = wake_time() == now() }}
            task later() {{ wait(800ms); finished = true }}
            {open}
            fn period() -> Duration {{ if {condition} {{ 1s }} else {{ 2s }} }}
            on every period() {{ {tick} }}
            on focus {{
                held = keys.down("Right")
                width = window.width
                dark = theme.dark
                accent = theme.accent
            }}
            view {{ Text("Clock") }}
        }}"#
        );
        let program = Arc::new(otalk_lang::compile(Inputs { app: &app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
        Ok(if local { Runtime::local(otalk_runtime::Runtime::new(program)?) } else { Runtime::launch(program, vec![], Box::new(Clock), 0, 1, "UTC")? })
    };
    for from in [true, false] {
        for condition in ["theme.dark", "window.narrow", "theme.accent == #234567"] {
            let mut old = clock(from, condition, false)?;
            old.set_viewport((320., 200.))?;
            old.set_theme(true, [("accent".into(), 0x234567ff)].into());
            old.open()?;
            old.key("Right", true)?;
            old.advance_with(990, Some(1250), false)?;
            old.render(320., 200.)?;
            ensure!(old.next_wake() == Some(1000));
            ensure!(old.offer_from("observer", "late", &[])? == true);
            for to in [true, false] {
                let mut next = clock(to, condition, false)?;
                next.transfer_window(&old)?;
                next.render(320., 200.)?;
                ensure!(next.state()["stagedOnTime"] == true && next.offer_from("observer", "late", &[])? == false);
                ensure!(next.next_wake() == Some(1000), "{condition}, local source {from}, local target {to}");
                next.event("focus", &[])?;
                next.advance(10)?;
                next.render(320., 200.)?;
                let state = next.state();
                ensure!(state["ticks"] == 1 && state["held"] == false);
                ensure!(state["width"].as_f64() == Some(320.) && state["dark"] == true && state["accent"] == "#234567");

                let changed = otalk_runtime::WindowContext { clock: old.clock(), opened: true, size: (740., 430.), dark: false, colors: [("accent".into(), 0xaabbccff)].into() };
                next.transfer_window_in(&old, changed)?;
                ensure!(next.next_wake() == Some(2990));

                next.set_viewport((320., 200.))?;
                next.set_theme(true, [("accent".into(), 0x234567ff)].into());
                next.set_clock(60_000);
                next.restore_window(&old.state())?;
                ensure!(next.next_wake() == Some(60_010));
            }
        }
        let mut paused = clock(from, "theme.dark", false)?;
        paused.render(740., 430.)?;
        paused.set_viewport((320., 200.))?;
        paused.set_theme(true, [("accent".into(), 0x234567ff)].into());
        paused.set_clock(900);
        for to in [true, false] {
            let mut next = clock(to, "theme.dark", false)?;
            next.transfer_window(&paused)?;
            ensure!(!next.is_open() && next.next_wake().is_none());
            next.open()?;
            next.event("focus", &[])?;
            next.render(320., 200.)?;
            ensure!(next.next_wake() == Some(1900) && next.state()["width"].as_f64() == Some(320.));
        }
        let mut old = clock(from, "theme.dark", false)?;
        old.set_theme(true, [("accent".into(), 0x234567ff)].into());
        old.open()?;
        old.advance(990)?;
        old.render(320., 200.)?;
        for to in [true, false] {
            let mut next = clock(to, "theme.dark", true)?;
            next.set_theme(false, [("accent".into(), 0xaabbccff)].into());
            next.open()?;
            next.key("Right", true)?;
            next.advance(0)?;
            next.advance_with(500, Some(770), false)?;
            next.render(740., 430.)?;
            ensure!(next.next_wake() == Some(800));
            ensure!(next.offer_from("observer", "late", &[])? == true);
            ensure!(next.transfer_window(&old).is_err());
            ensure!(next.offer_from("observer", "late", &[])? == true, "lost wake on failed transfer, local {to}");
            ensure!(next.advance(-1).is_err());
            ensure!(next.offer_from("observer", "late", &[])? == true, "lost wake on invalid interval, local {to}");
            ensure!(next.clock() == 500 && next.next_wake() == Some(800));
            next.event("focus", &[])?;
            next.advance(300)?;
            next.render(740., 430.)?;
            let state = next.state();
            ensure!(state["finished"] == true && state["held"] == true);
            ensure!(state["width"].as_f64() == Some(740.) && state["dark"] == false && state["accent"] == "#aabbcc");
            ensure!(next.next_wake() == Some(2000));
            next.key("Right", false)?;
            next.event("focus", &[])?;
            next.advance(1200)?;
            next.render(740., 430.)?;
            ensure!(next.state()["ticks"] == "!" && next.state()["held"] == false);
        }
    }
    Ok(())
}

fn sound_cues() -> Result<()> {
    struct Live;
    impl Host for Live {}
    let app = r#"app Chimes {
        state divisor = 0
        task reminder() {
            tone("triangle", 350.0, 700.0, 100ms, 0.5)
            wait(2ms)
            tone("reed", 220.0, 440.0, 250ms, 0.1)
        }
        on open { start reminder() }
        on focus { tone("sine", 440.0, 660.0, 120ms, 0.25, 5ms) }
        on key(k) { if k.name == "a" { tone("sine", 440.0, 660.0, 120ms, 0.25, 5ms) } }
        on key_up(k) {
            quiet()
            for voice in 0..<16 { tone("triangle", 220, 330, 50ms, 0.1) }
        }
        action broken() {
            tone("noise", 400.0, 500.0, 50ms, 0.25)
            divisor = 1 / divisor
        }
        view {
            Button("Stop", press: () => quiet())
            Button("Fail", press: () => broken())
        }
    }"#;
    let checks = r#"check chimes "Silence" { click("Stop"); expect screen.has("Fail") }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, checks, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    for local in [true, false] {
        let make = |host: Box<dyn Host>| {
            if local { otalk_runtime::Runtime::configured(program.clone(), host, 0, 1, "UTC").map(Runtime::local) } else { Runtime::launch(program.clone(), vec![], host, 0, 1, "UTC") }
        };
        let mut vm = make(Box::new(Live))?;
        vm.open()?;
        ensure!(vm.take_tones().is_empty());
        vm.advance(0)?;
        ensure!(vm.take_tones().iter().map(|t| &*t.wave).eq(["triangle"]));
        ensure!(vm.advance_timed(2)?.is_some());
        ensure!(vm.take_tones().iter().map(|t| &*t.wave).eq(["reed"]));
        vm.event("focus", &[])?;
        let tone = otalk_runtime::Tone { wave: "sine".into(), from: 440., to: 660., length_ms: 120, volume: 0.25, delay_ms: 5 };
        ensure!(vm.take_tones() == std::slice::from_ref(&tone) && vm.take_tones().is_empty());
        vm.key("a", true)?;
        ensure!(vm.take_tones() == [tone]);
        vm.key("a", false)?;
        let chord = vm.take_tones();
        ensure!(chord.len() == 17 && chord[0].wave == "quiet");
        let cancel = Arc::new(AtomicBool::new(false));
        vm.set_cancel(cancel.clone());
        vm.event("focus", &[])?;
        cancel.store(true, Ordering::Release);
        ensure!(vm.take_tones().is_empty());
        cancel.store(false, Ordering::Release);
        vm.event("focus", &[])?;
        let view = vm.render(320., 180.)?;
        ensure!(vm.take_tones().is_empty());
        let stop = view.nodes[0].callbacks["press"];
        let fail = view.nodes[1].callbacks["press"];
        vm.invoke(stop, &[])?;
        ensure!(vm.take_tones().iter().map(|t| &*t.wave).eq(["quiet"]));
        vm.invoke(stop, &[])?;
        ensure!(vm.invoke(fail, &[]).is_err() && vm.take_tones().is_empty());
        vm.invoke(stop, &[])?;
        ensure!(vm.invoke(u64::MAX, &[]).is_err() && vm.take_tones().is_empty());
        vm.event("focus", &[])?;
        vm.set_clock(3);
        ensure!(vm.take_tones().is_empty());
        let deadline = std::time::Instant::now() + Duration::from_millis(100);
        vm.set_deadline(deadline);
        vm.event("focus", &[])?;
        std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
        ensure!(vm.take_tones().is_empty());
        let isolated = || make(Box::new(Authority(Default::default())));
        let mut preview = isolated()?;
        preview.open()?;
        preview.advance(0)?;
        ensure!(preview.take_tones().is_empty());
        preview.event("focus", &[])?;
        ensure!(preview.take_tones().is_empty());
        let mut disposable = isolated()?;
        disposable.run_check(0)?;
        ensure!(disposable.take_tones().is_empty() && disposable.can_reset_check());
    }
    Ok(())
}

fn cancel_initial_offer() -> Result<()> {
    struct Wait {
        cancel: Option<Arc<AtomicBool>>,
        waiting: std::sync::mpsc::Sender<Arc<AtomicBool>>,
        resume: std::sync::mpsc::Receiver<()>,
    }
    impl Host for Wait {
        fn set_cancel(&mut self, cancel: Arc<AtomicBool>) {
            self.cancel = Some(cancel);
        }
        fn ask(&mut self, _: &str, _: &str, _: &[serde_json::Value]) -> Result<serde_json::Value, String> {
            let flag = self.cancel.as_ref().ok_or("No flag during initialization.")?;
            self.waiting.send(flag.clone()).map_err(|e| e.to_string())?;
            self.resume.recv_timeout(Duration::from_secs(5)).map_err(|e| e.to_string())?;
            if flag.load(Ordering::Acquire) {
                return Err("The action was cancelled.".into());
            }
            Ok(json!(45))
        }
    }
    let provider = otalk_lang::interface_of(r#"app Hours { offer fn minutes() -> Int "Time logged" { 45 } view {} }"#);
    let app = r#"app Report {
        needs Hours.minutes because "Read the current total."
        state minutes = Hours.minutes() ?? 0
        view { Text("{minutes}") }
    }"#;
    let imports = vec![provider];
    let program = Arc::new(otalk_lang::compile(Inputs { app, others: &imports, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    for local in [true, false] {
        let (waiting, ready) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let host = Box::new(Wait { cancel: None, waiting, resume });
        let cancel = Arc::new(AtomicBool::new(false));
        std::thread::scope(|scope| -> Result<()> {
            let vm = scope.spawn(|| {
                if local {
                    otalk_runtime::Runtime::configured_with_cancel(program.clone(), host, 0, 1, "UTC", cancel.clone()).map(Runtime::local)
                } else {
                    Runtime::launch_with_cancel(program.clone(), imports.clone(), host, 0, 1, "UTC", cancel.clone())
                }
            });
            ensure!(Arc::ptr_eq(&cancel, &ready.recv_timeout(Duration::from_secs(5))?));
            cancel.store(true, Ordering::Release);
            release.send(())?;
            ensure!(vm.join().unwrap().is_err_and(|e| e.say.contains("cancelled")));
            Ok(())
        })?;
    }
    Ok(())
}

fn worker_handshake() -> Result<()> {
    fn address_space(pid: libc::pid_t) -> io::Result<(libc::rlim_t, libc::rlim_t)> {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: a null new limit only queries the process. The result fits in limit.
        if unsafe { libc::prlimit(pid, libc::RLIMIT_AS, std::ptr::null(), &mut limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((limit.rlim_cur, limit.rlim_max))
    }

    let (soft, hard) = address_space(0)?;
    let ceiling = 2 << 30;
    let version = otalk_sandbox::VERSION;
    for (v, flags) in [(version - 1, 7_u32), (version + 1, 7), (version, 0)] {
        let (mut host, endpoint) = UnixStream::pair()?;
        host.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut child = Command::new(std::env::current_exe()?).arg("sandbox-init").env_clear().stdin(Stdio::from(OwnedFd::from(endpoint))).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        let mut hello = [0; 16];
        host.read_exact(&mut hello)?;
        ensure!(&hello[..4] == b"OTWK");
        ensure!(hello[4..8] == version.to_be_bytes());
        // By the greeting the worker must have applied both limits, before
        // it can read any source. Check the kernel without allocating 2 GiB.
        let limits = address_space(child.id() as libc::pid_t)?;
        host.write_all(&[*b"OTWK", v.to_be_bytes(), v.to_be_bytes(), flags.to_be_bytes()].concat())?;
        // No app or request follows the greeting. The worker rejects it
        // immediately without waiting for source or calling the broker.
        let closed = host.read(&mut [0]);
        let _ = host.shutdown(Shutdown::Both);
        ensure!(!child.wait()?.success() && closed? == 0);
        ensure!(limits == (soft.min(ceiling), hard.min(ceiling)), "Unexpected worker address-space limits {limits:?}");
    }
    Ok(())
}

fn import_window() -> Result<()> {
    let app = r#"app Notes {
        state text = "new"
        on open { text += " opened" }
        on updated { text += " updated" }
        view { Text(text) }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let launch = || Runtime::launch(program.clone(), vec![], Box::new(Authority(Default::default())), 0, 1, "UTC");
    let saved = json!({"text":"old","$otalk":{"version":1,"app":"Notes","slots":{"text":{"owner":null,"storage":"keep","shape":"Text"}}}});
    let mut fresh = launch()?;
    fresh.import_window(&saved)?;
    fresh.open()?;
    ensure!(fresh.render(320.0, 180.0)?.nodes[0].text() == "old opened");
    ensure!(fresh.import_window(&saved).is_err());
    let mut restored = launch()?;
    restored.restore_window(&saved)?;
    restored.open()?;
    ensure!(restored.render(320.0, 180.0)?.nodes[0].text() == "old updated");
    Ok(())
}

fn authorize_window() -> Result<()> {
    struct Data {
        reads: serde_json::Value,
        allowed: Arc<AtomicBool>,
    }
    impl Host for Data {
        fn window_reads(&self) -> Option<serde_json::Value> {
            Some(self.reads.clone())
        }
        fn allow_window(&mut self, old: Option<&serde_json::Value>) -> Result<(), String> {
            if !self.allowed.load(Ordering::Acquire) || old != Some(&self.reads) {
                return Err("Review read access.".into());
            }
            Ok(())
        }
    }
    let app = r#"app Records {
        state draft = ""
        on open { draft = "A private event" }
        view { Text(draft) }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let allowed = Arc::new(AtomicBool::new(true));
    let launch = |field| {
        let reads = json!([{"layer":"","source":"Event","fields":[field],"filter":null}]);
        Runtime::launch(program.clone(), vec![], Box::new(Data { reads, allowed: allowed.clone() }), 0, 1, "UTC")
    };
    let mut previous = launch("title")?;
    previous.open()?;
    previous.render(240.0, 120.0)?;
    let snapshot = previous.state();
    ensure!(snapshot["$otalk"]["sources"][0]["fields"] == json!(["title"]));
    let mut denied = launch("start")?;
    ensure!(denied.transfer_window(&previous).unwrap_err().say == "Review read access.");
    denied.render(240.0, 120.0)?;
    ensure!(denied.state()["draft"] == "");
    let mut target = launch("title")?;
    allowed.store(false, Ordering::Release);
    ensure!(target.restore_window(&snapshot).is_err());
    allowed.store(true, Ordering::Release);
    let mut legacy = snapshot.clone();
    legacy["$otalk"].as_object_mut().unwrap().remove("sources");
    ensure!(target.restore_window(&legacy).is_err());
    target.restore_window(&snapshot)?;
    target.render(240.0, 120.0)?;
    ensure!(target.state()["draft"] == "A private event");
    Ok(())
}

fn tracker_settings() -> Result<()> {
    struct Layout(Option<&'static str>);
    impl Host for Layout {
        fn isolated(&self) -> bool {
            true
        }
        fn take_initial_settings(&mut self) -> std::collections::BTreeMap<String, serde_json::Value> {
            self.0.take().map(|mode| ("initialView".into(), json!(mode))).into_iter().collect()
        }
    }
    let path = "../../data/otalk/apps/tracker/app.otalk";
    let app = std::fs::read_to_string(path).context(path)?;
    let checks = r#"check tracker.view "Icons" { expect screen.text("folder") == "Icon View with Navigator" }
        check tracker.view "List" { expect screen.text("folder") == "List View with Navigator" }
        check tracker.view "Columns" { expect screen.text("folder") == "Column View with Navigator" }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app: &app, checks, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    for local in [true, false] {
        let host = Box::new(Layout(Some("icons")));
        let mut worker = if local { Runtime::local(otalk_runtime::Runtime::with_host(program.clone(), host)?) } else { Runtime::launch(program.clone(), vec![], host, 0, 1, "UTC")? };
        worker.run_check(0)?;
        for (index, mode) in [(1, Some("list")), (2, None)] {
            worker = worker.reset_check(Box::new(Layout(mode)), 0, 1, "UTC", Arc::default())?;
            worker.run_check(index)?;
        }
    }
    Ok(())
}

fn fresh_checks() -> Result<()> {
    let app = r#"app Sequence {
        needs notices because "Report the roll."
        state count = 0
        state hour = now().hour
        action roll() {
            count += 1
            let n = random.int(1,1000000)
            notify("{hour} {n}")
        }
        view { Button("Roll", press: () => roll()); Text("{count}", name: "Total") }
    }"#;
    let checks = r#"check rolls "Start with an empty table" {
        expect !files.has("previous")
        expect notices.count() == 0
        expect screen.text("Total") == "0"
        put_file("previous", text: "one")
        click("Roll")
        expect screen.text("Total") == "1"
        expect notices.count() == 1
    }
    check rolls "Fail on purpose" { expect screen.has("An absent label") }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, checks, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let launch = |ledger| Runtime::launch(program.clone(), vec![], Box::new(Authority(ledger)), 0, 1, "UTC");
    let host = || Box::new(Authority(Default::default()));
    for local in [true, false] {
        let first = Arc::new(Mutex::new(Ledger::default()));
        let mut worker = if local { Runtime::configured_with_cancel(program.clone(), vec![], Box::new(Authority(first.clone())), 0, 1, "UTC", Arc::default())? } else { launch(first.clone())? };
        ensure!(!worker.can_reset_check());
        worker.run_check(0)?;
        ensure!(!worker.take_trace().is_empty() && worker.can_reset_check());
        ensure!(first.lock().unwrap().begins > 2);
        let notice = first.lock().unwrap().notices[0].clone();
        let second = Arc::new(Mutex::new(Ledger::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut worker = worker.reset_check(Box::new(Authority(second.clone())), 0, 1, "UTC", cancel.clone())?;
        ensure!(Arc::ptr_eq(worker.program(), &program));
        ensure!(worker.take_trace().is_empty() && !worker.can_reset_check());
        ensure!(Arc::strong_count(&first) == 1);
        worker.run_check(0)?;
        ensure!(first.lock().unwrap().notices.as_slice() == std::slice::from_ref(&notice));
        ensure!(second.lock().unwrap().notices == [notice]);
        ensure!(Arc::ptr_eq(second.lock().unwrap().cancel.as_ref().unwrap(), &cancel));
        let third = Arc::new(Mutex::new(Ledger::default()));
        let mut worker = worker.reset_check(Box::new(Authority(third.clone())), 3_600_000, 2, "UTC", Arc::default())?;
        worker.run_check(0)?;
        ensure!(third.lock().unwrap().notices[0].starts_with("1 "));
        let mut limited = worker.reset_check(host(), 0, 1, "UTC", Arc::default())?;
        limited.set_limits(Limits { steps: 1, ..Default::default() });
        ensure!(limited.run_check(0).unwrap_err().limit && !limited.can_reset_check());
        ensure!(limited.reset_check(host(), 0, 1, "UTC", Arc::default()).is_err());
    }

    // Only initialization and the notice need a transaction. The same
    // worker must honor the opt-in after it starts a fresh VM.
    let deferred = || Arc::new(Mutex::new(Ledger { defer_empty_checks: true, ..Ledger::default() }));
    let first = deferred();
    let second = deferred();
    let mut worker = launch(first.clone())?;
    worker.run_check(0)?;
    let mut worker = worker.reset_check(Box::new(Authority(second.clone())), 0, 1, "UTC", Arc::default())?;
    worker.run_check(0)?;
    for log in [first, second] {
        let state = log.lock().unwrap();
        ensure!((state.begins, state.commits, state.notices.len()) == (2, 2, 1), "The check started {} transactions and committed {}.", state.begins, state.commits);
    }
    ensure!(worker.reset_check(host(), 0, 1, "UTC", Arc::default()).is_err());

    struct Live;
    impl Host for Live {}
    struct DifferentOwner;
    impl Host for DifferentOwner {
        fn isolated(&self) -> bool {
            true
        }
        fn origins(&self) -> Vec<(Span, String)> {
            vec![(Span::new(0, 1), "other".into())]
        }
    }
    let passed = || -> Result<Runtime> {
        let mut worker = launch(Default::default())?;
        worker.run_check(0)?;
        Ok(worker)
    };
    ensure!(passed()?.reset_check(Box::new(Live), 0, 1, "UTC", Arc::default()).is_err());
    ensure!(passed()?.reset_check(Box::new(DifferentOwner), 0, 1, "UTC", Arc::default()).is_err());
    ensure!(passed()?.reset_check(host(), 0, 1, "UTC", Arc::new(AtomicBool::new(true))).is_err());
    let mut failed = passed()?.reset_check(host(), 0, 1, "UTC", Arc::default())?;
    ensure!(failed.run_check(1).unwrap_err().expected && !failed.can_reset_check());
    ensure!(failed.reset_check(host(), 0, 1, "UTC", Arc::default()).is_err());
    Ok(())
}

fn process_boundary() -> Result<()> {
    let app = r#"app Child {
        needs notices because "Tell me when the counter changes."
        state n = 0
        view {
            Button("Add", press: () => { n += 1
                notify("Added")
            })
            Button("Spin", press: () => { while true { n += 1 } })
            Text("{n}", name: "Count")
        }
    }"#;
    let checks = r#"check count "Add" {
        click("Add")
        wait(30ms)
        expect screen.text("Count") == "1"
    }
    check count "Wrong value" { expect screen.text("Count") == "7" }"#;
    let program = otalk_lang::compile(Inputs { app, checks, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
    let program = Arc::new(program);
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let launch = || Runtime::launch(program.clone(), vec![], Box::new(Authority(ledger.clone())), 100, 1, "America/Los_Angeles");
    let mut r = launch()?;
    r.open()?;
    let view = r.render(640.0, 360.0)?;
    let add = view.nodes[0].callbacks["press"];
    let spin = view.nodes[1].callbacks["press"];
    r.invoke(add, &[])?;
    ensure!(ledger.lock().unwrap().notices == ["Added"]);
    ensure!(ledger.lock().unwrap().sources[0].len() >= 2);
    ledger.lock().unwrap().deny = true;
    ensure!(r.invoke(add, &[]).unwrap_err().say.contains("Not permitted"));
    ledger.lock().unwrap().deny = false;
    ledger.lock().unwrap().full = true;
    let failure = r.invoke(add, &[]).unwrap_err();
    ensure!(failure.say == io::Error::from_raw_os_error(libc::ENOSPC).to_string());
    ledger.lock().unwrap().full = false;
    ensure!(ledger.lock().unwrap().staged.is_empty());
    r.set_limits(Limits { steps: 10_000, ..Default::default() });
    ensure!(r.invoke(spin, &[]).unwrap_err().limit);
    let shown = r.render(640.0, 360.0)?;
    ensure!(shown.nodes[2].text() == "1");
    ensure!(r.state()["n"] == json!(1));
    let mut second = launch()?;
    second.transfer_window(&r)?;
    let view2 = second.render(640.0, 360.0)?;
    ensure!(view2.revision != shown.revision);
    ensure!(second.invoke(shown.nodes[0].callbacks["press"], &[]).is_err());
    // Stop after the adapter has staged a notice and before the worker can commit it.
    let stop = Arc::new(AtomicBool::new(false));
    ledger.lock().unwrap().interrupt = Some(stop.clone());
    r.set_cancel(stop);
    ensure!(r.invoke(shown.nodes[0].callbacks["press"], &[]).is_err());
    ensure!(ledger.lock().unwrap().staged.is_empty());
    ensure!(ledger.lock().unwrap().notices == ["Added"]);
    ensure!(r.stopped());
    r.stop();
    ensure!(r.render(640.0, 360.0).is_err());
    ensure!(!second.stopped());
    ensure!(second.render(640.0, 360.0)?.nodes[2].text() == "1");
    let mut test = launch()?;
    test.run_check(0)?;
    ensure!(ledger.lock().unwrap().time == 130);
    ensure!(test.take_trace().iter().any(|s| s.starts_with("expect at bytes ")));
    let failed = launch()?.run_check(1).unwrap_err();
    ensure!(failed.expected && failed.at.start > 0);
    Ok(())
}

fn large_frame_and_failed_task() -> Result<()> {
    let app = r#"app Overflow {
        state n = 0
        task divide() { wait(5ms); n += 1 / n }
        on open { start divide() }
        view {
            Button("Add", press: () => n += 1)
            Text("{n}")
            if window.width > 500 {
                let body = "x".repeated(3000000)
                Text(body)
                Text(body)
                Text(body)
                Text(body)
                Text(body)
                Text(body)
            }
        }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let mut worker = Runtime::launch(program, vec![], Box::new(Authority(Default::default())), 0, 1, "UTC")?;
    worker.open()?;
    let previous = worker.render(320.0, 180.0)?;
    let failed = worker.advance(5).unwrap_err();
    ensure!(failed.say.contains("zero") && failed.at.start > 0);
    ensure!(worker.next_wake().is_none());
    worker.set_limits(Limits { steps: 8_000_000, bytes: 64 << 20, ..Default::default() });
    let large = worker.render(640.0, 180.0).unwrap_err();
    ensure!(large.limit && large.say.contains("16 MiB"), "{large}");
    let command = worker.event("key", &[json!("y".repeat(16 << 20))]).unwrap_err();
    ensure!(command.limit && !worker.stopped(), "{command}");
    worker.invoke(previous.nodes[0].callbacks["press"], &[])?;
    ensure!(worker.render(320.0, 180.0)?.nodes[1].text() == "1");
    Ok(())
}

fn sortable_records() -> Result<()> {
    let app = r#"app Ledger {
        state picked = -1
        view {
            DataTable(["Total"], [["12"], ["3"]], id: "ledger", select: i => picked = i)
            Text("{picked}")
        }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let mut window = Runtime::launch(program, vec![], Box::new(Authority(Default::default())), 0, 2, "UTC")?;
    let event = |row: i32| json!({"row": row, "column": 0, "phase":"end", "from_row":row, "from_column":0, "right":false});
    let before = window.render(480., 320.)?;
    let pick = before.nodes[0].callbacks["pick"];
    ensure!(!before.nodes[0].callbacks.contains_key("select"));
    window.invoke(pick, &[event(-1)])?;
    let sorted = window.render(480., 320.)?;
    ensure!(sorted.nodes[0].props["sorted_column"] == 0);
    ensure!(window.invoke(pick, &[event(0)]).is_err());
    window.invoke(sorted.nodes[0].callbacks["pick"], &[event(0)])?;
    ensure!(window.render(480., 320.)?.nodes[1].text() == "1");
    Ok(())
}

fn scrolled_window() -> Result<()> {
    let app = r#"app Grid {
        view { Table(rows:10000, columns:10000, id:"grid", cell: (r,c) => Text("{r}, {c}")) }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let launch = || Runtime::launch(program.clone(), vec![], Box::new(Authority(Default::default())), 0, 2, "UTC");
    let mut old = launch()?;
    old.set_visible("grid", 700..702, 801..803);
    let before = old.render(360.0, 180.0)?;
    ensure!(before.walk().any(|node| node.text() == "700, 801"));
    let mut next = launch()?;
    next.transfer_window(&old)?;
    ensure!(next.render(360.0, 180.0)?.nodes == before.nodes, "The visible cells changed across a window transfer.");
    Ok(())
}

fn reordered_list() -> Result<()> {
    let app = r#"app Jobs {
        state target = 77
        state count = 100
        state invalid = false
        view {
            Rows(count, height: 26, id: "jobs", bring: target, row: i => Text("Job {i}"))
            Button("Rename", press: () => target = 1)
            Button("Clear", press: () => { target = 0; count = 0 })
            Button("Add", press: () => count = 3)
            Button("Toggle", press: () => invalid = !invalid)
            if invalid { Text("Duplicate ID", id: "jobs") }
        }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let launch = || Runtime::launch(program.clone(), vec![], Box::new(Authority(Default::default())), 0, 2, "UTC");
    let mut old = launch()?;
    old.set_visible("jobs", 72..80, 0..1);
    let before = old.render(330., 207.)?;
    ensure!(before.walk().any(|n| n.text() == "Job 77"));
    old.invoke(before.nodes[1].callbacks["press"], &[])?;
    old.invoke(before.nodes[4].callbacks["press"], &[])?;
    ensure!(old.render(330., 207.).is_err());
    ensure!(old.state()["target"] == 77, "The failed frame replaced the previous state.");
    old.invoke(before.nodes[4].callbacks["press"], &[])?;
    let reordered = old.render(330., 207.)?;
    ensure!(reordered.walk().any(|n| n.text() == "Job 1"), "The first frame omitted the new target.");
    let mut next = launch()?;
    next.transfer_window(&old)?;
    let after = next.render(330., 207.)?;
    ensure!(after.nodes[0] == reordered.nodes[0], "The parent copied the old scroll range.");
    next.set_visible("jobs", 72..80, 0..1);
    let scrolled = next.render(330., 207.)?;
    ensure!(scrolled.walk().any(|n| n.text() == "Job 77"));
    let mut last = launch()?;
    last.transfer_window(&next)?;
    let manual = last.render(330., 207.)?;
    ensure!(manual.nodes[0] == scrolled.nodes[0], "Reopening reset a manual scroll.");
    last.invoke(manual.nodes[2].callbacks["press"], &[])?;
    let empty = last.render(330., 207.)?;
    ensure!(empty.nodes[0].children.is_empty());
    last.invoke(empty.nodes[3].callbacks["press"], &[])?;
    let refill = last.render(330., 207.)?;
    ensure!(refill.nodes[0].children.len() == 3, "The refilled list stayed blank.");
    Ok(())
}

fn transferred_table() -> Result<()> {
    let app = r#"app Jobs {
        state target = 2
        view {
            DataTable(["Name"], [["A"], ["B"], ["C"]], id: "jobs", selected: target)
            Button("First", press: () => target = 0)
        }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let launch = || Runtime::launch(program.clone(), vec![], Box::new(Authority(Default::default())), 0, 2, "UTC");
    let check = |v: &otalk_runtime::View, selected: i64, row: i64, name: &str| -> Result<()> {
        let table = &v.nodes[0];
        let shown = table.children.iter().find(|n| n.kind == "Row").unwrap();
        let text = shown.children[0].children[0].text();
        ensure!(
            table.props["selected_row"] == selected && shown.props["row"] == row && text == name,
            "Selected row {} showing row {} ({text}). Expected selection {selected} showing row {row} ({name}).",
            table.props["selected_row"],
            shown.props["row"]
        );
        Ok(())
    };
    let mut old = launch()?;
    old.set_visible("jobs", 2..3, 0..1);
    let start = old.render(330., 207.)?;
    check(&start, 2, 2, "C")?;
    old.invoke(start.nodes[1].callbacks["press"], &[])?;
    check(&old.render(330., 207.)?, 0, 0, "A")?;
    let mut moved = launch()?;
    moved.transfer_window(&old)?;
    let mut view = moved.render(330., 207.)?;
    check(&view, 0, 0, "A")?;

    let heading = json!({"row": -1, "column": 0, "phase":"end", "from_row":-1, "from_column":0, "right":false});
    for _ in 0..2 {
        moved.invoke(view.nodes[0].callbacks["pick"], std::slice::from_ref(&heading))?;
        view = moved.render(330., 207.)?;
    }
    check(&view, 2, 2, "A")?;
    let mut sorted = launch()?;
    sorted.transfer_window(&moved)?;
    check(&sorted.render(330., 207.)?, 2, 2, "A")?;

    sorted.set_visible("jobs", 0..1, 0..1);
    check(&sorted.render(330., 207.)?, 2, 0, "C")?;
    let mut scrolled = launch()?;
    scrolled.transfer_window(&sorted)?;
    check(&scrolled.render(330., 207.)?, 2, 0, "C")?;
    Ok(())
}

fn transferred_table_size() -> Result<()> {
    let app = r#"app Jobs {
        state short = false
        view {
            if short {
                DataTable(["Name"], [["A"]], id: "jobs", selected: -1)
            } else {
                DataTable(["Name", "Room", "Owner"], [["A","a","1"],["B","b","2"],["C","c","3"]], id: "jobs", selected: -1)
            }
            Button("Resize", press: () => short = !short)
        }
    }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let launch = || Runtime::launch(program.clone(), vec![], Box::new(Authority(Default::default())), 0, 2, "UTC");
    let mut old = launch()?;
    old.set_visible("jobs", 2..4, 2..4);
    let start = old.render(330., 207.)?;
    ensure!(start.walk().any(|n| n.text() == "3"));
    old.invoke(start.nodes[1].callbacks["press"], &[])?;
    let short = old.render(330., 207.)?;
    ensure!(short.walk().any(|n| n.text() == "A"));
    old.invoke(short.nodes[1].callbacks["press"], &[])?;
    let full = old.render(330., 207.)?;
    ensure!(full.nodes[0].children.len() == 4);
    ensure!(full.walk().any(|n| n.text() == "b"));
    let mut next = launch()?;
    next.transfer_window(&old)?;
    let transferred = next.render(330., 207.)?;
    ensure!(transferred.nodes[0].children == full.nodes[0].children, "Transfer changed the visible rows or columns.");
    Ok(())
}

struct Documents(Arc<Mutex<Vec<String>>>);

impl otalk_runtime::Files for Documents {
    fn choose_files(&mut self) -> Result<Vec<String>, String> {
        if self.0.lock().unwrap().is_empty() { Ok(vec!["token/facts.txt".into()]) } else { Ok(vec![]) }
    }
    fn choose_place(&mut self, name: &str) -> Result<Option<String>, String> {
        Ok(Some(format!("write/{name}")))
    }
    fn read_text(&mut self, file: &str) -> Result<Option<String>, String> {
        if file != "token/facts.txt" {
            return Err("The selected file changed.".into());
        }
        Ok(Some("Three eiders".into()))
    }
    fn save_text(&mut self, text: &str, file: &str) -> Result<Option<String>, String> {
        if file != "write/draft.txt" {
            return Err("The destination changed.".into());
        }
        self.0.lock().unwrap().push(text.into());
        Ok(None)
    }
    fn desktop(&mut self, request: otalk_runtime::DesktopRequest) -> Result<String, String> {
        self.0.lock().unwrap().push(request.key().into());
        Ok(json!({"operation":request.key()}).to_string())
    }
    fn desktop_clock(&self) -> Option<i64> {
        // The first reading took thirty seconds to approve.
        self.0.lock().unwrap().last().is_some_and(|key| key == "activity_snapshot").then_some(30_000)
    }
}

fn desktop_requests() -> Result<()> {
    struct Live(Arc<Mutex<i64>>);
    impl Host for Live {
        fn clock(&mut self, at: i64) {
            *self.0.lock().unwrap() = at;
        }
    }
    let app = r#"app DesktopReport {
        state report = ""
        state sampled = -1
        state resumed = -1
        task refresh() {
            report = browse_folder("")
            report = folder_usage("folder")
            report = file_action("item", "show")
            report = activity_snapshot()
            sampled = now().second
            report = capture_screen(window: false, border: false, pointer: true, delay: 0)
            wait(2s)
            resumed = now().second
        }
        on open { start refresh() }
        view { Text(report, name: "Report") }
    }"#;
    let checks = r#"check isolated "Use the preview reply" { expect screen.text("Report").count == 2 }"#;
    let program = Arc::new(otalk_lang::compile(Inputs { app, checks, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?);
    let calls = Arc::new(Mutex::new(vec![]));
    let clock = Arc::new(Mutex::new(0));
    let mut r = Runtime::launch(program.clone(), vec![], Box::new(Live(clock.clone())), 0, 1, "UTC")?;
    r.set_files(Box::new(Documents(calls.clone())));
    r.open()?;
    ensure!(calls.lock().unwrap().is_empty());
    r.advance(0)?;
    ensure!(*clock.lock().unwrap() == 30_000 && r.clock() == 30_000);
    ensure!(r.next_wake() == Some(32_000));
    ensure!(r.render(360., 240.)?.nodes[0].text() == r#"{"operation":"capture_screen"}"#);
    ensure!(r.state()["sampled"] == 30 && r.state()["resumed"] == -1);
    r.advance_timed(2000)?;
    r.render(360., 240.)?;
    ensure!(r.state()["resumed"] == 32 && r.clock() == 32_000);
    ensure!(*calls.lock().unwrap() == ["browse_folder", "folder_usage", "file_action", "activity_snapshot", "capture_screen"]);
    calls.lock().unwrap().clear();
    for checking in [false, true] {
        let mut preview = Runtime::launch(program.clone(), vec![], Box::new(Authority(Default::default())), 0, 1, "UTC")?;
        preview.set_files(Box::new(Documents(calls.clone())));
        if checking {
            preview.run_check(0)?;
        } else {
            preview.open()?;
            preview.advance(0)?;
            ensure!(preview.render(360., 240.)?.nodes[0].text() == "{}");
            ensure!(preview.state()["sampled"] == 0 && preview.clock() == 0 && preview.next_wake() == Some(2000));
        }
        ensure!(calls.lock().unwrap().is_empty(), "An isolated desktop operation reached the host.");
    }
    Ok(())
}

fn selected_files() -> Result<()> {
    let app = r#"app Documents {
        state body = ""
        state cancelled = 0
        state opened: File? = none
        on drop(files) {
            if let file = files.first { start load(file) } else { cancelled += 1 }
        }
        task load(file: File) {
            body = read_text(file) ?? ""
            opened = file
        }
        task save() {
            if let to = choose_place("draft.txt") {
                if let failure = save_text(body,to:to) { body = failure }
            }
        }
        view {
            Button("Open", press: () => choose_files())
            Button("Save", press: () => {start save()})
            Text(body)
        }
    }"#;
    let program = otalk_lang::compile(Inputs { app, ..Default::default() }).map_err(|e| anyhow::anyhow!(e.show()))?;
    let mut r = Runtime::launch(Arc::new(program), vec![], Box::new(Authority(Default::default())), 0, 2, "UTC")?;
    let written = Arc::new(Mutex::new(vec![]));
    r.set_files(Box::new(Documents(written.clone())));
    r.open()?;
    let view = r.render(550.0, 360.0)?;
    r.invoke(view.nodes[0].callbacks["press"], &[])?;
    r.advance(0)?;
    let view = r.render(550.0, 360.0)?;
    ensure!(view.nodes[2].text() == "Three eiders");
    ensure!(r.state()["opened"].is_null());
    ensure!(!r.state().to_string().contains("token/"));
    r.invoke(view.nodes[1].callbacks["press"], &[])?;
    r.advance(0)?;
    ensure!(*written.lock().unwrap() == ["Three eiders"]);
    ensure!(r.state()["cancelled"] == 0);
    r.invoke(view.nodes[0].callbacks["press"], &[])?;
    r.advance(10)?;
    r.render(550.0, 360.0)?;
    ensure!(r.state()["cancelled"] == 1, "The panel did not send exactly one cancellation.");
    ensure!(r.state()["body"] == "Three eiders");
    Ok(())
}
